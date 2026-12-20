//! Reality Signal Processor (RSP, 62.5 MHz): 4 KB DMEM, 4 KB IMEM, SP DMA,
//! 32-bit scalar MIPS unit, COP0 (SP/DPC), LWC2/SWC2 vector memory ops, and COP2 VU.

pub mod vu;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};
use crate::n64::mi::{Mi, MI_INTR_SP};
use crate::n64::rdp::Rdp;
use vu::Vu;

pub const SP_DMEM_SIZE: usize = 0x1000;
pub const SP_IMEM_SIZE: usize = 0x1000;

pub const SP_STATUS_HALT: u32       = 1 << 0;
pub const SP_STATUS_BROKE: u32      = 1 << 1;
pub const SP_STATUS_SSTEP: u32      = 1 << 5;
pub const SP_STATUS_INTR_BREAK: u32 = 1 << 6;

#[derive(Clone, Serialize, Deserialize)]
pub struct Rsp {
    #[serde(with = "serde_bytes")]
    pub dmem: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub imem: Vec<u8>,

    pub gpr: [u32; 32],
    pub pc: u32,
    pub next_pc: u32,
    pub vu: Vu,

    // SP MMIO / DMA state
    pub mem_addr: u32,
    pub dram_addr: u32,
    pub status: u32,
    pub semaphore: u32,

    #[serde(skip)]
    pub steps_executed: u64,
    #[serde(skip)]
    trace_ring: Vec<(u32, u32, u32, u32, u16)>,
    #[serde(skip)]
    trace_pos: usize,
    #[serde(skip)]
    trace_dumped: bool,
}

impl Default for Rsp {
    fn default() -> Self {
        Self::new()
    }
}

impl Rsp {
    pub fn new() -> Self {
        Self {
            dmem: vec![0; SP_DMEM_SIZE],
            imem: vec![0; SP_IMEM_SIZE],
            gpr: [0; 32],
            pc: 0,
            next_pc: 4,
            vu: Vu::new(),
            mem_addr: 0,
            dram_addr: 0,
            status: SP_STATUS_HALT,
            semaphore: 0,
            steps_executed: 0,
            trace_ring: Vec::new(), trace_pos: 0, trace_dumped: false,
        }
    }

    pub fn reset(&mut self) {
        self.dmem.fill(0);
        self.imem.fill(0);
        self.gpr.fill(0);
        self.pc = 0;
        self.next_pc = 4;
        self.vu.reset();
        self.mem_addr = 0;
        self.dram_addr = 0;
        self.status = SP_STATUS_HALT;
        self.semaphore = 0;
        self.steps_executed = 0;
//        self.trace_ring = [0,0,0,0,0];
        self.trace_pos = 0;
        self.trace_dumped = false;
    }

    #[inline]
    pub fn is_halted(&self) -> bool {
        (self.status & SP_STATUS_HALT) != 0
    }

    #[inline]
    pub fn set_pc(&mut self, val: u32) {
        self.pc = val & 0xFFC;
        self.next_pc = (self.pc + 4) & 0xFFC;
    }

    #[inline]
    pub fn read_dmem8(&self, addr: u32) -> u8 {
        self.dmem[(addr & 0xFFF) as usize]
    }

    #[inline]
    pub fn write_dmem8(&mut self, addr: u32, val: u8) {
        self.dmem[(addr & 0xFFF) as usize] = val;
    }

    #[inline]
    pub fn read_dmem16(&self, addr: u32) -> u16 {
        u16::from_be_bytes([self.read_dmem8(addr), self.read_dmem8(addr + 1)])
    }

    #[inline]
    pub fn write_dmem16(&mut self, addr: u32, val: u16) {
        let b = val.to_be_bytes();
        self.write_dmem8(addr, b[0]);
        self.write_dmem8(addr + 1, b[1]);
    }

    #[inline]
    pub fn read_dmem32(&self, addr: u32) -> u32 {
        u32::from_be_bytes([
            self.read_dmem8(addr),
            self.read_dmem8(addr + 1),
            self.read_dmem8(addr + 2),
            self.read_dmem8(addr + 3),
        ])
    }

    #[inline]
    pub fn write_dmem32(&mut self, addr: u32, val: u32) {
        let b = val.to_be_bytes();
        for i in 0..4 {
            self.write_dmem8(addr + i as u32, b[i]);
        }
    }

    #[inline]
    fn fetch_imem32(&self, pc: u32) -> u32 {
        let o = (pc & 0xFFC) as usize;
        u32::from_be_bytes([self.imem[o], self.imem[o + 1], self.imem[o + 2], self.imem[o + 3]])
    }

    pub fn dma(&mut self, len_reg: u32, to_sp: bool, rdram: &mut [u8]) {
        let length = ((len_reg & 0xFFF) | 7) + 1;
        let count = ((len_reg >> 12) & 0xFF) + 1;
        let skip = (len_reg >> 20) & 0xFF8;

        let is_imem = (self.mem_addr & 0x1000) != 0;
        let mut mem_off = (self.mem_addr & 0x0FF8) as usize;
        let mut dram_off = (self.dram_addr & 0x00FF_FFF8) as usize;
        let sp_buf = if is_imem { &mut self.imem } else { &mut self.dmem };

        for r in 0..count {
            for _ in 0..length {
                let mo = mem_off & 0xFFF;
                if to_sp {
                    sp_buf[mo] = rdram.get(dram_off).copied().unwrap_or(0);
                } else if let Some(slot) = rdram.get_mut(dram_off) {
                    *slot = sp_buf[mo];
                }
                mem_off = (mem_off + 1) & 0xFFF;
                dram_off = (dram_off + 1) & 0x00FF_FFFF;
            }
            if r + 1 < count {
                dram_off = (dram_off + skip as usize) & 0x00FF_FFFF;
            }
        }
        self.mem_addr = (if is_imem { 0x1000 } else { 0 }) | (mem_off as u32 & 0xFFF);
        self.dram_addr = dram_off as u32 & 0x00FF_FFFF;
    }

    pub fn read_sp_reg(&mut self, reg: u32) -> u32 {
        match reg {
            0 => self.mem_addr,
            1 => self.dram_addr,
            2 | 3 => 0x0000_0FF8,
            4 => self.status,
            5 | 6 => 0, // DMA_FULL / DMA_BUSY
            7 => {
                let v = self.semaphore;
                self.semaphore = 1;
                v
            }
            _ => 0,
        }
    }

    pub fn write_sp_reg(&mut self, reg: u32, val: u32, rdram: &mut [u8], mi: &mut Mi) {
        match reg {
            0 => self.mem_addr = val & 0x1FF8,
            1 => self.dram_addr = val & 0x00FF_FFF8,
            2 => self.dma(val, true, rdram),  // SP_RD_LEN: RDRAM -> SP
            3 => self.dma(val, false, rdram), // SP_WR_LEN: SP -> RDRAM
            4 => {
                if (val & (1 << 0)) != 0 { self.status &= !SP_STATUS_HALT; }
                                    static GFX_DUMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if std::env::var_os("N64_DIAG").is_some()
                        && self.steps_executed > 16_500_000
                        && self.read_dmem32(0xFC0) == 1
                        && !GFX_DUMPED.swap(true, std::sync::atomic::Ordering::Relaxed)
                    {
                        let dl = self.read_dmem32(0xFF0) & 0x00FF_FFFF;
                        let dl_sz = self.read_dmem32(0xFF4);
                        let ucode = self.read_dmem32(0xFD0);
                        println!("DKR_3D_GFX ucode={ucode:08X} dl={dl:08X} sz={dl_sz:X}");
                        for i in 0..80usize {
                            let o = dl as usize + i * 8;
                            if o + 8 > rdram.len() { break; }
                            let w0 = u32::from_be_bytes([rdram[o], rdram[o+1], rdram[o+2], rdram[o+3]]);
                            let w1 = u32::from_be_bytes([rdram[o+4], rdram[o+5], rdram[o+6], rdram[o+7]]);
                            println!("  DL[{i:02}] {w0:08X} {w1:08X}");
                            let op = w0 >> 24;
                            if op == 0x01 || op == 0x03 || (op == 0x05 && i == 51) {
                                let ma = (w1 & 0x00FF_FFFF) as usize;
                                if ma + 64 <= rdram.len() {
                                    print!("    MEM@{ma:06X}:");
                                    for k in 0..16 {
                                        let mo = ma + k * 4;
                                        let mw = u32::from_be_bytes([rdram[mo], rdram[mo+1], rdram[mo+2], rdram[mo+3]]);
                                        print!(" {mw:08X}");
                                    }
                                    println!();
                                }
                            }
                            if op == 0xB8 || op == 0xDF { break; }
                        }
                    }

                if (val & (1 << 1)) != 0 { self.status |= SP_STATUS_HALT; }
                if (val & (1 << 2)) != 0 { self.status &= !SP_STATUS_BROKE; }
                if (val & (1 << 3)) != 0 { mi.clear_intr(MI_INTR_SP); }
                if (val & (1 << 4)) != 0 { mi.raise_intr(MI_INTR_SP); }
                const PAIRS: [(u32, u32, u32); 10] = [
                    (5, 6, 0x0020),   // SSTEP
                    (7, 8, 0x0040),   // INTR_BREAK
                    (9, 10, 0x0080),  // SIG0
                    (11, 12, 0x0100), // SIG1
                    (13, 14, 0x0200), // SIG2
                    (15, 16, 0x0400), // SIG3
                    (17, 18, 0x0800), // SIG4
                    (19, 20, 0x1000), // SIG5
                    (21, 22, 0x2000), // SIG6
                    (23, 24, 0x4000), // SIG7
                ];
                for (clr, set, mask) in PAIRS {
                    if (val & (1 << clr)) != 0 { self.status &= !mask; }
                    if (val & (1 << set)) != 0 { self.status |= mask; }
                }
            }
            7 => self.semaphore = 0,
            _ => {}
        }
    }

    pub fn step_cycles(&mut self, max_steps: u32, rdram: &mut [u8], rdp: &mut Rdp, mi: &mut Mi) {
        if self.is_halted() {
            return;
        }
        for _ in 0..max_steps {
            if self.is_halted() {
                break;
            }
            self.step_one(rdram, rdp, mi);
            if (self.status & SP_STATUS_SSTEP) != 0 {
                self.status |= SP_STATUS_HALT;
                break;
            }
        }
    }

    fn step_one(&mut self, rdram: &mut [u8], rdp: &mut Rdp, mi: &mut Mi) {
        let cur_pc = self.pc & 0xFFC;
        let instr = self.fetch_imem32(cur_pc);
        self.pc = self.next_pc & 0xFFC;
        self.next_pc = (self.pc + 4) & 0xFFC;
        self.steps_executed += 1;

        let op = instr >> 26;
        let rs = ((instr >> 21) & 0x1F) as usize;
        let rt = ((instr >> 16) & 0x1F) as usize;
        let rd = ((instr >> 11) & 0x1F) as usize;
        let sa = (instr >> 6) & 0x1F;
        let funct = instr & 0x3F;
        let imm16 = instr & 0xFFFF;
        let simm = (instr as i16 as i32) as u32;

        if !self.trace_dumped
    && self.steps_executed > 16_500_000
    && self.fetch_imem32(0xB8C) == 0x4B1F49F2
    && std::env::var_os("N64_DIAG").is_some()
{
    if self.trace_ring.is_empty() {
        self.trace_ring.resize(128, (0, 0, 0, 0, 0));
    }
    self.trace_ring[self.trace_pos & 127] = (cur_pc, instr, self.gpr[rs], self.gpr[rt], self.vu.vcc);
    self.trace_pos += 1;
}

        match op {
            0x00 => match funct {
                0x00 => self.set_gpr(rd, self.gpr[rt] << sa),
                0x02 => self.set_gpr(rd, self.gpr[rt] >> sa),
                0x03 => self.set_gpr(rd, ((self.gpr[rt] as i32) >> sa) as u32),
                0x04 => self.set_gpr(rd, self.gpr[rt] << (self.gpr[rs] & 0x1F)),
                0x06 => self.set_gpr(rd, self.gpr[rt] >> (self.gpr[rs] & 0x1F)),
                0x07 => self.set_gpr(rd, ((self.gpr[rt] as i32) >> (self.gpr[rs] & 0x1F)) as u32),
                0x08 => self.next_pc = self.gpr[rs] & 0xFFC,
                0x09 => {
                    let target = self.gpr[rs] & 0xFFC;
                    self.set_gpr(rd, (cur_pc + 8) & 0xFFC);
                    self.next_pc = target;
                }
                0x0D => { // BREAK
                    static TASK_LOG: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
                    if std::env::var_os("N64_DIAG").is_some()
                        && TASK_LOG.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 6
                    {
                        let task_type = self.read_dmem32(0xFC0);
                        let ucode_addr = self.read_dmem32(0xFD0);
                        let dl_addr = self.read_dmem32(0xFF0);
                        println!(
                            "RSP_BREAK type={task_type} ucode={ucode_addr:08X} dl={dl_addr:08X} pc={cur_pc:03X} status={:08X}",
                            self.status
                        );
                    }
                    self.status |= SP_STATUS_HALT | SP_STATUS_BROKE;
                    if (self.status & SP_STATUS_INTR_BREAK) != 0 {
                        mi.raise_intr(MI_INTR_SP);
                    }
                }
                0x20 | 0x21 => self.set_gpr(rd, self.gpr[rs].wrapping_add(self.gpr[rt])),
                0x22 | 0x23 => self.set_gpr(rd, self.gpr[rs].wrapping_sub(self.gpr[rt])),
                0x24 => self.set_gpr(rd, self.gpr[rs] & self.gpr[rt]),
                0x25 => self.set_gpr(rd, self.gpr[rs] | self.gpr[rt]),
                0x26 => self.set_gpr(rd, self.gpr[rs] ^ self.gpr[rt]),
                0x27 => self.set_gpr(rd, !(self.gpr[rs] | self.gpr[rt])),
                0x2A => self.set_gpr(rd, ((self.gpr[rs] as i32) < (self.gpr[rt] as i32)) as u32),
                0x2B => self.set_gpr(rd, (self.gpr[rs] < self.gpr[rt]) as u32),
                _ => { log_unhandled_rsp("special", cur_pc, instr); }
            },
            0x01 => { // REGIMM
                let s = self.gpr[rs] as i32;
                let off = (simm << 2) & 0xFFC;
                match rt {
                    0x00 => if s < 0 { self.next_pc = (cur_pc + 4).wrapping_add(off) & 0xFFC; }
                    0x01 => if s >= 0 { self.next_pc = (cur_pc + 4).wrapping_add(off) & 0xFFC; }
                    0x10 => {
                        self.set_gpr(31, (cur_pc + 8) & 0xFFC);
                        if s < 0 { self.next_pc = (cur_pc + 4).wrapping_add(off) & 0xFFC; }
                    }
                    0x11 => {
                        self.set_gpr(31, (cur_pc + 8) & 0xFFC);
                        if s >= 0 { self.next_pc = (cur_pc + 4).wrapping_add(off) & 0xFFC; }
                    }
                    _ => { log_unhandled_rsp("regimm", cur_pc, instr); }
                }
            }
            0x02 => self.next_pc = (instr << 2) & 0xFFC, // J
            0x03 => { // JAL
                self.set_gpr(31, (cur_pc + 8) & 0xFFC);
                self.next_pc = (instr << 2) & 0xFFC;
            }
            0x04 => if self.gpr[rs] == self.gpr[rt] { self.next_pc = (cur_pc + 4).wrapping_add(simm << 2) & 0xFFC; }
            0x05 => if self.gpr[rs] != self.gpr[rt] { self.next_pc = (cur_pc + 4).wrapping_add(simm << 2) & 0xFFC; }
            0x06 => if (self.gpr[rs] as i32) <= 0 { self.next_pc = (cur_pc + 4).wrapping_add(simm << 2) & 0xFFC; }
            0x07 => if (self.gpr[rs] as i32) > 0 { self.next_pc = (cur_pc + 4).wrapping_add(simm << 2) & 0xFFC; }
            0x08 | 0x09 => self.set_gpr(rt, self.gpr[rs].wrapping_add(simm)),
            0x0A => self.set_gpr(rt, ((self.gpr[rs] as i32) < (simm as i32)) as u32),
            0x0B => self.set_gpr(rt, (self.gpr[rs] < simm) as u32),
            0x0C => self.set_gpr(rt, self.gpr[rs] & imm16),
            0x0D => self.set_gpr(rt, self.gpr[rs] | imm16),
            0x0E => self.set_gpr(rt, self.gpr[rs] ^ imm16),
            0x0F => self.set_gpr(rt, imm16 << 16),
            0x10 => { // COP0 (SP + DPC registers)
                let reg = (rd & 0xF) as u32;
                match rs {
                    0x00 => { // MFC0
                        let v = if reg < 8 {
                            self.read_sp_reg(reg)
                        } else {
                            rdp.read_dpc_reg(reg - 8)
                        };
                        self.set_gpr(rt, v);
                    }
                    0x04 => { // MTC0
                        let v = self.gpr[rt];
                        if reg < 8 {
                            self.write_sp_reg(reg, v, rdram, mi);
                        } else {
                            rdp.write_dpc_reg(reg - 8, v, rdram, &self.dmem, mi);
                        }
                    }
                    _ => { log_unhandled_rsp("cop0", cur_pc, instr); }
                }
            }
            0x12 => { // COP2 (VU)
                if (instr & (1 << 25)) != 0 {
                    self.vu.exec_cop2_op(instr);
                } else {
                    let e = ((instr >> 7) & 0xF) as usize;
                    match rs {
                        0x00 => { // MFC2
                            let hi = self.vu.read_vbyte(rd, e);
                            let lo = self.vu.read_vbyte(rd, e + 1);
                            self.set_gpr(rt, u16::from_be_bytes([hi, lo]) as i16 as i32 as u32);
                        }
                        0x02 => { // CFC2
                            let v = match rd & 3 {
                                0 => self.vu.vco as i16 as i32 as u32,
                                1 => self.vu.vcc as i16 as i32 as u32,
                                _ => self.vu.vce as u32,
                            };
                            self.set_gpr(rt, v);
                        }
                        0x04 => { // MTC2
                            let b = (self.gpr[rt] as u16).to_be_bytes();
                            self.vu.write_vbyte(rd, e, b[0]);
                            self.vu.write_vbyte(rd, e + 1, b[1]);
                        }
                        0x06 => { // CTC2
                            let v = self.gpr[rt];
                            match rd & 3 {
                                0 => self.vu.vco = v as u16,
                                1 => self.vu.vcc = v as u16,
                                _ => self.vu.vce = v as u8,
                            }
                        }
                        _ => { log_unhandled_rsp("cop2_mv", cur_pc, instr); }
                    }
                }
            }
            // Scalar DMEM loads/stores (unaligned allowed, wrap mod 4 KB)
            0x20 => {
                let a = self.gpr[rs].wrapping_add(simm);
                self.set_gpr(rt, self.read_dmem8(a) as i8 as i32 as u32);
            }
            0x21 => {
                let a = self.gpr[rs].wrapping_add(simm);
                self.set_gpr(rt, self.read_dmem16(a) as i16 as i32 as u32);
            }
            0x23 => {
                let a = self.gpr[rs].wrapping_add(simm);
                self.set_gpr(rt, self.read_dmem32(a));
            }
            0x24 => {
                let a = self.gpr[rs].wrapping_add(simm);
                self.set_gpr(rt, self.read_dmem8(a) as u32);
            }
            0x25 => {
                let a = self.gpr[rs].wrapping_add(simm);
                self.set_gpr(rt, self.read_dmem16(a) as u32);
            }
            0x28 => self.write_dmem8(self.gpr[rs].wrapping_add(simm), self.gpr[rt] as u8),
            0x29 => self.write_dmem16(self.gpr[rs].wrapping_add(simm), self.gpr[rt] as u16),
            0x2B => self.write_dmem32(self.gpr[rs].wrapping_add(simm), self.gpr[rt]),
            0x32 => self.exec_lwc2(instr, rs, rt, rd),
            0x3A => self.exec_swc2(instr, rs, rt, rd),
            _ => { log_unhandled_rsp("step one", cur_pc, instr); }
        }
        self.gpr[0] = 0;
                       if !self.trace_dumped
    && cur_pc == 0xB8C
    && self.fetch_imem32(0xB8C) == 0x4B1F49F2
    && !self.trace_ring.is_empty()
{
            self.trace_dumped = true;
            println!(
                "=== RSP TRACE LEADING INTO 0xB8C (r1={:04X} r2={:04X} r3={:04X} r13={:08X}) ===",
                self.gpr[1], self.gpr[2], self.gpr[3], self.gpr[13]
            );
            let start = self.trace_pos.saturating_sub(128);
            for i in start..self.trace_pos {
                let (pc, ins, rsv, rtv, vcc) = self.trace_ring[i & 127];
                println!("  {pc:03X}: {ins:08X} rs={rsv:08X} rt={rtv:08X} vcc={vcc:04X}");
            }
            println!("=== IMEM 0x980..0xB90 ===");
            for pc in (0x980..0xB90).step_by(4) {
                println!("  {pc:03X}: {:08X}", self.fetch_imem32(pc));
            }
        }
    }

    #[inline]
    fn set_gpr(&mut self, idx: usize, val: u32) {
        if idx != 0 {
            self.gpr[idx] = val;
        }
    }

    fn exec_lwc2(&mut self, instr: u32, base: usize, vt: usize, subop: usize) {
        let e = ((instr >> 7) & 0xF) as usize;
        let off7 = ((instr as i32) << 25) >> 25;
        let base_addr = self.gpr[base];

        match subop {
            0x00 => { // LBV
                let a = base_addr.wrapping_add(off7 as u32);
                self.vu.write_vbyte(vt, e, self.read_dmem8(a));
            }
            0x01 => { // LSV
                let a = base_addr.wrapping_add((off7 << 1) as u32);
                for i in 0..2 {
                    if e + i < 16 {
                        self.vu.write_vbyte(vt, e + i, self.read_dmem8(a + i as u32));
                    }
                }
            }
            0x02 => { // LLV
                let a = base_addr.wrapping_add((off7 << 2) as u32);
                for i in 0..4 {
                    if e + i < 16 {
                        self.vu.write_vbyte(vt, e + i, self.read_dmem8(a + i as u32));
                    }
                }
            }
            0x03 => { // LDV
                let a = base_addr.wrapping_add((off7 << 3) as u32);
                for i in 0..8 {
                    if e + i < 16 {
                        self.vu.write_vbyte(vt, e + i, self.read_dmem8(a + i as u32));
                    }
                }
            }
            0x04 => { // LQV
                let a = base_addr.wrapping_add((off7 << 4) as u32);
                let count = 16 - (a & 0xF) as usize;
                for i in 0..count {
                    if e + i < 16 {
                        self.vu.write_vbyte(vt, e + i, self.read_dmem8(a + i as u32));
                    }
                }
            }
            0x05 => { // LRV
                let a = base_addr.wrapping_add((off7 << 4) as u32);
                let count = (a & 0xF) as usize;
                let start_b = 16 - count;
                let line = a & !0xF;
                for i in 0..count {
                    if start_b + i >= e && start_b + i < 16 {
                        self.vu.write_vbyte(vt, start_b + i, self.read_dmem8(line + i as u32));
                    }
                }
            }
            0x06 => { // LPV
                let a = base_addr.wrapping_add((off7 << 3) as u32);
                let line = a & !7;
                let off = ((a & 7) as usize).wrapping_sub(e);
                for i in 0..8 {
                    let b = self.read_dmem8(line + ((off.wrapping_add(i)) & 0xF) as u32);
                    self.vu.vpr[vt][i] = (b as u16) << 8;
                }
            }
            0x07 => { // LUV
                let a = base_addr.wrapping_add((off7 << 3) as u32);
                let line = a & !7;
                let off = ((a & 7) as usize).wrapping_sub(e);
                for i in 0..8 {
                    let b = self.read_dmem8(line + ((off.wrapping_add(i)) & 0xF) as u32);
                    self.vu.vpr[vt][i] = (b as u16) << 7;
                }
            }
            0x08 => { // LHV
                let a = base_addr.wrapping_add((off7 << 4) as u32);
                let line = a & !7;
                let off = ((a & 7) as usize).wrapping_sub(e);
                for i in 0..8 {
                    let b = self.read_dmem8(line + ((off.wrapping_add(i * 2)) & 0xF) as u32);
                    self.vu.vpr[vt][i] = (b as u16) << 7;
                }
            }
            0x09 => { // LFV
                let a = base_addr.wrapping_add((off7 << 4) as u32);
                let line = a & !7;
                let off = ((a & 7) as usize).wrapping_sub(e);
                let mut tmp = [0u16; 4];
                for i in 0..4 {
                    let b = self.read_dmem8(line + ((off.wrapping_add(i * 4)) & 0xF) as u32);
                    tmp[i] = (b as u16) << 7;
                }
                let start = e;
                let end = (e + 8).min(16);
                for b in start..end {
                    let w = tmp[(b - start) >> 1];
                    let byte = if (b & 1) == 0 { (w >> 8) as u8 } else { w as u8 };
                    self.vu.write_vbyte(vt, b, byte);
                }
            }
            0x0B => { // LTV (8x8 diagonal transpose load)
                let a = base_addr.wrapping_add((off7 << 4) as u32);
                let line = a & !7;
                let base_reg = vt & 0x18;
                let start_reg = e >> 1;
                let mut off = ((a & 7) as usize) + (e & 0xE);
                for i in 0..8 {
                    let reg = base_reg | ((start_reg + i) & 7);
                    let b0 = self.read_dmem8(line + (off & 0xF) as u32);
                    let b1 = self.read_dmem8(line + ((off + 1) & 0xF) as u32);
                    self.vu.vpr[reg][i] = u16::from_be_bytes([b0, b1]);
                    off += 2;
                }
            }
            _ => log_unhandled_rsp("lwc2", self.pc.wrapping_sub(4) & 0xFFC, instr),
        }
    }

    fn exec_swc2(&mut self, instr: u32, base: usize, vt: usize, subop: usize) {
        let e = ((instr >> 7) & 0xF) as usize;
        let off7 = ((instr as i32) << 25) >> 25;
        let base_addr = self.gpr[base];

        match subop {
            0x00 => { // SBV
                let a = base_addr.wrapping_add(off7 as u32);
                self.write_dmem8(a, self.vu.read_vbyte(vt, e));
            }
            0x01 => { // SSV
                let a = base_addr.wrapping_add((off7 << 1) as u32);
                for i in 0..2 {
                    self.write_dmem8(a + i as u32, self.vu.read_vbyte(vt, e + i));
                }
            }
            0x02 => { // SLV
                let a = base_addr.wrapping_add((off7 << 2) as u32);
                for i in 0..4 {
                    self.write_dmem8(a + i as u32, self.vu.read_vbyte(vt, e + i));
                }
            }
            0x03 => { // SDV
                let a = base_addr.wrapping_add((off7 << 3) as u32);
                for i in 0..8 {
                    self.write_dmem8(a + i as u32, self.vu.read_vbyte(vt, e + i));
                }
            }
            0x04 => { // SQV
                let a = base_addr.wrapping_add((off7 << 4) as u32);
                let count = 16 - (a & 0xF) as usize;
                for i in 0..count {
                    self.write_dmem8(a + i as u32, self.vu.read_vbyte(vt, e + i));
                }
            }
            0x05 => { // SRV
                let a = base_addr.wrapping_add((off7 << 4) as u32);
                let count = (a & 0xF) as usize;
                let line = a & !0xF;
                let start = (e + 16 - count) & 0xF;
                for i in 0..count {
                    self.write_dmem8(line + i as u32, self.vu.read_vbyte(vt, start + i));
                }
            }
            0x06 => { // SPV
                let a = base_addr.wrapping_add((off7 << 3) as u32);
                for i in 0..8 {
                    let elem = (e + i) & 0xF;
                    let w = self.vu.vpr[vt][elem & 7];
                    let b = if elem < 8 { (w >> 8) as u8 } else { (w >> 7) as u8 };
                    self.write_dmem8(a + i as u32, b);
                }
            }
            0x07 => { // SUV
                let a = base_addr.wrapping_add((off7 << 3) as u32);
                for i in 0..8 {
                    let elem = (e + i) & 0xF;
                    let w = self.vu.vpr[vt][elem & 7];
                    let b = if elem < 8 { (w >> 7) as u8 } else { (w >> 8) as u8 };
                    self.write_dmem8(a + i as u32, b);
                }
            }
            0x08 => { // SHV
                let a = base_addr.wrapping_add((off7 << 4) as u32);
                let line = a & !7;
                let off = (a & 7) as usize;
                for i in 0..8 {
                    let b0 = self.vu.read_vbyte(vt, e + i * 2);
                    let b1 = self.vu.read_vbyte(vt, e + i * 2 + 1);
                    let val = ((b0 << 1) | (b1 >> 7)) as u8;
                    self.write_dmem8(line + ((off + i * 2) & 0xF) as u32, val);
                }
            }
            0x09 => { // SFV
                let a = base_addr.wrapping_add((off7 << 4) as u32);
                let line = a & !7;
                let off = (a & 7) as usize;
                let base_lane = match e {
                    0 | 15 => 0,
                    8 => 4,
                    _ => 0,
                };
                for i in 0..4 {
                    let b = (self.vu.vpr[vt][(base_lane + i) & 7] >> 7) as u8;
                    self.write_dmem8(line + ((off + i * 4) & 0xF) as u32, b);
                }
            }
            0x0A => { // SWV
                let a = base_addr.wrapping_add((off7 << 4) as u32);
                let line = a & !7;
                let off = (a & 7) as usize;
                for i in 0..16 {
                    let b = self.vu.read_vbyte(vt, e + i);
                    self.write_dmem8(line + ((off + i) & 0xF) as u32, b);
                }
            }
            0x0B => { // STV (8x8 diagonal transpose store)
                let a = base_addr.wrapping_add((off7 << 4) as u32);
                let line = a & !7;
                let off = (a & 7) as usize;
                let base_reg = vt & 0x18;
                let start_reg = e >> 1;
                for i in 0..8 {
                    let reg = base_reg | ((start_reg + i) & 7);
                    let bytes = self.vu.vpr[reg][i].to_be_bytes();
                    self.write_dmem8(line + ((off + i * 2) & 0xF) as u32, bytes[0]);
                    self.write_dmem8(line + ((off + i * 2 + 1) & 0xF) as u32, bytes[1]);
                }
            }
            _ => { log_unhandled_rsp("swc2", self.pc.wrapping_sub(4) & 0xFFC, instr); }
        }
    }
}

pub (crate) fn log_unhandled_rsp(tag: &str, pc: u32, instr: u32) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("N64_DIAG").is_some()) {
        return;
    }
    static COUNT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    if COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 16 {
        println!("RSP_UNHANDLED {tag} pc={pc:03X} instr={instr:08X} op={:02X} funct={:02X}",
            instr >> 26, instr & 0x3F);
    }
}
