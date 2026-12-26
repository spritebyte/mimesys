//! Nintendo GameCube. The Gekko (common::cpu::gekko) on Flipper's buses (hw), booted
//! without the IPL (boot), from ISO / GCM, CISO, GCZ, WIA or RVZ images (disc).
//!
//! The memory map and devices (PI, VI, DI, EXI, SI, the DSP / ARAM / AI interfaces), the
//! HLE boot, and the GPU (gpu/: Dolphin's software renderer ported). The picture is the
//! VI's external framebuffer, which the game fills with EFB copies.

pub mod ai;
pub mod boot;
pub mod di;
pub mod disc;
pub mod dsp;
pub mod dtk;
pub mod exi;
pub mod gpu;
pub mod hw;
pub mod idle;
pub mod spin;
pub mod memcard;
pub mod si;
pub mod vi;

#[cfg(test)]
mod tests;

use crate::common::cpu::gekko::jit::Jit;
use crate::common::cpu::gekko::Gekko;
use crate::common::input as pad;
use crate::common::system::{DisplayInfo, System};
use hw::Hw;
use si::*;

pub const OUT_W: usize = 640;
pub const OUT_H: usize = 576;
/// The IPL ROM's size (the optional BIOS: fonts, and later the real boot)
pub const IPL_SIZE: usize = 2 << 20;
/// which delivery this is (printed at load, so a log says which build made it)
pub const CORE_REV: &str = "gamecube_036";
/// the most the CPU runs before the devices catch up
/// Frames without a new picture (after the first) before the state is saved: 10 s
const STUCK_FRAMES: u64 = 600;
/// Watch lines written to the log
const WATCH_LOGS: u64 = 5000;
/// CPU faults written to the log (each with its call chain)
const FAULT_LOGS: u64 = 8;
const SLICE: u64 = 4_000;

/// What the frontend's file is
pub enum Media {
    /// "MCDP" + the path of a disc image
    Disc(String),
    /// a DOL or ELF
    Executable(Vec<u8>),
}

pub fn is_executable(data: &[u8]) -> bool {
    if data.starts_with(b"\x7FELF") { return data.len() > 0x13 && data[4] == 1 && data[5] == 2 && data[0x12..0x14] == [0, 0x14]; }
    // a DOL: 0x100 header, an entry point in 80000000-817FFFFF, a text section there too
    if data.len() < 0x100 { return false; }
    let be = |o: usize| u32::from_be_bytes(data[o..o + 4].try_into().unwrap());
    let entry = be(0xE0);
    let text0 = (be(0x00), be(0x48), be(0x90));
    (0x8000_0000..0x8180_0000).contains(&entry) && text0.0 >= 0x100 && (0x8000_0000..0x8180_0000).contains(&text0.1)
        && text0.2 > 0 && (text0.0 as usize + text0.2 as usize) <= data.len()
}

/// The IPL from the BIOS blob: the raw 2 MB dump, or nothing
fn ipl_from_blob(blob: &[u8]) -> Option<Vec<u8>> {
    if blob.len() == IPL_SIZE { Some(descramble_ipl(blob)) } else { None }
}

/// The IPL's boot code (100..1AFF00) is scrambled with a bit stream; the fonts after it
/// aren't. As Dolphin's EXI_DeviceIPL Descrambler.
pub fn descramble_ipl(rom: &[u8]) -> Vec<u8> {
    let mut out = rom.to_vec();
    let (mut acc, mut nacc, mut t, mut u, mut v) = (0u8, 0u8, 0x2953u16, 0xD9C2u16, 0x3FF1u16);
    let mut x = 1u8;
    let data = &mut out[0x100..0x1A_FF00];
    let mut it = 0usize;
    while it < data.len() {
        let t0 = t & 1;
        let t1 = (t >> 1) & 1;
        let u0 = u & 1;
        let u1 = (u >> 1) & 1;
        let v0 = v & 1;
        x ^= (t1 ^ v0) as u8;
        x ^= (u0 | u1) as u8;
        x ^= ((t0 ^ u1 ^ v0) & (t0 ^ u0)) as u8;
        if t0 == u0 {
            v >>= 1;
            if v0 != 0 { v ^= 0xB3D0; }
        }
        if t0 == 0 {
            u >>= 1;
            if u0 != 0 { u ^= 0xFB10; }
        }
        t >>= 1;
        if t0 != 0 { t ^= 0xA740; }
        nacc += 1;
        acc = acc.wrapping_mul(2).wrapping_add(x);
        if nacc == 8 {
            data[it] ^= acc;
            it += 1;
            nacc = 0;
        }
    }
    out
}

pub struct GcSystem {
    pub cpu: Gekko,
    pub hw: Hw,
    media_name: String,
    frame: Vec<u8>,
    current_frame: i64,
    ext: u32,
    sticks: [Option<[u8; 4]>; 4],
    booted: Result<u32, String>,
    save_path: String,
    /// the debug option: a report every 300 frames
    debug: bool,
    /// host time running frames, and at the last report (for the speed part of the report)
    host_time: std::time::Duration,
    /// idle loops found, and the CPU time skipped in them
    idle: idle::IdleCache,
    pub idle_cycles: u64,
    /// longer waits (loops that call functions)
    spin: spin::Spin,
    last_idle: (u64, u64),
    halt_logged: bool,
    /// CPU faults logged so far (the first FAULT_LOGS)
    faults_logged: u64,
    watch_logged: u64,
    watch_from: i64,
    watch_save: bool,
    /// watchchain=1: each logged watch hit also gets the call chain
    watch_chain: bool,
    /// gpulog=1: PE / breakpoint events to the log as they happen, from watch_from
    gpu_log: bool,
    /// (XFB copies, the frame they last changed), and whether "no new picture" was logged
    last_picture: (u64, u64),
    stuck_logged: bool,
    last_pixels: u64,
    /// idle loops skipped (MIMESYS_GC idle=0 turns it off)
    pub idle_skip: bool,
    /// the CPU recompiler (MIMESYS_GC jit=0: the interpreter alone), and its counts at the
    /// last report (blocks translated, microseconds translating)
    pub jit: Box<Jit>,
    pub jit_on: bool,
    last_jit: (u64, u64),
    /// the drawing counts at the last report
    last_draw: gpu::DrawStats,
    /// host time making the output picture; it and the DSP's at the last report
    video_time: std::time::Duration,
    last_parts: (std::time::Duration, std::time::Duration),
    last_waited: std::time::Duration,
    /// the JIT's run counts at the last report: from the run loop, quick ones, interpreted
    last_runs: [u64; 3],
    /// "save the next frame": asked for, and the option's last value
    pub dump_next: bool,
    dump_armed: bool,
    last_report: (i64, std::time::Duration, std::time::Duration),
}

impl GcSystem {
    /// `blob`: "MCDP" + a disc image's path, or a DOL / ELF; `bios`: the IPL (optional)
    pub fn from_rom(blob: &[u8], filename: &str, bios: &[u8]) -> Result<Self, String> {
        let media = match blob.strip_prefix(crate::segacd::PATH_MAGIC.as_slice()) {
            Some(p) => Media::Disc(String::from_utf8_lossy(p).to_string()),
            None if is_executable(blob) => Media::Executable(blob.to_vec()),
            None => return Err("not a GameCube disc image or executable".into()),
        };
        crate::dlog!("GC: core {CORE_REV}");
        let ipl = ipl_from_blob(bios);
        if ipl.is_some() { crate::dlog!("GC: IPL ROM loaded (fonts)"); }
        let (disc, name) = match &media {
            Media::Disc(path) => {
                let d = disc::open(std::path::Path::new(path))?;
                let name = std::path::Path::new(path).file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
                (Some(d), name)
            }
            Media::Executable(_) => (None, filename.rsplit(['/', '\\']).next().unwrap_or(filename).to_string()),
        };
        let mut s = GcSystem {
            cpu: Gekko::new(),
            hw: Hw::new(disc, ipl),
            media_name: name,
            frame: vec![0; OUT_W * OUT_H * 4],
            current_frame: 0,
            ext: 0,
            sticks: [None; 4],
            booted: Err(String::new()),
            save_path: String::new(),
            debug: false,
            host_time: Default::default(), idle: Default::default(), idle_cycles: 0, spin: Default::default(), last_idle: (0, 0), halt_logged: false, faults_logged: 0, watch_logged: 0, watch_from: 0, watch_save: false, watch_chain: false, gpu_log: false, last_picture: (0, 0), stuck_logged: false, last_pixels: 0, idle_skip: true, dump_next: false, dump_armed: false,
            jit: Box::new(Jit::new()), jit_on: cfg!(any(target_arch = "x86_64", target_arch = "aarch64")), last_jit: (0, 0), last_draw: Default::default(), video_time: Default::default(), last_parts: Default::default(), last_waited: Default::default(), last_runs: [0; 3],
            last_report: (0, Default::default(), Default::default()),
        };
        // (drawing in the background needs a few threads to be worth it; tests ask for it)
        s.hw.gpu.background = !cfg!(test) && s.hw.gpu.threads >= 4;
        if let Ok(v) = std::env::var("MIMESYS_GC") { s.apply_settings(&v); }
        s.boot(&media);
        if let Err(e) = &s.booted { return Err(format!("GameCube boot failed: {e}")); }
        Ok(s)
    }

    fn boot(&mut self, media: &Media) {
        self.booted = match media {
            Media::Disc(_) => boot::boot_disc(&mut self.cpu, &mut self.hw),
            Media::Executable(d) => boot::boot_executable(&mut self.cpu, &mut self.hw, d),
        };
        if let Ok(entry) = self.booted {
            self.cpu.pc = entry;
            self.hw.update(self.cpu.cycles);
        }
    }

    /// Run until the VI finishes a field
    pub fn run_field(&mut self) {
        self.hw.vi.field_done = false;
        let limit = self.cpu.cycles + hw::CPU_CLOCK / 25;
        while !self.hw.vi.field_done && self.cpu.cycles < limit {
            let stop = self.hw.next_event.min(self.cpu.cycles + SLICE).min(self.cpu.cycles.saturating_add(self.cpu.cycles_to_decrementer().max(1)));
            // (still in a wait proven to repeat: on to the next event)
            if self.idle_skip && self.spin.still(&self.cpu, &mut self.hw) { self.skip_spin(); }
            while self.cpu.cycles < stop {
                // (`from`: the last instruction run, a block's branch)
                let from = if self.jit_on {
                    self.jit.run(&mut self.cpu, &mut self.hw, stop)
                } else {
                    self.hw.now = self.cpu.cycles;
                    let from = self.cpu.pc;
                    self.cpu.step(&mut self.hw);
                    if !self.hw.watch_hits.is_empty() { self.log_watch(Some(from)); }
                    from
                };
                // (an idle loop waits for the next event: skip there)
                if self.idle_skip && self.cpu.pc < from && self.idle.check(&self.hw, self.cpu.pc, from, &self.cpu.gpr) {
                    self.idle_cycles += stop - self.cpu.cycles;
                    self.cpu.cycles = stop;
                    if !self.halt_logged && idle::is_halt(&self.hw, self.cpu.pc) { self.log_halt(); }
                }
            }
            // (the slice is over, the next event may not be here yet)
            if self.idle_skip && self.hw.watch.is_empty() {
                let event = self.next_event();
                if self.spin.look(&mut self.cpu, &mut self.hw, event) { self.skip_spin(); }
            }
            self.hw.update(self.cpu.cycles);
            if !self.hw.watch_hits.is_empty() { self.log_watch(None); }
            if self.cpu.faults != self.faults_logged && self.faults_logged < FAULT_LOGS { self.log_fault(); }
        }
        let (w, h) = (OUT_W, OUT_H);
        // (while drawing is still behind, the picture is made there, and shown when it's done)
        let Hw { gpu, vi, ram, .. } = &mut self.hw;
        if gpu.picture(vi, ram, w, h) { self.hw.take_marks(); return; }
        let t = std::time::Instant::now();
        self.hw.vi.render(&self.hw.ram, &mut self.frame, w, h, self.hw.gpu.pool());
        self.video_time += t.elapsed();
    }

    /// Where optimised blocks most often go back to the run loop: address, instruction, share
    fn jit_exits(&mut self) -> Option<String> {
        let mut v: Vec<(u32, u32)> = std::mem::take(&mut self.jit.exits).into_iter().collect();
        let all: u32 = v.iter().map(|x| x.1).sum();
        if all < 50 { return None; }
        v.sort_unstable_by_key(|x| (std::cmp::Reverse(x.1), x.0));
        let top: Vec<String> = v.iter().take(10).map(|&(a, n)| format!("{a:08X} {:08X} {:.0}%", self.hw.ram32(a), n as f64 * 100.0 / all as f64)).collect();
        Some(format!("GC: blocks not linked on, by their last instruction: {} | long waits: {} skips, {} looks", top.join(", "), std::mem::take(&mut self.spin.skips), std::mem::take(&mut self.spin.probes)))
    }

    /// When something outside the CPU may next act: a device, or the decrementer
    fn next_event(&self) -> u64 {
        self.hw.next_event.min(self.cpu.cycles.saturating_add(self.cpu.cycles_to_decrementer().max(1)))
    }

    /// The CPU is in a wait that repeats (`spin`): on to the next event
    fn skip_spin(&mut self) {
        let event = self.next_event();
        if event <= self.cpu.cycles { return; }
        self.idle_cycles += event - self.cpu.cycles;
        self.cpu.cycles = event;
        self.spin.skipped_to(event);
    }

    /// Speed features off or on, for tracking down a problem: "threads=1,texcache=0,
    /// defer=0,idle=0,jit=0" (the MIMESYS_GC environment variable)
    pub fn apply_settings(&mut self, v: &str) {
        for kv in v.split(',') {
            let (k, val) = kv.split_once('=').unwrap_or((kv, ""));
            let on = !matches!(val.trim(), "0" | "off" | "false");
            match k.trim() {
                "threads" => if let Ok(n) = val.trim().parse::<usize>() { self.hw.gpu.threads = n.clamp(1, 64) },
                "texcache" => self.hw.gpu.tex_cache_on = on,
                "defer" => self.hw.gpu.immediate = !on,
                "idle" => self.idle_skip = on,
                "jit" => self.jit_on = on,
                "background" => self.hw.gpu.background = on,
                // watch=80CEF200+80/80CCBCE0+30: log writes there (hex address + bytes,
                // 4 if left out). The JIT's stores go straight to RAM, so this turns it off.
                "watch" => {
                    for r in val.split('/') {
                        let (a, n) = r.trim().split_once('+').unwrap_or((r.trim(), "4"));
                        if let (Ok(a), Ok(n)) = (u32::from_str_radix(a, 16), u32::from_str_radix(n, 16)) {
                            // (the locked cache by its own address, RAM by its physical one)
                            let lo = if a >> 28 == 0xE { hw::LC_WATCH | (a & (hw::LOCKED_CACHE_SIZE as u32 - 1)) } else { a & 0x01FF_FFFF };
                            self.hw.watch.push((lo, lo + n.max(1)));
                        }
                    }
                    if !self.hw.watch.is_empty() { self.jit_on = false; }
                }
                // watchfrom=830: log watched writes only from that frame on
                "watchfrom" => if let Ok(f) = val.trim().parse::<i64>() { self.watch_from = f },
                // watchsave=1: at the first logged watch hit, also log the call chain and
                // save the CPU state and RAM (gc_watch_N.bin), as the write happens
                "watchsave" => self.watch_save = on,
                // watchchain=1: the call chain with every logged watch hit
                "watchchain" => self.watch_chain = on,
                // gpulog=1: every draw done / token / finish / breakpoint event, as it
                // happens, from the watchfrom frame (to line up with the watch lines)
                "gpulog" => { self.gpu_log = on; self.hw.gpu.live_log = on && self.current_frame >= self.watch_from; }
                _ => {}
            }
        }
    }

    fn settings_line(&self) -> String {
        let g = &self.hw.gpu;
        let on = |b: bool| if b { "on" } else { "off" };
        format!("drawing on {} threads, texture cache {}, deferred drawing {}, idle skipping {}, CPU JIT {}, drawing in the background {}", g.threads,
            on(g.tex_cache_on), on(!g.immediate), on(self.idle_skip), on(self.jit_on), on(g.background))
    }

    /// The SDK's PPCHalt: the game stopped for good (after OSPanic / OSFatal, often a
    /// disc error screen)
    fn log_halt(&mut self) {
        self.halt_logged = true;
        let lr = self.cpu.spr[crate::common::cpu::gekko::SPR_LR];
        crate::dlog!("GC: the game halted (PPCHalt at {:08X}, called from {:08X}) at frame {} | last DI commands: {}",
            self.cpu.pc, lr, self.current_frame, self.hw.di.recent_lines().join(", "));
        let g: Vec<String> = (3..11).map(|r| format!("r{r}={:08X}", self.cpu.gpr[r])).collect();
        crate::dlog!("GC:   {} | last registers: {}", g.join(" "), self.hw.mmio_trace_lines().join(", "));
        let chain: Vec<String> = self.call_chain().iter().map(|a| format!("{a:08X}")).collect();
        crate::dlog!("GC:   called through (newest first): {}", chain.join(" <- "));
        self.save_state("gc_halt");
    }

    /// The game showed pictures, then none for STUCK_FRAMES: where it is, its threads, and
    /// the state (once)
    fn log_stuck(&mut self) {
        self.stuck_logged = true;
        let chain: Vec<String> = self.call_chain().iter().map(|a| format!("{a:08X}")).collect();
        crate::dlog!("GC: no new picture since frame {} ({} XFB copies then; {} now) | pc {:08X}, called through (newest first): {} | {}",
            self.last_picture.1, self.last_picture.0, self.hw.gpu.xfb_copies, self.cpu.pc, chain.join(" <- "), self.hw.gpu.cp_line());
        for t in self.os_threads() { crate::dlog!("GC:   {t}"); }
        crate::dlog!("GC:   last GPU events (time now {}):", self.hw.now);
        for (t, e) in self.hw.gpu.pe_events.iter() { crate::dlog!("GC:     @{t} {e}"); }
        self.save_state("gc_stuck");
    }

    /// The SDK's threads (OSThread, from the active list at 800000DC): address, state,
    /// priority, the queue a waiting one is on, and where each would go on from (its saved
    /// SRR0 and call chain). The running one's saved context is old.
    pub fn os_threads(&self) -> Vec<String> {
        let in_ram = |a: u32| (0x8000_0000..0x8180_0000).contains(&a);
        let current = self.hw.ram32(0x8000_00E4);
        let mut out = Vec::new();
        let mut t = self.hw.ram32(0x8000_00DC);
        while in_ram(t) && out.len() < 32 {
            let state = match self.hw.ram32(t + 0x2C8) >> 16 {
                1 => "ready", 2 => "running", 4 => "waiting", 8 => "ended", _ => "?",
            };
            let chain: Vec<String> = self.chain_from(self.hw.ram32(t + 0x84), self.hw.ram32(t + 4)).iter().take(12).map(|a| format!("{a:08X}")).collect();
            out.push(format!("thread {t:08X}{} {state}, priority {}, queue {:08X} | at {:08X}, called through: {}",
                if t == current { " (current)" } else { "" }, self.hw.ram32(t + 0x2D0), self.hw.ram32(t + 0x2DC),
                self.hw.ram32(t + 0x198), chain.join(" <- ")));
            t = self.hw.ram32(t + 0x2FC);
        }
        out
    }

    /// Writes to the watched ranges, with the instruction (and LR, frame, cycle) for the
    /// CPU's; at most WATCH_LOGS lines
    fn log_watch(&mut self, pc: Option<u32>) {
        for (what, a, n, v) in std::mem::take(&mut self.hw.watch_hits) {
            if self.watch_logged >= WATCH_LOGS || self.current_frame < self.watch_from { continue; }
            self.watch_logged += 1;
            let at = match pc {
                Some(pc) => format!("pc {pc:08X} lr {:08X}", self.cpu.spr[crate::common::cpu::gekko::SPR_LR]),
                None => "a device".to_string(),
            };
            let v = v.map_or(String::new(), |v| format!(" = {v:0w$X}", w = 2 * n as usize));
            if std::mem::take(&mut self.watch_save) {
                let chain: Vec<String> = self.call_chain().iter().map(|a| format!("{a:08X}")).collect();
                crate::dlog!("GC: watch: the first hit's call chain (newest first): {}", chain.join(" <- "));
                self.save_state("gc_watch");
            }
            let a = if a >= hw::LC_WATCH { a } else { a | 0x8000_0000 };
            let chain = if self.watch_chain && pc.is_some() {
                let c: Vec<String> = self.call_chain().iter().take(8).map(|a| format!("{a:08X}")).collect();
                format!(" | called through {}", c.join(" <- "))
            } else { String::new() };
            crate::dlog!("GC: watch: {what} wrote {n} bytes at {a:08X}{v} | {at}, frame {}, cycle {}{chain}{}", self.current_frame,
                self.cpu.cycles, if self.watch_logged == WATCH_LOGS { " (no more watch lines)" } else { "" });
        }
    }

    /// A fault the CPU took (the game's own handler runs next: often a crash screen or a
    /// stop). The first one also saves the state.
    fn log_fault(&mut self) {
        let first = self.faults_logged == 0;
        self.faults_logged = self.cpu.faults.min(FAULT_LOGS);
        let (vector, pc, dar, sp, lr) = self.cpu.last_fault;
        let what = match vector {
            0x300 => format!("a DSI (a data access with no translation) at address {dar:08X}"),
            0x400 => "an ISI (code with no translation)".to_string(),
            0x600 => format!("an alignment exception at address {dar:08X}"),
            _ => "a program exception (an illegal instruction or a trap)".to_string(),
        };
        let chain: Vec<String> = self.chain_from(lr, sp).iter().map(|a| format!("{a:08X}")).collect();
        crate::dlog!("GC: the CPU took {what} at pc {pc:08X}, frame {} ({} so far) | called through (newest first): {}",
            self.current_frame, self.cpu.faults, chain.join(" <- "));
        if first { self.save_state("gc_fault"); }
    }

    /// The CPU state and RAM (`halt_dump`) to `<stem>_N.bin` next to the log
    fn save_state(&mut self, stem: &str) {
        self.hw.finish_drawing();
        let Some(dir) = crate::common::debug_log::dir() else { return };
        let Some(path) = (1..10_000).map(|n| dir.join(format!("{stem}_{n}.bin"))).find(|p| !p.exists()) else { return };
        match std::fs::write(&path, self.halt_dump()) {
            Ok(()) => crate::dlog!("GC:   CPU state and RAM saved to {}", path.display()),
            Err(e) => crate::dlog!("GC:   can't write {}: {e}", path.display()),
        }
    }

    /// The return addresses on the stack: LR, then the LR saved in each frame up the back
    /// chain from r1 (at most 24)
    pub fn call_chain(&self) -> Vec<u32> {
        self.chain_from(self.cpu.spr[crate::common::cpu::gekko::SPR_LR], self.cpu.gpr[1])
    }

    fn chain_from(&self, lr: u32, mut sp: u32) -> Vec<u32> {
        let in_ram = |a: u32| (0x8000_0000..0x8180_0000).contains(&a);
        let mut out = vec![lr];
        for _ in 0..24 {
            if !in_ram(sp) { break; }
            let up = self.hw.ram32(sp);
            if !in_ram(up) || up <= sp { break; }
            out.push(self.hw.ram32(up + 4));
            sp = up;
        }
        out
    }

    /// The halt's CPU state and RAM: "GCHALT01", then deflate of little-endian u32s (pc,
    /// msr, cr, xer, the 32 GPRs, the 1024 SPRs), the 32 FPRs as ps0 / ps1 u64s, and the
    /// 24 MB of RAM
    pub fn halt_dump(&self) -> Vec<u8> {
        let c = &self.cpu;
        let mut b = Vec::with_capacity(0x0180_0000 + 8192);
        for v in [c.pc, c.msr, c.cr, c.xer()].iter().chain(c.gpr.iter()).chain(c.spr.iter()) { b.extend(v.to_le_bytes()); }
        for f in c.fpr.iter() { b.extend(f.ps0.to_le_bytes()); b.extend(f.ps1.to_le_bytes()); }
        b.extend_from_slice(&self.hw.ram[..0x0180_0000]);
        let mut out = b"GCHALT01".to_vec();
        out.extend(miniz_oxide::deflate::compress_to_vec(&b, 3));
        out
    }

    fn report(&mut self) {
        // (from_rom's lines come before the frontend opens the log file)
        if self.current_frame == 1 { crate::dlog!("GC: core {CORE_REV}, {}", self.settings_line()); }
        let (f0, h0, d0) = self.last_report;
        let frames = (self.current_frame - f0).max(1) as f64;
        let ms = (self.host_time - h0).as_secs_f64() * 1000.0 / frames;
        let gpu_ms = (self.hw.gpu.draw_time - d0).as_secs_f64() * 1000.0 / frames;
        let (c0, i0) = self.last_idle;
        let idle = (self.idle_cycles - i0) as f64 * 100.0 / (self.cpu.cycles - c0).max(1) as f64;
        self.last_idle = (self.cpu.cycles, self.idle_cycles);
        let (j0, t0) = self.last_jit;
        let jit = if self.jit_on {
            let runs = [self.jit.runs, self.jit.quick_runs, self.jit.interpreted];
            let old = std::mem::replace(&mut self.last_runs, runs);
            let k = |n: usize| (runs[n] - old[n]) as f64 / frames / 1000.0;
            format!(" | JIT {} blocks (+{}, {} optimised, {:.0} ms translating), a frame: {:.1}K entries, {:.1}K of them quick blocks, {:.1}K interpreted", self.jit.len(), self.jit.compiled - j0, self.jit.optimized,
                (self.jit.compile_us - t0) as f64 / 1000.0, k(0), k(1), k(2))
        } else { String::new() };
        let translating = (self.jit.compile_us - t0) as f64 / 1000.0 / frames;
        self.last_jit = (self.jit.compiled, self.jit.compile_us);
        crate::dlog!("GC: speed {ms:.1} ms a frame ({gpu_ms:.1} ms drawing), {:.0}% of full speed | CPU idle (skipped) {idle:.0}%{jit}", (16.683 / ms.max(0.001) * 100.0).min(9999.0));
        if let Some(l) = self.jit_exits() { crate::dlog!("{l}"); }
        self.last_report = (self.current_frame, self.host_time, self.hw.gpu.draw_time);
        let (d, l) = (self.hw.gpu.stats, std::mem::replace(&mut self.last_draw, self.hw.gpu.stats));
        // where the whole frame's host time goes
        let part = |a: std::time::Duration, b: std::time::Duration| (a - b).as_secs_f64() * 1000.0 / frames;
        let (vertices, copies) = (part(d.vertices, l.vertices), part(d.copies, l.copies));
        let (v0, s0) = std::mem::replace(&mut self.last_parts, (self.video_time, self.hw.dsp_time));
        let (video, sound) = (part(self.video_time, v0), part(self.hw.dsp_time, s0));
        if self.hw.gpu.background {
            // (the frame is the CPU thread's time; rasterizing and copies go on next to it)
            let w = self.hw.gpu.waited();
            let waited = part(w, std::mem::replace(&mut self.last_waited, w));
            let (triangles, raster) = (part(d.setup, l.setup) + part(d.textures, l.textures), part(d.raster, l.raster));
            crate::dlog!("GC: time a frame: in the background: rasterizing {raster:.1} ms, EFB copies {copies:.1} ms, pictures {:.1} ms | with the game: waiting for drawing {waited:.1} ms, vertices {vertices:.1} ms, triangles and textures {triangles:.1} ms, sound DSP {sound:.1} ms, video out {video:.1} ms, translating {translating:.1} ms, game code and the rest {:.1} ms",
                part(d.pictures, l.pictures), ms - waited - vertices - triangles - sound - video - translating);
        } else {
            crate::dlog!("GC: time a frame: drawing {gpu_ms:.1} ms, vertices {vertices:.1} ms, EFB copies {copies:.1} ms, sound DSP {sound:.1} ms, video out {video:.1} ms, translating {translating:.1} ms, game code and the rest {:.1} ms",
                ms - gpu_ms - vertices - copies - sound - video - translating);
        }
        if d.flushes > l.flushes {
            let ms = |a: std::time::Duration, b: std::time::Duration| (a - b).as_secs_f64() * 1000.0 / frames;
            let (busy, all) = (ms(d.busiest, l.busiest), ms(d.all_threads, l.all_threads));
            crate::dlog!("GC: drawing a frame: {:.1} flushes ({:.1} on one thread) | setup {:.1} ms, textures {:.1} ms ({:.1} decoded, {:.0}K texels), rasterizing {:.1} ms (busiest thread {busy:.1} ms, all threads {all:.1} ms)",
                (d.flushes - l.flushes) as f64 / frames, (d.single - l.single) as f64 / frames, ms(d.setup, l.setup), ms(d.textures, l.textures),
                (d.decodes - l.decodes) as f64 / frames, (d.decoded_texels - l.decoded_texels) as f64 / frames / 1000.0, ms(d.raster, l.raster));
        }
        crate::dlog!("GC: frame {} pc {:08X} lr {:08X} msr {:08X} | PI cause {:08X} mask {:08X} | DI cmds {} | GPU prims {} verts {} pixels {} draws {} XFB copies {} texture copies {} | DSP mails {}",
            self.current_frame, self.cpu.pc, self.cpu.spr[crate::common::cpu::gekko::SPR_LR], self.cpu.msr,
            self.hw.pi.cause, self.hw.pi.mask, self.hw.di.commands,
            self.hw.gpu.primitives, self.hw.gpu.vertices, self.hw.gpu.pixels, self.hw.gpu.draw_done,
            self.hw.gpu.xfb_copies, self.hw.gpu.texture_copies, self.hw.dsp.mails_to);
        // (frame 60 always: a game stuck early shows where without the debug option)
        if self.debug || self.current_frame == 60 {
            // where the CPU is: the code around it, the registers, the last register accesses
            let pc = self.cpu.pc;
            if (0x8000_0000..0x8180_0000).contains(&pc) || (0xC000_0000..0xC180_0000).contains(&pc) {
                let code: Vec<String> = (0..8u32).map(|k| format!("{:08X}", self.hw.ram32(pc.wrapping_sub(16).wrapping_add(4 * k)))).collect();
                crate::dlog!("GC:   code at {:08X}: {}", pc.wrapping_sub(16), code.join(" "));
            }
            let g: Vec<String> = (0..32).map(|r| format!("r{r}={:08X}", self.cpu.gpr[r])).collect();
            crate::dlog!("GC:   {}", g.join(" "));
            let d = &self.hw.dsp.core;
            crate::dlog!("GC:   DSP pc {:04X} control {:04X}{} | mail to DSP {:08X} from DSP {:08X} | {} instructions | st {:04X?}",
                d.pc, d.control_reg, if d.control_reg & dsp::core::CR_HALT != 0 { " (halted)" } else { "" },
                d.mailbox[dsp::core::MBOX_CPU], d.mailbox[dsp::core::MBOX_DSP], d.steps, d.r.st);
            crate::dlog!("GC:   last DI commands: {}", self.hw.di.recent_lines().join(", "));
            crate::dlog!("GC:   {}", self.hw.gpu.cp_line());
            crate::dlog!("GC:   ctr {:08X} srr0 {:08X} srr1 {:08X} | last registers: {}", self.cpu.spr[crate::common::cpu::gekko::SPR_CTR],
                self.cpu.spr[crate::common::cpu::gekko::SPR_SRR0], self.cpu.spr[crate::common::cpu::gekko::SPR_SRR1], self.hw.mmio_trace_lines().join(", "));
        }
    }
}

/// A pad from the frontend's buttons: A B X Y Z L R Start and the d-pad; the sticks from
/// set_analog (the d-pad drives the main stick when there are none)
fn gc_pad(p: &pad::Pad, sticks: Option<[u8; 4]>) -> PadState {
    let mut b = 0u16;
    for (on, bit) in [(p.left, PAD_LEFT), (p.right, PAD_RIGHT), (p.up, PAD_UP), (p.down, PAD_DOWN), (p.z, PAD_Z),
                      (p.l, PAD_L), (p.r, PAD_R), (p.a, PAD_A), (p.b, PAD_B), (p.x, PAD_X), (p.y, PAD_Y), (p.start, PAD_START)] {
        if on { b |= bit; }
    }
    // (Y: the frontend's 0 is up, the GameCube's 255)
    let (stick, cstick) = match sticks {
        Some(s) => ((s[0], 255 - s[1]), (s[2], 255 - s[3])),
        None => {
            let x = if p.left { 0x20 } else if p.right { 0xE0 } else { 0x80 };
            let y = if p.down { 0x20 } else if p.up { 0xE0 } else { 0x80 };
            ((x, y), (0x80, 0x80))
        }
    };
    PadState { buttons: b, stick, cstick, triggers: (if p.l { 0xFF } else { 0 }, if p.r { 0xFF } else { 0 }) }
}

impl GcSystem {
    /// A card from a card file: empty, or never formatted (all 00 or FF), gets a fresh 2 MB
    /// card (or one of the file's size) formatted as Dolphin does with this console's SRAM
    fn new_card(&self, data: &[u8]) -> Option<memcard::MemoryCard> {
        let blank = data.is_empty() || (memcard::mbits_of(data.len()).is_some()
            && (data[..5 * memcard::BLOCK].iter().all(|&b| b == 0) || data[..5 * memcard::BLOCK].iter().all(|&b| b == 0xFF)));
        if !blank { return memcard::MemoryCard::new(data.to_vec()); }
        let mbits = memcard::mbits_of(data.len()).unwrap_or(memcard::DEFAULT_MBITS);
        let sram = &self.hw.exi.ipl.sram;
        let id: [u8; 12] = sram[0x18..0x24].try_into().unwrap();
        let bias: [u8; 4] = sram[0x10..0x14].try_into().unwrap();
        let mut c = memcard::MemoryCard::new(memcard::format(mbits, &id, bias, sram[0x16] as u32, self.hw.exi.ipl.rtc() as u64))?;
        c.dirty = true;
        Some(c)
    }
}

impl System for GcSystem {
    fn run_frame(&mut self, input: u32) {
        self.set_input(input);
        let t = std::time::Instant::now();
        if std::mem::take(&mut self.dump_next) {
            crate::dlog!("GC: saving the next frame (from the next XFB copy to the one after)");
            self.hw.gpu.capture_wanted = true;
            // (and the CPU and RAM now: a game that draws nothing never reaches the next copy)
            let chain: Vec<String> = self.call_chain().iter().map(|a| format!("{a:08X}")).collect();
            crate::dlog!("GC: state at frame {}: pc {:08X}, called through (newest first): {} | {}", self.current_frame, self.cpu.pc,
                chain.join(" <- "), self.hw.gpu.cp_line());
            self.save_state("gc_state");
        }
        self.run_field();
        { let Hw { gpu, ram, .. } = &mut self.hw; gpu.flush(ram); gpu.end_field(); gpu.show(&mut self.frame); }
        self.host_time += t.elapsed();
        self.current_frame += 1;
        self.hw.ai.render(self.hw.now);
        self.hw.gpu.live_log = self.gpu_log && self.current_frame >= self.watch_from;
        // (a picture: an XFB copy with something drawn since the last one; Eternal Darkness
        // copied an undrawn frame each frame when its title fell behind the far plane)
        let copies = self.hw.gpu.xfb_copies;
        let pixels = self.hw.gpu.pixels;
        if copies != self.last_picture.0 && pixels != self.last_pixels {
            self.last_picture = (copies, self.current_frame as u64);
            self.last_pixels = pixels;
        } else if copies > 0 && !self.stuck_logged && self.current_frame as u64 - self.last_picture.1 >= STUCK_FRAMES {
            self.log_stuck();
        }
        let every = if self.debug { 300 } else { 1800 };
        // (and every 5 s of host time, so a slow game still reports)
        let slow = (self.host_time - self.last_report.1).as_secs() >= 5;
        if matches!(self.current_frame, 1 | 60 | 300) || self.current_frame % every == 0 || slow { self.report(); }
    }

    fn framebuffer(&self) -> &[u8] { &self.frame }

    fn display_info(&self) -> DisplayInfo {
        let (w, lines, _) = self.hw.vi.picture();
        let w = if w == 0 { 640 } else { w.min(OUT_W) };
        let h = if lines == 0 { 480 } else { (lines * 2).min(OUT_H) };
        DisplayInfo {
            buffer_width: OUT_W as i32, buffer_height: OUT_H as i32,
            visible_x: 0, visible_y: 0, visible_width: w as i32, visible_height: h as i32,
            target_aspect_ratio: 4.0 / 3.0, ..Default::default()
        }
    }

    fn drain_audio(&mut self) -> Vec<f32> {
        self.hw.ai.render(self.hw.now);
        std::mem::take(&mut self.hw.ai.out)
    }

    fn sample_rate(&self) -> u32 { ai::OUT_RATE }

    fn set_input(&mut self, input: u32) {
        let pads = pad::pads(input, self.ext);
        for k in 0..4 { self.hw.si.pads[k] = gc_pad(&pads[k], self.sticks[k]); }
    }

    fn set_extra_input(&mut self, ext: u32) { self.ext = ext; }

    fn set_option(&mut self, key: &str, value: i64) {
        match key {
            "debug_report" => self.debug = value != 0,
            // (ticking it on saves the next frame; it has to be ticked off and on again for another)
            "gc_dump_frame" => {
                let on = value != 0;
                if on && !self.dump_armed { self.dump_next = true; }
                self.dump_armed = on;
            }
            _ => {}
        }
    }

    fn set_analog(&mut self, port: usize, sticks: [u8; 4]) {
        if let Some(s) = self.sticks.get_mut(port) { *s = Some(sticks); }
    }

    fn frame_time_usec(&self) -> i64 {
        // a field: 1 / 59.94 or 1 / 50
        if self.hw.ram32(0xCC) == 1 { 20_000 } else { 16_683 }
    }

    fn save_state(&self) -> Vec<u8> { Vec::new() }
    fn load_state(&mut self, _data: &[u8]) -> Result<(), String> { Err("GameCube save states aren't supported yet".into()) }
    fn load_sram(&mut self, _data: &[u8]) {}
    fn get_sram(&self) -> Option<&[u8]> { None }

    fn reset(&mut self) {
        crate::dlog!("GC: reset isn't supported yet (reload the game)");
    }

    fn memory_card(&self) -> Option<Vec<u8>> { self.memory_card_in(0) }
    fn insert_memory_card(&mut self, data: &[u8], swap: bool) -> bool { self.insert_memory_card_in(0, data, swap) }
    fn memory_card_dirty(&mut self) -> bool { self.memory_card_dirty_in(0) }
    fn memory_card_slots(&self) -> usize { 2 }

    fn memory_card_in(&self, slot: usize) -> Option<Vec<u8>> {
        // (a card going back in after a swap counts as the slot's card)
        let exi = &self.hw.exi;
        match exi.card_due.get(slot)? {
            Some((_, c)) => c.as_ref().map(|c| c.data.clone()),
            None => exi.cards[slot].as_ref().map(|c| c.data.clone()),
        }
    }

    fn insert_memory_card_in(&mut self, slot: usize, data: &[u8], swap: bool) -> bool {
        if slot >= 2 { return false; }
        let card = match self.new_card(data) { Some(c) => c, None => return false };
        let (free, saves) = memcard::summary(&card.data).unwrap_or_default();
        crate::dlog!("GC: memory card {} {}: {} Mbit, {free} blocks free, saves: {saves:?}", ["A", "B"][slot], if swap { "swapped" } else { "put in" }, card.mbits());
        self.hw.exi.now = self.hw.now;
        self.hw.exi.insert_card(slot, Some(card), swap);
        self.hw.sync_irqs();
        self.hw.next_event = self.hw.next_event.min(self.hw.exi.next_due());
        true
    }

    fn remove_memory_card_in(&mut self, slot: usize) -> bool {
        if slot >= 2 { return false; }
        crate::dlog!("GC: memory card {} taken out", ["A", "B"][slot]);
        self.hw.exi.now = self.hw.now;
        self.hw.exi.insert_card(slot, None, false);
        self.hw.sync_irqs();
        self.hw.next_event = self.hw.next_event.min(self.hw.exi.next_due());
        true
    }

    fn memory_card_dirty_in(&mut self, slot: usize) -> bool {
        let exi = &mut self.hw.exi;
        let pending = exi.card_due.get_mut(slot).and_then(|d| d.as_mut()).and_then(|d| d.1.as_mut());
        let card = match pending { Some(c) => Some(c), None => exi.cards.get_mut(slot).and_then(|c| c.as_mut()) };
        card.is_some_and(|c| std::mem::take(&mut c.dirty))
    }

    fn has_battery(&self) -> bool { false }
    fn save_battery_path(&self) -> &str { &self.save_path }
    fn save_filename(&self) -> &str { &self.media_name }
    fn save_state_path(&self) -> &str { &self.save_path }
    fn power_on(&mut self) {}
    fn power_off(&mut self) {}
    fn is_sram_dirty(&self) -> bool { false }
    fn clear_sram_dirty(&mut self) {}
    fn get_current_frame(&self) -> i64 { self.current_frame }
}
