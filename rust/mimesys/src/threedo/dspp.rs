use std::collections::VecDeque;
use serde::{Deserialize, Serialize};

const NRAM_SIZE: usize = 1024;
const EI_SIZE: usize = 128;
const IRAM_SIZE: usize = 512; // 0x100..=0x2FF
const EO_SIZE: usize = 256;   // 0x300..=0x3FF

#[derive(Serialize, Deserialize)]
pub struct Dspp {
    pub running: bool,
    pub nram: Vec<u16>,
    pub ei: Vec<u16>,
    pub iram: Vec<u16>,
    pub eo: Vec<u16>,

    // Execution registers
    pc: u16,
    stack: [u16; 4],
    sp: u8,
    rbase: u16,
    rmap: u8,
    acc: i32, // 20-bit signed, sign-extended into i32
    flag_n: bool,
    flag_z: bool,
    flag_v: bool,
    flag_c: bool,
    flag_x: bool,

    // Hardware peripherals
    clock: u16,
    noise: u32,
    pub sema_data: u16,
    pub sema_status: u16,
    pub sema_ack_data: u16,
    pub sema_ack_ready: bool,
    pub int_pending: bool,

    // Stereo 16-bit DAC latches
    pub dac_l: i16,
    pub dac_r: i16,

    // 13 input DMA FIFOs (0x0F0..=0x0FC) and 4 output DMA FIFOs (0x3F0..=0x3F3)
    pub fifo_in: Vec<VecDeque<u16>>,
    pub fifo_out: Vec<VecDeque<u16>>,
    #[serde(skip)]
    pub trace: bool,
}

impl Dspp {
    pub fn new() -> Self {
        Self {
            running: false,
            nram: vec![0x8380; NRAM_SIZE],
            ei: vec![0; EI_SIZE],
            iram: vec![0; IRAM_SIZE],
            eo: vec![0; EO_SIZE],
            pc: 0,
            stack: [0; 4],
            sp: 0,
            rbase: 0x100,
            rmap: 0,
            acc: 0,
            flag_n: false,
            flag_z: false,
            flag_v: false,
            flag_c: false,
            flag_x: false,
            clock: 0,
            noise: 0x1234_5678,
            sema_data: 0,
            sema_status: 0,
            sema_ack_data: 0,
            sema_ack_ready: true,
            int_pending: false,
            dac_l: 0,
            dac_r: 0,
            fifo_in: (0..13).map(|_| VecDeque::with_capacity(16)).collect(),
            fifo_out: (0..4).map(|_| VecDeque::with_capacity(16)).collect(),
            trace: false,
        }
    }

    pub fn reset(&mut self) {
        self.running = false;
        self.nram.fill(0x8380);
        self.ei.fill(0);
        self.iram.fill(0);
        self.eo.fill(0);
        self.reset_core();
        self.sema_data = 0;
        self.sema_status = 0;
        self.sema_ack_data = 0;
        self.sema_ack_ready = true;
        self.int_pending = false;
        self.dac_l = 0;
        self.dac_r = 0;
        self.flush_fifos(0x000F_1FFF);
    }

    pub fn reset_core(&mut self) {
        self.pc = 0;
        self.sp = 0;
        self.rbase = 0x100;
        self.rmap = 0;
        self.acc = 0;
        self.flag_n = false;
        self.flag_z = false;
        self.flag_v = false;
        self.flag_c = false;
        self.flag_x = false;
    }

    pub fn flush_fifos(&mut self, mask: u32) {
        for ch in 0..13 {
            if (mask & (1 << ch)) != 0 {
                self.fifo_in[ch].clear();
            }
        }
        for ch in 0..4 {
            if (mask & (1 << (16 + ch))) != 0 {
                self.fifo_out[ch].clear();
            }
        }
    }

    pub fn host_write_sema(&mut self, val: u32) {
        self.sema_data = (val & 0xFFFF) as u16;
        self.sema_status |= 0x0008;
        self.sema_ack_ready = false;
    }

    pub fn host_read_sema(&self) -> u32 {
        ((self.sema_ack_ready as u32) << 18) | (self.sema_ack_data as u32)
    }

    pub fn take_int(&mut self) -> bool {
        std::mem::take(&mut self.int_pending)
    }

    #[inline]
    fn fetch(&mut self) -> u16 {
        let w = self.nram[(self.pc as usize) & 0x3FF];
        self.pc = (self.pc + 1) & 0x3FF;
        w
    }

    #[inline]
    fn rbase_addr(&self, reg4: u16) -> u16 {
        let off = reg4 & 0xF;
        let base = match self.rmap {
            0 => self.rbase,
            1 => self.rbase & !0x07,
            2 => self.rbase & !0x0F,
            3 => self.rbase & !0x1F,
            _ => self.rbase,
        };
        0x100 | ((base.wrapping_add(off)) & 0x1FF)
    }

    fn next_noise(&mut self) -> u16 {
        let b = ((self.noise >> 31) ^ (self.noise >> 21) ^ (self.noise >> 1) ^ self.noise) & 1;
        self.noise = (self.noise << 1) | b;
        (self.noise & 0xFFFF) as u16
    }

    fn read_mem<F>(&mut self, addr: u16, dma: &mut F) -> u16
    where
        F: FnMut(usize, &mut VecDeque<u16>, bool),
    {
        let a = addr & 0x3FF;
        match a {
            0x000..=0x07F => self.ei[a as usize],
            0x0D0..=0x0DC => {
                let ch = (a - 0x0D0) as usize;
                while self.fifo_in[ch].len() < 2 {
                    let before = self.fifo_in[ch].len();
                    dma(ch, &mut self.fifo_in[ch], false);
                    if self.fifo_in[ch].len() == before {
                        break;
                    }
                }
                self.fifo_in[ch].len() as u16
            }
            0x0E0..=0x0E3 => self.fifo_out[(a - 0x0E0) as usize].len() as u16,
            0x0EC => self.sema_status,
            0x0ED => self.sema_data,
            0x0EE => self.next_noise(),
            0x0EF => self.clock,
            0x0F0..=0x0FC => {
                let ch = (a - 0x0F0) as usize;
                if self.fifo_in[ch].is_empty() {
                    dma(ch, &mut self.fifo_in[ch], false);
                }
                self.fifo_in[ch].pop_front().unwrap_or(0)
            }
            0x100..=0x2FF => self.iram[(a - 0x100) as usize],
            0x300..=0x3FF => self.eo[(a - 0x300) as usize],
            _ => 0,
        }
    }

    fn write_mem<F>(&mut self, addr: u16, val: u16, dma: &mut F)
    where
        F: FnMut(usize, &mut VecDeque<u16>, bool),
    {
        let a = addr & 0x3FF;
        match a {
            0x100..=0x2FF => self.iram[(a - 0x100) as usize] = val,
            0x300..=0x3FF => {
                self.eo[(a - 0x300) as usize] = val;
                match a {
                    0x3ED => {
                        self.sema_ack_data = val;
                        self.sema_status &= !0x0008;
                        self.sema_ack_ready = true;
                    }
                    0x3EE => {
                        self.int_pending = true;
                    }
                    0x3EF => {
                        self.clock = val;
                    }
                    0x3F0..=0x3F3 => {
                        let ch = (a - 0x3F0) as usize;
                        self.fifo_out[ch].push_back(val);
                        if self.fifo_out[ch].len() >= 2 {
                            dma(ch, &mut self.fifo_out[ch], true);
                        }
                    }
                    0x3FE => self.dac_l = val as i16,
                    0x3FF => self.dac_r = val as i16,
                    _ => {}
                }
            }
            _ => {}
        }
    }

    /// Decode `count` operands into `(values_16, writeback_addr, is_mem_addr_for_last_op)`.
    fn decode_operands<F>(
        &mut self,
        count: usize,
        last_is_dst: bool,
        dma: &mut F,
    ) -> ([u16; 3], Option<u16>, Option<u16>)
    where
        F: FnMut(usize, &mut VecDeque<u16>, bool),
    {
        let mut vals = [0u16; 3];
        let mut wb_addr: Option<u16> = None;
        let mut dst_addr: Option<u16> = None;
        let mut idx = 0usize;

        while idx < count {
            let op = self.fetch();
            if (op & 0x8000) == 0 {
                // 3 packed 5-bit RBASE-relative operands: 0 | op0[14:10] | op1[9:5] | op2[4:0]
                let fields = [(op >> 10) & 0x1F, (op >> 5) & 0x1F, op & 0x1F];
                for f in fields {
                    if idx >= count {
                        break;
                    }
                    let mut addr = self.rbase_addr(f & 0xF);
                    if (f & 0x10) != 0 {
                        addr = self.read_mem(addr, dma);
                    }
                    if last_is_dst && idx == count - 1 {
                        dst_addr = Some(addr);
                    } else {
                        vals[idx] = self.read_mem(addr, dma);
                    }
                    idx += 1;
                }
            } else if (op & 0xC000) == 0xC000 {
                // 13-bit immediate
                let imm = if (op & 0x2000) != 0 {
                    // Left-justified (bits 12..0 -> bits 15..3)
                    (op & 0x1FFF) << 3
                } else {
                    // Right-justified, sign-extended from 13 bits
                    let s = ((op & 0x1FFF) as i16) << 3 >> 3;
                    s as u16
                };
                vals[idx] = imm;
                idx += 1;
            } else if (op & 0xE000) == 0x8000 {
                // Single 10-bit direct/indirect address (bit 11 = writeback, bit 10 = indirect)
                let wb = (op & 0x0800) != 0;
                let ind = (op & 0x0400) != 0;
                let mut addr = op & 0x03FF;
                if ind {
                    addr = self.read_mem(addr, dma);
                }
                if last_is_dst && idx == count - 1 {
                    dst_addr = Some(addr);
                } else {
                    vals[idx] = self.read_mem(addr, dma);
                    if wb {
                        wb_addr = Some(addr);
                    }
                }
                idx += 1;
            } else {
                // 0xA000..=0xBFFF: 1 or 2 packed 5-bit RBASE-relative operands
                let two = (op & 0x0400) != 0;
                let wb1 = (op & 0x0800) != 0;
                let wb2 = (op & 0x1000) != 0;
                if two {
                    let fields = [((op >> 5) & 0x1F, wb2), (op & 0x1F, wb1)];
                    for (f, wb) in fields {
                        if idx >= count {
                            break;
                        }
                        let mut addr = self.rbase_addr(f & 0xF);
                        if (f & 0x10) != 0 {
                            addr = self.read_mem(addr, dma);
                        }
                        if last_is_dst && idx == count - 1 {
                            dst_addr = Some(addr);
                        } else {
                            vals[idx] = self.read_mem(addr, dma);
                            if wb {
                                wb_addr = Some(addr);
                            }
                        }
                        idx += 1;
                    }
                } else {
                    let f = op & 0x1F;
                    let mut addr = self.rbase_addr(f & 0xF);
                    if (f & 0x10) != 0 {
                        addr = self.read_mem(addr, dma);
                    }
                    if last_is_dst && idx == count - 1 {
                        dst_addr = Some(addr);
                    } else {
                        vals[idx] = self.read_mem(addr, dma);
                        if wb1 {
                            wb_addr = Some(addr);
                        }
                    }
                    idx += 1;
                }
            }
        }
        (vals, wb_addr, dst_addr)
    }

    fn eval_branch_cond(&self, instr: u16) -> bool {
        let code = (instr >> 10) & 0x3F;
        match code {
            // Axxx / Exxx: V, Z, N
            0x28 => self.flag_v,                                  // A0: BVS
            0x29 => self.flag_z,                                  // A4: BEQ
            0x2A => self.flag_n,                                  // A8: BMI
            0x2B => self.flag_n || self.flag_z,                   // AC: BLE (N||Z)
            0x38 => !self.flag_v,                                 // E0: BVC
            0x39 => !self.flag_z,                                 // E4: BNE
            0x3A => !self.flag_n,                                 // E8: BPL
            0x3B => !self.flag_n && !self.flag_z,                 // EC: BGT (!N && !Z)

            // Bxxx / Fxxx: V, Z, N^V
            0x2C => self.flag_v,                                  // B0: BVS
            0x2D => self.flag_z,                                  // B4: BEQ
            0x2E => self.flag_n ^ self.flag_v,                    // B8: BLT
            0x2F => self.flag_z || (self.flag_n ^ self.flag_v),   // BC: BLE
            0x3C => !self.flag_v,                                 // F0: BVC
            0x3D => !self.flag_z,                                 // F4: BNE
            0x3E => self.flag_n == self.flag_v,                   // F8: BGE
            0x3F => !self.flag_z && (self.flag_n == self.flag_v), // FC: BGT

            // Cxxx / Dxxx: X, Z, C
            0x30 => self.flag_x,                                  // C0: BXS
            0x31 => self.flag_z,                                  // C4: BEQ
            0x32 => self.flag_c,                                  // C8: BCS
            0x33 => self.flag_c || self.flag_z,                   // CC: C || Z
            0x34 => !self.flag_x,                                 // D0: BXC
            0x35 => !self.flag_z,                                 // D4: BNE
            0x36 => !self.flag_c,                                 // D8: BCC
            0x37 => !self.flag_c && !self.flag_z,                 // DC: !C && !Z
            _ => false,
        }
    }

    #[inline]
    fn sext20(v: i32) -> i32 {
        (v << 12) >> 12
    }

    /// Execute one full 44.1 kHz DSPP frame from `PC = 0` until `SLEEP` (or cycle cap).
    pub fn step_frame<F>(&mut self, mut dma: F) -> (i16, i16)
    where
        F: FnMut(usize, &mut VecDeque<u16>, bool),
    {
        if !self.running {
            return (0, 0);
        }
        self.pc = 0;
        self.sp = 0;

        for _ in 0..565 {
            self.clock = self.clock.wrapping_sub(1);
            let instr = self.fetch();
            if self.trace {
                println!(
                    "  DSPP pc={:03X} op={:04X} acc={:05X} N={} Z={} V={} C={} rbase={:03X}",
                    self.pc.wrapping_sub(1) & 0x3FF,
                    instr,
                    self.acc & 0xF_FFFF,
                    self.flag_n as u8,
                    self.flag_z as u8,
                    self.flag_v as u8,
                    self.flag_c as u8,
                    self.rbase,
                );
            }

            if (instr & 0x8000) == 0 {
                // Arithmetic instruction
                let num_ops = ((instr >> 13) & 3) as usize;
                let mult_op1 = (instr & 0x1000) != 0;
                let muxa = (instr >> 10) & 3;
                let muxb = (instr >> 8) & 3;
                let alu = (instr >> 4) & 0xF;
                let bs = instr & 0xF;

                // How many source operands are consumed by multiplier + MUXA + MUXB?
                let mut src_ops = 0usize;
                if muxa == 3 {
                    src_ops += if mult_op1 { 2 } else { 1 };
                } else if muxa == 1 {
                    src_ops = src_ops.max(1);
                } else if muxa == 2 {
                    src_ops = src_ops.max(2);
                }
                let alu_op_base = if muxa == 3 {
                    if mult_op1 { 2 } else { 1 }
                } else {
                    0
                };
                if muxb == 1 {
                    src_ops = src_ops.max(alu_op_base + 1);
                } else if muxb == 2 {
                    src_ops = src_ops.max(alu_op_base + 2);
                }

                let has_dst = num_ops > src_ops;
                let (vals, wb_addr, dst_addr) = self.decode_operands(num_ops, has_dst, &mut dma);

                // Multiplier (signed 1.15 -> 20-bit signed)
                let mult_out: i32 = if muxa == 3 {
                    let (m1, m2) = if mult_op1 {
                        (vals[0] as i16 as i32, vals[1] as i16 as i32)
                    } else {
                        ((self.acc >> 4) as i16 as i32, vals[0] as i16 as i32)
                    };
                    ((m1 * m2) >> 11) as i32
                } else {
                    0
                };

                let a: i32 = match muxa {
                    0 => self.acc,
                    1 => (vals[0] as i16 as i32) << 4,
                    2 => (vals[1] as i16 as i32) << 4,
                    _ => mult_out,
                };
                let b: i32 = match muxb {
                    0 => self.acc,
                    1 => (vals[alu_op_base] as i16 as i32) << 4,
                    2 => (vals[alu_op_base + 1] as i16 as i32) << 4,
                    _ => 0,
                };

                let mut carry = false;
                let mut overflow = false;
                let raw: i32 = match alu {
                    0 => a, // TRA (arith)
                    1 => {
                        let r = -a;
                        overflow = r > 0x7_FFFF || r < -0x8_0000;
                        carry = a != 0;
                        r
                    }
                    2 => {
                        let r = a + b;
                        carry = ((a as u32 & 0xF_FFFF) + (b as u32 & 0xF_FFFF)) > 0xF_FFFF;
                        overflow = r > 0x7_FFFF || r < -0x8_0000;
                        r
                    }
                    3 => {
                        let r = a + b + if self.flag_c { 0x10 } else { 0 };
                        carry = ((a as u32 & 0xF_FFFF) + (b as u32 & 0xF_FFFF) + if self.flag_c { 0x10 } else { 0 }) > 0xF_FFFF;
                        overflow = r > 0x7_FFFF || r < -0x8_0000;
                        r
                    }
                    4 => {
                        let r = a - b;
                        carry = (a as u32 & 0xF_FFFF) < (b as u32 & 0xF_FFFF);
                        overflow = r > 0x7_FFFF || r < -0x8_0000;
                        r
                    }
                    5 => {
                        let borrow = if self.flag_c { 0x10 } else { 0 };
                        let r = a - b - borrow;
                        carry = (a as u32 & 0xF_FFFF) < ((b as u32 & 0xF_FFFF) + borrow as u32);
                        overflow = r > 0x7_FFFF || r < -0x8_0000;
                        r
                    }
                    6 => {
                        let r = a + 0x10;
                        carry = (a as u32 & 0xF_FFFF) + 0x10 > 0xF_FFFF;
                        overflow = r > 0x7_FFFF || r < -0x8_0000;
                        r
                    }
                    7 => {
                        let r = a - 0x10;
                        carry = (a as u32 & 0xF_FFFF) < 0x10;
                        overflow = r > 0x7_FFFF || r < -0x8_0000;
                        r
                    }
                    8 => a,              // TRA (logical)
                    9 => Self::sext20(!a),
                    10 => a & b,
                    11 => Self::sext20(!(a & b)),
                    12 => a | b,
                    13 => Self::sext20(!(a | b)),
                    14 => a ^ b,
                    _ => Self::sext20(!(a ^ b)),
                };

                // Barrel shifter / clipper
                let shifted: i32 = match bs {
                    0 => Self::sext20(raw),
                    1 => Self::sext20(raw << 1),
                    2 => Self::sext20(raw << 2),
                    3 => Self::sext20(raw << 3),
                    4 => Self::sext20(raw << 4),
                    5 => Self::sext20(raw << 5),
                    6 => Self::sext20(raw << 8),
                    7 => {
                        // Clip on overflow
                        if raw > 0x7_FFFF {
                            0x7_FFFF
                        } else if raw < -0x8_0000 {
                            -0x8_0000
                        } else {
                            Self::sext20(raw)
                        }
                    }
                    9 => Self::sext20(raw >> 16),
                    10 => Self::sext20(raw >> 8),
                    11 => Self::sext20(raw >> 5),
                    12 => Self::sext20(raw >> 4),
                    13 => Self::sext20(raw >> 3),
                    14 => Self::sext20(raw >> 2),
                    15 => Self::sext20(raw >> 1),
                    _ => Self::sext20(raw),
                };

                self.acc = shifted;
                self.flag_n = shifted < 0;
                self.flag_z = shifted == 0;
                self.flag_v = overflow;
                self.flag_c = carry;
                self.flag_x = (shifted & 0xF) == 0;

                let out16 = (shifted >> 4) as u16;
                if let Some(addr) = dst_addr {
                    self.write_mem(addr, out16, &mut dma);
                }
                if let Some(addr) = wb_addr {
                    self.write_mem(addr, out16, &mut dma);
                }
            } else if (instr & 0xFC00) == 0x8000 {
                // Super-special: NOP, BAC, RBASE, RTS, SLEEP, RMAP
                match (instr >> 7) & 0x7 {
                    0 => {} // NOP (0x8000)
                    1 => {
                        // BAC: branch to accumulator
                        self.pc = ((self.acc >> 4) as u16) & 0x3FF;
                    }
                    2 => {
                        // RBASE (0x8100..0x817F): 4-word granularity in I-RAM
                        self.rbase = 0x100 | (((instr & 0x7F) << 2) & 0x1FF);
                    }
                    3 => {
                        // RMAP (0x8180..0x81FF)
                        self.rmap = (instr & 0x7) as u8;
                    }
                    4 => {
                        // RTS (0x8200)
                        if self.sp > 0 {
                            self.sp -= 1;
                            self.pc = self.stack[self.sp as usize];
                        }
                    }
                    7 => {
                        // SLEEP (0x8380)
                        break;
                    }
                    _ => {}
                }
            } else if (instr & 0xFC00) == 0x8400 {
                // JUMP
                self.pc = instr & 0x3FF;
            } else if (instr & 0xFC00) == 0x8800 {
                // JSR
                if (self.sp as usize) < self.stack.len() {
                    self.stack[self.sp as usize] = self.pc;
                    self.sp += 1;
                }
                self.pc = instr & 0x3FF;
            } else if (instr & 0xFC00) == 0x8C00 {
                // BFX (branch if exact)
                if self.flag_x {
                    self.pc = instr & 0x3FF;
                }
            } else if (instr & 0xF800) == 0x9000 {
                // MOVE [RBASE + reg] <- op
                let ind = (instr & 0x0400) != 0;
                let mut dst = self.rbase_addr(instr & 0xF);
                if ind {
                    dst = self.read_mem(dst, &mut dma);
                }
                let (vals, _, _) = self.decode_operands(1, false, &mut dma);
                self.write_mem(dst, vals[0], &mut dma);
            } else if (instr & 0xF800) == 0x9800 {
                // MOVE [addr] <- op (bit 10 = indirect)
                let ind = (instr & 0x0400) != 0;
                let mut dst = instr & 0x3FF;
                if ind {
                    dst = self.read_mem(dst, &mut dma);
                }
                let (vals, _, _) = self.decode_operands(1, false, &mut dma);
                self.write_mem(dst, vals[0], &mut dma);
            } else {
                // Conditional branch (0xA000..=0xFFFF)
                if self.eval_branch_cond(instr) {
                    self.pc = instr & 0x3FF;
                }
            }
        }

        (self.dac_l, self.dac_r)
    }
}