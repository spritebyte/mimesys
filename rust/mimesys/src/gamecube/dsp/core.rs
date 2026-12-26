//! The DSP itself (LLE): registers, its memories (IRAM / IROM / DRAM / COEF), the
//! hardware registers at FFxx (mailboxes, DMA, the accelerator), stacks, exceptions and the
//! code analyzer (loop ends, idle loops). After Dolphin's DSPCore.cpp, DSPHWInterface.cpp,
//! DSPMemoryMap.cpp, DSPStacks.cpp, DSPAccelerator.cpp and DSPAnalyzer.cpp
//! (GPL-2.0-or-later). The ROMs are Dolphin's free replacements (Data/Sys/GC).

use super::tables;

pub const IRAM_SIZE: usize = 0x1000;
pub const DRAM_SIZE: usize = 0x1000;
pub const COEF_SIZE: usize = 0x800;
pub const RESET_VECTOR: u16 = 0x8000;
pub const STACK_MASK: u8 = 0x1F;

// control register (the CPU side's DSPCR, the bits the DSP owns)
pub const CR_RESET: u16 = 0x0001;
pub const CR_EXTERNAL_INT: u16 = 0x0002;
pub const CR_HALT: u16 = 0x0004;
pub const CR_INIT_CODE: u16 = 0x0400;
pub const CR_INIT: u16 = 0x0800;

// SR bits
pub const SR_CARRY: u16 = 0x0001;
pub const SR_OVERFLOW: u16 = 0x0002;
pub const SR_ARITH_ZERO: u16 = 0x0004;
pub const SR_SIGN: u16 = 0x0008;
pub const SR_OVER_S32: u16 = 0x0010;
pub const SR_TOP2BITS: u16 = 0x0020;
pub const SR_LOGIC_ZERO: u16 = 0x0040;
pub const SR_OVERFLOW_STICKY: u16 = 0x0080;
pub const SR_100: u16 = 0x0100;
pub const SR_INT_ENABLE: u16 = 0x0200;
pub const SR_EXT_INT_ENABLE: u16 = 0x0800;
pub const SR_MUL_MODIFY: u16 = 0x2000;
pub const SR_40_MODE_BIT: u16 = 0x4000;
pub const SR_MUL_UNSIGNED: u16 = 0x8000;
pub const SR_CMP_MASK: u16 = 0x3F;

// exceptions
pub const EXC_STACK_OVERFLOW: u8 = 1;
pub const EXC_ACCEL_RAW_READ: u8 = 3;
pub const EXC_ACCEL_RAW_WRITE: u8 = 4;
pub const EXC_ACCEL_SAMPLE_READ: u8 = 5;
pub const EXC_EXTERNAL: u8 = 7;

// hardware registers (FFxx)
const COEF_A1_0: usize = 0xA0;
const DSCR: usize = 0xC9;
const DSBL: usize = 0xCB;
const DSPA: usize = 0xCD;
const DSMAH: usize = 0xCE;
const DSMAL: usize = 0xCF;
const FORMAT: usize = 0xD1;
const ACDRAW: usize = 0xD3;
const ACSAH: usize = 0xD4;
const ACSAL: usize = 0xD5;
const ACEAH: usize = 0xD6;
const ACEAL: usize = 0xD7;
const ACCAH: usize = 0xD8;
const ACCAL: usize = 0xD9;
const PRED_SCALE: usize = 0xDA;
const YN1: usize = 0xDB;
const YN2: usize = 0xDC;
const ACDSAMP: usize = 0xDD;
const GAIN: usize = 0xDE;
const ACIN: usize = 0xDF;
const AMDM: usize = 0xEF;
const DIRQ: usize = 0xFB;
const DMBH: usize = 0xFC;
const DMBL: usize = 0xFD;
const CMBH: usize = 0xFE;
const CMBL: usize = 0xFF;

// analyzer flags
pub const CODE_START_OF_INST: u8 = 1;
pub const CODE_IDLE_SKIP: u8 = 2;
pub const CODE_LOOP_START: u8 = 4;
pub const CODE_LOOP_END: u8 = 8;

#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
pub struct Regs {
    pub ar: [u16; 4],
    pub ix: [u16; 4],
    pub wr: [u16; 4],
    pub st: [u16; 4],
    pub cr: u16,
    pub sr: u16,
    /// l, m, h, m2
    pub prod: [u16; 4],
    /// (l, h)
    pub ax: [[u16; 2]; 2],
    /// l, m, and h as 32 bits so the 64-bit value is fully sign-extended (8 bits used)
    pub ac: [(u16, u16, u32); 2],
}

impl Regs {
    pub fn ac_val(&self, r: usize) -> u64 { let (l, m, h) = self.ac[r]; (h as u64) << 32 | (m as u64) << 16 | l as u64 }
    pub fn set_ac_val(&mut self, r: usize, v: u64) { self.ac[r] = (v as u16, (v >> 16) as u16, (v >> 32) as u32); }
    pub fn prod_val(&self) -> u64 { let p = self.prod; (p[3] as u64) << 48 | (p[2] as u64) << 32 | (p[1] as u64) << 16 | p[0] as u64 }
    pub fn set_prod_val(&mut self, v: u64) { self.prod = [v as u16, (v >> 16) as u16, (v >> 32) as u16, (v >> 48) as u16]; }
    pub fn ax_val(&self, r: usize) -> u32 { (self.ax[r][1] as u32) << 16 | self.ax[r][0] as u32 }
}

/// The accelerator: sample reads (ADPCM / PCM) from ARAM, raw reads / writes
#[derive(Clone, Default)]
pub struct Accelerator {
    pub start: u32,
    pub end: u32,
    pub current: u32,
    pub format: u16,
    pub gain: i16,
    pub yn1: i16,
    pub yn2: i16,
    pub pred_scale: u16,
    pub input: u16,
    pub reads_stopped: bool,
}

pub struct DspCore {
    pub r: Regs,
    pub pc: u16,
    pub control_reg: u16,
    pub init_code_clear: u64,
    pub stack_ptrs: [u8; 4],
    pub stacks: [[u16; 32]; 4],
    pub exceptions: u8,
    pub iram: Vec<u16>,
    pub dram: Vec<u16>,
    pub irom: Vec<u16>,
    pub coef: Vec<u16>,
    pub ifx: [u16; 256],
    /// CPU (to the DSP) and DSP (to the CPU) mailboxes; bit 31 = full
    pub mailbox: [u32; 2],
    pub accel: Accelerator,
    pub aram: Vec<u8>,
    pub code_flags: Box<[u8; 0x10000]>,
    /// the interpreter's write-back log for extended ops
    pub wb_log: [u16; 7],
    pub wb_idx: [i8; 8],
    /// the DSP asked for an interrupt to the CPU (DIRQ)
    pub irq_to_cpu: bool,
    /// main RAM written by DMA since the hardware last looked: (address, length)
    pub dma_log: Vec<(u32, u32)>,
    /// main RAM during a run (for DMA): pointer / length, set by `with_ram`
    ram: *mut u8,
    ram_len: usize,
    /// drawing in the background: RAM it's still using (DMA waits for it)
    pub fence: Option<std::sync::Arc<crate::gamecube::gpu::background::Shared>>,
    pub steps: u64,
    /// IRAM DMAs (microcode uploads), for the log
    pub ucode_loads: u32,
    /// op dispatch tables (indices into tables::OPS / EXT_OPS, and TEMPLATES)
    pub op_index: Vec<u8>,
    pub ext_index: Vec<u8>,
    pub tmpl_index: Vec<u8>,
    /// instructions as decoded where they last ran (IRAM, then IROM): used while the word
    /// there is still the same
    pub decoded: Box<[Decoded; 0x2000]>,
}

/// An instruction's word, its op, and its extended op if it has one
#[derive(Clone, Copy)]
pub struct Decoded { pub inst: u16, pub op: super::interp::Op, pub ext: Option<super::interp::Op> }

// (the raw RAM pointer is only used while a borrow of the RAM is held, in with_ram)
unsafe impl Send for DspCore {}

pub const MBOX_CPU: usize = 0;
pub const MBOX_DSP: usize = 1;

fn rom_words(b: &[u8]) -> Vec<u16> { b.chunks_exact(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect() }

impl DspCore {
    pub fn new(aram_size: usize) -> Self {
        let mut d = DspCore {
            r: Regs::default(), pc: 0, control_reg: CR_INIT | CR_HALT, init_code_clear: 0,
            stack_ptrs: [0; 4], stacks: [[0; 32]; 4], exceptions: 0,
            iram: vec![0x0021; IRAM_SIZE], dram: vec![0; DRAM_SIZE],
            irom: rom_words(include_bytes!("dsp_rom.bin")), coef: rom_words(include_bytes!("dsp_coef.bin")),
            ifx: [0; 256], mailbox: [0; 2], accel: Accelerator::default(), aram: vec![0; aram_size],
            code_flags: Box::new([0; 0x10000]), wb_log: [0; 7], wb_idx: [-1; 8], irq_to_cpu: false, dma_log: Vec::new(),
            ram: std::ptr::null_mut(), ram_len: 0, fence: None, steps: 0, ucode_loads: 0,
            op_index: Vec::new(), ext_index: Vec::new(), tmpl_index: Vec::new(),
            decoded: Box::new([Decoded { inst: 0, op: DspCore::nop, ext: None }; 0x2000]),
        };
        d.r.wr = [0xFFFF; 4];
        d.r.sr |= SR_INT_ENABLE | SR_EXT_INT_ENABLE;
        d.build_tables();
        d
    }

    fn build_tables(&mut self) {
        let find = |list: &[(u16, u16)], i: u16| list.iter().position(|&(o, m)| i & m == o).map_or(0xFF, |p| p as u8);
        let ops: Vec<(u16, u16)> = tables::OPS.iter().map(|&(o, m, _)| (o, m)).collect();
        let ext: Vec<(u16, u16)> = tables::EXT_OPS.iter().map(|&(o, m, _)| (o, m)).collect();
        let tm: Vec<(u16, u16)> = tables::TEMPLATES.iter().map(|&(o, m, _, _)| (o, m)).collect();
        self.op_index = (0..=0xFFFFu32).map(|i| find(&ops, i as u16)).collect();
        self.tmpl_index = (0..=0xFFFFu32).map(|i| find(&tm, i as u16)).collect();
        self.ext_index = (0..256u32).map(|i| find(&ext, i as u16)).collect();
        let nop = self.decode_inst(0);
        self.decoded.fill(nop);
    }

    /// (size, extended) of an instruction, as Dolphin's op templates (unknown: 1, false)
    pub fn template(&self, inst: u16) -> (u8, bool) {
        match self.tmpl_index[inst as usize] {
            0xFF => (1, false),
            t => { let (_, _, s, e) = tables::TEMPLATES[t as usize]; (s, e) }
        }
    }

    /// Run with main RAM reachable for DMA
    pub fn with_ram<T>(&mut self, ram: &mut [u8], f: impl FnOnce(&mut Self) -> T) -> T {
        self.ram = ram.as_mut_ptr();
        self.ram_len = ram.len();
        let v = f(self);
        self.ram = std::ptr::null_mut();
        self.ram_len = 0;
        v
    }

    fn ram_read(&self, a: usize) -> u8 {
        if self.ram.is_null() || a >= self.ram_len { 0 } else { unsafe { *self.ram.add(a) } }
    }
    fn ram_write(&mut self, a: usize, v: u8) {
        if !self.ram.is_null() && a < self.ram_len { unsafe { *self.ram.add(a) = v } }
    }

    pub fn reset(&mut self) {
        self.pc = RESET_VECTOR;
        self.r.wr = [0xFFFF; 4];
        self.analyze();
    }

    // ---- memory ----

    pub fn read_imem(&self, a: u16) -> u16 {
        match a >> 12 {
            0 => self.iram[a as usize & 0xFFF],
            8 => self.irom.get(a as usize & 0xFFF).copied().unwrap_or(0),
            _ => 0,
        }
    }

    pub fn read_dmem(&mut self, a: u16) -> u16 {
        match a >> 12 {
            0 => self.dram[a as usize & 0xFFF],
            1 => self.coef.get(a as usize & 0x7FF).copied().unwrap_or(0),
            0xF => self.read_ifx(a),
            _ => 0,
        }
    }

    pub fn write_dmem(&mut self, a: u16, v: u16) {
        match a >> 12 {
            0 => self.dram[a as usize & 0xFFF] = v,
            0xF => self.write_ifx(a, v),
            _ => {}
        }
    }

    pub fn fetch(&mut self) -> u16 { let v = self.read_imem(self.pc); self.pc = self.pc.wrapping_add(1); v }
    pub fn peek(&self) -> u16 { self.read_imem(self.pc) }
    pub fn skip_instruction(&mut self) { let (s, _) = self.template(self.peek()); self.pc = self.pc.wrapping_add(s as u16); }

    // ---- stacks / exceptions ----

    pub fn store_stack(&mut self, s: usize, v: u16) {
        self.stack_ptrs[s] = self.stack_ptrs[s].wrapping_add(1) & STACK_MASK;
        self.stacks[s][self.stack_ptrs[s] as usize] = self.r.st[s];
        self.r.st[s] = v;
    }

    pub fn pop_stack(&mut self, s: usize) -> u16 {
        let v = self.r.st[s];
        self.r.st[s] = self.stacks[s][self.stack_ptrs[s] as usize];
        self.stack_ptrs[s] = self.stack_ptrs[s].wrapping_sub(1) & STACK_MASK;
        v
    }

    pub fn set_exception(&mut self, e: u8) { self.exceptions |= 1 << e; }

    pub fn check_external_interrupt(&mut self) {
        if self.r.sr & SR_EXT_INT_ENABLE == 0 { return; }
        self.set_exception(EXC_EXTERNAL);
        self.control_reg &= !CR_EXTERNAL_INT;
    }

    pub fn check_exceptions(&mut self) -> bool {
        if self.exceptions == 0 { return false; }
        for i in (1..=7).rev() {
            if self.exceptions & (1 << i) != 0 && (self.r.sr & SR_INT_ENABLE != 0 || i == EXC_EXTERNAL) {
                let pc = self.pc;
                self.store_stack(0, pc);
                let sr = self.r.sr;
                self.store_stack(1, sr);
                self.pc = i as u16 * 2;
                self.exceptions &= !(1 << i);
                if i == 7 { self.r.sr &= !SR_EXT_INT_ENABLE } else { self.r.sr &= !SR_INT_ENABLE }
                return true;
            }
        }
        false
    }

    // ---- mailboxes ----

    pub fn read_mailbox_low(&mut self, m: usize) -> u16 { let v = self.mailbox[m]; self.mailbox[m] = v & !0x8000_0000; v as u16 }
    pub fn read_mailbox_high(&self, m: usize) -> u16 { (self.mailbox[m] >> 16) as u16 }
    pub fn write_mailbox_low(&mut self, m: usize, v: u16) { self.mailbox[m] = (self.mailbox[m] & !0xFFFF) | v as u32 | 0x8000_0000; }
    pub fn write_mailbox_high(&mut self, m: usize, v: u16) { self.mailbox[m] = ((self.mailbox[m] & 0xFFFF) | (v as u32) << 16) & !0x8000_0000; }

    // ---- hardware registers ----

    pub fn write_ifx(&mut self, a: u16, v: u16) {
        let r = a as usize & 0xFF;
        match r {
            DIRQ => if v & 1 != 0 { self.irq_to_cpu = true },
            DMBH => self.write_mailbox_high(MBOX_DSP, v),
            DMBL => self.write_mailbox_low(MBOX_DSP, v),
            CMBH => self.write_mailbox_high(MBOX_CPU, v),
            CMBL => self.write_mailbox_low(MBOX_CPU, v),
            DSBL => {
                self.ifx[DSBL] = v;
                self.ifx[DSCR] |= 4;
                if self.ifx[AMDM] == 0 { self.do_dma(); }
                self.ifx[DSCR] &= !4;
                self.ifx[DSBL] = 0;
            }
            DSPA | DSMAH | DSMAL | DSCR => self.ifx[r] = v,
            ACSAH => self.accel_set_start((v as u32) << 16 | (self.accel.start & 0xFFFF)),
            ACSAL => self.accel_set_start((self.accel.start >> 16) << 16 | v as u32),
            ACEAH => self.accel_set_end((v as u32) << 16 | (self.accel.end & 0xFFFF)),
            ACEAL => self.accel_set_end((self.accel.end >> 16) << 16 | v as u32),
            ACCAH => self.accel_set_current((v as u32) << 16 | (self.accel.current & 0xFFFF)),
            ACCAL => self.accel_set_current((self.accel.current >> 16) << 16 | v as u32),
            FORMAT => self.accel.format = v,
            GAIN => self.accel.gain = v as i16,
            YN1 => self.accel.yn1 = v as i16,
            YN2 => { self.accel.yn2 = v as i16; self.accel.reads_stopped = false; }
            PRED_SCALE => self.accel.pred_scale = v & 0x7F,
            ACDRAW => self.accel_write_raw(v),
            ACIN => self.accel.input = v,
            _ => self.ifx[r] = v,
        }
    }

    pub fn read_ifx(&mut self, a: u16) -> u16 {
        let r = a as usize & 0xFF;
        match r {
            DMBH => self.read_mailbox_high(MBOX_DSP),
            DMBL => self.read_mailbox_low(MBOX_DSP),
            CMBH => self.read_mailbox_high(MBOX_CPU),
            CMBL => self.read_mailbox_low(MBOX_CPU),
            DSCR => self.ifx[DSCR],
            ACSAH => (self.accel.start >> 16) as u16,
            ACSAL => self.accel.start as u16,
            ACEAH => (self.accel.end >> 16) as u16,
            ACEAL => self.accel.end as u16,
            ACCAH => (self.accel.current >> 16) as u16,
            ACCAL => self.accel.current as u16,
            FORMAT => self.accel.format,
            GAIN => self.accel.gain as u16,
            YN1 => self.accel.yn1 as u16,
            YN2 => self.accel.yn2 as u16,
            PRED_SCALE => self.accel.pred_scale,
            ACDSAMP => self.accel_read_sample(),
            ACDRAW => self.accel_read_raw(),
            ACIN => self.accel.input,
            _ => self.ifx[r],
        }
    }

    fn do_dma(&mut self) {
        let addr = ((self.ifx[DSMAH] as u32) << 16 | self.ifx[DSMAL] as u32) as usize & 0x01FF_FFFF;
        let ctl = self.ifx[DSCR];
        let dsp_addr = (self.ifx[DSPA] as usize * 2) & 0xFFFF;
        let len = self.ifx[DSBL] as usize;
        if len > 0x4000 { crate::dlog!("GC DSP: DMA too long ({len:X})"); return; }
        let words = len / 2;
        let base = dsp_addr / 2;
        if let Some(f) = &self.fence { f.touch(addr, len, ctl & 3 == 1); }
        match ctl & 3 {
            // DMEM <- RAM
            0 => for k in 0..words {
                let w = u16::from_be_bytes([self.ram_read(addr + 2 * k), self.ram_read(addr + 2 * k + 1)]);
                self.dram[(base + k) & 0xFFF] = w;
            },
            // DMEM -> RAM
            1 => for k in 0..words {
                if k == 0 { self.dma_log.push((addr as u32, len as u32)); }
                let w = self.dram[(base + k) & 0xFFF].to_be_bytes();
                self.ram_write(addr + 2 * k, w[0]);
                self.ram_write(addr + 2 * k + 1, w[1]);
            },
            // IMEM <- RAM
            2 => {
                for k in 0..words {
                    let w = u16::from_be_bytes([self.ram_read(addr + 2 * k), self.ram_read(addr + 2 * k + 1)]);
                    self.iram[(base + k) & 0xFFF] = w;
                }
                self.ucode_loads += 1;
                if self.ucode_loads <= 8 {
                    // (a checksum to tell microcodes apart in logs)
                    let sum = (0..words).fold(0u32, |h, k| h.rotate_left(5) ^ self.iram[(base + k) & 0xFFF] as u32);
                    crate::dlog!("GC DSP: microcode {:X} bytes from {addr:08X} to IRAM {:04X}, sum {sum:08X}", len, base);
                }
                self.analyze();
            }
            // IMEM -> RAM: not possible
            _ => {}
        }
    }

    /// CR_INIT cleared: the init code (0x1000 bytes at 81000000) into IRAM
    pub fn load_init_code(&mut self) {
        for k in 0..0x800 {
            let a = 0x0100_0000 + 2 * k;
            self.iram[k] = u16::from_be_bytes([self.ram_read(a), self.ram_read(a + 1)]);
        }
        self.analyze();
    }

    // ---- the accelerator ----

    fn accel_set_start(&mut self, a: u32) { self.accel.start = a & 0x3FFF_FFFF; }
    fn accel_set_end(&mut self, a: u32) { self.accel.end = a & 0x3FFF_FFFF; }
    fn accel_set_current(&mut self, a: u32) { self.accel.current = a & 0xBFFF_FFFF; }

    fn aram_read(&self, a: u32) -> u8 { self.aram.get(a as usize & (self.aram.len() - 1)).copied().unwrap_or(0) }

    fn current_sample(&self) -> u16 {
        let c = self.accel.current;
        match self.accel.format & 3 {
            0 => { let v = self.aram_read(c >> 1) as u16; if c & 1 != 0 { v & 0xF } else { v >> 4 } }
            1 => self.aram_read(c) as u16,
            2 => (self.aram_read(c.wrapping_mul(2)) as u16) << 8 | self.aram_read(c.wrapping_mul(2).wrapping_add(1)) as u16,
            _ => 0,
        }
    }

    fn accel_read_raw(&mut self) -> u16 {
        let v = self.current_sample();
        let mut c = self.accel.current;
        if self.accel.format & 3 != 3 { c = c.wrapping_add(1) } else { c = (c & !3) | (c.wrapping_add(1) & 3) }
        if c.wrapping_sub(1) == self.accel.end {
            c = self.accel.start;
            self.set_exception(EXC_ACCEL_RAW_READ);
        }
        self.accel_set_current(c);
        v
    }

    fn accel_write_raw(&mut self, v: u16) {
        let c = self.accel.current;
        if c & 0x8000_0000 != 0 {
            let n = self.aram.len() - 1;
            let a = c.wrapping_mul(2) as usize;
            self.aram[a & n] = (v >> 8) as u8;
            self.aram[(a + 1) & n] = v as u8;
            self.accel.current = c.wrapping_add(1);
            self.set_exception(EXC_ACCEL_RAW_WRITE);
        }
    }

    fn accel_read_sample(&mut self) -> u16 {
        if self.accel.reads_stopped { return 0; }
        let fmt = self.accel.format;
        let decode = fmt >> 2 & 3;
        let raw: i16 = if decode == 1 || decode == 3 { self.accel.input as i16 } else { self.current_sample() as i16 };
        let ci = ((self.accel.pred_scale >> 4) & 7) as usize;
        let coef1 = self.ifx[COEF_A1_0 + ci * 2] as i16 as i32;
        let coef2 = self.ifx[COEF_A1_0 + ci * 2 + 1] as i16 as i32;
        let mut step: u32 = 0;
        let mut val: u16 = 0;
        let (yn1, yn2) = (self.accel.yn1 as i32, self.accel.yn2 as i32);
        match decode {
            0 => {
                let mut s = (raw & 0xF) as i32;
                let scale = 1i32 << (self.accel.pred_scale & 0xF);
                if s >= 8 { s -= 16; }
                let v32 = scale * s + ((0x400 + coef1 * yn1 + coef2 * yn2) >> 11);
                val = v32.clamp(-32768, 32767) as i16 as u16;
                step = 2;
                self.accel.yn2 = self.accel.yn1;
                self.accel.yn1 = val as i16;
                let mut c = self.accel.current.wrapping_add(1);
                let end = self.accel.end;
                if end & 0xF == 0 && c == end {
                    c = self.accel.start.wrapping_add(1);
                } else if end & 0xF == 1 && c == end.wrapping_sub(1) {
                    c = self.accel.start;
                } else if c & 15 == 0 {
                    self.accel.pred_scale = self.aram_read((c & !15) >> 1) as u16;
                    c = c.wrapping_add(2);
                    step += 2;
                }
                self.accel.current = c;
            }
            _ => {
                let shift = match fmt >> 4 & 3 { 0 => 11, 1 => 0, 2 => 16, _ => 0 };
                let v32 = ((self.accel.gain as i32 * raw as i32) >> shift) + ((coef1 * yn1) >> shift) + ((coef2 * yn2) >> shift);
                val = v32 as i16 as u16;
                self.accel.yn2 = self.accel.yn1;
                self.accel.yn1 = val as i16;
                step = 2;
                if decode != 1 { self.accel.current = self.accel.current.wrapping_add(1); }
            }
        }
        if self.accel.current == self.accel.end.wrapping_add(step).wrapping_sub(1) {
            self.accel.current = self.accel.start;
            self.accel.reads_stopped = true;
            self.set_exception(EXC_ACCEL_SAMPLE_READ);
        }
        let c = self.accel.current;
        self.accel_set_current(c);
        val
    }

    // ---- the analyzer ----

    pub fn analyze(&mut self) {
        self.code_flags.iter_mut().for_each(|f| *f = 0);
        self.analyze_range(0x0000, 0x1000);
        self.analyze_range(0x8000, 0x9000);
    }

    fn analyze_range(&mut self, start: u16, end: u16) {
        let mut a = start;
        while a < end {
            let inst = self.read_imem(a);
            // (an unknown word is Dolphin's "CW" template: one word, still an instruction)
            let (size, _) = self.template(inst);
            self.code_flags[a as usize] |= CODE_START_OF_INST;
            if inst & 0xFFE0 == 0x0060 || inst & 0xFF00 == 0x1100 {
                let le = self.read_imem(a.wrapping_add(1));
                self.code_flags[a as usize] |= CODE_LOOP_START;
                self.code_flags[le as usize] |= CODE_LOOP_END;
            } else if inst & 0xFFE0 == 0x0040 || inst & 0xFF00 == 0x1000 {
                self.code_flags[a as usize] |= CODE_LOOP_START;
                self.code_flags[a.wrapping_add(1) as usize] |= CODE_LOOP_END;
            }
            a = a.wrapping_add(size as u16);
            if a < start { break; }
        }
        const SIGS: [[u16; 7]; 8] = [
            [0x26fc, 0x02c0, 0x8000, 0x029d, 0xFFFF, 0, 0],
            [0x27fc, 0x03c0, 0x8000, 0x029d, 0xFFFF, 0, 0],
            [0x26fe, 0x02c0, 0x8000, 0x029c, 0xFFFF, 0, 0],
            [0x27fe, 0x03c0, 0x8000, 0x029c, 0xFFFF, 0, 0],
            [0x26fc, 0x02a0, 0x8000, 0x029c, 0xFFFF, 0, 0],
            [0x27fc, 0x03a0, 0x8000, 0x029c, 0xFFFF, 0, 0],
            [0x00de, 0xFFFE, 0x02c0, 0x8000, 0x029c, 0xFFFF, 0],
            [0x00da, 0x0352, 0x8600, 0x0295, 0xFFFF, 0, 0],
        ];
        for sig in SIGS.iter() {
            for a in start..end {
                let mut found = false;
                for (i, &w) in sig.iter().enumerate() {
                    if w == 0 { found = true; }
                    if w == 0xFFFF { continue; }
                    if w != self.read_imem(a.wrapping_add(i as u16)) { break; }
                }
                if found { self.code_flags[a as usize] |= CODE_IDLE_SKIP; }
            }
        }
    }

    pub fn is_loop_end(&self, a: u16) -> bool { self.code_flags[a as usize] & CODE_LOOP_END != 0 }
    pub fn is_idle_skip(&self, a: u16) -> bool { self.code_flags[a as usize] & CODE_IDLE_SKIP != 0 }
}

#[cfg(test)]
mod probe {
    use super::*;
    #[test]
    fn dma_to_ram_is_logged_for_the_cpu_jit() {
        let mut c = DspCore::new(1 << 16);
        let mut ram = vec![0u8; 1 << 20];
        c.dram[0x10] = 0xBEEF;
        c.with_ram(&mut ram, |c| {
            c.write_ifx(DSMAH as u16, 0);
            c.write_ifx(DSMAL as u16, 0x4000);
            c.write_ifx(DSPA as u16, 0x10);
            c.write_ifx(DSCR as u16, 1); // DMEM -> RAM
            c.write_ifx(DSBL as u16, 0x20);
        });
        assert_eq!(&ram[0x4000..0x4002], &[0xBE, 0xEF]);
        assert_eq!(c.dma_log, vec![(0x4000, 0x20)]);
        // RAM -> DMEM writes no RAM
        c.dma_log.clear();
        c.with_ram(&mut ram, |c| { c.write_ifx(DSCR as u16, 0); c.write_ifx(DSBL as u16, 0x20); });
        assert!(c.dma_log.is_empty());
    }
    #[test]
    fn probe_rom_boot() {
        let mut c = DspCore::new(1 << 16);
        c.reset();
        c.control_reg = 0;
        let mut ram = vec![0u8; 1 << 20];
        for k in 0..200 {
            c.with_ram(&mut ram, |c| c.run_cycles(100));
            eprintln!("{k}: pc {:04X} mbox {:08X} {:08X} cr {:04X}", c.pc, c.mailbox[0], c.mailbox[1], c.control_reg);
            if c.mailbox[1] & 0x8000_0000 != 0 { break; }
        }
    }
}
