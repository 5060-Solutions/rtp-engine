//! Optional host-owned PCM processing, independent of any model or backend.
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

/// An in-place mono filter belonging to one direction of one call.
///
/// The device path calls [`Self::process`] on a real-time thread. Do not
/// block, allocate, load models, perform I/O or wait for another thread.
/// Offload expensive work and use an aligned fallback when it is late.
/// Construct the filter before attaching it. Replace or detach it from a
/// control thread, where its destructor can safely stop any workers.
pub trait PcmFilter: Send + 'static {
    /// Process mono signed PCM at the codec's PCM rate. Capture frames
    /// contain 20 ms. Render frames can vary with the peer's packet size.
    /// Silence is supplied during incoming gaps so delayed audio can drain.
    fn process(&mut self, samples: &mut [i16], sample_rate_hz: u32);

    /// Forget pending audio after mute, a gap or a discontinuity. This must
    /// be nonblocking as it is called immediately before the next frame.
    fn reset(&mut self) {}
}

#[derive(Default)]
pub(crate) struct FilterSlot {
    enabled: AtomicBool,
    reset: AtomicBool,
    closed: AtomicBool,
    filter: Mutex<Option<Box<dyn PcmFilter>>>,
}

impl FilterSlot {
    pub(crate) fn replace(&self, next: Option<Box<dyn PcmFilter>>) {
        let mut guard = self
            .filter
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if self.closed.load(Ordering::Acquire) && next.is_some() {
            return;
        }
        self.enabled.store(next.is_some(), Ordering::Release);
        let old = std::mem::replace(&mut *guard, next);
        drop(guard);
        // Shutdown of the old worker cannot delay access to the new one.
        drop(old);
    }

    pub(crate) fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.replace(None);
    }

    pub(crate) fn request_reset(&self) {
        self.reset.store(true, Ordering::Release);
    }

    pub(crate) fn process(&self, pcm: &mut Vec<i16>, rate: u32, silence_samples: usize) {
        if !self.enabled.load(Ordering::Acquire) {
            return;
        }
        // The control thread can swap the filter at any time. Never wait
        // for it, and invalidate delayed audio after a bypassed frame.
        let Ok(mut guard) = self.filter.try_lock() else {
            self.request_reset();
            return;
        };
        if let Some(filter) = guard.as_mut() {
            if self.reset.swap(false, Ordering::AcqRel) {
                filter.reset();
            }
            if pcm.is_empty() {
                // Playout preallocates one frame before calling this method.
                pcm.resize(silence_samples, 0);
            }
            filter.process(pcm, rate);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Previous(i16);
    impl PcmFilter for Previous {
        fn process(&mut self, pcm: &mut [i16], rate: u32) {
            assert_eq!(rate, 16_000);
            let prior = std::mem::replace(&mut self.0, pcm[0]);
            pcm.fill(prior);
        }
        fn reset(&mut self) {
            self.0 = 0;
        }
    }

    #[test]
    fn bypass_does_not_add_silence_and_reset_forgets_delayed_input() {
        let slot = FilterSlot::default();
        let mut pcm = Vec::with_capacity(320);
        slot.process(&mut pcm, 16_000, 320);
        assert_eq!(pcm, [] as [i16; 0]);
        slot.replace(Some(Box::<Previous>::default()));
        pcm.resize(320, 72);
        slot.process(&mut pcm, 16_000, 320);
        assert_eq!(pcm, [0; 320]);
        pcm.clear();
        slot.process(&mut pcm, 16_000, 320);
        assert_eq!(pcm, [72; 320]);
        slot.process(&mut pcm, 16_000, 320);
        slot.request_reset();
        slot.process(&mut pcm, 16_000, 320);
        assert_eq!(pcm, [0; 320]);
        slot.replace(None);
        pcm.fill(-140);
        slot.process(&mut pcm, 16_000, 320);
        assert_eq!(pcm, [-140; 320]);
    }

    #[test]
    fn a_stopped_session_cannot_restart_workers() {
        let slot = FilterSlot::default();
        slot.replace(Some(Box::new(Previous(4))));
        slot.close();
        slot.replace(Some(Box::new(Previous(5))));
        assert!(slot.filter.lock().unwrap().is_none());
        let mut pcm = vec![17; 320];
        slot.process(&mut pcm, 16_000, 320);
        assert_eq!(pcm, [17; 320]);
    }

    #[test]
    fn a_busy_control_thread_cannot_block_audio_or_replay_old_speech() {
        let slot = FilterSlot::default();
        slot.replace(Some(Box::new(Previous(3000))));
        let mut pcm = vec![77; 320];
        let guard = slot.filter.lock().unwrap();
        slot.process(&mut pcm, 16_000, 320);
        assert_eq!(pcm, [77; 320]);
        drop(guard);
        slot.process(&mut pcm, 16_000, 320);
        assert_eq!(pcm, [0; 320]);
    }
}
