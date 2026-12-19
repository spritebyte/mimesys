//! RDP 4 KB Texture Memory (TMEM), 8 Tile descriptors, Load_TLUT/Load_Block/Load_Tile,
//! and point / 2x2 bilinear texel sampling across all N64 formats.

use serde::{Deserialize, Serialize};

pub const TMEM_SIZE: usize = 4096;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct Tile {
    pub format: u8, // 0=RGBA, 1=YUV, 2=CI, 3=IA, 4=I
    pub size: u8,   // 0=4b, 1=8b, 2=16b, 3=32b
    pub line: u16,  // 64-bit words per row
    pub tmem: u16,  // 64-bit word base offset in TMEM
    pub palette: u8,
    pub ct: bool,
    pub mt: bool,
    pub mask_t: u8,
    pub shift_t: u8,
    pub cs: bool,
    pub ms: bool,
    pub mask_s: u8,
    pub shift_s: u8,
    pub sl: u16, // 10.2 fixed
    pub tl: u16,
    pub sh: u16,
    pub th: u16,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }
    pub const ZERO: Self = Self { r: 0, g: 0, b: 0, a: 0 };
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Tmem {
    #[serde(with = "serde_bytes")]
    pub data: Vec<u8>,
    pub tiles: [Tile; 8],
}

impl Default for Tmem {
    fn default() -> Self {
        Self::new()
    }
}

impl Tmem {
    pub fn new() -> Self {
        Self {
            data: vec![0; TMEM_SIZE],
            tiles: [Tile::default(); 8],
        }
    }

    pub fn reset(&mut self) {
        self.data.fill(0);
        self.tiles = [Tile::default(); 8];
    }

    pub fn set_tile(&mut self, w: u64) {
        let idx = ((w >> 24) & 7) as usize;
        let t = &mut self.tiles[idx];
        t.format = ((w >> 53) & 7) as u8;
        t.size = ((w >> 51) & 3) as u8;
        t.line = ((w >> 41) & 0x1FF) as u16;
        t.tmem = ((w >> 32) & 0x1FF) as u16;
        t.palette = ((w >> 20) & 0xF) as u8;
        t.ct = (w & (1 << 19)) != 0;
        t.mt = (w & (1 << 18)) != 0;
        t.mask_t = ((w >> 14) & 0xF) as u8;
        t.shift_t = ((w >> 10) & 0xF) as u8;
        t.cs = (w & (1 << 9)) != 0;
        t.ms = (w & (1 << 8)) != 0;
        t.mask_s = ((w >> 4) & 0xF) as u8;
        t.shift_s = (w & 0xF) as u8;
    }

    pub fn set_tile_size(&mut self, w: u64) {
        let idx = ((w >> 24) & 7) as usize;
        let t = &mut self.tiles[idx];
        t.sl = ((w >> 44) & 0xFFF) as u16;
        t.tl = ((w >> 32) & 0xFFF) as u16;
        t.sh = ((w >> 12) & 0xFFF) as u16;
        t.th = (w & 0xFFF) as u16;
    }

    /// `Load_TLUT` (`0x30`): copies 16-bit palette entries, quadrupled into 64-bit TMEM words.
    pub fn load_tlut(&mut self, w: u64, tex_addr: u32, tex_width: u32, rdram: &[u8]) {
        let sl = ((w >> 44) & 0xFFF) as u32;
        let tl = ((w >> 32) & 0xFFF) as u32;
        let idx = ((w >> 24) & 7) as usize;
        let sh = ((w >> 12) & 0xFFF) as u32;
        let th = (w & 0xFFF) as u32;

        let t = &mut self.tiles[idx];
        t.sl = sl as u16;
        t.tl = tl as u16;
        t.sh = sh as u16;
        t.th = th as u16;

        let count = ((sh >> 2).saturating_sub(sl >> 2)) + 1;
        let src_start = tex_addr as usize + (((tl >> 2) * tex_width + (sl >> 2)) as usize) * 2;
        let mut dst = (t.tmem as usize) * 8;
        let mask = rdram.len() - 1;

        for i in 0..count as usize {
            let s = (src_start + i * 2) & mask;
            let hi = rdram[s];
            let lo = rdram[(s + 1) & mask];
            for rep in 0..4 {
                let d = (dst + rep * 2) & (TMEM_SIZE - 1);
                self.data[d] = hi;
                self.data[(d + 1) & (TMEM_SIZE - 1)] = lo;
            }
            dst += 8;
        }
    }

    /// `Load_Block` (`0x33`): linear RDRAM -> TMEM transfer with hardware DXT odd-row swapping.
    pub fn load_block(&mut self, w: u64, tex_addr: u32, tex_format: u8, tex_size: u8, tex_width: u32, rdram: &[u8]) {
        let sl = ((w >> 44) & 0xFFF) as u32;
        let tl = ((w >> 32) & 0xFFF) as u32;
        let idx = ((w >> 24) & 7) as usize;
        let sh = ((w >> 12) & 0xFFF) as u32;
        let dxt = (w & 0xFFF) as u32;

        let t = &mut self.tiles[idx];
        t.sl = sl as u16;
        t.tl = tl as u16;
        t.sh = sh as u16;
        t.th = dxt as u16;

        let texels = sh.saturating_sub(sl) + 1;
        let bytes = match tex_size {
            0 => (texels + 1) / 2,
            1 => texels,
            2 => texels * 2,
            _ => texels * 4,
        };
        let words8 = ((bytes + 7) / 8).min(512) as usize;
        let row_bytes = match tex_size {
            0 => (tex_width + 1) / 2,
            1 => tex_width,
            2 => tex_width * 2,
            _ => tex_width * 4,
        };
        let sl_bytes = match tex_size {
            0 => sl / 2,
            1 => sl,
            2 => sl * 2,
            _ => sl * 4,
        };

        let src_base = tex_addr as usize + (tl * row_bytes + sl_bytes) as usize;
        let tmem_base = (t.tmem as usize) * 8;
        let rmask = rdram.len() - 1;
        let mut t_acc = 0u32;

        if tex_size == 3 {
            // RGBA32 splits RG into low 2 KB bank and BA into high 2 KB bank
            for q in 0..words8 {
                let odd_xor = if (t_acc & 0x800) != 0 { 4 } else { 0 };
                let s = src_base + q * 8;
                let lo_off = ((tmem_base + q * 4) & 0x7FF) ^ odd_xor;
                let hi_off = 0x800 | (((tmem_base + q * 4) & 0x7FF) ^ odd_xor);
                self.data[lo_off] = rdram[s & rmask];
                self.data[lo_off + 1] = rdram[(s + 1) & rmask];
                self.data[hi_off] = rdram[(s + 2) & rmask];
                self.data[hi_off + 1] = rdram[(s + 3) & rmask];
                self.data[lo_off + 2] = rdram[(s + 4) & rmask];
                self.data[lo_off + 3] = rdram[(s + 5) & rmask];
                self.data[hi_off + 2] = rdram[(s + 6) & rmask];
                self.data[hi_off + 3] = rdram[(s + 7) & rmask];
                t_acc = t_acc.wrapping_add(dxt);
            }
        } else if tex_format == 1 && tex_size == 2 {
            // YUV16 splits U/V into low 2 KB bank and Y0/Y1 into high 2 KB bank
            for q in 0..words8 {
                let odd_xor = if (t_acc & 0x800) != 0 { 4 } else { 0 };
                let s = src_base + q * 8;
                let lo_off = ((tmem_base + q * 4) & 0x7FF) ^ odd_xor;
                let hi_off = 0x800 | (((tmem_base + q * 4) & 0x7FF) ^ odd_xor);
                self.data[lo_off] = rdram[s & rmask];
                self.data[hi_off] = rdram[(s + 1) & rmask];
                self.data[lo_off + 1] = rdram[(s + 2) & rmask];
                self.data[hi_off + 1] = rdram[(s + 3) & rmask];
                self.data[lo_off + 2] = rdram[(s + 4) & rmask];
                self.data[hi_off + 2] = rdram[(s + 5) & rmask];
                self.data[lo_off + 3] = rdram[(s + 6) & rmask];
                self.data[hi_off + 3] = rdram[(s + 7) & rmask];
                t_acc = t_acc.wrapping_add(dxt);
            }
        } else {
            for q in 0..words8 {
                let odd_xor = if (t_acc & 0x800) != 0 { 4 } else { 0 };
                let s = src_base + q * 8;
                let d_base = (tmem_base + q * 8) & (TMEM_SIZE - 1);
                for b in 0..8 {
                    let d = (d_base + (b ^ odd_xor)) & (TMEM_SIZE - 1);
                    self.data[d] = rdram[(s + b) & rmask];
                }
                t_acc = t_acc.wrapping_add(dxt);
            }
        }
    }

    /// `Load_Tile` (`0x34`): 2D sub-rectangle RDRAM -> TMEM transfer with odd-row word swap.
    pub fn load_tile(&mut self, w: u64, tex_addr: u32, tex_format: u8, tex_size: u8, tex_width: u32, rdram: &[u8]) {
        let sl = ((w >> 44) & 0xFFF) as u32;
        let tl = ((w >> 32) & 0xFFF) as u32;
        let idx = ((w >> 24) & 7) as usize;
        let sh = ((w >> 12) & 0xFFF) as u32;
        let th = (w & 0xFFF) as u32;

        let t = &mut self.tiles[idx];
        t.sl = sl as u16;
        t.tl = tl as u16;
        t.sh = sh as u16;
        t.th = th as u16;

        let x0 = (sl >> 2) as usize;
        let y0 = (tl >> 2) as usize;
        let x1 = (sh >> 2) as usize;
        let y1 = (th >> 2) as usize;
        if x1 < x0 || y1 < y0 {
            return;
        }
        let w_px = x1 - x0 + 1;
        let h_px = y1 - y0 + 1;
        let line_bytes = (t.line as usize) * 8;
        let tmem_base = (t.tmem as usize) * 8;
        let rmask = rdram.len() - 1;

        for row in 0..h_px {
            let odd_xor = if (row & 1) != 0 { 4 } else { 0 };
            let sy = y0 + row;
            if tex_size == 3 {
                let row_dst = tmem_base + row * line_bytes;
                let src_row = tex_addr as usize + (sy * tex_width as usize + x0) * 4;
                for x in 0..w_px {
                    let s = src_row + x * 4;
                    let off = ((row_dst + x * 2) & 0x7FF) ^ odd_xor;
                    self.data[off] = rdram[s & rmask];
                    self.data[(off + 1) & 0x7FF] = rdram[(s + 1) & rmask];
                    self.data[0x800 | off] = rdram[(s + 2) & rmask];
                    self.data[0x800 | ((off + 1) & 0x7FF)] = rdram[(s + 3) & rmask];
                }
            } else if tex_format == 1 && tex_size == 2 {
                let row_dst = tmem_base + row * line_bytes;
                let src_row = tex_addr as usize + (sy * tex_width as usize + x0) * 2;
                let mut x = 0usize;
                while x + 1 < w_px {
                    let s = src_row + x * 2;
                    let off = ((row_dst + x) & 0x7FF) ^ odd_xor;
                    self.data[off] = rdram[s & rmask];
                    self.data[0x800 | off] = rdram[(s + 1) & rmask];
                    self.data[(off + 1) & 0x7FF] = rdram[(s + 2) & rmask];
                    self.data[0x800 | ((off + 1) & 0x7FF)] = rdram[(s + 3) & rmask];
                    x += 2;
                }
            } else {
                let copy_bytes = match tex_size {
                    0 => (w_px + 1) / 2,
                    1 => w_px,
                    _ => w_px * 2,
                };
                let src_row = match tex_size {
                    0 => tex_addr as usize + (sy * tex_width as usize + x0) / 2,
                    1 => tex_addr as usize + sy * tex_width as usize + x0,
                    _ => tex_addr as usize + (sy * tex_width as usize + x0) * 2,
                };
                let row_dst = tmem_base + row * line_bytes;
                for b in 0..copy_bytes {
                    let d = (row_dst + (b ^ odd_xor)) & (TMEM_SIZE - 1);
                    self.data[d] = rdram[(src_row + b) & rmask];
                }
            }
        }
    }

    #[inline]
    fn shift_coord(c: i32, shift: u8) -> i32 {
        if shift == 0 {
            c
        } else if shift <= 10 {
            c >> shift
        } else {
            c << (16 - shift)
        }
    }

    #[inline]
    fn wrap_coord(mut c: i32, lo_10_2: u16, hi_10_2: u16, clamp: bool, mirror: bool, mask: u8) -> i32 {
        let max_c = ((hi_10_2 >> 2) as i32) - ((lo_10_2 >> 2) as i32);
        if clamp || mask == 0 {
            if c < 0 {
                c = 0;
            } else if c > max_c {
                c = max_c.max(0);
            }
        }
        if mask != 0 {
            let m = mask.min(10);
            let wrap = 1i32 << m;
            if mirror && (c & wrap) != 0 {
                c = !c;
            }
            c &= wrap - 1;
        }
        c
    }

    /// Fetch one texel at integer tile-relative `(s, t)` (already wrapped/clamped).
    pub fn fetch_texel(&self, tile_idx: usize, s: i32, t: i32, tlut_en: bool, tlut_ia16: bool) -> Rgba {
        let tile = &self.tiles[tile_idx & 7];
        let odd_xor = if (t & 1) != 0 { 4 } else { 0 };
        let row_base = (tile.tmem as usize) * 8 + (t as usize) * (tile.line as usize) * 8;
        let su = s as usize;

        if tlut_en || tile.format == 2 {
            // Color-Indexed (CI4 / CI8) or TLUT-enabled texture
            let idx = match tile.size {
                0 => {
                    let b = self.data[(row_base + ((su >> 1) ^ odd_xor)) & (TMEM_SIZE - 1)];
                    let nib = if (su & 1) == 0 { b >> 4 } else { b & 0xF };
                    ((tile.palette as usize) << 4) | (nib as usize)
                }
                1 => {
                    self.data[(row_base + (su ^ odd_xor)) & (TMEM_SIZE - 1)] as usize
                }
                _ => {
                    let o = (row_base + ((su * 2) ^ odd_xor)) & (TMEM_SIZE - 1);
                    self.data[o] as usize
                }
            };
            let tlut_off = (0x800 + idx * 8) & (TMEM_SIZE - 1);
            let raw = u16::from_be_bytes([self.data[tlut_off], self.data[tlut_off + 1]]);
            return if tlut_ia16 { decode_ia16(raw) } else { decode_rgba16(raw) };
        }

        match (tile.format, tile.size) {
            // RGBA16
            (0, 2) => {
                let o = (row_base + ((su * 2) ^ odd_xor)) & (TMEM_SIZE - 1);
                let raw = u16::from_be_bytes([self.data[o], self.data[(o + 1) & (TMEM_SIZE - 1)]]);
                decode_rgba16(raw)
            }
            // RGBA32 (split low/high 2 KB TMEM banks)
            (0, 3) => {
                let o = ((row_base + su * 2) & 0x7FF) ^ odd_xor;
                let r = self.data[o];
                let g = self.data[(o + 1) & 0x7FF];
                let b = self.data[0x800 | o];
                let a = self.data[0x800 | ((o + 1) & 0x7FF)];
                Rgba::new(r, g, b, a)
            }
            // YUV16 (U/V in low 2 KB bank, Y in high 2 KB bank)
            (1, _) => {
                let pair = su & !1;
                let uv_off = ((row_base + pair) & 0x7FF) ^ odd_xor;
                let y_off = 0x800 | (((row_base + su) & 0x7FF) ^ odd_xor);
                let u = self.data[uv_off] as i8 as i32;
                let v = self.data[(uv_off + 1) & 0x7FF] as i8 as i32;
                let y = self.data[y_off] as i32;
                let r = (y + ((359 * v) >> 8)).clamp(0, 255) as u8;
                let g = (y - ((88 * u + 183 * v) >> 8)).clamp(0, 255) as u8;
                let b = (y + ((454 * u) >> 8)).clamp(0, 255) as u8;
                Rgba::new(r, g, b, 255)
            }
            // IA4 (3-bit intensity + 1-bit alpha)
            (3, 0) => {
                let b = self.data[(row_base + ((su >> 1) ^ odd_xor)) & (TMEM_SIZE - 1)];
                let nib = if (su & 1) == 0 { b >> 4 } else { b & 0xF };
                let i3 = (nib >> 1) & 7;
                let i = (i3 << 5) | (i3 << 2) | (i3 >> 1);
                let a = if (nib & 1) != 0 { 255 } else { 0 };
                Rgba::new(i, i, i, a)
            }
            // IA8 (4-bit intensity + 4-bit alpha)
            (3, 1) => {
                let b = self.data[(row_base + (su ^ odd_xor)) & (TMEM_SIZE - 1)];
                let i = (b & 0xF0) | (b >> 4);
                let a = ((b & 0x0F) << 4) | (b & 0x0F);
                Rgba::new(i, i, i, a)
            }
            // IA16
            (3, 2) => {
                let o = (row_base + ((su * 2) ^ odd_xor)) & (TMEM_SIZE - 1);
                let raw = u16::from_be_bytes([self.data[o], self.data[(o + 1) & (TMEM_SIZE - 1)]]);
                decode_ia16(raw)
            }
            // I4
            (4, 0) => {
                let b = self.data[(row_base + ((su >> 1) ^ odd_xor)) & (TMEM_SIZE - 1)];
                let nib = if (su & 1) == 0 { b >> 4 } else { b & 0xF };
                let i = (nib << 4) | nib;
                Rgba::new(i, i, i, i)
            }
            // I8
            (4, 1) => {
                let i = self.data[(row_base + (su ^ odd_xor)) & (TMEM_SIZE - 1)];
                Rgba::new(i, i, i, i)
            }
            // Fallback (16-bit RGBA)
            _ => {
                let o = (row_base + ((su * 2) ^ odd_xor)) & (TMEM_SIZE - 1);
                let raw = u16::from_be_bytes([self.data[o], self.data[(o + 1) & (TMEM_SIZE - 1)]]);
                decode_rgba16(raw)
            }
        }
    }

    /// Sample tile `tile_idx` at `s_10_5`, `t_10_5` (signed 10.5 fixed-point texels).
    pub fn sample(
        &self,
        tile_idx: usize,
        s_10_5: i32,
        t_10_5: i32,
        bilinear: bool,
        tlut_en: bool,
        tlut_ia16: bool,
    ) -> Rgba {
        let tile = &self.tiles[tile_idx & 7];
        let ss = Self::shift_coord(s_10_5, tile.shift_s) - ((tile.sl as i32) << 3);
        let tt = Self::shift_coord(t_10_5, tile.shift_t) - ((tile.tl as i32) << 3);

        if !bilinear {
            let si = Self::wrap_coord(ss >> 5, tile.sl, tile.sh, tile.cs, tile.ms, tile.mask_s);
            let ti = Self::wrap_coord(tt >> 5, tile.tl, tile.th, tile.ct, tile.mt, tile.mask_t);
            return self.fetch_texel(tile_idx, si, ti, tlut_en, tlut_ia16);
        }

        // N64 3-point bilinear filter (s, t shifted by -0.5 texel = -16 in s10.5)
        let s_adj = ss - 16;
        let t_adj = tt - 16;
        let s0 = s_adj >> 5;
        let t0 = t_adj >> 5;
        let fs = (s_adj & 31) as u32;
        let ft = (t_adj & 31) as u32;

        let s0w = Self::wrap_coord(s0, tile.sl, tile.sh, tile.cs, tile.ms, tile.mask_s);
        let s1w = Self::wrap_coord(s0 + 1, tile.sl, tile.sh, tile.cs, tile.ms, tile.mask_s);
        let t0w = Self::wrap_coord(t0, tile.tl, tile.th, tile.ct, tile.mt, tile.mask_t);
        let t1w = Self::wrap_coord(t0 + 1, tile.tl, tile.th, tile.ct, tile.mt, tile.mask_t);

        let c00 = self.fetch_texel(tile_idx, s0w, t0w, tlut_en, tlut_ia16);
        let c10 = self.fetch_texel(tile_idx, s1w, t0w, tlut_en, tlut_ia16);
        let c01 = self.fetch_texel(tile_idx, s0w, t1w, tlut_en, tlut_ia16);
        let c11 = self.fetch_texel(tile_idx, s1w, t1w, tlut_en, tlut_ia16);

        let w00 = (32 - fs) * (32 - ft);
        let w10 = fs * (32 - ft);
        let w01 = (32 - fs) * ft;
        let w11 = fs * ft;

        let lerp = |a: u8, b: u8, c: u8, d: u8| -> u8 {
            ((a as u32 * w00 + b as u32 * w10 + c as u32 * w01 + d as u32 * w11 + 512) >> 10) as u8
        };
        Rgba::new(
            lerp(c00.r, c10.r, c01.r, c11.r),
            lerp(c00.g, c10.g, c01.g, c11.g),
            lerp(c00.b, c10.b, c01.b, c11.b),
            lerp(c00.a, c10.a, c01.a, c11.a),
        )
    }
}

#[inline]
pub fn decode_rgba16(raw: u16) -> Rgba {
    let r5 = ((raw >> 11) & 0x1F) as u8;
    let g5 = ((raw >> 6) & 0x1F) as u8;
    let b5 = ((raw >> 1) & 0x1F) as u8;
    Rgba::new(
        (r5 << 3) | (r5 >> 2),
        (g5 << 3) | (g5 >> 2),
        (b5 << 3) | (b5 >> 2),
        if (raw & 1) != 0 { 255 } else { 0 },
    )
}

#[inline]
pub fn encode_rgba16(c: Rgba) -> u16 {
    (((c.r as u16) & 0xF8) << 8)
        | (((c.g as u16) & 0xF8) << 3)
        | (((c.b as u16) & 0xF8) >> 2)
        | if c.a >= 128 { 1 } else { 0 }
}

#[inline]
fn decode_ia16(raw: u16) -> Rgba {
    let i = (raw >> 8) as u8;
    let a = raw as u8;
    Rgba::new(i, i, i, a)
}
