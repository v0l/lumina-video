use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::audio_policy::OutputPreference;
use crate::media_info::redact_credentials;
use crate::player_builder::{BuiltPlayer, PlayerBuilder};
use crate::report::Report;

const POLL: Duration = Duration::from_millis(5);

#[cfg(target_os = "android")]
fn wait() {
    std::thread::sleep(POLL);
}

#[cfg(target_os = "ios")]
fn wait() {
    let until = objc2_foundation::NSDate::dateWithTimeIntervalSinceNow(POLL.as_secs_f64());
    objc2_foundation::NSRunLoop::currentRunLoop().runUntilDate(&until);
}

#[cfg(target_os = "android")]
fn prepare() -> Result<(), String> {
    crate::android_video::use_context_for_players()
}

#[cfg(not(target_os = "android"))]
fn prepare() -> Result<(), String> {
    Ok(())
}

pub fn check(
    url: &str,
    preference: OutputPreference,
    then: Option<OutputPreference>,
    length: Duration,
    variant_height: Option<u32>,
) -> Result<Report, String> {
    prepare()?;
    let built = PlayerBuilder::new(url)
        .audio_preference(preference)
        .deliver_frames()
        .negotiate()
        .open()?;
    let BuiltPlayer::Frames(mut player) = built else {
        return Err("the frame route opened a layer player".into());
    };
    player.set_variant_height(variant_height);
    let began = Instant::now();
    let mut started = None;
    let mut frames = 0u64;
    let mut shown = None;
    let mut size = None;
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
        player.sync_metadata_from_decode_thread();
        if let Some(frame) = player.poll_frame() {
            if shown != Some(frame.pts) {
                shown = Some(frame.pts);
                size = Some(frame.dimensions());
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
        wait();
    }
    let error = match player.state() {
        crate::video::VideoState::Error(e) => Some(e.to_string()),
        _ => player.player_error(),
    };
    Ok(Report {
        json: json!({
            "source": redact_credentials(url),
            "preference": preference.label(),
            "decoder": player.decode_path().map(|p| format!("{:?}", p.path)),
            "size": size,
            "variants": player.media_info().variants.iter().map(|v| v.height).collect::<Vec<_>>(),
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
