use serde::{Deserialize, Serialize};
use crate::threedo::bus::ThreeDoBus;

const MODE_MASK: u32 = 0x1F;
const MODE_USR: u32 = 0x10;
const MODE_FIQ: u32 = 0x11;
const MODE_IRQ: u32 = 0x12;
const MODE_SVC: u32 = 0x13;
const MODE_ABT: u32 = 0x17;
const MODE_UND: u32 = 0x1B;

const FLAG_N: u32 = 1 << 31;
const FLAG_Z: u32 = 1 << 30;
const FLAG_C: u32 = 1 << 29;
const FLAG_V: u32 = 1 << 28;
const FLAG_I: u32 = 1 << 7;
const FLAG_F: u32 = 1 << 6;

#[derive(Clone, Serialize, Deserialize)]
pub struct Arm60State {
    pub r: [u32; 16],
    pub cpsr: u32,
    pub spsr: [u32; 5],
    pub r_usr_hi: [u32; 7], // r8..r14 saved when entering FIQ
    pub r_fiq: [u32; 7],
    pub r_irq: [u32; 2],
    pub r_svc: [u32; 2],
    pub r_abt: [u32; 2],
    pub r_und: [u32; 2],
}

pub struct Arm60 {
    st: Arm60State,
}

impl Arm60 {
    pub fn new() -> Self {
        Self {
            st: Arm60State {
                r: [0; 16],
                cpsr: MODE_SVC | FLAG_I | FLAG_F,
                spsr: [0; 5],
                r_usr_hi: [0; 7],
                r_fiq: [0; 7],
                r_irq: [0; 2],
                r_svc: [0; 2],
                r_abt: [0; 2],
                r_und: [0; 2],
            },
        }
    }

    pub fn get_state(&self) -> Arm60State { self.st.clone() }
    pub fn load_state(&mut self, s: Arm60State) { self.st = s; }

    pub fn reset(&mut self, _bus: &mut ThreeDoBus) {
        self.st.r = [0; 16];
        self.st.r[15] = 0x0300_0000;
        self.st.cpsr = MODE_SVC | FLAG_I | FLAG_F;
    }

    pub fn trigger_fiq(&mut self) {
        if self.st.cpsr & FLAG_F != 0 {
            return;
        }
        let old_cpsr = self.st.cpsr;
        let ret_pc = self.st.r[15].wrapping_add(4);
        self.switch_mode(MODE_FIQ);
        self.st.spsr[0] = old_cpsr;
        self.st.r[14] = ret_pc;
        self.st.cpsr = (self.st.cpsr & !MODE_MASK) | MODE_FIQ | FLAG_I | FLAG_F;
        self.st.r[15] = 0x0000_001C;
    }

    pub fn step(&mut self, bus: &mut ThreeDoBus) -> u32 {
        let pc = self.st.r[15];
        let op = bus.read32(pc);
        // ARM pipeline: PC reads as current instruction + 8 during execution
        self.st.r[15] = pc.wrapping_add(8);

        if !self.cond(op >> 28) {
            self.st.r[15] = pc.wrapping_add(4);
            return 1;
        }

        let cycles = self.exec(op, pc, bus);
        cycles
    }

    fn cond(&self, c: u32) -> bool {
        let n = self.st.cpsr & FLAG_N != 0;
        let z = self.st.cpsr & FLAG_Z != 0;
        let cy = self.st.cpsr & FLAG_C != 0;
        let v = self.st.cpsr & FLAG_V != 0;
        match c {
            0x0 => z,
            0x1 => !z,
            0x2 => cy,
            0x3 => !cy,
            0x4 => n,
            0x5 => !n,
            0x6 => v,
            0x7 => !v,
            0x8 => cy && !z,
            0x9 => !cy || z,
            0xA => n == v,
            0xB => n != v,
            0xC => !z && (n == v),
            0xD => z || (n != v),
            0xE => true,
            _ => false,
        }
    }

    fn exec(&mut self, op: u32, pc: u32, bus: &mut ThreeDoBus) -> u32 {
        let mut next_pc = Some(pc.wrapping_add(4));
        let cycles = match (op >> 25) & 0x7 {
            // Branch / Branch with Link (B / BL)
            0b101 => {
                if op & (1 << 24) != 0 {
                    self.st.r[14] = pc.wrapping_add(4);
                }
                let imm = (((op & 0x00FF_FFFF) as i32) << 8) >> 6; // sign-extend 24-bit << 2
                self.st.r[15] = self.st.r[15].wrapping_add(imm as u32);
                next_pc = None;
                3
            }
            // Single Data Transfer (LDR / STR)
            0b010 | 0b011 => {
                let i = op & (1 << 25) != 0;
                let p = op & (1 << 24) != 0;
                let u = op & (1 << 23) != 0;
                let b = op & (1 << 22) != 0;
                let w = op & (1 << 21) != 0;
                let l = op & (1 << 20) != 0;
                let rn = ((op >> 16) & 0xF) as usize;
                let rd = ((op >> 12) & 0xF) as usize;

                let offset = if !i {
                    op & 0xFFF
                } else {
                    self.shift_reg(op & 0xFFF).0
                };
                let base = self.st.r[rn];
                let indexed = if u { base.wrapping_add(offset) } else { base.wrapping_sub(offset) };
                let addr = if p { indexed } else { base };

                if l {
                    let val = if b { bus.read8(addr) as u32 } else { bus.read32(addr) };
                    self.st.r[rd] = val;
                    if rd == 15 { next_pc = None; }
                } else {
                    let val = if rd == 15 { pc.wrapping_add(12) } else { self.st.r[rd] };
                    if b { bus.write8(addr, val as u8); } else { bus.write32(addr, val); }
                }

                if (!p || w) && !(l && rn == rd) {
                    self.st.r[rn] = indexed;
                }
                if l { 3 } else { 2 }
            }
            // Data Processing (and Multiply / MRS / MSR to be expanded here)
            0b000 | 0b001 => {
                let opcode = (op >> 21) & 0xF;
                let s = op & (1 << 20) != 0;
                let rn = ((op >> 16) & 0xF) as usize;
                let rd = ((op >> 12) & 0xF) as usize;
                let (op2, carry) = if op & (1 << 25) != 0 {
                    let imm = op & 0xFF;
                    let rot = ((op >> 8) & 0xF) * 2;
                    let v = imm.rotate_right(rot);
                    (v, if rot == 0 { self.st.cpsr & FLAG_C != 0 } else { v >> 31 != 0 })
                } else {
                    self.shift_reg(op & 0xFFF)
                };
                let lhs = self.st.r[rn];
                let (res, write) = match opcode {
                    0x0 => (lhs & op2, true),                // AND
                    0x1 => (lhs ^ op2, true),                // EOR
                    0x2 => (lhs.wrapping_sub(op2), true),    // SUB
                    0x4 => (lhs.wrapping_add(op2), true),    // ADD
                    0xA => (lhs.wrapping_sub(op2), false),   // CMP
                    0xC => (lhs | op2, true),                // ORR
                    0xD => (op2, true),                      // MOV
                    0xE => (lhs & !op2, true),               // BIC
                    0xF => (!op2, true),                     // MVN
                    _ => (0, false),
                };
                if write {
                    self.st.r[rd] = res;
                    if rd == 15 { next_pc = None; }
                }
                if s && rd != 15 {
                    self.set_nz(res);
                    if matches!(opcode, 0x0 | 0x1 | 0xC | 0xD | 0xE | 0xF) {
                        self.set_c(carry);
                    }
                }
                1
            }
            // TODO: 0b100 (LDM/STM), 0b111 (SWI), Multiply, SWP, MRS/MSR
            _ => 1,
        };

        if let Some(p) = next_pc {
            self.st.r[15] = p;
        }
        cycles
    }

    fn shift_reg(&self, spec: u32) -> (u32, bool) {
        let rm = self.st.r[(spec & 0xF) as usize];
        let stype = (spec >> 5) & 3;
        let amt = (spec >> 7) & 0x1F;
        let old_c = self.st.cpsr & FLAG_C != 0;
        match stype {
            0 => if amt == 0 { (rm, old_c) } else { (rm << amt, (rm >> (32 - amt)) & 1 != 0) },
            1 => if amt == 0 { (0, rm >> 31 != 0) } else { (rm >> amt, (rm >> (amt - 1)) & 1 != 0) },
            2 => if amt == 0 {
                let s = (rm as i32) >> 31;
                (s as u32, s != 0)
            } else {
                (((rm as i32) >> amt) as u32, (rm >> (amt - 1)) & 1 != 0)
            },
            _ => if amt == 0 {
                (((old_c as u32) << 31) | (rm >> 1), rm & 1 != 0)
            } else {
                (rm.rotate_right(amt), (rm >> (amt - 1)) & 1 != 0)
            },
        }
    }

    fn set_nz(&mut self, v: u32) {
        self.st.cpsr &= !(FLAG_N | FLAG_Z);
        if v & 0x8000_0000 != 0 { self.st.cpsr |= FLAG_N; }
        if v == 0 { self.st.cpsr |= FLAG_Z; }
    }

    fn set_c(&mut self, c: bool) {
        if c { self.st.cpsr |= FLAG_C; } else { self.st.cpsr &= !FLAG_C; }
    }

    fn switch_mode(&mut self, new_mode: u32) {
        let old_mode = self.st.cpsr & MODE_MASK;
        if old_mode == new_mode { return; }
        match old_mode {
            MODE_FIQ => {
                self.st.r_fiq.copy_from_slice(&self.st.r[8..15]);
                self.st.r[8..15].copy_from_slice(&self.st.r_usr_hi);
            }
            MODE_IRQ => self.st.r_irq.copy_from_slice(&self.st.r[13..15]),
            MODE_SVC => self.st.r_svc.copy_from_slice(&self.st.r[13..15]),
            MODE_ABT => self.st.r_abt.copy_from_slice(&self.st.r[13..15]),
            MODE_UND => self.st.r_und.copy_from_slice(&self.st.r[13..15]),
            _ => self.st.r_usr_hi.copy_from_slice(&self.st.r[8..15]),
        }
        match new_mode {
            MODE_FIQ => {
                self.st.r_usr_hi.copy_from_slice(&self.st.r[8..15]);
                self.st.r[8..15].copy_from_slice(&self.st.r_fiq);
            }
            MODE_IRQ => self.st.r[13..15].copy_from_slice(&self.st.r_irq),
            MODE_SVC => self.st.r[13..15].copy_from_slice(&self.st.r_svc),
            MODE_ABT => self.st.r[13..15].copy_from_slice(&self.st.r_abt),
            MODE_UND => self.st.r[13..15].copy_from_slice(&self.st.r_und),
            _ => self.st.r[13..15].copy_from_slice(&self.st.r_usr_hi[5..7]),
        }
    }
}