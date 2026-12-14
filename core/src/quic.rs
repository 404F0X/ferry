//! QUIC transport: user-space congestion control (FerryCC) that works the same on
//! Windows, iOS, Android and Linux, where apps cannot pick TCP's controller.
use crate::cc::FerryCcConfig;
use crate::proto::bad;
use quinn::{TransportConfig, VarInt};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// Concurrent chunk streams; also bounds receiver memory to about this many MiB.
pub const STREAMS: u32 = 64;

pub fn transport() -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    t.congestion_controller_factory(Arc::new(FerryCcConfig::default()));
    // A 1 MiB chunk per stream keeps every stream far below quinn's 1024-gap
    // reassembly limit, and a lost packet only stalls its own chunk.
    t.max_concurrent_uni_streams(VarInt::from_u32(STREAMS));
    t.max_concurrent_bidi_streams(VarInt::from_u32(4));
    t.stream_receive_window(VarInt::from_u32(2 << 20));
    t.receive_window(VarInt::from_u32((STREAMS + 8) << 20));
    // >= BDP of any LAN path; also caps what is lost into a dead peer.
    t.send_window(24 << 20);
    // Dead path noticed in ~10 s (like TCP_USER_TIMEOUT on the TCP lanes); keepalive
    // stops idle NAT/firewall state from expiring while waiting on the disk.
    t.max_idle_timeout(Some(VarInt::from_u32(10_000).into()));
    t.keep_alive_interval(Some(Duration::from_secs(1)));
    t.initial_rtt(Duration::from_millis(20));
    Arc::new(t)
}

/// UDP socket with large buffers: bursts at Wi-Fi/Ethernet rates overflow the
/// ~200 KiB default and every overflow is a loss the controller must recover.
/// Stateless-reset key derived from the invitation secret: a receiver restarted with the
/// same invitation can tell the sender at once that the old connection is gone,
/// instead of the sender waiting out the 10 s idle timeout.
fn endpoint_config(secret: &[u8; 32]) -> quinn::EndpointConfig {
    let k = blake3::derive_key("Ferry5 stateless reset v1", secret);
    quinn::EndpointConfig::new(Arc::new(ring::hmac::Key::new(ring::hmac::HMAC_SHA256, &k)))
}

pub fn endpoint(addr: SocketAddr, server: Option<quinn::ServerConfig>, secret: &[u8; 32]) -> io::Result<quinn::Endpoint> {
    let s = socket2::Socket::new(socket2::Domain::for_address(addr), socket2::Type::DGRAM, None)?;
    let _ = s.set_recv_buffer_size(16 << 20);
    let _ = s.set_send_buffer_size(16 << 20);
    if addr.is_ipv6() {
        let _ = s.set_only_v6(false);
    }
    s.bind(&addr.into())?;
    quinn::Endpoint::new(endpoint_config(secret), server, s.into(), Arc::new(quinn::TokioRuntime))
}

pub fn server_config(tls: Arc<rustls::ServerConfig>) -> io::Result<quinn::ServerConfig> {
    let q = quinn::crypto::rustls::QuicServerConfig::try_from(tls).map_err(|e| bad(e.to_string()))?;
    let mut c = quinn::ServerConfig::with_crypto(Arc::new(q));
    c.transport_config(transport());
    c.migration(true); // phone hops Wi-Fi AP / address: the connection follows
    Ok(c)
}

pub fn client_config(tls: Arc<rustls::ClientConfig>) -> io::Result<quinn::ClientConfig> {
    let q = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| bad(e.to_string()))?;
    let mut c = quinn::ClientConfig::new(Arc::new(q));
    c.transport_config(transport());
    Ok(c)
}
