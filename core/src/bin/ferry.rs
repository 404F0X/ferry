//! Ferry CLI (lab tests and power use): invite / receive / send.
use ferry_core::{net, proto, quic, recv, send};
use proto::bad;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

fn usage() -> ! {
    eprintln!("usage:
  ferry5 invite  --cert cert.pem --out invite.json
  ferry5 receive --cert cert.pem --key key.pem --invite invite.json --out inbox
                 [--bind 0.0.0.0] [--port 7945] [--quota-gib 64] [--verify-disk] [--once] [--mptcp]
  ferry5 send    --invite invite.json --host IP [--port 7945] [--lanes auto|1..16]
                 [--transport auto|quic|tcp|hybrid] [--compress auto|off|1..19]
                 [--cc auto|bbr|cubic|system] [--quic-cc auto|ferry1|bbr|cubic] [--sparse-ack]
                 [--mptcp] [--no-endgame] [--trace] [--patience-s 300] FILE");
    std::process::exit(2)
}

struct Args(Vec<String>);
impl Args {
    fn val(&self, k: &str) -> Option<String> {
        self.0.iter().position(|a| a == k).and_then(|i| self.0.get(i + 1).cloned())
    }
    fn need(&self, k: &str) -> String {
        self.val(k).unwrap_or_else(|| usage())
    }
    fn flag(&self, k: &str) -> bool {
        self.0.iter().any(|a| a == k)
    }
}

fn unhex(s: &str) -> io::Result<[u8; 32]> {
    if s.len() != 64 {
        return Err(bad("bad hex"));
    }
    let mut o = [0u8; 32];
    for i in 0..32 {
        o[i] = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| bad("bad hex"))?;
    }
    Ok(o)
}

fn load_invite(p: &str) -> io::Result<([u8; 32], [u8; 32])> {
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(p)?).map_err(|e| bad(e.to_string()))?;
    let o = v.as_object().ok_or_else(|| bad("invite"))?;
    if o.len() != 3 || o.get("v").and_then(|x| x.as_u64()) != Some(1) {
        return Err(bad("invalid invite file"));
    }
    let g = |k: &str| o.get(k).and_then(|x| x.as_str()).ok_or_else(|| bad("invalid invite file")).and_then(unhex);
    Ok((g("cert_sha256")?, g("token")?))
}

fn net_opts(a: &Args, sender: bool) -> net::NetOpts {
    let cc = match a.val("--cc").as_deref() {
        Some("system") => None,
        Some(x) => Some(x.to_string()),
        None if sender => Some("auto".into()),
        None => None,
    };
    net::NetOpts { cc, mptcp: a.flag("--mptcp") }
}

fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = argv.first().cloned() else { usage() };
    let a = Args(argv[1..].to_vec());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().unwrap();
    let r: io::Result<()> = rt.block_on(async {
        match cmd.as_str() {
            "invite" => {
                use std::io::Write;
                let cert = net::load_cert(&PathBuf::from(a.need("--cert")))?;
                let mut tok = [0u8; 32];
                ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut tok).map_err(|_| bad("rng"))?;
                let rec = serde_json::json!({"v":1,"cert_sha256":send::hex(&net::sha256(cert.as_ref())),"token":send::hex(&tok)});
                let mut f = ferry_core::plat::private_file(std::fs::OpenOptions::new().write(true).create_new(true)).open(a.need("--out"))?;
                f.write_all(rec.to_string().as_bytes())
            }
            "receive" => {
                let (pin, token) = load_invite(&a.need("--invite"))?;
                let cert = PathBuf::from(a.need("--cert"));
                if !proto::ct_eq(&net::sha256(net::load_cert(&cert)?.as_ref()), &pin) {
                    return Err(bad("invite does not match certificate"));
                }
                let tls = net::server_config(&cert, &PathBuf::from(a.need("--key")))?;
                let bind: std::net::IpAddr = a.val("--bind").unwrap_or("127.0.0.1".into()).parse().map_err(|_| bad("bind"))?;
                if !bind.is_unspecified() && !proto::lan_ok(bind) {
                    return Err(bad("bind to a LAN address"));
                }
                let port: u16 = a.val("--port").unwrap_or("7945".into()).parse().map_err(|_| bad("port"))?;
                let quota: u64 = a.val("--quota-gib").unwrap_or("64".into()).parse().map_err(|_| bad("quota"))?;
                let inbox = PathBuf::from(a.need("--out"));
                std::fs::create_dir_all(&inbox)?;
                let srv = recv::start((bind, port).into(), tls, recv::Opts {
                    inbox, quota: quota << 30, verify_disk: a.flag("--verify-disk"),
                    once: a.flag("--once"), net: net_opts(&a, false),
                    secret: blake3::derive_key("Ferry5 cli secret v1", &token), offers: None, out_dir: None,
                }).await?;
                // The invitation is a standing "accept anything" batch (CLI / lab mode).
                srv.add_token(token, recv::Batch::new(0, vec![], None, serde_json::Value::Null));
                println!("Ferry receiver on {} (tcp+quic)", srv.local);
                if a.flag("--once") {
                    srv.wait_exit().await;
                    tokio::time::sleep(Duration::from_millis(150)).await;
                } else {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }
            "send" => {
                let (pin, token) = load_invite(&a.need("--invite"))?;
                let host: std::net::IpAddr = a.need("--host").parse().map_err(|_| bad("host must be an IP"))?;
                if !proto::lan_ok(host) {
                    return Err(bad("LAN addresses only"));
                }
                let port: u16 = a.val("--port").unwrap_or("7945".into()).parse().map_err(|_| bad("port"))?;
                let mut net = net_opts(&a, true);
                // --cc auto: BBR if this host lets us choose it, else the system default.
                let bbr = net.cc.as_deref() == Some("auto") && net::cc_available("bbr");
                if net.cc.as_deref() == Some("auto") {
                    net.cc = if bbr { Some("bbr".into()) } else { None };
                }
                let lanes_arg = a.val("--lanes").unwrap_or("auto".into());
                let auto = lanes_arg == "auto";
                // Loss-based CUBIC collapses on lossy links; parallel flows are the only remedy
                // when the host will not let us pick the controller.
                let lanes: u16 = if auto { if net.cc.as_deref() == Some("bbr") { 1 } else { 6 } }
                    else { lanes_arg.parse().map_err(|_| bad("lanes"))? };
                if !(1..=16).contains(&lanes) {
                    return Err(bad("lanes must be 1..16 or auto"));
                }
                let patience: u64 = a.val("--patience-s").unwrap_or("300".into()).parse().map_err(|_| bad("patience"))?;
                let src = PathBuf::from(a.0.last().cloned().unwrap_or_else(|| usage()));
                let ccfg = net::client_config(pin)?;
                let transport = match a.val("--transport").as_deref() {
                    None | Some("auto") => send::Transport::Auto,
                    Some("quic") => send::Transport::Quic,
                    Some("tcp") => send::Transport::Tcp,
                    Some("hybrid") => send::Transport::Hybrid,
                    _ => return Err(bad("transport")),
                };
                let compress = match a.val("--compress").as_deref() {
                    None | Some("auto") => None,
                    Some("off") => Some(0),
                    Some(x) => Some(x.parse::<i32>().ok().filter(|l| (1..=19).contains(l)).ok_or_else(|| bad("compress"))?),
                };
                let tune = quic::Tune { cc: quic::Cc::parse(a.val("--quic-cc").as_deref()), sparse_ack: a.flag("--sparse-ack") };
                let quic = if transport == send::Transport::Tcp { None } else {
                    let bind: std::net::SocketAddr = if host.is_ipv6() { "[::]:0".parse().unwrap() } else { "0.0.0.0:0".parse().unwrap() };
                    Some((quic::endpoint(bind, None, &token)?, quic::client_config_tuned(ccfg.clone(), tune)?))
                };
                let out = send::run(src, ccfg, quic, send::Opts {
                    addr: (host, port).into(), token, lanes, lanes_max: 8, auto, patience: Duration::from_secs(patience),
                    net, endgame: !a.flag("--no-endgame"), transport, compress, progress: None, cancel: None, dial: None, bond: None, bond_tcp: 0,
                    quic_cc: tune.cc.label(),
                    trace: a.flag("--trace").then(|| std::sync::Arc::new(|l: String| eprintln!("{l}")) as std::sync::Arc<dyn Fn(String) + Send + Sync>),
                }).await?;
                println!("{out}");
                Ok(())
            }
            _ => usage(),
        }
    });
    if let Err(e) = r {
        eprintln!("Ferry/5: {e}");
        std::process::exit(1);
    }
}
