//! The DSP interpreter, after Dolphin's DSPInterpreter.cpp and DSPInt*.cpp
//! (GPL-2.0-or-later): one function per Dolphin op, with its helpers and the condition
//! codes. Extended ops (the low byte of many arithmetic ops) run first, their register
//! writes held back until the main op is done.
#![allow(clippy::unusual_byte_groupings)]

use super::core::*;

pub type Interp = DspCore;
pub type Op = fn(&mut DspCore, u16);

pub const REG_AR0: usize = 0x00;
pub const REG_IX0: usize = 0x04;
pub const REG_WR0: usize = 0x08;
pub const REG_ST0: usize = 0x0C;
pub const REG_ACH0: usize = 0x10;
pub const REG_CR: usize = 0x12;
pub const REG_SR: usize = 0x13;
pub const REG_PRODL: usize = 0x14;
pub const REG_PRODM: usize = 0x15;
pub const REG_PRODH: usize = 0x16;
pub const REG_PRODM2: usize = 0x17;
pub const REG_AXL0: usize = 0x18;
pub const REG_AXH0: usize = 0x1A;
pub const REG_ACL0: usize = 0x1C;
pub const REG_ACM0: usize = 0x1E;

pub fn is_carry_add(val: u64, res: u64) -> bool { val > res }
pub fn is_carry_sub(val: u64, res: u64) -> bool { val >= res }
pub fn is_overflow(v1: i64, v2: i64, res: i64) -> bool { ((v1 ^ res) & (v2 ^ res)) < 0 }
pub fn is_over_s32(acc: i64) -> bool { acc != acc as i32 as i64 }
pub fn convert_long_acc(v: i64) -> i64 { v.wrapping_shl(24) >> 24 }
pub fn round_long_acc(v: i64) -> i64 {
    if v & 0x10000 != 0 { v.wrapping_add(0x8000) & !0xFFFF } else { v.wrapping_add(0x7FFF) & !0xFFFF }
}

impl DspCore {
    // ---- stepping ----

    pub fn decode_inst(&self, inst: u16) -> Decoded {
        let (_, extended) = self.template(inst);
        let ext = extended.then(|| {
            let e = if inst >> 12 == 3 { inst & 0x7F } else { inst & 0xFF };
            match self.ext_index[e as usize] { 0xFF => Interp::nop_ext as Op, i => super::tables::EXT_OPS[i as usize].2 }
        });
        let op = match self.op_index[inst as usize] { 0xFF => Interp::nop as Op, i => super::tables::OPS[i as usize].2 };
        Decoded { inst, op, ext }
    }

    #[inline(always)]
    fn execute(&mut self, d: Decoded) {
        match d.ext {
            Some(ext) => {
                ext(self, d.inst);
                (d.op)(self, d.inst);
                self.apply_write_back_log();
            }
            None => (d.op)(self, d.inst),
        }
    }

    pub fn step(&mut self) {
        if self.exceptions != 0 { self.check_exceptions(); }
        self.steps += 1;
        let at = self.pc;
        let inst = self.fetch();
        // (the word is compared, so new code in IRAM is never run from an old decode)
        let slot = (at as usize & 0xFFF) | (at as usize >> 3 & 0x1000);
        let mut d = self.decoded[slot];
        if d.inst != inst {
            d = self.decode_inst(inst);
            self.decoded[slot] = d;
        }
        self.execute(d);
        let pc = self.pc;
        if self.is_loop_end(pc.wrapping_sub(1)) { self.handle_loop(); }
    }

    /// Run up to `cycles` instructions (as Dolphin's RunCycles: stops when halted, or at
    /// an idle loop after the first few)
    pub fn run_cycles(&mut self, mut cycles: i32) {
        for _ in 0..8 {
            if self.control_reg & CR_HALT != 0 { return; }
            self.step();
            cycles -= 1;
            if cycles <= 0 { return; }
        }
        loop {
            for _ in 0..8 {
                if self.control_reg & CR_HALT != 0 { return; }
                if self.is_idle_skip(self.pc) { return; }
                self.step();
                cycles -= 1;
                if cycles <= 0 { return; }
            }
            for _ in 0..200 {
                self.step();
                cycles -= 1;
                if cycles <= 0 { return; }
            }
        }
    }

    // ---- helpers ----

    pub fn sr(&self, f: u16) -> bool { self.r.sr & f != 0 }

    pub fn check_condition(&self, c: u8) -> bool {
        let less = self.sr(SR_OVERFLOW) != self.sr(SR_SIGN);
        let zero = self.sr(SR_ARITH_ZERO);
        let cond_b = !(self.sr(SR_OVER_S32) || self.sr(SR_TOP2BITS)) || zero;
        match c & 0xF {
            0xF => true,
            0x0 => !less,
            0x1 => less,
            0x2 => !less && !zero,
            0x3 => less || zero,
            0x4 => !zero,
            0x5 => zero,
            0x6 => !self.sr(SR_CARRY),
            0x7 => self.sr(SR_CARRY),
            0x8 => !self.sr(SR_OVER_S32),
            0x9 => self.sr(SR_OVER_S32),
            0xA => !cond_b,
            0xB => cond_b,
            0xC => !self.sr(SR_LOGIC_ZERO),
            0xD => self.sr(SR_LOGIC_ZERO),
            _ => self.sr(SR_OVERFLOW),
        }
    }

    pub fn increment_ar(&self, reg: usize) -> u16 {
        let (ar, wr) = (self.r.ar[reg] as u32, self.r.wr[reg] as u32);
        let mut nar = ar.wrapping_add(1);
        if (nar ^ ar) > ((wr | 1) << 1) { nar = nar.wrapping_sub(wr + 1); }
        nar as u16
    }

    pub fn decrement_ar(&self, reg: usize) -> u16 {
        let (ar, wr) = (self.r.ar[reg] as u32, self.r.wr[reg] as u32);
        let mut nar = ar.wrapping_add(wr);
        if ((nar ^ ar) & ((wr | 1) << 1)) > wr { nar = nar.wrapping_sub(wr + 1); }
        nar as u16
    }

    pub fn increase_ar(&self, reg: usize, ix: i16) -> u16 {
        let (ar, wr) = (self.r.ar[reg] as u32, self.r.wr[reg] as u32);
        let ix = ix as i32 as u32;
        let mx = (wr | 1) << 1;
        let mut nar = ar.wrapping_add(ix);
        let dar = (nar ^ ar ^ ix) & mx;
        if (ix as i32) >= 0 {
            if dar > wr { nar = nar.wrapping_sub(wr + 1); }
        } else if ((nar.wrapping_add(wr + 1) ^ nar) & dar) <= wr {
            nar = nar.wrapping_add(wr + 1);
        }
        nar as u16
    }

    pub fn decrease_ar(&self, reg: usize, ix: i16) -> u16 {
        let (ar, wr) = (self.r.ar[reg] as u32, self.r.wr[reg] as u32);
        let ix = ix as i32 as u32;
        let mx = (wr | 1) << 1;
        let mut nar = ar.wrapping_sub(ix);
        let dar = (nar ^ ar ^ !ix) & mx;
        if ix > 0xFFFF_8000 {
            if dar > wr { nar = nar.wrapping_sub(wr + 1); }
        } else if ((nar.wrapping_add(wr + 1) ^ nar) & dar) <= wr {
            nar = nar.wrapping_add(wr + 1);
        }
        nar as u16
    }

    pub fn long_acx(&self, r: usize) -> i64 { self.r.ax_val(r) as i32 as i64 }
    pub fn ax_low(&self, r: usize) -> i16 { self.r.ax[r][0] as i16 }
    pub fn ax_high(&self, r: usize) -> i16 { self.r.ax[r][1] as i16 }
    pub fn long_acc(&self, r: usize) -> i64 { self.r.ac_val(r) as i64 }
    pub fn set_long_acc(&mut self, r: usize, v: i64) { self.r.set_ac_val(r, (v.wrapping_shl(24) >> 24) as u64); }
    pub fn acc_low(&self, r: usize) -> i16 { self.r.ac[r].0 as i16 }
    pub fn acc_mid(&self, r: usize) -> i16 { self.r.ac[r].1 as i16 }
    pub fn acc_high(&self, r: usize) -> i16 { self.r.ac[r].2 as i16 }

    pub fn long_product(&self) -> i64 {
        let p = self.r.prod;
        let mut val = (p[2] as u8 as i8 as i64) << 32;
        let mut low = p[1] as i64;
        low += p[3] as i64;
        low <<= 16;
        low |= p[0] as i64;
        val = val.wrapping_add(low);
        val
    }

    pub fn long_product_rounded(&self) -> i64 { round_long_acc(self.long_product()) }

    pub fn set_long_product(&mut self, v: i64) { self.r.set_prod_val(v as u64 & 0x0000_00FF_FFFF_FFFF); }

    pub fn multiply_product(&self, a: u16, b: u16, sign: u8) -> i64 {
        let mut prod: i64 = if sign == 1 && self.sr(SR_MUL_UNSIGNED) {
            (a as u32).wrapping_mul(b as u32) as i64
        } else if sign == 2 && self.sr(SR_MUL_UNSIGNED) {
            (a as i32).wrapping_mul(b as i16 as i32) as i64
        } else {
            (a as i16 as i32 * b as i16 as i32) as i64
        };
        if !self.sr(SR_MUL_MODIFY) { prod <<= 1; }
        prod
    }

    pub fn multiply(&self, a: u16, b: u16, sign: u8) -> i64 { self.multiply_product(a, b, sign) }
    pub fn multiply_add(&self, a: u16, b: u16, sign: u8) -> i64 { self.long_product().wrapping_add(self.multiply_product(a, b, sign)) }
    pub fn multiply_sub(&self, a: u16, b: u16, sign: u8) -> i64 { self.long_product().wrapping_sub(self.multiply_product(a, b, sign)) }

    pub fn multiply_mulx(&self, axh0: u8, axh1: u8, v1: u16, v2: u16) -> i64 {
        match (axh0, axh1) {
            (0, 0) => self.multiply(v1, v2, 1),
            (0, 1) => self.multiply(v1, v2, 2),
            (1, 0) => self.multiply(v2, v1, 2),
            _ => self.multiply(v1, v2, 0),
        }
    }

    pub fn update_sr16(&mut self, v: i16, carry: bool, overflow: bool, over_s32: bool) {
        self.r.sr &= !SR_CMP_MASK;
        if carry { self.r.sr |= SR_CARRY; }
        if overflow { self.r.sr |= SR_OVERFLOW | SR_OVERFLOW_STICKY; }
        if v == 0 { self.r.sr |= SR_ARITH_ZERO; }
        if v < 0 { self.r.sr |= SR_SIGN; }
        if over_s32 { self.r.sr |= SR_OVER_S32; }
        let t = (v as u16) >> 14;
        if t == 0 || t == 3 { self.r.sr |= SR_TOP2BITS; }
    }

    pub fn update_sr64(&mut self, v: i64, carry: bool, overflow: bool) {
        self.r.sr &= !SR_CMP_MASK;
        if carry { self.r.sr |= SR_CARRY; }
        if overflow { self.r.sr |= SR_OVERFLOW | SR_OVERFLOW_STICKY; }
        if v == 0 { self.r.sr |= SR_ARITH_ZERO; }
        if v < 0 { self.r.sr |= SR_SIGN; }
        if is_over_s32(v) { self.r.sr |= SR_OVER_S32; }
        let t = v & 0xC000_0000;
        if t == 0 || t == 0xC000_0000 { self.r.sr |= SR_TOP2BITS; }
    }

    pub fn sr64(&mut self, v: i64) { self.update_sr64(v, false, false); }

    pub fn update_sr64_add(&mut self, v1: i64, v2: i64, res: i64) {
        self.update_sr64(res, is_carry_add(v1 as u64, res as u64), is_overflow(v1, v2, res));
    }

    pub fn update_sr64_sub(&mut self, v1: i64, v2: i64, res: i64) {
        self.update_sr64(res, is_carry_sub(v1 as u64, res as u64), is_overflow(v1, v2.wrapping_neg(), res));
    }

    pub fn update_sr_logic_zero(&mut self, v: bool) {
        if v { self.r.sr |= SR_LOGIC_ZERO } else { self.r.sr &= !SR_LOGIC_ZERO }
    }

    pub fn op_read_register(&mut self, reg: usize) -> u16 {
        let reg = reg & 0x1F;
        match reg {
            0x0C..=0x0F => self.pop_stack(reg - REG_ST0),
            0x00..=0x03 => self.r.ar[reg],
            0x04..=0x07 => self.r.ix[reg - REG_IX0],
            0x08..=0x0B => self.r.wr[reg - REG_WR0],
            0x10 | 0x11 => self.r.ac[reg - REG_ACH0].2 as u16,
            REG_CR => self.r.cr,
            REG_SR => self.r.sr,
            REG_PRODL => self.r.prod[0],
            REG_PRODM => self.r.prod[1],
            REG_PRODH => self.r.prod[2],
            REG_PRODM2 => self.r.prod[3],
            0x18 | 0x19 => self.r.ax[reg - REG_AXL0][0],
            0x1A | 0x1B => self.r.ax[reg - REG_AXH0][1],
            0x1C | 0x1D => self.r.ac[reg - REG_ACL0].0,
            _ => {
                let r = reg - REG_ACM0;
                if self.sr(SR_40_MODE_BIT) {
                    let acc = self.long_acc(r);
                    if acc != acc as i32 as i64 { return if acc > 0 { 0x7FFF } else { 0x8000 }; }
                }
                self.r.ac[r].1
            }
        }
    }

    pub fn op_write_register(&mut self, reg: usize, v: u16) {
        let reg = reg & 0x1F;
        match reg {
            0x10 | 0x11 => self.r.ac[reg - REG_ACH0].2 = v as i8 as i32 as u32,
            0x0C..=0x0F => self.store_stack(reg - REG_ST0, v),
            0x00..=0x03 => self.r.ar[reg] = v,
            0x04..=0x07 => self.r.ix[reg - REG_IX0] = v,
            0x08..=0x0B => self.r.wr[reg - REG_WR0] = v,
            REG_CR => self.r.cr = v & 0xFF,
            REG_SR => self.r.sr = v & !SR_100,
            REG_PRODL => self.r.prod[0] = v,
            REG_PRODM => self.r.prod[1] = v,
            REG_PRODH => self.r.prod[2] = v & 0xFF,
            REG_PRODM2 => self.r.prod[3] = v,
            0x18 | 0x19 => self.r.ax[reg - REG_AXL0][0] = v,
            0x1A | 0x1B => self.r.ax[reg - REG_AXH0][1] = v,
            0x1C | 0x1D => self.r.ac[reg - REG_ACL0].0 = v,
            _ => self.r.ac[reg - REG_ACM0].1 = v,
        }
    }

    pub fn conditional_extend_accum(&mut self, reg: usize) {
        if reg != REG_ACM0 && reg != REG_ACM0 + 1 { return; }
        if !self.sr(SR_40_MODE_BIT) { return; }
        let r = reg - REG_ACM0;
        let v = self.r.ac[r].1;
        self.r.ac[r].2 = if v & 0x8000 != 0 { 0xFFFF_FFFF } else { 0 };
        self.r.ac[r].0 = 0;
    }

    pub fn apply_write_back_log(&mut self) {
        let mut i = 0;
        while self.wb_idx[i] != -1 {
            let (idx, v) = (self.wb_idx[i] as usize, self.wb_log[i]);
            self.op_write_register(idx, v);
            self.wb_idx[i] = -1;
            i += 1;
        }
    }

    pub fn write_to_back_log(&mut self, i: usize, idx: usize, v: u16) {
        self.wb_log[i] = v;
        self.wb_idx[i] = idx as i8;
    }

    pub fn nop(&mut self, opc: u16) {
        // (the real nop is 0; anything else is an unknown opcode: the first few logged)
        static LOGGED: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        if opc != 0 && LOGGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 8 {
            crate::dlog!("GC DSP: unknown opcode {opc:04X} at {:04X}", self.pc.wrapping_sub(1));
        }
    }

    // ---- arithmetic (DSPIntArithmetic.cpp) ----

    pub fn clr(&mut self, opc: u16) { let r = (opc >> 11 & 1) as usize; self.set_long_acc(r, 0); self.sr64(0); }
    pub fn clrl(&mut self, opc: u16) {
        let r = (opc >> 8 & 1) as usize;
        let acc = round_long_acc(self.long_acc(r));
        self.set_long_acc(r, acc);
        self.sr64(acc);
    }
    pub fn andcf(&mut self, opc: u16) {
        let r = (opc >> 8 & 1) as usize;
        let imm = self.fetch();
        let v = self.acc_mid(r) as u16;
        self.update_sr_logic_zero(v & imm == imm);
    }
    pub fn andf(&mut self, opc: u16) {
        let r = (opc >> 8 & 1) as usize;
        let imm = self.fetch();
        let v = self.acc_mid(r) as u16;
        self.update_sr_logic_zero(v & imm == 0);
    }
    pub fn tst(&mut self, opc: u16) { let acc = self.long_acc((opc >> 11 & 1) as usize); self.sr64(acc); }
    pub fn tstaxh(&mut self, opc: u16) { let v = self.ax_high((opc >> 8 & 1) as usize); self.update_sr16(v, false, false, false); }
    pub fn cmp(&mut self, _opc: u16) {
        let (a0, a1) = (self.long_acc(0), self.long_acc(1));
        let res = convert_long_acc(a0.wrapping_sub(a1));
        self.update_sr64_sub(a0, a1, res);
    }
    pub fn cmpaxh(&mut self, opc: u16) {
        let (rr, sr) = ((opc >> 12 & 1) as usize, (opc >> 11 & 1) as usize);
        let acc = self.long_acc(sr);
        let ax = (self.ax_high(rr) as i64) << 16;
        let res = convert_long_acc(acc.wrapping_sub(ax));
        self.update_sr64_sub(acc, ax, res);
    }
    pub fn cmpi(&mut self, opc: u16) {
        let r = (opc >> 8 & 1) as usize;
        let v = self.long_acc(r);
        let imm = (self.fetch() as i16 as i64) << 16;
        let res = convert_long_acc(v.wrapping_sub(imm));
        self.update_sr64_sub(v, imm, res);
    }
    pub fn cmpis(&mut self, opc: u16) {
        let r = (opc >> 8 & 1) as usize;
        let acc = self.long_acc(r);
        let imm = (opc as u8 as i8 as i64) << 16;
        let res = convert_long_acc(acc.wrapping_sub(imm));
        self.update_sr64_sub(acc, imm, res);
    }
    fn logic_mid(&mut self, d: usize, v: u16) {
        self.r.ac[d].1 = v;
        let o = is_over_s32(self.long_acc(d));
        self.update_sr16(v as i16, false, false, o);
    }
    pub fn xorr(&mut self, opc: u16) { let (d, s) = ((opc >> 8 & 1) as usize, (opc >> 9 & 1) as usize); let v = self.r.ac[d].1 ^ self.r.ax[s][1]; self.logic_mid(d, v); }
    pub fn andr(&mut self, opc: u16) { let (d, s) = ((opc >> 8 & 1) as usize, (opc >> 9 & 1) as usize); let v = self.r.ac[d].1 & self.r.ax[s][1]; self.logic_mid(d, v); }
    pub fn orr(&mut self, opc: u16) { let (d, s) = ((opc >> 8 & 1) as usize, (opc >> 9 & 1) as usize); let v = self.r.ac[d].1 | self.r.ax[s][1]; self.logic_mid(d, v); }
    pub fn andc(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let v = self.r.ac[d].1 & self.r.ac[1 - d].1; self.logic_mid(d, v); }
    pub fn orc(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let v = self.r.ac[d].1 | self.r.ac[1 - d].1; self.logic_mid(d, v); }
    pub fn xorc(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let v = self.r.ac[d].1 ^ self.r.ac[1 - d].1; self.logic_mid(d, v); }
    pub fn notc(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let v = self.r.ac[d].1 ^ 0xFFFF; self.logic_mid(d, v); }
    pub fn xori(&mut self, opc: u16) { let r = (opc >> 8 & 1) as usize; let imm = self.fetch(); let v = self.r.ac[r].1 ^ imm; self.logic_mid(r, v); }
    pub fn andi(&mut self, opc: u16) { let r = (opc >> 8 & 1) as usize; let imm = self.fetch(); let v = self.r.ac[r].1 & imm; self.logic_mid(r, v); }
    pub fn ori(&mut self, opc: u16) { let r = (opc >> 8 & 1) as usize; let imm = self.fetch(); let v = self.r.ac[r].1 | imm; self.logic_mid(r, v); }

    /// AXL0 / AXL1 / AXH0 / AXH1 as a signed 16-bit value
    fn ax_reg18(&self, sreg: usize) -> i64 {
        match sreg { 0 | 1 => self.r.ax[sreg][0] as i16 as i64, _ => self.r.ax[sreg - 2][1] as i16 as i64 }
    }
    fn add_to(&mut self, d: usize, a: i64, b: i64) { self.set_long_acc(d, a.wrapping_add(b)); let r = self.long_acc(d); self.update_sr64_add(a, b, r); }
    fn sub_from(&mut self, d: usize, a: i64, b: i64) { self.set_long_acc(d, a.wrapping_sub(b)); let r = self.long_acc(d); self.update_sr64_sub(a, b, r); }

    pub fn addr(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let ax = self.ax_reg18((opc >> 9 & 3) as usize) << 16; let acc = self.long_acc(d); self.add_to(d, acc, ax); }
    pub fn addax(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let ax = self.long_acx((opc >> 9 & 1) as usize); let acc = self.long_acc(d); self.add_to(d, acc, ax); }
    pub fn add(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let (a0, a1) = (self.long_acc(d), self.long_acc(1 - d)); self.add_to(d, a0, a1); }
    pub fn addp(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let (acc, p) = (self.long_acc(d), self.long_product()); self.add_to(d, acc, p); }
    pub fn addaxl(&mut self, opc: u16) {
        let (s, d) = ((opc >> 9 & 1) as usize, (opc >> 8 & 1) as usize);
        let acc = self.long_acc(d) as u64;
        let acx = self.ax_low(s) as u16 as u64;
        self.set_long_acc(d, acc.wrapping_add(acx) as i64);
        let r = self.long_acc(d);
        self.update_sr64_add(acc as i64, acx as i64, r);
    }
    pub fn addi(&mut self, opc: u16) { let a = (opc >> 8 & 1) as usize; let acc = self.long_acc(a); let imm = (self.fetch() as i16 as i64) << 16; self.add_to(a, acc, imm); }
    pub fn addis(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let acc = self.long_acc(d); let imm = (opc as u8 as i8 as i64) << 16; self.add_to(d, acc, imm); }
    pub fn incm(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let acc = self.long_acc(d); self.add_to(d, acc, 0x10000); }
    pub fn inc(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let acc = self.long_acc(d); self.add_to(d, acc, 1); }
    pub fn subr(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let ax = self.ax_reg18((opc >> 9 & 3) as usize) << 16; let acc = self.long_acc(d); self.sub_from(d, acc, ax); }
    pub fn subax(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let ax = self.long_acx((opc >> 9 & 1) as usize); let acc = self.long_acc(d); self.sub_from(d, acc, ax); }
    pub fn sub(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let (a, b) = (self.long_acc(d), self.long_acc(1 - d)); self.sub_from(d, a, b); }
    pub fn subp(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let (acc, p) = (self.long_acc(d), self.long_product()); self.sub_from(d, acc, p); }
    pub fn decm(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let acc = self.long_acc(d); self.sub_from(d, acc, 0x10000); }
    pub fn dec(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let acc = self.long_acc(d); self.sub_from(d, acc, 1); }
    pub fn neg(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let acc = self.long_acc(d); self.sub_from(d, 0, acc); }
    pub fn abs(&mut self, opc: u16) {
        let d = (opc >> 11 & 1) as usize;
        let mut acc = self.long_acc(d);
        if acc < 0 { acc = acc.wrapping_neg(); }
        self.set_long_acc(d, acc);
        let v = self.long_acc(d);
        self.sr64(v);
    }
    pub fn movr(&mut self, opc: u16) { let a = (opc >> 8 & 1) as usize; let ax = self.ax_reg18((opc >> 9 & 3) as usize) << 16; self.set_long_acc(a, ax); self.sr64(ax); }
    pub fn movax(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let acx = self.long_acx((opc >> 9 & 1) as usize); self.set_long_acc(d, acx); self.sr64(acx); }
    pub fn mov(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let acc = self.long_acc(1 - d); self.set_long_acc(d, acc); self.sr64(acc); }
    fn set_and_flag(&mut self, r: usize, v: i64) { self.set_long_acc(r, v); let x = self.long_acc(r); self.sr64(x); }
    pub fn lsl16(&mut self, opc: u16) { let a = (opc >> 8 & 1) as usize; let acc = self.long_acc(a).wrapping_shl(16); self.set_and_flag(a, acc); }
    pub fn lsr16(&mut self, opc: u16) { let a = (opc >> 8 & 1) as usize; let acc = (self.long_acc(a) as u64 & 0xFF_FFFF_FFFF) >> 16; self.set_and_flag(a, acc as i64); }
    pub fn asr16(&mut self, opc: u16) { let a = (opc >> 11 & 1) as usize; let acc = self.long_acc(a) >> 16; self.set_and_flag(a, acc); }
    pub fn lsl(&mut self, opc: u16) { let r = (opc >> 8 & 1) as usize; let acc = (self.long_acc(r) as u64).wrapping_shl((opc & 0x3F) as u32); self.set_and_flag(r, acc as i64); }
    pub fn lsr(&mut self, opc: u16) {
        let r = (opc >> 8 & 1) as usize;
        let acc = self.long_acc(r) as u64 & 0xFF_FFFF_FFFF;
        let shift = if opc & 0x3F == 0 { 0 } else { 0x40 - (opc & 0x3F) as u32 };
        self.set_and_flag(r, acc.checked_shr(shift).unwrap_or(0) as i64);
    }
    pub fn asl(&mut self, opc: u16) { self.lsl(opc); }
    pub fn asr(&mut self, opc: u16) {
        let d = (opc >> 8 & 1) as usize;
        let shift = if opc & 0x3F == 0 { 0 } else { 0x40 - (opc & 0x3F) as u32 };
        let acc = self.long_acc(d) >> shift.min(63);
        self.set_and_flag(d, acc);
    }
    /// the signed shift amount from a register: 0, -(64 - n) for bit 6 set, or n
    fn shift_amount(v: u16) -> i32 {
        if v & 0x3F == 0 { 0 } else if v & 0x40 != 0 { -0x40 + (v & 0x3F) as i32 } else { (v & 0x3F) as i32 }
    }
    fn shift_u(acc: u64, s: i32, right_positive: bool) -> u64 {
        let s = if right_positive { -s } else { s };
        if s > 0 { acc.wrapping_shl(s as u32) } else if s < 0 { acc >> (-s) as u32 } else { acc }
    }
    fn shift_s(acc: i64, s: i32, right_positive: bool) -> i64 {
        let s = if right_positive { -s } else { s };
        if s > 0 { acc.wrapping_shl(s as u32) } else if s < 0 { acc >> ((-s) as u32).min(63) } else { acc }
    }
    pub fn lsrn(&mut self, _opc: u16) {
        let s = Self::shift_amount(self.acc_mid(1) as u16);
        let acc = self.long_acc(0) as u64 & 0xFF_FFFF_FFFF;
        self.set_and_flag(0, Self::shift_u(acc, s, true) as i64);
    }
    pub fn asrn(&mut self, _opc: u16) {
        let s = Self::shift_amount(self.acc_mid(1) as u16);
        let acc = self.long_acc(0);
        self.set_and_flag(0, Self::shift_s(acc, s, true));
    }
    pub fn lsrnrx(&mut self, opc: u16) {
        let (d, sr) = ((opc >> 8 & 1) as usize, (opc >> 9 & 1) as usize);
        let s = Self::shift_amount(self.r.ax[sr][1]);
        let acc = self.long_acc(d) as u64 & 0xFF_FFFF_FFFF;
        self.set_and_flag(d, Self::shift_u(acc, s, false) as i64);
    }
    pub fn asrnrx(&mut self, opc: u16) {
        let (d, sr) = ((opc >> 8 & 1) as usize, (opc >> 9 & 1) as usize);
        let s = Self::shift_amount(self.r.ax[sr][1]);
        let acc = self.long_acc(d);
        self.set_and_flag(d, Self::shift_s(acc, s, false));
    }
    pub fn lsrnr(&mut self, opc: u16) {
        let d = (opc >> 8 & 1) as usize;
        let s = Self::shift_amount(self.acc_mid(1 - d) as u16);
        let acc = self.long_acc(d) as u64 & 0xFF_FFFF_FFFF;
        self.set_and_flag(d, Self::shift_u(acc, s, false) as i64);
    }
    pub fn asrnr(&mut self, opc: u16) {
        let d = (opc >> 8 & 1) as usize;
        let s = Self::shift_amount(self.acc_mid(1 - d) as u16);
        let acc = self.long_acc(d);
        self.set_and_flag(d, Self::shift_s(acc, s, false));
    }

    // ---- branches (DSPIntBranch.cpp) ----

    pub fn call(&mut self, opc: u16) {
        let dest = self.fetch();
        if self.check_condition((opc & 0xF) as u8) { let pc = self.pc; self.store_stack(0, pc); self.pc = dest; }
    }
    pub fn callr(&mut self, opc: u16) {
        if !self.check_condition((opc & 0xF) as u8) { return; }
        let addr = self.op_read_register((opc >> 5 & 7) as usize);
        let pc = self.pc;
        self.store_stack(0, pc);
        self.pc = addr;
    }
    pub fn ifcc(&mut self, opc: u16) { if !self.check_condition((opc & 0xF) as u8) { self.skip_instruction(); } }
    pub fn jcc(&mut self, opc: u16) { let dest = self.fetch(); if self.check_condition((opc & 0xF) as u8) { self.pc = dest; } }
    pub fn jmprcc(&mut self, opc: u16) { if self.check_condition((opc & 0xF) as u8) { self.pc = self.op_read_register((opc >> 5 & 7) as usize); } }
    pub fn ret(&mut self, opc: u16) { if self.check_condition((opc & 0xF) as u8) { self.pc = self.pop_stack(0); } }
    pub fn rti(&mut self, opc: u16) {
        if !self.check_condition((opc & 0xF) as u8) { return; }
        self.r.sr = self.pop_stack(1);
        self.pc = self.pop_stack(0);
    }
    pub fn halt(&mut self, _opc: u16) { self.control_reg |= CR_HALT; self.pc = self.pc.wrapping_sub(1); }

    pub fn handle_loop(&mut self) {
        let (call, loop_addr) = (self.r.st[0], self.r.st[2]);
        if loop_addr > 0 && self.r.st[3] > 0 && self.pc.wrapping_sub(1) == loop_addr {
            self.r.st[3] -= 1;
            if self.r.st[3] > 0 {
                self.pc = call;
            } else {
                self.pop_stack(0);
                self.pop_stack(2);
                self.pop_stack(3);
            }
        }
    }

    fn start_loop(&mut self, cnt: u16, loop_pc: u16) {
        let pc = self.pc;
        self.store_stack(0, pc);
        self.store_stack(2, loop_pc);
        self.store_stack(3, cnt);
    }
    pub fn loop_(&mut self, opc: u16) {
        let cnt = self.op_read_register((opc & 0x1F) as usize);
        let lp = self.pc;
        if cnt != 0 { self.start_loop(cnt, lp) } else { self.skip_instruction() }
    }
    pub fn loopi(&mut self, opc: u16) {
        let cnt = opc & 0xFF;
        let lp = self.pc;
        if cnt != 0 { self.start_loop(cnt, lp) } else { self.skip_instruction() }
    }
    pub fn bloop(&mut self, opc: u16) {
        let cnt = self.op_read_register((opc & 0x1F) as usize);
        let lp = self.fetch();
        if cnt != 0 { self.start_loop(cnt, lp) } else { self.pc = lp; self.skip_instruction(); }
    }
    pub fn bloopi(&mut self, opc: u16) {
        let cnt = opc & 0xFF;
        let lp = self.fetch();
        if cnt != 0 { self.start_loop(cnt, lp) } else { self.pc = lp; self.skip_instruction(); }
    }

    // ---- loads / stores (DSPIntLoadStore.cpp) ----

    fn cr_addr(&self, opc: u16) -> u16 { (self.r.cr << 8) | (opc & 0xFF) }
    pub fn srsh(&mut self, opc: u16) { let v = self.op_read_register((opc >> 8 & 1) as usize + REG_ACH0); let a = self.cr_addr(opc); self.write_dmem(a, v); }
    pub fn srs(&mut self, opc: u16) { let v = self.op_read_register((opc >> 8 & 3) as usize + REG_ACL0); let a = self.cr_addr(opc); self.write_dmem(a, v); }
    pub fn lrs(&mut self, opc: u16) {
        let reg = (opc >> 8 & 7) as usize + 0x18;
        let a = self.cr_addr(opc);
        let v = self.read_dmem(a);
        self.op_write_register(reg, v);
        self.conditional_extend_accum(reg);
    }
    pub fn lr(&mut self, opc: u16) {
        let reg = (opc & 0x1F) as usize;
        let a = self.fetch();
        let v = self.read_dmem(a);
        self.op_write_register(reg, v);
        self.conditional_extend_accum(reg);
    }
    pub fn sr_(&mut self, opc: u16) { let a = self.fetch(); let v = self.op_read_register((opc & 0x1F) as usize); self.write_dmem(a, v); }
    pub fn si(&mut self, opc: u16) { let a = opc as u8 as i8 as i16 as u16; let imm = self.fetch(); self.write_dmem(a, imm); }
    fn lrr_common(&mut self, opc: u16) -> usize {
        let (s, d) = ((opc >> 5 & 3) as usize, (opc & 0x1F) as usize);
        let a = self.op_read_register(s);
        let v = self.read_dmem(a);
        self.op_write_register(d, v);
        self.conditional_extend_accum(d);
        s
    }
    pub fn lrr(&mut self, opc: u16) { self.lrr_common(opc); }
    pub fn lrrd(&mut self, opc: u16) { let s = self.lrr_common(opc); self.r.ar[s] = self.decrement_ar(s); }
    pub fn lrri(&mut self, opc: u16) { let s = self.lrr_common(opc); self.r.ar[s] = self.increment_ar(s); }
    pub fn lrrn(&mut self, opc: u16) { let s = self.lrr_common(opc); self.r.ar[s] = self.increase_ar(s, self.r.ix[s] as i16); }
    fn srr_common(&mut self, opc: u16) -> usize {
        let (d, s) = ((opc >> 5 & 3) as usize, (opc & 0x1F) as usize);
        let v = self.op_read_register(s);
        let a = self.r.ar[d];
        self.write_dmem(a, v);
        d
    }
    pub fn srr(&mut self, opc: u16) { self.srr_common(opc); }
    pub fn srrd(&mut self, opc: u16) { let d = self.srr_common(opc); self.r.ar[d] = self.decrement_ar(d); }
    pub fn srri(&mut self, opc: u16) { let d = self.srr_common(opc); self.r.ar[d] = self.increment_ar(d); }
    pub fn srrn(&mut self, opc: u16) { let d = self.srr_common(opc); self.r.ar[d] = self.increase_ar(d, self.r.ix[d] as i16); }
    fn ilrr_common(&mut self, opc: u16) -> usize {
        let reg = (opc & 3) as usize;
        let d = REG_ACM0 + (opc >> 8 & 1) as usize;
        self.r.ac[d - REG_ACM0].1 = self.read_imem(self.r.ar[reg]);
        self.conditional_extend_accum(d);
        reg
    }
    pub fn ilrr(&mut self, opc: u16) { self.ilrr_common(opc); }
    pub fn ilrrd(&mut self, opc: u16) { let r = self.ilrr_common(opc); self.r.ar[r] = self.decrement_ar(r); }
    pub fn ilrri(&mut self, opc: u16) { let r = self.ilrr_common(opc); self.r.ar[r] = self.increment_ar(r); }
    pub fn ilrrn(&mut self, opc: u16) { let r = self.ilrr_common(opc); self.r.ar[r] = self.increase_ar(r, self.r.ix[r] as i16); }

    // ---- misc (DSPIntMisc.cpp) ----

    pub fn mrr(&mut self, opc: u16) {
        let (s, d) = ((opc & 0x1F) as usize, (opc >> 5 & 0x1F) as usize);
        let v = self.op_read_register(s);
        self.op_write_register(d, v);
        self.conditional_extend_accum(d);
    }
    pub fn lri(&mut self, opc: u16) { let r = (opc & 0x1F) as usize; let imm = self.fetch(); self.op_write_register(r, imm); self.conditional_extend_accum(r); }
    pub fn lris(&mut self, opc: u16) {
        let r = (opc >> 8 & 7) as usize + REG_AXL0;
        let imm = opc as u8 as i8 as i16 as u16;
        self.op_write_register(r, imm);
        self.conditional_extend_accum(r);
    }
    pub fn nx(&mut self, _opc: u16) {}
    pub fn dar(&mut self, opc: u16) { let i = (opc & 3) as usize; self.r.ar[i] = self.decrement_ar(i); }
    pub fn iar(&mut self, opc: u16) { let i = (opc & 3) as usize; self.r.ar[i] = self.increment_ar(i); }
    pub fn subarn(&mut self, opc: u16) { let d = (opc & 3) as usize; self.r.ar[d] = self.decrease_ar(d, self.r.ix[d] as i16); }
    pub fn addarn(&mut self, opc: u16) { let (d, s) = ((opc & 3) as usize, (opc >> 2 & 3) as usize); self.r.ar[d] = self.increase_ar(d, self.r.ix[s] as i16); }
    pub fn sbclr(&mut self, opc: u16) { self.r.sr &= !(1u16 << ((opc & 7) + 6)); }
    pub fn sbset(&mut self, opc: u16) { self.r.sr |= 1u16 << ((opc & 7) + 6); }
    pub fn srbith(&mut self, opc: u16) {
        match opc >> 8 & 7 {
            2 => self.r.sr &= !SR_MUL_MODIFY,
            3 => self.r.sr |= SR_MUL_MODIFY,
            4 => self.r.sr &= !SR_MUL_UNSIGNED,
            5 => self.r.sr |= SR_MUL_UNSIGNED,
            6 => self.r.sr &= !SR_40_MODE_BIT,
            7 => self.r.sr |= SR_40_MODE_BIT,
            _ => {}
        }
    }

    // ---- multiplier (DSPIntMultiplier.cpp) ----

    pub fn clrp(&mut self, _opc: u16) { self.r.prod = [0x0000, 0xFFF0, 0x00FF, 0x0010]; }
    pub fn tstprod(&mut self, _opc: u16) { let p = self.long_product(); self.sr64(p); }
    pub fn movp(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let acc = self.long_product(); self.set_long_acc(d, acc); self.sr64(acc); }
    pub fn movnp(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let acc = self.long_product().wrapping_neg(); self.set_long_acc(d, acc); self.sr64(acc); }
    pub fn movpz(&mut self, opc: u16) { let d = (opc >> 8 & 1) as usize; let acc = self.long_product_rounded(); self.set_long_acc(d, acc); self.sr64(acc); }
    pub fn addpaxz(&mut self, opc: u16) {
        let (d, s) = ((opc >> 8 & 1) as usize, (opc >> 9 & 1) as usize);
        let old = self.long_product();
        let prod = self.long_product_rounded();
        let ax = self.long_acx(s);
        self.set_long_acc(d, prod.wrapping_add(ax & !0xFFFF));
        let res = self.long_acc(d);
        self.update_sr64(res, is_carry_add(old as u64, res as u64), false);
    }
    pub fn mulaxh(&mut self, _opc: u16) { let v = self.ax_high(0) as u16; let p = self.multiply(v, v, 0); self.set_long_product(p); }
    pub fn mul(&mut self, opc: u16) { let s = (opc >> 11 & 1) as usize; let p = self.multiply(self.ax_high(s) as u16, self.ax_low(s) as u16, 0); self.set_long_product(p); }
    /// the "acc op, then prod = a * b" family: acc computed first, then the product
    fn mul_then_acc(&mut self, r: usize, acc: i64, a: u16, b: u16, kind: u8) {
        let p = if kind == 0 { self.multiply(a, b, 0) } else { self.multiply_mulx(((kind >> 4) & 1) as u8, (kind & 1) as u8, a, b) };
        self.set_long_product(p);
        self.set_long_acc(r, acc);
        let v = self.long_acc(r);
        self.sr64(v);
    }
    pub fn mulac(&mut self, opc: u16) {
        let (r, s) = ((opc >> 8 & 1) as usize, (opc >> 11 & 1) as usize);
        let acc = self.long_acc(r).wrapping_add(self.long_product());
        self.mul_then_acc(r, acc, self.ax_low(s) as u16, self.ax_high(s) as u16, 0);
    }
    pub fn mulmv(&mut self, opc: u16) {
        let (r, s) = ((opc >> 8 & 1) as usize, (opc >> 11 & 1) as usize);
        let acc = self.long_product();
        self.mul_then_acc(r, acc, self.ax_low(s) as u16, self.ax_high(s) as u16, 0);
    }
    pub fn mulmvz(&mut self, opc: u16) {
        let (r, s) = ((opc >> 8 & 1) as usize, (opc >> 11 & 1) as usize);
        let acc = self.long_product_rounded();
        self.mul_then_acc(r, acc, self.ax_low(s) as u16, self.ax_high(s) as u16, 0);
    }
    fn mulx_vals(&self, sreg: usize, treg: usize) -> (u16, u16) {
        let v1 = if sreg == 0 { self.ax_low(0) } else { self.ax_high(0) } as u16;
        let v2 = if treg == 0 { self.ax_low(1) } else { self.ax_high(1) } as u16;
        (v1, v2)
    }
    pub fn mulx(&mut self, opc: u16) {
        let (t, s) = ((opc >> 11 & 1) as usize, (opc >> 12 & 1) as usize);
        let (v1, v2) = self.mulx_vals(s, t);
        let p = self.multiply_mulx(s as u8, t as u8, v1, v2);
        self.set_long_product(p);
    }
    fn mulx_acc(&mut self, opc: u16, acc: i64) {
        let (r, t, s) = ((opc >> 8 & 1) as usize, (opc >> 11 & 1) as usize, (opc >> 12 & 1) as usize);
        let (v1, v2) = self.mulx_vals(s, t);
        self.mul_then_acc(r, acc, v1, v2, 0x80 | (s as u8) << 4 | t as u8);
    }
    pub fn mulxac(&mut self, opc: u16) { let r = (opc >> 8 & 1) as usize; let acc = self.long_acc(r).wrapping_add(self.long_product()); self.mulx_acc(opc, acc); }
    pub fn mulxmv(&mut self, opc: u16) { let acc = self.long_product(); self.mulx_acc(opc, acc); }
    pub fn mulxmvz(&mut self, opc: u16) { let acc = self.long_product_rounded(); self.mulx_acc(opc, acc); }
    pub fn mulc(&mut self, opc: u16) {
        let (t, s) = ((opc >> 11 & 1) as usize, (opc >> 12 & 1) as usize);
        let p = self.multiply(self.acc_mid(s) as u16, self.ax_high(t) as u16, 0);
        self.set_long_product(p);
    }
    fn mulc_acc(&mut self, opc: u16, acc: i64) {
        let (r, t, s) = ((opc >> 8 & 1) as usize, (opc >> 11 & 1) as usize, (opc >> 12 & 1) as usize);
        self.mul_then_acc(r, acc, self.acc_mid(s) as u16, self.ax_high(t) as u16, 0);
    }
    pub fn mulcac(&mut self, opc: u16) { let r = (opc >> 8 & 1) as usize; let acc = self.long_acc(r).wrapping_add(self.long_product()); self.mulc_acc(opc, acc); }
    pub fn mulcmv(&mut self, opc: u16) { let acc = self.long_product(); self.mulc_acc(opc, acc); }
    pub fn mulcmvz(&mut self, opc: u16) { let acc = self.long_product_rounded(); self.mulc_acc(opc, acc); }
    pub fn maddx(&mut self, opc: u16) {
        let (t, s) = ((opc >> 8 & 1) as usize, (opc >> 9 & 1) as usize);
        let (v1, v2) = self.mulx_vals(s, t);
        let p = self.multiply_add(v1, v2, 0);
        self.set_long_product(p);
    }
    pub fn msubx(&mut self, opc: u16) {
        let (t, s) = ((opc >> 8 & 1) as usize, (opc >> 9 & 1) as usize);
        let (v1, v2) = self.mulx_vals(s, t);
        let p = self.multiply_sub(v1, v2, 0);
        self.set_long_product(p);
    }
    pub fn maddc(&mut self, opc: u16) {
        let (t, s) = ((opc >> 8 & 1) as usize, (opc >> 9 & 1) as usize);
        let p = self.multiply_add(self.acc_mid(s) as u16, self.ax_high(t) as u16, 0);
        self.set_long_product(p);
    }
    pub fn msubc(&mut self, opc: u16) {
        let (t, s) = ((opc >> 8 & 1) as usize, (opc >> 9 & 1) as usize);
        let p = self.multiply_sub(self.acc_mid(s) as u16, self.ax_high(t) as u16, 0);
        self.set_long_product(p);
    }
    pub fn madd(&mut self, opc: u16) { let s = (opc >> 8 & 1) as usize; let p = self.multiply_add(self.ax_low(s) as u16, self.ax_high(s) as u16, 0); self.set_long_product(p); }
    pub fn msub(&mut self, opc: u16) { let s = (opc >> 8 & 1) as usize; let p = self.multiply_sub(self.ax_low(s) as u16, self.ax_high(s) as u16, 0); self.set_long_product(p); }

    // ---- extended ops (DSPIntExtOps.cpp): writes go to the back log ----

    pub fn nop_ext(&mut self, _opc: u16) {}
    pub fn dr(&mut self, opc: u16) { let r = (opc & 3) as usize; let v = self.decrement_ar(r); self.write_to_back_log(0, r, v); }
    pub fn ir(&mut self, opc: u16) { let r = (opc & 3) as usize; let v = self.increment_ar(r); self.write_to_back_log(0, r, v); }
    pub fn nr(&mut self, opc: u16) { let r = (opc & 3) as usize; let v = self.increase_ar(r, self.r.ix[r] as i16); self.write_to_back_log(0, r, v); }
    pub fn mv(&mut self, opc: u16) {
        let (s, d) = ((opc & 3) as usize + REG_ACL0, (opc >> 2 & 3) as usize);
        let v = self.op_read_register(s);
        self.write_to_back_log(0, d + REG_AXL0, v);
    }
    pub fn s(&mut self, opc: u16) {
        let (d, s) = ((opc & 3) as usize, (opc >> 3 & 3) as usize + REG_ACL0);
        let v = self.op_read_register(s);
        let a = self.r.ar[d];
        self.write_dmem(a, v);
        let n = self.increment_ar(d);
        self.write_to_back_log(0, d, n);
    }
    pub fn sn(&mut self, opc: u16) {
        let (d, s) = ((opc & 3) as usize, (opc >> 3 & 3) as usize + REG_ACL0);
        let v = self.op_read_register(s);
        let a = self.r.ar[d];
        self.write_dmem(a, v);
        let n = self.increase_ar(d, self.r.ix[d] as i16);
        self.write_to_back_log(0, d, n);
    }
    fn l_common(&mut self, opc: u16, step_ix: bool) {
        let (s, d) = ((opc & 3) as usize, (opc >> 3 & 7) as usize + REG_AXL0);
        let next = if step_ix { self.increase_ar(s, self.r.ix[s] as i16) } else { self.increment_ar(s) };
        let a = self.r.ar[s];
        let v = self.read_dmem(a);
        if d >= REG_ACM0 && self.sr(SR_40_MODE_BIT) {
            self.write_to_back_log(0, d - REG_ACM0 + REG_ACH0, if v & 0x8000 != 0 { 0xFFFF } else { 0 });
            self.write_to_back_log(1, d, v);
            self.write_to_back_log(2, d - REG_ACM0 + REG_ACL0, 0);
            self.write_to_back_log(3, s, next);
        } else {
            self.write_to_back_log(0, d, v);
            self.write_to_back_log(1, s, next);
        }
    }
    pub fn l(&mut self, opc: u16) { self.l_common(opc, false); }
    pub fn ln(&mut self, opc: u16) { self.l_common(opc, true); }
    /// LS / SL family: store an ACM to [AR3] (LS) or [AR0] (SL), load an AX from the other;
    /// `n0` / `m3` step AR0 / AR3 by their IX
    fn ls_common(&mut self, opc: u16, store_ar3: bool, n0: bool, m3: bool) {
        let (s, d) = ((opc & 1) as usize + REG_ACM0, (opc >> 4 & 3) as usize + REG_AXL0);
        let v = self.op_read_register(s);
        let (st, ld) = if store_ar3 { (self.r.ar[3], self.r.ar[0]) } else { (self.r.ar[0], self.r.ar[3]) };
        self.write_dmem(st, v);
        let l = self.read_dmem(ld);
        self.write_to_back_log(0, d, l);
        let a3 = if m3 { self.increase_ar(3, self.r.ix[3] as i16) } else { self.increment_ar(3) };
        self.write_to_back_log(1, 3, a3);
        let a0 = if n0 { self.increase_ar(0, self.r.ix[0] as i16) } else { self.increment_ar(0) };
        self.write_to_back_log(2, 0, a0);
    }
    pub fn ls(&mut self, opc: u16) { self.ls_common(opc, true, false, false); }
    pub fn lsn(&mut self, opc: u16) { self.ls_common(opc, true, true, false); }
    pub fn lsm(&mut self, opc: u16) { self.ls_common(opc, true, false, true); }
    pub fn lsnm(&mut self, opc: u16) { self.ls_common(opc, true, true, true); }
    pub fn sl(&mut self, opc: u16) { self.ls_common(opc, false, false, false); }
    pub fn sln(&mut self, opc: u16) { self.ls_common(opc, false, true, false); }
    pub fn slm(&mut self, opc: u16) { self.ls_common(opc, false, false, true); }
    pub fn slnm(&mut self, opc: u16) { self.ls_common(opc, false, true, true); }
    /// LD / LDAX family: two loads (from [s] and [AR3], or [s] twice in the same 1 KB
    /// area); `n` / `m` step the source / AR3 by IX
    fn ld_common(&mut self, d0: usize, d1: usize, s: usize, n: bool, m: bool) {
        let a = self.r.ar[s];
        let v0 = self.read_dmem(a);
        self.write_to_back_log(0, d0, v0);
        let (a3, as_) = (self.r.ar[3], self.r.ar[s]);
        let v1 = if as_ >> 10 == a3 >> 10 { self.read_dmem(as_) } else { self.read_dmem(a3) };
        self.write_to_back_log(1, d1, v1);
        let ns = if n { self.increase_ar(s, self.r.ix[s] as i16) } else { self.increment_ar(s) };
        self.write_to_back_log(2, s, ns);
        let n3 = if m { self.increase_ar(3, self.r.ix[3] as i16) } else { self.increment_ar(3) };
        self.write_to_back_log(3, 3, n3);
    }
    fn ld_regs(opc: u16) -> (usize, usize, usize) {
        let (d, r, s) = ((opc >> 5 & 1) as usize, (opc >> 4 & 1) as usize, (opc & 3) as usize);
        ((d << 1) + REG_AXL0, (r << 1) + REG_AXL0 + 1, s)
    }
    fn ldax_regs(opc: u16) -> (usize, usize, usize) {
        let (s, r) = ((opc >> 5 & 1) as usize, (opc >> 4 & 1) as usize);
        (r + REG_AXH0, r + REG_AXL0, s)
    }
    pub fn ld(&mut self, opc: u16) { let (a, b, s) = Self::ld_regs(opc); self.ld_common(a, b, s, false, false); }
    pub fn ldn(&mut self, opc: u16) { let (a, b, s) = Self::ld_regs(opc); self.ld_common(a, b, s, true, false); }
    pub fn ldm(&mut self, opc: u16) { let (a, b, s) = Self::ld_regs(opc); self.ld_common(a, b, s, false, true); }
    pub fn ldnm(&mut self, opc: u16) { let (a, b, s) = Self::ld_regs(opc); self.ld_common(a, b, s, true, true); }
    pub fn ldax(&mut self, opc: u16) { let (a, b, s) = Self::ldax_regs(opc); self.ld_common(a, b, s, false, false); }
    pub fn ldaxn(&mut self, opc: u16) { let (a, b, s) = Self::ldax_regs(opc); self.ld_common(a, b, s, true, false); }
    pub fn ldaxm(&mut self, opc: u16) { let (a, b, s) = Self::ldax_regs(opc); self.ld_common(a, b, s, false, true); }
    pub fn ldaxnm(&mut self, opc: u16) { let (a, b, s) = Self::ldax_regs(opc); self.ld_common(a, b, s, true, true); }
}
