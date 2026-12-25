//! The GPU. Front end: the CPU's write-gather pipe, the command FIFO in RAM (PI / CP
//! registers), the command processor's parser (every command, display lists, indexed XF
//! loads), the pixel engine's token / finish interrupts. Back end: a software renderer
//! (vertex.rs, raster.rs, texture.rs, efb.rs) drawing into the EFB, and the EFB copies to
//! the XFB the VI shows and to textures. After Dolphin's GPFifo.cpp, CommandProcessor.cpp,
//! PixelEngine.cpp, OpcodeDecoding.cpp, BPStructs.cpp and its software backend
//! (GPL-2.0-or-later).

pub mod efb;
mod pool;
pub mod capture;
pub mod raster;
pub mod texture;
pub mod vertex;

use super::hw::Pi;
use efb::Efb;
use texture::TMEM_SIZE;
use vertex::{Loader, XF_SIZE};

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
// (bit 1 stops the GPU at the breakpoint, bit 5 lets that raise the interrupt, as Dolphin's
// CPCtrlReg: the SDK's CP interrupt handler clears only bit 5 and the GPU stays stopped
// until the game moves or clears the breakpoint. Eternal Darkness paces its frames on that.)
const BP_ENABLE: u16 = 1 << 1;
const OVERFLOW_INT: u16 = 1 << 2;
const UNDERFLOW_INT: u16 = 1 << 3;
const GP_LINK_ENABLE: u16 = 1 << 4;
const BP_INT: u16 = 1 << 5;

/// The most PE / breakpoint events written to the log as they happen (gpulog=1)
pub const LIVE_LOGS: u32 = 20000;

/// CPU cycles from the GPU reading a draw-done (BP 45) or token (BP 48) command to PE
/// raising it, on top of the drawing still to do (`busy_until`): the pipeline draining.
/// Short: Eternal Darkness's video setup (801EF444) does GXSetDrawDone on an idle GPU, then
/// makes its message queue and installs the draw-done callback. On a GameCube that finish
/// comes before the callback; 10 000 cycles here let it take the first frame's message, and
/// every later finish took the next frame's, until the movie player began a frame with
/// none posted. Frame ends are held back by the drawing (their XFB copy) instead.
pub const PE_LATENCY: u64 = 200;

/// GPU time in CPU cycles: 4 pixels a GPU clock (162 MHz, the CPU's 486 MHz / 3), a vertex
/// in about a clock. Eternal Darkness: when its retrace callback lets the GPU run on, the
/// draw done it reaches must come after the main thread has posted the message the
/// draw-done callback takes, as on a GameCube, where the frame's drawing comes first.
const PIXEL_CYCLES: f64 = 0.75;
const VERTEX_CYCLES: u64 = 3;

// PE registers (at 0C00_1000)
const PE_CTRL: u32 = 0x0A;
const PE_TOKEN: u32 = 0x0E;

/// A screen-space triangle's area, and the most of it that can be drawn: its bounding box
/// cut to the scissor (`sc` = left, top, right, bottom, in screen coordinates as BP 20 / 21),
/// and never more than the EFB. A fan with a vertex behind the eye (Luigi's Mansion) makes
/// triangles of billions of pixels that the rasterizer clips to the scissor; counted whole,
/// their GPU time held a draw done back for 30 seconds.
pub fn triangle_areas(p: [[f32; 3]; 3], sc: [f64; 4]) -> (f64, f64) {
    let (a, b, c) = (p[0], p[1], p[2]);
    let area = (((b[0] - a[0]) * (c[1] - a[1]) - (c[0] - a[0]) * (b[1] - a[1])) as f64 / 2.0).abs();
    if area.is_nan() { return (0.0, 0.0); }
    let span = |i: usize, min: f64, max: f64| {
        let lo = (a[i].min(b[i]).min(c[i]) as f64).max(min);
        let hi = (a[i].max(b[i]).max(c[i]) as f64).min(max);
        (hi - lo).max(0.0)
    };
    let bbox = span(0, sc[0], sc[2] + 1.0) * span(1, sc[1], sc[3] + 1.0);
    (area, area.min(bbox).min((efb::EFB_W * efb::EFB_H) as f64))
}

/// The first rows of `n` bands of the EFB: even, so a 2x2 block (the LOD's) is never split
pub fn band_starts(n: usize) -> Vec<usize> { (0..n).map(|k| (k * efb::EFB_H / n) & !1).collect() }

/// (replay tool) a pixel followed through a frame's draws
#[derive(Default)]
pub struct Watch {
    pub x: usize,
    pub y: usize,
    pub last: [u8; 4],
    pub draws: u32,
    pub log: Vec<String>,
}

/// What drawing a queued triangle reads besides RAM and TMEM
#[derive(Clone, PartialEq)]
struct RasterState {
    bp: [u32; 0x100],
    tev_regs: [[i16; 4]; 4],
    konst: [[i16; 4]; 4],
    vp_width: f32,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct TexKey {
    regs: [u32; 5],
    levels: i32,
}

struct Batch {
    state: Box<RasterState>,
    tris: Vec<[vertex::OutVertex; 3]>,
}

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
    /// a token / finish read by the GPU, raised at this time (PE_LATENCY), with the token
    pe_token_at: Option<(u64, u16)>,
    pe_finish_at: Option<u64>,
    /// the bus time (Hw sets it before the GPU reads commands or PE registers)
    pub now: u64,
    /// When the GPU would be done with what it has read (CPU cycles): we draw at once, but
    /// draw done and tokens come only after the drawing a real GPU would still be doing
    pub busy_until: u64,
    /// The last PE / breakpoint events, for the "no new picture" log: (time, what)
    pub pe_events: std::collections::VecDeque<(u64, String)>,
    /// Also write each PE / breakpoint event to the log as it happens (MIMESYS_GC gpulog=1,
    /// from the watchfrom frame), at most LIVE_LOGS lines
    pub live_log: bool,
    pub live_logged: u32,
    /// CP registers (VCD at 0x50 / 0x60, VAT at 0x70 / 0x80 / 0x90, array bases / strides)
    pub cp_regs: [u32; 0x100],
    /// XF memory and registers (0x1000-0x1057)
    pub xf: Vec<u32>,
    pub bp_regs: [u32; 0x100],
    pub efb: Efb,
    pub tmem: Vec<u8>,
    /// TEV colour registers (prev, c0, c1, c2) and konst colours, RGBA
    pub tev_regs: [[i16; 4]; 4],
    pub konst: [[i16; 4]; 4],
    /// EFB copies to the XFB / to textures, pixels drawn
    pub xfb_copies: u64,
    pub texture_copies: u64,
    pub pixels: u64,
    /// host time spent drawing (for the speed line)
    pub draw_time: std::time::Duration,
    /// draws over a million pixels logged so far
    big_draws: u32,
    /// triangles set up but not drawn yet, by the state they're drawn with (drawn at a
    /// flush: before anything reads the EFB or changes what drawing reads)
    queue: Vec<Batch>,
    queued_area: f64,
    /// decoded textures, by their registers: (source hash, levels)
    tex_cache: std::collections::HashMap<TexKey, (u64, std::sync::Arc<texture::Decoded>)>,
    tex_cache_texels: usize,
    /// (for tracking down problems: textures read texel by texel; each draw drawn at once)
    pub tex_cache_on: bool,
    pub immediate: bool,
    /// a frame being saved (its commands are added as they're read): asked for (from the
    /// next XFB copy), started, and whether this command made an XFB copy
    pub capture_wanted: bool,
    pub capture: Option<capture::FrameDump>,
    xfb_copied: bool,
    /// (tests) keep a finished capture here instead of saving it
    pub keep_capture: bool,
    pub captured: Option<capture::FrameDump>,
    /// (replay tools) the EFB before each copy, and a pixel to follow through the draws
    pub copy_shots: Option<Vec<(u32, Vec<[u8; 4]>, Vec<[u8; 4]>)>>,
    pub watch: Option<Watch>,
    /// (replay tool, GC_PRIMS) each draw's vertices and the state that places them
    pub prim_log: Option<Vec<String>>,
    /// threads drawing a flush (each its band of rows), and those kept for it
    pub threads: usize,
    pool: Option<pool::Pool>,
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
            pe_token_pending: false, pe_finish_pending: false, pe_token_at: None, pe_finish_at: None, now: 0, busy_until: 0, pe_events: Default::default(), live_log: false, live_logged: 0,
            cp_regs: [0; 0x100], xf: vec![0; XF_SIZE], bp_regs: { let mut b = [0; 0x100]; b[0xFE] = 0xFF_FFFF; b },
            efb: Efb::new(), tmem: vec![0; TMEM_SIZE], tev_regs: [[0; 4]; 4], konst: [[0; 4]; 4],
            xfb_copies: 0, texture_copies: 0, pixels: 0, draw_time: Default::default(), big_draws: 0,
            queue: Vec::new(), queued_area: 0.0, tex_cache: Default::default(), tex_cache_texels: 0, tex_cache_on: true, immediate: false, capture_wanted: false, capture: None, xfb_copied: false, keep_capture: false, captured: None, copy_shots: None, watch: None, prim_log: None,
            threads: std::thread::available_parallelism().map_or(1, |n| n.get()).min(16), pool: None,
            primitives: 0, vertices: 0, draw_done: 0, unknown_opcodes: 0,
        }
    }

    /// The read pointer is at the FIFO breakpoint (and it's on): the GPU reads no further
    fn at_breakpoint(&self) -> bool { self.cp_ctrl & BP_ENABLE != 0 && self.fifo_rptr == self.fifo_bp }

    /// The CP interrupt line, as Dolphin's SetCPStatusFromCPU: the breakpoint, or the FIFO
    /// above its high / below its low watermark, each with its enable, and GP reading on
    pub fn cp_irq(&self) -> bool {
        let d = self.distance();
        let bp = self.at_breakpoint() && self.cp_ctrl & BP_INT != 0;
        let over = d > self.hi_wm && self.cp_ctrl & OVERFLOW_INT != 0;
        let under = d < self.lo_wm && self.cp_ctrl & UNDERFLOW_INT != 0;
        self.cp_ctrl & GP_READ_ENABLE != 0 && (bp || over || under)
    }

    /// The command processor's FIFO, for the logs
    pub fn cp_line(&self) -> String {
        format!("CP ctrl {:02X} FIFO {:08X}-{:08X} read {:08X} write {:08X} breakpoint {:08X}{}", self.cp_ctrl, self.fifo_base, self.fifo_end,
            self.fifo_rptr, self.fifo_wptr, self.fifo_bp, if self.at_breakpoint() { " (stopped there)" } else { "" })
    }

    fn pe_event(&mut self, what: String) {
        if self.live_log && self.live_logged < LIVE_LOGS {
            self.live_logged += 1;
            crate::dlog!("GC: gpu @{} {what}{}", self.now, if self.live_logged == LIVE_LOGS { " (no more gpu lines)" } else { "" });
        }
        if self.pe_events.len() == 32 { self.pe_events.pop_front(); }
        self.pe_events.push_back((self.now, what));
    }

    /// When a draw done / token read now comes out of PE: after the drawing still to do
    fn pe_due_from_now(&self) -> u64 { self.busy_until.max(self.now) + PE_LATENCY }

    /// Count GPU time for `pixels` of triangles (or a copy) and `verts` vertices
    fn add_busy(&mut self, pixels: f64, verts: usize) {
        let cost = (pixels.max(0.0) * PIXEL_CYCLES) as u64 + verts as u64 * VERTEX_CYCLES;
        self.busy_until = self.busy_until.max(self.now) + cost;
    }

    /// Raise the token / finish that have come due by `now`
    pub fn pe_tick(&mut self, now: u64) {
        self.now = now;
        if let Some((t, v)) = self.pe_token_at { if now >= t { self.pe_token = v; self.pe_token_pending = true; self.pe_token_at = None; } }
        if let Some(t) = self.pe_finish_at {
            if now >= t {
                let was = self.pe_finish_pending;
                self.pe_finish_pending = true;
                self.pe_finish_at = None;
                self.pe_event(format!("finish raised{}", if was { " (already pending)" } else { "" }));
            }
        }
    }

    /// When the next token / finish comes due
    pub fn pe_due(&self) -> Option<u64> {
        [self.pe_token_at.map(|x| x.0), self.pe_finish_at].into_iter().flatten().min()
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

    /// The CPU's gather pipe is emptied (mtspr WPAR): bytes not yet a full 32 are dropped
    pub fn reset_gather_pipe(&mut self) { self.pipe.clear(); }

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
                // overflow (above the high watermark), underflow (below the low one), read
                // idle, command idle, breakpoint: as Dolphin's SetCpStatusRegister
                let d = self.distance();
                let bp = self.at_breakpoint();
                let read_idle = d == 0 || bp;
                let cmd_idle = d == 0 || bp || self.cp_ctrl & GP_READ_ENABLE == 0;
                (d > self.hi_wm) as u16 | ((d < self.lo_wm) as u16) << 1 | (read_idle as u16) << 2 | (cmd_idle as u16) << 3 | (bp as u16) << 4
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
                let (old, held) = (self.cp_ctrl, self.at_breakpoint());
                self.cp_ctrl = v & 0x3F;
                if old != self.cp_ctrl {
                    let (rp, bp) = (self.fifo_rptr, self.fifo_bp);
                    self.pe_event(format!("CP ctrl {old:02X} -> {:02X} (read {rp:08X}, breakpoint {bp:08X}{})", self.cp_ctrl, if held { ", was stopped there" } else { "" }));
                }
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
        for r in [&mut self.fifo_base, &mut self.fifo_end, &mut self.fifo_wptr, &mut self.fifo_rptr, &mut self.fifo_bp] { *r &= 0x03FF_FFE0; }
        if o & 0xFFC == FIFO_WPTR { self.run(ram); }
        if o & 0xFFC == FIFO_RPTR && hi {
            let (rp, n) = (self.fifo_rptr, self.partial.len());
            self.pe_event(format!("CP read pointer set to {rp:08X} ({n} bytes of a command left over)"));
        }
    }

    pub fn pe_read16(&mut self, o: u32) -> u16 {
        self.pe_tick(self.now);
        match o {
            // The token / finish bits (2, 3) are write-only and read 0 (Dolphin's PE_CTRL). The
            // SDK acks each interrupt by reading PE_CTRL and writing it back with its own bit:
            // reading a pending one back would ack it too, and Eternal Darkness lost its
            // draw-done that way when both came together.
            PE_CTRL => self.pe_ctrl,
            PE_TOKEN => self.pe_token,
            _ => 0,
        }
    }

    pub fn pe_write16(&mut self, o: u32, v: u16) {
        if o == PE_CTRL {
            self.pe_ctrl = v & 3;
            if v & 4 != 0 { self.pe_token_pending = false; }
            if v & 8 != 0 { self.pe_finish_pending = false; }
            if v & 0xC != 0 { self.pe_event(format!("PE_CTRL {v:X} (ack)")); }
        }
    }

    // ---- the command processor ----

    /// Parse whatever is between the read and write pointers.
    pub fn run(&mut self, ram: &mut [u8]) {
        if self.cp_ctrl & GP_READ_ENABLE == 0 { return; }
        let mut guard = 0;
        // (the GPU stops at an enabled breakpoint until the breakpoint is moved or turned off)
        while self.fifo_rptr != self.fifo_wptr && !self.at_breakpoint() && guard < 1 << 20 {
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

    /// Run a command list straight away (as a display list would)
    #[cfg(test)]
    pub fn parse_for_test(&mut self, data: &[u8], ram: &mut [u8]) { self.parse(data, ram, 0); }

    pub fn execute(&mut self, data: &[u8], ram: &mut [u8]) { self.parse(data, ram, 0); self.flush(ram); }

    /// Parse commands from `data`; returns the bytes used (a command cut off at the end is
    /// left for later). `depth`: display list nesting.
    fn parse(&mut self, data: &[u8], ram: &mut [u8], depth: u32) -> usize {
        let mut at = 0;
        while at < data.len() {
            let start = at;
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
                        let a = addr + k;
                        if a < XF_SIZE { self.xf[a] = be32(at + 5 + 4 * k); }
                    }
                    5 + 4 * n
                }
                0x20 | 0x28 | 0x30 | 0x38 => {
                    // indexed XF loads from arrays 12-15: index, count - 1, XF address
                    if !need(5) { break; }
                    let v = be32(at + 1);
                    let array = 12 + ((op - 0x20) >> 3) as usize;
                    let (index, n, addr) = ((v >> 16) as usize, ((v >> 12 & 0xF) + 1) as usize, (v & 0xFFF) as usize);
                    let base = (self.cp_regs[0xA0 + array] & 0x01FF_FFFF) as usize + index * (self.cp_regs[0xB0 + array] & 0xFF) as usize;
                    for k in 0..n {
                        let o = (base + 4 * k) & 0x01FF_FFFC;
                        if addr + k < XF_SIZE && o + 4 <= ram.len() { self.xf[addr + k] = u32::from_be_bytes(ram[o..o + 4].try_into().unwrap()); }
                    }
                    5
                }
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
                    self.bp_write(be32(at + 1), ram);
                    5
                }
                0x80..=0xBF => {
                    if !need(3) { break; }
                    let count = u16::from_be_bytes([data[at + 1], data[at + 2]]) as usize;
                    let size = self.vertex_size((op & 7) as usize);
                    if !need(3 + count * size) { break; }
                    self.primitives += 1;
                    self.vertices += count as u64;
                    self.draw((op >> 3 & 7) as u32, (op & 7) as usize, &data[at + 3..at + 3 + count * size], size, ram);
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
            if depth == 0 && (self.capture.is_some() || self.capture_wanted) { self.capture_command(&data[start..at], ram); }
        }
        at
    }

    /// Saving a frame: the commands from one XFB copy to the next
    fn capture_command(&mut self, cmd: &[u8], ram: &[u8]) {
        if let Some(c) = self.capture.as_mut() { c.cmds.extend_from_slice(cmd); }
        if !std::mem::take(&mut self.xfb_copied) { return; }
        if let Some(mut c) = self.capture.take() {
            c.finish(ram);
            if self.keep_capture { self.captured = Some(c); } else { c.save(); }
        } else if self.capture_wanted {
            self.capture_wanted = false;
            self.capture = Some(capture::FrameDump::start(self, ram));
        }
    }

    fn draw(&mut self, prim: u32, vat: usize, data: &[u8], size: usize, ram: &[u8]) {
        let verts: Vec<vertex::OutVertex> = {
            let l = Loader { cp: &self.cp_regs, xf: &self.xf, ram, vat };
            data.chunks_exact(size.max(1)).map(|d| vertex::transform(&self.xf, &self.bp_regs, &l.decode(d))).collect()
        };
        if size == 0 { return; }
        let start = std::time::Instant::now();
        let state = RasterState { bp: self.bp_regs, tev_regs: self.tev_regs, konst: self.konst, vp_width: f32::from_bits(self.xf[0x101A]) };
        if self.queue.last().is_none_or(|b| *b.state != state) { self.queue.push(Batch { state: Box::new(state), tris: Vec::new() }); }
        let batch = self.queue.last_mut().unwrap();
        let first = batch.tris.len();
        let mut unused = 0;
        let mut ctx = raster::Ctx {
            bp: &self.bp_regs, xf: &self.xf, efb: None, queue: Some(&mut batch.tris), band: (0, 0), vp_width: 0.0,
            ram, tmem: &self.tmem, tev_regs: &self.tev_regs, konst: &self.konst, pixels: &mut unused, tex: [None; 8], tev: None,
        };
        ctx.draw(prim, &verts);
        // (screen area, for the log; the part on the EFB, for the GPU time and the flush)
        let (tl, br) = (self.bp_regs[0x20], self.bp_regs[0x21]);
        let sc = [(tl >> 12 & 0x7FF) as f64, (tl & 0x7FF) as f64, (br >> 12 & 0x7FF) as f64, (br & 0x7FF) as f64];
        let (area, on_efb) = batch.tris[first..].iter().fold((0.0f64, 0.0f64), |(all, on), t| {
            let (a, b) = triangle_areas([t[0].screen, t[1].screen, t[2].screen], sc);
            (all + a, on + b)
        });
        let tris = batch.tris.len() - first;
        self.add_busy(on_efb, verts.len());
        self.queued_area += on_efb;
        self.draw_time += start.elapsed();
        // (a draw covering the screen many times over usually means a wrong transform)
        if area > 1_000_000.0 && self.big_draws < 4 {
            self.big_draws += 1;
            let v: Vec<String> = verts.iter().take(3).map(|v| format!("({:.1} {:.1} {:.1} {:.1})", v.proj[0], v.proj[1], v.proj[2], v.proj[3])).collect();
            crate::dlog!("GC GPU: one draw covers {area:.0} pixels: primitive {prim}, {} vertices, clip-space {} | viewport {:?} | genmode {:06X} tev stages {}",
                verts.len(), v.join(" "), (0..6).map(|i| f32::from_bits(self.xf[0x101A + i])).collect::<Vec<_>>(), self.bp_regs[0], (self.bp_regs[0] >> 10 & 0xF) + 1);
        }
        if self.queued_area > 4_000_000.0 || self.immediate { self.flush(ram); }
        if self.watch.is_some() { self.watch_draw(prim, &verts); }
        if let Some(log) = self.prim_log.as_mut() {
            let xf = &self.xf;
            let f = |a: usize| f32::from_bits(xf[a]);
            let bp = &self.bp_regs;
            log.push(format!("draw prim {prim} vat {vat}, {} vertices -> {tris} triangles | genmode {:06X} scissor {:06X} {:06X} offset {:06X} | viewport {:?} | projection {:?} type {} | vcd {:08X} {:08X} | matidx {:08X} {:08X}",
                verts.len(), bp[0], bp[0x20], bp[0x21], bp[0x59], (0..6).map(|i| f(0x101A + i)).collect::<Vec<_>>(), (0..6).map(|i| f(0x1020 + i)).collect::<Vec<_>>(), xf[0x1026],
                self.cp_regs[0x50], self.cp_regs[0x60], self.cp_regs[0x30], self.cp_regs[0x40]));
            for v in verts.iter().take(8) {
                log.push(format!("    proj {:.3?} (z + w {:e}, z bits {:08X}) col0 {:?} tex0 {:.3?}", v.proj, v.proj[2] + v.proj[3], v.proj[2].to_bits(), v.color[0], v.tex[0]));
            }
        }
    }

    /// (replay tool) note a draw that changed the watched pixel, with what it drew with
    fn watch_draw(&mut self, prim: u32, verts: &[vertex::OutVertex]) {
        let fmt = self.bp_regs[0x43] & 7;
        let Some(w) = self.watch.as_mut() else { return };
        w.draws += 1;
        let c = self.efb.get_color(w.x, w.y, fmt);
        if c == w.last { return; }
        w.last = c;
        let xf = &self.xf;
        let v: Vec<String> = verts.iter().take(3).map(|v| format!("[proj {:.2?} col0 {:?} col1 {:?} tex0 {:.2?} n {:.2?}]", v.proj, v.color[0], v.color[1], v.tex[0], v.normal[0])).collect();
        let used = (0..4).fold(0u32, |m, k| { let c = xf[0x100E + k]; if c & 2 != 0 { m | (c >> 2 & 0xF) | (c >> 11 & 0xF) << 4 } else { m } });
        let lights: Vec<String> = (0..8).filter(|n| used >> n & 1 != 0).map(|n| { let b = 0x600 + n * 16; format!("L{n} col {:08X} cos {:.3?} dist {:.3?} pos {:.1?} dir {:.3?}", xf[b + 3],
            [f32::from_bits(xf[b + 4]), f32::from_bits(xf[b + 5]), f32::from_bits(xf[b + 6])], [f32::from_bits(xf[b + 7]), f32::from_bits(xf[b + 8]), f32::from_bits(xf[b + 9])],
            [f32::from_bits(xf[b + 10]), f32::from_bits(xf[b + 11]), f32::from_bits(xf[b + 12])], [f32::from_bits(xf[b + 13]), f32::from_bits(xf[b + 14]), f32::from_bits(xf[b + 15])]) }).collect();
        let bp = &self.bp_regs;
        w.log.push(format!("draw {} (prim {prim}, {} vertices) -> pixel {:?}\n  XF chan ctrl {:08X?} mat {:08X?} amb {:08X?} | texgens {} {:08X?} | genmode {:06X} orders {:06X?} cc {:06X?} ac {:06X?} konst sel {:06X?} | image0 {:06X?} image3 {:06X?} mode0 {:06X?} | blend {:06X} z {:06X} alpha {:06X} fog {:06X}\n  vertices {}\n  {}",
            w.draws, verts.len(), c, &xf[0x100E..0x1012], &xf[0x100C..0x100E], &xf[0x100A..0x100C], xf[0x103F], &xf[0x1040..0x1044],
            bp[0], &bp[0x28..0x2C], (0..4).map(|k| bp[0xC0 + 2 * k]).collect::<Vec<_>>(), (0..4).map(|k| bp[0xC1 + 2 * k]).collect::<Vec<_>>(), &bp[0xF6..0xFA],
            [bp[0x88], bp[0x89]], [bp[0x94], bp[0x95]], [bp[0x80], bp[0x81]], bp[0x41], bp[0x40], bp[0xF3], bp[0xF1], v.join(" "), lights.join("\n  ")));
    }

    /// Draw the queued triangles: the EFB in bands of rows, a thread each. Every pixel
    /// still sees every triangle in order, so it comes out as drawing them one by one.
    pub fn flush(&mut self, ram: &[u8]) {
        if self.queue.is_empty() { return; }
        let start = std::time::Instant::now();
        let batches = std::mem::take(&mut self.queue);
        let decoded: Vec<[Option<std::sync::Arc<texture::Decoded>>; 8]> = {
            let mut seen = std::collections::HashMap::new();
            batches.iter().map(|b| self.textures_for(&b.state.bp, ram, &mut seen)).collect()
        };
        // (small jobs aren't worth the threads)
        let n = if self.queued_area < 20_000.0 { 1 } else { self.threads.clamp(1, 64) };
        self.queued_area = 0.0;
        let starts = band_starts(n);
        if n > 1 && self.pool.as_ref().is_none_or(|p| p.workers() + 1 < n) { self.pool = Some(pool::Pool::new(n - 1)); }
        let tmem = &self.tmem;
        let bands = self.efb.bands(&starts);
        let draw_band = |mut view: efb::EfbView<'_>, rows: (i32, i32)| -> u64 {
            let mut pixels = 0;
            for (b, d) in batches.iter().zip(&decoded) {
                let tex: [Option<&texture::Decoded>; 8] = std::array::from_fn(|k| d[k].as_deref());
                let mut ctx = raster::Ctx {
                    bp: &b.state.bp, xf: &[], efb: Some(efb::EfbView { color: &mut *view.color, depth: &mut *view.depth, y0: view.y0 }),
                    queue: None, band: rows, vp_width: b.state.vp_width,
                    ram, tmem, tev_regs: &b.state.tev_regs, konst: &b.state.konst, pixels: &mut pixels, tex, tev: None,
                };
                for t in &b.tris { ctx.raster(t); }
            }
            pixels
        };
        let rows: Vec<(i32, i32)> = (0..n).map(|k| (starts[k] as i32, starts.get(k + 1).map_or(efb::EFB_H, |&e| e) as i32)).collect();
        let total: u64 = if n == 1 {
            bands.into_iter().zip(rows).map(|(v, r)| draw_band(v, r)).sum()
        } else {
            let mut counts = vec![0u64; n];
            let f = &draw_band;
            let tasks: Vec<Box<dyn FnOnce() + Send + '_>> = bands.into_iter().zip(rows).zip(counts.iter_mut())
                .map(|((v, r), c)| Box::new(move || *c = f(v, r)) as Box<dyn FnOnce() + Send + '_>).collect();
            self.pool.as_ref().unwrap().run(tasks);
            counts.iter().sum()
        };
        self.pixels += total;
        self.draw_time += start.elapsed();
    }

    /// The texture maps a state samples, decoded (from the cache when their bytes haven't
    /// changed). TMEM-preloaded ones are left to be read texel by texel.
    fn textures_for(&mut self, bp: &[u32; 0x100], ram: &[u8], seen: &mut std::collections::HashMap<TexKey, std::sync::Arc<texture::Decoded>>) -> [Option<std::sync::Arc<texture::Decoded>>; 8] {
        let mut used = [false; 8];
        let genmode = bp[0];
        for st in 0..=(genmode >> 10 & 0xF) as usize {
            let order = bp[0x28 + st / 2] >> if st & 1 != 0 { 12 } else { 0 };
            if order >> 6 & 1 != 0 { used[(order & 7) as usize] = true; }
        }
        for i in 0..(genmode >> 16 & 7) as usize { used[(bp[0x27] >> (6 * i) & 7) as usize] = true; }
        let mut out: [Option<std::sync::Arc<texture::Decoded>>; 8] = Default::default();
        for map in 0..8 {
            if !used[map] || !self.tex_cache_on { continue; }
            let b = raster::unit_base(map);
            let unit = texture::Unit {
                mode0: bp[b], mode1: bp[b + 4], image0: bp[b + 8], image1: bp[b + 0xC], image2: bp[b + 0x10], image3: bp[b + 0x14],
                tlut: bp[b + 0x18], ram, tmem: &self.tmem, decoded: None,
            };
            if unit.image1 >> 21 & 1 != 0 { continue; }
            let n = unit.levels().min(11);
            let key = TexKey { regs: [unit.image0, unit.image1, unit.image2, unit.image3, unit.tlut], levels: n };
            if let Some(d) = seen.get(&key) { out[map] = Some(d.clone()); continue; }
            let hash = unit.source_hash(n);
            let d = match self.tex_cache.get(&key) {
                Some((h, d)) if *h == hash => d.clone(),
                _ => {
                    let d = std::sync::Arc::new(unit.decode(n));
                    let texels: usize = d.levels.iter().map(|l| l.1.len()).sum();
                    // (a bound on the memory: start over past 32M texels)
                    if self.tex_cache_texels + texels > 32 << 20 { self.tex_cache.clear(); self.tex_cache_texels = 0; }
                    self.tex_cache_texels += texels;
                    if let Some((_, old)) = self.tex_cache.insert(key, (hash, d.clone())) {
                        self.tex_cache_texels -= old.levels.iter().map(|l| l.1.len()).sum::<usize>();
                    }
                    d
                }
            };
            seen.insert(key, d.clone());
            out[map] = Some(d);
        }
        out
    }

    fn bp_write(&mut self, v: u32, ram: &mut [u8]) {
        let reg = (v >> 24) as usize;
        let val = v & 0x00FF_FFFF;
        // BP mask (0xFE) applies to the next write
        if reg != 0xFE {
            let m = self.bp_regs[0xFE] & 0xFF_FFFF;
            self.bp_regs[reg] = (self.bp_regs[reg] & !m) | (val & m);
            self.bp_regs[0xFE] = 0xFF_FFFF;
        } else {
            self.bp_regs[0xFE] = val;
        }
        let val = self.bp_regs[reg];
        // (what's queued is drawn before the EFB is read, TMEM changes, the texture cache
        // is invalidated (RAM textures may change next), or the CPU is told drawing is done)
        if matches!(reg, 0x45 | 0x47 | 0x48 | 0x52 | 0x63 | 0x65 | 0x66) { self.flush(ram); }
        match reg {
            0x52 => self.efb_copy(ram),
            0x63 => {
                // texture preload into TMEM
                let src = ((self.bp_regs[0x60] & 0xFF_FFFF) << 5) as usize & 0x01FF_FFFF;
                let mut even = ((self.bp_regs[0x61] & 0xFF_FFFF) << 5) as usize;
                let mut odd = ((self.bp_regs[0x62] & 0xFF_FFFF) << 5) as usize;
                let count = (val & 0x7FFF) as usize;
                if val >> 15 & 3 != 3 {
                    let n = (count * 32).min(TMEM_SIZE.saturating_sub(even));
                    for k in 0..n { self.tmem[even + k] = ram.get((src + k) & 0x01FF_FFFF).copied().unwrap_or(0); }
                } else {
                    let mut at = src;
                    for _ in 0..count {
                        if even + 32 > TMEM_SIZE || odd + 32 > TMEM_SIZE { break; }
                        for k in 0..32 {
                            self.tmem[even + k] = ram.get((at + k) & 0x01FF_FFFF).copied().unwrap_or(0);
                            self.tmem[odd + k] = ram.get((at + 32 + k) & 0x01FF_FFFF).copied().unwrap_or(0);
                        }
                        even += 32;
                        odd += 32;
                        at += 64;
                    }
                }
            }
            0x65 => {
                // load a palette into TMEM
                let dst = ((val & 0x3FF) << 9) as usize;
                let n = ((val >> 10 & 0x7FF) * 32) as usize;
                let src = ((self.bp_regs[0x64] & 0xFF_FFFF) << 5) as usize & 0x01FF_FFFF;
                for k in 0..n {
                    if dst + k >= TMEM_SIZE { break; }
                    self.tmem[dst + k] = ram.get((src + k) & 0x01FF_FFFF).copied().unwrap_or(0);
                }
            }
            0xE0..=0xE7 => {
                // TEV colour registers: RA / BG halves, bit 23 = the konst colour instead
                let n = (reg - 0xE0) >> 1;
                let s11 = |v: u32| (((v & 0x7FF) << 21) as i32 >> 21) as i16;
                let r = if val >> 23 & 1 != 0 { &mut self.konst[n] } else { &mut self.tev_regs[n] };
                if reg & 1 == 0 { r[0] = s11(val); r[3] = s11(val >> 12); } else { r[2] = s11(val); r[1] = s11(val >> 12); }
            }
            0x45 => {
                // PE_DONE: draw done
                self.draw_done += 1;
                let merged = self.pe_finish_at.is_some();
                if !merged { self.pe_finish_at = Some(self.pe_due_from_now()); }
                let (rp, due) = (self.fifo_rptr, self.pe_finish_at.unwrap_or(0));
                self.pe_event(format!("draw done read (FIFO block before {rp:08X}), due {due}{}", if merged { ", merged into the one pending" } else { "" }));
            }
            // (47: the token without the interrupt)
            0x47 => self.pe_token = val as u16,
            0x48 => {
                self.pe_token_at = Some((self.pe_token_at.map_or_else(|| self.pe_due_from_now(), |x| x.0), val as u16));
                let rp = self.fifo_rptr;
                self.pe_event(format!("token {:04X} read (FIFO block before {rp:08X})", val as u16));
            }
            _ => {}
        }
    }

    /// BP 52: an EFB copy to the XFB or to a texture, then maybe a clear
    fn efb_copy(&mut self, ram: &mut [u8]) {
        if let Some(shots) = self.copy_shots.as_mut() {
            let fmt = self.bp_regs[0x43] & 7;
            let at = || (0..efb::EFB_H).flat_map(|y| (0..efb::EFB_W).map(move |x| (x, y)));
            let px = at().map(|(x, y)| self.efb.get_color(x, y, fmt)).collect();
            // (depth as RGB: high / mid / low byte)
            let z = at().map(|(x, y)| { let z = self.efb.get_depth(x, y); [(z >> 16) as u8, (z >> 8) as u8, z as u8, 0xFF] }).collect();
            shots.push((self.bp_regs[0x52], px, z));
        }
        let bp = &self.bp_regs;
        let (xy, wh) = (bp[0x49], bp[0x4A]);
        let (l, t) = ((xy & 0x3FF) as usize, (xy >> 10 & 0x3FF) as usize);
        let r = (l + (wh & 0x3FF) as usize + 1).min(efb::EFB_W);
        let b = (t + (wh >> 10 & 0x3FF) as usize + 1).min(efb::EFB_H);
        if l >= efb::EFB_W || t >= efb::EFB_H || r <= l || b <= t { return; }
        let trig = bp[0x52];
        let copied = ((r - l) * (b - t)) as f64;
        if bp[0x4D] & 0x3FF != 0 {
            if trig >> 14 & 1 != 0 {
                self.efb.copy_to_xfb(ram, bp, (l, t, r, b));
                self.xfb_copies += 1;
                self.xfb_copied = true;
            } else {
                self.efb.copy_to_texture(ram, bp, (l, t, r, b));
                self.texture_copies += 1;
            }
        }
        if trig >> 11 & 1 != 0 { self.efb.clear((l, t, r, b), bp); }
        self.add_busy(copied, 0);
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
