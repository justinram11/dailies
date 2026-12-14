//! Just enough ISO-BMFF parsing to find a track by its sample-entry format (`djmd`) and
//! list its samples (offset, size, time). Only the `moov` box is read into memory; sample
//! data is read on demand.

use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

#[derive(Debug, Clone, PartialEq)]
pub struct Sample {
    pub offset: u64,
    pub size: u32,
    /// Presentation time in seconds from the track start.
    pub t: f64,
}

#[derive(Debug, Clone)]
pub struct Track {
    pub track_id: u32,
    pub handler: [u8; 4],
    pub format: [u8; 4],
    pub timescale: u32,
    pub samples: Vec<Sample>,
}

#[derive(Debug, thiserror::Error)]
pub enum Mp4Error {
    #[error("I/O: {0}")]
    Io(#[from] std::io::Error),
    #[error("no moov box")]
    NoMoov,
    #[error("malformed box {0}")]
    Malformed(&'static str),
}

struct Boxes<'a> {
    buf: &'a [u8],
    pos: usize,
}

/// Iterate `(type, payload)` of the boxes in `buf`.
fn boxes(buf: &[u8]) -> Boxes<'_> {
    Boxes { buf, pos: 0 }
}

impl<'a> Iterator for Boxes<'a> {
    type Item = ([u8; 4], &'a [u8]);
    fn next(&mut self) -> Option<Self::Item> {
        let b = self.buf;
        if self.pos + 8 > b.len() {
            return None;
        }
        let mut size = u32::from_be_bytes(b[self.pos..self.pos + 4].try_into().ok()?) as u64;
        let kind: [u8; 4] = b[self.pos + 4..self.pos + 8].try_into().ok()?;
        let mut header = 8;
        if size == 1 {
            size = u64::from_be_bytes(b.get(self.pos + 8..self.pos + 16)?.try_into().ok()?);
            header = 16;
        } else if size == 0 {
            size = (b.len() - self.pos) as u64;
        }
        let end = self.pos.checked_add(size as usize)?;
        if size < header as u64 || end > b.len() {
            return None;
        }
        let payload = &b[self.pos + header..end];
        self.pos = end;
        Some((kind, payload))
    }
}

fn child<'a>(buf: &'a [u8], kind: &[u8; 4]) -> Option<&'a [u8]> {
    boxes(buf).find(|(k, _)| k == kind).map(|(_, p)| p)
}

fn be_u32(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?))
}
fn be_u64(b: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
}

/// Read the `moov` payload without reading `mdat`.
pub fn read_moov(path: &Path) -> Result<Vec<u8>, Mp4Error> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    let mut pos = 0u64;
    while pos + 8 <= len {
        f.seek(SeekFrom::Start(pos))?;
        let mut h = [0u8; 16];
        f.read_exact(&mut h[..8])?;
        let mut size = u32::from_be_bytes(h[0..4].try_into().expect("4")) as u64;
        let kind: [u8; 4] = h[4..8].try_into().expect("4");
        let mut header = 8u64;
        if size == 1 {
            f.read_exact(&mut h[8..16])?;
            size = u64::from_be_bytes(h[8..16].try_into().expect("8"));
            header = 16;
        } else if size == 0 {
            size = len - pos;
        }
        if size < header {
            return Err(Mp4Error::Malformed("top-level"));
        }
        if &kind == b"moov" {
            let n = (size - header) as usize;
            if n > 512 * 1024 * 1024 {
                return Err(Mp4Error::Malformed("moov too large"));
            }
            let mut buf = vec![0u8; n];
            f.read_exact(&mut buf)?;
            return Ok(buf);
        }
        pos += size;
    }
    Err(Mp4Error::NoMoov)
}

/// All tracks in a `moov` payload, with their sample tables resolved.
pub fn tracks(moov: &[u8]) -> Result<Vec<Track>, Mp4Error> {
    let mut out = Vec::new();
    for (k, trak) in boxes(moov) {
        if &k != b"trak" {
            continue;
        }
        let tkhd = child(trak, b"tkhd").ok_or(Mp4Error::Malformed("tkhd"))?;
        let track_id = if tkhd.first() == Some(&1) {
            be_u32(tkhd, 20)
        } else {
            be_u32(tkhd, 12)
        }
        .ok_or(Mp4Error::Malformed("tkhd"))?;
        let mdia = child(trak, b"mdia").ok_or(Mp4Error::Malformed("mdia"))?;
        let mdhd = child(mdia, b"mdhd").ok_or(Mp4Error::Malformed("mdhd"))?;
        let timescale = if mdhd.first() == Some(&1) {
            be_u32(mdhd, 20)
        } else {
            be_u32(mdhd, 12)
        }
        .ok_or(Mp4Error::Malformed("mdhd"))?;
        let hdlr = child(mdia, b"hdlr").ok_or(Mp4Error::Malformed("hdlr"))?;
        let handler: [u8; 4] = hdlr
            .get(8..12)
            .and_then(|b| b.try_into().ok())
            .ok_or(Mp4Error::Malformed("hdlr"))?;
        let stbl = child(mdia, b"minf")
            .and_then(|m| child(m, b"stbl"))
            .ok_or(Mp4Error::Malformed("stbl"))?;
        let format: [u8; 4] = child(stbl, b"stsd")
            .and_then(|s| s.get(12..16))
            .and_then(|b| b.try_into().ok())
            .unwrap_or(*b"    ");
        let samples = sample_table(stbl, timescale)?;
        out.push(Track {
            track_id,
            handler,
            format,
            timescale,
            samples,
        });
    }
    Ok(out)
}

fn sample_table(stbl: &[u8], timescale: u32) -> Result<Vec<Sample>, Mp4Error> {
    let bad = |w| Mp4Error::Malformed(w);
    // Sizes.
    let stsz = child(stbl, b"stsz").ok_or(bad("stsz"))?;
    let fixed = be_u32(stsz, 4).ok_or(bad("stsz"))?;
    let count = be_u32(stsz, 8).ok_or(bad("stsz"))? as usize;
    if count > 50_000_000 {
        return Err(bad("stsz count"));
    }
    let sizes: Vec<u32> = if fixed != 0 {
        vec![fixed; count]
    } else {
        (0..count)
            .map(|i| be_u32(stsz, 12 + 4 * i))
            .collect::<Option<_>>()
            .ok_or(bad("stsz"))?
    };
    // Chunk offsets.
    let chunk_offsets: Vec<u64> = if let Some(stco) = child(stbl, b"stco") {
        let n = be_u32(stco, 4).ok_or(bad("stco"))? as usize;
        (0..n)
            .map(|i| be_u32(stco, 8 + 4 * i).map(u64::from))
            .collect::<Option<_>>()
            .ok_or(bad("stco"))?
    } else {
        let co64 = child(stbl, b"co64").ok_or(bad("stco"))?;
        let n = be_u32(co64, 4).ok_or(bad("co64"))? as usize;
        (0..n)
            .map(|i| be_u64(co64, 8 + 8 * i))
            .collect::<Option<_>>()
            .ok_or(bad("co64"))?
    };
    // Sample-to-chunk runs: (first_chunk 1-based, samples_per_chunk).
    let stsc = child(stbl, b"stsc").ok_or(bad("stsc"))?;
    let runs: Vec<(u32, u32)> = (0..be_u32(stsc, 4).ok_or(bad("stsc"))? as usize)
        .map(|i| Some((be_u32(stsc, 8 + 12 * i)?, be_u32(stsc, 12 + 12 * i)?)))
        .collect::<Option<_>>()
        .ok_or(bad("stsc"))?;
    // Decode times.
    let stts = child(stbl, b"stts").ok_or(bad("stts"))?;
    let mut deltas = Vec::with_capacity(count);
    for i in 0..be_u32(stts, 4).ok_or(bad("stts"))? as usize {
        let n = be_u32(stts, 8 + 8 * i).ok_or(bad("stts"))?;
        let d = be_u32(stts, 12 + 8 * i).ok_or(bad("stts"))?;
        for _ in 0..n {
            if deltas.len() >= count {
                break;
            }
            deltas.push(d);
        }
    }

    let mut out = Vec::with_capacity(count);
    let mut sample = 0usize;
    let mut t_ticks: u64 = 0;
    let ts = timescale.max(1) as f64;
    for (ci, &chunk_off) in chunk_offsets.iter().enumerate() {
        let chunk_no = ci as u32 + 1;
        let per_chunk = runs
            .iter()
            .rev()
            .find(|(first, _)| *first <= chunk_no)
            .map(|(_, n)| *n)
            .unwrap_or(0);
        let mut off = chunk_off;
        for _ in 0..per_chunk {
            if sample >= count {
                break;
            }
            let size = sizes[sample];
            out.push(Sample {
                offset: off,
                size,
                t: t_ticks as f64 / ts,
            });
            off += size as u64;
            t_ticks += deltas.get(sample).copied().unwrap_or(0) as u64;
            sample += 1;
        }
    }
    Ok(out)
}

/// The first track whose sample entry format is `format` (e.g. `b"djmd"`).
pub fn find_track(path: &Path, format: &[u8; 4]) -> Result<Option<Track>, Mp4Error> {
    let moov = read_moov(path)?;
    Ok(tracks(&moov)?.into_iter().find(|t| &t.format == format))
}

/// Read one sample's bytes.
pub fn read_sample(f: &mut std::fs::File, s: &Sample) -> std::io::Result<Vec<u8>> {
    f.seek(SeekFrom::Start(s.offset))?;
    let mut buf = vec![0u8; s.size as usize];
    f.read_exact(&mut buf)?;
    Ok(buf)
}
