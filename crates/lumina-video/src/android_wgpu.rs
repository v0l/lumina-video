#[cfg(target_os = "android")]
pub fn android_wgpu_setup(
) -> Result<egui_wgpu::WgpuSetupExisting, Box<dyn std::error::Error + Send + Sync>> {
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });

    let adapter = pollster::block_on(instance.request_adapter(&wgpu::RequestAdapterOptions {
        power_preference: wgpu::PowerPreference::HighPerformance,
        ..Default::default()
    }))?;

    let descriptor = wgpu::DeviceDescriptor {
        label: Some("lumina-video android"),
        required_features: wgpu::Features::empty(),
        required_limits: adapter.limits(),
        ..Default::default()
    };
    let (device, queue) = lumina_video_core::android_gpu::open_device(&adapter, &descriptor)?;

    Ok(egui_wgpu::WgpuSetupExisting {
        instance,
        adapter,
        device,
        queue,
    })
}
