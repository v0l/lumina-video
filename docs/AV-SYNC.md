# A/V synchronization

## The clock

`FrameScheduler` (`frame_scheduler.rs`) picks frames against one `MediaClock` (`media_clock.rs`):

- When the audio handle reports a position (samples have been played and the first audio PTS is known, or the platform player reports its own position), that position is the clock.
- Otherwise, and after the audio track ends and drains, the clock is wall time from the first frame.
- The clock does not go backwards except on seek. Pause freezes it. After a seek it stays at the target until audio reports again.

A frame later than the clock waits. A due frame is shown, unless it is a full frame period late and the next one is also due, in which case it is skipped.

## Who plays the audio

| Path | Audio output |
|------|--------------|
| Linux, macOS, Windows FFmpeg route | The player decodes audio and plays it through cpal |
| Windows Media Foundation (`windows-native-video`) | None yet |
| iOS | AVPlayer |
| Android | ExoPlayer |
| MoQ | `moq_audio.rs` decodes AAC (symphonia) or Opus (libopus) and plays it through cpal |

## cpal path

Decoded PCM goes into a lock-free single producer, single consumer ring buffer (`audio_ring_buffer.rs`) that the cpal callback reads (`audio_pump.rs`). The position is counted from the samples the callback has played. When the buffer runs dry the count stops, so video holds. After 3 callbacks with no data `AudioHandle::is_audio_stalled` is set and the player shows buffering.

## MoQ

Video starts on the wall clock. When the MoQ audio handle appears, the player binds it to the scheduler and the audio position takes over.

Audio frames pass from a dedicated network task to the audio thread through a bounded channel that drops the oldest frame when full (120 frames by default). A gap in audio timestamps is filled with silence, or, if it is long, the audio clock jumps to the new timestamp.

Transport rules are in [MOQ_BEST_PRACTICES.md](MOQ_BEST_PRACTICES.md).

## Metrics

```rust
let snapshot = player.sync_metrics_snapshot();

println!("Current drift: {}ms", snapshot.current_drift_ms());
println!("Steady-state avg: {}ms", snapshot.steady_avg_drift_ms());
println!("Out of sync: {:.1}%", snapshot.steady_out_of_sync_percentage());
println!("Quality: {}", snapshot.quality_summary());
```

`sync_metrics.rs` sets the thresholds: over 100 ms counts as out of sync, 150 ms is a warning, 200 ms is severe.

The `sync_baseline` example plays a file in a window, prints drift figures and stays open until you close it. It has samples only when the file has audio that plays. The arguments are a path or URL and a duration in seconds (default: a remote test video, 30 s):

```bash
cargo run -p lumina-video --example sync_baseline -- video.mp4 60
```
