//! The embedded framebuffer (640x528 colour + depth), blending / logic ops / dither, the
//! depth test, clears, and copies out to RAM: to the XFB (YUYV, vertical filter, gamma,
//! y scale) and to textures (every copy format, intensity conversion, half scale, depth).
//! After Dolphin's SWEfbInterface.cpp, TextureEncoder.cpp, CopyRegion.h and BPStructs.cpp
//! (GPL-2.0-or-later).

use super::texture::{c6, TMEM_SIZE};

pub const EFB_W: usize = 640;
pub const EFB_H: usize = 528;

pub struct Efb {
    /// as Dolphin keeps it: RGB8 = R<<16|G<<8|B, RGBA6 = R6<<18|G6<<12|B6<<6|A6
    pub color: Vec<u32>,
    pub depth: Vec<u32>,
}

/// pixel formats (PE control bits 0-2)
pub const RGB8_Z24: u32 = 0;
pub const RGBA6_Z24: u32 = 1;
pub const RGB565_Z16: u32 = 2;
pub const Z24: u32 = 3;

impl Efb {
    pub fn new() -> Self { Efb { color: vec![0; EFB_W * EFB_H], depth: vec![0x00FF_FFFF; EFB_W * EFB_H] } }

    fn at(x: usize, y: usize) -> usize { (y.min(EFB_H - 1)) * EFB_W + x.min(EFB_W - 1) }

    /// RGBA
    pub fn get_color(&self, x: usize, y: usize, fmt: u32) -> [u8; 4] {
        let v = self.color[Self::at(x, y)];
        if fmt == RGBA6_Z24 {
            [c6(v >> 18 & 0x3F), c6(v >> 12 & 0x3F), c6(v >> 6 & 0x3F), c6(v & 0x3F)]
        } else {
            [(v >> 16) as u8, (v >> 8) as u8, v as u8, 0xFF]
        }
    }

    pub fn get_depth(&self, x: usize, y: usize) -> u32 { self.depth[Self::at(x, y)] & 0xFF_FFFF }

    fn set(&mut self, x: usize, y: usize, c: [u8; 4], fmt: u32, color: bool, alpha: bool) { self.view().set(x, y, c, fmt, color, alpha) }

    /// The whole EFB as a view (what drawing writes through)
    pub fn view(&mut self) -> EfbView<'_> { EfbView { color: &mut self.color, depth: &mut self.depth, y0: 0 } }

    /// The EFB cut into views of whole rows: bands starting at these rows (the first 0),
    /// the last running to the bottom
    pub fn bands(&mut self, starts: &[usize]) -> Vec<EfbView<'_>> {
        let mut out = Vec::new();
        let (mut color, mut depth): (&mut [u32], &mut [u32]) = (&mut self.color, &mut self.depth);
        for (k, &y0) in starts.iter().enumerate() {
            let rows = starts.get(k + 1).map_or(EFB_H, |&n| n) - y0;
            let (c, cr) = std::mem::take(&mut color).split_at_mut(rows * EFB_W);
            let (d, dr) = std::mem::take(&mut depth).split_at_mut(rows * EFB_W);
            out.push(EfbView { color: c, depth: d, y0 });
            color = cr;
            depth = dr;
        }
        out
    }

    /// BP 52 with its clear bit: the copy rectangle, as the enables allow
    pub fn clear(&mut self, rect: (usize, usize, usize, usize), bp: &[u32; 0x100]) {
        let (l, t, r, b) = rect;
        let fmt = bp[0x43] & 7;
        let bm = bp[0x41];
        let (cu, au, zu) = (bm >> 3 & 1 != 0, bm >> 4 & 1 != 0, bp[0x40] >> 4 & 1 != 0);
        let ar = bp[0x4F];
        let gb = bp[0x50];
        let c = [(ar & 0xFF) as u8, (gb >> 8) as u8, gb as u8, (ar >> 8) as u8];
        let z = bp[0x51] & 0xFF_FFFF;
        for y in t..b.min(EFB_H) {
            for x in l..r.min(EFB_W) {
                if cu || au { self.set(x, y, c, fmt, cu, au); }
                if zu { self.depth[y * EFB_W + x] = z; }
            }
        }
    }

    /// EFB -> XFB: YUYV at `dest` with `stride` bytes between lines
    pub fn copy_to_xfb(&self, ram: &mut [u8], bp: &[u32; 0x100], rect: (usize, usize, usize, usize)) {
        let (l, t, r, b) = rect;
        let fmt = bp[0x43] & 7;
        let trig = bp[0x52];
        let dest = ((bp[0x4B] & 0x00FF_FFFF) << 5) as usize & 0x01FF_FFFF;
        let stride = ((bp[0x4D] & 0x3FF) << 5) as usize;
        let (clamp_top, clamp_bottom) = (trig & 1 != 0, trig >> 1 & 1 != 0);
        let gamma = [1.0f32, 1.7, 2.2, 2.2][(trig >> 7 & 3) as usize];
        let coef = filter_coefficients(bp);
        let ys = bp[0x4E] & 0x1FF;
        let y_scale = if trig >> 10 & 1 != 0 { 256.0 / ys.max(1) as f32 } else { ys as f32 / 256.0 };
        let h = b - t;
        let lines = ((1.0 + (h as f32 - 1.0) * y_scale) as usize).max(1);
        let w = r - l;
        // each source line filtered and converted, then scaled to the destination lines
        let mut src_lines: Vec<Vec<u8>> = Vec::with_capacity(h);
        let mut yuv = vec![[0i32; 3]; w + 2];
        for y in t..b {
            let prev = y.saturating_sub(1).max(if clamp_top { t } else { 0 });
            let next = (y + 1).min(if clamp_bottom { b } else { EFB_H } - 1);
            for (i, x) in (l..r).enumerate() {
                let cs = [self.get_color(x, prev, fmt), self.get_color(x, y, fmt), self.get_color(x, next, fmt)];
                let mut c = [0u8; 3];
                for k in 0..3 {
                    let sum = cs[0][k] as u32 * (coef[0] + coef[1]) + cs[1][k] as u32 * (coef[2] + coef[3] + coef[4]) + cs[2][k] as u32 * (coef[5] + coef[6]);
                    c[k] = (sum >> 6).min(255) as u8;
                }
                if gamma != 1.0 {
                    for v in c.iter_mut() { *v = ((*v as f32 / 255.0).powf(1.0 / gamma) * 255.0).clamp(0.0, 255.0) as u8; }
                }
                yuv[i + 1] = to_yuv(c);
            }
            yuv[0] = yuv[1];
            yuv[w + 1] = yuv[w];
            let mut line = vec![0u8; w * 2];
            let mut i = 1;
            while i + 1 <= w {
                line[(i - 1) * 2] = (yuv[i][0] + 16) as u8;
                line[(i - 1) * 2 + 1] = (128 + ((yuv[i - 1][1] + (yuv[i][1] << 1) + yuv[i + 1][1]) >> 2)) as u8;
                line[i * 2] = (yuv[i + 1][0] + 16) as u8;
                line[i * 2 + 1] = (128 + ((yuv[i - 1][2] + (yuv[i][2] << 1) + yuv[i + 1][2]) >> 2)) as u8;
                i += 2;
            }
            src_lines.push(line);
        }
        for dy in 0..lines {
            // (nearest line, as Dolphin's CopyRegion)
            let sy = (dy as f64 * h as f64 / lines as f64).round() as usize;
            let line = &src_lines[sy.min(h - 1)];
            let a = dest + dy * stride;
            if a + line.len() <= ram.len() { ram[a..a + line.len()].copy_from_slice(line); }
        }
    }

    /// EFB -> texture in RAM, in the copy format's tiling
    pub fn copy_to_texture(&self, ram: &mut [u8], bp: &[u32; 0x100], rect: (usize, usize, usize, usize)) {
        let trig = bp[0x52];
        let fmt = bp[0x43] & 7;
        let tf = trig >> 3 & 0xF;
        let copy_fmt = tf / 2 + (tf & 1) * 8;
        let half = trig >> 9 & 1 != 0;
        let yuv = trig >> 15 & 1 != 0 && trig >> 16 & 1 != 0;
        let depth = fmt == Z24;
        let dest = ((bp[0x4B] & 0x00FF_FFFF) << 5) as usize & 0x01FF_FFFF;
        let stride = ((bp[0x4D] & 0x3FF) << 5) as usize;
        let (l, t, _, _) = rect;
        let sw = (bp[0x4A] & 0x3FF) >> half as u32;
        let shh = (bp[0x4A] >> 10 & 0x3FF) >> half as u32;
        // the source texel as bytes [c0 c1 c2 a] = B G R A, or for depth Z low / mid / high
        let src = |x: u32, y: u32| -> [u8; 4] {
            let sc = |xx: usize, yy: usize| -> [u8; 4] {
                if depth { let z = self.get_depth(xx, yy); [z as u8, (z >> 8) as u8, (z >> 16) as u8, 0xFF] }
                else { let c = self.get_color(xx, yy, fmt); [c[2], c[1], c[0], c[3]] }
            };
            if half {
                let (bx, by) = (l + 2 * x as usize, t + 2 * y as usize);
                let mut sum = [0u32; 4];
                for (dx, dy) in [(0, 0), (1, 0), (0, 1), (1, 1)] {
                    let c = sc(bx + dx, by + dy);
                    for k in 0..4 { sum[k] += c[k] as u32; }
                }
                [(sum[0] / 4) as u8, (sum[1] / 4) as u8, (sum[2] / 4) as u8, (sum[3] / 4) as u8]
            } else {
                sc(l + x as usize, t + y as usize)
            }
        };
        let intensity = |c: [u8; 4]| -> u8 { ((4096 + 66 * c[2] as u32 + 129 * c[1] as u32 + 25 * c[0] as u32) >> 8) as u8 };
        let (bw, bh, bytes_per_block) = match copy_fmt {
            0 => (8u32, 8u32, 32usize),
            1 | 2 | 7 | 8 | 9 | 10 => (8, 4, 32),
            6 => (4, 4, 64),
            _ => (4, 4, 32),
        };
        let (sblocks, tblocks) = ((sw / bw) + 1, (shh / bh) + 1);
        for tb in 0..tblocks {
            let row = dest + tb as usize * stride;
            for sb in 0..sblocks {
                let out = row + sb as usize * bytes_per_block;
                if out + bytes_per_block > ram.len() { continue; }
                let mut block = vec![0u8; bytes_per_block];
                for ty in 0..bh {
                    for sx in 0..bw {
                        let (x, y) = (sb * bw + sx, tb * bh + ty);
                        let c = src(x, y);
                        let i = (ty * bw + sx) as usize;
                        let r8 = if yuv && !depth { intensity(c) } else { c[2] };
                        match copy_fmt {
                            0 => { let v = r8 >> 4; block[i / 2] |= if i & 1 == 0 { v << 4 } else { v }; }
                            1 | 8 => block[i] = r8,
                            2 => block[i] = (c[3] & 0xF0) | (r8 >> 4),
                            3 => { block[i * 2] = c[3]; block[i * 2 + 1] = r8; }
                            4 => {
                                let v = (c[2] as u16 >> 3) << 11 | (c[1] as u16 >> 2) << 5 | c[0] as u16 >> 3;
                                block[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
                            }
                            5 => {
                                let v = if c[3] >> 5 == 7 {
                                    0x8000 | (c[2] as u16 >> 3) << 10 | (c[1] as u16 >> 3) << 5 | c[0] as u16 >> 3
                                } else {
                                    (c[3] as u16 >> 5) << 12 | (c[2] as u16 >> 4) << 8 | (c[1] as u16 >> 4) << 4 | c[0] as u16 >> 4
                                };
                                block[i * 2..i * 2 + 2].copy_from_slice(&v.to_be_bytes());
                            }
                            6 => {
                                block[i * 2] = c[3];
                                block[i * 2 + 1] = c[2];
                                block[32 + i * 2] = c[1];
                                block[32 + i * 2 + 1] = c[0];
                            }
                            7 => block[i] = c[3],
                            9 => block[i] = c[1],
                            10 => block[i] = c[0],
                            11 => { block[i * 2] = c[1]; block[i * 2 + 1] = c[2]; }
                            12 => { block[i * 2] = c[0]; block[i * 2 + 1] = c[1]; }
                            _ => {}
                        }
                    }
                }
                ram[out..out + bytes_per_block].copy_from_slice(&block);
            }
        }
    }

    /// CPU peeks (the EFB at 08000000): ARGB colour or depth
    pub fn peek(&self, x: usize, y: usize, depth: bool, fmt: u32) -> u32 {
        if depth { return self.get_depth(x, y); }
        let c = self.get_color(x, y, fmt);
        (c[3] as u32) << 24 | (c[0] as u32) << 16 | (c[1] as u32) << 8 | c[2] as u32
    }

    pub fn poke(&mut self, x: usize, y: usize, depth: bool, v: u32, fmt: u32) {
        if depth { self.depth[Self::at(x, y)] = v & 0xFF_FFFF; return; }
        let c = [(v >> 16) as u8, (v >> 8) as u8, v as u8, (v >> 24) as u8];
        self.set(x, y, c, fmt, true, true);
    }
}

/// Rows of the EFB (all of it, or one thread's band) for drawing: EFB coordinates, rows
/// from `y0`
pub struct EfbView<'a> {
    pub color: &'a mut [u32],
    pub depth: &'a mut [u32],
    pub y0: usize,
}

impl EfbView<'_> {
    fn at(&self, x: usize, y: usize) -> usize { (y.min(EFB_H - 1) - self.y0) * EFB_W + x.min(EFB_W - 1) }

    pub fn get_color(&self, x: usize, y: usize, fmt: u32) -> [u8; 4] {
        let v = self.color[self.at(x, y)];
        if fmt == RGBA6_Z24 {
            [c6(v >> 18 & 0x3F), c6(v >> 12 & 0x3F), c6(v >> 6 & 0x3F), c6(v & 0x3F)]
        } else {
            [(v >> 16) as u8, (v >> 8) as u8, v as u8, 0xFF]
        }
    }

    pub fn get_depth(&self, x: usize, y: usize) -> u32 { self.depth[self.at(x, y)] & 0xFF_FFFF }

    fn set(&mut self, x: usize, y: usize, c: [u8; 4], fmt: u32, color: bool, alpha: bool) {
        let i = self.at(x, y);
        let old = self.color[i];
        let (r, g, b, a) = (c[0] as u32, c[1] as u32, c[2] as u32, c[3] as u32);
        self.color[i] = if fmt == RGBA6_Z24 {
            let mut v = old;
            if color { v = (v & 0x3F) | (r >> 2) << 18 | (g >> 2) << 12 | (b >> 2) << 6; }
            if alpha { v = (v & !0x3F) | a >> 2; }
            v
        } else if color {
            r << 16 | g << 8 | b
        } else {
            old
        };
    }

    pub fn z_compare(&mut self, x: usize, y: usize, z: u32, bp: &[u32; 0x100]) -> bool {
        let zmode = bp[0x40];
        let d = self.get_depth(x, y);
        let pass = match zmode >> 1 & 7 {
            0 => false,
            1 => z < d,
            2 => z == d,
            3 => z <= d,
            4 => z > d,
            5 => z != d,
            6 => z >= d,
            _ => true,
        };
        if pass && zmode >> 4 & 1 != 0 { { let i = self.at(x, y); self.depth[i] = z & 0xFF_FFFF; } }
        pass
    }

    /// The TEV's output into the EFB: blend / logic op / plain, dst alpha, dither
    pub fn blend(&mut self, x: usize, y: usize, src: [u8; 4], bp: &[u32; 0x100]) {
        let bm = bp[0x41];
        let fmt = bp[0x43] & 7;
        let dst = self.get_color(x, y, fmt);
        let mut out = if bm & 1 != 0 {
            if bm >> 11 & 1 != 0 {
                let mut o = [0u8; 4];
                for i in 0..4 { o[i] = (dst[i] as i32 - src[i] as i32).max(0) as u8; }
                o
            } else {
                let sf = factor(bm >> 8 & 7, src, dst, true);
                let df = factor(bm >> 5 & 7, src, dst, false);
                let mut o = [0u8; 4];
                for i in 0..4 {
                    let s = sf[i] as u32 + (sf[i] as u32 >> 7);
                    let d = df[i] as u32 + (df[i] as u32 >> 7);
                    o[i] = ((src[i] as u32 * s + dst[i] as u32 * d) >> 8).min(255) as u8;
                }
                o
            }
        } else if bm >> 1 & 1 != 0 {
            // (logic ops on the packed RGBA word)
            let s = u32::from_be_bytes(src);
            let d = u32::from_be_bytes(dst);
            let v = match bm >> 12 & 0xF {
                0 => 0, 1 => s & d, 2 => s & !d, 3 => s, 4 => !s & d, 5 => d, 6 => s ^ d, 7 => s | d,
                8 => !(s | d), 9 => !(s ^ d), 10 => !d, 11 => s | !d, 12 => !s, 13 => !s | d, 14 => !(s & d), _ => !0,
            };
            v.to_be_bytes()
        } else {
            src
        };
        if bp[0x42] >> 8 & 1 != 0 { out[3] = bp[0x42] as u8; }
        let (cu, au) = (bm >> 3 & 1 != 0, bm >> 4 & 1 != 0);
        if cu {
            if bm >> 2 & 1 != 0 && fmt == RGBA6_Z24 {
                const D: [[u8; 2]; 2] = [[0, 2], [3, 1]];
                for i in 0..3 { out[i] = (out[i].wrapping_sub(out[i] >> 6).wrapping_add(D[y & 1][x & 1])) & 0xFC; }
            }
            self.set(x, y, out, fmt, true, au);
        } else if au {
            self.set(x, y, out, fmt, false, true);
        }
    }

}

fn factor(mode: u32, src: [u8; 4], dst: [u8; 4], is_src: bool) -> [u8; 4] {
    let all = |v: u8| [v; 4];
    match mode {
        0 => [0; 4],
        1 => [255; 4],
        2 => if is_src { dst } else { src },
        3 => { let c = if is_src { dst } else { src }; [255 - c[0], 255 - c[1], 255 - c[2], 255 - c[3]] }
        4 => all(src[3]),
        5 => all(255 - src[3]),
        6 => all(dst[3]),
        _ => all(255 - dst[3]),
    }
}

fn filter_coefficients(bp: &[u32; 0x100]) -> [u32; 7] {
    let (lo, hi) = (bp[0x53], bp[0x54]);
    [lo & 0x3F, lo >> 6 & 0x3F, lo >> 12 & 0x3F, lo >> 18 & 0x3F, hi & 0x3F, hi >> 6 & 0x3F, hi >> 12 & 0x3F]
}

fn to_yuv(c: [u8; 3]) -> [i32; 3] {
    let (r, g, b) = (c[0] as i32, c[1] as i32, c[2] as i32);
    let y = (66 * r + 129 * g + 25 * b) as u16;
    let u = (-38 * r - 74 * g + 112 * b) as i16;
    let v = (112 * r - 94 * g - 18 * b) as i16;
    let yr = ((y >> 8) + ((y >> 7) & 1)) as u8 as i32;
    let ur = ((u >> 8) + ((u >> 7) & 1)) as i8 as i32;
    let vr = ((v >> 8) + ((v >> 7) & 1)) as i8 as i32;
    [yr, ur, vr]
}

/// (TMEM is shared with the palettes; nothing else needed here)
pub const _TMEM: usize = TMEM_SIZE;
