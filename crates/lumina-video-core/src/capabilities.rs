#[cfg(any(feature = "hwmedia", ffmpeg_backend))]
use crate::playback_plan::DecoderCaps;

pub const UNBOUNDED: u32 = u32::MAX;

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
pub fn deinterlace_caps_unmeasured(device: &wgpu::Device) -> crate::playback_plan::DeinterlaceCaps {
    crate::playback_plan::DeinterlaceCaps {
        sampled_textures_per_stage: device.limits().max_sampled_textures_per_shader_stage,
        adaptive_ms_per_megapixel: None,
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
pub fn deinterlace_caps(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    width: u32,
    height: u32,
) -> crate::playback_plan::DeinterlaceCaps {
    let mut caps = deinterlace_caps_unmeasured(device);
    if caps.sampled_textures_per_stage < crate::playback_plan::FIELD_TEXTURES {
        return caps;
    }
    let measured = crate::gpu_video::VideoRenderer::new(device, wgpu::TextureFormat::Rgba8Unorm)
        .and_then(|r| {
            r.measure_field_ms(
                device,
                queue,
                width,
                height,
                crate::playback_plan::DeinterlaceMethod::MotionAdaptive,
            )
        });
    match measured {
        Ok(ms) => {
            let megapixels =
                f64::from(width) * f64::from(height) / crate::playback_plan::PIXELS_PER_MEGAPIXEL;
            caps.adaptive_ms_per_megapixel = (megapixels > 0.0).then_some(ms / megapixels);
        }
        Err(e) => tracing::warn!("deinterlace cost not measured: {e}"),
    }
    caps
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
pub fn gpu_caps(adapter: &wgpu::Adapter, device: &wgpu::Device) -> crate::playback_plan::GpuCaps {
    let features = device.features();
    let rgb10 = adapter
        .get_texture_format_features(wgpu::TextureFormat::Rgb10a2Unorm)
        .allowed_usages
        .contains(wgpu::TextureUsages::RENDER_ATTACHMENT);
    crate::playback_plan::GpuCaps {
        name: adapter.get_info().name,
        texture_format_16bit_norm: features.contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM),
        external_memory_fd: features.contains(wgpu::Features::VULKAN_EXTERNAL_MEMORY_FD),
        drm_format_modifier: drm_format_modifier(device),
        rgb10a2_surface: rgb10,
        max_texture_dimension: device.limits().max_texture_dimension_2d,
        dmabuf_import: dmabuf_import(device),
        sand_detile: true,
        cuda_bridge: true,
        detile_ms_per_megapixel: None,
        detile_spread_ms_per_megapixel: None,
        upload_8bit_ms_per_megapixel: None,
        upload_8bit_spread_ms_per_megapixel: None,
        upload_10bit_ms_per_megapixel: None,
        upload_10bit_spread_ms_per_megapixel: None,
        draw_ms_per_megapixel: None,
        draw_spread_ms_per_megapixel: None,
        pci_bus_id: pci_bus_id(&adapter.get_info().device_pci_bus_id),
    }
}

pub fn pci_bus_id(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    #[cfg(feature = "hwmedia")]
    return Some(hwmedia::normalize_pci_bus_id(text));
    #[cfg(not(feature = "hwmedia"))]
    return Some(text.to_ascii_lowercase());
}

#[cfg(all(target_os = "linux", feature = "hwmedia"))]
pub fn measure_detile(device: &wgpu::Device, queue: &wgpu::Queue) -> Result<(f64, f64), String> {
    use hwmedia::sand::SandLayout;
    use hwmedia::wgpu_import::sand::{SandDetile, WideSamples};
    let side = device.limits().max_texture_dimension_2d / MEASURE_SIDE_DIVISOR;
    let layout = SandLayout {
        bit_depth: MEASURE_BIT_DEPTH,
        col_height: side as usize,
    };
    let pass = SandDetile::new(device).map_err(|e| e.to_string())?;
    let megapixels = f64::from(side) * f64::from(side) / crate::playback_plan::PIXELS_PER_MEGAPIXEL;
    let mut samples = Vec::new();
    for _ in 0..MEASURE_REPEATS {
        let took = pass
            .measure(
                device,
                queue,
                layout,
                side,
                side,
                WideSamples::for_device(device),
            )
            .map_err(|e| e.to_string())?;
        samples.push(took.as_secs_f64() * MEASURE_MS_PER_SECOND / megapixels);
    }
    Ok(rate_and_range(&samples))
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
fn rate_and_range(samples: &[f64]) -> (f64, f64) {
    let rate = samples.iter().sum::<f64>() / samples.len() as f64;
    let high = samples.iter().fold(f64::NEG_INFINITY, |m, v| m.max(*v));
    let low = samples.iter().fold(f64::INFINITY, |m, v| m.min(*v));
    (rate, high - low)
}

#[cfg(all(target_os = "linux", feature = "hwmedia"))]
pub fn gpu_caps_measured(
    adapter: &wgpu::Adapter,
    device: &wgpu::Device,
    queue: &wgpu::Queue,
) -> crate::playback_plan::GpuCaps {
    let mut caps = gpu_caps(adapter, device);
    merge_cached_rates(&mut caps);
    if caps.dmabuf_import.is_ok() && caps.detile_ms_per_megapixel.is_none() {
        match measure_detile(device, queue) {
            Ok((rate, spread)) => {
                caps.detile_ms_per_megapixel = Some(rate);
                caps.detile_spread_ms_per_megapixel = Some(spread);
            }
            Err(why) => tracing::warn!("de-tile cost not measured: {why}"),
        }
    }
    remember_rates(&caps);
    caps
}

#[cfg(any(
    all(target_os = "linux", not(feature = "hwmedia")),
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
pub fn gpu_caps_measured(
    adapter: &wgpu::Adapter,
    device: &wgpu::Device,
    _queue: &wgpu::Queue,
) -> crate::playback_plan::GpuCaps {
    let mut caps = gpu_caps(adapter, device);
    merge_cached_rates(&mut caps);
    caps
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
static MEASURED_RATES: std::sync::Mutex<Vec<(String, crate::playback_plan::GpuCaps)>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
fn rate_key(gpu: &crate::playback_plan::GpuCaps) -> String {
    format!("{}|{}", gpu.name, gpu.pci_bus_id.as_deref().unwrap_or(""))
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
fn merge_cached_rates(gpu: &mut crate::playback_plan::GpuCaps) {
    let key = rate_key(gpu);
    let cached = MEASURED_RATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, g)| g.clone());
    let Some(from) = cached else { return };
    let pairs = [
        (
            &from.detile_ms_per_megapixel,
            &mut gpu.detile_ms_per_megapixel,
        ),
        (
            &from.detile_spread_ms_per_megapixel,
            &mut gpu.detile_spread_ms_per_megapixel,
        ),
        (
            &from.upload_8bit_ms_per_megapixel,
            &mut gpu.upload_8bit_ms_per_megapixel,
        ),
        (
            &from.upload_8bit_spread_ms_per_megapixel,
            &mut gpu.upload_8bit_spread_ms_per_megapixel,
        ),
        (
            &from.upload_10bit_ms_per_megapixel,
            &mut gpu.upload_10bit_ms_per_megapixel,
        ),
        (
            &from.upload_10bit_spread_ms_per_megapixel,
            &mut gpu.upload_10bit_spread_ms_per_megapixel,
        ),
        (&from.draw_ms_per_megapixel, &mut gpu.draw_ms_per_megapixel),
        (
            &from.draw_spread_ms_per_megapixel,
            &mut gpu.draw_spread_ms_per_megapixel,
        ),
    ];
    for (value, slot) in pairs {
        if let Some(v) = value {
            *slot = Some(*v);
        }
    }
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
fn remember_rates(gpu: &crate::playback_plan::GpuCaps) {
    let key = rate_key(gpu);
    let mut cache = MEASURED_RATES.lock().unwrap_or_else(|e| e.into_inner());
    match cache.iter_mut().find(|(k, _)| *k == key) {
        Some((_, entry)) => *entry = gpu.clone(),
        None => cache.push((key, gpu.clone())),
    }
}

#[cfg(all(target_os = "linux", feature = "hwmedia"))]
const MEASURE_BIT_DEPTH: u8 = 10;
#[cfg(all(target_os = "linux", feature = "hwmedia"))]
const MEASURE_MS_PER_SECOND: f64 = 1000.0;

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
const MEASURE_REPEATS: usize = 3;
#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
const MEASURE_SIDE_DIVISOR: u32 = 4;

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
fn sample_rate(
    device: &wgpu::Device,
    mut run: impl FnMut() -> Result<f64, crate::gpu_video::GpuVideoError>,
) -> Result<(f64, f64), String> {
    let mut samples = Vec::new();
    for _ in 0..MEASURE_REPEATS {
        let memory = device.push_error_scope(wgpu::ErrorFilter::OutOfMemory);
        let validation = device.push_error_scope(wgpu::ErrorFilter::Validation);
        let sample = run();
        let refused = [validation, memory]
            .into_iter()
            .filter_map(|scope| pollster::block_on(scope.pop()))
            .last();
        if let Some(error) = refused {
            return Err(format!("the GPU refused the sample: {error}"));
        }
        samples.push(sample.map_err(|e| e.to_string())?);
    }
    Ok(rate_and_range(&samples))
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
pub fn measure_route_rates(
    device: &wgpu::Device,
    queue: &wgpu::Queue,
    gpu: &mut crate::playback_plan::GpuCaps,
    colour: Option<&crate::colour::ColourInfo>,
    display: &crate::colour::DisplayCaps,
) {
    use crate::gpu_video::VideoRenderer;
    use crate::video::PixelFormat;
    merge_cached_rates(gpu);
    if gpu.upload_8bit_ms_per_megapixel.is_some()
        && gpu.upload_10bit_ms_per_megapixel.is_some()
        && gpu.draw_ms_per_megapixel.is_some()
    {
        return;
    }
    let renderer = match VideoRenderer::new(device, wgpu::TextureFormat::Rgba8Unorm) {
        Ok(r) => r,
        Err(e) => {
            tracing::warn!("route stage costs not measured: {e}");
            return;
        }
    };
    if let Some(params) =
        colour.and_then(|c| crate::gpu_video::ColorParams::from_colour(c, display).ok())
    {
        renderer.set_color_params(queue, params);
    }
    let side = device.limits().max_texture_dimension_2d / MEASURE_SIDE_DIVISOR;
    let megapixels = f64::from(side) * f64::from(side) / crate::playback_plan::PIXELS_PER_MEGAPIXEL;
    if megapixels <= 0.0 {
        return;
    }
    let upload = |format| {
        sample_rate(device, || {
            renderer.measure_upload_ms(device, queue, side, side, format)
        })
    };
    match upload(PixelFormat::Nv12) {
        Ok((ms, range)) => {
            gpu.upload_8bit_ms_per_megapixel = Some(ms / megapixels);
            gpu.upload_8bit_spread_ms_per_megapixel = Some(range / megapixels);
        }
        Err(why) => tracing::warn!("8 bit upload cost not measured: {why}"),
    }
    match upload(PixelFormat::P010) {
        Ok((ms, range)) => {
            gpu.upload_10bit_ms_per_megapixel = Some(ms / megapixels);
            gpu.upload_10bit_spread_ms_per_megapixel = Some(range / megapixels);
        }
        Err(why) => tracing::warn!("10 bit upload cost not measured: {why}"),
    }
    match sample_rate(device, || {
        renderer.measure_draw_ms(
            device,
            queue,
            side,
            side,
            PixelFormat::P010,
            wgpu::TextureFormat::Rgba8Unorm,
        )
    }) {
        Ok((ms, range)) => {
            gpu.draw_ms_per_megapixel = Some(ms / megapixels);
            gpu.draw_spread_ms_per_megapixel = Some(range / megapixels);
        }
        Err(why) => tracing::warn!("draw cost not measured: {why}"),
    }
    remember_rates(gpu);
}

#[cfg(target_os = "linux")]
fn drm_format_modifier(device: &wgpu::Device) -> bool {
    crate::zero_copy::linux::is_drm_format_modifier_enabled(device)
}

#[cfg(not(target_os = "linux"))]
fn drm_format_modifier(_device: &wgpu::Device) -> bool {
    false
}

#[cfg(all(target_os = "linux", feature = "hwmedia"))]
pub fn dmabuf_import(device: &wgpu::Device) -> Result<(), String> {
    use hwmedia::wgpu_import::dma_heap::{heap_names, probe_heap};
    let heaps = heap_names();
    let ordered = heaps
        .iter()
        .filter(|h| h.as_str() == "system")
        .chain(heaps.iter().filter(|h| h.as_str() != "system"));
    import_verdict(ordered.map(|heap| probe_heap(device, heap)), || {
        crate::zero_copy::linux::is_dmabuf_import_available(device)
    })
}

#[cfg(all(target_os = "linux", feature = "hwmedia"))]
fn import_verdict(
    probes: impl IntoIterator<Item = hwmedia::wgpu_import::DmabufProbe>,
    extensions_enabled: impl FnOnce() -> bool,
) -> Result<(), String> {
    let mut refusals = Vec::new();
    let mut unprobed = Vec::new();
    for probe in probes {
        tracing::info!(
            ok = probe.ok,
            refusal = probe.refusal.as_deref().unwrap_or_default(),
            detail = %probe.detail,
            "dmabuf import probe"
        );
        if probe.ok {
            return Ok(());
        }
        let why = probe.refusal.unwrap_or_default();
        if why.contains("allocation:") {
            unprobed.push(why);
        } else {
            refusals.push(why);
        }
    }
    if !refusals.is_empty() {
        return Err(refusals.join("; "));
    }
    if extensions_enabled() {
        return Ok(());
    }
    unprobed.push("the Vulkan device enables no DMABuf import extension".into());
    Err(unprobed.join("; "))
}

#[cfg(all(target_os = "linux", not(feature = "hwmedia")))]
pub fn dmabuf_import(device: &wgpu::Device) -> Result<(), String> {
    if crate::zero_copy::linux::is_dmabuf_import_available(device) {
        Ok(())
    } else {
        Err("the Vulkan device enables no DMABuf import extension".into())
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
pub fn dmabuf_import(_device: &wgpu::Device) -> Result<(), String> {
    Err("DMABuf import is a Linux route".into())
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
pub fn wanted_features(adapter: &wgpu::Adapter) -> wgpu::Features {
    adapter.features()
        & (wgpu::Features::TEXTURE_FORMAT_16BIT_NORM | wgpu::Features::VULKAN_EXTERNAL_MEMORY_FD)
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
#[derive(Debug, Clone, Default)]
pub struct GpuSelection {
    pub pci_bus: Option<String>,
    pub masked: wgpu::Features,
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
pub fn open_gpu(
    instance: &wgpu::Instance,
    surface: Option<&wgpu::Surface<'_>>,
    selection: &GpuSelection,
) -> Result<(wgpu::Adapter, wgpu::Device, wgpu::Queue), String> {
    let masked = selection.masked;
    let adapter = match selection.pci_bus.as_deref().filter(|b| !b.is_empty()) {
        Some(bus) => pollster::block_on(instance.enumerate_adapters(wgpu::Backends::VULKAN))
            .into_iter()
            .find(|a| a.get_info().device_pci_bus_id.eq_ignore_ascii_case(bus))
            .ok_or_else(|| format!("no adapter at pci {bus}"))?,
        None => pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
            power_preference: wgpu::PowerPreference::LowPower,
            force_fallback_adapter: false,
            compatible_surface: surface,
            apply_limit_buckets: false,
        }))
        .map_err(|e| format!("no adapter: {e}"))?,
    };
    let descriptor = wgpu::DeviceDescriptor {
        label: Some("lumina"),
        required_limits: wgpu::Limits::downlevel_defaults().using_resolution(adapter.limits()),
        required_features: wanted_features(&adapter) - masked,
        ..Default::default()
    };
    #[cfg(target_os = "android")]
    let (device, queue) = crate::android_gpu::open_device(&adapter, &descriptor)?;
    #[cfg(not(target_os = "android"))]
    let (device, queue) = pollster::block_on(adapter.request_device(&descriptor))
        .map_err(|e| format!("no device: {e}"))?;
    note_opened(&adapter, &device, &queue);
    Ok((adapter, device, queue))
}

static OPENED: std::sync::Mutex<Option<crate::playback_plan::GpuCaps>> =
    std::sync::Mutex::new(None);

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "android",
    target_os = "ios"
))]
pub fn note_opened(adapter: &wgpu::Adapter, device: &wgpu::Device, queue: &wgpu::Queue) {
    *OPENED.lock().unwrap_or_else(|e| e.into_inner()) =
        Some(gpu_caps_measured(adapter, device, queue));
}

#[cfg(target_os = "linux")]
pub fn note_plane_renderer(adapter: &wgpu::Adapter, device: &wgpu::Device) {
    let mut caps = gpu_caps(adapter, device);
    merge_cached_rates(&mut caps);
    *OPENED.lock().unwrap_or_else(|e| e.into_inner()) = Some(crate::playback_plan::GpuCaps {
        sand_detile: false,
        cuda_bridge: false,
        ..caps
    });
}

#[derive(Debug, Clone, PartialEq)]
pub struct SoftwareDecodeRate {
    pub ms_per_frame: f64,
    pub spread_ms: f64,
    pub source: String,
}

static DECODE_RATES: std::sync::Mutex<Vec<(String, SoftwareDecodeRate)>> =
    std::sync::Mutex::new(Vec::new());

fn decode_key(url: &str, stream: &crate::media_backend::StreamInfo) -> String {
    let url = url.split('#').next().unwrap_or(url);
    format!(
        "{url}|{}|{}x{}|{}",
        stream.codec,
        stream.width,
        stream.height,
        stream.bit_depth.unwrap_or(8)
    )
}

pub fn remember_decode_rate(
    url: &str,
    stream: &crate::media_backend::StreamInfo,
    rate: SoftwareDecodeRate,
) {
    let key = decode_key(url, stream);
    let mut cache = DECODE_RATES.lock().unwrap_or_else(|e| e.into_inner());
    match cache.iter_mut().find(|(k, _)| *k == key) {
        Some((_, entry)) => *entry = rate,
        None => cache.push((key, rate)),
    }
}

pub fn decode_rate(
    url: &str,
    stream: &crate::media_backend::StreamInfo,
) -> Option<SoftwareDecodeRate> {
    let key = decode_key(url, stream);
    DECODE_RATES
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, rate)| rate.clone())
}

#[cfg(target_os = "linux")]
pub fn import_refusal() -> Option<String> {
    let opened = OPENED.lock().unwrap_or_else(|e| e.into_inner());
    opened.as_ref().and_then(|g| g.dmabuf_import.clone().err())
}

#[cfg(target_os = "linux")]
pub fn note_import_refused(why: &str) {
    let mut opened = OPENED.lock().unwrap_or_else(|e| e.into_inner());
    let Some(gpu) = opened.as_mut().filter(|g| g.dmabuf_import.is_ok()) else {
        return;
    };
    tracing::warn!("DMABuf import failed, frames are copied from now on: {why}");
    gpu.dmabuf_import = Err(why.to_string());
}

pub fn opened_gpu() -> Option<crate::playback_plan::GpuCaps> {
    OPENED.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

#[cfg(feature = "hwmedia")]
fn is_video_decode(e: &hwmedia::CodecCaps) -> bool {
    e.media == hwmedia::Media::Video && e.direction == hwmedia::Direction::Decode
}

#[cfg(feature = "hwmedia")]
fn entry_name(e: &hwmedia::CodecCaps) -> String {
    format!("{} {}", e.provider, e.codec.name())
}

#[cfg(feature = "hwmedia")]
const NVDEC_PROVIDER: &str = "nvidia";

#[cfg(feature = "hwmedia")]
const SAND_PROVIDER: &str = "v4l2-stateless";

#[cfg(feature = "hwmedia")]
pub fn native_kinds(e: &hwmedia::CodecCaps) -> Vec<String> {
    let mut kinds: Vec<String> = e.native.iter().map(|k| format!("{k:?}")).collect();
    let nvdec =
        e.provider == NVDEC_PROVIDER && cfg!(all(target_os = "linux", target_pointer_width = "64"));
    let cuda = format!("{:?}", hwmedia::NativeKind::CudaDevice);
    if nvdec && !kinds.contains(&cuda) {
        kinds.push(cuda);
    }
    if e.provider == SAND_PROVIDER && e.native.contains(&hwmedia::NativeKind::DmaBuf) {
        kinds.push(crate::playback_plan::SAND_DETILE.into());
    }
    kinds
}

#[cfg(feature = "hwmedia")]
pub fn hardware_decoders(caps: &hwmedia::Capabilities) -> Vec<DecoderCaps> {
    caps.entries
        .iter()
        .filter(|e| is_video_decode(e) && e.implementation == hwmedia::Implementation::Hardware)
        .map(|e| DecoderCaps {
            name: entry_name(e),
            hardware: true,
            codec: e.codec.name().to_string(),
            max_width: if e.max_width == 0 {
                UNBOUNDED
            } else {
                e.max_width
            },
            max_height: if e.max_height == 0 {
                UNBOUNDED
            } else {
                e.max_height
            },
            bit_depths: e.bit_depths.clone(),
            native: native_kinds(e),
            pci_bus_id: e
                .device
                .as_ref()
                .and_then(|d| d.pci_bus_id.as_deref())
                .and_then(pci_bus_id),
            decode_ms_per_frame: None,
            decode_spread_ms: None,
            decode_source: None,
            cpu_share: Some(crate::playback_plan::HARDWARE_DECODE_CPU_SHARE),
        })
        .collect()
}

#[cfg(feature = "hwmedia")]
pub fn decoders_not_offered(
    caps: &hwmedia::Capabilities,
    absent: &[hwmedia::Error],
) -> Vec<crate::playback_plan::Rejected> {
    let entries = caps
        .entries
        .iter()
        .filter(|e| is_video_decode(e) && e.implementation != hwmedia::Implementation::Hardware)
        .map(|e| crate::playback_plan::Rejected {
            stage: "decoder",
            option: entry_name(e),
            reason: format!(
                "hwmedia lists it as {:?}, only verified hardware is offered",
                e.implementation
            ),
            cost: None,
        });
    let missing = absent.iter().map(|e| crate::playback_plan::Rejected {
        stage: "decoder",
        option: "hwmedia backend".into(),
        reason: e.message.clone(),
        cost: None,
    });
    entries.chain(missing).collect()
}

#[cfg(feature = "hwmedia")]
pub fn hwmedia_audio_caps() -> hwmedia::Capabilities {
    #[cfg(target_os = "linux")]
    {
        hwmedia::Backend::capabilities(&hwmedia::LinuxBackend::probe_for(hwmedia::Media::Audio))
    }
    #[cfg(not(target_os = "linux"))]
    {
        hwmedia::default_backend().capabilities()
    }
}

#[cfg(feature = "hwmedia")]
pub fn hwmedia_backend_report() -> (hwmedia::Capabilities, Vec<hwmedia::Error>) {
    #[cfg(target_os = "linux")]
    {
        let backend = hwmedia::LinuxBackend::probe();
        let caps = hwmedia::Backend::capabilities(&backend);
        let caps = with_device_caps(caps, &crate::decode_open::devices(), |device| {
            crate::decode_open::backend_for(device).capabilities()
        });
        (caps, backend.absent().to_vec())
    }
    #[cfg(not(target_os = "linux"))]
    {
        (hwmedia::default_backend().capabilities(), Vec::new())
    }
}

#[cfg(all(feature = "hwmedia", target_os = "linux"))]
fn with_device_caps(
    mut caps: hwmedia::Capabilities,
    devices: &[crate::decode_open::Device],
    mut probe: impl FnMut(&crate::decode_open::Device) -> hwmedia::Capabilities,
) -> hwmedia::Capabilities {
    for device in devices {
        merge_device_caps(&mut caps, probe(device));
    }
    caps
}

#[cfg(all(feature = "hwmedia", target_os = "linux"))]
fn merge_device_caps(caps: &mut hwmedia::Capabilities, more: hwmedia::Capabilities) {
    for entry in more.entries {
        let listed = caps.entries.iter().any(|e| {
            e.media == entry.media
                && e.direction == entry.direction
                && e.codec == entry.codec
                && e.implementation == entry.implementation
                && e.provider == entry.provider
                && same_device(e.device.as_ref(), entry.device.as_ref())
        });
        if !listed {
            caps.entries.push(entry);
        }
    }
}

#[cfg(all(feature = "hwmedia", target_os = "linux"))]
fn same_device(a: Option<&hwmedia::DeviceIdentity>, b: Option<&hwmedia::DeviceIdentity>) -> bool {
    let key = |device: Option<&hwmedia::DeviceIdentity>| {
        device.map(|d| {
            (
                d.pci_bus_id.as_deref().and_then(pci_bus_id),
                d.uuid,
                d.luid,
                d.registry_id,
            )
        })
    };
    key(a) == key(b)
}

#[cfg(ffmpeg_backend)]
const SOFTWARE_CODECS: [(&str, ffmpeg_next::codec::Id); 6] = [
    ("h264", ffmpeg_next::codec::Id::H264),
    ("hevc", ffmpeg_next::codec::Id::HEVC),
    ("av1", ffmpeg_next::codec::Id::AV1),
    ("vp8", ffmpeg_next::codec::Id::VP8),
    ("vp9", ffmpeg_next::codec::Id::VP9),
    ("mpeg2", ffmpeg_next::codec::Id::MPEG2VIDEO),
];

#[cfg(ffmpeg_backend)]
fn software_codec_name(codec: &str) -> String {
    match codec.to_lowercase().as_str() {
        "avc" => "h264".into(),
        "h265" => "hevc".into(),
        "mpeg2video" => "mpeg2".into(),
        other => other.to_string(),
    }
}

#[cfg(ffmpeg_backend)]
fn software_decoder_for(name: &str) -> Option<DecoderCaps> {
    use ffmpeg_next as ffmpeg;
    let (name, id) = SOFTWARE_CODECS
        .iter()
        .find(|(known, _)| *known == name)
        .copied()?;
    let codec = ffmpeg::decoder::find(id)?;
    let mut depths: Vec<u8> = codec
        .video()
        .ok()
        .and_then(|v| v.formats())
        .map(|formats| {
            formats
                .map(|f| {
                    f.descriptor()
                        .map(|d| depth_of_format_name(d.name()))
                        .unwrap_or(8)
                })
                .collect()
        })
        .unwrap_or_default();
    depths.sort_unstable();
    depths.dedup();
    Some(DecoderCaps {
        name: format!("software {name}"),
        hardware: false,
        codec: name.to_string(),
        max_width: UNBOUNDED,
        max_height: UNBOUNDED,
        bit_depths: depths,
        native: Vec::new(),
        pci_bus_id: None,
        decode_ms_per_frame: None,
        decode_spread_ms: None,
        decode_source: None,
        cpu_share: crate::media_decoder::decoder_cpu_share(),
    })
}

#[cfg(ffmpeg_backend)]
pub fn software_decoders() -> Vec<DecoderCaps> {
    SOFTWARE_CODECS
        .iter()
        .filter_map(|(name, _)| software_decoder_for(name))
        .collect()
}

#[cfg(ffmpeg_backend)]
pub fn software_decoder_caps(codec: &str) -> Option<DecoderCaps> {
    software_decoder_for(&software_codec_name(codec))
}

pub fn depth_of_format_name(name: &str) -> u8 {
    let deep = |d: &str| {
        ["le", "be"]
            .iter()
            .any(|e| name.contains(&format!("{d}{e}")))
            || name.contains(&format!("p0{d}"))
    };
    if deep("12") {
        12
    } else if deep("10") {
        10
    } else {
        8
    }
}

#[cfg(all(feature = "hwmedia", ffmpeg_backend))]
pub fn video_decoders(caps: &hwmedia::Capabilities) -> Vec<DecoderCaps> {
    let mut out = hardware_decoders(caps);
    out.extend(software_decoders());
    out
}

#[cfg(device_audio_backend)]
pub fn sink_range(device: &cpal::Device) -> Result<crate::playback_plan::SinkRange, String> {
    use cpal::traits::DeviceTrait;
    let configs: Vec<_> = device
        .supported_output_configs()
        .map_err(|e| format!("{e}"))?
        .collect();
    if configs.is_empty() {
        return Err("the device lists no output configs".into());
    }
    let range = |v: Option<u32>| v.ok_or_else(|| "the configs carry no range".to_string());
    let min_rate = range(configs.iter().map(|c| c.min_sample_rate()).min())?;
    let max_rate = range(configs.iter().map(|c| c.max_sample_rate()).max())?;
    let max_channels = range(
        configs
            .iter()
            .map(|c| u32::from(crate::audio_output::usable_channels(c.channels())))
            .max(),
    )?;
    let buffer_frames = configs.iter().find_map(|c| match c.buffer_size() {
        cpal::SupportedBufferSize::Range { min, max } => Some((*min, *max)),
        cpal::SupportedBufferSize::Unknown => None,
    });
    Ok(crate::playback_plan::SinkRange {
        name: crate::audio_output::device_name_of(device),
        caps: crate::audio_policy::SinkCaps::pcm(max_channels),
        rates: Some((min_rate, max_rate)),
        buffer_frames,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "hwmedia")]
    fn entry(
        codec: hwmedia::Codec,
        implementation: hwmedia::Implementation,
        depths: &[u8],
    ) -> hwmedia::CodecCaps {
        let mut e = hwmedia::CodecCaps::new(
            hwmedia::Media::Video,
            hwmedia::Direction::Decode,
            codec,
            implementation,
        );
        e.provider = "fake".into();
        e.bit_depths = depths.to_vec();
        e
    }

    #[cfg(all(target_os = "linux", feature = "hwmedia"))]
    #[test]
    fn an_import_that_no_heap_could_probe_is_decided_by_the_vulkan_extensions() {
        let probe = |ok: bool, refusal: &str| hwmedia::wgpu_import::DmabufProbe {
            ok,
            refusal: (!ok).then(|| refusal.to_string()),
            detail: String::new(),
        };
        let denied = "dma_heap system allocation: Permission denied";
        let invalid = "vkAllocateMemory import: ERROR_INVALID_EXTERNAL_HANDLE";
        for enabled in [false, true] {
            for heaps in [vec![], vec![probe(false, denied)]] {
                assert_eq!(
                    import_verdict(heaps, || enabled).is_ok(),
                    enabled,
                    "nothing probed, extensions {enabled}"
                );
            }
            assert!(import_verdict([probe(true, "")], || enabled).is_ok());
            assert_eq!(
                import_verdict([probe(false, denied), probe(false, invalid)], || enabled),
                Err(invalid.to_string())
            );
        }
    }

    #[cfg(all(target_os = "linux", feature = "hwmedia"))]
    #[test]
    fn a_refused_import_probe_logs_why() {
        #[derive(Clone, Default)]
        struct Sink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Sink {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                if let Ok(mut log) = self.0.lock() {
                    log.extend_from_slice(b);
                }
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Sink {
            type Writer = Sink;
            fn make_writer(&'a self) -> Sink {
                self.clone()
            }
        }
        let sink = Sink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(sink.clone())
            .with_ansi(false)
            .finish();
        let denied = "dma_heap system allocation: Permission denied";
        let verdict = tracing::subscriber::with_default(subscriber, || {
            import_verdict(
                [hwmedia::wgpu_import::DmabufProbe {
                    ok: false,
                    refusal: Some(denied.into()),
                    detail: String::new(),
                }],
                || true,
            )
        });
        assert!(verdict.is_ok());
        let log = sink.0.lock().map(|l| l.clone()).unwrap_or_default();
        let log = String::from_utf8_lossy(&log);
        assert!(log.contains(denied), "the probe log gives no reason: {log}");
    }

    #[cfg(feature = "hwmedia")]
    #[test]
    fn only_hardware_video_decode_entries_become_hardware_decoders() {
        let mut caps = hwmedia::Capabilities::empty("fake");
        caps.entries.push(entry(
            hwmedia::Codec::Hevc,
            hwmedia::Implementation::Hardware,
            &[8, 10],
        ));
        caps.entries.push(entry(
            hwmedia::Codec::H264,
            hwmedia::Implementation::NotHardware,
            &[8],
        ));
        let found = hardware_decoders(&caps);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].codec, "hevc");
        assert!(found[0].hardware);
        assert_eq!(found[0].bit_depths, vec![8, 10]);
        assert_eq!(found[0].max_width, UNBOUNDED);
    }

    #[cfg(all(feature = "hwmedia", ffmpeg_backend))]
    fn inputs_for(
        caps: &hwmedia::Capabilities,
        absent: &[hwmedia::Error],
        source: (&str, u8, u32, u32),
        dmabuf_import: bool,
    ) -> crate::playback_plan::PlaybackInputs {
        use crate::colour::ColourInfo;
        use crate::playback_plan::*;
        let (codec, bit_depth, width, height) = source;
        PlaybackInputs {
            video: Some(VideoSource {
                codec: codec.into(),
                width,
                height,
                frame_rate: 23.976,
                field_order: FieldOrder::Progressive,
                colour: ColourInfo {
                    bit_depth,
                    ..Default::default()
                },
            }),
            audio: None,
            video_decoders: video_decoders(caps),
            audio_decoders: vec![],
            gpu: GpuCaps {
                name: "test gpu".into(),
                texture_format_16bit_norm: false,
                external_memory_fd: true,
                drm_format_modifier: true,
                rgb10a2_surface: false,
                max_texture_dimension: 8192,
                dmabuf_import: if dmabuf_import {
                    Ok(())
                } else {
                    Err("scripted refusal".into())
                },
                sand_detile: true,
                cuda_bridge: true,
                detile_ms_per_megapixel: None,
                detile_spread_ms_per_megapixel: None,
                upload_8bit_ms_per_megapixel: None,
                upload_8bit_spread_ms_per_megapixel: None,
                upload_10bit_ms_per_megapixel: None,
                upload_10bit_spread_ms_per_megapixel: None,
                draw_ms_per_megapixel: None,
                draw_spread_ms_per_megapixel: None,
                pci_bus_id: None,
            },
            display: DisplayModes {
                caps: crate::colour::DisplayCaps::sdr(),
                surface: Some(Default::default()),
                refresh_mhz: vec![],
                link_bit_depths: vec![8],
            },
            sink: SinkRange {
                name: "test sink".into(),
                caps: crate::audio_policy::SinkCaps::pcm(2),
                rates: None,
                buffer_frames: None,
            },
            sink_unread: None,
            preference: Default::default(),
            preferred_language: None,
            buffer_history: Default::default(),
            decoders_not_offered: decoders_not_offered(caps, absent),
            deinterlacer: Default::default(),
            passthrough_routes: vec![],
            player_output: None,
            decoder_override: None,
        }
    }

    #[cfg(all(feature = "hwmedia", ffmpeg_backend))]
    #[test]
    fn a_hardware_only_hevc_set_still_plays_h264_through_the_builds_software_decoder() {
        use crate::playback_plan::*;
        let mut caps = hwmedia::Capabilities::empty("fake");
        caps.entries.push(entry(
            hwmedia::Codec::Hevc,
            hwmedia::Implementation::Hardware,
            &[8, 10],
        ));
        let inputs = inputs_for(&caps, &[], ("h264", 8, 1920, 1080), true);
        let chosen = plan(&inputs, &[]).video.unwrap().unwrap().decoder;
        assert!(!chosen.hardware);
        assert_eq!(chosen.codec, "h264");
    }

    #[cfg(all(feature = "hwmedia", ffmpeg_backend))]
    #[test]
    fn the_stateless_decoder_is_chosen_or_refused_with_a_reason_over_the_fake_device_matrix() {
        use crate::playback_plan::*;
        let node_absent = hwmedia::Error::no_hardware("no V4L2 decoder node found");
        let mut cells = 0;
        for implementation in [
            None,
            Some(hwmedia::Implementation::Hardware),
            Some(hwmedia::Implementation::Unverified),
        ] {
            for depths in [vec![8u8], vec![8, 10]] {
                for native in [vec![], vec![hwmedia::NativeKind::DmaBuf]] {
                    for max in [(1920u32, 1088u32), (4096, 4096)] {
                        for dmabuf_import in [false, true] {
                            for source in
                                [(8u8, 1920u32, 1080u32), (10, 3840, 1604), (10, 1280, 720)]
                            {
                                cells += 1;
                                let mut caps = hwmedia::Capabilities::empty("linux");
                                let absent = match implementation {
                                    None => vec![node_absent.clone()],
                                    Some(imp) => {
                                        let mut e = entry(hwmedia::Codec::Hevc, imp, &depths);
                                        e.provider = "v4l2-stateless".into();
                                        (e.max_width, e.max_height) = max;
                                        e.native = native.clone();
                                        caps.entries.push(e);
                                        vec![]
                                    }
                                };
                                let inputs = inputs_for(
                                    &caps,
                                    &absent,
                                    ("hevc", source.0, source.1, source.2),
                                    dmabuf_import,
                                );
                                let planned = plan(&inputs, &[]);
                                let video = planned.video.clone().unwrap().unwrap();
                                let named = |stage: &str, what: &str| {
                                    planned.rejected.iter().any(|r| {
                                        r.stage == stage
                                            && (r.option.contains(what) || r.reason.contains(what))
                                    })
                                };
                                let fits = depths.contains(&source.0)
                                    && source.1 <= max.0
                                    && source.2 <= max.1;
                                let label = format!(
                                    "{implementation:?} {depths:?} {native:?} {max:?} import={dmabuf_import} {source:?}"
                                );
                                match implementation {
                                    None => {
                                        assert!(!video.decoder.hardware, "{label}");
                                        assert!(
                                            named("decoder", "no V4L2 decoder node"),
                                            "{label}"
                                        );
                                    }
                                    Some(hwmedia::Implementation::Unverified) => {
                                        assert!(!video.decoder.hardware, "{label}");
                                        assert!(named("decoder", "Unverified"), "{label}");
                                    }
                                    Some(_) if !fits => {
                                        assert!(!video.decoder.hardware, "{label}");
                                        assert!(named("decoder", "v4l2-stateless hevc"), "{label}");
                                    }
                                    Some(_) => {
                                        assert!(video.decoder.hardware, "{label}");
                                        assert_eq!(video.decoder.name, "v4l2-stateless hevc");
                                        let dmabuf = !native.is_empty() && dmabuf_import;
                                        assert_eq!(
                                            video.frames,
                                            if dmabuf {
                                                FrameRoute::DmaBuf
                                            } else {
                                                FrameRoute::CpuCopy
                                            },
                                            "{label}"
                                        );
                                        assert_eq!(
                                            named(
                                                "frames",
                                                "dmabuf import refused: scripted refusal"
                                            ),
                                            !native.is_empty() && !dmabuf_import,
                                            "{label}"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        assert_eq!(cells, 3 * 2 * 2 * 2 * 2 * 3);
    }

    #[cfg(all(feature = "hwmedia", target_os = "linux"))]
    fn at(bus: &str) -> Option<hwmedia::DeviceIdentity> {
        Some(hwmedia::DeviceIdentity {
            pci_bus_id: Some(bus.into()),
            ..Default::default()
        })
    }

    #[cfg(all(feature = "hwmedia", target_os = "linux", ffmpeg_backend))]
    #[test]
    fn the_other_gpus_nvidia_decoders_survive_the_merge_and_the_rendering_gpu_plans_a_cuda_bridge()
    {
        use crate::playback_plan::*;
        let mut vaapi_hevc = entry(
            hwmedia::Codec::Hevc,
            hwmedia::Implementation::Hardware,
            &[8],
        );
        vaapi_hevc.provider = "vaapi".into();
        vaapi_hevc.native = vec![hwmedia::NativeKind::DmaBuf];
        vaapi_hevc.device = at("0000:21:00.0");
        let mut nvidia_other = entry(
            hwmedia::Codec::Hevc,
            hwmedia::Implementation::Hardware,
            &[8, 10],
        );
        nvidia_other.provider = "nvidia".into();
        nvidia_other.device = at("0000:01:00.0");
        let mut nvidia_renderer = nvidia_other.clone();
        nvidia_renderer.device = at("0000:21:00.0");
        let mut base = hwmedia::Capabilities::empty("linux");
        base.entries.push(vaapi_hevc);
        base.entries.push(nvidia_other.clone());
        let device = |bus: &str, ordinal: usize| crate::decode_open::Device {
            backend: "nvidia",
            index: ordinal,
            ordinal,
            node: bus.into(),
            pci_bus_id: Some(bus.into()),
        };
        let devices = [device("0000:01:00.0", 0), device("0000:21:00.0", 1)];
        let caps = with_device_caps(base, &devices, |d| {
            let mut one = hwmedia::Capabilities::empty("nvidia");
            one.entries
                .push(if d.pci_bus_id.as_deref() == Some("0000:01:00.0") {
                    nvidia_other.clone()
                } else {
                    nvidia_renderer.clone()
                });
            one
        });
        let listed = hardware_decoders(&caps)
            .into_iter()
            .filter(|d| d.name == "nvidia hevc")
            .filter_map(|d| d.pci_bus_id)
            .collect::<Vec<_>>();
        assert_eq!(listed, vec!["0000:01:00.0", "0000:21:00.0"]);
        let mut inputs = inputs_for(&caps, &[], ("hevc", 10, 3840, 1604), false);
        inputs.gpu.texture_format_16bit_norm = true;
        for bus in ["0000:01:00.0", "0000:21:00.0"] {
            inputs.gpu.pci_bus_id = Some(bus.into());
            let planned = plan(&inputs, &[]);
            let video = planned.video.clone().unwrap().unwrap();
            assert_eq!(video.decoder.name, "nvidia hevc", "{bus}");
            assert_eq!(video.decoder.pci_bus_id.as_deref(), Some(bus), "{bus}");
            assert_eq!(video.frames, FrameRoute::CudaBridge, "{bus}");
        }
    }

    fn measured(name: &str, rate: Option<f64>) -> crate::playback_plan::GpuCaps {
        crate::playback_plan::GpuCaps {
            name: name.into(),
            detile_ms_per_megapixel: rate,
            detile_spread_ms_per_megapixel: rate,
            upload_8bit_ms_per_megapixel: rate,
            upload_8bit_spread_ms_per_megapixel: rate,
            upload_10bit_ms_per_megapixel: rate,
            upload_10bit_spread_ms_per_megapixel: rate,
            draw_ms_per_megapixel: rate,
            draw_spread_ms_per_megapixel: rate,
            ..crate::playback_plan::GpuCaps::unread()
        }
    }

    #[test]
    fn rates_measured_on_a_gpu_are_reused_for_that_gpu_and_no_other() {
        let first = measured("cache test gpu one", Some(1.5));
        remember_rates(&first);
        let mut again = measured("cache test gpu one", None);
        merge_cached_rates(&mut again);
        assert_eq!(again, first);
        let mut other = measured("cache test gpu two", None);
        merge_cached_rates(&mut other);
        assert_eq!(other, measured("cache test gpu two", None));
        let mut fresher = measured("cache test gpu one", Some(2.5));
        merge_cached_rates(&mut fresher);
        assert_eq!(fresher, first);
    }

    #[cfg(ffmpeg_backend)]
    #[test]
    fn the_build_lists_its_software_decoders_with_their_bit_depths() {
        let found = software_decoders();
        assert!(found.iter().all(|d| !d.hardware));
        assert!(found
            .iter()
            .any(|d| d.codec == "h264" && d.accepts_depth(8)));
    }

    #[test]
    fn a_device_opened_by_lumina_reports_its_own_features_in_the_gpu_caps() {
        let instance = wgpu::Instance::default();
        let Ok((adapter, device, _queue)) = open_gpu(&instance, None, &GpuSelection::default())
        else {
            return;
        };
        let caps = gpu_caps(&adapter, &device);
        assert_eq!(
            caps.texture_format_16bit_norm,
            device
                .features()
                .contains(wgpu::Features::TEXTURE_FORMAT_16BIT_NORM)
        );
        assert_eq!(
            caps.max_texture_dimension,
            device.limits().max_texture_dimension_2d
        );
        assert_eq!(
            wanted_features(&adapter) & !adapter.features(),
            wgpu::Features::empty()
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_device_opened_by_lumina_can_share_memory_with_the_cuda_bridge_when_the_adapter_can() {
        let instance = wgpu::Instance::default();
        let Ok((adapter, device, _queue)) = open_gpu(&instance, None, &GpuSelection::default())
        else {
            return;
        };
        let share = wgpu::Features::VULKAN_EXTERNAL_MEMORY_FD;
        assert_eq!(
            device.features().contains(share),
            adapter.features().contains(share),
            "{}",
            adapter.get_info().name
        );
    }

    #[test]
    fn a_masked_device_reports_no_16_bit_textures_and_the_plan_takes_half_float_planes() {
        let instance = wgpu::Instance::default();
        let Ok((adapter, device, _queue)) = open_gpu(
            &instance,
            None,
            &GpuSelection {
                pci_bus: None,
                masked: wgpu::Features::TEXTURE_FORMAT_16BIT_NORM,
            },
        ) else {
            return;
        };
        let caps = gpu_caps(&adapter, &device);
        assert!(!caps.texture_format_16bit_norm);
        let (path, planes) = crate::playback_plan::ten_bit_layout(caps.texture_format_16bit_norm);
        assert_eq!(path, crate::playback_plan::ColourPath::TenBitInHalfFloat);
        assert_eq!(
            planes,
            [
                crate::playback_plan::PlaneFormat::R16Float,
                crate::playback_plan::PlaneFormat::Rg16Float
            ]
        );
    }

    #[test]
    fn a_sink_with_no_buffer_history_is_planned_at_its_smallest_reported_size_and_says_so() {
        let d = crate::audio_buffer::decide("x", Some((128, 256)), &Default::default());
        assert_eq!(d.choice, crate::audio_buffer::BufferChoice::Fixed(128));
        assert!(d.reason.contains("smallest size it reports"));
    }

    #[test]
    fn bit_depth_is_read_from_the_pixel_format_name() {
        assert_eq!(depth_of_format_name("yuv420p"), 8);
        assert_eq!(depth_of_format_name("nv12"), 8);
        assert_eq!(depth_of_format_name("yuv420p10le"), 10);
        assert_eq!(depth_of_format_name("p010le"), 10);
        assert_eq!(depth_of_format_name("yuv420p12le"), 12);
    }
}
