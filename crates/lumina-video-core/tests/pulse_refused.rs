#![cfg(all(target_os = "linux", feature = "device-audio"))]

use std::os::unix::net::UnixListener;

use lumina_video_core::audio::AudioPlayer;
use lumina_video_core::audio_buffer::AudioBufferPolicy;
use lumina_video_core::audio_ring_buffer::RingBufferConfig;

#[test]
fn a_server_that_hangs_up_is_reported_as_a_refused_connection() {
    let dir = std::env::temp_dir().join(format!("pulse-refused-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let socket = dir.join("native");
    let listener = UnixListener::bind(&socket).expect("listener");
    std::env::set_var("XDG_RUNTIME_DIR", &dir);
    std::env::set_var("PULSE_SERVER", format!("unix:{}", socket.display()));
    std::thread::spawn(move || listener.incoming().for_each(drop));

    let error = AudioPlayer::new_ring_buffer(
        RingBufferConfig::for_vod(48_000, 2),
        None,
        None,
        &AudioBufferPolicy::default(),
    )
    .err();
    let _ = std::fs::remove_dir_all(&dir);

    let error = error.expect("the open must fail");
    assert!(
        error.contains("audio server refused the connection"),
        "{error}"
    );
}
