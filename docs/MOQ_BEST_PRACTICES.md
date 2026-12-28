# MoQ pitfalls

For general rules see [AGENTS.md](../AGENTS.md).

## `OrderedConsumer::read()` is not cancellation-safe

It reads a frame with two awaits. If `tokio::select!` drops it between them, the frame is lost. Audio is read in its own task (`spawn_audio_forward_task`); keep it out of shared `select!` loops. The video consumer is still read inside the worker's `select!` loop.

## Audio latency budget is zero

With the catalog's latency budget the audio consumer skipped groups until no audio arrived. It uses `Duration::ZERO` (`AUDIO_CONSUMER_LATENCY`): a late group is dropped and playback stays at the live edge.

## Track priority

The worker subscribes video at 100 and audio at 50. The pinned `moq-lite` ranks the higher number first, then hands the rank index (0 first) to QUIC, where a higher value is sent first. Which track a sender favours under congestion is unverified.

## Timestamps

MoQ PTS is the publisher's timeline and does not start at zero. Audio and video PTS must stay on that same timeline. Do not use floating point for media time.

AAC has `sample_rate / 1024` frames a second (46.875 at 48 kHz), which is not the video frame rate.

## H.264 keyframes and decoder errors

`hang` marks the first frame of each group as a keyframe. That does not make it an IDR, so check the NAL type. Take the NAL length size from the catalog's avcC.

After a VideoToolbox decode error, an IDR alone may not clear the pixelation. The macOS decoder recreates the session.

## Audio underrun

When audio stops, the audio clock stops and video holds with it. `AudioHandle::is_audio_stalled()` is set after 3 empty cpal callbacks.
