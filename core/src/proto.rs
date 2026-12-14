//! Ferry/5 wire format and shared helpers. Everything here travels inside TLS 1.3.
use std::io;
use std::net::IpAddr;
use std::sync::Mutex;
use tokio::io::{AsyncRead, AsyncReadExt};
use unicode_normalization::UnicodeNormalization;

pub const CHUNK: usize = 1 << 20;
pub const ALPN: &[u8] = b"ferry/5";
pub const MAGIC: &[u8; 8] = b"FERRY5\0\x01";
pub const HELLO: u8 = 1;
pub const STATE: u8 = 2;
pub const DATA: u8 = 3;
pub const ACK: u8 = 4;
pub const FIN: u8 = 5;
pub const DONE: u8 = 6;
pub const ERR: u8 = 7;
pub const REPAIR: u8 = 8;
/// JSON {name, kind, files:[{name,size}]}: ask the receiver's user first.
pub const OFFER: u8 = 9;
/// token 32B + batch id u64: the user accepted; jobs use this token.
pub const ACCEPT: u8 = 10;
/// token 32B: the sender gave up on this batch; the receiver stops waiting.
pub const CANCEL: u8 = 11;
pub const MAX_FRAME: usize = 16 << 20;
/// idx u32 + BLAKE3(raw) 32B + codec u8 (0 raw, 1 zstd)
pub const DATA_HEAD: usize = 4 + 32 + 1;
pub const RAW: u8 = 0;
pub const ZSTD: u8 = 1;
/// zstd levels the adaptive controller moves along; 0 = do not try.
pub const LEVELS: [i32; 7] = [0, 1, 2, 3, 5, 7, 9];

pub fn bad(m: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, m.into())
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

pub fn head(t: u8, n: usize) -> [u8; 5] {
    let mut h = [t, 0, 0, 0, 0];
    h[1..].copy_from_slice(&(n as u32).to_be_bytes());
    h
}

pub fn frame(t: u8, body: &[u8]) -> Vec<u8> {
    let mut v = Vec::with_capacity(5 + body.len());
    v.extend_from_slice(&head(t, body.len()));
    v.extend_from_slice(body);
    v
}

pub async fn read_head<R: AsyncRead + Unpin>(r: &mut R) -> io::Result<(u8, usize)> {
    let mut h = [0u8; 5];
    r.read_exact(&mut h).await?;
    let n = u32::from_be_bytes(h[1..5].try_into().unwrap()) as usize;
    if n > MAX_FRAME {
        return Err(bad("frame too large"));
    }
    Ok((h[0], n))
}

pub async fn read_body<R: AsyncRead + Unpin>(r: &mut R, n: usize) -> io::Result<Vec<u8>> {
    let mut v = vec![0u8; n];
    r.read_exact(&mut v).await?;
    Ok(v)
}

/// What is being sent. Identity of the job, not a content hash.
#[derive(Clone, Debug, PartialEq)]
pub struct Desc {
    pub size: u64,
    pub chunk: u32,
    pub stamp: [u8; 32],
    pub name: String,
}

impl Desc {
    pub fn encode(&self) -> Vec<u8> {
        let mut v = Vec::new();
        v.extend_from_slice(&self.size.to_be_bytes());
        v.extend_from_slice(&self.chunk.to_be_bytes());
        v.extend_from_slice(&self.stamp);
        v.extend_from_slice(self.name.as_bytes());
        v
    }
    pub fn decode(b: &[u8], quota: u64) -> io::Result<Desc> {
        if b.len() < 44 || b.len() > 44 + 1024 {
            return Err(bad("bad descriptor"));
        }
        let size = u64::from_be_bytes(b[0..8].try_into().unwrap());
        let chunk = u32::from_be_bytes(b[8..12].try_into().unwrap());
        let stamp: [u8; 32] = b[12..44].try_into().unwrap();
        let name = std::str::from_utf8(&b[44..]).map_err(|_| bad("bad UTF-8 name"))?.to_string();
        if chunk as usize != CHUNK || size > quota || size.div_ceil(CHUNK as u64) > u32::MAX as u64 {
            return Err(bad("bad size or chunk"));
        }
        check_name(&name)?;
        Ok(Desc { size, chunk, stamp, name })
    }
    pub fn count(&self) -> u32 {
        self.size.div_ceil(CHUNK as u64) as u32
    }
    pub fn len_of(&self, i: u32) -> usize {
        let off = i as u64 * CHUNK as u64;
        (self.size - off).min(CHUNK as u64) as usize
    }
    pub fn job(&self) -> [u8; 32] {
        *blake3::Hasher::new_derive_key("Ferry5 job v1").update(&self.encode()).finalize().as_bytes()
    }
}

/// Root commitment: binds the descriptor and the ordered vector of chunk hashes.
pub fn root(job: &[u8; 32], hashes: &[[u8; 32]]) -> [u8; 32] {
    let mut h = blake3::Hasher::new_derive_key("Ferry5 root v1");
    h.update(job);
    for x in hashes {
        h.update(x);
    }
    *h.finalize().as_bytes()
}

pub fn check_name(name: &str) -> io::Result<()> {
    const DEVICES: &[&str] = &["CON", "PRN", "AUX", "NUL", "CONIN$", "CONOUT$"];
    let nfc: String = name.nfc().collect();
    let stem = name.split('.').next().unwrap_or("").trim_end().to_uppercase();
    let device = DEVICES.contains(&stem.as_str())
        || ((stem.starts_with("COM") || stem.starts_with("LPT")) && stem.chars().count() == 4);
    let ok = nfc == name
        && !name.is_empty()
        && name.len() <= 240
        && name != "."
        && name != ".."
        && !name.ends_with('.')
        && !name.ends_with(' ')
        && !name.chars().any(|c| "/\\<>:\"|?*".contains(c) || (c as u32) < 32 || c as u32 == 127)
        && !device;
    if ok { Ok(()) } else { Err(bad("unsafe file name")) }
}

/// LAN only: loopback, RFC 1918, link-local, IPv6 ULA / link-local.
pub fn lan_ok(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_loopback() || a.is_private() || a.is_link_local(),
        IpAddr::V6(a) => {
            let s = a.segments()[0];
            a.is_loopback()
                || (s & 0xfe00) == 0xfc00
                || (s & 0xffc0) == 0xfe80
                || a.to_ipv4_mapped().is_some_and(|v| v.is_loopback() || v.is_private() || v.is_link_local())
        }
    }
}

/// Reusable 1 MiB buffers: avoids an mmap + page faults per chunk.
static POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
pub fn take_buf(n: usize) -> Vec<u8> {
    let mut v = POOL.lock().unwrap().pop().unwrap_or_else(|| Vec::with_capacity(CHUNK));
    v.resize(n, 0);
    v
}
pub fn give_buf(v: Vec<u8>) {
    let mut p = POOL.lock().unwrap();
    if p.len() < 96 && v.capacity() >= CHUNK {
        p.push(v);
    }
}

thread_local! {
    static ZC: std::cell::RefCell<Option<zstd::bulk::Compressor<'static>>> = const { std::cell::RefCell::new(None) };
    static ZD: std::cell::RefCell<Option<zstd::bulk::Decompressor<'static>>> = const { std::cell::RefCell::new(None) };
}

fn zstd_into(level: i32, src: &[u8], dst: &mut Vec<u8>) -> bool {
    ZC.with(|c| {
        let mut c = c.borrow_mut();
        if c.is_none() {
            *c = zstd::bulk::Compressor::new(level).ok();
        }
        let Some(z) = c.as_mut() else { return false };
        if z.set_compression_level(level).is_err() {
            return false;
        }
        dst.clear();
        dst.reserve(zstd::zstd_safe::compress_bound(src.len()));
        z.compress_to_buffer(src, dst).is_ok()
    })
}

/// Decide per chunk: raw bytes, or zstd at `level`. A 64 KiB probe at level 1 rejects
/// already-compressed data (photos, video, archives) for ~30 us per MiB.
/// Returns the codec and fills `out` only when compressing pays off.
pub fn encode(raw: &[u8], level: i32, out: &mut Vec<u8>) -> u8 {
    if level <= 0 || raw.len() < 4096 {
        return RAW;
    }
    let probe = &raw[..raw.len().min(64 << 10)];
    if !zstd_into(1, probe, out) || out.len() * 100 > probe.len() * 95 {
        return RAW;
    }
    if !zstd_into(level, raw, out) || out.len() * 100 > raw.len() * 97 {
        return RAW;
    }
    ZSTD
}

/// Inverse of encode; never produces more than `expect` bytes (no decompression bombs).
pub fn decode(codec: u8, payload: &[u8], expect: usize, out: &mut Vec<u8>) -> std::io::Result<()> {
    match codec {
        RAW => {
            if payload.len() != expect {
                return Err(bad("raw length"));
            }
            out.clear();
            out.extend_from_slice(payload);
            Ok(())
        }
        ZSTD => ZD.with(|d| {
            let mut d = d.borrow_mut();
            if d.is_none() {
                *d = zstd::bulk::Decompressor::new().ok();
            }
            let z = d.as_mut().ok_or_else(|| bad("zstd init"))?;
            out.clear();
            out.reserve(expect);
            let n = z.decompress_to_buffer(payload, out).map_err(|_| bad("zstd data"))?;
            if n != expect || out.len() != expect {
                return Err(bad("zstd length"));
            }
            Ok(())
        }),
        _ => Err(bad("unknown codec")),
    }
}
