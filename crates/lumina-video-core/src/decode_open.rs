use std::sync::{Arc, Mutex, OnceLock};

use crate::decode_attempts::{
    DecodeCandidate, DecodeDevice, DecodeOptions, DeviceReport, StreamNeed,
};
use crate::decode_path::{DecodePath, DecodePathInfo, DecodePathReason};
use crate::media_backend::{
    DecoderOptions, MediaError, MediaProviders, RawCodec, RawVideoDecoder, RawVideoSpec,
    StreamInfo, VideoDecode, VideoDecoderProvider,
};

pub const SOFTWARE: &str = "ffmpeg software";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Device {
    pub backend: &'static str,
    pub index: usize,
    pub ordinal: usize,
    pub node: String,
    pub pci_bus_id: Option<String>,
}

impl Device {
    pub fn label(&self) -> String {
        match self.backend {
            "nvidia" => format!("GPU {}", self.index),
            PLATFORM_BACKEND => "system decoder".to_string(),
            _ => self.node.clone(),
        }
    }

    pub fn key(&self) -> String {
        match self.backend {
            "nvidia" => format!("cuda:{}", self.index),
            PLATFORM_BACKEND => PLATFORM_BACKEND.to_string(),
            _ => format!("drm:{}", self.node),
        }
    }

    pub fn candidate(&self) -> DecodeCandidate {
        DecodeCandidate::hardware(
            &format!("hwmedia {}", self.backend),
            Some(DecodeDevice {
                key: self.key(),
                label: self.label(),
            }),
            if self.backend == "nvidia" { 2 } else { 1 },
        )
        .with_factory(&format!("hwmedia:{}:{}", self.backend, self.node))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecoderAttempt {
    pub decoder: String,
    pub device: String,
    pub result: String,
    pub ok: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecoderPick {
    pub element: String,
    pub hardware: bool,
    pub reason: Option<String>,
    pub attempts: Vec<DecoderAttempt>,
}

impl DecoderPick {
    pub fn named(element: &str, hardware: bool) -> DecoderPick {
        DecoderPick {
            element: element.to_string(),
            hardware,
            reason: None,
            attempts: Vec::new(),
        }
    }
}

#[derive(Default)]
pub struct Attempts(Mutex<Vec<DecoderAttempt>>);

impl Attempts {
    pub fn record(&self, a: DecoderAttempt) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).push(a);
    }

    pub fn list(&self) -> Vec<DecoderAttempt> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Pin {
    #[default]
    Any,
    Software,
    Device(String),
}

pub struct Candidate {
    pub device: Device,
    inner: OnceLock<Box<dyn VideoDecoderProvider>>,
    make: Option<Box<dyn Fn() -> Box<dyn VideoDecoderProvider> + Send + Sync>>,
}

impl Candidate {
    pub fn with_provider(device: Device, inner: Box<dyn VideoDecoderProvider>) -> Candidate {
        let cell = OnceLock::new();
        let _ = cell.set(inner);
        Candidate {
            device,
            inner: cell,
            make: None,
        }
    }

    fn provider(&self) -> Option<&dyn VideoDecoderProvider> {
        self.inner.get_or_init(|| match &self.make {
            Some(make) => make(),
            None => Box::new(Refusing("no provider".into())),
        });
        self.inner.get().map(|b| b.as_ref())
    }
}

struct Refusing(String);

impl VideoDecoderProvider for Refusing {
    fn name(&self) -> &str {
        "unavailable"
    }
    fn supports(&self, _: &StreamInfo) -> Result<(), String> {
        Err(self.0.clone())
    }
    fn supports_raw(&self, _: RawCodec) -> Result<(), String> {
        Err(self.0.clone())
    }
    fn open_raw(&self, _: &RawVideoSpec) -> Result<RawVideoDecoder, MediaError> {
        Err(MediaError::Unsupported(self.0.clone()))
    }
    fn open(&self, _: &StreamInfo, _: DecoderOptions) -> Result<Box<dyn VideoDecode>, MediaError> {
        Err(MediaError::Unsupported(self.0.clone()))
    }
}

fn known_bad() -> Arc<Mutex<Vec<String>>> {
    static BAD: OnceLock<Arc<Mutex<Vec<String>>>> = OnceLock::new();
    BAD.get_or_init(Default::default).clone()
}

pub fn forget_failures() {
    known_bad()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clear();
}

fn attempt_key(device: &Device, stream: &StreamInfo) -> String {
    format!(
        "{}:{}:{}:{}x{}:{}",
        device.backend,
        device.node,
        stream.codec,
        stream.width,
        stream.height,
        stream.bit_depth.unwrap_or(8)
    )
}

pub struct Recording {
    candidate: Candidate,
    attempts: Arc<Attempts>,
    known_bad: Arc<Mutex<Vec<String>>>,
}

impl Recording {
    pub fn new(candidate: Candidate, attempts: Arc<Attempts>) -> Recording {
        Recording::with_memory(candidate, attempts, Arc::new(Mutex::new(Vec::new())))
    }

    pub fn with_memory(
        candidate: Candidate,
        attempts: Arc<Attempts>,
        known_bad: Arc<Mutex<Vec<String>>>,
    ) -> Recording {
        Recording {
            candidate,
            attempts,
            known_bad,
        }
    }

    fn note(&self, result: String, ok: bool) {
        self.attempts.record(DecoderAttempt {
            decoder: format!("hwmedia {}", self.candidate.device.backend),
            device: self.candidate.device.label(),
            result,
            ok,
        });
    }

    fn inner(&self) -> &dyn VideoDecoderProvider {
        self.candidate
            .provider()
            .expect("the candidate cell is filled on first use")
    }
}

impl VideoDecoderProvider for Recording {
    fn name(&self) -> &str {
        self.inner().name()
    }

    fn hardware_label(&self, stream: &StreamInfo) -> Option<String> {
        self.inner()
            .hardware_label(stream)
            .map(|l| format!("{l} on {}", self.candidate.device.label()))
    }

    fn decoder_caps(&self, stream: &StreamInfo) -> Option<crate::playback_plan::DecoderCaps> {
        self.inner().decoder_caps(stream)
    }

    fn supports(&self, stream: &StreamInfo) -> Result<(), String> {
        let key = attempt_key(&self.candidate.device, stream);
        let result = if self
            .known_bad
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&key)
        {
            Err("failed earlier this session, skipped".to_string())
        } else {
            self.inner().supports(stream)
        };
        if let Err(why) = &result {
            self.note(why.clone(), false);
        }
        result
    }

    fn supports_raw(&self, codec: RawCodec) -> Result<(), String> {
        self.inner().supports_raw(codec)
    }

    fn open_raw(&self, spec: &RawVideoSpec) -> Result<RawVideoDecoder, MediaError> {
        self.inner().open_raw(spec)
    }

    fn open(
        &self,
        stream: &StreamInfo,
        options: DecoderOptions,
    ) -> Result<Box<dyn VideoDecode>, MediaError> {
        let result = self.inner().open(stream, options);
        match &result {
            Ok(_) => self.note("playing".into(), true),
            Err(e) => {
                self.known_bad
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(attempt_key(&self.candidate.device, stream));
                self.note(e.to_string(), false);
            }
        }
        result
    }
}

pub fn nvidia_devices(proc_dir: &std::path::Path) -> Vec<Device> {
    let mut buses: Vec<String> = std::fs::read_dir(proc_dir)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default();
    buses.sort();
    buses
        .into_iter()
        .enumerate()
        .map(|(index, node)| Device {
            backend: "nvidia",
            index,
            ordinal: index,
            pci_bus_id: crate::capabilities::pci_bus_id(&node),
            node,
        })
        .collect()
}

pub fn vaapi_devices_in(dri: &std::path::Path, sys_drm: &std::path::Path) -> Vec<Device> {
    let mut nodes: Vec<String> = std::fs::read_dir(dri)
        .map(|d| {
            d.filter_map(|e| e.ok())
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with("renderD"))
                .filter(|n| !driven_by_nvidia(sys_drm, n))
                .collect()
        })
        .unwrap_or_default();
    nodes.sort();
    nodes
        .into_iter()
        .enumerate()
        .map(|(index, n)| Device {
            backend: "vaapi",
            index,
            ordinal: index,
            pci_bus_id: pci_of_render_node(sys_drm, &n),
            node: dri.join(n).display().to_string(),
        })
        .collect()
}

fn pci_of_render_node(sys_drm: &std::path::Path, node: &str) -> Option<String> {
    let device = std::fs::read_link(sys_drm.join(node).join("device")).ok()?;
    let name = device.file_name()?.to_str()?;
    name.contains(':')
        .then(|| crate::capabilities::pci_bus_id(name))?
}

fn driven_by_nvidia(sys_drm: &std::path::Path, node: &str) -> bool {
    std::fs::read_link(sys_drm.join(node).join("device").join("driver"))
        .ok()
        .and_then(|p| p.file_name().map(|n| n == "nvidia"))
        .unwrap_or(false)
}

#[cfg(all(feature = "hwmedia", target_os = "macos"))]
fn platform_devices() -> Vec<Device> {
    vec![Device {
        backend: PLATFORM_BACKEND,
        index: 0,
        ordinal: 0,
        node: String::new(),
        pci_bus_id: None,
    }]
}

#[cfg(not(all(feature = "hwmedia", target_os = "macos")))]
fn platform_devices() -> Vec<Device> {
    Vec::new()
}

pub const PLATFORM_BACKEND: &str = "platform";

pub fn devices() -> Vec<Device> {
    if !cfg!(target_os = "linux") {
        return platform_devices();
    }
    let mut out = nvidia_devices(std::path::Path::new("/proc/driver/nvidia/gpus"));
    out.extend(vaapi_devices_in(
        std::path::Path::new("/dev/dri"),
        std::path::Path::new("/sys/class/drm"),
    ));
    out
}

#[cfg(feature = "hwmedia")]
pub(crate) fn backend_for(device: &Device) -> Arc<dyn hwmedia::Backend> {
    type Cache = Mutex<Vec<(String, Arc<dyn hwmedia::Backend>)>>;
    static KNOWN: OnceLock<Cache> = OnceLock::new();
    let key = format!("{}:{}:{}", device.backend, device.ordinal, device.node);
    let mut known = KNOWN
        .get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    if let Some((_, b)) = known.iter().find(|(k, _)| *k == key) {
        return b.clone();
    }
    let b = probe_backend(device);
    known.push((key, b.clone()));
    b
}

#[cfg(all(feature = "hwmedia", target_os = "linux"))]
fn probe_backend(device: &Device) -> Arc<dyn hwmedia::Backend> {
    let target = hwmedia::DeviceTarget::from_pci_bus_id(&device.node);
    let parts: Vec<Arc<dyn hwmedia::Backend>> = match device.backend {
        "nvidia" => match hwmedia::NvidiaBackend::probe_device(&target) {
            Ok(b) => vec![Arc::new(b)],
            Err(e) => return Arc::new(hwmedia::EmptyBackend::new(e.to_string())),
        },
        _ => vec![Arc::new(hwmedia::VaapiBackend::probe_node(&device.node))],
    };
    Arc::new(hwmedia::LinuxBackend::from_parts(parts))
}

#[cfg(all(feature = "hwmedia", not(target_os = "linux")))]
fn probe_backend(_device: &Device) -> Arc<dyn hwmedia::Backend> {
    hwmedia::default_backend()
}

pub fn renderers_gpu_first(mut devices: Vec<Device>, renderer: Option<&str>) -> Vec<Device> {
    devices
        .sort_by_key(|d| crate::playback_plan::on_another_gpu(d.pci_bus_id.as_deref(), renderer));
    devices
}

fn renderer_pci_bus_id() -> Option<String> {
    crate::capabilities::opened_gpu().and_then(|g| g.pci_bus_id)
}

fn note_passed_over(devices: &[Device], renderer: Option<&str>, attempts: &Attempts) {
    let tried = attempts.list();
    if !tried.iter().any(|a| a.ok) {
        return;
    }
    for d in devices {
        let label = d.label();
        if tried.iter().any(|a| a.device == label) {
            continue;
        }
        let why = crate::playback_plan::other_gpu_reason(d.pci_bus_id.as_deref(), renderer)
            .unwrap_or_else(|| crate::playback_plan::BETTER_DECODER.to_string());
        attempts.record(DecoderAttempt {
            decoder: format!("hwmedia {}", d.backend),
            device: label,
            result: format!("not used: {why}"),
            ok: false,
        });
    }
}

pub fn hardware_candidates() -> Vec<Candidate> {
    renderers_gpu_first(devices(), renderer_pci_bus_id().as_deref())
        .into_iter()
        .map(|device| {
            #[cfg(feature = "hwmedia")]
            let make: Option<
                Box<dyn Fn() -> Box<dyn VideoDecoderProvider> + Send + Sync>,
            > = {
                let d = device.clone();
                Some(Box::new(move || {
                    Box::new(crate::hwmedia_video::HwmediaVideoProvider::with_backend(
                        backend_for(&d),
                    )) as Box<dyn VideoDecoderProvider>
                }))
            };
            #[cfg(not(feature = "hwmedia"))]
            let make = None;
            Candidate {
                device,
                inner: OnceLock::new(),
                make,
            }
        })
        .collect()
}

pub fn providers(candidates: Vec<Candidate>, attempts: Arc<Attempts>) -> Option<MediaProviders> {
    let mut p = crate::media_backend::default_providers()?;
    #[cfg(all(
        ffmpeg_backend,
        any(target_os = "linux", target_os = "macos", target_os = "windows")
    ))]
    if semi_planar_software() {
        p.software_video = Arc::new(crate::ffmpeg_media::FfmpegVideoProvider { semi_planar: true });
    }
    let bad = known_bad();
    p.hardware_video = candidates
        .into_iter()
        .map(|candidate| {
            Arc::new(Recording::with_memory(
                candidate,
                attempts.clone(),
                bad.clone(),
            )) as Arc<dyn VideoDecoderProvider>
        })
        .collect();
    Some(p)
}

static FORCE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
static SEMI_PLANAR: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn set_semi_planar_software(on: bool) {
    SEMI_PLANAR.store(on, std::sync::atomic::Ordering::SeqCst);
}

#[cfg(ffmpeg_backend)]
fn semi_planar_software() -> bool {
    SEMI_PLANAR.load(std::sync::atomic::Ordering::SeqCst)
}
const FORCE_NONE: u8 = 0;
const FORCE_SOFT: u8 = 1;
const FORCE_HARD: u8 = 2;
pub const DECODE_ENV: &str = "LUMINA_DECODE";

pub fn force_software(on: bool) {
    FORCE.store(
        if on { FORCE_SOFT } else { FORCE_NONE },
        std::sync::atomic::Ordering::SeqCst,
    );
}

pub fn force_hardware() {
    FORCE.store(FORCE_HARD, std::sync::atomic::Ordering::SeqCst);
}

pub fn hardware_forced() -> bool {
    FORCE.load(std::sync::atomic::Ordering::SeqCst) == FORCE_HARD
}

fn session_override(pin: &Pin) -> Option<crate::playback_plan::DecoderOverride> {
    use crate::playback_plan::DecoderOverride;
    let backend_env = std::env::var("LUMINA_VIDEO_BACKEND").ok();
    match pin {
        Pin::Software => Some(DecoderOverride::Software),
        Pin::Device(_) => None,
        Pin::Any if software_forced() => Some(DecoderOverride::Software),
        Pin::Any if hardware_forced() => Some(DecoderOverride::Hardware),
        Pin::Any if crate::player::ffmpeg_requested(backend_env.as_deref()) => {
            Some(DecoderOverride::HardwareDisabled)
        }
        Pin::Any => None,
    }
}

pub fn software_forced() -> bool {
    match FORCE.load(std::sync::atomic::Ordering::SeqCst) {
        FORCE_SOFT => true,
        FORCE_HARD => false,
        _ => std::env::var(DECODE_ENV).is_ok_and(|v| v.eq_ignore_ascii_case("software")),
    }
}

pub fn physical_reports(
    reports: Vec<DeviceReport>,
    visible: Option<Vec<u32>>,
) -> Vec<DeviceReport> {
    reports
        .into_iter()
        .filter_map(|mut r| {
            let ordinal: usize = r.key.strip_prefix("cuda:")?.parse().ok()?;
            let physical = match &visible {
                Some(list) => *list.get(ordinal)?,
                None => ordinal as u32,
            };
            r.key = format!("cuda:{physical}");
            Some(r)
        })
        .collect()
}

#[cfg(feature = "hwmedia")]
pub fn options_from(
    need: &StreamNeed,
    hardware: Vec<(Device, hwmedia::Capabilities)>,
    software: &[crate::playback_plan::DecoderCaps],
) -> DecodeOptions {
    let accepts = |d: &crate::playback_plan::DecoderCaps| {
        d.refusal_for(
            &need.codec,
            crate::playback_plan::known_depth(Some(need.bit_depth)),
            need.width,
            need.height,
        )
        .is_none()
    };
    let mut candidates: Vec<_> = hardware
        .iter()
        .filter(|(_, caps)| {
            crate::capabilities::hardware_decoders(caps)
                .iter()
                .any(accepts)
        })
        .map(|(d, _)| d.candidate())
        .collect();
    if software.iter().any(accepts) {
        candidates.push(DecodeCandidate::software(SOFTWARE, 0));
    }
    DecodeOptions {
        candidates,
        devices: Vec::new(),
    }
}

pub fn options_for(need: &StreamNeed) -> DecodeOptions {
    if software_forced() {
        return DecodeOptions::default();
    }
    #[cfg(all(feature = "hwmedia", ffmpeg_backend))]
    {
        let hardware = devices()
            .into_iter()
            .map(|d| {
                let caps = backend_for(&d).capabilities();
                (d, caps)
            })
            .collect();
        let options = options_from(need, hardware, &crate::capabilities::software_decoders());
        #[cfg(target_os = "linux")]
        let options = {
            let mut options = options;
            options.devices = physical_reports(
                crate::gpu_memory::cuda_devices(),
                crate::gpu_memory::visible_indices(
                    std::env::var("CUDA_VISIBLE_DEVICES").ok().as_deref(),
                ),
            );
            options
        };
        options
    }
    #[cfg(not(all(feature = "hwmedia", ffmpeg_backend)))]
    {
        let _ = need;
        DecodeOptions::default()
    }
}

pub fn pin_of(candidate: Option<&DecodeCandidate>) -> Result<Pin, String> {
    let Some(c) = candidate else {
        return Ok(Pin::Any);
    };
    if !c.hardware {
        return Ok(Pin::Software);
    }
    let key = c
        .device
        .as_ref()
        .map(|d| d.key.clone())
        .ok_or_else(|| format!("{} names no device", c.backend))?;
    if !devices().iter().any(|d| d.key() == key) {
        return Err(format!("{} is not on this machine", c.name()));
    }
    Ok(Pin::Device(key))
}

pub struct Opened {
    pub decoder: crate::media_decoder::MediaVideoDecoder,
    pub attempts: Arc<Attempts>,
}

pub fn open_session(
    url: &str,
    pin: &Pin,
    cancel: Arc<std::sync::atomic::AtomicBool>,
) -> Result<Opened, String> {
    open_session_announcing(url, pin, cancel, |_| {})
}

pub fn open_session_announcing(
    url: &str,
    pin: &Pin,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    demuxed: impl FnOnce(&crate::media_decoder::Demuxed),
) -> Result<Opened, String> {
    let request = session_override(pin);
    let hardware_kept = request.is_none_or(|r| r.keeps(true));
    match pin {
        Pin::Device(key) => {
            let chosen: Vec<Candidate> = hardware_candidates()
                .into_iter()
                .filter(|c| c.device.key() == *key)
                .collect();
            open_with(url, chosen, request, false, cancel, demuxed)
        }
        _ if hardware_kept => open_with(url, hardware_candidates(), request, true, cancel, demuxed),
        _ => open_with(url, Vec::new(), request, true, cancel, demuxed),
    }
}

fn open_with(
    url: &str,
    candidates: Vec<Candidate>,
    request: Option<crate::playback_plan::DecoderOverride>,
    software_fallback: bool,
    cancel: Arc<std::sync::atomic::AtomicBool>,
    demuxed: impl FnOnce(&crate::media_decoder::Demuxed),
) -> Result<Opened, String> {
    let hardware_disabled = request.is_some_and(|r| !r.keeps(true));
    let attempts = Arc::new(Attempts::default());
    let offered: Vec<Device> = candidates.iter().map(|c| c.device.clone()).collect();
    let mut providers_with_override = providers(candidates, attempts.clone())
        .ok_or("no media backend is built, enable the ffmpeg feature")?;
    providers_with_override.decoder_override = request;
    let providers = Arc::new(providers_with_override);
    let mut decoder = crate::media_decoder::MediaVideoDecoder::open_announcing(
        url,
        providers,
        hardware_disabled,
        cancel,
        demuxed,
    )
    .map_err(|e| e.to_string())?;
    let info = crate::video::VideoDecoderBackend::decode_path(&decoder);
    if !software_fallback {
        if info.is_software() {
            let why = attempts
                .list()
                .last()
                .map(|a| a.result.clone())
                .unwrap_or_else(|| reason_text(&info.reason));
            return Err(format!("Decoder initialization failed: {why}"));
        }
        decoder = decoder.without_software_fallback();
    }
    note_passed_over(&offered, renderer_pci_bus_id().as_deref(), &attempts);
    tracing::info!(
        "decode path {:?} ({}), attempts: {}",
        info.path,
        reason_text(&info.reason),
        attempts
            .list()
            .iter()
            .map(|a| format!("{} {}: {}", a.decoder, a.device, a.result))
            .collect::<Vec<_>>()
            .join("; ")
    );
    Ok(Opened { decoder, attempts })
}

pub fn reason_text(reason: &DecodePathReason) -> String {
    match reason {
        DecodePathReason::CapabilityQuery(why) => why.clone(),
        DecodePathReason::HardwareOpenFailed(why) => format!("hardware failed to open: {why}"),
        DecodePathReason::HardwareFailedDuringPlayback(why) => {
            format!("hardware failed while playing: {why}")
        }
        DecodePathReason::HardwareDisabledByHost => {
            crate::playback_plan::HARDWARE_DECODE_OFF.into()
        }
        DecodePathReason::Requested => crate::playback_plan::SOFTWARE_REQUESTED.into(),
    }
}

pub fn pick_of(info: &DecodePathInfo, attempts: Vec<DecoderAttempt>) -> DecoderPick {
    match &info.path {
        DecodePath::Hardware { backend } => DecoderPick {
            element: backend.clone(),
            hardware: true,
            reason: None,
            attempts,
        },
        DecodePath::Software => DecoderPick {
            element: SOFTWARE.into(),
            hardware: false,
            reason: Some(reason_text(&info.reason)),
            attempts,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_backend::{DecodedVideo, Receive, StreamKind};

    #[cfg(all(feature = "hwmedia", target_os = "macos"))]
    #[test]
    fn macos_offers_the_system_decoder_as_one_hardware_device() {
        let d = devices();
        assert_eq!(d.len(), 1, "{d:?}");
        assert_eq!(d[0].backend, PLATFORM_BACKEND);
        assert_eq!(d[0].key(), PLATFORM_BACKEND);
        assert_eq!(hardware_candidates().len(), 1);
    }

    struct Fake {
        support: Result<(), String>,
        open_ok: bool,
    }

    struct NoFrames;

    impl VideoDecode for NoFrames {
        fn send(&mut self, _: &crate::media_backend::Packet) -> Result<(), MediaError> {
            Ok(())
        }
        fn drain(&mut self) {}
        fn receive(&mut self) -> Result<Receive<DecodedVideo>, MediaError> {
            Ok(Receive::NeedInput)
        }
        fn flush(&mut self) {}
    }

    impl VideoDecoderProvider for Fake {
        fn name(&self) -> &str {
            "fake"
        }
        fn hardware_label(&self, _: &StreamInfo) -> Option<String> {
            Some("hwmedia:fake".into())
        }
        fn supports(&self, _: &StreamInfo) -> Result<(), String> {
            self.support.clone()
        }
        fn supports_raw(&self, _: RawCodec) -> Result<(), String> {
            Err("no".into())
        }
        fn open_raw(&self, _: &RawVideoSpec) -> Result<RawVideoDecoder, MediaError> {
            Err(MediaError::Unsupported("no".into()))
        }
        fn open(
            &self,
            _: &StreamInfo,
            _: DecoderOptions,
        ) -> Result<Box<dyn VideoDecode>, MediaError> {
            if self.open_ok {
                Ok(Box::new(NoFrames))
            } else {
                Err(MediaError::Open("out of memory".into()))
            }
        }
    }

    fn stream() -> StreamInfo {
        StreamInfo {
            index: 0,
            kind: StreamKind::Video,
            codec: "hevc".into(),
            extradata: Vec::new(),
            native: Default::default(),
            profile: None,
            bit_depth: Some(8),
            language: None,
            title: None,
            default: true,
            forced: false,
            hearing_impaired: false,
            bitmap_subtitle: false,
            width: 3840,
            height: 1604,
            frame_rate: Some(23.976),
            pixel_aspect_ratio: None,
            channels: 0,
            sample_rate: 0,
            bit_rate: 0,
            time_base: (1, 1000),
            start_time: None,
        }
    }

    fn gpu(index: usize) -> Device {
        Device {
            backend: "nvidia",
            index,
            ordinal: index,
            node: format!("0000:{index:02}:00.0"),
            pci_bus_id: Some(format!("0000:{index:02}:00.0")),
        }
    }

    #[test]
    fn the_decoder_on_the_renderers_gpu_is_tried_first_and_the_other_keeps_its_reason() {
        let unknown = Device {
            pci_bus_id: None,
            ..gpu(7)
        };
        let order = |renderer: Option<&str>| -> Vec<usize> {
            renderers_gpu_first(vec![gpu(0), gpu(1), unknown.clone()], renderer)
                .iter()
                .map(|d| d.index)
                .collect()
        };
        assert_eq!(order(Some("0000:01:00.0")), vec![1, 7, 0]);
        assert_eq!(order(Some("0000:00:00.0")), vec![0, 7, 1]);
        assert_eq!(order(None), vec![0, 1, 7]);

        let attempts = Attempts::default();
        attempts.record(DecoderAttempt {
            decoder: "hwmedia nvidia".into(),
            device: "GPU 1".into(),
            result: "playing".into(),
            ok: true,
        });
        note_passed_over(&[gpu(1), gpu(0)], Some("0000:01:00.0"), &attempts);
        let list = attempts.list();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].device, "GPU 0");
        assert!(
            list[1]
                .result
                .contains("on 0000:00:00.0 and the renderer on 0000:01:00.0"),
            "{}",
            list[1].result
        );
    }

    fn recording(
        device: Device,
        fake: Fake,
        attempts: &Arc<Attempts>,
        bad: &Arc<Mutex<Vec<String>>>,
    ) -> Recording {
        Recording::with_memory(
            Candidate::with_provider(device, Box::new(fake)),
            attempts.clone(),
            bad.clone(),
        )
    }

    #[test]
    fn a_failed_open_is_recorded_and_the_next_device_is_tried_and_named() {
        let attempts = Arc::new(Attempts::default());
        let bad = Arc::new(Mutex::new(Vec::new()));
        let first = recording(
            gpu(0),
            Fake {
                support: Ok(()),
                open_ok: false,
            },
            &attempts,
            &bad,
        );
        let second = recording(
            gpu(1),
            Fake {
                support: Ok(()),
                open_ok: true,
            },
            &attempts,
            &bad,
        );
        let s = stream();
        assert!(first.supports(&s).is_ok());
        assert!(first.open(&s, DecoderOptions::default()).is_err());
        assert!(second.supports(&s).is_ok());
        assert!(second.open(&s, DecoderOptions::default()).is_ok());
        assert_eq!(
            second.hardware_label(&s).as_deref(),
            Some("hwmedia:fake on GPU 1")
        );
        let list = attempts.list();
        assert_eq!(list.len(), 2);
        assert_eq!((list[0].device.as_str(), list[0].ok), ("GPU 0", false));
        assert!(list[0].result.contains("out of memory"));
        assert_eq!(
            (list[1].device.as_str(), list[1].result.as_str()),
            ("GPU 1", "playing")
        );
    }

    #[test]
    fn a_device_that_failed_is_skipped_on_the_next_open_of_the_same_stream() {
        let attempts = Arc::new(Attempts::default());
        let bad = Arc::new(Mutex::new(Vec::new()));
        let first = recording(
            gpu(0),
            Fake {
                support: Ok(()),
                open_ok: false,
            },
            &attempts,
            &bad,
        );
        let s = stream();
        let _ = first.open(&s, DecoderOptions::default());
        let again = first.supports(&s).unwrap_err();
        assert!(again.contains("skipped"), "{again}");
        let mut other = s.clone();
        other.codec = "h264".into();
        assert!(first.supports(&other).is_ok());
    }

    #[test]
    fn a_capability_refusal_is_an_attempt_with_its_reason() {
        let attempts = Arc::new(Attempts::default());
        let bad = Arc::new(Mutex::new(Vec::new()));
        let r = recording(
            gpu(0),
            Fake {
                support: Err("hwmedia route plays 8 bit video, this stream is 10 bit".into()),
                open_ok: true,
            },
            &attempts,
            &bad,
        );
        assert!(r.supports(&stream()).is_err());
        assert!(attempts.list()[0].result.contains("10 bit"));
    }

    #[cfg(feature = "hwmedia")]
    #[test]
    fn a_hardware_only_hevc_device_leaves_h264_to_the_builds_software_decoder() {
        use crate::playback_plan::DecoderCaps;
        let mut caps = hwmedia::Capabilities::empty("fake");
        let mut e = hwmedia::CodecCaps::new(
            hwmedia::Media::Video,
            hwmedia::Direction::Decode,
            hwmedia::Codec::Hevc,
            hwmedia::Implementation::Hardware,
        );
        e.bit_depths = vec![8, 10];
        caps.entries.push(e);
        let software: Vec<DecoderCaps> = ["h264", "hevc"]
            .iter()
            .map(|c| DecoderCaps {
                name: format!("software {c}"),
                hardware: false,
                codec: c.to_string(),
                max_width: u32::MAX,
                max_height: u32::MAX,
                bit_depths: vec![],
                native: Vec::new(),
                pci_bus_id: None,
                decode_ms_per_frame: None,
                decode_spread_ms: None,
                decode_source: None,
                cpu_share: None,
            })
            .collect();
        let need = |codec: &str| StreamNeed {
            codec: codec.into(),
            profile: None,
            bit_depth: 8,
            width: 1920,
            height: 1080,
            level: None,
        };
        let names = |codec: &str| -> Vec<String> {
            options_from(&need(codec), vec![(gpu(0), caps.clone())], &software)
                .candidates
                .iter()
                .map(|c| c.name())
                .collect()
        };
        assert_eq!(names("h264"), [SOFTWARE]);
        assert_eq!(names("hevc"), ["hwmedia nvidia on GPU 0", SOFTWARE]);
        assert!(options_from(&need("av1"), vec![(gpu(0), caps)], &software)
            .candidates
            .is_empty());
    }

    #[cfg(feature = "hwmedia")]
    #[test]
    fn the_candidate_filter_takes_the_bit_depth_from_the_capability_query() {
        use crate::playback_plan::DecoderCaps;
        fn caps_of(codec: &hwmedia::Codec, depths: &[u8]) -> hwmedia::Capabilities {
            let mut caps = hwmedia::Capabilities::empty("vaapi");
            let mut e = hwmedia::CodecCaps::new(
                hwmedia::Media::Video,
                hwmedia::Direction::Decode,
                codec.clone(),
                hwmedia::Implementation::Hardware,
            );
            e.provider = "vaapi".into();
            e.bit_depths = depths.to_vec();
            caps.entries.push(e);
            caps
        }
        for (codec, depths, offered) in [
            (hwmedia::Codec::Hevc, vec![8, 10], true),
            (hwmedia::Codec::Hevc, vec![8], false),
            (hwmedia::Codec::Vp9, vec![8, 10], true),
            (hwmedia::Codec::Av1, vec![8, 10], true),
            (hwmedia::Codec::Av1, vec![8], false),
        ] {
            let need = |depth: u8| StreamNeed {
                codec: codec.name().to_string(),
                profile: None,
                bit_depth: depth,
                width: 3840,
                height: 2160,
                level: None,
            };
            let options = options_from(
                &need(10),
                vec![(gpu(0), caps_of(&codec, &depths))],
                &[] as &[DecoderCaps],
            );
            assert_eq!(
                !options.candidates.is_empty(),
                offered,
                "{} offered {depths:?} for a 10 bit stream",
                codec.name()
            );
            let eight = options_from(
                &need(8),
                vec![(gpu(0), caps_of(&codec, &depths))],
                &[] as &[DecoderCaps],
            );
            assert!(
                !eight.candidates.is_empty(),
                "{} offered {depths:?} for an 8 bit stream",
                codec.name()
            );
        }
    }

    #[test]
    fn memory_reports_follow_the_physical_gpu_not_the_cuda_ordinal() {
        let report = |k: &str| DeviceReport {
            key: k.into(),
            free_bytes: Some(1),
            total_bytes: Some(2),
        };
        let mapped = physical_reports(vec![report("cuda:0")], Some(vec![1]));
        assert_eq!(mapped[0].key, "cuda:1");
        let same = physical_reports(vec![report("cuda:0"), report("cuda:1")], None);
        assert_eq!(same[1].key, "cuda:1");
    }

    #[test]
    fn pins_map_to_software_any_or_a_present_device() {
        assert_eq!(pin_of(None), Ok(Pin::Any));
        assert_eq!(
            pin_of(Some(&DecodeCandidate::software(SOFTWARE, 0))),
            Ok(Pin::Software)
        );
        let missing = DecodeCandidate::hardware(
            "hwmedia nvidia",
            Some(DecodeDevice {
                key: "cuda:7".into(),
                label: "GPU 7".into(),
            }),
            2,
        );
        let err = pin_of(Some(&missing)).unwrap_err();
        assert!(
            err.contains("GPU 7") && err.contains("not on this machine"),
            "{err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn devices_come_from_the_driver_listing_in_bus_order() {
        let dir = tempfile::tempdir().unwrap();
        for bus in ["0000:21:00.0", "0000:01:00.0"] {
            std::fs::create_dir(dir.path().join(bus)).unwrap();
        }
        let d = nvidia_devices(dir.path());
        assert_eq!(
            d.iter().map(|d| d.label()).collect::<Vec<_>>(),
            ["GPU 0", "GPU 1"]
        );
        assert_eq!(d[1].node, "0000:21:00.0");
        let dri = tempfile::tempdir().unwrap();
        let sys = tempfile::tempdir().unwrap();
        for n in ["renderD129", "card0", "renderD128", "renderD130"] {
            std::fs::write(dri.path().join(n), b"").unwrap();
        }
        for (node, driver) in [("renderD128", "nvidia"), ("renderD129", "i915")] {
            let dev = sys.path().join(format!("dev-{node}"));
            std::fs::create_dir_all(sys.path().join(node)).unwrap();
            std::fs::create_dir_all(&dev).unwrap();
            std::os::unix::fs::symlink(&dev, sys.path().join(node).join("device")).unwrap();
            std::os::unix::fs::symlink(format!("/drivers/{driver}"), dev.join("driver")).unwrap();
        }
        let nodes = vaapi_devices_in(dri.path(), sys.path());
        assert_eq!(nodes.len(), 2, "{nodes:?}");
        assert!(nodes[0].node.ends_with("renderD129"));
        assert!(nodes[1].node.ends_with("renderD130"));
    }

    #[test]
    fn the_software_pick_carries_the_reason() {
        let info = DecodePathInfo::software(DecodePathReason::CapabilityQuery(
            "hwmedia route plays 8 bit video, this stream is 10 bit".into(),
        ));
        let p = pick_of(&info, Vec::new());
        assert_eq!(p.element, SOFTWARE);
        assert!(!p.hardware);
        assert!(p.reason.unwrap().contains("10 bit"));
        let hw = pick_of(
            &DecodePathInfo::hardware("hwmedia:nvidia on GPU 1"),
            Vec::new(),
        );
        assert!(hw.hardware && hw.reason.is_none());
    }
}
