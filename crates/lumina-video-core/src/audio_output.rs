use std::sync::Mutex;

use cpal::traits::{DeviceTrait, HostTrait};

static PREFERRED: Mutex<Option<String>> = Mutex::new(None);
static NULL_OUTPUT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_null_output(on: bool) {
    NULL_OUTPUT.store(on, std::sync::atomic::Ordering::SeqCst);
}

pub fn null_output() -> bool {
    NULL_OUTPUT.load(std::sync::atomic::Ordering::SeqCst)
        || std::env::var_os("LUMINA_NULL_AUDIO").is_some()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputDevice {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

static PREFERRED_HOST: Mutex<Option<cpal::HostId>> = Mutex::new(None);

pub fn set_host(id: Option<cpal::HostId>) {
    *PREFERRED_HOST.lock().unwrap_or_else(|e| e.into_inner()) = id;
}

static REJECTED_HOSTS: Mutex<Vec<cpal::HostId>> = Mutex::new(Vec::new());

fn usable_host(
    wanted: cpal::HostId,
    available: &[cpal::HostId],
    rejected: &[cpal::HostId],
) -> cpal::HostId {
    if !rejected.contains(&wanted) {
        return wanted;
    }
    available
        .iter()
        .copied()
        .find(|h| !rejected.contains(h))
        .unwrap_or(wanted)
}

fn reject(rejected: &mut Vec<cpal::HostId>, id: cpal::HostId, available: &[cpal::HostId]) -> bool {
    if !rejected.contains(&id) {
        rejected.push(id);
    }
    available.iter().any(|h| !rejected.contains(h))
}

pub fn reject_host(id: cpal::HostId, reason: &str) -> bool {
    let mut rejected = REJECTED_HOSTS.lock().unwrap_or_else(|e| e.into_inner());
    let another_left = reject(&mut rejected, id, &cpal::available_hosts());
    tracing::warn!(
        "Audio host {} rejected: {reason}; {}",
        id.name(),
        if another_left {
            "trying the next host"
        } else {
            "no host left to try"
        }
    );
    another_left
}

fn usable_now(wanted: cpal::HostId) -> cpal::HostId {
    let rejected = REJECTED_HOSTS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    usable_host(wanted, &cpal::available_hosts(), &rejected)
}

#[cfg(target_os = "linux")]
fn connect_host(id: cpal::HostId) -> Result<cpal::Host, cpal::Error> {
    if id.name() != "PulseAudio" {
        return cpal::host_from_id(id);
    }
    let host = crate::pulse_clients::handshake()
        .map_err(|e| cpal::Error::with_message(cpal::ErrorKind::HostUnavailable, e))
        .and_then(|()| cpal::host_from_id(id));
    let open = crate::pulse_clients::open_connections();
    match &host {
        Ok(_) => {
            tracing::info!("PulseAudio client opened, {open} connections open in this process")
        }
        Err(e) => tracing::warn!(
            "PulseAudio client not opened: {e}, {open} connections open in this process"
        ),
    }
    host
}

#[cfg(not(target_os = "linux"))]
fn connect_host(id: cpal::HostId) -> Result<cpal::Host, cpal::Error> {
    cpal::host_from_id(id)
}

#[cfg(target_os = "linux")]
fn last_resort_host() -> cpal::Host {
    cpal::host_from_id(cpal::HostId::Alsa).unwrap_or_else(|_| cpal::default_host())
}

#[cfg(not(target_os = "linux"))]
fn last_resort_host() -> cpal::Host {
    cpal::default_host()
}

fn replace_rejected(wanted: cpal::HostId) -> cpal::Host {
    connect_host(usable_now(wanted)).unwrap_or_else(|_| last_resort_host())
}

fn open_failure(id: cpal::HostId, error: &cpal::Error) -> Option<String> {
    (id.name() == "PulseAudio").then(|| format!("audio server refused the connection: {error}"))
}

pub(crate) fn output_host() -> Result<cpal::Host, String> {
    let forced = *PREFERRED_HOST.lock().unwrap_or_else(|e| e.into_inner());
    let id = match forced {
        Some(id) => id,
        None => usable_now(system_host_id()),
    };
    match connect_host(id) {
        Ok(host) => Ok(host),
        Err(e) => match open_failure(id, &e) {
            Some(refused) => {
                tracing::error!("{refused}");
                Err(refused)
            }
            None => Ok(system_host()),
        },
    }
}

pub fn set_host_named(name: &str) -> Result<(), String> {
    let id = name
        .parse::<cpal::HostId>()
        .map_err(|e| format!("{name}: {e}"))?;
    set_host(Some(id));
    Ok(())
}

fn forced_host() -> Option<cpal::Host> {
    let id = (*PREFERRED_HOST.lock().unwrap_or_else(|e| e.into_inner()))?;
    match connect_host(id) {
        Ok(host) => Some(host),
        Err(e) => {
            tracing::warn!("requested audio host {} unavailable: {e}", id.name());
            None
        }
    }
}

pub fn prefer_named(name: &str) {
    set_preferred_output(find_output_id(name));
}

pub fn prefer_alsa(pcm: &str) {
    set_preferred_output(Some(alsa_output_id(pcm)));
}

pub fn prefer_default() {
    set_preferred_output(None);
}

pub fn set_preferred_output(id: Option<String>) {
    *PREFERRED.lock().unwrap_or_else(|e| e.into_inner()) = id;
}

pub fn preferred_output() -> Option<String> {
    PREFERRED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

pub fn output_devices() -> Vec<OutputDevice> {
    let host = system_host();
    let default_id = host
        .default_output_device()
        .and_then(|d| d.id().ok())
        .map(|i| i.to_string());
    let Ok(devices) = host.output_devices() else {
        return Vec::new();
    };
    let listed = devices
        .filter_map(|d| {
            let id = d.id().ok()?.to_string();
            let description = d.description().ok();
            let way = description
                .as_ref()
                .map_or(cpal::DeviceDirection::Unknown, |x| x.direction());
            let name = description.map_or_else(|| id.clone(), |x| x.name().to_string());
            let listed = OutputDevice {
                is_default: default_id.as_deref() == Some(id.as_str()),
                id,
                name,
            };
            Some((listed, way))
        })
        .collect();
    tidy(&host, listed)
}

#[cfg(target_os = "linux")]
fn tidy(
    host: &cpal::Host,
    listed: Vec<(OutputDevice, cpal::DeviceDirection)>,
) -> Vec<OutputDevice> {
    if host.id().name() != "PipeWire" {
        return listed.into_iter().map(|(d, _)| d).collect();
    }
    let default = pulse_default_sink().and_then(|d| Some(d.id().ok()?.to_string()));
    sinks_only(listed, default.as_deref())
}

#[cfg(not(target_os = "linux"))]
fn tidy(
    _host: &cpal::Host,
    listed: Vec<(OutputDevice, cpal::DeviceDirection)>,
) -> Vec<OutputDevice> {
    listed.into_iter().map(|(d, _)| d).collect()
}

pub fn alsa_output_id(pcm: &str) -> String {
    let playable = match pcm.strip_prefix("hw:") {
        Some(rest) => format!("plughw:{rest}"),
        None => pcm.to_string(),
    };
    format!("alsa:{playable}")
}

pub fn find_output_id(needle: &str) -> Option<String> {
    find_in(needle, &output_devices())
}

fn find_in(needle: &str, listed: &[OutputDevice]) -> Option<String> {
    let exact = listed
        .iter()
        .find(|d| d.id == needle || d.id.ends_with(&format!(":{needle}")));
    exact
        .or_else(|| listed.iter().find(|d| d.id.contains(needle)))
        .map(|d| d.id.clone())
}

pub fn choose_device_id<'a>(
    wanted: Option<&str>,
    listed: &'a [OutputDevice],
) -> Option<&'a OutputDevice> {
    wanted.and_then(|w| listed.iter().find(|d| same_device(w, &d.id)))
}

pub const PULSE_SOCKET_CANDIDATES: [&str; 2] = ["/var/run/pulse/native", "/run/pulse/native"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PulseChoice {
    FromEnvironment(String),
    Found(std::path::PathBuf),
    Unavailable(Vec<String>),
}

#[cfg(unix)]
pub fn probe_pulse_socket(path: &std::path::Path) -> Result<(), String> {
    std::os::unix::net::UnixStream::connect(path)
        .map(|_| ())
        .map_err(|e| format!("{}: {e}", path.display()))
}

#[cfg(not(unix))]
pub fn probe_pulse_socket(path: &std::path::Path) -> Result<(), String> {
    Err(format!(
        "{}: no unix sockets on this platform",
        path.display()
    ))
}

pub fn choose_pulse_server(
    pulse_server: Option<&str>,
    xdg_runtime_dir: Option<&str>,
    candidates: &[std::path::PathBuf],
    probe: impl Fn(&std::path::Path) -> Result<(), String>,
) -> PulseChoice {
    if let Some(server) = pulse_server.filter(|s| !s.is_empty()) {
        return PulseChoice::FromEnvironment(server.to_string());
    }
    let mut all: Vec<std::path::PathBuf> = Vec::new();
    if let Some(dir) = xdg_runtime_dir.filter(|d| !d.is_empty()) {
        all.push(std::path::Path::new(dir).join("pulse/native"));
    }
    all.extend(candidates.iter().cloned());
    let mut reasons = Vec::new();
    for path in all {
        match probe(&path) {
            Ok(()) => return PulseChoice::Found(path),
            Err(reason) => reasons.push(reason),
        }
    }
    PulseChoice::Unavailable(reasons)
}

pub fn dead_end_warning(host: &str, choice: &PulseChoice) -> Option<String> {
    if host == "ALSA" {
        if let PulseChoice::FromEnvironment(_) | PulseChoice::Found(_) = choice {
            return Some(format!(
                "audio host ALSA chosen while a PulseAudio server is reachable ({choice:?}): sound sent to ALSA may never reach the speakers"
            ));
        }
    }
    None
}

#[cfg(target_os = "linux")]
pub const HOST_ORDER: &[cpal::HostId] = &[
    #[cfg(feature = "pipewire")]
    cpal::HostId::PipeWire,
    cpal::HostId::PulseAudio,
    cpal::HostId::Alsa,
];

#[cfg(target_os = "linux")]
fn host_refusal(id: cpal::HostId, pulse: &PulseChoice) -> Option<String> {
    if id == cpal::HostId::PulseAudio {
        if let PulseChoice::Unavailable(reasons) = pulse {
            return Some(format!(
                "PulseAudio: no server socket ({})",
                reasons.join("; ")
            ));
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn absent_reason(id: cpal::HostId) -> &'static str {
    match id.name() {
        "PipeWire" => "no pipewire-0 socket in PIPEWIRE_RUNTIME_DIR or XDG_RUNTIME_DIR",
        "PulseAudio" => "no server socket cpal can write to",
        _ => "not available on this system",
    }
}

#[cfg(target_os = "linux")]
fn has_sink_node(listed: &[(String, cpal::DeviceDirection)]) -> bool {
    listed
        .iter()
        .any(|(id, way)| *way == cpal::DeviceDirection::Duplex && id != "pipewire:sink_default")
}

#[cfg(target_os = "linux")]
fn pulse_server_answers() -> bool {
    std::env::var("PULSE_SERVER").is_ok_and(|server| {
        let path = server.strip_prefix("unix:").unwrap_or(&server);
        probe_pulse_socket(std::path::Path::new(path)).is_ok()
    })
}

#[cfg(target_os = "linux")]
fn open_host(id: cpal::HostId) -> Result<(), String> {
    let host = match connect_host(id) {
        Ok(host) => host,
        Err(e) if pulse_server_answers() && open_failure(id, &e).is_some() => return Ok(()),
        Err(e) => return Err(e.to_string()),
    };
    if id.name() != "PipeWire" {
        return Ok(());
    }
    let listed: Vec<(String, cpal::DeviceDirection)> = host
        .devices()
        .map_err(|e| e.to_string())?
        .filter_map(|d| Some((d.id().ok()?.to_string(), d.description().ok()?.direction())))
        .collect();
    if has_sink_node(&listed) {
        Ok(())
    } else {
        Err("the PipeWire graph has no audio sink".into())
    }
}

#[cfg(target_os = "linux")]
fn alias_channels(pulse_default: Option<u16>, sinks: &[u16]) -> Option<u16> {
    pulse_default.or(match sinks {
        [only] => Some(*only),
        _ => None,
    })
}

#[cfg(target_os = "linux")]
fn pulse_default_sink() -> Option<cpal::Device> {
    connect_host(cpal::HostId::PulseAudio)
        .ok()?
        .default_output_device()
}

#[cfg(target_os = "linux")]
fn default_sink_name(device: &cpal::Device) -> Option<String> {
    if device.id().ok()?.to_string() != "pipewire:output_default" {
        return None;
    }
    Some(pulse_default_sink()?.description().ok()?.name().to_string())
}

#[cfg(not(target_os = "linux"))]
fn default_sink_name(_device: &cpal::Device) -> Option<String> {
    None
}

#[cfg(target_os = "linux")]
pub(crate) fn default_sink_channels(device: &cpal::Device) -> Option<u16> {
    if device.id().ok()?.to_string() != "pipewire:output_default" {
        return None;
    }
    let pulse = pulse_default_sink().and_then(|sink| sink.default_output_config().ok());
    let host = connect_host(device.id().ok()?.host()).ok()?;
    let sinks: Vec<u16> = host
        .output_devices()
        .ok()?
        .filter(|d| {
            d.id()
                .is_ok_and(|i| i.to_string() != "pipewire:sink_default")
                && d.description()
                    .is_ok_and(|x| x.direction() == cpal::DeviceDirection::Duplex)
        })
        .filter_map(|d| Some(d.default_output_config().ok()?.channels()))
        .collect();
    alias_channels(pulse.map(|c| c.channels()), &sinks).map(usable_channels)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn default_sink_channels(_device: &cpal::Device) -> Option<u16> {
    None
}

#[cfg(target_os = "linux")]
fn choose_host(
    order: &[cpal::HostId],
    available: &[cpal::HostId],
    pulse: &PulseChoice,
    open: impl Fn(cpal::HostId) -> Result<(), String>,
) -> (cpal::HostId, Vec<String>) {
    let mut rejected: Vec<String> = Vec::new();
    for id in order {
        if let Some(why) = host_refusal(*id, pulse) {
            rejected.push(why);
            continue;
        }
        if !available.contains(id) {
            rejected.push(format!("{}: {}", id.name(), absent_reason(*id)));
            continue;
        }
        match open(*id) {
            Ok(()) => return (*id, rejected),
            Err(e) => rejected.push(format!("{}: open failed: {e}", id.name())),
        }
    }
    let fallback = order.last().copied().unwrap_or(cpal::HostId::Alsa);
    (fallback, rejected)
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub fn system_host() -> cpal::Host {
    forced_host().unwrap_or_else(|| replace_rejected(system_host_id()))
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn system_host_id() -> cpal::HostId {
    static CHOSEN: std::sync::OnceLock<cpal::HostId> = std::sync::OnceLock::new();
    let id = *CHOSEN.get_or_init(|| {
        let candidates: Vec<std::path::PathBuf> = PULSE_SOCKET_CANDIDATES
            .iter()
            .map(std::path::PathBuf::from)
            .collect();
        let choice = choose_pulse_server(
            std::env::var("PULSE_SERVER").ok().as_deref(),
            std::env::var("XDG_RUNTIME_DIR").ok().as_deref(),
            &candidates,
            probe_pulse_socket,
        );
        if let PulseChoice::Found(path) = &choice {
            unsafe { std::env::set_var("PULSE_SERVER", format!("unix:{}", path.display())) };
        }
        let hosts = cpal::available_hosts();
        let (chosen, rejected) = choose_host(HOST_ORDER, &hosts, &choice, open_host);
        let name = chosen.name();
        tracing::info!("Audio host {name} chosen from {hosts:?}, PulseAudio server {choice:?}");
        for r in &rejected {
            if r.contains("open failed") {
                tracing::error!("Audio host rejected: {r}");
            } else {
                tracing::info!("Audio host rejected: {r}");
            }
        }
        if let Some(w) = dead_end_warning(name, &choice) {
            tracing::warn!("{w}");
        }
        chosen
    });
    id
}

#[cfg(not(target_os = "linux"))]
pub fn system_host() -> cpal::Host {
    forced_host().unwrap_or_else(|| replace_rejected(system_host_id()))
}

#[cfg(not(target_os = "linux"))]
fn system_host_id() -> cpal::HostId {
    cpal::default_host().id()
}

pub(crate) fn ends_stream(kind: cpal::ErrorKind) -> bool {
    !matches!(
        kind,
        cpal::ErrorKind::Xrun | cpal::ErrorKind::DeviceChanged | cpal::ErrorKind::RealtimeDenied
    )
}

pub(crate) fn usable_channels(reported: u16) -> u16 {
    match reported {
        0 => 2,
        n => n,
    }
}

#[cfg(target_os = "linux")]
fn sinks_only(
    listed: Vec<(OutputDevice, cpal::DeviceDirection)>,
    pulse_default: Option<&str>,
) -> Vec<OutputDevice> {
    let mut sinks: Vec<(OutputDevice, cpal::DeviceDirection)> = listed
        .into_iter()
        .filter(|(d, way)| {
            d.id == "pipewire:output_default"
                || (*way == cpal::DeviceDirection::Duplex && d.id != "pipewire:sink_default")
        })
        .collect();
    let default = sinks
        .iter()
        .position(|(d, _)| pulse_default.is_some_and(|p| same_device(p, &d.id)));
    if let Some((d, _)) = default.and_then(|i| sinks.get_mut(i)) {
        d.is_default = true;
        sinks.retain(|(d, _)| d.id != "pipewire:output_default");
    }
    sinks.into_iter().map(|(d, _)| d).collect()
}

fn same_device(wanted: &str, listed: &str) -> bool {
    let node = |id: &str| {
        id.strip_prefix("pulseaudio:")
            .or_else(|| id.strip_prefix("pipewire:"))
            .map(str::to_string)
    };
    wanted == listed || node(wanted).is_some_and(|n| node(listed) == Some(n))
}

fn find_device(host: &cpal::Host, wanted: &str) -> Option<cpal::Device> {
    host.output_devices()
        .ok()?
        .find(|d| d.id().is_ok_and(|i| same_device(wanted, &i.to_string())))
}

pub(crate) fn open_output_device(host: &cpal::Host) -> Result<cpal::Device, String> {
    if let Some(wanted) = preferred_output() {
        match find_device(host, &wanted) {
            Some(d) => return Ok(d),
            None => tracing::warn!("audio output {wanted} not found, using the system default"),
        }
    }
    host.default_output_device()
        .ok_or_else(|| "No audio output device available".to_string())
}

pub fn device_name_of(device: &cpal::Device) -> String {
    default_sink_name(device).unwrap_or_else(|| {
        device
            .description()
            .map(|d| d.name().to_string())
            .or_else(|_| device.id().map(|i| i.to_string()))
            .unwrap_or_else(|_| "unknown".to_string())
    })
}

pub fn tone(seconds: f32, hz: f32, level: f32, rate: u32, channels: u16) -> Vec<f32> {
    let frames = (seconds * rate as f32) as usize;
    (0..frames)
        .flat_map(|i| {
            let v = (i as f32 * hz * std::f32::consts::TAU / rate as f32).sin() * level;
            std::iter::repeat_n(v, usize::from(channels.max(1)))
        })
        .collect()
}

pub fn play_test_tone(
    device_id: Option<&str>,
    policy: &crate::audio_buffer::AudioBufferPolicy,
) -> Result<(), String> {
    use crate::audio::AudioHandle;
    use crate::audio_ring_buffer::RingBufferConfig;

    let host = output_host()?;
    let device = match device_id {
        Some(id) => find_device(&host, id).ok_or_else(|| format!("{id}: no such audio output"))?,
        None => open_output_device(&host)?,
    };
    let handle = AudioHandle::new();
    let (mut player, producer) = crate::audio::AudioPlayer::new_ring_buffer_on_device(
        device,
        RingBufferConfig::for_vod(48_000, 2),
        Some(handle.clone()),
        None,
        2,
        policy,
    )?;
    let rate = player.device_sample_rate();
    let channels = player.channels();
    handle.set_audio_format(rate, u32::from(channels));
    handle.set_audio_base_pts(std::time::Duration::ZERO);
    handle.start_playback_epoch();
    player.play();
    let samples = tone(1.0, 440.0, 0.3, rate, channels);
    for chunk in samples.chunks(4096) {
        while producer.fill_level() + chunk.len() > producer.capacity() {
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        producer.write(chunk);
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while handle.samples_played() < samples.len() as u64 && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    if handle.samples_played() == 0
        && !crate::audio_buffer::output_accepted(samples.len(), producer.fill_level())
    {
        return Err("the output accepted no samples".to_string());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::{Path, PathBuf};

    fn pretend_only(live: &'static str) -> impl Fn(&Path) -> Result<(), String> {
        move |p| {
            if p == Path::new(live) {
                Ok(())
            } else {
                Err(format!("{}: no such socket", p.display()))
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_host_whose_stream_failed_is_replaced_by_the_next_available_one() {
        use cpal::HostId::{Alsa, PulseAudio};
        let available = [PulseAudio, Alsa];
        assert_eq!(usable_host(PulseAudio, &available, &[]), PulseAudio);
        assert_eq!(usable_host(PulseAudio, &available, &[PulseAudio]), Alsa);
        assert_eq!(
            usable_host(PulseAudio, &available, &[PulseAudio, Alsa]),
            PulseAudio
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn rejecting_a_host_reports_whether_another_is_left() {
        use cpal::HostId::{Alsa, PulseAudio};
        let mut rejected = Vec::new();
        assert!(reject(&mut rejected, PulseAudio, &[PulseAudio, Alsa]));
        assert!(!reject(&mut rejected, Alsa, &[PulseAudio, Alsa]));
        assert_eq!(rejected, vec![PulseAudio, Alsa]);
        let mut only = Vec::new();
        assert!(!reject(&mut only, Alsa, &[Alsa]));
    }

    #[cfg(target_os = "linux")]
    fn found_pulse() -> PulseChoice {
        PulseChoice::Found(PathBuf::from("/run/pulse/native"))
    }

    #[cfg(all(target_os = "linux", not(feature = "pipewire")))]
    #[test]
    fn without_the_pipewire_feature_pulseaudio_then_alsa_is_the_order() {
        use cpal::HostId::{Alsa, PulseAudio};
        assert_eq!(HOST_ORDER, [PulseAudio, Alsa]);
        let (chosen, rejected) =
            choose_host(HOST_ORDER, &[PulseAudio, Alsa], &found_pulse(), |_| Ok(()));
        assert_eq!(chosen, PulseAudio);
        assert!(rejected.is_empty(), "{rejected:?}");
        let (chosen, rejected) = choose_host(
            HOST_ORDER,
            &[Alsa],
            &PulseChoice::Unavailable(vec!["no socket here".into()]),
            |_| Ok(()),
        );
        assert_eq!(chosen, Alsa);
        assert_eq!(rejected.len(), 1, "{rejected:?}");
        assert!(rejected[0].starts_with("PulseAudio: "), "{rejected:?}");
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    fn pipewire_wins_when_available() {
        use cpal::HostId::{Alsa, PipeWire, PulseAudio};
        let (chosen, rejected) = choose_host(
            HOST_ORDER,
            &[PipeWire, PulseAudio, Alsa],
            &found_pulse(),
            |_| Ok(()),
        );
        assert_eq!(chosen, PipeWire);
        assert!(rejected.is_empty(), "{rejected:?}");
    }

    #[cfg(all(target_os = "linux", feature = "pipewire"))]
    #[test]
    fn every_mix_of_missing_and_failing_hosts_falls_to_the_next_with_its_reason() {
        use cpal::HostId::{Alsa, PipeWire, PulseAudio};
        for missing in 0..4u8 {
            for broken in 0..4u8 {
                for socket in [true, false] {
                    let has = |mask: u8, id| match id {
                        PipeWire => mask & 1 != 0,
                        PulseAudio => mask & 2 != 0,
                        _ => false,
                    };
                    let available: Vec<cpal::HostId> = HOST_ORDER
                        .iter()
                        .copied()
                        .filter(|id| !has(missing, *id))
                        .collect();
                    let pulse = if socket {
                        found_pulse()
                    } else {
                        PulseChoice::Unavailable(vec!["no socket here".into()])
                    };
                    let (chosen, rejected) = choose_host(HOST_ORDER, &available, &pulse, |id| {
                        if has(broken, id) {
                            Err("boom".into())
                        } else {
                            Ok(())
                        }
                    });
                    let usable =
                        |id| !has(missing, id) && !has(broken, id) && (id != PulseAudio || socket);
                    let expected = HOST_ORDER.iter().copied().find(|id| usable(*id));
                    assert_eq!(Some(chosen), expected);
                    let before = HOST_ORDER.iter().take_while(|id| **id != chosen).count();
                    assert_eq!(rejected.len(), before, "{rejected:?}");
                    if chosen != PipeWire {
                        assert!(rejected[0].starts_with("PipeWire: "), "{rejected:?}");
                    }
                    if chosen == Alsa
                        && socket
                        && has(broken, PulseAudio)
                        && !has(missing, PulseAudio)
                    {
                        assert!(rejected.iter().any(|r| r.contains("boom")));
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_pipewire_graph_without_a_sink_is_not_an_audio_server() {
        use cpal::DeviceDirection::{Duplex, Output};
        assert!(!has_sink_node(&[
            ("pipewire:sink_default".into(), Duplex),
            ("pipewire:output_default".into(), Output),
            ("pipewire:some-app-stream".into(), Output),
        ]));
        assert!(has_sink_node(&[(
            "pipewire:alsa_output.usb".into(),
            Duplex
        )]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_default_alias_takes_the_channel_count_of_the_sink_behind_it() {
        assert_eq!(alias_channels(Some(6), &[2, 6]), Some(6));
        assert_eq!(alias_channels(Some(2), &[8]), Some(2));
        assert_eq!(alias_channels(None, &[6]), Some(6));
        assert_eq!(alias_channels(None, &[6, 2]), None);
        assert_eq!(alias_channels(None, &[]), None);
    }

    fn out(id: &str) -> OutputDevice {
        OutputDevice {
            id: id.into(),
            name: id.into(),
            is_default: false,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_pipewire_list_holds_each_sink_once_with_the_default_marked() {
        use cpal::DeviceDirection::{Duplex, Output};
        let listed = || {
            vec![
                (out("pipewire:sink_default"), Duplex),
                (out("pipewire:output_default"), Output),
                (out("pipewire:hdmi"), Duplex),
                (out("pipewire:usb"), Duplex),
                (out("pipewire:some-app-stream"), Output),
            ]
        };
        let marked = sinks_only(listed(), Some("pulseaudio:usb"));
        let ids: Vec<(&str, bool)> = marked
            .iter()
            .map(|d| (d.id.as_str(), d.is_default))
            .collect();
        assert_eq!(ids, [("pipewire:hdmi", false), ("pipewire:usb", true)]);
        let unknown = sinks_only(listed(), None);
        let ids: Vec<&str> = unknown.iter().map(|d| d.id.as_str()).collect();
        assert_eq!(
            ids,
            ["pipewire:output_default", "pipewire:hdmi", "pipewire:usb"]
        );
    }

    #[test]
    fn a_device_that_reports_no_channel_count_is_opened_in_stereo() {
        assert_eq!(usable_channels(0), 2);
        for n in 1..=8 {
            assert_eq!(usable_channels(n), n);
        }
    }

    #[test]
    fn only_events_that_end_the_stream_are_failures() {
        use cpal::ErrorKind::*;
        for kind in [Xrun, DeviceChanged, RealtimeDenied] {
            assert!(!ends_stream(kind), "{kind:?}");
        }
        for kind in [DeviceNotAvailable, StreamInvalidated, BackendError] {
            assert!(ends_stream(kind), "{kind:?}");
        }
    }

    #[test]
    fn a_saved_server_device_is_the_same_node_under_the_other_server() {
        assert!(same_device("pipewire:hdmi", "pipewire:hdmi"));
        assert!(same_device("pulseaudio:hdmi", "pipewire:hdmi"));
        assert!(same_device("pipewire:hdmi", "pulseaudio:hdmi"));
        assert!(!same_device("pipewire:hdmi", "alsa:hdmi"));
        let listed = [out("pipewire:hdmi")];
        assert!(choose_device_id(Some("pulseaudio:hdmi"), &listed).is_some());
        assert!(!same_device("pulseaudio:hdmi", "pipewire:usb"));
        assert!(!same_device("alsa:hdmi", "pipewire:hdmi"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_requested_host_wins_over_the_pulse_probe() {
        set_host(Some(cpal::HostId::Alsa));
        let chosen = system_host().id();
        set_host(None);
        assert_eq!(chosen, cpal::HostId::Alsa);
    }

    #[cfg(unix)]
    #[test]
    fn with_no_pulse_server_in_the_environment_the_system_socket_is_found_and_chosen() {
        let dir = std::env::temp_dir().join(format!("lumina-pulse-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("native");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let candidates = vec![PathBuf::from("/nonexistent/pulse/native"), socket.clone()];
        let choice =
            choose_pulse_server(None, Some("/tmp/xdg-none"), &candidates, probe_pulse_socket);
        assert_eq!(choice, PulseChoice::Found(socket));
        drop(listener);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_environment_server_wins_and_a_missing_socket_lists_every_reason() {
        let candidates = vec![PathBuf::from("/a/native"), PathBuf::from("/b/native")];
        assert_eq!(
            choose_pulse_server(
                Some("unix:/x"),
                None,
                &candidates,
                pretend_only("/b/native")
            ),
            PulseChoice::FromEnvironment("unix:/x".into())
        );
        assert_eq!(
            choose_pulse_server(None, None, &candidates, pretend_only("/b/native")),
            PulseChoice::Found(PathBuf::from("/b/native"))
        );
        match choose_pulse_server(
            None,
            Some("/run/user/1"),
            &candidates,
            pretend_only("/nowhere"),
        ) {
            PulseChoice::Unavailable(reasons) => assert_eq!(reasons.len(), 3, "{reasons:?}"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn alsa_beside_a_reachable_pulse_server_is_called_a_dead_end() {
        let found = PulseChoice::Found(PathBuf::from("/run/pulse/native"));
        assert!(dead_end_warning("ALSA", &found).is_some());
        assert!(dead_end_warning("PulseAudio", &found).is_none());
        assert!(dead_end_warning("ALSA", &PulseChoice::Unavailable(vec![])).is_none());
    }

    #[test]
    fn the_test_tone_has_one_value_per_channel_and_the_asked_length() {
        let t = tone(0.5, 440.0, 0.3, 48_000, 2);
        assert_eq!(t.len(), 48_000);
        assert!(t.chunks(2).all(|f| f[0] == f[1]));
        assert!(t.iter().any(|s| s.abs() > 0.29));
    }

    fn listed() -> Vec<OutputDevice> {
        vec![
            OutputDevice {
                id: "alsa:default".into(),
                name: "Default".into(),
                is_default: true,
            },
            OutputDevice {
                id: "alsa:hw:1".into(),
                name: "HDMI".into(),
                is_default: false,
            },
        ]
    }

    #[test]
    fn a_chosen_output_is_found_by_id_and_an_unknown_one_is_not() {
        let l = listed();
        assert_eq!(
            choose_device_id(Some("alsa:hw:1"), &l).map(|d| d.name.as_str()),
            Some("HDMI")
        );
        assert!(choose_device_id(Some("alsa:gone"), &l).is_none());
        assert!(choose_device_id(None, &l).is_none());
    }

    #[test]
    fn a_raw_hw_device_is_chosen_through_plughw_so_the_stream_is_converted() {
        assert_eq!(
            alsa_output_id("hw:CARD=vc4hdmi0,DEV=0"),
            "alsa:plughw:CARD=vc4hdmi0,DEV=0"
        );
        assert_eq!(
            alsa_output_id("plughw:CARD=x,DEV=0"),
            "alsa:plughw:CARD=x,DEV=0"
        );
        assert_eq!(alsa_output_id("default"), "alsa:default");
    }

    #[test]
    fn a_server_node_name_finds_the_device_whose_id_ends_with_it() {
        let l = vec![
            OutputDevice {
                id: "pipewire:alsa_output.hdmi".into(),
                name: "HDMI".into(),
                is_default: false,
            },
            OutputDevice {
                id: "pipewire:tvb-null".into(),
                name: "Null".into(),
                is_default: false,
            },
        ];
        assert_eq!(
            find_in("tvb-null", &l).as_deref(),
            Some("pipewire:tvb-null")
        );
        assert_eq!(
            find_in("hdmi", &l).as_deref(),
            Some("pipewire:alsa_output.hdmi")
        );
        assert_eq!(find_in("gone", &l), None);
    }

    #[test]
    fn the_preference_is_stored_and_cleared() {
        set_preferred_output(Some("alsa:hw:1".into()));
        assert_eq!(preferred_output().as_deref(), Some("alsa:hw:1"));
        set_preferred_output(None);
        assert_eq!(preferred_output(), None);
    }
}
