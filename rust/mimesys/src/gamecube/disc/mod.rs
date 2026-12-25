//! GameCube disc images: plain ISO / GCM, CISO, GCZ and WIA / RVZ (`rvz.rs`). After
//! Dolphin's DiscIO (CISOBlob.cpp, CompressedBlob.cpp, WIABlob.cpp, WIACompression.cpp,
//! LaggedFibonacciGenerator.cpp; GPL-2.0-or-later). Read only; decompression is pure Rust
//! (miniz_oxide, ruzstd, lzma-rust2, bzip2-rs).

mod rvz;
pub mod hash;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// The disc's magic word at 0x1C (a Wii disc has its own at 0x18)
pub const GC_MAGIC: u32 = 0xC233_9F3D;
pub const WII_MAGIC: u32 = 0x5D1C_9EA3;
/// a full-size GameCube disc
pub const GC_DISC_SIZE: u64 = 1_459_978_240;

pub trait DiscImage: Send {
    /// the disc's size in bytes
    fn size(&self) -> u64;
    /// `out.len()` bytes at `offset`; false = a read error (past the end, a bad block)
    fn read(&mut self, offset: u64, out: &mut [u8]) -> bool;
}

fn read_at(f: &mut File, offset: u64, out: &mut [u8]) -> bool {
    f.seek(SeekFrom::Start(offset)).is_ok() && f.read_exact(out).is_ok()
}

/// A plain image (ISO / GCM); also what the tests use, from memory
pub struct Plain<R: Read + Seek + Send> {
    f: R,
    size: u64,
}

impl<R: Read + Seek + Send> DiscImage for Plain<R> {
    fn size(&self) -> u64 { self.size }
    fn read(&mut self, offset: u64, out: &mut [u8]) -> bool {
        if offset + out.len() as u64 > self.size { return false; }
        self.f.seek(SeekFrom::Start(offset)).is_ok() && self.f.read_exact(out).is_ok()
    }
}

impl Plain<std::io::Cursor<Vec<u8>>> {
    pub fn from_vec(v: Vec<u8>) -> Self {
        let size = v.len() as u64;
        Plain { f: std::io::Cursor::new(v), size }
    }
}

/// CISO: a 32 KB header (magic, block size, a map of which blocks are stored), then the
/// stored blocks in order; missing blocks read as zeros
struct Ciso {
    f: File,
    block_size: u64,
    /// block -> index among the stored ones
    map: Vec<Option<u64>>,
}

const CISO_HEADER_SIZE: u64 = 0x8000;

impl Ciso {
    fn open(mut f: File) -> Result<Self, String> {
        let mut h = vec![0u8; CISO_HEADER_SIZE as usize];
        if !read_at(&mut f, 0, &mut h) { return Err("CISO header too short".into()); }
        let block_size = u32::from_le_bytes(h[4..8].try_into().unwrap()) as u64;
        if block_size == 0 { return Err("CISO block size 0".into()); }
        let mut n = 0;
        let map = h[8..].iter().map(|&b| if b == 1 { n += 1; Some(n - 1) } else { None }).collect();
        Ok(Ciso { f, block_size, map })
    }
}

impl DiscImage for Ciso {
    // (the map covers far more than a disc; the drive never reads past the disc's end)
    fn size(&self) -> u64 { GC_DISC_SIZE }
    fn read(&mut self, mut offset: u64, out: &mut [u8]) -> bool {
        let mut done = 0;
        while done < out.len() {
            let block = offset / self.block_size;
            let within = offset % self.block_size;
            let n = ((self.block_size - within) as usize).min(out.len() - done);
            match self.map.get(block as usize).copied().flatten() {
                Some(idx) => {
                    let at = CISO_HEADER_SIZE + idx * self.block_size + within;
                    if !read_at(&mut self.f, at, &mut out[done..done + n]) { return false; }
                }
                None => out[done..done + n].fill(0),
            }
            done += n;
            offset += n as u64;
        }
        true
    }
}

/// GCZ (Dolphin's compressed GameCube image): little-endian header, block pointers (bit 63
/// = stored uncompressed), Adler-32 hashes, then zlib blocks
struct Gcz {
    f: File,
    compressed_size: u64,
    disc_size: u64,
    block_size: u64,
    pointers: Vec<u64>,
    data_offset: u64,
    cache: Option<(u64, Vec<u8>)>,
}

const GCZ_MAGIC: u32 = 0xB10B_C001;

impl Gcz {
    fn open(mut f: File) -> Result<Self, String> {
        let mut h = [0u8; 32];
        if !read_at(&mut f, 0, &mut h) { return Err("GCZ header too short".into()); }
        let le32 = |o: usize| u32::from_le_bytes(h[o..o + 4].try_into().unwrap());
        let le64 = |o: usize| u64::from_le_bytes(h[o..o + 8].try_into().unwrap());
        if le32(0) != GCZ_MAGIC { return Err("not a GCZ file".into()); }
        let compressed_size = le64(8);
        let disc_size = le64(16);
        let block_size = le32(24) as u64;
        let n = le32(28) as usize;
        if block_size == 0 || n == 0 { return Err("GCZ: empty".into()); }
        let mut p = vec![0u8; n * 8];
        if !read_at(&mut f, 32, &mut p) { return Err("GCZ: block table missing".into()); }
        let pointers = p.chunks_exact(8).map(|c| u64::from_le_bytes(c.try_into().unwrap())).collect();
        Ok(Gcz { f, compressed_size, disc_size, block_size, pointers, data_offset: 32 + n as u64 * 12, cache: None })
    }

    fn block(&mut self, b: u64) -> Option<&[u8]> {
        if self.cache.as_ref().is_some_and(|(n, _)| *n == b) { return self.cache.as_ref().map(|(_, d)| d.as_slice()); }
        const STORED: u64 = 1 << 63;
        let p = *self.pointers.get(b as usize)?;
        let start = p & !STORED;
        let end = self.pointers.get(b as usize + 1).map_or(self.compressed_size, |q| q & !STORED);
        let mut raw = vec![0u8; end.checked_sub(start)? as usize];
        if !read_at(&mut self.f, self.data_offset + start, &mut raw) { return None; }
        let data = if p & STORED != 0 { raw } else { miniz_oxide::inflate::decompress_to_vec_zlib(&raw).ok()? };
        if data.len() as u64 != self.block_size { return None; }
        self.cache = Some((b, data));
        self.cache.as_ref().map(|(_, d)| d.as_slice())
    }
}

impl DiscImage for Gcz {
    fn size(&self) -> u64 { self.disc_size }
    fn read(&mut self, mut offset: u64, out: &mut [u8]) -> bool {
        if offset + out.len() as u64 > self.disc_size { return false; }
        let mut done = 0;
        while done < out.len() {
            let b = offset / self.block_size;
            let within = (offset % self.block_size) as usize;
            let Some(data) = self.block(b) else { return false };
            let n = (data.len() - within).min(out.len() - done);
            out[done..done + n].copy_from_slice(&data[within..within + n]);
            done += n;
            offset += n as u64;
        }
        true
    }
}

/// Opens any of the formats, by content (not extension).
pub fn open(path: &Path) -> Result<Box<dyn DiscImage>, String> {
    let mut f = File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut magic = [0u8; 4];
    if !read_at(&mut f, 0, &mut magic) { return Err("disc image too short".into()); }
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    match &magic {
        b"CISO" => Ok(Box::new(Ciso::open(f)?)),
        b"WIA\x01" | b"RVZ\x01" => Ok(Box::new(rvz::Rvz::open(f, size)?)),
        _ if u32::from_le_bytes(magic) == GCZ_MAGIC => Ok(Box::new(Gcz::open(f)?)),
        _ => Ok(Box::new(Plain { f, size })),
    }
}

/// The disc header's game id ("GLME01") and title, if this is a GameCube disc
pub fn identify(d: &mut dyn DiscImage) -> Option<(String, String)> {
    let mut h = [0u8; 0x60];
    if !d.read(0, &mut h) { return None; }
    if u32::from_be_bytes(h[0x1C..0x20].try_into().unwrap()) != GC_MAGIC { return None; }
    let id = String::from_utf8_lossy(&h[0..6]).to_string();
    let title_end = h[0x20..].iter().position(|&b| b == 0).map_or(h.len(), |p| 0x20 + p);
    let title = String::from_utf8_lossy(&h[0x20..title_end]).trim().to_string();
    Some((id, title))
}

/// Whether the file at `path` is a GameCube disc (any format), and its title
pub fn probe(path: &Path) -> Option<(String, String)> {
    let mut d = open(path).ok()?;
    identify(d.as_mut())
}

#[cfg(test)]
pub use rvz::{Lfg, Rvz};
