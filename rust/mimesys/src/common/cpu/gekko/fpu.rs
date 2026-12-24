//! The FPU: double and single arithmetic, FPSCR flags, conversions and the estimate tables.
//! After Dolphin's Interpreter_FloatingPoint.cpp, Interpreter_FPUtils.h and
//! Common/FloatUtils.cpp. Dolphin runs the host FPU with flush-to-zero while FPSCR.NI is
//! set; here the flush is done by hand (`force_double` / `force_single`).

use super::{Gekko, Inst, MSR_FE0, MSR_FE1, PROG_FP};

pub const FPSCR_FX: u32 = 1 << 31;
pub const FPSCR_FEX: u32 = 1 << 30;
pub const FPSCR_VX: u32 = 1 << 29;
pub const FPSCR_OX: u32 = 1 << 28;
pub const FPSCR_UX: u32 = 1 << 27;
pub const FPSCR_ZX: u32 = 1 << 26;
pub const FPSCR_XX: u32 = 1 << 25;
pub const FPSCR_VXSNAN: u32 = 1 << 24;
pub const FPSCR_VXISI: u32 = 1 << 23;
pub const FPSCR_VXIDI: u32 = 1 << 22;
pub const FPSCR_VXZDZ: u32 = 1 << 21;
pub const FPSCR_VXIMZ: u32 = 1 << 20;
pub const FPSCR_VXVC: u32 = 1 << 19;
pub const FPSCR_FR: u32 = 1 << 18;
pub const FPSCR_FI: u32 = 1 << 17;
pub const FPSCR_VXSOFT: u32 = 1 << 10;
pub const FPSCR_VXSQRT: u32 = 1 << 9;
pub const FPSCR_VXCVI: u32 = 1 << 8;
pub const FPSCR_VE: u32 = 1 << 7;
pub const FPSCR_ZE: u32 = 1 << 4;
pub const FPSCR_NI: u32 = 1 << 2;
pub const FPSCR_VX_ANY: u32 = FPSCR_VXSNAN | FPSCR_VXISI | FPSCR_VXIDI | FPSCR_VXZDZ | FPSCR_VXIMZ | FPSCR_VXVC
    | FPSCR_VXSOFT | FPSCR_VXSQRT | FPSCR_VXCVI;
pub const FPSCR_ANY_X: u32 = FPSCR_OX | FPSCR_UX | FPSCR_ZX | FPSCR_XX | FPSCR_VX_ANY;
pub const FPSCR_ANY_E: u32 = 0xF8;
/// (bit 11 doesn't exist)
pub const FPSCR_MASK: u32 = 0xFFFF_F7FF;
const FPRF_SHIFT: u32 = 12;
const FPCC_MASK: u32 = 0xF << FPRF_SHIFT;

const DOUBLE_SIGN: u64 = 0x8000_0000_0000_0000;
const DOUBLE_EXP: u64 = 0x7FF0_0000_0000_0000;
const DOUBLE_FRAC: u64 = 0x000F_FFFF_FFFF_FFFF;
const DOUBLE_QBIT: u64 = 0x0008_0000_0000_0000;
pub const PPC_NAN: f64 = f64::from_bits(0x7FF8_0000_0000_0000);

pub fn is_snan(d: f64) -> bool {
    let i = d.to_bits();
    i & DOUBLE_EXP == DOUBLE_EXP && i & DOUBLE_FRAC != 0 && i & DOUBLE_QBIT == 0
}

pub fn make_quiet(d: f64) -> f64 { f64::from_bits(d.to_bits() | DOUBLE_QBIT) }

fn flush_f64(d: f64) -> f64 {
    let i = d.to_bits();
    if i & DOUBLE_EXP == 0 { f64::from_bits(i & DOUBLE_SIGN) } else { d }
}

fn flush_f32(f: f32) -> f32 {
    let i = f.to_bits();
    if i & 0x7F80_0000 == 0 { f32::from_bits(i & 0x8000_0000) } else { f }
}

/// PowerPC FPRF classes
pub fn classify_double(d: f64) -> u32 {
    let i = d.to_bits();
    let sign = i & DOUBLE_SIGN != 0;
    let exp = i & DOUBLE_EXP;
    if exp != 0 && exp != DOUBLE_EXP { return if sign { 0x8 } else { 0x4 }; }
    if i & DOUBLE_FRAC != 0 {
        if exp != 0 { return 0x11; }
        return if sign { 0x18 } else { 0x14 };
    }
    if exp != 0 { return if sign { 0x9 } else { 0x5 }; }
    if sign { 0x12 } else { 0x2 }
}

pub fn classify_float(f: f32) -> u32 {
    let i = f.to_bits();
    let sign = i & 0x8000_0000 != 0;
    let exp = i & 0x7F80_0000;
    if exp != 0 && exp != 0x7F80_0000 { return if sign { 0x8 } else { 0x4 }; }
    if i & 0x007F_FFFF != 0 {
        if exp != 0 { return 0x11; }
        return if sign { 0x18 } else { 0x14 };
    }
    if exp != 0 { return if sign { 0x9 } else { 0x5 }; }
    if sign { 0x12 } else { 0x2 }
}

/// lfs: a single's bits as a double's (denormals normalised), without the host FPU
pub fn convert_to_double(value: u32) -> u64 {
    let x = value as u64;
    let mut exp = x >> 23 & 0xFF;
    let mut frac = x & 0x007F_FFFF;
    if exp > 0 && exp < 255 {
        let y = (exp >> 7 == 0) as u64;
        let z = y << 61 | y << 60 | y << 59;
        ((x & 0xC000_0000) << 32) | z | ((x & 0x3FFF_FFFF) << 29)
    } else if exp == 0 && frac != 0 {
        exp = 1023 - 126;
        loop {
            frac <<= 1;
            exp -= 1;
            if frac & 0x0080_0000 != 0 { break; }
        }
        ((x & 0x8000_0000) << 32) | (exp << 52) | ((frac & 0x007F_FFFF) << 29)
    } else {
        let y = exp >> 7;
        let z = y << 61 | y << 60 | y << 59;
        ((x & 0xC000_0000) << 32) | z | ((x & 0x3FFF_FFFF) << 29)
    }
}

/// stfs: a double's bits to a single's (truncating; denormal results kept)
pub fn convert_to_single(x: u64) -> u32 {
    let exp = (x >> 52 & 0x7FF) as u32;
    if exp > 896 || x & !DOUBLE_SIGN == 0 {
        (((x >> 32) & 0xC000_0000) | ((x >> 29) & 0x3FFF_FFFF)) as u32
    } else if exp >= 874 {
        let mut t = (0x8000_0000 | ((x & DOUBLE_FRAC) >> 21)) as u32;
        t >>= 905 - exp;
        t | ((x >> 32) & 0x8000_0000) as u32
    } else {
        (((x >> 32) & 0xC000_0000) | ((x >> 29) & 0x3FFF_FFFF)) as u32
    }
}

/// psq_st with float: as convert_to_single, but denormals flush to zero
pub fn convert_to_single_ftz(x: u64) -> u32 {
    let exp = (x >> 52 & 0x7FF) as u32;
    if exp > 896 || x & !DOUBLE_SIGN == 0 {
        (((x >> 32) & 0xC000_0000) | ((x >> 29) & 0x3FFF_FFFF)) as u32
    } else {
        ((x >> 32) & 0x8000_0000) as u32
    }
}

/// The single-precision multiplier takes 25 bits of frC (rounded)
pub fn force_25bit(d: f64) -> f64 {
    let mut i = d.to_bits();
    let exp = i & DOUBLE_EXP;
    let frac = i & DOUBLE_FRAC;
    if exp == 0 && frac != 0 {
        let mut keep: i64 = 0xFFFF_FFFF_F800_0000u64 as i64;
        let mut round: u64 = 0x800_0000;
        let shift = frac.leading_zeros() - (63 - 52);
        keep >>= shift;
        round >>= shift;
        i = (i & keep as u64) + (i & round);
    } else {
        i = (i & 0xFFFF_FFFF_F800_0000) + (i & 0x800_0000);
    }
    f64::from_bits(i)
}

pub fn force_single(fpscr: u32, value: f64) -> f32 {
    if fpscr & FPSCR_NI != 0 {
        // smallest normal single, as a double
        if value.to_bits() & (DOUBLE_EXP | DOUBLE_FRAC) < 0x3810_0000_0000_0000 {
            return f32::from_bits(((value.to_bits() & DOUBLE_SIGN) >> 32) as u32);
        }
    }
    let x = value as f32;
    if fpscr & FPSCR_NI != 0 { flush_f32(x) } else { x }
}

pub fn force_double(fpscr: u32, d: f64) -> f64 {
    if fpscr & FPSCR_NI != 0 { flush_f64(d) } else { d }
}

struct BaseDec(i64, i64);

const FRSQRTE: [BaseDec; 32] = [
    BaseDec(0x1a7e800, -0x568), BaseDec(0x17cb800, -0x4f3), BaseDec(0x1552800, -0x48d), BaseDec(0x130c000, -0x435),
    BaseDec(0x10f2000, -0x3e7), BaseDec(0x0eff000, -0x3a2), BaseDec(0x0d2e000, -0x365), BaseDec(0x0b7c000, -0x32e),
    BaseDec(0x09e5000, -0x2fc), BaseDec(0x0867000, -0x2d0), BaseDec(0x06ff000, -0x2a8), BaseDec(0x05ab800, -0x283),
    BaseDec(0x046a000, -0x261), BaseDec(0x0339800, -0x243), BaseDec(0x0218800, -0x226), BaseDec(0x0105800, -0x20b),
    BaseDec(0x3ffa000, -0x7a4), BaseDec(0x3c29000, -0x700), BaseDec(0x38aa000, -0x670), BaseDec(0x3572000, -0x5f2),
    BaseDec(0x3279000, -0x584), BaseDec(0x2fb7000, -0x524), BaseDec(0x2d26000, -0x4cc), BaseDec(0x2ac0000, -0x47e),
    BaseDec(0x2881000, -0x43a), BaseDec(0x2665000, -0x3fa), BaseDec(0x2468000, -0x3c2), BaseDec(0x2287000, -0x38e),
    BaseDec(0x20c1000, -0x35e), BaseDec(0x1f12000, -0x332), BaseDec(0x1d79000, -0x30a), BaseDec(0x1bf4000, -0x2e6),
];

const FRES: [BaseDec; 32] = [
    BaseDec(0x7ff800, 0x3e1), BaseDec(0x783800, 0x3a7), BaseDec(0x70ea00, 0x371), BaseDec(0x6a0800, 0x340),
    BaseDec(0x638800, 0x313), BaseDec(0x5d6200, 0x2ea), BaseDec(0x579000, 0x2c4), BaseDec(0x520800, 0x2a0),
    BaseDec(0x4cc800, 0x27f), BaseDec(0x47ca00, 0x261), BaseDec(0x430800, 0x245), BaseDec(0x3e8000, 0x22a),
    BaseDec(0x3a2c00, 0x212), BaseDec(0x360800, 0x1fb), BaseDec(0x321400, 0x1e5), BaseDec(0x2e4a00, 0x1d1),
    BaseDec(0x2aa800, 0x1be), BaseDec(0x272c00, 0x1ac), BaseDec(0x23d600, 0x19b), BaseDec(0x209e00, 0x18b),
    BaseDec(0x1d8800, 0x17c), BaseDec(0x1a9000, 0x16e), BaseDec(0x17ae00, 0x15b), BaseDec(0x14f800, 0x15b),
    BaseDec(0x124400, 0x143), BaseDec(0x0fbe00, 0x143), BaseDec(0x0d3800, 0x12d), BaseDec(0x0ade00, 0x12d),
    BaseDec(0x088400, 0x11a), BaseDec(0x065000, 0x11a), BaseDec(0x041c00, 0x108), BaseDec(0x020c00, 0x106),
];

/// frsqrte / ps_rsqrte: the hardware's table estimate
pub fn approx_rsqrt(val: f64) -> f64 {
    let mut integral = val.to_bits() as i64;
    let mut mantissa = integral & ((1i64 << 52) - 1);
    let sign = integral & (1u64 << 63) as i64;
    let mut exponent = integral & (0x7FFi64 << 52);
    if mantissa == 0 && exponent == 0 {
        return if sign != 0 { f64::NEG_INFINITY } else { f64::INFINITY };
    }
    if exponent == 0x7FFi64 << 52 {
        if mantissa == 0 {
            return if sign != 0 { PPC_NAN } else { 0.0 };
        }
        return make_quiet(val);
    }
    if sign != 0 { return PPC_NAN; }
    if exponent == 0 {
        loop {
            exponent -= 1i64 << 52;
            mantissa <<= 1;
            if mantissa & (1i64 << 52) != 0 { break; }
        }
        mantissa &= (1i64 << 52) - 1;
        exponent += 1i64 << 52;
    }
    let exponent_lsb = exponent & (1i64 << 52);
    exponent = ((0x3FFi64 << 52) - ((exponent - (0x3FEi64 << 52)) / 2)) & (0x7FFi64 << 52);
    integral = sign | exponent;
    let i = ((exponent_lsb | mantissa) >> 37) as usize;
    let e = &FRSQRTE[i / 2048];
    integral |= (e.0 + e.1 * (i % 2048) as i64) << 26;
    f64::from_bits(integral as u64)
}

/// fres / ps_res
pub fn approx_recip(val: f64) -> f64 {
    let integral = val.to_bits() as i64;
    let mantissa = integral & ((1i64 << 52) - 1);
    let sign = integral & (1u64 << 63) as i64;
    let mut exponent = integral & (0x7FFi64 << 52);
    if mantissa == 0 && exponent == 0 { return f64::INFINITY.copysign(val); }
    if exponent == 0x7FFi64 << 52 {
        if mantissa == 0 { return 0.0f64.copysign(val); }
        return make_quiet(val);
    }
    if exponent < 895i64 << 52 { return (f32::MAX as f64).copysign(val); }
    if exponent >= 1149i64 << 52 { return 0.0f64.copysign(val); }
    exponent = (0x7FDi64 << 52) - exponent;
    let i = (mantissa >> 37) as usize;
    let e = &FRES[i / 1024];
    let mut r = sign | exponent;
    r |= (e.0 - (e.1 * (i % 1024) as i64 + 1) / 2) << 29;
    f64::from_bits(r as u64)
}

/// A result and the exception it raised (Dolphin's FPResult)
pub struct FpResult {
    pub value: f64,
    pub exception: u32,
}

impl FpResult {
    pub fn no_invalid(&self) -> bool { self.exception & FPSCR_VX_ANY == 0 }
}

impl Gekko {
    pub fn update_fp_exception_summary(&mut self) {
        let vx = self.fpscr & FPSCR_VX_ANY != 0;
        if vx { self.fpscr |= FPSCR_VX } else { self.fpscr &= !FPSCR_VX }
        let fex = ((self.fpscr >> 22) & (self.fpscr & FPSCR_ANY_E)) != 0;
        if fex { self.fpscr |= FPSCR_FEX } else { self.fpscr &= !FPSCR_FEX }
        self.check_fp_exceptions();
    }

    pub fn check_fp_exceptions(&mut self) {
        if self.fpscr & FPSCR_FEX != 0 && self.msr & (MSR_FE0 | MSR_FE1) != 0 {
            self.program_exception(PROG_FP);
        }
    }

    pub fn set_fp_exception(&mut self, mask: u32) {
        if self.fpscr & mask != mask { self.fpscr |= FPSCR_FX; }
        self.fpscr |= mask & FPSCR_MASK;
        self.update_fp_exception_summary();
    }

    #[inline]
    pub fn clear_fi_fr(&mut self) { self.fpscr &= !(FPSCR_FI | FPSCR_FR); }

    #[inline]
    fn set_fi(&mut self, fi: bool) {
        if fi { self.set_fp_exception(FPSCR_XX); }
        if fi { self.fpscr |= FPSCR_FI } else { self.fpscr &= !FPSCR_FI }
    }

    #[inline]
    fn set_fr(&mut self, fr: bool) {
        if fr { self.fpscr |= FPSCR_FR } else { self.fpscr &= !FPSCR_FR }
    }

    #[inline]
    pub fn update_fprf_double(&mut self, d: f64) {
        self.fpscr = (self.fpscr & !(0x1F << FPRF_SHIFT)) | classify_double(d) << FPRF_SHIFT;
    }

    #[inline]
    pub fn update_fprf_single(&mut self, f: f32) {
        self.fpscr = (self.fpscr & !(0x1F << FPRF_SHIFT)) | classify_float(f) << FPRF_SHIFT;
    }

    fn fp_exc(&mut self, r: &mut FpResult, flag: u32) {
        r.exception = flag;
        self.set_fp_exception(flag);
    }

    /// shared NaN handling of mul / add / sub / div (quiet the first NaN operand)
    fn nan_operand(&mut self, r: &mut FpResult, a: f64, b: f64) -> bool {
        if is_snan(a) || is_snan(b) { self.fp_exc(r, FPSCR_VXSNAN); }
        self.clear_fi_fr();
        if a.is_nan() { r.value = make_quiet(a); return true; }
        if b.is_nan() { r.value = make_quiet(b); return true; }
        false
    }

    pub fn ni_mul(&mut self, a: f64, b: f64) -> FpResult {
        let mut r = FpResult { value: a * b, exception: 0 };
        if r.value.is_nan() {
            if self.nan_operand(&mut r, a, b) { return r; }
            r.value = PPC_NAN;
            self.fp_exc(&mut r, FPSCR_VXIMZ);
        }
        r
    }

    pub fn ni_div(&mut self, a: f64, b: f64) -> FpResult {
        let mut r = FpResult { value: a / b, exception: 0 };
        if r.value.is_infinite() {
            if b == 0.0 { self.fp_exc(&mut r, FPSCR_ZX); }
        } else if r.value.is_nan() {
            if self.nan_operand(&mut r, a, b) { return r; }
            if b == 0.0 { self.fp_exc(&mut r, FPSCR_VXZDZ); } else if a.is_infinite() && b.is_infinite() { self.fp_exc(&mut r, FPSCR_VXIDI); }
            r.value = PPC_NAN;
        }
        r
    }

    pub fn ni_add(&mut self, a: f64, b: f64) -> FpResult { self.ni_add_sub(a, b, a + b) }
    pub fn ni_sub(&mut self, a: f64, b: f64) -> FpResult { self.ni_add_sub(a, b, a - b) }

    fn ni_add_sub(&mut self, a: f64, b: f64, v: f64) -> FpResult {
        let mut r = FpResult { value: v, exception: 0 };
        if r.value.is_nan() {
            if self.nan_operand(&mut r, a, b) { return r; }
            self.fp_exc(&mut r, FPSCR_VXISI);
            r.value = PPC_NAN;
            return r;
        }
        if a.is_infinite() || b.is_infinite() { self.clear_fi_fr(); }
        r
    }

    /// a * c +/- b, fused; `single` = the single-precision unit (frC to 25 bits and the
    /// double-rounding fix-up Dolphin does)
    pub fn ni_madd_msub(&mut self, a: f64, c: f64, b: f64, sub: bool, single: bool) -> FpResult {
        let mut r = FpResult { value: 0.0, exception: 0 };
        if !single {
            r.value = a.mul_add(c, if sub { -b } else { b });
        } else {
            let c_round = force_25bit(c);
            let b_sign = if sub { -b } else { b };
            r.value = a.mul_add(c_round, b_sign);
            let bits = r.value.to_bits();
            const D_MASK: u64 = 0x1FFF_FFFF;
            const EVEN_TIE: u64 = 0x1000_0000;
            if bits & D_MASK == EVEN_TIE {
                // the result sits on a tie for rounding to single: look at what was lost
                let a_prime = b_sign - r.value;
                let b_prime = r.value + a_prime;
                let delta_a = a.mul_add(c_round, a_prime);
                let delta_b = b_sign - b_prime;
                let error = delta_a + delta_b;
                if error != 0.0 {
                    r.value = if (error > 0.0) == (r.value > 0.0) { f64::from_bits(bits + 1) } else { f64::from_bits(bits - 1) };
                }
            }
        }
        if r.value.is_nan() {
            if is_snan(a) || is_snan(b) || is_snan(c) { self.fp_exc(&mut r, FPSCR_VXSNAN); }
            self.clear_fi_fr();
            if a.is_nan() { r.value = make_quiet(a); return r; }
            if b.is_nan() { r.value = make_quiet(b); return r; }
            if c.is_nan() { r.value = make_quiet(c); return r; }
            let f = if (a * c).is_nan() { FPSCR_VXIMZ } else { FPSCR_VXISI };
            self.fp_exc(&mut r, f);
            r.value = PPC_NAN;
            return r;
        }
        if a.is_infinite() || b.is_infinite() || c.is_infinite() { self.clear_fi_fr(); }
        r
    }

    fn fill(&mut self, d: usize, v: f32) {
        let b = (v as f64).to_bits();
        self.fpr[d].ps0 = b;
        self.fpr[d].ps1 = b;
    }

    /// opcode 59: single-precision arithmetic
    pub(super) fn fp_single(&mut self, i: Inst) {
        let (a, b, c) = (self.fpr[i.ra()].ps0f(), self.fpr[i.rb()].ps0f(), self.fpr[i.rc_reg()].ps0f());
        let d = i.rd();
        let x = i.subop5();
        match x {
            24 => {
                // fres
                self.fres_like(i, b, true);
            }
            18 => {
                let q = self.ni_div(a, b);
                let ok_z = self.fpscr & FPSCR_ZE == 0 || q.exception != FPSCR_ZX;
                let ok_v = self.fpscr & FPSCR_VE == 0 || q.no_invalid();
                if ok_z && ok_v {
                    let r = force_single(self.fpscr, q.value);
                    self.fill(d, r);
                    self.update_fprf_single(r);
                }
            }
            25 => {
                let p = self.ni_mul(a, force_25bit(c));
                if self.fpscr & FPSCR_VE == 0 || p.no_invalid() {
                    let r = force_single(self.fpscr, p.value);
                    self.fill(d, r);
                    self.clear_fi_fr();
                    self.update_fprf_single(r);
                }
            }
            20 | 21 => {
                let s = if x == 21 { self.ni_add(a, b) } else { self.ni_sub(a, b) };
                if self.fpscr & FPSCR_VE == 0 || s.no_invalid() {
                    let r = force_single(self.fpscr, s.value);
                    self.fill(d, r);
                    self.update_fprf_single(r);
                }
            }
            _ => {
                // 28 fmsubs, 29 fmadds, 30 fnmsubs, 31 fnmadds
                let sub = x == 28 || x == 30;
                let neg = x >= 30;
                let p = self.ni_madd_msub(a, c, b, sub, true);
                if self.fpscr & FPSCR_VE == 0 || p.no_invalid() {
                    let t = force_single(self.fpscr, p.value);
                    let r = if neg && !t.is_nan() { -t } else { t };
                    self.fill(d, r);
                    if x == 29 {
                        // (only fmadds sets FI here, as Dolphin)
                        if p.value != t as f64 { self.fpscr |= FPSCR_FI } else { self.fpscr &= !FPSCR_FI }
                        self.fpscr &= !FPSCR_FR;
                    }
                    self.update_fprf_single(r);
                }
            }
        }
        if i.rc() { self.update_cr1(); }
    }

    /// fres: the reciprocal estimate into both halves
    fn fres_like(&mut self, i: Inst, b: f64, _single: bool) {
        let d = i.rd();
        let compute = |s: &mut Gekko| {
            let r = approx_recip(b);
            s.fpr[d].ps0 = r.to_bits();
            s.fpr[d].ps1 = r.to_bits();
            s.update_fprf_single(r as f32);
        };
        if b == 0.0 {
            self.set_fp_exception(FPSCR_ZX);
            self.clear_fi_fr();
            if self.fpscr & FPSCR_ZE == 0 { compute(self); }
        } else if is_snan(b) {
            self.set_fp_exception(FPSCR_VXSNAN);
            self.clear_fi_fr();
            if self.fpscr & FPSCR_VE == 0 { compute(self); }
        } else {
            if b.is_nan() || b.is_infinite() { self.clear_fi_fr(); }
            compute(self);
        }
    }

    /// opcode 63, A-form: double-precision arithmetic (and fsel, frsqrte)
    pub(super) fn fp_double(&mut self, i: Inst) {
        let (a, b, c) = (self.fpr[i.ra()].ps0f(), self.fpr[i.rb()].ps0f(), self.fpr[i.rc_reg()].ps0f());
        let d = i.rd();
        let x = i.subop5();
        match x {
            23 => self.fpr[d].ps0 = if a >= -0.0 { c } else { b }.to_bits(),
            26 => {
                let compute = |s: &mut Gekko| {
                    let r = approx_rsqrt(b);
                    s.fpr[d].ps0 = r.to_bits();
                    s.update_fprf_double(r);
                };
                if b < 0.0 {
                    self.set_fp_exception(FPSCR_VXSQRT);
                    self.clear_fi_fr();
                    if self.fpscr & FPSCR_VE == 0 { compute(self); }
                } else if b == 0.0 {
                    self.set_fp_exception(FPSCR_ZX);
                    self.clear_fi_fr();
                    if self.fpscr & FPSCR_ZE == 0 { compute(self); }
                } else if is_snan(b) {
                    self.set_fp_exception(FPSCR_VXSNAN);
                    self.clear_fi_fr();
                    if self.fpscr & FPSCR_VE == 0 { compute(self); }
                } else {
                    if b.is_nan() || b.is_infinite() { self.clear_fi_fr(); }
                    compute(self);
                }
            }
            18 => {
                let q = self.ni_div(a, b);
                let ok_z = self.fpscr & FPSCR_ZE == 0 || q.exception != FPSCR_ZX;
                let ok_v = self.fpscr & FPSCR_VE == 0 || q.no_invalid();
                if ok_z && ok_v {
                    let r = force_double(self.fpscr, q.value);
                    self.fpr[d].ps0 = r.to_bits();
                    self.update_fprf_double(r);
                }
            }
            25 => {
                let p = self.ni_mul(a, c);
                if self.fpscr & FPSCR_VE == 0 || p.no_invalid() {
                    let r = force_double(self.fpscr, p.value);
                    self.fpr[d].ps0 = r.to_bits();
                    self.clear_fi_fr();
                    self.update_fprf_double(r);
                }
            }
            20 | 21 => {
                let s = if x == 21 { self.ni_add(a, b) } else { self.ni_sub(a, b) };
                if self.fpscr & FPSCR_VE == 0 || s.no_invalid() {
                    let r = force_double(self.fpscr, s.value);
                    self.fpr[d].ps0 = r.to_bits();
                    self.update_fprf_double(r);
                }
            }
            _ => {
                let sub = x == 28 || x == 30;
                let neg = x >= 30;
                let p = self.ni_madd_msub(a, c, b, sub, false);
                if self.fpscr & FPSCR_VE == 0 || p.no_invalid() {
                    let t = force_double(self.fpscr, p.value);
                    let r = if neg && !t.is_nan() { -t } else { t };
                    self.fpr[d].ps0 = r.to_bits();
                    self.update_fprf_double(r);
                }
            }
        }
        if i.rc() { self.update_cr1(); }
    }

    /// opcode 63, X-form: frsp, fctiw(z), fneg, fmr, fnabs, fabs
    pub(super) fn fp_misc(&mut self, i: Inst) {
        let d = i.rd();
        let bb = self.fpr[i.rb()].ps0;
        let b = f64::from_bits(bb);
        match i.subop10() {
            12 => {
                let rounded = force_single(self.fpscr, b);
                if b.is_nan() {
                    let snan = is_snan(b);
                    if snan { self.set_fp_exception(FPSCR_VXSNAN); }
                    if !snan || self.fpscr & FPSCR_VE == 0 {
                        self.fill(d, rounded);
                        self.update_fprf_single(rounded);
                    }
                    self.clear_fi_fr();
                } else {
                    self.set_fi(b != rounded as f64);
                    self.set_fr((rounded as f64).abs() > b.abs());
                    self.update_fprf_single(rounded);
                    self.fill(d, rounded);
                }
            }
            14 => self.fctiw(i, self.fpscr & 3),
            15 => self.fctiw(i, 1),
            40 => self.fpr[d].ps0 = bb ^ DOUBLE_SIGN,
            72 => self.fpr[d].ps0 = bb,
            136 => self.fpr[d].ps0 = bb | DOUBLE_SIGN,
            _ => self.fpr[d].ps0 = bb & !DOUBLE_SIGN, // 264 fabs
        }
        if i.rc() { self.update_cr1(); }
    }

    /// fctiw / fctiwz: `mode` 0 nearest, 1 toward zero, 2 +inf, 3 -inf
    fn fctiw(&mut self, i: Inst, mode: u32) {
        let b = self.fpr[i.rb()].ps0f();
        let rounded = match mode {
            0 => { let p = 4503599627370496.0f64.copysign(b); (b + p) - p }
            1 => b.trunc(),
            2 => b.ceil(),
            _ => b.floor(),
        };
        let mut exc = false;
        let value: u32;
        if b.is_nan() {
            if is_snan(b) { self.set_fp_exception(FPSCR_VXSNAN); }
            value = 0x8000_0000;
            self.set_fp_exception(FPSCR_VXCVI);
            exc = true;
        } else if rounded >= 2147483648.0 {
            value = 0x7FFF_FFFF;
            self.set_fp_exception(FPSCR_VXCVI);
            exc = true;
        } else if rounded < -2147483648.0 {
            value = 0x8000_0000;
            self.set_fp_exception(FPSCR_VXCVI);
            exc = true;
        } else {
            let s = rounded as i32;
            value = s as u32;
            let di = s as f64;
            if di == b {
                self.clear_fi_fr();
            } else {
                self.set_fi(true);
                self.set_fr(di.abs() > b.abs());
            }
        }
        if exc { self.clear_fi_fr(); }
        if !exc || self.fpscr & FPSCR_VE == 0 {
            let mut r = 0xFFF8_0000_0000_0000u64 | value as u64;
            if value == 0 && b.is_sign_negative() { r |= 0x1_0000_0000; }
            self.fpr[i.rd()].ps0 = r;
        }
    }

    /// fcmpu / fcmpo (and the ps compares through `float_compare`)
    pub(super) fn fcmp(&mut self, i: Inst) {
        let (a, b) = (self.fpr[i.ra()].ps0f(), self.fpr[i.rb()].ps0f());
        self.float_compare(i, a, b, i.subop10() == 32);
    }

    pub(super) fn float_compare(&mut self, i: Inst, a: f64, b: f64, ordered: bool) {
        let v = if a.is_nan() || b.is_nan() {
            if ordered {
                if is_snan(a) || is_snan(b) {
                    self.set_fp_exception(FPSCR_VXSNAN);
                    if self.fpscr & FPSCR_VE == 0 { self.set_fp_exception(FPSCR_VXVC); }
                } else {
                    self.set_fp_exception(FPSCR_VXVC);
                }
            } else if is_snan(a) || is_snan(b) {
                self.set_fp_exception(FPSCR_VXSNAN);
            }
            1
        } else if a < b {
            8
        } else if a > b {
            4
        } else {
            2
        };
        // FPCC replaced, C kept (Dolphin ORs the new FPCC into the old: a masking slip)
        self.fpscr = (self.fpscr & !FPCC_MASK) | v << FPRF_SHIFT;
        self.set_cr_field(i.crfd(), v);
    }
}
