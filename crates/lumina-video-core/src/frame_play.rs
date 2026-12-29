use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::audio_policy::OutputPreference;
use crate::media_info::redact_credentials;
use crate::player_builder::{BuiltPlayer, PlayerBuilder};
use crate::report::Report;

const POLL: Duration = Duration::from_millis(5);

#[cfg(not(target_os = "ios"))]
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

const JUMP: Duration = Duration::from_millis(100);
const OFFSET_AT_MS: [u64; 4] = [500, 1000, 2000, 4000];

fn millis(d: Duration) -> u64 {
    d.as_millis() as u64
}

#[derive(Default)]
struct StartTrace {
    init_ms: Option<u64>,
    first_frame: Option<(u64, Duration)>,
    first_audio: Option<(u64, Duration)>,
    offsets: Vec<(u64, i64)>,
    jumps: Vec<Value>,
    position: Option<(Duration, Duration)>,
    shown_at: Option<Duration>,
    longest_gap: Duration,
    lead: Duration,
}

impl StartTrace {
    fn frame(&mut self, at: Duration, pts: Duration, audio: &crate::audio::AudioHandle) {
        self.first_frame.get_or_insert((millis(at), pts));
        if let Some(before) = self.shown_at.replace(at) {
            self.longest_gap = self.longest_gap.max(at.saturating_sub(before));
        }
        if let Some(reading) = audio.consumed_reading() {
            let offset = pts.as_micros() as i64 - reading.position.as_micros() as i64;
            self.offsets.push((millis(at), offset / 1000));
        }
    }

    fn poll(&mut self, at: Duration, player: &crate::player::CorePlayer) {
        if let Some(reading) = player.audio_handle().consumed_reading() {
            self.first_audio
                .get_or_insert((millis(at), reading.position));
            self.lead = player.audio_handle().audio_lead();
        }
        if self.first_frame.is_none() {
            return;
        }
        let position = player.position();
        if let Some((before_at, before)) = self.position {
            let ran = at.saturating_sub(before_at);
            if position > before + ran + JUMP || position + JUMP < before {
                self.jumps.push(json!({
                    "at_ms": millis(at),
                    "from_ms": millis(before),
                    "to_ms": millis(position),
                }));
            }
        }
        self.position = Some((at, position));
    }

    fn json(&self) -> Value {
        let since_first = self.offsets.first().map(|o| o.0);
        let at: Vec<Value> = OFFSET_AT_MS
            .iter()
            .filter_map(|after| {
                let from = since_first? + after;
                let (_, offset) = self.offsets.iter().find(|o| o.0 >= from)?;
                Some(json!({ "after_ms": after, "video_minus_audio_ms": offset }))
            })
            .collect();
        json!({
            "init_ms": self.init_ms,
            "first_frame_ms": self.first_frame.map(|f| f.0),
            "first_frame_pts_ms": self.first_frame.map(|f| millis(f.1)),
            "first_audio_ms": self.first_audio.map(|a| a.0),
            "first_audio_pts_ms": self.first_audio.map(|a| millis(a.1)),
            "silence_before_audio_ms": millis(self.lead),
            "first_offset_ms": self.offsets.first().map(|o| o.1),
            "worst_offset_ms": self.offsets.iter().map(|o| o.1).max_by_key(|o| o.abs()),
            "offsets": at,
            "position_jumps": self.jumps,
            "longest_frame_gap_ms": millis(self.longest_gap),
        })
    }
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
    let mut trace = StartTrace::default();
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
            trace.init_ms = Some(millis(began.elapsed()));
        }
        player.sync_metadata_from_decode_thread();
        if let Some(frame) = player.poll_frame() {
            if shown != Some(frame.pts) {
                shown = Some(frame.pts);
                size = Some(frame.dimensions());
                frames += 1;
                trace.frame(began.elapsed(), frame.pts, player.audio_handle());
            }
        }
        trace.poll(began.elapsed(), &player);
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
            "start": trace.json(),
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
