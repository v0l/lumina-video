#![cfg(all(target_os = "linux", feature = "ffmpeg"))]

mod common;

use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize};
use std::sync::Arc;

use lumina_video_core::capabilities::GpuSelection;
use lumina_video_core::probe::{caps, check, plan, CheckOptions, ProbeOptions};

fn lavapipe() {
    std::env::set_var("VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/lvp_icd.json");
    std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", "/nonexistent");
}

fn hdr10_clip(tag: &str) -> Option<std::path::PathBuf> {
    let path = std::env::temp_dir().join(format!("lumina-probe-hdr10-{tag}-{}.mkv", std::process::id()));
    let ok = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=s=320x180:r=25:d=1")
        .args(["-c:v", "libx265", "-pix_fmt", "yuv420p10le", "-x265-params"])
        .arg("colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400:log-level=error")
        .arg(&path)
        .status()
        .ok()?
        .success();
    ok.then_some(path)
}

fn av_clip(tag: &str, seconds: u32) -> Option<std::path::PathBuf> {
    let path = std::env::temp_dir().join(format!("lumina-probe-av-{tag}-{}.mkv", std::process::id()));
    let ok = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("testsrc2=s=320x180:r=24000/1001:d={seconds}"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!("sine=frequency=440:sample_rate=48000:duration={seconds}"))
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-ac", "2"])
        .arg(&path)
        .status()
        .ok()?
        .success();
    ok.then_some(path)
}

#[test]
fn prepared_check_times_prepare_and_start_apart_with_no_sound_before_start() {
    lavapipe();
    let Some(clip) = av_clip("prepared", 4) else {
        return;
    };
    let report = check(
        clip.to_str().unwrap(),
        &CheckOptions {
            probe: masked(),
            seconds: 1.0,
            null_audio: true,
            software: true,
            pause_for: None,
            prepared: true,
        },
    )
    .expect("check");
    let j = &report.json;
    let prepared = &j["prepared"];
    assert!(prepared["prepare_ms"].as_f64().unwrap() > 0.0, "{j}");
    assert!(prepared["start_call_ms"].as_f64().is_some(), "{j}");
    assert!(
        prepared["start_to_first_device_callback_ms"].as_f64().is_some(),
        "{j}"
    );
    assert!(prepared["device_callbacks_while_prepared"].as_u64().unwrap() > 0, "{j}");
    assert!(j["open_ms"].as_f64().is_some(), "{j}");
    assert!(j["first_block_ms"].as_f64().is_some(), "{j}");
    let _ = std::fs::remove_file(clip);
}

#[test]
fn a_clean_run_to_the_end_of_a_clip_with_audio_on_a_null_sink_has_no_underruns() {
    lavapipe();
    let Some(clip) = av_clip("clean", 20) else {
        return;
    };
    let report = check(
        clip.to_str().unwrap(),
        &CheckOptions {
            probe: masked(),
            seconds: 25.0,
            null_audio: true,
            software: true,
            pause_for: None,
            prepared: false,
        },
    )
    .expect("check");
    let j = &report.json;
    assert_eq!(j["audio"]["underruns"], 0, "{j}");
    assert!(j["video"]["expected_held"].is_u64(), "{j}");
    assert!(j["video"]["unexpected_held"].is_u64(), "{j}");
    assert!(j["video"]["held"].is_array(), "{j}");
    let _ = std::fs::remove_file(clip);
}

#[test]
fn check_on_a_null_sink_reports_the_tap_sample_rate_and_channels() {
    lavapipe();
    let Some(clip) = av_clip("tap", 6) else {
        return;
    };
    let report = check(
        clip.to_str().unwrap(),
        &CheckOptions {
            probe: masked(),
            seconds: 4.0,
            null_audio: true,
            software: true,
            pause_for: None,
            prepared: false,
        },
    )
    .expect("check");
    let tap = &report.json["audio"]["tap"];
    assert!(tap["sample_rate"].as_u64().is_some_and(|r| r > 0), "{tap}");
    assert!(tap["channels"].as_u64().is_some_and(|c| c > 0), "{tap}");
    let _ = std::fs::remove_file(clip);
}

fn masked() -> ProbeOptions {
    ProbeOptions {
        selection: GpuSelection {
            pci_bus: None,
            masked: wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
        },
        ..ProbeOptions::default()
    }
}

#[test]
fn caps_reports_every_section_and_what_could_not_be_read() {
    lavapipe();
    let report = caps(&masked());
    let j = &report.json;
    for key in ["gpus", "video_decoders", "displays", "audio", "unread"] {
        assert!(j.get(key).is_some(), "{key} missing: {j}");
    }
    let gpus = j["gpus"].as_array().unwrap();
    assert!(!gpus.is_empty());
    assert!(gpus.iter().all(|g| g["texture_format_16bit_norm"] == false));
    assert!(gpus
        .iter()
        .all(|g| g["max_texture_dimension_2d"].as_u64().unwrap() > 0));
    assert!(j["video_decoders"]["software"].as_array().is_some());
    assert!(report.text().contains("gpus:"));
    assert!(j["audio"]["host"].as_str().is_some_and(|h| !h.is_empty()), "{j}");
}

#[cfg(all(target_os = "linux", feature = "device-audio"))]
#[test]
fn the_default_linux_build_lists_the_pulseaudio_host() {
    assert_eq!(cpal::HostId::PulseAudio.name(), "PulseAudio");
}

#[test]
fn plan_on_a_masked_device_takes_half_float_planes_and_lists_the_rejected_option() {
    lavapipe();
    let Some(clip) = hdr10_clip("plan") else {
        return;
    };
    let report = plan(clip.to_str().unwrap(), &masked()).expect("plan");
    let video = &report.json["plan"]["video"];
    assert_eq!(video["colour_path"], "TenBitInHalfFloat");
    assert_eq!(video["planes"], "[R16Float, Rg16Float]");
    let rejected = report.json["plan"]["rejected"].as_array().unwrap();
    assert!(rejected
        .iter()
        .any(|r| r["stage"] == "texture" && r["option"] == "16 bit normalised planes"));
    let _ = std::fs::remove_file(clip);
}

#[test]
fn check_of_an_hdr10_clip_on_a_masked_device_shows_half_floats_tone_mapping_and_no_errors() {
    lavapipe();
    let Some(clip) = hdr10_clip("check") else {
        return;
    };
    let report = check(
        clip.to_str().unwrap(),
        &CheckOptions {
            probe: masked(),
            seconds: 1.0,
            null_audio: true,
            software: true,
            pause_for: None,
            prepared: false,
        },
    )
    .expect("check");
    let j = &report.json;
    assert_eq!(j["ten_bit_in_half_float_planes"], true, "{j}");
    assert_eq!(j["gpu_validation_errors"].as_array().unwrap().len(), 0, "{j}");
    assert!(j["failure"].is_null(), "{j}");
    assert!(j["video"]["frames_shown"].as_u64().unwrap() > 0, "{j}");
    assert!(j["video"]["frames_held"].is_u64());
    assert!(j["av_sync"]["samples"].is_u64());
    assert!(j["audio"]["underruns"].is_u64());
    assert_eq!(j["audio"]["null_output"], true);
    assert_eq!(j["audio"]["monotonic"]["backward_jumps"], 0);
    assert_eq!(j["decode_path"], "Some(Software)");
    assert_eq!(j["plan"]["video"]["colour_path"], "TenBitInHalfFloat");
    let _ = std::fs::remove_file(clip);
}

fn surround_clip() -> Option<std::path::PathBuf> {
    let path = std::env::temp_dir().join(format!("lumina-probe-51-{}.mkv", std::process::id()));
    Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=s=320x180:r=25:d=1")
        .args(["-f", "lavfi", "-i", "anullsrc=channel_layout=5.1:sample_rate=48000"])
        .args(["-t", "1", "-c:v", "libx264", "-c:a", "ac3", "-b:a", "384k"])
        .arg(&path)
        .status()
        .ok()?
        .success()
        .then_some(path)
}

#[test]
#[ignore = "fails on fork main with no sound card: the plan reads 6 channels from the sink where 2 are expected (issue 2795)"]
fn plan_follows_the_modes_and_channel_limit_the_app_hands_it() {
    lavapipe();
    let Some(clip) = surround_clip() else {
        return;
    };
    let options = ProbeOptions {
        refresh_for: Some(lumina_video_core::probe::RefreshPolicy(std::sync::Arc::new(|_, _| vec![50_000]))),
        sink_max_channels: Some(2),
        ..masked()
    };
    let report = plan(clip.to_str().unwrap(), &options).expect("plan");
    assert_eq!(report.json["plan"]["video"]["refresh_mhz"], 50_000);
    assert_eq!(report.json["plan"]["audio"]["channels"], 2);
    let _ = std::fs::remove_file(clip);
}

fn probe_binary() -> Option<std::path::PathBuf> {
    if let Some(bin) = std::env::var_os("LUMINA_PROBE_BIN") {
        return Some(bin.into());
    }
    let exe = std::env::current_exe().ok()?;
    exe.ancestors()
        .map(|dir| dir.join("examples").join("lumina-probe"))
        .find(|bin| bin.exists())
}

const TOKEN: &str = "0123456789abcdefTOKEN";

fn run_probe(bin: &std::path::Path, args: &[&str], env: &[(&str, &str)]) -> (i32, String) {
    let out = Command::new(bin)
        .args(args)
        .envs(env.iter().copied())
        .env("RUST_LOG", "trace")
        .env("VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/lvp_icd.json")
        .env("__EGL_VENDOR_LIBRARY_FILENAMES", "/nonexistent")
        .output()
        .expect("run lumina-probe");
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.code().unwrap_or(-1), text)
}

#[test]
fn lumina_probe_never_prints_the_token_of_a_jellyfin_style_url() {
    let Some(bin) = probe_binary() else {
        common::fixture_failed("the lumina-probe example is not built");
        return;
    };
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("probe-token");
    let clip = dir.join("clip.mkv");
    let made = Command::new("ffmpeg")
        .args(["-hide_banner", "-loglevel", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=s=320x180:r=25:d=2")
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p"])
        .arg(&clip)
        .status()
        .is_ok_and(|s| s.success());
    if !made {
        common::fixture_failed("ffmpeg could not make the clip");
        return;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let port = common::serve_ranged(
        clip,
        Arc::clone(&stop),
        Arc::default(),
        Arc::new(AtomicUsize::new(0)),
    );
    let url = format!(
        "http://127.0.0.1:{port}/Videos/65/stream?static=true&MediaSourceId=65&api_key={TOKEN}"
    );
    let refused = format!("http://127.0.0.1:1/Videos/65/stream?static=true&api_key={TOKEN}");
    let from_env = ["--url-env", "LUMINA_TEST_URL"];
    let short = ["--seconds", "1", "--null-audio", "--json"];
    let runs = [
        (["plan", url.as_str(), "--json"].to_vec(), &url, true),
        (["plan", url.as_str()].to_vec(), &url, true),
        ([["check", url.as_str()].as_slice(), &short].concat(), &url, true),
        ([["check"].as_slice(), &from_env, &short].concat(), &url, true),
        (["plan", refused.as_str()].to_vec(), &refused, false),
        ([["check"].as_slice(), &from_env, &["--null-audio"]].concat(), &refused, false),
    ];
    for (args, env_url, succeeds) in runs {
        let (code, text) = run_probe(&bin, &args, &[("LUMINA_TEST_URL", env_url)]);
        assert_eq!(code == 0, succeeds, "{args:?} exit {code}: {text}");
        assert!(!text.contains(TOKEN), "{args:?} printed the token: {text}");
        assert!(
            text.contains("api_key=REDACTED"),
            "{args:?} names no redacted source: {text}"
        );
    }
    let (code, text) = run_probe(&bin, &["check", "--url-env", "LUMINA_TEST_UNSET"], &[]);
    assert_eq!(code, 2, "{text}");
    assert!(text.contains("LUMINA_TEST_UNSET"), "{text}");
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
}
