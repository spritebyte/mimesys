//! The GPU's front end: the CPU's write-gather pipe, the command FIFO in RAM (PI / CP
//! registers), the command processor's parser (every command's length, display lists,
//! primitives sized from the VCD / VAT), and the pixel engine's token / finish interrupts.
//! BP / CP / XF state is kept for the renderer (stage 3); primitives are only skipped for
//! now. After Dolphin's GPFifo.cpp, CommandProcessor.cpp, PixelEngine.cpp, OpcodeDecoding
//! and VertexLoaderBase (GPL-2.0-or-later).

use super::hw::Pi;

// CP registers (16-bit, at 0C00_0000)
const CP_STATUS: u32 = 0x00;
const CP_CTRL: u32 = 0x02;
const CP_CLEAR: u32 = 0x04;
const CP_TOKEN: u32 = 0x0E;
const FIFO_BASE: u32 = 0x20;
const FIFO_END: u32 = 0x24;
const FIFO_HI_WM: u32 = 0x28;
const FIFO_LO_WM: u32 = 0x2C;
const FIFO_DIST: u32 = 0x30;
const FIFO_WPTR: u32 = 0x34;
const FIFO_RPTR: u32 = 0x38;
const FIFO_BP: u32 = 0x3C;

// CP control bits
const GP_READ_ENABLE: u16 = 1 << 0;
const GP_LINK_ENABLE: u16 = 1 << 4;

// PE registers (at 0C00_1000)
const PE_CTRL: u32 = 0x0A;
const PE_TOKEN: u32 = 0x0E;

pub struct Gpu {
    /// gather pipe bytes not yet sent (it bursts 32 at a time)
    pipe: Vec<u8>,
    cp_ctrl: u16,
    cp_token: u16,
    pub fifo_base: u32,
    pub fifo_end: u32,
    hi_wm: u32,
    lo_wm: u32,
    pub fifo_wptr: u32,
    pub fifo_rptr: u32,
    fifo_bp: u32,
    /// bytes of a command that didn't fit in the FIFO yet
    partial: Vec<u8>,
    pe_ctrl: u16,
    pe_token: u16,
    pe_token_pending: bool,
    pe_finish_pending: bool,
    /// CP registers (VCD at 0x50 / 0x60, VAT at 0x70 / 0x80 / 0x90, array bases / strides)
    pub cp_regs: [u32; 0x100],
    pub xf_mem: Vec<u32>,
    pub xf_regs: [u32; 0x100],
    pub bp_regs: [u32; 0x100],
    /// counts (for the log / tests)
    pub primitives: u64,
    pub vertices: u64,
    pub draw_done: u64,
    pub unknown_opcodes: u64,
}

impl Gpu {
    pub fn new() -> Self {
        Gpu {
            pipe: Vec::new(), cp_ctrl: 0, cp_token: 0, fifo_base: 0, fifo_end: 0, hi_wm: 0, lo_wm: 0,
            fifo_wptr: 0, fifo_rptr: 0, fifo_bp: 0, partial: Vec::new(), pe_ctrl: 0, pe_token: 0,
            pe_token_pending: false, pe_finish_pending: false,
            cp_regs: [0; 0x100], xf_mem: vec![0; 0x1000], xf_regs: [0; 0x100], bp_regs: [0; 0x100],
            primitives: 0, vertices: 0, draw_done: 0, unknown_opcodes: 0,
        }
    }

    /// (token, finish) interrupt lines
    pub fn pe_irqs(&self) -> (bool, bool) {
        (self.pe_token_pending && self.pe_ctrl & 1 != 0, self.pe_finish_pending && self.pe_ctrl & 2 != 0)
    }

    pub fn reset_fifo(&mut self) {
        self.pipe.clear();
        self.partial.clear();
    }

    // ---- the CPU side ----

    /// Writes to the gather pipe: every 32 bytes go to the FIFO at PI's write pointer.
    pub fn gather(&mut self, bytes: &[u8], ram: &mut [u8], pi: &mut Pi) {
        self.pipe.extend_from_slice(bytes);
        while self.pipe.len() >= 32 {
            let burst: Vec<u8> = self.pipe.drain(..32).collect();
            let a = (pi.fifo_wptr & 0x01FF_FFFF) as usize;
            if a + 32 <= ram.len() { ram[a..a + 32].copy_from_slice(&burst); }
            // (the end is the FIFO's last block)
            if pi.fifo_wptr == pi.fifo_end { pi.fifo_wptr = pi.fifo_base } else { pi.fifo_wptr += 32 }
            if self.cp_ctrl & GP_LINK_ENABLE != 0 {
                if self.fifo_wptr == self.fifo_end { self.fifo_wptr = self.fifo_base } else { self.fifo_wptr += 32 }
                if self.cp_ctrl & GP_READ_ENABLE != 0 {
                    pi.fifo_wptr = self.fifo_wptr;
                    pi.fifo_base = self.fifo_base;
                    pi.fifo_end = self.fifo_end;
                }
                self.run(ram);
            }
        }
    }

    // ---- CP registers ----

    fn half(v: u32, hi: bool) -> u16 { if hi { (v >> 16) as u16 } else { v as u16 } }

    fn set_half(r: &mut u32, hi: bool, v: u16) {
        if hi { *r = (*r & 0xFFFF) | (v as u32) << 16 } else { *r = (*r & 0xFFFF_0000) | v as u32 }
    }

    fn distance(&self) -> u32 {
        if self.fifo_wptr >= self.fifo_rptr {
            self.fifo_wptr - self.fifo_rptr
        } else {
            (self.fifo_end - self.fifo_rptr) + (self.fifo_wptr - self.fifo_base) + 32
        }
    }

    pub fn cp_read16(&mut self, o: u32) -> u16 {
        let hi = o & 2 != 0;
        match o & 0xFFC {
            0x00 if o == CP_STATUS => {
                // read idle / command idle (the FIFO is always caught up), no watermark hits
                let idle = self.fifo_rptr == self.fifo_wptr;
                (idle as u16) << 2 | (idle as u16) << 3
            }
            0x00 => self.cp_ctrl,
            0x04 => 0,
            0x0C => self.cp_token,
            FIFO_BASE => Self::half(self.fifo_base, hi),
            FIFO_END => Self::half(self.fifo_end, hi),
            FIFO_HI_WM => Self::half(self.hi_wm, hi),
            FIFO_LO_WM => Self::half(self.lo_wm, hi),
            FIFO_DIST => Self::half(self.distance(), hi),
            FIFO_WPTR => Self::half(self.fifo_wptr, hi),
            FIFO_RPTR => Self::half(self.fifo_rptr, hi),
            FIFO_BP => Self::half(self.fifo_bp, hi),
            _ => 0,
        }
    }

    pub fn cp_write16(&mut self, o: u32, v: u16, ram: &mut [u8]) {
        let hi = o & 2 != 0;
        match o {
            CP_CTRL => {
                self.cp_ctrl = v & 0x3F;
                self.run(ram);
            }
            CP_CLEAR => {}
            CP_TOKEN => self.cp_token = v,
            _ => match o & 0xFFC {
                FIFO_BASE => Self::set_half(&mut self.fifo_base, hi, v),
                FIFO_END => Self::set_half(&mut self.fifo_end, hi, v),
                FIFO_HI_WM => Self::set_half(&mut self.hi_wm, hi, v),
                FIFO_LO_WM => Self::set_half(&mut self.lo_wm, hi, v),
                FIFO_DIST => {}
                FIFO_WPTR => Self::set_half(&mut self.fifo_wptr, hi, v),
                FIFO_RPTR => Self::set_half(&mut self.fifo_rptr, hi, v),
                FIFO_BP => Self::set_half(&mut self.fifo_bp, hi, v),
                _ => {}
            },
        }
        // (the physical address bits)
        for r in [&mut self.fifo_base, &mut self.fifo_end, &mut self.fifo_wptr, &mut self.fifo_rptr] { *r &= 0x03FF_FFE0; }
        if o & 0xFFC == FIFO_WPTR { self.run(ram); }
    }

    pub fn pe_read16(&mut self, o: u32) -> u16 {
        match o {
            PE_CTRL => self.pe_ctrl | (self.pe_token_pending as u16) << 2 | (self.pe_finish_pending as u16) << 3,
            PE_TOKEN => self.pe_token,
            _ => 0,
        }
    }

    pub fn pe_write16(&mut self, o: u32, v: u16) {
        if o == PE_CTRL {
            self.pe_ctrl = v & 3;
            if v & 4 != 0 { self.pe_token_pending = false; }
            if v & 8 != 0 { self.pe_finish_pending = false; }
        }
    }

    // ---- the command processor ----

    /// Parse whatever is between the read and write pointers.
    pub fn run(&mut self, ram: &mut [u8]) {
        if self.cp_ctrl & GP_READ_ENABLE == 0 { return; }
        let mut guard = 0;
        while self.fifo_rptr != self.fifo_wptr && guard < 1 << 20 {
            guard += 1;
            // a 32-byte block at a time (the writer bursts 32)
            let a = (self.fifo_rptr & 0x01FF_FFFF) as usize;
            if a + 32 > ram.len() { break; }
            self.partial.extend_from_slice(&ram[a..a + 32]);
            if self.fifo_rptr == self.fifo_end { self.fifo_rptr = self.fifo_base } else { self.fifo_rptr += 32 }
            let mut buf = std::mem::take(&mut self.partial);
            let used = self.parse(&buf, ram, 0);
            buf.drain(..used);
            self.partial = buf;
        }
    }

    /// Parse commands from `data`; returns the bytes used (a command cut off at the end is
    /// left for later). `depth`: display list nesting.
    fn parse(&mut self, data: &[u8], ram: &[u8], depth: u32) -> usize {
        let mut at = 0;
        while at < data.len() {
            let op = data[at];
            let need = |n: usize| at + n <= data.len();
            let be32 = |o: usize| u32::from_be_bytes(data[o..o + 4].try_into().unwrap());
            let len = match op {
                0x00 | 0x44 | 0x48 => 1,
                0x08 => {
                    if !need(6) { break; }
                    self.cp_regs[data[at + 1] as usize] = be32(at + 2);
                    6
                }
                0x10 => {
                    if !need(5) { break; }
                    let h = be32(at + 1);
                    let n = (h >> 16) as usize + 1;
                    let addr = (h & 0xFFFF) as usize;
                    if !need(5 + 4 * n) { break; }
                    for k in 0..n {
                        let v = be32(at + 5 + 4 * k);
                        let a = addr + k;
                        if a < 0x1000 { self.xf_mem[a] = v } else if (0x1000..0x1100).contains(&a) { self.xf_regs[a - 0x1000] = v }
                    }
                    5 + 4 * n
                }
                0x20 | 0x28 | 0x30 | 0x38 => 5, // indexed XF loads (stage 3)
                0x40 => {
                    if !need(9) { break; }
                    let (addr, size) = (be32(at + 1) as usize & 0x01FF_FFFF, be32(at + 5) as usize);
                    if depth < 8 && addr + size <= ram.len() {
                        let list = ram[addr..addr + size].to_vec();
                        self.parse(&list, ram, depth + 1);
                    }
                    9
                }
                0x61 => {
                    if !need(5) { break; }
                    self.bp_write(be32(at + 1));
                    5
                }
                0x80..=0xBF => {
                    if !need(3) { break; }
                    let count = u16::from_be_bytes([data[at + 1], data[at + 2]]) as usize;
                    let size = self.vertex_size((op & 7) as usize);
                    if !need(3 + count * size) { break; }
                    self.primitives += 1;
                    self.vertices += count as u64;
                    3 + count * size
                }
                _ => {
                    // an unknown opcode: skip a byte (Dolphin logs and does the same)
                    self.unknown_opcodes += 1;
                    if self.unknown_opcodes <= 8 { crate::dlog!("GC CP: unknown opcode {op:02X}"); }
                    1
                }
            };
            at += len;
        }
        at
    }

    fn bp_write(&mut self, v: u32) {
        let reg = (v >> 24) as usize;
        let val = v & 0x00FF_FFFF;
        // BP mask (0xFE) applies to the next write
        if reg != 0xFE {
            let mask = self.bp_regs[0xFE] & 0xFF_FFFF;
            let m = if mask == 0 { 0xFF_FFFF } else { mask };
            self.bp_regs[reg] = (self.bp_regs[reg] & !m) | (val & m);
            self.bp_regs[0xFE] = 0xFF_FFFF;
        } else {
            self.bp_regs[0xFE] = val;
        }
        match reg {
            0x45 => {
                // PE_DONE: draw done
                self.draw_done += 1;
                self.pe_finish_pending = true;
            }
            0x47 | 0x48 => {
                self.pe_token = val as u16;
                if reg == 0x48 { self.pe_token_pending = true; }
            }
            _ => {}
        }
    }

    /// Bytes per vertex for vertex format `vat` (VCD and VAT A / B / C)
    pub fn vertex_size(&self, vat: usize) -> usize {
        let lo = self.cp_regs[0x50];
        let hi = self.cp_regs[0x60];
        let a = self.cp_regs[0x70 + vat];
        let b = self.cp_regs[0x80 + vat];
        let c = self.cp_regs[0x90 + vat];
        let mut size = 0usize;
        // position / texture matrix indices: a byte each
        size += (lo & 1) as usize;
        size += ((lo >> 1) & 0xFF).count_ones() as usize;
        let attr = |kind: u32, direct: usize| match kind { 1 => direct, 2 => 1, 3 => 2, _ => 0 };
        let comp = |fmt: u32| match fmt { 0 | 1 => 1, 2 | 3 => 2, _ => 4 };
        // position: 2 or 3 components
        let pos_n = if a & 1 != 0 { 3 } else { 2 };
        size += attr(lo >> 9 & 3, pos_n * comp(a >> 1 & 7));
        // normal: 3 (or 9 with binormal / tangent); indexed NBT with "index 3" takes 3 indices
        let nrm = lo >> 11 & 3;
        let nbt = a >> 9 & 1 != 0;
        let nrm_size = (if nbt { 9 } else { 3 }) * comp(a >> 10 & 7);
        size += match nrm {
            1 => nrm_size,
            2 | 3 => {
                let idx = if nrm == 2 { 1 } else { 2 };
                if nbt && a >> 31 != 0 { idx * 3 } else { idx }
            }
            _ => 0,
        };
        // colours
        let col = |fmt: u32| match fmt { 0 | 3 => 2, 1 | 4 => 3, _ => 4 };
        size += attr(lo >> 13 & 3, col(a >> 14 & 7));
        size += attr(lo >> 15 & 3, col(a >> 18 & 7));
        // texture coordinates 0-7: 1 or 2 components
        let tex: [(u32, u32); 8] = [
            (a >> 21 & 1, a >> 22 & 7),
            (b & 1, b >> 1 & 7),
            (b >> 9 & 1, b >> 10 & 7),
            (b >> 18 & 1, b >> 19 & 7),
            (b >> 27 & 1, b >> 28 & 7),
            (c >> 5 & 1, c >> 6 & 7),
            (c >> 14 & 1, c >> 15 & 7),
            (c >> 23 & 1, c >> 24 & 7),
        ];
        for (k, &(cnt, fmt)) in tex.iter().enumerate() {
            let n = if cnt != 0 { 2 } else { 1 };
            size += attr(hi >> (2 * k) & 3, n * comp(fmt));
        }
        size
    }
}
