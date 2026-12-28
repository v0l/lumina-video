# lumina-video Android bridge

`lumina-video-bridge` plays video with ExoPlayer and hands each frame to Rust as a
`HardwareBuffer`. Build steps and the frame path are in [docs/ANDROID.md](../docs/ANDROID.md).

Needs API 26 or later and a Vulkan device with
`VK_ANDROID_external_memory_android_hardware_buffer`. No cargo feature is needed.

## Integration

```kotlin
dependencies {
    implementation(project(":lumina-video-bridge"))
}
```

```kotlin
import com.luminavideo.bridge.LuminaVideo

class MainActivity : GameActivity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        LuminaVideo.init(this)
        super.onCreate(savedInstanceState)
    }
}
```

`init` must run before `super.onCreate()`, because native startup may already create a player.
It keeps only the application context and releases players when the Activity is destroyed.

The bridge loads `liblumina_video_android.so`. Set `LuminaVideo.nativeLibrary` first if your
library has another name.

## Custom ExoPlayer

```kotlin
val builder = ExoPlayer.Builder(this).setBandwidthMeter(myBandwidthMeter)
LuminaVideo.init(this, builder)
```

`LuminaVideo.initWithBuilderFactory(this) { context -> ... }` builds a fresh builder per player.

## Pieces

- `LuminaVideo.createPlayer()` is called from Rust over JNI. It returns an `ExoPlayerBridge`.
- `ExoPlayerBridge` runs ExoPlayer on its own `HandlerThread` with an `ImageReader`. Each
  `Image` stays open until Rust has released the frame.
- `MoqMediaCodecBridge` decodes MoQ NAL units with MediaCodec, without ExoPlayer.
- Each player has its own frame queue of up to 8 frames. The oldest is dropped when it is full.

## Troubleshooting

- Black or corrupt frames: check that the device has the Vulkan extension above, and read the
  `ExoPlayerBridge` and `lumina-video` logcat tags.
- Dropped frames: the log reports when the renderer falls behind the decoder.

## Licence

MIT or Apache 2.0, the same as lumina-video.
