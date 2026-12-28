# iOS FFI contract

The C ABI of `lumina-video-ios`. Declarations are in `include/LuminaVideo.h`.
`crates/lumina-video-ios/tests/ffi_conformance.rs` tests it.

## Model

The API is polled. There are no callbacks. Call `lumina_player_poll_frame` once per display
refresh. Opening is asynchronous and only moves forward inside `lumina_player_poll_frame` and
`lumina_player_play`.

`LuminaPlayer` and `LuminaFrame` are opaque handles. Player calls may come from any thread and are
serialised by a mutex. On iOS, `lumina_player_create` from a background thread waits for the main
queue.

## Functions

```c
LuminaError lumina_player_create(const char *url, LuminaPlayer **out_player);
LuminaError lumina_player_destroy(LuminaPlayer **player);

LuminaError lumina_player_play(LuminaPlayer *player);
LuminaError lumina_player_pause(LuminaPlayer *player);
LuminaError lumina_player_seek(LuminaPlayer *player, double position_secs);

LuminaState lumina_player_state(const LuminaPlayer *player);
double      lumina_player_position(const LuminaPlayer *player);
double      lumina_player_duration(const LuminaPlayer *player);

LuminaError lumina_player_set_muted(LuminaPlayer *player, bool muted);
bool        lumina_player_is_muted(const LuminaPlayer *player);
LuminaError lumina_player_set_volume(LuminaPlayer *player, int32_t volume);
int32_t     lumina_player_volume(const LuminaPlayer *player);

LuminaFrame *lumina_player_poll_frame(LuminaPlayer *player);
uint32_t     lumina_frame_width(const LuminaFrame *frame);
uint32_t     lumina_frame_height(const LuminaFrame *frame);
IOSurfaceRef lumina_frame_iosurface(const LuminaFrame *frame);
void         lumina_frame_release(LuminaFrame *frame);

LuminaError lumina_diagnostics_snapshot(LuminaDiagnostics *out);
```

## Errors

| Code | Value | Meaning |
|------|-------|---------|
| `LUMINA_OK` | 0 | Success |
| `LUMINA_ERROR_NULL_PTR` | 1 | A required pointer was NULL |
| `LUMINA_ERROR_INVALID_URL` | 2 | URL empty or not UTF-8 |
| `LUMINA_ERROR_INIT_FAILED` | 3 | Reserved. Open failures show as `LUMINA_STATE_ERROR` |
| `LUMINA_ERROR_DECODE` | 4 | Reserved |
| `LUMINA_ERROR_INTERNAL` | 5 | Caught panic, or destroy of an unknown handle |
| `LUMINA_ERROR_INVALID_ARG` | 6 | Seek position not finite or too large |

## States

`LOADING` 0, `READY` 1, `PLAYING` 2, `PAUSED` 3, `ENDED` 4, `ERROR` 5, all prefixed
`LUMINA_STATE_`. Buffering is reported as `PLAYING`.

## NULL arguments

| Call | Result |
|------|--------|
| Functions returning `LuminaError` | `LUMINA_ERROR_NULL_PTR` |
| `lumina_player_destroy` with `*player == NULL` | `LUMINA_OK`, no effect |
| `state` | `LUMINA_STATE_ERROR` |
| `position` | 0.0 |
| `duration` | -1.0 (also when unknown) |
| `is_muted`, `volume` | `true`, 0 |
| `poll_frame`, `frame_iosurface` | NULL |
| `frame_width`, `frame_height` | 0 |
| `frame_release` | No effect |

## Ownership

- `lumina_player_create` sets `*out_player` to NULL on failure. The URL may be freed after the
  call returns.
- `lumina_player_destroy` sets `*player` to NULL. Other copies of the pointer become invalid. Do
  not destroy a player while another thread is using it.
- A non NULL result of `lumina_player_poll_frame` belongs to the caller and must be passed to
  `lumina_frame_release`. NULL means no frame yet.
- The IOSurface is valid while its frame is alive. `CFRetain` it to keep it longer.
  `lumina_frame_iosurface` returns NULL for a CPU frame.

## Other behaviour

- Seek positions below 0 become 0. Volume is clamped to 0 to 100.
- `lumina_player_play` keeps the mute setting.
- Panics do not cross the boundary. They are logged and the call returns
  `LUMINA_ERROR_INTERNAL` or the NULL argument result above.
- Diagnostics counters are zero in release builds.
