//! Branches, CR logic, sc and rfi. After Dolphin's Interpreter_Branch.cpp and the CR parts
//! of Interpreter_SystemRegisters.cpp.

use super::{Gekko, Inst, EXC_SYSCALL, MSR_PR, PROG_PRIVILEGED, SPR_CTR, SPR_LR, SPR_SRR0, SPR_SRR1};

impl Gekko {
    pub(super) fn bx(&mut self, i: Inst) {
        if i.0 & 1 != 0 { self.spr[SPR_LR] = self.pc.wrapping_add(4); }
        let li = ((i.0 & 0x03FF_FFFC) << 6) as i32 >> 6;
        let mut dest = li as u32;
        if i.0 & 2 == 0 { dest = dest.wrapping_add(self.pc); }
        self.npc = dest;
    }

    pub(super) fn bcx(&mut self, i: Inst) {
        let bo = i.rd() as u32;
        let bi = i.ra() as u32;
        if bo & 4 == 0 { self.spr[SPR_CTR] = self.spr[SPR_CTR].wrapping_sub(1); }
        let ctr_ok = bo & 4 != 0 || (((self.spr[SPR_CTR] != 0) as u32 ^ (bo >> 1)) & 1) != 0;
        let cond_ok = bo & 16 != 0 || self.cr_bit(bi) == (bo >> 3 & 1);
        if ctr_ok && cond_ok {
            if i.0 & 1 != 0 { self.spr[SPR_LR] = self.pc.wrapping_add(4); }
            let mut dest = (i.0 & 0xFFFC) as u16 as i16 as i32 as u32;
            if i.0 & 2 == 0 { dest = dest.wrapping_add(self.pc); }
            self.npc = dest;
        }
    }

    pub(super) fn bcctrx(&mut self, i: Inst) {
        let bo = i.rd() as u32;
        let bi = i.ra() as u32;
        if ((bo >> 4) | (self.cr_bit(bi) == (bo >> 3 & 1)) as u32) & 1 != 0 {
            self.npc = self.spr[SPR_CTR] & !3;
            if i.0 & 1 != 0 { self.spr[SPR_LR] = self.pc.wrapping_add(4); }
        }
    }

    pub(super) fn bclrx(&mut self, i: Inst) {
        let bo = i.rd() as u32;
        let bi = i.ra() as u32;
        if bo & 4 == 0 { self.spr[SPR_CTR] = self.spr[SPR_CTR].wrapping_sub(1); }
        let counter = ((bo >> 2) | ((self.spr[SPR_CTR] != 0) as u32 ^ (bo >> 1))) & 1;
        let condition = ((bo >> 4) | (self.cr_bit(bi) == (bo >> 3 & 1)) as u32) & 1;
        if counter & condition != 0 {
            // (LR is read before the link register is written)
            self.npc = self.spr[SPR_LR] & !3;
            if i.0 & 1 != 0 { self.spr[SPR_LR] = self.pc.wrapping_add(4); }
        }
    }

    pub(super) fn cr_logic(&mut self, i: Inst) {
        let a = self.cr_bit(i.ra() as u32);
        let b = self.cr_bit(i.rb() as u32);
        let v = match i.subop10() {
            257 => a & b,
            129 => a & (1 ^ b),
            289 => 1 ^ (a ^ b),
            225 => 1 ^ (a & b),
            33 => 1 ^ (a | b),
            449 => a | b,
            417 => a | (1 ^ b),
            _ => a ^ b, // 193 crxor
        };
        self.set_cr_bit(i.rd() as u32, v);
    }

    pub(super) fn rfi(&mut self) {
        if self.msr & MSR_PR != 0 {
            self.program_exception(PROG_PRIVILEGED);
            return;
        }
        let mask = 0x87C0_FFFF;
        self.msr = ((self.msr & !mask) | (self.spr[SPR_SRR1] & mask)) & 0xFFFB_FFFF;
        self.npc = self.spr[SPR_SRR0];
    }

    pub(super) fn sc(&mut self) { self.exceptions |= EXC_SYSCALL; }
}
