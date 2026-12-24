//! WIA and RVZ (Dolphin's compressed formats). After Dolphin's WIABlob.cpp,
//! WIACompression.cpp and LaggedFibonacciGenerator.cpp (GPL-2.0-or-later).
//!
//! A GameCube disc is stored as "raw data" entries (no partitions): runs of groups, each
//! `chunk_size` bytes of the disc, compressed (purge / bzip2 / LZMA / LZMA2 / Zstd) or
//! stored. RVZ groups may also be "packed": records of plain bytes and of junk (the
//! disc's padding, regenerated from a 68-byte seed by a lagged Fibonacci generator).
//! The disc's first 0x80 bytes are kept in header 2. Hashes aren't checked.

use std::fs::File;
use std::io::Read;

use super::{read_at, DiscImage};

const HEADER_1_SIZE: usize = 0x48;
/// the sector size raw data entries are aligned to
const SECTOR: u64 = 0x8000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Compression { None, Purge, Bzip2, Lzma, Lzma2, Zstd }

#[derive(Clone, Copy, Debug)]
struct RawEntry { offset: u64, size: u64, group: u32, groups: u32 }

#[derive(Clone, Copy, Debug)]
struct Group { offset: u64, size: u32, compressed: bool, packed_size: u32 }

pub struct Rvz {
    f: File,
    rvz: bool,
    disc_size: u64,
    chunk_size: u64,
    compression: Compression,
    compressor_data: Vec<u8>,
    disc_header: [u8; 0x80],
    raw: Vec<RawEntry>,
    groups: Vec<Group>,
    /// the last group decompressed: (index, bytes)
    cache: Option<(usize, Vec<u8>)>,
}

fn be32(b: &[u8], o: usize) -> u32 { u32::from_be_bytes(b[o..o + 4].try_into().unwrap()) }
fn be64(b: &[u8], o: usize) -> u64 { u64::from_be_bytes(b[o..o + 8].try_into().unwrap()) }

impl Rvz {
    pub fn open(mut f: File, file_size: u64) -> Result<Self, String> {
        let mut h1 = [0u8; HEADER_1_SIZE];
        if !read_at(&mut f, 0, &mut h1) { return Err("WIA/RVZ header too short".into()); }
        let rvz = &h1[0..4] == b"RVZ\x01";
        let disc_size = be64(&h1, 0x24);
        if be64(&h1, 0x2C) != file_size { return Err("WIA/RVZ: the file is truncated".into()); }
        let h2_size = be32(&h1, 0x0C) as usize;
        if h2_size < 0xD5 { return Err("WIA/RVZ: header 2 too short".into()); }
        let mut h2 = vec![0u8; h2_size];
        if !read_at(&mut f, HEADER_1_SIZE as u64, &mut h2) { return Err("WIA/RVZ: header 2 missing".into()); }
        let disc_type = be32(&h2, 0);
        if disc_type != 1 { return Err("Wii discs aren't supported (only GameCube)".into()); }
        let compression = match be32(&h2, 4) {
            0 => Compression::None,
            1 if !rvz => Compression::Purge,
            2 => Compression::Bzip2,
            3 => Compression::Lzma,
            4 => Compression::Lzma2,
            5 if rvz => Compression::Zstd,
            c => return Err(format!("WIA/RVZ: unknown compression {c}")),
        };
        let chunk_size = be32(&h2, 0x0C) as u64;
        if chunk_size == 0 { return Err("WIA/RVZ: chunk size 0".into()); }
        let mut disc_header = [0u8; 0x80];
        disc_header.copy_from_slice(&h2[0x10..0x90]);
        // (after the partition entry count / size / offset / SHA-1 at 0x90-0xB3)
        let n_raw = be32(&h2, 0xB4) as usize;
        let raw_off = be64(&h2, 0xB8);
        let raw_size = be32(&h2, 0xC0) as u64;
        let n_groups = be32(&h2, 0xC4) as usize;
        let groups_off = be64(&h2, 0xC8);
        let groups_size = be32(&h2, 0xD0) as u64;
        let cd_size = (h2.get(0xD4).copied().unwrap_or(0) as usize).min(7);
        let compressor_data = h2.get(0xD5..0xD5 + cd_size).map(|s| s.to_vec()).unwrap_or_default();
        let mut r = Rvz {
            f, rvz, disc_size, chunk_size, compression, compressor_data, disc_header,
            raw: Vec::new(), groups: Vec::new(), cache: None,
        };
        let raw = r.read_compressed(raw_off, raw_size, n_raw * 0x18, compression)?;
        r.raw = raw.chunks_exact(0x18).map(|c| RawEntry { offset: be64(c, 0), size: be64(c, 8), group: be32(c, 0x10), groups: be32(c, 0x14) }).collect();
        let gsz = if rvz { 0x0C } else { 0x08 };
        let g = r.read_compressed(groups_off, groups_size, n_groups * gsz, compression)?;
        r.groups = g.chunks_exact(gsz).map(|c| {
            let size = be32(c, 4);
            if rvz {
                Group { offset: (be32(c, 0) as u64) << 2, size: size & 0x7FFF_FFFF, compressed: size & 0x8000_0000 != 0, packed_size: be32(c, 8) }
            } else {
                Group { offset: (be32(c, 0) as u64) << 2, size, compressed: true, packed_size: 0 }
            }
        }).collect();
        Ok(r)
    }

    /// `size` bytes at `offset` in the file, decompressed to `out_size`
    fn read_compressed(&mut self, offset: u64, size: u64, out_size: usize, c: Compression) -> Result<Vec<u8>, String> {
        let mut raw = vec![0u8; size as usize];
        if !read_at(&mut self.f, offset, &mut raw) { return Err("WIA/RVZ: read past the end".into()); }
        decompress(&raw, out_size, c, &self.compressor_data)
    }

    fn group_data(&mut self, index: usize, out_size: usize, data_offset: u64) -> Option<&[u8]> {
        if self.cache.as_ref().is_some_and(|(i, _)| *i == index) { return self.cache.as_ref().map(|(_, d)| d.as_slice()); }
        let g = *self.groups.get(index)?;
        let data = if g.size == 0 {
            vec![0u8; out_size]
        } else {
            let c = if g.compressed { self.compression } else { Compression::None };
            let packed = self.rvz && g.packed_size != 0;
            let inner = if packed { g.packed_size as usize } else { out_size };
            let mut raw = vec![0u8; g.size as usize];
            if !read_at(&mut self.f, g.offset, &mut raw) { return None; }
            let d = decompress(&raw, inner, c, &self.compressor_data).ok()?;
            if packed { unpack(&d, out_size, data_offset)? } else { d }
        };
        self.cache = Some((index, data));
        self.cache.as_ref().map(|(_, d)| d.as_slice())
    }
}

/// Decompress a whole block. (Purge: segments of offset / size / data over zeros, then a
/// SHA-1.)
fn decompress(raw: &[u8], out_size: usize, c: Compression, cdata: &[u8]) -> Result<Vec<u8>, String> {
    let fail = |what: &str| format!("WIA/RVZ: {what} data is corrupt");
    let mut out = vec![0u8; out_size];
    match c {
        Compression::None => {
            let n = raw.len().min(out_size);
            out[..n].copy_from_slice(&raw[..n]);
        }
        Compression::Purge => {
            let body = &raw[..raw.len().saturating_sub(20)];
            let mut at = 0;
            while at + 8 <= body.len() {
                let off = be32(body, at) as usize;
                let len = be32(body, at + 4) as usize;
                at += 8;
                if off + len > out_size || at + len > body.len() { return Err(fail("purge")); }
                out[off..off + len].copy_from_slice(&body[at..at + len]);
                at += len;
            }
        }
        Compression::Zstd => {
            let mut d = ruzstd::decoding::StreamingDecoder::new(raw).map_err(|_| fail("Zstandard"))?;
            d.read_exact(&mut out).map_err(|_| fail("Zstandard"))?;
        }
        Compression::Bzip2 => {
            let mut d = bzip2_rs::DecoderReader::new(raw);
            d.read_exact(&mut out).map_err(|_| fail("bzip2"))?;
        }
        Compression::Lzma => {
            // compressor data: the properties byte and the dictionary size
            if cdata.len() < 5 { return Err(fail("LZMA")); }
            let dict = u32::from_le_bytes(cdata[1..5].try_into().unwrap());
            let mut d = lzma_rust2::LzmaReader::new_with_props(raw, u64::MAX, cdata[0], dict, None).map_err(|_| fail("LZMA"))?;
            d.read_exact(&mut out).map_err(|_| fail("LZMA"))?;
        }
        Compression::Lzma2 => {
            // compressor data: the LZMA2 dictionary size byte
            let p = cdata.first().copied().unwrap_or(40) as u32;
            let dict = if p >= 40 { 0xFFFF_FFFF } else { (2 | (p & 1)) << (p / 2 + 11) };
            let mut d = lzma_rust2::Lzma2Reader::new(raw, dict, None);
            d.read_exact(&mut out).map_err(|_| fail("LZMA2"))?;
        }
    }
    Ok(out)
}

/// RVZ packing: records of u32 size (bit 31 = junk, followed by the generator's seed) and
/// that many bytes. `data_offset` is where the group starts on the disc (the generator
/// restarts every 32 KB sector).
fn unpack(packed: &[u8], out_size: usize, mut data_offset: u64) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(out_size);
    let mut at = 0;
    while out.len() < out_size && at + 4 <= packed.len() {
        let rec = be32(packed, at);
        at += 4;
        let size = (rec & 0x7FFF_FFFF) as usize;
        let n = size.min(out_size - out.len());
        if rec & 0x8000_0000 != 0 {
            let seed = packed.get(at..at + Lfg::SEED_SIZE * 4)?;
            at += Lfg::SEED_SIZE * 4;
            let mut lfg = Lfg::from_seed(seed);
            lfg.forward((data_offset % SECTOR) as usize);
            let start = out.len();
            out.resize(start + n, 0);
            lfg.get_bytes(&mut out[start..]);
        } else {
            out.extend_from_slice(packed.get(at..at + n)?);
            at += size;
        }
        data_offset += n as u64;
    }
    out.resize(out_size, 0);
    Some(out)
}

impl DiscImage for Rvz {
    fn size(&self) -> u64 { self.disc_size }

    fn read(&mut self, mut offset: u64, out: &mut [u8]) -> bool {
        if offset + out.len() as u64 > self.disc_size { return false; }
        let mut done = 0;
        if offset < 0x80 {
            let n = ((0x80 - offset) as usize).min(out.len());
            out[..n].copy_from_slice(&self.disc_header[offset as usize..offset as usize + n]);
            done = n;
            offset += n as u64;
        }
        while done < out.len() {
            // the raw data entry holding `offset`
            let Some(e) = self.raw.iter().copied().find(|e| e.size != 0 && offset < e.offset + e.size && offset >= e.offset) else { return false };
            // (entries start on sector boundaries for the group arithmetic)
            let skipped = e.offset % SECTOR;
            let base = e.offset - skipped;
            let size = e.size + skipped;
            let i = (offset - base) / self.chunk_size;
            if i >= e.groups as u64 { return false; }
            let group_start = i * self.chunk_size;
            let this_chunk = self.chunk_size.min(size - group_start);
            let within = (offset - base - group_start) as usize;
            let Some(data) = self.group_data((e.group as u64 + i) as usize, this_chunk as usize, group_start) else { return false };
            let n = (data.len() - within).min(out.len() - done);
            out[done..done + n].copy_from_slice(&data[within..within + n]);
            done += n;
            offset += n as u64;
        }
        true
    }
}

/// Dolphin's lagged Fibonacci generator (the junk the mastering tools filled discs with).
/// Words are kept as the bytes come out (big-endian when read as u32).
pub struct Lfg {
    buf: [u32; Self::K],
    pos: usize,
}

impl Lfg {
    pub const SEED_SIZE: usize = 17;
    const K: usize = 521;
    const J: usize = 32;

    pub fn from_seed(seed: &[u8]) -> Self {
        let mut l = Lfg { buf: [0; Self::K], pos: 0 };
        for i in 0..Self::SEED_SIZE { l.buf[i] = be32(seed, i * 4); }
        for i in Self::SEED_SIZE..Self::K {
            l.buf[i] = (l.buf[i - 17] << 23) ^ (l.buf[i - 16] >> 9) ^ l.buf[i - 1];
        }
        // (the output is the words shifted by 18 instead of 16; done once here)
        for x in l.buf.iter_mut() { *x = (*x & 0xFF00_FFFF) | ((*x >> 2) & 0x00FF_0000); }
        for _ in 0..4 { l.step(); }
        l
    }

    fn step(&mut self) {
        for i in 0..Self::J { self.buf[i] ^= self.buf[i + Self::K - Self::J]; }
        for i in Self::J..Self::K { self.buf[i] ^= self.buf[i - Self::J]; }
    }

    pub fn forward(&mut self, n: usize) {
        self.pos += n;
        while self.pos >= Self::K * 4 {
            self.step();
            self.pos -= Self::K * 4;
        }
    }

    pub fn get_bytes(&mut self, out: &mut [u8]) {
        for b in out.iter_mut() {
            *b = self.buf[self.pos / 4].to_be_bytes()[self.pos % 4];
            self.pos += 1;
            if self.pos == Self::K * 4 {
                self.step();
                self.pos = 0;
            }
        }
    }
}
