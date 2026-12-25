//! SPRs, the MSR, segment registers, CR moves and the FPSCR instructions; the locked
//! cache DMA (DMAU / DMAL). After Dolphin's Interpreter_SystemRegisters.cpp.

use super::fpu::{FPSCR_ANY_X, FPSCR_FX, FPSCR_MASK};
use super::*;

/// The locked cache sits at physical E0000000 (16 KB used, 256 KB of address space)
pub const LOCKED_CACHE_BASE: u32 = 0xE000_0000;

impl Gekko {
    fn privileged(&mut self) -> bool {
        if self.msr & MSR_PR != 0 {
            self.program_exception(PROG_PRIVILEGED);
            return true;
        }
        false
    }

    pub(super) fn mfmsr(&mut self, i: Inst) {
        if self.privileged() { return; }
        self.gpr[i.rd()] = self.msr;
    }

    pub(super) fn mtmsr(&mut self, i: Inst) {
        if self.privileged() { return; }
        self.msr = self.gpr[i.rs()];
        self.check_fp_exceptions();
    }

    /// mtsr / mtsrin (and mfsr / mfsrin through `mfsr`)
    pub(super) fn mtsr(&mut self, i: Inst) {
        if self.privileged() { return; }
        let n = if i.subop10() == 210 { i.ra() & 15 } else { (self.gpr[i.rb()] >> 28) as usize };
        self.sr[n] = self.gpr[i.rs()];
        self.mmu_gen = self.mmu_gen.wrapping_add(1);
    }

    pub(super) fn mfsr(&mut self, i: Inst) {
        if self.privileged() { return; }
        let n = if i.subop10() == 595 { i.ra() & 15 } else { (self.gpr[i.rb()] >> 28) as usize };
        self.gpr[i.rd()] = self.sr[n];
    }

    pub(super) fn mtcrf(&mut self, i: Inst) {
        let crm = i.0 >> 12 & 0xFF;
        let mut mask = 0u32;
        for k in 0..8 { if crm & 1 << k != 0 { mask |= 0xF << (k * 4); } }
        self.cr = (self.cr & !mask) | (self.gpr[i.rs()] & mask);
    }

    pub(super) fn mcrxr(&mut self, i: Inst) {
        self.set_cr_field(i.crfd(), self.xer() >> 28);
        self.xer_ca = 0;
        self.xer_so_ov = 0;
    }

    fn spr_index(i: Inst) -> usize {
        let f = i.0 >> 11 & 0x3FF;
        ((f & 31) << 5 | f >> 5) as usize
    }

    /// mfspr / mftb
    pub(super) fn mfspr(&mut self, i: Inst) {
        let n = Self::spr_index(i);
        if self.msr & MSR_PR != 0 && !matches!(n, SPR_XER | SPR_LR | SPR_CTR | SPR_TL | SPR_TU) {
            return self.program_exception(PROG_PRIVILEGED);
        }
        let v = match n {
            SPR_DEC => self.decrementer(),
            SPR_TL => self.time_base() as u32,
            SPR_TU => (self.time_base() >> 32) as u32,
            SPR_XER => self.xer(),
            SPR_UPMC1 => self.spr[SPR_PMC1],
            SPR_UPMC2 => self.spr[SPR_PMC2],
            SPR_UPMC3 => self.spr[SPR_PMC3],
            SPR_UPMC4 => self.spr[SPR_PMC4],
            SPR_IABR => self.spr[n] & !1,
            // (WPAR bit 0: the gather pipe has data; the bus owns the pipe, so never)
            SPR_WPAR => self.spr[n] & !1,
            _ => self.spr[n],
        };
        self.gpr[i.rd()] = v;
    }

    pub(super) fn mtspr<B: GekkoBus>(&mut self, bus: &mut B, i: Inst) {
        let n = Self::spr_index(i);
        if self.msr & MSR_PR != 0 && !matches!(n, SPR_XER | SPR_LR | SPR_CTR) {
            return self.program_exception(PROG_PRIVILEGED);
        }
        let v = self.gpr[i.rs()];
        let old = self.spr[n];
        self.spr[n] = v;
        match n {
            SPR_TL | SPR_TU | SPR_PVR => self.spr[n] = old, // read only
            SPR_TL_W => { let tb = self.time_base(); self.set_time_base((tb & !0xFFFF_FFFF) | v as u64); }
            SPR_TU_W => { let tb = self.time_base(); self.set_time_base((tb & 0xFFFF_FFFF) | (v as u64) << 32); }
            SPR_HID0 => if v & HID0_ICFI != 0 { self.spr[n] &= !HID0_ICFI },
            SPR_HID1 => self.spr[n] &= 0xF800_0000,
            // (as Dolphin: a write empties the gather pipe)
            SPR_WPAR => bus.reset_gather_pipe(),
            // (DMAQL, bits 24-27, is read only)
            SPR_HID2 => self.spr[n] = (v & 0xF0FF_0000) | (old & 0x0F00_0000),
            SPR_DMAL => {
                if v & 2 != 0 { self.locked_cache_dma(bus); }
                self.spr[n] &= !2;
            }
            SPR_DEC => {
                if old >> 31 == 0 && v >> 31 != 0 { self.exceptions |= EXC_DECREMENTER; }
                self.set_decrementer(v);
            }
            SPR_XER => self.set_xer(v),
            528..=543 => if old != v {
                let (spr, bats) = (&self.spr, &mut self.bats);
                if n >= SPR_DBAT0U { bats.update_dbats(spr) } else { bats.update_ibats(spr) }
                self.mmu_gen = self.mmu_gen.wrapping_add(1);
            },
            SPR_SDR1 => self.mmu_gen = self.mmu_gen.wrapping_add(1),
            SPR_THRM1 | SPR_THRM2 | SPR_THRM3 => {
                // a pretend 42 C die
                const TEMP: u32 = 42;
                let enabled = self.spr[SPR_THRM3] & 1 != 0;
                for r in [SPR_THRM1, SPR_THRM2] {
                    let t = self.spr[r];
                    let valid = t & 1 != 0;
                    let threshold = t >> 23 & 0x7F;
                    let tid = t >> 29 & 1 != 0;
                    let mut nt = t & !(3 << 30);
                    if enabled && valid {
                        let tin = if tid { TEMP < threshold } else { TEMP > threshold };
                        nt |= 1 << 30 | (tin as u32) << 31;
                    }
                    self.spr[r] = nt;
                }
            }
            _ => {}
        }
    }

    /// DMAL.T: copy blocks of 32 bytes between RAM and the locked cache
    fn locked_cache_dma<B: GekkoBus>(&mut self, bus: &mut B) {
        let dmau = self.spr[SPR_DMAU];
        let dmal = self.spr[SPR_DMAL];
        let mem = (dmau & !31) & 0x1FFF_FFFF;
        let lc = dmal & !31;
        let mut blocks = (dmau & 31) << 2 | (dmal >> 2 & 3);
        if blocks == 0 { blocks = 128; }
        let to_cache = dmal & 0x10 != 0;
        for k in (0..blocks * 32).step_by(4) {
            let c = LOCKED_CACHE_BASE | ((lc + k) & 0x3FFFF);
            if to_cache { let v = bus.read32(mem + k); bus.write32(c, v); } else { let v = bus.read32(c); bus.write32(mem + k, v); }
        }
    }

    /// mtfsb0 / mtfsb1 / mcrfs / mtfsfi / mffs / mtfsf
    pub(super) fn fpscr_op(&mut self, i: Inst) {
        match i.subop10() {
            70 => {
                self.fpscr &= !(0x8000_0000 >> i.rd());
                self.update_fp_exception_summary();
            }
            38 => {
                let b = 0x8000_0000u32 >> i.rd();
                if b & FPSCR_ANY_X != 0 { self.set_fp_exception(b) } else { self.fpscr |= b & FPSCR_MASK }
                self.update_fp_exception_summary();
            }
            64 => {
                let shift = 4 * (7 - i.crfs());
                let flags = self.fpscr >> shift & 0xF;
                self.fpscr &= !((0xF << shift) & (FPSCR_FX | FPSCR_ANY_X));
                self.update_fp_exception_summary();
                self.set_cr_field(i.crfd(), flags);
                return;
            }
            134 => {
                let field = i.crfd();
                let mask = 0xF000_0000u32 >> (4 * field);
                let imm = (i.0 << 16) & 0xF000_0000;
                self.fpscr = ((self.fpscr & !mask) | (imm >> (4 * field))) & FPSCR_MASK;
                self.update_fp_exception_summary();
            }
            583 => self.fpr[i.rd()].ps0 = 0xFFF8_0000_0000_0000 | self.fpscr as u64,
            _ => {
                // 711 mtfsf
                let fm = i.0 >> 17 & 0xFF;
                let mut m = 0u32;
                for k in 0..8 { if fm & 1 << k != 0 { m |= 0xF << (k * 4); } }
                self.fpscr = ((self.fpscr & !m) | (self.fpr[i.rb()].ps0 as u32 & m)) & FPSCR_MASK;
                self.update_fp_exception_summary();
            }
        }
        if i.rc() { self.update_cr1(); }
    }
}
