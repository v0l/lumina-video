use std::io::BufReader;
use std::mem::ManuallyDrop;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pulseaudio::protocol;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(2);

#[allow(unsafe_code)]
fn is_connected_to(fd: RawFd, server: &Path) -> bool {
    // SAFETY: the descriptor is only asked for its peer name and ManuallyDrop never closes it;
    // a descriptor that is closed or not a unix socket makes the call return an error.
    let socket = ManuallyDrop::new(unsafe { UnixStream::from_raw_fd(fd) });
    socket
        .peer_addr()
        .is_ok_and(|peer| peer.as_pathname() == Some(server))
}

fn server_name() -> Option<PathBuf> {
    let probe = UnixStream::connect(pulseaudio::socket_path_from_env()?).ok()?;
    probe
        .peer_addr()
        .ok()?
        .as_pathname()
        .map(Path::to_path_buf)
}

pub fn open_connections() -> usize {
    let Some(server) = server_name() else {
        return 0;
    };
    let Ok(descriptors) = std::fs::read_dir("/proc/self/fd") else {
        return 0;
    };
    descriptors
        .filter_map(|entry| entry.ok()?.file_name().to_str()?.parse().ok())
        .filter(|fd| is_connected_to(*fd, &server))
        .count()
}

pub(crate) fn handshake() -> Result<(), String> {
    let server = pulseaudio::socket_path_from_env().ok_or("no PulseAudio server socket")?;
    let socket = UnixStream::connect(server).map_err(|e| e.to_string())?;
    socket
        .set_read_timeout(Some(HANDSHAKE_TIMEOUT))
        .and_then(|()| socket.set_write_timeout(Some(HANDSHAKE_TIMEOUT)))
        .map_err(|e| e.to_string())?;
    let auth = protocol::Command::Auth(protocol::AuthParams {
        version: protocol::MAX_VERSION,
        supports_shm: false,
        supports_memfd: false,
        cookie: pulseaudio::cookie_path_from_env()
            .and_then(|p| std::fs::read(p).ok())
            .unwrap_or_default(),
    });
    protocol::write_command_message(&mut &socket, 0, &auth, protocol::MAX_VERSION)
        .map_err(|e| e.to_string())?;
    let mut reader = BufReader::new(&socket);
    let (_, reply) =
        protocol::read_reply_message::<protocol::AuthReply>(&mut reader, protocol::MAX_VERSION)
            .map_err(|e| e.to_string())?;
    let version = protocol::MAX_VERSION.min(reply.version);
    let name = protocol::Command::SetClientName(protocol::Props::new());
    protocol::write_command_message(&mut &socket, 1, &name, version).map_err(|e| e.to_string())?;
    protocol::read_reply_message::<protocol::SetClientNameReply>(&mut reader, version)
        .map(drop)
        .map_err(|e| e.to_string())
}

pub(crate) struct LogOnClose(pub(crate) bool);

impl Drop for LogOnClose {
    fn drop(&mut self) {
        if self.0 {
            tracing::info!(
                "Audio output closed, {} PulseAudio connections open in this process",
                open_connections()
            );
        }
    }
}
