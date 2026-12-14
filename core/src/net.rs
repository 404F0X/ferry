//! Sockets and TLS: kernel knobs that decide throughput and how fast a dead link is noticed.
use crate::proto::{bad, ct_eq, ALPN};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, WebPkiSupportedAlgorithms};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use socket2::{Domain, Protocol, SockRef, Socket, TcpKeepalive, Type};
use std::io;
use std::net::SocketAddr;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct NetOpts {
    pub cc: Option<String>,
    pub mptcp: bool,
}

pub fn provider() -> Arc<CryptoProvider> {
    use rustls::crypto::ring::cipher_suite::*;
    #[allow(deprecated)]
    let mut p = rustls::crypto::ring::default_provider();
    // AES-128-GCM first: with AES-NI it is the cheapest AEAD; ChaCha for CPUs without it.
    p.cipher_suites = vec![TLS13_AES_128_GCM_SHA256, TLS13_CHACHA20_POLY1305_SHA256, TLS13_AES_256_GCM_SHA384];
    Arc::new(p)
}

pub fn sha256(b: &[u8]) -> [u8; 32] {
    ring::digest::digest(&ring::digest::SHA256, b).as_ref().try_into().unwrap()
}

pub fn load_cert(path: &Path) -> io::Result<CertificateDer<'static>> {
    let mut r = io::BufReader::new(std::fs::File::open(path)?);
    let c = rustls_pemfile::certs(&mut r).next().ok_or_else(|| bad("no certificate in PEM"))?;
    c
}

pub fn server_config(cert: &Path, key: &Path) -> io::Result<Arc<rustls::ServerConfig>> {
    let c = load_cert(cert)?;
    let mut r = io::BufReader::new(std::fs::File::open(key)?);
    let k: PrivateKeyDer<'static> = rustls_pemfile::private_key(&mut r)?.ok_or_else(|| bad("no private key"))?;
    server_config_der(c, k)
}

pub fn server_config_der(c: CertificateDer<'static>, k: PrivateKeyDer<'static>) -> io::Result<Arc<rustls::ServerConfig>> {
    let mut cfg = rustls::ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| bad(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![c], k)
        .map_err(|e| bad(e.to_string()))?;
    cfg.alpn_protocols = vec![ALPN.to_vec()];
    cfg.ignore_client_order = true;
    cfg.max_early_data_size = 0;
    Ok(Arc::new(cfg))
}

/// Exact leaf pin (SHA-256 of DER) plus a real TLS 1.3 CertificateVerify check,
/// so the peer must hold the pinned key, not merely replay the certificate.
#[derive(Debug)]
struct Pin {
    pin: [u8; 32],
    algs: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for Pin {
    fn verify_server_cert(&self, ee: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime)
        -> Result<ServerCertVerified, rustls::Error> {
        if ct_eq(&sha256(ee.as_ref()), &self.pin) {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(rustls::Error::General("certificate pin mismatch".into()))
        }
    }
    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &DigitallySignedStruct)
        -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("TLS 1.2 refused".into()))
    }
    fn verify_tls13_signature(&self, m: &[u8], c: &CertificateDer<'_>, d: &DigitallySignedStruct)
        -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(m, c, d, &self.algs)
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.algs.supported_schemes()
    }
}

pub fn client_config(pin: [u8; 32]) -> io::Result<Arc<rustls::ClientConfig>> {
    let p = provider();
    let algs = p.signature_verification_algorithms;
    let mut cfg = rustls::ClientConfig::builder_with_provider(p)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| bad(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(Pin { pin, algs }))
        .with_no_client_auth();
    cfg.alpn_protocols = vec![ALPN.to_vec()];
    cfg.enable_early_data = false; // 0-RTT data is replayable; not worth it for one RTT.
    Ok(Arc::new(cfg))
}

#[cfg(target_os = "linux")]
fn setopt(fd: i32, level: i32, name: i32, v: i32) -> io::Result<()> {
    let r = unsafe { libc::setsockopt(fd, level, name, &v as *const i32 as *const libc::c_void, 4) };
    if r == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Applied to every data socket, both ends. Linux gets every knob; other OSes what they offer.
pub fn tune(s: &SockRef<'_>, o: &NetOpts, sender: bool) -> io::Result<()> {
    s.set_nodelay(true)?;
    let ka = TcpKeepalive::new().with_time(Duration::from_secs(4)).with_interval(Duration::from_secs(2));
    #[cfg(not(windows))]
    let ka = ka.with_retries(3);
    s.set_tcp_keepalive(&ka)?;
    #[cfg(target_os = "linux")]
    {
        // A silent Wi-Fi dropout is noticed in ~10 s instead of TCP's ~15 min retry budget.
        s.set_tcp_user_timeout(Some(Duration::from_secs(10)))?;
        if sender {
            // Keep unsent bytes out of the kernel queue so the scheduler decides what
            // a slow lane still carries. In-flight data (cwnd) is not limited by this.
            setopt(s.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_NOTSENT_LOWAT, 2 << 20)?;
        }
        if let Some(cc) = &o.cc {
            s.set_tcp_congestion(cc.as_bytes()).map_err(|e| bad(format!("congestion control {cc}: {e}")))?;
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = sender;
        if let Some(cc) = &o.cc {
            return Err(bad(format!("congestion control {cc}: not selectable on this OS")));
        }
    }
    Ok(())
}

fn new_socket(addr: &SocketAddr, o: &NetOpts) -> io::Result<Socket> {
    #[cfg(target_os = "linux")]
    let proto = if o.mptcp { Protocol::MPTCP } else { Protocol::TCP };
    #[cfg(not(target_os = "linux"))]
    let proto = if o.mptcp { return Err(bad("MPTCP is Linux-only here")) } else { Protocol::TCP };
    Socket::new(Domain::for_address(*addr), Type::STREAM, Some(proto))
}

pub async fn connect(addr: SocketAddr, o: &NetOpts) -> io::Result<tokio::net::TcpStream> {
    let o = o.clone();
    let std = tokio::task::spawn_blocking(move || -> io::Result<std::net::TcpStream> {
        let s = new_socket(&addr, &o)?;
        tune(&SockRef::from(&s), &o, true)?;
        s.connect_timeout(&addr.into(), Duration::from_secs(5))?;
        s.set_nonblocking(true)?;
        Ok(s.into())
    }).await??;
    tokio::net::TcpStream::from_std(std)
}

pub fn listen(addr: SocketAddr, o: &NetOpts) -> io::Result<tokio::net::TcpListener> {
    let s = new_socket(&addr, o)?;
    s.set_reuse_address(true)?;
    s.bind(&addr.into())?;
    s.listen(128)?;
    s.set_nonblocking(true)?;
    tokio::net::TcpListener::from_std(s.into())
}

pub fn cc_name(s: &tokio::net::TcpStream) -> String {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = s;
        return "system".into();
    }
    #[cfg(target_os = "linux")]
    SockRef::from(s).tcp_congestion().map(|v| String::from_utf8_lossy(&v).trim_end_matches('\0').to_string())
        .unwrap_or_default()
}

/// Kernel's own view of one TCP connection (Linux struct tcp_info, fields we use).
#[derive(Clone, Copy, Debug, Default)]
pub struct TcpInfo {
    pub rtt_us: u32,
    pub cwnd: u32,
    pub total_retrans: u32,
    pub bytes_acked: u64,
    pub busy_us: u64,
    pub rwnd_limited_us: u64,
    pub sndbuf_limited_us: u64,
}

#[cfg(not(target_os = "linux"))]
pub fn tcp_info(_s: &Socket) -> Option<TcpInfo> {
    None
}

#[cfg(target_os = "linux")]
pub fn tcp_info(s: &Socket) -> Option<TcpInfo> {
    let mut b = [0u8; 248];
    let mut len = b.len() as libc::socklen_t;
    let r = unsafe { libc::getsockopt(s.as_raw_fd(), libc::IPPROTO_TCP, libc::TCP_INFO, b.as_mut_ptr() as *mut libc::c_void, &mut len) };
    if r != 0 || len < 192 {
        return None;
    }
    let u32_at = |o: usize| u32::from_ne_bytes(b[o..o + 4].try_into().unwrap());
    let u64_at = |o: usize| u64::from_ne_bytes(b[o..o + 8].try_into().unwrap());
    Some(TcpInfo {
        rtt_us: u32_at(68), cwnd: u32_at(80), total_retrans: u32_at(100), bytes_acked: u64_at(120),
        busy_us: u64_at(168), rwnd_limited_us: u64_at(176), sndbuf_limited_us: u64_at(184),
    })
}

/// Can this process pick `cc` for its own sockets?
pub fn cc_available(cc: &str) -> bool {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = cc;
        return false;
    }
    #[cfg(target_os = "linux")]
    Socket::new(Domain::IPV4, Type::STREAM, None).and_then(|s| s.set_tcp_congestion(cc.as_bytes())).is_ok()
}
