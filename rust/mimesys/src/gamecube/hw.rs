//! The GameCube's physical memory map and the processor interface (PI). After Dolphin's
//! Core/HW (Memmap.cpp, MMIO, ProcessorInterface.cpp; GPL-2.0-or-later).
//!
//! 0000_0000 24 MB of RAM (32 MB of address space, mirrored), 0800_0000 the EFB (CPU
//! access; stage 3), 0C00_0000 the registers: CP 0000, PE 1000, VI 2000, PI 3000, MI 4000,
//! DSP 5000, DI 6000, SI 6400, EXI 6800, AI 6C00, the write-gather pipe 8000; E000_0000
//! the locked cache. Everything here runs on CPU cycles (486 MHz); devices with timed
//! work keep a due time and `Hw::update` does what's due.

use super::ai::Ai;
use super::di::Di;
use super::dsp::Dsp;
use super::exi::Exi;
use super::gpu::Gpu;
use super::si::Si;
use super::vi::Vi;
use crate::common::cpu::gekko::jit::{GekkoJitBus, JitMem, BUSY_READ, BUSY_WRITE, CODE, CODE_SHIFT};
use crate::common::cpu::gekko::GekkoBus;

pub const RAM_SIZE: usize = 24 << 20;
const RAM_MASK: u32 = (32 << 20) - 1;
/// Watch ranges at or above this are in the locked cache (E0000000)
pub const LC_WATCH: u32 = 0xE000_0000;
pub const LOCKED_CACHE_SIZE: usize = 0x4_0000;
pub const CPU_CLOCK: u64 = 486_000_000;

// PI interrupt causes
pub const INT_PI: u32 = 0x1;
pub const INT_RSW: u32 = 0x2;
pub const INT_DI: u32 = 0x4;
pub const INT_SI: u32 = 0x8;
pub const INT_EXI: u32 = 0x10;
pub const INT_AI: u32 = 0x20;
pub const INT_DSP: u32 = 0x40;
pub const INT_MEM: u32 = 0x80;
pub const INT_VI: u32 = 0x100;
pub const INT_PE_TOKEN: u32 = 0x200;
pub const INT_PE_FINISH: u32 = 0x400;
pub const INT_CP: u32 = 0x800;
/// the reset button's state (1 = not pressed): not an interrupt
pub const INT_RST_BUTTON: u32 = 0x10000;

pub struct Pi {
    pub cause: u32,
    pub mask: u32,
    pub fifo_base: u32,
    pub fifo_end: u32,
    pub fifo_wptr: u32,
    pub reset_code: u32,
    unknown: u32,
    bus_strength: u32,
}

impl Pi {
    fn new() -> Self {
        Pi { cause: INT_RST_BUTTON | INT_VI, mask: 0, fifo_base: 0, fifo_end: 0, fifo_wptr: 0, reset_code: 0, unknown: 0x1FF, bus_strength: 0x0249_2492 }
    }
}

pub struct Hw {
    pub ram: Vec<u8>,
    pub locked_cache: Vec<u8>,
    pub pi: Pi,
    pub vi: Vi,
    pub di: Di,
    pub exi: Exi,
    pub si: Si,
    pub dsp: Dsp,
    /// host time running it (for the log)
    pub dsp_time: std::time::Duration,
    pub ai: Ai,
    pub gpu: Gpu,
    /// MI registers (memory protection; kept, not acted on)
    mi: [u16; 0x40],
    /// the CPU's cycle count when the current instruction started
    pub now: u64,
    /// the earliest time a device has work due (u64::MAX: none)
    pub next_event: u64,
    /// what the apploader reported (the HLE boot's log)
    pub apploader_log: Vec<String>,
    /// the last register accesses (address, value, write), for the debug report
    pub mmio_trace: [(u32, u32, bool); 16],
    pub mmio_trace_at: usize,
    /// unmapped accesses so far (logged, the first few)
    unmapped: u32,
    /// one byte per RAM line (1 << CODE_SHIFT bytes): CODE while the JIT has code from it, the
    /// other bits while drawing in the background uses it
    pub code: Vec<u8>,
    /// marked lines written since the JIT last looked
    pub code_dirty: Vec<u32>,
    /// RAM ranges watched for writes (physical, [start, end)), and the writes seen since
    /// the system last looked: (what wrote, physical address, bytes, the value for the CPU)
    pub watch: Vec<(u32, u32)>,
    pub watch_hits: Vec<(&'static str, u32, u32, Option<u64>)>,
}

/// (the drawing thread uses the RAM: it's done before the RAM goes)
impl Drop for Hw {
    fn drop(&mut self) { self.gpu.bg = None; }
}

impl Hw {
    pub fn new(disc: Option<Box<dyn super::disc::DiscImage>>, ipl: Option<Vec<u8>>) -> Self {
        let mut hw = Hw {
            ram: vec![0; 32 << 20],
            locked_cache: vec![0; LOCKED_CACHE_SIZE],
            pi: Pi::new(),
            vi: Vi::new(),
            di: Di::new(disc),
            exi: Exi::new(ipl),
            si: Si::new(),
            dsp: Dsp::new(), dsp_time: Default::default(),
            ai: Ai::new(),
            gpu: Gpu::new(),
            mi: [0; 0x40],
            now: 0,
            next_event: u64::MAX,
            apploader_log: Vec::new(),
            mmio_trace: [(0, 0, false); 16],
            mmio_trace_at: 0,
            unmapped: 0,
            code: vec![0; (32 << 20) >> CODE_SHIFT],
            code_dirty: Vec::new(),
            watch: Vec::new(),
            watch_hits: Vec::new(),
        };
        hw.dsp.core.fence = Some(hw.gpu.fence.clone());
        hw
    }

    // ---- RAM the drawing in the background is still using (gpu/background.rs) ----

    /// The `code` marks' other bits follow the GPU's ranges. A range's mark also covers the
    /// line before it, so an access only has to look at the line it starts in.
    pub fn take_marks(&mut self) {
        let Some(bg) = self.gpu.bg.as_mut() else { return };
        if bg.marks.is_empty() { return; }
        for (lo, hi, read, on) in std::mem::take(&mut bg.marks) {
            let bit = if read { BUSY_READ } else { BUSY_WRITE };
            let end = ((hi - 1) >> CODE_SHIFT).min(self.code.len() - 1);
            for c in &mut self.code[(lo >> CODE_SHIFT).saturating_sub(1).min(end)..=end] { if on { *c |= bit } else { *c &= !bit } }
        }
    }

    /// Before RAM is used here: wait for drawing that hasn't finished with it
    #[inline]
    fn busy(&mut self, i: usize, n: usize, write: bool) {
        if self.code[i >> CODE_SHIFT] & if write { BUSY_READ | BUSY_WRITE } else { BUSY_WRITE } != 0 { self.settle(i, n, write); }
    }

    /// (for a device's block of any length)
    pub fn settle(&mut self, a: usize, n: usize, write: bool) {
        let Hw { gpu, ram, .. } = self;
        gpu.touch(a & 0x01FF_FFFF, n, write, ram);
        self.take_marks();
    }

    /// Wait for all the drawing (before RAM is looked at as a whole, or the EFB)
    pub fn finish_drawing(&mut self) {
        let Hw { gpu, ram, .. } = self;
        gpu.flush(ram);
        gpu.finish();
        self.take_marks();
    }

    // ---- RAM helpers for the devices (physical addresses) ----

    /// The CPU wrote `n` bytes at RAM index `i`: note a line the JIT has code from
    #[inline]
    fn code_write(&mut self, i: usize, n: usize) {
        self.busy(i, n, true);
        let (a, b) = (i >> CODE_SHIFT, (i + n - 1) >> CODE_SHIFT);
        if self.code.get(a).is_some_and(|&c| c & CODE != 0) { self.code_dirty.push(a as u32); }
        if b != a && self.code.get(b).is_some_and(|&c| c & CODE != 0) { self.code_dirty.push(b as u32); }
    }

    /// The devices' DMA into RAM since the last look: the lines with JIT code it wrote
    fn take_dma_writes(&mut self) {
        for (a, n) in std::mem::take(&mut self.exi.dma_log) { self.dma_wrote(a, n, "EXI DMA"); }
        for (a, n) in std::mem::take(&mut self.dsp.dma_log) { self.dma_wrote(a, n, "ARAM DMA"); }
        for (a, n) in std::mem::take(&mut self.dsp.core.dma_log) { self.dma_wrote(a, n, "DSP DMA"); }
    }

    /// A write to a watched range?
    #[inline]
    fn watched(&self, i: u32, n: u32) -> bool {
        !self.watch.is_empty() && self.watch.iter().any(|&(lo, hi)| i < hi && i + n > lo)
    }

    #[inline]
    fn watch_cpu(&mut self, i: usize, n: u32, v: u64) {
        if self.watched(i as u32, n) { self.watch_hits.push(("CPU", i as u32, n, Some(v))); }
    }

    /// Bytes into the locked cache at any alignment (the Gekko stores unaligned words there
    /// as anywhere: Metroid Prime 2 writes a pointer at E0000002)
    fn lc_write(&mut self, a: u32, bytes: &[u8]) {
        for (k, &b) in bytes.iter().enumerate() { self.locked_cache[(a as usize + k) & (LOCKED_CACHE_SIZE - 1)] = b; }
    }

    /// A CPU write to the locked cache (watched as E0xxxxxx; the locked cache DMA writes
    /// through here too)
    #[inline]
    fn watch_lc(&mut self, a: u32, n: u32, v: u64) {
        let a = LC_WATCH | (a & (LOCKED_CACHE_SIZE as u32 - 1));
        if self.watched(a, n) { self.watch_hits.push(("CPU", a, n, Some(v))); }
    }

    /// A device wrote `n` bytes of RAM at `a` (physical)
    fn dma_wrote(&mut self, a: u32, n: u32, what: &'static str) {
        if n == 0 { return; }
        if self.watched(a & 0x01FF_FFFF, n) { self.watch_hits.push((what, a & 0x01FF_FFFF, n, None)); }
        let a = a as usize & ((32 << 20) - 1);
        let last = (a + n as usize - 1).min((32 << 20) - 1);
        for l in a >> CODE_SHIFT..=last >> CODE_SHIFT {
            if self.code[l] & CODE != 0 { self.code_dirty.push(l as u32); }
        }
    }

    #[inline]
    pub fn ram_index(a: u32) -> usize { (a & RAM_MASK) as usize % (32 << 20) }

    pub fn ram_read(&self, a: u32, out: &mut [u8]) {
        for (k, b) in out.iter_mut().enumerate() { *b = self.ram[Self::ram_index(a.wrapping_add(k as u32))]; }
    }

    pub fn ram_write(&mut self, a: u32, data: &[u8]) {
        let i = Self::ram_index(a);
        if i + data.len() <= self.ram.len() {
            self.ram[i..i + data.len()].copy_from_slice(data);
        } else {
            for (k, &b) in data.iter().enumerate() { self.ram[Self::ram_index(a.wrapping_add(k as u32))] = b; }
        }
    }

    pub fn ram32(&self, a: u32) -> u32 { let i = Self::ram_index(a); u32::from_be_bytes(self.ram[i..i + 4].try_into().unwrap()) }
    pub fn set_ram32(&mut self, a: u32, v: u32) { let i = Self::ram_index(a); self.ram[i..i + 4].copy_from_slice(&v.to_be_bytes()); }

    // ---- interrupts ----

    pub fn set_irq(&mut self, cause: u32, on: bool) {
        if on { self.pi.cause |= cause } else { self.pi.cause &= !cause }
    }

    /// Bring the devices' interrupt lines into PI.cause.
    pub fn sync_irqs(&mut self) {
        self.take_marks();
        let v = self.vi.irq();
        let di = self.di.irq();
        let exi = self.exi.irq();
        let si = self.si.irq();
        let ai = self.ai.irq();
        let dsp = self.dsp.irq();
        self.set_irq(INT_VI, v);
        self.set_irq(INT_DI, di);
        self.set_irq(INT_EXI, exi);
        self.set_irq(INT_SI, si);
        self.set_irq(INT_AI, ai);
        self.set_irq(INT_DSP, dsp);
        self.gpu.pe_tick(self.now);
        let (tok, fin) = self.gpu.pe_irqs();
        self.set_irq(INT_PE_TOKEN, tok);
        self.set_irq(INT_PE_FINISH, fin);
        let cp = self.gpu.cp_irq();
        self.set_irq(INT_CP, cp);
    }

    /// Do whatever devices have due by `now`.
    pub fn update(&mut self, now: u64) {
        self.now = now;
        self.vi.update(now, &mut self.si);
        if self.di.due.is_some_and(|t| t <= now) {
            let mar = self.di.mar & 0x01FF_FFFF;
            self.settle(mar as usize, self.di.dma_bytes(), true);
            let Hw { di, ram, .. } = self;
            di.complete(ram);
            let n = (self.di.mar & 0x01FF_FFFF).wrapping_sub(mar);
            self.dma_wrote(mar, n, "DI DMA");
        }
        self.ai.update(now);
        let owed = std::mem::take(&mut self.ai.stream_owed);
        if owed > 0 {
            let s = self.di.dtk_samples(owed as usize);
            self.ai.push_stream(&s);
        }
        self.exi.update(now);
        if now >= self.dsp.next_slice {
            let t = std::time::Instant::now();
            { let Hw { dsp, ram, .. } = self; dsp.tick(now, ram); }
            self.dsp_time += t.elapsed();
        } else {
            let Hw { dsp, ram, .. } = self;
            dsp.tick(now, ram);
        }
        while self.dsp.audio_due.is_some_and(|t| t <= now) {
            self.settle(self.dsp.audio_block() as usize, 32, false);
            let Hw { dsp, ram, ai, .. } = self;
            dsp.audio_dma_step(ram, ai);
        }
        self.take_dma_writes();
        self.sync_irqs();
        self.next_event = [self.vi.next_halfline, self.di.due.unwrap_or(u64::MAX), self.ai.next_due(), self.dsp.audio_due.unwrap_or(u64::MAX), self.dsp.aram_due(), self.dsp.next_slice,
            self.gpu.pe_due().unwrap_or(u64::MAX), self.exi.next_due()]
            .into_iter().min().unwrap();
    }

    // ---- registers ----

    fn mmio_read16(&mut self, a: u32) -> u16 {
        let o = a & 0xFFFF;
        match o {
            0x0000..=0x0FFF => self.gpu.cp_read16(o),
            0x1000..=0x1FFF => { self.gpu.now = self.now; self.gpu.pe_read16(o & 0xFFF) }
            0x2000..=0x2FFF => self.vi.read16(o & 0xFFF, self.now),
            0x4000..=0x4FFF => self.mi[((o & 0x7F) >> 1) as usize],
            0x5000..=0x5FFF => { let Hw { dsp, ai, ram, now, .. } = self; dsp.read16(o & 0xFFF, ai, ram, *now) }
            0x3000..=0x3FFF | 0x6000..=0x6FFF => {
                let w = self.mmio_read32(a & !3);
                if a & 2 == 0 { (w >> 16) as u16 } else { w as u16 }
            }
            _ => self.unmapped_read(a) as u16,
        }
    }

    fn mmio_write16(&mut self, a: u32, v: u16) {
        let o = a & 0xFFFF;
        match o {
            0x0000..=0x0FFF => { let Hw { gpu, ram, now, .. } = self; gpu.now = *now; gpu.cp_write16(o, v, ram); }
            0x1000..=0x1FFF => self.gpu.pe_write16(o & 0xFFF, v),
            0x2000..=0x2FFF => self.vi.write16(o & 0xFFF, v, self.now),
            0x4000..=0x4FFF => self.mi[((o & 0x7F) >> 1) as usize] = v,
            0x5000..=0x5FFF => {
                if o & 0xFFF == 0x2A { let (a, n, w) = self.dsp.aram_block(v); self.settle(a as usize, n as usize, w); }
                let Hw { dsp, ram, ai, now, .. } = self;
                dsp.write16(o & 0xFFF, v, ram, ai, *now); }
            0x3000..=0x3FFF | 0x6000..=0x6FFF => {
                // a half of a 32-bit register: merge with the other half
                let old = self.mmio_read32_quiet(a & !3);
                let w = if a & 2 == 0 { (old & 0xFFFF) | (v as u32) << 16 } else { (old & 0xFFFF_0000) | v as u32 };
                self.mmio_write32(a & !3, w);
            }
            _ => self.unmapped_write(a, v as u32),
        }
        self.after_write();
    }

    /// A read without side effects (for merging half writes)
    fn mmio_read32_quiet(&mut self, a: u32) -> u32 {
        let o = a & 0xFFFF;
        match o {
            0x6400..=0x67FF => self.si.peek32(o & 0x3FF),
            _ => self.mmio_read32(a),
        }
    }

    fn mmio_read32(&mut self, a: u32) -> u32 {
        let o = a & 0xFFFF;
        match o {
            0x3000..=0x3FFF => match o & 0xFFF {
                0x00 => self.pi.cause,
                0x04 => self.pi.mask,
                0x0C => self.pi.fifo_base,
                0x10 => self.pi.fifo_end,
                0x14 => self.pi.fifo_wptr,
                0x24 => self.pi.reset_code,
                0x28 => self.pi.unknown,
                0x2C => 0x2465_00B1, // Flipper revision C
                0x30 => self.pi.bus_strength,
                _ => 0,
            },
            0x6000..=0x63FF => self.di.read32(o & 0x3FF),
            0x6400..=0x67FF => self.si.read32(o & 0x3FF),
            0x6800..=0x6BFF => { self.exi.now = self.now; self.exi.read32(o & 0x3FF) }
            0x6C00..=0x6FFF => self.ai.read32(o & 0x3FF, self.now),
            0x0000..=0x2FFF | 0x4000..=0x5FFF => (self.mmio_read16(a) as u32) << 16 | self.mmio_read16(a + 2) as u32,
            _ => self.unmapped_read(a),
        }
    }

    fn mmio_write32(&mut self, a: u32, v: u32) {
        let o = a & 0xFFFF;
        match o {
            0x3000..=0x3FFF => match o & 0xFFF {
                0x00 => self.pi.cause &= !(v & !INT_RST_BUTTON),
                0x04 => self.pi.mask = v,
                0x0C => self.pi.fifo_base = v & 0x03FF_FFE0,
                0x10 => self.pi.fifo_end = v & 0x03FF_FFE0,
                0x14 => self.pi.fifo_wptr = v & 0x03FF_FFE0,
                0x18 => if v & 1 != 0 { self.gpu.reset_fifo() },
                0x24 => {
                    self.pi.reset_code = v;
                    crate::dlog!("GC PI: reset code {v:08X}");
                }
                0x28 => self.pi.unknown = v & 0x3FF,
                0x30 => self.pi.bus_strength = v & 0x07FF_FFFF,
                _ => {}
            },
            0x6000..=0x63FF => { let Hw { di, now, .. } = self; di.write32(o & 0x3FF, v, *now); }
            0x6400..=0x67FF => self.si.write32(o & 0x3FF, v),
            0x6800..=0x6BFF => {
                if let Some((a, n, w)) = self.exi.dma_block(o & 0x3FF, v) { self.settle(a, n, w); }
                let Hw { exi, ram, now, .. } = self;
                exi.now = *now; exi.write32(o & 0x3FF, v, ram); }
            0x6C00..=0x6FFF => self.ai.write32(o & 0x3FF, v, self.now),
            0x0000..=0x2FFF | 0x4000..=0x5FFF => {
                self.mmio_write16(a, (v >> 16) as u16);
                self.mmio_write16(a + 2, v as u16);
            }
            _ => self.unmapped_write(a, v),
        }
        self.after_write();
    }

    fn trace(&mut self, a: u32, v: u32, write: bool) {
        self.mmio_trace[self.mmio_trace_at] = (a, v, write);
        self.mmio_trace_at = (self.mmio_trace_at + 1) % self.mmio_trace.len();
    }

    /// The last register accesses, oldest first
    pub fn mmio_trace_lines(&self) -> Vec<String> {
        (0..self.mmio_trace.len()).map(|k| self.mmio_trace[(self.mmio_trace_at + k) % self.mmio_trace.len()])
            .filter(|t| t.0 != 0)
            .map(|(a, v, w)| format!("{} {a:08X} {v:X}", if w { "W" } else { "R" })).collect()
    }

    fn after_write(&mut self) {
        self.sync_irqs();
        // (a register write can bring a device's due time forward)
        let d = self.di.due.unwrap_or(u64::MAX).min(self.dsp.audio_due.unwrap_or(u64::MAX)).min(self.ai.next_due()).min(self.dsp.aram_due())
            .min(self.gpu.pe_due().unwrap_or(u64::MAX)).min(self.exi.next_due());
        if d < self.next_event { self.next_event = d; }
    }

    fn unmapped_read(&mut self, a: u32) -> u32 {
        self.unmapped += 1;
        if self.unmapped <= 32 { crate::dlog!("GC: read of unmapped {a:08X}"); }
        0
    }

    fn unmapped_write(&mut self, a: u32, v: u32) {
        self.unmapped += 1;
        if self.unmapped <= 32 { crate::dlog!("GC: write {v:08X} to unmapped {a:08X}"); }
    }

    pub fn gather_pipe(&mut self, bytes: &[u8]) {
        let Hw { gpu, ram, pi, now, .. } = self;
        gpu.now = *now;
        if !gpu.gather(bytes, ram, pi) { return; }
        self.sync_irqs();
        if let Some(t) = self.gpu.pe_due() { self.next_event = self.next_event.min(t); }
    }
}

#[inline]
fn region(a: u32) -> u32 { a >> 24 }

/// An EFB access address: (x, y, depth)
fn efb_xy(a: u32) -> (usize, usize, bool) { ((a >> 2 & 0x3FF) as usize, (a >> 12 & 0x3FF) as usize, a >> 22 & 1 != 0) }

impl GekkoBus for Hw {
    fn read8(&mut self, a: u32) -> u8 {
        match region(a) {
            0x00..=0x01 | 0x80..=0x81 | 0xC0..=0xC1 => { let i = Self::ram_index(a); self.busy(i, 1, false); self.ram[i] }
            0x0C | 0xCC => { let w = self.mmio_read16(a & !1); if a & 1 == 0 { (w >> 8) as u8 } else { w as u8 } }
            0xE0 => self.locked_cache[(a as usize) & (LOCKED_CACHE_SIZE - 1)],
            _ => self.unmapped_read(a) as u8,
        }
    }
    fn read16(&mut self, a: u32) -> u16 {
        match region(a) {
            0x00..=0x01 | 0x80..=0x81 | 0xC0..=0xC1 => { let i = Self::ram_index(a); self.busy(i, 2, false); u16::from_be_bytes([self.ram[i], self.ram[Self::ram_index(a + 1)]]) }
            0x0C | 0xCC => { let v = self.mmio_read16(a); self.trace(a, v as u32, false); v }
            0xE0 => { let i = (a as usize) & (LOCKED_CACHE_SIZE - 1); u16::from_be_bytes([self.locked_cache[i], self.locked_cache[(i + 1) & (LOCKED_CACHE_SIZE - 1)]]) }
            _ => self.unmapped_read(a) as u16,
        }
    }
    fn read32(&mut self, a: u32) -> u32 {
        match region(a) {
            0x00..=0x01 | 0x80..=0x81 | 0xC0..=0xC1 => {
                let i = Self::ram_index(a);
                self.busy(i, 4, false);
                if i + 4 <= self.ram.len() { u32::from_be_bytes(self.ram[i..i + 4].try_into().unwrap()) } else { (self.read16(a) as u32) << 16 | self.read16(a + 2) as u32 }
            }
            0x0C | 0xCC => { let v = self.mmio_read32(a); self.trace(a, v, false); v }
            0xE0 => u32::from_be_bytes(std::array::from_fn(|k| self.locked_cache[(a as usize + k) & (LOCKED_CACHE_SIZE - 1)])),
            0x08 | 0xC8 => { let (x, y, z) = efb_xy(a); self.finish_drawing(); self.gpu.efb.peek(x, y, z, self.gpu.bp_regs[0x43] & 7) }
            _ => self.unmapped_read(a),
        }
    }
    fn write8(&mut self, a: u32, v: u8) {
        match region(a) {
            0x00..=0x01 | 0x80..=0x81 | 0xC0..=0xC1 => { let i = Self::ram_index(a); self.code_write(i, 1); self.watch_cpu(i, 1, v as u64); self.ram[i] = v }
            0x0C | 0xCC if a & 0xFFFF >= 0x8000 => self.gather_pipe(&[v]),
            0xE0 => { self.watch_lc(a, 1, v as u64); self.locked_cache[(a as usize) & (LOCKED_CACHE_SIZE - 1)] = v }
            _ => self.unmapped_write(a, v as u32),
        }
    }
    fn write16(&mut self, a: u32, v: u16) {
        match region(a) {
            0x00..=0x01 | 0x80..=0x81 | 0xC0..=0xC1 => {
                let (i, j) = (Self::ram_index(a), Self::ram_index(a + 1));
                self.code_write(i, 1);
                self.code_write(j, 1);
                self.watch_cpu(i, 2, v as u64);
                let b = v.to_be_bytes();
                self.ram[i] = b[0];
                self.ram[j] = b[1];
            }
            0x0C | 0xCC if a & 0xFFFF >= 0x8000 => self.gather_pipe(&v.to_be_bytes()),
            0x0C | 0xCC => { self.trace(a, v as u32, true); self.mmio_write16(a, v) }
            0xE0 => { self.watch_lc(a, 2, v as u64); self.lc_write(a, &v.to_be_bytes()); }
            _ => self.unmapped_write(a, v as u32),
        }
    }
    fn write32(&mut self, a: u32, v: u32) {
        match region(a) {
            0x00..=0x01 | 0x80..=0x81 | 0xC0..=0xC1 => {
                let i = Self::ram_index(a);
                if i + 4 <= self.ram.len() { self.code_write(i, 4); self.watch_cpu(i, 4, v as u64); self.ram[i..i + 4].copy_from_slice(&v.to_be_bytes()); } else { self.write16(a, (v >> 16) as u16); self.write16(a + 2, v as u16); }
            }
            0x0C | 0xCC if a & 0xFFFF >= 0x8000 => self.gather_pipe(&v.to_be_bytes()),
            0x0C | 0xCC => { self.trace(a, v, true); self.mmio_write32(a, v) }
            0xE0 => { self.watch_lc(a, 4, v as u64); self.lc_write(a, &v.to_be_bytes()); }
            0x08 | 0xC8 => { let (x, y, z) = efb_xy(a); self.finish_drawing(); let f = self.gpu.bp_regs[0x43] & 7; self.gpu.efb.poke(x, y, z, v, f) }
            _ => self.unmapped_write(a, v),
        }
    }
    fn write64(&mut self, a: u32, v: u64) {
        match region(a) {
            0x0C | 0xCC if a & 0xFFFF >= 0x8000 => self.gather_pipe(&v.to_be_bytes()),
            _ => { self.write32(a, (v >> 32) as u32); self.write32(a.wrapping_add(4), v as u32); }
        }
    }
    fn external_interrupt(&self) -> bool { self.pi.cause & self.pi.mask & !INT_RST_BUTTON != 0 }
    fn reset_gather_pipe(&mut self) { self.gpu.reset_gather_pipe(); }
}

impl GekkoJitBus for Hw {
    fn jit_mem(&mut self) -> Option<JitMem> { Some(JitMem { ram: self.ram.as_mut_ptr(), code: self.code.as_ptr() }) }
    fn set_now(&mut self, now: u64) { self.now = now; }
    fn jit_code(&mut self, line: u32) { self.code[line as usize] |= CODE; }
    fn jit_uncode(&mut self, line: u32) { self.code[line as usize] &= !CODE; }
    fn jit_dirty(&mut self, out: &mut Vec<u32>) {
        self.take_dma_writes();
        out.append(&mut self.code_dirty);
    }
    fn jit_idle(&mut self, to: u32, from: u32) -> bool { super::idle::is_idle_loop(self, to, from) }
    fn jit_any_dirty(&self) -> bool {
        !self.code_dirty.is_empty() || !self.exi.dma_log.is_empty() || !self.dsp.dma_log.is_empty() || !self.dsp.core.dma_log.is_empty()
    }
}
