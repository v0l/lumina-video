# HDR10, HLG and Dolby Vision

lumina decodes and describes. The app reads the display, owns the swapchain and picks its format and colour space.

HDR conversion lives in `lumina-video-core` (`gpu_video::VideoRenderer`, for apps that draw frames themselves). The egui widget in `lumina-video` takes 10 bit frames but converts them as BT.709 and does no tone mapping.

## Drawing HDR

1. `CorePlayer::stream_colour()` gives the stream's `ColourInfo` once the decoder is open. It is filled on the FFmpeg path only.
2. Describe the display with `DisplayCaps::sdr()`, `hdr10(peak_nits)`, `hlg(peak_nits)` or `scrgb(peak_nits)`.
3. `gpu_video::ColorParams::from_colour(&colour, &caps)` returns the shader parameters, or a `PlanStatus` when it will not draw.
4. Pass them to `VideoRenderer::set_color_params`. The renderer writes the encoding in `DisplayCaps::target` into your render target.

| Source | Display | Result |
|---|---|---|
| SDR | any | matrix and range conversion |
| PQ | SDR | BT.2390 tone map, BT.2020 to BT.709, sRGB |
| PQ | HDR10 or scRGB | PQ or linear output, tone mapped when the panel peak is below the source peak |
| HLG | HLG | passed through |
| HLG | SDR, HDR10 or scRGB | HLG OOTF for the display peak |

The CPU reference for the shader is `tonemap.rs`.

Untagged video is treated as BT.709 limited range. The exception is a 10 bit picture at least 3840 wide with HDR metadata, which is treated as BT.2020 PQ.

## Display helpers

All optional, called by the app:

- `display_probe::parse_edid_hdr` reads the HDR blocks of an EDID, and `display_caps` turns them and the surface colour spaces (`hdr_surface::surface_hdr`) into `DisplayCaps`.
- `hdr_surface::surface_format_for` picks the swapchain format and colour space.
- `display_probe::output_hdr_metadata` builds the static metadata for what lumina writes, after tone mapping.
- On Linux, `hdr_surface::open_device_with_hdr_metadata` and `set_hdr_metadata` set it through `VK_EXT_hdr_metadata`.

egui-wgpu 0.36 does not set a surface colour space, so an eframe app stays SDR. The example below creates its own swapchain.

## Metadata

| `ColourInfo` data | Read from |
|---|---|
| primaries, transfer, matrix, range, bit depth | stream parameters |
| mastering display, content light | stream and frame side data from FFmpeg |
| Dolby Vision configuration | stream side data, or inferred from the frame's RPU |
| HDR10+ (`dynamic`) | ST 2094-40 SEI in HEVC packets |

HDR10+ is reported but its curve is not applied: the shader tone maps with the static mastering peak. HDR10+ in AV1 is not read.

## Dolby Vision

lumina never switches a display into Dolby Vision mode itself.

In the render path the base layer is drawn: HDR10 for profiles 7 and 8.1, SDR for 8.2, HLG for 8.4. The enhancement layer of profile 7 is ignored.

Profile 5 has no compatible base layer and is refused (`PlanStatus::RefusedProfile5`), because the RPU reshaping is not implemented. `allow_profile5_reshaping` only changes the status and still draws nothing. An unknown base layer is refused too. With `dolby_vision_native` set, the status is `NativeDolbyVision` and lumina draws nothing.

On the TV pipeline (`tv-pipeline` or `hwmedia` features, webOS) the TV decodes the video itself. lumina passes it the Dolby Vision profile and converts profile 7 to single layer 8.1 first. Unverified on a TV.

## Status

| Platform | State |
|---|---|
| Linux render path | GPU tests in `tests/gpu_video.rs` and `tests/hdr_stills.rs`, run in CI with the lavapipe software renderer |
| Linux HDR display | checked by hand on Hyprland with NVIDIA, below |
| macOS | CI runs the core tests; output on an EDR window is unverified |
| Windows, Android, iOS | HDR output unverified |
| Web | not supported |

Also unverified: other Linux compositors, Mesa drivers, X11, and a display that lists HLG.

## Real display check on Linux

Run on 12 December 2026: Samsung Odyssey G95SD on DisplayPort (EDID lists SDR and PQ, no HLG, 400 nit peak), NVIDIA RTX PRO 6000 Blackwell, driver 595.112.07, Hyprland 0.55.2 with `render:cm_enabled = 1` and `render:cm_auto_hdr = 1`.

An app needs no Wayland code. It creates an `Rgb10a2Unorm` swapchain with `Bt2100Pq`, the NVIDIA driver describes the surface to the compositor, and Hyprland switches the link to HDR while the window is fullscreen. A tiled window stays on an SDR link.

Values read back from the swapchain, for a PQ chart mastered at 1000 nits and tone mapped to the 400 nit panel:

| Source nits | 0.1 | 10 | 100 | 203 | 400 and above |
|---|---|---|---|---|---|
| Written nits | 0.1 | 10.1 | 100.2 | 202.9 | 401.5 |

The worst difference from the CPU reference was 0.8 codes of 1023. Light output was not measured with a meter.

To run it again (Linux only):

```
cargo run -p lumina-video-core --example hdr_display -- --chart pq --seconds 5
cargo run -p lumina-video-core --example hdr_display -- --chart hlg --seconds 5
cargo run -p lumina-video-core --example hdr_display -- --clip file.mp4 --seconds 5
cargo run -p lumina-video-core --example hdr_display -- --chart pq --caps sdr
python3 scripts/drm_hdr_state.py /dev/dri/card0 DP-1
```

`--caps sdr`, `hdr10:1000`, `hlg:400` or `scrgb:1000` overrides the probe. `--connector` names the DRM connector (default `DP-1`). The "worst difference" line compares against the built in chart, so it means nothing for any other clip. `drm_hdr_state.py` prints the connector's `Colorspace` and `HDR_OUTPUT_METADATA` while the compositor owns the card.
