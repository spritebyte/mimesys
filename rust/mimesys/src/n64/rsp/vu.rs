//! RSP 128-bit Vector Unit (VU): 32x128-bit VPRs, 48-bit accumulators,
//! VCO/VCC/VCE flags, hardware RCP/RSQ ROMs, and all COP2 computational ops.

use serde::{Deserialize, Serialize};

const fn isqrt_u128(n: u128) -> u128 {
    if n < 2 {
        return n;
    }
    let mut x = 1u128 << ((128 - n.leading_zeros() + 1) / 2);
    loop {
        let next = (x + n / x) >> 1;
        if next >= x {
            return x;
        }
        x = next;
    }
}

const fn build_rcp_rom() -> [u16; 512] {
    let mut rom = [0u16; 512];
    rom[0] = 0xFFFF;
    let mut i = 1usize;
    while i < 512 {
        let a = (i as u64) + 512;
        let b = (1u64 << 34) / a;
        rom[i] = ((b + 1) >> 8) as u16;
        i += 1;
    }
    rom
}

const fn build_rsq_rom() -> [u16; 512] {
    let mut rom = [0u16; 512];
    rom[0] = 0xFFFF;
    let mut i = 1usize;
    while i < 512 {
        let a: u128 = if i < 256 {
            (i as u128) + 256
        } else {
            ((i - 256) as u128) * 2 + 512
        };
        let s = isqrt_u128(a << 56);
        let b = (1u128 << 49) / s;
        rom[i] = (b & 0xFFFF) as u16;
        i += 1;
    }
    rom
}

const RCP_ROM: [u16; 512] = build_rcp_rom();
const RSQ_ROM: [u16; 512] = build_rsq_rom();

#[derive(Clone, Serialize, Deserialize)]
pub struct Vu {
    pub vpr: [[u16; 8]; 32],
    pub acc_hi: [u16; 8],
    pub acc_md: [u16; 8],
    pub acc_lo: [u16; 8],
    pub vco: u16, // bits 0..7 = carry, bits 8..15 = not-equal
    pub vcc: u16, // bits 0..7 = compare low (LE/LT), bits 8..15 = compare high (GE)
    pub vce: u8,  // bits 0..7 = clip extension
    pub div_in: u16,
    pub div_out: u32,
    pub div_in_loaded: bool,
    #[serde(skip, default = "zero_op_hits")]
    pub op_hits: [u64; 64],
}

impl Default for Vu {
    fn default() -> Self {
        Self::new()
    }
}

impl Vu {
    pub fn new() -> Self {
        Self {
            vpr: [[0; 8]; 32],
            acc_hi: [0; 8],
            acc_md: [0; 8],
            acc_lo: [0; 8],
            vco: 0,
            vcc: 0,
            vce: 0,
            div_in: 0,
            div_out: 0,
            div_in_loaded: false,
            op_hits: [0; 64],
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    #[inline]
    pub fn read_vbyte(&self, reg: usize, byte: usize) -> u8 {
        let b = byte & 15;
        let w = self.vpr[reg & 31][b >> 1];
        if (b & 1) == 0 { (w >> 8) as u8 } else { w as u8 }
    }

    #[inline]
    pub fn write_vbyte(&mut self, reg: usize, byte: usize, val: u8) {
        let b = byte & 15;
        let slot = &mut self.vpr[reg & 31][b >> 1];
        if (b & 1) == 0 {
            *slot = (*slot & 0x00FF) | ((val as u16) << 8);
        } else {
            *slot = (*slot & 0xFF00) | (val as u16);
        }
    }

    #[inline]
    fn acc48(&self, i: usize) -> i64 {
        let raw = ((self.acc_hi[i] as u64) << 32)
            | ((self.acc_md[i] as u64) << 16)
            | (self.acc_lo[i] as u64);
        ((raw << 16) as i64) >> 16
    }

    #[inline]
    fn set_acc48(&mut self, i: usize, val: i64) {
        let u = val as u64;
        self.acc_lo[i] = u as u16;
        self.acc_md[i] = (u >> 16) as u16;
        self.acc_hi[i] = (u >> 32) as u16;
    }

    /// Broadcast lane selector for element field `e` (`0..15`).
    #[inline]
    fn vt_lanes(&self, vt: usize, e: usize) -> [u16; 8] {
        let src = self.vpr[vt & 31];
        let mut out = [0u16; 8];
        match e {
            0 | 1 => out = src,
            2 | 3 => {
                let b = e & 1;
                for i in 0..8 {
                    out[i] = src[(i & 6) | b];
                }
            }
            4..=7 => {
                let b = e & 3;
                for i in 0..8 {
                    out[i] = src[(i & 4) | b];
                }
            }
            _ => {
                let v = src[e & 7];
                out = [v; 8];
            }
        }
        out
    }

    #[inline]
    fn clamp_signed_hi(acc: i64) -> u16 {
        ((acc >> 16).clamp(-32768, 32767) as i16) as u16
    }

    #[inline]
    fn clamp_unsigned_hi(acc: i64) -> u16 {
        let hi_md = acc >> 16;
        if hi_md < 0 {
            0x0000
        } else if hi_md > 32767 {
            0xFFFF
        } else {
            hi_md as u16
        }
    }

    #[inline]
    fn clamp_unsigned_lo(acc: i64) -> u16 {
        let hi_md = acc >> 16;
        if hi_md > 32767 {
            0xFFFF
        } else if hi_md < -32768 {
            0x0000
        } else {
            acc as u16
        }
    }

    fn compute_div(&mut self, x: i32, is_rsq: bool) {
        let mask = x >> 31;
        let mut data = x ^ mask;
        if x > -32768 {
            data = data.wrapping_sub(mask);
        }
        if data == 0 {
            self.div_out = 0x7FFF_FFFF;
        } else if x == -32768 && !is_rsq {
            self.div_out = 0xFFFF_0000;
        } else {
            let u = data as u32;
            let shift = u.leading_zeros();
            let raw = if !is_rsq {
                let idx = (((u << shift) & 0x7FC0_0000) >> 22) as usize;
                ((0x10000u32 | (RCP_ROM[idx] as u32)) << 14) >> (31 - shift)
            } else {
                let idx = ((((u << shift) >> 23) & 0xFF) | (((shift & 1) ^ 1) << 8)) as usize;
                ((0x10000u32 | (RSQ_ROM[idx] as u32)) << 14) >> ((31 - shift) >> 1)
            };
            self.div_out = raw ^ (mask as u32);
        }
    }

    pub fn exec_cop2_op(&mut self, instr: u32) {
        let e = ((instr >> 21) & 0xF) as usize;
        let vt_idx = ((instr >> 16) & 0x1F) as usize;
        let vs_idx = ((instr >> 11) & 0x1F) as usize;
        let vd_idx = ((instr >> 6) & 0x1F) as usize;
        let funct = instr & 0x3F;

        self.op_hits[funct as usize] += 1;

        let vs = self.vpr[vs_idx];
        let vt = self.vt_lanes(vt_idx, e);
        let mut vd = [0u16; 8];

        match funct {
            // --- Multiply / MAC ---
            0x00 => { // VMULF
                for i in 0..8 {
                    let prod = (vs[i] as i16 as i64) * (vt[i] as i16 as i64);
                    let acc = (prod << 1) + 0x8000;
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_signed_hi(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x01 => { // VMULU
                for i in 0..8 {
                    let prod = (vs[i] as i16 as i64) * (vt[i] as i16 as i64);
                    let acc = (prod << 1) + 0x8000;
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_unsigned_hi(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x02 | 0x0A => { // VRNDP (0x02) / VRNDN (0x0A)
                let neg = funct == 0x0A;
                for i in 0..8 {
                    let mut acc = self.acc48(i);
                    let mut v = vt[i] as i16 as i64;
                    if (vs_idx & 1) != 0 {
                        v <<= 16;
                    }
                    if (!neg && acc >= 0) || (neg && acc < 0) {
                        acc = (acc.wrapping_add(v) << 16) >> 16;
                    }
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_signed_hi(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x03 => { // VMULQ
                for i in 0..8 {
                    let mut prod = (vs[i] as i16 as i64) * (vt[i] as i16 as i64);
                    if prod < 0 {
                        prod += 31;
                    }
                    self.set_acc48(i, prod << 16);
                    vd[i] = (((prod >> 1).clamp(-32768, 32767) as i16) as u16) & !0xF;
                }
                self.vpr[vd_idx] = vd;
            }
            0x04 => { // VMUDL (unsigned low)
                for i in 0..8 {
                    let acc = (((vs[i] as u32) * (vt[i] as u32)) >> 16) as i64;
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_unsigned_lo(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x05 => { // VMUDM (signed vs * unsigned vt)
                for i in 0..8 {
                    let acc = (vs[i] as i16 as i64) * (vt[i] as u16 as i64);
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_signed_hi(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x06 => { // VMUDN (unsigned vs * signed vt)
                for i in 0..8 {
                    let acc = (vs[i] as u16 as i64) * (vt[i] as i16 as i64);
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_unsigned_lo(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x07 => { // VMUDH (signed high)
                for i in 0..8 {
                    let acc = ((vs[i] as i16 as i64) * (vt[i] as i16 as i64)) << 16;
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_signed_hi(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x08 => { // VMACF
                for i in 0..8 {
                    let prod = ((vs[i] as i16 as i64) * (vt[i] as i16 as i64)) << 1;
                    let acc = ((self.acc48(i).wrapping_add(prod)) << 16) >> 16;
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_signed_hi(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x09 => { // VMACU
                for i in 0..8 {
                    let prod = ((vs[i] as i16 as i64) * (vt[i] as i16 as i64)) << 1;
                    let acc = ((self.acc48(i).wrapping_add(prod)) << 16) >> 16;
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_unsigned_hi(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x0B => { // VMACQ
                for i in 0..8 {
                    let mut p = ((self.acc_hi[i] as u32) << 16) | (self.acc_md[i] as u32);
                    let ps = p as i32;
                    if ps < 0 && (ps & 0x20) == 0 {
                        p = (ps.wrapping_add(0x20)) as u32;
                    } else if ps >= 32 && (ps & 0x20) == 0 {
                        p = (ps.wrapping_sub(0x20)) as u32;
                    }
                    self.acc_hi[i] = (p >> 16) as u16;
                    self.acc_md[i] = p as u16;
                    vd[i] = ((((p as i32) >> 1).clamp(-32768, 32767) as i16) as u16) & !0xF;
                }
                self.vpr[vd_idx] = vd;
            }
            0x0C => { // VMADL
                for i in 0..8 {
                    let prod = (((vs[i] as u32) * (vt[i] as u32)) >> 16) as i64;
                    let acc = ((self.acc48(i).wrapping_add(prod)) << 16) >> 16;
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_unsigned_lo(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x0D => { // VMADM
                for i in 0..8 {
                    let prod = (vs[i] as i16 as i64) * (vt[i] as u16 as i64);
                    let acc = ((self.acc48(i).wrapping_add(prod)) << 16) >> 16;
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_signed_hi(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x0E => { // VMADN
                for i in 0..8 {
                    let prod = (vs[i] as u16 as i64) * (vt[i] as i16 as i64);
                    let acc = ((self.acc48(i).wrapping_add(prod)) << 16) >> 16;
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_unsigned_lo(acc);
                }
                self.vpr[vd_idx] = vd;
            }
            0x0F => { // VMADH
                for i in 0..8 {
                    let prod = ((vs[i] as i16 as i64) * (vt[i] as i16 as i64)) << 16;
                    let acc = ((self.acc48(i).wrapping_add(prod)) << 16) >> 16;
                    self.set_acc48(i, acc);
                    vd[i] = Self::clamp_signed_hi(acc);
                }
                self.vpr[vd_idx] = vd;
            }

            // --- Add / Sub / Abs / Accumulator Read ---
            0x10 => { // VADD
                let co = self.vco;
                for i in 0..8 {
                    let carry = ((co >> i) & 1) as i32;
                    let res = (vs[i] as i16 as i32) + (vt[i] as i16 as i32) + carry;
                    self.acc_lo[i] = res as u16;
                    vd[i] = (res.clamp(-32768, 32767) as i16) as u16;
                }
                self.vco = 0;
                self.vpr[vd_idx] = vd;
            }
            0x11 => { // VSUB
                let co = self.vco;
                for i in 0..8 {
                    let borrow = ((co >> i) & 1) as i32;
                    let res = (vs[i] as i16 as i32) - (vt[i] as i16 as i32) - borrow;
                    self.acc_lo[i] = res as u16;
                    vd[i] = (res.clamp(-32768, 32767) as i16) as u16;
                }
                self.vco = 0;
                self.vpr[vd_idx] = vd;
            }
            0x13 => { // VABS
                for i in 0..8 {
                    let s = vs[i] as i16;
                    let t = vt[i];
                    if s < 0 {
                        if t == 0x8000 {
                            self.acc_lo[i] = 0x8000;
                            vd[i] = 0x7FFF;
                        } else {
                            let r = (-(t as i16)) as u16;
                            self.acc_lo[i] = r;
                            vd[i] = r;
                        }
                    } else if s == 0 {
                        self.acc_lo[i] = 0;
                        vd[i] = 0;
                    } else {
                        self.acc_lo[i] = t;
                        vd[i] = t;
                    }
                }
                self.vpr[vd_idx] = vd;
            }
            0x14 => { // VADDC
                let mut vco = 0u16;
                for i in 0..8 {
                    let sum = (vs[i] as u32) + (vt[i] as u32);
                    self.acc_lo[i] = sum as u16;
                    vd[i] = sum as u16;
                    if sum > 0xFFFF {
                        vco |= 1 << i;
                    }
                }
                self.vco = vco;
                self.vpr[vd_idx] = vd;
            }
            0x15 => { // VSUBC
                let mut vco = 0u16;
                for i in 0..8 {
                    let diff = (vs[i] as i32) - (vt[i] as i32);
                    self.acc_lo[i] = diff as u16;
                    vd[i] = diff as u16;
                    if diff < 0 {
                        vco |= 1 << i;
                    }
                    if diff != 0 {
                        vco |= 1 << (i + 8);
                    }
                }
                self.vco = vco;
                self.vpr[vd_idx] = vd;
            }
            0x1D => { // VSAR
                self.vpr[vd_idx] = match e {
                    8 => self.acc_hi,
                    9 => self.acc_md,
                    10 => self.acc_lo,
                    _ => [0; 8],
                };
            }

            // --- Select / Compare / Clip ---
            0x20..=0x23 => { // VLT, VEQ, VNE, VGE
                let mut vcc = 0u16;
                for i in 0..8 {
                    let eq = vs[i] == vt[i];
                    let co = ((self.vco >> i) & 1) != 0;
                    let ne = ((self.vco >> (i + 8)) & 1) != 0;
                    let cond = match funct {
                        0x20 => (vs[i] as i16) < (vt[i] as i16) || (eq && ne && co),
                        0x21 => eq && !ne,
                        0x22 => !eq || ne,
                        _ => (vs[i] as i16) > (vt[i] as i16) || (eq && !(ne && co)),
                    };
                    vd[i] = if cond { vs[i] } else { vt[i] };
                    self.acc_lo[i] = vd[i];
                    if cond {
                        vcc |= 1 << i;
                    }
                }
                self.vcc = vcc;
                self.vco = 0;
                self.vpr[vd_idx] = vd;
            }
            0x24 => { // VCL
                let mut vcc = 0u16;
                for i in 0..8 {
                    let sign = ((self.vco >> i) & 1) != 0;
                    let ne = ((self.vco >> (i + 8)) & 1) != 0;
                    let mut le = ((self.vcc >> i) & 1) != 0;
                    let mut ge = ((self.vcc >> (i + 8)) & 1) != 0;
                    let ce = ((self.vce >> i) & 1) != 0;

                    if sign {
                        if !ne {
                            let sum = (vs[i] as u32) + (vt[i] as u32);
                            let carry = sum > 0xFFFF;
                            let zero = (sum & 0xFFFF) == 0;
                            le = if ce { zero || !carry } else { zero && !carry };
                        }
                        vd[i] = if le { vt[i].wrapping_neg() } else { vs[i] };
                    } else {
                        if !ne {
                            ge = vs[i] >= vt[i];
                        }
                        vd[i] = if ge { vt[i] } else { vs[i] };
                    }
                    self.acc_lo[i] = vd[i];
                    if le { vcc |= 1 << i; }
                    if ge { vcc |= 1 << (i + 8); }
                }
                self.vcc = vcc;
                self.vco = 0;
                self.vce = 0;
                self.vpr[vd_idx] = vd;
            }
            0x25 => { // VCH
                let mut vco = 0u16;
                let mut vcc = 0u16;
                let mut vce = 0u8;
                for i in 0..8 {
                    let sign = ((vs[i] ^ vt[i]) as i16) < 0;
                    let (le, ge, ne, ce);
                    if sign {
                        let sum = (vs[i] as i16 as i32) + (vt[i] as i16 as i32);
                        le = sum <= 0;
                        ge = (vt[i] as i16) < 0;
                        ce = sum == -1;
                        ne = sum != 0 && !ce;
                        vd[i] = if le { vt[i].wrapping_neg() } else { vs[i] };
                    } else {
                        let diff = (vs[i] as i16 as i32) - (vt[i] as i16 as i32);
                        ge = diff >= 0;
                        le = (vt[i] as i16) < 0;
                        ne = diff != 0;
                        ce = false;
                        vd[i] = if ge { vt[i] } else { vs[i] };
                    }
                    self.acc_lo[i] = vd[i];
                    if sign { vco |= 1 << i; }
                    if ne { vco |= 1 << (i + 8); }
                    if le { vcc |= 1 << i; }
                    if ge { vcc |= 1 << (i + 8); }
                    if ce { vce |= 1 << i; }
                }
                self.vco = vco;
                self.vcc = vcc;
                self.vce = vce;
                self.vpr[vd_idx] = vd;
            }
            0x26 => { // VCR
                let mut vcc = 0u16;
                for i in 0..8 {
                    let sign = ((vs[i] ^ vt[i]) as i16) < 0;
                    let (le, ge);
                    if sign {
                        ge = (vt[i] as i16) < 0;
                        le = (vs[i] as i16 as i32) + (vt[i] as i16 as i32) + 1 <= 0;
                        vd[i] = if le { !vt[i] } else { vs[i] };
                    } else {
                        le = (vt[i] as i16) < 0;
                        ge = (vs[i] as i16) >= (vt[i] as i16);
                        vd[i] = if ge { vt[i] } else { vs[i] };
                    }
                    self.acc_lo[i] = vd[i];
                    if le { vcc |= 1 << i; }
                    if ge { vcc |= 1 << (i + 8); }
                }
                self.vcc = vcc;
                self.vco = 0;
                self.vce = 0;
                self.vpr[vd_idx] = vd;
            }
            0x27 => { // VMRG
                for i in 0..8 {
                    vd[i] = if ((self.vcc >> i) & 1) != 0 { vs[i] } else { vt[i] };
                    self.acc_lo[i] = vd[i];
                }
                self.vco = 0;
                self.vpr[vd_idx] = vd;
            }

            // --- Logical ---
            0x28 => {
                for i in 0..8 { vd[i] = vs[i] & vt[i]; self.acc_lo[i] = vd[i]; }
                self.vpr[vd_idx] = vd;
            }
            0x29 => {
                for i in 0..8 { vd[i] = !(vs[i] & vt[i]); self.acc_lo[i] = vd[i]; }
                self.vpr[vd_idx] = vd;
            }
            0x2A => {
                for i in 0..8 { vd[i] = vs[i] | vt[i]; self.acc_lo[i] = vd[i]; }
                self.vpr[vd_idx] = vd;
            }
            0x2B => {
                for i in 0..8 { vd[i] = !(vs[i] | vt[i]); self.acc_lo[i] = vd[i]; }
                self.vpr[vd_idx] = vd;
            }
            0x2C => {
                for i in 0..8 { vd[i] = vs[i] ^ vt[i]; self.acc_lo[i] = vd[i]; }
                self.vpr[vd_idx] = vd;
            }
            0x2D => {
                for i in 0..8 { vd[i] = !(vs[i] ^ vt[i]); self.acc_lo[i] = vd[i]; }
                self.vpr[vd_idx] = vd;
            }

            // --- Single-lane Reciprocal / RSQ / Move ---
            0x30 | 0x31 | 0x32 | 0x33 | 0x34 | 0x35 | 0x36 => {
                let de = vs_idx & 7;
                let src_val = if funct == 0x33 {
                    vt[de]
                } else {
                    self.vpr[vt_idx][e & 7]
                };
                self.acc_lo = vt;
                match funct {
                    0x30 => { // VRCP
                        self.div_in_loaded = false;
                        self.compute_div(src_val as i16 as i32, false);
                        self.vpr[vd_idx][de] = self.div_out as u16;
                    }
                    0x31 => { // VRCPL
                        let x = if self.div_in_loaded {
                            ((self.div_in as i32) << 16) | (src_val as i32)
                        } else {
                            src_val as i16 as i32
                        };
                        self.div_in_loaded = false;
                        self.compute_div(x, false);
                        self.vpr[vd_idx][de] = self.div_out as u16;
                    }
                    0x32 | 0x36 => { // VRCPH / VRSQH
                        self.div_in = src_val;
                        self.div_in_loaded = true;
                        self.vpr[vd_idx][de] = (self.div_out >> 16) as u16;
                    }
                    0x33 => { // VMOV
                        self.vpr[vd_idx][de] = src_val;
                    }
                    0x34 => { // VRSQ
                        self.div_in_loaded = false;
                        self.compute_div(src_val as i16 as i32, true);
                        self.vpr[vd_idx][de] = self.div_out as u16;
                    }
                    0x35 => { // VRSQL
                        let x = if self.div_in_loaded {
                            ((self.div_in as i32) << 16) | (src_val as i32)
                        } else {
                            src_val as i16 as i32
                        };
                        self.div_in_loaded = false;
                        self.compute_div(x, true);
                        self.vpr[vd_idx][de] = self.div_out as u16;
                    }
                    _ => {}
                }
            }
            0x37 => {} // VNOP
            _ => super::log_unhandled_rsp("vu", 0, instr),
        }
    }
}

    pub fn zero_op_hits() -> [u64; 64] {
        [0; 64]
    }
