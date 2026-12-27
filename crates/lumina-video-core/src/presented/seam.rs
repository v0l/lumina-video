use crate::annexb::{headers_of, AnnexB, NalCodec};
use crate::colour::{ColourInfo, DolbyVisionInfo, Matrix, Primaries, Range, Transfer};
use crate::dolby_vision_route::{convert_access_unit_to_81, DolbyVisionRoute};
use crate::media_backend::{ticks_to_us, Packet, StreamInfo};
use hwmedia::{Chunk, Codec, SideData, VideoDecoderConfig};

pub fn hw_colour(info: &ColourInfo) -> (hwmedia::ColorSpace, Option<hwmedia::HdrMetadata>) {
    let color = hwmedia::ColorSpace {
        primaries: match info.primaries {
            Primaries::Bt709 => hwmedia::Primaries::Bt709,
            Primaries::Bt2020 => hwmedia::Primaries::Bt2020,
            Primaries::DisplayP3 => hwmedia::Primaries::DisplayP3,
            _ => hwmedia::Primaries::Unspecified,
        },
        transfer: match info.transfer {
            Transfer::Pq => hwmedia::Transfer::Pq,
            Transfer::Hlg => hwmedia::Transfer::Hlg,
            Transfer::Bt709 => hwmedia::Transfer::Bt709,
            Transfer::Srgb => hwmedia::Transfer::Srgb,
            _ => hwmedia::Transfer::Unspecified,
        },
        matrix: match info.matrix {
            Matrix::Bt709 => hwmedia::Matrix::Bt709,
            Matrix::Bt601 => hwmedia::Matrix::Bt601,
            Matrix::Bt2020NonConstant | Matrix::Bt2020Constant => hwmedia::Matrix::Bt2020,
            Matrix::Identity => hwmedia::Matrix::Identity,
            _ => hwmedia::Matrix::Unspecified,
        },
        range: match info.range {
            Range::Limited => hwmedia::Range::Limited,
            Range::Full => hwmedia::Range::Full,
            Range::Unspecified => hwmedia::Range::Unspecified,
        },
    };
    let hdr = matches!(
        color.transfer,
        hwmedia::Transfer::Pq | hwmedia::Transfer::Hlg
    )
    .then(|| hwmedia::HdrMetadata {
        mastering: info.mastering.as_ref().map(|m| hwmedia::MasteringDisplay {
            red: [m.red.0, m.red.1],
            green: [m.green.0, m.green.1],
            blue: [m.blue.0, m.blue.1],
            white: [m.white.0, m.white.1],
            max_luminance: m.max_nits,
            min_luminance: m.min_nits,
        }),
        max_content_light_level: info.content_light.as_ref().map(|c| u32::from(c.max_cll)),
        max_frame_average_light_level: info.content_light.as_ref().map(|c| u32::from(c.max_fall)),
    });
    (color, hdr)
}

pub fn hw_codec(name: &str) -> Codec {
    match name.to_ascii_lowercase().as_str() {
        "h264" | "avc" | "avc1" => Codec::H264,
        "hevc" | "h265" => Codec::Hevc,
        "av1" => Codec::Av1,
        "vp9" => Codec::Vp9,
        "vp8" => Codec::Vp8,
        "aac" => Codec::Aac,
        "opus" => Codec::Opus,
        "mp3" => Codec::Mp3,
        "flac" => Codec::Flac,
        "alac" => Codec::Alac,
        other => Codec::Other(other.to_string()),
    }
}

pub fn packet_pts_us(packet: &Packet, time_base: (i32, i32), origin_us: i64) -> Option<i64> {
    packet
        .pts
        .or(packet.dts)
        .and_then(|t| ticks_to_us(t, time_base))
        .map(|us| us - origin_us)
}

pub struct VideoSeam {
    stream: usize,
    time_base: (i32, i32),
    origin_us: i64,
    annex_b: Option<AnnexB>,
    config: VideoDecoderConfig,
    dolby_vision: Option<DolbyVisionRoute>,
}

pub fn hw_dolby_vision(info: &DolbyVisionInfo) -> hwmedia::DolbyVision {
    hwmedia::DolbyVision {
        profile: info.profile.number(),
        level: info.level,
        enhancement_layer: info.el_present,
        base_compatibility: info.bl_compatibility_id,
    }
}

pub fn dolby_vision_route(video: &StreamInfo) -> Option<DolbyVisionRoute> {
    crate::ffmpeg_media::stream_colour(video)
        .and_then(|c| c.dolby_vision)
        .map(DolbyVisionRoute::plan)
}

pub fn dolby_vision_option(
    backend: &std::sync::Arc<dyn hwmedia::Backend>,
    video: &StreamInfo,
) -> Option<crate::playback_plan::PlanOption> {
    dolby_vision_route(video).map(|r| dolby_vision_row(backend, &hw_codec(&video.codec), r))
}

pub fn dolby_vision_row(
    backend: &std::sync::Arc<dyn hwmedia::Backend>,
    codec: &Codec,
    route: DolbyVisionRoute,
) -> crate::playback_plan::PlanOption {
    use crate::playback_plan::{OptionState, PlanOption};
    let caps = backend.capabilities();
    let entries = caps.find(hwmedia::Media::Video, hwmedia::Direction::Decode, codec);
    let listed = entries
        .iter()
        .any(|e| e.hdr.contains(&hwmedia::HdrFormat::DolbyVision));
    let (state, reason) = if listed {
        (OptionState::Chosen, route.label())
    } else {
        let why = entries
            .iter()
            .find_map(|e| e.unverified.clone())
            .unwrap_or_else(|| "the TV does not list Dolby Vision".into());
        (
            OptionState::Refused,
            format!("{why}; the base layer plays without it"),
        )
    };
    PlanOption {
        stage: "dolby vision".into(),
        name: route.sent().label(),
        state,
        reason,
        cost: None,
    }
}

impl VideoSeam {
    pub fn new(video: &StreamInfo, origin: std::time::Duration) -> VideoSeam {
        let kind = NalCodec::of(&video.codec);
        let headers = kind.and_then(|k| headers_of(k, &video.extradata));
        let format = crate::ffmpeg_media::video_format(video).unwrap_or_default();
        let sets = headers.as_ref().map(|h| h.sets.clone()).unwrap_or_default();
        let (color, hdr) = crate::ffmpeg_media::stream_colour(video)
            .map(|c| hw_colour(&c))
            .unwrap_or_default();
        let dolby_vision = dolby_vision_route(video);
        VideoSeam {
            stream: video.index,
            time_base: video.time_base,
            origin_us: origin.as_micros() as i64,
            annex_b: kind.map(|k| AnnexB::new(k, headers.as_ref())),
            dolby_vision,
            config: VideoDecoderConfig {
                codec: hw_codec(&video.codec),
                width: video.width,
                height: video.height,
                bit_depth: format.bit_depth.or(video.bit_depth).unwrap_or(8),
                color,
                hdr,
                dolby_vision: dolby_vision.map(|r| hw_dolby_vision(&r.sent())),
                side_data: if sets.is_empty() {
                    Vec::new()
                } else {
                    vec![SideData::ParameterSets(sets)]
                },
                ..Default::default()
            },
        }
    }

    pub fn stream(&self) -> usize {
        self.stream
    }

    pub fn config(&self) -> &VideoDecoderConfig {
        &self.config
    }

    pub fn chunk(&self, packet: &Packet) -> Result<Option<Chunk>, String> {
        if packet.stream != self.stream {
            return Ok(None);
        }
        let Some(pts_us) = packet_pts_us(packet, self.time_base, self.origin_us) else {
            return Ok(None);
        };
        let (data, key) = match &self.annex_b {
            Some(a) => a.access_unit(packet.bytes(), packet.keyframe)?,
            None => (packet.bytes().to_vec(), packet.keyframe),
        };
        let data = match self.dolby_vision {
            Some(DolbyVisionRoute::ConvertTo81(_)) => convert_access_unit_to_81(&data)?,
            _ => data,
        };
        Ok(Some(Chunk::new(data, pts_us, key)))
    }

    pub fn dolby_vision(&self) -> Option<DolbyVisionRoute> {
        self.dolby_vision
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::colour::{ContentLight, MasteringDisplay};

    fn hdr10() -> ColourInfo {
        ColourInfo {
            primaries: Primaries::Bt2020,
            transfer: Transfer::Pq,
            matrix: Matrix::Bt2020NonConstant,
            range: Range::Limited,
            bit_depth: 10,
            mastering: Some(MasteringDisplay {
                red: (0.708, 0.292),
                green: (0.170, 0.797),
                blue: (0.131, 0.046),
                white: (0.3127, 0.3290),
                max_nits: 1000.0,
                min_nits: 0.005,
            }),
            content_light: Some(ContentLight {
                max_cll: 1000,
                max_fall: 400,
            }),
            ..ColourInfo::default()
        }
    }

    #[test]
    fn an_hdr10_stream_hands_the_platform_its_colour_and_mastering_metadata() {
        let (color, hdr) = hw_colour(&hdr10());
        assert_eq!(color.transfer, hwmedia::Transfer::Pq);
        assert_eq!(color.primaries, hwmedia::Primaries::Bt2020);
        assert_eq!(color.matrix, hwmedia::Matrix::Bt2020);
        let hdr = hdr.expect("pq is hdr");
        assert_eq!(hdr.max_content_light_level, Some(1000));
        assert_eq!(hdr.max_frame_average_light_level, Some(400));
        let m = hdr.mastering.expect("mastering display");
        assert_eq!((m.max_luminance, m.green), (1000.0, [0.170, 0.797]));
    }

    #[test]
    fn an_hlg_stream_is_hdr_without_mastering_data() {
        let info = ColourInfo {
            primaries: Primaries::Bt2020,
            transfer: Transfer::Hlg,
            ..ColourInfo::default()
        };
        let (color, hdr) = hw_colour(&info);
        assert_eq!(color.transfer, hwmedia::Transfer::Hlg);
        assert_eq!(hdr, Some(hwmedia::HdrMetadata::default()));
    }

    #[test]
    fn an_sdr_stream_carries_no_hdr_metadata() {
        let info = ColourInfo {
            primaries: Primaries::Bt709,
            transfer: Transfer::Bt709,
            matrix: Matrix::Bt709,
            ..ColourInfo::default()
        };
        let (color, hdr) = hw_colour(&info);
        assert_eq!(color.transfer, hwmedia::Transfer::Bt709);
        assert_eq!(hdr, None);
    }

    fn dv(profile: crate::colour::DolbyVisionProfile, el: bool, compat: u8) -> DolbyVisionInfo {
        DolbyVisionInfo {
            profile,
            level: 6,
            rpu_present: true,
            el_present: el,
            bl_present: true,
            bl_compatibility_id: compat,
            inferred: false,
        }
    }

    fn tv(dolby_vision: bool, unverified: Option<&str>) -> std::sync::Arc<dyn hwmedia::Backend> {
        let mut caps = hwmedia::Capabilities::empty("tv");
        let mut e = hwmedia::CodecCaps::new(
            hwmedia::Media::Video,
            hwmedia::Direction::Decode,
            Codec::Hevc,
            hwmedia::Implementation::Hardware,
        );
        if dolby_vision {
            e.hdr = vec![hwmedia::HdrFormat::Hdr10, hwmedia::HdrFormat::DolbyVision];
        }
        e.unverified = unverified.map(str::to_string);
        caps.entries.push(e);
        hwmedia::fake::FakeBackend::shared(hwmedia::fake::Script::new(caps))
    }

    #[test]
    fn every_dolby_vision_profile_reaches_the_tv_as_what_it_can_show_or_is_refused_with_a_reason() {
        use crate::colour::DolbyVisionProfile as P;
        use crate::playback_plan::OptionState;
        let cases = [
            (dv(P::P5, false, 0), 5, "single"),
            (dv(P::P7, true, 6), 8, "single"),
            (dv(P::P8, false, 1), 8, "single"),
            (dv(P::P8, false, 4), 8, "single"),
        ];
        for (info, profile, track) in cases {
            let route = DolbyVisionRoute::plan(info);
            let sent = hw_dolby_vision(&route.sent());
            assert_eq!(
                (sent.profile, sent.track_type()),
                (profile, track),
                "{info:?}"
            );
            let row = dolby_vision_row(&tv(true, None), &Codec::Hevc, route);
            assert_eq!(row.state, OptionState::Chosen, "{row:?}");
            assert!(
                row.name
                    .starts_with(&format!("Dolby Vision profile {profile}")),
                "{row:?}"
            );
            let row = dolby_vision_row(&tv(false, None), &Codec::Hevc, route);
            assert_eq!(row.state, OptionState::Refused);
            assert!(row.reason.contains("does not list Dolby Vision"), "{row:?}");
            let row = dolby_vision_row(
                &tv(false, Some("not read: no luna-send")),
                &Codec::Hevc,
                route,
            );
            assert!(row.reason.contains("no luna-send"), "{row:?}");
        }
        let p7 = dolby_vision_row(
            &tv(true, None),
            &Codec::Hevc,
            DolbyVisionRoute::plan(dv(P::P7, true, 6)),
        );
        assert!(p7.reason.contains("enhancement layer dropped"), "{p7:?}");
    }

    #[test]
    fn a_stream_with_no_container_size_reaches_the_decoder_with_the_size_from_its_parameter_set() {
        let mut extradata = vec![0, 0, 0, 1];
        extradata.extend_from_slice(&[
            0x67, 0x64, 0x00, 0x29, 0xac, 0xd9, 0x40, 0x78, 0x02, 0x27, 0xe5, 0xff, 0xc2, 0x68,
            0xc2, 0x68, 0x84, 0x00, 0x00, 0x03, 0x00, 0x04, 0x00, 0x00, 0x03, 0x00, 0x78, 0x3c,
            0x60, 0xc6, 0x58,
        ]);
        let unsized_stream = StreamInfo {
            index: 0,
            kind: crate::media_backend::StreamKind::Video,
            codec: "h264".into(),
            extradata,
            native: Default::default(),
            profile: None,
            bit_depth: Some(8),
            language: None,
            title: None,
            default: true,
            forced: false,
            hearing_impaired: false,
            bitmap_subtitle: false,
            width: 0,
            height: 0,
            frame_rate: Some(15.0),
            pixel_aspect_ratio: None,
            channels: 0,
            sample_rate: 0,
            bit_rate: 0,
            time_base: (1, 90_000),
            start_time: None,
        };
        let read = unsized_stream
            .clone()
            .with_picture_size_from_parameter_sets();
        assert_eq!((read.width, read.height), (1920, 1080));
        let seam = VideoSeam::new(&read, std::time::Duration::ZERO);
        assert_eq!((seam.config().width, seam.config().height), (1920, 1080));

        let mut sized = unsized_stream.clone();
        sized.width = 1280;
        sized.height = 720;
        let kept = sized.with_picture_size_from_parameter_sets();
        assert_eq!(
            (kept.width, kept.height),
            (1280, 720),
            "a size the container gives is kept"
        );

        let mut bare = unsized_stream;
        bare.extradata.clear();
        let none = bare.with_picture_size_from_parameter_sets();
        assert_eq!((none.width, none.height), (0, 0));
    }
}
