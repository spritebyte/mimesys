//! Integer arithmetic, logic, rotates, shifts, compares and traps.
//! After Dolphin's Interpreter_Integer.cpp.

use super::{rotation_mask, Gekko, Inst, PROG_TRAP};

impl Gekko {
    /// a + b + carry into rD, with XER.CA (`ca`) and, for XO forms, OE / Rc
    #[inline]
    fn add_helper(&mut self, i: Inst, a: u32, b: u32, carry: u32, ca: bool, xo: bool) {
        let sum = a as u64 + b as u64 + carry as u64;
        let r = sum as u32;
        self.gpr[i.rd()] = r;
        if ca { self.xer_ca = (sum >> 32) as u32; }
        if xo {
            if i.oe() { self.set_xer_ov(((a ^ r) & (b ^ r)) >> 31 != 0); }
            if i.rc() { self.update_cr0(r); }
        }
    }

    pub(super) fn addi(&mut self, i: Inst) {
        self.gpr[i.rd()] = if i.ra() != 0 { self.gpr[i.ra()].wrapping_add(i.simm()) } else { i.simm() };
    }

    pub(super) fn addis(&mut self, i: Inst) {
        let v = i.uimm() << 16;
        self.gpr[i.rd()] = if i.ra() != 0 { self.gpr[i.ra()].wrapping_add(v) } else { v };
    }

    pub(super) fn addic(&mut self, i: Inst, rc: bool) {
        self.add_helper(i, self.gpr[i.ra()], i.simm(), 0, true, false);
        if rc { self.update_cr0(self.gpr[i.rd()]); }
    }

    pub(super) fn subfic(&mut self, i: Inst) {
        self.add_helper(i, !self.gpr[i.ra()], i.simm(), 1, true, false);
    }

    pub(super) fn mulli(&mut self, i: Inst) {
        self.gpr[i.rd()] = (self.gpr[i.ra()] as i32).wrapping_mul(i.simm() as i32) as u32;
    }

    fn int_compare(&mut self, i: Inst, lt: bool, gt: bool) {
        let f = if lt { 8 } else if gt { 4 } else { 2 };
        self.set_cr_field(i.crfd(), f | self.xer_so());
    }

    pub(super) fn cmpi(&mut self, i: Inst) {
        let (a, b) = (self.gpr[i.ra()] as i32, i.simm() as i32);
        self.int_compare(i, a < b, a > b);
    }

    pub(super) fn cmpli(&mut self, i: Inst) {
        let (a, b) = (self.gpr[i.ra()], i.uimm());
        self.int_compare(i, a < b, a > b);
    }

    pub(super) fn cmp(&mut self, i: Inst) {
        let (a, b) = (self.gpr[i.ra()] as i32, self.gpr[i.rb()] as i32);
        self.int_compare(i, a < b, a > b);
    }

    pub(super) fn cmpl(&mut self, i: Inst) {
        let (a, b) = (self.gpr[i.ra()], self.gpr[i.rb()]);
        self.int_compare(i, a < b, a > b);
    }

    fn trap(&mut self, i: Inst, a: i32, b: i32) {
        let to = i.rd() as u32;
        if (a < b && to & 0x10 != 0) || (a > b && to & 0x08 != 0) || (a == b && to & 0x04 != 0)
            || ((a as u32) < (b as u32) && to & 0x02 != 0) || ((a as u32) > (b as u32) && to & 0x01 != 0)
        {
            self.program_exception(PROG_TRAP);
        }
    }

    pub(super) fn twi(&mut self, i: Inst) { self.trap(i, self.gpr[i.ra()] as i32, i.simm() as i32); }
    pub(super) fn tw(&mut self, i: Inst) { self.trap(i, self.gpr[i.ra()] as i32, self.gpr[i.rb()] as i32); }

    pub(super) fn rlwimix(&mut self, i: Inst) {
        let m = rotation_mask(i.mb(), i.me());
        let v = (self.gpr[i.ra()] & !m) | (self.gpr[i.rs()].rotate_left(i.sh()) & m);
        self.gpr[i.ra()] = v;
        if i.rc() { self.update_cr0(v); }
    }

    pub(super) fn rlwinmx(&mut self, i: Inst) {
        let v = self.gpr[i.rs()].rotate_left(i.sh()) & rotation_mask(i.mb(), i.me());
        self.gpr[i.ra()] = v;
        if i.rc() { self.update_cr0(v); }
    }

    pub(super) fn rlwnmx(&mut self, i: Inst) {
        let v = self.gpr[i.rs()].rotate_left(self.gpr[i.rb()] & 31) & rotation_mask(i.mb(), i.me());
        self.gpr[i.ra()] = v;
        if i.rc() { self.update_cr0(v); }
    }

    /// rA = f(rS, rB) (and, or, cntlzw, extsb, ...), with Rc
    #[inline]
    pub(super) fn logic(&mut self, i: Inst, f: impl Fn(u32, u32) -> u32) {
        let v = f(self.gpr[i.rs()], self.gpr[i.rb()]);
        self.gpr[i.ra()] = v;
        if i.rc() { self.update_cr0(v); }
    }

    pub(super) fn slwx(&mut self, i: Inst) {
        let n = self.gpr[i.rb()];
        self.logic(i, |s, _| if n & 0x20 != 0 { 0 } else { s << (n & 31) });
    }

    pub(super) fn srwx(&mut self, i: Inst) {
        let n = self.gpr[i.rb()];
        self.logic(i, |s, _| if n & 0x20 != 0 { 0 } else { s >> (n & 31) });
    }

    fn sraw_helper(&mut self, i: Inst, n: u32) {
        let s = self.gpr[i.rs()] as i32;
        let (v, ca) = if n & 0x20 != 0 {
            if s < 0 { (0xFFFF_FFFF, 1) } else { (0, 0) }
        } else {
            let n = n & 31;
            ((s >> n) as u32, (s < 0 && n > 0 && (s as u32) << (32 - n) != 0) as u32)
        };
        self.gpr[i.ra()] = v;
        self.xer_ca = ca;
        if i.rc() { self.update_cr0(v); }
    }

    pub(super) fn srawx(&mut self, i: Inst) { self.sraw_helper(i, self.gpr[i.rb()]); }
    pub(super) fn srawix(&mut self, i: Inst) { self.sraw_helper(i, i.sh()); }

    pub(super) fn addx(&mut self, i: Inst) { self.add_helper(i, self.gpr[i.ra()], self.gpr[i.rb()], 0, false, true); }
    pub(super) fn addcx(&mut self, i: Inst) { self.add_helper(i, self.gpr[i.ra()], self.gpr[i.rb()], 0, true, true); }
    pub(super) fn addex(&mut self, i: Inst) { self.add_helper(i, self.gpr[i.ra()], self.gpr[i.rb()], self.xer_ca, true, true); }
    pub(super) fn addmex(&mut self, i: Inst) { self.add_helper(i, self.gpr[i.ra()], 0xFFFF_FFFF, self.xer_ca, true, true); }
    pub(super) fn addzex(&mut self, i: Inst) { self.add_helper(i, self.gpr[i.ra()], 0, self.xer_ca, true, true); }
    pub(super) fn negx(&mut self, i: Inst) { self.add_helper(i, !self.gpr[i.ra()], 0, 1, false, true); }
    pub(super) fn subfx(&mut self, i: Inst) { self.add_helper(i, !self.gpr[i.ra()], self.gpr[i.rb()], 1, false, true); }
    pub(super) fn subfcx(&mut self, i: Inst) { self.add_helper(i, !self.gpr[i.ra()], self.gpr[i.rb()], 1, true, true); }
    pub(super) fn subfex(&mut self, i: Inst) { self.add_helper(i, !self.gpr[i.ra()], self.gpr[i.rb()], self.xer_ca, true, true); }
    pub(super) fn subfmex(&mut self, i: Inst) { self.add_helper(i, !self.gpr[i.ra()], 0xFFFF_FFFF, self.xer_ca, true, true); }
    pub(super) fn subfzex(&mut self, i: Inst) { self.add_helper(i, !self.gpr[i.ra()], 0, self.xer_ca, true, true); }

    pub(super) fn divwx(&mut self, i: Inst) {
        let (a, b) = (self.gpr[i.ra()] as i32, self.gpr[i.rb()] as i32);
        let overflow = b == 0 || (a as u32 == 0x8000_0000 && b == -1);
        let v = if overflow { if a < 0 { 0xFFFF_FFFF } else { 0 } } else { (a / b) as u32 };
        self.gpr[i.rd()] = v;
        if i.oe() { self.set_xer_ov(overflow); }
        if i.rc() { self.update_cr0(v); }
    }

    pub(super) fn divwux(&mut self, i: Inst) {
        let (a, b) = (self.gpr[i.ra()], self.gpr[i.rb()]);
        let overflow = b == 0;
        let v = if overflow { 0 } else { a / b };
        self.gpr[i.rd()] = v;
        if i.oe() { self.set_xer_ov(overflow); }
        if i.rc() { self.update_cr0(v); }
    }

    pub(super) fn mulhwx(&mut self, i: Inst) {
        let v = ((self.gpr[i.ra()] as i32 as i64 * self.gpr[i.rb()] as i32 as i64) >> 32) as u32;
        self.gpr[i.rd()] = v;
        if i.rc() { self.update_cr0(v); }
    }

    pub(super) fn mulhwux(&mut self, i: Inst) {
        let v = ((self.gpr[i.ra()] as u64 * self.gpr[i.rb()] as u64) >> 32) as u32;
        self.gpr[i.rd()] = v;
        if i.rc() { self.update_cr0(v); }
    }

    pub(super) fn mullwx(&mut self, i: Inst) {
        let r = self.gpr[i.ra()] as i32 as i64 * self.gpr[i.rb()] as i32 as i64;
        let v = r as u32;
        self.gpr[i.rd()] = v;
        if i.oe() { self.set_xer_ov(r < -0x8000_0000 || r > 0x7FFF_FFFF); }
        if i.rc() { self.update_cr0(v); }
    }
}
