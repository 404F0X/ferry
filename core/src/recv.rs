//! Receiver (TCP lanes or one QUIC connection): any number of connections feed one job; a lost connection loses nothing
//! but the chunks that were still on the wire.
use crate::net::{self, NetOpts};
use crate::proto::*;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use crate::plat::{self, sync_dir};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::Duration;
use crate::quic;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;

const CHECKPOINT_BYTES: u64 = 64 << 20;
const REC: usize = 4 + 32 + 8;

pub struct Opts {
    /// State directory: staging, journals, receipts.
    pub inbox: PathBuf,
    pub quota: u64,
    pub verify_disk: bool,
    pub once: bool,
    pub net: NetOpts,
    /// Secret for the QUIC stateless-reset key (stable across restarts).
    pub secret: [u8; 32],
    /// Asked for every incoming OFFER; None = offers refused (CLI invite mode).
    pub offers: Option<OfferHook>,
    /// Where accepted files are saved (app mode), e.g. Downloads/Ferry.
    pub out_dir: Option<PathBuf>,
}

/// One accepted request ("X wants to share N items"), or the CLI invitation.
pub struct Batch {
    pub id: u64,
    /// Offered (name, size); empty = any file (CLI invite mode).
    pub files: Vec<(String, u64)>,
    /// Where finished files go; None = inbox/<job>/files/ (CLI layout).
    pub out_dir: Option<PathBuf>,
    pub canceled: AtomicBool,
    pub jobs: Mutex<Vec<Arc<Job>>>,
    pub saved: Mutex<Vec<PathBuf>>,
    pub from: serde_json::Value,
}

impl Batch {
    pub fn new(id: u64, files: Vec<(String, u64)>, out_dir: Option<PathBuf>, from: serde_json::Value) -> Arc<Batch> {
        Arc::new(Batch { id, files, out_dir, canceled: AtomicBool::new(false), jobs: Mutex::new(vec![]), saved: Mutex::new(vec![]), from })
    }
    pub fn total(&self) -> u64 {
        self.files.iter().map(|f| f.1).sum()
    }
    /// Bytes safely written so far across this batch's files.
    pub fn received(&self) -> u64 {
        self.jobs.lock().unwrap().iter().map(|j| j.received()).sum()
    }
}

pub struct Offer {
    pub batch: Arc<Batch>,
}
pub type OfferHook = Arc<dyn Fn(Offer) -> tokio::sync::oneshot::Receiver<bool> + Send + Sync>;

struct JState {
    have: Vec<Option<[u8; 32]>>,
    nhave: u32,
    have_bytes: u64,
    pending: Vec<(u32, [u8; 32])>,
    pending_bytes: u64,
    root: Option<[u8; 32]>,
    closed: bool,
}

pub struct Job {
    desc: Desc,
    id: [u8; 32],
    n: u32,
    file: RwLock<Option<File>>,
    stage: PathBuf,
    fin_dir: PathBuf,
    st: Mutex<JState>,
    wake: Condvar,
    journal: Mutex<Option<File>>,
    fin: tokio::sync::Mutex<()>,
    verify_disk: bool,
    batch: Arc<Batch>,
    published: Mutex<Option<PathBuf>>,
}

fn rec_check(id: &[u8; 32], i: u32, h: &[u8; 32]) -> [u8; 8] {
    let mut x = blake3::Hasher::new_derive_key("Ferry5 journal v1");
    x.update(id).update(&i.to_le_bytes()).update(h);
    x.finalize().as_bytes()[..8].try_into().unwrap()
}

fn parallel_check(file: &File, desc: &Desc, items: &[(u32, [u8; 32])]) -> Vec<bool> {
    let threads = std::thread::available_parallelism().map_or(2, |n| n.get()).min(8);
    let out: Vec<Mutex<Vec<(usize, bool)>>> = (0..threads).map(|_| Mutex::new(Vec::new())).collect();
    std::thread::scope(|s| {
        for t in 0..threads {
            let out = &out;
            s.spawn(move || {
                let mut buf = vec![0u8; CHUNK];
                let mut i = t;
                while i < items.len() {
                    let (idx, h) = items[i];
                    let n = desc.len_of(idx);
                    let ok = plat::read_exact_at(file, &mut buf[..n], idx as u64 * CHUNK as u64).is_ok()
                        && ct_eq(blake3::hash(&buf[..n]).as_bytes(), &h);
                    out[t].lock().unwrap().push((i, ok));
                    i += threads;
                }
            });
        }
    });
    let mut r = vec![false; items.len()];
    for o in out {
        for (i, ok) in o.into_inner().unwrap() {
            r[i] = ok;
        }
    }
    r
}

impl Job {
    fn open(inbox: &Path, desc: Desc, verify_disk: bool, batch: Arc<Batch>) -> io::Result<Arc<Job>> {
        let id = desc.job();
        let hex: String = id.iter().map(|b| format!("{b:02x}")).collect();
        let fin_dir = inbox.join(&hex);
        let stage = inbox.join(".ferry4").join(&hex);
        let n = desc.count();
        let mut st = JState { have: vec![None; n as usize], nhave: 0, have_bytes: 0, pending: vec![], pending_bytes: 0, root: None, closed: false };
        let receipt = fin_dir.join(".ferry4-receipt");
        if receipt.exists() && batch.out_dir.is_some() {
            // App mode: a finished copy was handed to the user; sending it again means a new copy.
            let _ = fs::remove_file(&receipt);
        }
        if receipt.exists() {
            let r = fs::read(&receipt)?;
            if r.len() != 64 || r[..32] != id {
                return Err(bad("output exists without matching receipt"));
            }
            st.root = Some(r[32..].try_into().unwrap());
            st.closed = true;
            return Ok(Arc::new(Job { desc, id, n, file: RwLock::new(None), stage, fin_dir, st: Mutex::new(st), wake: Condvar::new(),
                journal: Mutex::new(None), fin: Default::default(), verify_disk, batch, published: Mutex::new(None) }));
        }
        plat::private_dir(&stage)?;
        let dpath = stage.join("desc.bin");
        if dpath.exists() {
            if fs::read(&dpath)? != desc.encode() {
                return Err(bad("staging bound to another descriptor"));
            }
        } else {
            fs::write(&dpath, desc.encode())?;
        }
        let file = plat::private_file(OpenOptions::new().read(true).write(true).create(true)).open(stage.join("data.part"))?;
        // Reserve the whole extent once: no per-write block allocation, less fragmentation.
        plat::preallocate(&file, desc.size)?;
        // Replay journal; then re-read every claimed chunk from disk and keep only matches.
        let jpath = stage.join("journal.log");
        let mut claimed: HashMap<u32, [u8; 32]> = HashMap::new();
        if let Ok(mut j) = File::open(&jpath) {
            let mut raw = Vec::new();
            j.read_to_end(&mut raw)?;
            for r in raw.chunks_exact(REC) {
                let i = u32::from_le_bytes(r[..4].try_into().unwrap());
                let h: [u8; 32] = r[4..36].try_into().unwrap();
                if i >= n || r[36..] != rec_check(&id, i, &h) {
                    break; // torn tail
                }
                claimed.insert(i, h);
            }
        }
        let items: Vec<(u32, [u8; 32])> = claimed.into_iter().collect();
        let ok = parallel_check(&file, &desc, &items);
        let mut keep = Vec::new();
        for ((i, h), good) in items.into_iter().zip(ok) {
            if good {
                st.have[i as usize] = Some(h);
                st.nhave += 1;
                st.have_bytes += desc.len_of(i) as u64;
                keep.push((i, h));
            }
        }
        // Rewrite the journal with verified entries only.
        let tmp = stage.join("journal.tmp");
        {
            let mut t = File::create(&tmp)?;
            let mut v = Vec::with_capacity(keep.len() * REC);
            for (i, h) in &keep {
                v.extend_from_slice(&i.to_le_bytes());
                v.extend_from_slice(h);
                v.extend_from_slice(&rec_check(&id, *i, h));
            }
            t.write_all(&v)?;
            plat::flush(&t)?;
        }
        fs::rename(&tmp, &jpath)?;
        sync_dir(&stage)?;
        sync_dir(stage.parent().unwrap())?;
        sync_dir(inbox)?;
        let jf = OpenOptions::new().append(true).open(&jpath)?;
        let job = Arc::new(Job { desc, id, n, file: RwLock::new(Some(file)), stage, fin_dir, st: Mutex::new(st), wake: Condvar::new(),
            journal: Mutex::new(Some(jf)), fin: Default::default(), verify_disk, batch, published: Mutex::new(None) });
        let j2 = job.clone();
        std::thread::spawn(move || j2.durability_loop());
        Ok(job)
    }

    /// Background: make written chunks durable in batches, off the receive path.
    fn durability_loop(&self) {
        loop {
            {
                let g = self.st.lock().unwrap();
                let (g, _) = self.wake.wait_timeout_while(g, Duration::from_millis(500), |s| {
                    !s.closed && s.pending_bytes < CHECKPOINT_BYTES
                }).unwrap();
                if g.closed {
                    return;
                }
            }
            if let Err(e) = self.checkpoint() {
                eprintln!("Ferry/5 checkpoint failed: {e}");
                return;
            }
        }
    }

    /// Everything written before the snapshot is covered by the following fdatasync.
    fn checkpoint(&self) -> io::Result<()> {
        let mut jg = self.journal.lock().unwrap();
        let Some(jf) = jg.as_mut() else { return Ok(()) };
        let batch = {
            let mut s = self.st.lock().unwrap();
            s.pending_bytes = 0;
            std::mem::take(&mut s.pending)
        };
        if batch.is_empty() {
            return Ok(());
        }
        self.with_file(plat::flush)?;
        let mut v = Vec::with_capacity(batch.len() * REC);
        for (i, h) in &batch {
            v.extend_from_slice(&i.to_le_bytes());
            v.extend_from_slice(h);
            v.extend_from_slice(&rec_check(&self.id, *i, h));
        }
        jf.write_all(&v)?;
        plat::flush(jf)
    }

    fn with_file<R>(&self, f: impl FnOnce(&File) -> io::Result<R>) -> io::Result<R> {
        let g = self.file.read().unwrap();
        f(g.as_ref().ok_or_else(|| bad("job closed"))?)
    }

    /// Stop background work and release the file (a newer batch takes the staging over).
    fn close(&self) {
        let _ = self.checkpoint();
        *self.journal.lock().unwrap() = None;
        *self.file.write().unwrap() = None;
        let mut s = self.st.lock().unwrap();
        s.closed = true;
        self.wake.notify_one();
    }

    pub fn received(&self) -> u64 {
        self.st.lock().unwrap().have_bytes
    }

    pub fn published(&self) -> Option<PathBuf> {
        self.published.lock().unwrap().clone()
    }

    fn put(&self, i: u32, h: [u8; 32], data: &[u8]) -> io::Result<()> {
        if self.batch.canceled.load(Relaxed) {
            return Err(bad("canceled"));
        }
        if i >= self.n || data.len() != self.desc.len_of(i) {
            return Err(bad("chunk index or length"));
        }
        if !ct_eq(blake3::hash(data).as_bytes(), &h) {
            return Err(bad("chunk hash mismatch"));
        }
        if self.st.lock().unwrap().have[i as usize].is_some() {
            return Ok(()); // duplicate from endgame or a resend: already safe
        }
        self.with_file(|f| plat::write_all_at(f, data, i as u64 * CHUNK as u64))?;
        let mut s = self.st.lock().unwrap();
        if s.have[i as usize].is_none() {
            s.have[i as usize] = Some(h);
            s.nhave += 1;
            s.have_bytes += data.len() as u64;
            s.pending.push((i, h));
            s.pending_bytes += data.len() as u64;
            if s.pending_bytes >= CHECKPOINT_BYTES {
                self.wake.notify_one();
            }
        }
        Ok(())
    }

    fn state_body(&self, incarnation: &[u8; 16]) -> Vec<u8> {
        let s = self.st.lock().unwrap();
        let mut v = Vec::new();
        if let Some(r) = s.root {
            v.push(1);
            v.extend_from_slice(incarnation);
            v.extend_from_slice(&r);
            return v;
        }
        v.push(0);
        v.extend_from_slice(incarnation);
        v.extend_from_slice(&s.nhave.to_be_bytes());
        for (i, h) in s.have.iter().enumerate() {
            if let Some(h) = h {
                v.extend_from_slice(&(i as u32).to_be_bytes());
                v.extend_from_slice(h);
            }
        }
        v
    }

    /// Blocking. Returns Ok(None) on success, Ok(Some(list)) for chunks to resend.
    fn finish(&self, sroot: [u8; 32]) -> io::Result<Result<[u8; 32], Vec<u32>>> {
        {
            let s = self.st.lock().unwrap();
            if let Some(r) = s.root {
                return if ct_eq(&r, &sroot) { Ok(Ok(r)) } else { Err(bad("different completed file")) };
            }
            if s.nhave < self.n {
                let miss = (0..self.n).filter(|&i| s.have[i as usize].is_none()).collect();
                return Ok(Err(miss));
            }
        }
        self.checkpoint()?;
        let g = self.file.read().unwrap();
        let file = g.as_ref().ok_or_else(|| bad("job closed"))?;
        plat::flush(file)?;
        if self.verify_disk && self.n > 0 {
            // Drop the page cache first, otherwise "re-reading" only re-reads RAM.
            plat::drop_cache(file);
            let items: Vec<(u32, [u8; 32])> = {
                let s = self.st.lock().unwrap();
                s.have.iter().enumerate().map(|(i, h)| (i as u32, h.unwrap())).collect()
            };
            let ok = parallel_check(file, &self.desc, &items);
            let bad_list: Vec<u32> = items.iter().zip(&ok).filter(|(_, g)| !**g).map(|((i, _), _)| *i).collect();
            if !bad_list.is_empty() {
                let mut s = self.st.lock().unwrap();
                for &i in &bad_list {
                    s.have[i as usize] = None;
                    s.nhave -= 1;
                    s.have_bytes -= self.desc.len_of(i) as u64;
                }
                return Ok(Err(bad_list));
            }
        }
        drop(g);
        let hashes: Vec<[u8; 32]> = self.st.lock().unwrap().have.iter().map(|h| h.unwrap()).collect();
        let r = root(&self.id, &hashes);
        if !ct_eq(&r, &sroot) {
            return Err(bad("root mismatch"));
        }
        self.publish(&r)?;
        Ok(Ok(r))
    }

    fn publish(&self, r: &[u8; 32]) -> io::Result<()> {
        *self.journal.lock().unwrap() = None;
        {
            let mut s = self.st.lock().unwrap();
            s.closed = true;
            self.wake.notify_one();
        }
        {
            // Close the handle before the rename (Windows refuses to move an open file).
            let mut g = self.file.write().unwrap();
            let file = g.take().ok_or_else(|| bad("job closed"))?;
            file.set_len(self.desc.size)?;
            plat::flush(&file)?;
        }
        // Files of one batch finish concurrently: choosing a free name and taking it must be
        // one step, or two "IMG_0001.HEIC" pick the same name and the second rename replaces
        // the first (Windows rename overwrites).
        static PUBLISH: Mutex<()> = Mutex::new(());
        let taking = PUBLISH.lock().unwrap_or_else(|e| e.into_inner());
        let (files, target) = match &self.batch.out_dir {
            Some(d) => {
                fs::create_dir_all(d)?;
                (d.clone(), plat::unique_path(d, &self.desc.name))
            }
            None => {
                let files = self.fin_dir.join("files");
                plat::private_dir(&files)?;
                let t = files.join(&self.desc.name);
                if t.exists() {
                    return Err(bad("refusing to overwrite output"));
                }
                (files, t)
            }
        };
        plat::move_file(&self.stage.join("data.part"), &target)?;
        drop(taking);
        sync_dir(&files)?;
        fs::create_dir_all(&self.fin_dir)?;
        let tmp = self.fin_dir.join(".ferry4-receipt.tmp");
        {
            let mut f = File::create(&tmp)?;
            f.write_all(&self.id)?;
            f.write_all(r)?;
            plat::flush(&f)?;
        }
        fs::rename(&tmp, self.fin_dir.join(".ferry4-receipt"))?;
        sync_dir(&self.fin_dir)?;
        sync_dir(self.fin_dir.parent().unwrap())?;
        let _ = fs::remove_dir_all(&self.stage);
        let _ = sync_dir(self.stage.parent().unwrap());
        self.st.lock().unwrap().root = Some(*r);
        *self.published.lock().unwrap() = Some(target.clone());
        self.batch.saved.lock().unwrap().push(target);
        Ok(())
    }
}

pub struct Server {
    opts: Opts,
    tokens: Mutex<HashMap<[u8; 32], Arc<Batch>>>,
    jobs: tokio::sync::Mutex<HashMap<[u8; 32], Arc<Job>>>,
    incarnation: [u8; 16],
    exit: tokio::sync::Notify,
    next: AtomicU64,
    pub local: std::net::SocketAddr,
    acceptor: tokio_rustls::TlsAcceptor,
}

impl Server {
    /// Serve a connection that did not come through our listener (a cable tunnel).
    pub fn adopt(self: &Arc<Self>, sock: tokio::net::TcpStream) {
        let _ = net::tune(&socket2::SockRef::from(&sock), &self.opts.net, false);
        tokio::spawn(serve_tcp(self.clone(), sock, "usb".into()));
    }
    pub fn add_token(&self, token: [u8; 32], batch: Arc<Batch>) {
        self.tokens.lock().unwrap().insert(token, batch);
    }
    /// Receiver-side cancel: refuse further chunks and reconnects for this batch.
    pub fn cancel(&self, batch: u64) {
        let mut t = self.tokens.lock().unwrap();
        for b in t.values().filter(|b| b.id == batch) {
            b.canceled.store(true, Relaxed);
        }
        t.retain(|_, b| b.id != batch);
    }
    pub fn retire(&self, batch: u64) {
        self.tokens.lock().unwrap().retain(|_, b| b.id != batch);
    }
    pub async fn wait_exit(&self) {
        self.exit.notified().await
    }
}

const OFFER_WAIT: Duration = Duration::from_secs(120);

/// "X wants to share N items": ask the user (hook), answer ACCEPT(token) or ERR.
async fn handle_offer<R, W>(srv: &Arc<Server>, rd: &mut R, wr: &mut W, body: &[u8]) -> io::Result<()>
where R: AsyncRead + Unpin, W: AsyncWrite + Unpin {
    let Some(hook) = srv.opts.offers.clone() else {
        send_err(wr, "offers not accepted").await;
        return Ok(());
    };
    let v: serde_json::Value = serde_json::from_slice(body).map_err(|_| bad("bad offer"))?;
    let mut files = Vec::new();
    for f in v["files"].as_array().ok_or_else(|| bad("bad offer"))? {
        let (Some(name), Some(size)) = (f["name"].as_str(), f["size"].as_u64()) else { return Err(bad("bad offer")) };
        check_name(name)?;
        if size > srv.opts.quota {
            send_err(wr, "file too large").await;
            return Ok(());
        }
        files.push((name.to_string(), size));
    }
    if files.is_empty() || files.len() > 10_000 {
        return Err(bad("bad offer"));
    }
    let from = serde_json::json!({
        "name": v["name"].as_str().unwrap_or("?").chars().take(64).collect::<String>(),
        "kind": v["kind"].as_str().unwrap_or("desktop").chars().take(16).collect::<String>(),
    });
    let batch = Batch::new(srv.next.fetch_add(1, Relaxed), files, srv.opts.out_dir.clone(), from);
    let answer = hook(Offer { batch: batch.clone() });
    // While the user decides, notice if the sender gives up (connection closes).
    let mut probe = [0u8; 1];
    let decision = tokio::select! {
        r = tokio::time::timeout(OFFER_WAIT, answer) => matches!(r, Ok(Ok(true))),
        _ = rd.read(&mut probe) => { batch.canceled.store(true, Relaxed); return Ok(()) }
    };
    if !decision {
        batch.canceled.store(true, Relaxed);
        send_err(wr, "rejected").await;
        return Ok(());
    }
    let mut token = [0u8; 32];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut token).map_err(|_| bad("rng"))?;
    srv.add_token(token, batch.clone());
    let mut body = token.to_vec();
    body.extend_from_slice(&batch.id.to_be_bytes());
    wr.write_all(&frame(ACCEPT, &body)).await?;
    wr.flush().await?;
    Ok(())
}

enum Out {
    Ack(u32),
    Frame(Vec<u8>),
    Done(Vec<u8>),
}

/// One encoded chunk off the wire: decode (if zstd), verify BLAKE3 of the raw bytes, pwrite.
fn put_encoded(job: &Job, i: u32, h: [u8; 32], codec: u8, payload: &[u8]) -> io::Result<()> {
    if i >= job.n {
        return Err(bad("chunk index"));
    }
    if codec == RAW {
        return job.put(i, h, payload);
    }
    let mut raw = take_buf(0);
    let r = decode(codec, payload, job.desc.len_of(i), &mut raw).and_then(|_| job.put(i, h, &raw));
    give_buf(raw);
    r
}

async fn send_err<W: AsyncWrite + Unpin>(wr: &mut W, m: &str) {
    let _ = wr.write_all(&frame(ERR, m.as_bytes())).await;
    let _ = wr.flush().await;
}

/// Control path shared by both transports: HELLO -> STATE, then ACK/DONE/REPAIR out, FIN in.
/// On TCP the same stream also carries DATA; on QUIC data arrives on unidirectional streams.
async fn serve<R, W>(srv: Arc<Server>, mut rd: R, mut wr: W, quic: Option<quinn::Connection>) -> io::Result<()>
where R: AsyncRead + Unpin, W: AsyncWrite + Unpin + Send + 'static {
    let (t, n) = tokio::time::timeout(Duration::from_secs(10), read_head(&mut rd)).await.map_err(|_| bad("hello timeout"))??;
    if t == CANCEL && n == 32 {
        let b = read_body(&mut rd, 32).await?;
        let id = srv.tokens.lock().unwrap().iter().find(|(k, _)| ct_eq(&k[..], &b)).map(|(_, v)| v.id);
        if let Some(id) = id {
            srv.cancel(id);
        }
        return Ok(());
    }
    if t == OFFER && n <= 1 << 20 {
        let b = read_body(&mut rd, n).await?;
        return handle_offer(&srv, &mut rd, &mut wr, &b).await;
    }
    if t != HELLO || n < 8 + 32 + 1 + 2 + 44 {
        return Err(bad("expected HELLO"));
    }
    let b = read_body(&mut rd, n).await?;
    let batch = if &b[..8] == MAGIC {
        let t = srv.tokens.lock().unwrap();
        t.iter().find(|(k, _)| ct_eq(&k[..], &b[8..40])).map(|(_, v)| v.clone())
    } else {
        None
    };
    let Some(batch) = batch else {
        send_err(&mut wr, "invalid invitation").await;
        return Err(bad("invalid invitation"));
    };
    if batch.canceled.load(Relaxed) {
        send_err(&mut wr, "canceled").await;
        return Err(bad("canceled"));
    }
    let desc = match Desc::decode(&b[43..], srv.opts.quota) {
        Ok(d) if batch.files.is_empty() || batch.files.iter().any(|f| f.0 == d.name && f.1 == d.size) => d,
        Ok(_) => {
            send_err(&mut wr, "file was not offered").await;
            return Err(bad("not offered"));
        }
        Err(e) => {
            send_err(&mut wr, &e.to_string()).await;
            return Err(e);
        }
    };
    let job = {
        let mut jobs = srv.jobs.lock().await;
        let id = desc.job();
        match jobs.get(&id) {
            Some(j) if Arc::ptr_eq(&j.batch, &batch) => j.clone(),
            other => {
                if let Some(old) = other {
                    old.close(); // same file again in a new request: resume its staging
                }
                let (inbox, vd, b2) = (srv.opts.inbox.clone(), srv.opts.verify_disk, batch.clone());
                let j = tokio::task::spawn_blocking(move || Job::open(&inbox, desc, vd, b2)).await??;
                jobs.insert(id, j.clone());
                batch.jobs.lock().unwrap().push(j.clone());
                j
            }
        }
    };
    wr.write_all(&frame(STATE, &job.state_body(&srv.incarnation))).await?;
    wr.flush().await?;

    let (otx, mut orx) = mpsc::unbounded_channel::<Out>();
    let srv_w = srv.clone();
    let writer = tokio::spawn(async move {
        let mut acks: Vec<u32> = Vec::new();
        while let Some(m) = orx.recv().await {
            let mut queue = vec![m];
            while let Ok(m) = orx.try_recv() {
                queue.push(m);
                if queue.len() > 1024 {
                    break;
                }
            }
            let mut done = false;
            for m in queue {
                match m {
                    Out::Ack(i) => acks.push(i),
                    Out::Frame(f) => {
                        flush_acks(&mut wr, &mut acks).await?;
                        wr.write_all(&f).await?;
                    }
                    Out::Done(f) => {
                        flush_acks(&mut wr, &mut acks).await?;
                        wr.write_all(&f).await?;
                        done = true;
                    }
                }
            }
            flush_acks(&mut wr, &mut acks).await?;
            wr.flush().await?;
            if done && srv_w.opts.once {
                srv_w.exit.notify_one();
            }
        }
        io::Result::Ok(())
    });

    // QUIC: every unidirectional stream is one chunk. Bounded by max_concurrent_uni_streams.
    let uni = quic.clone().map(|conn| {
        let (job, otx) = (job.clone(), otx.clone());
        tokio::spawn(async move {
            while let Ok(mut s) = conn.accept_uni().await {
                let (job, otx, conn) = (job.clone(), otx.clone(), conn.clone());
                tokio::spawn(async move {
                    let Ok(v) = s.read_to_end(DATA_HEAD + CHUNK + 1024).await else { return };
                    if v.len() < DATA_HEAD {
                        conn.close(1u32.into(), b"short chunk");
                        return;
                    }
                    let i = u32::from_be_bytes(v[..4].try_into().unwrap());
                    let h: [u8; 32] = v[4..36].try_into().unwrap();
                    let codec = v[36];
                    let r = tokio::task::spawn_blocking(move || put_encoded(&job, i, h, codec, &v[DATA_HEAD..])).await;
                    match r {
                        Ok(Ok(())) => { let _ = otx.send(Out::Ack(i)); }
                        Ok(Err(e)) => {
                            let _ = otx.send(Out::Frame(frame(ERR, e.to_string().as_bytes())));
                            conn.close(2u32.into(), b"bad chunk");
                        }
                        Err(_) => conn.close(3u32.into(), b"worker"),
                    }
                });
            }
        })
    });

    // TCP: DATA frames inline; hashing + pwrite on a worker so TLS decrypt keeps going.
    let (wtx, mut wrx) = mpsc::channel::<(u32, [u8; 32], u8, Vec<u8>)>(6);
    let (jw, ow) = (job.clone(), otx.clone());
    let worker = tokio::task::spawn_blocking(move || {
        while let Some((i, h, codec, buf)) = wrx.blocking_recv() {
            let r = put_encoded(&jw, i, h, codec, &buf);
            give_buf(buf);
            match r {
                Ok(()) => { let _ = ow.send(Out::Ack(i)); }
                Err(e) => {
                    let _ = ow.send(Out::Frame(frame(ERR, e.to_string().as_bytes())));
                    return Err(e);
                }
            }
        }
        Ok(())
    });

    let result: io::Result<()> = async {
        loop {
            let (t, n) = read_head(&mut rd).await?;
            match t {
                DATA if quic.is_none() => {
                    if n < DATA_HEAD || n > DATA_HEAD + CHUNK + 1024 {
                        return Err(bad("bad DATA length"));
                    }
                    let mut h = [0u8; DATA_HEAD];
                    rd.read_exact(&mut h).await?;
                    let i = u32::from_be_bytes(h[..4].try_into().unwrap());
                    let mut buf = take_buf(n - DATA_HEAD);
                    rd.read_exact(&mut buf).await?;
                    wtx.send((i, h[4..36].try_into().unwrap(), h[36], buf)).await.map_err(|_| bad("worker stopped"))?;
                }
                FIN => {
                    if n != 32 {
                        return Err(bad("bad FIN"));
                    }
                    let r: [u8; 32] = read_body(&mut rd, 32).await?.try_into().unwrap();
                    let j = job.clone();
                    let _g = job.fin.lock().await;
                    match tokio::task::spawn_blocking(move || j.finish(r)).await? {
                        Ok(Ok(root)) => { let _ = otx.send(Out::Done(frame(DONE, &root))); }
                        Ok(Err(list)) => {
                            let mut v = Vec::with_capacity(list.len() * 4);
                            for i in list {
                                v.extend_from_slice(&i.to_be_bytes());
                            }
                            let _ = otx.send(Out::Frame(frame(REPAIR, &v)));
                        }
                        Err(e) => {
                            let _ = otx.send(Out::Frame(frame(ERR, e.to_string().as_bytes())));
                            return Err(e);
                        }
                    }
                }
                _ => return Err(bad("unexpected frame")),
            }
        }
    }.await;
    drop(wtx);
    let _ = worker.await;
    if let Some(u) = uni {
        u.abort();
    }
    drop(otx);
    let _ = tokio::time::timeout(Duration::from_secs(2), writer).await;
    result
}

async fn flush_acks<W: AsyncWrite + Unpin>(wr: &mut W, acks: &mut Vec<u32>) -> io::Result<()> {
    for part in acks.chunks(4096) {
        let mut v = Vec::with_capacity(2 + part.len() * 4);
        v.extend_from_slice(&(part.len() as u16).to_be_bytes());
        for i in part {
            v.extend_from_slice(&i.to_be_bytes());
        }
        wr.write_all(&frame(ACK, &v)).await?;
    }
    acks.clear();
    Ok(())
}

async fn quic_conn(srv: Arc<Server>, inc: quinn::Incoming) -> io::Result<()> {
    if !lan_ok(inc.remote_address().ip()) {
        inc.refuse();
        return Ok(());
    }
    let conn = tokio::time::timeout(Duration::from_secs(10), inc).await.map_err(|_| bad("QUIC handshake timeout"))?
        .map_err(|e| bad(e.to_string()))?;
    let alpn = conn.handshake_data()
        .and_then(|d| d.downcast::<quinn::crypto::rustls::HandshakeData>().ok())
        .and_then(|d| d.protocol);
    if alpn.as_deref() != Some(ALPN) {
        conn.close(4u32.into(), b"ALPN");
        return Err(bad("ALPN"));
    }
    let (tx, rx) = tokio::time::timeout(Duration::from_secs(10), conn.accept_bi()).await
        .map_err(|_| bad("control stream timeout"))?.map_err(|e| bad(e.to_string()))?;
    let r = serve(srv, rx, tx, Some(conn.clone())).await;
    // Give the final DONE a moment to leave before the connection is dropped.
    tokio::time::sleep(Duration::from_millis(100)).await;
    r
}

/// Start listening (TCP + QUIC on one port number). Returns once bound.
async fn serve_tcp(srv: Arc<Server>, sock: tokio::net::TcpStream, peer: String) {
    let tls = match tokio::time::timeout(Duration::from_secs(10), srv.acceptor.accept(sock)).await {
        Ok(Ok(t)) => t,
        _ => return,
    };
    if tls.get_ref().1.alpn_protocol() != Some(ALPN) {
        return;
    }
    let (rd, wr) = tokio::io::split(tls);
    if let Err(e) = serve(srv, rd, wr, None).await {
        if std::env::var_os("FERRY_DEBUG").is_some() {
            eprintln!("ferry tcp {peer}: {e}");
        }
    }
}

pub async fn start(addr: std::net::SocketAddr, tls: Arc<rustls::ServerConfig>, opts: Opts) -> io::Result<Arc<Server>> {
    // Same port for TCP and UDP; with port 0 retry until both are free.
    let mut tries = 0;
    let (listener, endpoint, local) = loop {
        let listener = net::listen(addr, &opts.net)?;
        let local = listener.local_addr()?;
        match quic::endpoint(local, Some(quic::server_config(tls.clone())?), &opts.secret) {
            Ok(e) => break (listener, e, local),
            Err(_) if addr.port() == 0 && tries < 20 => tries += 1,
            Err(e) => return Err(e),
        }
    };
    let mut inc = [0u8; 16];
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), &mut inc).map_err(|_| bad("rng"))?;
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    let srv = Arc::new(Server { opts, tokens: Default::default(), jobs: Default::default(), incarnation: inc,
        exit: Default::default(), next: AtomicU64::new(1), local, acceptor });
    let s2 = srv.clone();
    tokio::spawn(async move {
        let srv = s2;
        loop {
            tokio::select! {
                r = listener.accept() => {
                    let (sock, peer) = match r { Ok(x) => x, Err(_) => continue };
                    if !lan_ok(peer.ip()) || net::tune(&socket2::SockRef::from(&sock), &srv.opts.net, false).is_err() {
                        continue;
                    }
                    tokio::spawn(serve_tcp(srv.clone(), sock, peer.to_string()));
                }
                Some(inc) = endpoint.accept() => {
                    let srv = srv.clone();
                    tokio::spawn(async move {
                        if let Err(e) = quic_conn(srv, inc).await {
                            if std::env::var_os("FERRY_DEBUG").is_some() {
                                eprintln!("ferry quic: {e}");
                            }
                        }
                    });
                }
            }
        }
    });
    Ok(srv)
}
