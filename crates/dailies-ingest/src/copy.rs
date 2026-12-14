//! Verified copy (P2-T2): one streaming read of the source computes xxh3-128 **and** MD5,
//! the destination `*.part` is fsynced, re-read and xxh3'd, and only a match is renamed
//! into place. The MD5 is what Drive is checked against later (P9), so the chain runs
//! card → local → Drive with no unverified hop. The source is only ever opened read-only.

use std::fs::File;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use md5::{Digest, Md5};
use xxhash_rust::xxh3::Xxh3;

const BUF: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hashes {
    /// xxh3-128, 32 lowercase hex digits.
    pub xxh3: String,
    /// MD5, 32 lowercase hex digits.
    pub md5: String,
    pub size: u64,
}

#[derive(Debug, thiserror::Error)]
pub enum CopyError {
    #[error("reading {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("writing {path}: {source}")]
    Write {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("verification failed for {path}: source xxh3 {want}, copy xxh3 {got}")]
    Mismatch {
        path: PathBuf,
        want: String,
        got: String,
    },
    #[error("{path} changed size during the copy ({expected} → {got} bytes)")]
    SizeChanged {
        path: PathBuf,
        expected: u64,
        got: u64,
    },
}

impl CopyError {
    /// A source-side failure (card pulled, read error): retrying now won't help.
    pub fn is_source_failure(&self) -> bool {
        matches!(self, CopyError::Read { .. })
    }
}

/// Test hooks (cheap enough to keep in release builds; all zero by default).
#[derive(Debug, Default)]
pub struct Faults {
    /// Flip a byte in the next N written `.part` files after fsync (simulates a bad write).
    pub corrupt_next_writes: AtomicU32,
    /// Fail reads from the source after this many bytes in total (simulates pulling the
    /// card). 0 = off.
    pub fail_source_after_bytes: AtomicU64,
    bytes_read: AtomicU64,
}

impl Faults {
    fn on_read(&self, n: usize, path: &Path) -> Result<(), CopyError> {
        let limit = self.fail_source_after_bytes.load(Ordering::SeqCst);
        if limit == 0 {
            return Ok(());
        }
        let total = self.bytes_read.fetch_add(n as u64, Ordering::SeqCst) + n as u64;
        if total > limit {
            return Err(CopyError::Read {
                path: path.to_owned(),
                source: std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "device removed (simulated)",
                ),
            });
        }
        Ok(())
    }

    fn take_corruption(&self) -> bool {
        self.corrupt_next_writes
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// xxh3-128 of a file (used to verify a copy and to re-check an existing destination).
pub fn xxh3_file(path: &Path) -> std::io::Result<(String, u64)> {
    let mut f = File::open(path)?;
    let mut h = Xxh3::new();
    let mut buf = vec![0u8; BUF];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
        size += n as u64;
    }
    Ok((hex(&h.digest128().to_be_bytes()), size))
}

/// Copy `src` to `part` computing both hashes from the source stream, fsync, then re-read
/// `part` and compare xxh3. On success `part` holds a verified copy with the source's
/// modification time; on any error it has been removed. `progress` gets bytes copied.
pub fn copy_to_part(
    src: &Path,
    part: &Path,
    faults: &Faults,
    progress: &mut dyn FnMut(u64),
) -> Result<Hashes, CopyError> {
    copy_to_part_phased(src, part, faults, progress, &mut || {})
}

/// [`copy_to_part`], calling `verifying` once the bytes are written, before `part` is
/// re-read (the UI shows "verifying" for that phase).
pub fn copy_to_part_phased(
    src: &Path,
    part: &Path,
    faults: &Faults,
    progress: &mut dyn FnMut(u64),
    verifying: &mut dyn FnMut(),
) -> Result<Hashes, CopyError> {
    let r = copy_inner(src, part, faults, progress, verifying);
    if r.is_err() {
        let _ = std::fs::remove_file(part);
    }
    r
}

fn copy_inner(
    src: &Path,
    part: &Path,
    faults: &Faults,
    progress: &mut dyn FnMut(u64),
    verifying: &mut dyn FnMut(),
) -> Result<Hashes, CopyError> {
    let rd = |source| CopyError::Read {
        path: src.to_owned(),
        source,
    };
    let wr = |source| CopyError::Write {
        path: part.to_owned(),
        source,
    };
    let mut input = File::open(src).map_err(rd)?;
    let meta = input.metadata().map_err(rd)?;
    let expected = meta.len();
    if let Some(dir) = part.parent() {
        std::fs::create_dir_all(dir).map_err(wr)?;
    }
    let mut out = File::create(part).map_err(wr)?;
    let mut xx = Xxh3::new();
    let mut md = Md5::new();
    let mut buf = vec![0u8; BUF];
    let mut size = 0u64;
    loop {
        let n = input.read(&mut buf).map_err(rd)?;
        if n == 0 {
            break;
        }
        faults.on_read(n, src)?;
        xx.update(&buf[..n]);
        md.update(&buf[..n]);
        out.write_all(&buf[..n]).map_err(wr)?;
        size += n as u64;
        progress(n as u64);
    }
    if size != expected {
        return Err(CopyError::SizeChanged {
            path: src.to_owned(),
            expected,
            got: size,
        });
    }
    if let Ok(mtime) = meta.modified() {
        let _ = out.set_modified(mtime);
    }
    out.sync_all().map_err(wr)?;
    drop(out);
    if faults.take_corruption() {
        corrupt_one_byte(part).map_err(wr)?;
    }
    let want = hex(&xx.digest128().to_be_bytes());
    verifying();
    let (got, got_size) = xxh3_file(part).map_err(wr)?;
    if got != want || got_size != size {
        return Err(CopyError::Mismatch {
            path: part.to_owned(),
            want,
            got,
        });
    }
    Ok(Hashes {
        xxh3: want,
        md5: hex(&md.finalize()),
        size,
    })
}

fn corrupt_one_byte(path: &Path) -> std::io::Result<()> {
    use std::io::{Seek, SeekFrom};
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let len = f.metadata()?.len();
    if len == 0 {
        return f.write_all(b"x");
    }
    let at = len / 2;
    let mut b = [0u8; 1];
    f.seek(SeekFrom::Start(at))?;
    f.read_exact(&mut b)?;
    f.seek(SeekFrom::Start(at))?;
    f.write_all(&[b[0] ^ 0xff])?;
    f.sync_all()
}

/// Move a verified `.part` into place. Fails rather than overwrite an existing file.
pub fn commit(part: &Path, dest: &Path) -> std::io::Result<()> {
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if dest.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!("{} already exists", dest.display()),
        ));
    }
    std::fs::rename(part, dest)?;
    // Make the rename durable (directory entry) where the OS supports syncing a directory.
    #[cfg(unix)]
    if let Some(dir) = dest.parent()
        && let Ok(d) = File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Free and total bytes of the volume holding `path`.
pub fn disk_space(path: &Path) -> std::io::Result<(u64, u64)> {
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
        let w: Vec<u16> = path
            .as_os_str()
            .to_string_lossy()
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let (mut free, mut total, mut _total_free) = (0u64, 0u64, 0u64);
        // SAFETY: valid NUL-terminated path and out-pointers.
        let ok =
            unsafe { GetDiskFreeSpaceExW(w.as_ptr(), &mut free, &mut total, &mut _total_free) };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok((free, total))
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
        // SAFETY: zeroed POD struct filled by statvfs.
        let mut s: libc::statvfs = unsafe { std::mem::zeroed() };
        // SAFETY: valid C string and out-pointer.
        if unsafe { libc::statvfs(c.as_ptr(), &mut s) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let frsize = s.f_frsize as u64;
        Ok((s.f_bavail as u64 * frsize, s.f_blocks as u64 * frsize))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copies_and_verifies() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.bin");
        let data: Vec<u8> = (0..5_000_000u32).map(|i| (i * 7) as u8).collect();
        std::fs::write(&src, &data).unwrap();
        let part = dir.path().join("out/a.bin.part");
        let mut seen = 0;
        let h = copy_to_part(&src, &part, &Faults::default(), &mut |n| seen += n).unwrap();
        assert_eq!(seen, data.len() as u64);
        assert_eq!(h.size, data.len() as u64);
        assert_eq!(h.md5, hex(&Md5::digest(&data)));
        assert_eq!(std::fs::read(&part).unwrap(), data);
        let src_m = std::fs::metadata(&src).unwrap().modified().unwrap();
        let dst_m = std::fs::metadata(&part).unwrap().modified().unwrap();
        assert_eq!(src_m, dst_m, "mtime preserved");
        let dest = dir.path().join("out/a.bin");
        commit(&part, &dest).unwrap();
        assert!(dest.exists() && !part.exists());
        // Never overwrites.
        std::fs::write(&part, b"x").unwrap();
        assert!(commit(&part, &dest).is_err());
    }

    #[test]
    fn corrupted_write_is_caught_and_cleaned_up() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.bin");
        std::fs::write(&src, vec![1u8; 1000]).unwrap();
        let part = dir.path().join("a.part");
        let faults = Faults::default();
        faults.corrupt_next_writes.store(1, Ordering::SeqCst);
        let e = copy_to_part(&src, &part, &faults, &mut |_| {}).unwrap_err();
        assert!(matches!(e, CopyError::Mismatch { .. }), "{e}");
        assert!(!part.exists());
        // The next attempt is clean.
        copy_to_part(&src, &part, &faults, &mut |_| {}).unwrap();
    }

    #[test]
    fn disk_space_works() {
        let (free, total) = disk_space(&std::env::temp_dir()).unwrap();
        assert!(total > 0 && free <= total);
    }
}
