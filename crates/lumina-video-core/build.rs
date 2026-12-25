fn main() {
    println!("cargo::rustc-check-cfg=cfg(ffmpeg_backend)");
    println!("cargo::rustc-check-cfg=cfg(device_audio_backend)");
    println!("cargo::rustc-check-cfg=cfg(probe_backend)");
    println!("cargo::rerun-if-changed=build.rs");
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let ffmpeg_target = matches!(target_os.as_str(), "linux" | "macos" | "windows");
    let cpal_target = matches!(
        target_os.as_str(),
        "linux" | "macos" | "windows" | "android"
    );
    if std::env::var_os("CARGO_FEATURE_FFMPEG").is_some() && ffmpeg_target {
        println!("cargo::rustc-cfg=ffmpeg_backend");
        if target_os != "windows"
            || std::env::var_os("CARGO_FEATURE_WINDOWS_NATIVE_VIDEO").is_some()
        {
            println!("cargo::rustc-cfg=probe_backend");
        }
    }
    if std::env::var_os("CARGO_FEATURE_DEVICE_AUDIO").is_some() && cpal_target {
        println!("cargo::rustc-cfg=device_audio_backend");
    }
}
