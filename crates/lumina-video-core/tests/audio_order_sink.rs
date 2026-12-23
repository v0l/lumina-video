#![cfg(all(
    feature = "ffmpeg",
    feature = "device-audio",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]

mod common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lumina_video_core::frame_queue::AudioThread;
use lumina_video_core::numbered_audio::{numbered_audio_clip, PlayedOrder, PlayedOrderReading};
use lumina_video_core::packet_audio::{NULL_OUTPUT_PERIOD, OUTPUT_RATE};

const CLIP_SECONDS: u64 = 40;
const STEP_TIMEOUT: Duration = Duration::from_secs(20);

fn iterations() -> usize {
    std::env::var("LUMINA_ORDER_ITERATIONS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(2)
}

struct Source {
    file: std::path::PathBuf,
    url_file: String,
    url_http: String,
    stop: Arc<AtomicBool>,
}

impl Drop for Source {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        std::fs::remove_dir_all(self.file.parent().unwrap_or(&self.file)).ok();
    }
}

fn source() -> Source {
    let dir = common::scratch_dir("audio-order");
    let file = dir.join("numbered.wav");
    std::fs::write(
        &file,
        numbered_audio_clip(OUTPUT_RATE, CLIP_SECONDS * u64::from(OUTPUT_RATE)),
    )
    .unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let port = common::serve_ranged(
        file.clone(),
        stop.clone(),
        Arc::new(Mutex::new(Vec::new())),
        Arc::new(AtomicUsize::new(0)),
    );
    Source {
        url_file: file.to_string_lossy().into_owned(),
        url_http: format!("http://127.0.0.1:{port}/numbered.wav"),
        file,
        stop,
    }
}

struct Run {
    thread: AudioThread,
    order: Arc<PlayedOrder>,
}

fn start(url: &str) -> Run {
    lumina_video_core::audio_output::set_null_output(true);
    let thread = AudioThread::new(url, None, None).expect("audio thread");
    let handle = thread.handle();
    DIAG.with(|d| *d.borrow_mut() = Some(handle.clone()));
    let order = PlayedOrder::attach(&handle);
    handle.start_playback_epoch();
    thread.play();
    Run { thread, order }
}

fn wait_for(order: &PlayedOrder, what: &str, mut done: impl FnMut(&PlayedOrderReading) -> bool) {
    let until = Instant::now() + STEP_TIMEOUT;
    while Instant::now() < until {
        if done(&order.reading()) {
            return;
        }
        std::thread::sleep(NULL_OUTPUT_PERIOD);
    }
    panic!(
        "timed out waiting for {what}: {:?} raw {:?} {}",
        order.reading(),
        order.raw(),
        DIAG.with(|d| d
            .borrow()
            .as_ref()
            .map(|h| format!(
                "{:?} meter {:?} avail {}",
                h.status(),
                h.meter(),
                h.is_available()
            ))
            .unwrap_or_default())
    );
}

thread_local! {
    static DIAG: std::cell::RefCell<Option<lumina_video_core::audio::AudioHandle>> = const { std::cell::RefCell::new(None) };
}

fn play_for(order: &PlayedOrder, frames: u64) {
    let from = order.reading().frames;
    wait_for(order, "frames to be played", |r| r.frames >= from + frames);
}

fn assert_ordered(run: &Run, name: &str) {
    let r = run.order.reading();
    assert_eq!(
        r.violations, 0,
        "{name}: {} played frames went backwards or repeated, worst jump back {} frames ({:?}); runs began at frames {:?}",
        r.violations,
        r.worst_back_frames,
        Duration::from_secs_f64(r.worst_back_frames as f64 / f64::from(OUTPUT_RATE)),
        r.run_starts
    );
}

fn frame_at(seconds: f64) -> u64 {
    (seconds * f64::from(OUTPUT_RATE)) as u64
}

fn seek_and_play(run: &Run, to: f64, name: &str) {
    let runs_before = run.order.reading().run_starts.len();
    run.thread.seek(Duration::from_secs_f64(to));
    wait_for(&run.order, name, |r| r.run_starts.len() > runs_before);
    let r = run.order.reading();
    let first = r.run_starts.last().copied().unwrap_or_default();
    assert!(
        first >= frame_at(to),
        "{name}: after a seek to {to}s the first played frame was {first}, before the target frame {}",
        frame_at(to)
    );
    play_for(&run.order, u64::from(OUTPUT_RATE) / 5);
}

fn plain_play(url: &str) {
    let run = start(url);
    play_for(&run.order, u64::from(OUTPUT_RATE));
    assert_ordered(&run, "plain play");
}

fn seeks_forward_and_back(url: &str) {
    let run = start(url);
    play_for(&run.order, u64::from(OUTPUT_RATE) / 2);
    seek_and_play(&run, 20.0, "seek forward");
    seek_and_play(&run, 5.0, "seek back");
    seek_and_play(&run, 30.0, "seek forward again");
    assert_ordered(&run, "seek forward and back");
}

fn three_rapid_seeks(url: &str) {
    let run = start(url);
    play_for(&run.order, u64::from(OUTPUT_RATE) / 4);
    run.thread.seek(Duration::from_secs(25));
    run.thread.seek(Duration::from_secs(3));
    run.thread.seek(Duration::from_secs(15));
    let runs_before = run.order.reading().run_starts.len();
    wait_for(&run.order, "the last of three seeks", |r| {
        r.run_starts.len() > runs_before
            && r.run_starts.last().is_some_and(|s| *s >= frame_at(15.0))
    });
    play_for(&run.order, u64::from(OUTPUT_RATE) / 5);
    assert_ordered(&run, "three rapid seeks");
}

fn seek_while_decoding(url: &str, gap: Duration) {
    let run = start(url);
    play_for(&run.order, u64::from(OUTPUT_RATE) / 4);
    for target in [10.0, 2.0, 18.0, 7.0] {
        run.thread.seek(Duration::from_secs_f64(target));
        std::thread::sleep(gap);
    }
    wait_for(&run.order, "the seeks to settle", |r| {
        r.run_starts.last().is_some_and(|s| *s >= frame_at(7.0)) && r.frames > 0
    });
    play_for(&run.order, u64::from(OUTPUT_RATE) / 5);
    assert_ordered(&run, "seek while a packet is being decoded");
}

fn track_change(url: &str) {
    let old = start(url);
    play_for(&old.order, u64::from(OUTPUT_RATE) / 4);
    let old_order = Arc::clone(&old.order);
    drop(old);
    let before = old_order.reading();
    let new = start(url);
    play_for(&new.order, u64::from(OUTPUT_RATE) / 2);
    std::thread::sleep(NULL_OUTPUT_PERIOD * 4);
    assert_eq!(
        old_order.reading().frames,
        before.frames,
        "the old player kept delivering audio after it was dropped"
    );
    assert_ordered(&new, "track change, new player");
    assert_eq!(before.violations, 0, "track change, old player");
}

fn each_scenario(url: &str) {
    for _ in 0..iterations() {
        plain_play(url);
        seeks_forward_and_back(url);
        three_rapid_seeks(url);
        seek_while_decoding(url, Duration::from_millis(1));
        seek_while_decoding(url, Duration::from_millis(30));
        track_change(url);
    }
}

#[test]
fn a_numbered_file_plays_in_order_through_every_path() {
    if !common::ffmpeg_available() {
        return;
    }
    let s = source();
    each_scenario(&s.url_file);
}

#[test]
fn a_numbered_http_source_plays_in_order_through_every_path() {
    if !common::ffmpeg_available() {
        return;
    }
    let s = source();
    each_scenario(&s.url_http);
}
