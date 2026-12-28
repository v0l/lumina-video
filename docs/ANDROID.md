# Android

CI only type checks the Android build (`cargo ndk check`). Playback on devices is unverified.

## Prerequisites

| Component | Version |
|-----------|---------|
| Android SDK | API 35 (compileSdk) |
| Android NDK | 26 or later |
| JDK | 17 (used by CI) |
| Gradle, Android Gradle Plugin | 8.9 (wrapper), 8.7.0 |
| Target device | Android 8.0 (API 26) or later |

```bash
rustup target add aarch64-linux-android
cargo install cargo-ndk
export ANDROID_HOME=/path/to/android-sdk
export ANDROID_NDK_HOME="$ANDROID_HOME/ndk/<version>"
export ANDROID_NDK_ROOT="$ANDROID_NDK_HOME"
export CMAKE_POLICY_VERSION_MINIMUM=3.5
```

## Build and run the demo

```bash
# -P 26 sets the minimum API level, the default lacks libaaudio
cargo ndk -t arm64-v8a -P 26 build --package lumina-video-android --release

mkdir -p android/app/src/main/jniLibs/arm64-v8a
cp target/aarch64-linux-android/release/liblumina_video_android.so \
   android/app/src/main/jniLibs/arm64-v8a/

echo "sdk.dir=$ANDROID_HOME" > android/local.properties
cd android && ./gradlew assembleDebug

adb install -r app/build/outputs/apk/debug/app-debug.apk
adb shell am start -n com.luminavideo.demo/.MainActivity
adb logcat -s "lumina-video:*" "LuminaVideoDemo:*" "ExoPlayerBridge:*"
```

## Use it in your app

1. Depend on the `lumina-video-bridge` module and call `LuminaVideo.init(this)` before
   `super.onCreate()`. See [android/README.md](../android/README.md).
2. In Rust, take the wgpu setup from `lumina_video::android_wgpu::android_wgpu_setup()`, which
   enables the Vulkan extensions for hardware buffers. `crates/lumina-video-android/src/lib.rs`
   shows it.
3. Create the player with `VideoPlayer::with_wgpu(url, render_state)`.

## Frame path

```text
ExoPlayer -> ImageReader -> HardwareBuffer -> per player queue -> Vulkan import -> wgpu
```

- RGBA buffers are imported directly.
- YUV and vendor formats are converted to RGBA on the GPU with a YCbCr sampler.
- If that import fails, planes are read with `AHardwareBuffer_lockPlanes` and copied by the CPU.

The demo's debug panel counts zero copy, CPU and failed frames.

## Troubleshooting

| Error | Fix |
|-------|-----|
| `dlopen failed: library "liblumina_video_android.so" not found` | Copy the library into `jniLibs/arm64-v8a/` |
| `unable to find library -laaudio` | Pass `-P 26` or higher to `cargo ndk` |
| `Android: Neither the NDK or a standalone toolchain was found` | Set `ANDROID_NDK_ROOT` |
| SDK location not found | Write `sdk.dir` to `android/local.properties` |
