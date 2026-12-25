//! Atari Jaguar Tom 64-bit Blitter (`0xF02200..=0xF0229F`).

use serde::{Deserialize, Serialize};
use crate::jaguar::bus::JaguarBus;

#[derive(Clone, Copy, Default, Serialize, Deserialize)]
pub struct Blitter {
    pub a1_base: u32,   // 0x00
    pub a1_flags: u32,  // 0x04
    pub a1_clip: u32,   // 0x08
    pub a1_pixel: u32,  // 0x0C (Y: hi16, X: lo16)
    pub a1_step: u32,   // 0x10
    pub a1_fstep: u32,  // 0x14
    pub a1_fpixel: u32, // 0x18
    pub a1_inc: u32,    // 0x1C
    pub a1_finc: u32,   // 0x20

    pub a2_base: u32,   // 0x24
    pub a2_flags: u32,  // 0x28
    pub a2_mask: u32,   // 0x2C
    pub a2_pixel: u32,  // 0x30
    pub a2_step: u32,   // 0x34

    pub b_cmd: u32,     // 0x38
    pub b_count: u32,   // 0x3C (outer: hi16, inner: lo16)
    pub b_srcd: u64,    // 0x40 (lo32), 0x44 (hi32)
    pub b_dstd: u64,    // 0x48 (lo32), 0x4C (hi32)
    pub b_dstz: u64,    // 0x50 (lo32), 0x54 (hi32)
    pub b_srcz1: u64,   // 0x58 (lo32), 0x5C (hi32)
    pub b_srcz2: u64,   // 0x60 (lo32), 0x64 (hi32)
    pub b_patd: u64,    // 0x68 (lo32), 0x6C (hi32)
    pub b_iinc: u32,    // 0x70
    pub b_zinc: u32,    // 0x74
    pub b_stop: u32,    // 0x78
    pub b_i: [u32; 4],  // 0x7C=I3, 0x80=I2, 0x84=I1, 0x88=I0 (stored as [I0, I1, I2, I3])
    pub b_z: [u32; 4],  // 0x8C=Z3, 0x90=Z2, 0x94=Z1, 0x98=Z0 (stored as [Z0, Z1, Z2, Z3])

    #[serde(skip)]
    pub busy_cycles: u32,
    #[serde(skip)]
    pub cmds_executed: u32,
    #[serde(skip)]
    pub trace: bool,
    #[serde(skip)]
    pub trace_count: u32,
}

#[derive(Clone, Copy)]
struct AddrParams {
    base: u32,
    pitch_phrases: u32,
    bpp: u32,
    px_per_phrase: u32,
    zoffs: u32,
    width: u32,
    a2_window: bool,
    xadd: u32,
    xsign_sub: bool,
    yadd1: bool,
    ysign_sub: bool,
}

impl AddrParams {
    fn decode(base: u32, flags: u32) -> Self {
        let pitch_phrases = match flags & 3 {
            0 => 1,
            1 => 2,
            2 => 4,
            _ => 3,
        };
        let pix_size = (flags >> 3) & 7;
        let bpp = 1u32 << pix_size.min(5);
        let px_per_phrase = (64 / bpp).max(1);
        let zoffs = (flags >> 6) & 7;
        let w_code = (flags >> 9) & 0x3F;
        let width = {
            let exp = w_code >> 2;
            let mant = (w_code & 3) | 4;
            if exp >= 2 { mant << (exp - 2) } else { mant >> (2 - exp) }
        };
        Self {
            base: base & 0x00FF_FFF8,
            pitch_phrases,
            bpp,
            px_per_phrase,
            zoffs,
            width,
            a2_window: ((flags >> 15) & 1) != 0,
            xadd: (flags >> 16) & 3,
            yadd1: ((flags >> 18) & 1) != 0,        // Bit 18 = YADD1 ($0004_0000)
            xsign_sub: ((flags >> 19) & 1) != 0,    // Bit 19 = XSIGNSUB ($0008_0000)
            ysign_sub: ((flags >> 20) & 1) != 0,    // Bit 20 = YSIGNSUB ($0010_0000)
        }
    }

    /// Compute `(phrase_byte_addr, bit_offset_within_phrase)` for pixel `(x, y)`.
    #[inline]
    fn pixel_loc(&self, x: i32, y: i32) -> (u32, u32) {
        let px_idx = (y as i64) * (self.width as i64) + (x as i64);
        let bit_off = px_idx * (self.bpp as i64);
        let phrase_idx = bit_off.div_euclid(64);
        let bit_in_phrase = bit_off.rem_euclid(64) as u32;
        let addr = self
            .base
            .wrapping_add((phrase_idx as u32).wrapping_mul(self.pitch_phrases * 8))
            & 0x00FF_FFF8;
        (addr, bit_in_phrase)
    }
}

#[inline]
fn read_pixel(bus: &mut JaguarBus, p: &AddrParams, x: i32, y: i32) -> u32 {
    let (phrase_addr, bit) = p.pixel_loc(x, y);
    let byte_off = bit >> 3;
    match p.bpp {
        32 => bus.read32(phrase_addr + byte_off),
        16 => bus.read16(phrase_addr + byte_off) as u32,
        8 => bus.read8(phrase_addr + byte_off) as u32,
        _ => {
            let b = bus.read8(phrase_addr + byte_off);
            let shift = 8 - p.bpp - (bit & 7);
            let mask = (1u32 << p.bpp) - 1;
            ((b as u32) >> shift) & mask
        }
    }
}

#[inline]
fn write_pixel(bus: &mut JaguarBus, p: &AddrParams, x: i32, y: i32, val: u32) {
    let (phrase_addr, bit) = p.pixel_loc(x, y);
    let byte_off = bit >> 3;
    match p.bpp {
        32 => bus.write32(phrase_addr + byte_off, val),
        16 => bus.write16(phrase_addr + byte_off, val as u16),
        8 => bus.write8(phrase_addr + byte_off, val as u8),
        _ => {
            let cur = bus.read8(phrase_addr + byte_off);
            let shift = 8 - p.bpp - (bit & 7);
            let mask = ((1u32 << p.bpp) - 1) as u8;
            let next = (cur & !(mask << shift)) | (((val as u8) & mask) << shift);
            bus.write8(phrase_addr + byte_off, next);
        }
    }
}

#[inline]
fn read_z(bus: &mut JaguarBus, p: &AddrParams, x: i32, y: i32) -> u16 {
    let (phrase_addr, bit) = p.pixel_loc(x, y);
    let z_phrase = phrase_addr.wrapping_add(p.zoffs * 8) & 0x00FF_FFF8;
    let lane = (bit >> 4) & 3;
    bus.read16(z_phrase + lane * 2)
}

#[inline]
fn write_z(bus: &mut JaguarBus, p: &AddrParams, x: i32, y: i32, val: u16) {
    let (phrase_addr, bit) = p.pixel_loc(x, y);
    let z_phrase = phrase_addr.wrapping_add(p.zoffs * 8) & 0x00FF_FFF8;
    let lane = (bit >> 4) & 3;
    bus.write16(z_phrase + lane * 2, val);
}

#[inline]
fn extract_phrase_pixel(phrase: u64, bpp: u32, lane_from_left: u32) -> u32 {
    let shift = 64 - bpp * (lane_from_left + 1);
    let mask = if bpp == 32 { 0xFFFF_FFFFu64 } else { (1u64 << bpp) - 1 };
    ((phrase >> shift) & mask) as u32
}

#[inline]
fn apply_lfu(lfu: u32, s: u32, d: u32, mask: u32) -> u32 {
    let mut out = 0u32;
    if (lfu & 1) != 0 { out |= !s & !d; }
    if (lfu & 2) != 0 { out |= !s & d; }
    if (lfu & 4) != 0 { out |= s & !d; }
    if (lfu & 8) != 0 { out |= s & d; }
    out & mask
}

#[inline]
fn cry_add_sat(s: u32, d: u32, topben: bool, topnen: bool) -> u32 {
    let lo_s = (s & 0xFF) as u8 as i8 as i32;
    let lo_d = (d & 0xFF) as i32;
    let lo = (lo_s + lo_d).clamp(0, 0xFF) as u32;
    if topben {
        let hi_s = ((s >> 8) & 0xFF) as u8 as i8 as i32;
        let hi_d = ((d >> 8) & 0xFF) as i32;
        let hi = (hi_s + hi_d).clamp(0, 0xFF) as u32;
        (hi << 8) | lo
    } else if topnen {
        let cs = ((((s >> 12) & 0xF) as i8) << 4 >> 4) as i32;
        let rs = ((((s >> 8) & 0xF) as i8) << 4 >> 4) as i32;
        let c = (((d >> 12) & 0xF) as i32 + cs).clamp(0, 0xF) as u32;
        let r = (((d >> 8) & 0xF) as i32 + rs).clamp(0, 0xF) as u32;
        (c << 12) | (r << 8) | lo
    } else {
        (d & 0xFF00) | lo
    }
}


impl Blitter {
    pub fn read_reg32(&self, off: u32) -> u32 {
        match off & 0xFC {
            0x0C => self.a1_pixel,
            0x18 => self.a1_fpixel,
            0x30 => self.a2_pixel,
            0x38 => if self.busy_cycles == 0 { 0x0000_0001 } else { 0x0000_0000 },
            _ => 0,
        }
    }

    /// Write a 32-bit Blitter register. Returns `true` if `B_CMD` was written and must execute.
    pub fn write_reg32(&mut self, off: u32, val: u32) -> bool {
        match off & 0xFC {
            0x00 => self.a1_base = val & 0x00FF_FFF8,
            0x04 => self.a1_flags = val,
            0x08 => self.a1_clip = val,
            0x0C => self.a1_pixel = val,
            0x10 => self.a1_step = val,
            0x14 => self.a1_fstep = val,
            0x18 => self.a1_fpixel = val,
            0x1C => self.a1_inc = val,
            0x20 => self.a1_finc = val,
            0x24 => self.a2_base = val & 0x00FF_FFF8,
            0x28 => self.a2_flags = val,
            0x2C => self.a2_mask = val,
            0x30 => self.a2_pixel = val,
            0x34 => self.a2_step = val,
            0x38 => {
                self.b_cmd = val;
                return true;
            }
            0x3C => self.b_count = val,
            0x40 => self.b_srcd = (self.b_srcd & 0xFFFF_FFFF_0000_0000) | (val as u64),
            0x44 => self.b_srcd = (self.b_srcd & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32),
            0x48 => self.b_dstd = (self.b_dstd & 0xFFFF_FFFF_0000_0000) | (val as u64),
            0x4C => self.b_dstd = (self.b_dstd & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32),
            0x50 => self.b_dstz = (self.b_dstz & 0xFFFF_FFFF_0000_0000) | (val as u64),
            0x54 => self.b_dstz = (self.b_dstz & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32),
            0x58 => self.b_srcz1 = (self.b_srcz1 & 0xFFFF_FFFF_0000_0000) | (val as u64),
            0x5C => self.b_srcz1 = (self.b_srcz1 & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32),
            0x60 => self.b_srcz2 = (self.b_srcz2 & 0xFFFF_FFFF_0000_0000) | (val as u64),
            0x64 => self.b_srcz2 = (self.b_srcz2 & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32),
            0x68 => self.b_patd = (self.b_patd & 0xFFFF_FFFF_0000_0000) | (val as u64),
            0x6C => self.b_patd = (self.b_patd & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32),
            0x70 => self.b_iinc = val,
            0x74 => self.b_zinc = val,
            0x78 => self.b_stop = val,
            0x7C => self.b_i[3] = val & 0x00FF_FFFF,
            0x80 => self.b_i[2] = val & 0x00FF_FFFF,
            0x84 => self.b_i[1] = val & 0x00FF_FFFF,
            0x88 => self.b_i[0] = val & 0x00FF_FFFF,
            0x8C => self.b_z[3] = val,
            0x90 => self.b_z[2] = val,
            0x94 => self.b_z[1] = val,
            0x98 => self.b_z[0] = val,
            _ => {}
        }
        false
    }

    pub fn execute(&mut self, bus: &mut JaguarBus) {
        self.cmds_executed += 1;

        let inner_init = self.b_count & 0xFFFF;
        let outer_init = (self.b_count >> 16) & 0xFFFF;
        if inner_init == 0 || outer_init == 0 {
            return;
        }
   let dst_base = if (self.b_cmd & (1 << 11)) != 0 { self.a2_base } else { self.a1_base };
if self.trace && self.trace_count < 30 && (0x09C000..=0x0D0000).contains(&dst_base) {
    self.trace_count += 1;
    println!(
        "BLIT #{:02} cmd={:08X} cnt={:08X} patd={:016X} srcd={:016X}\n  A1 base={:06X} flg={:08X} px={:08X} fpx={:08X} step={:08X} fstep={:08X} inc={:08X} finc={:08X} clip={:08X}\n  A2 base={:06X} flg={:08X} px={:08X} step={:08X} mask={:08X}",
        self.trace_count, self.b_cmd, self.b_count, self.b_patd, self.b_srcd,
        self.a1_base, self.a1_flags, self.a1_pixel, self.a1_fpixel,
        self.a1_step, self.a1_fstep, self.a1_inc, self.a1_finc, self.a1_clip,
        self.a2_base, self.a2_flags, self.a2_pixel, self.a2_step, self.a2_mask,
    );
}

        let cmd = self.b_cmd;
        let srcen    = (cmd & (1 << 0)) != 0;
        let srcenz   = (cmd & (1 << 1)) != 0;
        let srcenx   = (cmd & (1 << 2)) != 0;
        let dsten    = (cmd & (1 << 3)) != 0;
        let dstenz   = (cmd & (1 << 4)) != 0;
        let dstwrz   = (cmd & (1 << 5)) != 0;
        let clip_a1  = (cmd & (1 << 6)) != 0;
        // bit 7 is unused
        let upda1f   = (cmd & (1 << 8)) != 0;
        let upda1    = (cmd & (1 << 9)) != 0;
        let upda2    = (cmd & (1 << 10)) != 0;
        let dsta2    = (cmd & (1 << 11)) != 0;
        let gourd    = (cmd & (1 << 12)) != 0;
        let gourz    = (cmd & (1 << 13)) != 0;
        let topben   = (cmd & (1 << 14)) != 0;
        let topnen   = (cmd & (1 << 15)) != 0;
        let patdsel  = (cmd & (1 << 16)) != 0;
        let adddsel  = (cmd & (1 << 17)) != 0;
        let zmode    = (cmd >> 18) & 7;
        let lfu      = (cmd >> 21) & 0xF;
        let cmpdst   = (cmd & (1 << 25)) != 0;
        let bcompen  = (cmd & (1 << 26)) != 0;
        let dcompen  = (cmd & (1 << 27)) != 0;
        let bkgwren  = (cmd & (1 << 28)) != 0;
        let srcshade = (cmd & (1 << 30)) != 0;

        let mut bi = [
            self.b_i[0] as i32,
            self.b_i[1] as i32,
            self.b_i[2] as i32,
            self.b_i[3] as i32,
        ];
        let a1p = AddrParams::decode(self.a1_base, self.a1_flags);
        let a2p = AddrParams::decode(self.a2_base, self.a2_flags);
        let (dstp, srcp) = if dsta2 { (&a2p, &a1p) } else { (&a1p, &a2p) };
        let dst_mask = if dstp.bpp == 32 { 0xFFFF_FFFF } else { (1u32 << dstp.bpp) - 1 };

        let mut a1_x: i64 = (((self.a1_pixel & 0xFFFF) as i16 as i64) << 16) | ((self.a1_fpixel & 0xFFFF) as i64);
        let mut a1_y: i64 = ((((self.a1_pixel >> 16) as i16 as i64) << 16)) | (((self.a1_fpixel >> 16) & 0xFFFF) as i64);
        let a1_step_x: i64 = (((self.a1_step & 0xFFFF) as i16 as i64) << 16) | if upda1f { (self.a1_fstep & 0xFFFF) as i64 } else { 0 };
        let a1_step_y: i64 = ((((self.a1_step >> 16) as i16 as i64) << 16)) | if upda1f { ((self.a1_fstep >> 16) & 0xFFFF) as i64 } else { 0 };
        let a1_inc_x: i64 = (((self.a1_inc & 0xFFFF) as i16 as i64) << 16) | ((self.a1_finc & 0xFFFF) as i64);
        let a1_inc_y: i64 = ((((self.a1_inc >> 16) as i16 as i64) << 16)) | (((self.a1_finc >> 16) & 0xFFFF) as i64);

        let mut a2_x = (self.a2_pixel & 0xFFFF) as i16 as i32;
        let mut a2_y = ((self.a2_pixel >> 16) & 0xFFFF) as i16 as i32;
        let a2_step_x = (self.a2_step & 0xFFFF) as i16 as i32;
        let a2_step_y = ((self.a2_step >> 16) & 0xFFFF) as i16 as i32;
        let a2_mask_x = (self.a2_mask & 0xFFFF) as i32;
        let a2_mask_y = ((self.a2_mask >> 16) & 0xFFFF) as i32;

        let clip_w = (self.a1_clip & 0x7FFF) as i32;
        let clip_h = ((self.a1_clip >> 16) & 0x7FFF) as i32;

        // Signed 24-bit Gouraud intensity increment & 32-bit Z increment
        let iinc = ((self.b_iinc as i32) << 8) >> 8;
        let zinc = self.b_zinc as i32;

        let dst_phrase_mode = dstp.xadd == 0;
        let src_phrase_mode = srcp.xadd == 0;
        let dst_ppp = dstp.px_per_phrase as i32;
        let src_ppp = srcp.px_per_phrase as i32;

        // Track 1bpp bit expansion shift register for BCOMPEN
        let mut bit_idx = 0u32;

        for _outer in 0..outer_init {
            let start_a1_ix = a1_x >> 16;
            let start_a2_ix = a2_x as i64;
            for _inner in 0..inner_init {
                let ix1 = (a1_x >> 16) as i32;
                let iy1 = (a1_y >> 16) as i32;
                let (dx, dy, sx, sy) = if dsta2 {
                    (a2_x, a2_y, ix1, iy1)
                } else {
                    (ix1, iy1, a2_x, a2_y)
                };

                let clipped = clip_a1 && (ix1 < 0 || iy1 < 0 || ix1 >= clip_w || iy1 >= clip_h);
                let dst_lane = if dst_phrase_mode {
                    (dx.rem_euclid(dst_ppp)) as u32
                } else {
                    0
                };
                let gour_slot = if dst_phrase_mode { (3 - (dst_lane & 3)) as usize } else { 3 };

                if !clipped {
                    // 1. Source pixel & Z
                    let mut s_val = if patdsel {
                        if dst_phrase_mode {
                            extract_phrase_pixel(self.b_patd, dstp.bpp, dst_lane)
                        } else {
                            (self.b_patd as u32) & dst_mask
                        }
                    } else if srcen {
                        read_pixel(bus, srcp, sx, sy)
                    } else if dst_phrase_mode {
                        extract_phrase_pixel(self.b_srcd, dstp.bpp, dst_lane)
                    } else {
                        (self.b_srcd as u32) & dst_mask
                    };

                    if gourd {
                        let inten = ((bi[gour_slot] as i32) >> 16).clamp(0, 255) as u32;
                        s_val = (s_val & 0xFF00) | inten;
                    } else if srcshade {
                        let delta = iinc >> 16;
                        let inten = (((s_val & 0xFF) as i32) + delta).clamp(0, 255) as u32;
                        s_val = (s_val & 0xFF00) | inten;
                    }

                    let src_z = if gourz {
                        (self.b_z[gour_slot] >> 16) as u16
                    } else if srcenz {
                        read_z(bus, srcp, sx, sy)
                    } else {
                        extract_phrase_pixel(self.b_srcz1, 16, dst_lane) as u16
                    };

                    // 2. Destination pixel & Z
                    let d_val = if dsten {
                        read_pixel(bus, dstp, dx, dy)
                    } else if dst_phrase_mode {
                        extract_phrase_pixel(self.b_dstd, dstp.bpp, dst_lane)
                    } else {
                        (self.b_dstd as u32) & dst_mask
                    };
                    let dst_z = if dstenz {
                        read_z(bus, dstp, dx, dy)
                    } else {
                        extract_phrase_pixel(self.b_dstz, 16, dst_lane) as u16
                    };

                    // 3. Write inhibit tests (ZMODE, DCOMPEN, BCOMPEN)
                    let mut inhibit = false;
                    if zmode != 0 {
                        let pass = ((zmode & 1) != 0 && src_z < dst_z)
                            || ((zmode & 2) != 0 && src_z == dst_z)
                            || ((zmode & 4) != 0 && src_z > dst_z);
                        if !pass {
                            inhibit = true;
                        }
                    }
                    if dcompen {
                        let cmp_val = if cmpdst { d_val } else { s_val };
                        let pat_val = if dst_phrase_mode {
                            extract_phrase_pixel(self.b_patd, dstp.bpp, dst_lane)
                        } else {
                            (self.b_patd as u32) & dst_mask
                        };
                        if cmp_val == pat_val {
                            inhibit = true;
                        }
                    }
                    if bcompen {
                        let bit_src = if srcen {
                            read_pixel(bus, srcp, sx, sy)
                        } else {
                            let sh = 63 - (bit_idx & 63);
                            ((self.b_srcd >> sh) & 1) as u32
                        };
                        if (bit_src & 1) == 0 {
                            inhibit = true;
                        }
                    }

                    // 4. Compute output & write back
                    if !inhibit {
                        let out = if adddsel {
                            cry_add_sat(s_val, d_val, topben, topnen)
                        } else if patdsel || gourd {
                            s_val & dst_mask
                        } else {
                            apply_lfu(lfu, s_val, d_val, dst_mask)
                        };
                        write_pixel(bus, dstp, dx, dy, out);
                        if dstwrz {
                            write_z(bus, dstp, dx, dy, src_z);
                        }
                    } else if bkgwren {
                        write_pixel(bus, dstp, dx, dy, d_val);
                    }
                }

                // 5. Advance Gouraud / Z iterators
                if gourd {
                    if !dst_phrase_mode {
                        bi[3] = (bi[3] as i32).wrapping_add(iinc);
                    } else if dst_lane == (dst_ppp as u32 - 1) {
                        for slot in &mut bi {
                            *slot = (*slot as i32).wrapping_add(iinc);
                        }
                    }
                }
                if gourz {
                    if !dst_phrase_mode {
                        self.b_z[3] = (self.b_z[3] as i32).wrapping_add(zinc) as u32;
                    } else if dst_lane == (dst_ppp as u32 - 1) {
                        for slot in &mut self.b_z {
                            *slot = (*slot as i32).wrapping_add(zinc) as u32;
                        }
                    }
                }
                bit_idx = bit_idx.wrapping_add(1);

                // 6. Inner-loop pointer increments
                match a1p.xadd {
                    0 | 1 => {
                        let step: i64 = if a1p.xsign_sub { -0x1_0000 } else { 0x1_0000 };
                        a1_x = a1_x.wrapping_add(step);
                        if a1p.yadd1 {
                            let ystep: i64 = if a1p.ysign_sub { -0x1_0000 } else { 0x1_0000 };
                            a1_y = a1_y.wrapping_add(ystep);
                        }
                    }
                    2 => {
                        if a1p.yadd1 {
                            let ystep: i64 = if a1p.ysign_sub { -0x1_0000 } else { 0x1_0000 };
                            a1_y = a1_y.wrapping_add(ystep);
                        }
                    }
                    3 => {
                        a1_x = a1_x.wrapping_add(a1_inc_x);
                        a1_y = a1_y.wrapping_add(a1_inc_y);
                    }
                    _ => {}
                }

                match a2p.xadd {
                    0 | 1 => {
                        let step = if a2p.xsign_sub { -1 } else { 1 };
                        a2_x = a2_x.wrapping_add(step);
                    }
                    _ => {}
                }
                if a1p.yadd1 {
                    let ystep = if a2p.ysign_sub { -1 } else { 1 };
                    a2_y = a2_y.wrapping_add(ystep);
                }
                if a2p.a2_window {
                    a2_x &= a2_mask_x;
                    a2_y &= a2_mask_y;
                }
            }

            // Phrase-mode end-of-span alignment before outer step.
            // On Tom hardware, a phrase-mode source advances by 1 phrase per destination phrase
            // (plus 1 extra pre-read phrase when SRCENX is set), not merely `inner_init` pixels.
            if dstp.xadd == 0 {
                let dst_ppp = dstp.px_per_phrase as i64;
                let start_dst_x = if dsta2 { start_a2_ix } else { start_a1_ix };
                let p_first = start_dst_x.div_euclid(dst_ppp);
                let last_dst_x = if dstp.xsign_sub {
                    start_dst_x - (inner_init as i64 - 1)
                } else {
                    start_dst_x + (inner_init as i64 - 1)
                };
                let p_last = last_dst_x.div_euclid(dst_ppp);
                let num_dst_phrases = if dstp.xsign_sub {
                    p_first - p_last + 1
                } else {
                    p_last - p_first + 1
                };
                let end_dst_x = if dstp.xsign_sub {
                    (p_first - num_dst_phrases) * dst_ppp
                } else {
                    (p_first + num_dst_phrases) * dst_ppp
                };

                if dsta2 {
                    a2_x = end_dst_x as i32;
                    if a2p.a2_window {
                        a2_x &= a2_mask_x;
                    }
                } else {
                    a1_x = (end_dst_x << 16) | (a1_x & 0xFFFF);
                }

                if (srcen || srcenz) && srcp.xadd == 0 {
                    let src_ppp = srcp.px_per_phrase as i64;
                    let end_src_x = if srcp.bpp == dstp.bpp {
                        let start_src_x = if dsta2 { start_a1_ix } else { start_a2_ix };
                        let s_first = start_src_x.div_euclid(src_ppp);
                        let num_src_phrases = num_dst_phrases + if srcenx { 1 } else { 0 };
                        if srcp.xsign_sub {
                            (s_first - num_src_phrases) * src_ppp
                        } else {
                            (s_first + num_src_phrases) * src_ppp
                        }
                    } else {
                        let cur_src_x = if dsta2 { a1_x >> 16 } else { a2_x as i64 };
                        let rem = cur_src_x.rem_euclid(src_ppp);
                        if rem == 0 {
                            cur_src_x
                        } else if srcp.xsign_sub {
                            cur_src_x - rem
                        } else {
                            cur_src_x + (src_ppp - rem)
                        }
                    };

                    if dsta2 {
                        a1_x = (end_src_x << 16) | (a1_x & 0xFFFF);
                    } else {
                        a2_x = end_src_x as i32;
                        if a2p.a2_window {
                            a2_x &= a2_mask_x;
                        }
                    }
                }
            } else if (srcen || srcenz) && srcp.xadd == 0 {
                let src_ppp = srcp.px_per_phrase as i64;
                let cur_src_x = if dsta2 { a1_x >> 16 } else { a2_x as i64 };
                let rem = cur_src_x.rem_euclid(src_ppp);
                if rem != 0 {
                    let end_src_x = if srcp.xsign_sub {
                        cur_src_x - rem
                    } else {
                        cur_src_x + (src_ppp - rem)
                    };
                    if dsta2 {
                        a1_x = (end_src_x << 16) | (a1_x & 0xFFFF);
                    } else {
                        a2_x = end_src_x as i32;
                        if a2p.a2_window {
                            a2_x &= a2_mask_x;
                        }
                    }
                }
            }


            // Outer-loop pointer updates
            if upda1 {
                a1_x = a1_x.wrapping_add(a1_step_x);
                a1_y = a1_y.wrapping_add(a1_step_y);
            }
            if upda2 {
                a2_x = a2_x.wrapping_add(a2_step_x);
                a2_y = a2_y.wrapping_add(a2_step_y);
                if a2p.a2_window {
                    a2_x &= a2_mask_x;
                    a2_y &= a2_mask_y;
                }
            }
        }

        for k in 0..4 {
           self.b_i[k] = (bi[k] as u32) & 0x00FF_FFFF;
        }

        // Write updated pointers back to Blitter registers
        self.a1_pixel = (((a1_y >> 16) as u16 as u32) << 16) | ((a1_x >> 16) as u16 as u32);
        self.a1_fpixel = (((a1_y & 0xFFFF) as u32) << 16) | ((a1_x & 0xFFFF) as u32);
        self.a2_pixel = ((a2_y as u16 as u32) << 16) | (a2_x as u16 as u32);

        // Model Tom Blitter busy time (26.59 MHz RISC cycles)
        let ops = if dst_phrase_mode {
            let ppp = dstp.px_per_phrase.max(1) as u64;
            ((inner_init as u64 + ppp - 1) / ppp) * (outer_init as u64)
        } else {
            (inner_init as u64) * (outer_init as u64)
        };
        let mut cycles_per_op = 2u64; // destination write
        if srcen { cycles_per_op += 2; }
        if dsten { cycles_per_op += 2; }
        if srcenz { cycles_per_op += 1; }
        if dstenz || dstwrz { cycles_per_op += 1; }
        self.busy_cycles = (ops * cycles_per_op).min(250_000) as u32;

    }

    #[inline]
    pub fn tick(&mut self, risc_cycles: u32) {
        self.busy_cycles = self.busy_cycles.saturating_sub(risc_cycles);
    }
}
