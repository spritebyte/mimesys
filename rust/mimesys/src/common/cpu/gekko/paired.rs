//! Paired singles (opcode 4) and the quantised loads / stores (psq_l / psq_st and the
//! indexed forms). After Dolphin's Interpreter_Paired.cpp and Interpreter_LoadStorePaired.cpp.

use super::fpu::{approx_recip, approx_rsqrt, convert_to_double, convert_to_single_ftz, force_25bit, force_single, is_snan, FPSCR_VXSNAN, FPSCR_VXSQRT, FPSCR_ZX};
use super::{Gekko, GekkoBus, Inst, EXC_DSI, HID2_LSQE, PROG_ILLEGAL, SPR_GQR0};

/// 2^-n for n = 0..31, then 2^32 .. 2^1 (the 6-bit signed scale of a load)
pub(super) fn dequantize_scale(s: u32) -> f32 {
    if s < 32 { 1.0 / (1u64 << s) as f32 } else { (1u64 << (64 - s)) as f32 }
}

pub(super) fn quantize_scale(s: u32) -> f32 {
    if s < 32 { (1u64 << s) as f32 } else { 1.0 / (1u64 << (64 - s)) as f32 }
}

impl Gekko {
    fn set_both_f32(&mut self, d: usize, a: f32, b: f32) {
        self.fpr[d].ps0 = (a as f64).to_bits();
        self.fpr[d].ps1 = (b as f64).to_bits();
    }

    pub(super) fn ps_cmp(&mut self, i: Inst, ordered: bool, ps1: bool) {
        let (a, b) = if ps1 { (self.fpr[i.ra()].ps1f(), self.fpr[i.rb()].ps1f()) } else { (self.fpr[i.ra()].ps0f(), self.fpr[i.rb()].ps0f()) };
        self.float_compare(i, a, b, ordered);
    }

    /// ps_neg / ps_mr / ps_nabs / ps_abs
    pub(super) fn ps_move(&mut self, i: Inst, x: u32) {
        let b = self.fpr[i.rb()];
        let f = |v: u64| match x {
            40 => v ^ 1 << 63,
            72 => v,
            136 => v | 1 << 63,
            _ => v & !(1 << 63),
        };
        self.fpr[i.rd()].ps0 = f(b.ps0);
        self.fpr[i.rd()].ps1 = f(b.ps1);
        if i.rc() { self.update_cr1(); }
    }

    pub(super) fn ps_merge(&mut self, i: Inst, x: u32) {
        let (a, b) = (self.fpr[i.ra()], self.fpr[i.rb()]);
        let (p0, p1) = match x {
            528 => (a.ps0, b.ps0),
            560 => (a.ps0, b.ps1),
            592 => (a.ps1, b.ps0),
            _ => (a.ps1, b.ps1),
        };
        self.fpr[i.rd()].ps0 = p0;
        self.fpr[i.rd()].ps1 = p1;
        if i.rc() { self.update_cr1(); }
    }

    pub(super) fn ps_arith(&mut self, i: Inst) {
        let (fa, fb, fc) = (self.fpr[i.ra()], self.fpr[i.rb()], self.fpr[i.rc_reg()]);
        let (a0, a1, b0, b1, c0, c1) = (fa.ps0f(), fa.ps1f(), fb.ps0f(), fb.ps1f(), fc.ps0f(), fc.ps1f());
        let d = i.rd();
        let fs = |s: &Gekko, v: f64| force_single(s.fpscr, v);
        let x = i.subop5();
        let (p0, p1, fprf_from_ps1) = match x {
            10 => { let s = self.ni_add(a0, b1).value; (fs(self, s), fs(self, c1), false) } // ps_sum0
            11 => { let s = self.ni_add(a0, b1).value; (fs(self, c0), fs(self, s), true) } // ps_sum1
            12 | 13 => {
                // ps_muls0 / ps_muls1
                let c = force_25bit(if x == 12 { c0 } else { c1 });
                let r0 = self.ni_mul(a0, c).value;
                let r1 = self.ni_mul(a1, c).value;
                (fs(self, r0), fs(self, r1), false)
            }
            14 | 15 => {
                // ps_madds0 / ps_madds1
                let c = if x == 14 { c0 } else { c1 };
                let r0 = self.ni_madd_msub(a0, c, b0, false, true).value;
                let r1 = self.ni_madd_msub(a1, c, b1, false, true).value;
                (fs(self, r0), fs(self, r1), false)
            }
            18 => { let r0 = self.ni_div(a0, b0).value; let r1 = self.ni_div(a1, b1).value; (fs(self, r0), fs(self, r1), false) }
            20 => { let r0 = self.ni_sub(a0, b0).value; let r1 = self.ni_sub(a1, b1).value; (fs(self, r0), fs(self, r1), false) }
            21 => { let r0 = self.ni_add(a0, b0).value; let r1 = self.ni_add(a1, b1).value; (fs(self, r0), fs(self, r1), false) }
            23 => {
                // ps_sel: no rounding, no FPRF
                self.fpr[d].ps0 = if a0 >= -0.0 { c0 } else { b0 }.to_bits();
                self.fpr[d].ps1 = if a1 >= -0.0 { c1 } else { b1 }.to_bits();
                if i.rc() { self.update_cr1(); }
                return;
            }
            24 => {
                // ps_res: the estimate kept as a double
                if b0 == 0.0 || b1 == 0.0 { self.set_fp_exception(FPSCR_ZX); self.clear_fi_fr(); }
                if b0.is_nan() || b0.is_infinite() || b1.is_nan() || b1.is_infinite() { self.clear_fi_fr(); }
                if is_snan(b0) || is_snan(b1) { self.set_fp_exception(FPSCR_VXSNAN); }
                let (r0, r1) = (approx_recip(b0), approx_recip(b1));
                self.fpr[d].ps0 = r0.to_bits();
                self.fpr[d].ps1 = r1.to_bits();
                self.update_fprf_single(r0 as f32);
                if i.rc() { self.update_cr1(); }
                return;
            }
            25 => {
                let r0 = self.ni_mul(a0, force_25bit(c0)).value;
                let r1 = self.ni_mul(a1, force_25bit(c1)).value;
                (fs(self, r0), fs(self, r1), false)
            }
            26 => {
                if b0 == 0.0 || b1 == 0.0 { self.set_fp_exception(FPSCR_ZX); self.clear_fi_fr(); }
                if b0 < 0.0 || b1 < 0.0 { self.set_fp_exception(FPSCR_VXSQRT); self.clear_fi_fr(); }
                if b0.is_nan() || b0.is_infinite() || b1.is_nan() || b1.is_infinite() { self.clear_fi_fr(); }
                if is_snan(b0) || is_snan(b1) { self.set_fp_exception(FPSCR_VXSNAN); }
                (fs(self, approx_rsqrt(b0)), fs(self, approx_rsqrt(b1)), false)
            }
            _ => {
                // 28 ps_msub, 29 ps_madd, 30 ps_nmsub, 31 ps_nmadd
                let sub = x == 28 || x == 30;
                let r0 = self.ni_madd_msub(a0, c0, b0, sub, true).value;
                let r1 = self.ni_madd_msub(a1, c1, b1, sub, true).value;
                let (t0, t1) = (fs(self, r0), fs(self, r1));
                if x >= 30 {
                    (if t0.is_nan() { t0 } else { -t0 }, if t1.is_nan() { t1 } else { -t1 }, false)
                } else {
                    (t0, t1, false)
                }
            }
        };
        self.set_both_f32(d, p0, p1);
        self.update_fprf_single(if fprf_from_ps1 { p1 } else { p0 });
        if i.rc() { self.update_cr1(); }
    }

    // ---- quantised loads / stores ----

    /// psq_l / psq_lu / psq_st / psq_stu (opcodes 56 57 60 61)
    pub(super) fn psq_d<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        if self.hid2() & HID2_LSQE == 0 { return self.program_exception(PROG_ILLEGAL); }
        let op = i.opcd();
        let update = op & 1 != 0;
        let ea = if update || i.ra() != 0 { self.gpr[i.ra()].wrapping_add(i.ps_d()) } else { i.ps_d() };
        if op < 60 { self.dequantize(bus, ea, i.ps_i(), i.rd(), i.ps_w()) } else { self.quantize(bus, ea, i.ps_i(), i.rs(), i.ps_w()) }
        if update && self.exceptions & EXC_DSI == 0 { self.gpr[i.ra()] = ea; }
    }

    /// psq_lx / psq_stx / psq_lux / psq_stux
    pub(super) fn psq_x<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        let x = i.subop10() & 0x3F;
        let update = x >= 38;
        let ea = if update || i.ra() != 0 { self.gpr[i.ra()].wrapping_add(self.gpr[i.rb()]) } else { self.gpr[i.rb()] };
        if x & 1 == 0 { self.dequantize(bus, ea, i.ps_ix(), i.rd(), i.ps_wx()) } else { self.quantize(bus, ea, i.ps_ix(), i.rs(), i.ps_wx()) }
        if update && self.exceptions & EXC_DSI == 0 { self.gpr[i.ra()] = ea; }
    }

    /// A quantised load / store (any of psq_l / psq_st and their forms) at `ea`, without
    /// the update of rA (the JIT's helper)
    pub(super) fn psq_at<B: GekkoBus>(&mut self, bus: &mut B, i: Inst, ea: u32) {
        let (gqr, w, load) = if i.opcd() == 4 {
            let x = i.subop10() & 0x3F;
            (i.ps_ix(), i.ps_wx(), x & 1 == 0)
        } else {
            (i.ps_i(), i.ps_w(), i.opcd() < 60)
        };
        if load { self.dequantize(bus, ea, gqr, i.rd(), w) } else { self.quantize(bus, ea, gqr, i.rs(), w) }
    }

    fn dequantize<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, gqr: usize, d: usize, w: bool) {
        let g = self.spr[SPR_GQR0 + gqr];
        let ty = g >> 16 & 7;
        let scale = dequantize_scale(g >> 24 & 0x3F);
        let (p0, p1): (f64, f64) = match ty {
            0 => {
                if w {
                    (f64::from_bits(convert_to_double(self.read_u32(bus, ea))), 1.0)
                } else {
                    let v = self.read_u64(bus, ea);
                    (f64::from_bits(convert_to_double((v >> 32) as u32)), f64::from_bits(convert_to_double(v as u32)))
                }
            }
            4 | 5 | 6 | 7 => {
                // 4 u8, 5 u16, 6 s8, 7 s16
                let conv = |raw: u32| -> f32 {
                    match ty {
                        4 => raw as u8 as f32,
                        5 => raw as u16 as f32,
                        6 => raw as u8 as i8 as f32,
                        _ => raw as u16 as i16 as f32,
                    }
                };
                let byte = ty == 4 || ty == 6;
                if w {
                    let raw = if byte { self.read_u8(bus, ea) as u32 } else { self.read_u16(bus, ea) as u32 };
                    ((conv(raw) * scale) as f64, 1.0)
                } else if byte {
                    let v = self.read_u16(bus, ea) as u32;
                    ((conv(v >> 8) * scale) as f64, (conv(v & 0xFF) * scale) as f64)
                } else {
                    let v = self.read_u32(bus, ea);
                    ((conv(v >> 16) * scale) as f64, (conv(v & 0xFFFF) * scale) as f64)
                }
            }
            _ => (0.0, 0.0), // types 1-3 are invalid
        };
        if self.exceptions & EXC_DSI != 0 { return; }
        self.fpr[d].ps0 = p0.to_bits();
        self.fpr[d].ps1 = p1.to_bits();
    }

    fn quantize<B: GekkoBus>(&mut self, bus: &mut B, ea: u32, gqr: usize, s: usize, w: bool) {
        let g = self.spr[SPR_GQR0 + gqr];
        let ty = g & 7;
        let scale = quantize_scale(g >> 8 & 0x3F);
        let (ps0, ps1) = (self.fpr[s].ps0, self.fpr[s].ps1);
        match ty {
            0 => {
                let c0 = convert_to_single_ftz(ps0);
                if w { self.write_u32(bus, ea, c0) } else {
                    let c1 = convert_to_single_ftz(ps1);
                    self.write_u64(bus, ea, (c0 as u64) << 32 | c1 as u64);
                }
            }
            4 | 5 | 6 | 7 => {
                let (lo, hi): (f32, f32) = match ty { 4 => (0.0, 255.0), 5 => (0.0, 65535.0), 6 => (-128.0, 127.0), _ => (-32768.0, 32767.0) };
                let q = |v: u64| -> u32 {
                    let c = (f64::from_bits(v) as f32 * scale).clamp(lo, hi);
                    // (NaN: 0, as the x86 conversion leaves it once truncated to 8 / 16 bits)
                    if c.is_nan() { 0 } else if ty == 6 || ty == 7 { c as i32 as u32 } else { c as u32 }
                };
                let byte = ty == 4 || ty == 6;
                let q0 = q(ps0);
                if w {
                    if byte { self.write_u8(bus, ea, q0 as u8) } else { self.write_u16(bus, ea, q0 as u16) }
                } else {
                    let q1 = q(ps1);
                    if byte { self.write_u16(bus, ea, (q0 as u16 & 0xFF) << 8 | q1 as u16 & 0xFF) }
                    else { self.write_u32(bus, ea, (q0 & 0xFFFF) << 16 | q1 & 0xFFFF) }
                }
            }
            _ => {}
        }
    }
}
