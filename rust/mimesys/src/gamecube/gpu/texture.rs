//! Textures: one texel at a time from the tiled formats in RAM (or TMEM), palettes in
//! TMEM, wrapping, bilinear filtering and mipmaps. After Dolphin's TextureDecoder_Common.cpp
//! and TextureSampler.cpp (GPL-2.0-or-later).

pub const TMEM_SIZE: usize = 1 << 20;

pub fn c3(v: u32) -> u8 { ((v << 5) | (v << 2) | (v >> 1)) as u8 }
pub fn c4(v: u32) -> u8 { ((v << 4) | v) as u8 }
pub fn c5(v: u32) -> u8 { ((v << 3) | (v >> 2)) as u8 }
pub fn c6(v: u32) -> u8 { ((v << 2) | (v >> 4)) as u8 }

fn rgb565(v: u16) -> [u8; 4] {
    let v = v as u32;
    [c5(v >> 11 & 0x1F), c6(v >> 5 & 0x3F), c5(v & 0x1F), 255]
}

fn rgb5a3(v: u16) -> [u8; 4] {
    let v = v as u32;
    if v & 0x8000 != 0 { [c5(v >> 10 & 0x1F), c5(v >> 5 & 0x1F), c5(v & 0x1F), 255] }
    else { [c4(v >> 8 & 0xF), c4(v >> 4 & 0xF), c4(v & 0xF), c3(v >> 12 & 7)] }
}

/// A palette entry (big-endian in TMEM): IA8 / RGB565 / RGB5A3
fn palette(tlut: &[u8], index: usize, fmt: u32) -> [u8; 4] {
    let o = (index * 2) & (TMEM_SIZE - 1);
    let (b0, b1) = (tlut.get(o).copied().unwrap_or(0), tlut.get(o + 1).copied().unwrap_or(0));
    match fmt {
        0 => [b1, b1, b1, b0],
        1 => rgb565(u16::from_be_bytes([b0, b1])),
        2 => rgb5a3(u16::from_be_bytes([b0, b1])),
        _ => [0; 4],
    }
}

pub fn block_size(fmt: u32) -> (u32, u32) {
    match fmt { 0 | 8 | 0xE => (8, 8), 1 | 2 | 9 => (8, 4), _ => (4, 4) }
}

/// Bits per texel
pub fn texel_bits(fmt: u32) -> u32 {
    match fmt { 0 | 8 | 0xE => 4, 1 | 2 | 9 => 8, 6 => 32, _ => 16 }
}

/// Texel (s, t) as RGBA from the image's bytes (`img`; reads past its end are 0)
#[inline(always)]
pub fn decode_texel(img: &[u8], s: i32, t: i32, width_minus_1: i32, fmt: u32, tlut: &[u8], tlut_fmt: u32) -> [u8; 4] {
    let src = |o: usize| img.get(o).copied().unwrap_or(0);
    let (s, t) = (s as usize, t as usize);
    let wm1 = width_minus_1 as usize;
    let be16 = |o: usize| u16::from_be_bytes([src(o), src(o + 1)]);
    match fmt {
        0 | 8 => {
            let base = ((t >> 3) * ((wm1 >> 3) + 1) + (s >> 3)) << 5;
            let off = ((t & 7) << 3) + (s & 7);
            let v = (src(base + (off >> 1)) >> if off & 1 != 0 { 0 } else { 4 }) & 0xF;
            if fmt == 8 { palette(tlut, v as usize, tlut_fmt) } else { let i = c4(v as u32); [i, i, i, i] }
        }
        1 | 2 | 9 => {
            let base = ((t >> 2) * ((wm1 >> 3) + 1) + (s >> 3)) << 5;
            let v = src(base + ((t & 3) << 3) + (s & 7));
            match fmt {
                1 => [v, v, v, v],
                2 => { let l = c4(v as u32 & 0xF); [l, l, l, c4(v as u32 >> 4)] }
                _ => palette(tlut, v as usize, tlut_fmt),
            }
        }
        3 | 4 | 5 | 0xA => {
            let base = ((t >> 2) * ((wm1 >> 2) + 1) + (s >> 2)) << 4;
            let o = (base + ((t & 3) << 2) + (s & 3)) << 1;
            match fmt {
                3 => { let (a, i) = (src(o), src(o + 1)); [i, i, i, a] }
                4 => rgb565(be16(o)),
                5 => rgb5a3(be16(o)),
                _ => palette(tlut, (be16(o) & 0x3FFF) as usize, tlut_fmt),
            }
        }
        6 => {
            let base = ((t >> 2) * ((wm1 >> 2) + 1) + (s >> 2)) << 5;
            let o = (base + ((t & 3) << 2) + (s & 3)) << 1;
            [src(o + 1), src(o + 32), src(o + 33), src(o)]
        }
        0xE => {
            let (sd, td) = (s >> 2, t >> 2);
            let base = ((td >> 1) * ((wm1 >> 3) + 1) + (sd >> 1)) << 2;
            let o = (base + ((td & 1) << 1) + (sd & 1)) << 3;
            let col1 = be16(o) as u32;
            let col2 = be16(o + 2) as u32;
            let (r1, g1, b1) = (c5(col1 >> 11) as i32, c6(col1 >> 5 & 0x3F) as i32, c5(col1 & 0x1F) as i32);
            let (r2, g2, b2) = (c5(col2 >> 11) as i32, c6(col2 >> 5 & 0x3F) as i32, c5(col2 & 0x1F) as i32);
            let line = src(o + 4 + (t & 3)) as u32;
            let sel = (line >> (6 - ((s & 3) << 1))) & 3 | if col1 > col2 { 0 } else { 4 };
            let blend = |a: i32, b: i32| ((a * 3 + b * 5) >> 3) as u8;
            let mid = |a: i32, b: i32| (a + (b - a) / 2) as u8;
            match sel {
                0 | 4 => [r1 as u8, g1 as u8, b1 as u8, 255],
                1 | 5 => [r2 as u8, g2 as u8, b2 as u8, 255],
                2 => [blend(r2, r1), blend(g2, g1), blend(b2, b1), 255],
                3 => [blend(r1, r2), blend(g1, g2), blend(b1, b2), 255],
                6 => [mid(r1, r2), mid(g1, g2), mid(b1, b2), 255],
                _ => [mid(r1, r2), mid(g1, g2), mid(b1, b2), 0],
            }
        }
        _ => [0; 4],
    }
}

#[cfg(test)]
#[test]
#[ignore]
fn bench_decode() {
    let mut ram = vec![0u8; 4 << 20];
    for (i, b) in ram.iter_mut().enumerate() { *b = (i as u32).wrapping_mul(2654435761).rotate_right(9) as u8; }
    let tmem = vec![0u8; TMEM_SIZE];
    for fmt in [3u32, 4, 5, 6, 1, 0xE, 9] {
        let u = Unit { mode0: 0, mode1: 0, image0: 639 | 479 << 10 | fmt << 20, image1: 0, image2: 0, image3: 0x1000 >> 5, tlut: 0, ram: &ram, tmem: &tmem, decoded: None };
        let t = std::time::Instant::now();
        let mut n = 0;
        for _ in 0..10 { n += u.decode(1).levels[0].2.len(); }
        println!("DECODE fmt {fmt:X}: {:.2} ns a texel", t.elapsed().as_secs_f64() * 1e9 / n as f64);
    }
}

/// (tests: the old hash length, level 0's blocks past the last level's offset)
pub static GENEROUS_HASH: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// A level's texels, row by row, for one format: block by block (each block's bytes read
/// once), the same texels as decode_texel
fn decode_rows<const F: u32>(img: &[u8], wm1: i32, hm1: i32, tlut: &[u8], tlut_fmt: u32, v: &mut Vec<[u8; 4]>) {
    let (w, h) = (wm1 as usize + 1, hm1 as usize + 1);
    if F == 0xF { v.resize(w * h, [0; 4]); return; }
    let (bw, bh) = { let b = block_size(F); (b.0 as usize, b.1 as usize) };
    let bb = if F == 6 { 64 } else { 32 };
    let per_row = (wm1 as usize / bw) + 1;
    v.resize(w * h, [0; 4]);
    for by in 0..h.div_ceil(bh) {
        for bx in 0..per_row {
            let at = (by * per_row + bx) * bb;
            let (x0, y0) = (bx * bw, by * bh);
            let Some(blk) = img.get(at..at + bb) else {
                // (past the end of memory: texel by texel, reading zeros)
                for ty in 0..bh { for tx in 0..bw {
                    let (x, y) = (x0 + tx, y0 + ty);
                    if x < w && y < h { v[y * w + x] = decode_texel(img, x as i32, y as i32, wm1, F, tlut, tlut_fmt); }
                } }
                continue;
            };
            if F == 0xE {
                for sub in 0..4 {
                    let s = &blk[sub * 8..sub * 8 + 8];
                    let col1 = u16::from_be_bytes([s[0], s[1]]) as u32;
                    let col2 = u16::from_be_bytes([s[2], s[3]]) as u32;
                    let (r1, g1, b1) = (c5(col1 >> 11) as i32, c6(col1 >> 5 & 0x3F) as i32, c5(col1 & 0x1F) as i32);
                    let (r2, g2, b2) = (c5(col2 >> 11) as i32, c6(col2 >> 5 & 0x3F) as i32, c5(col2 & 0x1F) as i32);
                    let blend = |a: i32, b: i32| ((a * 3 + b * 5) >> 3) as u8;
                    let mid = |a: i32, b: i32| (a + (b - a) / 2) as u8;
                    let pal = [
                        [r1 as u8, g1 as u8, b1 as u8, 255], [r2 as u8, g2 as u8, b2 as u8, 255],
                        [blend(r2, r1), blend(g2, g1), blend(b2, b1), 255], [blend(r1, r2), blend(g1, g2), blend(b1, b2), 255],
                        [r1 as u8, g1 as u8, b1 as u8, 255], [r2 as u8, g2 as u8, b2 as u8, 255],
                        [mid(r1, r2), mid(g1, g2), mid(b1, b2), 255], [mid(r1, r2), mid(g1, g2), mid(b1, b2), 0],
                    ];
                    let hi = if col1 > col2 { 0 } else { 4 };
                    let (sx, sy) = (x0 + (sub & 1) * 4, y0 + (sub >> 1) * 4);
                    for ty in 0..4 {
                        let y = sy + ty;
                        if y >= h { break; }
                        let line = s[4 + ty] as u32;
                        for tx in 0..4 {
                            let x = sx + tx;
                            if x >= w { break; }
                            v[y * w + x] = pal[((line >> (6 - (tx << 1))) & 3 | hi) as usize];
                        }
                    }
                }
                continue;
            }
            for ty in 0..bh {
                let y = y0 + ty;
                if y >= h { break; }
                let row = &mut v[y * w..y * w + w];
                for tx in 0..bw {
                    let x = x0 + tx;
                    if x >= w { break; }
                    row[x] = match F {
                        0 | 8 => {
                            let off = (ty << 3) + tx;
                            let i = (blk[off >> 1] >> if off & 1 != 0 { 0 } else { 4 }) & 0xF;
                            if F == 8 { palette(tlut, i as usize, tlut_fmt) } else { let i = c4(i as u32); [i, i, i, i] }
                        }
                        1 | 2 | 9 => {
                            let b = blk[(ty << 3) + tx];
                            match F { 1 => [b, b, b, b], 2 => { let l = c4(b as u32 & 0xF); [l, l, l, c4(b as u32 >> 4)] } _ => palette(tlut, b as usize, tlut_fmt) }
                        }
                        6 => { let o = ((ty << 2) + tx) << 1; [blk[o + 1], blk[o + 32], blk[o + 33], blk[o]] }
                        _ => {
                            let o = ((ty << 2) + tx) << 1;
                            let (a, b) = (blk[o], blk[o + 1]);
                            match F {
                                3 => [b, b, b, a],
                                4 => rgb565(u16::from_be_bytes([a, b])),
                                5 => rgb5a3(u16::from_be_bytes([a, b])),
                                _ => palette(tlut, (u16::from_be_bytes([a, b]) & 0x3FFF) as usize, tlut_fmt),
                            }
                        }
                    };
                }
            }
        }
    }
}

#[cfg(test)]
#[test]
fn block_decoding_gives_the_texels_of_decode_texel() {
    let mut ram = vec![0u8; 1 << 16];
    for (i, b) in ram.iter_mut().enumerate() { *b = (i as u32).wrapping_mul(2654435761).rotate_right(11) as u8; }
    let mut tmem = vec![0u8; TMEM_SIZE];
    for (i, b) in tmem.iter_mut().enumerate() { *b = (i as u32).wrapping_mul(40503).rotate_right(5) as u8; }
    for fmt in [0u32, 1, 2, 3, 4, 5, 6, 8, 9, 0xA, 0xE, 7] {
        for (w, h) in [(1, 1), (13, 7), (8, 4), (64, 33), (3, 100)] {
            for tlut_fmt in 0..3 {
                // (the last one runs past the end of memory)
                // (CMPR also with its two colours equal in every sub-block: the 3-colour mode)
                let mut same = ram.clone();
                for c in same.chunks_exact_mut(8) { c[2] = c[0]; c[3] = c[1]; }
                for (base, mem) in [(0x100usize, &ram), (ram.len() - 300, &ram), (0x100, &same)] {
                    let img = &mem[base..];
                    let tlut = &tmem[0x200 * 9..];
                    let mut v = Vec::new();
                    let f = match fmt { 0 => decode_rows::<0>, 1 => decode_rows::<1>, 2 => decode_rows::<2>, 3 => decode_rows::<3>, 4 => decode_rows::<4>,
                        5 => decode_rows::<5>, 6 => decode_rows::<6>, 8 => decode_rows::<8>, 9 => decode_rows::<9>, 0xA => decode_rows::<0xA>, 0xE => decode_rows::<0xE>, _ => decode_rows::<0xF> };
                    f(img, w - 1, h - 1, tlut, tlut_fmt, &mut v);
                    for y in 0..h { for x in 0..w {
                        assert_eq!(v[(y * w + x) as usize], decode_texel(img, x, y, w - 1, fmt, tlut, tlut_fmt), "fmt {fmt:X} {w}x{h} at {x},{y} base {base:X}");
                    } }
                }
            }
        }
    }
}

fn wrap(c: i32, mode: u32, size: i32) -> i32 {
    match mode {
        0 => c.clamp(0, size - 1),
        1 => c & (size - 1),
        2 => { let c = if c & size != 0 { !c } else { c }; c & (size - 1) }
        _ => c.clamp(0, size - 1),
    }
}

/// What a sample needs: the texture unit's registers and memory
#[derive(Clone, Copy)]
pub struct Unit<'a> {
    pub mode0: u32,
    pub mode1: u32,
    pub image0: u32,
    pub image1: u32,
    pub image2: u32,
    pub image3: u32,
    pub tlut: u32,
    pub ram: &'a [u8],
    pub tmem: &'a [u8],
    /// this texture decoded ahead (from the cache), when it is
    pub decoded: Option<&'a Decoded>,
}

/// A texture's levels decoded to RGBA: (width, texels) each
pub struct Decoded {
    /// (width, height, texels) of each level
    pub levels: Vec<(usize, usize, Vec<[u8; 4]>)>,
}

impl Unit<'_> {
    /// (s, t) in 1/128 texel units; lod in 1/16 steps
    pub fn sample(&self, s: i32, t: i32, lod: i32, linear: bool) -> [u8; 4] {
        let mipmode = self.mode0 >> 5 & 3;
        let frac = lod & 0xF;
        let mut base = 0;
        let mut mip_linear = false;
        if lod > 0 && mipmode != 0 {
            base = lod >> 4;
            mip_linear = frac != 0 && mipmode == 2;
            if mipmode == 1 && frac >= 8 { base += 1; }
        }
        if mip_linear {
            let a = self.sample_mip(s, t, base, linear);
            let b = self.sample_mip(s, t, base + 1, linear);
            let mut o = [0u8; 4];
            for i in 0..4 { o[i] = ((a[i] as i32 * (16 - frac) + b[i] as i32 * frac) >> 4) as u8; }
            o
        } else {
            self.sample_mip(s, t, base, linear)
        }
    }

    /// Level `mip`'s size (width - 1, height - 1) and its texel fetch
    fn level(&self, mip: i32) -> (i32, i32, impl Fn(i32, i32) -> [u8; 4] + '_) {
        let fmt = self.image0 >> 20 & 0xF;
        let mut wm1 = (self.image0 & 0x3FF) as i32;
        let mut hm1 = (self.image0 >> 10 & 0x3FF) as i32;
        let tlut_fmt = self.tlut >> 10 & 3;
        let tlut = &self.tmem[((self.tlut & 0x3FF) << 9) as usize..];
        let manual = self.image1 >> 21 & 1 != 0;
        let offset = self.level_offset(mip);
        wm1 >>= mip.max(0);
        hm1 >>= mip.max(0);
        let ram_base = ((self.image3 & 0xFF_FFFF) << 5) as usize & 0x01FF_FFFF;
        let even = ((self.image1 & 0x7FFF) << 5) as usize;
        let odd = ((self.image2 & 0x7FFF) << 5) as usize;
        let img: &[u8] = if manual { self.tmem.get(even + offset..).unwrap_or(&[]) } else { self.ram.get(ram_base + offset..).unwrap_or(&[]) };
        let tmem = self.tmem;
        let texel = move |x: i32, y: i32| -> [u8; 4] {
            if manual && fmt == 6 {
                // RGBA8 preloaded: AR in the even bank, GB in the odd
                let base = (((y >> 2) * ((wm1 >> 2) + 1) + (x >> 2)) << 4) as usize;
                let o = (base + (((y & 3) << 2) + (x & 3)) as usize) << 1;
                let ar = |k: usize| tmem[(even + o + k) & (TMEM_SIZE - 1)];
                let gb = |k: usize| tmem[(odd + o + k) & (TMEM_SIZE - 1)];
                [ar(1), gb(0), gb(1), ar(0)]
            } else {
                decode_texel(img, x, y, wm1, fmt, tlut, tlut_fmt)
            }
        };
        (wm1, hm1, texel)
    }

    /// Where level `mip` starts, in bytes from level 0
    fn level_offset(&self, mip: i32) -> usize {
        let fmt = self.image0 >> 20 & 0xF;
        let (bw, bh) = block_size(fmt);
        let bits = texel_bits(fmt);
        let (mut mw, mut mh) = ((self.image0 & 0x3FF) + 1, (self.image0 >> 10 & 0x3FF) + 1);
        let mut offset = 0usize;
        for _ in 0..mip.max(0) {
            // (as Dolphin: at least a block each way)
            let (w, h) = (mw.max(bw), mh.max(bh));
            offset += (w * h * bits / 8) as usize;
            mw >>= 1;
            mh >>= 1;
        }
        offset
    }

    /// The levels a sample can reach (from the LOD clamp and the mip mode)
    pub fn levels(&self) -> i32 {
        if self.mode0 >> 5 & 3 == 0 { return 1; }
        let maxlod = (self.mode1 >> 8 & 0xFF) as i32;
        // (mode 1 rounds up a level; linear mixes in the next)
        (maxlod >> 4) + 2
    }

    /// Decode levels 0 .. n
    pub fn decode(&self, n: i32) -> Decoded {
        let levels = (0..n).map(|mip| {
            let (wm1, hm1, texel) = self.level(mip);
            let (w, h) = (wm1 as usize + 1, hm1 as usize + 1);
            let mut v = Vec::with_capacity(w * h);
            if self.image1 >> 21 & 1 != 0 {
                for y in 0..h as i32 { for x in 0..w as i32 { v.push(texel(x, y)); } }
            } else {
                // (from RAM: a loop made for each format, the same texels as level()'s)
                let (img, tlut, tlut_fmt) = self.level_source(mip);
                let f = match self.image0 >> 20 & 0xF {
                    0 => decode_rows::<0>, 1 => decode_rows::<1>, 2 => decode_rows::<2>, 3 => decode_rows::<3>,
                    4 => decode_rows::<4>, 5 => decode_rows::<5>, 6 => decode_rows::<6>, 8 => decode_rows::<8>,
                    9 => decode_rows::<9>, 0xA => decode_rows::<0xA>, 0xE => decode_rows::<0xE>, _ => decode_rows::<0xF>,
                };
                f(img, wm1, hm1, tlut, tlut_fmt, &mut v);
            }
            (w, h, v)
        }).collect();
        Decoded { levels }
    }

    /// A RAM level's bytes and the palette, as level() reads them
    fn level_source(&self, mip: i32) -> (&[u8], &[u8], u32) {
        let ram_base = ((self.image3 & 0xFF_FFFF) << 5) as usize & 0x01FF_FFFF;
        let img: &[u8] = self.ram.get(ram_base + self.level_offset(mip)..).unwrap_or(&[]);
        (img, &self.tmem[((self.tlut & 0x3FF) << 9) as usize..], self.tlut >> 10 & 3)
    }

    /// The bytes levels 0 .. n read: each level's whole blocks from its offset
    pub fn source_len(&self, n: i32) -> usize {
        let fmt = self.image0 >> 20 & 0xF;
        let (bw, bh) = block_size(fmt);
        let block = if fmt == 6 { 64 } else { 32 };
        let (wm1, hm1) = ((self.image0 & 0x3FF) as usize, (self.image0 >> 10 & 0x3FF) as usize);
        (0..n.max(1)).map(|l| {
            let (w, h) = ((wm1 >> l) + 1, (hm1 >> l) + 1);
            self.level_offset(l) + w.div_ceil(bw as usize) * h.div_ceil(bh as usize) * block
        }).max().unwrap_or(0)
    }

    /// The bytes decoding reads (for the cache's check): the image's levels, its palette
    pub fn source_hash(&self, n: i32) -> u64 {
        let fmt = self.image0 >> 20 & 0xF;
        let (bw, bh) = block_size(fmt);
        let (wm1, hm1) = ((self.image0 & 0x3FF) as usize, (self.image0 >> 10 & 0x3FF) as usize);
        let block = if fmt == 6 { 64 } else { 32 };
        let len = if GENEROUS_HASH.load(std::sync::atomic::Ordering::Relaxed) {
            self.level_offset(n) + ((wm1 / bw as usize) + 1) * ((hm1 / bh as usize) + 1) * block
        } else { self.source_len(n) };
        let ram_base = ((self.image3 & 0xFF_FFFF) << 5) as usize & 0x01FF_FFFF;
        let img = self.ram.get(ram_base..(ram_base + len).min(self.ram.len())).unwrap_or(&[]);
        let tlut = ((self.tlut & 0x3FF) << 9) as usize;
        let entries = match fmt { 8 => 16, 9 => 256, 0xA => 16384, _ => 0 };
        let pal = self.tmem.get(tlut..(tlut + entries * 2).min(TMEM_SIZE)).unwrap_or(&[]);
        let mut h = 0x9E37_79B9_7F4A_7C15u64 ^ len as u64;
        for part in [img, pal] {
            let mut ch = part.chunks_exact(8);
            for c in &mut ch { h = (h ^ u64::from_le_bytes(c.try_into().unwrap())).wrapping_mul(0x100000001b3).rotate_left(23); }
            for &b in ch.remainder() { h = (h ^ b as u64).wrapping_mul(0x100000001b3); }
            h = h.rotate_left(7) ^ part.len() as u64;
        }
        h
    }

    fn sample_mip(&self, mut s: i32, mut t: i32, mip: i32, linear: bool) -> [u8; 4] {
        if mip > 0 { s >>= mip; t >>= mip; }
        if let Some((w, h, v)) = self.decoded.and_then(|d| d.levels.get(mip.max(0) as usize)) {
            let (wm1, hm1) = (*w as i32 - 1, *h as i32 - 1);
            return self.filter(s, t, wm1, hm1, linear, |x, y| v[y as usize * w + x as usize]);
        }
        let (wm1, hm1, texel) = self.level(mip);
        self.filter(s, t, wm1, hm1, linear, texel)
    }

    #[inline(always)]
    fn filter(&self, mut s: i32, mut t: i32, wm1: i32, hm1: i32, linear: bool, texel: impl Fn(i32, i32) -> [u8; 4]) -> [u8; 4] {
        let (ws, wt) = (self.mode0 & 3, self.mode0 >> 2 & 3);
        if linear {
            // (wrapping, as Dolphin: a NaN coordinate's 0x80000000 becomes a large positive one)
            s = s.wrapping_sub(64);
            t = t.wrapping_sub(64);
            let (fs, ft) = (s & 0x7F, t & 0x7F);
            let (s0, t0) = (wrap(s >> 7, ws, wm1 + 1), wrap(t >> 7, wt, hm1 + 1));
            let (s1, t1) = (wrap((s >> 7) + 1, ws, wm1 + 1), wrap((t >> 7) + 1, wt, hm1 + 1));
            let (a, b, c, d) = (texel(s0, t0), texel(s1, t0), texel(s0, t1), texel(s1, t1));
            let mut o = [0u8; 4];
            for i in 0..4 {
                let v = a[i] as i32 * (128 - fs) * (128 - ft) + b[i] as i32 * fs * (128 - ft)
                    + c[i] as i32 * (128 - fs) * ft + d[i] as i32 * fs * ft;
                o[i] = (v >> 14) as u8;
            }
            o
        } else {
            texel(wrap(s >> 7, ws, wm1 + 1), wrap(t >> 7, wt, hm1 + 1))
        }
    }
}
