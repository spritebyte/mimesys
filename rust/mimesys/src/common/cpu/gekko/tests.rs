//! The Gekko core. `matches_dolphin`: Dolphin's own interpreter functions
//! (Interpreter_FloatingPoint / Paired / LoadStorePaired / Integer / SystemRegisters, with
//! Interpreter_FPUtils.h and Common/FloatUtils.cpp) were compiled into a throwaway harness
//! and run on xorshift-generated states and instructions (all 32 GPRs / FPRs random, random
//! register fields); the hashes per instruction are below. One deliberate difference: the
//! float compares set FPCC (replacing it, C kept) where Dolphin ORs the result in (it masks
//! the unshifted FPRF field with the shifted FPCC_MASK); the harness had that line corrected.
//! The rest are hand-written.

use super::*;

struct Ram(Vec<u8>);

impl Ram {
    fn new(n: usize) -> Self { Ram(vec![0; n]) }
    fn a(&self, pa: u32) -> usize { pa as usize % self.0.len() }
}

impl GekkoBus for Ram {
    fn read8(&mut self, pa: u32) -> u8 { self.0[self.a(pa)] }
    fn read16(&mut self, pa: u32) -> u16 { (self.read8(pa) as u16) << 8 | self.read8(pa.wrapping_add(1)) as u16 }
    fn read32(&mut self, pa: u32) -> u32 { (self.read16(pa) as u32) << 16 | self.read16(pa.wrapping_add(2)) as u32 }
    fn write8(&mut self, pa: u32, v: u8) { let a = self.a(pa); self.0[a] = v; }
    fn write16(&mut self, pa: u32, v: u16) { self.write8(pa, (v >> 8) as u8); self.write8(pa.wrapping_add(1), v as u8); }
    fn write32(&mut self, pa: u32, v: u32) { self.write16(pa, (v >> 16) as u16); self.write16(pa.wrapping_add(2), v as u16); }
}

struct Xs(u32);
impl Xs {
    fn n(&mut self) -> u32 { let mut x = self.0; x ^= x << 13; x ^= x >> 17; x ^= x << 5; self.0 = x; x }
    fn n64(&mut self) -> u64 { let h = self.n() as u64; h << 32 | self.n() as u64 }
    fn double(&mut self) -> u64 {
        const SP: [u64; 12] = [0, 0x8000000000000000, 0x7FF0000000000000, 0xFFF0000000000000, 0x7FF8000000000000,
            0x7FF4000000000000, 0x3FF0000000000000, 0xBFF0000000000000, 1, 0x7FEFFFFFFFFFFFFF, 0x41E0000000000000, 0xC1E0000000000000];
        match self.n() % 8 {
            0 => self.n64(),
            1 => fpu::convert_to_double(self.n()),
            2 => SP[(self.n() % 12) as usize],
            3 => self.n64() & 0x800FFFFFFFFFFFFF,
            4 => { let s = (self.n() & 1) as u64; let e = 870 + (self.n() % 40) as u64; let f = self.n64() & 0xFFFFFFFFFFFFF; s << 63 | e << 52 | f }
            _ => { let s = (self.n() & 1) as u64; let e = 1000 + (self.n() % 50) as u64; let f = self.n64() & 0xFFFFFFFFFFFFF; s << 63 | e << 52 | f }
        }
    }
    fn word(&mut self) -> u32 {
        const SP: [u32; 6] = [0, 1, 0x7FFFFFFF, 0x80000000, 0xFFFFFFFF, 0xFFFF];
        if self.n() % 4 == 0 { SP[(self.n() % 6) as usize] } else { self.n() }
    }
}

struct Fnv(u64);
impl Fnv {
    fn b(&mut self, v: u8) { self.0 = (self.0 ^ v as u64).wrapping_mul(0x100000001b3); }
    fn w(&mut self, v: u32) { for k in 0..4 { self.b((v >> (8 * k)) as u8); } }
    fn d(&mut self, v: u64) { self.w(v as u32); self.w((v >> 32) as u32); }
}

/// (name, primary opcode, extended opcode, its shift, random-field mask, kind (0 FP, 1
/// integer, 2 quantised), Dolphin's hash)
const DOLPHIN: &[(&str, u32, u32, u32, u32, u32, u64)] = &[
    ("fdivs", 59, 18, 1, 0x03FFFFC1, 0, 0x3070c5cf5e18dff0),
    ("fsubs", 59, 20, 1, 0x03FFFFC1, 0, 0xd1eb5742f31e7c41),
    ("fadds", 59, 21, 1, 0x03FFFFC1, 0, 0x8a196aa73daa422a),
    ("fres", 59, 24, 1, 0x03FFFFC1, 0, 0x3ef207a8274e8856),
    ("fmuls", 59, 25, 1, 0x03FFFFC1, 0, 0xc8c20b970bf04c57),
    ("fmsubs", 59, 28, 1, 0x03FFFFC1, 0, 0x0cd0c8dff58c504b),
    ("fmadds", 59, 29, 1, 0x03FFFFC1, 0, 0x6d23b0576117cb59),
    ("fnmsubs", 59, 30, 1, 0x03FFFFC1, 0, 0x60b3978e3d996c9b),
    ("fnmadds", 59, 31, 1, 0x03FFFFC1, 0, 0xef2d8393228e0715),
    ("fdiv", 63, 18, 1, 0x03FFFFC1, 0, 0x896c8ce504bcab0a),
    ("fsub", 63, 20, 1, 0x03FFFFC1, 0, 0x4596661628b249e5),
    ("fadd", 63, 21, 1, 0x03FFFFC1, 0, 0xed67fa54e0451024),
    ("fsel", 63, 23, 1, 0x03FFFFC1, 0, 0x4446fe3f06b4f736),
    ("fmul", 63, 25, 1, 0x03FFFFC1, 0, 0xba9573e344ceebce),
    ("frsqrte", 63, 26, 1, 0x03FFFFC1, 0, 0xe169b51c313c006e),
    ("fmsub", 63, 28, 1, 0x03FFFFC1, 0, 0xe7baae7bc82c5157),
    ("fmadd", 63, 29, 1, 0x03FFFFC1, 0, 0x14dc2ad2e3b4bff2),
    ("fnmsub", 63, 30, 1, 0x03FFFFC1, 0, 0xa87f4b242618b47c),
    ("fnmadd", 63, 31, 1, 0x03FFFFC1, 0, 0x364dc8bd8d128855),
    ("fcmpu", 63, 0, 1, 0x03FFF801, 0, 0xc2d2e70fbec07cea),
    ("fcmpo", 63, 32, 1, 0x03FFF801, 0, 0xd40bbaa830733f63),
    ("frsp", 63, 12, 1, 0x03FFF801, 0, 0x127b59a066d419e5),
    ("fctiw", 63, 14, 1, 0x03FFF801, 0, 0xaf4161e34e004bdc),
    ("fctiwz", 63, 15, 1, 0x03FFF801, 0, 0xd68ae31bdf8a3844),
    ("fneg", 63, 40, 1, 0x03FFF801, 0, 0x80bd7afc6af788a5),
    ("fmr", 63, 72, 1, 0x03FFF801, 0, 0x954143dcdc404ea3),
    ("fnabs", 63, 136, 1, 0x03FFF801, 0, 0x32f0a1e8d8cd36d8),
    ("fabs", 63, 264, 1, 0x03FFF801, 0, 0xd87569afa131c9f1),
    ("mtfsb1", 63, 38, 1, 0x03FFF801, 0, 0x896b73b73c44e5eb),
    ("mcrfs", 63, 64, 1, 0x03FFF801, 0, 0x05f1fec5d395b292),
    ("mtfsb0", 63, 70, 1, 0x03FFF801, 0, 0x8d9346cb38119895),
    ("mtfsfi", 63, 134, 1, 0x03FFF801, 0, 0x035131b71a5ea62e),
    ("mffs", 63, 583, 1, 0x03FFF801, 0, 0xd576a22af8cf0032),
    ("mtfsf", 63, 711, 1, 0x03FFF801, 0, 0x955e7e3448db5fea),
    ("ps_sum0", 4, 10, 1, 0x03FFFFC1, 0, 0xfb1ed44417e60b24),
    ("ps_sum1", 4, 11, 1, 0x03FFFFC1, 0, 0x497913c8ebce6ae2),
    ("ps_muls0", 4, 12, 1, 0x03FFFFC1, 0, 0xd6dff0896edb7e01),
    ("ps_muls1", 4, 13, 1, 0x03FFFFC1, 0, 0x7fd7e1ce8c94e2b3),
    ("ps_madds0", 4, 14, 1, 0x03FFFFC1, 0, 0x16a4e01b070fc3fc),
    ("ps_madds1", 4, 15, 1, 0x03FFFFC1, 0, 0xbe6320842db9daef),
    ("ps_div", 4, 18, 1, 0x03FFFFC1, 0, 0x9069856c16bc0fe8),
    ("ps_sub", 4, 20, 1, 0x03FFFFC1, 0, 0x59843ab1db659282),
    ("ps_add", 4, 21, 1, 0x03FFFFC1, 0, 0xd09432284059e0ee),
    ("ps_sel", 4, 23, 1, 0x03FFFFC1, 0, 0x497ab9536840e4a0),
    ("ps_res", 4, 24, 1, 0x03FFFFC1, 0, 0xfa1f1586c1d232ce),
    ("ps_mul", 4, 25, 1, 0x03FFFFC1, 0, 0x6ee17a087f04a712),
    ("ps_rsqrte", 4, 26, 1, 0x03FFFFC1, 0, 0x214da9b57f254a95),
    ("ps_msub", 4, 28, 1, 0x03FFFFC1, 0, 0xc666509f6c23b0ed),
    ("ps_madd", 4, 29, 1, 0x03FFFFC1, 0, 0x459b007fc20e14e6),
    ("ps_nmsub", 4, 30, 1, 0x03FFFFC1, 0, 0xb0e70aaa3e5dc237),
    ("ps_nmadd", 4, 31, 1, 0x03FFFFC1, 0, 0x65167c62500c5c06),
    ("ps_cmpu0", 4, 0, 1, 0x03FFF801, 0, 0x76bc41fb20bc27e4),
    ("ps_cmpo0", 4, 32, 1, 0x03FFF801, 0, 0x8521cc445427187c),
    ("ps_cmpu1", 4, 64, 1, 0x03FFF801, 0, 0xab55d80d0a7fd24a),
    ("ps_cmpo1", 4, 96, 1, 0x03FFF801, 0, 0x2fa1c1fdd5538d40),
    ("ps_neg", 4, 40, 1, 0x03FFF801, 0, 0x29f006f840fb54f6),
    ("ps_mr", 4, 72, 1, 0x03FFF801, 0, 0x1ce04ca37ac0329a),
    ("ps_nabs", 4, 136, 1, 0x03FFF801, 0, 0x9dfc0a0a511ace46),
    ("ps_abs", 4, 264, 1, 0x03FFF801, 0, 0xe3e91fde521cf6f1),
    ("ps_merge00", 4, 528, 1, 0x03FFF801, 0, 0xcd2b7eef59de178f),
    ("ps_merge01", 4, 560, 1, 0x03FFF801, 0, 0xc0177f78c03305df),
    ("ps_merge10", 4, 592, 1, 0x03FFF801, 0, 0xef0569e376086d5f),
    ("ps_merge11", 4, 624, 1, 0x03FFF801, 0, 0x1e72eb0ea4625b53),
    ("mulli", 7, 0, 0, 0x03FFFFFF, 1, 0xb9b7fbc2e1ce5b63),
    ("subfic", 8, 0, 0, 0x03FFFFFF, 1, 0x77851354e6c05848),
    ("cmpli", 10, 0, 0, 0x03FFFFFF, 1, 0xa30567997a29db8e),
    ("cmpi", 11, 0, 0, 0x03FFFFFF, 1, 0x3457ccc01925f30a),
    ("addic", 12, 0, 0, 0x03FFFFFF, 1, 0xf01a79f83a3c53fe),
    ("addic.", 13, 0, 0, 0x03FFFFFF, 1, 0xc0577bc4a71ae989),
    ("addi", 14, 0, 0, 0x03FFFFFF, 1, 0x891bf8fe996e167d),
    ("addis", 15, 0, 0, 0x03FFFFFF, 1, 0x72dc0dc14b044178),
    ("rlwimi", 20, 0, 0, 0x03FFFFFF, 1, 0x55fd964823e61028),
    ("rlwinm", 21, 0, 0, 0x03FFFFFF, 1, 0xbf94aa048d5bf33d),
    ("rlwnm", 23, 0, 0, 0x03FFFFFF, 1, 0xa9b4fc56a5d1f0e0),
    ("ori", 24, 0, 0, 0x03FFFFFF, 1, 0x8d9bd0298aef951c),
    ("oris", 25, 0, 0, 0x03FFFFFF, 1, 0xffb6d3e254e5b86b),
    ("xori", 26, 0, 0, 0x03FFFFFF, 1, 0x7e916225fc66161e),
    ("xoris", 27, 0, 0, 0x03FFFFFF, 1, 0x8e3b4c1e9dfdc88d),
    ("andi.", 28, 0, 0, 0x03FFFFFF, 1, 0x51317b220a398af6),
    ("andis.", 29, 0, 0, 0x03FFFFFF, 1, 0xca2f219db88c1b2a),
    ("add", 31, 266, 1, 0x03FFF801, 1, 0x0d6dec8071d6024a),
    ("addo", 31, 778, 1, 0x03FFF801, 1, 0x5e66c4ff8d71627e),
    ("addc", 31, 10, 1, 0x03FFF801, 1, 0x213fe9a304fc9d5a),
    ("addco", 31, 522, 1, 0x03FFF801, 1, 0x05628e64e02b17cd),
    ("adde", 31, 138, 1, 0x03FFF801, 1, 0x9a18c8f907aae212),
    ("addeo", 31, 650, 1, 0x03FFF801, 1, 0x6d706f59d1c2fc87),
    ("addme", 31, 234, 1, 0x03FFF801, 1, 0x9d6751cf6a725bfc),
    ("addmeo", 31, 746, 1, 0x03FFF801, 1, 0x8d440de9f41bd375),
    ("addze", 31, 202, 1, 0x03FFF801, 1, 0xdb4e714d64ef8997),
    ("addzeo", 31, 714, 1, 0x03FFF801, 1, 0x9c31e8cc83150c29),
    ("divw", 31, 491, 1, 0x03FFF801, 1, 0x2353dd6fb36e0d4f),
    ("divwo", 31, 1003, 1, 0x03FFF801, 1, 0xd9b5b6cb7f649f6b),
    ("divwu", 31, 459, 1, 0x03FFF801, 1, 0x09013066e823d170),
    ("divwuo", 31, 971, 1, 0x03FFF801, 1, 0xf702c1a373ba9145),
    ("mulhw", 31, 75, 1, 0x03FFF801, 1, 0xb89140e4726ebb25),
    ("mulhwu", 31, 11, 1, 0x03FFF801, 1, 0x09cf250a27566dff),
    ("mullw", 31, 235, 1, 0x03FFF801, 1, 0xf4f49ccc90f2bc97),
    ("mullwo", 31, 747, 1, 0x03FFF801, 1, 0x7c9425aa6d69cbd5),
    ("neg", 31, 104, 1, 0x03FFF801, 1, 0xf6727bc6bfb70326),
    ("nego", 31, 616, 1, 0x03FFF801, 1, 0xd074ef96e557230c),
    ("subf", 31, 40, 1, 0x03FFF801, 1, 0xfe43a6057068d3e8),
    ("subfo", 31, 552, 1, 0x03FFF801, 1, 0x1234bd31c7a18483),
    ("subfc", 31, 8, 1, 0x03FFF801, 1, 0x3229f0f30382a00f),
    ("subfco", 31, 520, 1, 0x03FFF801, 1, 0xcb01a4085ca142fc),
    ("subfe", 31, 136, 1, 0x03FFF801, 1, 0xa4f58dfbb5de4af4),
    ("subfeo", 31, 648, 1, 0x03FFF801, 1, 0x78149273d9dee4a2),
    ("subfme", 31, 232, 1, 0x03FFF801, 1, 0x1be77732856ccfed),
    ("subfmeo", 31, 744, 1, 0x03FFF801, 1, 0x859dd9a1e8d84421),
    ("subfze", 31, 200, 1, 0x03FFF801, 1, 0x2898d9cc9f7e9089),
    ("subfzeo", 31, 712, 1, 0x03FFF801, 1, 0x0229bf6c8bc7f1db),
    ("and", 31, 28, 1, 0x03FFF801, 1, 0x633f254d5538d76b),
    ("andc", 31, 60, 1, 0x03FFF801, 1, 0x3653761d19f4da88),
    ("or", 31, 444, 1, 0x03FFF801, 1, 0x769cf8965e144f5c),
    ("nor", 31, 124, 1, 0x03FFF801, 1, 0xc608bf0244b77ccb),
    ("xor", 31, 316, 1, 0x03FFF801, 1, 0x9e6efbeef1f7ace1),
    ("orc", 31, 412, 1, 0x03FFF801, 1, 0x2b6409ed5036a73a),
    ("nand", 31, 476, 1, 0x03FFF801, 1, 0x1ad7d13df73a5fd6),
    ("eqv", 31, 284, 1, 0x03FFF801, 1, 0xfa5963ca414bd34e),
    ("cmp", 31, 0, 1, 0x03FFF801, 1, 0x617b068515e5e907),
    ("cmpl", 31, 32, 1, 0x03FFF801, 1, 0x8c9f5b36c1727086),
    ("cntlzw", 31, 26, 1, 0x03FFF801, 1, 0xaa0b69c98d3798cb),
    ("extsh", 31, 922, 1, 0x03FFF801, 1, 0xccbd6ab7a26e748d),
    ("extsb", 31, 954, 1, 0x03FFF801, 1, 0xb0edf2cafab151df),
    ("srw", 31, 536, 1, 0x03FFF801, 1, 0x16ad0f05eefaa840),
    ("sraw", 31, 792, 1, 0x03FFF801, 1, 0x80f5d368ce518013),
    ("srawi", 31, 824, 1, 0x03FFF801, 1, 0x387a3a417dcbfc6d),
    ("slw", 31, 24, 1, 0x03FFF801, 1, 0x94c49112669199d5),
    ("psq_l", 56, 0, 0, 0x03FFFFFF, 2, 0x73c1d4c350953a60),
    ("psq_lu", 57, 0, 0, 0x03FFFFFF, 2, 0xdeda71eefe53c293),
    ("psq_st", 60, 0, 0, 0x03FFFFFF, 2, 0xd57d80d09de0ed7c),
    ("psq_stu", 61, 0, 0, 0x03FFFFFF, 2, 0xa992a019057623da),
    ("psq_lx", 4, 6, 1, 0x03FFFF81, 2, 0x0ab3a73d67f9e45a),
    ("psq_stx", 4, 7, 1, 0x03FFFF81, 2, 0xfc946fa704a3aea7),
    ("psq_lux", 4, 38, 1, 0x03FFFF81, 2, 0x146cd588088904a6),
    ("psq_stux", 4, 39, 1, 0x03FFFF81, 2, 0x74dbc04ca46c2591),
];

#[test]
fn matches_dolphin() {
    let mut bus = Ram::new(0x10000);
    let mut x = Xs(2024);
    for b in bus.0.iter_mut() { *b = x.n() as u8; }
    let mut bad = Vec::new();
    for &(name, opcd, xo, shift, mask, kind, want) in DOLPHIN {
        let mut x = Xs(1 + opcd * 1000 + xo);
        let mut h = Fnv(0xcbf29ce484222325);
        let mut c = Gekko::new();
        for _ in 0..3000 {
            c.fpscr = x.n() & 0xFFFF_F7FF;
            c.cr = x.n();
            c.xer_ca = x.n() & 1;
            c.xer_so_ov = x.n() & 3;
            c.xer_stringctrl = 0;
            c.exceptions = 0;
            for r in 0..32 { c.fpr[r].ps0 = x.double(); c.fpr[r].ps1 = x.double(); }
            for r in 0..32 { c.gpr[r] = if kind == 2 { x.n() & 0xFFF0 } else { x.word() }; }
            for g in 0..8 { c.spr[SPR_GQR0 + g] = x.n() & 0x3F07_3F07; }
            c.spr[SPR_HID2] = 0xA000_0000;
            let inst = opcd << 26 | xo << shift | (x.n() & mask);
            c.execute(&mut bus, Inst(inst));
            for r in 0..32 { h.d(c.fpr[r].ps0); h.d(c.fpr[r].ps1); }
            for r in 0..32 { h.w(c.gpr[r]); }
            h.w(c.fpscr);
            h.w(c.cr);
            h.b(c.xer_ca as u8);
            h.b(c.xer_so_ov as u8);
        }
        if kind == 2 { for k in 0..0x10000 { h.b(bus.0[k]); } }
        if h.0 != want { bad.push(name); }
    }
    assert!(bad.is_empty(), "differ from Dolphin: {bad:?}");
}

// ---- hand-written: a tiny assembler and a machine with 1 MB of RAM ----

fn d(op: u32, rd: u32, ra: u32, imm: u32) -> u32 { op << 26 | rd << 21 | ra << 16 | (imm & 0xFFFF) }
fn x31(rd: u32, ra: u32, rb: u32, xo: u32) -> u32 { 31 << 26 | rd << 21 | ra << 16 | rb << 11 | xo << 1 }
fn spr_field(n: u32) -> u32 { ((n & 31) << 5 | n >> 5) << 11 }
fn mtspr(n: u32, rs: u32) -> u32 { 31 << 26 | rs << 21 | spr_field(n) | 467 << 1 }
fn mfspr(rd: u32, n: u32) -> u32 { 31 << 26 | rd << 21 | spr_field(n) | 339 << 1 }
const NOP: u32 = 0x6000_0000; // ori r0,r0,0

/// A CPU at 0x100 (vectors low: MSR.IP clear), FP on, with `prog` there
fn machine(prog: &[u32]) -> (Gekko, Ram) {
    let mut bus = Ram::new(0x10_0000);
    for (k, w) in prog.iter().enumerate() { bus.write32(0x100 + 4 * k as u32, *w); }
    let mut c = Gekko::new();
    c.msr = MSR_FP;
    c.pc = 0x100;
    (c, bus)
}

fn run(c: &mut Gekko, bus: &mut Ram, n: usize) { for _ in 0..n { c.step(bus); } }

#[test]
fn branches_link_and_count() {
    // li r3,5 ; mtctr r3 ; loop: addi r4,r4,1 ; bdnz loop ; bl +8 ; nop ; (target) mflr r5
    let prog = [d(14, 3, 0, 5), mtspr(9, 3), d(14, 4, 4, 1), 16 << 26 | 16 << 21 | (0xFFFC & 0xFFFC), 18 << 26 | 8 | 1, NOP, mfspr(5, 8)];
    let (mut c, mut bus) = machine(&prog);
    run(&mut c, &mut bus, 2 + 5 * 2 + 2);
    assert_eq!(c.gpr[4], 5, "the loop ran CTR times");
    assert_eq!(c.ctr(), 0);
    assert_eq!(c.gpr[5], 0x100 + 4 * 4 + 4, "bl links to the instruction after it");
    assert_eq!(c.pc, 0x100 + 7 * 4);
}

#[test]
fn conditional_branches_follow_cr() {
    // cmpwi r3,0 ; beq +8 ; li r4,1 ; li r5,2
    let prog = [d(11, 0, 3, 0), 16 << 26 | 12 << 21 | 2 << 16 | 8, d(14, 4, 0, 1), d(14, 5, 0, 2)];
    let (mut c, mut bus) = machine(&prog);
    run(&mut c, &mut bus, 3);
    assert_eq!((c.gpr[4], c.gpr[5]), (0, 2), "r3 == 0: taken");
    let (mut c, mut bus) = machine(&prog);
    c.gpr[3] = 7;
    run(&mut c, &mut bus, 4);
    assert_eq!((c.gpr[4], c.gpr[5]), (1, 2), "not taken");
    assert_eq!(c.cr_field(0), 4, "GT");
    // blr / bctrl
    let prog = [mtspr(9, 3), 19 << 26 | 20 << 21 | 528 << 1 | 1];
    let (mut c, mut bus) = machine(&prog);
    c.gpr[3] = 0x2003;
    run(&mut c, &mut bus, 2);
    assert_eq!(c.pc, 0x2000, "bctrl: CTR with the low bits cleared");
    assert_eq!(c.lr(), 0x108);
}

#[test]
fn cr_logic_and_moves() {
    let mut c = Gekko::new();
    let mut bus = Ram::new(16);
    c.cr = 0x8000_0000; // CR0.LT
    // crxor 6,0,0 ... cror 2,0,1 (bit 2 = bit 0 | bit 1)
    c.execute(&mut bus, Inst(19 << 26 | 2 << 21 | 0 << 16 | 1 << 11 | 449 << 1));
    assert_eq!(c.cr_bit(2), 1);
    c.execute(&mut bus, Inst(19 << 26 | 0 << 21 | 0 << 16 | 0 << 11 | 193 << 1));
    assert_eq!(c.cr_bit(0), 0, "crxor b,b,b clears");
    // mcrf cr7,cr0
    c.cr = 0xA000_0000;
    c.execute(&mut bus, Inst(19 << 26 | 7 << 23 | 0 << 18));
    assert_eq!(c.cr_field(7), 0xA);
    // mtcrf 0x01,r3 only touches CR7
    c.gpr[3] = 0x1234_5678;
    c.execute(&mut bus, Inst(31 << 26 | 3 << 21 | 0x01 << 12 | 144 << 1));
    assert_eq!(c.cr, 0xA000_0008);
}

#[test]
fn loads_and_stores() {
    let mut c = Gekko::new();
    let mut bus = Ram::new(0x10000);
    c.gpr[1] = 0x1000;
    c.gpr[3] = 0x8123_4567;
    c.execute(&mut bus, Inst(d(36, 3, 1, 8))); // stw r3,8(r1)
    assert_eq!(bus.read32(0x1008), 0x8123_4567);
    c.execute(&mut bus, Inst(d(42, 4, 1, 8))); // lha r4,8(r1)
    assert_eq!(c.gpr[4], 0xFFFF_8123, "sign extended");
    c.execute(&mut bus, Inst(d(35, 5, 1, 9))); // lbzu r5,9(r1)
    assert_eq!((c.gpr[5], c.gpr[1]), (0x23, 0x1009), "update form writes the address back");
    c.gpr[1] = 0x1000;
    c.gpr[6] = 8;
    c.execute(&mut bus, Inst(x31(7, 1, 6, 534))); // lwbrx
    assert_eq!(c.gpr[7], 0x6745_2381);
    c.execute(&mut bus, Inst(x31(3, 1, 6, 918))); // sthbrx
    assert_eq!(bus.read16(0x1008), 0x6745);
    // stmw r29,0x20(r1) ; lmw r29 (into fresh registers)
    c.gpr[29] = 1; c.gpr[30] = 2; c.gpr[31] = 3;
    c.execute(&mut bus, Inst(d(47, 29, 1, 0x20)));
    c.gpr[29] = 0; c.gpr[30] = 0; c.gpr[31] = 0;
    c.execute(&mut bus, Inst(d(46, 29, 1, 0x20)));
    assert_eq!(&c.gpr[29..], &[1, 2, 3]);
    // lswi r10, r1, 6: 6 bytes into r10 / r11 (left-justified)
    for k in 0..6 { bus.write8(0x1040 + k, 0xA0 + k as u8); }
    c.gpr[1] = 0x1040;
    c.execute(&mut bus, Inst(x31(10, 1, 6, 597)));
    assert_eq!((c.gpr[10], c.gpr[11]), (0xA0A1_A2A3, 0xA4A5_0000));
}

#[test]
fn reservations() {
    let mut c = Gekko::new();
    let mut bus = Ram::new(0x10000);
    c.gpr[1] = 0x100;
    c.gpr[4] = 0x55;
    c.execute(&mut bus, Inst(x31(3, 0, 1, 20))); // lwarx r3,0,r1
    c.execute(&mut bus, Inst(x31(4, 0, 1, 150) | 1)); // stwcx. r4,0,r1
    assert_eq!(c.cr_field(0) & 2, 2, "stored");
    assert_eq!(bus.read32(0x100), 0x55);
    c.gpr[4] = 0x66;
    c.execute(&mut bus, Inst(x31(4, 0, 1, 150) | 1));
    assert_eq!(c.cr_field(0) & 2, 0, "the reservation was used up");
    assert_eq!(bus.read32(0x100), 0x55);
}

#[test]
fn single_loads_convert_and_store_back() {
    let mut c = Gekko::new();
    let mut bus = Ram::new(0x10000);
    // the smallest single denormal
    bus.write32(0x200, 0x0000_0001);
    c.gpr[1] = 0x200;
    c.execute(&mut bus, Inst(d(48, 2, 1, 0))); // lfs f2,0(r1)
    assert_eq!(c.fpr[2].ps0f(), f32::from_bits(1) as f64);
    assert_eq!(c.fpr[2].ps1, c.fpr[2].ps0, "lfs fills both halves");
    c.execute(&mut bus, Inst(d(52, 2, 1, 4))); // stfs f2,4(r1)
    assert_eq!(bus.read32(0x204), 1, "and stores back exactly");
    // lfd at a non-word address: alignment exception, nothing loaded
    c.gpr[1] = 0x202;
    c.fpr[3].ps0 = 7;
    c.execute(&mut bus, Inst(d(50, 3, 1, 0)));
    assert_eq!(c.exceptions & EXC_ALIGNMENT, EXC_ALIGNMENT);
    assert_eq!(c.fpr[3].ps0, 7);
    assert_eq!(c.spr[SPR_DAR], 0x202);
}

#[test]
fn quantised_store_and_load_round_trip() {
    let mut c = Gekko::new();
    let mut bus = Ram::new(0x10000);
    c.spr[SPR_HID2] = HID2_PSE | HID2_LSQE;
    // GQR1: s16 with scale 8 both ways
    c.spr[SPR_GQR0 + 1] = 8 << 24 | 7 << 16 | 8 << 8 | 7;
    c.fpr[1] = Fpr { ps0: 1.5f64.to_bits(), ps1: (-200.0f64).to_bits() };
    c.gpr[3] = 0x400;
    // psq_st f1,0(r3),0,1
    c.execute(&mut bus, Inst(60 << 26 | 1 << 21 | 3 << 16 | 1 << 12));
    assert_eq!(bus.read32(0x400), (384u32) << 16 | (-32768i16 as u16 as u32), "1.5 * 256; -200 * 256 clamps");
    c.execute(&mut bus, Inst(56 << 26 | 2 << 21 | 3 << 16 | 1 << 12));
    assert_eq!((c.fpr[2].ps0f(), c.fpr[2].ps1f()), (1.5, -128.0));
    // W = 1: one value, ps1 = 1.0
    c.execute(&mut bus, Inst(56 << 26 | 4 << 21 | 3 << 16 | 1 << 15 | 1 << 12));
    assert_eq!((c.fpr[4].ps0f(), c.fpr[4].ps1f()), (1.5, 1.0));
}

#[test]
fn system_call_and_rfi() {
    // sc ; (0xC00:) rfi
    let (mut c, mut bus) = machine(&[17 << 26 | 2]);
    bus.write32(0xC00, 19 << 26 | 50 << 1);
    c.msr |= MSR_EE | MSR_PR;
    run(&mut c, &mut bus, 1);
    assert_eq!(c.pc, 0xC00);
    assert_eq!(c.spr[SPR_SRR0], 0x104, "sc: SRR0 is the next instruction");
    assert_eq!(c.msr & (MSR_EE | MSR_PR), 0, "the handler runs supervisor, interrupts off");
    assert_eq!(c.spr[SPR_SRR1] & MSR_EE, MSR_EE);
    run(&mut c, &mut bus, 1);
    assert_eq!(c.pc, 0x104);
    assert_eq!(c.msr & (MSR_EE | MSR_PR), MSR_EE | MSR_PR, "rfi restores the MSR");
}

#[test]
fn program_exceptions() {
    // user mode: mfmsr is privileged (SRR0 = the instruction, SRR1 cause)
    let (mut c, mut bus) = machine(&[x31(3, 0, 0, 83)]);
    c.msr |= MSR_PR;
    run(&mut c, &mut bus, 1);
    assert_eq!(c.pc, 0x700);
    assert_eq!(c.spr[SPR_SRR0], 0x100);
    assert_eq!(c.spr[SPR_SRR1] & PROG_PRIVILEGED, PROG_PRIVILEGED);
    // tweq r3,r3 traps
    let (mut c, mut bus) = machine(&[x31(4, 3, 3, 4)]);
    run(&mut c, &mut bus, 1);
    assert_eq!((c.pc, c.spr[SPR_SRR1] & PROG_TRAP), (0x700, PROG_TRAP));
    // a paired single without HID2.PSE is illegal
    let (mut c, mut bus) = machine(&[4 << 26 | 1 << 21 | 2 << 11 | 72 << 1]);
    run(&mut c, &mut bus, 1);
    assert_eq!((c.pc, c.spr[SPR_SRR1] & PROG_ILLEGAL), (0x700, PROG_ILLEGAL));
    // an FP instruction with MSR.FP clear: FP unavailable
    let (mut c, mut bus) = machine(&[63 << 26 | 1 << 21 | 2 << 11 | 72 << 1]);
    c.msr = 0;
    run(&mut c, &mut bus, 1);
    assert_eq!((c.pc, c.spr[SPR_SRR0]), (0x800, 0x100));
}

#[test]
fn external_interrupts_wait_for_ee() {
    struct Irq(Ram, bool);
    impl GekkoBus for Irq {
        fn read8(&mut self, a: u32) -> u8 { self.0.read8(a) }
        fn read16(&mut self, a: u32) -> u16 { self.0.read16(a) }
        fn read32(&mut self, a: u32) -> u32 { self.0.read32(a) }
        fn write8(&mut self, a: u32, v: u8) { self.0.write8(a, v) }
        fn write16(&mut self, a: u32, v: u16) { self.0.write16(a, v) }
        fn write32(&mut self, a: u32, v: u32) { self.0.write32(a, v) }
        fn external_interrupt(&self) -> bool { self.1 }
    }
    let (mut c, ram) = machine(&[NOP, NOP, NOP]);
    let mut bus = Irq(ram, true);
    c.step(&mut bus);
    assert_eq!(c.pc, 0x104, "EE clear: not taken");
    c.msr |= MSR_EE;
    c.step(&mut bus);
    assert_eq!((c.pc, c.spr[SPR_SRR0]), (0x500, 0x104), "taken before the next instruction");
}

#[test]
fn decrementer_and_time_base() {
    let (mut c, mut bus) = machine(&[0x4800_0000]); // b . (spin)
    c.msr |= MSR_EE;
    bus.write32(0x900, 0x4800_0000);
    c.gpr[3] = 10;
    c.execute(&mut bus, Inst(mtspr(22, 3)));
    // 10 ticks of 12 cycles to reach 0, one more to go negative
    while c.cycles < 11 * TB_DIVIDER - 1 { c.step(&mut bus); }
    assert_eq!(c.pc, 0x100, "not yet");
    assert_eq!(c.decrementer(), 0);
    run(&mut c, &mut bus, 2);
    assert_eq!(c.pc, 0x900, "the decrementer exception");
    assert_eq!(c.decrementer(), 0xFFFF_FFFF);
    // the time base counts at the same rate; TBL_W / TBU_W set it
    c.gpr[4] = 0x100;
    c.execute(&mut bus, Inst(mtspr(284, 4)));
    let t0 = c.time_base();
    assert_eq!(t0 & 0xFFFF_FFFF, 0x100);
    c.cycles += 24;
    assert_eq!(c.time_base(), t0 + 2);
    c.execute(&mut bus, Inst(31 << 26 | 5 << 21 | spr_field(268) | 371 << 1)); // mftb r5
    assert_eq!(c.gpr[5], 0x102);
}

#[test]
fn bats_translate_and_faults_raise_dsi() {
    let mut c = Gekko::new();
    let mut bus = Ram::new(0x20_0000);
    // DBAT0: 80000000 -> 0, 2 MB (BL = 0xF), supervisor valid
    c.gpr[3] = 0x8000_0000 | 0xF << 2 | 2;
    c.gpr[4] = 0x0000_0002;
    c.execute(&mut bus, Inst(mtspr(537, 4)));
    c.execute(&mut bus, Inst(mtspr(536, 3)));
    c.msr |= MSR_DR;
    bus.write32(0x1234, 0xCAFE_F00D);
    c.gpr[1] = 0x8000_1234;
    c.execute(&mut bus, Inst(d(32, 5, 1, 0)));
    assert_eq!(c.gpr[5], 0xCAFE_F00D);
    // no BAT, no page table entry: DSI with DAR / DSISR
    c.gpr[1] = 0x4000_0000;
    c.execute(&mut bus, Inst(d(36, 5, 1, 0)));
    assert_eq!(c.exceptions & EXC_DSI, EXC_DSI);
    assert_eq!(c.spr[SPR_DAR], 0x4000_0000);
    assert_eq!(c.spr[SPR_DSISR], 1 << 30 | 1 << 25, "a page fault on a store");
}

#[test]
fn faults_are_counted_with_where_they_happened() {
    let mut c = Gekko::new();
    let mut bus = Ram::new(0x20_0000);
    c.pc = 0x100;
    c.msr |= MSR_DR;
    c.gpr[1] = 0x4000_0010;
    c.spr[SPR_LR] = 0x8000_4444;
    c.execute(&mut bus, Inst(d(32, 5, 1, 8)));
    assert_eq!(c.faults, 0, "counted when taken");
    assert!(c.check_exceptions());
    assert_eq!((c.faults, c.last_fault), (1, (0x300, 0x100, 0x4000_0018, 0x4000_0010, 0x8000_4444)));
    // an interrupt, a decrementer or FP unavailable is no fault
    c.msr |= MSR_EE;
    c.exceptions |= EXC_EXTERNAL;
    assert!(c.check_exceptions());
    c.exceptions |= EXC_FPU_UNAVAILABLE;
    assert!(c.check_exceptions());
    assert_eq!(c.faults, 1);
    c.exceptions |= EXC_PROGRAM;
    c.check_exceptions();
    c.exceptions |= EXC_ALIGNMENT;
    c.check_exceptions();
    c.exceptions |= EXC_ISI;
    c.check_exceptions();
    assert_eq!(c.faults, 4);
    assert_eq!(c.last_fault.0, 0x400);
}

#[test]
fn the_page_table_translates_and_marks_referenced_changed() {
    let mut c = Gekko::new();
    let mut bus = Ram::new(0x20_0000);
    // page table at 0x10000 (64 KB, mask 0); segment 0 = VSID 0x123
    c.spr[SPR_SDR1] = 0x0001_0000;
    c.sr[0] = 0x123;
    let ea = 0x0000_5000u32;
    let page_index = ea >> 12 & 0xFFFF;
    let hash = 0x123 ^ page_index;
    let pteg = 0x10000 | ((hash << 6) & 0xFFC0);
    bus.write32(pteg, 0x8000_0000 | 0x123 << 7 | (page_index >> 10));
    bus.write32(pteg + 4, 0x0008_0000 | 2); // RPN 0x80, PP = 2
    bus.write32(0x80_000 + 0x10, 0x1111_2222);
    c.msr |= MSR_DR;
    c.gpr[1] = ea + 0x10;
    c.execute(&mut bus, Inst(d(32, 3, 1, 0)));
    assert_eq!(c.gpr[3], 0x1111_2222);
    assert_eq!(bus.read32(pteg + 4) & 0x180, 0x100, "R set by the read");
    c.execute(&mut bus, Inst(d(36, 3, 1, 4)));
    assert_eq!(bus.read32(pteg + 4) & 0x180, 0x180, "C set by the write");
    assert_eq!(bus.read32(0x80_014), 0x1111_2222);
}

#[test]
fn instruction_fetch_faults_raise_isi() {
    let (mut c, mut bus) = machine(&[NOP]);
    c.msr |= MSR_IR; // no IBATs, no page table
    c.step(&mut bus);
    assert_eq!(c.pc, 0x400);
    assert_eq!(c.spr[SPR_SRR0], 0x100);
    assert_eq!(c.spr[SPR_SRR1] & 1 << 30, 1 << 30);
}

#[test]
fn locked_cache_dma_and_dcbz() {
    let mut c = Gekko::new();
    let mut bus = Ram::new(0x10_0000);
    for k in 0..64 { bus.write8(0x8000 + k, k as u8); }
    // DMAU: memory 0x8000, LEN_U 0; DMAL: cache 0xE0000100, LEN_L 1 (1 block), load, trigger
    c.gpr[3] = 0x8000;
    c.gpr[4] = 0xE000_0100 | 0x10 | 1 << 2 | 2;
    c.execute(&mut bus, Inst(mtspr(922, 3)));
    c.execute(&mut bus, Inst(mtspr(923, 4)));
    // (the test bus wraps the address: the cache lands at 0x100 of its 1 MB)
    assert_eq!(bus.read32(0xE000_0100 + 28), 0x1C1D_1E1F);
    assert_eq!(bus.read32(0xE000_0100 + 32), 0, "one block of 32 bytes");
    assert_eq!(c.spr[SPR_DMAL] & 2, 0, "T clears when done");
    // and back out: cache -> memory 0x9000
    c.gpr[3] = 0x9000;
    c.gpr[4] = 0xE000_0100 | 1 << 2 | 2;
    c.execute(&mut bus, Inst(mtspr(922, 3)));
    c.execute(&mut bus, Inst(mtspr(923, 4)));
    assert_eq!(bus.read32(0x9000 + 28), 0x1C1D_1E1F);
    // dcbz with the data cache enabled clears the whole 32-byte line
    c.spr[SPR_HID0] = HID0_DCE;
    c.gpr[5] = 0x8013;
    c.execute(&mut bus, Inst(x31(0, 0, 5, 1014)));
    assert!((0x8000..0x8020).all(|a| bus.read8(a) == 0));
    assert_eq!(bus.read8(0x8020), 0x20);
}

#[test]
fn spr_side_effects() {
    let mut c = Gekko::new();
    let mut bus = Ram::new(16);
    // XER through mtspr / mfspr
    c.gpr[3] = 0xE000_007F;
    c.execute(&mut bus, Inst(mtspr(1, 3)));
    assert_eq!((c.xer_ca, c.xer_so_ov, c.xer_stringctrl), (1, 3, 0x7F));
    c.execute(&mut bus, Inst(mfspr(4, 1)));
    assert_eq!(c.gpr[4], 0xE000_007F);
    // HID2: DMAQL (24-27) stays; PVR can't be written
    c.gpr[3] = 0xFFFF_FFFF;
    c.execute(&mut bus, Inst(mtspr(920, 3)));
    assert_eq!(c.spr[SPR_HID2], 0xF0FF_0000);
    c.execute(&mut bus, Inst(mtspr(287, 3)));
    assert_eq!(c.spr[SPR_PVR], 0x0008_3214);
}

#[test]
fn divides_cost_their_cycles() {
    let (mut c, mut bus) = machine(&[x31(3, 4, 5, 491), NOP]);
    c.gpr[4] = 100;
    c.gpr[5] = 7;
    assert_eq!(c.step(&mut bus), 40);
    assert_eq!(c.gpr[3], 14);
    assert_eq!(c.step(&mut bus), 1);
}

#[test]
fn bdz_branches_when_the_count_reaches_zero() {
    // li r3,2 ; mtctr r3 ; bdz +8 (CTR 1: falls through) ; bdz +8 (CTR 0: taken) ; li r4,1 ; li r5,2
    let bdz = 16 << 26 | 18 << 21 | 8;
    let prog = [d(14, 3, 0, 2), mtspr(9, 3), bdz, bdz, d(14, 4, 0, 1), d(14, 5, 0, 2)];
    let (mut c, mut bus) = machine(&prog);
    run(&mut c, &mut bus, 4);
    assert_eq!(c.pc, 0x100 + 5 * 4, "second bdz taken");
    assert_eq!(c.ctr(), 0);
}

#[test]
fn a_bat_maps_its_whole_block() {
    let mut c = Gekko::new();
    let mut bus = Ram::new(0x40_0000);
    // DBAT1: C0000000 -> 0, 2 MB
    c.spr[538] = 0xC000_0000 | 0xF << 2 | 2;
    c.spr[539] = 0x0000_002A; // WIMG = I + G
    c.rebuild_bats();
    c.msr |= MSR_DR;
    bus.write32(0x1A_5678, 0x0BAD_CAFE);
    c.gpr[1] = 0xC01A_5678;
    c.execute(&mut bus, Inst(d(32, 3, 1, 0)));
    assert_eq!(c.gpr[3], 0x0BAD_CAFE, "13 granules in");
    c.gpr[1] = 0xC020_0000;
    c.execute(&mut bus, Inst(d(32, 3, 1, 0)));
    assert_eq!(c.exceptions & EXC_DSI, EXC_DSI, "just past the block");
}
