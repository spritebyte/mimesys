//! The GPU. Front end: the CPU's write-gather pipe, the command FIFO in RAM (PI / CP
//! registers), the command processor's parser (every command, display lists, indexed XF
//! loads), the pixel engine's token / finish interrupts. Back end: a software renderer
//! (vertex.rs, raster.rs, texture.rs, efb.rs) drawing into the EFB, and the EFB copies to
//! the XFB the VI shows and to textures. After Dolphin's GPFifo.cpp, CommandProcessor.cpp,
//! PixelEngine.cpp, OpcodeDecoding.cpp, BPStructs.cpp and its software backend
//! (GPL-2.0-or-later).

pub mod efb;
pub mod pool;
pub mod background;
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
/// Draw queued batches into the EFB (its rows shared out over the threads), and count the
/// pixels
fn rasterize(efb: &mut Efb, pool: &mut Option<pool::Pool>, d: &background::Draw, ram: &[u8], tmem: &[u8], stats: &mut DrawStats) -> u64 {
    let (batches, n) = (&d.batches, d.threads);
    let t0 = std::time::Instant::now();
    stats.flushes += 1;
    if n == 1 { stats.single += 1; }
    // (first, the textures that were left for later)
    for x in batches.iter().flat_map(|b| b.tex.iter().flatten()) { x.get(ram, stats); }
    // (more bands than threads, taken as threads come free: a busy part of the screen
    // doesn't hold up the rest)
    let k = if n == 1 { 1 } else { (n * BANDS_PER_THREAD).min(efb::EFB_H / 8) };
    let starts = band_starts(k);
    if n > 1 && pool.as_ref().is_none_or(|p| p.workers() + 1 < n) { *pool = Some(pool::Pool::new(n - 1)); }
    let draw_band = |mut view: efb::EfbView<'_>, rows: (i32, i32)| -> u64 {
        let mut pixels = 0;
        for b in batches {
            let tex: [Option<&texture::Decoded>; 8] = std::array::from_fn(|k| b.tex[k].as_ref().map(|t| t.decoded.get().unwrap()));
            let mut ctx = raster::Ctx {
                bp: &b.state.bp, xf: &[], efb: Some(efb::EfbView { color: &mut *view.color, depth: &mut *view.depth, y0: view.y0 }),
                queue: None, band: rows, vp_width: b.state.vp_width,
                ram, tmem, tev_regs: &b.state.tev_regs, konst: &b.state.konst, pixels: &mut pixels, tex, tev: None, units: None,
            };
            for t in &b.tris { ctx.raster(t); }
        }
        pixels
    };
    let rows: Vec<(i32, i32)> = (0..k).map(|i| (starts[i] as i32, starts.get(i + 1).map_or(efb::EFB_H, |&e| e) as i32)).collect();
    let jobs: Vec<std::sync::Mutex<Option<(efb::EfbView<'_>, (i32, i32))>>> =
        efb.bands(&starts).into_iter().zip(rows).map(|j| std::sync::Mutex::new(Some(j))).collect();
    let next = std::sync::atomic::AtomicUsize::new(0);
    // each thread: (pixels, time)
    let work = || -> (u64, std::time::Duration) {
        let t = std::time::Instant::now();
        let mut pixels = 0;
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let Some(job) = jobs.get(i) else { break };
            let (v, r) = job.lock().unwrap().take().unwrap();
            pixels += draw_band(v, r);
        }
        (pixels, t.elapsed())
    };
    let mut results = vec![(0u64, std::time::Duration::ZERO); n];
    if n == 1 {
        results[0] = work();
    } else {
        let f = &work;
        let tasks: Vec<Box<dyn FnOnce() + Send + '_>> = results.iter_mut()
            .map(|r| Box::new(move || *r = f()) as Box<dyn FnOnce() + Send + '_>).collect();
        pool.as_ref().unwrap().run(tasks);
    }
    stats.raster += t0.elapsed();
    stats.busiest += results.iter().map(|r| r.1).max().unwrap_or_default();
    stats.all_threads += results.iter().map(|r| r.1).sum::<std::time::Duration>();
    results.iter().map(|r| r.0).sum()
}

/// bands a flush is cut into, for each drawing thread
pub const BANDS_PER_THREAD: usize = 3;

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
    /// its texture maps, decoded as it was queued (None: not used, or read from TMEM as drawn)
    tex: [Option<std::sync::Arc<Tex>>; 8],
}

/// A texture for a batch: decoded when queued, or (its RAM still to be written by a copy in
/// the background) by the job that first draws with it, which runs right after that copy
struct Tex {
    decoded: std::sync::OnceLock<texture::Decoded>,
    later: Option<([u32; 4], i32)>,
}

impl Tex {
    fn now(d: texture::Decoded) -> Self { Tex { decoded: d.into(), later: None } }
    /// The texels (`ram`: only read for a texture left for later)
    fn get(&self, ram: &[u8], stats: &mut DrawStats) -> &texture::Decoded {
        self.decoded.get_or_init(|| {
            let (r, n) = self.later.expect("a texture to decode");
            let d = texture::Unit { mode0: r[0], mode1: r[1], image0: r[2], image1: 0, image2: 0, image3: r[3], tlut: 0, ram, tmem: no_tmem(), decoded: None }.decode(n);
            stats.decodes += 1;
            stats.decoded_texels += d.levels.iter().map(|l| l.2.len() as u64).sum::<u64>();
            d
        })
    }
}

/// TMEM for draws that don't read it
fn no_tmem() -> &'static [u8] {
    static T: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    T.get_or_init(|| vec![0; TMEM_SIZE])
}

/// Where drawing time goes (for the speed line): flushes, and host time in each part
#[derive(Clone, Copy, Default)]
pub struct DrawStats {
    pub flushes: u64,
    /// flushes too small for the threads
    pub single: u64,
    /// setting up triangles, getting textures (decoding those not cached), rasterizing
    pub setup: std::time::Duration,
    pub textures: std::time::Duration,
    pub raster: std::time::Duration,
    /// the busiest thread's time in each flush, and every thread's time, summed
    pub busiest: std::time::Duration,
    pub all_threads: std::time::Duration,
    /// reading and transforming vertices; EFB copies and clears
    pub vertices: std::time::Duration,
    pub copies: std::time::Duration,
    /// output pictures made in the background
    pub pictures: std::time::Duration,
    /// textures decoded (not found in the cache), and their texels
    pub decodes: u64,
    pub decoded_texels: u64,
}

impl DrawStats {
    fn add(&mut self, o: &DrawStats) {
        self.flushes += o.flushes; self.single += o.single; self.decodes += o.decodes; self.decoded_texels += o.decoded_texels;
        self.setup += o.setup; self.textures += o.textures; self.raster += o.raster; self.busiest += o.busiest;
        self.all_threads += o.all_threads; self.vertices += o.vertices; self.copies += o.copies; self.pictures += o.pictures;
    }
}

pub struct Gpu {
    /// gather pipe bytes not yet sent (it bursts 32 at a time): the first `piped` of `pipe`
    pipe: [u8; 40],
    piped: usize,
    /// a spare buffer for the next output picture
    spare: Vec<u8>,
    /// a display list is running, and its vertices so far
    in_list: bool,
    pub vertex_cache: vertex::Cache,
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
    /// (boxed: drawing in the background keeps a pointer to it)
    pub efb: Box<Efb>,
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
    /// textures looked up since the last flush or TMEM change (each hashed once)
    seen: std::collections::HashMap<TexKey, std::sync::Arc<Tex>>,
    /// textures left for the background, by the copy job they wait for
    later: std::collections::HashMap<TexKey, (u64, std::sync::Arc<Tex>)>,
    /// a queued batch reads TMEM as it's drawn: TMEM loads must draw the queue first
    queue_reads_tmem: bool,
    /// TMEM or RAM textures changed: the next draw starts a new batch (its textures again)
    new_batch: bool,
    pub stats: DrawStats,
    /// decoded textures, by their registers: (source hash, levels)
    tex_cache: std::collections::HashMap<TexKey, (u64, std::sync::Arc<Tex>)>,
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
    /// draw on a thread of its own while the CPU runs on (background.rs), that thread once
    /// it's needed, and what it shares with the devices
    pub background: bool,
    pub bg: Option<background::Background>,
    pub fence: std::sync::Arc<background::Shared>,
    /// counts (for the log / tests)
    pub primitives: u64,
    pub vertices: u64,
    pub draw_done: u64,
    pub unknown_opcodes: u64,
}

impl Gpu {
    pub fn new() -> Self {
        Gpu {
            pipe: [0; 40], piped: 0, spare: Vec::new(), in_list: false, vertex_cache: Default::default(), cp_ctrl: 0, cp_token: 0, fifo_base: 0, fifo_end: 0, hi_wm: 0, lo_wm: 0,
            fifo_wptr: 0, fifo_rptr: 0, fifo_bp: 0, partial: Vec::new(), pe_ctrl: 0, pe_token: 0,
            pe_token_pending: false, pe_finish_pending: false, pe_token_at: None, pe_finish_at: None, now: 0, busy_until: 0, pe_events: Default::default(), live_log: false, live_logged: 0,
            cp_regs: [0; 0x100], xf: vec![0; XF_SIZE], bp_regs: { let mut b = [0; 0x100]; b[0xFE] = 0xFF_FFFF; b },
            efb: Box::new(Efb::new()), tmem: vec![0; TMEM_SIZE], tev_regs: [[0; 4]; 4], konst: [[0; 4]; 4],
            xfb_copies: 0, texture_copies: 0, pixels: 0, draw_time: Default::default(), big_draws: 0,
            queue: Vec::new(), queued_area: 0.0, seen: Default::default(), later: Default::default(), queue_reads_tmem: false, new_batch: false, stats: Default::default(), tex_cache: Default::default(), tex_cache_texels: 0, tex_cache_on: true, immediate: false, capture_wanted: false, capture: None, xfb_copied: false, keep_capture: false, captured: None, copy_shots: None, watch: None, prim_log: None,
            threads: std::thread::available_parallelism().map_or(1, |n| n.get()).min(16), pool: None, background: false, bg: None, fence: Default::default(),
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
        self.piped = 0;
        self.partial.clear();
    }

    // ---- the CPU side ----

    /// The CPU's gather pipe is emptied (mtspr WPAR): bytes not yet a full 32 are dropped
    pub fn reset_gather_pipe(&mut self) { self.piped = 0; }

    /// Writes to the gather pipe (at most 8 bytes): every 32 go to the FIFO at PI's write
    /// pointer. Whether they did (nothing else about the GPU changes otherwise).
    pub fn gather(&mut self, bytes: &[u8], ram: &mut [u8], pi: &mut Pi) -> bool {
        self.pipe[self.piped..self.piped + bytes.len()].copy_from_slice(bytes);
        self.piped += bytes.len();
        if self.piped < 32 { return false; }
        {
            let burst: [u8; 32] = self.pipe[..32].try_into().unwrap();
            self.pipe.copy_within(32.., 0);
            self.piped -= 32;
            let a = (pi.fifo_wptr & 0x01FF_FFFF) as usize;
            self.touch(a, 32, true, ram);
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
        true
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
            self.touch(a, 32, false, ram);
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

    /// The drawing threads, for other work between draws (None: drawing on one)
    pub fn pool(&self) -> Option<&pool::Pool> { if self.threads > 1 { self.pool.as_ref() } else { None } }

    pub fn execute(&mut self, data: &[u8], ram: &mut [u8]) { self.parse(data, ram, 0); self.flush(ram); self.finish(); }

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
                    self.vertex_cache.forget();
                    6
                }
                0x10 => {
                    if !need(5) { break; }
                    let h = be32(at + 1);
                    let n = (h >> 16) as usize + 1;
                    let addr = (h & 0xFFFF) as usize;
                    if !need(5 + 4 * n) { break; }
                    self.vertex_cache.forget();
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
                    self.touch(base, 4 * n, false, ram);
                    self.vertex_cache.forget();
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
                        self.touch(addr, size, false, ram);
                        let list = ram[addr..addr + size].to_vec();
                        // (RAM may have changed since the last list; it can't during one)
                        self.vertex_cache.forget();
                        self.in_list = true;
                        self.parse(&list, ram, depth + 1);
                        self.in_list = depth > 0;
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
            self.finish();
            c.finish(ram);
            if self.keep_capture { self.captured = Some(c); } else { c.save(); }
        } else if self.capture_wanted {
            self.capture_wanted = false;
            self.finish();
            self.capture = Some(capture::FrameDump::start(self, ram));
        }
    }

    fn draw(&mut self, prim: u32, vat: usize, data: &[u8], size: usize, ram: &[u8]) {
        let t = std::time::Instant::now();
        let mut verts: Vec<vertex::OutVertex>;
        loop {
            let busy = self.bg.as_ref().map_or(&[][..], |bg| &bg.ranges[..]);
            let l = Loader { cp: &self.cp_regs, xf: &self.xf, ram, vat, busy, hit: Default::default() };
            let plan = self.vertex_cache.plan(vat, || vertex::Plan::new(&self.cp_regs, &self.xf, &self.bp_regs, vat));
            let make = |d: &[u8]| plan.transform(&self.xf, &plan.decode(&l, d));
            let vertices = data.chunks_exact(size.max(1));
            verts = if self.in_list && vertex::Cache::takes(size) {
                let cache = &mut self.vertex_cache;
                vertices.map(|d| cache.get(d, vat, || make(d))).collect()
            } else {
                vertices.map(make).collect()
            };
            let hit = l.hit.get();
            self.vertex_cache.put_plan(vat, plan);
            if !hit { break; }
            self.vertex_cache.forget();
            // (an array in RAM a copy is still writing: wait, and read it again)
            self.finish();
        }
        self.stats.vertices += t.elapsed();
        if size == 0 { return; }
        let start = std::time::Instant::now();
        let state = RasterState { bp: self.bp_regs, tev_regs: self.tev_regs, konst: self.konst, vp_width: f32::from_bits(self.xf[0x101A]) };
        let mut tex_time = std::time::Duration::ZERO;
        if std::mem::take(&mut self.new_batch) || self.queue.last().is_none_or(|b| *b.state != state) {
            // (textures as they are now: TMEM loads after this don't have to draw the queue)
            let t = std::time::Instant::now();
            let mut seen = std::mem::take(&mut self.seen);
            let (tex, live) = self.textures_for(&state.bp, ram, &mut seen);
            self.seen = seen;
            self.queue_reads_tmem |= live;
            tex_time = t.elapsed();
            self.stats.textures += tex_time;
            self.queue.push(Batch { state: Box::new(state), tris: Vec::new(), tex });
        }
        let batch = self.queue.last_mut().unwrap();
        let first = batch.tris.len();
        let mut unused = 0;
        let mut ctx = raster::Ctx {
            bp: &self.bp_regs, xf: &self.xf, efb: None, queue: Some(&mut batch.tris), band: (0, 0), vp_width: 0.0,
            ram, tmem: &self.tmem, tev_regs: &self.tev_regs, konst: &self.konst, pixels: &mut unused, tex: [None; 8], tev: None, units: None,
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
        self.stats.setup += start.elapsed() - tex_time;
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
        self.seen.clear();
        // (small jobs aren't worth the threads)
        let small = self.queued_area < 20_000.0;
        self.queued_area = 0.0;
        let live = std::mem::take(&mut self.queue_reads_tmem);
        let threads = if small { 1 } else { self.threads.clamp(1, 64) };
        if self.in_background() {
            // (one thread's worth of host is the CPU's)
            let threads = if small { 1 } else { (threads - 1).max(1) };
            let tmem = live.then(|| self.tmem.clone());
            let to = self.target(ram);
            let bg = self.bg();
            bg.submit(background::Job::Draw(background::Draw { batches, threads, tmem }), to);
            bg.assign_queued();
            return;
        }
        self.finish();
        let d = background::Draw { batches, threads, tmem: None };
        let mut stats = DrawStats::default();
        self.pixels += rasterize(&mut self.efb, &mut self.pool, &d, ram, &self.tmem, &mut stats);
        self.stats.add(&stats);
        self.draw_time += start.elapsed();
        if let Some(bg) = self.bg.as_mut() { bg.assign_queued(); bg.clean(); }
    }

    /// Does drawing go to the background now? (not with the tools that look at each step)
    fn in_background(&self) -> bool {
        self.background && self.tex_cache_on && !self.immediate && self.copy_shots.is_none() && self.watch.is_none() && self.capture.is_none() && !self.capture_wanted
    }

    fn bg(&mut self) -> &mut background::Background {
        let fence = &self.fence;
        self.bg.get_or_insert_with(|| background::Background::new(fence.clone()))
    }

    fn target(&mut self, ram: &[u8]) -> background::Target {
        background::Target { efb: &mut *self.efb, ram: ram.as_ptr() as *mut u8, ram_len: ram.len() }
    }

    /// Wait for the background drawing to be done (before the EFB is used here)
    pub fn finish(&mut self) {
        if let Some(bg) = self.bg.as_mut() { let j = bg.submitted; bg.wait(j); }
        self.collect();
    }

    /// Time spent waiting for the background drawing, in all
    pub fn waited(&self) -> std::time::Duration { self.bg.as_ref().map_or(Default::default(), |bg| bg.waited) }

    /// What the background has counted since
    pub fn collect(&mut self) {
        if let Some(bg) = self.bg.as_mut() {
            bg.clean();
            if bg.ranges.is_empty() { self.later.clear(); }
            let (pixels, stats) = bg.results();
            self.pixels += pixels;
            self.draw_time += stats.raster;
            self.stats.add(&stats);
        }
    }

    /// `n` bytes of RAM at `a` are about to be read or written on the CPU's side: wait for
    /// the drawing that still writes them (or, before a write, reads them)
    pub fn touch(&mut self, a: usize, n: usize, write: bool, ram: &[u8]) {
        let job = |g: &Self| g.bg.as_ref().and_then(|bg| bg.ranges.iter().filter(|r| r.blocks(a, a + n, write)).map(|r| r.job).max());
        let Some(mut j) = job(self) else { return };
        if j == background::QUEUED {
            self.flush(ram);
            match job(self) { Some(k) => j = k, None => return }
        }
        self.bg.as_mut().unwrap().wait(j);
    }

    /// Make the output picture in the background, when drawing there is behind (`show` brings
    /// it). False: nothing left to draw, the picture can be made here and now.
    pub fn picture(&mut self, vi: &super::vi::Vi, ram: &[u8], w: usize, h: usize) -> bool {
        if !self.in_background() { self.finish(); }
        let to = self.target(ram);
        let Some(bg) = self.bg.as_mut() else { return false };
        if bg.shared.done() == bg.submitted {
            if let Some(b) = bg.pictures(0, Default::default()).pop() { self.spare = b; }
            return false;
        }
        let mut buf = std::mem::take(&mut self.spare);
        buf.resize(w * h * 4, 0);
        let job = bg.submit(background::Job::Picture(background::Picture { vi: vi.clone(), buf, w, h }), to);
        for (a, n) in vi.picture_ram() { bg.add(a, (a + n).min(ram.len()), job, true); }
        true
    }

    /// The newest finished background picture into `frame` (it stays as it was if there's none)
    pub fn show(&mut self, frame: &mut Vec<u8>) {
        let Some(bg) = self.bg.as_mut() else { return };
        // (all but done: the last one is worth a moment)
        let close = bg.submitted - bg.shared.done() <= 2;
        let patience = std::time::Duration::from_micros(if close { 1000 } else { 0 });
        if let Some(mut b) = bg.pictures(bg.submitted, patience).pop() {
            std::mem::swap(frame, &mut b);
            self.spare = b;
        }
    }

    /// A field ended
    pub fn end_field(&mut self) {
        // (the drawing thread has its own threads; a few here for the output picture)
        if self.background && self.pool.is_none() && self.threads >= 4 { self.pool = Some(pool::Pool::new(3)); }
        if let Some(bg) = self.bg.as_mut() { bg.field(); }
        self.collect();
    }

    /// The texture maps a state samples, decoded (from the cache when their bytes haven't
    /// changed), and whether any is left to be read from TMEM texel by texel (TMEM-preloaded
    /// ones, or all with the cache off).
    fn textures_for(&mut self, bp: &[u32; 0x100], ram: &[u8], seen: &mut std::collections::HashMap<TexKey, std::sync::Arc<Tex>>) -> ([Option<std::sync::Arc<Tex>>; 8], bool) {
        let mut used = [false; 8];
        let genmode = bp[0];
        for st in 0..=(genmode >> 10 & 0xF) as usize {
            let order = bp[0x28 + st / 2] >> if st & 1 != 0 { 12 } else { 0 };
            if order >> 6 & 1 != 0 { used[(order & 7) as usize] = true; }
        }
        for i in 0..(genmode >> 16 & 7) as usize { used[(bp[0x27] >> (6 * i) & 7) as usize] = true; }
        let mut out: [Option<std::sync::Arc<Tex>>; 8] = Default::default();
        let mut live = false;
        for map in 0..8 {
            if !used[map] { continue; }
            if !self.tex_cache_on { live = true; continue; }
            let b = raster::unit_base(map);
            let make = |tmem| texture::Unit {
                mode0: bp[b], mode1: bp[b + 4], image0: bp[b + 8], image1: bp[b + 0xC], image2: bp[b + 0x10], image3: bp[b + 0x14],
                tlut: bp[b + 0x18], ram, tmem, decoded: None,
            };
            let unit = make(no_tmem());
            if unit.image1 >> 21 & 1 != 0 { live = true; continue; }
            let n = unit.levels().min(11);
            // (only what decoding reads: a RAM texture's TMEM regions and a palette for non-CI
            // formats don't change its texels, and games set them differently for the same image)
            let ci = matches!(unit.image0 >> 20 & 0xF, 8 | 9 | 0xA);
            let key = TexKey { regs: [unit.image0, unit.image1 & 1 << 21, 0, unit.image3, if ci { unit.tlut } else { 0 }], levels: n };
            if let Some(d) = seen.get(&key) { out[map] = Some(d.clone()); continue; }
            // a copy still to be made there: the job that draws decodes it (a palette is TMEM's,
            // which may change before then: wait for those)
            let later = self.in_background() && !ci;
            if let Some(bg) = self.bg.as_mut().filter(|bg| !bg.ranges.is_empty()) {
                let lo = ((unit.image3 & 0xFF_FFFF) << 5) as usize & 0x01FF_FFFF;
                let hi = lo + unit.source_len(n);
                if let Some(job) = bg.ranges.iter().filter(|r| r.blocks(lo, hi, false)).map(|r| r.job).max() {
                    if later {
                        // (the same copy's texture again: decoded once)
                        let t = match self.later.get(&key) {
                            Some((j, t)) if *j == job => t.clone(),
                            _ => std::sync::Arc::new(Tex { decoded: Default::default(), later: Some(([unit.mode0, unit.mode1, unit.image0, unit.image3], n)) }),
                        };
                        self.later.insert(key, (job, t.clone()));
                        bg.add(lo, hi, background::QUEUED, true);
                        seen.insert(key, t.clone());
                        out[map] = Some(t);
                        continue;
                    }
                    bg.wait(job);
                }
            }
            let unit = make(&self.tmem);
            let hash = unit.source_hash(n);
            let d = match self.tex_cache.get(&key) {
                Some((h, d)) if *h == hash => d.clone(),
                _ => {
                    let d = unit.decode(n);
                    let texels: usize = d.levels.iter().map(|l| l.2.len()).sum();
                    self.stats.decodes += 1;
                    self.stats.decoded_texels += texels as u64;
                    // (a bound on the memory: start over past 32M texels)
                    let d = std::sync::Arc::new(Tex::now(d));
                    if self.tex_cache_texels + texels > 32 << 20 { self.tex_cache.clear(); self.tex_cache_texels = 0; }
                    self.tex_cache_texels += texels;
                    if let Some((_, old)) = self.tex_cache.insert(key, (hash, d.clone())) {
                        self.tex_cache_texels -= old.decoded.get().unwrap().levels.iter().map(|l| l.2.len()).sum::<usize>();
                    }
                    d
                }
            };
            seen.insert(key, d.clone());
            out[map] = Some(d);
        }
        (out, live)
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
        // (vertices are made with the texture scales; a copy may write their arrays)
        if matches!(reg, 0x30..=0x3F | 0x52) { self.vertex_cache.forget(); }
        // (what's queued is drawn before the EFB is read, TMEM changes, the texture cache
        // is invalidated (RAM textures may change next), or the CPU is told drawing is done)
        // (TMEM loads and texture invalidates only matter to queued batches that read TMEM
        // as they draw: the others got their textures when queued)
        if matches!(reg, 0x45 | 0x47 | 0x48 | 0x52) || (matches!(reg, 0x63 | 0x65 | 0x66) && self.queue_reads_tmem) { self.flush(ram); }
        if matches!(reg, 0x52 | 0x63 | 0x65 | 0x66) { self.seen.clear(); self.new_batch = true; }
        match reg {
            0x52 => self.efb_copy(ram),
            0x63 => {
                // texture preload into TMEM
                let src = ((self.bp_regs[0x60] & 0xFF_FFFF) << 5) as usize & 0x01FF_FFFF;
                let mut even = ((self.bp_regs[0x61] & 0xFF_FFFF) << 5) as usize;
                let mut odd = ((self.bp_regs[0x62] & 0xFF_FFFF) << 5) as usize;
                let count = (val & 0x7FFF) as usize;
                self.touch(src, count * 64, false, ram);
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
                self.touch(src, n, false, ram);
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
        let start = std::time::Instant::now();
        let bp = &self.bp_regs;
        let (xy, wh) = (bp[0x49], bp[0x4A]);
        let (l, t) = ((xy & 0x3FF) as usize, (xy >> 10 & 0x3FF) as usize);
        let r = (l + (wh & 0x3FF) as usize + 1).min(efb::EFB_W);
        let b = (t + (wh >> 10 & 0x3FF) as usize + 1).min(efb::EFB_H);
        if l >= efb::EFB_W || t >= efb::EFB_H || r <= l || b <= t { return; }
        let trig = bp[0x52];
        let copied = ((r - l) * (b - t)) as f64;
        let copy = background::Copy { bp: Box::new(*bp), rect: (l, t, r, b) };
        let to_ram = bp[0x4D] & 0x3FF != 0;
        if to_ram {
            if trig >> 14 & 1 != 0 { self.xfb_copies += 1; self.xfb_copied = true; } else { self.texture_copies += 1; }
        }
        let range = to_ram.then(|| efb::copy_range(&self.bp_regs, (l, t, r, b), ram.len()));
        if self.in_background() {
            let to = self.target(ram);
            let bg = self.bg();
            let job = bg.submit(background::Job::Copy(copy), to);
            if let Some((lo, hi)) = range { bg.add(lo, hi, job, false); }
        } else {
            self.finish();
            let pool = if self.threads > 1 { self.pool.as_ref() } else { None };
            copy.run(&mut self.efb, ram, pool);
            self.stats.copies += start.elapsed();
        }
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
