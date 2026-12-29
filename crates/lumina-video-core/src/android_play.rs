use serde_json::{json, Value};

use crate::android_audio::DeviceAudio;
use crate::android_video::read_device_audio;
use crate::audio_outlook::TrackFacts;
use crate::audio_policy::OutputPreference;
use crate::media_info::redact_credentials;
use crate::player_builder::PlayerBuilder;
use crate::report::{options_json, route_json, Report};

fn audio_json(audio: &DeviceAudio, preference: OutputPreference) -> Value {
    let ability = audio.ability();
    json!({
        "sink": match ability.receiver() {
            Some(Ok(r)) => json!({ "name": r.name, "formats": r.formats }),
            Some(Err(why)) => json!({ "unread": why }),
            None => Value::Null,
        },
        "sink_read_from": audio.sink.read().map(|s| s.source.clone()),
        "outputs": audio.player.outputs.iter().map(|o| json!({
            "name": o.name,
            "routed": o.routed,
            "hdmi": o.hdmi,
            "channel_counts": o.channels,
        })).collect::<Vec<_>>(),
        "pcm_channels": match audio.pcm_channels() {
            Ok(channels) => json!(channels),
            Err(why) => json!({ "unread": why }),
        },
        "player_encodings": audio.player.encodings,
        "player_max_channels": audio.player.max_channels,
        "decoders": audio.decoders().iter().map(|c| c.display()).collect::<Vec<_>>(),
        "route": route_json(&audio.route()),
        "preference": preference.label(),
        "bitstreams": ability.bitstreams(preference).iter().map(|v| json!({
            "codec": v.codec.display(),
            "passes": v.refusal.is_none(),
            "reason": v.refusal,
        })).collect::<Vec<_>>(),
        "orders": audio.orders(preference).payload().lines().collect::<Vec<_>>(),
    })
}

pub fn caps(preference: OutputPreference) -> Result<Report, String> {
    let audio = read_device_audio()?;
    Ok(Report {
        json: json!({ "audio": audio_json(&audio, preference) }),
    })
}

fn track_json(track: &TrackFacts) -> Value {
    json!({
        "codec": track.codec,
        "channels": track.channels,
        "sample_rate": track.sample_rate,
        "language": track.language,
        "object_audio": track.object_audio,
    })
}

pub fn plan(url: &str, preference: OutputPreference) -> Result<(Report, Vec<TrackFacts>), String> {
    let config = PlayerBuilder::new(url)
        .audio_preference(preference)
        .negotiate();
    let tracks = config.audio_tracks()?;
    let options = config.plan()?;
    let report = Report {
        json: json!({
            "source": redact_credentials(url),
            "preference": preference.label(),
            "tracks": tracks.iter().map(track_json).collect::<Vec<_>>(),
            "plan": { "options": options_json(&options) },
        }),
    };
    Ok((report, tracks))
}
