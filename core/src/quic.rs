//! QUIC transport: user-space congestion control (FerryCC) that works the same on
//! Windows, iOS, Android and Linux, where apps cannot pick TCP's controller.
use crate::cc::{FerryCcConfig, Version};
use crate::proto::bad;
use quinn::{TransportConfig, VarInt};
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

/// Concurrent chunk streams; also bounds receiver memory to about this many MiB.
pub const STREAMS: u32 = 64;

/// Congestion controller for QUIC sends (Settings, for A/B tests on a real network).
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Cc {
    /// FerryCC v3: send-bounded rate samples + capped ACK aggregation allowance.
    #[default]
    Ferry,
    /// FerryCC v2: aggregation allowance, ACK-interval rate samples (overshoots on Wi-Fi).
    Ferry2,
    /// FerryCC v1: the original, no allowance (starves on Wi-Fi).
    Ferry1,
    /// quinn's BBR (ported from Chromium QUIC; also models ACK aggregation).
    Bbr,
    /// quinn's CUBIC: loss-based, what the OS uses for TCP.
    Cubic,
}

impl Cc {
    pub fn parse(s: Option<&str>) -> Cc {
        match s {
            Some("ferry1") => Cc::Ferry1,
            Some("ferry2") => Cc::Ferry2,
            Some("bbr") => Cc::Bbr,
            Some("cubic") => Cc::Cubic,
            _ => Cc::Ferry,
        }
    }
    /// Settings value ("auto" is the default controller).
    pub fn pref(self) -> &'static str {
        match self { Cc::Ferry => "auto", Cc::Ferry2 => "ferry2", Cc::Ferry1 => "ferry1", Cc::Bbr => "bbr", Cc::Cubic => "cubic" }
    }
    /// Name in logs and results.
    pub fn label(self) -> &'static str {
        match self { Cc::Ferry => "ferrycc3", Cc::Ferry2 => "ferrycc2", Cc::Ferry1 => "ferrycc1", Cc::Bbr => "bbr", Cc::Cubic => "cubic" }
    }
}

/// How a QUIC sender drives the path.
#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub struct Tune {
    pub cc: Cc,
    /// Ask the receiver to ACK every SPARSE_ACK_PACKETS packets instead of every 2nd: on Wi-Fi
    /// each ACK is a frame competing with the data for the same air.
    pub sparse_ack: bool,
}

const SPARSE_ACK_PACKETS: u32 = 10;

pub fn transport() -> Arc<TransportConfig> {
    transport_tuned(Tune::default())
}

pub fn transport_tuned(tune: Tune) -> Arc<TransportConfig> {
    let mut t = TransportConfig::default();
    const IW: u64 = 128 * 1024;
    match tune.cc {
        Cc::Ferry => t.congestion_controller_factory(Arc::new(FerryCcConfig { initial_window: IW, version: Version::V3 })),
        Cc::Ferry2 => t.congestion_controller_factory(Arc::new(FerryCcConfig { initial_window: IW, version: Version::V2 })),
        Cc::Ferry1 => t.congestion_controller_factory(Arc::new(FerryCcConfig { initial_window: IW, version: Version::V1 })),
        Cc::Bbr => {
            let mut c = quinn::congestion::BbrConfig::default();
            c.initial_window(IW);
            t.congestion_controller_factory(Arc::new(c))
        }
        Cc::Cubic => {
            let mut c = quinn::congestion::CubicConfig::default();
            c.initial_window(IW);
            t.congestion_controller_factory(Arc::new(c))
        }
    };
    if tune.sparse_ack {
        let mut a = quinn::AckFrequencyConfig::default();
        // Threshold n = ACK after more than n ack-eliciting packets; the timer bounds the wait.
        a.ack_eliciting_threshold(VarInt::from_u32(SPARSE_ACK_PACKETS - 1));
        a.max_ack_delay(Some(Duration::from_millis(2)));
        t.ack_frequency_config(Some(a));
    }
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
    client_config_tuned(tls, Tune::default())
}

pub fn client_config_tuned(tls: Arc<rustls::ClientConfig>, tune: Tune) -> io::Result<quinn::ClientConfig> {
    let q = quinn::crypto::rustls::QuicClientConfig::try_from(tls).map_err(|e| bad(e.to_string()))?;
    let mut c = quinn::ClientConfig::new(Arc::new(q));
    c.transport_config(transport_tuned(tune));
    Ok(c)
}
