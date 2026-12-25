//! IBM Gekko (GameCube, 486 MHz): 32-bit PowerPC 750CXe with paired singles, quantised
//! loads / stores, the locked cache and its DMA. Interpreter after Dolphin's
//! (Source/Core/Core/PowerPC/Interpreter, PowerPC.cpp, MMU.cpp; GPL-2.0-or-later, Dolphin
//! Emulator Project), including its FPU behaviour (Interpreter_FPUtils.h, Common/FloatUtils).
//!
//! Registers: CR is kept as the architected 32-bit word (field 0 in the top nibble); XER as
//! its parts (CA, SO / OV, the string byte count); each FPR as two 64-bit doubles (ps0 /
//! ps1). Translation (BATs and the hashed page table) happens here; the bus sees physical
//! addresses only. The time base and decrementer tick once every 12 CPU cycles (the bus
//! clock / 4).
//!
//! Not emulated: the caches (as Dolphin by default), FPSCR rounding modes other than
//! round-to-nearest for arithmetic (fctiw honours RN), the TLB (every page-table lookup
//! walks the table), performance monitors.

#![allow(dead_code)] // (until the GameCube system, stage 2, uses all of it)

mod branch;
mod fpu;
mod integer;
pub mod jit;
mod loadstore;
pub mod mmu;
mod paired;
mod system;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

pub use mmu::BatTables;

/// The physical side: RAM, the hardware registers, the locked cache at E0000000 and the
/// write-gather pipe (0C008000). Addresses need not be aligned.
pub trait GekkoBus {
    fn read8(&mut self, pa: u32) -> u8;
    fn read16(&mut self, pa: u32) -> u16;
    fn read32(&mut self, pa: u32) -> u32;
    fn read64(&mut self, pa: u32) -> u64 {
        (self.read32(pa) as u64) << 32 | self.read32(pa.wrapping_add(4)) as u64
    }
    fn write8(&mut self, pa: u32, v: u8);
    fn write16(&mut self, pa: u32, v: u16);
    fn write32(&mut self, pa: u32, v: u32);
    fn write64(&mut self, pa: u32, v: u64) {
        self.write32(pa, (v >> 32) as u32);
        self.write32(pa.wrapping_add(4), v as u32);
    }
    /// an instruction fetch
    fn fetch(&mut self, pa: u32) -> u32 { self.read32(pa) }
    /// the processor interface's interrupt line
    fn external_interrupt(&self) -> bool { false }
    /// mtspr WPAR: the write-gather pipe drops what it holds (GX's GXResetWriteGatherPipe,
    /// at the start of every display list)
    fn reset_gather_pipe(&mut self) {}
}

// exception bits (Dolphin's order of priority in check_exceptions)
pub const EXC_DECREMENTER: u32 = 0x001;
pub const EXC_SYSCALL: u32 = 0x002;
pub const EXC_EXTERNAL: u32 = 0x004;
pub const EXC_DSI: u32 = 0x008;
pub const EXC_ISI: u32 = 0x010;
pub const EXC_ALIGNMENT: u32 = 0x020;
pub const EXC_FPU_UNAVAILABLE: u32 = 0x040;
pub const EXC_PROGRAM: u32 = 0x080;

// program exception causes (SRR1)
pub const PROG_FP: u32 = 1 << (31 - 11);
pub const PROG_ILLEGAL: u32 = 1 << (31 - 12);
pub const PROG_PRIVILEGED: u32 = 1 << (31 - 13);
pub const PROG_TRAP: u32 = 1 << (31 - 14);

// MSR bits
pub const MSR_LE: u32 = 1 << 0;
pub const MSR_RI: u32 = 1 << 1;
pub const MSR_DR: u32 = 1 << 4;
pub const MSR_IR: u32 = 1 << 5;
pub const MSR_IP: u32 = 1 << 6;
pub const MSR_FE1: u32 = 1 << 8;
pub const MSR_FE0: u32 = 1 << 11;
pub const MSR_FP: u32 = 1 << 13;
pub const MSR_PR: u32 = 1 << 14;
pub const MSR_EE: u32 = 1 << 15;
pub const MSR_ILE: u32 = 1 << 16;

// SPRs
pub const SPR_XER: usize = 1;
pub const SPR_LR: usize = 8;
pub const SPR_CTR: usize = 9;
pub const SPR_DSISR: usize = 18;
pub const SPR_DAR: usize = 19;
pub const SPR_DEC: usize = 22;
pub const SPR_SDR1: usize = 25;
pub const SPR_SRR0: usize = 26;
pub const SPR_SRR1: usize = 27;
pub const SPR_TL: usize = 268;
pub const SPR_TU: usize = 269;
pub const SPR_SPRG0: usize = 272;
pub const SPR_EAR: usize = 282;
pub const SPR_TL_W: usize = 284;
pub const SPR_TU_W: usize = 285;
pub const SPR_PVR: usize = 287;
pub const SPR_IBAT0U: usize = 528;
pub const SPR_DBAT0U: usize = 536;
pub const SPR_GQR0: usize = 912;
pub const SPR_HID2: usize = 920;
pub const SPR_WPAR: usize = 921;
pub const SPR_DMAU: usize = 922;
pub const SPR_DMAL: usize = 923;
pub const SPR_ECID_U: usize = 924;
pub const SPR_ECID_M: usize = 925;
pub const SPR_ECID_L: usize = 926;
pub const SPR_UPMC1: usize = 937;
pub const SPR_UPMC2: usize = 938;
pub const SPR_UPMC3: usize = 941;
pub const SPR_UPMC4: usize = 942;
pub const SPR_PMC1: usize = 953;
pub const SPR_PMC2: usize = 954;
pub const SPR_PMC3: usize = 957;
pub const SPR_PMC4: usize = 958;
pub const SPR_HID0: usize = 1008;
pub const SPR_HID1: usize = 1009;
pub const SPR_IABR: usize = 1010;
pub const SPR_THRM1: usize = 1020;
pub const SPR_THRM2: usize = 1021;
pub const SPR_THRM3: usize = 1022;

// HID0 / HID2 bits
pub const HID0_DCE: u32 = 1 << 14;
pub const HID0_ICFI: u32 = 1 << 11;
pub const HID2_LCE: u32 = 1 << 28;
pub const HID2_PSE: u32 = 1 << 29;
pub const HID2_WPE: u32 = 1 << 30;
pub const HID2_LSQE: u32 = 1 << 31;

/// CPU cycles per time base / decrementer tick
pub const TB_DIVIDER: u64 = 12;

/// one FPR: two doubles (paired singles keep their singles as doubles too)
#[derive(Clone, Copy, Default, PartialEq, Debug, Serialize, Deserialize)]
pub struct Fpr {
    pub ps0: u64,
    pub ps1: u64,
}

impl Fpr {
    pub fn ps0f(&self) -> f64 { f64::from_bits(self.ps0) }
    pub fn ps1f(&self) -> f64 { f64::from_bits(self.ps1) }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Gekko {
    pub gpr: [u32; 32],
    pub fpr: [Fpr; 32],
    pub cr: u32,
    pub xer_ca: u32,
    /// SO << 1 | OV
    pub xer_so_ov: u32,
    /// the string byte count (bits 0-6) and compare byte (8-15)
    pub xer_stringctrl: u32,
    pub fpscr: u32,
    pub msr: u32,
    pub sr: [u32; 16],
    #[serde(with = "serde_big_array")]
    pub spr: [u32; 1024],
    pub pc: u32,
    pub npc: u32,
    /// pending exceptions (EXC_*)
    pub exceptions: u32,
    /// Faults taken (ISI, DSI, alignment, program: what a game doesn't do when it runs
    /// right), and the last: (vector, pc, DAR, r1, LR) at the fault
    pub faults: u64,
    pub last_fault: (u32, u32, u32, u32, u32),
    pub reserve: bool,
    pub reserve_address: u32,
    /// CPU cycles since power on
    pub cycles: u64,
    /// the time base is tb_base + cycles / 12
    tb_base: u64,
    /// the decrementer was `dec_value` at cycle `dec_cycle`
    dec_value: u32,
    dec_cycle: u64,
    /// when the decrementer's top bit next goes from 0 to 1
    dec_fire: Option<u64>,
    #[serde(skip)]
    pub bats: BatTables,
    /// the instruction being executed (for the debugger / traces)
    pub last_inst: u32,
    /// counts changes to address translation (BATs, segment registers, SDR1, tlbie): the
    /// JIT's blocks were made for one
    #[serde(skip)]
    pub mmu_gen: u32,
}

mod serde_big_array {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(a: &[u32; 1024], s: S) -> Result<S::Ok, S::Error> { a.as_slice().serialize(s) }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<[u32; 1024], D::Error> {
        let v: Vec<u32> = Vec::deserialize(d)?;
        v.try_into().map_err(|_| serde::de::Error::custom("SPR file size"))
    }
}

impl Default for Gekko {
    fn default() -> Self { Self::new() }
}

/// The fields of an instruction word
#[derive(Clone, Copy)]
pub struct Inst(pub u32);

impl Inst {
    #[inline] pub fn opcd(self) -> u32 { self.0 >> 26 }
    #[inline] pub fn rd(self) -> usize { (self.0 >> 21 & 31) as usize }
    #[inline] pub fn rs(self) -> usize { self.rd() }
    #[inline] pub fn ra(self) -> usize { (self.0 >> 16 & 31) as usize }
    #[inline] pub fn rb(self) -> usize { (self.0 >> 11 & 31) as usize }
    #[inline] pub fn rc_reg(self) -> usize { (self.0 >> 6 & 31) as usize }
    #[inline] pub fn simm(self) -> u32 { self.0 as u16 as i16 as i32 as u32 }
    #[inline] pub fn uimm(self) -> u32 { self.0 & 0xFFFF }
    #[inline] pub fn rc(self) -> bool { self.0 & 1 != 0 }
    #[inline] pub fn oe(self) -> bool { self.0 >> 10 & 1 != 0 }
    #[inline] pub fn subop10(self) -> u32 { self.0 >> 1 & 0x3FF }
    #[inline] pub fn subop5(self) -> u32 { self.0 >> 1 & 31 }
    #[inline] pub fn sh(self) -> u32 { self.0 >> 11 & 31 }
    #[inline] pub fn mb(self) -> u32 { self.0 >> 6 & 31 }
    #[inline] pub fn me(self) -> u32 { self.0 >> 1 & 31 }
    #[inline] pub fn crfd(self) -> u32 { self.0 >> 23 & 7 }
    #[inline] pub fn crfs(self) -> u32 { self.0 >> 18 & 7 }
    /// psq_l / psq_st: W, I and the 12-bit displacement
    #[inline] pub fn ps_w(self) -> bool { self.0 >> 15 & 1 != 0 }
    #[inline] pub fn ps_i(self) -> usize { (self.0 >> 12 & 7) as usize }
    #[inline] pub fn ps_d(self) -> u32 { (((self.0 & 0xFFF) << 20) as i32 >> 20) as u32 }
    /// psq_lx / psq_stx: W and I
    #[inline] pub fn ps_wx(self) -> bool { self.0 >> 10 & 1 != 0 }
    #[inline] pub fn ps_ix(self) -> usize { (self.0 >> 7 & 7) as usize }
}

/// rlwinm & co: the mask from bit MB to bit ME (PowerPC numbering), wrapping
pub fn rotation_mask(mb: u32, me: u32) -> u32 {
    let begin = 0xFFFF_FFFFu32 >> mb;
    let end = 0x7FFF_FFFFu32 >> me;
    let mask = begin ^ end;
    if me < mb { !mask } else { mask }
}

impl Gekko {
    pub fn new() -> Self {
        let mut g = Self::blank(BatTables::default());
        g.reset();
        g
    }

    fn blank(bats: BatTables) -> Self {
        Gekko {
            gpr: [0; 32], fpr: [Fpr::default(); 32], cr: 0, xer_ca: 0, xer_so_ov: 0, xer_stringctrl: 0,
            fpscr: 0, msr: 0, sr: [0; 16], spr: [0; 1024], pc: 0xFFF0_0100, npc: 0xFFF0_0100, exceptions: 0, faults: 0, last_fault: (0, 0, 0, 0, 0),
            reserve: false, reserve_address: 0, cycles: 0, tb_base: 0, dec_value: 0xFFFF_FFFF, dec_cycle: 0, dec_fire: None,
            bats, last_inst: 0, mmu_gen: 0,
        }
    }

    /// Power on: as Dolphin's ResetRegisters (the PVR / ECID / HID1 values of a GameCube).
    pub fn reset(&mut self) {
        let bats = std::mem::take(&mut self.bats);
        *self = Self::blank(bats);
        self.spr[SPR_PVR] = 0x0008_3214;
        self.spr[SPR_HID1] = 0x8000_0000;
        self.spr[SPR_ECID_U] = 0x0d96_e200;
        self.spr[SPR_ECID_M] = 0x1840_c00d;
        self.spr[SPR_ECID_L] = 0x82bb_08e8;
        self.msr = 0x40; // IP: vectors at FFF0xxxx
        self.rebuild_bats();
    }

    /// The BAT lookup tables from the BAT registers (after a state load, say).
    pub fn rebuild_bats(&mut self) {
        let (spr, bats) = (&self.spr, &mut self.bats);
        bats.update_dbats(spr);
        bats.update_ibats(spr);
        self.mmu_gen = self.mmu_gen.wrapping_add(1);
    }

    // ---- CR / XER ----

    #[inline]
    pub fn cr_field(&self, n: u32) -> u32 { self.cr >> (28 - 4 * n) & 0xF }
    #[inline]
    pub fn set_cr_field(&mut self, n: u32, v: u32) {
        let sh = 28 - 4 * n;
        self.cr = (self.cr & !(0xF << sh)) | (v & 0xF) << sh;
    }
    #[inline]
    pub fn cr_bit(&self, b: u32) -> u32 { self.cr >> (31 - b) & 1 }
    #[inline]
    pub fn set_cr_bit(&mut self, b: u32, v: u32) {
        let m = 1 << (31 - b);
        if v & 1 != 0 { self.cr |= m } else { self.cr &= !m }
    }
    #[inline]
    pub fn xer_so(&self) -> u32 { self.xer_so_ov >> 1 }
    #[inline]
    pub fn set_xer_ov(&mut self, ov: bool) {
        self.xer_so_ov = (self.xer_so_ov & 2) | ov as u32;
        if ov { self.xer_so_ov |= 2; }
    }
    pub fn xer(&self) -> u32 { self.xer_stringctrl | self.xer_ca << 29 | self.xer_so_ov << 30 }
    pub fn set_xer(&mut self, v: u32) {
        self.xer_stringctrl = (v & 0x7F) | (v & 0xFF00);
        self.xer_ca = v >> 29 & 1;
        self.xer_so_ov = v >> 30 & 3;
    }
    /// CR0 from a result: LT / GT / EQ, and SO from XER
    #[inline]
    pub fn update_cr0(&mut self, v: u32) {
        let f = if (v as i32) < 0 { 8 } else if v == 0 { 2 } else { 4 };
        self.set_cr_field(0, f | self.xer_so());
    }
    /// CR1 from FPSCR FX FEX VX OX
    #[inline]
    pub fn update_cr1(&mut self) { self.set_cr_field(1, self.fpscr >> 28); }

    pub fn lr(&self) -> u32 { self.spr[SPR_LR] }
    pub fn ctr(&self) -> u32 { self.spr[SPR_CTR] }
    pub fn hid2(&self) -> u32 { self.spr[SPR_HID2] }

    pub fn program_exception(&mut self, cause: u32) {
        self.exceptions |= EXC_PROGRAM;
        self.spr[SPR_SRR1] = cause;
    }

    pub fn alignment_exception(&mut self, ea: u32) {
        self.exceptions |= EXC_ALIGNMENT;
        self.spr[SPR_DAR] = ea;
    }

    // ---- time base and decrementer ----

    pub fn time_base(&self) -> u64 { self.tb_base.wrapping_add(self.cycles / TB_DIVIDER) }

    pub fn set_time_base(&mut self, tb: u64) { self.tb_base = tb.wrapping_sub(self.cycles / TB_DIVIDER); }

    pub fn decrementer(&self) -> u32 {
        let ticks = (self.cycles - self.dec_cycle) / TB_DIVIDER;
        self.dec_value.wrapping_sub(ticks as u32)
    }

    pub fn set_decrementer(&mut self, v: u32) {
        // (counted from the last tick, so the period doesn't drift)
        self.dec_cycle = self.cycles - self.cycles % TB_DIVIDER;
        self.dec_value = v;
        self.dec_fire = if v & 0x8000_0000 == 0 {
            Some(self.dec_cycle + (v as u64 + 1) * TB_DIVIDER)
        } else {
            // it fires when it wraps all the way round to bit 31 set again
            Some(self.dec_cycle + (v as u64 - 0x7FFF_FFFF + 0x8000_0000) * TB_DIVIDER)
        };
    }

    /// cycles until something here (the decrementer) needs a look
    pub fn cycles_to_decrementer(&self) -> u64 {
        self.dec_fire.map_or(u64::MAX, |t| t.saturating_sub(self.cycles))
    }

    // ---- exceptions ----

    fn take_exception(&mut self, srr0: u32, srr1: u32, vector: u32) {
        if matches!(vector, 0x300 | 0x400 | 0x600 | 0x700) {
            self.faults += 1;
            self.last_fault = (vector, srr0, self.spr[SPR_DAR], self.gpr[1], self.spr[SPR_LR]);
        }
        self.spr[SPR_SRR0] = srr0;
        self.spr[SPR_SRR1] = srr1;
        if self.msr & MSR_ILE != 0 { self.msr |= MSR_LE } else { self.msr &= !MSR_LE }
        self.msr &= !0x04EF36;
        let base = if self.msr & MSR_IP != 0 { 0xFFF0_0000 } else { 0 };
        self.pc = base | vector;
        self.npc = self.pc;
    }

    /// Synchronous exceptions first, then (with MSR.EE) external / decrementer. As
    /// Dolphin's CheckExceptions / CheckExternalExceptions. Returns whether one was taken.
    pub fn check_exceptions(&mut self) -> bool {
        let e = self.exceptions;
        let m = self.msr & 0x87C0_FFFF;
        if e & EXC_ISI != 0 {
            self.exceptions &= !EXC_ISI;
            self.take_exception(self.npc, m | 1 << 30, 0x400);
        } else if e & EXC_PROGRAM != 0 {
            self.exceptions &= !EXC_PROGRAM;
            let srr1 = self.spr[SPR_SRR1] | m;
            self.take_exception(self.pc, srr1, 0x700);
        } else if e & EXC_SYSCALL != 0 {
            self.exceptions &= !EXC_SYSCALL;
            self.take_exception(self.npc, m, 0xC00);
        } else if e & EXC_FPU_UNAVAILABLE != 0 {
            self.exceptions &= !EXC_FPU_UNAVAILABLE;
            self.take_exception(self.pc, m, 0x800);
        } else if e & EXC_DSI != 0 {
            self.exceptions &= !EXC_DSI;
            self.take_exception(self.pc, m, 0x300);
        } else if e & EXC_ALIGNMENT != 0 {
            self.exceptions &= !EXC_ALIGNMENT;
            self.take_exception(self.pc, m, 0x600);
        } else {
            return self.check_external_exceptions();
        }
        true
    }

    pub fn check_external_exceptions(&mut self) -> bool {
        if self.exceptions == 0 || self.msr & MSR_EE == 0 { return false; }
        let vector = if self.exceptions & EXC_EXTERNAL != 0 {
            self.exceptions &= !EXC_EXTERNAL;
            0x500
        } else if self.exceptions & EXC_DECREMENTER != 0 {
            self.exceptions &= !EXC_DECREMENTER;
            0x900
        } else {
            return false;
        };
        let m = self.msr & 0x87C0_FFFF;
        self.take_exception(self.npc, m, vector);
        true
    }

    // ---- running ----

    /// Run one instruction (or take a pending interrupt); returns the cycles it took.
    pub fn step<B: GekkoBus>(&mut self, bus: &mut B) -> u32 {
        if self.poll_interrupts(bus) { return 1; }
        self.npc = self.pc.wrapping_add(4);
        let inst = match self.fetch(bus, self.pc) {
            Some(i) => i,
            None => {
                // (ISI: SRR0 is the address that didn't translate)
                self.npc = self.pc;
                self.exceptions |= EXC_ISI;
                self.check_exceptions();
                self.cycles += 1;
                return 1;
            }
        };
        self.last_inst = inst;
        let i = Inst(inst);
        let cyc = cycles_of(i);
        if self.ps_illegal(i) {
            self.program_exception(PROG_ILLEGAL);
        } else if self.msr & MSR_FP == 0 && uses_fpu(i) {
            self.exceptions |= EXC_FPU_UNAVAILABLE;
        } else {
            self.execute(bus, i);
        }
        if self.exceptions & !(EXC_EXTERNAL | EXC_DECREMENTER) != 0 {
            self.check_exceptions();
        } else {
            self.pc = self.npc;
        }
        self.cycles += cyc as u64;
        cyc
    }

    /// The start of an instruction: the decrementer, the interrupt line, and with MSR.EE an
    /// interrupt taken (1 cycle). Returns whether one was.
    #[inline]
    pub fn poll_interrupts<B: GekkoBus>(&mut self, bus: &B) -> bool {
        if let Some(t) = self.dec_fire {
            if self.cycles >= t {
                self.exceptions |= EXC_DECREMENTER;
                // the next wrap is 2^32 ticks away
                self.dec_fire = Some(t + (1u64 << 32) * TB_DIVIDER);
            }
        }
        if bus.external_interrupt() { self.exceptions |= EXC_EXTERNAL; } else { self.exceptions &= !EXC_EXTERNAL; }
        if self.exceptions & (EXC_EXTERNAL | EXC_DECREMENTER) != 0 && self.msr & MSR_EE != 0 {
            self.npc = self.pc;
            if self.check_external_exceptions() {
                self.cycles += 1;
                return true;
            }
        }
        false
    }

    /// One instruction at `pc` (the JIT's calls into the interpreter), as `step` after the
    /// fetch, without the cycle count: true when the code must leave the straight line (an
    /// exception taken: the PC is its handler; or a branch: the PC is its target).
    pub(super) fn exec_one<B: GekkoBus>(&mut self, bus: &mut B, inst: u32) -> bool {
        self.npc = self.pc.wrapping_add(4);
        self.last_inst = inst;
        let i = Inst(inst);
        if self.ps_illegal(i) {
            self.program_exception(PROG_ILLEGAL);
        } else if self.msr & MSR_FP == 0 && uses_fpu(i) {
            self.exceptions |= EXC_FPU_UNAVAILABLE;
        } else {
            self.execute(bus, i);
        }
        if self.exceptions & !(EXC_EXTERNAL | EXC_DECREMENTER) != 0 {
            self.check_exceptions();
            return true;
        }
        if self.npc != self.pc.wrapping_add(4) {
            self.pc = self.npc;
            return true;
        }
        false
    }

    /// Run until `cycles` reaches `until`.
    pub fn run<B: GekkoBus>(&mut self, bus: &mut B, until: u64) {
        while self.cycles < until { self.step(bus); }
    }

    fn ps_illegal(&self, i: Inst) -> bool {
        let op = i.opcd();
        let quantised = matches!(op, 56 | 57 | 60 | 61);
        let h = self.hid2();
        if h & HID2_PSE == 0 && (op == 4 || quantised) { return true; }
        h & HID2_PSE != 0 && h & HID2_LSQE == 0 && quantised
    }

    fn execute<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        match i.opcd() {
            3 => self.twi(i),
            4 => self.op4(bus, i),
            7 => self.mulli(i),
            8 => self.subfic(i),
            10 => self.cmpli(i),
            11 => self.cmpi(i),
            12 => self.addic(i, false),
            13 => self.addic(i, true),
            14 => self.addi(i),
            15 => self.addis(i),
            16 => self.bcx(i),
            17 => self.sc(),
            18 => self.bx(i),
            19 => self.op19(i),
            20 => self.rlwimix(i),
            21 => self.rlwinmx(i),
            23 => self.rlwnmx(i),
            24 => self.gpr[i.ra()] = self.gpr[i.rs()] | i.uimm(),
            25 => self.gpr[i.ra()] = self.gpr[i.rs()] | i.uimm() << 16,
            26 => self.gpr[i.ra()] = self.gpr[i.rs()] ^ i.uimm(),
            27 => self.gpr[i.ra()] = self.gpr[i.rs()] ^ i.uimm() << 16,
            28 => { let v = self.gpr[i.rs()] & i.uimm(); self.gpr[i.ra()] = v; self.update_cr0(v); }
            29 => { let v = self.gpr[i.rs()] & i.uimm() << 16; self.gpr[i.ra()] = v; self.update_cr0(v); }
            31 => self.op31(bus, i),
            32..=55 => self.load_store_d(bus, i),
            56 | 57 | 60 | 61 => self.psq_d(bus, i),
            59 => self.op59(i),
            63 => self.op63(i),
            _ => self.program_exception(PROG_ILLEGAL),
        }
    }

    fn op4<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        let x = i.subop10();
        match x {
            0 => self.ps_cmp(i, false, false),
            32 => self.ps_cmp(i, true, false),
            64 => self.ps_cmp(i, false, true),
            96 => self.ps_cmp(i, true, true),
            40 | 72 | 136 | 264 => self.ps_move(i, x),
            528 | 560 | 592 | 624 => self.ps_merge(i, x),
            1014 => self.dcbz_l(bus, i),
            _ => match x & 0x3F {
                6 | 7 | 38 | 39 => self.psq_x(bus, i),
                _ => match x & 31 {
                    10..=15 | 18 | 20 | 21 | 23 | 24 | 25 | 26 | 28..=31 => self.ps_arith(i),
                    _ => self.program_exception(PROG_ILLEGAL),
                },
            },
        }
    }

    fn op19(&mut self, i: Inst) {
        match i.subop10() {
            0 => self.set_cr_field(i.crfd(), self.cr_field(i.crfs())),
            16 => self.bclrx(i),
            33 | 129 | 193 | 225 | 257 | 289 | 417 | 449 => self.cr_logic(i),
            50 => self.rfi(),
            150 => {} // isync
            528 => self.bcctrx(i),
            _ => self.program_exception(PROG_ILLEGAL),
        }
    }

    fn op31<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        match i.subop10() {
            0 => self.cmp(i),
            4 => self.tw(i),
            8 | 520 => self.subfcx(i),
            10 | 522 => self.addcx(i),
            11 => self.mulhwux(i),
            19 => self.gpr[i.rd()] = self.cr,
            24 => self.slwx(i),
            26 => self.logic(i, |s, _| s.leading_zeros()),
            28 => self.logic(i, |s, b| s & b),
            32 => self.cmpl(i),
            40 | 552 => self.subfx(i),
            60 => self.logic(i, |s, b| s & !b),
            75 => self.mulhwx(i),
            83 => self.mfmsr(i),
            104 | 616 => self.negx(i),
            124 => self.logic(i, |s, b| !(s | b)),
            136 | 648 => self.subfex(i),
            138 | 650 => self.addex(i),
            144 => self.mtcrf(i),
            146 => self.mtmsr(i),
            200 | 712 => self.subfzex(i),
            202 | 714 => self.addzex(i),
            210 | 242 => self.mtsr(i),
            232 | 744 => self.subfmex(i),
            234 | 746 => self.addmex(i),
            235 | 747 => self.mullwx(i),
            266 | 778 => self.addx(i),
            284 => self.logic(i, |s, b| !(s ^ b)),
            316 => self.logic(i, |s, b| s ^ b),
            339 | 371 => self.mfspr(i),
            412 => self.logic(i, |s, b| s | !b),
            444 => self.logic(i, |s, b| s | b),
            459 | 971 => self.divwux(i),
            467 => self.mtspr(bus, i),
            476 => self.logic(i, |s, b| !(s & b)),
            491 | 1003 => self.divwx(i),
            512 => self.mcrxr(i),
            536 => self.srwx(i),
            595 | 659 => self.mfsr(i),
            598 | 854 => {} // sync, eieio
            792 => self.srawx(i),
            824 => self.srawix(i),
            922 => self.logic(i, |s, _| s as u16 as i16 as i32 as u32),
            954 => self.logic(i, |s, _| s as u8 as i8 as i32 as u32),
            306 | 566 | 470 => self.supervisor_nop(i), // tlbie, tlbsync, dcbi
            54 | 86 | 246 | 278 | 982 => {} // dcbst, dcbf, dcbtst, dcbt, icbi
            758 => {} // dcba (not a Gekko instruction)
            _ => self.load_store_x(bus, i),
        }
    }

    fn supervisor_nop(&mut self, i: Inst) {
        if self.msr & MSR_PR != 0 { return self.program_exception(PROG_PRIVILEGED); }
        // tlbie: (there's no TLB, but the JIT's blocks follow the translation)
        if i.subop10() == 306 { self.mmu_gen = self.mmu_gen.wrapping_add(1); }
    }

    fn op59(&mut self, i: Inst) {
        match i.subop5() {
            18 | 20 | 21 | 24 | 25 | 28 | 29 | 30 | 31 => self.fp_single(i),
            _ => self.program_exception(PROG_ILLEGAL),
        }
    }

    fn op63(&mut self, i: Inst) {
        match i.subop10() {
            0 | 32 => self.fcmp(i),
            12 | 14 | 15 | 40 | 72 | 136 | 264 => self.fp_misc(i),
            38 | 64 | 70 | 134 | 583 | 711 => self.fpscr_op(i),
            _ => match i.subop5() {
                18 | 20 | 21 | 23 | 25 | 26 | 28 | 29 | 30 | 31 => self.fp_double(i),
                _ => self.program_exception(PROG_ILLEGAL),
            },
        }
    }
}

/// Dolphin's cycle counts (PPCTables.cpp); 1 for everything not listed
pub fn cycles_of(i: Inst) -> u32 {
    match i.opcd() {
        7 => 3,
        17 => 2,
        46 | 47 => 11,
        4 => match i.subop10() & 31 {
            18 => 17,
            26 => 2,
            _ => 1,
        },
        19 if i.subop10() == 50 => 2,
        31 => match i.subop10() {
            491 | 1003 | 459 | 971 => 40,
            75 | 11 | 235 | 747 => 5,
            54 | 86 | 470 | 758 | 1014 => 5,
            246 | 278 => 2,
            467 => 2,
            595 | 659 => 3,
            4 => 2,
            598 => 3,
            982 => 4,
            _ => 1,
        },
        59 if i.subop5() == 18 => 17,
        63 => match i.subop10() {
            70 | 38 | 134 | 711 => 3,
            _ if i.subop5() == 18 => 31,
            _ => 1,
        },
        _ => 1,
    }
}

/// Whether the instruction needs MSR.FP (else: FPU unavailable)
pub fn uses_fpu(i: Inst) -> bool {
    match i.opcd() {
        4 => i.subop10() != 1014,
        48..=61 | 63 => true,
        31 => matches!(i.subop10(), 535 | 567 | 599 | 631 | 663 | 695 | 727 | 759 | 983),
        _ => false,
    }
}
