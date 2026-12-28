# Audio passthrough and multichannel PCM

lumina can send compressed audio (AC-3, E-AC-3, DTS, DTS-HD, Dolby TrueHD) unchanged to a TV or AV receiver, and decode to multichannel PCM (5.1, 7.1) otherwise. The app says what the output accepts and owns the user settings. Without that, lumina plays stereo PCM on the default device.

## Platforms

| Platform | Passthrough | State |
|---|---|---|
| Linux | ALSA `hdmi:` or `iec958:` device: `AlsaBitstream` and `AlsaPassthroughSink` in `lumina-video-passthrough` (feature `alsa`) | tested on the ALSA `null` and `file` devices; no receiver tested |
| Windows | WASAPI exclusive mode: `WasapiPassthroughSink` and `wasapi_caps()` (feature `wasapi`). There is no ready made `BitstreamDevice`, so to use it with the player the app writes one | format blocks tested in CI, capability query run on a Windows 11 machine; no receiver tested |
| macOS | packing only, the app supplies a CoreAudio `PassthroughSink` | no CoreAudio sink in the repo |
| Android | ExoPlayer does it, from what the device reports and the output preference | decision logic tested in Rust; unverified on a device |
| webOS | the TV pipeline takes AC-3, E-AC-3 and DTS when the TV lists them (`tv-pipeline` or `hwmedia` features) | tested against a fake TV; unverified on a TV |
| iOS, Web | none | |

PipeWire and PulseAudio passthrough are not built.

On Linux, `AlsaBitstream` follows the sound server's default output, reads what an HDMI or DisplayPort sink accepts from its ELD, and asks the server for the card over `org.freedesktop.ReserveDevice1`. Other sound on that card stops while the bitstream plays. An S/PDIF link cannot report what the receiver decodes, so it is only tried with `OutputPreference::PreferPassthrough`.

## Using it

```rust
let mut player = CorePlayer::new(url);
player.set_audio_output(caps);
player.set_bitstream_output(BitstreamOutput::new(AlsaBitstream::new()));
player.init_decoder();
```

`set_audio_output` takes `AudioOutputCaps` and alone gives multichannel PCM. `set_bitstream_output` (or `PlayerBuilder::bitstream_output`) takes a `BitstreamDevice`, which reports its route and makes sinks. `set_audio_preference` chooses `Auto`, `PreferPcm` or `PreferPassthrough`. This path is for the FFmpeg backend on Linux, macOS and Windows.

If the output refuses or fails, or the track or a speed other than 1 needs PCM, playback carries on decoded and `AudioStatus::bitstream_refusal` says why. `PassthroughPlayer` plays audio only, without a video player.

A sink of your own implements:

```rust
pub trait PassthroughSink: Send {
    fn open(&mut self, carrier: Carrier) -> Result<(), SinkError>;
    fn write(&mut self, bytes: &[u8]) -> Result<(), SinkError>;
    fn delay(&self) -> Option<Duration> { None }
    fn close(&mut self);
}
```

`AudioOutputCaps::from_short_audio_descriptors` and `from_eld` build caps from a sink's EDID or ELD.

## The plan

`audio_passthrough::plan_audio` picks how one stream reaches the output.

| Source | Needs | Sent as |
|---|---|---|
| AC-3 | AC-3 | 2 channel carrier at the source rate |
| E-AC-3 (Atmos included) | E-AC-3 | 2 channels at 4 times the source rate (44.1 or 48 kHz sources only) |
| DTS | DTS | 2 channel carrier |
| DTS-HD, DTS:X | DTS-HD and HBR | 8 channels at 176.4 or 192 kHz |
| DTS-HD without that | DTS | the DTS core |
| TrueHD (Atmos included) | TrueHD (MAT) and HBR | 8 channels at 176.4 or 192 kHz |

Anything else is decoded. PCM uses the largest listed layout that does not exceed the source's channels, so there is no upmix, and downmixes when none is small enough. Object audio (Atmos, DTS:X) is only rendered by a receiver: decoded PCM is the channel bed.

`audio_policy` is separate: it ranks which track to play.

## Playback in passthrough

- The audio clock stays the master, computed from the bursts written, less the sink delay and the app's lip sync offset.
- There is no software volume. `AudioHandle::volume_applies()` returns false, so hide the slider. Mute and pause send pause bursts.
- A seek or codec change sends pause bursts. A carrier change reopens the sink, and the receiver is silent while it relocks.

## Checking a machine

```
cargo run -p lumina-video-core --example lumina-probe -- passthrough
cargo run -p lumina-video-passthrough --example passthrough_play -- media.mkv 0
cargo run -p lumina-video-passthrough --example wasapi_caps
cargo test -p lumina-video-passthrough --all-features
```

`passthrough_play` is for Linux (`0` plans without playing), `wasapi_caps` for Windows.
