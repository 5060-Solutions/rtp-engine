//! Audio call recording.
//!
//! Provides functionality to record both transmitted (TX) and received (RX) audio
//! during a call. Recordings are saved as WAV files.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// The call's clock: when recording started, and the rate both legs are on.
///
/// Each leg is placed on this clock as its audio is heard, so the two channels
/// of the recording line up in time.
struct Clock {
    rate: u32,
    started: Mutex<Option<Instant>>,
}

impl Clock {
    /// Time since recording started, or `None` before it has started.
    fn elapsed(&self) -> Option<Duration> {
        let started = (*self.started.lock().ok()?)?;
        Some(started.elapsed())
    }
}

/// Audio recorder that captures call audio to WAV files.
///
/// Records both directions (TX and RX) into separate channels of a stereo WAV file,
/// or as separate mono files.
///
/// The two channels share one clock, so sample N of the left channel and
/// sample N of the right are the same instant of the call. A leg starts at the
/// moment its first audio was heard, and after that its audio runs back to
/// back on its own media time: the arrival jitter of individual packets or
/// callbacks never becomes silence. Only when a leg has been quiet for longer
/// than [`QUIET_GAP`] (muted, or the other party not sending) is it put back on
/// the clock, with silence filling the time it was quiet.
pub struct CallRecorder {
    recording: Arc<AtomicBool>,
    clock: Arc<Clock>,
    tx_samples: Arc<Mutex<Leg>>,
    rx_samples: Arc<Mutex<Leg>>,
    output_path: PathBuf,
    sample_rate: u32,
}

impl CallRecorder {
    /// Create a new call recorder.
    ///
    /// # Arguments
    /// * `output_path` - Path for the output WAV file
    /// * `sample_rate` - Sample rate (typically 8000 for VoIP)
    pub fn new(output_path: PathBuf, sample_rate: u32) -> Self {
        Self {
            recording: Arc::new(AtomicBool::new(false)),
            clock: Arc::new(Clock {
                rate: sample_rate,
                started: Mutex::new(None),
            }),
            tx_samples: Arc::new(Mutex::new(Leg::default())),
            rx_samples: Arc::new(Mutex::new(Leg::default())),
            output_path,
            sample_rate,
        }
    }

    /// Start recording.
    pub fn start(&self) {
        if let Ok(mut started) = self.clock.started.lock() {
            *started = Some(Instant::now());
        }
        self.recording.store(true, Ordering::SeqCst);
        log::info!("Call recording started: {}", self.output_path.display());
    }

    /// Stop recording and write to file.
    pub fn stop(&self) -> Result<PathBuf, std::io::Error> {
        self.recording.store(false, Ordering::SeqCst);
        self.write_wav()
    }

    /// Check if currently recording.
    pub fn is_recording(&self) -> bool {
        self.recording.load(Ordering::SeqCst)
    }

    /// Get a handle for recording TX (transmitted/microphone) audio.
    pub fn tx_handle(&self) -> RecorderHandle {
        RecorderHandle {
            recording: self.recording.clone(),
            clock: self.clock.clone(),
            samples: self.tx_samples.clone(),
        }
    }

    /// Get a handle for recording RX (received/speaker) audio.
    pub fn rx_handle(&self) -> RecorderHandle {
        RecorderHandle {
            recording: self.recording.clone(),
            clock: self.clock.clone(),
            samples: self.rx_samples.clone(),
        }
    }

    /// Write recorded audio to WAV file.
    fn write_wav(&self) -> Result<PathBuf, std::io::Error> {
        let tx_leg = self.tx_samples.lock().unwrap();
        let rx_leg = self.rx_samples.lock().unwrap();
        let (tx_samples, rx_samples) = (&tx_leg.samples, &rx_leg.samples);

        // If no audio recorded, return early
        if tx_samples.is_empty() && rx_samples.is_empty() {
            log::warn!("No audio recorded, skipping WAV file creation");
            return Ok(self.output_path.clone());
        }

        // Create parent directory if needed
        if let Some(parent) = self.output_path.parent() {
            std::fs::create_dir_all(parent)?;
        }

        // Determine the length (pad shorter channel with silence)
        let max_len = tx_samples.len().max(rx_samples.len());

        // Create stereo interleaved samples (TX on left, RX on right)
        let mut stereo_samples = Vec::with_capacity(max_len * 2);
        for i in 0..max_len {
            let tx = tx_samples.get(i).copied().unwrap_or(0);
            let rx = rx_samples.get(i).copied().unwrap_or(0);
            stereo_samples.push(tx);
            stereo_samples.push(rx);
        }

        // Write WAV file
        let file = File::create(&self.output_path)?;
        let mut writer = BufWriter::new(file);

        // WAV header
        let num_channels: u16 = 2;
        let bits_per_sample: u16 = 16;
        let byte_rate = self.sample_rate * u32::from(num_channels) * u32::from(bits_per_sample / 8);
        let block_align = num_channels * (bits_per_sample / 8);
        let data_size = (stereo_samples.len() * 2) as u32;
        let file_size = 36 + data_size;

        // RIFF header
        writer.write_all(b"RIFF")?;
        writer.write_all(&file_size.to_le_bytes())?;
        writer.write_all(b"WAVE")?;

        // fmt chunk
        writer.write_all(b"fmt ")?;
        writer.write_all(&16u32.to_le_bytes())?; // chunk size
        writer.write_all(&1u16.to_le_bytes())?; // PCM format
        writer.write_all(&num_channels.to_le_bytes())?;
        writer.write_all(&self.sample_rate.to_le_bytes())?;
        writer.write_all(&byte_rate.to_le_bytes())?;
        writer.write_all(&block_align.to_le_bytes())?;
        writer.write_all(&bits_per_sample.to_le_bytes())?;

        // data chunk
        writer.write_all(b"data")?;
        writer.write_all(&data_size.to_le_bytes())?;

        // Write samples
        for sample in stereo_samples {
            writer.write_all(&sample.to_le_bytes())?;
        }

        writer.flush()?;

        let duration_secs = max_len as f64 / self.sample_rate as f64;
        log::info!(
            "Call recording saved: {} ({:.1}s, {} samples)",
            self.output_path.display(),
            duration_secs,
            max_len
        );

        Ok(self.output_path.clone())
    }

    /// Get the output path.
    pub fn output_path(&self) -> &PathBuf {
        &self.output_path
    }
}

impl Drop for CallRecorder {
    fn drop(&mut self) {
        if self.recording.load(Ordering::SeqCst) {
            let _ = self.stop();
        }
    }
}

/// How long a leg may go without audio, beyond the length of the chunk that
/// ends the wait, before the wait counts as the leg being quiet.
///
/// Anything shorter is delivery jitter (a relay or audio thread scheduled a
/// little late, then catching up) and the audio is simply appended. Anything
/// longer is real silence on the leg (mute, discontinuous transmission, a
/// stalled stream), and the leg is put back on the clock with silence filling
/// the gap. It is several 20 ms packets long so that a busy host's scheduling
/// stalls stay on the jitter side.
pub const QUIET_GAP: Duration = Duration::from_millis(100);

/// One leg of the recording: its audio so far, and when it was last heard.
#[derive(Default)]
struct Leg {
    samples: Vec<i16>,
    /// Clock position, in samples, of the end of the most recent chunk.
    last_heard: Option<usize>,
}

/// The clock position, in samples, of `elapsed` at `rate`.
fn position(rate: u32, elapsed: Duration) -> usize {
    let at = (elapsed.as_secs_f64() * f64::from(rate)).round();
    // A monotonic clock never gives a negative or NaN position, but the cast
    // to an index must not panic or wrap if it ever did.
    if at.is_finite() && at > 0.0 {
        at as usize
    } else {
        0
    }
}

/// Place a chunk of audio that was heard `elapsed` after recording started.
///
/// The chunk ends at `elapsed`, so on the clock it starts one chunk-length
/// earlier. The first chunk of a leg, and the first after the leg was quiet
/// for longer than [`QUIET_GAP`], is placed there, with silence filling the
/// time before it. Every other chunk follows the leg's previous audio
/// directly: its arrival time only reflects when a thread got to deliver it,
/// and turning that jitter into silence would stretch the recording and lower
/// its pitch. Audio never overlaps, and a leg never runs backwards in time.
fn place(leg: &mut Leg, rate: u32, elapsed: Duration, chunk: &[i16]) {
    let end = position(rate, elapsed);
    let quiet_gap = position(rate, QUIET_GAP);
    let resync = match leg.last_heard {
        None => true,
        Some(last) => end.saturating_sub(last) > chunk.len() + quiet_gap,
    };
    if resync {
        let start = end.saturating_sub(chunk.len());
        if start > leg.samples.len() {
            leg.samples.resize(start, 0);
        }
    }
    leg.samples.extend_from_slice(chunk);
    leg.last_heard = Some(leg.last_heard.map_or(end, |last| last.max(end)));
}

/// Handle for adding samples to a recorder from audio callbacks.
#[derive(Clone)]
pub struct RecorderHandle {
    recording: Arc<AtomicBool>,
    clock: Arc<Clock>,
    samples: Arc<Mutex<Leg>>,
}

impl RecorderHandle {
    /// Add samples heard now, if recording is active.
    pub fn add_samples(&self, samples: &[i16]) {
        if self.recording.load(Ordering::Relaxed)
            && let Some(elapsed) = self.clock.elapsed()
        {
            self.add_samples_at(elapsed, samples);
        }
    }

    /// Add samples that were heard `elapsed` after recording started.
    fn add_samples_at(&self, elapsed: Duration, samples: &[i16]) {
        if let Ok(mut leg) = self.samples.lock() {
            place(&mut leg, self.clock.rate, elapsed, samples);
        }
    }

    /// Add f32 samples (will be converted to i16).
    pub fn add_samples_f32(&self, samples: &[f32]) {
        if self.recording.load(Ordering::Relaxed) {
            let i16_samples: Vec<i16> = samples
                .iter()
                .map(|&s| (s.clamp(-1.0, 1.0) * 32767.0) as i16)
                .collect();
            self.add_samples(&i16_samples);
        }
    }

    /// Check if recording is active.
    pub fn is_recording(&self) -> bool {
        self.recording.load(Ordering::Relaxed)
    }
}

/// Generate a recording filename with timestamp.
pub fn generate_recording_filename(call_id: &str, recordings_dir: &std::path::Path) -> PathBuf {
    let timestamp = chrono::Local::now().format("%Y%m%d_%H%M%S");
    let safe_call_id: String = call_id
        .chars()
        .take(20)
        .map(|c| if c.is_alphanumeric() { c } else { '_' })
        .collect();
    recordings_dir.join(format!("call_{}_{}.wav", timestamp, safe_call_id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn test_recorder_creation() {
        let path = PathBuf::from("/tmp/test_recording.wav");
        let recorder = CallRecorder::new(path.clone(), 8000);

        assert!(!recorder.is_recording());
        assert_eq!(recorder.output_path(), &path);
    }

    #[test]
    fn test_recorder_handle() {
        let path = PathBuf::from("/tmp/test_handle.wav");
        let recorder = CallRecorder::new(path, 8000);

        let tx_handle = recorder.tx_handle();
        let rx_handle = recorder.rx_handle();

        // Not recording yet
        assert!(!tx_handle.is_recording());

        recorder.start();
        assert!(tx_handle.is_recording());
        assert!(rx_handle.is_recording());

        // Add samples
        tx_handle.add_samples(&[100, 200, 300]);
        rx_handle.add_samples(&[-100, -200, -300]);

        // Stop doesn't fail
        let _ = recorder.stop();
    }

    #[test]
    fn test_recorder_write_wav() {
        let dir = std::env::temp_dir().join("rtp_engine_test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("test_write.wav");

        let recorder = CallRecorder::new(path.clone(), 8000);
        recorder.start();

        let tx = recorder.tx_handle();
        let rx = recorder.rx_handle();

        // Add a short sine wave
        let samples: Vec<i16> = (0..800)
            .map(|i| ((i as f64 * 0.1).sin() * 16000.0) as i16)
            .collect();

        tx.add_samples(&samples);
        rx.add_samples(&samples);

        let result = recorder.stop();
        assert!(result.is_ok());

        // Verify file exists and has reasonable size
        let metadata = fs::metadata(&path);
        assert!(metadata.is_ok());
        assert!(metadata.unwrap().len() > 44); // At least WAV header

        // Cleanup
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn test_generate_filename() {
        let dir = PathBuf::from("/recordings");
        let filename = generate_recording_filename("test-call-123", &dir);

        assert!(filename.to_string_lossy().contains("call_"));
        assert!(filename.to_string_lossy().ends_with(".wav"));
        assert!(filename.starts_with(&dir));
    }

    #[test]
    fn test_recorder_empty() {
        let dir = std::env::temp_dir().join("rtp_engine_test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("test_empty.wav");

        let recorder = CallRecorder::new(path.clone(), 8000);
        recorder.start();
        // Don't add any samples
        let result = recorder.stop();

        // Should succeed without creating file (or creating empty file)
        assert!(result.is_ok());
    }

    /// Read a stereo recording written by `write_wav` back as (left, right).
    fn read_stereo(path: &PathBuf) -> (Vec<i16>, Vec<i16>) {
        let bytes = fs::read(path).expect("read wav");
        let data = &bytes[44..];
        let frames: Vec<i16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes([b[0], b[1]]))
            .collect();
        let left = frames.iter().step_by(2).copied().collect();
        let right = frames.iter().skip(1).step_by(2).copied().collect();
        (left, right)
    }

    #[test]
    fn a_late_leg_is_padded_with_silence_to_the_time_it_was_heard() {
        let dir = std::env::temp_dir().join("rtp_engine_test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("test_aligned_late.wav");

        let recorder = CallRecorder::new(path.clone(), 8000);
        recorder.start();
        // Local speech ends 10 ms in; remote speech ends at 510 ms.
        recorder
            .tx_handle()
            .add_samples_at(Duration::from_millis(10), &[1000; 80]);
        recorder
            .rx_handle()
            .add_samples_at(Duration::from_millis(510), &[2000; 80]);
        recorder.stop().expect("stop");

        let (left, right) = read_stereo(&path);
        assert_eq!(left.len(), right.len(), "legs must be the same length");
        assert_eq!(left.len(), 4080);
        assert!(left[..80].iter().all(|&s| s == 1000));
        assert!(left[80..].iter().all(|&s| s == 0));
        assert!(
            right[..4000].iter().all(|&s| s == 0),
            "remote starts silent"
        );
        assert!(right[4000..4080].iter().all(|&s| s == 2000));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_chunk_that_arrives_late_is_appended_without_overlap() {
        let dir = std::env::temp_dir().join("rtp_engine_test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("test_aligned_overlap.wav");

        let recorder = CallRecorder::new(path.clone(), 8000);
        recorder.start();
        let tx = recorder.tx_handle();
        // First chunk ends at 100 ms (frame 800). The second is reported at
        // 50 ms, which is before the first ended: it cannot go back in time,
        // so it follows the first.
        tx.add_samples_at(Duration::from_millis(100), &[1000; 80]);
        tx.add_samples_at(Duration::from_millis(50), &[3000; 80]);
        recorder.stop().expect("stop");

        let (left, _) = read_stereo(&path);
        assert_eq!(left.len(), 880);
        assert!(left[..720].iter().all(|&s| s == 0));
        assert!(left[720..800].iter().all(|&s| s == 1000));
        assert!(left[800..].iter().all(|&s| s == 3000));
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn audio_added_through_the_clock_is_placed_by_when_it_was_heard() {
        let dir = std::env::temp_dir().join("rtp_engine_test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("test_aligned_clock.wav");

        let recorder = CallRecorder::new(path.clone(), 8000);
        let rx = recorder.rx_handle();
        // Before start() nothing is recorded, so nothing is placed.
        rx.add_samples(&[5000; 80]);
        recorder.start();
        std::thread::sleep(Duration::from_millis(50));
        rx.add_samples(&[2000; 80]);
        recorder.stop().expect("stop");

        let (_, right) = read_stereo(&path);
        // At least 50 ms passed before the chunk was heard, so its first
        // sample cannot be placed before frame 400 (50 ms at 8 kHz).
        let first_loud = right.iter().position(|&s| s != 0).expect("some audio");
        assert!(first_loud >= 320, "heard too early at frame {first_loud}");
        assert!(right.iter().all(|&s| s != 5000), "pre-start audio dropped");
        let _ = fs::remove_file(&path);
    }

    /// Deliver `packets` 20 ms packets (160 samples at 8 kHz) of a constant
    /// non-zero level, the way a media relay does: one per packet, each
    /// reported when it arrived. Packet `k` ends at `(k + 1) * period_us`
    /// plus `jitter_ms(k)`.
    fn deliver(
        handle: &RecorderHandle,
        packets: usize,
        period_us: u64,
        jitter_ms: impl Fn(usize) -> u64,
    ) {
        for k in 0..packets {
            let end = Duration::from_micros((k as u64 + 1) * period_us)
                + Duration::from_millis(jitter_ms(k));
            handle.add_samples_at(end, &[1000; 160]);
        }
    }

    /// The leg's audio from its first to its last sample (the file pads the
    /// shorter channel at the end): no silence may have been inserted inside
    /// it, and it is exactly as long as what was delivered.
    fn assert_unbroken(leg: &[i16], delivered: usize, max_lead_in: usize) {
        let first = leg.iter().position(|&s| s != 0).expect("some audio");
        let last = leg.iter().rposition(|&s| s != 0).expect("some audio");
        assert!(first <= max_lead_in, "leg starts late, at frame {first}");
        let heard = &leg[first..=last];
        let silent = heard.iter().filter(|&&s| s == 0).count();
        assert_eq!(silent, 0, "{silent} frames of silence inserted");
        assert_eq!(heard.len(), delivered, "recorded length");
    }

    /// Scheduling jitter of 0-15 ms, with a 35-40 ms stall every 25 packets
    /// and the backlog caught up straight after.
    fn relay_jitter(k: usize) -> u64 {
        let wobble = (k as u64 * 7919 + 13) % 16;
        match k % 25 {
            10 => 35 + wobble % 6,
            11 => 20,
            12 => 5,
            _ => wobble,
        }
    }

    #[test]
    fn packets_delivered_with_scheduling_jitter_are_recorded_without_gaps() {
        let dir = std::env::temp_dir().join("rtp_engine_test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("test_jitter.wav");

        let recorder = CallRecorder::new(path.clone(), 8000);
        recorder.start();
        // 3 s of audio on each leg, both with jitter.
        deliver(&recorder.tx_handle(), 150, 20_000, relay_jitter);
        deliver(&recorder.rx_handle(), 150, 20_000, |k| relay_jitter(k + 3));
        recorder.stop().expect("stop");

        let (left, right) = read_stereo(&path);
        // A leg may start up to its first packet's jitter late, never more.
        assert_unbroken(&left, 150 * 160, 15 * 8);
        assert_unbroken(&right, 150 * 160, 15 * 8);
        let longest = 150 * 160 + 15 * 8;
        assert!(left.len() <= longest, "recording is {} frames", left.len());
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_sender_slightly_slower_than_the_clock_is_recorded_without_gaps() {
        let dir = std::env::temp_dir().join("rtp_engine_test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("test_slow_sender.wav");

        let recorder = CallRecorder::new(path.clone(), 8000);
        recorder.start();
        // A sender that sleeps 20 ms between packets overshoots each sleep:
        // 21 ms per 20 ms packet, so it falls 100 ms behind over 2 s.
        deliver(&recorder.tx_handle(), 100, 21_000, |_| 0);
        recorder.stop().expect("stop");

        let (left, _) = read_stereo(&path);
        assert_unbroken(&left, 100 * 160, 8);
        let _ = fs::remove_file(&path);
    }

    #[test]
    fn a_leg_that_goes_quiet_mid_call_keeps_its_place_on_the_clock() {
        let dir = std::env::temp_dir().join("rtp_engine_test");
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("test_quiet_mid_call.wav");

        let recorder = CallRecorder::new(path.clone(), 8000);
        recorder.start();
        let tx = recorder.tx_handle();
        let rx = recorder.rx_handle();
        // Both legs talk for 1 s; then TX goes quiet (muted, or the phone
        // stops sending) for 500 ms while RX carries on, then TX resumes.
        for k in 0..100u64 {
            let end = Duration::from_millis((k + 1) * 20);
            if !(50..75).contains(&k) {
                tx.add_samples_at(end, &[1000; 160]);
            }
            rx.add_samples_at(end, &[2000; 160]);
        }
        recorder.stop().expect("stop");

        let (left, right) = read_stereo(&path);
        assert_eq!(left.len(), 16_000);
        assert_eq!(right.len(), 16_000);
        assert!(left[..8000].iter().all(|&s| s == 1000));
        assert!(left[8000..12_000].iter().all(|&s| s == 0), "the gap");
        assert!(left[12_000..].iter().all(|&s| s == 1000), "back on time");
        assert!(right.iter().all(|&s| s == 2000));
        let _ = fs::remove_file(&path);
    }
}
