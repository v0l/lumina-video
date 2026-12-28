# Zero-copy rendering

Zero-copy means a hardware decoder's output is imported as a GPU texture, without a CPU copy of the pixels. No feature flag turns it on or off, but which decoder runs depends on the platform and the features you build with. Tested status per platform is in [PLATFORMS.md](PLATFORMS.md).

| Platform | Frames | GPU import | Needs |
|----------|--------|------------|-------|
| Linux | DMABuf, or CUDA memory from NVDEC | Vulkan | `hwmedia` feature. Without it FFmpeg decodes in software and frames are uploaded |
| macOS | IOSurface | Metal | `hwmedia` feature. Without it FFmpeg decodes in software and frames are uploaded |
| iOS | IOSurface | Metal | AVFoundation decoder, always used |
| Android | AHardwareBuffer | Vulkan, `VkSamplerYcbcrConversion` into an RGBA texture (one GPU pass) | ExoPlayer decoder, always used |
| Web | `HTMLVideoElement` / WebCodecs frames | `copyExternalImageToTexture` (one GPU copy) | |
| Windows | CPU frames, uploaded | none | The D3D11 shared handle path in `windows_video.rs` is behind a `zero-copy` feature that no crate declares, so it is never built |

Which formats each hardware backend hands over is in [PLATFORMS.md](PLATFORMS.md#formats-the-hwmedia-route-plays).

## Planes and fallback

NV12 and P010 are imported as separate luma and chroma textures and converted to RGB in the shader.

On Linux, tiled planes and planes at offsets in one file descriptor need `VK_EXT_image_drm_format_modifier`. Without it the playback planner does not import them and the frames are copied through the CPU.

If an import fails, the renderer uses a CPU copy of the frame where it can get one and logs it. On Android that means reading the planes through the CPU.

## Debugging

Enable the Vulkan validation layers with `VK_INSTANCE_LAYERS=VK_LAYER_KHRONOS_validation`. The extensions used are listed in [VULKAN-REFERENCE.md](VULKAN-REFERENCE.md).
