//! The few places where Linux, Apple (iOS/macOS) and Windows differ.
use std::fs::{File, Metadata};
use std::io;
use std::path::Path;

pub type Stamp = (u64, u64, u64, i64, i64, i64, i64);

#[cfg(unix)]
pub fn read_exact_at(f: &File, buf: &mut [u8], off: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::read_exact_at(f, buf, off)
}
#[cfg(unix)]
pub fn write_all_at(f: &File, buf: &[u8], off: u64) -> io::Result<()> {
    std::os::unix::fs::FileExt::write_all_at(f, buf, off)
}
#[cfg(windows)]
pub fn read_exact_at(f: &File, mut buf: &mut [u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_read(buf, off) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) => { buf = &mut buf[n..]; off += n as u64; }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}
#[cfg(windows)]
pub fn write_all_at(f: &File, mut buf: &[u8], mut off: u64) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match f.seek_write(buf, off) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) => { buf = &buf[n..]; off += n as u64; }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Change detector for the source file: identity, size and timestamps.
#[cfg(unix)]
pub fn stamp(m: &Metadata) -> Stamp {
    use std::os::unix::fs::MetadataExt;
    (m.dev(), m.ino(), m.size(), m.mtime(), m.mtime_nsec(), m.ctime(), m.ctime_nsec())
}
#[cfg(windows)]
pub fn stamp(m: &Metadata) -> Stamp {
    let t = |r: io::Result<std::time::SystemTime>| r.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or((0, 0), |d| (d.as_secs() as i64, d.subsec_nanos() as i64));
    let (ms, mn) = t(m.modified());
    let (cs, cn) = t(m.created());
    (0, 0, m.len(), ms, mn, cs, cn)
}

/// Reserve the whole extent up front where the OS can.
pub fn preallocate(f: &File, len: u64) -> io::Result<()> {
    if len == 0 || f.metadata()?.len() >= len {
        return Ok(());
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        if unsafe { libc::posix_fallocate(f.as_raw_fd(), 0, len as i64) } == 0 {
            return Ok(());
        }
    }
    f.set_len(len)
}

/// Best effort: make the next read come from the disk, not the page cache.
pub fn drop_cache(_f: &File) {
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        unsafe { libc::posix_fadvise(_f.as_raw_fd(), 0, 0, libc::POSIX_FADV_DONTNEED) };
    }
}

/// Make a file's writes durable before anything written after this call.
///
/// Apple: F_BARRIERFSYNC. std's sync_all/sync_data use F_FULLFSYNC there, which also drains
/// the drive's own cache and costs tens of milliseconds each; a received file took about 14 of
/// them. A barrier keeps the order the journal and receipts rely on (data before the record
/// that says it is there) at a fraction of the cost; a power cut may lose the last moments,
/// which resume then re-sends. Elsewhere: fdatasync / FlushFileBuffers.
pub fn flush(f: &File) -> io::Result<()> {
    #[cfg(any(target_os = "ios", target_os = "macos"))]
    {
        use std::os::fd::AsRawFd;
        if unsafe { libc::fcntl(f.as_raw_fd(), libc::F_BARRIERFSYNC) } != -1 {
            return Ok(());
        }
    }
    f.sync_data()
}

/// Persist a directory entry change. Windows has no portable directory fsync.
pub fn sync_dir(p: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        flush(&File::open(p)?)
    }
    #[cfg(not(unix))]
    {
        let _ = p;
        Ok(())
    }
}

pub fn private_dir(p: &Path) -> io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut b, 0o700);
    b.create(p)
}

pub fn private_file(o: &mut std::fs::OpenOptions) -> &mut std::fs::OpenOptions {
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(o, 0o600);
    o
}

/// Rename, or copy + sync + remove when source and target are on different volumes.
pub fn move_file(from: &Path, to: &Path) -> io::Result<()> {
    match std::fs::rename(from, to) {
        Ok(()) => Ok(()),
        Err(_) => {
            std::fs::copy(from, to)?;
            File::open(to)?.sync_all()?;
            std::fs::remove_file(from)
        }
    }
}

/// "name.ext" -> "name (1).ext" ... until free.
pub fn unique_path(dir: &Path, name: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    if !p.exists() {
        return p;
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    (1..).map(|k| dir.join(format!("{stem} ({k}){ext}"))).find(|p| !p.exists()).unwrap()
}
