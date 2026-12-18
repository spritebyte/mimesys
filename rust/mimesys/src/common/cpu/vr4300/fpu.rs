//! VR4300 COP1 IEEE-754 Floating-Point Unit (.S, .D, .W, .L, FR=0/FR=1 aliasing).

use serde::{Deserialize, Serialize};

pub const FCR0_ID: u32 = 0x0000_0B00; // VR4300 FPU revision
pub const FCR31_COND: u32 = 1 << 23;

#[derive(Clone, Serialize, Deserialize)]
pub struct Fpu {
    pub fpr: [u64; 32],
    pub fcr31: u32,
}

impl Default for Fpu {
    fn default() -> Self {
        Self::new()
    }
}

impl Fpu {
    pub fn new() -> Self {
        Self { fpr: [0; 32], fcr31: 0 }
    }

    pub fn reset(&mut self) {
        self.fpr.fill(0);
        self.fcr31 = 0;
    }

    #[inline]
    pub fn condition(&self) -> bool {
        (self.fcr31 & FCR31_COND) != 0
    }

    #[inline]
    pub fn set_condition(&mut self, c: bool) {
        if c {
            self.fcr31 |= FCR31_COND;
        } else {
            self.fcr31 &= !FCR31_COND;
        }
    }

    /// Read a 32-bit raw value respecting `Status.FR`.
    #[inline]
    pub fn read_u32(&self, reg: usize, fr: bool) -> u32 {
        if fr {
            self.fpr[reg & 31] as u32
        } else {
            let pair = self.fpr[reg & 30];
            if (reg & 1) != 0 { (pair >> 32) as u32 } else { pair as u32 }
        }
    }

    /// Write a 32-bit raw value respecting `Status.FR`.
    #[inline]
    pub fn write_u32(&mut self, reg: usize, fr: bool, val: u32) {
        if fr {
            let slot = &mut self.fpr[reg & 31];
            *slot = (*slot & 0xFFFF_FFFF_0000_0000) | (val as u64);
        } else {
            let slot = &mut self.fpr[reg & 30];
            if (reg & 1) != 0 {
                *slot = (*slot & 0x0000_0000_FFFF_FFFF) | ((val as u64) << 32);
            } else {
                *slot = (*slot & 0xFFFF_FFFF_0000_0000) | (val as u64);
            }
        }
    }

    /// Read a 64-bit raw value respecting `Status.FR`.
    #[inline]
    pub fn read_u64(&self, reg: usize, fr: bool) -> u64 {
        let idx = if fr { reg & 31 } else { reg & 30 };
        self.fpr[idx]
    }

    /// Write a 64-bit raw value respecting `Status.FR`.
    #[inline]
    pub fn write_u64(&mut self, reg: usize, fr: bool, val: u64) {
        let idx = if fr { reg & 31 } else { reg & 30 };
        self.fpr[idx] = val;
    }

    #[inline]
    pub fn read_f32(&self, reg: usize, fr: bool) -> f32 {
        f32::from_bits(self.read_u32(reg, fr))
    }

    #[inline]
    pub fn write_f32(&mut self, reg: usize, fr: bool, val: f32) {
        self.write_u32(reg, fr, val.to_bits());
    }

    #[inline]
    pub fn read_f64(&self, reg: usize, fr: bool) -> f64 {
        f64::from_bits(self.read_u64(reg, fr))
    }

    #[inline]
    pub fn write_f64(&mut self, reg: usize, fr: bool, val: f64) {
        self.write_u64(reg, fr, val.to_bits());
    }

    pub fn read_ctrl(&self, reg: usize) -> u32 {
        match reg {
            0 => FCR0_ID,
            31 => self.fcr31,
            _ => 0,
        }
    }

    pub fn write_ctrl(&mut self, reg: usize, val: u32) {
        if reg == 31 {
            // Preserve writable bits (FS=24, C=23, Cause=17..12, Enables=11..7, Flags=6..2, RM=1..0)
            self.fcr31 = val & 0x0183_FFFF;
        }
    }

    #[inline]
    fn round_f64(&self, v: f64, mode: u32) -> f64 {
        match mode & 3 {
            0 => round_ties_even(v), // RN
            1 => v.trunc(),          // RZ
            2 => v.ceil(),           // RP (+inf)
            _ => v.floor(),          // RM (-inf)
        }
    }

    /// Execute a COP1 computational/conversion/compare instruction (`fmt` in `0x10..=0x15`).
    pub fn exec_op(&mut self, instr: u32, fr: bool) {
        let fmt = (instr >> 21) & 0x1F;
        let ft = ((instr >> 16) & 0x1F) as usize;
        let fs = ((instr >> 11) & 0x1F) as usize;
        let fd = ((instr >> 6) & 0x1F) as usize;
        let funct = instr & 0x3F;
        let rm = self.fcr31 & 3;

        match fmt {
            // Single-precision (.S)
            0x10 => {
                let a = self.read_f32(fs, fr);
                let b = self.read_f32(ft, fr);
                match funct {
                    0x00 => self.write_f32(fd, fr, a + b),
                    0x01 => self.write_f32(fd, fr, a - b),
                    0x02 => self.write_f32(fd, fr, a * b),
                    0x03 => self.write_f32(fd, fr, a / b),
                    0x04 => self.write_f32(fd, fr, a.sqrt()),
                    0x05 => self.write_f32(fd, fr, a.abs()),
                    0x06 => self.write_u32(fd, fr, self.read_u32(fs, fr)),
                    0x07 => self.write_f32(fd, fr, -a),
                    0x08 => self.write_u64(fd, fr, f64_to_i64(round_ties_even(a as f64)) as u64),
                    0x09 => self.write_u64(fd, fr, f64_to_i64((a as f64).trunc()) as u64),
                    0x0A => self.write_u64(fd, fr, f64_to_i64((a as f64).ceil()) as u64),
                    0x0B => self.write_u64(fd, fr, f64_to_i64((a as f64).floor()) as u64),
                    0x0C => self.write_u32(fd, fr, f64_to_i32(round_ties_even(a as f64)) as u32),
                    0x0D => self.write_u32(fd, fr, f64_to_i32((a as f64).trunc()) as u32),
                    0x0E => self.write_u32(fd, fr, f64_to_i32((a as f64).ceil()) as u32),
                    0x0F => self.write_u32(fd, fr, f64_to_i32((a as f64).floor()) as u32),
                    0x21 => self.write_f64(fd, fr, a as f64),
                    0x24 => self.write_u32(fd, fr, f64_to_i32(self.round_f64(a as f64, rm)) as u32),
                    0x25 => self.write_u64(fd, fr, f64_to_i64(self.round_f64(a as f64, rm)) as u64),
                    0x30..=0x3F => self.compare(a as f64, b as f64, funct & 0xF),
                    _ => {}
                }
            }
            // Double-precision (.D)
            0x11 => {
                let a = self.read_f64(fs, fr);
                let b = self.read_f64(ft, fr);
                match funct {
                    0x00 => self.write_f64(fd, fr, a + b),
                    0x01 => self.write_f64(fd, fr, a - b),
                    0x02 => self.write_f64(fd, fr, a * b),
                    0x03 => self.write_f64(fd, fr, a / b),
                    0x04 => self.write_f64(fd, fr, a.sqrt()),
                    0x05 => self.write_f64(fd, fr, a.abs()),
                    0x06 => self.write_u64(fd, fr, self.read_u64(fs, fr)),
                    0x07 => self.write_f64(fd, fr, -a),
                    0x08 => self.write_u64(fd, fr, f64_to_i64(round_ties_even(a)) as u64),
                    0x09 => self.write_u64(fd, fr, f64_to_i64(a.trunc()) as u64),
                    0x0A => self.write_u64(fd, fr, f64_to_i64(a.ceil()) as u64),
                    0x0B => self.write_u64(fd, fr, f64_to_i64(a.floor()) as u64),
                    0x0C => self.write_u32(fd, fr, f64_to_i32(round_ties_even(a)) as u32),
                    0x0D => self.write_u32(fd, fr, f64_to_i32(a.trunc()) as u32),
                    0x0E => self.write_u32(fd, fr, f64_to_i32(a.ceil()) as u32),
                    0x0F => self.write_u32(fd, fr, f64_to_i32(a.floor()) as u32),
                    0x20 => self.write_f32(fd, fr, a as f32),
                    0x24 => self.write_u32(fd, fr, f64_to_i32(self.round_f64(a, rm)) as u32),
                    0x25 => self.write_u64(fd, fr, f64_to_i64(self.round_f64(a, rm)) as u64),
                    0x30..=0x3F => self.compare(a, b, funct & 0xF),
                    _ => {}
                }
            }
            // 32-bit signed integer (.W)
            0x14 => {
                let a = self.read_u32(fs, fr) as i32;
                match funct {
                    0x20 => self.write_f32(fd, fr, a as f32),
                    0x21 => self.write_f64(fd, fr, a as f64),
                    _ => {}
                }
            }
            // 64-bit signed integer (.L)
            0x15 => {
                let a = self.read_u64(fs, fr) as i64;
                match funct {
                    0x20 => self.write_f32(fd, fr, a as f32),
                    0x21 => self.write_f64(fd, fr, a as f64),
                    _ => {}
                }
            }
            _ => {}
        }
    }

    fn compare(&mut self, a: f64, b: f64, cond: u32) {
        let c = if a.is_nan() || b.is_nan() {
            (cond & 1) != 0
        } else {
            ((cond & 2) != 0 && a == b) || ((cond & 4) != 0 && a < b)
        };
        self.set_condition(c);
    }
}

#[inline]
fn round_ties_even(v: f64) -> f64 {
    let r = v.round();
    if (v - r).abs() == 0.5 && (r % 2.0) != 0.0 {
        if r > 0.0 { r - 1.0 } else { r + 1.0 }
    } else {
        r
    }
}

#[inline]
fn f64_to_i32(v: f64) -> i32 {
    if !v.is_finite() || v < -2147483648.0 || v > 2147483647.0 {
        i32::MAX
    } else {
        v as i32
    }
}

#[inline]
fn f64_to_i64(v: f64) -> i64 {
    if !v.is_finite() || v < -9223372036854775808.0 || v >= 9223372036854775808.0 {
        i64::MAX
    } else {
        v as i64
    }
}