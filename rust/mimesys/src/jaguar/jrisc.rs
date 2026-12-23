//! Shared Atari Jaguar JRISC 32-bit RISC core for Tom's GPU (`IS_DSP = false`)
//! and Jerry's DSP (`IS_DSP = true`).

use serde::{Deserialize, Serialize};
use crate::jaguar::bus::{JaguarBus, INT_GPU, INT_JERRY};

// G_FLAGS / D_FLAGS bits
pub const FLAG_Z: u32       = 1 << 0;
pub const FLAG_C: u32       = 1 << 1;
pub const FLAG_N: u32       = 1 << 2;
pub const FLAG_IMASK: u32   = 1 << 3;
pub const FLAG_REGPAGE: u32 = 1 << 14;

// G_CTRL / D_CTRL bits
pub const CTRL_GO: u32 = 1 << 0;

#[derive(Clone, Serialize, Deserialize)]
pub struct JriscState {
    pub regs: [[u32; 32]; 2],
    pub flags: u32,
    pub pc: u32,
    pub ctrl: u32,
    pub mtxc: u32,
    pub mtxa: u32,
    pub end: u32,
    pub hidata: u32,  // GPU G_HIDATA (0xF02118)
    pub modulo: u32,  // DSP D_MOD    (0xF1A118)
    pub remain: u32,  // G_REMAIN / D_REMAIN (0x1C read)
    pub divctrl: u32, // G_DIVCTRL / D_DIVCTRL (0x1C write)
    pub acc: i64,     // 32-bit (GPU) / 40-bit signed (DSP) MAC accumulator
    pub pending_branch: Option<u32>,
    #[serde(skip)]
    pub steps: u64,
    #[serde(skip)]
    pub starts: u32,
}

impl JriscState {
    pub fn new(is_dsp: bool) -> Self {
        let version = if is_dsp { 3 << 12 } else { 2 << 12 };
        Self {
            regs: [[0; 32]; 2],
            flags: 0,
            pc: if is_dsp { 0x00F1_B000 } else { 0x00F0_3000 },
            ctrl: version,
            mtxc: 0,
            mtxa: 0,
            end: 0x0007_0007,
            hidata: 0,
            modulo: 0,
            remain: 0,
            divctrl: 0,
            acc: 0,
            pending_branch: None,
            steps: 0,
            starts: 0,
        }
    }

    pub fn reset(&mut self, is_dsp: bool) {
        *self = Self::new(is_dsp);
    }

    #[inline]
    pub fn running(&self) -> bool {
        (self.ctrl & CTRL_GO) != 0
    }

    #[inline]
    pub fn bank(&self) -> usize {
        if (self.flags & FLAG_IMASK) != 0 {
            0
        } else if (self.flags & FLAG_REGPAGE) != 0 {
            1
        } else {
            0
        }
    }

    /// Latch interrupt `irq` (0..=4 on GPU, 0..=5 on DSP) into CTRL bits 6..=11
    /// only when the corresponding enable bit in G_FLAGS / D_FLAGS is set.
    #[inline]
    pub fn raise_irq(&mut self, irq: u8, is_dsp: bool) {
        let enabled = if irq < 5 {
            (self.flags & (1 << (4 + irq))) != 0
        } else if is_dsp && irq == 5 {
            (self.flags & (1 << 16)) != 0
        } else {
            false
        };
        if enabled {
            self.ctrl |= 1 << (6 + irq);
        }
    }

    #[inline]
    pub fn read_reg32(&self, off: u32, is_dsp: bool) -> u32 {
        match off & 0x3C {
            0x00 => self.flags,
            0x10 => self.pc,
            0x14 => self.ctrl,
            0x18 => if is_dsp { self.modulo } else { self.hidata },
            0x1C => self.remain,
            0x20 if is_dsp => ((self.acc >> 32) as i8 as i32) as u32, // D_MACHI sign-extended
            _ => 0,
        }
    }

    /// Write a 32-bit JRISC control register. Returns `Some(cpu_irq_bit)` if CPUINT was asserted.
    pub fn write_reg32(&mut self, off: u32, val: u32, is_dsp: bool) -> Option<u16> {
        match off & 0x3C {
            0x00 => {
                // Bits 9..13 clear IRQ latches 0..4 (CTRL bits 6..10); DSP bit 17 clears IRQ 5
                let clr = (val >> 9) & 0x1F;
                self.ctrl &= !(clr << 6);
                if is_dsp && (val & (1 << 17)) != 0 {
                    self.ctrl &= !(1 << 11);
                }
                let mask = if is_dsp { 0x0001_41FF } else { 0x0000_C1FF };
                self.flags = val & mask;
            }
            0x04 => self.mtxc = val & 0x1F,
            0x08 => self.mtxa = val & 0x00FF_FFFC,
            0x0C => self.end = val,
            0x10 => {
                self.pc = val & 0x00FF_FFFE;
                self.pending_branch = None;
            }
            0x14 => {
                let was_running = (self.ctrl & CTRL_GO) != 0;
                // Preserve read-only IRQ latches (bits 6..11) and version (bits 12..15)
                let ro = self.ctrl & 0x0000_FFC0;
                self.ctrl = ro | (val & 0x0000_0019);
                if !was_running && (self.ctrl & CTRL_GO) != 0 {
                    self.starts += 1;
                }
                if (val & 0x04) != 0 {
                    self.raise_irq(0, is_dsp); // FORCEINT0
                }
                if (val & 0x02) != 0 {
                    return Some(if is_dsp { INT_JERRY } else { INT_GPU });
                }
            }
            0x18 => {
                if is_dsp {
                    self.modulo = val;
                } else {
                    self.hidata = val;
                }
            }
            0x1C => self.divctrl = val & 1,
            _ => {}
        }
        None
    }

    pub fn write_reg16(&mut self, off: u32, val: u16, is_dsp: bool) -> Option<u16> {
        let reg = off & 0x3C;
        let is_hi = (off & 2) == 0;
        let cur = match reg {
            0x00 => self.flags,
            0x04 => self.mtxc,
            0x08 => self.mtxa,
            0x0C => self.end,
            0x10 => self.pc,
            0x14 => self.ctrl,
            0x18 => if is_dsp { self.modulo } else { self.hidata },
            0x1C => self.divctrl,
            _ => 0,
        };
        let next = if is_hi {
            (cur & 0x0000_FFFF) | ((val as u32) << 16)
        } else {
            (cur & 0xFFFF_0000) | (val as u32)
        };
        if is_hi {
            match reg {
                0x00 => self.flags = (self.flags & 0xFFFF) | (next & 0x0001_0000),
                0x04 => self.mtxc = next & 0x1F,
                0x08 => self.mtxa = next & 0x00FF_FFFC,
                0x0C => self.end = next,
                0x10 => self.pc = next & 0x00FF_FFFE,
                0x14 => {} // G_CTRL / D_CTRL control bits live in the low 16 bits
                0x18 => if is_dsp { self.modulo = next; } else { self.hidata = next; },
                0x1C => self.divctrl = next & 1,
                _ => {}
            }
            None
        } else {
            self.write_reg32(reg, next, is_dsp)
        }
    }

    #[inline]
    fn set_zn(&mut self, v: u32) {
        self.flags &= !(FLAG_Z | FLAG_N);
        if v == 0 {
            self.flags |= FLAG_Z;
        }
        if (v & 0x8000_0000) != 0 {
            self.flags |= FLAG_N;
        }
    }

    #[inline]
    fn set_zcn(&mut self, v: u32, carry: bool) {
        self.flags &= !(FLAG_Z | FLAG_C | FLAG_N);
        if v == 0 {
            self.flags |= FLAG_Z;
        }
        if carry {
            self.flags |= FLAG_C;
        }
        if (v & 0x8000_0000) != 0 {
            self.flags |= FLAG_N;
        }
    }
}

#[inline]
fn sext5(v: u32) -> i32 {
    ((v as i32) << 27) >> 27
}

#[inline]
fn quick32(v: u32) -> u32 {
    if v == 0 { 32 } else { v }
}

/// Evaluate 5-bit JRISC condition code `cc` against `(Z, C, N)`.
#[inline]
fn eval_cond(cc: u32, flags: u32) -> bool {
    let z = (flags & FLAG_Z) != 0;
    let c = (flags & FLAG_C) != 0;
    let n = (flags & FLAG_N) != 0;
    match cc & 0x1F {
        0x00 | 0x10 => true,      // T  (always)
        0x01 | 0x11 => !z,        // NE / NZ
        0x02 | 0x12 => z,         // EQ / Z
        0x04 => !c,               // CC / NC
        0x05 => !c && !z,         // HI / NC_NZ
        0x06 => !c || z,          // NC_Z
        0x08 => c,                // CS / C
        0x09 => c && !z,          // C_NZ
        0x0A => c || z,           // LS / C_Z
        0x14 => !n,               // PL / NN
        0x15 => !n && !z,         // NN_NZ
        0x16 => !n || z,          // NN_Z
        0x18 => n,                // MI / N
        0x19 => n && !z,          // N_NZ
        0x1A => n || z,           // N_Z
        _ => false,               // F / unused
    }
}

#[inline]
fn cpu<const IS_DSP: bool>(bus: &JaguarBus) -> &JriscState {
    if IS_DSP { &bus.dsp } else { &bus.gpu }
}

#[inline]
fn cpu_mut<const IS_DSP: bool>(bus: &mut JaguarBus) -> &mut JriscState {
    if IS_DSP { &mut bus.dsp } else { &mut bus.gpu }
}

/// Check and dispatch a pending enabled JRISC interrupt (if not masked or in a delay slot).
fn check_interrupt<const IS_DSP: bool>(bus: &mut JaguarBus) -> bool {
    let (flags, ctrl, in_delay) = {
        let s = cpu::<IS_DSP>(bus);
        (s.flags, s.ctrl, s.pending_branch.is_some())
    };
    if in_delay || (flags & FLAG_IMASK) != 0 {
        return false;
    }

    let latches = (ctrl >> 6) & if IS_DSP { 0x3F } else { 0x1F };
    let mut enables = (flags >> 4) & 0x1F;
    if IS_DSP && (flags & (1 << 16)) != 0 {
        enables |= 1 << 5;
    }
    let active = latches & enables;
    if active == 0 {
        return false;
    }

    let irq = active.trailing_zeros();
    let (ret_pc, sp) = {
        let s = cpu_mut::<IS_DSP>(bus);
        let ret_pc = s.pc.wrapping_sub(2); // Jaguar hardware pushes PC - 2; ISRs add 2
        s.flags |= FLAG_IMASK;
        s.regs[0][31] = s.regs[0][31].wrapping_sub(4);
        let sp = s.regs[0][31];
        let base = if IS_DSP { 0x00F1_B000 } else { 0x00F0_3000 };
        s.pc = base + irq * 0x10;
        (ret_pc, sp)
    };
    bus.write32(sp & !3, ret_pc);
    true
}

/// Execute one JRISC instruction. Returns approximate cycles consumed (0 if halted).
pub fn step<const IS_DSP: bool>(bus: &mut JaguarBus) -> u32 {
    if !cpu::<IS_DSP>(bus).running() {
        return 0;
    }
    if check_interrupt::<IS_DSP>(bus) {
        return 4;
    }

    let inst_pc = cpu::<IS_DSP>(bus).pc;
    let ins = bus.read16(inst_pc);
    let next_pc = inst_pc.wrapping_add(2);

    // Latch any pending branch from the previous instruction (this instruction is its delay slot)
    let delayed_target = {
        let s = cpu_mut::<IS_DSP>(bus);
        s.pc = next_pc;
        s.steps += 1;
        s.pending_branch.take()
    };

    let op = (ins >> 10) & 0x3F;
    let r1 = ((ins >> 5) & 0x1F) as usize;
    let r2 = (ins & 0x1F) as usize;
    let bank = cpu::<IS_DSP>(bus).bank();

    let mut cycles = 1u32;

    match op {
        // 0: ADD r1, r2
        0 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let a = s.regs[bank][r2];
            let b = s.regs[bank][r1];
            let (res, c) = a.overflowing_add(b);
            s.regs[bank][r2] = res;
            s.set_zcn(res, c);
        }
        // 1: ADDC r1, r2
        1 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let a = s.regs[bank][r2] as u64;
            let b = s.regs[bank][r1] as u64;
            let cin = if (s.flags & FLAG_C) != 0 { 1u64 } else { 0 };
            let sum = a + b + cin;
            let res = sum as u32;
            s.regs[bank][r2] = res;
            s.set_zcn(res, sum > 0xFFFF_FFFF);
        }
        // 2: ADDQ #n, r2
        2 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let a = s.regs[bank][r2];
            let b = quick32(r1 as u32);
            let (res, c) = a.overflowing_add(b);
            s.regs[bank][r2] = res;
            s.set_zcn(res, c);
        }
        // 3: ADDQT #n, r2 (no flags)
        3 => {
            let s = cpu_mut::<IS_DSP>(bus);
            s.regs[bank][r2] = s.regs[bank][r2].wrapping_add(quick32(r1 as u32));
        }
        // 4: SUB r1, r2
        4 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let a = s.regs[bank][r2];
            let b = s.regs[bank][r1];
            let (res, c) = a.overflowing_sub(b);
            s.regs[bank][r2] = res;
            s.set_zcn(res, c);
        }
        // 5: SUBC r1, r2
        5 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let a = s.regs[bank][r2] as u64;
            let b = s.regs[bank][r1] as u64;
            let cin = if (s.flags & FLAG_C) != 0 { 1u64 } else { 0 };
            let sub = b + cin;
            let res = a.wrapping_sub(sub) as u32;
            s.regs[bank][r2] = res;
            s.set_zcn(res, a < sub);
        }
        // 6: SUBQ #n, r2
        6 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let a = s.regs[bank][r2];
            let b = quick32(r1 as u32);
            let (res, c) = a.overflowing_sub(b);
            s.regs[bank][r2] = res;
            s.set_zcn(res, c);
        }
        // 7: SUBQT #n, r2 (no flags)
        7 => {
            let s = cpu_mut::<IS_DSP>(bus);
            s.regs[bank][r2] = s.regs[bank][r2].wrapping_sub(quick32(r1 as u32));
        }
        // 8: NEG r2
        8 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let a = s.regs[bank][r2];
            let (res, c) = 0u32.overflowing_sub(a);
            s.regs[bank][r2] = res;
            s.set_zcn(res, c);
        }
        // 9: AND r1, r2
        9 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let res = s.regs[bank][r2] & s.regs[bank][r1];
            s.regs[bank][r2] = res;
            s.set_zn(res);
        }
        // 10: OR r1, r2
        10 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let res = s.regs[bank][r2] | s.regs[bank][r1];
            s.regs[bank][r2] = res;
            s.set_zn(res);
        }
        // 11: XOR r1, r2
        11 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let res = s.regs[bank][r2] ^ s.regs[bank][r1];
            s.regs[bank][r2] = res;
            s.set_zn(res);
        }
        // 12: NOT r2
        12 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let res = !s.regs[bank][r2];
            s.regs[bank][r2] = res;
            s.set_zn(res);
        }
        // 13: BTST #n, r2
        13 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let zero = (s.regs[bank][r2] & (1u32 << r1)) == 0;
            if zero {
                s.flags |= FLAG_Z;
            } else {
                s.flags &= !FLAG_Z;
            }
        }
        // 14: BSET #n, r2
        14 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let res = s.regs[bank][r2] | (1u32 << r1);
            s.regs[bank][r2] = res;
            s.set_zn(res);
        }
        // 15: BCLR #n, r2
        15 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let res = s.regs[bank][r2] & !(1u32 << r1);
            s.regs[bank][r2] = res;
            s.set_zn(res);
        }
        // 16: MULT r1, r2 (unsigned 16x16 -> 32)
        16 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let res = (s.regs[bank][r1] & 0xFFFF).wrapping_mul(s.regs[bank][r2] & 0xFFFF);
            s.regs[bank][r2] = res;
            s.set_zn(res);
        }
        // 17: IMULT r1, r2 (signed 16x16 -> 32)
        17 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let a = (s.regs[bank][r1] as i16) as i32;
            let b = (s.regs[bank][r2] as i16) as i32;
            let res = a.wrapping_mul(b) as u32;
            s.regs[bank][r2] = res;
            s.set_zn(res);
        }
        // 18: IMULTN r1, r2 (signed 16x16 -> MAC accumulator)
        18 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let a = (s.regs[bank][r1] as i16) as i64;
            let b = (s.regs[bank][r2] as i16) as i64;
            let prod = a * b;
            s.acc = if IS_DSP { (prod << 24) >> 24 } else { prod as i32 as i64 };
            s.set_zn(s.acc as u32);
        }
        // 19: RESMAC r2
        19 => {
            let s = cpu_mut::<IS_DSP>(bus);
            s.regs[bank][r2] = s.acc as u32;
        }
        // 20: IMACN r1, r2
        20 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let a = (s.regs[bank][r1] as i16) as i64;
            let b = (s.regs[bank][r2] as i16) as i64;
            let sum = s.acc.wrapping_add(a * b);
            s.acc = if IS_DSP { (sum << 24) >> 24 } else { sum as i32 as i64 };
        }
        // 21: DIV r1, r2 (unsigned; optional 16.16 fixed-point via DIVCTRL bit 0)
        21 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let divisor = s.regs[bank][r1] as u64;
            let dividend = if (s.divctrl & 1) != 0 {
                (s.regs[bank][r2] as u64) << 16
            } else {
                s.regs[bank][r2] as u64
            };
            if divisor == 0 {
                s.regs[bank][r2] = 0xFFFF_FFFF;
                s.remain = 0;
            } else {
                s.regs[bank][r2] = (dividend / divisor) as u32;
                s.remain = (dividend % divisor) as u32;
            }
            cycles = 16;
        }
        // 22: ABS r2
        22 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let v = s.regs[bank][r2] as i32;
            if v == i32::MIN {
                s.set_zcn(0x8000_0000, true);
            } else if v < 0 {
                let res = v.wrapping_neg() as u32;
                s.regs[bank][r2] = res;
                s.set_zcn(res, true);
            } else {
                s.set_zcn(v as u32, false);
            }
        }
        // 23: SH r1, r2 (positive r1 = logical right, negative r1 = left)
        23 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let v = s.regs[bank][r2];
            let sh = s.regs[bank][r1] as i32;
            let (res, c) = if sh > 0 {
                (if sh >= 32 { 0 } else { v >> sh }, (v & 1) != 0)
            } else if sh < 0 {
                let n = sh.unsigned_abs();
                (if n >= 32 { 0 } else { v << n }, (v & 0x8000_0000) != 0)
            } else {
                (v, false)
            };
            s.regs[bank][r2] = res;
            s.set_zcn(res, c);
        }
        // 24: SHLQ #n, r2 (encoded count = 32 - r1)
        24 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let v = s.regs[bank][r2];
            let n = 32 - (r1 as u32);
            let res = if n >= 32 { 0 } else { v << n };
            let c = (v & 0x8000_0000) != 0;
            s.regs[bank][r2] = res;
            s.set_zcn(res, c);
        }
        // 25: SHRQ #n, r2
        25 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let v = s.regs[bank][r2];
            let n = quick32(r1 as u32);
            let res = if n >= 32 { 0 } else { v >> n };
            let c = (v & 1) != 0;
            s.regs[bank][r2] = res;
            s.set_zcn(res, c);
        }
        // 26: SHA r1, r2 (positive r1 = arithmetic right, negative r1 = left)
        26 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let v = s.regs[bank][r2];
            let sh = s.regs[bank][r1] as i32;
            let (res, c) = if sh < 0 {
                let n = sh.unsigned_abs();
                (if n >= 32 { 0 } else { v << n }, (v & 0x8000_0000) != 0)
            } else {
                let res = if sh >= 32 {
                    ((v as i32) >> 31) as u32
                } else {
                    ((v as i32) >> sh) as u32
                };
                (res, (v & 1) != 0)
            };
            s.regs[bank][r2] = res;
            s.set_zcn(res, c);
        }
        // 27: SHARQ #n, r2
        27 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let v = s.regs[bank][r2];
            let n = quick32(r1 as u32);
            let res = if n >= 32 {
                ((v as i32) >> 31) as u32
            } else {
                ((v as i32) >> n) as u32
            };
            let c = (v & 1) != 0;
            s.regs[bank][r2] = res;
            s.set_zcn(res, c);
        }
        // 28: ROR r1, r2
        28 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let v = s.regs[bank][r2];
            let n = s.regs[bank][r1] & 31;
            let res = v.rotate_right(n);
            s.regs[bank][r2] = res;
            s.set_zcn(res, (v & 0x8000_0000) != 0);
        }
        // 29: RORQ #n, r2
        29 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let v = s.regs[bank][r2];
            let n = quick32(r1 as u32) & 31;
            let res = v.rotate_right(n);
            s.regs[bank][r2] = res;
            s.set_zcn(res, (v & 0x8000_0000) != 0);
        }
        // 30: CMP r1, r2
        30 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let (res, c) = s.regs[bank][r2].overflowing_sub(s.regs[bank][r1]);
            s.set_zcn(res, c);
        }
        // 31: CMPQ #n, r2 (signed 5-bit immediate -16..+15)
        31 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let imm = sext5(r1 as u32) as u32;
            let (res, c) = s.regs[bank][r2].overflowing_sub(imm);
            s.set_zcn(res, c);
        }
        // 32: GPU SAT8 r2 / DSP SUBQMOD #n, r2
        32 => {
            let s = cpu_mut::<IS_DSP>(bus);
            if IS_DSP {
                let a = s.regs[bank][r2];
                let b = quick32(r1 as u32);
                let (sub, c) = a.overflowing_sub(b);
                let res = (a & s.modulo) | (sub & !s.modulo);
                s.regs[bank][r2] = res;
                s.set_zcn(res, c);
            } else {
                let v = (s.regs[bank][r2] as i32).clamp(0, 0xFF) as u32;
                s.regs[bank][r2] = v;
                s.set_zcn(v, false);
            }
        }
        // 33: GPU SAT16 r2 / DSP SAT16S r2
        33 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let v = if IS_DSP {
                (s.regs[bank][r2] as i32).clamp(-32768, 32767) as u32
            } else {
                (s.regs[bank][r2] as i32).clamp(0, 0xFFFF) as u32
            };
            s.regs[bank][r2] = v;
            s.set_zcn(v, false);
        }
        // 34: MOVE r1, r2
        34 => {
            let s = cpu_mut::<IS_DSP>(bus);
            s.regs[bank][r2] = s.regs[bank][r1];
        }
        // 35: MOVEQ #n, r2 (unsigned 0..31)
        35 => {
            let s = cpu_mut::<IS_DSP>(bus);
            s.regs[bank][r2] = r1 as u32;
        }
        // 36: MOVETA r1, r2 (active -> alternate)
        36 => {
            let s = cpu_mut::<IS_DSP>(bus);
            s.regs[bank ^ 1][r2] = s.regs[bank][r1];
        }
        // 37: MOVEFA r1, r2 (alternate -> active)
        37 => {
            let s = cpu_mut::<IS_DSP>(bus);
            s.regs[bank][r2] = s.regs[bank ^ 1][r1];
        }
        // 38: MOVEI #imm32, r2 (word-swapped: low 16 bits at PC+2, high 16 bits at PC+4)
        38 => {
            let lo = bus.read16(next_pc) as u32;
            let hi = bus.read16(next_pc.wrapping_add(2)) as u32;
            let s = cpu_mut::<IS_DSP>(bus);
            s.pc = next_pc.wrapping_add(4);
            s.regs[bank][r2] = (hi << 16) | lo;
            cycles = 2;
        }
        // 39: LOADB (r1), r2
        39 => {
            let addr = cpu::<IS_DSP>(bus).regs[bank][r1];
            let v = bus.read8(addr) as u32;
            cpu_mut::<IS_DSP>(bus).regs[bank][r2] = v;
        }
        // 40: LOADW (r1), r2
        40 => {
            let addr = cpu::<IS_DSP>(bus).regs[bank][r1] & !1;
            let v = bus.read16(addr) as u32;
            cpu_mut::<IS_DSP>(bus).regs[bank][r2] = v;
        }
        // 41: LOAD (r1), r2
        41 => {
            let addr = cpu::<IS_DSP>(bus).regs[bank][r1] & !3;
            let v = bus.read32(addr);
            cpu_mut::<IS_DSP>(bus).regs[bank][r2] = v;
        }
        // 42: GPU LOADP (r1), r2 / DSP SAT32S r2
        42 => {
            if IS_DSP {
                let s = cpu_mut::<IS_DSP>(bus);
                let hi8 = (s.acc >> 32) as i8 as i64;
                let full = (hi8 << 32) | (s.regs[bank][r2] as u32 as i64);
                let res = full.clamp(i32::MIN as i64, i32::MAX as i64) as i32 as u32;
                s.regs[bank][r2] = res;
                s.set_zcn(res, false);
            } else {
                let addr = cpu::<IS_DSP>(bus).regs[bank][r1] & !7;
                let hi = bus.read32(addr);
                let lo = bus.read32(addr.wrapping_add(4));
                let s = cpu_mut::<IS_DSP>(bus);
                s.hidata = hi;
                s.regs[bank][r2] = lo;
            }
        }
        // 43: LOAD (r14 + n), r2
        43 => {
            let base = cpu::<IS_DSP>(bus).regs[bank][14];
            let addr = base.wrapping_add(quick32(r1 as u32) << 2) & !3;
            let v = bus.read32(addr);
            cpu_mut::<IS_DSP>(bus).regs[bank][r2] = v;
        }
        // 44: LOAD (r15 + n), r2
        44 => {
            let base = cpu::<IS_DSP>(bus).regs[bank][15];
            let addr = base.wrapping_add(quick32(r1 as u32) << 2) & !3;
            let v = bus.read32(addr);
            cpu_mut::<IS_DSP>(bus).regs[bank][r2] = v;
        }
        // 45: STOREB r2, (r1)
        45 => {
            let (addr, val) = {
                let s = cpu::<IS_DSP>(bus);
                (s.regs[bank][r1], s.regs[bank][r2] as u8)
            };
            bus.write8(addr, val);
        }
        // 46: STOREW r2, (r1)
        46 => {
            let (addr, val) = {
                let s = cpu::<IS_DSP>(bus);
                (s.regs[bank][r1] & !1, s.regs[bank][r2] as u16)
            };
            bus.write16(addr, val);
        }
        // 47: STORE r2, (r1)
        47 => {
            let (addr, val) = {
                let s = cpu::<IS_DSP>(bus);
                (s.regs[bank][r1] & !3, s.regs[bank][r2])
            };
            bus.write32(addr, val);
        }
        // 48: GPU STOREP r2, (r1) / DSP MIRROR r2
        48 => {
            if IS_DSP {
                let s = cpu_mut::<IS_DSP>(bus);
                let res = s.regs[bank][r2].reverse_bits();
                s.regs[bank][r2] = res;
                s.set_zn(res);
            } else {
                let (addr, hi, lo) = {
                    let s = cpu::<IS_DSP>(bus);
                    (s.regs[bank][r1] & !7, s.hidata, s.regs[bank][r2])
                };
                bus.write32(addr, hi);
                bus.write32(addr.wrapping_add(4), lo);
            }
        }
        // 49: STORE r2, (r14 + n)
        49 => {
            let (addr, val) = {
                let s = cpu::<IS_DSP>(bus);
                let a = s.regs[bank][14].wrapping_add(quick32(r1 as u32) << 2) & !3;
                (a, s.regs[bank][r2])
            };
            bus.write32(addr, val);
        }
        // 50: STORE r2, (r15 + n)
        50 => {
            let (addr, val) = {
                let s = cpu::<IS_DSP>(bus);
                let a = s.regs[bank][15].wrapping_add(quick32(r1 as u32) << 2) & !3;
                (a, s.regs[bank][r2])
            };
            bus.write32(addr, val);
        }
        // 51: MOVE PC, r2 (address of THIS instruction)
        51 => {
            cpu_mut::<IS_DSP>(bus).regs[bank][r2] = inst_pc;
        }
        // 52: JUMP cc, (r1)
        52 => {
            let s = cpu_mut::<IS_DSP>(bus);
            if eval_cond(r2 as u32, s.flags) {
                s.pending_branch = Some(s.regs[bank][r1] & 0x00FF_FFFE);
            }
        }
        // 53: JR cc, n (5-bit signed word offset from PC+2)
        53 => {
            let s = cpu_mut::<IS_DSP>(bus);
            if eval_cond(r2 as u32, s.flags) {
                let off = (sext5(r1 as u32) << 1) as u32;
                s.pending_branch = Some(next_pc.wrapping_add(off) & 0x00FF_FFFE);
            }
        }
        // 54: MMULT r1, r2
        54 => {
            let (width, col_major, mut addr, alt) = {
                let s = cpu::<IS_DSP>(bus);
                let w = (s.mtxc & 0xF) as usize;
                let col = (s.mtxc & 0x10) != 0;
                (w, col, s.mtxa, s.regs[bank ^ 1])
            };
            let local_base = addr & 0x00FF_F000;
            let mut off = addr & 0x0FFC;
            let stride = if col_major { (width as u32) * 4 } else { 4 };
            let mut sum = 0i64;
            for i in 0..width {
                let reg_val = alt[(r1 + (i >> 1)) & 31];
                let a = if (i & 1) == 0 {
                    (reg_val & 0xFFFF) as i16 as i64
                } else {
                    (reg_val >> 16) as i16 as i64
                };
                let b = (bus.read32(local_base | off) as i16) as i64;
                sum = sum.wrapping_add(a * b);
                off = (off.wrapping_add(stride)) & 0x0FFC;
            }
            addr = local_base | off;
            let s = cpu_mut::<IS_DSP>(bus);
            s.mtxa = addr;
            s.acc = if IS_DSP { (sum << 24) >> 24 } else { sum as i32 as i64 };
            let res = s.acc as u32;
            s.regs[bank][r2] = res;
            s.set_zn(res);
            cycles = width.max(1) as u32;
        }
        // 55: MTOI r1, r2 (IEEE-754 mantissa + sign -> 24-bit signed integer)
        55 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let v = s.regs[bank][r1];
            let res = if (v & 0x7FFF_FFFF) == 0 {
                0
            } else {
                let m = (v & 0x007F_FFFF) | 0x0080_0000;
                if (v & 0x8000_0000) != 0 {
                    (m as i32).wrapping_neg() as u32
                } else {
                    m
                }
            };
            s.regs[bank][r2] = res;
            s.set_zn(res);
        }
        // 56: NORMI r1, r2 (signed shift count for SH to place MSB at bit 23)
        56 => {
            let s = cpu_mut::<IS_DSP>(bus);
            let v = s.regs[bank][r1];
            let res = if v == 0 {
                0
            } else {
                let msb = 31 - v.leading_zeros() as i32;
                (msb - 23) as u32
            };
            s.regs[bank][r2] = res;
            s.set_zn(res);
        }
        // 57: NOP
        57 => {}
        // 58: LOAD (r14 + r1), r2
        58 => {
            let addr = {
                let s = cpu::<IS_DSP>(bus);
                s.regs[bank][14].wrapping_add(s.regs[bank][r1]) & !3
            };
            let v = bus.read32(addr);
            cpu_mut::<IS_DSP>(bus).regs[bank][r2] = v;
        }
        // 59: LOAD (r15 + r1), r2
        59 => {
            let addr = {
                let s = cpu::<IS_DSP>(bus);
                s.regs[bank][15].wrapping_add(s.regs[bank][r1]) & !3
            };
            let v = bus.read32(addr);
            cpu_mut::<IS_DSP>(bus).regs[bank][r2] = v;
        }
        // 60: STORE r2, (r14 + r1)
        60 => {
            let (addr, val) = {
                let s = cpu::<IS_DSP>(bus);
                (s.regs[bank][14].wrapping_add(s.regs[bank][r1]) & !3, s.regs[bank][r2])
            };
            bus.write32(addr, val);
        }
        // 61: STORE r2, (r15 + r1)
        61 => {
            let (addr, val) = {
                let s = cpu::<IS_DSP>(bus);
                (s.regs[bank][15].wrapping_add(s.regs[bank][r1]) & !3, s.regs[bank][r2])
            };
            bus.write32(addr, val);
        }
        // 62: GPU SAT24 r2 / DSP NOP
        62 => {
            if !IS_DSP {
                let s = cpu_mut::<IS_DSP>(bus);
                let v = (s.regs[bank][r2] as i32).clamp(0, 0x00FF_FFFF) as u32;
                s.regs[bank][r2] = v;
                s.set_zcn(v, false);
            }
        }
        // 63: GPU PACK/UNPACK r2 / DSP ADDQMOD #n, r2
        63 => {
            let s = cpu_mut::<IS_DSP>(bus);
            if IS_DSP {
                let a = s.regs[bank][r2];
                let b = quick32(r1 as u32);
                let (add, c) = a.overflowing_add(b);
                let res = (a & s.modulo) | (add & !s.modulo);
                s.regs[bank][r2] = res;
                s.set_zcn(res, c);
            } else {
                let v = s.regs[bank][r2];
                s.regs[bank][r2] = if r1 == 0 {
                    // PACK: 0000_CCCC_0000_RRRR_0000_0000_YYYYYYYY -> CCCCRRRRYYYYYYYY
                    ((v >> 12) & 0xF000) | ((v >> 8) & 0x0F00) | (v & 0x00FF)
                } else {
                    // UNPACK: CCCCRRRRYYYYYYYY -> 0000_CCCC_0000_RRRR_0000_0000_YYYYYYYY
                    ((v & 0xF000) << 12) | ((v & 0x0F00) << 8) | (v & 0x00FF)
                };
            }
        }
        _ => unreachable!(),
    }

    // Apply branch taken by the PREVIOUS instruction after its delay slot finishes
    if let Some(target) = delayed_target {
        cpu_mut::<IS_DSP>(bus).pc = target;
    }

    cycles
}
