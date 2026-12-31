use std::io::{BufRead, Write};
use std::os::fd::{FromRawFd, OwnedFd, RawFd};
use std::process::ExitCode;

use lumina_video_core::capabilities::GpuSelection;
use lumina_video_core::gpu_video::FieldRoute;
use lumina_video_core::media_info::redact_credentials;
use lumina_video_core::probe::{
    caps, check, dmabuf_probe, measure_audio, passthrough_report, passthrough_table, plan,
    read_rate, CheckOptions, ProbeOptions, Report,
};

const USAGE: &str = "usage: lumina-probe caps|passthrough|plan SOURCE|check SOURCE|start SOURCE|read SOURCE|measure-audio|dmabuf-probe|hdr-colours [--url-env NAME] [--seconds N] [--start SECONDS] [--pause-for SECONDS] [--rewind-after SECONDS] [--rewind-to SECONDS] [--speed X] [--subtitles TRACK|FILE|URL] [--null-audio] [--null-audio-frames N] [--software] [--hardware] [--prepared] [--variant-height PX] [--output WxH] [--field-route direct|picture] [--json] [--mask-16bit] [--gpu-bus PCI] [--history FILE] [--drm-dir DIR] [--asound-dir DIR] [--audio-preference auto|pcm|passthrough] [--audio-host pipewire|pulseaudio|alsa]\npassthrough lists every audio route (HDMI sink, S/PDIF, platform pipeline) and whether it takes Dolby Digital, DD+, DTS, DTS-HD, TrueHD, Atmos and DTS:X, with the reason when not; --drm-dir and --asound-dir read another tree than /sys/class/drm and /proc/asound.\nSOURCE is a file or an http URL; --url-env NAME reads it from the environment variable NAME. Credentials in URLs are printed as REDACTED. --output sets the size check draws into, --field-route forces how deinterlaced fields reach it. hdr-colours draws red, green, blue and white as NV12 and P010 through the renderer into an Rgb10a2Unorm Bt2100Pq target and prints the 10 bit codes against the CPU reference, exiting 1 when one differs by more than 2 codes.";

struct Parsed {
    command: String,
    source: Option<String>,
    json: bool,
    seconds: f64,
    null_audio: bool,
    software: bool,
    hardware: bool,
    pause_for: Option<f64>,
    rewind_after: Option<f64>,
    rewind_to: Option<f64>,
    speed: Option<f32>,
    prepared: bool,
    history: Option<std::path::PathBuf>,
    drm_dir: std::path::PathBuf,
    asound_dir: std::path::PathBuf,
    preference: lumina_video_core::audio_policy::OutputPreference,
    selection: GpuSelection,
    variant_height: Option<u32>,
    output_size: Option<(u32, u32)>,
    field_route: Option<FieldRoute>,
    start_secs: f64,
    null_audio_frames: Option<u32>,
    subtitles: Option<lumina_video_core::probe::SubtitleChoice>,
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut it = args.iter();
    let command = it.next().ok_or(USAGE)?.clone();
    if !matches!(
        command.as_str(),
        "caps"
            | "passthrough"
            | "plan"
            | "check"
            | "start"
            | "read"
            | "measure-audio"
            | "dmabuf-probe"
            | "hdr-colours"
    ) {
        return Err(USAGE.into());
    }
    let mut p = Parsed {
        command,
        source: None,
        json: false,
        seconds: 3.0,
        null_audio: false,
        software: false,
        hardware: false,
        pause_for: None,
        rewind_after: None,
        rewind_to: None,
        speed: None,
        prepared: false,
        history: None,
        drm_dir: "/sys/class/drm".into(),
        asound_dir: "/proc/asound".into(),
        preference: Default::default(),
        selection: GpuSelection::default(),
        variant_height: None,
        output_size: None,
        field_route: None,
        start_secs: 0.0,
        null_audio_frames: None,
        subtitles: None,
    };
    let set_source = |p: &mut Parsed, value: String| {
        if p.source.replace(value).is_some() {
            Err(format!("more than one SOURCE\n{USAGE}"))
        } else {
            Ok(())
        }
    };
    while let Some(a) = it.next() {
        match a.as_str() {
            "--json" => p.json = true,
            "--null-audio" => p.null_audio = true,
            "--software" => p.software = true,
            "--hardware" => p.hardware = true,
            "--prepared" => p.prepared = true,
            "--variant-height" => {
                p.variant_height = Some(
                    it.next()
                        .and_then(|v| v.parse().ok())
                        .ok_or("--variant-height needs a number")?,
                )
            }
            "--output" => {
                p.output_size = Some(
                    it.next()
                        .and_then(|v| v.split_once('x'))
                        .and_then(|(w, h)| Some((w.parse().ok()?, h.parse().ok()?)))
                        .filter(|(w, h): &(u32, u32)| *w > 0 && *h > 0)
                        .ok_or("--output needs WIDTHxHEIGHT")?,
                )
            }
            "--field-route" => {
                p.field_route = Some(match it.next().map(String::as_str) {
                    Some("direct") => FieldRoute::Direct,
                    Some("picture") => FieldRoute::Picture,
                    _ => return Err("--field-route needs direct or picture".into()),
                })
            }
            "--history" => {
                p.history = Some(it.next().ok_or("--history needs a file")?.into());
            }
            "--drm-dir" => p.drm_dir = it.next().ok_or("--drm-dir needs a folder")?.into(),
            "--audio-preference" => {
                p.preference = match it.next().map(String::as_str) {
                    Some("auto") => lumina_video_core::audio_policy::OutputPreference::Auto,
                    Some("pcm") => lumina_video_core::audio_policy::OutputPreference::PreferPcm,
                    Some("passthrough") => {
                        lumina_video_core::audio_policy::OutputPreference::PreferPassthrough
                    }
                    _ => return Err("--audio-preference needs auto, pcm or passthrough".into()),
                }
            }
            "--audio-host" => force_audio_host(it.next().ok_or("--audio-host needs a host name")?)?,
            "--asound-dir" => p.asound_dir = it.next().ok_or("--asound-dir needs a folder")?.into(),
            "--url-env" => {
                let name = it.next().ok_or("--url-env needs a variable name")?;
                let value = std::env::var(name)
                    .ok()
                    .filter(|v| !v.is_empty())
                    .ok_or_else(|| {
                        format!("--url-env: the environment variable {name} is not set")
                    })?;
                set_source(&mut p, value)?;
            }
            "--mask-16bit" => p.selection.masked |= wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
            "--seconds" => {
                p.seconds = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|s: &f64| *s > 0.0)
                    .ok_or("--seconds needs a positive number")?
            }
            "--start" => {
                p.start_secs = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|s: &f64| *s >= 0.0)
                    .ok_or("--start needs a position in seconds")?
            }
            "--null-audio-frames" => {
                p.null_audio_frames = Some(
                    it.next()
                        .and_then(|v| v.parse().ok())
                        .filter(|frames: &u32| *frames > 0)
                        .ok_or("--null-audio-frames needs a positive number of frames")?,
                )
            }
            "--pause-for" => {
                p.pause_for = Some(
                    it.next()
                        .and_then(|v| v.parse().ok())
                        .filter(|s: &f64| *s > 0.0)
                        .ok_or("--pause-for needs a positive number of seconds")?,
                )
            }
            "--rewind-after" => {
                p.rewind_after = Some(
                    it.next()
                        .and_then(|v| v.parse().ok())
                        .filter(|s: &f64| *s > 0.0)
                        .ok_or("--rewind-after needs a positive number of seconds")?,
                )
            }
            "--speed" => {
                p.speed = Some(
                    it.next()
                        .and_then(|v| v.parse().ok())
                        .filter(|s: &f32| (0.25..=4.0).contains(s))
                        .ok_or("--speed needs a number from 0.25 to 4")?,
                )
            }
            "--subtitles" => {
                p.subtitles = Some(
                    it.next()
                        .ok_or("--subtitles needs a track number, a file or a URL")?
                        .as_str()
                        .into(),
                )
            }
            "--rewind-to" => {
                p.rewind_to = Some(
                    it.next()
                        .and_then(|v| v.parse().ok())
                        .filter(|s: &f64| *s >= 0.0 && s.is_finite())
                        .ok_or("--rewind-to needs a position in seconds")?,
                )
            }
            "--gpu-bus" => {
                p.selection.pci_bus = Some(it.next().ok_or("--gpu-bus needs a value")?.clone())
            }
            other if other.starts_with("--") => {
                return Err(format!("unknown option {other}\n{USAGE}"))
            }
            other => set_source(&mut p, other.to_string())?,
        }
    }
    if !matches!(
        p.command.as_str(),
        "caps" | "passthrough" | "measure-audio" | "dmabuf-probe" | "hdr-colours"
    ) && p.source.is_none()
    {
        return Err(USAGE.into());
    }
    Ok(p)
}

#[cfg(feature = "device-audio")]
fn force_audio_host(name: &str) -> Result<(), String> {
    lumina_video_core::audio_output::set_host_named(name)
}

#[cfg(not(feature = "device-audio"))]
fn force_audio_host(_name: &str) -> Result<(), String> {
    Err("--audio-host needs the device-audio feature".into())
}

fn print(report: &Report, json: bool) {
    let out = if json {
        serde_json::to_string_pretty(&report.json).unwrap_or_default() + "\n"
    } else {
        report.text()
    };
    print!("{}", redact_credentials(&out));
}

struct RedactedStderr {
    saved: OwnedFd,
    pump: std::thread::JoinHandle<()>,
}

const STDERR: RawFd = 2;

fn redact_stderr() -> Option<RedactedStderr> {
    let (read, write) = std::io::pipe().ok()?;
    let (read, write) = (OwnedFd::from(read), OwnedFd::from(write));
    // SAFETY: STDERR is open for the life of the process; dup returns a new descriptor we own.
    let saved = unsafe { libc::dup(STDERR) };
    if saved < 0 {
        return None;
    }
    // SAFETY: dup returned a fresh open descriptor that nothing else owns.
    let saved = unsafe { OwnedFd::from_raw_fd(saved) };
    let mut sink = std::fs::File::from(saved.try_clone().ok()?);
    // SAFETY: write is an open pipe end; dup2 points STDERR at it and leaves write owned here.
    if unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&write), STDERR) } < 0 {
        return None;
    }
    drop(write);
    let pump = std::thread::spawn(move || {
        let reader = std::io::BufReader::new(std::fs::File::from(read));
        for line in reader.split(b'\n').map_while(Result::ok) {
            let line = redact_credentials(&String::from_utf8_lossy(&line));
            let _ = writeln!(sink, "{line}");
        }
    });
    Some(RedactedStderr { saved, pump })
}

impl RedactedStderr {
    fn finish(self) {
        let _ = std::io::stderr().flush();
        // SAFETY: saved is an open descriptor of the original stderr; dup2 restores it and closes the pipe's write end.
        unsafe { libc::dup2(std::os::fd::AsRawFd::as_raw_fd(&self.saved), STDERR) };
        let _ = self.pump.join();
    }
}

fn init_logging() {
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("warn"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();
}

fn run(p: Parsed) -> ExitCode {
    let history = p
        .history
        .clone()
        .or_else(|| std::env::var_os("LUMINA_AUDIO_HISTORY").map(Into::into));
    let probe = ProbeOptions {
        audio_history: history.clone(),
        selection: p.selection.clone(),
        variant_height: p.variant_height,
        output_size: p.output_size,
        field_route: p.field_route,
        start_secs: p.start_secs,
        null_audio_frames: p.null_audio_frames,
        subtitles: p.subtitles.clone(),
        drm_dir: Some(p.drm_dir.clone()),
        asound_dir: Some(p.asound_dir.clone()),
        preference: p.preference,
        decoder_override: match (p.software, p.hardware) {
            (true, false) => Some(lumina_video_core::playback_plan::DecoderOverride::Software),
            (false, true) => Some(lumina_video_core::playback_plan::DecoderOverride::Hardware),
            _ => None,
        },
        ..ProbeOptions::default()
    };
    let source = p.source.clone().unwrap_or_default();
    tracing::info!(
        "lumina-probe {} {} {}",
        env!("CARGO_PKG_VERSION"),
        p.command,
        redact_credentials(&source)
    );
    let result = match p.command.as_str() {
        "caps" => Ok(caps(&probe)),
        "passthrough" => Ok(passthrough_report(&p.drm_dir, &p.asound_dir)),
        "measure-audio" => measure_audio(p.seconds as u64, history.as_deref()),
        "plan" => plan(&source, &probe),
        "read" => read_rate(&source, p.start_secs as u64, p.seconds),
        "start" => {
            lumina_video_core::audio_output::set_null_output(p.null_audio);
            lumina_video_core::frame_play::check(
                &source,
                p.preference,
                None,
                std::time::Duration::from_secs_f64(p.seconds),
                p.variant_height,
            )
        }
        "dmabuf-probe" => dmabuf_probe(&probe),
        "hdr-colours" => lumina_video_core::hdr_colours::probe(&probe),
        _ => check(
            &source,
            &CheckOptions {
                probe,
                seconds: p.seconds,
                null_audio: p.null_audio,
                software: p.software,
                hardware: p.hardware,
                pause_for: p.pause_for,
                prepared: p.prepared,
                switch_audio: None,
                rewind_after: p.rewind_after,
                rewind_to: p.rewind_to,
                speed: p.speed,
            },
        ),
    };
    match result {
        Ok(r) if p.command == "passthrough" && !p.json => {
            print!("{}", passthrough_table(&r));
            ExitCode::SUCCESS
        }
        Ok(r) => {
            print(&r, p.json);
            if p.command == "hdr-colours" && r.json["ok"] != serde_json::Value::Bool(true) {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        Err(e) => {
            let e = redact_credentials(&e);
            tracing::error!("{e}");
            eprintln!("{e}");
            ExitCode::from(1)
        }
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let redacted = redact_stderr();
    init_logging();
    let code = match parse(&args) {
        Ok(p) => run(p),
        Err(e) => {
            eprintln!("{}", redact_credentials(&e));
            ExitCode::from(2)
        }
    };
    let _ = std::io::stdout().flush();
    if let Some(r) = redacted {
        r.finish();
    }
    code
}
