use std::sync::Arc;
use std::time::Duration;

use crate::audio_passthrough::PlatformAudio;
use crate::platform_audio::{PcmOffer, PlatformPcmSink};
use hwmedia::{
    AudioDecoderConfig, Backend, Chunk, ClockOwner, Codec, Direction, Event, Media, PresentTarget,
    PresentedAudioDecoder, PresentedAudioDecoderConfig, SubmitError,
};

pub const PLATFORM_PCM_CODEC: &str = "pcm_s16le";
pub const PLATFORM_ROUTE: &str = "the TV media pipeline";

pub fn offered_audio(backend: &Arc<dyn Backend>) -> Vec<PlatformAudio> {
    backend
        .capabilities()
        .entries
        .iter()
        .filter(|e| {
            e.media == Media::Audio
                && e.direction == Direction::Decode
                && e.output
                    .present
                    .as_ref()
                    .is_some_and(|p| p.clocks.contains(&ClockOwner::Platform))
        })
        .cloned()
        .collect()
}

pub struct PlatformPcm {
    decoder: Box<PresentedAudioDecoder>,
    error: Option<String>,
}

impl PlatformPcm {
    pub fn open(
        backend: &Arc<dyn Backend>,
        sample_rate: u32,
        channels: u16,
    ) -> Result<PlatformPcm, String> {
        Self::open_codec(
            backend,
            Codec::Other(PLATFORM_PCM_CODEC.into()),
            sample_rate,
            channels,
        )
    }

    pub fn open_codec(
        backend: &Arc<dyn Backend>,
        codec: Codec,
        sample_rate: u32,
        channels: u16,
    ) -> Result<PlatformPcm, String> {
        Self::open_stream(backend, codec, sample_rate, channels, false)
    }

    pub fn open_stream(
        backend: &Arc<dyn Backend>,
        codec: Codec,
        sample_rate: u32,
        channels: u16,
        object_audio: bool,
    ) -> Result<PlatformPcm, String> {
        let decoder = backend
            .open_presented_audio_decoder(PresentedAudioDecoderConfig {
                decoder: AudioDecoderConfig {
                    codec,
                    sample_rate,
                    channels,
                    object_audio,
                    ..Default::default()
                },
                target: PresentTarget::Default,
                clock: ClockOwner::Platform,
            })
            .map_err(|e| e.to_string())?;
        Ok(PlatformPcm {
            decoder,
            error: None,
        })
    }

    fn drain_events(&mut self) {
        while let Some(event) = self.decoder.poll() {
            if let Event::Error(e) = event {
                self.error = Some(e.to_string());
            }
        }
    }
}

impl PlatformPcmSink for PlatformPcm {
    fn offer(&mut self, pcm_s16le: &[u8], pts: Duration) -> Result<PcmOffer, String> {
        self.drain_events();
        if let Some(e) = self.error.take() {
            return Err(e);
        }
        let chunk = Chunk::new(pcm_s16le.to_vec(), pts.as_micros() as i64, true);
        match self.decoder.submit(chunk) {
            Ok(()) => {
                self.drain_events();
                Ok(PcmOffer::Taken)
            }
            Err(SubmitError::Full(_)) => {
                self.drain_events();
                Ok(PcmOffer::Busy)
            }
            Err(SubmitError::Failed(e, _)) => Err(e.to_string()),
        }
    }

    fn restart(&mut self) {
        if let Err(e) = self.decoder.reset() {
            self.error = Some(e.to_string());
        }
    }
}

impl Drop for PlatformPcm {
    fn drop(&mut self) {
        self.decoder.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hwmedia::fake::{FakeBackend, Script};
    use hwmedia::{
        Capabilities, CodecCaps, Implementation, OutputModes, PresentCaps, PresentTargetKind,
    };

    fn backend(with_pcm: bool) -> Arc<dyn Backend> {
        let mut caps = Capabilities::empty("fake tv");
        if with_pcm {
            let mut a = CodecCaps::new(
                Media::Audio,
                Direction::Decode,
                Codec::Other(PLATFORM_PCM_CODEC.into()),
                Implementation::Hardware,
            );
            a.max_channels = 6;
            a.max_instances = 1;
            a.output = OutputModes::present_only(PresentCaps {
                targets: vec![PresentTargetKind::Default],
                clocks: vec![ClockOwner::Platform],
            });
            caps.entries.push(a);
        }
        FakeBackend::shared(Script::new(caps))
    }

    #[test]
    fn pcm_blocks_are_taken_by_a_platform_that_offers_pcm() {
        let mut sink = PlatformPcm::open(&backend(true), 48_000, 2).unwrap();
        let taken = sink.offer(&[0u8; 3840], Duration::from_secs(5)).unwrap();
        assert_eq!(taken, PcmOffer::Taken);
    }

    #[test]
    fn a_platform_without_pcm_refuses_with_its_reason_so_the_device_route_is_used() {
        let err = PlatformPcm::open(&backend(false), 48_000, 2).err().unwrap();
        assert!(err.contains(PLATFORM_PCM_CODEC), "{err}");
    }
}
