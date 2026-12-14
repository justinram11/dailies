//! Hashes for derived files (proxies are catalogued in `clip_files` like card files).

use std::io::Read;
use std::path::Path;

use md5::Digest;
use xxhash_rust::xxh3::Xxh3;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `(xxh3-128 hex, md5 hex, size)` from one read of the file.
pub fn xxh3_md5(path: &Path) -> std::io::Result<(String, String, u64)> {
    let mut f = std::fs::File::open(path)?;
    let mut x = Xxh3::new();
    let mut m = md5::Md5::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        let n = f.read(&mut buf)?;
        if n == 0 {
            break;
        }
        x.update(&buf[..n]);
        m.update(&buf[..n]);
        size += n as u64;
    }
    Ok((hex(&x.digest128().to_be_bytes()), hex(&m.finalize()), size))
}

/// Modification time in unix ms, if available.
pub fn mtime_ms(path: &Path) -> Option<i64> {
    let t = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as i64)
}
