use crate::audio_policy::AudioCodec;

pub fn video_codec_name(codec: &str) -> String {
    match codec.to_lowercase().as_str() {
        "hevc" | "h265" => "HEVC".into(),
        "h264" | "avc" => "H.264".into(),
        "av1" => "AV1".into(),
        "vp9" => "VP9".into(),
        "vp8" => "VP8".into(),
        "mpeg2video" => "MPEG-2".into(),
        other => other.to_uppercase(),
    }
}

pub fn audio_codec_name(codec: &str) -> String {
    match AudioCodec::classify(codec) {
        AudioCodec::Other => codec.to_uppercase(),
        known => format!("{} ({})", known.display(), codec.to_uppercase()),
    }
}

pub fn channel_layout(channels: u32) -> String {
    match channels {
        1 => "mono".into(),
        2 => "stereo".into(),
        3 => "2.1".into(),
        6 => "5.1".into(),
        7 => "6.1".into(),
        8 => "7.1".into(),
        n => format!("{n} channels"),
    }
}
