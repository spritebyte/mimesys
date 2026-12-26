//! Video interface: timing in half lines, the beam position, the four display interrupts,
//! and the frame buffer (XFB, YUYV in RAM) turned into RGBA. After Dolphin's
//! VideoInterface.cpp (GPL-2.0-or-later). Registers are 16-bit at 0C00_2000.

use super::hw::CPU_CLOCK;
use super::si::Si;

// register offsets (bytes)
const VTR: usize = 0x00;
const DCR: usize = 0x02;
const HTR0: usize = 0x04;
const VTO: usize = 0x0C;
const VTE: usize = 0x10;
const TFBL: usize = 0x1C;
const BFBL: usize = 0x24;
const VPOS: usize = 0x2C;
const HPOS: usize = 0x2E;
const DI0: usize = 0x30;
const PICCONF: usize = 0x48;
const CLOCK: usize = 0x6C;

#[derive(Clone)]
pub struct Vi {
    /// the registers as written (16-bit words)
    regs: [u16; 0x80],
    pub half_line: u32,
    /// CPU cycle the next half line starts at
    pub next_halfline: u64,
    line_start: u64,
    /// set when a field begins (the system's frame boundary)
    pub field_done: bool,
    /// fields so far
    pub fields: u64,
    odd_first: u32,
    odd_last: u32,
    even_first: u32,
    even_last: u32,
    /// half lines between SI polls; the next one
    next_si_poll: u32,
}

impl Vi {
    pub fn new() -> Self {
        let mut v = Vi {
            regs: [0; 0x80], half_line: 0, next_halfline: 0, line_start: 0, field_done: false, fields: 0,
            odd_first: 0, odd_last: 0, even_first: 0, even_last: 0, next_si_poll: 1,
        };
        v.preset(true);
        v
    }

    fn r(&self, o: usize) -> u16 { self.regs[o >> 1] }
    fn r32(&self, o: usize) -> u32 { (self.r(o) as u32) << 16 | self.r(o + 2) as u32 }
    fn set(&mut self, o: usize, v: u16) { self.regs[o >> 1] = v; }
    fn set32(&mut self, o: usize, v: u32) { self.set(o, (v >> 16) as u16); self.set(o + 2, v as u16); }

    /// As Dolphin's Preset for an HLE boot: NTSC 480i timings, the VI enabled.
    pub fn preset(&mut self, ntsc: bool) {
        self.regs = [0; 0x80];
        self.set(VTR, 6); // EQU 6, ACV 0
        self.set(DCR, 1 | if ntsc { 0 } else { 1 << 8 });
        // HTR0: HLW 429, HCE 105, HCS 71; HTR1: HSY 64, HBE 162, HBS 373
        self.set32(HTR0, 429 | 105 << 16 | 71 << 24);
        self.set32(0x08, 64 | 162 << 7 | 373 << 17);
        self.set32(VTO, 502 | 5 << 16);
        self.set32(VTE, 503 | 4 << 16);
        self.set32(0x14, 12 | 520 << 5 | 12 << 16 | 520 << 21);
        self.set32(0x18, 13 | 519 << 5 | 13 << 16 | 519 << 21);
        // display interrupt 0 at line 263 (enabled), 1 at line 1
        self.set32(DI0, 430 | 263 << 16 | 1 << 28);
        self.set32(DI0 + 4, 1 | 1 << 16 | 1 << 28);
        self.set(PICCONF, 40 << 8 | 40);
        self.update_parameters();
    }

    fn hlw(&self) -> u32 { (self.r32(HTR0) & 0x3FF).max(1) }
    fn equ(&self) -> u32 { (self.r(VTR) & 0xF) as u32 }
    fn acv(&self) -> u32 { (self.r(VTR) >> 4 & 0x3FF) as u32 }
    fn prb(&self, odd: bool) -> u32 { (self.r32(if odd { VTO } else { VTE }) & 0x3FF) as u32 }
    fn psb(&self, odd: bool) -> u32 { (self.r32(if odd { VTO } else { VTE }) >> 16 & 0x3FF) as u32 }

    fn half_lines_odd(&self) -> u32 { 3 * self.equ() + self.prb(true) + 2 * self.acv() + self.psb(true) }
    fn half_lines_even(&self) -> u32 { 3 * self.equ() + self.prb(false) + 2 * self.acv() + self.psb(false) }
    fn total_half_lines(&self) -> u32 { (self.half_lines_odd() + self.half_lines_even()).max(2) }

    /// CPU cycles per half line (the pixel clock is 27 or 54 MHz)
    pub fn cycles_per_half_line(&self) -> u64 {
        let clock = if self.r(CLOCK) & 1 != 0 { 54_000_000 } else { 27_000_000 };
        (2 * CPU_CLOCK / clock) * self.hlw() as u64
    }

    fn update_parameters(&mut self) {
        let equ = 3 * self.equ();
        let acv = 2 * self.acv();
        self.odd_first = equ + self.prb(true);
        let odd_end = self.odd_first + acv;
        self.odd_last = odd_end.wrapping_sub(1);
        let diff = self.psb(true) as i32 - self.psb(false) as i32;
        self.even_first = (odd_end as i32 + self.psb(true) as i32 + equ as i32 + self.prb(false) as i32 - diff) as u32;
        self.even_last = (self.even_first + acv).wrapping_sub(1);
    }

    pub fn read16(&mut self, o: u32, now: u64) -> u16 {
        let o = o as usize & 0x7E;
        match o {
            VPOS => (1 + self.half_line / 2) as u16,
            HPOS => {
                let per = self.cycles_per_half_line().max(1);
                let v = 1 + self.hlw() as u64 * now.saturating_sub(self.line_start) / per;
                v.clamp(1, self.hlw() as u64 * 2) as u16
            }
            _ => self.r(o),
        }
    }

    pub fn write16(&mut self, o: u32, v: u16, _now: u64) {
        let o = o as usize & 0x7E;
        match o {
            VPOS | HPOS => {}
            // (display interrupts: writing the high half with IR_INT clear acks one)
            _ => {
                self.set(o, v);
                // FB info: CLRPOFF (bits 29-31) clears POFF
                if (o == TFBL || o == BFBL) && v & 0xE000 != 0 { self.set(o, v & !0x1000); }
            }
        }
        if matches!(o, VTR | VTO | 0x0E | VTE | 0x12) { self.update_parameters(); }
    }

    /// The four display interrupts (status and mask)
    pub fn irq(&self) -> bool {
        (0..4).any(|n| { let w = self.r32(DI0 + 4 * n); w & 0x8000_0000 != 0 && w & 0x1000_0000 != 0 })
    }

    /// Step half lines up to `now`: fields, SI polling, display interrupts.
    pub fn update(&mut self, now: u64, si: &mut Si) {
        while now >= self.next_halfline {
            self.half_line_step(si);
            self.next_halfline += self.cycles_per_half_line();
        }
    }

    fn half_line_step(&mut self, si: &mut Si) {
        let even_begin = self.half_lines_odd();
        let at_boundary = self.half_line == 0 || self.half_line == even_begin;
        if at_boundary {
            self.field_done = true;
            self.fields += 1;
            self.next_si_poll = self.half_line + 1;
        }
        if self.half_line == self.next_si_poll {
            si.poll();
            let x = si.poll_lines().max(1);
            self.next_si_poll = self.half_line + 2 * x;
        }
        self.half_line += 1;
        if self.half_line >= self.total_half_lines() { self.half_line = 0; }
        if self.half_line & 1 == 0 { self.line_start = self.next_halfline; }
        let hlw = self.hlw();
        for n in 0..4 {
            let o = DI0 + 4 * n;
            let w = self.r32(o);
            let hct = w & 0x7FF;
            let vct = w >> 16 & 0x7FF;
            let target = if hct > hlw { 1 } else { 0 };
            if 1 + self.half_line / 2 == vct && self.half_line & 1 == target {
                self.set32(o, w | 0x8000_0000);
            }
        }
    }

    /// The XFB address of the top / bottom field (POFF: the address is in 32-byte units)
    fn fb_address(&self, bottom: bool) -> u32 {
        let top = self.r32(TFBL);
        let w = if bottom { self.r32(BFBL) } else { top };
        let fbb = w & 0x00FF_FFFF;
        if top & 0x1000_0000 != 0 { fbb << 5 } else { fbb }
    }

    /// Picture size: (width in pixels, lines, stride in bytes between a field's lines)
    pub fn picture(&self) -> (usize, usize, usize) {
        let pc = self.r(PICCONF);
        let wpl = (pc >> 8 & 0x7F) as usize;
        let std = (pc & 0xFF) as usize;
        (wpl * 16, self.acv() as usize, std * 32)
    }

    /// The RAM the picture is read from: (address, bytes) for each field
    pub fn picture_ram(&self) -> [(usize, usize); 2] {
        let (width, lines, stride) = self.picture();
        let n = if lines == 0 { 0 } else { (lines - 1) * stride + width * 2 };
        [(self.fb_address(false) as usize, n), (self.fb_address(true) as usize, n)]
    }

    /// The frame (both fields interleaved, or the one field twice if non-interlaced) as RGBA
    /// into `out` (`w` x `h`), its rows shared out over `pool`; black if the VI isn't set up.
    pub fn render(&self, ram: &[u8], out: &mut [u8], w: usize, h: usize, pool: Option<&super::gpu::pool::Pool>) {
        let black = |out: &mut [u8]| for p in out.chunks_exact_mut(4) { p.copy_from_slice(&[0, 0, 0, 0xFF]); };
        let (width, lines, stride) = self.picture();
        if width == 0 || lines == 0 || stride == 0 || self.r(DCR) & 1 == 0 { black(out); return; }
        let interlaced = self.r(DCR) & 4 == 0;
        let top = self.fb_address(false) as usize;
        let bottom = self.fb_address(true) as usize;
        let rows = (lines * 2).min(h);
        super::gpu::pool::Pool::fill(pool, out, w * 4, |first, run| for (k, row) in run.chunks_exact_mut(w * 4).enumerate() {
            let y = first + k;
            black(row);
            if y >= rows { continue; }
            let (base, line) = if interlaced {
                if y & 1 == 0 { (top, y / 2) } else { (bottom, y / 2) }
            } else {
                (top, y / 2)
            };
            let src = base + line * stride;
            for x2 in 0..(width.min(w) / 2) {
                let a = (src + x2 * 4) & ((32 << 20) - 1);
                if a + 4 > ram.len() { break; }
                let (y0, u, y1, v) = (ram[a] as i32, ram[a + 1] as i32 - 128, ram[a + 2] as i32, ram[a + 3] as i32 - 128);
                for (k, yy) in [y0, y1].into_iter().enumerate() {
                    let c = (yy - 16) * 298;
                    let r = (c + 409 * v + 128) >> 8;
                    let g = (c - 100 * u - 208 * v + 128) >> 8;
                    let b = (c + 516 * u + 128) >> 8;
                    let px = &mut row[(x2 * 2 + k) * 4..(x2 * 2 + k) * 4 + 4];
                    px[0] = r.clamp(0, 255) as u8;
                    px[1] = g.clamp(0, 255) as u8;
                    px[2] = b.clamp(0, 255) as u8;
                }
            }
        });
    }
}
