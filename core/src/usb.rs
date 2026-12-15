//! Cable transport. Apple's usbmux (the channel iTunes, Finder and Sideloadly use) carries
//! plain TCP connections from the computer to a port on the iPad, over the USB cable.
//!
//! Only the computer can dial. So the iPad runs a small hub on a fixed port:
//! - the computer keeps one control connection to it ("FERRYCTL" + hello JSON);
//! - computer -> iPad transfers dial the iPad's Ferry listener directly through usbmux;
//! - iPad -> computer transfers ask over the control connection for a tunnel; the
//!   computer dials the hub again ("FERRYTUN" + id) and hands its end of that tunnel to
//!   its own Ferry listener, so the iPad's sender ends up talking to the computer.
//! TLS 1.3 with certificate pinning runs inside every tunnel, exactly as on Wi-Fi.
use crate::proto::bad;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

/// Fixed port of the hub on the iPad (only reachable through the cable: it binds loopback).
pub const HUB_PORT: u16 = 47319;
const CTL: &[u8; 8] = b"FERRYCTL";
const TUN: &[u8; 8] = b"FERRYTUN";

pub type Dialer = Arc<dyn Fn() -> Pin<Box<dyn Future<Output = io::Result<TcpStream>> + Send>> + Send + Sync>;
pub type Adopt = Arc<dyn Fn(TcpStream) + Send + Sync>;
pub type OnChange = Arc<dyn Fn() + Send + Sync>;
pub type Log = Arc<dyn Fn(String) + Send + Sync>;
pub type Me = Arc<dyn Fn() -> Value + Send + Sync>;

pub struct UsbPeer {
    pub info: Value,
    pub dial: Dialer,
}

/// Cable peers by id ("usb-..."). Stable across unplug/replug, so a transfer that is
/// retrying finds the new connection under the same id and resumes.
pub type Registry = Arc<Mutex<HashMap<String, UsbPeer>>>;

pub fn snapshot(reg: &Registry) -> Vec<Value> {
    let mut v: Vec<Value> = reg.lock().unwrap().values().map(|p| p.info.clone()).collect();
    v.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    v
}

/// Dial a cable peer by id, looking it up at call time (survives replugging).
pub fn dialer_for(reg: &Registry, id: &str) -> Dialer {
    let (reg, id) = (reg.clone(), id.to_string());
    Arc::new(move || {
        let d = reg.lock().unwrap().get(&id).map(|p| p.dial.clone());
        Box::pin(async move {
            match d {
                Some(d) => d().await,
                None => Err(bad("cable disconnected")),
            }
        })
    })
}

async fn send_json<W: AsyncWrite + Unpin>(w: &mut W, v: &Value) -> io::Result<()> {
    let b = v.to_string().into_bytes();
    w.write_all(&(b.len() as u32).to_be_bytes()).await?;
    w.write_all(&b).await?;
    w.flush().await
}

async fn recv_json<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<Value> {
    let mut h = [0u8; 4];
    r.read_exact(&mut h).await?;
    let n = u32::from_be_bytes(h) as usize;
    if n > 64 << 10 {
        return Err(bad("control message too large"));
    }
    let mut b = vec![0u8; n];
    r.read_exact(&mut b).await?;
    serde_json::from_slice(&b).map_err(|_| bad("bad control message"))
}

fn hello_ok(v: &Value) -> bool {
    v["fp"].as_str().is_some_and(|f| f.len() == 64) && v["port"].as_u64().is_some_and(|p| p > 0 && p < 65536)
}

// ---------------------------------------------------------------- usbmux client

/// Apple Mobile Device Service listens here on Windows. FERRY_USBMUXD overrides (tests).
fn muxd_addr() -> String {
    std::env::var("FERRY_USBMUXD").unwrap_or_else(|_| "127.0.0.1:27015".into())
}

fn mux_dict(kind: &str) -> plist::Dictionary {
    let mut d = plist::Dictionary::new();
    d.insert("MessageType".into(), kind.into());
    d.insert("ClientVersionString".into(), "ferry".into());
    d.insert("ProgName".into(), "ferry".into());
    d.insert("kLibUSBMuxVersion".into(), plist::Value::Integer(3u64.into()));
    d
}

async fn mux_send(s: &mut TcpStream, tag: u32, d: plist::Dictionary) -> io::Result<()> {
    let mut body = Vec::new();
    plist::Value::Dictionary(d).to_writer_xml(&mut body).map_err(|e| bad(e.to_string()))?;
    let mut m = Vec::with_capacity(16 + body.len());
    m.extend_from_slice(&((16 + body.len()) as u32).to_le_bytes());
    m.extend_from_slice(&1u32.to_le_bytes()); // protocol version 1
    m.extend_from_slice(&8u32.to_le_bytes()); // plist message
    m.extend_from_slice(&tag.to_le_bytes());
    m.extend_from_slice(&body);
    s.write_all(&m).await
}

async fn mux_recv(s: &mut TcpStream) -> io::Result<plist::Dictionary> {
    let mut h = [0u8; 16];
    s.read_exact(&mut h).await?;
    let n = u32::from_le_bytes(h[..4].try_into().unwrap()) as usize;
    if !(16..=1 << 20).contains(&n) {
        return Err(bad("bad usbmux frame"));
    }
    let mut b = vec![0u8; n - 16];
    s.read_exact(&mut b).await?;
    plist::Value::from_reader(std::io::Cursor::new(b)).map_err(|e| bad(e.to_string()))?
        .into_dictionary().ok_or_else(|| bad("bad usbmux message"))
}

fn uint(d: &plist::Dictionary, k: &str) -> Option<u64> {
    d.get(k).and_then(|v| v.as_unsigned_integer())
}

/// A TCP connection to `port` on the iPad, through the cable.
pub async fn mux_connect(dev: u64, port: u16) -> io::Result<TcpStream> {
    let mut s = TcpStream::connect(muxd_addr()).await?;
    let mut d = mux_dict("Connect");
    d.insert("DeviceID".into(), plist::Value::Integer(dev.into()));
    // usbmuxd wants the port in network byte order inside the integer.
    d.insert("PortNumber".into(), plist::Value::Integer((port.swap_bytes() as u64).into()));
    mux_send(&mut s, 1, d).await?;
    let r = tokio::time::timeout(Duration::from_secs(5), mux_recv(&mut s)).await.map_err(|_| bad("usbmux timeout"))??;
    match uint(&r, "Number") {
        Some(0) => {
            let _ = s.set_nodelay(true);
            Ok(s)
        }
        n => Err(bad(format!("usbmux refused the connection ({})", n.map_or("?".into(), |n| n.to_string())))),
    }
}

// ---------------------------------------------------------------- computer side

/// Watch usbmuxd for iPads on a cable; keep a control connection to each one's hub.
pub fn start_host(me: Me, adopt: Adopt, reg: Registry, changed: OnChange, log: Log) {
    tokio::spawn(async move {
        let mut warned = false;
        loop {
            match watch(&me, &adopt, &reg, &changed, &log).await {
                Ok(()) => {}
                Err(e) if !warned => {
                    log(format!("usb: Apple Mobile Device service not reachable ({e}); cable mode off until it is"));
                    warned = true;
                }
                Err(_) => {}
            }
            tokio::time::sleep(Duration::from_secs(3)).await;
        }
    });
}

async fn watch(me: &Me, adopt: &Adopt, reg: &Registry, changed: &OnChange, log: &Log) -> io::Result<()> {
    let mut s = TcpStream::connect(muxd_addr()).await?;
    mux_send(&mut s, 1, mux_dict("Listen")).await?;
    let r = mux_recv(&mut s).await?;
    if uint(&r, "Number") != Some(0) {
        return Err(bad("usbmux refused Listen"));
    }
    log("usb: watching for cables".into());
    let mut tasks: HashMap<u64, tokio::task::JoinHandle<()>> = HashMap::new();
    let result = loop {
        let m = match mux_recv(&mut s).await {
            Ok(m) => m,
            Err(e) => break Err(e),
        };
        let kind = m.get("MessageType").and_then(|v| v.as_string()).unwrap_or("");
        let dev = uint(&m, "DeviceID").unwrap_or(0);
        match kind {
            "Attached" => {
                let props = m.get("Properties").and_then(|v| v.as_dictionary());
                let usb = props.and_then(|p| p.get("ConnectionType")).and_then(|v| v.as_string()) == Some("USB");
                if !usb || tasks.contains_key(&dev) {
                    continue;
                }
                let serial = props.and_then(|p| p.get("SerialNumber")).and_then(|v| v.as_string()).unwrap_or("device").to_string();
                log(format!("usb: device {dev} attached ({serial})"));
                let (me, adopt, reg, changed, log) = (me.clone(), adopt.clone(), reg.clone(), changed.clone(), log.clone());
                tasks.insert(dev, tokio::spawn(async move {
                    // Retry: Ferry may not be open on the iPad yet.
                    loop {
                        if let Err(e) = host_session(dev, &me, &adopt, &reg, &changed, &log).await {
                            if std::env::var_os("FERRY_DEBUG").is_some() {
                                eprintln!("usb host session: {e}");
                            }
                        }
                        tokio::time::sleep(Duration::from_secs(2)).await;
                    }
                }));
            }
            "Detached" => {
                if let Some(t) = tasks.remove(&dev) {
                    t.abort();
                    let before = reg.lock().unwrap().len();
                    reg.lock().unwrap().retain(|_, p| p.info["dev"].as_u64() != Some(dev));
                    if reg.lock().unwrap().len() != before {
                        changed();
                    }
                    log(format!("usb: device {dev} detached"));
                }
            }
            _ => {}
        }
    };
    for (_, t) in tasks {
        t.abort();
    }
    reg.lock().unwrap().clear();
    changed();
    result
}

async fn host_session(dev: u64, me: &Me, adopt: &Adopt, reg: &Registry, changed: &OnChange, log: &Log) -> io::Result<()> {
    let mut c = mux_connect(dev, HUB_PORT).await?;
    c.write_all(CTL).await?;
    send_json(&mut c, &me()).await?;
    let peer = tokio::time::timeout(Duration::from_secs(5), recv_json(&mut c)).await.map_err(|_| bad("hub hello timeout"))??;
    if !hello_ok(&peer) {
        return Err(bad("bad hub hello"));
    }
    let fp = peer["fp"].as_str().unwrap().to_string();
    let id = format!("usb-{}", &fp[..16]);
    let port = peer["port"].as_u64().unwrap() as u16;
    let info = json!({"id": id, "name": peer["name"], "kind": peer["kind"], "fp": fp, "addr": "usb", "port": 1, "usb": true, "dev": dev});
    let dial: Dialer = Arc::new(move || Box::pin(mux_connect(dev, port)));
    reg.lock().unwrap().insert(id.clone(), UsbPeer { info, dial });
    changed();
    log(format!("usb: linked with \"{}\" over the cable (device {dev}, its port {port})", peer["name"].as_str().unwrap_or("?")));
    let (mut rd, _wr) = c.into_split();
    let r = loop {
        let m = match recv_json(&mut rd).await {
            Ok(m) => m,
            Err(e) => break Err(e),
        };
        // The iPad wants to send: open a tunnel back to its hub, then serve it here.
        if let Some(t) = m["open"].as_str().and_then(|h| unhex16(h)) {
            let adopt = adopt.clone();
            tokio::spawn(async move {
                if let Ok(mut s) = mux_connect(dev, HUB_PORT).await {
                    if s.write_all(TUN).await.is_ok() && s.write_all(&t).await.is_ok() {
                        adopt(s);
                    }
                }
            });
        }
    };
    if reg.lock().unwrap().remove(&id).is_some() {
        changed();
    }
    log(format!("usb: link to device {dev} closed"));
    r
}

fn unhex16(h: &str) -> Option<[u8; 16]> {
    if h.len() != 32 {
        return None;
    }
    let mut o = [0u8; 16];
    for i in 0..16 {
        o[i] = u8::from_str_radix(&h[2 * i..2 * i + 2], 16).ok()?;
    }
    Some(o)
}

// ---------------------------------------------------------------- iPad side

type Pending = Arc<Mutex<HashMap<[u8; 16], tokio::sync::oneshot::Sender<TcpStream>>>>;

/// The hub: loopback only, so it is reachable through the cable, not from the Wi-Fi.
/// FERRY_HUB_BIND overrides the address (lab tests run the "cable" over a network link).
pub fn start_hub(me: Me, reg: Registry, changed: OnChange, log: Log) -> io::Result<()> {
    let bind = std::env::var("FERRY_HUB_BIND").unwrap_or_else(|_| "127.0.0.1".into());
    let std = std::net::TcpListener::bind((bind.as_str(), HUB_PORT))?;
    std.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(std)?;
    let pending: Pending = Default::default();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = listener.accept().await else { continue };
            let _ = s.set_nodelay(true);
            let (me, reg, changed, log, pending) = (me.clone(), reg.clone(), changed.clone(), log.clone(), pending.clone());
            tokio::spawn(async move {
                let mut magic = [0u8; 8];
                if tokio::time::timeout(Duration::from_secs(5), s.read_exact(&mut magic)).await.is_err() {
                    return;
                }
                if &magic == TUN {
                    let mut id = [0u8; 16];
                    if s.read_exact(&mut id).await.is_ok() {
                        if let Some(tx) = pending.lock().unwrap().remove(&id) {
                            let _ = tx.send(s);
                        }
                    }
                } else if &magic == CTL {
                    if let Err(e) = hub_session(s, &me, &reg, &changed, &log, pending).await {
                        if std::env::var_os("FERRY_DEBUG").is_some() {
                            eprintln!("usb hub session: {e}");
                        }
                    }
                }
            });
        }
    });
    Ok(())
}

async fn hub_session(mut c: TcpStream, me: &Me, reg: &Registry, changed: &OnChange, log: &Log, pending: Pending) -> io::Result<()> {
    let peer = tokio::time::timeout(Duration::from_secs(5), recv_json(&mut c)).await.map_err(|_| bad("host hello timeout"))??;
    send_json(&mut c, &me()).await?;
    if !hello_ok(&peer) {
        return Err(bad("bad host hello"));
    }
    let fp = peer["fp"].as_str().unwrap().to_string();
    let id = format!("usb-{}", &fp[..16]);
    let (mut rd, mut wr) = c.into_split();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<[u8; 16]>();
    let writer = tokio::spawn(async move {
        while let Some(t) = rx.recv().await {
            let h: String = t.iter().map(|b| format!("{b:02x}")).collect();
            if send_json(&mut wr, &json!({"open": h})).await.is_err() {
                break;
            }
        }
    });
    let dial: Dialer = Arc::new(move || {
        let (tx, pending) = (tx.clone(), pending.clone());
        Box::pin(async move {
            let mut t = [0u8; 16];
            ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut t).map_err(|_| bad("rng"))?;
            let (otx, orx) = tokio::sync::oneshot::channel();
            pending.lock().unwrap().insert(t, otx);
            tx.send(t).map_err(|_| bad("cable disconnected"))?;
            match tokio::time::timeout(Duration::from_secs(5), orx).await {
                Ok(Ok(s)) => Ok(s),
                _ => {
                    pending.lock().unwrap().remove(&t);
                    Err(bad("cable tunnel timeout"))
                }
            }
        })
    });
    let info = json!({"id": id, "name": peer["name"], "kind": peer["kind"], "fp": fp, "addr": "usb", "port": 1, "usb": true});
    reg.lock().unwrap().insert(id.clone(), UsbPeer { info, dial });
    changed();
    log(format!("usb: linked with \"{}\" over the cable", peer["name"].as_str().unwrap_or("?")));
    // The control connection only carries our requests; wait for it to close.
    let mut b = [0u8; 256];
    loop {
        match rd.read(&mut b).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    writer.abort();
    if reg.lock().unwrap().remove(&id).is_some() {
        changed();
    }
    log("usb: cable link closed".into());
    Ok(())
}
