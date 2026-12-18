//! VR4300 System Control Coprocessor (COP0): registers, Count/Compare timer, and exceptions.

use serde::{Deserialize, Serialize};
use super::tlb::Tlb;

// COP0 register indices
pub const INDEX: usize = 0;
pub const RANDOM: usize = 1;
pub const ENTRYLO0: usize = 2;
pub const ENTRYLO1: usize = 3;
pub const CONTEXT: usize = 4;
pub const PAGEMASK: usize = 5;
pub const WIRED: usize = 6;
pub const BADVADDR: usize = 8;
pub const COUNT: usize = 9;
pub const ENTRYHI: usize = 10;
pub const COMPARE: usize = 11;
pub const STATUS: usize = 12;
pub const CAUSE: usize = 13;
pub const EPC: usize = 14;
pub const PRID: usize = 15;
pub const CONFIG: usize = 16;
pub const LLADDR: usize = 17;
pub const WATCHLO: usize = 18;
pub const WATCHHI: usize = 19;
pub const XCONTEXT: usize = 20;
pub const PARITYERR: usize = 26;
pub const CACHEERR: usize = 27;
pub const TAGLO: usize = 28;
pub const TAGHI: usize = 29;
pub const ERROREPC: usize = 30;

// Status register bit masks
pub const SR_IE: u32  = 1 << 0;
pub const SR_EXL: u32 = 1 << 1;
pub const SR_ERL: u32 = 1 << 2;
pub const SR_BEV: u32 = 1 << 22;
pub const SR_FR: u32  = 1 << 26;
pub const SR_CU0: u32 = 1 << 28;
pub const SR_CU1: u32 = 1 << 29;
pub const SR_CU2: u32 = 1 << 30;

// Cause register bit masks
pub const CAUSE_IP_MASK: u32 = 0xFF00;
pub const CAUSE_IP7: u32     = 1 << 15;
pub const CAUSE_BD: u32      = 1 << 31;

// Exception codes (Cause bits 6..2)
pub const EXC_INT: u32     = 0;
pub const EXC_MOD: u32     = 1;
pub const EXC_TLBL: u32    = 2;
pub const EXC_TLBS: u32    = 3;
pub const EXC_ADEL: u32    = 4;
pub const EXC_ADES: u32    = 5;
pub const EXC_SYSCALL: u32 = 8;
pub const EXC_BREAK: u32   = 9;
pub const EXC_RI: u32      = 10;
pub const EXC_CPU: u32     = 11;
pub const EXC_OV: u32      = 12;
pub const EXC_TRAP: u32    = 13;
pub const EXC_FPE: u32     = 15;

#[derive(Clone, Serialize, Deserialize)]
pub struct Cop0 {
    pub regs: [u64; 32],
    pub tlb: Tlb,
    /// Half-rate divider for COP0 Count (increments once every 2 CPU cycles).
    count_half: bool,
    /// Free-running counter for COP0 Random.
    random_val: u32,
}

impl Default for Cop0 {
    fn default() -> Self {
        Self::new()
    }
}

impl Cop0 {
    pub fn new() -> Self {
        let mut c = Self {
            regs: [0; 32],
            tlb: Tlb::new(),
            count_half: false,
            random_val: 31,
        };
        c.reset();
        c
    }

    pub fn reset(&mut self) {
        self.regs.fill(0);
        self.tlb.reset();
        self.count_half = false;
        self.random_val = 31;
        // VR4300 reset defaults
        self.regs[RANDOM] = 31;
        self.regs[STATUS] = 0x3400_0000; // CU1 | CU0 | FR | BEV
        self.regs[PRID] = 0x0000_0B22;   // NEC VR4300 rev 2.2
        self.regs[CONFIG] = 0x7006_E463;
    }

    #[inline]
    pub fn status(&self) -> u32 {
        self.regs[STATUS] as u32
    }

    #[inline]
    pub fn cause(&self) -> u32 {
        self.regs[CAUSE] as u32
    }

    #[inline]
    pub fn fr(&self) -> bool {
        (self.status() & SR_FR) != 0
    }

    #[inline]
    pub fn cu1(&self) -> bool {
        (self.status() & SR_CU1) != 0
    }

    #[inline]
    pub fn asid(&self) -> u8 {
        (self.regs[ENTRYHI] & 0xFF) as u8
    }

    /// Advance `Count` (at CPU/2 rate) and `Random` by `cpu_cycles`.
    #[inline]
    pub fn tick(&mut self, cpu_cycles: u32) {
        let total_half = (self.count_half as u32) + cpu_cycles;
        self.count_half = (total_half & 1) != 0;
        let inc = total_half >> 1;
        if inc > 0 {
            let old = self.regs[COUNT] as u32;
            let cmp = self.regs[COMPARE] as u32;
            let new = old.wrapping_add(inc);
            self.regs[COUNT] = new as i32 as i64 as u64;
            // Check if Count crossed or hit Compare in (old, new]
            let dist = cmp.wrapping_sub(old);
            if dist > 0 && dist <= inc {
                self.regs[CAUSE] = ((self.cause() | CAUSE_IP7) as i32 as i64) as u64;
            }
        }

        // Decrement Random in [Wired, 31]
        let wired = (self.regs[WIRED] as u32) & 0x1F;
        let span = 32 - wired;
        if span > 0 {
            let off = self.random_val.saturating_sub(wired);
            let next = (off + span - (cpu_cycles % span)) % span;
            self.random_val = wired + next;
        } else {
            self.random_val = 31;
        }
    }

    /// Update external interrupt bits IP2..IP6 (`ext_lines` bit 0 -> IP2).
    #[inline]
    pub fn set_external_irqs(&mut self, ext_lines: u8) {
        let c = self.cause();
        let next = (c & !0x7C00) | (((ext_lines as u32) & 0x1F) << 10);
        self.regs[CAUSE] = next as i32 as i64 as u64;
    }

    #[inline]
    pub fn irq_pending(&self) -> bool {
        let sr = self.status();
        (sr & SR_IE) != 0
            && (sr & (SR_EXL | SR_ERL)) == 0
            && (sr & self.cause() & CAUSE_IP_MASK) != 0
    }

    pub fn read(&self, reg: usize) -> u64 {
        match reg {
            RANDOM => self.random_val as u64,
            // 32-bit registers sign-extended on read
            INDEX | ENTRYLO0 | ENTRYLO1 | PAGEMASK | WIRED | COUNT | COMPARE | STATUS | CAUSE
            | PRID | CONFIG | LLADDR | WATCHLO | WATCHHI | PARITYERR | CACHEERR | TAGLO | TAGHI => {
                (self.regs[reg] as i32 as i64) as u64
            }
            _ => self.regs[reg],
        }
    }

    pub fn write(&mut self, reg: usize, val: u64) {
        match reg {
            INDEX => self.regs[INDEX] = val & 0x3F,
            RANDOM | PRID | BADVADDR | CACHEERR => {} // Read-only
            ENTRYLO0 | ENTRYLO1 => self.regs[reg] = val & 0x3FFF_FFFF,
            CONTEXT => {
                // Only PTEBase (bits 63..23) is writable
                self.regs[CONTEXT] = (val & !0x007F_FFFF) | (self.regs[CONTEXT] & 0x007F_FFFF);
            }
            PAGEMASK => self.regs[PAGEMASK] = val & 0x01FF_E000,
            WIRED => {
                self.regs[WIRED] = val & 0x3F;
                self.random_val = 31;
            }
            COUNT => self.regs[COUNT] = (val as i32 as i64) as u64,
            ENTRYHI => self.regs[ENTRYHI] = val & 0xC000_00FF_FFFF_E0FF,
            COMPARE => {
                self.regs[COMPARE] = (val as i32 as i64) as u64;
                // Writing Compare clears timer interrupt IP7
                self.regs[CAUSE] = ((self.cause() & !CAUSE_IP7) as i32 as i64) as u64;
            }
            STATUS => {
                let masked = (val as u32) & 0xFF57_FFFF;
                self.regs[STATUS] = masked as i32 as i64 as u64;
            }
            CAUSE => {
                // Only software interrupt bits IP0..IP1 (bits 8..9) are writable
                let next = (self.cause() & !0x0300) | ((val as u32) & 0x0300);
                self.regs[CAUSE] = next as i32 as i64 as u64;
            }
            CONFIG => {
                let cur = self.regs[CONFIG] as u32;
                let next = (cur & !0x0F00_800F) | ((val as u32) & 0x0F00_800F);
                self.regs[CONFIG] = next as i32 as i64 as u64;
            }
            XCONTEXT => {
                self.regs[XCONTEXT] =
                    (val & !0x0000_0007_FFFF_FFFF) | (self.regs[XCONTEXT] & 0x0000_0007_FFFF_FFFF);
            }
            _ => self.regs[reg] = val,
        }
    }

    /// Populate TLB-fault registers (`BadVAddr`, `EntryHi`, `Context`, `XContext`).
    pub fn set_tlb_fault_addr(&mut self, vaddr: u64) {
        self.regs[BADVADDR] = vaddr;
        let asid = self.regs[ENTRYHI] & 0xFF;
        self.regs[ENTRYHI] = (vaddr & 0xC000_00FF_FFFF_E000) | asid;
        let bad_vpn2 = (vaddr >> 13) & 0x0007_FFFF;
        self.regs[CONTEXT] = (self.regs[CONTEXT] & !0x007F_FFF0) | (bad_vpn2 << 4);
        let r = (vaddr >> 62) & 3;
        let xbad_vpn2 = (vaddr >> 13) & 0x07FF_FFFF;
        self.regs[XCONTEXT] =
            (self.regs[XCONTEXT] & !0x0000_0001_FFFF_FFF0) | (r << 31) | (xbad_vpn2 << 4);
    }

    /// Record exception state and return the exception vector PC.
    pub fn take_exception(
        &mut self,
        code: u32,
        cur_pc: u64,
        in_delay_slot: bool,
        ce: u32,
        tlb_refill: bool,
    ) -> u64 {
        let sr = self.status();
        let exl_was_set = (sr & SR_EXL) != 0;

        let mut cause = self.cause();
        cause = (cause & !0x3000_007C) | ((ce & 3) << 28) | ((code & 0x1F) << 2);

        if !exl_was_set {
            if in_delay_slot {
                self.regs[EPC] = cur_pc.wrapping_sub(4);
                cause |= CAUSE_BD;
            } else {
                self.regs[EPC] = cur_pc;
                cause &= !CAUSE_BD;
            }
            self.regs[STATUS] = ((sr | SR_EXL) as i32 as i64) as u64;
        }
        self.regs[CAUSE] = (cause as i32 as i64) as u64;

        let base: u64 = if (sr & SR_BEV) != 0 {
            0xFFFF_FFFF_BFC0_0200
        } else {
            0xFFFF_FFFF_8000_0000
        };
        let offset: u64 = if tlb_refill && !exl_was_set {
            0x000
        } else {
            0x180
        };
        base + offset
    }

    /// Execute `ERET` and return the target PC.
    pub fn eret(&mut self) -> u64 {
        let sr = self.status();
        if (sr & SR_ERL) != 0 {
            self.regs[STATUS] = ((sr & !SR_ERL) as i32 as i64) as u64;
            self.regs[ERROREPC]
        } else {
            self.regs[STATUS] = ((sr & !SR_EXL) as i32 as i64) as u64;
            self.regs[EPC]
        }
    }

    pub fn tlbr(&mut self) {
        let idx = (self.regs[INDEX] as usize) & 0x1F;
        let (pm, hi, lo0, lo1) = self.tlb.read_entry(idx);
        self.regs[PAGEMASK] = pm as u64;
        self.regs[ENTRYHI] = hi;
        self.regs[ENTRYLO0] = lo0 as u64;
        self.regs[ENTRYLO1] = lo1 as u64;
    }

    pub fn tlbwi(&mut self) {
        let idx = (self.regs[INDEX] as usize) & 0x1F;
        self.tlb.write_entry(
            idx,
            self.regs[PAGEMASK] as u32,
            self.regs[ENTRYHI],
            self.regs[ENTRYLO0] as u32,
            self.regs[ENTRYLO1] as u32,
        );
    }

    pub fn tlbwr(&mut self) {
        let idx = (self.random_val as usize) & 0x1F;
        self.tlb.write_entry(
            idx,
            self.regs[PAGEMASK] as u32,
            self.regs[ENTRYHI],
            self.regs[ENTRYLO0] as u32,
            self.regs[ENTRYLO1] as u32,
        );
    }

    pub fn tlbp(&mut self) {
        let res = self.tlb.probe(self.regs[ENTRYHI]);
        self.regs[INDEX] = res as i32 as i64 as u64;
    }
}