#![cfg(all(target_os = "linux", feature = "ffmpeg", feature = "device-audio"))]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use lumina_video_core::probe::{check, CheckOptions, ProbeOptions, SubtitleChoice};

const CLIP_SECS: u32 = 14;
const CUE_SECS: f64 = 0.4;
const FRAME_MS: f64 = 40.0;

fn srt() -> String {
    (0..CLIP_SECS)
        .map(|n| {
            format!(
                "{}\n00:00:{n:02},500 --> 00:00:{n:02},900\ncue {n}\n\n",
                n + 1
            )
        })
        .collect()
}

fn clip(dir: &Path, container: &str, start: u32) -> PathBuf {
    let subs = dir.join("cues.srt");
    std::fs::write(&subs, srt()).unwrap();
    let out = dir.join(format!("from-{start}.{container}"));
    let mut ffmpeg = Command::new("ffmpeg");
    ffmpeg
        .args(["-hide_banner", "-loglevel", "error", "-y"])
        .args(["-f", "lavfi", "-i"])
        .arg(format!("testsrc=s=320x180:r=25:d={CLIP_SECS}"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:duration={CLIP_SECS}"))
        .arg("-i")
        .arg(&subs)
        .args(["-map", "0:v", "-map", "1:a"]);
    if container == "mkv" {
        ffmpeg.args(["-map", "2:s", "-c:s", "srt"]);
    }
    let made = ffmpeg
        .args(["-c:v", "libx264", "-preset", "ultrafast", "-g", "25"])
        .args(["-c:a", "mp2", "-output_ts_offset", &start.to_string()])
        .arg(&out)
        .status()
        .is_ok_and(|s| s.success());
    if !made {
        common::fixture_failed("ffmpeg could not write the subtitle clip");
    }
    out
}

struct Walk {
    what: &'static str,
    start_secs: f64,
    rewind: Option<(f64, f64)>,
    speed: Option<f32>,
    expect: &'static [u32],
}

const WALKS: [Walk; 4] = [
    Walk {
        what: "from the start",
        start_secs: 0.0,
        rewind: None,
        speed: None,
        expect: &[1, 2],
    },
    Walk {
        what: "resumed at 6 s",
        start_secs: 6.0,
        rewind: None,
        speed: None,
        expect: &[7, 8],
    },
    Walk {
        what: "after a seek back to 2 s",
        start_secs: 9.0,
        rewind: Some((0.8, 2.0)),
        speed: None,
        expect: &[3],
    },
    Walk {
        what: "at twice the speed",
        start_secs: 0.0,
        rewind: None,
        speed: Some(2.0),
        expect: &[2, 3, 4],
    },
];

fn walk(source: &Path, subtitles: SubtitleChoice, w: &Walk) {
    let what = format!("{} {subtitles:?} {}", source.display(), w.what);
    let report = check(
        source.to_str().unwrap(),
        &CheckOptions {
            probe: ProbeOptions {
                start_secs: w.start_secs,
                subtitles: Some(subtitles),
                ..ProbeOptions::default()
            },
            seconds: 3.5,
            null_audio: true,
            software: true,
            hardware: false,
            pause_for: None,
            prepared: false,
            switch_audio: None,
            rewind_after: w.rewind.map(|r| r.0),
            rewind_to: w.rewind.map(|r| r.1),
            speed: w.speed,
        },
    )
    .unwrap();
    let j = &report.json["subtitles"];
    let cues = j["cues"].as_array().unwrap();
    for n in w.expect {
        let cue = cues
            .iter()
            .find(|c| c["text"] == format!("cue {n}"))
            .unwrap_or_else(|| panic!("{what}: cue {n} never came up: {j:#}"));
        let start = cue["cue_s"].as_f64().unwrap();
        assert!(
            (start - f64::from(*n) - 0.5).abs() * 1000.0 < FRAME_MS,
            "{what}: {cue:#}"
        );
    }
    let off = j["picture_minus_cue_ms"]["median"].as_f64().unwrap();
    let speed = f64::from(w.speed.unwrap_or(1.0));
    println!("{what}: picture minus cue {off:.0} ms");
    assert!(
        off.abs() <= FRAME_MS * 2.0 * speed && off.abs() < CUE_SECS * 1000.0,
        "{what}: the picture is {off} ms from the cue: {j:#}"
    );
}

fn every_walk_of(container: &str, start: u32) {
    std::env::set_var("VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/lvp_icd.json");
    std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", "/nonexistent");
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir(&format!("subtitle-timing-{container}-{start}"));
    std::fs::create_dir_all(&dir).unwrap();
    let source = clip(&dir, container, start);
    let external = SubtitleChoice::External(dir.join("cues.srt").display().to_string());
    let embedded = (container == "mkv").then_some(SubtitleChoice::Embedded(0));
    for subtitles in embedded.into_iter().chain([external]) {
        for w in &WALKS {
            walk(&source, subtitles.clone(), w);
        }
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn subtitles_of_a_file_that_starts_at_zero_come_up_with_their_picture() {
    every_walk_of("mkv", 0);
}

#[test]
fn subtitles_of_a_file_that_starts_at_forty_seconds_come_up_with_their_picture() {
    every_walk_of("mkv", 40);
}

#[test]
fn external_subtitles_of_a_transport_stream_come_up_with_their_picture() {
    every_walk_of("ts", 40);
}
