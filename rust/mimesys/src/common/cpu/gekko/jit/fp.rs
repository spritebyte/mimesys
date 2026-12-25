//! The JIT's floating point and paired singles (in optimised blocks): loads and stores
//! (with the quantised ones), moves, merges, selects, compares, conversions and
//! arithmetic.
//!
//! - FPRs stay in the CPU's memory: each instruction loads what it reads and stores what it
//!   writes.
//! - Arithmetic has a fast path for the usual case: a finite result (no NaN, no infinite
//!   operand: where the interpreter touches FPSCR), FPSCR.NI off, and for the
//!   single-precision unit no denormal frC (its 25-bit rounding). There it does what the
//!   interpreter does: the result (with Dolphin's fix-up for fused single results on a
//!   rounding tie), FPRF, and FI / FR where the interpreter sets them. Anything else goes
//!   to the block's shared slow exit: the interpreter runs that instruction and the block
//!   leaves after it.
//! - FPRF is set lazily: the last result's bits wait in a variable, and FPSCR gets its
//!   class when something reads FPSCR (a compare, the interpreter) or the block leaves.
//! - FPSCR.NI is read at the block's start and after each call into the interpreter.
//! - Blocks with these inline are only made with MSR.FP on and FP exceptions off (FE0 =
//!   FE1 = 0: no program interrupt can come from FPSCR), paired singles with HID2.PSE, the
//!   quantised accesses with HID2.LSQE too (MSR and HID2 are in the block's key).
//! - psq_l / psq_st are made for the GQR the block was translated under (games set them up
//!   once), with a check: a different GQR value takes the interpreter's access.

use super::super::fpu::{FPSCR_FEX, FPSCR_FI, FPSCR_FR, FPSCR_NI, FPSCR_VX, FPSCR_VX_ANY, FPSCR_XX};
use super::super::paired::{dequantize_scale, quantize_scale};
use super::super::{Fpr, SPR_GQR0};
use super::*;
use cranelift_codegen::ir::condcodes::FloatCC;

const SIGN: u64 = 0x8000_0000_0000_0000;
const EXP: u64 = 0x7FF0_0000_0000_0000;
const FRAC: u64 = 0x000F_FFFF_FFFF_FFFF;

fn off_fpr(n: usize, half: usize) -> i32 {
    let h = if half == 0 { std::mem::offset_of!(Fpr, ps0) } else { std::mem::offset_of!(Fpr, ps1) };
    (std::mem::offset_of!(Gekko, fpr) + n * std::mem::size_of::<Fpr>() + h) as i32
}
fn off_fpscr() -> i32 { std::mem::offset_of!(Gekko, fpscr) as i32 }
fn off_spr(n: usize) -> i32 { (std::mem::offset_of!(Gekko, spr) + 4 * n) as i32 }

#[derive(Clone, Copy, PartialEq, Eq)]
enum Op { Add, Sub, Mul, Div, Madd(bool) }

#[derive(Clone, Copy, PartialEq, Eq)]
enum Fls { Lfs, Lfd, Stfs, Stfd, Stfiwx }

impl<'a, 'b> Emit<'a, 'b> {
    // ---- FPRs and FPSCR ----

    fn fbits(&mut self, n: usize, half: usize) -> Value { self.b.ins().load(types::I64, self.fl, self.cpu, off_fpr(n, half)) }
    fn fval(&mut self, n: usize, half: usize) -> Value { self.b.ins().load(types::F64, self.fl, self.cpu, off_fpr(n, half)) }
    fn fset(&mut self, n: usize, half: usize, v: Value) { self.b.ins().store(self.fl, v, self.cpu, off_fpr(n, half)); }
    fn fpscr(&mut self) -> Value { self.b.ins().load(types::I32, self.fl, self.cpu, off_fpscr()) }
    fn set_fpscr(&mut self, v: Value) { self.b.ins().store(self.fl, v, self.cpu, off_fpscr()); }

    fn to_bits(&mut self, x: Value) -> Value {
        let t = if self.b.func.dfg.value_type(x) == types::F32 { types::I32 } else { types::I64 };
        self.b.ins().bitcast(t, MemFlagsData::new(), x)
    }
    fn to_f64(&mut self, x: Value) -> Value { self.b.ins().bitcast(types::F64, MemFlagsData::new(), x) }

    fn is_nan(&mut self, x: Value) -> Value { self.b.ins().fcmp(FloatCC::Unordered, x, x) }
    fn not_nan(&mut self, x: Value) -> Value { self.b.ins().fcmp(FloatCC::Ordered, x, x) }
    /// neither infinite nor NaN
    fn finite(&mut self, x: Value) -> Value {
        let a = self.b.ins().fabs(x);
        let inf = self.b.ins().f64const(f64::INFINITY);
        self.b.ins().fcmp(FloatCC::LessThan, a, inf)
    }
    fn and(&mut self, a: Value, b: Value) -> Value { self.b.ins().band(a, b) }
    fn b32(&mut self, c: Value) -> Value { self.b.ins().uextend(types::I32, c) }

    /// FPSCR.NI off (I8): read at the block's start and after each call into the
    /// interpreter (nothing else in a block changes it)
    pub(super) fn read_ni(&mut self) {
        let f = self.fpscr();
        let n = self.b.ins().band_imm_u(f, FPSCR_NI as i64);
        let z = self.b.ins().icmp_imm_u(IntCC::Equal, n, 0);
        self.b.def_var(self.ni_var, z);
    }
    fn ni_off(&mut self, _fpscr: Value) -> Value { self.b.use_var(self.ni_var) }

    /// The FPRF class of a double's (I64) or a single's (I32) bits
    fn class(&mut self, bits: Value) -> Value {
        let single = self.b.func.dfg.value_type(bits) == types::I32;
        let (sh, em, fm) = if single { (31, 0x7F80_0000i64, 0x007F_FFFFi64) } else { (63, EXP as i64, FRAC as i64) };
        let s = self.b.ins().ushr_imm_u(bits, sh);
        let s = if single { s } else { self.b.ins().ireduce(types::I32, s) };
        let e = self.b.ins().band_imm_u(bits, em);
        let f = self.b.ins().band_imm_u(bits, fm);
        let ez = self.b.ins().icmp_imm_u(IntCC::Equal, e, 0);
        let emax = self.b.ins().icmp_imm_u(IntCC::Equal, e, em);
        let fz = self.b.ins().icmp_imm_u(IntCC::Equal, f, 0);
        let four = self.c(4);
        let t = self.b.ins().ishl(four, s);
        let den = self.b.ins().bor_imm_u(t, 0x10);
        let inf = self.b.ins().bor_imm_u(t, 1);
        let s4 = self.b.ins().ishl_imm_u(s, 4);
        let zero = self.b.ins().bor_imm_u(s4, 2);
        let nan = self.c(0x11);
        let x = self.b.ins().select(fz, inf, nan);
        let y = self.b.ins().select(fz, zero, den);
        let r = self.b.ins().select(ez, y, t);
        self.b.ins().select(emax, x, r)
    }

    /// `fpscr` with FPRF set from `bits`
    fn with_fprf(&mut self, fpscr: Value, bits: Value) -> Value {
        let k = self.class(bits);
        let f = self.b.ins().band_imm_u(fpscr, !(0x1Fu32 << 12) as i32 as i64);
        let k = self.b.ins().ishl_imm_u(k, 12);
        self.b.ins().bor(f, k)
    }

    /// `fpscr` after the interpreter's set_fp_exception(XX) (with FP exceptions off): FX if
    /// XX was clear, XX, and the VX / FEX summaries
    fn with_xx(&mut self, f: Value) -> Value {
        let had = self.b.ins().band_imm_u(f, FPSCR_XX as i64);
        let new = self.b.ins().icmp_imm_u(IntCC::Equal, had, 0);
        let fx = self.b32(new);
        let fx = self.b.ins().ishl_imm_u(fx, 31);
        let f = self.b.ins().bor(f, fx);
        let f = self.b.ins().bor_imm_u(f, FPSCR_XX as i64);
        // VX first, then FEX from the new VX (as update_fp_exception_summary)
        let vx = self.b.ins().band_imm_u(f, FPSCR_VX_ANY as i64);
        let vx = self.b.ins().icmp_imm_u(IntCC::NotEqual, vx, 0);
        let f = self.with_bit(f, FPSCR_VX, vx);
        let hi = self.b.ins().ushr_imm_u(f, 22);
        let en = self.b.ins().band_imm_u(f, 0xF8);
        let fex = self.b.ins().band(hi, en);
        let fex = self.b.ins().icmp_imm_u(IntCC::NotEqual, fex, 0);
        self.with_bit(f, FPSCR_FEX, fex)
    }

    /// `f` with FPSCR bit `mask` set to the I8 `on`
    fn with_bit(&mut self, f: Value, mask: u32, on: Value) -> Value {
        let f = self.b.ins().band_imm_u(f, !mask as i32 as i64);
        let o = self.b32(on);
        let o = self.b.ins().ishl_imm_u(o, mask.trailing_zeros() as i64);
        self.b.ins().bor(f, o)
    }

    /// CR1 from FPSCR (the Rc forms)
    fn cr1(&mut self) {
        let f = self.fpscr();
        let f = self.b.ins().ushr_imm_u(f, 28);
        self.set_crf(1, f);
    }

    // ---- the interpreter ----

    /// The instruction by the interpreter, with nothing stored for it but CR (`cr`: it may
    /// read or set CR).
    fn fcall(&mut self, inst: u32, cr: bool) {
        // (an Rc form sets CR1 there)
        let cr = cr || inst & 1 != 0 && matches!(inst >> 26, 4 | 59 | 63);
        let _ = cr;
        self.materialize();
        let (pc, w, cyc) = (self.c(self.pc), self.c(inst), self.c(self.cyc));
        let leave = self.call(H_EXEC, &[pc, w, cyc]);
        self.leave_if(leave);
        self.read_ni();
    }

    /// `fast` where `ok`; elsewhere the interpreter runs the instruction and the block
    /// leaves after it (the block's shared slow exit)
    fn guarded(&mut self, ok: Value, inst: u32, _cr: bool, fast: impl FnOnce(&mut Self)) {
        let slow = *self.slow_blk.get_or_insert_with(|| {
            let k = self.b.create_block();
            for _ in 0..4 { self.b.append_block_param(k, types::I32); }
            k
        });
        let fb = self.b.create_block();
        let (pc, w, cyc, end) = (self.c(self.pc), self.c(inst), self.c(self.cyc), self.c(self.cyc_end));
        self.b.ins().brif(ok, fb, &[], slow, &[pc.into(), w.into(), cyc.into(), end.into()]);
        self.b.switch_to_block(fb);
        self.b.seal_block(fb);
        fast(self);
    }

    /// The shared slow exit: (pc, instruction, cycles before it, cycles through it)
    pub(super) fn slow_exit(&mut self, blk: ir::Block) {
        self.b.switch_to_block(blk);
        self.b.seal_block(blk);
        let p: Vec<Value> = self.b.block_params(blk).to_vec();
        self.materialize();
        let leave = self.call(H_EXEC, &[p[0], p[1], p[2]]);
        self.b.ins().store(self.fl, p[0], self.ctx, std::mem::offset_of!(Ctx, from) as i32);
        let on = self.b.create_block();
        let out = self.b.create_block();
        self.b.ins().brif(leave, out, &[], on, &[]);
        self.b.switch_to_block(out);
        self.b.seal_block(out);
        self.b.ins().return_(&[p[3]]);
        self.b.switch_to_block(on);
        self.b.seal_block(on);
        let next = self.b.ins().iadd_imm_u(p[0], 4);
        self.b.ins().store(self.fl, next, self.cpu, off_pc());
        self.b.ins().return_(&[p[3]]);
    }

    /// The FPRF of the last result is set when FPSCR is next read (or the block leaves):
    /// `bits` a double's (I64) or a single's (I32)
    fn pend(&mut self, bits: Value) {
        let single = self.b.func.dfg.value_type(bits) == types::I32;
        let b = if single { self.b.ins().uextend(types::I64, bits) } else { bits };
        let k = self.c(if single { 2 } else { 1 });
        self.b.def_var(self.pk, k);
        self.b.def_var(self.pb, b);
    }

    /// FPSCR's FPRF from the pending result, if any
    pub(super) fn materialize(&mut self) {
        if !self.fp_block { return; }
        let k = self.b.use_var(self.pk);
        let bits = self.b.use_var(self.pb);
        let m = self.b.create_block();
        let cont = self.b.create_block();
        self.b.ins().brif(k, m, &[], cont, &[]);
        self.b.switch_to_block(m);
        self.b.seal_block(m);
        let d = self.class(bits);
        let b32 = self.b.ins().ireduce(types::I32, bits);
        let sg = self.class(b32);
        let single = self.b.ins().icmp_imm_u(IntCC::Equal, k, 2);
        let cl = self.b.ins().select(single, sg, d);
        let f = self.fpscr();
        let f = self.b.ins().band_imm_u(f, !(0x1Fu32 << 12) as i32 as i64);
        let cl = self.b.ins().ishl_imm_u(cl, 12);
        let f = self.b.ins().bor(f, cl);
        self.set_fpscr(f);
        self.b.ins().jump(cont, &[]);
        self.b.switch_to_block(cont);
        self.b.seal_block(cont);
        let z = self.c(0);
        self.b.def_var(self.pk, z);
    }

    /// When `cond`: the alignment exception at `ea`, and the block leaves
    fn align_if(&mut self, cond: Value, inst: u32, ea: Value) {
        let out = self.b.create_block();
        let on = self.b.create_block();
        self.b.ins().brif(cond, out, &[], on, &[]);
        self.b.switch_to_block(out);
        self.b.seal_block(out);
        let (pc, w, cyc) = (self.c(self.pc), self.c(inst), self.c(self.cyc));
        self.call(H_ALIGN, &[pc, w, ea, cyc]);
        self.exit_as_is(self.cyc_end);
        self.b.switch_to_block(on);
        self.b.seal_block(on);
    }

    // ---- conversions (as fpu.rs, on the bits) ----

    /// convert_to_double: a single's bits (I32) to a double's (I64). The host's conversion
    /// is the same (exact) for all but NaNs, which keep their bits (a signalling one stays
    /// signalling).
    fn cvt_double(&mut self, x: Value) -> Value {
        let f = self.b.ins().bitcast(types::F32, MemFlagsData::new(), x);
        let d = self.b.ins().fpromote(types::F64, f);
        let h = self.to_bits(d);
        let m = self.b.ins().band_imm_u(x, 0x7FFF_FFFF);
        let nan = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, m, 0x7F80_0000);
        let x64 = self.b.ins().uextend(types::I64, x);
        let top = self.b.ins().band_imm_u(x64, 0xC000_0000);
        let top = self.b.ins().ishl_imm_u(top, 32);
        let low = self.b.ins().band_imm_u(x64, 0x3FFF_FFFF);
        let low = self.b.ins().ishl_imm_u(low, 29);
        let n = self.b.ins().bor_imm_u(top, (7u64 << 59) as i64);
        let n = self.b.ins().bor(n, low);
        self.b.ins().select(nan, n, h)
    }

    /// The plain part of convert_to_single: sign, exponent top and fraction bits (I32)
    fn single_bits(&mut self, x: Value) -> Value {
        let h = self.b.ins().ushr_imm_u(x, 32);
        let h = self.b.ins().band_imm_u(h, 0xC000_0000);
        let l = self.b.ins().ushr_imm_u(x, 29);
        let l = self.b.ins().band_imm_u(l, 0x3FFF_FFFF);
        let v = self.b.ins().bor(h, l);
        self.b.ins().ireduce(types::I32, v)
    }

    fn sign32(&mut self, x: Value) -> Value {
        let s = self.b.ins().ushr_imm_u(x, 32);
        let s = self.b.ins().ireduce(types::I32, s);
        self.b.ins().band_imm_u(s, 0x8000_0000u32 as i32 as i64)
    }

    fn exp_of(&mut self, x: Value) -> Value {
        let e = self.b.ins().ushr_imm_u(x, 52);
        let e = self.b.ins().band_imm_u(e, 0x7FF);
        self.b.ins().ireduce(types::I32, e)
    }

    /// convert_to_single (stfs): a double's bits (I64) to a single's (I32)
    fn cvt_single(&mut self, x: Value) -> Value {
        let simple = self.single_bits(x);
        let e = self.exp_of(x);
        let k = self.b.ins().iadd_imm_u(e, -874);
        let is_den = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, k, 22);
        let f = self.b.ins().band_imm_u(x, FRAC as i64);
        let f = self.b.ins().ushr_imm_u(f, 21);
        let f = self.b.ins().ireduce(types::I32, f);
        let t = self.b.ins().bor_imm_u(f, 0x8000_0000u32 as i32 as i64);
        let k905 = self.c(905);
        let sh = self.b.ins().isub(k905, e);
        let t = self.b.ins().ushr(t, sh);
        let s = self.sign32(x);
        let den = self.b.ins().bor(t, s);
        self.b.ins().select(is_den, den, simple)
    }

    /// convert_to_single_ftz (psq_st floats)
    fn cvt_single_ftz(&mut self, x: Value) -> Value {
        let simple = self.single_bits(x);
        let e = self.exp_of(x);
        let big = self.b.ins().icmp_imm_u(IntCC::UnsignedGreaterThan, e, 896);
        let m = self.b.ins().band_imm_u(x, !SIGN as i64);
        let z = self.b.ins().icmp_imm_u(IntCC::Equal, m, 0);
        let keep = self.b.ins().bor(big, z);
        let s = self.sign32(x);
        self.b.ins().select(keep, simple, s)
    }

    /// force_25bit for frC of the single-precision unit, and whether frC was denormal (then
    /// the interpreter rounds it another way)
    fn force25(&mut self, c: Value) -> (Value, Value) {
        let i = self.to_bits(c);
        let e = self.b.ins().band_imm_u(i, EXP as i64);
        let f = self.b.ins().band_imm_u(i, FRAC as i64);
        let ez = self.b.ins().icmp_imm_u(IntCC::Equal, e, 0);
        let fnz = self.b.ins().icmp_imm_u(IntCC::NotEqual, f, 0);
        let den = self.and(ez, fnz);
        let k = self.b.ins().band_imm_u(i, 0xFFFF_FFFF_F800_0000u64 as i64);
        let r = self.b.ins().band_imm_u(i, 0x800_0000);
        let v = self.b.ins().iadd(k, r);
        (self.to_f64(v), den)
    }

    // ---- 64-bit memory ----

    fn read64(&mut self, ea: Value) -> Value {
        let (pc, cyc) = (self.c(self.pc), self.c(self.cyc));
        let tmp = std::mem::offset_of!(Ctx, tmp) as i32;
        let Some((o, ok)) = self.direct(ea, 8) else {
            let f = self.call(H_R64, &[ea, pc, cyc]);
            self.leave_if(f);
            return self.b.ins().load(types::I64, self.fl, self.ctx, tmp);
        };
        let fast = self.b.create_block();
        let slow = self.b.create_block();
        let join = self.b.create_block();
        self.b.append_block_param(join, types::I64);
        self.b.ins().brif(ok, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        self.b.seal_block(fast);
        let p = self.host(o);
        let x = self.b.ins().load(types::I64, self.fl, p, 0);
        let x = self.b.ins().bswap(x);
        self.b.ins().jump(join, &[x.into()]);
        self.b.switch_to_block(slow);
        self.b.seal_block(slow);
        let f = self.call(H_R64, &[ea, pc, cyc]);
        self.leave_if(f);
        let y = self.b.ins().load(types::I64, self.fl, self.ctx, tmp);
        self.b.ins().jump(join, &[y.into()]);
        self.b.switch_to_block(join);
        self.b.seal_block(join);
        self.b.block_params(join)[0]
    }

    fn write64(&mut self, ea: Value, x: Value) {
        let (pc, cyc) = (self.c(self.pc), self.c(self.cyc));
        let Some((o, ok)) = self.direct(ea, 8) else {
            let f = self.call(H_W64, &[ea, x, pc, cyc]);
            self.leave_if(f);
            return;
        };
        let check = self.b.create_block();
        let fast = self.b.create_block();
        let slow = self.b.create_block();
        let join = self.b.create_block();
        self.b.ins().brif(ok, check, &[], slow, &[]);
        self.b.switch_to_block(check);
        self.b.seal_block(check);
        let cb = self.b.ins().iconst(self.ptr, self.mem.code as i64);
        let l0 = self.b.ins().ushr_imm_u(o, CODE_SHIFT as i64);
        let l0 = self.b.ins().uextend(self.ptr, l0);
        let p0 = self.b.ins().iadd(cb, l0);
        let f0 = self.b.ins().uload8(types::I32, self.fl, p0, 0);
        let last = self.b.ins().iadd_imm_u(o, 7);
        let l1 = self.b.ins().ushr_imm_u(last, CODE_SHIFT as i64);
        let l1 = self.b.ins().uextend(self.ptr, l1);
        let p1 = self.b.ins().iadd(cb, l1);
        let f1 = self.b.ins().uload8(types::I32, self.fl, p1, 0);
        let flag = self.b.ins().bor(f0, f1);
        self.b.ins().brif(flag, slow, &[], fast, &[]);
        self.b.switch_to_block(fast);
        self.b.seal_block(fast);
        let p = self.host(o);
        let y = self.b.ins().bswap(x);
        self.b.ins().store(self.fl, y, p, 0);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(slow);
        self.b.seal_block(slow);
        let f = self.call(H_W64, &[ea, x, pc, cyc]);
        self.leave_if(f);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
        self.b.seal_block(join);
    }

    // ---- the instructions ----

    pub(super) fn fp_one(&mut self, i: Inst) {
        match i.opcd() {
            48..=55 => {
                let op = i.opcd();
                let update = op & 1 != 0;
                let ea = if update { let a = self.r(i.ra()); self.b.ins().iadd_imm_u(a, i.simm() as i32 as i64) } else { self.ea_d(i) };
                let f = match op { 48 | 49 => Fls::Lfs, 50 | 51 => Fls::Lfd, 52 | 53 => Fls::Stfs, _ => Fls::Stfd };
                self.fp_ls(i, ea, f, update);
            }
            31 => {
                let x = i.subop10();
                let update = matches!(x, 567 | 631 | 695 | 759);
                let ea = if update { let (a, b) = (self.r(i.ra()), self.r(i.rb())); self.b.ins().iadd(a, b) } else { self.ea_x(i) };
                let f = match x { 535 | 567 => Fls::Lfs, 599 | 631 => Fls::Lfd, 663 | 695 => Fls::Stfs, 983 => Fls::Stfiwx, _ => Fls::Stfd };
                self.fp_ls(i, ea, f, update);
            }
            56 | 57 | 60 | 61 => {
                let update = i.opcd() & 1 != 0;
                let ea = if update || i.ra() != 0 { let a = self.r(i.ra()); self.b.ins().iadd_imm_u(a, i.ps_d() as i32 as i64) } else { self.c(i.ps_d()) };
                self.psq(i, ea, i.ps_i(), i.ps_w(), i.opcd() < 60, update);
            }
            4 => self.op4(i),
            59 => self.op59(i),
            _ => self.op63(i),
        }
    }

    fn fp_ls(&mut self, i: Inst, ea: Value, f: Fls, update: bool) {
        // (an unaligned FP access is the interpreter's alignment exception)
        let mis = self.b.ins().band_imm_u(ea, 3);
        self.align_if(mis, i.0, ea);
        match f {
            Fls::Lfs => {
                let v = self.read(4, ea);
                let d = self.cvt_double(v);
                self.fset(i.rd(), 0, d);
                self.fset(i.rd(), 1, d);
            }
            Fls::Lfd => { let v = self.read64(ea); self.fset(i.rd(), 0, v); }
            Fls::Stfs => { let b = self.fbits(i.rs(), 0); let v = self.cvt_single(b); self.write(4, ea, v); }
            Fls::Stfd => { let b = self.fbits(i.rs(), 0); self.write64(ea, b); }
            Fls::Stfiwx => { let b = self.fbits(i.rs(), 0); let v = self.b.ins().ireduce(types::I32, b); self.write(4, ea, v); }
        }
        if update { self.set(i.ra(), ea); }
    }

    /// A quantised load / store (rA updated after, when `update`)
    fn psq(&mut self, i: Inst, ea: Value, q: usize, w: bool, load: bool, update: bool) {
        let g = self.gqr[q];
        let ty = if load { g >> 16 & 7 } else { g & 7 };
        let (pc, inst, cyc) = (self.c(self.pc), self.c(i.0), self.c(self.cyc));
        if matches!(ty, 1..=3) {
            let f = self.call(H_PSQ, &[pc, inst, ea, cyc]);
            self.leave_if(f);
        } else {
            let cur = self.b.ins().load(types::I32, self.fl, self.cpu, off_spr(SPR_GQR0 + q));
            let same = self.b.ins().icmp_imm_u(IntCC::Equal, cur, g as i32 as i64);
            let fb = self.b.create_block();
            let sb = self.b.create_block();
            let j = self.b.create_block();
            self.b.ins().brif(same, fb, &[], sb, &[]);
            self.b.switch_to_block(fb);
            self.b.seal_block(fb);
            if load { self.dequantize(i.rd(), ea, g, w) } else { self.quantize(i.rs(), ea, g, w) }
            self.b.ins().jump(j, &[]);
            self.b.switch_to_block(sb);
            self.b.seal_block(sb);
            let f = self.call(H_PSQ, &[pc, inst, ea, cyc]);
            self.leave_if(f);
            self.b.ins().jump(j, &[]);
            self.b.switch_to_block(j);
            self.b.seal_block(j);
        }
        if update { self.set(i.ra(), ea); }
    }

    fn dequantize(&mut self, d: usize, ea: Value, g: u32, w: bool) {
        let ty = g >> 16 & 7;
        let one = self.b.ins().iconst(types::I64, 1.0f64.to_bits() as i64);
        if ty == 0 {
            if w {
                let v = self.read(4, ea);
                let x = self.cvt_double(v);
                self.fset(d, 0, x);
                self.fset(d, 1, one);
            } else {
                let v = self.read64(ea);
                let hi = self.b.ins().ushr_imm_u(v, 32);
                let hi = self.b.ins().ireduce(types::I32, hi);
                let lo = self.b.ins().ireduce(types::I32, v);
                let x0 = self.cvt_double(hi);
                let x1 = self.cvt_double(lo);
                self.fset(d, 0, x0);
                self.fset(d, 1, x1);
            }
            return;
        }
        let scale = dequantize_scale(g >> 24 & 0x3F);
        let byte = ty == 4 || ty == 6;
        let conv = |e: &mut Self, raw: Value| -> Value {
            let f = match ty {
                4 => { let v = e.b.ins().band_imm_u(raw, 0xFF); e.b.ins().fcvt_from_uint(types::F32, v) }
                5 => { let v = e.b.ins().band_imm_u(raw, 0xFFFF); e.b.ins().fcvt_from_uint(types::F32, v) }
                6 => { let v = e.b.ins().ireduce(types::I8, raw); let v = e.b.ins().sextend(types::I32, v); e.b.ins().fcvt_from_sint(types::F32, v) }
                _ => { let v = e.b.ins().ireduce(types::I16, raw); let v = e.b.ins().sextend(types::I32, v); e.b.ins().fcvt_from_sint(types::F32, v) }
            };
            let s = e.b.ins().f32const(scale);
            let f = e.b.ins().fmul(f, s);
            let f = e.b.ins().fpromote(types::F64, f);
            e.to_bits(f)
        };
        if w {
            let raw = self.read(if byte { 1 } else { 2 }, ea);
            let x = conv(self, raw);
            self.fset(d, 0, x);
            self.fset(d, 1, one);
        } else {
            let v = self.read(if byte { 2 } else { 4 }, ea);
            let hi = self.b.ins().ushr_imm_u(v, if byte { 8 } else { 16 });
            let x0 = conv(self, hi);
            let x1 = conv(self, v);
            self.fset(d, 0, x0);
            self.fset(d, 1, x1);
        }
    }

    fn quantize(&mut self, s: usize, ea: Value, g: u32, w: bool) {
        let ty = g & 7;
        let p0 = self.fbits(s, 0);
        if ty == 0 {
            let c0 = self.cvt_single_ftz(p0);
            if w { return self.write(4, ea, c0); }
            let p1 = self.fbits(s, 1);
            let c1 = self.cvt_single_ftz(p1);
            let h = self.b.ins().uextend(types::I64, c0);
            let h = self.b.ins().ishl_imm_u(h, 32);
            let l = self.b.ins().uextend(types::I64, c1);
            let v = self.b.ins().bor(h, l);
            return self.write64(ea, v);
        }
        let scale = quantize_scale(g >> 8 & 0x3F);
        let (lo, hi): (f32, f32) = match ty { 4 => (0.0, 255.0), 5 => (0.0, 65535.0), 6 => (-128.0, 127.0), _ => (-32768.0, 32767.0) };
        let q = |e: &mut Self, bits: Value| -> Value {
            let v = e.to_f64(bits);
            let v = e.b.ins().fdemote(types::F32, v);
            let k = e.b.ins().f32const(scale);
            let v = e.b.ins().fmul(v, k);
            let h = e.b.ins().f32const(hi);
            let v = e.b.ins().fmin(v, h);
            let l = e.b.ins().f32const(lo);
            let v = e.b.ins().fmax(v, l);
            // (NaN: 0)
            if ty >= 6 { e.b.ins().fcvt_to_sint_sat(types::I32, v) } else { e.b.ins().fcvt_to_uint_sat(types::I32, v) }
        };
        let byte = ty == 4 || ty == 6;
        let q0 = q(self, p0);
        if w { return self.write(if byte { 1 } else { 2 }, ea, q0); }
        let p1 = self.fbits(s, 1);
        let q1 = q(self, p1);
        let (m, sh) = if byte { (0xFF, 8) } else { (0xFFFF, 16) };
        let a = self.b.ins().band_imm_u(q0, m);
        let a = self.b.ins().ishl_imm_u(a, sh);
        let b = self.b.ins().band_imm_u(q1, m);
        let v = self.b.ins().bor(a, b);
        self.write(if byte { 2 } else { 4 }, ea, v);
    }

    /// One operation as the interpreter's ni_* on the fast path: the result (F64) and
    /// whether the fast path holds (I8). `single`: the single-precision unit (frC to 25
    /// bits for multiplies, the fused tie left to the interpreter).
    fn lane(&mut self, op: Op, a: Value, b: Value, c: Value, single: bool) -> (Value, Value) {
        match op {
            Op::Add | Op::Sub => {
                // (a finite result: no NaN, and neither operand was infinite)
                let v = if op == Op::Add { self.b.ins().fadd(a, b) } else { self.b.ins().fsub(a, b) };
                (v, self.finite(v))
            }
            Op::Mul => {
                let (c, den) = if single { self.force25(c) } else { (c, self.b.ins().iconst(types::I8, 0)) };
                let v = self.b.ins().fmul(a, c);
                let n = self.not_nan(v);
                let nd = self.b.ins().bxor_imm_u(den, 1);
                (v, self.and(n, nd))
            }
            Op::Div => {
                let v = self.b.ins().fdiv(a, b);
                (v, self.finite(v))
            }
            Op::Madd(sub) => {
                let (cr, den) = if single { self.force25(c) } else { (c, self.b.ins().iconst(types::I8, 0)) };
                let bb = if sub { self.b.ins().fneg(b) } else { b };
                let mut v = self.b.ins().fma(a, cr, bb);
                // (a finite result: no NaN, and no operand was infinite)
                let ok = self.finite(v);
                let nd = self.b.ins().bxor_imm_u(den, 1);
                let ok = self.and(ok, nd);
                if single {
                    // a result on a tie for rounding to single: Dolphin's fix-up, from what
                    // the fused operation lost (sums of singles land there often)
                    let bits = self.to_bits(v);
                    let t = self.b.ins().band_imm_u(bits, 0x1FFF_FFFF);
                    let tie = self.b.ins().icmp_imm_u(IntCC::Equal, t, 0x1000_0000);
                    let ap = self.b.ins().fsub(bb, v);
                    let bp = self.b.ins().fadd(v, ap);
                    let da = self.b.ins().fma(a, cr, ap);
                    let db = self.b.ins().fsub(bb, bp);
                    let err = self.b.ins().fadd(da, db);
                    let z = self.b.ins().f64const(0.0);
                    let nz = self.b.ins().fcmp(FloatCC::NotEqual, err, z);
                    let ep = self.b.ins().fcmp(FloatCC::GreaterThan, err, z);
                    let vp = self.b.ins().fcmp(FloatCC::GreaterThan, v, z);
                    let same = self.b.ins().icmp(IntCC::Equal, ep, vp);
                    let up = self.b.ins().iadd_imm_u(bits, 1);
                    let down = self.b.ins().iadd_imm_u(bits, -1);
                    let adj = self.b.ins().select(same, up, down);
                    let fix = self.and(tie, nz);
                    let nb = self.b.ins().select(fix, adj, bits);
                    v = self.to_f64(nb);
                }
                (v, ok)
            }
        }
    }

    fn arith_op(x: u32) -> Op {
        match x { 18 => Op::Div, 20 => Op::Sub, 21 => Op::Add, 25 => Op::Mul, 28 | 30 => Op::Madd(true), _ => Op::Madd(false) }
    }

    /// opcode 59: single-precision arithmetic
    fn op59(&mut self, i: Inst) {
        let x = i.subop5();
        if x == 24 { return self.fcall(i.0, true); } // fres
        let a = self.fval(i.ra(), 0);
        let b = self.fval(i.rb(), 0);
        let c = self.fval(i.rc_reg(), 0);
        let (v, ok) = self.lane(Self::arith_op(x), a, b, c, true);
        let f = self.fpscr();
        let ni = self.ni_off(f);
        let ok = self.and(ok, ni);
        let d = i.rd();
        self.guarded(ok, i.0, false, |e| {
            let t = e.b.ins().fdemote(types::F32, v);
            let r = if x >= 30 { e.b.ins().fneg(t) } else { t };
            let rd = e.b.ins().fpromote(types::F64, r);
            e.fset(d, 0, rd);
            e.fset(d, 1, rd);
            let mut g = f;
            if x == 25 {
                g = e.b.ins().band_imm_u(g, !(FPSCR_FI | FPSCR_FR) as i32 as i64);
            } else if x == 29 {
                let td = e.b.ins().fpromote(types::F64, t);
                let fi = e.b.ins().fcmp(FloatCC::NotEqual, v, td);
                g = e.with_bit(g, FPSCR_FI, fi);
                g = e.b.ins().band_imm_u(g, !FPSCR_FR as i32 as i64);
            }
            if x == 25 || x == 29 { e.set_fpscr(g); }
            let rb = e.to_bits(r);
            e.pend(rb);
        });
        if i.rc() { self.cr1(); }
    }

    /// opcode 63
    fn op63(&mut self, i: Inst) {
        let d = i.rd();
        match i.subop10() {
            0 | 32 => {
                let a = self.fval(i.ra(), 0);
                let b = self.fval(i.rb(), 0);
                self.compare(i, a, b);
                return;
            }
            12 => return self.frsp(i),
            14 | 15 => return self.fctiw(i),
            40 | 72 | 136 | 264 => {
                let b = self.fbits(i.rb(), 0);
                let v = self.sign_op(i.subop10(), b);
                self.fset(d, 0, v);
                if i.rc() { self.cr1(); }
                return;
            }
            38 | 64 | 70 | 134 | 583 | 711 => return self.fcall(i.0, true),
            _ => {}
        }
        let x = i.subop5();
        match x {
            26 => return self.fcall(i.0, true), // frsqrte
            23 => {
                // fsel
                let a = self.fval(i.ra(), 0);
                let z = self.b.ins().f64const(-0.0);
                let ge = self.b.ins().fcmp(FloatCC::GreaterThanOrEqual, a, z);
                let c = self.fbits(i.rc_reg(), 0);
                let b = self.fbits(i.rb(), 0);
                let v = self.b.ins().select(ge, c, b);
                self.fset(d, 0, v);
                if i.rc() { self.cr1(); }
                return;
            }
            _ => {}
        }
        let a = self.fval(i.ra(), 0);
        let b = self.fval(i.rb(), 0);
        let c = self.fval(i.rc_reg(), 0);
        let (v, ok) = self.lane(Self::arith_op(x), a, b, c, false);
        let f = self.fpscr();
        let ni = self.ni_off(f);
        let ok = self.and(ok, ni);
        self.guarded(ok, i.0, false, |e| {
            let r = if x >= 30 { e.b.ins().fneg(v) } else { v };
            e.fset(d, 0, r);
            if x == 25 { let g = e.b.ins().band_imm_u(f, !(FPSCR_FI | FPSCR_FR) as i32 as i64); e.set_fpscr(g); }
            let rb = e.to_bits(r);
            e.pend(rb);
        });
        if i.rc() { self.cr1(); }
    }

    /// fneg / fmr / fnabs / fabs on a double's bits
    fn sign_op(&mut self, x: u32, b: Value) -> Value {
        match x {
            40 => self.b.ins().bxor_imm_u(b, SIGN as i64),
            72 => b,
            136 => self.b.ins().bor_imm_u(b, SIGN as i64),
            _ => self.b.ins().band_imm_u(b, !SIGN as i64),
        }
    }

    /// fcmpu / fcmpo / ps_cmp*: without NaNs, FPCC and the CR field
    fn compare(&mut self, i: Inst, a: Value, b: Value) {
        // (FPCC is set, C kept: FPRF must be up to date)
        self.materialize();
        let na = self.not_nan(a);
        let nb = self.not_nan(b);
        let ok = self.and(na, nb);
        self.guarded(ok, i.0, true, |e| {
            let lt = e.b.ins().fcmp(FloatCC::LessThan, a, b);
            let gt = e.b.ins().fcmp(FloatCC::GreaterThan, a, b);
            let (k8, k4, k2) = (e.c(8), e.c(4), e.c(2));
            let g = e.b.ins().select(gt, k4, k2);
            let v = e.b.ins().select(lt, k8, g);
            let f = e.fpscr();
            let f = e.b.ins().band_imm_u(f, !(0xFu32 << 12) as i32 as i64);
            let k = e.b.ins().ishl_imm_u(v, 12);
            let f = e.b.ins().bor(f, k);
            e.set_fpscr(f);
            e.set_crf(i.crfd(), v);
        });
    }

    fn frsp(&mut self, i: Inst) {
        let b = self.fval(i.rb(), 0);
        let f = self.fpscr();
        let n = self.not_nan(b);
        let ni = self.ni_off(f);
        let ok = self.and(n, ni);
        let d = i.rd();
        self.guarded(ok, i.0, false, |e| {
            let r = e.b.ins().fdemote(types::F32, b);
            let rd = e.b.ins().fpromote(types::F64, r);
            let fi = e.b.ins().fcmp(FloatCC::NotEqual, b, rd);
            let ar = e.b.ins().fabs(rd);
            let ab = e.b.ins().fabs(b);
            let fr = e.b.ins().fcmp(FloatCC::GreaterThan, ar, ab);
            let fx = e.with_xx(f);
            let g = e.b.ins().select(fi, fx, f);
            let g = e.with_bit(g, FPSCR_FI, fi);
            let g = e.with_bit(g, FPSCR_FR, fr);
            e.set_fpscr(g);
            let rb = e.to_bits(r);
            e.pend(rb);
            e.fset(d, 0, rd);
            e.fset(d, 1, rd);
        });
        if i.rc() { self.cr1(); }
    }

    /// fctiw (round to nearest only, else the interpreter) / fctiwz, in range and not NaN
    fn fctiw(&mut self, i: Inst) {
        let b = self.fval(i.rb(), 0);
        let f = self.fpscr();
        let z = i.subop10() == 15;
        let rounded = if z {
            self.b.ins().trunc(b)
        } else {
            let p = self.b.ins().f64const(4503599627370496.0);
            let p = self.b.ins().fcopysign(p, b);
            let s = self.b.ins().fadd(b, p);
            self.b.ins().fsub(s, p)
        };
        let lo = self.b.ins().f64const(-2147483648.0);
        let hi = self.b.ins().f64const(2147483648.0);
        let ge = self.b.ins().fcmp(FloatCC::GreaterThanOrEqual, rounded, lo);
        let lt = self.b.ins().fcmp(FloatCC::LessThan, rounded, hi);
        let mut ok = self.and(ge, lt);
        if !z {
            let rn = self.b.ins().band_imm_u(f, 3);
            let rn = self.b.ins().icmp_imm_u(IntCC::Equal, rn, 0);
            ok = self.and(ok, rn);
        }
        let d = i.rd();
        self.guarded(ok, i.0, false, |e| {
            let s = e.b.ins().fcvt_to_sint_sat(types::I32, rounded);
            let di = e.b.ins().fcvt_from_sint(types::F64, s);
            let exact = e.b.ins().fcmp(FloatCC::Equal, di, b);
            let clear = e.b.ins().band_imm_u(f, !(FPSCR_FI | FPSCR_FR) as i32 as i64);
            let g = e.with_xx(f);
            let g = e.b.ins().bor_imm_u(g, FPSCR_FI as i64);
            let adi = e.b.ins().fabs(di);
            let ab = e.b.ins().fabs(b);
            let fr = e.b.ins().fcmp(FloatCC::GreaterThan, adi, ab);
            let g = e.with_bit(g, FPSCR_FR, fr);
            let g = e.b.ins().select(exact, clear, g);
            e.set_fpscr(g);
            let v = e.b.ins().uextend(types::I64, s);
            let v = e.b.ins().bor_imm_u(v, 0xFFF8_0000_0000_0000u64 as i64);
            let zero = e.b.ins().icmp_imm_u(IntCC::Equal, s, 0);
            let bb = e.to_bits(b);
            let neg = e.b.ins().icmp_imm_u(IntCC::SignedLessThan, bb, 0);
            let nz = e.and(zero, neg);
            let nz = e.b.ins().uextend(types::I64, nz);
            let nz = e.b.ins().ishl_imm_u(nz, 32);
            let v = e.b.ins().bor(v, nz);
            e.fset(d, 0, v);
        });
        if i.rc() { self.cr1(); }
    }

    /// opcode 4: paired singles
    fn op4(&mut self, i: Inst) {
        let x = i.subop10();
        let d = i.rd();
        match x {
            0 | 32 | 64 | 96 => {
                let h = (x >= 64) as usize;
                let a = self.fval(i.ra(), h);
                let b = self.fval(i.rb(), h);
                return self.compare(i, a, b);
            }
            40 | 72 | 136 | 264 => {
                let b0 = self.fbits(i.rb(), 0);
                let b1 = self.fbits(i.rb(), 1);
                let v0 = self.sign_op(x, b0);
                let v1 = self.sign_op(x, b1);
                self.fset(d, 0, v0);
                self.fset(d, 1, v1);
                if i.rc() { self.cr1(); }
                return;
            }
            528 | 560 | 592 | 624 => {
                let p0 = self.fbits(i.ra(), (x >= 592) as usize);
                let p1 = self.fbits(i.rb(), (x == 560 || x == 624) as usize);
                self.fset(d, 0, p0);
                self.fset(d, 1, p1);
                if i.rc() { self.cr1(); }
                return;
            }
            _ => {}
        }
        if matches!(x & 0x3F, 6 | 7 | 38 | 39) {
            let update = x & 0x3F >= 38;
            let ea = if update || i.ra() != 0 { let (a, b) = (self.r(i.ra()), self.r(i.rb())); self.b.ins().iadd(a, b) } else { self.r(i.rb()) };
            return self.psq(i, ea, i.ps_ix(), i.ps_wx(), x & 1 == 0, update);
        }
        let x = x & 31;
        match x {
            24 | 26 => return self.fcall(i.0, true), // ps_res, ps_rsqrte
            23 => {
                // ps_sel
                let z = self.b.ins().f64const(-0.0);
                // read both halves first, then store
                let mut out = Vec::new();
                for h in 0..2 {
                    let a = self.fval(i.ra(), h);
                    let ge = self.b.ins().fcmp(FloatCC::GreaterThanOrEqual, a, z);
                    let c = self.fbits(i.rc_reg(), h);
                    let b = self.fbits(i.rb(), h);
                    out.push(self.b.ins().select(ge, c, b));
                }
                self.fset(d, 0, out[0]);
                self.fset(d, 1, out[1]);
                if i.rc() { self.cr1(); }
                return;
            }
            _ => {}
        }
        let (a0, a1) = (self.fval(i.ra(), 0), self.fval(i.ra(), 1));
        let (b0, b1) = (self.fval(i.rb(), 0), self.fval(i.rb(), 1));
        let (c0, c1) = (self.fval(i.rc_reg(), 0), self.fval(i.rc_reg(), 1));
        // each lane: (result, fast path ok) or a value only rounded (sum's other half)
        let (l0, l1, from_ps1): ((Value, Option<Value>), (Value, Option<Value>), bool) = match x {
            10 => { let (v, ok) = self.lane(Op::Add, a0, b1, c0, true); ((v, Some(ok)), (c1, None), false) }
            11 => { let (v, ok) = self.lane(Op::Add, a0, b1, c0, true); ((c0, None), (v, Some(ok)), true) }
            12 | 13 => {
                let c = if x == 12 { c0 } else { c1 };
                let (v0, k0) = self.lane(Op::Mul, a0, b0, c, true);
                let (v1, k1) = self.lane(Op::Mul, a1, b1, c, true);
                ((v0, Some(k0)), (v1, Some(k1)), false)
            }
            14 | 15 => {
                let c = if x == 14 { c0 } else { c1 };
                let (v0, k0) = self.lane(Op::Madd(false), a0, b0, c, true);
                let (v1, k1) = self.lane(Op::Madd(false), a1, b1, c, true);
                ((v0, Some(k0)), (v1, Some(k1)), false)
            }
            _ => {
                let op = Self::arith_op(x);
                let (v0, k0) = self.lane(op, a0, b0, c0, true);
                let (v1, k1) = self.lane(op, a1, b1, c1, true);
                ((v0, Some(k0)), (v1, Some(k1)), false)
            }
        };
        let f = self.fpscr();
        let mut ok = self.ni_off(f);
        for k in [l0.1, l1.1].into_iter().flatten() { ok = self.and(ok, k); }
        let neg = x >= 30;
        self.guarded(ok, i.0, false, |e| {
            let mut r = [l0.0, l1.0];
            let mut out = [l0.0, l1.0];
            for h in 0..2 {
                let t = e.b.ins().fdemote(types::F32, r[h]);
                let t = if neg { e.b.ins().fneg(t) } else { t };
                r[h] = t;
                out[h] = e.b.ins().fpromote(types::F64, t);
            }
            e.fset(d, 0, out[0]);
            e.fset(d, 1, out[1]);
            let rb = e.to_bits(r[from_ps1 as usize]);
            e.pend(rb);
        });
        if i.rc() { self.cr1(); }
    }
}
