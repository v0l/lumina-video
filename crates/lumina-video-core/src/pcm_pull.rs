use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use parking_lot::Mutex;

use crate::audio::AudioHandle;
use crate::audio_pump::OutputPump;
use crate::audio_ring_buffer::RingBufferConsumer;

pub const CHANNELS: u16 = 2;

struct Source {
    pump: OutputPump,
    handle: AudioHandle,
    playing: Arc<AtomicBool>,
}

#[derive(Clone)]
pub struct PcmPull {
    rate: u32,
    source: Arc<Mutex<Option<Source>>>,
}

impl PcmPull {
    pub fn new(rate: u32) -> Self {
        Self {
            rate,
            source: Arc::default(),
        }
    }

    pub fn rate(&self) -> u32 {
        self.rate
    }

    pub fn fill(&self, out: &mut [f32]) {
        let mut source = self.source.lock();
        let Some(source) = source.as_mut() else {
            out.fill(0.0);
            return;
        };
        let flushes = source.handle.flushes_applied();
        source
            .pump
            .fill_with(out, source.playing.load(Ordering::Acquire), |v| v);
        if let Some(tap) = source.handle.played_tap() {
            tap(out, source.handle.flushes_applied() - flushes);
        }
    }

    pub(crate) fn connect(&self, consumer: RingBufferConsumer, handle: AudioHandle) -> PullOutput {
        let playing = Arc::new(AtomicBool::new(false));
        *self.source.lock() = Some(Source {
            pump: OutputPump::new(consumer, handle.clone(), usize::from(CHANNELS)),
            handle,
            playing: playing.clone(),
        });
        PullOutput {
            source: self.source.clone(),
            playing,
        }
    }
}

pub(crate) struct PullOutput {
    source: Arc<Mutex<Option<Source>>>,
    playing: Arc<AtomicBool>,
}

impl PullOutput {
    pub(crate) fn set_playing(&self, playing: bool) {
        self.playing.store(playing, Ordering::Release);
    }
}

impl Drop for PullOutput {
    fn drop(&mut self) {
        let mut source = self.source.lock();
        if source
            .as_ref()
            .is_some_and(|s| Arc::ptr_eq(&s.playing, &self.playing))
        {
            *source = None;
        }
    }
}
