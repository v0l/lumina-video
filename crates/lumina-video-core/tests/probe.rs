#![cfg(all(target_os = "linux", feature = "ffmpeg"))]

mod common;

use std::io::{Read, Write};
use std::net::TcpListener;
use std::os::fd::AsRawFd;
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
    let path = std::env::temp_dir().join(format!(
        "lumina-probe-hdr10-{tag}-{}.mkv",
        std::process::id()
    ));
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

fn ten_bit_444_clip(tag: &str) -> Option<std::path::PathBuf> {
    let path = std::env::temp_dir().join(format!(
        "lumina-probe-vp9-444-10bit-{tag}-{}.webm",
        std::process::id()
    ));
    let ok = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("testsrc2=s=320x180:r=25:d=1")
        .args([
            "-c:v",
            "libvpx-vp9",
            "-pix_fmt",
            "yuv444p10le",
            "-deadline",
            "realtime",
            "-cpu-used",
            "8",
        ])
        .arg(&path)
        .status()
        .ok()?
        .success();
    ok.then_some(path)
}

fn av_clip(tag: &str, seconds: u32) -> Option<std::path::PathBuf> {
    let path =
        std::env::temp_dir().join(format!("lumina-probe-av-{tag}-{}.mkv", std::process::id()));
    let ok = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!("testsrc2=s=320x180:r=24000/1001:d={seconds}"))
        .args(["-f", "lavfi", "-i"])
        .arg(format!(
            "sine=frequency=440:sample_rate=48000:duration={seconds}"
        ))
        .args([
            "-c:v", "libx264", "-pix_fmt", "yuv420p", "-c:a", "aac", "-ac", "2",
        ])
        .arg(&path)
        .status()
        .ok()?
        .success();
    ok.then_some(path)
}

fn interlaced_clip(tag: &str, seconds: u32) -> Option<std::path::PathBuf> {
    let path =
        std::env::temp_dir().join(format!("lumina-probe-i25-{tag}-{}.ts", std::process::id()));
    let ok = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg(format!("testsrc2=s=320x180:r=50:d={seconds}"))
        .args(["-vf", "tinterlace=mode=interleave_top,setfield=tff"])
        .args([
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
            "-flags",
            "+ildct+ilme",
            "-x264-params",
            "tff=1",
        ])
        .arg(&path)
        .status()
        .ok()?
        .success();
    ok.then_some(path)
}

#[test]
fn check_of_an_interlaced_clip_times_each_stage_and_counts_frames_once_and_fields_twice() {
    lavapipe();
    let Some(clip) = interlaced_clip("stages", 3) else {
        common::fixture_failed("ffmpeg could not make the interlaced clip");
        return;
    };
    let report = check(
        clip.to_str().unwrap(),
        &CheckOptions {
            probe: ProbeOptions {
                output_size: Some((160, 90)),
                ..masked()
            },
            seconds: 2.0,
            null_audio: true,
            software: true,
            hardware: false,
            pause_for: None,
            prepared: false,
            switch_audio: None,
            rewind_after: None,
            rewind_to: None,
            speed: None,
        },
    )
    .expect("check");
    let j = &report.json;
    assert_eq!(
        j["plan"]["video"]["deinterlace"]["first_field"], "top",
        "{j}"
    );
    for stage in [
        "pull_ms",
        "import_ms",
        "first_field_ms",
        "second_field_ms",
        "present_ms",
    ] {
        assert!(
            j["stage_timings_ms"][stage]["frames"].as_u64().unwrap_or(0) > 0,
            "{stage} has no samples: {j}"
        );
    }
    let shown = j["video"]["frames_shown"].as_u64().unwrap();
    let decoded = j["video"]["frames_decoded"].as_u64().unwrap();
    let fields = &j["deinterlace"]["fields"];
    assert_eq!(
        j["deinterlace"]["route"], "Direct",
        "a downscaled field is drawn at the output size: {j}"
    );
    let fields_shown = fields["fields_shown"].as_u64().unwrap();
    let missed = fields["second_fields_missed"].as_u64().unwrap();
    assert!(shown <= decoded, "{j}");
    assert!(
        (2 * shown - 1..=2 * shown).contains(&(fields_shown + missed)),
        "{j}"
    );
    assert_eq!(
        j["deinterlace"]["output_size"],
        serde_json::json!([160, 90]),
        "{j}"
    );
    assert!(
        j["gpu_validation_errors"].as_array().unwrap().is_empty(),
        "{j}"
    );
    let _ = std::fs::remove_file(clip);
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
            hardware: false,
            pause_for: None,
            prepared: true,
            switch_audio: None,
            rewind_after: None,
            rewind_to: None,
            speed: None,
        },
    )
    .expect("check");
    let j = &report.json;
    let prepared = &j["prepared"];
    assert!(prepared["prepare_ms"].as_f64().unwrap() > 0.0, "{j}");
    assert!(prepared["start_call_ms"].as_f64().is_some(), "{j}");
    assert!(
        prepared["start_to_first_device_callback_ms"]
            .as_f64()
            .is_some(),
        "{j}"
    );
    assert!(
        prepared["device_callbacks_while_prepared"]
            .as_u64()
            .unwrap()
            > 0,
        "{j}"
    );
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
            hardware: false,
            pause_for: None,
            prepared: false,
            switch_audio: None,
            rewind_after: None,
            rewind_to: None,
            speed: None,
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
            hardware: false,
            pause_for: None,
            prepared: false,
            switch_audio: None,
            rewind_after: None,
            rewind_to: None,
            speed: None,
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

fn serve_reset_half(body: Vec<u8>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            let body = body.clone();
            std::thread::spawn(move || {
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request);
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: audio/webm\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes());
                let _ = socket.write_all(&body[..body.len() / 2]);
                let _ = socket.flush();
                reset_socket(&socket);
            });
        }
    });
    port
}

fn reset_socket(socket: &std::net::TcpStream) {
    let linger = libc::linger {
        l_onoff: 1,
        l_linger: 0,
    };
    let fd = socket.as_raw_fd();
    // SAFETY: fd is the socket of this live owned TcpStream, still open, and linger is a valid SO_LINGER value.
    unsafe {
        libc::setsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_LINGER,
            &linger as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::linger>() as libc::socklen_t,
        );
    }
}

#[test]
fn check_of_an_audio_stream_reset_by_the_server_reports_the_error() {
    lavapipe();
    if !common::ffmpeg_available() {
        return;
    }
    let dir = common::scratch_dir("probe-reset");
    let path = dir.join("audio.webm");
    let ok = Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("sine=frequency=440:sample_rate=48000:duration=4")
        .args(["-c:a", "libopus", "-b:a", "64k"])
        .arg(&path)
        .status()
        .ok()
        .filter(|s| s.success())
        .map(|_| path);
    let Some(path) = ok else {
        common::fixture_failed("the opus fixture could not be made");
        return;
    };
    let body = std::fs::read(&path).unwrap();
    let port = serve_reset_half(body);
    let url = format!("http://127.0.0.1:{port}/audio.webm");
    let report = check(
        &url,
        &CheckOptions {
            probe: masked(),
            seconds: 10.0,
            null_audio: true,
            software: true,
            hardware: false,
            pause_for: None,
            prepared: false,
            switch_audio: None,
            rewind_after: None,
            rewind_to: None,
            speed: None,
        },
    )
    .expect("check");
    let j = &report.json;
    assert!(
        j["audio"]["error"].is_string(),
        "the reset was not reported to the app: {j}"
    );
    let _ = std::fs::remove_file(&path);
}

#[test]
fn caps_reports_every_section_and_what_could_not_be_read() {
    lavapipe();
    let report = caps(&masked());
    let j = &report.json;
    for key in [
        "gpus",
        "video_decoders",
        "displays",
        "colour_pipelines",
        "audio",
        "unread",
    ] {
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
    assert!(
        j["audio"]["host"].as_str().is_some_and(|h| !h.is_empty()),
        "{j}"
    );
}

#[cfg(all(target_os = "linux", feature = "pipewire"))]
#[test]
fn the_default_linux_build_lists_the_pipewire_and_pulseaudio_hosts() {
    assert_eq!(cpal::HostId::PipeWire.name(), "PipeWire");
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
fn plan_prints_the_estimate_and_its_source_for_every_decoder_candidate() {
    lavapipe();
    let Some(clip) = hdr10_clip("estimate") else {
        return;
    };
    let report = plan(clip.to_str().unwrap(), &masked()).expect("plan");
    let options = report.json["plan"]["options"].as_array().unwrap();
    let threads = lumina_video_core::media_decoder::decoder_options().threads;
    let mut estimated = 0usize;
    for option in options {
        assert!(option.get("estimate_ms").is_some(), "{option}");
        assert!(option.get("estimate_source").is_some(), "{option}");
        assert!(option.get("cpu_share").is_some(), "{option}");
        if option["stage"] == "decoder" && option["option"] == "software hevc" {
            let ms = option["estimate_ms"].as_f64().expect("software estimate");
            assert!(ms > 0.0, "{option}");
            let stages = option["stages"].as_array().expect("stages");
            let names: Vec<_> = stages.iter().filter_map(|s| s["stage"].as_str()).collect();
            assert!(names.contains(&"decode"), "{option}");
            assert!(names.contains(&"upload"), "{option}");
            assert!(
                option["estimate_source"]
                    .as_str()
                    .is_some_and(|s| s.contains(&format!("on {threads} threads"))),
                "{option}"
            );
            assert!(
                option["cpu_share"].as_f64().is_some_and(|s| s > 0.0),
                "{option}"
            );
            estimated += 1;
        }
    }
    assert_eq!(estimated, 1, "{options:?}");
    let text = report.text();
    assert!(text.contains("estimate_ms: "), "{text}");
    assert!(text.contains("decode "), "{text}");
    assert!(text.contains("upload "), "{text}");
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
            hardware: false,
            pause_for: None,
            prepared: false,
            switch_audio: None,
            rewind_after: None,
            rewind_to: None,
            speed: None,
        },
    )
    .expect("check");
    let j = &report.json;
    assert_eq!(j["ten_bit_in_half_float_planes"], true, "{j}");
    assert_eq!(
        j["gpu_validation_errors"].as_array().unwrap().len(),
        0,
        "{j}"
    );
    assert!(j["failure"].is_null(), "{j}");
    assert!(j["video"]["frames_shown"].as_u64().unwrap() > 0, "{j}");
    assert!(j["video"]["frames_held"].is_u64());
    assert!(j["av_sync"]["samples"].is_u64());
    assert!(j["audio"]["underruns"].is_u64());
    assert_eq!(j["audio"]["null_output"], true);
    assert_eq!(j["audio"]["monotonic"]["backward_jumps"], 0);
    assert_eq!(j["decode_path"], "Some(Software)");
    assert_eq!(j["decoder"]["planned"], "software hevc", "{j}");
    assert_eq!(j["decoder"]["opened"], j["decoder"]["planned"], "{j}");
    let text = report.text();
    assert!(text.contains("planned: software hevc"), "{text}");
    assert!(text.contains("opened: software hevc"), "{text}");
    assert_eq!(j["plan"]["video"]["colour_path"], "TenBitInHalfFloat");
    let _ = std::fs::remove_file(clip);
}

#[test]
fn check_of_a_ten_bit_clip_no_hardware_decoder_takes_names_why_hardware_was_passed_over() {
    lavapipe();
    let Some(clip) = ten_bit_444_clip("reason") else {
        common::fixture_failed("ffmpeg could not make a 10 bit 4:4:4 VP9 clip");
        return;
    };
    let report = check(
        clip.to_str().unwrap(),
        &CheckOptions {
            probe: ProbeOptions::default(),
            seconds: 1.0,
            null_audio: true,
            software: false,
            hardware: false,
            pause_for: None,
            prepared: false,
            switch_audio: None,
            rewind_after: None,
            rewind_to: None,
            speed: None,
        },
    )
    .expect("check");
    let j = &report.json;
    assert_eq!(j["decode_path"], "Some(Software)", "{j}");
    let reason = j["decode_path_reason"].as_str().unwrap_or_default();
    assert!(
        !reason.contains("HardwareDisabledByHost"),
        "the reason says hardware was turned off, not why it was passed over: {reason}"
    );
    assert!(
        reason.contains("CapabilityQuery("),
        "the reason is not a capability query: {reason}"
    );
    #[cfg(feature = "hwmedia")]
    assert!(
        reason.contains("hwmedia"),
        "the reason names no hardware cause: {reason}"
    );
    let _ = std::fs::remove_file(clip);
}

fn surround_clip() -> Option<std::path::PathBuf> {
    let path = std::env::temp_dir().join(format!("lumina-probe-51-{}.mkv", std::process::id()));
    Command::new("ffmpeg")
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
        .arg("testsrc2=s=320x180:r=25:d=1")
        .args([
            "-f",
            "lavfi",
            "-i",
            "anullsrc=channel_layout=5.1:sample_rate=48000",
        ])
        .args(["-t", "1", "-c:v", "libx264", "-c:a", "ac3", "-b:a", "384k"])
        .arg(&path)
        .status()
        .ok()?
        .success()
        .then_some(path)
}

#[test]
fn plan_follows_the_modes_and_channel_limit_the_app_hands_it() {
    lavapipe();
    let Some(clip) = surround_clip() else {
        return;
    };
    let options = ProbeOptions {
        refresh_for: Some(lumina_video_core::probe::RefreshPolicy(
            std::sync::Arc::new(|_, _| vec![50_000]),
        )),
        sink_max_channels: Some(2),
        ..masked()
    };
    let report = plan(clip.to_str().unwrap(), &options).expect("plan");
    assert_eq!(report.json["plan"]["video"]["refresh_mhz"], 50_000);
    assert_eq!(report.json["plan"]["audio"]["channels"], 2);
    let _ = std::fs::remove_file(clip);
}

fn film_rate_clip(tag: &str, seconds: u32, first_pts: u32) -> Option<std::path::PathBuf> {
    let ext = if first_pts > 0 { "ts" } else { "mkv" };
    let path = std::env::temp_dir().join(format!(
        "lumina-probe-film-{tag}-{}.{ext}",
        std::process::id()
    ));
    let mut cmd = Command::new("ffmpeg");
    cmd.args([
        "-hide_banner",
        "-loglevel",
        "error",
        "-y",
        "-f",
        "lavfi",
        "-i",
    ])
    .arg(format!("testsrc2=s=320x180:r=24000/1001:d={seconds}"))
    .args(["-f", "lavfi", "-i"])
    .arg(format!(
        "sine=frequency=440:sample_rate=48000:duration={seconds}"
    ))
    .args(["-c:v", "libx264", "-pix_fmt", "yuv420p", "-g", "24"])
    .args(["-c:a", "ac3", "-ac", "2"]);
    if first_pts > 0 {
        cmd.args(["-output_ts_offset", &first_pts.to_string(), "-f", "mpegts"]);
    }
    let ok = cmd.arg(&path).status().ok()?.success();
    ok.then_some(path)
}

const SINK_CALLBACK_FRAMES: [u32; 3] = [240, 1024, 3072];

fn assert_shown_at_the_source_cadence(clip: &std::path::Path, start_secs: f64, frames: u32) {
    let report = check(
        clip.to_str().unwrap(),
        &CheckOptions {
            probe: ProbeOptions {
                start_secs,
                null_audio_frames: Some(frames),
                ..masked()
            },
            seconds: 4.0,
            null_audio: true,
            software: true,
            hardware: false,
            pause_for: None,
            prepared: false,
            switch_audio: None,
            rewind_after: None,
            rewind_to: None,
            speed: None,
        },
    )
    .expect("check");
    let j = &report.json;
    let case = format!("start {start_secs} s, {frames} frame callbacks");
    let video = &j["video"];
    let source_fps = video["source_fps"].as_f64().expect("source_fps");
    let period_ms = 1000.0 / source_fps;
    let callback_ms = j["audio"]["largest_callback_ms"]
        .as_f64()
        .expect("callback");
    assert!(
        callback_ms >= f64::from(frames) * 1000.0 / 48_000.0,
        "{case}: the sink ran {callback_ms} ms callbacks"
    );
    assert_eq!(video["frames_never_shown"], 0, "{case}: {video}");
    let p50 = video["interval_p50_ms"].as_f64().expect("p50");
    assert!(
        (p50 - period_ms).abs() <= period_ms / 4.0,
        "{case}: frames {period_ms:.1} ms apart are shown {p50:.1} ms apart: {video}"
    );
    let shown_fps = video["shown_fps"].as_f64().expect("shown_fps");
    let shown = video["frames_shown"].as_f64().expect("frames_shown");
    assert!(
        (shown_fps - source_fps).abs() <= 2.0 * source_fps / shown,
        "{case}: shown {shown_fps:.2} fps of a {source_fps:.2} fps source: {video}"
    );
    if let Some(hold_ms) = video["startup_hold_ms"].as_f64() {
        let wait_ms = video["clock_wait_ms"].as_f64().expect("clock_wait_ms");
        assert!(
            wait_ms <= callback_ms + 2.0 * period_ms,
            "{case}: the audio clock started {wait_ms:.1} ms after the picture: {video}"
        );
        assert!(
            hold_ms - wait_ms <= 2.25 * period_ms,
            "{case}: the first picture stayed {hold_ms:.1} ms with a {wait_ms:.1} ms clock wait: {video}"
        );
    }
    assert!(
        j["last_pts_s"].as_f64().expect("last pts") >= start_secs,
        "{case}: {j}"
    );
}

#[test]
fn a_stream_whose_first_pts_is_4569_s_is_shown_at_the_source_cadence_on_every_callback_size() {
    lavapipe();
    let Some(clip) = film_rate_clip("far", 8, 4569) else {
        common::fixture_failed("ffmpeg could not make the film rate clip");
        return;
    };
    for frames in SINK_CALLBACK_FRAMES {
        assert_shown_at_the_source_cadence(&clip, 0.0, frames);
    }
    let _ = std::fs::remove_file(clip);
}

#[test]
fn a_resume_far_into_a_file_is_shown_at_the_source_cadence_on_every_callback_size() {
    lavapipe();
    let Some(clip) = film_rate_clip("resume", 40, 0) else {
        common::fixture_failed("ffmpeg could not make the film rate clip");
        return;
    };
    for frames in SINK_CALLBACK_FRAMES {
        assert_shown_at_the_source_cadence(&clip, 30.0, frames);
    }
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
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
        ])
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
        (
            [["check", url.as_str()].as_slice(), &short].concat(),
            &url,
            true,
        ),
        (
            [["check"].as_slice(), &from_env, &short].concat(),
            &url,
            true,
        ),
        (["plan", refused.as_str()].to_vec(), &refused, false),
        (
            [["check"].as_slice(), &from_env, &["--null-audio"]].concat(),
            &refused,
            false,
        ),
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

fn serve_without_ranges(body: Vec<u8>, sized: bool, claims: &'static str) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
    let port = listener.local_addr().expect("addr").port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut socket) = stream else { continue };
            let body = body.clone();
            std::thread::spawn(move || {
                let mut request = [0u8; 4096];
                let _ = socket.read(&mut request);
                let length = if sized {
                    format!("Content-Length: {}\r\n", body.len())
                } else {
                    String::new()
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: video/x-matroska\r\n{length}{claims}Connection: close\r\n\r\n"
                );
                let _ = socket.write_all(head.as_bytes());
                let _ = socket.write_all(&body);
            });
        }
    });
    port
}

fn rewound_on_a_server_without_ranges(
    tag: &str,
    sized: bool,
    claims: &'static str,
) -> Option<serde_json::Value> {
    lavapipe();
    if !common::ffmpeg_available() {
        return None;
    }
    let Some(path) = av_clip(tag, 6) else {
        common::fixture_failed("the rewind fixture could not be made");
        return None;
    };
    let body = std::fs::read(&path).unwrap();
    let _ = std::fs::remove_file(&path);
    let port = serve_without_ranges(body, sized, claims);
    let report = check(
        &format!("http://127.0.0.1:{port}/clip.mkv"),
        &CheckOptions {
            probe: masked(),
            seconds: 5.0,
            null_audio: true,
            software: true,
            hardware: false,
            pause_for: None,
            prepared: false,
            switch_audio: None,
            rewind_after: Some(2.0),
            rewind_to: Some(1.0),
            speed: None,
        },
    )
    .expect("check");
    Some(report.json)
}

#[test]
fn a_rewind_while_playing_works_on_a_server_that_ignores_range() {
    let Some(j) = rewound_on_a_server_without_ranges("rewind-sized", true, "") else {
        return;
    };
    assert!(
        j["rewind"]["frames_after"].as_u64() > Some(10),
        "{} {}",
        j["rewind"],
        j["failure"]
    );
    assert!(j["failure"].is_null(), "{}", j["failure"]);
}

#[test]
fn a_rewind_works_on_a_server_that_claims_ranges_and_ignores_them() {
    let claim = "Accept-Ranges: bytes\r\n";
    let Some(j) = rewound_on_a_server_without_ranges("rewind-claimed", true, claim) else {
        return;
    };
    assert!(
        j["rewind"]["frames_after"].as_u64() > Some(10),
        "{} {}",
        j["rewind"],
        j["failure"]
    );
    assert!(j["failure"].is_null(), "{}", j["failure"]);
}

#[test]
fn a_rewind_with_no_length_and_no_range_works() {
    let Some(j) = rewound_on_a_server_without_ranges("rewind-unsized", false, "") else {
        return;
    };
    assert!(
        j["rewind"]["frames_after"].as_u64() > Some(10),
        "{} {}",
        j["rewind"],
        j["failure"]
    );
    assert!(j["failure"].is_null(), "{}", j["failure"]);
}
