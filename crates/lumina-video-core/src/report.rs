use std::sync::Arc;

use serde_json::{json, Value};

use crate::audio_passthrough::AudioOutputCaps;
use crate::audio_policy::OutputPreference;
use crate::capabilities::GpuSelection;

#[derive(Clone)]
pub struct RefreshPolicy(pub Arc<dyn Fn(f32, u32) -> Vec<u32> + Send + Sync>);

impl std::fmt::Debug for RefreshPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RefreshPolicy")
    }
}

#[derive(Debug, Clone, Default)]
pub struct ProbeOptions {
    pub selection: GpuSelection,
    pub preference: OutputPreference,
    pub preferred_language: Option<String>,
    pub drm_dir: Option<std::path::PathBuf>,
    pub asound_dir: Option<std::path::PathBuf>,
    pub audio_history: Option<std::path::PathBuf>,
    pub refresh_for: Option<RefreshPolicy>,
    pub sink_max_channels: Option<u32>,
    pub player_output: AudioOutputCaps,
    #[cfg(not(target_arch = "wasm32"))]
    pub bitstream: Option<crate::audio_passthrough::BitstreamOutput>,
    pub start_secs: f64,
    pub variant_height: Option<u32>,
    pub output_size: Option<(u32, u32)>,
    pub field_route: Option<crate::gpu_video::FieldRoute>,
    pub null_audio_frames: Option<u32>,
    pub decoder_override: Option<crate::playback_plan::DecoderOverride>,
    pub subtitles: Option<SubtitleChoice>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubtitleChoice {
    Embedded(u32),
    External(String),
}

impl From<&str> for SubtitleChoice {
    fn from(value: &str) -> SubtitleChoice {
        match value.parse() {
            Ok(index) => SubtitleChoice::Embedded(index),
            Err(_) => SubtitleChoice::External(value.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct CheckOptions {
    pub probe: ProbeOptions,
    pub seconds: f64,
    pub null_audio: bool,
    pub software: bool,
    pub hardware: bool,
    pub pause_for: Option<f64>,
    pub prepared: bool,
    pub switch_audio: Option<AudioSwitch>,
    pub rewind_after: Option<f64>,
    pub rewind_to: Option<f64>,
    pub speed: Option<f32>,
}

pub struct Report {
    pub json: Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct AudioSwitch {
    pub after_secs: f64,
    pub track: Option<i64>,
}

impl Report {
    pub fn text(&self) -> String {
        let mut out = String::new();
        render_text(&self.json, 0, &mut out);
        out
    }
}

fn render_text(v: &Value, depth: usize, out: &mut String) {
    let pad = "  ".repeat(depth);
    match v {
        Value::Object(map) => {
            for (k, v) in map {
                match v {
                    Value::Object(_) | Value::Array(_) if !is_scalar_list(v) => {
                        out.push_str(&format!("{pad}{k}:\n"));
                        render_text(v, depth + 1, out);
                    }
                    _ => out.push_str(&format!("{pad}{k}: {}\n", scalar(v))),
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::Object(_) => {
                        out.push_str(&format!("{pad}-\n"));
                        render_text(item, depth + 1, out);
                    }
                    _ => out.push_str(&format!("{pad}- {}\n", scalar(item))),
                }
            }
        }
        _ => out.push_str(&format!("{pad}{}\n", scalar(v))),
    }
}

fn is_scalar_list(v: &Value) -> bool {
    matches!(v, Value::Array(a) if a.iter().all(|i| !i.is_object() && !i.is_array()))
}

fn scalar(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().map(scalar).collect::<Vec<_>>().join(", "),
        other => other.to_string(),
    }
}

pub fn route_json(route: &crate::audio_passthrough::PassthroughRoute) -> Value {
    json!({
        "route": route.kind.label(),
        "name": route.name,
        "read_from": route.source,
        "pcm_channels": route.pcm_channels,
        "formats": route
            .formats
            .iter()
            .map(|v| json!({
                "format": v.format.label(),
                "supported": v.support.word(),
                "reason": v.support.reason(),
                "max_channels": v.max_channels,
                "rates_hz": v.rates_hz,
            }))
            .collect::<Vec<_>>(),
    })
}

pub fn cost_json(cost: Option<&crate::playback_plan::RouteCost>) -> Value {
    match cost {
        Some(cost) => json!({
            "estimate_ms": cost.ms_per_frame(),
            "estimate_spread_ms": cost.spread_ms(),
            "cpu_share": match cost.cpu_share {
                Some(share) => json!(share),
                None => json!(crate::playback_plan::COST_UNKNOWN),
            },
            "estimate_source": cost.text(),
            "stages": cost
                .stages
                .iter()
                .map(|s| {
                    json!({
                        "stage": s.name.label(),
                        "ms_per_frame": s.ms_per_frame,
                        "spread_ms": s.spread_ms,
                        "source": s.source,
                    })
                })
                .collect::<Vec<_>>(),
        }),
        None => json!({
            "estimate_ms": crate::playback_plan::COST_UNKNOWN,
            "estimate_spread_ms": crate::playback_plan::COST_UNKNOWN,
            "cpu_share": crate::playback_plan::COST_UNKNOWN,
            "estimate_source": crate::playback_plan::COST_UNKNOWN,
            "stages": Vec::<Value>::new(),
        }),
    }
}

pub fn options_json(options: &[crate::playback_plan::PlanOption]) -> Value {
    options
        .iter()
        .map(|o| {
            let mut entry = json!({
                "stage": o.stage,
                "option": o.name,
                "state": o.state.label(),
                "reason": o.reason,
            });
            if let (Some(map), Value::Object(cost)) =
                (entry.as_object_mut(), cost_json(o.cost.as_ref()))
            {
                for (k, v) in cost {
                    map.insert(k, v);
                }
            }
            entry
        })
        .collect()
}
