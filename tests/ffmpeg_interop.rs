//! Independent H.264, VP8 and Opus sender, real UDP sockets and decoded frame
//! comparisons. Run with the command in the README. All inputs are synthetic.
#![cfg(feature = "video")]

use rtp_engine::rtp::{
    RtpPacket,
    video::{H264Packetizer, H264Receiver, Vp8Packetizer, Vp8Receiver, contains_pli},
};
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::net::{SocketAddr, UdpSocket};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

const FRAMES: u32 = 120;
const SEQ: u16 = 65530;
const VIDEO_SSRC: u32 = 5060;
const VIDEO_PT: u8 = 102;

fn output(dir: &Path, program: &str, args: &[&str]) -> Vec<u8> {
    let result = Command::new(program)
        .current_dir(dir)
        .args(args)
        .output()
        .expect("install ffmpeg and ffprobe");
    assert!(
        result.status.success(),
        "{program} failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
    result.stdout
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Format {
    H264,
    Vp8,
}

impl Format {
    fn source(self) -> &'static str {
        match self {
            Self::H264 => "local.mp4",
            Self::Vp8 => "local.ivf",
        }
    }
}

fn media(dir: &Path, format: Format) {
    let mut video = vec![
        "-loglevel",
        "error",
        "-nostdin",
        "-f",
        "lavfi",
        "-i",
        "testsrc2=size=640x360:rate=24:duration=5",
        "-an",
        "-pix_fmt",
        "yuv420p",
    ];
    if format == Format::Vp8 {
        video.extend([
            "-c:v",
            "libvpx",
            "-deadline",
            "realtime",
            "-cpu-used",
            "5",
            "-auto-alt-ref",
            "0",
            "-lag-in-frames",
            "0",
        ]);
    } else if std::env::var_os("RTP_TEST_VIDEOTOOLBOX").is_some() {
        video.extend([
            "-c:v",
            "h264_videotoolbox",
            "-allow_sw",
            "0",
            "-realtime",
            "1",
            "-profile:v",
            "constrained_baseline",
        ]);
    } else {
        video.extend([
            "-c:v",
            "libx264",
            "-profile:v",
            "baseline",
            "-sc_threshold",
            "0",
        ]);
    }
    video.extend([
        "-b:v",
        "650k",
        "-g",
        "24",
        "-bf",
        "0",
        "-threads",
        "1",
        format.source(),
    ]);
    output(dir, "ffmpeg", &video);
    output(
        dir,
        "ffmpeg",
        &[
            "-loglevel",
            "error",
            "-nostdin",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:sample_rate=48000:duration=5",
            "-ac",
            "1",
            "-c:a",
            "libopus",
            "-application",
            "voip",
            "-frame_duration",
            "20",
            "-b:a",
            "32k",
            "local.opus",
        ],
    );
}

fn hashes(dir: &Path, name: &str) -> Vec<String> {
    let bytes = output(
        dir,
        "ffmpeg",
        &[
            "-v", "error", "-xerror", "-nostdin", "-threads", "1", "-i", name, "-map", "0:v:0",
            "-pix_fmt", "yuv420p", "-f", "framemd5", "pipe:1",
        ],
    );
    String::from_utf8(bytes)
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('#'))
        .map(|line| line.rsplit(',').next().unwrap().trim().to_owned())
        .collect()
}

// One socket and clock per media stream. Pin sender after the first packet.
// The probe disables RTCP and uses known payload types and SSRCs.
struct Receiver {
    socket: UdpSocket,
    peer: Option<SocketAddr>,
    base: Option<u32>,
    seq: u16,
    payload_type: u8,
    ssrc: u32,
}
impl Receiver {
    fn new(payload_type: u8, ssrc: u32) -> io::Result<Self> {
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        socket.set_read_timeout(Some(Duration::from_secs(10)))?;
        Ok(Self {
            socket,
            peer: None,
            base: None,
            seq: SEQ,
            payload_type,
            ssrc,
        })
    }
    fn dest(&self) -> io::Result<String> {
        Ok(format!("rtp://{}?pkt_size=1200", self.socket.local_addr()?))
    }
    fn next(&mut self, ticks: u32) -> io::Result<RtpPacket> {
        let mut buf = [0; 2048];
        let (len, from) = self.socket.recv_from(&mut buf)?;
        assert!(from.ip().is_loopback() && len <= 1200);
        assert_eq!(*self.peer.get_or_insert(from), from);
        let p = RtpPacket::parse(&buf[..len]).expect("valid RTP packet");
        let h = &p.header;
        assert_eq!(
            (h.version, h.payload_type, h.ssrc),
            (2, self.payload_type, self.ssrc)
        );
        assert_eq!(
            h.sequence, self.seq,
            "unexpected loss on the loopback socket"
        );
        self.seq = self.seq.wrapping_add(1);
        let base = *self.base.get_or_insert(h.timestamp);
        assert_eq!(h.timestamp.wrapping_sub(base), ticks);
        Ok(p)
    }
}
fn receive_audio(mut rx: Receiver, sizes: String, bytes: Vec<u8>) -> io::Result<()> {
    let (mut count, mut offset) = (0, 0);
    for line in sizes.lines() {
        let Some(length) = line.split(',').next().and_then(|s| s.parse::<usize>().ok()) else {
            continue;
        };
        let p = rx.next(count * 960)?;
        assert_eq!(
            p.payload,
            bytes[offset..offset + length],
            "changed audio packet {count}"
        );
        offset += length;
        count += 1;
    }
    assert!(count >= 250 && offset == bytes.len());
    println!(
        "Opus at 48 kHz. All {count} payloads matched the original ({offset} bytes) with 20 ms timestamp steps."
    );
    Ok(())
}

fn receive_h264(mut rx: Receiver, dir: &Path) -> io::Result<Vec<usize>> {
    let mut normal = BufWriter::new(File::create(dir.join("received.h264"))?);
    let mut recovered = BufWriter::new(File::create(dir.join("recovered.h264"))?);
    let mut reference = H264Receiver::new(VIDEO_PT, VIDEO_SSRC).unwrap();
    let mut loss = H264Receiver::new(VIDEO_PT, VIDEO_SSRC).unwrap();
    let mut tx = H264Packetizer::new(103, 98, 65_530, 600).unwrap();
    let mut reordered = H264Receiver::new(103, 98).unwrap();
    let mut lost = None;
    let mut resumed = None;
    let mut kept = Vec::new();
    let mut packets = 0;
    let mut feedback = 0;
    let clock = Instant::now();
    for frame in 0..FRAMES {
        let mut received = Vec::new();
        let mut repaired = Vec::new();
        loop {
            let p = rx.next(frame * 3750)?;
            let now = clock.elapsed();
            packets += 1;
            received.extend(reference.push(&p, now));
            // Break a fragmented picture in just one copy of the stream.
            if frame >= 10 && lost.is_none() && p.payload[0] & 31 == 28 && p.payload[1] & 0x80 != 0
            {
                lost = Some(frame);
            } else {
                repaired.extend(loss.push(&p, now));
            }
            if p.header.marker {
                break;
            }
        }
        assert_eq!(received.len(), 1);
        let complete = &received[0];
        normal.write_all(&complete.annex_b)?;

        // Exercise our sending path too, at a different MTU and with
        // neighboring packets delivered out of order after the first one.
        let mut outgoing = tx
            .packetize_annex_b(complete.timestamp, &complete.annex_b)
            .unwrap();
        for pair in outgoing[1..].chunks_mut(2) {
            pair.reverse();
        }
        let mut replayed = Vec::new();
        for p in outgoing {
            replayed.extend(reordered.push_rtp(&p.to_bytes(), clock.elapsed()));
        }
        assert_eq!(replayed, received);
        repaired.extend(loss.poll(clock.elapsed()));
        if let Some(pli) = loss.take_pli(33, clock.elapsed()) {
            assert!(contains_pli(&pli, VIDEO_SSRC));
            feedback += 1;
        }
        for f in repaired {
            let index = f.timestamp.wrapping_sub(rx.base.unwrap()) / 3750;
            if lost.is_some_and(|n| index >= n) && resumed.is_none() {
                assert!(f.is_idr);
                resumed = Some(index);
            }
            recovered.write_all(&f.annex_b)?;
            kept.push(index as usize);
        }
    }
    normal.flush()?;
    recovered.flush()?;
    let (d, r) = (
        lost.expect("dropped a fragment"),
        resumed.expect("resumed after IDR"),
    );
    assert!(d < r && r - d <= 24);
    assert_eq!(loss.stats().lost_packets, 1);
    assert!(feedback > 0);
    assert_eq!(kept.len(), (FRAMES - (r - d)) as usize);
    assert_eq!(reordered.stats().lost_packets, 0);
    println!(
        "{FRAMES} H.264 frames over {packets} packets. Repacketization and reordering matched."
    );
    println!(
        "Dropped one fragment at frame {d}. Requested a keyframe and resumed at IDR {r}. All {} retained frames verified against the source timeline.",
        kept.len()
    );
    Ok(kept)
}

#[test]
#[ignore = "requires ffmpeg and ffprobe with libx264 and libopus"]
fn h264_and_opus_loopback() -> io::Result<()> {
    loopback(Format::H264)
}

#[test]
#[ignore = "requires ffmpeg and ffprobe with libvpx and libopus"]
fn vp8_and_opus_loopback() -> io::Result<()> {
    loopback(Format::Vp8)
}

fn loopback(format: Format) -> io::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path();
    media(dir, format);
    let sizes = String::from_utf8(output(
        dir,
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            "a",
            "-show_entries",
            "packet=size",
            "-of",
            "csv=p=0",
            "local.opus",
        ],
    ))
    .unwrap();
    let bytes = output(
        dir,
        "ffmpeg",
        &[
            "-loglevel",
            "error",
            "-nostdin",
            "-i",
            "local.opus",
            "-map",
            "0:a",
            "-c:a",
            "copy",
            "-f",
            "data",
            "pipe:1",
        ],
    );
    let video = Receiver::new(VIDEO_PT, VIDEO_SSRC)?;
    let audio = Receiver::new(111, 5061)?;
    let filters = match format {
        Format::H264 => vec!["-bsf:v", "h264_mp4toannexb"],
        Format::Vp8 => vec![],
    };
    let mut child = Command::new("ffmpeg")
        .current_dir(dir)
        .args([
            "-v",
            "error",
            "-nostdin",
            "-re",
            "-i",
            format.source(),
            "-re",
            "-i",
            "local.opus",
            "-sdp_file",
            "offer.sdp",
            "-map",
            "0:v:0",
            "-c:v",
            "copy",
        ])
        .args(filters)
        .args([
            "-f",
            "rtp",
            "-rtpflags",
            "skip_rtcp",
            "-seq",
            "65530",
            "-ssrc",
            "5060",
            "-payload_type",
            "102",
            &video.dest()?,
            "-map",
            "1:a:0",
            "-c:a",
            "copy",
            "-f",
            "rtp",
            "-rtpflags",
            "skip_rtcp",
            "-seq",
            "65530",
            "-ssrc",
            "5061",
            "-payload_type",
            "111",
            &audio.dest()?,
        ])
        .stdout(Stdio::null())
        .spawn()?;
    let a = thread::spawn(move || receive_audio(audio, sizes, bytes));
    let (kept, normal, recovered) = match format {
        Format::H264 => (receive_h264(video, dir), "received.h264", "recovered.h264"),
        Format::Vp8 => (receive_vp8(video, dir), "received.ivf", "recovered.ivf"),
    };
    let status = child.wait()?;
    a.join().expect("audio receiver failed")?;
    assert!(status.success());
    let source = hashes(dir, format.source());
    assert_eq!(source.len(), FRAMES as usize);
    assert_eq!(hashes(dir, normal), source);
    let expected: Vec<_> = kept?.into_iter().map(|i| source[i].clone()).collect();
    assert_eq!(hashes(dir, recovered), expected);
    println!(
        "All {FRAMES} original and {} recovered decoded frame hashes matched.",
        expected.len()
    );
    Ok(())
}

// IVF is a file wrapper. Only the compressed frame bytes travel in RTP.
// A fresh wrapper lets FFmpeg independently decode the reconstructed frames.
fn write_ivf(dir: &Path, name: &str, source: &[u8], frames: &[(usize, Vec<u8>)]) -> io::Result<()> {
    let mut header = source[..32].to_vec();
    header[24..28].copy_from_slice(&(frames.len() as u32).to_le_bytes());
    let mut writer = BufWriter::new(File::create(dir.join(name))?);
    writer.write_all(&header)?;
    for (index, data) in frames {
        writer.write_all(&(data.len() as u32).to_le_bytes())?;
        writer.write_all(&(*index as u64).to_le_bytes())?;
        writer.write_all(data)?;
    }
    writer.flush()
}

fn receive_vp8(mut rx: Receiver, dir: &Path) -> io::Result<Vec<usize>> {
    let source = std::fs::read(dir.join("local.ivf"))?;
    assert_eq!(&source[8..12], b"VP80");
    let mut reference = Vp8Receiver::new(VIDEO_PT, VIDEO_SSRC).unwrap();
    let mut loss = Vp8Receiver::new(VIDEO_PT, VIDEO_SSRC).unwrap();
    let mut sender = Vp8Packetizer::new(103, 98, 65_530, 600).unwrap();
    let mut reordered = Vp8Receiver::new(103, 98).unwrap();
    let mut normal = Vec::new();
    let mut recovered = Vec::new();
    let mut lost = None;
    let mut resumed = None;
    let mut offset = 32usize;
    let mut packets = 0;
    let clock = Instant::now();
    for frame in 0..FRAMES {
        let mut received = Vec::new();
        let mut repaired = Vec::new();
        loop {
            let p = rx.next(frame * 3750)?;
            packets += 1;
            let now = clock.elapsed();
            received.extend(reference.push(&p, now));
            if frame >= 10 && lost.is_none() && !p.header.marker {
                lost = Some(frame);
            } else {
                repaired.extend(loss.push(&p, now));
            }
            if p.header.marker {
                break;
            }
        }
        assert_eq!(
            received.len(),
            1,
            "VP8 frame {frame}, {:?}",
            reference.stats()
        );
        let complete = &received[0];
        let len = u32::from_le_bytes(source[offset..offset + 4].try_into().unwrap()) as usize;
        offset += 12;
        assert_eq!(complete.data, source[offset..offset + len]);
        offset += len;
        let mut outgoing = sender
            .packetize(complete.timestamp, &complete.data)
            .unwrap();
        for pair in outgoing[1..].chunks_mut(2) {
            pair.reverse();
        }
        let mut replayed = Vec::new();
        for packet in outgoing {
            replayed.extend(reordered.push_rtp(&packet.to_bytes(), clock.elapsed()));
        }
        assert_eq!(replayed.len(), 1);
        let sent = replayed.pop().unwrap();
        assert_eq!(sent.timestamp, complete.timestamp);
        assert_eq!(sent.data, complete.data);
        normal.push((frame as usize, sent.data));
        repaired.extend(loss.poll(clock.elapsed()));
        if let Some(pli) = loss.take_pli(33, clock.elapsed()) {
            assert!(contains_pli(&pli, VIDEO_SSRC));
        }
        for f in repaired {
            let index = f.timestamp.wrapping_sub(rx.base.unwrap()) / 3750;
            if lost.is_some_and(|n| index >= n) && resumed.is_none() {
                assert!(f.is_keyframe);
                resumed = Some(index);
            }
            recovered.push((index as usize, f.data));
        }
    }
    assert_eq!(offset, source.len());
    assert_eq!(loss.stats().lost_packets, 1);
    assert!(loss.stats().plis > 0);
    assert_eq!(reordered.stats().lost_packets, 0);
    let (d, r) = (lost.unwrap(), resumed.unwrap());
    assert!(d < r && r - d <= 24);
    assert_eq!(recovered.len(), (FRAMES - (r - d)) as usize);
    println!(
        "{FRAMES} VP8 pictures over {packets} packets. Dropped a fragment at {d} and resumed on keyframe {r}."
    );
    write_ivf(dir, "received.ivf", &source, &normal)?;
    write_ivf(dir, "recovered.ivf", &source, &recovered)?;
    Ok(recovered.into_iter().map(|(index, _)| index).collect())
}
