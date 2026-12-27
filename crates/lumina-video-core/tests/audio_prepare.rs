#![cfg(all(
    feature = "ffmpeg",
    feature = "device-audio",
    any(target_os = "linux", target_os = "macos", target_os = "windows")
))]

mod common;

use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lumina_video_core::audio_buffer::AudioBufferPolicy;
use lumina_video_core::audio_passthrough::AudioOutputCaps;
use lumina_video_core::frame_queue::{AudioThread, VideoTimeline};
use lumina_video_core::packet_audio::NULL_OUTPUT_PERIOD;

static SERIAL: Mutex<()> = Mutex::new(());

const LONG_SECONDS: u32 = 3600;
const PREPARE_TIMEOUT: Duration = Duration::from_secs(30);

struct Served {
    stop: Arc<AtomicBool>,
    dir: PathBuf,
    url: String,
    starts: Arc<Mutex<Vec<usize>>>,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn long_track() -> Option<Served> {
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return None;
    }
    let dir = common::scratch_dir("audio-prepare");
    let file = dir.join("long.webm");
    let source = format!("sine=frequency=440:sample_rate=48000:duration={LONG_SECONDS}");
    let ok = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i", &source])
        .args(["-c:a", "libopus", "-b:a", "96k"])
        .arg(&file)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ok {
        common::fixture_failed("ffmpeg could not build the long opus file");
        return None;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let starts = Arc::new(Mutex::new(Vec::new()));
    let port = common::serve_ranged(
        file,
        stop.clone(),
        Arc::clone(&starts),
        Arc::new(AtomicUsize::new(0)),
    );
    Some(Served {
        stop,
        dir,
        starts,
        url: format!("http://127.0.0.1:{port}/long.webm"),
    })
}

fn prepare(url: &str) -> AudioThread {
    lumina_video_core::audio_output::set_null_output(true);
    AudioThread::prepare(
        url,
        VideoTimeline::default(),
        None,
        AudioOutputCaps::default(),
        AudioBufferPolicy::from_environment(),
        None,
    )
    .expect("prepared audio thread")
}

fn null_output_threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .map(|dir| {
            dir.flatten()
                .filter(|t| {
                    std::fs::read_to_string(t.path().join("comm")).is_ok_and(|n| {
                        "lumina-null-audio".starts_with(n.trim()) && n.trim().len() >= 15
                    })
                })
                .count()
        })
        .unwrap_or(0)
}

fn wait_for_no_null_threads(baseline: usize) -> bool {
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        if null_output_threads() <= baseline {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    null_output_threads() <= baseline
}

struct Heard {
    first_sound: Arc<Mutex<Option<(usize, Instant)>>>,
    callbacks: Arc<Mutex<Vec<Instant>>>,
}

fn listen(thread: &AudioThread) -> Heard {
    let first_sound = Arc::new(Mutex::new(None::<(usize, Instant)>));
    let callbacks = Arc::new(Mutex::new(Vec::<Instant>::new()));
    let (sound, count) = (Arc::clone(&first_sound), Arc::clone(&callbacks));
    thread
        .handle()
        .set_played_tap(Some(Arc::new(move |buffer: &[f32], _| {
            let now = Instant::now();
            let mut index = 0;
            if let Ok(mut calls) = count.lock() {
                index = calls.len();
                calls.push(now);
            }
            if buffer.iter().any(|s| s.abs() > 1e-4) {
                if let Ok(mut at) = sound.lock() {
                    at.get_or_insert((index, now));
                }
            }
        })));
    Heard {
        first_sound,
        callbacks,
    }
}

impl Heard {
    fn callback_count(&self) -> usize {
        self.callbacks.lock().map(|c| c.len()).unwrap_or(0)
    }

    fn longest_gap_before(&self, until: Instant) -> Duration {
        let calls = self.callbacks.lock().map(|c| c.clone()).unwrap_or_default();
        calls
            .windows(2)
            .filter_map(|w| {
                let (a, b) = (*w.first()?, *w.get(1)?);
                (b <= until).then(|| b.duration_since(a))
            })
            .max()
            .unwrap_or_default()
    }

    fn first_sound_at(&self) -> Option<Instant> {
        self.first_sound
            .lock()
            .ok()
            .and_then(|s| s.map(|(_, at)| at))
    }

    fn first_sound_index(&self) -> Option<usize> {
        self.first_sound.lock().ok().and_then(|s| s.map(|(i, _)| i))
    }

    fn wait_for_sound(&self) -> Instant {
        let until = Instant::now() + PREPARE_TIMEOUT;
        while Instant::now() < until {
            if let Some(at) = self.first_sound_at() {
                return at;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        panic!("no sound within {PREPARE_TIMEOUT:?}");
    }
}

#[test]
fn start_after_prepare_opens_nothing_and_the_first_sound_callback_follows_start() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(track) = long_track() else { return };
    #[cfg(target_os = "linux")]
    let threads_before = null_output_threads();
    let thread = prepare(&track.url);
    let heard = listen(&thread);
    thread.wait_prepared(PREPARE_TIMEOUT).expect("prepared");
    let deadline = Instant::now() + PREPARE_TIMEOUT;
    while heard.callback_count() <= 5 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(
        heard.callback_count() > 5,
        "the sink was not running while prepared"
    );
    assert!(
        heard.first_sound_at().is_none(),
        "sound reached the device before start()"
    );
    let opens_prepared = track.starts.lock().expect("starts").len();
    let threads_prepared = null_output_threads();
    #[cfg(target_os = "linux")]
    assert_eq!(
        threads_prepared,
        threads_before + 1,
        "prepare must run exactly one sink thread"
    );
    let callbacks_prepared = heard.callback_count();
    thread.start();
    heard.wait_for_sound();
    let first_index = heard.first_sound_index().expect("sound index");
    assert!(
        first_index >= callbacks_prepared,
        "sound arrived in callback {first_index}, one that ran while prepared (callbacks before start: {callbacks_prepared})"
    );
    assert_eq!(
        track.starts.lock().expect("starts").len(),
        opens_prepared,
        "start() opened the source again"
    );
    assert_eq!(
        null_output_threads(),
        threads_prepared,
        "start() spawned a sink thread"
    );
}

#[test]
#[ignore = "timing: run on a quiet host with --ignored"]
fn start_after_prepare_reaches_sound_within_one_device_period() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(track) = long_track() else { return };
    let thread = prepare(&track.url);
    let heard = listen(&thread);
    thread.wait_prepared(PREPARE_TIMEOUT).expect("prepared");
    std::thread::sleep(NULL_OUTPUT_PERIOD * 20);
    assert!(
        heard.callback_count() > 5,
        "the sink was not running while prepared"
    );
    assert!(
        heard.first_sound_at().is_none(),
        "sound reached the device before start()"
    );
    let started = Instant::now();
    thread.start();
    let first = heard.wait_for_sound();
    let latency = first.duration_since(started);
    let period = heard.longest_gap_before(started);
    println!("start to first device callback with sound: {latency:?}, device period {period:?}");
    assert!(
        latency <= period,
        "start() took {latency:?} to reach the first device callback with sound, the longest device period seen while prepared is {period:?}"
    );
}

#[test]
fn a_prepared_thread_that_is_never_started_closes_without_sound_or_threads() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(track) = long_track() else { return };
    let baseline = null_output_threads();
    let thread = prepare(&track.url);
    let heard = listen(&thread);
    thread.wait_prepared(PREPARE_TIMEOUT).expect("prepared");
    std::thread::sleep(NULL_OUTPUT_PERIOD * 40);
    drop(thread);
    assert!(
        heard.first_sound_at().is_none(),
        "a prepared thread that was never started made sound"
    );
    assert!(
        wait_for_no_null_threads(baseline),
        "{} sink threads left behind",
        null_output_threads() - baseline
    );
}

#[test]
fn dropping_a_prepare_for_the_wrong_track_joins_the_thread_at_once() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let Some(track) = long_track() else { return };
    let baseline = null_output_threads();
    let thread = prepare(&track.url);
    let began = Instant::now();
    drop(thread);
    let closed = began.elapsed();
    println!("drop of an in-flight prepare took {closed:?}");
    assert!(
        closed < PREPARE_TIMEOUT / 10,
        "dropping an in-flight prepare took {closed:?}"
    );
    assert!(
        wait_for_no_null_threads(baseline),
        "{} sink threads left behind",
        null_output_threads() - baseline
    );
}

#[test]
fn prepare_of_an_hls_master_fetches_it_once_and_opens_only_the_wanted_variant() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    if !common::ffmpeg_available() {
        eprintln!("ffmpeg missing, skipping");
        return;
    }
    let dir = common::scratch_dir("audio-prepare-hls");
    assert!(common::build_hls_rates(&dir, 6), "cannot build hls");
    let stop = Arc::new(AtomicBool::new(false));
    let (port, log) = common::serve_logged(dir.clone(), Arc::clone(&stop));
    lumina_video_core::audio_output::set_null_output(true);
    let thread = AudioThread::prepare(
        &format!("http://127.0.0.1:{port}/master.m3u8"),
        VideoTimeline::default(),
        None,
        AudioOutputCaps::default(),
        AudioBufferPolicy::from_environment(),
        Some(170),
    )
    .expect("prepared audio thread");
    thread.wait_prepared(PREPARE_TIMEOUT).expect("prepared");
    drop(thread);
    stop.store(true, Ordering::Relaxed);
    let requests = log.lock().expect("log").clone();
    let _ = std::fs::remove_dir_all(dir);
    let masters = requests
        .iter()
        .filter(|p| p.as_str() == "master.m3u8")
        .count();
    assert_eq!(masters, 1, "{requests:?}");
    assert!(
        requests
            .iter()
            .filter(|p| p.ends_with(".m3u8"))
            .all(|p| !p.contains("v_0") && !p.contains("v_2")),
        "{requests:?}"
    );
}

#[test]
fn prepare_of_a_missing_source_reports_the_failure_and_ends() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let thread = prepare("http://127.0.0.1:1/missing.webm");
    let error = thread
        .wait_prepared(PREPARE_TIMEOUT)
        .expect_err("a missing source must not become prepared");
    assert!(!error.is_empty());
    assert!(!thread.is_prepared());
}
