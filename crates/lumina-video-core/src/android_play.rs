use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::android_audio::DeviceAudio;
use crate::android_video::{read_device_audio, use_context_for_players};
use crate::audio_outlook::TrackFacts;
use crate::audio_policy::OutputPreference;
use crate::media_info::redact_credentials;
use crate::player_builder::{BuiltPlayer, PlayerBuilder};
use crate::report::{options_json, route_json, Report};

const POLL: Duration = Duration::from_millis(5);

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

pub fn check(
    url: &str,
    preference: OutputPreference,
    then: Option<OutputPreference>,
    length: Duration,
) -> Result<Report, String> {
    use_context_for_players()?;
    let built = PlayerBuilder::new(url)
        .audio_preference(preference)
        .deliver_frames()
        .negotiate()
        .open()?;
    let BuiltPlayer::Frames(mut player) = built else {
        return Err("the frame route opened a layer player".into());
    };
    let began = Instant::now();
    let mut started = None;
    let mut frames = 0u64;
    let mut shown = None;
    let mut outputs: Vec<Value> = Vec::new();
    let mut last = None;
    let mut then = then;
    while started.map_or_else(|| began.elapsed(), |s: Instant| s.elapsed())
        < started.map_or(crate::media_backend::REQUEST_DEADLINE, |_| length)
    {
        if started.is_none() && player.check_init_complete() {
            if let crate::video::VideoState::Error(e) = player.state() {
                return Err(e.to_string());
            }
            player.play();
            started = Some(Instant::now());
        }
        if let Some(frame) = player.poll_frame() {
            if shown != Some(frame.pts) {
                shown = Some(frame.pts);
                frames += 1;
            }
        }
        let out = player.audio_out();
        if started.is_some() && out != last {
            outputs.push(json!({
                "after_ms": began.elapsed().as_millis() as u64,
                "output": out.as_ref().map(|o| o.display()),
                "passthrough": out.as_ref().map(|o| o.passthrough),
                "sample_rate": out.as_ref().and_then(|o| o.sample_rate),
            }));
            last = out;
        }
        if started.is_some_and(|s| s.elapsed() * 2 > length) {
            if let Some(next) = then.take() {
                player.set_audio_preference(next);
            }
        }
        std::thread::sleep(POLL);
    }
    let error = match player.state() {
        crate::video::VideoState::Error(e) => Some(e.to_string()),
        _ => player.player_error(),
    };
    Ok(Report {
        json: json!({
            "source": redact_credentials(url),
            "preference": preference.label(),
            "audio_out": last.as_ref().map(|o| o.display()),
            "passthrough": last.as_ref().map(|o| o.passthrough),
            "sample_rate": last.as_ref().and_then(|o| o.sample_rate),
            "outputs": outputs,
            "frames": frames,
            "position_secs": player.position().as_secs_f64(),
            "error": error,
        }),
    })
}
