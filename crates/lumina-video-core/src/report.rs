use serde_json::{json, Value};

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

pub fn options_json(options: &[crate::playback_plan::PlanOption]) -> Value {
    options
        .iter()
        .map(|o| {
            json!({
                "stage": o.stage,
                "option": o.name,
                "state": o.state.label(),
                "reason": o.reason,
            })
        })
        .collect()
}
