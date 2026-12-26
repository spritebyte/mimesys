//! The JIT against the interpreter: random blocks run both ways from the same state.

use super::*;
use crate::common::cpu::gekko::{Fpr, HID2_LSQE, HID2_PSE, MSR_FE0, MSR_FP, SPR_GQR0, SPR_DAR, SPR_DSISR, SPR_HID2, SPR_SDR1, SPR_SRR0, SPR_SRR1, SPR_XER};

const RAM: usize = 32 << 20;

/// RAM at 0 (24 MB), hardware registers at 0C000000 (reads give a mix of the address and
/// the bus clock; accesses are logged), and nothing elsewhere (reads FF..).
struct TBus {
    ram: Vec<u8>,
    code: Vec<u8>,
    dirty: Vec<u32>,
    now: u64,
    log: Vec<(u32, u32, u64, bool)>,
    irq: bool,
}

impl TBus {
    fn new() -> Box<Self> { Box::new(TBus { ram: vec![0; RAM], code: vec![0; RAM >> CODE_SHIFT], dirty: Vec::new(), now: 0, log: Vec::new(), irq: false }) }
    fn io(a: u32) -> bool { a >> 24 == 0x0C }
    fn io_read(&mut self, a: u32) -> u32 {
        let v = (a.wrapping_mul(0x9E37_79B9) ^ self.now as u32).rotate_left(7);
        self.log.push((a, v, self.now, false));
        v
    }
    fn mark(&mut self, a: u32, n: u32) {
        for b in [a, a + n - 1] {
            let l = b >> CODE_SHIFT;
            if (l as usize) < self.code.len() && self.code[l as usize] != 0 { self.dirty.push(l); }
        }
    }
}

impl GekkoBus for TBus {
    fn read8(&mut self, a: u32) -> u8 {
        if (a as usize) < RAM_SIZE as usize { self.ram[a as usize] } else if Self::io(a) { (self.io_read(a & !3) >> (24 - 8 * (a & 3))) as u8 } else { 0xFF }
    }
    fn read16(&mut self, a: u32) -> u16 {
        if Self::io(a) { return (self.io_read(a) >> 16) as u16; }
        (self.read8(a) as u16) << 8 | self.read8(a.wrapping_add(1)) as u16
    }
    fn read32(&mut self, a: u32) -> u32 {
        if Self::io(a) { return self.io_read(a); }
        (self.read16(a) as u32) << 16 | self.read16(a.wrapping_add(2)) as u32
    }
    fn write8(&mut self, a: u32, v: u8) {
        if (a as usize) < RAM_SIZE as usize { self.mark(a, 1); self.ram[a as usize] = v; } else if Self::io(a) { self.log.push((a, v as u32, self.now, true)); }
    }
    fn write16(&mut self, a: u32, v: u16) {
        if Self::io(a) { return self.log.push((a, v as u32, self.now, true)); }
        self.write8(a, (v >> 8) as u8);
        self.write8(a.wrapping_add(1), v as u8);
    }
    fn write32(&mut self, a: u32, v: u32) {
        if Self::io(a) { return self.log.push((a, v, self.now, true)); }
        self.write16(a, (v >> 16) as u16);
        self.write16(a.wrapping_add(2), v as u16);
    }
    fn external_interrupt(&self) -> bool { self.irq }
}

impl GekkoJitBus for TBus {
    fn jit_mem(&mut self) -> Option<JitMem> { Some(JitMem { ram: self.ram.as_mut_ptr(), code: self.code.as_ptr() }) }
    fn set_now(&mut self, now: u64) { self.now = now; }
    fn jit_code(&mut self, line: u32) { self.code[line as usize] = 1; }
    fn jit_uncode(&mut self, line: u32) { self.code[line as usize] = 0; }
    fn jit_dirty(&mut self, out: &mut Vec<u32>) { out.append(&mut self.dirty); }
    fn jit_any_dirty(&self) -> bool { !self.dirty.is_empty() }
}

struct Xs(u32);
impl Xs {
    fn n(&mut self) -> u32 { let mut x = self.0; x ^= x << 13; x ^= x >> 17; x ^= x << 5; self.0 = x; x }
    fn below(&mut self, n: u32) -> u32 { self.n() % n }
    fn pick<T: Copy>(&mut self, v: &[T]) -> T { v[self.below(v.len() as u32) as usize] }
}

const CODE: u32 = 0x8000_3100;
// pointer registers: r28 RAM, r29 the end of RAM, r30 hardware registers, r31 RAM with a
// line marked as code; r26 / r27 small offsets
const P_RAM: u32 = 0x8010_0000;
const P_END: u32 = 0x817F_FFF0;
const P_IO: u32 = 0xCC00_6000;
const P_CODE: u32 = 0x8020_0000;

fn reg(x: &mut Xs) -> u32 { x.below(26) }
fn ptr(x: &mut Xs) -> u32 { 26 + x.below(6) }

/// A random instruction that doesn't end a block (unless `end`)
fn random_inst(x: &mut Xs) -> u32 {
    let (d, a, b) = (reg(x), reg(x), reg(x));
    let rc = x.below(2);
    let simm = x.n() & 0xFFFF;
    let xo = |sub: u32, d: u32, a: u32, b: u32, rc: u32| 31 << 26 | d << 21 | a << 16 | b << 11 | sub << 1 | rc;
    let f = |x: &mut Xs| x.below(32);
    match x.below(46) {
        0 => x.pick(&[7u32, 8, 12, 13, 14, 15]) << 26 | d << 21 | a << 16 | simm,
        1 => x.pick(&[10u32, 11]) << 26 | x.below(8) << 23 | a << 16 | simm,
        2 => xo(x.pick(&[0, 32]), x.below(8) << 2, a, b, 0),
        3 => x.pick(&[20u32, 21]) << 26 | d << 21 | a << 16 | x.below(32) << 11 | x.below(32) << 6 | x.below(32) << 1 | rc,
        4 => 23 << 26 | d << 21 | a << 16 | b << 11 | x.below(32) << 6 | x.below(32) << 1 | rc,
        5 => (24 + x.below(6)) << 26 | d << 21 | a << 16 | simm,
        6 | 7 => xo(x.pick(&[8, 10, 40, 104, 136, 138, 200, 202, 232, 234, 266, 235, 75, 11]), d, a, b, rc),
        8 | 9 => xo(x.pick(&[28, 60, 124, 284, 316, 412, 444, 476, 26, 922, 954, 24, 536, 792, 824]), d, a, b, rc),
        10 => xo(x.pick(&[19, 144]), d, a, b, 0) | (x.below(256)) << 12,
        11 => 19 << 26 | x.below(32) << 21 | x.below(32) << 16 | x.below(32) << 11 | x.pick(&[0u32, 33, 129, 193, 225, 257, 289, 417, 449]) << 1,
        12 => 19 << 26 | x.below(8) << 23 | x.below(8) << 18,
        // mfspr / mtspr LR, CTR, XER
        13 if x.below(2) == 0 => {
            // the system registers that only hold a value, and mfmsr
            let spr = x.pick(&[26u32, 27, 18, 19, 272, 273, 275, 912, 913, 916, 919]);
            if x.below(5) == 0 { xo(83, d, 0, 0, 0) } else { xo(x.pick(&[339, 467]), d, spr & 31, spr >> 5, 0) }
        }
        13 => xo(x.pick(&[339, 467]), d, x.pick(&[8, 9, 1]), 0, 0),
        // D-form loads / stores off a pointer register
        14..=17 => {
            let op = x.pick(&[32u32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 42, 43, 44, 45]);
            let off = x.pick(&[0u32, 2, 4, 6, 7, 13, 0xFFFC, 0x1F, 0x20, 0x3E]);
            op << 26 | d << 21 | ptr(x) << 16 | off
        }
        18 | 19 => {
            let sub = x.pick(&[23u32, 55, 87, 119, 279, 311, 343, 375, 151, 183, 215, 247, 407, 439, 534, 662, 790, 918]);
            let rb = 26 + x.below(2);
            xo(sub, d, ptr(x), rb, 0)
        }
        // through the interpreter: divides, OE forms, mftb, FP, a trap, lmw / stmw, nops
        20 => xo(x.pick(&[491, 459, 778, 616, 747, 1003, 371]), d, a, b, rc),
        21 => 63 << 26 | x.below(32) << 21 | x.below(32) << 16 | x.below(32) << 11 | x.pick(&[21u32, 20, 25 << 0]) << 1,
        22 => x.pick(&[48u32, 50, 52, 54]) << 26 | x.below(32) << 21 | (28 + x.below(2) * 3) << 16 | x.pick(&[0u32, 8, 0x10]),
        23 => 3 << 26 | x.below(32) << 21 | a << 16 | simm,
        24 => x.pick(&[46u32, 47]) << 26 | (26 + x.below(6)) << 21 | 28 << 16 | x.pick(&[0u32, 8]),
        25 => xo(x.pick(&[598, 854, 278, 86]), 0, a, b, 0),
        26 => 4 << 26 | x.below(32) << 21 | x.below(32) << 16 | x.below(32) << 11 | 21 << 1,
        27 => xo(x.pick(&[339, 467]), d, 1, 0, 0),
        // mftb (TBL / TBU) and mfspr DEC: they read the time
        28 => { let spr = x.pick(&[268u32, 269, 22]); 31 << 26 | d << 21 | ((spr & 31) << 5 | spr >> 5) << 11 | if spr == 22 { 339 } else { 371 } << 1 }
        // floating point: A-form arithmetic (59 / 63)
        31..=33 => {
            let op = x.pick(&[59u32, 63]);
            let sub = if op == 59 { x.pick(&[18u32, 20, 21, 24, 25, 28, 29, 30, 31, 21, 25, 29]) } else { x.pick(&[18u32, 20, 21, 23, 25, 26, 28, 29, 30, 31, 21, 25, 29]) };
            op << 26 | f(x) << 21 | f(x) << 16 | f(x) << 11 | f(x) << 6 | sub << 1 | x.below(4).min(1) & x.below(2)
        }
        // 63 X-form: compares, frsp, fctiw(z), moves, FPSCR
        34 | 35 => {
            let sub = x.pick(&[0u32, 32, 12, 14, 15, 40, 72, 136, 264, 38, 64, 70, 134, 583, 711, 12, 15, 14]);
            let dfield = if matches!(sub, 0 | 32 | 64) { x.below(8) << 2 } else { f(x) };
            let mtfsf = if sub == 711 { x.below(256) << 17 } else { 0 };
            63 << 26 | dfield << 21 | f(x) << 16 | f(x) << 11 | mtfsf | sub << 1 | x.below(2) * (x.below(3) / 2)
        }
        // paired singles: arithmetic, then moves / merges / compares / selects
        36..=38 => {
            let sub = x.pick(&[10u32, 11, 12, 13, 14, 15, 18, 20, 21, 23, 24, 25, 26, 28, 29, 30, 31, 21, 25, 29, 14]);
            4 << 26 | f(x) << 21 | f(x) << 16 | f(x) << 11 | f(x) << 6 | sub << 1 | x.below(4).min(1) & x.below(2)
        }
        39 => {
            let sub = x.pick(&[0u32, 32, 64, 96, 40, 72, 136, 264, 528, 560, 592, 624]);
            let dfield = if sub < 100 { x.below(8) << 2 } else { f(x) };
            4 << 26 | dfield << 21 | f(x) << 16 | f(x) << 11 | sub << 1 | x.below(4).min(1) & x.below(2)
        }
        // FP loads / stores, D-form (some unaligned) and X-form
        40 | 41 => {
            let op = x.pick(&[48u32, 49, 50, 51, 52, 53, 54, 55]);
            let off = x.pick(&[0u32, 4, 8, 0x10, 0xFFF8, 0x1C, 0x20, 2, 0x3C]);
            op << 26 | f(x) << 21 | ptr(x) << 16 | off
        }
        42 => {
            let sub = x.pick(&[535u32, 567, 599, 631, 663, 695, 727, 759, 983]);
            xo(sub, f(x), ptr(x), 26 + x.below(2), 0)
        }
        // quantised loads / stores
        43 | 44 => {
            let op = x.pick(&[56u32, 57, 60, 61]);
            let off = x.pick(&[0u32, 2, 4, 8, 0x10, 0xFF8, 0x1F]);
            op << 26 | f(x) << 21 | ptr(x) << 16 | x.below(2) << 15 | x.below(8) << 12 | off
        }
        45 => {
            let sub = x.pick(&[6u32, 7, 38, 39]);
            4 << 26 | f(x) << 21 | ptr(x) << 16 | (26 + x.below(2)) << 11 | x.below(2) << 10 | x.below(8) << 7 | sub << 1
        }
        _ => x.n(), // anything at all (illegal ones are the interpreter's)
    }
}

/// FP values worth trying: specials, denormals (double and single), integers' edges,
/// ties, and random singles / doubles
fn fp_value(x: &mut Xs) -> u64 {
    let any = (x.n() as u64) << 32 | x.n() as u64;
    match x.below(12) {
        0 => any,
        1 => x.pick(&[0u64, SIGN64, 0x7FF0_0000_0000_0000, 0xFFF0_0000_0000_0000, 0x7FF8_0000_0000_0000, 0x7FF0_0000_0000_0001, 0xFFF4_0000_1234_0000]),
        2 => x.pick(&[1e-310f64, -3e-320, 1e-40, -1.17e-38, 1.4e-45, f32::MAX as f64, -3.5e38, 1e300]).to_bits(),
        3 => x.pick(&[2147483647.5f64, 2147483648.0, -2147483648.4, -2147483649.0, 0.5, 2.5, -0.5, -1.5, 3.0, 1e9]).to_bits(),
        4 => (any & !0x1FFF_FFFF) | 0x1000_0000,
        5 | 6 => ((f32::from_bits(x.n()) as f64).to_bits()),
        // singles of similar size: their fused sums often sit on a rounding tie
        7 | 8 => ((f32::from_bits(0x3F80_0000 | x.n() & 0x80FF_FFFF) as f64).to_bits()),
        _ => {
            // a moderate double: exponent near 1023
            let e = 1023 - 40 + x.below(80) as u64;
            (any & (SIGN64 | 0x000F_FFFF_FFFF_FFFF)) | e << 52
        }
    }
}
const SIGN64: u64 = 0x8000_0000_0000_0000;

/// A random block end: a branch, or an instruction that ends blocks
fn random_end(x: &mut Xs) -> u32 {
    let lk = x.below(2);
    let any = x.below(32);
    let bo = x.pick(&[20u32, 4, 12, 16, 18, 0, 2, 8, 10, any]);
    let bi = x.below(32);
    match x.below(11) {
        0 => 18 << 26 | (x.n() & 0x03FF_FFFC) | x.below(2) << 1 | lk,
        1..=3 => 16 << 26 | bo << 21 | bi << 16 | (x.n() & 0xFFFC) | x.below(2) << 1 | lk,
        4 | 5 => 19 << 26 | bo << 21 | bi << 16 | 16 << 1 | lk,
        6 => 19 << 26 | bo << 21 | bi << 16 | 528 << 1 | lk,
        7 => 19 << 26 | 150 << 1,
        8 => 31 << 26 | 26 << 16 | 28 << 11 | 982 << 1,
        _ => x.pick(&[0x4400_0002u32, 0x7C00_0124 | 3 << 21, 0x7C00_0124 | 25 << 21, 0x7C00_0124 | 25 << 21]), // sc, mtmsr r3, mtmsr r25 (setup)
    }
}

fn setup(cpu: &mut Gekko, x: &mut Xs, translate: u32) {
    *cpu = Gekko::new();
    cpu.msr = MSR_FP | 0x1000 | 0x30 | 2; // FP ME IR DR RI, as games run
    if translate == 1 { cpu.msr &= !0x10; } // data translation off
    cpu.spr[528] = 0x8000_1FFF; cpu.spr[529] = 0x0000_0002;
    cpu.spr[536] = 0x8000_1FFF; cpu.spr[537] = if translate == 2 { 0x1000_0002 } else { 0x0000_0002 };
    cpu.spr[538] = 0xC000_1FFF; cpu.spr[539] = 0x0000_002A;
    cpu.spr[SPR_HID2] = match x.below(12) { 0 => 0, 1 => HID2_PSE, _ => HID2_PSE | HID2_LSQE };
    // FP exceptions on now and then (FP arithmetic then goes to the interpreter); FP off
    // rarely
    if x.below(10) == 0 { cpu.msr |= MSR_FE0; }
    if x.below(30) == 0 { cpu.msr &= !MSR_FP; }
    cpu.fpscr = match x.below(6) { 0 => x.n() & 0xFFFF_F7FF, 1 => 4, 2 => 0x0200_0000 | x.below(4), 3 => x.below(4), _ => 0 };
    for g in 0..8 {
        cpu.spr[SPR_GQR0 + g] = match x.below(6) {
            0 => 0,
            1 => x.n(),
            _ => (x.pick(&[0u32, 4, 5, 6, 7, 4, 7, 2]) | x.below(64) << 8) << 16 | x.pick(&[0u32, 4, 5, 6, 7, 6, 3]) | x.below(64) << 8,
        };
    }
    cpu.spr[SPR_SDR1] = 0;
    cpu.rebuild_bats();
    for r in 0..26 {
        cpu.gpr[r] = match x.below(4) { 0 => x.below(64), 1 => x.n() | 0x8000_0000, 2 => 0x8000_0000 + x.below(0x10_0000), _ => x.n() };
    }
    let base = if translate == 1 { 0 } else { 0x8000_0000 };
    // what a game's OSDisableInterrupts / OSRestoreInterrupts writes, or a little more
    if x.below(16) == 0 { cpu.msr |= MSR_PR; }
    if x.below(2) == 0 { cpu.msr |= MSR_EE; }
    cpu.gpr[25] = cpu.msr ^ x.pick(&[MSR_EE, MSR_EE, MSR_EE | MSR_RI, 0, MSR_FP, MSR_FE0]);
    cpu.gpr[26] = x.below(64);
    cpu.gpr[27] = x.below(16) * 4;
    cpu.gpr[28] = P_RAM - 0x8000_0000 + base + x.below(0x400);
    cpu.gpr[29] = P_END - 0x8000_0000 + base + x.below(16);
    cpu.gpr[30] = if translate == 1 { 0x0C00_6000 } else { P_IO } + 4 * x.below(16);
    cpu.gpr[31] = P_CODE - 0x8000_0000 + base + x.below(64);
    for f in cpu.fpr.iter_mut() { *f = Fpr { ps0: fp_value(x), ps1: fp_value(x) }; }
    cpu.cr = x.n();
    cpu.set_xer(x.n() & 0xE000_FF7F);
    cpu.spr[SPR_LR] = 0x8000_0000 | x.n() & 0x00FF_FFFF;
    cpu.spr[SPR_CTR] = if x.below(2) == 0 { x.below(3) } else { x.n() };
    cpu.pc = CODE;
    cpu.cycles = 1000 + x.below(1000) as u64;
}

fn same(a: &Gekko, b: &Gekko) -> Result<(), String> {
    macro_rules! eq { ($f:ident) => { if a.$f != b.$f { return Err(format!("{}: interp {:X?} jit {:X?}", stringify!($f), a.$f, b.$f)); } } }
    eq!(fpscr); eq!(gpr); eq!(cr); eq!(xer_ca); eq!(xer_so_ov); eq!(xer_stringctrl); eq!(fpscr); eq!(msr); eq!(sr); eq!(pc); eq!(exceptions);
    eq!(reserve); eq!(reserve_address); eq!(cycles);
    if a.fpr != b.fpr { return Err("fpr".into()); }
    for n in 0..1024 { if a.spr[n] != b.spr[n] { return Err(format!("spr {n}: interp {:08X} jit {:08X}", a.spr[n], b.spr[n])); } }
    Ok(())
}

fn regions() -> [(usize, usize); 4] {
    [(0x10_0000, 0x1_0000), (0x17F_F000, 0x1000), (0x20_0000, 0x1000), (0x3000, 0x1000)]
}

/// One case: the block at CODE, its state from `seed`. Returns the instructions run.
fn case(seed: u32, translate: u32, jit: &mut Jit, jbus: &mut TBus, ibus: &mut TBus) -> Result<usize, String> {
    case_with(seed, translate, jit, jbus, ibus, None)
}

fn case_with(seed: u32, translate: u32, jit: &mut Jit, jbus: &mut TBus, ibus: &mut TBus, keep: Option<&[usize]>) -> Result<usize, String> {
    let mut x = Xs(seed.wrapping_mul(2654435761) | 1);
    let n = 1 + x.below(24) as usize;
    let mut code: Vec<u32> = (0..n).map(|_| random_inst(&mut x)).collect();
    code.push(random_end(&mut x));
    if let Some(k) = keep { for (j, w) in code.iter_mut().enumerate() { if !k.contains(&j) && j + 1 < n + 1 { *w = 0x6000_0000; } } }
    // the same RAM contents in both, written through the bus (a line marked as code is
    // reported, as a game writing its next code)
    for (k, &(o, len)) in regions().iter().enumerate() {
        for i in (0..len).step_by(4) {
            let v = if x.below(3) == 0 {
                let d = fp_value(&mut x);
                if x.below(2) == 0 { (d >> 32) as u32 } else { (f64::from_bits(d) as f32).to_bits() }
            } else { x.n() ^ k as u32 };
            jbus.write32((o + i) as u32, v);
            ibus.ram[o + i..o + i + 4].copy_from_slice(&v.to_be_bytes());
        }
    }
    for (k, &w) in code.iter().enumerate() {
        let a = CODE - 0x8000_0000 + 4 * k as u32;
        jbus.write32(a, w);
        ibus.ram[a as usize..a as usize + 4].copy_from_slice(&w.to_be_bytes());
    }
    // a line marked as code under r31 (stores there take the helper)
    jbus.code[(P_CODE as usize - 0x8000_0000) >> CODE_SHIFT] = 1;
    jbus.code[((P_CODE as usize - 0x8000_0000) >> CODE_SHIFT) + 1] = 1;
    let mut a = Gekko::new();
    setup(&mut a, &mut x, translate);
    let mut b = a.clone();
    jbus.log.clear();
    ibus.log.clear();
    let end = jit.run(&mut b, jbus, u64::MAX);
    if b.cycles == a.cycles { return Err("the JIT ran nothing".into()); }
    let mut steps = 0;
    loop {
        let at = a.pc;
        ibus.set_now(a.cycles);
        a.step(ibus);
        steps += 1;
        // (the block's path has no instruction twice: it ends where the JIT left)
        if at == end || steps > 400 { break; }
    }
    same(&a, &b).map_err(|e| format!("{e}\n  code {code:08X?}"))?;
    for (o, len) in regions() {
        if jbus.ram[o..o + len] != ibus.ram[o..o + len] {
            let k = (0..len).find(|&k| jbus.ram[o + k] != ibus.ram[o + k]).unwrap();
            return Err(format!("RAM {:08X}: interp {:02X} jit {:02X}\n  code {code:08X?}", o + k, ibus.ram[o + k], jbus.ram[o + k]));
        }
    }
    if jbus.log != ibus.log { return Err(format!("hardware accesses: interp {:X?} jit {:X?}\n  code {code:08X?}", ibus.log, jbus.log)); }
    Ok(steps)
}

#[test]
fn jit_matches_the_interpreter() {
    let mut jit = Jit::single();
    jit.hot = 1;
    let (mut jbus, mut ibus) = (TBus::new(), TBus::new());
    let mut insns = 0;
    let before = jit.optimized;
    let cases = std::env::var("JIT_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(if cfg!(debug_assertions) { 1500 } else { 6000 });
    for seed in 0..cases {
        // (every other case optimised at once: both translations checked)
        jit.opt_runs = if seed & 2 == 0 { 1 } else { u32::MAX };
        match case(seed, seed % 3, &mut jit, &mut jbus, &mut ibus) {
            Ok(n) => insns += n,
            Err(e) => panic!("seed {seed} (translation mode {}): {e}", seed % 3),
        }
    }
    // every case rewrote the code: each block was dropped and translated again
    assert!(jit.evicted as usize >= cases as usize - 1, "evicted {}", jit.evicted);
    assert!(insns > cases as usize * 3, "{insns} instructions");
    assert!(jit.optimized - before > cases as u64 / 3, "optimised {}", jit.optimized);
}

#[test]
#[ignore]
fn one_case() {
    let seed: u32 = std::env::var("SEED").unwrap().parse().unwrap();
    let keep: Option<Vec<usize>> = std::env::var("KEEP").ok().map(|k| k.split(',').map(|v| v.parse().unwrap()).collect());
    let mut jit = Jit::single();
    jit.hot = 1;
    let (mut jbus, mut ibus) = (TBus::new(), TBus::new());
    case_with(seed, seed % 3, &mut jit, &mut jbus, &mut ibus, keep.as_deref()).unwrap();
}

#[test]
fn a_block_runs_only_after_it_is_hot_and_leaves_at_the_branch() {
    let mut jit = Jit::single();
    let mut bus = TBus::new();
    // addi r3,r3,1 ; cmpwi r3,100 ; blt -8 ; (then) li r4,7 ; blr
    let code = [0x3863_0001u32, 0x2C03_0064, 0x4180_FFF8, 0x3880_0007, 0x4E80_0020];
    for (k, &w) in code.iter().enumerate() { bus.write32(0x3100 + 4 * k as u32, w); }
    let mut cpu = Gekko::new();
    cpu.msr = 0x2032;
    cpu.spr[528] = 0x8000_1FFF; cpu.spr[529] = 2; cpu.spr[536] = 0x8000_1FFF; cpu.spr[537] = 2;
    cpu.rebuild_bats();
    cpu.pc = CODE;
    cpu.spr[SPR_LR] = 0x8000_5000;
    let mut runs = 0;
    while cpu.pc != 0x8000_5000 {
        let end = jit.run(&mut cpu, &mut *bus, u64::MAX);
        runs += 1;
        // each run of the loop leaves at its branch; then li ; blr
        assert_eq!(end, if cpu.pc == 0x8000_5000 { CODE + 16 } else { CODE + 8 }, "run {runs}");
    }
    assert_eq!((cpu.gpr[3], cpu.gpr[4]), (100, 7));
    assert_eq!(runs, 101);
    assert_eq!(jit.compiled, 1);
    assert_eq!(jit.runs, 100 - (HOT as u64 - 1), "interpreted until hot");
    assert_eq!(cpu.cycles, 302);
}

#[test]
fn writing_over_code_drops_its_block() {
    let mut jit = Jit::single();
    jit.hot = 1;
    let mut bus = TBus::new();
    let mut cpu = Gekko::new();
    cpu.msr = 0x2032;
    cpu.spr[528] = 0x8000_1FFF; cpu.spr[529] = 2; cpu.spr[536] = 0x8000_1FFF; cpu.spr[537] = 2;
    cpu.rebuild_bats();
    let run = |cpu: &mut Gekko, jit: &mut Jit, bus: &mut TBus| { cpu.pc = CODE; jit.run(cpu, bus, u64::MAX); cpu.gpr[3] };
    // li r3,1 ; blr
    bus.write32(0x3100, 0x3860_0001);
    bus.write32(0x3104, 0x4E80_0020);
    assert_eq!(run(&mut cpu, &mut jit, &mut bus), 1);
    assert_eq!(bus.code[0x3100 >> CODE_SHIFT], 1, "its line is marked");
    // a store by translated code: stw r5,0(r6) to the li
    cpu.gpr[5] = 0x3860_0002;
    cpu.gpr[6] = CODE;
    bus.write32(0x4000, 0x90A6_0000);
    bus.write32(0x4004, 0x4E80_0020);
    cpu.pc = 0x8000_4000;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!(run(&mut cpu, &mut jit, &mut bus), 2, "the stored instruction runs");
    // DMA-style (the bus reports the line) and icbi drop it too
    bus.ram[0x3100..0x3104].copy_from_slice(&0x3860_0003u32.to_be_bytes());
    assert_eq!(run(&mut cpu, &mut jit, &mut bus), 2, "not reported: the old block");
    // icbi r0,r6 ; blr
    bus.write32(0x4100, 0x7C00_37AC);
    bus.write32(0x4104, 0x4E80_0020);
    cpu.pc = 0x8000_4100;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!(run(&mut cpu, &mut jit, &mut bus), 3, "after icbi");
    assert!(jit.evicted >= 2);
}

#[test]
fn a_faulting_load_leaves_with_the_registers_before_it() {
    let mut jit = Jit::single();
    jit.hot = 1;
    let mut bus = TBus::new();
    let mut cpu = Gekko::new();
    cpu.msr = 0x2032;
    cpu.spr[528] = 0x8000_1FFF; cpu.spr[529] = 2; cpu.spr[536] = 0x8000_1FFF; cpu.spr[537] = 2;
    cpu.rebuild_bats();
    // SDR1 0: the page table at 0, empty: 40000000 has no translation
    // li r3,5 ; lwzu r4,0(r5) ; li r3,6 ; blr
    for (k, w) in [0x3860_0005u32, 0x8485_0000, 0x3860_0006, 0x4E80_0020].iter().enumerate() { bus.write32(0x3100 + 4 * k as u32, *w); }
    cpu.gpr[5] = 0x4000_0000;
    cpu.gpr[4] = 0x1234;
    cpu.pc = CODE;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!(cpu.gpr[3], 5, "the instruction before ran");
    assert_eq!((cpu.gpr[4], cpu.gpr[5]), (0x1234, 0x4000_0000), "the load wrote nothing");
    assert_eq!(cpu.pc, 0x300, "DSI");
    assert_eq!(cpu.spr[SPR_SRR0], CODE + 4);
    assert_eq!(cpu.spr[SPR_DAR], 0x4000_0000);
    assert_ne!(cpu.spr[SPR_DSISR], 0);
    assert_eq!(cpu.cycles, 2);
    let _ = (SPR_SRR1, SPR_XER);
}

#[test]
fn a_change_of_translation_flushes_the_blocks() {
    let mut jit = Jit::single();
    jit.hot = 1;
    let mut bus = TBus::new();
    let mut cpu = Gekko::new();
    cpu.msr = 0x2032;
    cpu.spr[528] = 0x8000_1FFF; cpu.spr[529] = 2; cpu.spr[536] = 0x8000_1FFF; cpu.spr[537] = 2;
    cpu.rebuild_bats();
    bus.write32(0x3100, 0x4E80_0020);
    cpu.pc = CODE;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    let f = jit.flushes;
    assert_eq!(jit.len(), 1);
    // mtspr DBAT1L, r3 (through the interpreter: the BATs change)
    cpu.gpr[3] = 0x1000_0002;
    let spr = 539u32;
    bus.write32(0x3200, 31 << 26 | 3 << 21 | ((spr & 31) << 5 | spr >> 5) << 11 | 467 << 1);
    cpu.pc = 0x8000_3200;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    cpu.pc = CODE;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert!(jit.flushes > f, "flushed");
    assert_eq!(jit.len(), 1, "only the block translated since");
}

fn gc_cpu() -> Gekko {
    let mut cpu = Gekko::new();
    cpu.msr = 0x2032;
    cpu.spr[528] = 0x8000_1FFF; cpu.spr[529] = 2; cpu.spr[536] = 0x8000_1FFF; cpu.spr[537] = 2;
    cpu.rebuild_bats();
    cpu
}

#[test]
fn a_store_reaching_into_a_code_line_with_its_last_bytes_drops_the_block() {
    let mut jit = Jit::single();
    jit.hot = 1;
    let mut bus = TBus::new();
    let mut cpu = gc_cpu();
    // the code: li r3,1 ; blr at 0x3100 (its line starts there)
    bus.write32(0x3100, 0x3860_0001);
    bus.write32(0x3104, 0x4E80_0020);
    cpu.pc = CODE;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!(cpu.gpr[3], 1);
    // stw r5,-2(r6): bytes 30FE..3101, the last two in the code's line
    cpu.gpr[5] = 0x0000_3860;
    cpu.gpr[6] = CODE;
    bus.write32(0x4000, 0x90A6_FFFE);
    bus.write32(0x4004, 0x4E80_0020);
    cpu.pc = 0x8000_4000;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!(bus.ram[0x3100..0x3102], [0x38, 0x60]);
    // the instruction is still li r3,1 (0x3860_0001), but its block was dropped
    let before = jit.evicted;
    cpu.pc = CODE;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!(jit.evicted, before + 1);
}

#[test]
fn interrupts_are_taken_between_blocks() {
    let mut jit = Jit::single();
    jit.hot = 1;
    let mut bus = TBus::new();
    let mut cpu = gc_cpu();
    cpu.msr |= crate::common::cpu::gekko::MSR_EE;
    // addi r3,r3,1 ; b -4
    bus.write32(0x3100, 0x3863_0001);
    bus.write32(0x3104, 0x4BFF_FFFC);
    cpu.pc = CODE;
    for _ in 0..3 { jit.run(&mut cpu, &mut *bus, u64::MAX); }
    assert_eq!(cpu.gpr[3], 3);
    bus.irq = true;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!(cpu.pc, 0x500, "external interrupt");
    assert_eq!(cpu.spr[SPR_SRR0], CODE);
    assert_eq!(cpu.gpr[3], 3, "nothing else ran");
}

#[test]
fn sdr1_segment_registers_and_tlbie_flush_the_blocks() {
    let mtspr = |rs: u32, spr: u32| 31 << 26 | rs << 21 | ((spr & 31) << 5 | spr >> 5) << 11 | 467 << 1;
    // mtspr SDR1, r3 ; mtsr 5, r3 ; tlbie r3
    for (k, inst) in [mtspr(3, 25), 31 << 26 | 3 << 21 | 5 << 16 | 210 << 1, 31 << 26 | 3 << 11 | 306 << 1].into_iter().enumerate() {
        let mut jit = Jit::single();
        jit.hot = 1;
        let mut bus = TBus::new();
        let mut cpu = gc_cpu();
        bus.write32(0x3100, 0x4E80_0020);
        cpu.pc = CODE;
        jit.run(&mut cpu, &mut *bus, u64::MAX);
        let f = jit.flushes;
        bus.write32(0x3200, inst);
        cpu.pc = 0x8000_3200;
        jit.run(&mut cpu, &mut *bus, u64::MAX);
        cpu.pc = CODE;
        jit.run(&mut cpu, &mut *bus, u64::MAX);
        assert!(jit.flushes > f, "instruction {k} flushed");
    }
}


/// A GC CPU with paired singles on, and a JIT that optimises at once (FP inline)
fn fp_setup() -> (Jit, Box<TBus>, Gekko) {
    let mut jit = Jit::single();
    jit.hot = 1;
    jit.opt_runs = 1;
    let bus = TBus::new();
    let mut cpu = gc_cpu();
    cpu.spr[SPR_HID2] = HID2_PSE | HID2_LSQE;
    (jit, bus, cpu)
}

fn write_code(bus: &mut TBus, at: u32, code: &[u32]) {
    for (k, &w) in code.iter().enumerate() { bus.write32(at + 4 * k as u32, w); }
}

#[test]
fn a_quantised_load_follows_a_gqr_changed_after_translation() {
    let (mut jit, mut bus, mut cpu) = fp_setup();
    // psq_l f1,0(r3),0,2 ; blr
    write_code(&mut bus, 0x3100, &[56 << 26 | 1 << 21 | 3 << 16 | 2 << 12, 0x4E80_0020]);
    bus.write32(0x4000, 0x3F80_0000); // 1.0f
    bus.write32(0x4004, 0x4000_0000); // 2.0f
    cpu.gpr[3] = 0x8000_4000;
    let run = |jit: &mut Jit, bus: &mut TBus, cpu: &mut Gekko| { cpu.pc = CODE; jit.run(cpu, bus, u64::MAX); (cpu.fpr[1].ps0f(), cpu.fpr[1].ps1f()) };
    // (quick translation first: FP by the interpreter there)
    jit.opt_runs = 2;
    assert_eq!(run(&mut jit, &mut bus, &mut cpu), (1.0, 2.0), "floats");
    assert_eq!((jit.compiled, jit.optimized, jit.fp_inline), (1, 0, 0), "quick: no inline FP");
    assert_eq!(run(&mut jit, &mut bus, &mut cpu), (1.0, 2.0), "floats");
    assert_eq!((jit.optimized, jit.fp_inline), (1, 1), "optimised: inline");
    assert!(jit.optimized >= 1);
    // GQR2 now: loads as s16, scale 2^-1
    cpu.spr[SPR_GQR0 + 2] = (7 | 1 << 8) << 16;
    assert_eq!(run(&mut jit, &mut bus, &mut cpu), (0x3F80 as f64 / 2.0, 0.0), "s16 halves");
}

#[test]
fn blocks_are_kept_apart_by_msr_fp_bits_and_hid2() {
    let (mut jit, mut bus, mut cpu) = fp_setup();
    // ps_add f1,f2,f3 ; blr
    write_code(&mut bus, 0x3100, &[4 << 26 | 1 << 21 | 2 << 16 | 3 << 11 | 21 << 1, 0x4E80_0020]);
    cpu.fpr[2] = Fpr { ps0: 1.5f64.to_bits(), ps1: 2.0f64.to_bits() };
    cpu.fpr[3] = Fpr { ps0: 0.25f64.to_bits(), ps1: 1.0f64.to_bits() };
    cpu.pc = CODE;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!((cpu.fpr[1].ps0f(), cpu.fpr[1].ps1f()), (1.75, 3.0));
    // paired singles off: illegal (program exception)
    cpu.spr[SPR_HID2] = 0;
    cpu.pc = CODE;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!(cpu.pc, 0x700, "HID2.PSE off");
    // FP off: FP unavailable
    cpu.spr[SPR_HID2] = HID2_PSE | HID2_LSQE;
    cpu.msr &= !MSR_FP;
    cpu.pc = CODE;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!(cpu.pc, 0x800, "MSR.FP off");
    // frsp f1,f2 ; blr: inexact (XX), with XE on: no interrupt with FE0 / FE1 off ...
    write_code(&mut bus, 0x3200, &[63 << 26 | 1 << 21 | 2 << 11 | 12 << 1, 0x4E80_0020]);
    cpu.msr = gc_cpu().msr;
    cpu.spr[SPR_LR] = 0x8000_5000;
    cpu.fpr[2].ps0 = 0.1f64.to_bits();
    cpu.fpscr = 0x08;
    cpu.pc = 0x8000_3200;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!(cpu.pc, 0x8000_5000, "FE off");
    // ... the FP program interrupt with FE0 on
    cpu.msr |= MSR_FE0;
    cpu.fpscr = 0x08;
    cpu.pc = 0x8000_3200;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert_eq!(cpu.pc, 0x700, "FE0 on");
}

#[test]
fn a_followed_branch_target_rewritten_drops_the_block() {
    let mut jit = Jit::single();
    jit.hot = 1;
    let mut bus = TBus::new();
    let mut cpu = gc_cpu();
    // li r3,1 ; b +0x100 ; ... ; (at +0x104) li r4,2 ; blr
    write_code(&mut bus, 0x3100, &[0x3860_0001, 0x4800_0100]);
    write_code(&mut bus, 0x3204, &[0x3880_0002, 0x4E80_0020]);
    let run = |jit: &mut Jit, bus: &mut TBus, cpu: &mut Gekko| { cpu.pc = CODE; let e = jit.run(cpu, bus, u64::MAX); (cpu.gpr[3], cpu.gpr[4], e) };
    assert_eq!(run(&mut jit, &mut bus, &mut cpu), (1, 2, 0x8000_3208), "one block through the b");
    assert_eq!(jit.compiled, 1);
    // the target's code, then the branch itself, rewritten
    bus.write32(0x3204, 0x3880_0005);
    assert_eq!(run(&mut jit, &mut bus, &mut cpu), (1, 5, 0x8000_3208));
    bus.write32(0x3104, 0x4800_0104); // b +0x104: to the blr
    cpu.gpr[4] = 9;
    assert_eq!(run(&mut jit, &mut bus, &mut cpu), (1, 9, 0x8000_3208));
    assert_eq!(jit.evicted, 2);
}

#[test]
fn fpscr_ni_set_inside_a_block_flushes_what_follows() {
    let (mut jit, mut bus, mut cpu) = fp_setup();
    // fmul f1,f2,f3 ; mtfsb1 29 (NI) ; fmul f4,f2,f3 ; blr
    let fmul = |d: u32| 63 << 26 | d << 21 | 2 << 16 | 3 << 6 | 25 << 1;
    write_code(&mut bus, 0x3100, &[fmul(1), 63 << 26 | 29 << 21 | 38 << 1, fmul(4), 0x4E80_0020]);
    cpu.fpr[2].ps0 = 1e-200f64.to_bits();
    cpu.fpr[3].ps0 = 1e-110f64.to_bits();
    cpu.pc = CODE;
    jit.run(&mut cpu, &mut *bus, u64::MAX);
    assert!(cpu.fpr[1].ps0f() > 0.0 && cpu.fpr[1].ps0f() < f64::MIN_POSITIVE, "a denormal before");
    assert_eq!(cpu.fpr[4].ps0, 0, "flushed after");
}

/// Edge values for the FP tests: specials, denormals (double, and single at the edges of
/// the single's exponent range), the integer range's edges, ties, and singles whose sum
/// sits on a rounding tie
fn fp_edges() -> Vec<u64> {
    let mut v: Vec<u64> = [
        0.0f64, -0.0, 1.0, -1.5, 0.1, 2.5, -0.5, 1e300, -1e300, f64::MAX, 1e-310, -3e-320,
        2f64.powi(-149), -1.5 * 2f64.powi(-127), 2f64.powi(-126), 1.25 * 2f64.powi(-140), f32::MAX as f64, 3.5e38,
        2147483647.5, 2147483648.0, -2147483648.4, -2147483649.0, 1e9,
        1.0 + 2f64.powi(-23), 2f64.powi(-24), 3.0 * 2f64.powi(-25),
    ].iter().map(|d| d.to_bits()).collect();
    v.extend([0x7FF0_0000_0000_0000u64, 0xFFF0_0000_0000_0000, 0x7FF8_0000_0000_0000, 0x7FF0_0000_0000_0001, 0xFFF4_0000_1234_5678]);
    v
}

/// Words for memory: single sNaNs / qNaN / denormals / infinity / max, and others
const MEM_EDGES: [u32; 12] = [0x7F80_0001, 0xFFA0_0000, 0x7FC0_0000, 0x0000_0001, 0x8040_0000, 0x3F80_0000, 0x7F7F_FFFF, 0x7F80_0000, 0, 0x8000_0000, 0x4049_0FDB, 0xC2F6_E979];

#[test]
fn fp_edges_match_the_interpreter() {
    let e = fp_edges();
    let n = e.len();
    // f1 = op(f2, f3, f4) (A-form: rA 2, rB 3, rC 4); compares into cr1; loads / stores at r5
    let a = |op: u32, x: u32| op << 26 | 1 << 21 | 2 << 16 | 3 << 11 | 4 << 6 | x << 1;
    let xf = |op: u32, x: u32, d: u32| op << 26 | d << 21 | 2 << 16 | 3 << 11 | x << 1;
    let mut insts: Vec<u32> = Vec::new();
    for x in [18, 20, 21, 25, 28, 29, 30, 31] { insts.push(a(59, x)); }
    for x in [18, 20, 21, 23, 25, 28, 29, 30, 31] { insts.push(a(63, x)); }
    for x in [0, 32] { insts.push(xf(63, x, 4)); }
    for x in [12, 14, 15, 40, 72, 136, 264] { insts.push(xf(63, x, 1)); }
    for x in [10, 11, 12, 13, 14, 15, 18, 20, 21, 23, 25, 28, 29, 30, 31] { insts.push(a(4, x)); }
    for x in [0, 32, 64, 96] { insts.push(xf(4, x, 4)); }
    for x in [40, 72, 136, 264, 528, 560, 592, 624] { insts.push(xf(4, x, 1)); }
    // loads / stores off r5: lfs lfd stfs stfd, psq_l / psq_st (W 0 / 1) with GQR0-4, stfiwx
    let mem: Vec<u32> = {
        let mut m = vec![48u32 << 26 | 1 << 21 | 5 << 16, 50 << 26 | 1 << 21 | 5 << 16, 52 << 26 | 2 << 21 | 5 << 16, 54 << 26 | 2 << 21 | 5 << 16];
        for q in 0..5 { for w in 0..2 { m.push(56 << 26 | 1 << 21 | 5 << 16 | w << 15 | q << 12); m.push(60 << 26 | 2 << 21 | 5 << 16 | w << 15 | q << 12); } }
        m.push(31 << 26 | 2 << 21 | 5 << 11 | 983 << 1);
        m
    };
    let fpscrs = [0u32, FPSCR_NI_T, 0x0200_0000 | 0x80, 0x0100_0000 | 0x38];
    let gqrs = [0u32, (4 | 3 << 8) << 16 | 4 | 3 << 8, (7 | 62 << 8) << 16 | 7 | 62 << 8, (6 | 1 << 8) << 16 | 6 | 1 << 8, (5 | 8 << 8) << 16 | 5 | 8 << 8];
    let (mut jbus, mut ibus) = (TBus::new(), TBus::new());
    let mut runs = 0;
    for (k, &w) in insts.iter().chain(mem.iter()).enumerate() {
        let mut jit = Jit::single();
        jit.hot = 1;
        jit.opt_runs = 1;
        for bus in [&mut jbus, &mut ibus] { write_code(bus, 0x3100, &[w, 0x4E80_0020]); }
        let is_mem = k >= insts.len();
        for i in 0..n {
            for j in 0..n {
                if is_mem && j >= MEM_EDGES.len() { continue; }
                for (fi, &fs) in fpscrs.iter().enumerate() {
                    if (i + j + fi) % 2 == 1 && !is_mem { continue; }
                    let mut cpu = gc_cpu();
                    cpu.spr[SPR_HID2] = HID2_PSE | HID2_LSQE;
                    for (g, &v) in gqrs.iter().enumerate() { cpu.spr[SPR_GQR0 + g] = v; }
                    cpu.spr[SPR_LR] = 0x8000_5000;
                    cpu.fpscr = fs;
                    cpu.cr = 0x1234_5678;
                    cpu.fpr[2] = Fpr { ps0: e[i], ps1: e[(i * 5 + j + 3) % n] };
                    cpu.fpr[3] = Fpr { ps0: e[j], ps1: e[(j * 3 + i + 1) % n] };
                    cpu.fpr[4] = Fpr { ps0: e[(i + j) % n], ps1: e[(i * j + 7) % n] };
                    cpu.fpr[1] = Fpr { ps0: 0x1111, ps1: 0x2222 };
                    cpu.gpr[5] = 0x8000_4000;
                    for bus in [&mut jbus, &mut ibus] {
                        bus.write32(0x4000, MEM_EDGES[j % MEM_EDGES.len()]);
                        bus.write32(0x4004, MEM_EDGES[(i + 5) % MEM_EDGES.len()]);
                        bus.write32(0x4008, 0);
                    }
                    let mut b = cpu.clone();
                    cpu.pc = CODE;
                    b.pc = CODE;
                    jit.run(&mut b, &mut *jbus, u64::MAX);
                    loop {
                        let at = cpu.pc;
                        ibus.set_now(cpu.cycles);
                        cpu.step(&mut *ibus);
                        if at == CODE + 4 || cpu.pc != at + 4 { break; }
                    }
                    // (the JIT may leave after the FP instruction: run the rest the same way)
                    while b.pc == CODE + 4 { jbus.set_now(b.cycles); b.step(&mut *jbus); }
                    let ctx = || format!("inst {w:08X} a {:016X}/{:016X} b {:016X}/{:016X} c {:016X} fpscr {fs:08X}", cpu.fpr[2].ps0, cpu.fpr[2].ps1, cpu.fpr[3].ps0, cpu.fpr[3].ps1, cpu.fpr[4].ps0);
                    if let Err(m) = same(&cpu, &b) { panic!("{m}: {}", ctx()); }
                    assert_eq!(jbus.ram[0x4000..0x400C], ibus.ram[0x4000..0x400C], "memory: {}", ctx());
                    runs += 1;
                }
            }
        }
        assert!(jit.optimized >= 1, "{w:08X} optimised");
    }
    assert!(runs > 50_000, "{runs}");
}
const FPSCR_NI_T: u32 = 4;

#[test]
fn divides_match_the_interpreter_at_their_edges() {
    let vals = [0u32, 1, 2, 3, 7, 0x7FFF_FFFF, 0x8000_0000, 0x8000_0001, 0xFFFF_FFFF, 0xFFFF_FFFE, 0x1234_5678, 0xEDCB_A988];
    // divwu / divw / divwu. / divw. r3,r4,r5 ; blr
    for sub in [459u32, 491] {
        for rc in 0..2 {
            let mut jit = Jit::single();
            jit.hot = 1;
            let (mut jbus, mut ibus) = (TBus::new(), TBus::new());
            let w = 31 << 26 | 3 << 21 | 4 << 16 | 5 << 11 | sub << 1 | rc;
            for bus in [&mut jbus, &mut ibus] { write_code(bus, 0x3100, &[w, 0x4E80_0020]); }
            for &a in &vals {
                for &b in &vals {
                    let mut cpu = gc_cpu();
                    cpu.gpr[4] = a;
                    cpu.gpr[5] = b;
                    cpu.cr = 0x5555_5555;
                    cpu.spr[SPR_LR] = 0x8000_5000;
                    cpu.pc = CODE;
                    let mut j = cpu.clone();
                    jit.run(&mut j, &mut *jbus, u64::MAX);
                    for _ in 0..2 { ibus.set_now(cpu.cycles); cpu.step(&mut *ibus); }
                    same(&cpu, &j).unwrap_or_else(|m| panic!("{w:08X} {a:08X} / {b:08X}: {m}"));
                }
            }
            assert_eq!(jit.compiled, 1);
        }
    }
}

/// Linked blocks take a changed mode with them: an mtmsr that turns FP off, or user mode
/// on, isn't followed by code made for the mode before
#[test]
fn a_mode_change_is_not_linked_past() {
    // (what the mtmsr toggles, the instruction after it, the vector it then faults to)
    for (bit, probe, vector) in [(MSR_FP, 0xFC21_102Au32, 0x800u32), (MSR_PR, 31 << 26 | 9 << 21 | 16 << 16 | 8 << 11 | 339 << 1, 0x700)] {
        let run = |jit: Option<&mut Jit>, until: u64| {
            let mut bus = TBus::new();
            // loop: mfmsr r5 ; xor r5,r5,r6 ; mtmsr r5 ; probe ; addi r3,r3,1 ; bdnz loop ; b .
            write_code(&mut bus, 0x3100, &[0x7CA0_00A6, 0x7CA5_3278, 0x7CA0_0124, probe, 0x3863_0001, 0x4200_FFEC, 0x4800_0000]);
            // handler: mfsrr1 r7 ; xor r7,r7,r6 ; mtsrr1 r7 ; addi r8,r8,1 ; rfi
            write_code(&mut bus, vector, &[0x7CFB_02A6, 0x7CE7_3278, 0x7CFB_03A6, 0x3908_0001, 0x4C00_0064]);
            let mut cpu = gc_cpu();
            cpu.msr |= MSR_FP;
            let mut jit = jit;
            // (first without a change, so the code after the mtmsr is there for the old mode)
            for (toggle, turns, until) in [(0, 20, 0), (bit, 200, until)] {
                (cpu.gpr[6], cpu.gpr[3], cpu.spr[SPR_CTR], cpu.pc, cpu.cycles) = (toggle, 0, turns, CODE, 0);
                while cpu.pc != CODE + 24 || cpu.cycles < until {
                    if let Some(jit) = &mut jit { jit.run(&mut cpu, &mut *bus, 1_000_000); } else { cpu.step(&mut *bus); }
                    assert!(cpu.cycles < 1_000_000);
                }
            }
            cpu
        };
        let mut jit = Jit::new();
        (jit.hot, jit.opt_runs) = (1, 1);
        let b = run(Some(&mut jit), 0);
        // (the JIT may have gone round the last branch to itself already)
        let a = run(None, b.cycles);
        assert!(a.cycles <= run(None, 0).cycles + 1);
        assert_eq!((a.gpr[3], a.gpr[8]), (200, 200), "every turn faults once");
        same(&a, &b).unwrap_or_else(|e| panic!("{bit:X}: {e}"));
        assert!(jit.optimized > 0);
    }
}
