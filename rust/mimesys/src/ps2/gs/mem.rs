//! The GS's 4 MB of local memory and its swizzled pixel layouts.
//!
//! Memory is pages (8 KB) of 32 blocks (256 bytes) of 4 columns (64 bytes). Each format
//! fills a page with a different-sized rectangle (32-bit 64x32, 16-bit 64x64, 8-bit
//! 128x64, 4-bit 128x128) and orders blocks and columns its own way. The bit rules below
//! are the GS manual's figures written as formulas (checked against the tables other
//! emulators print). Z formats are the colour ones with the in-page block number XOR 18h.
//!
//! Addresses: `bp` in blocks (256 bytes), `bw` in 64-pixel units; pixel positions wrap at
//! 2048. Results are byte offsets (nibble offsets for 4-bit).

pub const VRAM_SIZE: usize = 4 << 20;

pub const PSMCT32: u32 = 0x00;
pub const PSMCT24: u32 = 0x01;
pub const PSMCT16: u32 = 0x02;
pub const PSMCT16S: u32 = 0x0A;
pub const PSMT8: u32 = 0x13;
pub const PSMT4: u32 = 0x14;
pub const PSMT8H: u32 = 0x1B;
pub const PSMT4HL: u32 = 0x24;
pub const PSMT4HH: u32 = 0x2C;
pub const PSMZ32: u32 = 0x30;
pub const PSMZ24: u32 = 0x31;
pub const PSMZ16: u32 = 0x32;
pub const PSMZ16S: u32 = 0x3A;

const fn b(v: u32, i: u32) -> u32 { (v >> i) & 1 }

/// Block order inside a page
const fn blk32(bx: u32, by: u32) -> u32 { b(bx, 0) | b(by, 0) << 1 | b(bx, 1) << 2 | b(by, 1) << 3 | b(bx, 2) << 4 }
const fn blk16(bx: u32, by: u32) -> u32 { b(by, 0) | b(bx, 0) << 1 | b(by, 1) << 2 | b(bx, 1) << 3 | b(by, 2) << 4 }
const fn blk16s(bx: u32, by: u32) -> u32 { b(by, 0) | b(bx, 0) << 1 | b(by, 2) << 2 | b(by, 1) << 3 | b(bx, 1) << 4 }

/// The element inside a block (words, halfwords, bytes, nibbles)
const fn col32(x: u32, y: u32) -> u32 { (x & 1) | (y & 1) << 1 | (x >> 1 & 3) << 2 | (y >> 1 & 3) << 4 }
const fn col16(x: u32, y: u32) -> u32 {
    let xp = x & 7;
    b(x, 3) | (xp & 1) << 1 | (y & 1) << 2 | (xp >> 1 & 3) << 3 | (y >> 1 & 3) << 5
}
const fn col8(x: u32, y: u32) -> u32 {
    let (c, y4) = (y >> 2 & 3, y & 3);
    (y4 >> 1) | b(x, 3) << 1 | b(x, 0) << 2 | (y4 & 1) << 3 | b(x, 1) << 4 | (b(x, 2) ^ (y4 >> 1) ^ (c & 1)) << 5 | c << 6
}
const fn col4(x: u32, y: u32) -> u32 {
    let (c, y4) = (y >> 2 & 3, y & 3);
    (y4 >> 1) | b(x, 3) << 1 | b(x, 4) << 2 | b(x, 0) << 3 | (y4 & 1) << 4 | b(x, 1) << 5 | (b(x, 2) ^ (y4 >> 1) ^ (c & 1)) << 6 | c << 7
}

/// The formulas above, tabulated per page (offset of each pixel from the page's start:
/// bytes, nibbles for 4-bit), so an address is a page number and one lookup. Built at
/// compile time.
struct Tables {
    t32: [u32; 64 * 32], t32z: [u32; 64 * 32],
    t16: [u32; 64 * 64], t16s: [u32; 64 * 64], t16z: [u32; 64 * 64], t16sz: [u32; 64 * 64],
    t8: [u32; 128 * 64], t4: [u32; 128 * 128],
}

const fn build() -> Tables {
    let mut t = Tables {
        t32: [0; 64 * 32], t32z: [0; 64 * 32],
        t16: [0; 64 * 64], t16s: [0; 64 * 64], t16z: [0; 64 * 64], t16sz: [0; 64 * 64],
        t8: [0; 128 * 64], t4: [0; 128 * 128],
    };
    let mut i = 0;
    while i < 64 * 32 {
        let (x, y) = (i as u32 % 64, i as u32 / 64);
        let blk = blk32(x >> 3 & 7, y >> 3 & 3);
        t.t32[i] = blk * 256 + col32(x & 7, y & 7) * 4;
        t.t32z[i] = (blk ^ 0x18) * 256 + col32(x & 7, y & 7) * 4;
        i += 1;
    }
    let mut i = 0;
    while i < 64 * 64 {
        let (x, y) = (i as u32 % 64, i as u32 / 64);
        let (b16, b16s, c) = (blk16(x >> 4 & 3, y >> 3 & 7), blk16s(x >> 4 & 3, y >> 3 & 7), col16(x & 15, y & 7) * 2);
        t.t16[i] = b16 * 256 + c;
        t.t16s[i] = b16s * 256 + c;
        t.t16z[i] = (b16 ^ 0x18) * 256 + c;
        t.t16sz[i] = (b16s ^ 0x18) * 256 + c;
        i += 1;
    }
    let mut i = 0;
    while i < 128 * 64 {
        let (x, y) = (i as u32 % 128, i as u32 / 128);
        t.t8[i] = blk32(x >> 4 & 7, y >> 4 & 3) * 256 + col8(x & 15, y & 15);
        i += 1;
    }
    let mut i = 0;
    while i < 128 * 128 {
        let (x, y) = (i as u32 % 128, i as u32 / 128);
        t.t4[i] = blk16(x >> 5 & 3, y >> 4 & 7) * 512 + col4(x & 31, y & 15);
        i += 1;
    }
    t
}

static TABLES: Tables = build();

#[inline(always)]
fn tables() -> &'static Tables { &TABLES }

const VMASK: usize = VRAM_SIZE - 1;

/// Byte offset of a 32-bit pixel (PSMCT32 / 24, and Z32 / Z24 with `z`)
#[inline(always)]
pub fn addr32(x: u32, y: u32, bp: u32, bw: u32, z: bool) -> usize {
    let (x, y) = (x & 2047, y & 2047);
    let page = (x >> 6) + (y >> 5) * bw.max(1);
    let t = tables();
    let i = ((y & 31) * 64 + (x & 63)) as usize;
    let off = if z { t.t32z[i] } else { t.t32[i] };
    ((bp + page * 32) as usize * 256 + off as usize) & (VMASK & !3)
}

/// Byte offset of a 16-bit pixel (`s`: PSMCT16S's block order; `z`: a Z format)
#[inline(always)]
pub fn addr16(x: u32, y: u32, bp: u32, bw: u32, s: bool, z: bool) -> usize {
    let (x, y) = (x & 2047, y & 2047);
    let page = (x >> 6) + (y >> 6) * bw.max(1);
    let t = tables();
    let i = ((y & 63) * 64 + (x & 63)) as usize;
    let off = match (s, z) { (false, false) => t.t16[i], (true, false) => t.t16s[i], (false, true) => t.t16z[i], _ => t.t16sz[i] };
    ((bp + page * 32) as usize * 256 + off as usize) & (VMASK & !1)
}

/// Byte offset of an 8-bit pixel
#[inline(always)]
pub fn addr8(x: u32, y: u32, bp: u32, bw: u32) -> usize {
    let (x, y) = (x & 2047, y & 2047);
    let page = (x >> 7) + (y >> 6) * (bw >> 1).max(1);
    let off = tables().t8[((y & 63) * 128 + (x & 127)) as usize];
    ((bp + page * 32) as usize * 256 + off as usize) & VMASK
}

/// Nibble offset of a 4-bit pixel
#[inline(always)]
pub fn addr4(x: u32, y: u32, bp: u32, bw: u32) -> usize {
    let (x, y) = (x & 2047, y & 2047);
    let page = (x >> 7) + (y >> 7) * (bw >> 1).max(1);
    let off = tables().t4[((y & 127) * 128 + (x & 127)) as usize];
    ((bp + page * 32) as usize * 512 + off as usize) & (2 * VRAM_SIZE - 1)
}

// (offsets masked to VRAM again, aligned: a no-op for the addresses given, but then a
// fixed-size VRAM needs no bounds check)
#[inline(always)] fn rd32(m: &[u8], o: usize) -> u32 { let o = o & (VMASK & !3); u32::from_le_bytes(m[o..o + 4].try_into().unwrap()) }
#[inline(always)] fn wr32(m: &mut [u8], o: usize, v: u32) { let o = o & (VMASK & !3); m[o..o + 4].copy_from_slice(&v.to_le_bytes()); }
#[inline(always)] fn rd16(m: &[u8], o: usize) -> u32 { let o = o & (VMASK & !1); u16::from_le_bytes(m[o..o + 2].try_into().unwrap()) as u32 }
#[inline(always)] fn wr16(m: &mut [u8], o: usize, v: u32) { let o = o & (VMASK & !1); m[o..o + 2].copy_from_slice(&(v as u16).to_le_bytes()); }

/// Bits per pixel of a format
pub fn bpp(psm: u32) -> u32 {
    match psm {
        PSMCT32 | PSMZ32 | PSMT8H | PSMT4HL | PSMT4HH => 32,
        PSMCT24 | PSMZ24 => 24,
        PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => 16,
        PSMT8 => 8,
        PSMT4 => 4,
        _ => 32,
    }
}

/// Bits per pixel in a host <-> local transfer: as `bpp`, except that 8H / 4HL / 4HH
/// move 8 / 4 bits a pixel (into the top of a 32-bit pixel)
pub fn xfer_bpp(psm: u32) -> u32 {
    match psm {
        PSMT8H => 8,
        PSMT4HL | PSMT4HH => 4,
        _ => bpp(psm),
    }
}

/// `addr` split into a row part and a column part, for loops that walk a rectangle: the
/// in-page tables are a row's bits XOR a column's bits (they never share a bit but col8 /
/// col4's one XOR), so `at(row(y), col(x)) == addr(psm, x, y, bp, bw)`
#[derive(Clone, Copy, Debug)]
pub struct Swz { base: usize, stride: usize, page: usize, ysh: u32, ym: u32, xsh: u32, xm: u32, w: u32, mask: usize, tab: &'static [u32], ctab: &'static [u32] }

impl Swz {
    pub fn new(psm: u32, bp: u32, bw: u32) -> Self {
        let t = tables();
        // (Z tables: the block number XOR 18h is in the row part only, so the column part
        // comes from the colour table)
        let (tab, ctab, ysh, xsh, w, blk, bwp): (&'static [u32], &'static [u32], u32, u32, u32, usize, u32) = match psm {
            PSMZ32 | PSMZ24 => (&t.t32z, &t.t32, 5, 6, 64, 256, bw),
            PSMCT16 => (&t.t16, &t.t16, 6, 6, 64, 256, bw),
            PSMCT16S => (&t.t16s, &t.t16s, 6, 6, 64, 256, bw),
            PSMZ16 => (&t.t16z, &t.t16, 6, 6, 64, 256, bw),
            PSMZ16S => (&t.t16sz, &t.t16s, 6, 6, 64, 256, bw),
            PSMT8 => (&t.t8, &t.t8, 6, 7, 128, 256, bw >> 1),
            PSMT4 => (&t.t4, &t.t4, 7, 7, 128, 512, bw >> 1),
            _ => (&t.t32, &t.t32, 5, 6, 64, 256, bw),
        };
        let page = 32 * blk;
        Swz { base: bp as usize * blk, stride: bwp.max(1) as usize * page, page, ysh, ym: (1 << ysh) - 1, xsh, xm: (1 << xsh) - 1, w,
            mask: if psm == PSMT4 { 2 * VRAM_SIZE - 1 } else { VMASK }, tab, ctab }
    }
    /// A row's part: (page row's offset, in-page bits)
    #[inline(always)]
    pub fn row(&self, y: u32) -> (usize, u32) {
        let y = y & 2047;
        (self.base + (y >> self.ysh) as usize * self.stride, self.tab[((y & self.ym) * self.w) as usize])
    }
    /// A column's part likewise
    #[inline(always)]
    pub fn col(&self, x: u32) -> (usize, u32) {
        let x = x & 2047;
        ((x >> self.xsh) as usize * self.page, self.ctab[(x & self.xm) as usize])
    }
    /// `row` for a format known where it's called (constant shifts; Z tables need the
    /// Z format)
    #[inline(always)]
    pub fn row_as(&self, psm: u32, y: u32) -> (usize, u32) {
        let (y, t) = (y & 2047, tables());
        let (ysh, off) = match psm {
            PSMZ32 | PSMZ24 => (5, t.t32z[((y & 31) * 64) as usize]),
            PSMCT16 => (6, t.t16[((y & 63) * 64) as usize]),
            PSMCT16S => (6, t.t16s[((y & 63) * 64) as usize]),
            PSMZ16 => (6, t.t16z[((y & 63) * 64) as usize]),
            PSMZ16S => (6, t.t16sz[((y & 63) * 64) as usize]),
            PSMT8 => (6, t.t8[((y & 63) * 128) as usize]),
            PSMT4 => (7, t.t4[((y & 127) * 128) as usize]),
            _ => (5, t.t32[((y & 31) * 64) as usize]),
        };
        (self.base + (y >> ysh) as usize * self.stride, off)
    }
    /// `col` for a format known where it's called (constant shifts and tables)
    #[inline(always)]
    pub fn col_as(&self, psm: u32, x: u32) -> (usize, u32) {
        let (x, t) = (x & 2047, tables());
        match psm {
            PSMCT16 | PSMZ16 => ((x >> 6) as usize * 8192, t.t16[(x & 63) as usize]),
            PSMCT16S | PSMZ16S => ((x >> 6) as usize * 8192, t.t16s[(x & 63) as usize]),
            PSMT8 => ((x >> 7) as usize * 8192, t.t8[(x & 127) as usize]),
            PSMT4 => ((x >> 7) as usize * 16384, t.t4[(x & 127) as usize]),
            _ => ((x >> 6) as usize * 8192, t.t32[(x & 63) as usize]),
        }
    }
    /// `at` with the format's mask as a constant
    #[inline(always)]
    pub fn at_as(&self, psm: u32, r: (usize, u32), c: (usize, u32)) -> usize {
        (r.0 + c.0 + (r.1 ^ c.1) as usize) & if psm == PSMT4 { 2 * VRAM_SIZE - 1 } else { VMASK }
    }
    #[inline(always)]
    pub fn at(&self, r: (usize, u32), c: (usize, u32)) -> usize { (r.0 + c.0 + (r.1 ^ c.1) as usize) & self.mask }
}

/// Where a pixel is: the byte offset of its word / halfword / byte, or for PSMT4 its
/// nibble offset (for `read_at` / `write_at`)
#[inline(always)]
pub fn addr(psm: u32, x: u32, y: u32, bp: u32, bw: u32) -> usize {
    match psm {
        PSMZ32 | PSMZ24 => addr32(x, y, bp, bw, true),
        PSMCT16 => addr16(x, y, bp, bw, false, false),
        PSMCT16S => addr16(x, y, bp, bw, true, false),
        PSMZ16 => addr16(x, y, bp, bw, false, true),
        PSMZ16S => addr16(x, y, bp, bw, true, true),
        PSMT8 => addr8(x, y, bp, bw),
        PSMT4 => addr4(x, y, bp, bw),
        // PSMCT32 / 24, 8H / 4HL / 4HH, and undefined formats (as PSMCT32)
        _ => addr32(x, y, bp, bw, false),
    }
}

/// A pixel's raw value (32-bit formats: the whole word; 24: low 24 bits; 16: the halfword;
/// 8 / 4: the index, also from the high bits of a 32-bit pixel for 8H / 4HL / 4HH)
#[inline(always)]
pub fn read(m: &[u8], psm: u32, x: u32, y: u32, bp: u32, bw: u32) -> u32 { read_at(m, psm, addr(psm, x, y, bp, bw)) }

/// `read` at an `addr`
#[inline(always)]
pub fn read_at(m: &[u8], psm: u32, a: usize) -> u32 {
    match psm {
        PSMCT24 | PSMZ24 => rd32(m, a) & 0xFF_FFFF,
        PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => rd16(m, a),
        PSMT8 => m[a & VMASK] as u32,
        PSMT4 => (m[a >> 1 & VMASK] >> ((a & 1) * 4) & 15) as u32,
        PSMT8H => rd32(m, a) >> 24,
        PSMT4HL => rd32(m, a) >> 24 & 15,
        PSMT4HH => rd32(m, a) >> 28,
        _ => rd32(m, a),
    }
}

/// Store a pixel's raw value (the other bits of a shared word are kept)
#[inline(always)]
pub fn write(m: &mut [u8], psm: u32, x: u32, y: u32, bp: u32, bw: u32, v: u32) { write_at(m, psm, addr(psm, x, y, bp, bw), v) }

/// `write` at an `addr`
#[inline(always)]
pub fn write_at(m: &mut [u8], psm: u32, a: usize, v: u32) {
    match psm {
        PSMCT24 | PSMZ24 => {
            let old = rd32(m, a);
            wr32(m, a, (old & 0xFF00_0000) | (v & 0xFF_FFFF));
        }
        PSMCT16 | PSMCT16S | PSMZ16 | PSMZ16S => wr16(m, a, v),
        PSMT8 => m[a & VMASK] = v as u8,
        PSMT4 => {
            let (sh, o) = ((a & 1) * 4, a >> 1 & VMASK);
            m[o] = (m[o] & !(15 << sh)) | ((v as u8 & 15) << sh);
        }
        PSMT8H | PSMT4HL | PSMT4HH => {
            let old = rd32(m, a);
            let new = match psm {
                PSMT8H => (old & 0x00FF_FFFF) | (v & 0xFF) << 24,
                PSMT4HL => (old & 0xF0FF_FFFF) | (v & 15) << 24,
                _ => (old & 0x0FFF_FFFF) | (v & 15) << 28,
            };
            wr32(m, a, new);
        }
        _ => wr32(m, a, v),
    }
}

#[cfg(test)]
mod swz_tests {
    use super::*;
    #[test]
    fn split_addresses_match_addr() {
        let mut seed = 12345u32;
        let mut rnd = || { seed ^= seed << 13; seed ^= seed >> 17; seed ^= seed << 5; seed };
        for psm in [PSMCT32, PSMCT24, PSMCT16, PSMCT16S, PSMT8, PSMT4, PSMT8H, PSMT4HL, PSMT4HH, PSMZ32, PSMZ24, PSMZ16, PSMZ16S, 9] {
            for _ in 0..20000 {
                let (x, y, bp, bw) = (rnd() & 4095, rnd() & 4095, rnd() & 0x3FFF, rnd() % 40);
                let s = Swz::new(psm, bp, bw);
                assert_eq!(s.at(s.row(y), s.col(x)), addr(psm, x, y, bp, bw), "psm {psm:X} x {x} y {y} bp {bp:X} bw {bw}");
                assert_eq!(s.col_as(psm, x), s.col(x), "psm {psm:X} x {x}");
                assert_eq!(s.row_as(psm, y), s.row(y), "psm {psm:X} y {y}");
            }
        }
    }
}
