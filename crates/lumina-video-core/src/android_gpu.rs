use std::ffi::CStr;

pub const YCBCR_EXTENSION: &CStr = c"VK_KHR_sampler_ycbcr_conversion";

pub const HARDWARE_BUFFER_EXTENSIONS: &[&CStr] = &[
    c"VK_ANDROID_external_memory_android_hardware_buffer",
    c"VK_KHR_external_memory",
    c"VK_KHR_dedicated_allocation",
    YCBCR_EXTENSION,
    c"VK_KHR_external_semaphore",
    c"VK_KHR_external_semaphore_fd",
    c"VK_KHR_bind_memory2",
    c"VK_KHR_get_memory_requirements2",
    c"VK_EXT_queue_family_foreign",
];

pub fn supported_extensions(
    wanted: &[&'static CStr],
    has: impl Fn(&CStr) -> bool,
) -> Vec<&'static CStr> {
    wanted.iter().copied().filter(|e| has(e)).collect()
}

#[cfg(target_os = "android")]
pub fn open_device(
    adapter: &wgpu::Adapter,
    descriptor: &wgpu::DeviceDescriptor<'_>,
) -> Result<(wgpu::Device, wgpu::Queue), String> {
    use ash::vk;
    // SAFETY: the hal adapter is only borrowed for this call; the extensions pushed are
    // the ones the physical device lists, and the feature struct outlives device creation.
    let opened = unsafe {
        let hal_adapter = adapter
            .as_hal::<wgpu::hal::api::Vulkan>()
            .ok_or("the adapter is not Vulkan")?;
        let listed = hal_adapter
            .shared_instance()
            .raw_instance()
            .enumerate_device_extension_properties(hal_adapter.raw_physical_device())
            .map_err(|e| format!("device extensions not listed: {e}"))?;
        let has = |name: &CStr| {
            listed
                .iter()
                .any(|e| e.extension_name_as_c_str().is_ok_and(|n| n == name))
        };
        let extra = supported_extensions(HARDWARE_BUFFER_EXTENSIONS, has);
        let missing: Vec<_> = HARDWARE_BUFFER_EXTENSIONS
            .iter()
            .filter(|e| !extra.contains(e))
            .collect();
        tracing::info!(
            "android gpu: {} of {} hardware buffer extensions enabled, missing {missing:?}",
            extra.len(),
            HARDWARE_BUFFER_EXTENSIONS.len()
        );
        let mut ycbcr_storage = vk::PhysicalDeviceSamplerYcbcrConversionFeatures::default()
            .sampler_ycbcr_conversion(true);
        let mut ycbcr = extra
            .contains(&YCBCR_EXTENSION)
            .then_some(&mut ycbcr_storage);
        hal_adapter
            .open_with_callback(
                descriptor.required_features,
                &descriptor.required_limits,
                &descriptor.memory_hints,
                Some(Box::new(move |args| {
                    for e in &extra {
                        if !args.extensions.contains(e) {
                            args.extensions.push(e);
                        }
                    }
                    if let Some(ycbcr) = ycbcr.take() {
                        *args.create_info = std::mem::take(args.create_info).push_next(ycbcr);
                    }
                })),
            )
            .map_err(|e| format!("device not opened with the hardware buffer extensions: {e}"))?
    };
    // SAFETY: `opened` came from this adapter with the same features and limits.
    unsafe { adapter.create_device_from_hal(opened, descriptor) }
        .map_err(|e| format!("no device: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_extensions_the_device_lists_are_asked_for() {
        let present = [c"VK_KHR_external_memory", c"VK_KHR_bind_memory2"];
        let got = supported_extensions(HARDWARE_BUFFER_EXTENSIONS, |e| present.contains(&e));
        assert_eq!(got, present.to_vec());
        assert!(!got.contains(&YCBCR_EXTENSION));
    }

    #[test]
    fn the_list_holds_what_importing_a_decoder_buffer_needs() {
        for needed in [
            c"VK_ANDROID_external_memory_android_hardware_buffer",
            c"VK_EXT_queue_family_foreign",
            YCBCR_EXTENSION,
        ] {
            assert!(HARDWARE_BUFFER_EXTENSIONS.contains(&needed), "{needed:?}");
        }
    }
}
