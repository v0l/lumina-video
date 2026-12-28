# Vulkan extensions

The extensions behind the zero copy paths. The import code is in
`crates/lumina-video-core/src/zero_copy.rs`. The overview is [ZERO-COPY.md](ZERO-COPY.md).

## Android (AHardwareBuffer)

`android_gpu::open_device` enables those of these that the device lists
(`HARDWARE_BUFFER_EXTENSIONS`):

- [`VK_ANDROID_external_memory_android_hardware_buffer`](https://registry.khronos.org/vulkan/specs/1.3-extensions/man/html/VK_ANDROID_external_memory_android_hardware_buffer.html): import the buffer as image memory, with a dedicated allocation
- [`VK_KHR_sampler_ycbcr_conversion`](https://registry.khronos.org/vulkan/specs/1.3-extensions/man/html/VK_KHR_sampler_ycbcr_conversion.html): YUV to RGB for external formats
- [`VK_EXT_queue_family_foreign`](https://registry.khronos.org/vulkan/specs/1.3-extensions/man/html/VK_EXT_queue_family_foreign.html)
- `VK_KHR_external_memory`, `VK_KHR_dedicated_allocation`, `VK_KHR_bind_memory2`,
  `VK_KHR_get_memory_requirements2`, `VK_KHR_external_semaphore`,
  `VK_KHR_external_semaphore_fd`

## Linux (DMABuf)

Used by the `hwmedia` route:

- [`VK_EXT_external_memory_dma_buf`](https://registry.khronos.org/vulkan/specs/1.3-extensions/man/html/VK_EXT_external_memory_dma_buf.html) and `VK_KHR_external_memory_fd`: both required
- [`VK_EXT_image_drm_format_modifier`](https://registry.khronos.org/vulkan/specs/1.3-extensions/man/html/VK_EXT_image_drm_format_modifier.html): required for tiled buffers and for planes at a non zero offset

NVDEC frames use CUDA memory shared through `VK_KHR_external_memory_fd` instead.
`lumina-probe caps` and `lumina-probe dmabuf-probe` report what a machine offers.
