//! App-facing node: one identity, a listener that asks before receiving, and sends
//! that ask before sending. Shells (Windows/Tauri, iPad/Swift) talk JSON to `call`
//! and receive JSON events through `emit`.
use crate::net::{self, NetOpts};
use crate::proto::*;
use crate::{quic, recv, send, usb};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};

pub type Emit = Arc<dyn Fn(Value) + Send + Sync>;

pub struct NodeConfig {
    pub name: String,
    pub kind: String,
    /// Private state: identity, staging, journals.
    pub data_dir: PathBuf,
    /// Where received files are saved.
    pub out_dir: PathBuf,
    pub port: u16,
    /// Cable transfers: "host" on the computer (talks to usbmuxd), "device" on the iPad
    /// (runs the hub the computer dials), anything else = off.
    pub usb: String,
}

/// How to reach a peer: its Wi-Fi addresses, or the cable (plus its Wi-Fi addresses, if it is
/// also on the network: then both links carry the transfer).
#[derive(Clone)]
enum Route {
    Lan(Vec<SocketAddr>),
    Usb(String, usb::Dialer, Vec<SocketAddr>),
}

impl Route {
    fn label(&self) -> String {
        match self {
            Route::Lan(a) => a.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", "),
            Route::Usb(id, _, lan) if lan.is_empty() => format!("cable ({id})"),
            Route::Usb(id, _, lan) => format!("cable ({id}) + Wi-Fi {}", lan.iter().map(|a| a.to_string()).collect::<Vec<_>>().join(", ")),
        }
    }
}

struct Inner {
    name: Mutex<(String, String)>,
    fp: String,
    server: Arc<recv::Server>,
    emit: Emit,
    pending: Mutex<HashMap<u64, tokio::sync::oneshot::Sender<bool>>>,
    sends: Mutex<HashMap<u64, Arc<send::Cancel>>>,
    next_send: AtomicU64,
    log: Mutex<std::collections::VecDeque<String>>,
    log_path: PathBuf,
    /// Transport knobs chosen in Settings, for A/B testing on a real network.
    prefs: Mutex<Prefs>,
    data_dir: PathBuf,
    usb: usb::Registry,
}

pub struct Node {
    rt: tokio::runtime::Runtime,
    inner: Arc<Inner>,
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex32(s: &str) -> io::Result<[u8; 32]> {
    if s.len() != 64 {
        return Err(bad("bad fingerprint"));
    }
    let mut o = [0u8; 32];
    for i in 0..32 {
        o[i] = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| bad("bad fingerprint"))?;
    }
    Ok(o)
}

/// This device's certificate: generated once, kept in data_dir. Its SHA-256 is what
/// peers pin (published through discovery).
fn identity(dir: &std::path::Path) -> io::Result<(Vec<u8>, Vec<u8>)> {
    let (c, k) = (dir.join("identity.der"), dir.join("identity.key"));
    if let (Ok(cert), Ok(key)) = (std::fs::read(&c), std::fs::read(&k)) {
        return Ok((cert, key));
    }
    crate::plat::private_dir(dir)?;
    let g = rcgen::generate_simple_self_signed(vec!["ferry-lan".into()]).map_err(|e| bad(e.to_string()))?;
    let (cert, key) = (g.cert.der().to_vec(), g.key_pair.serialize_der());
    std::fs::write(&k, &key)?;
    std::fs::write(&c, &cert)?;
    Ok((cert, key))
}

impl Node {
    pub fn start(cfg: NodeConfig, emit: Emit) -> io::Result<Node> {
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(4).enable_all().build()?;
        let (cert, key) = identity(&cfg.data_dir)?;
        let fp = hex(&net::sha256(&cert));
        let tls = net::server_config_der(
            rustls::pki_types::CertificateDer::from(cert),
            rustls::pki_types::PrivateKeyDer::Pkcs8(key.clone().into()),
        )?;
        let secret = *blake3::hash(&key).as_bytes();
        // The hook needs the node, the node needs the server: break the cycle with a slot.
        let slot: Arc<Mutex<Option<std::sync::Weak<Inner>>>> = Arc::new(Mutex::new(None));
        let s2 = slot.clone();
        let hook: recv::OfferHook = Arc::new(move |o: recv::Offer| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            if let Some(inner) = s2.lock().unwrap().as_ref().and_then(|w| w.upgrade()) {
                inner.on_offer(o.batch, tx);
            }
            rx
        });
        let opts = recv::Opts {
            inbox: cfg.data_dir.join("inbox"), quota: 1 << 40, verify_disk: false, once: false,
            net: NetOpts { cc: None, mptcp: false }, secret, offers: Some(hook), out_dir: Some(cfg.out_dir.clone()),
        };
        std::fs::create_dir_all(&opts.inbox)?;
        let bind: SocketAddr = (IpAddr::from([0u8, 0, 0, 0]), cfg.port).into();
        let server = rt.block_on(recv::start(bind, tls, opts))?;
        let log_path = cfg.data_dir.join("ferry-log.txt");
        if std::fs::metadata(&log_path).map(|m| m.len() > 2 << 20).unwrap_or(false) {
            let _ = std::fs::rename(&log_path, cfg.data_dir.join("ferry-log.old.txt"));
        }
        let prefs = std::fs::read_to_string(cfg.data_dir.join("prefs.json")).ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok()).map(|v| parse_prefs(&v)).unwrap_or_default();
        let inner = Arc::new(Inner {
            name: Mutex::new((cfg.name, cfg.kind)), fp, server, emit,
            pending: Default::default(), sends: Default::default(), next_send: AtomicU64::new(1),
            log: Default::default(), log_path, prefs: Mutex::new(prefs), data_dir: cfg.data_dir.clone(),
            usb: Default::default(),
        });
        {
            let n = inner.name.lock().unwrap().clone();
            inner.log(format!("start: ferry {} on {} {}, \"{}\" ({}), port {}, fp {}…",
                env!("CARGO_PKG_VERSION"), std::env::consts::OS, std::env::consts::ARCH, n.0, n.1,
                inner.server.local.port(), &inner.fp[..12]));
            inner.log(format!("prefs: {}", prefs_json(&prefs)));
        }
        *slot.lock().unwrap() = Some(Arc::downgrade(&inner));
        if cfg.usb == "host" || cfg.usb == "device" {
            let w = Arc::downgrade(&inner);
            let me: usb::Me = Arc::new(move || w.upgrade().map(|i| {
                let n = i.name.lock().unwrap();
                json!({"name": n.0, "kind": n.1, "fp": i.fp, "port": i.server.local.port()})
            }).unwrap_or(Value::Null));
            let w = Arc::downgrade(&inner);
            let changed: usb::OnChange = Arc::new(move || if let Some(i) = w.upgrade() {
                (i.emit)(json!({"ev": "usb_peers", "peers": usb::snapshot(&i.usb)}));
            });
            let w = Arc::downgrade(&inner);
            let log: usb::Log = Arc::new(move |l| if let Some(i) = w.upgrade() { i.log(l) });
            let _g = rt.enter();
            if cfg.usb == "host" {
                let srv = inner.server.clone();
                usb::start_host(me, Arc::new(move |s| srv.adopt(s)), inner.usb.clone(), changed, log);
            } else if let Err(e) = usb::start_hub(me, inner.usb.clone(), changed, log.clone()) {
                log(format!("usb: hub could not start on port {}: {e}", usb::HUB_PORT));
            }
        }
        Ok(Node { rt, inner })
    }

    pub fn info(&self) -> Value {
        let n = self.inner.name.lock().unwrap();
        json!({"name": n.0, "kind": n.1, "fp": self.inner.fp, "port": self.inner.server.local.port()})
    }

    /// JSON command entry point shared by every shell.
    pub fn call(&self, req: &Value) -> Value {
        let r: io::Result<Value> = (|| match req["cmd"].as_str().unwrap_or("") {
            "info" => Ok(self.info()),
            "diag" => {
                let l = self.inner.log.lock().unwrap();
                let text: Vec<&str> = l.iter().map(|s| s.as_str()).collect();
                Ok(json!({"text": text.join("\n"), "log_path": self.inner.log_path.display().to_string()}))
            }
            "usb_peers" => Ok(json!({"peers": usb::snapshot(&self.inner.usb)})),
            "get_prefs" => Ok(prefs_json(&self.inner.prefs.lock().unwrap())),
            "set_prefs" => {
                let p = parse_prefs(req);
                *self.inner.prefs.lock().unwrap() = p;
                let _ = std::fs::write(self.inner.data_dir.join("prefs.json"), prefs_json(&p).to_string());
                self.inner.log(format!("prefs: {}", prefs_json(&p)));
                Ok(prefs_json(&p))
            }
            "set_name" => {
                let mut n = self.inner.name.lock().unwrap();
                if let Some(s) = req["name"].as_str() {
                    n.0 = s.chars().take(64).collect();
                }
                if let Some(k) = req["kind"].as_str() {
                    n.1 = k.chars().take(16).collect();
                }
                Ok(json!({}))
            }
            "send" => {
                let p = &req["peer"];
                let pin = unhex32(p["fp"].as_str().unwrap_or(""))?;
                let files: Vec<PathBuf> = req["files"].as_array().ok_or_else(|| bad("files"))?
                    .iter().filter_map(|f| f.as_str().map(PathBuf::from)).collect();
                if files.is_empty() {
                    return Err(bad("no files"));
                }
                if p["usb"].as_bool() == Some(true) {
                    let id = p["id"].as_str().ok_or_else(|| bad("peer id"))?;
                    if !self.inner.usb.lock().unwrap().contains_key(id) {
                        return Err(bad("cable disconnected"));
                    }
                    let d = usb::dialer_for(&self.inner.usb, id);
                    // The UI attaches the same device's Wi-Fi addresses, if it sees it there too.
                    let lan = lan_addrs(&p["lan"]);
                    return Ok(json!({"id": self.send(Route::Usb(id.to_string(), d, lan), pin, files)}));
                }
                let addrs = lan_addrs(p);
                if addrs.is_empty() {
                    return Err(bad("peer address"));
                }
                Ok(json!({"id": self.send(Route::Lan(addrs), pin, files)}))
            }
            "respond" => {
                let id = req["id"].as_u64().ok_or_else(|| bad("id"))?;
                if let Some(tx) = self.inner.pending.lock().unwrap().remove(&id) {
                    let a = req["accept"].as_bool().unwrap_or(false);
                    self.inner.log(format!("recv #{id}: user {}", if a { "accepted" } else { "declined" }));
                    let _ = tx.send(a);
                }
                Ok(json!({}))
            }
            "cancel" => {
                let id = req["id"].as_u64().ok_or_else(|| bad("id"))?;
                if req["dir"].as_str() == Some("recv") {
                    if let Some(tx) = self.inner.pending.lock().unwrap().remove(&id) {
                        let _ = tx.send(false);
                    }
                    self.inner.server.cancel(id);
                } else if let Some(c) = self.inner.sends.lock().unwrap().get(&id) {
                    c.fire();
                }
                self.inner.log(format!("{} #{id}: user canceled", req["dir"].as_str().unwrap_or("send")));
                Ok(json!({}))
            }
            other => Err(bad(format!("unknown command {other}"))),
        })();
        r.unwrap_or_else(|e| json!({"error": e.to_string()}))
    }

    fn send(&self, route: Route, pin: [u8; 32], files: Vec<PathBuf>) -> u64 {
        let id = self.inner.next_send.fetch_add(1, Relaxed);
        let cancel = Arc::new(send::Cancel::default());
        self.inner.sends.lock().unwrap().insert(id, cancel.clone());
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            let r = send_batch(&inner, id, route, pin, files, cancel.clone()).await;
            inner.sends.lock().unwrap().remove(&id);
            if let Err((state, e)) = r {
                inner.log(format!("send #{id}: {state}: {e}"));
                (inner.emit)(json!({"ev": "send", "id": id, "state": state, "error": e}));
            }
        });
        id
    }
}

#[derive(Clone, Copy, Debug)]
struct Prefs {
    transport: send::Transport,
    /// None = adaptive; Some(0) = off.
    compress: Option<i32>,
    /// QUIC congestion controller and ACK frequency.
    quic: quic::Tune,
    /// Cable and Wi-Fi together when the device is on both.
    bond: bool,
    /// TCP connections over Wi-Fi (Windows and iOS cannot scale them automatically).
    wifi_lanes: u16,
}

impl Default for Prefs {
    fn default() -> Self {
        Prefs { transport: send::Transport::Auto, compress: None, quic: quic::Tune::default(), bond: true, wifi_lanes: 6 }
    }
}

fn parse_prefs(v: &Value) -> Prefs {
    let transport = match v["transport"].as_str() {
        Some("quic") => send::Transport::Quic,
        Some("tcp") => send::Transport::Tcp,
        _ => send::Transport::Auto,
    };
    let compress = match v["compress"].as_str() {
        Some("off") => Some(0),
        _ => None,
    };
    let quic = quic::Tune { cc: quic::Cc::parse(v["cc"].as_str()), sparse_ack: v["ack"].as_str() == Some("sparse") };
    let wifi_lanes = v["lanes"].as_str().and_then(|x| x.parse::<u16>().ok()).filter(|&n| (1..=16).contains(&n)).unwrap_or(6);
    Prefs { transport, compress, quic, bond: v["bond"].as_str() != Some("off"), wifi_lanes }
}

fn prefs_json(p: &Prefs) -> Value {
    let t = match p.transport { send::Transport::Quic => "quic", send::Transport::Tcp => "tcp", _ => "auto" };
    json!({"transport": t, "compress": if p.compress == Some(0) { "off" } else { "auto" },
        "cc": p.quic.cc.pref(), "ack": if p.quic.sparse_ack { "sparse" } else { "auto" },
        "bond": if p.bond { "auto" } else { "off" }, "lanes": if p.wifi_lanes == 6 { "auto".to_string() } else { p.wifi_lanes.to_string() }})
}

/// Every LAN address a discovered peer advertised (`addr`, `addrs`) with its `port`.
fn lan_addrs(p: &Value) -> Vec<SocketAddr> {
    let mut ips: Vec<IpAddr> = p["addrs"].as_array().map(|a| a.iter()
        .filter_map(|x| x.as_str().and_then(|s| s.parse().ok())).collect()).unwrap_or_default();
    if let Some(a) = p["addr"].as_str().and_then(|s| s.parse::<IpAddr>().ok()) {
        if !ips.contains(&a) { ips.insert(0, a); }
    }
    ips.retain(|ip| lan_ok(*ip));
    let Some(port) = p["port"].as_u64().filter(|&x| x > 0 && x <= u16::MAX as u64) else { return vec![] };
    ips.into_iter().map(|ip| SocketAddr::from((ip, port as u16))).collect()
}

fn mb(b: u64) -> String {
    format!("{:.1} MB", b as f64 / 1e6)
}

impl Inner {
    /// Diagnostics: kept in memory for the in-app view and appended to ferry-log.txt.
    fn log(&self, msg: String) {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let (s, ms) = (t.as_secs() % 86400, t.subsec_millis());
        let line = format!("{:02}:{:02}:{:02}.{:03} {msg}", s / 3600, s / 60 % 60, s % 60, ms);
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.log_path) {
            use std::io::Write;
            let _ = writeln!(f, "{line}");
        }
        let mut l = self.log.lock().unwrap();
        l.push_back(line);
        while l.len() > 2000 {
            l.pop_front();
        }
    }

    fn on_offer(self: &Arc<Self>, batch: Arc<recv::Batch>, tx: tokio::sync::oneshot::Sender<bool>) {
        let id = batch.id;
        self.pending.lock().unwrap().insert(id, tx);
        let files: Vec<Value> = batch.files.iter().map(|(n, s)| json!({"name": n, "size": s})).collect();
        self.log(format!("recv #{id}: request from \"{}\": {} file(s), {}", batch.from["name"].as_str().unwrap_or("?"),
            batch.files.len(), mb(batch.total())));
        (self.emit)(json!({"ev": "offer", "id": id, "from": batch.from, "files": files, "total": batch.total()}));
        let inner = self.clone();
        tokio::spawn(async move {
            // Waiting for the user: the sender may withdraw meanwhile.
            loop {
                tokio::time::sleep(Duration::from_millis(150)).await;
                let waiting = inner.pending.lock().unwrap().contains_key(&id);
                if !waiting {
                    break;
                }
                if batch.canceled.load(Relaxed) {
                    inner.pending.lock().unwrap().remove(&id);
                    inner.log(format!("recv #{id}: sender withdrew the request"));
                    (inner.emit)(json!({"ev": "offer_closed", "id": id}));
                    return;
                }
            }
            let t0 = Instant::now();
            // Accepted (or rejected): report progress until every file is saved.
            let (total, mut last, mut last_t) = (batch.total(), u64::MAX, Instant::now());
            loop {
                tokio::time::sleep(Duration::from_millis(150)).await;
                if batch.canceled.load(Relaxed) {
                    inner.log(format!("recv #{id}: canceled after {}", mb(batch.received())));
                    (inner.emit)(json!({"ev": "recv", "id": id, "state": "canceled", "bytes": batch.received(), "total": total}));
                    return;
                }
                let saved = batch.saved.lock().unwrap().clone();
                let bytes = batch.received();
                if saved.len() == batch.files.len() {
                    inner.server.retire(id);
                    let paths: Vec<String> = saved.iter().map(|p| p.display().to_string()).collect();
                    let el = t0.elapsed().as_secs_f64();
                    inner.log(format!("recv #{id}: done, {} in {el:.2}s = {:.1} MB/s (from accept, incl. waiting for the sender)",
                        mb(total), total as f64 / 1e6 / el.max(1e-3)));
                    (inner.emit)(json!({"ev": "recv", "id": id, "state": "done", "bytes": total, "total": total, "paths": paths}));
                    return;
                }
                if bytes != last {
                    (last, last_t) = (bytes, Instant::now());
                    (inner.emit)(json!({"ev": "recv", "id": id, "state": "receiving", "bytes": bytes, "total": total, "files_done": saved.len()}));
                } else if last_t.elapsed() > Duration::from_secs(330) {
                    inner.server.cancel(id);
                    inner.log(format!("recv #{id}: no data for 330s, giving up at {}", mb(bytes)));
                    (inner.emit)(json!({"ev": "recv", "id": id, "state": "failed", "bytes": bytes, "total": total, "error": "sender went away"}));
                    return;
                }
            }
        });
    }
}

async fn exchange<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(rd: &mut R, wr: &mut W, body: &[u8]) -> io::Result<[u8; 32]> {
    wr.write_all(&frame(OFFER, body)).await?;
    wr.flush().await?;
    let (t, n) = tokio::time::timeout(Duration::from_secs(130), read_head(rd)).await.map_err(|_| bad("no answer"))??;
    let b = read_body(rd, n).await?;
    match t {
        ACCEPT if b.len() >= 32 => Ok(b[..32].try_into().unwrap()),
        ERR => Err(bad(String::from_utf8_lossy(&b).to_string())),
        _ => Err(bad("unexpected answer")),
    }
}

/// Ask the receiver's user. A peer may advertise several addresses (virtual adapters,
/// VPNs, a second NIC): race QUIC handshakes to all of them, then TCP if UDP is blocked,
/// and keep the first address that answers for the transfer itself.
async fn offer(addrs: &[SocketAddr], cfg: &Arc<rustls::ClientConfig>, ep: &quinn::Endpoint, body: &[u8], log: &(dyn Fn(String) + Sync))
    -> io::Result<(SocketAddr, [u8; 32])> {
    let t0 = Instant::now();
    let ms = || t0.elapsed().as_millis();
    let qcfg = quic::client_config(cfg.clone())?;
    let mut set = tokio::task::JoinSet::new();
    for &a in addrs {
        if let Ok(c) = ep.connect_with(qcfg.clone(), a, "ferry-lan") {
            set.spawn(async move { (a, tokio::time::timeout(Duration::from_millis(2500), c).await) });
        }
    }
    let mut last = bad("no address answered");
    while let Some(r) = set.join_next().await {
        match &r {
            Ok((a, Ok(Ok(_)))) => log(format!("  QUIC {a}: handshake ok ({} ms)", ms())),
            Ok((a, Ok(Err(e)))) => log(format!("  QUIC {a}: {e} ({} ms)", ms())),
            Ok((a, Err(_))) => log(format!("  QUIC {a}: no answer within 2.5 s")),
            Err(_) => {}
        }
        if let Ok((a, Ok(Ok(conn)))) = r {
            set.abort_all();
            let (mut tx, mut rx) = conn.open_bi().await.map_err(|e| bad(e.to_string()))?;
            let r = exchange(&mut rx, &mut tx, body).await;
            conn.close(0u32.into(), b"");
            return r.map(|t| (a, t));
        } else if let Ok((a, Ok(Err(e)))) = r {
            last = bad(format!("{a}: {e}"));
        }
    }
    log(format!("  QUIC failed on every address; trying TCP"));
    let mut set = tokio::task::JoinSet::new();
    for &a in addrs {
        let cfg = cfg.clone();
        set.spawn(async move {
            let tcp = net::connect(a, &NetOpts { cc: None, mptcp: false }).await.map_err(|e| bad(format!("{a}: {e}")))?;
            let name = rustls::pki_types::ServerName::try_from("ferry-lan").unwrap();
            let tls = tokio_rustls::TlsConnector::from(cfg).connect(name, tcp).await.map_err(|e| bad(format!("{a}: TLS {e}")))?;
            io::Result::Ok((a, tls))
        });
    }
    while let Some(r) = set.join_next().await {
        match r {
            Ok(Ok((a, tls))) => {
                log(format!("  TCP {a}: connected ({} ms)", ms()));
                set.abort_all();
                let (mut rd, mut wr) = tokio::io::split(tls);
                return exchange(&mut rd, &mut wr, body).await.map(|t| (a, t));
            }
            Ok(Err(e)) => {
                log(format!("  TCP {e} ({} ms)", ms()));
                last = e;
            }
            Err(_) => {}
        }
    }
    Err(bad(format!("could not reach the device ({last})")))
}

async fn tls_dial(d: &usb::Dialer, cfg: &Arc<rustls::ClientConfig>) -> io::Result<tokio_rustls::client::TlsStream<tokio::net::TcpStream>> {
    let tcp = tokio::time::timeout(Duration::from_secs(8), d()).await.map_err(|_| bad("cable dial timeout"))??;
    let name = rustls::pki_types::ServerName::try_from("ferry-lan").unwrap();
    tokio::time::timeout(Duration::from_secs(8), tokio_rustls::TlsConnector::from(cfg.clone()).connect(name, tcp)).await
        .map_err(|_| bad("TLS timeout over the cable"))?.map_err(|e| bad(format!("TLS over the cable: {e}")))
}

async fn offer_usb(d: &usb::Dialer, cfg: &Arc<rustls::ClientConfig>, body: &[u8], log: &(dyn Fn(String) + Sync)) -> io::Result<[u8; 32]> {
    let t0 = Instant::now();
    let tls = tls_dial(d, cfg).await.map_err(|e| bad(format!("could not reach the device over the cable ({e})")))?;
    log(format!("  cable: connected ({} ms)", t0.elapsed().as_millis()));
    let (mut rd, mut wr) = tokio::io::split(tls);
    exchange(&mut rd, &mut wr, body).await
}

/// The first of `addrs` that completes a QUIC handshake (or a TCP connect, for TCP lanes).
async fn reachable(addrs: &[SocketAddr], cfg: &Arc<rustls::ClientConfig>, ep: &quinn::Endpoint, tcp: bool) -> Option<SocketAddr> {
    let mut set = tokio::task::JoinSet::new();
    for &a in addrs {
        if tcp {
            set.spawn(async move {
                let ok = tokio::time::timeout(Duration::from_millis(1500), net::connect(a, &NetOpts { cc: None, mptcp: false })).await;
                matches!(ok, Ok(Ok(_))).then_some(a)
            });
        } else if let Ok(c) = ep.connect_with(quic::client_config(cfg.clone()).ok()?, a, "ferry-lan") {
            set.spawn(async move {
                match tokio::time::timeout(Duration::from_millis(1500), c).await {
                    Ok(Ok(conn)) => {
                        conn.close(0u32.into(), b"");
                        Some(a)
                    }
                    _ => None,
                }
            });
        }
    }
    while let Some(r) = set.join_next().await {
        if let Ok(Some(a)) = r {
            set.abort_all();
            return Some(a);
        }
    }
    None
}

/// Best effort: tell the receiver this batch is off, so its UI does not wait.
async fn notify_cancel(route: &Route, addr: SocketAddr, cfg: &Arc<rustls::ClientConfig>, ep: &quinn::Endpoint, token: [u8; 32]) {
    let f = frame(CANCEL, &token);
    if let Route::Usb(_, d, _) = route {
        let job = async {
            let mut tls = tls_dial(d, cfg).await?;
            tls.write_all(&f).await?;
            tls.flush().await?;
            tokio::time::sleep(Duration::from_millis(200)).await;
            io::Result::Ok(())
        };
        let _ = tokio::time::timeout(Duration::from_secs(3), job).await;
        return;
    }
    let job = async {
        if let Ok(c) = ep.connect_with(quic::client_config(cfg.clone())?, addr, "ferry-lan") {
            if let Ok(Ok(conn)) = tokio::time::timeout(Duration::from_millis(1500), c).await {
                let (mut tx, _rx) = conn.open_bi().await.map_err(|e| bad(e.to_string()))?;
                tx.write_all(&f).await?;
                let _ = tx.finish();
                tokio::time::sleep(Duration::from_millis(200)).await;
                conn.close(0u32.into(), b"");
                return io::Result::Ok(());
            }
        }
        let tcp = net::connect(addr, &NetOpts { cc: None, mptcp: false }).await?;
        let name = rustls::pki_types::ServerName::try_from("ferry-lan").unwrap();
        let mut tls = tokio_rustls::TlsConnector::from(cfg.clone()).connect(name, tcp).await?;
        tls.write_all(&f).await?;
        tls.flush().await?;
        tokio::time::sleep(Duration::from_millis(200)).await;
        Ok(())
    };
    let _ = tokio::time::timeout(Duration::from_secs(3), job).await;
}

async fn send_batch(inner: &Arc<Inner>, id: u64, route: Route, pin: [u8; 32], files: Vec<PathBuf>, cancel: Arc<send::Cancel>)
    -> Result<(), (&'static str, String)> {
    let fail = |e: io::Error| ("failed", e.to_string());
    let mut list = Vec::new();
    for p in &files {
        let m = std::fs::metadata(p).map_err(fail)?;
        let name: String = unicode_normalization::UnicodeNormalization::nfc(
            p.file_name().and_then(|n| n.to_str()).ok_or_else(|| ("failed", "file name".to_string()))?).collect();
        list.push((p.clone(), name, m.len()));
    }
    let total: u64 = list.iter().map(|f| f.2).sum();
    (inner.emit)(json!({"ev": "send", "id": id, "state": "waiting", "bytes": 0, "total": total}));
    let cfg = net::client_config(pin).map_err(fail)?;
    let mut sec = [0u8; 32];
    let _ = ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut sec);
    let ep = quic::endpoint((IpAddr::from([0u8, 0, 0, 0]), 0).into(), None, &sec).map_err(fail)?;
    let (me, kind) = inner.name.lock().unwrap().clone();
    inner.log(format!("send #{id}: {} file(s), {} -> {}", list.len(), mb(total), route.label()));
    let body = json!({"name": me, "kind": kind, "files": list.iter().map(|f| json!({"name": f.1, "size": f.2})).collect::<Vec<_>>()}).to_string();
    let logf = |l: String| inner.log(l);
    let (addr, token) = tokio::select! {
        r = async {
            match &route {
                Route::Lan(addrs) => offer(addrs, &cfg, &ep, body.as_bytes(), &logf).await,
                // Placeholder address: the cable dialer ignores it.
                Route::Usb(_, d, _) => offer_usb(d, &cfg, body.as_bytes(), &logf).await.map(|t| (SocketAddr::from(([127, 0, 0, 1], 1)), t)),
            }
        } => match r {
            Ok(t) => t,
            Err(e) if e.to_string().contains("rejected") => return Err(("rejected", e.to_string())),
            Err(e) => return Err(fail(e)),
        },
        _ = cancel.wait() => return Err(("canceled", "canceled".into())),
    };
    let (cable, lan) = match &route { Route::Usb(_, d, lan) => (Some(d.clone()), lan.clone()), _ => (None, vec![]) };
    inner.log(format!("send #{id}: accepted, using {}", if cable.is_some() { "the cable".to_string() } else { addr.to_string() }));
    let prefs = *inner.prefs.lock().unwrap();
    let (pref_t, pref_c) = (prefs.transport, prefs.compress);
    let wifi_tcp = pref_t == send::Transport::Tcp;
    let cc = net::cc_available("bbr");
    // Bonding: find which of the device's Wi-Fi addresses answers; that link joins the cable.
    let bond_addr = if cable.is_some() && prefs.bond && !lan.is_empty() {
        let a = reachable(&lan, &cfg, &ep, wifi_tcp).await;
        match a {
            Some(a) => inner.log(format!("send #{id}: bonding: Wi-Fi {a} joins the cable ({})", if wifi_tcp { format!("{} TCP lanes", prefs.wifi_lanes) } else { "QUIC".into() })),
            None => inner.log(format!("send #{id}: bonding: Wi-Fi did not answer; cable only")),
        }
        a
    } else {
        None
    };
    let n_files = list.len();
    let t_all = Instant::now();
    let progress: Vec<Arc<AtomicU64>> = (0..n_files).map(|_| Arc::new(AtomicU64::new(0))).collect();
    let reporter = {
        let (inner, progress) = (inner.clone(), progress.clone());
        tokio::spawn(async move {
            loop {
                let b: u64 = progress.iter().map(|p| p.load(Relaxed)).sum();
                (inner.emit)(json!({"ev": "send", "id": id, "state": "sending", "bytes": b, "total": total}));
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        })
    };
    // Several files at once: each file's fixed cost (connections, handshakes, slow start, the
    // receiver's final sync and rename) overlaps with the others' data instead of idling the link.
    // A big file runs alone (its lanes already fill the link), and two files with one name never
    // run together (older receivers pick the output name without a lock).
    const PARALLEL: usize = 4;
    const ALONE: u64 = 64 << 20;
    const BOND_MIN: u64 = 16 << 20;
    let mut queue: VecDeque<(usize, PathBuf, String, u64)> = list.into_iter().enumerate().map(|(k, (p, n, s))| (k, p, n, s)).collect();
    let mut set = tokio::task::JoinSet::new();
    let mut names: HashSet<String> = HashSet::new();
    let mut alone = false;
    let mut per_file = vec![Value::Null; n_files];
    let result: Result<(), (&'static str, String)> = loop {
        while set.len() < PARALLEL && !alone {
            let Some((_, _, name, size)) = queue.front() else { break };
            let big = *size >= ALONE;
            if (big && !set.is_empty()) || names.contains(name) {
                break;
            }
            let (k, path, name, size) = queue.pop_front().unwrap();
            names.insert(name.clone());
            alone = big;
            let bond = bond_addr.filter(|_| size >= BOND_MIN);
            let opts = send::Opts {
                // Cable: no loss, but each usbmux tunnel has its own small window, and the lane
                // scaler needs Linux TCP_INFO (absent on Windows and iOS), so open 8 at once.
                addr, token, lanes: if cable.is_some() { 8 } else if cc { 1 } else { prefs.wifi_lanes },
                lanes_max: if cable.is_some() { 8 } else { prefs.wifi_lanes.max(8) }, auto: cable.is_none(),
                patience: Duration::from_secs(300),
                net: NetOpts { cc: (cc && cable.is_none()).then(|| "bbr".to_string()), mptcp: false },
                // Endgame re-sends a chunk stuck on another lane. A cable never loses data, so a stuck
                // chunk means the receiver is busy, and a second copy only adds to its backlog. Bonded,
                // it only crosses links: the faster link finishes the slower one's tail.
                endgame: cable.is_none() || bond.is_some(),
                transport: if cable.is_some() { send::Transport::Tcp } else { pref_t }, compress: pref_c,
                progress: Some(progress[k].clone()), cancel: Some(cancel.clone()), dial: cable.clone(),
                bond, bond_tcp: if bond.is_some() && wifi_tcp { prefs.wifi_lanes } else { 0 },
                quic_cc: prefs.quic.cc.label(),
                trace: Some({
                    let inner = inner.clone();
                    Arc::new(move |l: String| inner.log(format!("send #{id}: file {}/{n_files} {l}", k + 1)))
                }),
            };
            let qc = match quic::client_config_tuned(cfg.clone(), prefs.quic) {
                Ok(q) => q,
                Err(e) => return Err(fail(e)),
            };
            let (cfg, ep) = (cfg.clone(), ep.clone());
            set.spawn(async move { (k, name, size, big, send::run(path, cfg, Some((ep, qc)), opts).await) });
        }
        let Some(j) = set.join_next().await else { break Ok(()) };
        let (k, name, size, big, r) = match j {
            Ok(x) => x,
            Err(e) => break Err(("failed", e.to_string())),
        };
        names.remove(&name);
        if big {
            alone = false;
        }
        match r {
            Ok(v) => {
                progress[k].store(size, Relaxed);
                let q = &v["quic"];
                let quic = if q.is_object() {
                    format!(" | QUIC rtt {:.1} ms (min {:.1}), lost {}/{} pkts, cwnd {} KB, mtu {}",
                        q["rtt_ms"].as_f64().unwrap_or(0.0), q["min_rtt_ms"].as_f64().unwrap_or(0.0),
                        q["lost_packets"], q["sent_packets"], q["cwnd"].as_u64().unwrap_or(0) / 1024, q["mtu"])
                } else { String::new() };
                let links = match (v["transport"].as_str(), v["link_bytes"].as_array()) {
                    (Some(t), Some(l)) if t.starts_with("cable+") && l.len() == 2 =>
                        format!(" | cable {} + Wi-Fi {}", mb(l[0].as_u64().unwrap_or(0)), mb(l[1].as_u64().unwrap_or(0))),
                    _ => v["bond"].as_str().map(|b| format!(" | {b}")).unwrap_or_default(),
                };
                inner.log(format!("send #{id}: file {}/{}: {} in {:.2}s = {:.1} MB/s via {} ({}), on wire {} ({} zstd chunks), dup {}, reconnects {}, resent {}{links}{quic}",
                    k + 1, n_files, mb(size), v["elapsed_s"].as_f64().unwrap_or(0.0), v["file_MBps"].as_f64().unwrap_or(0.0),
                    v["transport"].as_str().unwrap_or("?"), v["cc"].as_str().unwrap_or("?"), mb(v["wire_bytes"].as_u64().unwrap_or(0)),
                    v["zstd_chunks"], mb(v["dup_bytes"].as_u64().unwrap_or(0)), v["reconnects"], v["resent_chunks"]));
                per_file[k] = v;
            }
            Err(_) if cancel.is_set() => break Err(("canceled", "canceled".into())),
            Err(e) => {
                let m = e.to_string();
                let state = if m.contains("canceled") || m.contains("invalid invitation") { "canceled_by_peer" } else { "failed" };
                break Err((state, m));
            }
        }
    };
    reporter.abort();
    if let Err((state, m)) = result {
        let user = cancel.is_set();
        cancel.fire(); // stop the other files of the batch
        set.abort_all();
        while set.join_next().await.is_some() {}
        if user {
            notify_cancel(&route, addr, &cfg, &ep, token).await;
        }
        return Err((state, m));
    }
    let el = t_all.elapsed().as_secs_f64();
    inner.log(format!("send #{id}: done, {} in {el:.2}s = {:.1} MB/s overall", mb(total), total as f64 / 1e6 / el.max(1e-3)));
    (inner.emit)(json!({"ev": "send", "id": id, "state": "done", "bytes": total, "total": total,
        "stats": {"addr": if cable.is_some() { "usb".to_string() } else { addr.to_string() }, "elapsed_s": el, "files": per_file}}));
    Ok(())
}
