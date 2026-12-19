//! NEC VR4300 CPU core (Nintendo 64, 93.75 MHz): 64-bit big-endian MIPS III,
//! COP0 system control + 32-entry TLB, and COP1 IEEE-754 FPU.

pub mod cop0;
pub mod fpu;
pub mod tlb;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use cop0::{
    Cop0, BADVADDR, EXC_ADEL, EXC_ADES, EXC_BREAK, EXC_CPU, EXC_INT, EXC_MOD, EXC_OV, EXC_RI,
    EXC_SYSCALL, EXC_TLBL, EXC_TLBS, EXC_TRAP, LLADDR, SR_CU2,
};
use fpu::Fpu;
use tlb::TlbError;

/// Physical memory bus interface (big-endian N64).
pub trait Vr4300Bus {
    fn read8(&mut self, paddr: u32) -> u8;
    fn read16(&mut self, paddr: u32) -> u16;
    fn read32(&mut self, paddr: u32) -> u32;
    fn read64(&mut self, paddr: u32) -> u64;
    fn write8(&mut self, paddr: u32, val: u8);
    fn write16(&mut self, paddr: u32, val: u16);
    fn write32(&mut self, paddr: u32, val: u32);
    fn write64(&mut self, paddr: u32, val: u64);
    /// External interrupt lines IP2..IP6 (bit 0 = MI/RCP interrupt -> Cause.IP2).
    fn irq_lines(&self) -> u8 { 0 }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Vr4300 {
    pub gpr: [u64; 32],
    pub hi: u64,
    pub lo: u64,
    pub pc: u64,
    pub next_pc: u64,
    pub branch_pending: bool,
    pub llbit: bool,
    pub cop0: Cop0,
    pub fpu: Fpu,
    pub cycles: u64,
}

impl Default for Vr4300 {
    fn default() -> Self {
        Self::new()
    }
}

impl Vr4300 {
    pub fn new() -> Self {
        let mut cpu = Self {
            gpr: [0; 32],
            hi: 0,
            lo: 0,
            pc: 0xFFFF_FFFF_BFC0_0000,
            next_pc: 0xFFFF_FFFF_BFC0_0004,
            branch_pending: false,
            llbit: false,
            cop0: Cop0::new(),
            fpu: Fpu::new(),
            cycles: 0,
        };
        cpu.reset();
        cpu
    }

    pub fn reset(&mut self) {
        self.gpr.fill(0);
        self.hi = 0;
        self.lo = 0;
        self.pc = 0xFFFF_FFFF_BFC0_0000;
        self.next_pc = 0xFFFF_FFFF_BFC0_0004;
        self.branch_pending = false;
        self.llbit = false;
        self.cop0.reset();
        self.fpu.reset();
        self.cycles = 0;
    }

    #[inline]
    pub fn set_pc(&mut self, pc: u64) {
        self.pc = pc;
        self.next_pc = pc.wrapping_add(4);
        self.branch_pending = false;
    }

    #[inline]
    fn set_gpr(&mut self, idx: usize, val: u64) {
        if idx != 0 {
            self.gpr[idx] = val;
        }
    }

    #[inline]
    fn raise_exception(&mut self, code: u32, cur_pc: u64, in_delay: bool, ce: u32, tlb_refill: bool) {
        let vec = self.cop0.take_exception(code, cur_pc, in_delay, ce, tlb_refill);
        self.pc = vec;
        self.next_pc = vec.wrapping_add(4);
        self.branch_pending = false;
    }

    #[inline]
    fn translate(&mut self, vaddr: u64, is_write: bool, cur_pc: u64, in_delay: bool) -> Option<u32> {
        let asid = self.cop0.asid();
        match self.cop0.tlb.translate(vaddr, asid, is_write) {
            Ok(pa) => Some(pa),
            Err(err) => {
                self.cop0.set_tlb_fault_addr(vaddr);
                let (code, refill) = match err {
                    TlbError::Miss => (if is_write { EXC_TLBS } else { EXC_TLBL }, true),
                    TlbError::Invalid => (if is_write { EXC_TLBS } else { EXC_TLBL }, false),
                    TlbError::Modified => (EXC_MOD, false),
                };
                self.raise_exception(code, cur_pc, in_delay, 0, refill);
                None
            }
        }
    }

    #[inline]
    fn check_align(&mut self, vaddr: u64, align_mask: u64, is_write: bool, cur_pc: u64, in_delay: bool) -> bool {
        if (vaddr & align_mask) != 0 {
            self.cop0.regs[BADVADDR] = vaddr;
            self.raise_exception(if is_write { EXC_ADES } else { EXC_ADEL }, cur_pc, in_delay, 0, false);
            false
        } else {
            true
        }
    }

    #[inline]
    fn branch(&mut self, cond: bool, cur_pc: u64, instr: u32, likely: bool) {
        if cond {
            let off = ((instr as i16 as i64) << 2) as u64;
            self.next_pc = cur_pc.wrapping_add(4).wrapping_add(off);
            self.branch_pending = true;
        } else if likely {
            // Nullify delay slot
            self.pc = self.next_pc;
            self.next_pc = self.pc.wrapping_add(4);
            self.branch_pending = false;
        } else {
            self.branch_pending = true;
        }
    }

    /// Execute one instruction (or take a pending interrupt) and return cycles consumed.
    pub fn step<B: Vr4300Bus>(&mut self, bus: &mut B) -> u32 {
        const CYCLES_PER_INSTR: u32 = 2;
        self.cop0.set_external_irqs(bus.irq_lines());

        let cur_pc = self.pc;
        let in_delay = self.branch_pending;

        if self.cop0.irq_pending() {
            self.raise_exception(EXC_INT, cur_pc, in_delay, 0, false);
        } else {
            let v32 = cur_pc as u32;
            let pc_pa = if (v32 & 3) == 0 && (0x8000_0000..=0xBFFF_FFFF).contains(&v32) {
                Some(v32 & 0x1FFF_FFFF)
            } else if self.check_align(cur_pc, 3, false, cur_pc, in_delay) {
                self.translate(cur_pc, false, cur_pc, in_delay)
            } else {
                None
            };
            if let Some(pa) = pc_pa {
                let instr = bus.read32(pa);
                self.pc = self.next_pc;
                self.next_pc = self.pc.wrapping_add(4);
                self.branch_pending = false;
                self.exec(bus, instr, cur_pc, in_delay);
                self.gpr[0] = 0;
            }
        }

        self.cycles += CYCLES_PER_INSTR as u64;
        self.cop0.tick(CYCLES_PER_INSTR);
         CYCLES_PER_INSTR
     }

    fn exec<B: Vr4300Bus>(&mut self, bus: &mut B, instr: u32, cur_pc: u64, in_delay: bool) {
        let op = instr >> 26;
        let rs = ((instr >> 21) & 0x1F) as usize;
        let rt = ((instr >> 16) & 0x1F) as usize;
        let rd = ((instr >> 11) & 0x1F) as usize;
        let sa = (instr >> 6) & 0x1F;
        let funct = instr & 0x3F;
        let imm16 = (instr & 0xFFFF) as u64;
        let simm = (instr as i16 as i64) as u64;

        match op {
            // SPECIAL
            0x00 => match funct {
                0x00 => { // SLL
                    if instr != 0 {
                        let r = ((self.gpr[rt] as u32) << sa) as i32 as i64 as u64;
                        self.set_gpr(rd, r);
                    }
                }
                0x02 => { // SRL
                    let r = ((self.gpr[rt] as u32) >> sa) as i32 as i64 as u64;
                    self.set_gpr(rd, r);
                }
                0x03 => { // SRA
                    let r = ((self.gpr[rt] as i32) >> sa) as i64 as u64;
                    self.set_gpr(rd, r);
                }
                0x04 => { // SLLV
                    let sh = (self.gpr[rs] & 0x1F) as u32;
                    let r = ((self.gpr[rt] as u32) << sh) as i32 as i64 as u64;
                    self.set_gpr(rd, r);
                }
                0x06 => { // SRLV
                    let sh = (self.gpr[rs] & 0x1F) as u32;
                    let r = ((self.gpr[rt] as u32) >> sh) as i32 as i64 as u64;
                    self.set_gpr(rd, r);
                }
                0x07 => { // SRAV
                    let sh = (self.gpr[rs] & 0x1F) as u32;
                    let r = ((self.gpr[rt] as i32) >> sh) as i64 as u64;
                    self.set_gpr(rd, r);
                }
                0x08 => { // JR
                    self.next_pc = self.gpr[rs];
                    self.branch_pending = true;
                }
                0x09 => { // JALR
                    let target = self.gpr[rs];
                    self.set_gpr(rd, cur_pc.wrapping_add(8));
                    self.next_pc = target;
                    self.branch_pending = true;
                }
                0x0C => self.raise_exception(EXC_SYSCALL, cur_pc, in_delay, 0, false),
                0x0D => self.raise_exception(EXC_BREAK, cur_pc, in_delay, 0, false),
                0x0F => {} // SYNC
                0x10 => self.set_gpr(rd, self.hi),
                0x11 => self.hi = self.gpr[rs],
                0x12 => self.set_gpr(rd, self.lo),
                0x13 => self.lo = self.gpr[rs],
                0x14 => { // DSLLV
                    let sh = (self.gpr[rs] & 0x3F) as u32;
                    self.set_gpr(rd, self.gpr[rt] << sh);
                }
                0x16 => { // DSRLV
                    let sh = (self.gpr[rs] & 0x3F) as u32;
                    self.set_gpr(rd, self.gpr[rt] >> sh);
                }
                0x17 => { // DSRAV
                    let sh = (self.gpr[rs] & 0x3F) as u32;
                    self.set_gpr(rd, ((self.gpr[rt] as i64) >> sh) as u64);
                }
                0x18 => { // MULT
                    let prod = (self.gpr[rs] as i32 as i64) * (self.gpr[rt] as i32 as i64);
                    self.lo = (prod as i32 as i64) as u64;
                    self.hi = ((prod >> 32) as i32 as i64) as u64;
                }
                0x19 => { // MULTU
                    let prod = (self.gpr[rs] as u32 as u64) * (self.gpr[rt] as u32 as u64);
                    self.lo = (prod as i32 as i64) as u64;
                    self.hi = ((prod >> 32) as i32 as i64) as u64;
                }
                0x1A => { // DIV
                    let n = self.gpr[rs] as i32;
                    let d = self.gpr[rt] as i32;
                    if d == 0 {
                        self.lo = if n < 0 { 1 } else { u64::MAX };
                        self.hi = n as i64 as u64;
                    } else if n == i32::MIN && d == -1 {
                        self.lo = i32::MIN as i64 as u64;
                        self.hi = 0;
                    } else {
                        self.lo = (n / d) as i64 as u64;
                        self.hi = (n % d) as i64 as u64;
                    }
                }
                0x1B => { // DIVU
                    let n = self.gpr[rs] as u32;
                    let d = self.gpr[rt] as u32;
                    if d == 0 {
                        self.lo = u64::MAX;
                        self.hi = n as i32 as i64 as u64;
                    } else {
                        self.lo = (n / d) as i32 as i64 as u64;
                        self.hi = (n % d) as i32 as i64 as u64;
                    }
                }
                0x1C => { // DMULT
                    let prod = (self.gpr[rs] as i64 as i128) * (self.gpr[rt] as i64 as i128);
                    self.lo = prod as u64;
                    self.hi = (prod >> 64) as u64;
                }
                0x1D => { // DMULTU
                    let prod = (self.gpr[rs] as u128) * (self.gpr[rt] as u128);
                    self.lo = prod as u64;
                    self.hi = (prod >> 64) as u64;
                }
                0x1E => { // DDIV
                    let n = self.gpr[rs] as i64;
                    let d = self.gpr[rt] as i64;
                    if d == 0 {
                        self.lo = if n < 0 { 1 } else { u64::MAX };
                        self.hi = n as u64;
                    } else if n == i64::MIN && d == -1 {
                        self.lo = i64::MIN as u64;
                        self.hi = 0;
                    } else {
                        self.lo = (n / d) as u64;
                        self.hi = (n % d) as u64;
                    }
                }
                0x1F => { // DDIVU
                    let n = self.gpr[rs];
                    let d = self.gpr[rt];
                    if d == 0 {
                        self.lo = u64::MAX;
                        self.hi = n;
                    } else {
                        self.lo = n / d;
                        self.hi = n % d;
                    }
                }
                0x20 => { // ADD (traps on 32-bit signed overflow)
                    match (self.gpr[rs] as i32).checked_add(self.gpr[rt] as i32) {
                        Some(r) => self.set_gpr(rd, r as i64 as u64),
                        None => self.raise_exception(EXC_OV, cur_pc, in_delay, 0, false),
                    }
                }
                0x21 => { // ADDU
                    let r = (self.gpr[rs] as u32).wrapping_add(self.gpr[rt] as u32);
                    self.set_gpr(rd, r as i32 as i64 as u64);
                }
                0x22 => { // SUB (traps on 32-bit signed overflow)
                    match (self.gpr[rs] as i32).checked_sub(self.gpr[rt] as i32) {
                        Some(r) => self.set_gpr(rd, r as i64 as u64),
                        None => self.raise_exception(EXC_OV, cur_pc, in_delay, 0, false),
                    }
                }
                0x23 => { // SUBU
                    let r = (self.gpr[rs] as u32).wrapping_sub(self.gpr[rt] as u32);
                    self.set_gpr(rd, r as i32 as i64 as u64);
                }
                0x24 => self.set_gpr(rd, self.gpr[rs] & self.gpr[rt]),
                0x25 => self.set_gpr(rd, self.gpr[rs] | self.gpr[rt]),
                0x26 => self.set_gpr(rd, self.gpr[rs] ^ self.gpr[rt]),
                0x27 => self.set_gpr(rd, !(self.gpr[rs] | self.gpr[rt])),
                0x2A => self.set_gpr(rd, ((self.gpr[rs] as i64) < (self.gpr[rt] as i64)) as u64),
                0x2B => self.set_gpr(rd, (self.gpr[rs] < self.gpr[rt]) as u64),
                0x2C => { // DADD
                    match (self.gpr[rs] as i64).checked_add(self.gpr[rt] as i64) {
                        Some(r) => self.set_gpr(rd, r as u64),
                        None => self.raise_exception(EXC_OV, cur_pc, in_delay, 0, false),
                    }
                }
                0x2D => self.set_gpr(rd, self.gpr[rs].wrapping_add(self.gpr[rt])),
                0x2E => { // DSUB
                    match (self.gpr[rs] as i64).checked_sub(self.gpr[rt] as i64) {
                        Some(r) => self.set_gpr(rd, r as u64),
                        None => self.raise_exception(EXC_OV, cur_pc, in_delay, 0, false),
                    }
                }
                0x2F => self.set_gpr(rd, self.gpr[rs].wrapping_sub(self.gpr[rt])),
                0x30 => if (self.gpr[rs] as i64) >= (self.gpr[rt] as i64) { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                0x31 => if self.gpr[rs] >= self.gpr[rt] { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                0x32 => if (self.gpr[rs] as i64) < (self.gpr[rt] as i64) { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                0x33 => if self.gpr[rs] < self.gpr[rt] { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                0x34 => if self.gpr[rs] == self.gpr[rt] { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                0x36 => if self.gpr[rs] != self.gpr[rt] { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                0x38 => self.set_gpr(rd, self.gpr[rt] << sa),
                0x3A => self.set_gpr(rd, self.gpr[rt] >> sa),
                0x3B => self.set_gpr(rd, ((self.gpr[rt] as i64) >> sa) as u64),
                0x3C => self.set_gpr(rd, self.gpr[rt] << (sa + 32)),
                0x3E => self.set_gpr(rd, self.gpr[rt] >> (sa + 32)),
                0x3F => self.set_gpr(rd, ((self.gpr[rt] as i64) >> (sa + 32)) as u64),
                _ => self.raise_exception(EXC_RI, cur_pc, in_delay, 0, false),
            },

            // REGIMM
            0x01 => {
                let s = self.gpr[rs] as i64;
                match rt {
                    0x00 => self.branch(s < 0, cur_pc, instr, false),  // BLTZ
                    0x01 => self.branch(s >= 0, cur_pc, instr, false), // BGEZ
                    0x02 => self.branch(s < 0, cur_pc, instr, true),   // BLTZL
                    0x03 => self.branch(s >= 0, cur_pc, instr, true),  // BGEZL
                    0x08 => if s >= (simm as i64) { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                    0x09 => if self.gpr[rs] >= simm { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                    0x0A => if s < (simm as i64) { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                    0x0B => if self.gpr[rs] < simm { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                    0x0C => if self.gpr[rs] == simm { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                    0x0E => if self.gpr[rs] != simm { self.raise_exception(EXC_TRAP, cur_pc, in_delay, 0, false); }
                    0x10 => { // BLTZAL
                        self.set_gpr(31, cur_pc.wrapping_add(8));
                        self.branch(s < 0, cur_pc, instr, false);
                    }
                    0x11 => { // BGEZAL
                        self.set_gpr(31, cur_pc.wrapping_add(8));
                        self.branch(s >= 0, cur_pc, instr, false);
                    }
                    0x12 => { // BLTZALL
                        self.set_gpr(31, cur_pc.wrapping_add(8));
                        self.branch(s < 0, cur_pc, instr, true);
                    }
                    0x13 => { // BGEZALL
                        self.set_gpr(31, cur_pc.wrapping_add(8));
                        self.branch(s >= 0, cur_pc, instr, true);
                    }
                    _ => self.raise_exception(EXC_RI, cur_pc, in_delay, 0, false),
                }
            }

            // J / JAL
            0x02 => {
                let target = (cur_pc.wrapping_add(4) & 0xFFFF_FFFF_F000_0000)
                    | (((instr & 0x03FF_FFFF) as u64) << 2);
                self.next_pc = target;
                self.branch_pending = true;
            }
            0x03 => {
                let target = (cur_pc.wrapping_add(4) & 0xFFFF_FFFF_F000_0000)
                    | (((instr & 0x03FF_FFFF) as u64) << 2);
                self.set_gpr(31, cur_pc.wrapping_add(8));
                self.next_pc = target;
                self.branch_pending = true;
            }

            // Branches
            0x04 => self.branch(self.gpr[rs] == self.gpr[rt], cur_pc, instr, false),
            0x05 => self.branch(self.gpr[rs] != self.gpr[rt], cur_pc, instr, false),
            0x06 => self.branch((self.gpr[rs] as i64) <= 0, cur_pc, instr, false),
            0x07 => self.branch((self.gpr[rs] as i64) > 0, cur_pc, instr, false),
            0x14 => self.branch(self.gpr[rs] == self.gpr[rt], cur_pc, instr, true),
            0x15 => self.branch(self.gpr[rs] != self.gpr[rt], cur_pc, instr, true),
            0x16 => self.branch((self.gpr[rs] as i64) <= 0, cur_pc, instr, true),
            0x17 => self.branch((self.gpr[rs] as i64) > 0, cur_pc, instr, true),

            // Immediate ALU
            0x08 => match (self.gpr[rs] as i32).checked_add(instr as i16 as i32) {
                Some(r) => self.set_gpr(rt, r as i64 as u64),
                None => self.raise_exception(EXC_OV, cur_pc, in_delay, 0, false),
            },
            0x09 => {
                let r = (self.gpr[rs] as u32).wrapping_add(simm as u32);
                self.set_gpr(rt, r as i32 as i64 as u64);
            }
            0x0A => self.set_gpr(rt, ((self.gpr[rs] as i64) < (simm as i64)) as u64),
            0x0B => self.set_gpr(rt, (self.gpr[rs] < simm) as u64),
            0x0C => self.set_gpr(rt, self.gpr[rs] & imm16),
            0x0D => self.set_gpr(rt, self.gpr[rs] | imm16),
            0x0E => self.set_gpr(rt, self.gpr[rs] ^ imm16),
            0x0F => self.set_gpr(rt, ((instr as i16 as i64) << 16) as u64), // LUI
            0x18 => match (self.gpr[rs] as i64).checked_add(simm as i64) {
                Some(r) => self.set_gpr(rt, r as u64),
                None => self.raise_exception(EXC_OV, cur_pc, in_delay, 0, false),
            },
            0x19 => self.set_gpr(rt, self.gpr[rs].wrapping_add(simm)),

            // COP0
            0x10 => self.exec_cop0(instr, rs, rt, rd, funct, cur_pc, in_delay),
            // COP1 (FPU)
            0x11 => self.exec_cop1(instr, rs, rt, rd, cur_pc, in_delay),
            // COP2 (unused on N64)
            0x12 => {
                if (self.cop0.status() & SR_CU2) == 0 {
                    self.raise_exception(EXC_CPU, cur_pc, in_delay, 2, false);
                }
            }

            // Unaligned 64-bit loads (big-endian)
            0x1A => { // LDL
                let va = self.gpr[rs].wrapping_add(simm);
                if let Some(pa) = self.translate(va & !7, false, cur_pc, in_delay) {
                    let word = bus.read64(pa);
                    let shift = ((va & 7) as u32) * 8;
                    let mask = if shift == 0 { 0 } else { u64::MAX >> (64 - shift) };
                    self.set_gpr(rt, (word << shift) | (self.gpr[rt] & mask));
                }
            }
            0x1B => { // LDR
                let va = self.gpr[rs].wrapping_add(simm);
                if let Some(pa) = self.translate(va & !7, false, cur_pc, in_delay) {
                    let word = bus.read64(pa);
                    let shift = (7 - (va & 7) as u32) * 8;
                    let mask = if shift == 0 { 0 } else { u64::MAX << (64 - shift) };
                    self.set_gpr(rt, (self.gpr[rt] & mask) | (word >> shift));
                }
            }

            // Standard Loads
            0x20 => { // LB
                let va = self.gpr[rs].wrapping_add(simm);
                if let Some(pa) = self.translate(va, false, cur_pc, in_delay) {
                    self.set_gpr(rt, bus.read8(pa) as i8 as i64 as u64);
                }
            }
            0x21 => { // LH
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 1, false, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, false, cur_pc, in_delay) {
                        self.set_gpr(rt, bus.read16(pa) as i16 as i64 as u64);
                    }
                }
            }
            0x22 => { // LWL (big-endian)
                let va = self.gpr[rs].wrapping_add(simm);
                if let Some(pa) = self.translate(va & !3, false, cur_pc, in_delay) {
                    let word = bus.read32(pa);
                    let shift = ((va & 3) as u32) * 8;
                    let mask = if shift == 0 { 0 } else { u32::MAX >> (32 - shift) };
                    let res = (word << shift) | ((self.gpr[rt] as u32) & mask);
                    self.set_gpr(rt, res as i32 as i64 as u64);
                }
            }
            0x23 => { // LW
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 3, false, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, false, cur_pc, in_delay) {
                        self.set_gpr(rt, bus.read32(pa) as i32 as i64 as u64);
                    }
                }
            }
            0x24 => { // LBU
                let va = self.gpr[rs].wrapping_add(simm);
                if let Some(pa) = self.translate(va, false, cur_pc, in_delay) {
                    self.set_gpr(rt, bus.read8(pa) as u64);
                }
            }
            0x25 => { // LHU
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 1, false, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, false, cur_pc, in_delay) {
                        self.set_gpr(rt, bus.read16(pa) as u64);
                    }
                }
            }
            0x26 => { // LWR (big-endian)
                let va = self.gpr[rs].wrapping_add(simm);
                if let Some(pa) = self.translate(va & !3, false, cur_pc, in_delay) {
                    let word = bus.read32(pa);
                    let shift = (3 - (va & 3) as u32) * 8;
                    let mask = if shift == 0 { 0 } else { u32::MAX << (32 - shift) };
                    let res = ((self.gpr[rt] as u32) & mask) | (word >> shift);
                    self.set_gpr(rt, res as i32 as i64 as u64);
                }
            }
            0x27 => { // LWU
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 3, false, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, false, cur_pc, in_delay) {
                        self.set_gpr(rt, bus.read32(pa) as u64);
                    }
                }
            }
            0x30 => { // LL
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 3, false, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, false, cur_pc, in_delay) {
                        self.set_gpr(rt, bus.read32(pa) as i32 as i64 as u64);
                        self.llbit = true;
                        self.cop0.regs[LLADDR] = (pa >> 4) as u64;
                    }
                }
            }
            0x31 => { // LWC1
                if !self.cop0.cu1() {
                    self.raise_exception(EXC_CPU, cur_pc, in_delay, 1, false);
                    return;
                }
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 3, false, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, false, cur_pc, in_delay) {
                        let v = bus.read32(pa);
                        self.fpu.write_u32(rt, self.cop0.fr(), v);
                    }
                }
            }
            0x34 => { // LLD
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 7, false, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, false, cur_pc, in_delay) {
                        self.set_gpr(rt, bus.read64(pa));
                        self.llbit = true;
                        self.cop0.regs[LLADDR] = (pa >> 4) as u64;
                    }
                }
            }
            0x35 => { // LDC1
                if !self.cop0.cu1() {
                    self.raise_exception(EXC_CPU, cur_pc, in_delay, 1, false);
                    return;
                }
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 7, false, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, false, cur_pc, in_delay) {
                        let v = bus.read64(pa);
                        self.fpu.write_u64(rt, self.cop0.fr(), v);
                    }
                }
            }
            0x37 => { // LD
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 7, false, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, false, cur_pc, in_delay) {
                        self.set_gpr(rt, bus.read64(pa));
                    }
                }
            }

            // Stores
            0x28 => { // SB
                let va = self.gpr[rs].wrapping_add(simm);
                if let Some(pa) = self.translate(va, true, cur_pc, in_delay) {
                    bus.write8(pa, self.gpr[rt] as u8);
                }
            }
            0x29 => { // SH
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 1, true, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, true, cur_pc, in_delay) {
                        bus.write16(pa, self.gpr[rt] as u16);
                    }
                }
            }
            0x2A => { // SWL (big-endian)
                let va = self.gpr[rs].wrapping_add(simm);
                if let Some(pa) = self.translate(va & !3, true, cur_pc, in_delay) {
                    let old = bus.read32(pa);
                    let shift = ((va & 3) as u32) * 8;
                    let keep = if shift == 0 { 0 } else { u32::MAX << (32 - shift) };
                    bus.write32(pa, (old & keep) | ((self.gpr[rt] as u32) >> shift));
                }
            }
            0x2B => { // SW
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 3, true, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, true, cur_pc, in_delay) {
                        bus.write32(pa, self.gpr[rt] as u32);
                    }
                }
            }
            0x2C => { // SDL (big-endian)
                let va = self.gpr[rs].wrapping_add(simm);
                if let Some(pa) = self.translate(va & !7, true, cur_pc, in_delay) {
                    let old = bus.read64(pa);
                    let shift = ((va & 7) as u32) * 8;
                    let keep = if shift == 0 { 0 } else { u64::MAX << (64 - shift) };
                    bus.write64(pa, (old & keep) | (self.gpr[rt] >> shift));
                }
            }
            0x2D => { // SDR (big-endian)
                let va = self.gpr[rs].wrapping_add(simm);
                if let Some(pa) = self.translate(va & !7, true, cur_pc, in_delay) {
                    let old = bus.read64(pa);
                    let shift = (7 - (va & 7) as u32) * 8;
                    let keep = if shift == 0 { 0 } else { u64::MAX >> (64 - shift) };
                    bus.write64(pa, (old & keep) | (self.gpr[rt] << shift));
                }
            }
            0x2E => { // SWR (big-endian)
                let va = self.gpr[rs].wrapping_add(simm);
                if let Some(pa) = self.translate(va & !3, true, cur_pc, in_delay) {
                    let old = bus.read32(pa);
                    let shift = (3 - (va & 3) as u32) * 8;
                    let keep = if shift == 0 { 0 } else { u32::MAX >> (32 - shift) };
                    bus.write32(pa, (old & keep) | ((self.gpr[rt] as u32) << shift));
                }
            }
            0x2F => {} // CACHE (no-op without cache simulation)
            0x38 => { // SC
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 3, true, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, true, cur_pc, in_delay) {
                        if self.llbit {
                            bus.write32(pa, self.gpr[rt] as u32);
                            self.set_gpr(rt, 1);
                            self.llbit = false;
                        } else {
                            self.set_gpr(rt, 0);
                        }
                    }
                }
            }
            0x39 => { // SWC1
                if !self.cop0.cu1() {
                    self.raise_exception(EXC_CPU, cur_pc, in_delay, 1, false);
                    return;
                }
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 3, true, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, true, cur_pc, in_delay) {
                        bus.write32(pa, self.fpu.read_u32(rt, self.cop0.fr()));
                    }
                }
            }
            0x3C => { // SCD
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 7, true, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, true, cur_pc, in_delay) {
                        if self.llbit {
                            bus.write64(pa, self.gpr[rt]);
                            self.set_gpr(rt, 1);
                            self.llbit = false;
                        } else {
                            self.set_gpr(rt, 0);
                        }
                    }
                }
            }
            0x3D => { // SDC1
                if !self.cop0.cu1() {
                    self.raise_exception(EXC_CPU, cur_pc, in_delay, 1, false);
                    return;
                }
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 7, true, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, true, cur_pc, in_delay) {
                        bus.write64(pa, self.fpu.read_u64(rt, self.cop0.fr()));
                    }
                }
            }
            0x3F => { // SD
                let va = self.gpr[rs].wrapping_add(simm);
                if self.check_align(va, 7, true, cur_pc, in_delay) {
                    if let Some(pa) = self.translate(va, true, cur_pc, in_delay) {
                        bus.write64(pa, self.gpr[rt]);
                    }
                }
            }

            _ => self.raise_exception(EXC_RI, cur_pc, in_delay, 0, false),
        }
    }

    fn exec_cop0(
        &mut self,
        instr: u32,
        rs: usize,
        rt: usize,
        rd: usize,
        funct: u32,
        cur_pc: u64,
        in_delay: bool,
    ) {
        if (instr & (1 << 25)) != 0 {
            match funct {
                0x01 => self.cop0.tlbr(),
                0x02 => self.cop0.tlbwi(),
                0x06 => self.cop0.tlbwr(),
                0x08 => self.cop0.tlbp(),
                0x18 => { // ERET (no delay slot)
                    let target = self.cop0.eret();
                    self.llbit = false;
                    self.pc = target;
                    self.next_pc = target.wrapping_add(4);
                    self.branch_pending = false;
                }
                _ => self.raise_exception(EXC_RI, cur_pc, in_delay, 0, false),
            }
            return;
        }
        match rs {
            0x00 => { // MFC0
                let v = self.cop0.read(rd) as i32 as i64 as u64;
                self.set_gpr(rt, v);
            }
            0x01 => { // DMFC0
                let v = self.cop0.read(rd);
                self.set_gpr(rt, v);
            }
            0x04 => self.cop0.write(rd, self.gpr[rt] as i32 as i64 as u64), // MTC0
            0x05 => self.cop0.write(rd, self.gpr[rt]),                      // DMTC0
            _ => self.raise_exception(EXC_RI, cur_pc, in_delay, 0, false),
        }
    }

    fn exec_cop1(&mut self, instr: u32, rs: usize, rt: usize, rd: usize, cur_pc: u64, in_delay: bool) {
        if !self.cop0.cu1() {
            self.raise_exception(EXC_CPU, cur_pc, in_delay, 1, false);
            return;
        }
        let fr = self.cop0.fr();
        match rs {
            0x00 => { // MFC1
                let v = self.fpu.read_u32(rd, fr) as i32 as i64 as u64;
                self.set_gpr(rt, v);
            }
            0x01 => { // DMFC1
                let v = self.fpu.read_u64(rd, fr);
                self.set_gpr(rt, v);
            }
            0x02 => { // CFC1
                let v = self.fpu.read_ctrl(rd) as i32 as i64 as u64;
                self.set_gpr(rt, v);
            }
            0x04 => self.fpu.write_u32(rd, fr, self.gpr[rt] as u32), // MTC1
            0x05 => self.fpu.write_u64(rd, fr, self.gpr[rt]),        // DMTC1
            0x06 => self.fpu.write_ctrl(rd, self.gpr[rt] as u32),    // CTC1
            0x08 => { // BC1F / BC1T / BC1FL / BC1TL
                let cond = self.fpu.condition();
                match rt & 3 {
                    0 => self.branch(!cond, cur_pc, instr, false),
                    1 => self.branch(cond, cur_pc, instr, false),
                    2 => self.branch(!cond, cur_pc, instr, true),
                    _ => self.branch(cond, cur_pc, instr, true),
                }
            }
            0x10 | 0x11 | 0x14 | 0x15 => self.fpu.exec_op(instr, fr),
            _ => self.raise_exception(EXC_RI, cur_pc, in_delay, 0, false),
        }
    }
}