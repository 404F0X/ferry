//! Sender: TCP lanes or QUIC chunk-streams pull work from one queue. A lane that dies hands its chunks back;
//! an idle lane near the end re-sends a straggler instead of waiting for it.
use crate::net::{self, NetOpts};
use crate::proto::*;
use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io;
use std::net::SocketAddr;
use crate::plat;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::Notify;

type Tls = tokio_rustls::client::TlsStream<tokio::net::TcpStream>;

pub struct Opts {
    pub addr: SocketAddr,
    pub token: [u8; 32],
    pub lanes: u16,
    pub lanes_max: u16,
    pub auto: bool,
    pub patience: Duration,
    pub net: NetOpts,
    pub endgame: bool,
    pub transport: Transport,
    /// None = adaptive; Some(0) = off; Some(level) = fixed zstd level.
    pub compress: Option<i32>,
    /// Raw bytes the receiver has confirmed, for progress display.
    pub progress: Option<Arc<AtomicU64>>,
    pub cancel: Option<Arc<Cancel>>,
    /// Open the byte pipe some other way (cable tunnel). Lanes 0..lanes use it.
    pub dial: Option<crate::usb::Dialer>,
    /// Bonding: with `dial`, also send over Wi-Fi to this address, pulling chunks from the same
    /// queue, so the two links add up. QUIC there, or `bond_tcp` TCP lanes if non-zero.
    pub bond: Option<SocketAddr>,
    pub bond_tcp: u16,
    /// Called once a second with a one-line snapshot of the transfer (diagnostics log).
    pub trace: Option<Arc<dyn Fn(String) + Send + Sync>>,
    /// Congestion controller name for results ("ferrycc2", "bbr", ...); QUIC only.
    pub quic_cc: &'static str,
}

/// Abort a transfer from another task (user pressed "cancel").
#[derive(Default)]
pub struct Cancel {
    flag: AtomicBool,
    note: Notify,
}

impl Cancel {
    pub fn fire(&self) {
        self.flag.store(true, Relaxed);
        self.note.notify_waiters();
    }
    pub fn is_set(&self) -> bool {
        self.flag.load(Relaxed)
    }
    pub async fn wait(&self) {
        loop {
            let n = self.note.notified();
            tokio::pin!(n);
            n.as_mut().enable();
            if self.is_set() {
                return;
            }
            n.await;
        }
    }
}

#[derive(Clone, Copy, PartialEq, Debug, Default)]
pub enum Transport {
    #[default]
    Auto,
    Quic,
    Tcp,
    /// QUIC streams and TCP lanes at once, pulling from the same queue.
    Hybrid,
}

/// Lane id of the QUIC connection; TCP lanes are 0..16.
const QUIC_LANE: u16 = 64;

struct Flight {
    lane: u16,
    sent: Instant,
    dup: bool,
}

#[derive(Default, Clone)]
pub struct Stats {
    pub data_bytes: u64,
    pub dup_bytes: u64,
    pub resent_chunks: u64,
    pub reconnects: u64,
    pub reused_chunks: u32,
    pub repair_chunks: u64,
    pub first_data_s: f64,
    pub wire_bytes: u64,
    pub zstd_chunks: u64,
}

struct Sched {
    queue: VecDeque<u32>,
    inflight: HashMap<u32, Flight>,
    acked: Vec<bool>,
    nacked: u32,
    /// Raw bytes acknowledged in this run (for the per-second rate; never decreases).
    acked_bytes: u64,
    /// The same, by link: [primary (cable or only path), bonded Wi-Fi].
    acked_link: [u64; 2],
    hashes: Vec<Option<[u8; 32]>>,
    incarnation: Option<[u8; 16]>,
    fin_lane: Option<u16>,
    done: Option<[u8; 32]>,
    fatal: Option<String>,
    ack_ewma: f64,
    last_progress: Instant,
    stats: Stats,
    cc: String,
    quic: Option<serde_json::Value>,
}

struct Shared {
    s: Mutex<Sched>,
    note: Notify,
    file: Arc<File>,
    path: PathBuf,
    stamp: plat::Stamp,
    desc: Desc,
    job: [u8; 32],
    n: u32,
    tls: Arc<rustls::ClientConfig>,
    opts: Opts,
    started: Instant,
    socks: Mutex<HashMap<u16, socket2::Socket>>,
    end: Notify,
    // adaptive compression
    level_idx: AtomicUsize,
    /// Chunks in a row the zstd probe found incompressible (photos, video, archives).
    raw_streak: AtomicU32,
    t_enc_ns: AtomicU64,
    t_send_ns: AtomicU64,
    cpu: tokio::sync::Semaphore,
    // QUIC
    quic: Option<(quinn::Endpoint, quinn::ClientConfig)>,
    pre: Mutex<Option<quinn::Connection>>,
    use_quic: AtomicBool,
    /// The live QUIC connection, for the per-second trace.
    conn: Mutex<Option<quinn::Connection>>,
}

/// One chunk ready for the wire.
struct Encoded {
    i: u32,
    dup: bool,
    hash: [u8; 32],
    codec: u8,
    wire: Vec<u8>,
    raw_len: usize,
}

/// Unregisters a lane's socket from the monitor when the session ends.
struct Registered<'a>(&'a Shared, u16);
impl Drop for Registered<'_> {
    fn drop(&mut self) {
        self.0.socks.lock().unwrap().remove(&self.1);
    }
}

enum Act {
    Pick(u32, bool),
    Fin([u8; 32]),
    Wait,
    Done,
    Fatal(String),
}

fn stamp_of(m: &std::fs::Metadata) -> plat::Stamp {
    plat::stamp(m)
}

impl Shared {
    /// 0 = the primary link (cable, or the only path), 1 = the bonded Wi-Fi link.
    fn link(&self, lane: u16) -> usize {
        let wifi = self.opts.bond.is_some() && (lane >= QUIC_LANE || lane >= self.opts.lanes);
        wifi as usize
    }

    fn quic_addr(&self) -> SocketAddr {
        self.opts.bond.unwrap_or(self.opts.addr)
    }

    fn report(&self, nacked: u32) {
        if let Some(p) = &self.opts.progress {
            p.store((nacked as u64 * CHUNK as u64).min(self.desc.size), Relaxed);
        }
    }

    fn act(&self, lane: u16, allow_fin: bool) -> Act {
        if self.opts.cancel.as_ref().is_some_and(|c| c.is_set()) {
            return Act::Fatal("canceled".into());
        }
        let mut s = self.s.lock().unwrap();
        if let Some(e) = &s.fatal {
            return Act::Fatal(e.clone());
        }
        if s.done.is_some() {
            return Act::Done;
        }
        if s.incarnation.is_none() {
            return Act::Wait;
        }
        while let Some(i) = s.queue.pop_front() {
            if s.acked[i as usize] {
                continue;
            }
            s.inflight.insert(i, Flight { lane, sent: Instant::now(), dup: false });
            return Act::Pick(i, false);
        }
        if s.nacked == self.n {
            if allow_fin && s.fin_lane.is_none() {
                s.fin_lane = Some(lane);
                let hashes: Vec<[u8; 32]> = s.hashes.iter().map(|h| h.expect("hash known")).collect();
                return Act::Fin(root(&self.job, &hashes));
            }
            return Act::Wait;
        }
        if self.opts.endgame {
            // Endgame: a chunk stuck on another lane well past the normal ACK latency.
            let limit = Duration::from_secs_f64((s.ack_ewma * 3.0).max(0.25));
            // Bonded: only across links (the fast link finishes the slow one's tail); lanes of
            // one link share its bottleneck, so a copy there only competes with the original.
            let bonded = self.opts.bond.is_some();
            let pick = s.inflight.iter()
                .filter(|(_, f)| f.lane != lane && (!bonded || self.link(f.lane) != self.link(lane)))
                .filter(|(_, f)| !f.dup && f.sent.elapsed() > limit)
                .min_by_key(|(_, f)| f.sent).map(|(i, _)| *i);
            if let Some(i) = pick {
                s.inflight.get_mut(&i).unwrap().dup = true;
                return Act::Pick(i, true);
            }
        }
        Act::Wait
    }

    fn ack(&self, i: u32) -> io::Result<()> {
        if i >= self.n {
            return Err(bad("ACK out of range"));
        }
        let mut s = self.s.lock().unwrap();
        if !s.acked[i as usize] {
            s.acked[i as usize] = true;
            s.nacked += 1;
            s.acked_bytes += self.desc.len_of(i) as u64;
            s.last_progress = Instant::now();
            if let Some(f) = s.inflight.remove(&i) {
                s.acked_link[self.link(f.lane)] += self.desc.len_of(i) as u64;
                let t = f.sent.elapsed().as_secs_f64();
                s.ack_ewma = if s.ack_ewma == 0.0 { t } else { s.ack_ewma * 0.9 + t * 0.1 };
            }
        }
        self.report(s.nacked);
        drop(s);
        self.note.notify_waiters();
        Ok(())
    }

    fn lane_failed(&self, lane: u16) {
        let mut s = self.s.lock().unwrap();
        let mut back: Vec<u32> = s.inflight.iter().filter(|(_, f)| f.lane == lane).map(|(i, _)| *i).collect();
        back.sort_unstable();
        for i in back.iter().rev() {
            s.inflight.remove(i);
            s.queue.push_front(*i);
        }
        s.stats.resent_chunks += back.len() as u64;
        if s.fin_lane == Some(lane) {
            s.fin_lane = None;
        }
        drop(s);
        self.note.notify_waiters();
    }

    fn fail(&self, e: String) {
        let mut s = self.s.lock().unwrap();
        if s.fatal.is_none() && s.done.is_none() {
            s.fatal = Some(e);
        }
        drop(s);
        self.note.notify_waiters();
        self.end.notify_waiters();
    }

    fn finished(&self) -> bool {
        let s = self.s.lock().unwrap();
        s.done.is_some() || s.fatal.is_some()
    }

    fn unchanged(&self) -> io::Result<()> {
        let a = stamp_of(&self.file.metadata()?);
        let b = stamp_of(&std::fs::symlink_metadata(&self.path)?);
        if a != self.stamp || b != self.stamp {
            return Err(bad("source changed during transfer"));
        }
        Ok(())
    }

    fn read_chunk(&self, i: u32) -> io::Result<(Vec<u8>, [u8; 32])> {
        let n = self.desc.len_of(i);
        let mut buf = take_buf(n);
        plat::read_exact_at(&self.file, &mut buf, i as u64 * CHUNK as u64).map_err(|_| bad("source truncated"))?;
        let h = *blake3::hash(&buf).as_bytes();
        Ok((buf, h))
    }

    fn level(&self) -> i32 {
        match self.opts.compress {
            Some(l) => l,
            None => LEVELS[self.level_idx.load(Relaxed)],
        }
    }

    /// Blocking: read, hash the raw bytes, then maybe compress.
    fn encode_chunk(&self, i: u32, dup: bool) -> io::Result<Encoded> {
        let t = Instant::now();
        let (raw, hash) = self.read_chunk(i)?;
        let raw_len = raw.len();
        let mut out = take_buf(0);
        // After 8 incompressible chunks in a row, probe only every 16th: a photo or video
        // library costs no CPU for compression attempts, and a change of content is still seen.
        let level = self.level();
        let skip = level > 0 && self.raw_streak.load(Relaxed) >= 8 && i % 16 != 0;
        let codec = if skip { RAW } else { encode(&raw, level, &mut out) };
        if !skip && level > 0 {
            if codec == RAW { self.raw_streak.fetch_add(1, Relaxed); } else { self.raw_streak.store(0, Relaxed); }
        }
        let wire = if codec == RAW { give_buf(out); raw } else { give_buf(raw); out };
        self.t_enc_ns.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        Ok(Encoded { i, dup, hash, codec, wire, raw_len })
    }

    /// Records the hash, skips chunks already acknowledged. Returns false to skip.
    fn admit(&self, e: &Encoded) -> io::Result<bool> {
        let mut s = self.s.lock().unwrap();
        match s.hashes[e.i as usize] {
            Some(k) if k != e.hash => {
                drop(s);
                self.fail("source changed during transfer".into());
                return Err(bad("source changed"));
            }
            _ => s.hashes[e.i as usize] = Some(e.hash),
        }
        if s.acked[e.i as usize] {
            return Ok(false);
        }
        if s.stats.first_data_s == 0.0 {
            s.stats.first_data_s = self.started.elapsed().as_secs_f64();
        }
        if e.dup { s.stats.dup_bytes += e.raw_len as u64 } else { s.stats.data_bytes += e.raw_len as u64 }
        s.stats.wire_bytes += e.wire.len() as u64;
        if e.codec != RAW {
            s.stats.zstd_chunks += 1;
        }
        Ok(true)
    }

    fn hello(&self, lane: u16) -> Vec<u8> {
        let mut hello = Vec::new();
        hello.extend_from_slice(MAGIC);
        hello.extend_from_slice(&self.opts.token);
        hello.push(1);
        hello.extend_from_slice(&lane.to_be_bytes());
        hello.extend_from_slice(&self.desc.encode());
        frame(HELLO, &hello)
    }

    /// Hash chunks of the source in parallel (resume checks, completed-job checks).
    fn hash_many(&self, idx: &[u32]) -> io::Result<Vec<[u8; 32]>> {
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).min(8);
        let out: Vec<Mutex<Vec<(usize, io::Result<[u8; 32]>)>>> = (0..threads).map(|_| Mutex::new(vec![])).collect();
        std::thread::scope(|sc| {
            for t in 0..threads {
                let out = &out;
                sc.spawn(move || {
                    let mut k = t;
                    while k < idx.len() {
                        let r = self.read_chunk(idx[k]).map(|(b, h)| { give_buf(b); h });
                        out[t].lock().unwrap().push((k, r));
                        k += threads;
                    }
                });
            }
        });
        let mut res = vec![[0u8; 32]; idx.len()];
        for o in out {
            for (k, r) in o.into_inner().unwrap() {
                res[k] = r?;
            }
        }
        Ok(res)
    }

    /// Reconcile with what this receiver incarnation already holds.
    fn apply_state(&self, b: &[u8]) -> io::Result<()> {
        if b.len() < 17 {
            return Err(bad("short STATE"));
        }
        let inc: [u8; 16] = b[1..17].try_into().unwrap();
        if b[0] == 1 {
            if b.len() != 49 {
                return Err(bad("bad STATE"));
            }
            let theirs: [u8; 32] = b[17..49].try_into().unwrap();
            let idx: Vec<u32> = (0..self.n).collect();
            let all = self.hash_many(&idx)?;
            let mine = root(&self.job, &all);
            self.unchanged()?;
            let mut s = self.s.lock().unwrap();
            if !ct_eq(&mine, &theirs) {
                s.fatal = Some("receiver completed different content".into());
            } else {
                s.done = Some(mine);
            }
            drop(s);
            self.note.notify_waiters();
            self.end.notify_waiters();
            return Ok(());
        }
        if b.len() < 21 {
            return Err(bad("bad STATE"));
        }
        let cnt = u32::from_be_bytes(b[17..21].try_into().unwrap()) as usize;
        if b.len() != 21 + cnt * 36 {
            return Err(bad("bad STATE length"));
        }
        let mut held = Vec::with_capacity(cnt);
        for r in b[21..].chunks_exact(36) {
            let i = u32::from_be_bytes(r[..4].try_into().unwrap());
            if i >= self.n {
                return Err(bad("STATE index"));
            }
            held.push((i, <[u8; 32]>::try_from(&r[4..]).unwrap()));
        }
        // Chunks whose hash we do not know yet must be hashed from the source.
        let unknown: Vec<u32> = {
            let s = self.s.lock().unwrap();
            if s.incarnation == Some(inc) {
                // Same receiver process, a lane merely reconnected: just learn what arrived.
                drop(s);
                let mut s = self.s.lock().unwrap();
                let mut got = 0;
                for (i, h) in &held {
                    if !s.acked[*i as usize] && s.hashes[*i as usize] == Some(*h) {
                        s.acked[*i as usize] = true;
                        s.nacked += 1;
                        s.acked_bytes += self.desc.len_of(*i) as u64;
                        s.inflight.remove(i);
                        got += 1;
                    }
                }
                self.report(s.nacked);
                drop(s);
                if got > 0 {
                    self.note.notify_waiters();
                }
                return Ok(());
            }
            held.iter().filter(|(i, _)| s.hashes[*i as usize].is_none()).map(|(i, _)| *i).collect()
        };
        let computed = self.hash_many(&unknown)?;
        let mut s = self.s.lock().unwrap();
        if s.incarnation == Some(inc) {
            return Ok(()); // another lane already reconciled this incarnation
        }
        for (i, h) in unknown.iter().zip(computed) {
            s.hashes[*i as usize] = Some(h);
        }
        let first = s.incarnation.is_none();
        let n = self.n as usize;
        s.acked = vec![false; n];
        s.nacked = 0;
        let mut reused = 0;
        for (i, h) in &held {
            if s.hashes[*i as usize] == Some(*h) && !s.acked[*i as usize] {
                s.acked[*i as usize] = true;
                s.nacked += 1;
                reused += 1;
            }
        }
        if first {
            s.stats.reused_chunks = reused;
        }
        s.queue = (0..self.n).filter(|&i| !s.acked[i as usize]).collect();
        s.inflight.clear();
        s.fin_lane = None;
        s.incarnation = Some(inc);
        s.last_progress = Instant::now();
        self.report(s.nacked);
        drop(s);
        self.note.notify_waiters();
        Ok(())
    }
}

fn data_head(e: &Encoded) -> [u8; 5 + DATA_HEAD] {
    let mut hd = [0u8; 5 + DATA_HEAD];
    hd[..5].copy_from_slice(&head(DATA, DATA_HEAD + e.wire.len()));
    hd[5..9].copy_from_slice(&e.i.to_be_bytes());
    hd[9..41].copy_from_slice(&e.hash);
    hd[41] = e.codec;
    hd
}

async fn handshake<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(sh: &Arc<Shared>, lane: u16, rd: &mut R, wr: &mut W) -> io::Result<()> {
    wr.write_all(&sh.hello(lane)).await?;
    wr.flush().await?;
    let (t, n) = tokio::time::timeout(Duration::from_secs(20), read_head(rd)).await.map_err(|_| bad("STATE timeout"))??;
    let body = read_body(rd, n).await?;
    match t {
        STATE => {}
        ERR => {
            let m = String::from_utf8_lossy(&body).to_string();
            sh.fail(format!("receiver: {m}"));
            return Err(bad(m));
        }
        _ => return Err(bad("expected STATE")),
    }
    let sh2 = sh.clone();
    tokio::task::spawn_blocking(move || sh2.apply_state(&body)).await?
}

async fn session(sh: &Arc<Shared>, lane: u16) -> io::Result<()> {
    let tcp = match sh.opts.dial.as_ref().filter(|_| sh.link(lane) == 0) {
        Some(d) => {
            let t = tokio::time::timeout(Duration::from_secs(8), d()).await.map_err(|_| bad("cable dial timeout"))??;
            let _ = net::tune(&socket2::SockRef::from(&t), &sh.opts.net, true);
            t
        }
        None => net::connect(sh.quic_addr(), &sh.opts.net).await?,
    };
    let cc = net::cc_name(&tcp);
    sh.socks.lock().unwrap().insert(lane, socket2::SockRef::from(&tcp).try_clone()?);
    let _reg = Registered(sh, lane);
    let conn = tokio_rustls::TlsConnector::from(sh.tls.clone());
    let name = rustls::pki_types::ServerName::try_from("ferry-lan").unwrap();
    let tls: Tls = tokio::time::timeout(Duration::from_secs(10), conn.connect(name, tcp)).await
        .map_err(|_| bad("TLS timeout"))??;
    if tls.get_ref().1.alpn_protocol() != Some(ALPN) {
        return Err(bad("ALPN"));
    }
    sh.s.lock().unwrap().cc = cc;
    let (mut rd, mut wr) = tokio::io::split(tls);
    handshake(sh, lane, &mut rd, &mut wr).await?;
    tokio::select! {
        r = reader(sh, &mut rd) => r,
        r = writer(sh, lane, &mut wr) => r,
    }
}

async fn reader<R: AsyncRead + Unpin>(sh: &Arc<Shared>, rd: &mut R) -> io::Result<()> {
    loop {
        let (t, n) = read_head(rd).await?;
        let b = read_body(rd, n).await?;
        match t {
            ACK => {
                if b.len() < 2 || b.len() != 2 + 4 * u16::from_be_bytes([b[0], b[1]]) as usize {
                    return Err(bad("bad ACK"));
                }
                for c in b[2..].chunks_exact(4) {
                    sh.ack(u32::from_be_bytes(c.try_into().unwrap()))?;
                }
            }
            DONE => {
                let mut s = sh.s.lock().unwrap();
                let hashes: Vec<[u8; 32]> = s.hashes.iter().map(|h| h.unwrap()).collect();
                let mine = root(&sh.job, &hashes);
                if b.len() == 32 && ct_eq(&b, &mine) {
                    s.done = Some(mine);
                } else {
                    s.fatal = Some("bad completion receipt".into());
                }
                drop(s);
                sh.note.notify_waiters();
                sh.end.notify_waiters();
                return Ok(());
            }
            REPAIR => {
                let mut s = sh.s.lock().unwrap();
                for c in b.chunks_exact(4) {
                    let i = u32::from_be_bytes(c.try_into().unwrap());
                    if i < sh.n && s.acked[i as usize] {
                        s.acked[i as usize] = false;
                        s.nacked -= 1;
                        s.queue.push_back(i);
                        s.stats.repair_chunks += 1;
                    }
                }
                s.fin_lane = None;
                sh.report(s.nacked);
                drop(s);
                sh.note.notify_waiters();
            }
            ERR => {
                let m = String::from_utf8_lossy(&b).to_string();
                return Err(bad(format!("receiver: {m}")));
            }
            _ => return Err(bad("unexpected frame")),
        }
    }
}

async fn encode_async(sh: &Arc<Shared>, i: u32, dup: bool) -> io::Result<Encoded> {
    // At most one compression job per core, however many streams are open.
    let _permit = sh.cpu.acquire().await.map_err(|_| bad("closed"))?;
    let s = sh.clone();
    tokio::task::spawn_blocking(move || s.encode_chunk(i, dup)).await?
}

async fn writer<W: AsyncWrite + Unpin>(sh: &Arc<Shared>, lane: u16, wr: &mut W) -> io::Result<()> {
    type Pending = tokio::task::JoinHandle<io::Result<Encoded>>;
    let spawn = |i: u32, d: bool| { let s = sh.clone(); tokio::spawn(async move { encode_async(&s, i, d).await }) };
    let mut pending: Option<Pending> = None;
    loop {
        if pending.is_none() {
            let notified = sh.note.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            match sh.act(lane, true) {
                Act::Pick(i, d) => pending = Some(spawn(i, d)),
                Act::Fin(r) => {
                    sh.unchanged().inspect_err(|e| sh.fail(e.to_string()))?;
                    wr.write_all(&frame(FIN, &r)).await?;
                    wr.flush().await?;
                    continue;
                }
                Act::Wait => {
                    wr.flush().await?;
                    let _ = tokio::time::timeout(Duration::from_millis(50), notified).await;
                    continue;
                }
                Act::Done => return Ok(()),
                Act::Fatal(e) => return Err(bad(e)),
            }
        }
        let e = pending.take().unwrap().await??;
        // Encode the next chunk while this one is encrypted and sent.
        if let Act::Pick(j, d) = sh.act(lane, false) {
            pending = Some(spawn(j, d));
        }
        if !sh.admit(&e)? {
            give_buf(e.wire);
            continue;
        }
        let t = Instant::now();
        wr.write_all(&data_head(&e)).await?;
        wr.write_all(&e.wire).await?;
        sh.t_send_ns.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
        give_buf(e.wire);
    }
}

/// QUIC: one control stream (HELLO/STATE/ACK/FIN/DONE), one unidirectional stream per chunk.
async fn quic_session(sh: &Arc<Shared>, lane: u16) -> io::Result<()> {
    let (ep, cfg) = sh.quic.as_ref().unwrap();
    let pre = sh.pre.lock().unwrap().take();
    let conn = match pre {
        Some(c) => c,
        None => {
            let c = ep.connect_with(cfg.clone(), sh.quic_addr(), "ferry-lan").map_err(|e| bad(e.to_string()))?;
            tokio::time::timeout(Duration::from_secs(5), c).await.map_err(|_| bad("QUIC timeout"))?
                .map_err(|e| bad(e.to_string()))?
        }
    };
    *sh.conn.lock().unwrap() = Some(conn.clone());
    let (mut tx, mut rx) = conn.open_bi().await.map_err(|e| bad(e.to_string()))?;
    handshake(sh, lane, &mut rx, &mut tx).await?;
    let (ctl_tx, mut ctl_rx) = tokio::sync::mpsc::unbounded_channel::<Vec<u8>>();
    let ctl = async move {
        while let Some(f) = ctl_rx.recv().await {
            tx.write_all(&f).await?;
        }
        io::Result::Ok(())
    };
    let workers = async {
        let mut set = tokio::task::JoinSet::new();
        // Each worker holds a chunk from the shared queue. Bonded, that claim must stay near
        // what Wi-Fi moves in about a second, or the cable runs dry while Wi-Fi sits on the tail.
        let workers = if sh.opts.bond.is_some() { 16 } else { crate::quic::STREAMS };
        for _ in 0..workers {
            set.spawn(quic_worker(sh.clone(), lane, conn.clone(), ctl_tx.clone()));
        }
        while let Some(r) = set.join_next().await {
            r.map_err(|e| bad(e.to_string()))??;
        }
        io::Result::Ok(())
    };
    let r = tokio::select! {
        r = reader(sh, &mut rx) => r,
        r = workers => r,
        r = ctl => r,
    };
    // What the path looked like to QUIC: the first thing to read when a transfer is slow.
    let q = conn.stats().path;
    sh.s.lock().unwrap().quic = Some(serde_json::json!({
        "remote": conn.remote_address().to_string(), "rtt_ms": q.rtt.as_secs_f64() * 1e3,
        "min_rtt_ms": q.min_rtt.as_secs_f64() * 1e3, "cwnd": q.cwnd, "mtu": q.current_mtu,
        "sent_packets": q.sent_packets, "lost_packets": q.lost_packets, "congestion_events": q.congestion_events,
    }));
    if sh.finished() {
        conn.close(0u32.into(), b"done");
    }
    r
}

async fn quic_worker(sh: Arc<Shared>, lane: u16, conn: quinn::Connection, ctl: tokio::sync::mpsc::UnboundedSender<Vec<u8>>) -> io::Result<()> {
    loop {
        let notified = sh.note.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        match sh.act(lane, true) {
            Act::Pick(i, d) => {
                let e = encode_async(&sh, i, d).await?;
                if !sh.admit(&e)? {
                    give_buf(e.wire);
                    continue;
                }
                let t = Instant::now();
                let mut s = conn.open_uni().await.map_err(|e| bad(e.to_string()))?;
                // Lower chunk index first: chunks complete (and are acknowledged) in order
                // instead of 64 streams sharing the link and finishing all at once.
                let _ = s.set_priority(i32::MAX - e.i.min(i32::MAX as u32 - 1) as i32);
                let hd = data_head(&e);
                s.write_all(&hd[5..]).await.map_err(|e| bad(e.to_string()))?;
                s.write_all(&e.wire).await.map_err(|e| bad(e.to_string()))?;
                s.finish().map_err(|e| bad(e.to_string()))?;
                sh.t_send_ns.fetch_add(t.elapsed().as_nanos() as u64, Relaxed);
                give_buf(e.wire);
            }
            Act::Fin(r) => {
                sh.unchanged().inspect_err(|e| sh.fail(e.to_string()))?;
                ctl.send(frame(FIN, &r)).map_err(|_| bad("control closed"))?;
            }
            Act::Wait => {
                let _ = tokio::time::timeout(Duration::from_millis(50), notified).await;
            }
            Act::Done => return Ok(()),
            Act::Fatal(e) => return Err(bad(e)),
        }
    }
}

async fn lane_loop(sh: Arc<Shared>, lane: u16) {
    let mut backoff = 0.1f64;
    loop {
        if sh.finished() {
            return;
        }
        let t0 = Instant::now();
        let work = async { if lane >= QUIC_LANE { quic_session(&sh, lane).await } else { session(&sh, lane).await } };
        let r = match sh.opts.cancel.clone() {
            Some(c) => tokio::select! { r = work => r, _ = c.wait() => { sh.fail("canceled".into()); Err(bad("canceled")) } },
            None => work.await,
        };
        sh.lane_failed(lane);
        if sh.finished() {
            return;
        }
        if let Err(e) = &r {
            if std::env::var_os("FERRY5_DEBUG").is_some() {
                eprintln!("lane {lane}: {e}");
            }
        }
        if t0.elapsed() > Duration::from_secs(2) {
            backoff = 0.1;
        }
        {
            let mut s = sh.s.lock().unwrap();
            s.stats.reconnects += 1;
            if s.last_progress.elapsed() > sh.opts.patience {
                s.fatal.get_or_insert_with(|| format!("no progress for {:?}: {}", sh.opts.patience,
                    r.err().map_or("closed".into(), |e| e.to_string())));
                drop(s);
                sh.note.notify_waiters();
                sh.end.notify_waiters();
                return;
            }
        }
        tokio::time::sleep(Duration::from_secs_f64(backoff)).await;
        backoff = (backoff * 2.0).min(2.0);
    }
}

pub async fn run(path: PathBuf, tls: Arc<rustls::ClientConfig>, quic: Option<(quinn::Endpoint, quinn::ClientConfig)>, opts: Opts) -> io::Result<serde_json::Value> {
    let started = Instant::now();
    let meta = std::fs::symlink_metadata(&path)?;
    if !meta.file_type().is_file() {
        return Err(bad("select one regular file"));
    }
    let file = File::open(&path)?;
    let st = stamp_of(&file.metadata()?);
    if st != stamp_of(&meta) {
        return Err(bad("source changed while opening"));
    }
    let raw = format!("{st:?}");
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| bad("file name"))?;
    let name: String = unicode_normalization::UnicodeNormalization::nfc(name).collect();
    let desc = Desc { size: meta.len(), chunk: CHUNK as u32, stamp: *blake3::hash(raw.as_bytes()).as_bytes(), name };
    check_name(&desc.name)?;
    let n = desc.count();
    let sh = Arc::new(Shared {
        s: Mutex::new(Sched {
            queue: VecDeque::new(), inflight: HashMap::new(), acked: vec![false; n as usize], nacked: 0, acked_bytes: 0, acked_link: [0; 2],
            hashes: vec![None; n as usize], incarnation: None, fin_lane: None, done: None, fatal: None,
            ack_ewma: 0.0, last_progress: Instant::now(), stats: Stats::default(), cc: String::new(), quic: None,
        }),
        note: Notify::new(), file: Arc::new(file), path, stamp: st, job: desc.job(), desc, n, tls, opts, started,
        socks: Mutex::new(HashMap::new()), end: Notify::new(),
        level_idx: AtomicUsize::new(1), raw_streak: AtomicU32::new(0), t_enc_ns: AtomicU64::new(0), t_send_ns: AtomicU64::new(0),
        cpu: tokio::sync::Semaphore::new(std::thread::available_parallelism().map_or(2, |n| n.get())),
        quic, pre: Mutex::new(None), use_quic: AtomicBool::new(false), conn: Mutex::new(None),
    });
    // Transport: QUIC unless it cannot even complete a handshake (UDP blocked), then TCP.
    let mut transport = "tcp";
    let bond = sh.opts.bond.is_some() && sh.opts.dial.is_some();
    let try_quic = if bond { sh.opts.bond_tcp == 0 } else { sh.opts.transport != Transport::Tcp && sh.opts.dial.is_none() };
    let mut bond_note = None;
    if try_quic {
        let (ep, cfg) = sh.quic.as_ref().unwrap();
        let tries = ep.connect_with(cfg.clone(), sh.quic_addr(), "ferry-lan").map_err(|e| bad(e.to_string()))?;
        match tokio::time::timeout(Duration::from_millis(1500), tries).await {
            Ok(Ok(c)) => {
                *sh.pre.lock().unwrap() = Some(c);
                sh.use_quic.store(true, Relaxed);
                transport = "quic";
            }
            Ok(Err(e)) if bond => bond_note = Some(format!("Wi-Fi QUIC failed: {e}")),
            Err(_) if bond => bond_note = Some("Wi-Fi QUIC handshake timeout".to_string()),
            Ok(Err(e)) if sh.opts.transport == Transport::Quic => return Err(bad(format!("QUIC: {e}"))),
            Err(_) if sh.opts.transport == Transport::Quic => return Err(bad("QUIC handshake timeout")),
            _ => {}
        }
    }
    let quic_mode = sh.use_quic.load(Relaxed);
    let hybrid = quic_mode && sh.opts.transport == Transport::Hybrid;
    // A lane with nothing to carry only costs a handshake: a 3-chunk file gets 3 lanes.
    let primary = sh.opts.lanes.min(n.clamp(1, u16::MAX as u32) as u16);
    let tcp_lanes = if bond || !quic_mode || hybrid { primary } else { 0 };
    let mut lanes: Vec<_> = (0..tcp_lanes).map(|l| tokio::spawn(lane_loop(sh.clone(), l))).collect();
    if quic_mode {
        lanes.push(tokio::spawn(lane_loop(sh.clone(), QUIC_LANE)));
    }
    if bond && sh.opts.bond_tcp > 0 {
        let first = sh.opts.lanes;
        let wifi = sh.opts.bond_tcp.min(n.clamp(1, u16::MAX as u32) as u16);
        lanes.extend((first..first + wifi).map(|l| tokio::spawn(lane_loop(sh.clone(), l))));
    }
    if bond {
        transport = if quic_mode { "cable+quic" } else if sh.opts.bond_tcp > 0 { "cable+tcp" } else { "tcp" };
    } else if quic_mode {
        transport = if hybrid { "hybrid" } else { "quic" };
    }
    let mut levels: Vec<(f64, i32)> = vec![(0.0, sh.level())];
    let (mut enc0, mut send0, mut votes) = (0u64, 0u64, 0i32);
    let mut added: Vec<f64> = Vec::new();
    // Add a connection only when the kernel says a socket, not the path, is the limit:
    // send buffer full (wmem cap) or peer receive window full (rmem cap).
    let mut prev: HashMap<u16, net::TcpInfo> = HashMap::new();
    let mut hold = Instant::now() + Duration::from_millis(700);
    let debug = std::env::var_os("FERRY5_DEBUG").is_some();
    let mut last_trace = Instant::now();
    let mut tr0 = TraceBase::default();
    let mut q0 = QuicBase::now();
    loop {
        let end = sh.end.notified();
        tokio::pin!(end);
        end.as_mut().enable();
        if sh.finished() {
            break;
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(250)) => {}
            _ = end => break,
        }
        let now: Vec<(u16, net::TcpInfo)> = sh.socks.lock().unwrap().iter()
            .filter_map(|(l, s)| net::tcp_info(s).map(|i| (*l, i))).collect();
        let (mut busy, mut limited) = (0u64, 0u64);
        for (l, i) in &now {
            if let Some(p) = prev.get(l) {
                busy += i.busy_us.saturating_sub(p.busy_us);
                limited += i.sndbuf_limited_us.saturating_sub(p.sndbuf_limited_us)
                    + i.rwnd_limited_us.saturating_sub(p.rwnd_limited_us);
            }
            if debug {
                eprintln!("t={:.2} lane {l} rtt={}us cwnd={} retrans={} acked={}MB busy={}ms rwnd_lim={}ms sndbuf_lim={}ms",
                    sh.started.elapsed().as_secs_f64(), i.rtt_us, i.cwnd, i.total_retrans, i.bytes_acked >> 20,
                    i.busy_us / 1000, i.rwnd_limited_us / 1000, i.sndbuf_limited_us / 1000);
            }
        }
        prev = now.into_iter().collect();
        // Adaptive compression: if encoders wait on the network, compress harder;
        // if the network waits on encoders, back off (down to not trying at all).
        if sh.opts.compress.is_none() {
            let (enc, send) = (sh.t_enc_ns.load(Relaxed), sh.t_send_ns.load(Relaxed));
            let (de, ds) = (enc - enc0, send - send0);
            (enc0, send0) = (enc, send);
            if de + ds > 20_000_000 {
                let net_share = ds as f64 / (de + ds) as f64;
                votes = if net_share > 0.65 { votes.max(0) + 1 } else if net_share < 0.30 { votes.min(0) - 1 } else { 0 };
                let idx = sh.level_idx.load(Relaxed);
                let next = if votes >= 2 && idx + 1 < LEVELS.len() { idx + 1 } else if votes <= -2 && idx > 0 { idx - 1 } else { idx };
                if next != idx {
                    sh.level_idx.store(next, Relaxed);
                    levels.push((sh.started.elapsed().as_secs_f64(), LEVELS[next]));
                    votes = 0;
                }
                if debug {
                    eprintln!("t={:.2} enc={}ms send={}ms net_share={net_share:.2} level={}", sh.started.elapsed().as_secs_f64(), de / 1_000_000, ds / 1_000_000, sh.level());
                }
            }
        }
        if let Some(tr) = &sh.opts.trace {
            let dt = last_trace.elapsed().as_secs_f64();
            if dt >= 1.0 {
                last_trace = Instant::now();
                tr(trace_line(&sh, dt, &mut tr0, &mut q0));
            }
        }
        if quic_mode && !hybrid {
            continue;
        }
        let remaining = sh.s.lock().unwrap().queue.len();
        let count = lanes.len() as u16 - quic_mode as u16;
        if bond {
            continue; // fixed lanes on both links
        }
        if sh.opts.auto && count < sh.opts.lanes_max && Instant::now() >= hold && remaining > 16 * count as usize
            && busy > 100_000 && limited * 4 > busy {
            // Each socket is capped by the same buffer limit, so double: 1 -> 2 -> 4 -> 8.
            for l in count..(count * 2).min(sh.opts.lanes_max) {
                lanes.push(tokio::spawn(lane_loop(sh.clone(), l)));
                added.push(sh.started.elapsed().as_secs_f64());
            }
            hold = Instant::now() + Duration::from_millis(600);
        }
    }
    for l in lanes {
        let _ = l.await;
    }
    let s = sh.s.lock().unwrap();
    if let Some(e) = &s.fatal {
        return Err(bad(e.clone()));
    }
    let r = s.done.ok_or_else(|| bad("stopped"))?;
    let el = started.elapsed().as_secs_f64();
    let st = &s.stats;
    Ok(serde_json::json!({
        "job": hex(&sh.job), "root": hex(&r), "size": sh.desc.size, "lanes": sh.opts.lanes, "lanes_final": sh.opts.lanes as usize + added.len(), "lanes_added_at_s": added,
        "cc": if quic_mode && !hybrid { sh.opts.quic_cc.to_string() } else { s.cc.clone() }, "transport": transport, "wire_bytes": st.wire_bytes, "zstd_chunks": st.zstd_chunks,
        "compression": sh.opts.compress.map_or("auto".to_string(), |l| l.to_string()), "levels": levels, "mptcp": sh.opts.net.mptcp, "elapsed_s": el,
        "file_MBps": sh.desc.size as f64 / 1e6 / el,
        "data_bytes": st.data_bytes, "dup_bytes": st.dup_bytes, "resent_chunks": st.resent_chunks,
        "repair_chunks": st.repair_chunks, "reconnects": st.reconnects, "reused_chunks": st.reused_chunks,
        "first_data_s": st.first_data_s, "quic": s.quic.clone(), "link_bytes": s.acked_link, "bond": bond_note,
    }))
}

/// Counters at the previous trace line; each line reports the change since then.
#[derive(Default)]
struct TraceBase {
    acked: u64,
    wire: u64,
    dup: u64,
    link: [u64; 2],
}

struct QuicBase {
    lost: u64,
    sent: u64,
    acks: u64,
    limited: u64,
    heavy: u64,
}

impl QuicBase {
    fn now() -> Self {
        use crate::cc::PROBE;
        QuicBase { lost: 0, sent: 0, acks: PROBE.acks.load(Relaxed), limited: PROBE.limited.load(Relaxed), heavy: PROBE.heavy_loss.load(Relaxed) }
    }
}

/// One line: what moved in the last `dt` seconds, where the chunks are, and (QUIC) what
/// the path and FerryCC look like. Stalls show up as "0.0 MB/s acked" with chunks in flight.
fn trace_line(sh: &Shared, dt: f64, b: &mut TraceBase, q: &mut QuicBase) -> String {
    let (acked, wire, dup, inflight, queue, ack_ms, lanes, link) = {
        let s = sh.s.lock().unwrap();
        let mut per: std::collections::BTreeMap<u16, u32> = Default::default();
        for f in s.inflight.values() {
            *per.entry(f.lane).or_default() += 1;
        }
        let lanes: Vec<String> = per.iter()
            .map(|(l, c)| if *l >= QUIC_LANE { format!("quic:{c}") } else { format!("{l}:{c}") }).collect();
        (s.acked_bytes, s.stats.wire_bytes, s.stats.dup_bytes, s.inflight.len(), s.queue.len(), s.ack_ewma * 1e3, lanes.join(" "), s.acked_link)
    };
    let rate = |now: u64, then: u64| now.saturating_sub(then) as f64 / 1e6 / dt;
    let mut line = format!(
        "t={:.1}s {:.1} MB/s acked, {:.1} MB/s on wire, dup +{:.1} MB, in flight {inflight} [{lanes}], queued {queue}, ack {ack_ms:.0} ms, zstd {}",
        sh.started.elapsed().as_secs_f64(), rate(acked, b.acked), rate(wire, b.wire), dup.saturating_sub(b.dup) as f64 / 1e6, sh.level());
    if sh.opts.bond.is_some() {
        line += &format!(" | cable {:.1} MB/s + wifi {:.1} MB/s", rate(link[0], b.link[0]), rate(link[1], b.link[1]));
    }
    *b = TraceBase { acked, wire, dup, link };
    let conn = sh.conn.lock().unwrap().clone();
    if let Some(c) = conn {
        use crate::cc::PROBE;
        let p = c.stats().path;
        let (acks, limited, heavy) = (PROBE.acks.load(Relaxed), PROBE.limited.load(Relaxed), PROBE.heavy_loss.load(Relaxed));
        let da = acks.saturating_sub(q.acks);
        line += &format!(" | quic rtt {:.1} ms, lost +{}/{} pkts, cwnd {} KB",
            p.rtt.as_secs_f64() * 1e3, p.lost_packets.saturating_sub(q.lost), p.sent_packets.saturating_sub(q.sent), p.cwnd / 1024);
        // FerryCC's own view; absent when another controller (bbr, cubic) is driving.
        if da > 0 {
            let lim_pct = limited.saturating_sub(q.limited) as f64 * 100.0 / da as f64;
            line += &format!(
                " | {} rate {:.1} MB/s, min_rtt {:.1} ms, window {} KB (aggregation +{} KB), in flight {} KB, held back by window/pacing {lim_pct:.0}%, heavy-loss rounds +{}{}",
                sh.opts.quic_cc, PROBE.rate.load(Relaxed) as f64 / 1e6, PROBE.min_rtt_us.load(Relaxed) as f64 / 1e3,
                PROBE.window.load(Relaxed) / 1024, PROBE.extra.load(Relaxed) / 1024, PROBE.in_flight.load(Relaxed) / 1024,
                heavy.saturating_sub(q.heavy), if PROBE.startup.load(Relaxed) { ", startup" } else { "" });
        }
        *q = QuicBase { lost: p.lost_packets, sent: p.sent_packets, acks, limited, heavy };
    }
    line
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
