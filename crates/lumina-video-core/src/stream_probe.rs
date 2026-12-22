use std::time::Duration;

pub use crate::playback_plan::FieldOrder;

#[derive(Debug, Clone, Default)]
pub struct StreamFacts {
    pub colour: Option<crate::colour::ColourInfo>,
    pub field_order: FieldOrder,
    pub dolby_vision_rpu: Option<Vec<u8>>,
    pub scan: Option<crate::stream_scan::StreamFacts>,
    pub pmt_audio: Vec<crate::audio_desc::PmtAudio>,
    pub unread: Option<String>,
}

impl StreamFacts {
    pub fn interlace(&self) -> Option<crate::stream_scan::Interlace> {
        use crate::stream_scan::Interlace;
        match self.field_order {
            FieldOrder::Unknown => None,
            FieldOrder::Progressive => Some(Interlace::None),
            FieldOrder::TopFirst => Some(Interlace::TopFirst),
            FieldOrder::BottomFirst => Some(Interlace::BottomFirst),
        }
    }
}

#[cfg(all(
    ffmpeg_backend,
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]
pub fn probe(url: &str, timeout: Duration) -> StreamFacts {
    let p = crate::ffmpeg_media::probe_stream(url, timeout);
    StreamFacts {
        colour: p.colour,
        field_order: p.field_order,
        dolby_vision_rpu: p.dolby_vision_rpu,
        scan: p.scan,
        pmt_audio: p.pmt_audio,
        unread: None,
    }
}

#[cfg(not(all(
    ffmpeg_backend,
    any(target_os = "linux", target_os = "macos", target_os = "windows")
)))]
pub fn probe(url: &str, timeout: Duration) -> StreamFacts {
    let _ = (url, timeout);
    StreamFacts {
        unread: Some("this platform's decoder reports colour and field order itself".into()),
        ..StreamFacts::default()
    }
}
