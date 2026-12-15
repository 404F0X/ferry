//! App-facing node: one identity, a listener that asks before receiving, and sends
//! that ask before sending. Shells (Windows/Tauri, iPad/Swift) talk JSON to `call`
//! and receive JSON events through `emit`.
use crate::net::{self, NetOpts};
use crate::proto::*;
use crate::{quic, recv, send};
use serde_json::{json, Value};
use std::collections::HashMap;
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
}

struct Inner {
    name: Mutex<(String, String)>,
    fp: String,
    server: Arc<recv::Server>,
    emit: Emit,
    pending: Mutex<HashMap<u64, tokio::sync::oneshot::Sender<bool>>>,
    sends: Mutex<HashMap<u64, Arc<send::Cancel>>>,
    next_send: AtomicU64,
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
        let inner = Arc::new(Inner {
            name: Mutex::new((cfg.name, cfg.kind)), fp, server, emit,
            pending: Default::default(), sends: Default::default(), next_send: AtomicU64::new(1),
        });
        *slot.lock().unwrap() = Some(Arc::downgrade(&inner));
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
                // Every address the peer advertised; the first that answers is used.
                let mut ips: Vec<IpAddr> = p["addrs"].as_array().map(|a| a.iter()
                    .filter_map(|x| x.as_str().and_then(|s| s.parse().ok())).collect()).unwrap_or_default();
                if let Some(a) = p["addr"].as_str().and_then(|s| s.parse::<IpAddr>().ok()) {
                    if !ips.contains(&a) { ips.insert(0, a); }
                }
                ips.retain(|ip| lan_ok(*ip));
                if ips.is_empty() {
                    return Err(bad("peer address"));
                }
                let port = p["port"].as_u64().ok_or_else(|| bad("peer port"))? as u16;
                let pin = unhex32(p["fp"].as_str().unwrap_or(""))?;
                let files: Vec<PathBuf> = req["files"].as_array().ok_or_else(|| bad("files"))?
                    .iter().filter_map(|f| f.as_str().map(PathBuf::from)).collect();
                if files.is_empty() {
                    return Err(bad("no files"));
                }
                Ok(json!({"id": self.send(ips.into_iter().map(|ip| SocketAddr::from((ip, port))).collect(), pin, files)}))
            }
            "respond" => {
                let id = req["id"].as_u64().ok_or_else(|| bad("id"))?;
                if let Some(tx) = self.inner.pending.lock().unwrap().remove(&id) {
                    let _ = tx.send(req["accept"].as_bool().unwrap_or(false));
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
                Ok(json!({}))
            }
            other => Err(bad(format!("unknown command {other}"))),
        })();
        r.unwrap_or_else(|e| json!({"error": e.to_string()}))
    }

    fn send(&self, addrs: Vec<SocketAddr>, pin: [u8; 32], files: Vec<PathBuf>) -> u64 {
        let id = self.inner.next_send.fetch_add(1, Relaxed);
        let cancel = Arc::new(send::Cancel::default());
        self.inner.sends.lock().unwrap().insert(id, cancel.clone());
        let inner = self.inner.clone();
        self.rt.spawn(async move {
            let r = send_batch(&inner, id, addrs, pin, files, cancel.clone()).await;
            inner.sends.lock().unwrap().remove(&id);
            if let Err((state, e)) = r {
                (inner.emit)(json!({"ev": "send", "id": id, "state": state, "error": e}));
            }
        });
        id
    }
}

impl Inner {
    fn on_offer(self: &Arc<Self>, batch: Arc<recv::Batch>, tx: tokio::sync::oneshot::Sender<bool>) {
        let id = batch.id;
        self.pending.lock().unwrap().insert(id, tx);
        let files: Vec<Value> = batch.files.iter().map(|(n, s)| json!({"name": n, "size": s})).collect();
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
                    (inner.emit)(json!({"ev": "offer_closed", "id": id}));
                    return;
                }
            }
            // Accepted (or rejected): report progress until every file is saved.
            let (total, mut last, mut last_t) = (batch.total(), u64::MAX, Instant::now());
            loop {
                tokio::time::sleep(Duration::from_millis(150)).await;
                if batch.canceled.load(Relaxed) {
                    (inner.emit)(json!({"ev": "recv", "id": id, "state": "canceled", "bytes": batch.received(), "total": total}));
                    return;
                }
                let saved = batch.saved.lock().unwrap().clone();
                let bytes = batch.received();
                if saved.len() == batch.files.len() {
                    inner.server.retire(id);
                    let paths: Vec<String> = saved.iter().map(|p| p.display().to_string()).collect();
                    (inner.emit)(json!({"ev": "recv", "id": id, "state": "done", "bytes": total, "total": total, "paths": paths}));
                    return;
                }
                if bytes != last {
                    (last, last_t) = (bytes, Instant::now());
                    (inner.emit)(json!({"ev": "recv", "id": id, "state": "receiving", "bytes": bytes, "total": total, "files_done": saved.len()}));
                } else if last_t.elapsed() > Duration::from_secs(330) {
                    inner.server.cancel(id);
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
async fn offer(addrs: &[SocketAddr], cfg: &Arc<rustls::ClientConfig>, ep: &quinn::Endpoint, body: &[u8])
    -> io::Result<(SocketAddr, [u8; 32])> {
    let qcfg = quic::client_config(cfg.clone())?;
    let mut set = tokio::task::JoinSet::new();
    for &a in addrs {
        if let Ok(c) = ep.connect_with(qcfg.clone(), a, "ferry-lan") {
            set.spawn(async move { (a, tokio::time::timeout(Duration::from_millis(2500), c).await) });
        }
    }
    let mut last = bad("no address answered");
    while let Some(r) = set.join_next().await {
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
    let mut set = tokio::task::JoinSet::new();
    for &a in addrs {
        let cfg = cfg.clone();
        set.spawn(async move {
            let tcp = net::connect(a, &NetOpts { cc: None, mptcp: false }).await?;
            let name = rustls::pki_types::ServerName::try_from("ferry-lan").unwrap();
            let tls = tokio_rustls::TlsConnector::from(cfg).connect(name, tcp).await?;
            io::Result::Ok((a, tls))
        });
    }
    while let Some(r) = set.join_next().await {
        match r {
            Ok(Ok((a, tls))) => {
                set.abort_all();
                let (mut rd, mut wr) = tokio::io::split(tls);
                return exchange(&mut rd, &mut wr, body).await.map(|t| (a, t));
            }
            Ok(Err(e)) => last = e,
            Err(_) => {}
        }
    }
    Err(bad(format!("could not reach the device ({last})")))
}

/// Best effort: tell the receiver this batch is off, so its UI does not wait.
async fn notify_cancel(addr: SocketAddr, cfg: &Arc<rustls::ClientConfig>, ep: &quinn::Endpoint, token: [u8; 32]) {
    let f = frame(CANCEL, &token);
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

async fn send_batch(inner: &Arc<Inner>, id: u64, addrs: Vec<SocketAddr>, pin: [u8; 32], files: Vec<PathBuf>, cancel: Arc<send::Cancel>)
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
    let body = json!({"name": me, "kind": kind, "files": list.iter().map(|f| json!({"name": f.1, "size": f.2})).collect::<Vec<_>>()}).to_string();
    let (addr, token) = tokio::select! {
        r = offer(&addrs, &cfg, &ep, body.as_bytes()) => match r {
            Ok(t) => t,
            Err(e) if e.to_string().contains("rejected") => return Err(("rejected", e.to_string())),
            Err(e) => return Err(fail(e)),
        },
        _ = cancel.wait() => return Err(("canceled", "canceled".into())),
    };
    let cc = net::cc_available("bbr");
    let mut done = 0u64;
    for (k, (path, _, size)) in list.into_iter().enumerate() {
        let progress = Arc::new(AtomicU64::new(0));
        let reporter = {
            let (inner, progress) = (inner.clone(), progress.clone());
            tokio::spawn(async move {
                loop {
                    let b = done + progress.load(Relaxed);
                    (inner.emit)(json!({"ev": "send", "id": id, "state": "sending", "bytes": b, "total": total, "file_index": k}));
                    tokio::time::sleep(Duration::from_millis(150)).await;
                }
            })
        };
        let opts = send::Opts {
            addr, token, lanes: if cc { 1 } else { 6 }, lanes_max: 8, auto: true, patience: Duration::from_secs(300),
            net: NetOpts { cc: cc.then(|| "bbr".to_string()), mptcp: false }, endgame: true,
            transport: send::Transport::Auto, compress: None, progress: Some(progress), cancel: Some(cancel.clone()),
        };
        let qc = quic::client_config(cfg.clone()).map_err(fail)?;
        let r = send::run(path, cfg.clone(), Some((ep.clone(), qc)), opts).await;
        reporter.abort();
        match r {
            Ok(_) => done += size,
            Err(_) if cancel.is_set() => {
                notify_cancel(addr, &cfg, &ep, token).await;
                return Err(("canceled", "canceled".into()));
            }
            Err(e) => {
                let m = e.to_string();
                let state = if m.contains("canceled") || m.contains("invalid invitation") { "canceled_by_peer" } else { "failed" };
                return Err((state, m));
            }
        }
    }
    (inner.emit)(json!({"ev": "send", "id": id, "state": "done", "bytes": total, "total": total}));
    Ok(())
}
