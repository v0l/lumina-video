use std::time::Duration;

use crate::audio::AudioHandle;

pub const NO_AUDIO_DECODER: &str = "this build has no audio decoder for streams";

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
type Pipe = crate::frame_queue::AudioThread;

pub fn set_null_audio(on: bool) {
    #[cfg(any(
        target_os = "macos",
        target_os = "android",
        target_os = "windows",
        all(target_os = "linux", feature = "device-audio")
    ))]
    crate::audio_output::set_null_output(on);
    #[cfg(not(any(
        target_os = "macos",
        target_os = "android",
        target_os = "windows",
        all(target_os = "linux", feature = "device-audio")
    )))]
    let _ = on;
}

pub struct AudioOnly {
    #[cfg(all(
        ffmpeg_backend,
        any(
            all(target_os = "linux", feature = "device-audio"),
            target_os = "macos",
            target_os = "windows"
        )
    ))]
    pipe: Pipe,
    handle: AudioHandle,
    paused: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioOnlyReading {
    pub frames: u64,
    pub rms: f32,
    pub peak: f32,
}

impl AudioOnly {
    pub fn open(url: &str, volume: u32, muted: bool) -> Result<AudioOnly, String> {
        #[cfg(all(
            ffmpeg_backend,
            any(
                all(target_os = "linux", feature = "device-audio"),
                target_os = "macos",
                target_os = "windows"
            )
        ))]
        {
            let pipe = Pipe::new(url, None, None).ok_or(NO_AUDIO_DECODER)?;
            let handle = pipe.handle();
            handle.set_volume(volume.min(100));
            handle.set_muted(muted);
            handle.start_playback_epoch();
            pipe.play();
            Ok(AudioOnly {
                pipe,
                handle,
                paused: false,
            })
        }
        #[cfg(not(all(
            ffmpeg_backend,
            any(
                all(target_os = "linux", feature = "device-audio"),
                target_os = "macos",
                target_os = "windows"
            )
        )))]
        {
            let _ = (url, volume, muted);
            Err(NO_AUDIO_DECODER.to_string())
        }
    }

    pub fn handle(&self) -> &AudioHandle {
        &self.handle
    }

    pub fn reading(&self) -> AudioOnlyReading {
        let m = self.handle.meter();
        AudioOnlyReading {
            frames: m.frames,
            rms: m.rms,
            peak: m.peak,
        }
    }

    pub fn set_volume(&self, percent: u32) {
        self.handle.set_volume(percent.min(100));
    }

    pub fn set_muted(&self, muted: bool) {
        self.handle.set_muted(muted);
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn toggle_pause(&mut self) {
        self.paused = !self.paused;
        #[cfg(all(
            ffmpeg_backend,
            any(
                all(target_os = "linux", feature = "device-audio"),
                target_os = "macos",
                target_os = "windows"
            )
        ))]
        if self.paused {
            self.pipe.pause();
        } else {
            self.pipe.play();
        }
    }

    pub fn position(&self) -> Duration {
        self.handle.position()
    }

    pub fn is_finished(&self) -> bool {
        self.handle.status().ended
    }
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
pub(crate) struct Pictureless {
    metadata: crate::video::VideoMetadata,
    origin: Option<Duration>,
    media: crate::media_info::MediaInfoHandle,
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
impl Pictureless {
    pub(crate) fn probe(
        url: &str,
        cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> Option<Pictureless> {
        use crate::media_backend::{DemuxerProvider, StreamKind};
        let demuxer = crate::ffmpeg_media::FfmpegDemuxerProvider
            .open_adaptive(url, cancel)
            .ok()?;
        let info = demuxer.info();
        if info.best(StreamKind::Video).is_some() {
            return None;
        }
        let audio = info.best(StreamKind::Audio)?;
        let media = crate::media_info::MediaInfoHandle::new();
        let (live, seek_refused) = (demuxer.is_live(), !demuxer.can_seek());
        media.update(|m| {
            m.live = live;
            m.seek_refused = seek_refused;
        });
        tracing::info!(
            "no picture in this source, playing audio only: {} {:?}, live {live}",
            audio.codec,
            info.duration
        );
        Some(Pictureless {
            metadata: crate::video::VideoMetadata {
                width: 0,
                height: 0,
                duration: info.duration,
                frame_rate: 0.0,
                codec: audio.codec.clone(),
                pixel_aspect_ratio: 1.0,
                start_time: None,
            },
            origin: Some(info.origin()),
            media,
        })
    }
}

#[cfg(all(
    ffmpeg_backend,
    any(
        all(target_os = "linux", feature = "device-audio"),
        target_os = "macos",
        target_os = "windows"
    )
))]
impl crate::video::VideoDecoderBackend for Pictureless {
    fn open(url: &str) -> Result<Self, crate::video::VideoError> {
        Self::probe(url, Default::default()).ok_or_else(|| {
            crate::video::VideoError::OpenFailed("not an audio only source".to_string())
        })
    }

    fn decode_next(
        &mut self,
    ) -> Result<Option<crate::video::VideoFrame>, crate::video::VideoError> {
        std::thread::sleep(Duration::from_millis(10));
        Ok(None)
    }

    fn seek(&mut self, _position: Duration) -> Result<(), crate::video::VideoError> {
        Ok(())
    }

    fn metadata(&self) -> &crate::video::VideoMetadata {
        &self.metadata
    }

    fn media_info(&self) -> Option<crate::media_info::MediaInfoHandle> {
        Some(self.media.clone())
    }

    fn timeline_origin(&self) -> Option<Duration> {
        self.origin
    }

    fn is_pictureless(&self) -> bool {
        true
    }
}

pub fn codec_id(tag: &str) -> String {
    let t = tag.to_lowercase();
    if t.contains("layer 2") || t.contains("mp2") {
        "mp2".into()
    } else if t.contains("layer 3") || t.contains("mp3") {
        "mp3".into()
    } else if t.contains("aac") {
        "aac".into()
    } else if t.contains("ac-3") || t.contains("ac3") {
        "ac3".into()
    } else {
        t
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_codec_names_map_to_short_ids() {
        assert_eq!(codec_id("mp2"), "mp2");
        assert_eq!(codec_id("MPEG-1 Layer 2 (MP2)"), "mp2");
        assert_eq!(codec_id("aac"), "aac");
        assert_eq!(codec_id("ac3"), "ac3");
        assert_eq!(codec_id("mp3float"), "mp3");
    }
}
