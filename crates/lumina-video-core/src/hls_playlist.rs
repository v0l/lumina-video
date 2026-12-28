use std::collections::HashMap;
use std::time::Duration;

use m3u8_rs::{AlternativeMediaType, KeyMethod};

const MAX_SECONDS: u64 = u32::MAX as u64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Init {
    pub uri: String,
    pub range: Option<(u64, u64)>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Segment {
    pub sequence: u64,
    pub period: u64,
    pub uri: String,
    pub range: Option<(u64, u64)>,
    pub init: Option<Init>,
    pub duration: Duration,
    pub discontinuity: bool,
    pub key: Option<SegmentKey>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentKey {
    pub method: String,
    pub uri: String,
    pub iv: Option<[u8; 16]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaPlaylist {
    pub target: Duration,
    pub segments: Vec<Segment>,
    pub ended: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VariantEntry {
    pub uri: String,
    pub bandwidth: u64,
    pub codecs: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub audio_group: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rendition {
    pub uri: String,
    pub group: String,
    pub name: String,
    pub language: Option<String>,
    pub default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MasterPlaylist {
    pub variants: Vec<VariantEntry>,
    pub audio: Vec<Rendition>,
}

impl MasterPlaylist {
    pub fn audio_renditions(&self, variant: Option<&str>) -> Vec<Rendition> {
        let group = self
            .variants
            .iter()
            .filter(|v| v.audio_group.is_some() && variant.is_none_or(|uri| v.uri == uri))
            .max_by_key(|v| v.bandwidth)
            .and_then(|v| v.audio_group.as_deref());
        self.audio
            .iter()
            .filter(|r| Some(r.group.as_str()) == group)
            .cloned()
            .collect()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    Media(MediaPlaylist),
    Master(MasterPlaylist),
}

pub fn parse(base_url: &str, body: &[u8]) -> Result<Playlist, String> {
    let mut terminated = body.to_vec();
    if terminated.last() != Some(&b'\n') {
        terminated.push(b'\n');
    }
    let base = url::Url::parse(base_url).ok();
    let resolve = |raw: &str| -> String {
        base.as_ref()
            .and_then(|b| b.join(raw.trim()).ok())
            .map(String::from)
            .unwrap_or_else(|| raw.trim().to_string())
    };
    match m3u8_rs::parse_playlist_res(&terminated) {
        Ok(m3u8_rs::Playlist::MasterPlaylist(master)) => Ok(Playlist::Master(MasterPlaylist {
            variants: master
                .variants
                .iter()
                .filter(|v| !v.is_i_frame)
                .map(|v| VariantEntry {
                    uri: resolve(&v.uri),
                    bandwidth: v.bandwidth,
                    codecs: v.codecs.clone(),
                    width: v
                        .resolution
                        .map(|r| r.width.min(u64::from(u32::MAX)) as u32),
                    height: v
                        .resolution
                        .map(|r| r.height.min(u64::from(u32::MAX)) as u32),
                    audio_group: v.audio.clone(),
                })
                .collect(),
            audio: master
                .alternatives
                .iter()
                .filter(|a| a.media_type == AlternativeMediaType::Audio)
                .filter_map(|a| {
                    Some(Rendition {
                        uri: resolve(a.uri.as_deref()?),
                        group: a.group_id.clone(),
                        name: a.name.clone(),
                        language: a.language.clone(),
                        default: a.default,
                    })
                })
                .collect(),
        })),
        Ok(m3u8_rs::Playlist::MediaPlaylist(media)) => {
            Ok(Playlist::Media(media_playlist(media, resolve)))
        }
        Err(_) => Err("not an HLS playlist".to_string()),
    }
}

fn initialisation_vector(text: &str) -> Option<[u8; 16]> {
    let hex = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))?;
    u128::from_str_radix(hex, 16).ok().map(u128::to_be_bytes)
}

fn media_playlist(
    media: m3u8_rs::MediaPlaylist,
    resolve: impl Fn(&str) -> String,
) -> MediaPlaylist {
    let mut init = None;
    let mut key = None;
    let mut period = media.discontinuity_sequence;
    let mut next_offsets: HashMap<String, u64> = HashMap::new();
    let mut segments = Vec::with_capacity(media.segments.len());
    let first = media
        .media_sequence
        .min(u64::MAX - media.segments.len() as u64);
    for (sequence, segment) in (0u64..)
        .map(|i| first.saturating_add(i))
        .zip(media.segments)
    {
        if let Some(map) = segment.map {
            init = Some(Init {
                uri: resolve(&map.uri),
                range: map.byte_range.map(|r| (r.offset.unwrap_or(0), r.length)),
            });
        }
        if let Some(tag) = segment.key {
            let method = match tag.method {
                KeyMethod::None => None,
                KeyMethod::AES128 => Some("AES-128".to_string()),
                KeyMethod::SampleAES => Some("SAMPLE-AES".to_string()),
                KeyMethod::Other(other) => Some(other),
            };
            key = method.map(|method| SegmentKey {
                method,
                uri: tag.uri.as_deref().map_or_else(String::new, &resolve),
                iv: tag.iv.as_deref().and_then(initialisation_vector),
            });
        }
        if segment.discontinuity {
            period += 1;
        }
        let uri = resolve(&segment.uri);
        let range = segment.byte_range.and_then(|r| {
            let offset = r.offset.or_else(|| next_offsets.get(&uri).copied())?;
            next_offsets.insert(uri.clone(), offset.saturating_add(r.length));
            Some((offset, r.length))
        });
        segments.push(Segment {
            sequence,
            period,
            uri,
            range,
            init: init.clone(),
            duration: Duration::try_from_secs_f32(segment.duration)
                .unwrap_or_default()
                .min(Duration::from_secs(MAX_SECONDS)),
            discontinuity: segment.discontinuity,
            key: key.clone(),
        });
    }
    MediaPlaylist {
        target: Duration::from_secs(media.target_duration.clamp(1, MAX_SECONDS)),
        segments,
        ended: media.end_list,
    }
}
