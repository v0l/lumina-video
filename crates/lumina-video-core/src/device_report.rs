use serde_json::{json, Value};

use crate::report::Report;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioOutput {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Unread {
    PlatformPlaysIt,
    Nothing(String),
}

impl Unread {
    pub fn reason(&self) -> String {
        match self {
            Unread::PlatformPlaysIt => {
                "the platform plays the sound itself and lists no outputs to an app".into()
            }
            Unread::Nothing(why) => why.clone(),
        }
    }
}

pub const TONE_NOT_HERE: &str =
    "the platform plays the sound itself, so a test tone has no output to open";

#[cfg(any(
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    all(target_os = "linux", feature = "device-audio")
))]
mod device {
    use super::{AudioOutput, Unread};

    pub fn outputs() -> Result<Vec<AudioOutput>, Unread> {
        let listed = crate::audio_output::output_devices();
        if listed.is_empty() {
            return Err(Unread::Nothing("the sound system listed no output".into()));
        }
        Ok(listed
            .into_iter()
            .map(|d| AudioOutput {
                id: d.id,
                name: d.name,
                is_default: d.is_default,
            })
            .collect())
    }

    pub fn test_tone(
        choice: &crate::output_choice::OutputChoice,
        history: Option<&std::path::Path>,
    ) -> Result<(), String> {
        use crate::output_choice::OutputChoice;
        let id = match choice {
            OutputChoice::Default => None,
            OutputChoice::Named(name) => crate::audio_output::find_output_id(name),
            OutputChoice::Alsa(pcm) => Some(crate::audio_output::alsa_output_id(pcm)),
        };
        crate::audio_output::play_test_tone(
            id.as_deref(),
            &crate::audio_buffer::AudioBufferPolicy::from_history_file(history),
        )
    }

    pub fn host() -> String {
        use cpal::traits::HostTrait;
        cpal::default_host().id().name().to_string()
    }
}

#[cfg(not(any(
    target_os = "macos",
    target_os = "android",
    target_os = "windows",
    all(target_os = "linux", feature = "device-audio")
)))]
mod device {
    use super::{AudioOutput, Unread};

    pub fn outputs() -> Result<Vec<AudioOutput>, Unread> {
        Err(Unread::PlatformPlaysIt)
    }

    pub fn test_tone(
        _choice: &crate::output_choice::OutputChoice,
        _history: Option<&std::path::Path>,
    ) -> Result<(), String> {
        Err(super::TONE_NOT_HERE.to_string())
    }

    pub fn host() -> String {
        "platform".to_string()
    }
}

pub fn audio_outputs() -> Result<Vec<AudioOutput>, Unread> {
    device::outputs()
}

pub fn test_tone(
    choice: &crate::output_choice::OutputChoice,
    history: Option<&std::path::Path>,
) -> Result<(), String> {
    let started = std::time::Instant::now();
    let result = device::test_tone(choice, history);
    match &result {
        Ok(()) => tracing::info!(
            "test tone on {choice:?} played in {} ms",
            started.elapsed().as_millis()
        ),
        Err(why) => tracing::warn!("test tone on {choice:?} not played: {why}"),
    }
    result
}

fn hardware_decoders(unread: &mut Vec<String>) -> Vec<Value> {
    let caps = hwmedia::default_backend().capabilities();
    let rows: Vec<Value> = caps
        .entries
        .iter()
        .filter(|e| {
            e.media == hwmedia::Media::Video
                && e.direction == hwmedia::Direction::Decode
                && e.implementation == hwmedia::Implementation::Hardware
        })
        .map(|e| {
            let size = |v: u32| if v == 0 { Value::Null } else { json!(v) };
            json!({
                "codec": e.codec.name(),
                "bit_depths": e.bit_depths,
                "max_width": size(e.max_width),
                "max_height": size(e.max_height),
            })
        })
        .collect();
    if rows.is_empty() {
        unread.push("video decoders: the platform listed no hardware decoder".into());
    }
    rows
}

fn gpus(unread: &mut Vec<String>) -> Vec<Value> {
    let instance = wgpu::Instance::default();
    let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::all()));
    if adapters.is_empty() {
        unread.push("gpu: no adapter found".into());
    }
    adapters
        .iter()
        .map(|a| {
            let info = a.get_info();
            let limits = a.limits();
            json!({
                "name": info.name,
                "backend": format!("{:?}", info.backend),
                "kind": format!("{:?}", info.device_type),
                "driver": format!("{} {}", info.driver, info.driver_info).trim().to_string(),
                "max_texture": limits.max_texture_dimension_2d,
            })
        })
        .collect()
}

#[cfg(all(
    any(
        target_os = "linux",
        target_os = "macos",
        all(target_os = "windows", feature = "windows-native-video")
    ),
    ffmpeg_backend
))]
fn full_report() -> Option<Report> {
    Some(crate::probe::caps(&crate::probe::ProbeOptions::default()))
}

#[cfg(not(all(
    any(
        target_os = "linux",
        target_os = "macos",
        all(target_os = "windows", feature = "windows-native-video")
    ),
    ffmpeg_backend
)))]
fn full_report() -> Option<Report> {
    None
}

pub fn device_report() -> Report {
    if let Some(mut full) = full_report() {
        full.json["os"] = json!(std::env::consts::OS);
        full.json["arch"] = json!(std::env::consts::ARCH);
        return full;
    }
    let mut unread: Vec<String> = Vec::new();
    let gpus = gpus(&mut unread);
    let hardware = hardware_decoders(&mut unread);
    let outputs = match audio_outputs() {
        Ok(listed) => listed
            .into_iter()
            .map(|o| json!({ "name": o.name, "default": o.is_default }))
            .collect(),
        Err(why) => {
            unread.push(format!("audio outputs: {}", why.reason()));
            Vec::new()
        }
    };
    Report {
        json: json!({
            "os": std::env::consts::OS,
            "arch": std::env::consts::ARCH,
            "gpus": gpus,
            "video_decoders": { "hardware": hardware },
            "audio": { "host": device::host(), "outputs": outputs },
            "unread": unread,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_device_report_has_every_section_and_names_what_it_could_not_read() {
        let report = device_report();
        for section in ["os", "arch", "gpus", "video_decoders", "audio", "unread"] {
            assert!(
                report.json.get(section).is_some(),
                "the report has no {section} section"
            );
        }
        assert_eq!(report.json["os"], std::env::consts::OS);
        let unread = report.json["unread"].as_array().expect("a list");
        let gpus = report.json["gpus"].as_array().expect("a list");
        assert!(
            !gpus.is_empty()
                || unread
                    .iter()
                    .any(|u| u.as_str().is_some_and(|u| u.starts_with("gpu:"))),
            "an empty section is explained in unread"
        );
        let outputs = report.json["audio"]
            .get("outputs")
            .or_else(|| report.json["audio"].get("sinks"))
            .and_then(|o| o.as_array())
            .expect("a list");
        assert!(
            !outputs.is_empty()
                || unread
                    .iter()
                    .any(|u| u.as_str().is_some_and(|u| u.starts_with("audio"))),
            "an empty output list is explained in unread"
        );
        assert!(!report.text().is_empty());
    }

    #[test]
    fn a_platform_that_plays_the_sound_itself_says_so_instead_of_listing_nothing() {
        let why = Unread::PlatformPlaysIt.reason();
        assert!(why.contains("platform"), "{why}");
        assert_eq!(Unread::Nothing("no card".into()).reason(), "no card");
        match audio_outputs() {
            Ok(listed) => assert!(!listed.is_empty(), "a listed set is never empty"),
            Err(why) => assert!(!why.reason().is_empty()),
        }
    }
}
