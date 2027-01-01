#![cfg(all(target_os = "linux", feature = "device-audio"))]

use std::io::{BufReader, ErrorKind, Read};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use lumina_video_core::audio::AudioPlayer;
use pulseaudio::protocol;

fn answer_auth(stream: &UnixStream) {
    let mut reader = BufReader::new(stream);
    let Ok((seq, _)) = protocol::read_command_message(&mut reader, protocol::MAX_VERSION) else {
        return;
    };
    let reply = protocol::AuthReply {
        version: protocol::MAX_VERSION,
        use_shm: false,
        use_memfd: false,
    };
    let _ = protocol::write_reply_message(&mut &*stream, seq, &reply, protocol::MAX_VERSION);
}

fn still_open(accepted: &Mutex<Vec<UnixStream>>) -> usize {
    let mut accepted = accepted.lock().expect("accepted");
    accepted
        .iter_mut()
        .map(|stream| {
            stream.set_nonblocking(true).expect("nonblocking");
            let mut buffer = [0u8; 4096];
            loop {
                match stream.read(&mut buffer) {
                    Ok(0) => return 0,
                    Ok(_) => {}
                    Err(e) => return usize::from(e.kind() == ErrorKind::WouldBlock),
                }
            }
        })
        .sum()
}

#[test]
fn a_stalled_handshake_leaves_no_connection_behind() {
    let dir = std::env::temp_dir().join(format!("pulse-stalled-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("scratch dir");
    let socket = dir.join("native");
    let listener = UnixListener::bind(&socket).expect("listener");
    std::env::set_var("XDG_RUNTIME_DIR", &dir);
    std::env::set_var("PULSE_SERVER", format!("unix:{}", socket.display()));
    let accepted = Arc::new(Mutex::new(Vec::new()));
    let kept = accepted.clone();
    let answers_auth = Arc::new(AtomicBool::new(false));
    let answering = answers_auth.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            if answering.load(Ordering::SeqCst) {
                answer_auth(&stream);
            }
            kept.lock().expect("accepted").push(stream);
        }
    });

    for attempt in 0..6 {
        answers_auth.store(attempt >= 3, Ordering::SeqCst);
        let error = AudioPlayer::query_device_sample_rate().expect_err("the server never answers");
        assert!(
            error.contains("audio server refused the connection"),
            "{error}"
        );
    }
    let left = still_open(&accepted);
    let _ = std::fs::remove_dir_all(&dir);

    assert_eq!(left, 0, "failed opens kept their connections");
}
