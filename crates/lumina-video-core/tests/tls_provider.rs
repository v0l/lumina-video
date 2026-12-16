use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};

use rcgen::KeyPair;
use rustls::pki_types::PrivateKeyDer;

fn self_signed() -> (String, String, rustls::pki_types::CertificateDer<'static>) {
    let key = KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    (cert.pem(), key.serialize_pem(), cert.der().clone())
}

fn serve_https() -> u16 {
    let (cert_pem, key_pem, _cert) = self_signed();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        let Ok((stream, _)) = listener.accept() else {
            return;
        };
        let Ok(mut conn) = TlsConn::server(stream, &cert_pem, &key_pem) else {
            return;
        };
        let _ = handle(&mut conn);
    });
    port
}

struct TlsConn {
    stream: rustls::StreamOwned<rustls::ServerConnection, TcpStream>,
}

impl TlsConn {
    fn server(stream: TcpStream, cert_pem: &str, key_pem: &str) -> std::io::Result<Self> {
        let certs = rustls_pemfile::certs(&mut std::io::BufReader::new(cert_pem.as_bytes()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| std::io::Error::other(e))?;
        let key = rustls_pemfile::pkcs8_private_keys(&mut std::io::BufReader::new(key_pem.as_bytes()))
            .next()
            .ok_or_else(|| std::io::Error::other("no private key"))?
            .map_err(|e| std::io::Error::other(e))?;
        let config = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(certs, PrivateKeyDer::Pkcs8(key))
            .map_err(|e| std::io::Error::other(e))?;
        Ok(Self {
            stream: rustls::StreamOwned::new(
                rustls::ServerConnection::new(std::sync::Arc::new(config))
                    .map_err(|e| std::io::Error::other(e))?,
                stream,
            ),
        })
    }
}

impl Read for TlsConn {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.stream.read(buf)
    }
}

impl Write for TlsConn {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.stream.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.stream.flush()
    }
}

fn handle(conn: &mut TlsConn) -> std::io::Result<()> {
    let mut buf = [0u8; 4096];
    let mut req = Vec::new();
    loop {
        let n = conn.read(&mut buf)?;
        if n == 0 {
            return Ok(());
        }
        req.extend_from_slice(&buf[..n]);
        if req.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    let reply =
        "HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nOK!!";
    conn.write_all(reply.as_bytes())?;
    conn.flush()
}

#[test]
fn an_https_download_works_when_every_crypto_backend_is_enabled() {
    let port = serve_https();
    let dest = std::env::temp_dir().join(format!(
        "lumina-tls-provider-{}-{}.ts",
        std::process::id(),
        port
    ));
    let err = lumina_video_core::network::download_hls_vod(
        &format!("https://localhost:{port}/v.m3u8"),
        &dest,
    )
    .expect_err("self signed cert is refused, but the handshake must not panic");
    assert!(
        !err.contains("CryptoProvider") && !err.contains("panic"),
        "TLS client could not complete a handshake (rustls crypto provider missing?): {err}"
    );
}