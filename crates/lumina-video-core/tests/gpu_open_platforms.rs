#![cfg(not(target_arch = "wasm32"))]

use lumina_video_core::capabilities::{GpuSelection, gpu_caps, open_gpu};

#[test]
fn every_native_platform_can_open_a_gpu_without_a_platform_feature() {
    let _ = (open_gpu, gpu_caps, GpuSelection::default());
}
