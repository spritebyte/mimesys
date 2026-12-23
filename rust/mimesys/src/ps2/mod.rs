//! Sony PlayStation 2. Plan and status: the project docs `claude/ps2_plan.md` /
//! `claude/ps2_status.md`.
//!
//! Stage 2 (this): the EE (`common/cpu/r5900`) and the IOP (`common/cpu/r3000`, PRId 1F
//! so the BIOS knows which CPU it is) on their buses (`hw.rs`), the EE's DMAC
//! (`dmac.rs`), INTC, timers (`timers.rs`), the SIF, the IOP's DMA (`iop_dma.rs`), INTC
//! and timers, a disc-less CDVD (`cdvd.rs`) and the GS's privileged registers. The screen
//! stays black until the GS draws (stage 3); the BIOS's console output goes to the log.
//!
//! Timing (NTSC): EE 294.912 MHz, bus = EE / 2, IOP = EE / 8; 262 lines of 9370 bus
//! cycles (18 740 EE cycles); VBLANK from line 240. The EE runs in 64-cycle slices, the
//! IOP, DMA and timers catch up after each.

pub mod cdvd;
pub mod dmac;
pub mod ipu;
pub mod gs;
pub mod hw;
pub mod iso;
pub mod memcard;
pub mod iop_dma;
pub mod sio2;
pub mod spu2;
pub mod timers;
pub mod vif;
pub mod mtvu;
pub mod vu;
pub mod deint;
pub mod cheats;
pub mod pool;
pub mod cstat;
mod vu_simd;
mod vu_jit;
#[cfg(test)]
mod tests;

use crate::common::cpu::r3000::R3000;
use crate::common::cpu::r5900::R5900;
use crate::common::input;
use crate::common::system::{DisplayInfo, System};
use hw::{EeView, Hw, IopView, BIOS_SIZE};

static DEBUG: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The debug log (option "ps2_debug"): the consoles' output is always logged; this adds
/// the chips' state every 5 s, first touches of unmodelled registers, and the EE's last
/// instructions before a bad exception.
pub fn debug() -> bool { DEBUG.load(std::sync::atomic::Ordering::Relaxed) }

const STATE_VERSION: u32 = 1;
/// Printed at the top of the debug log so a log says which build made it
const PATCH: &str = "0508";

pub const EE_HZ: u64 = 294_912_000;
const LINES: u32 = 262;
const VBLANK_LINE: u32 = 240;
const EE_PER_LINE: u32 = 18_740;

/// Scan lines in the next field: NTSC interlaced has 525 a frame, so one field of the two
/// gets 263 (`PS2_NTSC_525=0`: always 262, as before 0444). Guitar Hero's movie player
/// counts HBLANKs with Timer 0 wrapping at 525 (ZRET, COMP 20Dh) and demuxes until
/// "now + 43 lines": with 524-line frames its call drifted a line a frame against the
/// timer until the deadline fell past the wrap and the loop never ended
fn field_lines(smode2: u64, field: bool) -> u32 {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let on = *ON.get_or_init(|| std::env::var("PS2_NTSC_525").map_or(true, |v| v.trim() != "0"));
    if on && smode2 & 1 != 0 && field { LINES + 1 } else { LINES }
}
/// `PS2_EE_EXACT_EVENTS=0`: JIT slices that end at a scan line's end / INT0 may run past it
/// by up to a block (before 0418)
fn exact_events() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_EE_EXACT_EVENTS").map(|v| v != "0").unwrap_or(true))
}

const SLICE: u32 = 256;
const SCREEN_W: usize = 640;
const SCREEN_H: usize = 448;

/// A PS2 BIOS dump: 4 MB, named like one (scph*, *ps2*) or holding the ROMDIR ("RESET")
/// table near the start
pub fn is_bios(data: &[u8], file: &str) -> bool {
    let f = file.to_ascii_lowercase();
    data.len() == BIOS_SIZE && (f.starts_with("scph") || f.contains("ps2")
        || data[..0x10000].windows(10).any(|w| w == b"RESET\0\0\0\0\0"))
}

pub struct Ps2System {
    pub ee: R5900,
    pub iop: R3000,
    pub hw: Hw,
    /// EE cycles the IOP is behind (8 a cycle)
    iop_owed: i64,
    /// hblanks since the timers last ran
    pub(crate) frame: Vec<u8>,
    /// the picture's size (from the GS display registers)
    pub(crate) size: (usize, usize),
    current_frame: u64,
    save_filename: String,
    save_path: String,
    /// the frontend's extra buttons (R2, L3, R3, Analog) and Analog's last state
    ext: u32,
    analog_held: [bool; 2],
    /// when INTC's line last went up (EE cycles), for the delivery delay
    int0_since: Option<u64>,
    /// idle-loop checks: the PC last checked and the answer (cleared every line)
    ee_idle: Option<(u32, bool)>,
    iop_idle: Option<(u32, bool)>,
    /// speed report: cycles skipped in idle loops, and where the last report was
    skipped_ee: u64,
    skipped_iop: u64,
    /// host time (ns) spent running the EE, the IOP, and the rest of each slice (DMA,
    /// VIF, VU1, SPU2...), and the frame total; ns at the last report
    host_ns: [u64; 4],
    host_last: [u64; 5],
    /// PS2_TICK_PROFILE=1: host time in `tick` by part (`TICK_PARTS`; host clock ticks)
    /// and at the last report; [TICK_N] counts ticks
    tick_ns: [u64; TICK_N + 1],
    tick_last: [u64; TICK_N + 1],
    gs_flushes_last: u64,
    gs_busy_last: u64,
    /// GS thread waits at the last report (`Gs::thread_wait`)
    gs_thr_last: (u64, u64),
    gs_syncs_last: u64,
    /// GS dispatcher counters at the last report (`gs::draw::DSTAT`)
    gs_disp_last: [u64; 12],
    /// batch end reasons + thread counts at the last report (`gs::draw::FLUSH_WHY`, `BATCH_THREADS`)
    gs_why_last: [u64; 16],
    /// `ipu::IPU_NS` at the last report
    ipu_ns_last: u64,
    /// VU1's thread at the last report: (wait ns, waits), the same by reason, programs by line
    mt_last: (u64, u64),
    mt_why_last: [(u64, u64); 10],
    mt_feed_last: u64,
    mt_calls_last: [u64; 9],
    /// PS2_IOP_PCS=a,b,..: IOP addresses to log when reached; PS2_IOP_PROFILE=1: where the
    /// IOP spends its time (64-byte blocks), printed with each report
    iop_pcs: Vec<u32>,
    /// hits per PS2_IOP_PCS address (each logged only for its first 24 hits; the counts
    /// go in the report)
    iop_pc_hits: std::collections::HashMap<u32, u64>,
    iop_prof: Option<std::collections::HashMap<u32, u64>>,
    /// PS2_EE_PROFILE=1: where the EE is at the end of each slice (64-byte blocks) and its
    /// ra (callers), printed with each report (not idle time)
    ee_prof: Option<(std::collections::HashMap<u32, u64>, std::collections::HashMap<u32, u64>)>,
    /// PS2_IOP_WINDOW=start,stop: what the IOP runs from reaching `start` until it reaches
    /// `stop` (64-byte blocks and stacks, i.e. threads), logged at `stop`
    iop_win: Option<IopWindow>,
    /// debugging: the waiting threads' code went to the log (once, 20 s in)
    code_dumped: bool,
    /// debugging: EE / IOP RAM written to files (once, 30 s in)
    next_ram_dump: u64,
    /// a crash's memory was saved (ee_ram_crash.bin ...: once, at the first frame after
    /// the EE's fatal-exception trace)
    crash_dumped: bool,
    /// debugging: record the next frame's GS commands
    gs_rec_due: bool,
    /// frames (vsyncs) the recording still covers
    gs_rec_left: u32,
    /// debugging (PS2_REC_JUNK=1): the previous frame's GS / VIF1 recordings (GS state,
    /// quadwords, side changes; VIF1 state, events), kept until junk shows in the GS
    rec_prev: Option<((Vec<u8>, Vec<u128>, Vec<(u64, u8)>), Option<(Vec<u8>, Vec<hw::VifEvent>)>)>,
    rec_junk_done: bool,
    /// field-rendered games: weave / blend the two fields (`deint`; the frontend's
    /// "deinterlace" option, PS2_DEINTERLACE)
    deint: deint::Deint,
    deint_mode: u8,
    /// CodeBreaker / AR MAX raw codes and .pnach patches, once a frame (`cheats`)
    cheats: cheats::Cheats,
    /// the EE's JIT (off: PS2_NOJIT=1)
    jit: crate::common::cpu::r5900::jit::Jit,
    jit_on: bool,
    /// the IOP's JIT (off: PS2_IOP_JIT=0, PS2_NOJIT=1, and while IOP debugging is on)
    iop_jit: crate::common::cpu::r3000::jit::IopJit,
    iop_jit_on: bool,
    iop_jit_last: (u64, u64),
    last_report: Option<(std::time::Instant, u64, u64, u64, u64, u64, u64, u64, u64)>,
}

/// How INT0 reaches the EE after INTC_STAT & INTC_MASK go up. Default (patch 0273):
/// 4 EE cycles, as PCSX2 and patch 0269 (Spy Hunter drew right with it; DQ8's vsync wait
/// needs it short). PS2_INT0=128: 128 cycles (0268, KH right); PS2_INT0=read: 128 cycles,
/// but a load of INTC_STAT that sees it brings it at once (0270-0272, when Spy Hunter and
/// KH drew stretched triangles)
pub(crate) fn int0_mode() -> (u64, bool) {
    static M: std::sync::OnceLock<(u64, bool)> = std::sync::OnceLock::new();
    *M.get_or_init(|| match std::env::var("PS2_INT0").as_deref() {
        Ok("read") => (128, true),
        Ok(v) => (v.parse().unwrap_or(4), false),
        Err(_) => (4, false),
    })
}
/// PS2_REC_EVERY=n (frames, at least 10): GS / VIF1 recordings that often
fn rec_every() -> Option<u64> {
    static N: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("PS2_REC_EVERY").ok().and_then(|v| v.parse::<u64>().ok()).map(|n| n.max(10)))
}

/// PS2_TICK_PROFILE=1: time `tick`'s parts (report line `tick parts`)
/// A cheap host clock for the per-slice timing (the TSC on x86-64; read thousands of
/// times a frame), in ticks; `ns_per_tick` converts
pub(crate) mod hclock {
    fn start() -> &'static (std::time::Instant, u64) {
        static S: std::sync::OnceLock<(std::time::Instant, u64)> = std::sync::OnceLock::new();
        S.get_or_init(|| (std::time::Instant::now(), raw()))
    }
    #[cfg(target_arch = "x86_64")]
    fn raw() -> u64 { unsafe { core::arch::x86_64::_rdtsc() } }
    #[cfg(not(target_arch = "x86_64"))]
    fn raw() -> u64 {
        static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
        T0.get_or_init(std::time::Instant::now).elapsed().as_nanos() as u64
    }
    #[inline]
    pub fn ticks() -> u64 { start(); raw() }
    /// Measured since the first tick
    pub fn ns_per_tick() -> f64 {
        let (t0, k0) = *start();
        let dk = raw().wrapping_sub(k0);
        if dk == 0 { 1.0 } else { t0.elapsed().as_nanos() as f64 / dk as f64 }
    }
}

/// PS2_TICK_PROFILE=1: time `tick`'s parts on the host clock (report line `tick parts`);
/// `=sync` also keeps VU1 on the emulation thread (as before 0473, when any value did)
pub(crate) fn tick_profile() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_TICK_PROFILE").is_ok_and(|v| v != "0"))
}

const TICK_N: usize = 11;
const TICK_PARTS: [&str; TICK_N] = ["timers", "DMAC", "IPU", "VIF feed (less VU)", "VIF1 waits", "VU1 thread's GS data", "PATH3 -> GS",
    "SPU2", "IOP DMA / SPU2 DMA", "CDVD / SIO2 / SIF0", "irqs"];

fn int0_delay() -> u64 { int0_mode().0 }

/// A loop of nothing but NOPs and one branch back (BEQ $0, $0 or J) with a NOP delay
/// slot, containing `pc`: only an interrupt gets out of it. `read` gives code words.
fn idle_loop(read: impl Fn(u32) -> Option<u32>, pc: u32) -> bool {
    for k in 0..12 {
        let a = pc.wrapping_add(4 * k);
        let w = match read(a) { Some(w) => w, None => return false };
        if w == 0 { continue; }
        let target = if w >> 16 == 0x1000 {
            a.wrapping_add(4).wrapping_add(((w as i16 as i32) << 2) as u32)
        } else if w >> 26 == 2 {
            (a.wrapping_add(4) & 0xF000_0000) | (w & 0x03FF_FFFF) << 2
        } else {
            return false;
        };
        if read(a.wrapping_add(4)) != Some(0) || target > pc || a - target > 64 { return false; }
        return (target..a).step_by(4).all(|t| read(t) == Some(0));
    }
    false
}

impl Ps2System {
    pub fn from_rom(rom: &[u8], filename: &str, bios: &[u8]) -> Result<Self, String> {
        cstat::init();
        let name = filename.rsplit(['/', '\\']).next().unwrap_or(filename);
        // a BIOS opened directly wins over the BIOS folder's (so either can be picked)
        let bios = if is_bios(rom, name) {
            rom.to_vec()
        } else if bios.len() == BIOS_SIZE {
            bios.to_vec()
        } else {
            return Err("PlayStation 2 needs its BIOS: put a 4 MB BIOS dump (e.g. scph39001.bin) or OpenPS2BIOS in the BIOS folder".into());
        };
        let stem = name.rsplit_once('.').map_or(name, |(s, _)| s).to_string();
        let mut s = Self {
            ee: R5900::new(),
            iop: R3000::new(),
            hw: Hw::new(bios),
            iop_owed: 0,
            frame: vec![0; SCREEN_W * SCREEN_H * 4],
            size: (SCREEN_W, SCREEN_H),
            current_frame: 0,
            save_filename: stem,
            save_path: "user://GD_EMU/PS2/State".to_string(),
            ext: 0,
            analog_held: [false; 2],
            int0_since: None,
            ee_idle: None,
            iop_idle: None,
            skipped_ee: 0,
            skipped_iop: 0,
            host_ns: [0; 4],
            host_last: [0; 5],
            tick_ns: [0; TICK_N + 1], tick_last: [0; TICK_N + 1],
            gs_flushes_last: 0,
            gs_busy_last: 0,
            gs_thr_last: (0, 0),
            gs_syncs_last: 0,
            gs_disp_last: [0; 12],
            gs_why_last: [0; 16],
            ipu_ns_last: 0,
            mt_last: (0, 0),
            mt_why_last: [(0, 0); 10],
            mt_feed_last: 0,
            mt_calls_last: [0; 9],
            iop_pc_hits: Default::default(),
            iop_pcs: std::env::var("PS2_IOP_PCS").map(|v| v.split(',').filter_map(|x| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok()).collect()).unwrap_or_default(),
            iop_prof: std::env::var("PS2_IOP_PROFILE").ok().map(|_| Default::default()),
            ee_prof: std::env::var("PS2_EE_PROFILE").ok().map(|_| Default::default()),
            iop_win: std::env::var("PS2_IOP_WINDOW").ok().and_then(|v| {
                let a: Vec<u32> = v.split(',').filter_map(|x| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok()).collect();
                (a.len() == 2).then(|| IopWindow { start: a[0], stop: a[1], ..Default::default() })
            }),
            code_dumped: false,
            next_ram_dump: 1200,
            crash_dumped: false,
            gs_rec_due: false,
            gs_rec_left: 0,
            rec_prev: None,
            rec_junk_done: false,
            deint: Default::default(),
            deint_mode: deint::OFF,
            cheats: Default::default(),
            last_report: None,
            jit: Default::default(),
            jit_on: std::env::var_os("PS2_NOJIT").is_none() && !crate::common::cpu::r5900::watching(),
            iop_jit: {
                let mut j = crate::common::cpu::r3000::jit::IopJit::default();
                if !cfg!(test) && crate::common::cpu::r3000::jit::bg_on() { j.use_background(); }
                j
            },
            iop_jit_last: (0, 0),
            iop_jit_on: std::env::var_os("PS2_NOJIT").is_none() && crate::common::cpu::r3000::jit::on() && !hw::iop_watch_any(),
        };
        s.reset_cpus();
        // EE blocks translated on their own thread (0471; `PS2_EE_JIT_BG=0`: here). Tests
        // keep translating here, so they run the same every time
        if s.jit_on && !cfg!(test) { s.jit.use_background(); }
        // a disc image: the frontend sends its path
        if rom.starts_with(crate::segacd::PATH_MAGIC) {
            let path = crate::segacd::disc_path(rom).ok_or("not a disc image path")?;
            let d = crate::common::disc::Disc::open(&path)?;
            s.hw.cdvd.insert(d);
        }
        Ok(s)
    }

    fn reset_cpus(&mut self) {
        self.ee = R5900::new();
        self.iop = R3000::new();
        // the BIOS runs the IOP's boot code when PRId < 59h
        self.iop.cop0[crate::common::cpu::r3000::PRID] = 0x1F;
        self.iop.mips2_traps = true;
        self.iop_owed = 0;
    }

    /// The EE is in an idle loop (see `idle_loop`)
    fn ee_idle_now(&mut self) -> bool {
        let pc = self.ee.pc;
        if let Some((p, idle)) = self.ee_idle { if p == pc { return idle; } }
        let (ee, h) = (&self.ee, &self.hw);
        let read = |va: u32| -> Option<u32> {
            let pa = ee.virt_to_phys(va)?;
            if (pa as usize) + 4 <= h.ram.len() { return Some(u32::from_le_bytes(h.ram[pa as usize..pa as usize + 4].try_into().unwrap())); }
            if pa >= 0x1FC0_0000 { let o = pa as usize & (BIOS_SIZE - 1); return Some(u32::from_le_bytes(h.bios[o..o + 4].try_into().unwrap())); }
            None
        };
        let idle = idle_loop(read, pc);
        self.ee_idle = Some((pc, idle));
        idle
    }

    /// The IOP is in an idle loop
    fn iop_idle_now(&mut self) -> bool {
        let pc = self.iop.pc;
        if let Some((p, idle)) = self.iop_idle { if p == pc { return idle; } }
        let h = &self.hw;
        let read = |va: u32| -> Option<u32> {
            let pa = va & 0x1FFF_FFFF;
            if (pa as usize) + 4 <= h.iop_ram.len() { return Some(u32::from_le_bytes(h.iop_ram[pa as usize..pa as usize + 4].try_into().unwrap())); }
            if pa >= 0x1FC0_0000 { let o = pa as usize & (BIOS_SIZE - 1); return Some(u32::from_le_bytes(h.bios[o..o + 4].try_into().unwrap())); }
            None
        };
        let idle = idle_loop(read, pc);
        self.iop_idle = Some((pc, idle));
        idle
    }

    fn run_line(&mut self, line: u32) {
        self.hw.line = line;
        crate::common::cpu::r5900::VT_LINE.store(line as u32, std::sync::atomic::Ordering::Relaxed);
        crate::common::cpu::r5900::VT_FRAME.store(self.current_frame, std::sync::atomic::Ordering::Relaxed);
        self.hw.vu0.frame = self.current_frame;
        // code can change: the idle checks are redone each line
        self.ee_idle = None;
        self.iop_idle = None;
        let mut done = 0;
        while done < EE_PER_LINE {
            let mut target = SLICE.min(EE_PER_LINE - done);
            // (the slice ends at the line's end: HBLANK / VBLANK come next)
            let mut event = target == EE_PER_LINE - done;
            // INT0 due within the slice: stop there so it arrives on time
            if let Some(since) = self.int0_since {
                let left = (since + int0_delay()).saturating_sub(self.ee.cycles);
                if left > 0 && (left as u32) <= target { target = left as u32; event = true; }
            }
            let mut c = 0;
            let t_ee = hclock::ticks();
            if !self.ee.irq_ready() && self.ee_idle_now() {
                // nothing to run until an interrupt: let the time pass
                self.ee.idle(target);
                self.skipped_ee += target as u64;
                c = target;
            } else {
                let mut bus = EeView(&mut self.hw);
                if self.jit_on {
                    // an event's slice ends on its instruction, as the interpreter's (Legaia 2:
                    // a vblank landing a block late broke a sound-command race in the game)
                    self.jit.exact = event && exact_events();
                    c = self.ee.run_jit(&mut bus, &mut self.jit, target);
                    self.skipped_ee += std::mem::take(&mut self.jit.idle);
                } else {
                    while c < target {
                        c += self.ee.step(&mut bus);
                        if crate::common::cpu::r5900::slice_break() { break; }
                    }
                }
                if let Some((pcs, ras)) = self.ee_prof.as_mut() {
                    *pcs.entry(self.ee.pc & !0x3F).or_insert(0) += 1;
                    *ras.entry(self.ee.gpr[31] as u32).or_insert(0) += 1;
                }
            }
            done += c;
            let t_iop = hclock::ticks();
            self.host_ns[0] += t_iop.wrapping_sub(t_ee);
            // the IOP at an eighth of the EE's clock
            self.iop_owed += c as i64;
            let mut iop_cycles = 0u32;
            if self.iop_owed >= 8 && !self.iop.irq_ready() && self.iop_idle_now() {
                let n = (self.iop_owed / 8) as u32;
                self.iop.idle(n);
                self.iop_owed -= 8 * n as i64;
                self.skipped_iop += n as u64;
                if let Some(w) = self.iop_win.as_mut() { if w.on { w.idle += n as u64; } }
                iop_cycles = n;
            } else {
                // (instruction fetches from IOP RAM skip the bus, which reads the same)
                self.iop.set_fetch_ram(&self.hw.iop_ram);
                // translated blocks (none of the per-instruction debugging on)
                let jit = self.iop_jit_on && self.iop_pcs.is_empty() && self.iop_prof.is_none() && self.iop_win.is_none()
                    && !iop_dma::iop_wr_on();
                if jit && self.iop_owed >= 8 {
                    let ram = self.hw.iop_ram.as_mut_ptr();
                    let len = self.hw.iop_ram.len();
                    // SAFETY: the IOP RAM stays where it is while the bus (which also reaches
                    // it) is borrowed here; the JIT reads and writes it as the bus would
                    let ram = unsafe { std::slice::from_raw_parts_mut(ram, len) };
                    // (IOP RAM's page write counters: the bus stores and DMA count there too)
                    self.iop_jit.set_pages(Some(self.hw.iop_dma.pages.view()));
                    let mut bus = IopView(&mut self.hw);
                    let n = self.iop_jit.run(&mut self.iop, &mut bus, ram, (self.iop_owed / 8) as u32);
                    self.iop_owed -= 8 * n as i64;
                    iop_cycles += n;
                }
                let mut bus = IopView(&mut self.hw);
                while self.iop_owed >= 8 {
                    if !self.iop_pcs.is_empty() && self.iop_pcs.contains(&self.iop.pc)
                        && { let n = self.iop_pc_hits.entry(self.iop.pc).or_insert(0); *n += 1; *n <= 24 } {
                        let r = &self.iop.regs;
                        crate::dlog!("PS2: IOP reached {:08X} (frame {} line {}, ra {:08X}, sp {:08X}, v0 {:08X} a0 {:08X} a1 {:08X} s0-s4 {:X} {:X} {:X} {:X} {:X})",
                            self.iop.pc, self.current_frame + 1, line, r[31], r[29], r[2], r[4], r[5], r[16], r[17], r[18], r[19], r[20]);
                        if crate::common::cpu::r5900::tl_on() {
                            crate::common::cpu::r5900::tl(&format!("IOP reached {:08X} (ra {:08X} sp {:08X} a0 {:08X})", self.iop.pc, r[31], r[29], r[4]));
                        }
                    }
                    if let Some(p) = self.iop_prof.as_mut() { *p.entry(self.iop.pc & 0x1F_FFC0).or_insert(0) += 1; }
                    if let Some(w) = self.iop_win.as_mut() { w.step(self.iop.pc, self.iop.regs[29], self.iop.regs[31], self.current_frame + 1, line); }
                    let n = self.iop.step(&mut bus);
                    self.iop_owed -= 8 * n as i64;
                    iop_cycles += n;
                }
            }
            let t_tick = hclock::ticks();
            self.host_ns[1] += t_tick.wrapping_sub(t_iop);
            if crate::common::cpu::r5900::src_track() { crate::common::cpu::r5900::set_now(self.ee.cycles); }
            self.tick(c, iop_cycles, 0);
            self.host_ns[2] += hclock::ticks().wrapping_sub(t_tick);
        }
        // HBLANK
        self.tick(0, 0, 1);
        self.hw.gs.csr |= 4;
        if line == VBLANK_LINE {
            // (VU1 on its own thread: the frame's drawing is in before vblank)
            if !mtvu::lag() { self.hw.vu1_sync_for(mtvu::W_VBLANK); }
            self.hw.raise_intc(hw::INT_VBON);
            self.hw.raise_iop(hw::IOP_VBLANK);
            self.hw.gs.csr |= 8;
            self.hw.gs.field = !self.hw.gs.field;
        } else if line == 0 {
            self.hw.raise_intc(hw::INT_VBOF);
            self.hw.raise_iop(hw::IOP_VBLANK_END);
        }
        self.hw.update_gs_irq();
        self.update_irqs();
    }

    /// Timers and DMA after `ee` EE cycles, `iop` IOP cycles and `hblank` HBLANKs
    fn tick(&mut self, ee: u32, iop: u32, hblank: u32) {
        let prof = tick_profile();
        let mut t = if prof { hclock::ticks() } else { 0 };
        let vu0 = if prof { self.hw.vu1.host_ticks + self.hw.vu0.host_ticks } else { 0 };
        let tick_ns = &mut self.tick_ns;
        if prof { tick_ns[TICK_N] += 1; }
        let mut lap = |k: usize, sub: u64| if prof {
            let n = hclock::ticks();
            tick_ns[k] += n.wrapping_sub(t).saturating_sub(sub);
            t = n;
        };
        let h = &mut self.hw;
        for n in 0..4 {
            if h.timers[n].tick(ee / 2, hblank) { h.intc_stat |= hw::INT_TIMER0 << n; }
        }
        for n in 0..6 {
            if h.iop_timers[n].tick(n, iop, hblank) { h.i_stat |= timers::IOP_TIMER_IRQ[n]; }
        }
        lap(0, 0);
        let room = if dmac::vif1_waits_for_vif() { h.vif1.fifo_room() } else { None };
        h.dmac.vif1_room = room.unwrap_or(u32::MAX);
        if room.is_none() { h.dmac.vif1_hold = false; }
        h.dmac.vif1_blocked = room == Some(0) || room.is_some() && h.dmac.vif1_hold;
        let room0 = if dmac::vif0_waits_for_vif() { h.vif0.fifo_room() } else { None };
        h.dmac.vif0_room = room0.unwrap_or(u32::MAX);
        if room0.is_none() { h.dmac.vif0_hold = false; }
        h.dmac.vif0_blocked = room0 == Some(0) || room0.is_some() && h.dmac.vif0_hold;
        h.dmac.end_tick(ee);
        // DMA can reach VU0's memory (and VU1's while it isn't on its own thread)
        {
            let vu1 = if h.mt.is_none() { Some((&mut h.vu1_code[..], &mut h.vu1_data[..])) } else { None };
            dmac::set_vu_mem(&mut h.vu0_code, &mut h.vu0_data, vu1);
        }
        h.dmac.vif1_credit_tick(ee);
        h.dmac.step(&mut h.ram, &mut self.ee.scratch, &mut h.sif);
        dmac::clear_vu_mem();
        let w = dmac::take_vu_code_written();
        if w[0] { h.vu0.code_gen += 1; }
        if w[1] { h.vu1.code_gen += 1; }
        if h.dmac.ch[dmac::VIF1].chcr & 0x101 == 0x100 {
            h.vu1_sync_all(mtvu::W_READBACK);
            h.gs.flush();
            h.dmac.vif1_from_gs(&mut h.ram, &mut self.ee.scratch, &mut h.gs.readback);
        }
        lap(1, 0);
        // the IPU: input from IPU_TO, a command's work, output to IPU_FROM
        if h.ipu.busy || !h.ipu.fifo_out.is_empty() || h.dmac.ch[dmac::IPU_TO].chcr & 0x100 != 0 {
            if h.ipu.step(&mut h.dmac, &mut h.ram, &mut self.ee.scratch) {
                h.intc_stat |= hw::INT_IPU;
                if crate::common::cpu::r5900::tl_on() { crate::common::cpu::r5900::tl(&format!("IPU done: {}", h.ipu.tl_state())); }
            }
        }
        lap(2, 0);
        // VIF1: its DIRECT quadwords join the GIF's (PATH2 before PATH3)
        // (the buffers go back emptied with their room: taken and left empty, they grew from
        // nothing again every tick)
        if !h.dmac.vif0_out.is_empty() {
            let mut words = std::mem::take(&mut h.dmac.vif0_out);
            h.vif_feed(false, &words);
            words.clear();
            if h.dmac.vif0_out.is_empty() { h.dmac.vif0_out = words; }
        }
        if !h.dmac.vif1_out.is_empty() {
            let mut words = std::mem::take(&mut h.dmac.vif1_out);
            if crate::common::cpu::r5900::src_track() {
                h.vif1.dbg_srcq.extend(std::mem::take(&mut h.dmac.vif1_src));
            }
            h.vif_feed(true, &words);
            words.clear();
            if h.dmac.vif1_out.is_empty() { h.dmac.vif1_out = words; }
        }
        let vu = if prof { h.vu1.host_ticks + h.vu0.host_ticks - vu0 } else { 0 };
        lap(3, vu);
        h.vif1_later_tick(ee);
        h.vif1_busy_tick(ee);
        lap(4, 0);
        // GIF PATH3: what the GIF channel moved goes to the GS (busy for ~2 cycles a qword)
        h.gif_busy = h.gif_busy.saturating_sub(ee);
        if h.gs.finish_tick(ee) { h.update_gs_irq(); }
        // (VU1 on its own thread: what it has ready goes to the GS; PATH3 waits behind the rest)
        h.vu1_drain();
        lap(5, 0);
        if !h.dmac.gif_out.is_empty() && h.mt.as_deref().is_some_and(|m| !m.idle) {
            let q = std::mem::take(&mut h.dmac.gif_out);
            h.gif_busy = h.gif_busy.max(16 + 2 * q.len() as u32);
            h.dmac.gif_src.clear();
            h.gs_feed_after_vu1(3, q);
        }
        if !h.dmac.gif_out.is_empty() {
            let q = std::mem::take(&mut h.dmac.gif_out);
            h.gif_busy = h.gif_busy.max(16 + 2 * q.len() as u32);
            gs::set_feed_path(3);
            h.gs.set_path(3);
            let src = std::mem::take(&mut h.dmac.gif_src);
            if src.is_empty() {
                h.gs.feed_all(&q);
                let mut q = q;
                q.clear();
                if h.dmac.gif_out.is_empty() { h.dmac.gif_out = q; }
            } else {
                for (i, v) in q.into_iter().enumerate() {
                    gs::set_feed_src(src.get(i).copied().unwrap_or(u32::MAX));
                    h.gs.feed(v);
                }
            }
            gs::set_feed_src(u32::MAX);
            h.update_gs_irq();
        }
        // VIF1 at a FLUSHA goes on now PATH3's data is in
        h.vif1_flusha_check();
        lap(6, 0);
        // the SPU2: voices and auto-DMA input play; auto-DMA transfers end at the audio's pace
        h.spu2.tick(iop);
        if std::mem::take(&mut h.spu2.irq) { h.i_stat |= hw::IOP_SPU2; }
        lap(7, 0);
        h.iop_dma.tick_spu(iop);
        if h.iop_dma.step(&mut h.iop_ram, &mut h.sif, &mut h.sio2, &mut h.spu2) { h.i_stat |= hw::IOP_DMA; }
        lap(8, 0);
        // the CDVD drive: seeks, and sectors into DMA channel 3
        h.cdvd.tick(iop, &mut h.iop_dma, &mut h.iop_ram, &mut h.i_stat);
        if h.iop_dma.irq_rise() { h.i_stat |= hw::IOP_DMA; }
        // SIO2 runs after its input DMA; its reply DMA then goes on the next pass
        if h.sio2.run() {
            h.i_stat |= hw::IOP_SIO2;
            if h.iop_dma.step(&mut h.iop_ram, &mut h.sif, &mut h.sio2, &mut h.spu2) { h.i_stat |= hw::IOP_DMA; }
        }
        // a SIF0 transfer may have new data for the EE
        if h.dmac.ch[dmac::SIF0].chcr & 0x100 != 0 { h.dmac.step_sif0(&mut h.ram, &mut self.ee.scratch, &mut h.sif); }
        lap(9, 0);
        self.update_irqs();
        if prof { self.tick_ns[10] += hclock::ticks().wrapping_sub(t); }
    }

    fn update_irqs(&mut self) {
        // INT0 (INTC) reaches the EE a little after INTC_STAT changes, as on the console:
        // code that polls INTC_STAT with interrupts on (OSDSYS's browser waits for VBON
        // that way) must get to see the bit before the kernel's handler clears it
        let want = self.hw.int0();
        if !want {
            self.int0_since = None;
            self.ee.set_int0(false);
        } else {
            let since = *self.int0_since.get_or_insert(self.ee.cycles);
            if self.ee.cycles - since >= int0_delay() { self.ee.set_int0(true); }
        }
        self.ee.set_int1(self.hw.dmac.int1());
        self.iop.set_irq(self.hw.iop_irq());
    }

    fn report(&mut self) {
        self.hw.vu1_sync_for(mtvu::W_OTHER);
        // speed since the last report
        let now = std::time::Instant::now();
        let cur = (self.current_frame, self.ee.cycles, self.skipped_ee, self.iop.cycles, self.skipped_iop, self.hw.vu1.total_cycles,
            self.hw.gs.draw_ns, self.hw.gs.pixels);
        if let Some((t, f0, ee0, se0, iop0, si0, vu0, gs0, px0)) = self.last_report {
            let frames = (cur.0 - f0).max(1) as f64;
            let secs = now.duration_since(t).as_secs_f64().max(1e-6);
            let fps = frames / secs;
            let ee = (cur.1 - ee0) as f64;
            let pct = |a: u64, b: f64| if b > 0.0 { 100.0 * a as f64 / b } else { 0.0 };
            crate::dlog!("PS2:   speed {:.1} fps ({:.0}% of full) | per frame: EE {:.2} M cycles ({:.0}% idle-skipped), IOP {:.0}% idle-skipped, VU1 {:.0} k cycles, GS {} prims",
                fps, 100.0 * fps / 59.94, ee / frames / 1e6, pct(cur.2 - se0, ee), pct(cur.4 - si0, (cur.3 - iop0) as f64),
                (cur.5 - vu0) as f64 / frames / 1e3, self.hw.gs.prims);
            crate::dlog!("PS2:   GS drawing: emulation waited {:.1} ms a frame, drawing threads busy {:.1} ms ({:.2} M pixels, {:.0} batches, {:.0} waits a frame, {} threads; {} snapshot prims so far)",
                (cur.6 - gs0) as f64 / frames / 1e6, (self.hw.gs.draw_busy_ns - self.gs_busy_last) as f64 / frames / 1e6, (cur.7 - px0) as f64 / frames / 1e6,
                (self.hw.gs.flushes - self.gs_flushes_last) as f64 / frames, (self.hw.gs.syncs - self.gs_syncs_last) as f64 / frames,
                gs::draw::draw_threads(), self.hw.gs.snaps);
            self.gs_syncs_last = self.hw.gs.syncs;
            if self.hw.gs.threaded() {
                let (ns, k) = self.hw.gs.thread_wait.get();
                crate::dlog!("PS2:   GS thread: emulation waited for it {:.1} ms a frame ({:.1} waits a frame; PS2_GS_THREAD=0 turns it off)",
                    (ns - self.gs_thr_last.0) as f64 / frames / 1e6, (k - self.gs_thr_last.1) as f64 / frames);
                self.gs_thr_last = (ns, k);
            }
            {
                use std::sync::atomic::Ordering::Relaxed;
                let d = &gs::draw::DSTAT;
                let now = [d.batch_ns.load(Relaxed), d.batch_slots.load(Relaxed), d.batch_busy.load(Relaxed), d.snap_ns.load(Relaxed),
                    d.task_ns.load(Relaxed), d.lag_ns.load(Relaxed), d.starts.load(Relaxed),
                    d.task_k[0].load(Relaxed), d.task_k[1].load(Relaxed), d.task_k[2].load(Relaxed), d.task_k[3].load(Relaxed), d.task_n[1].load(Relaxed)];
                let k: Vec<f64> = (0..12).map(|i| (now[i] - self.gs_disp_last[i]) as f64).collect();
                crate::dlog!("PS2:   GS dispatcher a frame: batches {:.1} ms (their threads busy {:.0}% of it), snapshot copies {:.1} ms, tasks {:.1} ms (uploads {:.1} ms / {:.0}, CLUT loads {:.1}, display {:.1}, copies {:.1}); a thread starts {:.0} us after its batch is handed over",
                    k[0] / frames / 1e6, if k[1] > 0.0 { 100.0 * k[2] / k[1] } else { 0.0 }, k[3] / frames / 1e6, k[4] / frames / 1e6,
                    k[8] / frames / 1e6, k[11] / frames, k[9] / frames / 1e6, k[10] / frames / 1e6, k[7] / frames / 1e6,
                    if k[6] > 0.0 { k[5] / k[6] / 1e3 } else { 0.0 });
                self.gs_disp_last = now;
            }
            {
                use std::sync::atomic::Ordering::Relaxed;
                let mut now = [0u64; 16];
                for i in 0..gs::draw::WHY_N { now[i] = gs::draw::FLUSH_WHY[i].load(Relaxed); }
                for i in 0..4 { now[12 + i] = gs::draw::BATCH_THREADS[i].load(Relaxed); }
                let d: Vec<f64> = (0..16).map(|i| (now[i] - self.gs_why_last[i]) as f64 / frames).collect();
                let mut why: Vec<(f64, &str)> = (0..gs::draw::WHY_N).map(|i| (d[i], gs::draw::WHY_NAMES[i])).filter(|x| x.0 > 0.0).collect();
                why.sort_by(|a, b| b.0.total_cmp(&a.0));
                let why: Vec<String> = why.iter().map(|(n, s)| format!("{s} {n:.0}")).collect();
                crate::dlog!("PS2:   GS batches end a frame: {} | batches by threads: 1: {:.0}, 2-3: {:.0}, 4-7: {:.0}, 8+: {:.0}",
                    if why.is_empty() { "none".to_string() } else { why.join(", ") }, d[12], d[13], d[14], d[15]);
                self.gs_why_last = now;
            }
            if let Some(mt) = self.hw.mt.as_deref() {
                crate::dlog!("PS2:   VU1 thread: emulation waited for it {:.1} ms a frame ({:.0} waits a frame; its VU time below is on its own thread)",
                    (mt.wait_ns - self.mt_last.0) as f64 / frames / 1e6, (mt.waits - self.mt_last.1) as f64 / frames);
                self.mt_last = (mt.wait_ns, mt.waits);
                let why: Vec<String> = (0..10).filter(|&k| mt.why[k].1 > self.mt_why_last[k].1).map(|k| format!("{} {:.1} ms / {:.1}",
                    mtvu::WHY[k], (mt.why[k].0 - self.mt_why_last[k].0) as f64 / frames / 1e6, (mt.why[k].1 - self.mt_why_last[k].1) as f64 / frames)).collect();
                let calls: Vec<u64> = (0..9).map(|k| mt.calls_at[k] - self.mt_calls_last[k]).collect();
                let total = calls.iter().sum::<u64>().max(1) as f64;
                let at: Vec<String> = calls.iter().enumerate().map(|(k, &n)| format!("{}-{} {:.0}%", k * 32, k * 32 + 31, 100.0 * n as f64 / total)).collect();
                crate::dlog!("PS2:   VU1 thread waits by reason (ms / waits a frame): {} | VU1 programs queued by line: {} (vblank at {}) | its GS data fed to the GS {:.1} ms a frame | runs into the next frame: {}",
                    if why.is_empty() { "none".to_string() } else { why.join(", ") }, at.join(" "), VBLANK_LINE,
                    (mt.feed_ns - self.mt_feed_last) as f64 * hclock::ns_per_tick() / frames / 1e6, if mtvu::lag() { "yes (PS2_MTVU_LAG=0 turns it off)" } else { "no" });
                self.mt_feed_last = mt.feed_ns;
                self.mt_why_last = mt.why;
                self.mt_calls_last = mt.calls_at;
            }
            self.gs_flushes_last = self.hw.gs.flushes;
            self.gs_busy_last = self.hw.gs.draw_busy_ns;
            // (EE / IOP / tick in host clock ticks)
            let tk = hclock::ns_per_tick();
            let ms = |k: usize, now: u64| (now - self.host_last[k]) as f64 * if k != 3 { tk } else { 1.0 } / frames / 1e6;
            let vu = self.hw.vu1.host_ticks + self.hw.vu0.host_ticks;
            let ipu = ipu::IPU_NS.load(std::sync::atomic::Ordering::Relaxed);
            crate::dlog!("PS2:   host time a frame: total {:.1} ms = EE {:.1} + IOP {:.1} + DMA/VIF/VU/GS/SPU2 {:.1} (VU {:.1}, IPU decoding {:.1}, waiting for GS drawing {:.1}) + other {:.1} (display)",
                ms(3, self.host_ns[3]), ms(0, self.host_ns[0]), ms(1, self.host_ns[1]), ms(2, self.host_ns[2]), ms(4, vu),
                (ipu - self.ipu_ns_last) as f64 * tk / frames / 1e6, (cur.6 - gs0) as f64 / frames / 1e6,
                ms(3, self.host_ns[3]) - ms(0, self.host_ns[0]) - ms(1, self.host_ns[1]) - ms(2, self.host_ns[2]));
            {
                let j = &self.iop_jit;
                let (r, st) = (j.runs - self.iop_jit_last.0, j.stepped - self.iop_jit_last.1);
                let state = if !self.iop_jit_on { "off (PS2_IOP_JIT=0, PS2_NOJIT or PS2_IOP_WATCH)" }
                    else if !self.iop_pcs.is_empty() || self.iop_prof.is_some() || self.iop_win.is_some() || iop_dma::iop_wr_on() {
                        "off while IOP debugging is on (PS2_IOP_PCS / PS2_IOP_PROFILE / window / PS2_DMA_WATCH)" } else { "on" };
                crate::dlog!("PS2:   IOP JIT: {} | {:.0} blocks run and {:.0} instructions stepped a frame; code compared with RAM {:.0} times a frame (pages written: PS2_IOP_JIT_PAGES=0 every run); {} translated, {} again (code changed)",
                    state, r as f64 / frames, st as f64 / frames, j.compared as f64 / frames, j.translated, j.stale);
                self.iop_jit_last = (j.runs, j.stepped);
                if st > 0 {
                    let w = j.why.map(|x| x as f64 / frames);
                    let top: Vec<String> = j.top_stepped(8).iter()
                        .map(|&(k, n)| format!("{} {:.0}", crate::common::cpu::r3000::jit::op_name(k), n as f64 / frames)).collect();
                    crate::dlog!("PS2:   IOP JIT stepped a frame: {:.0} can't enter, {:.0} no block, {:.0} too few cycles, {:.0} block stopped | most: {}",
                        w[0], w[1], w[2], w[3], top.join(", "));
                }
                let j = &mut self.iop_jit;
                j.why = [0; 4];
                j.compared = 0;
                j.ops.fill(0);
            }
            self.ipu_ns_last = ipu;
            let c = cstat::report(frames);
            if !c.is_empty() { crate::dlog!("PS2:   {c}"); }
        }
        if tick_profile() {
            if let Some((_, f0, ..)) = self.last_report {
                let frames = (cur.0 - f0).max(1) as f64;
                let tk = hclock::ns_per_tick();
                let d: Vec<f64> = (0..TICK_N).map(|k| (self.tick_ns[k] - self.tick_last[k]) as f64 * tk / frames / 1e6).collect();
                let n = (self.tick_ns[TICK_N] - self.tick_last[TICK_N]) as f64 / frames;
                let parts: Vec<String> = (0..TICK_N).map(|k| format!("{} {:.2}", TICK_PARTS[k], d[k])).collect();
                crate::dlog!("PS2:   tick parts a frame ({:.0} ticks a frame, {:.2} ms total, {:.0} ns a tick): {} ms",
                    n, d.iter().sum::<f64>(), d.iter().sum::<f64>() * 1e6 / n.max(1.0), parts.join(", "));
            }
            self.tick_last = self.tick_ns;
        }
        self.last_report = Some((now, cur.0, cur.1, cur.2, cur.3, cur.4, cur.5, cur.6, cur.7));
        self.host_last = [self.host_ns[0], self.host_ns[1], self.host_ns[2], self.host_ns[3], self.hw.vu1.host_ticks + self.hw.vu0.host_ticks];
        let (e, i, h) = (&self.ee, &self.iop, &self.hw);
        if let Some(p) = self.iop_prof.as_mut() {
            let total: u64 = p.values().sum();
            let mut v: Vec<_> = p.iter().map(|(&a, &n)| (n, a)).collect();
            v.sort_unstable_by(|x, y| y.cmp(x));
            let top: Vec<String> = v.iter().take(12).map(|(n, a)| format!("{a:X} {:.1}%", 100.0 * *n as f64 / total.max(1) as f64)).collect();
            crate::dlog!("PS2:   IOP profile (non-idle steps {}): {}", total, top.join(", "));
            p.clear();
        }
        if let Some((pcs, ras)) = self.ee_prof.as_mut() {
            let top = |m: &std::collections::HashMap<u32, u64>, k: usize| {
                let total: u64 = m.values().sum();
                let mut v: Vec<_> = m.iter().map(|(&a, &n)| (n, a)).collect();
                v.sort_unstable_by(|x, y| y.cmp(x));
                (total, v.iter().take(k).map(|(n, a)| format!("{a:X} {:.1}%", 100.0 * *n as f64 / total.max(1) as f64)).collect::<Vec<_>>().join(", "))
            };
            let (n, p) = top(pcs, 24);
            crate::dlog!("PS2:   EE profile (samples {n}): {p}");
            crate::dlog!("PS2:   EE profile ra: {}", top(ras, 16).1);
            pcs.clear();
            ras.clear();
        }
        if !self.iop_pcs.is_empty() {
            let hits: Vec<String> = self.iop_pcs.iter().map(|a| format!("{a:X}:{}", self.iop_pc_hits.get(a).copied().unwrap_or(0))).collect();
            crate::dlog!("PS2:   IOP PC hits so far: {}", hits.join(" "));
        }
        crate::dlog!("PS2: frame {} EE pc {:08X} ra {:08X} status {:08X} cause {:08X} | IOP pc {:08X} ra {:08X} sr {:08X}",
            self.current_frame + 1, e.pc, e.gpr[31] as u32, e.cop0[12], e.cause(), i.pc, i.regs[31], i.cop0[12]);
        crate::dlog!("PS2:   INTC {:04X}/{:04X} D_STAT {:08X} D_CTRL {:X} SIF0 {:08X} SIF1 {:08X} | IOP I_STAT {:05X}/{:05X} ctrl {} DICR {:08X} DICR2 {:08X}",
            h.intc_stat, h.intc_mask, h.dmac.stat, h.dmac.ctrl, h.dmac.ch[dmac::SIF0].chcr, h.dmac.ch[dmac::SIF1].chcr,
            h.i_stat, h.i_mask, h.i_ctrl, h.iop_dma.dicr, h.iop_dma.dicr2);
        {
            let d = &h.dmac;
            let ch = |n: usize| { let c = &d.ch[n]; format!("chcr {:08X} madr {:08X} qwc {:X} tadr {:08X}", c.chcr, c.madr, c.qwc, c.tadr) };
            crate::dlog!("PS2:   DMA VIF1 {} | GIF {} | SPR_FROM {} | RBOR {:08X} RBSR {:08X}",
                ch(dmac::VIF1), ch(dmac::GIF), ch(dmac::SPR_FROM), d.rbor, d.rbsr);
        }
        if crate::common::cpu::r5900::tl_on() {
            crate::dlog!("PS2:   DMA timeline (PS2_DMA_TL) since the last report (PS2_DMA_TL_N events at most, default 1000):");
            crate::common::cpu::r5900::tl_flush();
        }
        {
            let c = &h.cdvd;
            crate::dlog!("PS2:   CDVD disc {:02X} {} serial {} | ready {:02X} status {:02X} pos {} op {:?} | N {:02X?} | sectors {}",
                c.disc_type, if c.dvd { "DVD" } else { "CD" }, c.serial, c.ready, c.status, c.pos, c.op,
                &c.n_log[c.n_log.len().saturating_sub(24)..], c.sectors);
            if h.cdvd.layer1 > 0 { crate::dlog!("PS2:   CDVD dual-layer DVD: layer 1 from sector {}", h.cdvd.layer1); }
            if h.cdvd.past_end > 0 { crate::dlog!("PS2:   CDVD reads past the image's end (zeros): {} | image {} sectors, volume {}", h.cdvd.past_end, h.cdvd.disc.as_ref().map_or(0, |d| d.leadout), h.cdvd.volume_end); }
            let r: Vec<String> = c.reads.iter().enumerate().filter(|(_, n)| **n > 0).map(|(k, n)| format!("{k:02X}x{n}")).collect();
            crate::dlog!("PS2:   CDVD last N: {} | disc {} sectors", c.n_hist.iter().cloned().collect::<Vec<_>>().join(" | "), c.disc.as_ref().map_or(0, |d| d.leadout));
            crate::dlog!("PS2:   IOP DMA 3 (CDVD): {}", h.iop_dma.cdvd_state());
            crate::dlog!("PS2:   CDVD register reads: {} | S so far: {:02X?} | S 03 subs {:02X?}", r.join(" "), &c.log[c.log.len().saturating_sub(40)..], c.sub03);
        }
        // EE and IOP RAM to <data>/GD_EMU/PS2/ (once, 30 s in) for working out what the
        // BIOS is waiting for
        // (every 1200 frames, overwriting: the latest state is the useful one)
        let mut gs_rec = false;
        if (self.ee.trace_dumped || self.iop.trace_dumped) && !self.crash_dumped {
            self.crash_dumped = true;
            if let Some(d) = crate::common::debug_log::data_dir() {
                let dir = d.join("GD_EMU").join("PS2");
                let _ = std::fs::create_dir_all(&dir);
                let a = std::fs::write(dir.join("ee_ram_crash.bin"), &self.hw.ram);
                let _ = std::fs::write(dir.join("iop_ram_crash.bin"), &self.hw.iop_ram);
                let _ = std::fs::write(dir.join("scratch_crash.bin"), &self.ee.scratch);
                let mut vu = self.hw.vu0_code.clone();
                vu.extend_from_slice(&self.hw.vu0_data);
                let _ = std::fs::write(dir.join("vu0_mem_crash.bin"), vu);
                crate::dlog!("PS2:   crash memory saved to {} (ee_ram_crash.bin {:?}, iop_ram_crash.bin, scratch_crash.bin, vu0_mem_crash.bin) at frame {}", dir.display(), a.is_ok(), self.current_frame);
            }
            crate::dlog!("PS2:   the last SIF RPC calls with their data (oldest first):");
            for a in &self.hw.sif.rpc.call_args { crate::dlog!("PS2:     {}", a); }
        }
        if self.current_frame >= self.next_ram_dump {
            self.next_ram_dump = self.current_frame + 1200;
            if let Some(d) = crate::common::debug_log::data_dir() {
                let dir = d.join("GD_EMU").join("PS2");
                let _ = std::fs::create_dir_all(&dir);
                let a = std::fs::write(dir.join("ee_ram.bin"), &self.hw.ram);
                let b = std::fs::write(dir.join("iop_ram.bin"), &self.hw.iop_ram);
                // the VUs' micro and data memory (VU1: code 16 KB then data 16 KB)
                let mut vu = self.hw.vu0_code.clone();
                vu.extend_from_slice(&self.hw.vu0_data);
                let _ = std::fs::write(dir.join("vu0_mem.bin"), vu);
                let mut vu = self.hw.vu1_code.clone();
                vu.extend_from_slice(&self.hw.vu1_data);
                let _ = std::fs::write(dir.join("vu1_mem.bin"), vu);
                // sound RAM (2 MB, little-endian words) and the SPU2 registers
                let snd: Vec<u8> = self.hw.spu2.ram.iter().chain(self.hw.spu2.regs.iter()).flat_map(|w| w.to_le_bytes()).collect();
                let _ = std::fs::write(dir.join("spu2_mem.bin"), snd);
                // and the next frame's GS commands (gs_frame.bin, written when it ends)
                gs_rec = true;
                crate::dlog!("PS2:   RAM dumped to {} (ee_ram.bin {:?}, iop_ram.bin {:?})", dir.display(), a.is_ok(), b.is_ok());
            }
        }
        // the EE kernel's threads (PCSX2's debugger finds the table the same way: after
        // "sw v0,0(v0); nop; nop" in the kernel, the 6th word's immediate + 8001_0000 - 8)
        {
            let ram = &self.hw.ram;
            let w = |a: usize| ram.get(a..a + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()));
            let table = (0..0x5000).step_by(4).find(|&o| w(o) == 0xAC42_0000 && w(o + 4) == 0 && w(o + 8) == 0)
                .map(|o| 0x1_0000 + (w(o + 24) & 0xFFFF) as usize - 8);
            if let Some(t) = table {
                let mut out = Vec::new();
                for tid in 0..256 {
                    let b = t + tid * 76;
                    let status = w(b + 8);
                    if status == 0 || status > 0x1F { continue; }
                    let st = match status { 1 => "run", 2 => "ready", 4 => "wait", 8 => "susp", 0xC => "wait+susp", 0x10 => "dormant", _ => "?" };
                    let prio = w(b + 24) >> 16 & 0xFFFF;
                    let wait = match w(b + 28) { 0 => String::new(), 1 => " sleep".into(), 2 => format!(" sema {}", w(b + 32)), n => format!(" wait{n}") };
                    let ctx = (w(b + 16) & 0x1FF_FFFF) as usize;
                    out.push(format!("#{tid} {st}{wait} prio {prio} entry {:X} pc {:X} ra {:X} wakeups {}", w(b + 48), w(b + 12), w(ctx + 16 + 30 * 16), w(b + 36)));
                }
                crate::dlog!("PS2:   EE threads (table {:X}): {}", t, out.join(" | "));
                // the code each waiting thread sits in: 48 words before its saved ra and 16
                // after, and its first 24 words (for working out what it waits for)
                if !self.code_dumped && self.current_frame >= 1800 {
                    self.code_dumped = true;
                    let dump = |a: usize| -> String { (0..8).map(|k| format!("{:08X}", w(a + 4 * k))).collect::<Vec<_>>().join(" ") };
                    for tid in 1..256 {
                        let b = t + tid * 76;
                        if w(b + 8) & 4 == 0 { continue; }
                        let ctx = (w(b + 16) & 0x1FF_FFFF) as usize;
                        let ra = (w(ctx + 16 + 30 * 16) & 0x1FF_FFFC) as usize;
                        let entry = (w(b + 48) & 0x1FF_FFFC) as usize;
                        for (what, from, n) in [("ra", ra.saturating_sub(192), 64usize), ("entry", entry, 24)] {
                            for k in (0..n).step_by(8) {
                                crate::dlog!("PS2:   code #{tid} {what} {:08X}: {}", from + 4 * k, dump(from + 4 * k));
                            }
                        }
                    }
                }
            } else {
                crate::dlog!("PS2:   EE threads: table not found");
            }
            // the IOP's threads: thbase's export table (41E00000, name at +12) gives
            // function 3, whose lui / ori load the thread manager; its list is at +42C
            // (+430 after version 1.01); entries tagged 7F01 (PCSX2's layout)
            let iram = &self.hw.iop_ram;
            let r = |a: u32| { let a = (a & 0x1F_FFFC) as usize; iram.get(a..a + 4).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap())) };
            let lib = (0..iram.len() as u32 - 32).step_by(4).find(|&a| r(a) == 0x41E0_0000 && iram.get(a as usize + 12..a as usize + 18) == Some(b"thbase") && r(a + 0x20) != 0);
            if let Some(a) = lib {
                let f = r(a + 0x20);
                let th = (r(f) & 0xFFFF) << 16 | (r(f + 4) & 0xFFFF);
                let list = th + if r(a + 8) & 0xFFFF > 0x101 { 0x430 } else { 0x42C };
                let mut item = r(list);
                let mut out = Vec::new();
                for _ in 0..64 {
                    if item == 0 || (r(item + 8) & 0xFFFF) != 0x7F01 { break; }
                    let status = r(item + 0xC) & 0xFF;
                    let st = match status { 1 => "run", 2 => "ready", 4 => "wait", 8 => "susp", 0xC => "wait+susp", 0x10 => "dormant", _ => "?" };
                    let ws = r(item + 0x1C) & 0xFFFF;
                    let wait = match ws { 0 => String::new(), 1 => " sleep".into(), 2 => " delay".into(), 3 => format!(" sema {:X}", r(item + 0x20)),
                        4 => format!(" evflag {:X}", r(item + 0x20)), 5 => format!(" mbox {:X}", r(item + 0x20)), n => format!(" wait{n}") };
                    let ctx = r(item + 0x10);
                    out.push(format!("#{} {st}{wait} prio {} entry {:X} pc {:X}", r(item + 0xA) & 0xFFFF, r(item + 0xC) >> 16 & 0xFFFF, r(item + 0x38), r(ctx + 0x8C)));
                    item = r(item + 0x24);
                }
                crate::dlog!("PS2:   IOP threads (thbase {a:X} v{:X} fn3 {f:X} [{:08X} {:08X}] manager {th:X} list {list:X} first {:X} tag {:X}; words at +420: {:X?}): {}",
                    r(a + 8) & 0xFFFF, r(f), r(f + 4), r(list), r(r(list) + 8) & 0xFFFF, (0..12).map(|k| r(th + 0x420 + 4 * k)).collect::<Vec<_>>(), out.join(" | "));
            } else {
                crate::dlog!("PS2:   IOP threads: thbase not found");
            }
            {
                // and by a scan for thread blocks (tag 7F01 with the id above it), for kernels
                // whose list the walk above misses
                let mut out = Vec::new();
                for b in (0..iram.len() as u32 - 0x40).step_by(4) {
                    if r(b) & 0xFFFF != 0x7F01 || r(b) >> 16 == 0 || out.len() >= 40 { continue; }
                    let status = r(b + 4) & 0xFFFF;
                    let entry = r(b + 0x30);
                    if !matches!(status, 1 | 2 | 4 | 8 | 0xC | 0x10) || r(b + 4) >> 16 > 127 || !(0x800..0x20_0000).contains(&entry) { continue; }
                    let st = match status { 1 => "run", 2 => "ready", 4 => "wait", 8 => "susp", 0xC => "wait+susp", _ => "dormant" };
                    let wait = match r(b + 0x14) & 0xFFFF { 0 => String::new(), 1 => " sleep".into(), 2 => format!(" delay"), 3 => format!(" sema {:X}", r(b + 0x18)),
                        4 => format!(" evflag {:X}", r(b + 0x18)), 5 => format!(" mbox {:X}", r(b + 0x18)), n => format!(" wait{n}") };
                    out.push(format!("#{} {st}{wait} prio {} entry {:X} pc {:X}", r(b) >> 16, r(b + 4) >> 16, entry, r(r(b + 8) + 0x8C)));
                }
                crate::dlog!("PS2:   IOP threads (scan): {}", out.join(" | "));
            }
            let tm: Vec<String> = self.hw.timers.iter().map(|t| format!("mode {:X} count {:X} comp {:X}", t.mode, t.count, t.comp)).collect();
            crate::dlog!("PS2:   EE timers: {}", tm.join(" | "));
        }
        crate::dlog!("PS2:   EE JIT: {} | {} blocks, {} translated ({}), {} retranslated (code changed), {} runs ({} through links{})",
            if self.jit_on { "on" } else { "off" }, self.jit.len(), self.jit.translated,
            if self.jit.background() { format!("in the background, {} waiting, {} moved up", self.jit.pending(), self.jit.boosted) } else { "here".into() },
            self.jit.stale, self.jit.runs,
            self.jit.linked, if crate::common::cpu::r5900::jit::linking() { "" } else { ", linking off" });
        {
            let e = self.jit.exits;
            let back = (e[0] + e[1] + e[2] + e[3]).max(1) as f64;
            crate::dlog!("PS2:   EE JIT back to the dispatcher {}: slice end {:.0}%, after a pure block {:.0}%, after JR / JALR {:.0}%, other {:.0}% | pure blocks entered {} | interpreted stretches {}",
                back as u64, 100.0 * e[0] as f64 / back, 100.0 * e[1] as f64 / back, 100.0 * e[2] as f64 / back, 100.0 * e[3] as f64 / back, e[4], e[5]);
        }
        {
            let (top, total) = crate::common::cpu::r5900::jit::exec_top(12);
            let t: Vec<String> = top.iter().map(|(k, c)| format!("{k} {:.1}%", 100.0 * *c as f64 / total.max(1) as f64)).collect();
            crate::dlog!("PS2:   EE JIT interpreted inside blocks since the last report: {} ({:.0} k a frame): {}", total, total as f64 / 300e3, t.join(", "));
        }
        {
            let (top, total) = crate::common::cpu::r5900::syscall_top(8);
            let t: Vec<String> = top.iter().map(|(k, c)| format!("{}{:X} {:.0}%", if *k < 0 { "-" } else { "" }, k.unsigned_abs(), 100.0 * *c as f64 / total.max(1) as f64)).collect();
            crate::dlog!("PS2:   EE syscalls since the last report: {} ({:.1} k a frame), by number (v1): {}", total, total as f64 / 300e3, t.join(", "));
        }
        {
            let r = &self.hw.sif.rpc;
            let counts: Vec<String> = r.counts.iter().map(|(k, v)| format!("{k} x{v}")).collect();
            crate::dlog!("PS2:   SIF RPC: {}", counts.join(", "));
            let ip = &self.hw.ipu;
            crate::dlog!("PS2:   IPU commands [BCLR IDEC BDEC VDEC FDEC SETIQ SETVQ CSC PACK SETTH] {:?} | VLC errors {} | busy {} cmd {:08X} ctrl {:08X} | in {} qw bp {} | out {} qw | IPU_FROM chcr {:X} qwc {} | IPU_TO chcr {:X} qwc {}",
                ip.counts, ip.errors, ip.busy, ip.cmd, ip.ctrl, ip.fifo_in_len(), ip.bp, ip.fifo_out.len(),
                self.hw.dmac.ch[dmac::IPU_FROM].chcr, self.hw.dmac.ch[dmac::IPU_FROM].qwc, self.hw.dmac.ch[dmac::IPU_TO].chcr, self.hw.dmac.ch[dmac::IPU_TO].qwc);
            crate::dlog!("PS2:   SPU2 {}", self.hw.spu2.summary());
            crate::dlog!("PS2:   SPU2 {}", self.hw.spu2.detail());
            let n = vu::PEER_HITS.load(std::sync::atomic::Ordering::Relaxed);
            if n > 0 { crate::dlog!("PS2:   VU0 accesses to VU1 registers so far: {n}"); }
            if let Some((a, l)) = crate::common::cpu::r5900::watch() {
                crate::dlog!("PS2:   watch {:08X}+{:X}, last writes:", a, l);
                for w in crate::common::cpu::r5900::watch_take() { crate::dlog!("PS2:     {}", w); }
            } else if !dmac::dma_watch().is_empty() {
                crate::dlog!("PS2:   DMA watch {:X?}, last writes:", dmac::dma_watch());
                for w in crate::common::cpu::r5900::watch_take() { crate::dlog!("PS2:     {}", w); }
            }
            if crate::common::cpu::r5900::pc_log().is_some() {
                crate::dlog!("PS2:   pc log (PS2_PC_LOG; first 4 and last 4 runs of each):");
                for w in crate::common::cpu::r5900::pc_log_take() { crate::dlog!("PS2:     {}", w); }
            }
            if let Some(q) = crate::common::cpu::r5900::vu1_src() {
                crate::dlog!("PS2:   VU1 qw {:03X} sources (latest last):", q);
                for w in crate::common::cpu::r5900::src_take() { crate::dlog!("PS2:     {}", w); }
                let r = crate::common::cpu::r5900::ref_take();
                crate::dlog!("PS2:   VIF1 REF tags to memory the game never wrote: {}", if r.is_empty() { "none" } else { "" });
                for w in r { crate::dlog!("PS2:     {}", w); }
            }
            crate::dlog!("PS2:   SIF RPC recent: {}", r.recent.iter().cloned().collect::<Vec<_>>().join(" | "));
            let w: Vec<String> = r.waiting.values().map(|(t, n)| format!("{t} (call #{n} of {})", r.calls)).collect();
            crate::dlog!("PS2:   SIF RPC still waiting for an answer: {}", if w.is_empty() { "none".to_string() } else { w.join(", ") });
        }
        crate::dlog!("PS2:   SIF MSFLG {:08X} SMFLG {:08X} MSCOM {:08X} SMCOM {:08X} fifo0 {} fifo1 {} | EE DMA done {:?} | IOP DMA done {:?} | CDVD S {:02X?}",
            h.sif.msflg, h.sif.smflg, h.sif.mscom, h.sif.smcom, h.sif.fifo0.len(), h.sif.fifo1.len(), h.dmac.done, h.iop_dma.done, &h.cdvd.log[..h.cdvd.log.len().min(24)]);
        crate::dlog!("PS2:   SIO2 transfers {} | GS prims {} pixels {} PMODE {:X} DISPFB1 {:X} DISPLAY1 {:X} DISPFB2 {:X} DISPLAY2 {:X} SMODE2 {:X} | GIF DMA done {}",
            h.sio2.transfers, h.gs.prims, h.gs.pixels, h.gs.pregs[0], h.gs.pregs[7], h.gs.pregs[8], h.gs.pregs[9], h.gs.pregs[10],
            h.gs.pregs[gs::SMODE2], h.dmac.done[dmac::GIF]);
        if !h.sio2.card_counts.is_empty() {
            let c: Vec<String> = h.sio2.card_counts.iter().map(|(k, n)| format!("{k:02X}x{n}")).collect();
            crate::dlog!("PS2:   memory card commands so far: {}", c.join(" "));
        }
        {
            let l: Vec<String> = h.sio2.log.iter().map(|(s3, c, n, r1, rep)|
                format!("[{s3:X} {:02X} {:02X} {:02X} len {n} -> {r1:X} {:02X?}]", c[0], c[1], c[2], rep)).collect();
            crate::dlog!("PS2:   last memory card commands: {}", l.join(" "));
            crate::dlog!("PS2:   memory card 1 {}", match &h.sio2.cards[0] { Some(c) => format!("in, term {:02X}", c.term), None => "not in".into() });
        }
        crate::dlog!("PS2:   VIF0 MSCAL {} UNPACK {} | VIF1 DIRECT qw {} MSCAL {} UNPACK {} | VU0 programs {} | VU1 programs {} XGKICK {} illegal {}/{}",
            h.vif0.mscal, h.vif0.unpacks, h.vif1.direct_qw, h.vif1.mscal, h.vif1.unpacks, h.vu0.programs, h.vu1.programs, h.vu1.kicks,
            h.vu0.illegal, h.vu1.illegal);
        for (n, vu) in [(0, &h.vu0), (1, &h.vu1)] {
            if let Some(j) = vu.jit.0.as_ref() {
                let (a, b) = (vu.jit_cycles, vu.interp_cycles);
                crate::dlog!("PS2:   VU{n} JIT: {:.1}% of cycles translated ({} M / {} M interpreted) | {} translated, {} again, {} block runs, {} waiting, epoch {} | status flag unread (FMACs skip it): {} | hot {:X?}",
                    100.0 * a as f64 / (a + b).max(1) as f64, a / 1_000_000, b / 1_000_000, j.translated, j.stale, j.runs, j.in_flight(), j.epoch(),
                    format!("{}{}", j.status_mode(), if n == 0 { if !vu.status_read { " (the EE hasn't read status)".to_string() } else { format!(" (the EE last read status {} frames ago)", vu.frame.wrapping_sub(vu.status_read_at)) } } else { String::new() }), j.hot(4));
                if n == 0 {
                    if let Ok(s) = crate::common::cpu::r5900::STATUS_READS.lock() {
                        let at: Vec<String> = s.1.iter().map(|&(pc, ra, f)| format!("pc {pc:08X} ra {ra:08X} frame {f}")).collect();
                        crate::dlog!("PS2:   EE reads of VU0 status (CFC2 16): {} so far{}{} (PS2_VU0_LAZY_STICKY=force ignores them)",
                            s.0, if at.is_empty() { "" } else { ", first at: " }, at.join(" | "));
                    }
                }
            }
        }
        crate::dlog!("PS2:   VIF I-bit interrupts: VIF0 {} VIF1 {} | stalled {} / {} | waiting words {} / {} | ERR {:X} / {:X}",
            h.vif0.irqs, h.vif1.irqs, h.vif0.stalled, h.vif1.stalled, h.vif0.pending.len(), h.vif1.pending.len(), h.vif0.err, h.vif1.err);
        crate::dlog!("PS2:   VIF1 waiting for PATH3: at FLUSHA {} | for one packet after MSKPATH3 0 {}", h.vif1.flusha_wait, h.vif1.p3_packet_wait);
        crate::dlog!("PS2:   GIF_STAT {:08X} | PATH3 held {} (GIF_MODE {:X}, MSKPATH3 {}, pause {})",
            h.gif_stat(), h.dmac.gif_hold, h.gif_mode, h.vif1.mskpath3, h.gif_pause);
        crate::dlog!("PS2:   GS FRAME_1 {:X} ZBUF_1 {:X} SCISSOR_1 {:X} XYOFFSET_1 {:X} TEST_1 {:X}",
            h.gs.regs[0x4C], h.gs.regs[0x4E], h.gs.regs[0x40], h.gs.regs[0x18], h.gs.regs[0x47]);
        if let Some((code, epc, bad)) = e.last_exception {
            crate::dlog!("PS2:   EE last exception {code} at {epc:08X} (BadVAddr {bad:08X})");
        }
        // where the EE is spinning: its last instructions, registers, recent I/O
        let recent = e.recent(48);
        if !recent.is_empty() {
            let mut line = String::from("PS2:   EE last instructions:");
            for (k, (pc, op)) in recent.iter().enumerate() {
                if k % 6 == 0 { crate::dlog!("{line}"); line = String::from("     "); }
                line += &format!(" {pc:08X}:{op:08X}");
            }
            crate::dlog!("{line}");
            for row in 0..4 {
                let r: Vec<String> = (0..8).map(|k| { let n = row * 8 + k; format!("r{n:02} {:016X}", e.gpr[n] as u64) }).collect();
                crate::dlog!("PS2:   {}", r.join(" "));
            }
            crate::dlog!("PS2:   COP0 Count {:08X} Compare {:08X} EPC {:08X}", e.cop0[9], e.cop0[11], e.cop0[14]);
        }
        // and the IOP's
        let recent = i.recent(36);
        if !recent.is_empty() {
            let mut line = String::from("PS2:   IOP last instructions:");
            for (k, (pc, op)) in recent.iter().enumerate() {
                if k % 6 == 0 { crate::dlog!("{line}"); line = String::from("     "); }
                line += &format!(" {pc:08X}:{op:08X}");
            }
            crate::dlog!("{line}");
            for row in 0..4 {
                let r: Vec<String> = (0..8).map(|k| { let n = row * 8 + k; format!("r{n:02} {:08X}", i.regs[n]) }).collect();
                crate::dlog!("PS2:   IOP {}", r.join(" "));
            }
            let io: Vec<String> = h.iop_ring.iter().map(|&(a, v, w)| format!("{}{a:08X}={v:08X}", if w { "W " } else { "R " })).collect();
            crate::dlog!("PS2:   recent IOP I/O: {}", io.join(" "));
        }
        let io: Vec<String> = h.io_ring.iter().map(|&(a, v, w)| format!("{}{a:08X}={v:08X}", if w { "W " } else { "R " })).collect();
        if !io.is_empty() { crate::dlog!("PS2:   recent EE I/O: {}", io.join(" ")); }
        // the GS frame recording: at every report (gs_frame.bin, overwritten)
        let _ = gs_rec;
        self.gs_rec_due = true;
    }
}

impl Ps2System {
    /// PS2_REC_JUNK: a frame's recording ends; keep it as the previous one, or, if junk
    /// showed in the GS during it, write previous + this frame and stop
    fn rec_junk_frame(&mut self) {
        let Some((state, qs)) = self.hw.gs.rec.take() else { return };
        let sides = std::mem::take(&mut self.hw.gs.rec_sides);
        let vif = self.hw.vif_rec.take();
        if !std::mem::take(&mut self.hw.gs.junk) {
            self.rec_prev = Some(((state, qs, sides), vif));
            self.gs_rec_due = true;
            return;
        }
        self.rec_junk_done = true;
        let ((s0, mut q0, mut sd0), v0) = self.rec_prev.take().unwrap_or(((state.clone(), Vec::new(), Vec::new()), None));
        let off = q0.len() as u64;
        // (each recording starts on PATH3's side unless it begins with (0, 1))
        let start = if sides.first() == Some(&(0, 1)) { 1 } else { 0 };
        if sd0.last().map_or(0, |s| s.1) != start { sd0.push((off, start)); }
        sd0.extend(sides.into_iter().filter(|s| s.0 != 0).map(|(i, s)| (i + off, s)));
        q0.extend(qs);
        if let Some(d) = crate::common::debug_log::data_dir() {
            let dir = d.join("GD_EMU").join("PS2");
            let _ = std::fs::write(dir.join("gs_frame.bin"), gs::frame_file(&s0, &q0, &sd0, &self.hw.gs.pregs));
            if let (Some((vs, mut ve)), Some((_, e1))) = (v0, vif) {
                ve.extend(e1);
                let _ = std::fs::write(dir.join("vif1_frame.bin"), hw::vif_frame_file(&vs, &ve));
            }
        }
        crate::dlog!("PS2: junk in the GS (FRAME with a bad pixel format) at frame {}: frames {}-{} recorded ({} GS quadwords)",
            self.current_frame, self.current_frame.saturating_sub(1), self.current_frame, q0.len());
        self.report();
    }
}

/// PS2_REC_JUNK=1: record every frame; save the two frames where junk first reaches the GS
fn gs_trace_env() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var_os("GS_TRACE").is_some())
}

fn rec_junk() -> bool {
    static R: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *R.get_or_init(|| std::env::var("PS2_REC_JUNK").is_ok_and(|v| v != "0"))
}

impl System for Ps2System {
    fn run_frame(&mut self, input: u32) {
        let t_frame = std::time::Instant::now();
        self.set_input(input);
        // the GS's drawing half on its own thread, unless debugging needs it here (in order
        // with the emulation's own logging)
        let gs_here = gs_trace_env() || crate::common::cpu::r5900::tl_on() || gs::xfer_logging() || rec_junk();
        self.hw.gs.use_thread(gs::thread_on() && !gs_here);
        if std::mem::take(&mut self.gs_rec_due) {
            self.hw.vu1_sync_all(mtvu::W_OTHER);
            self.hw.gs.flush();
            let cfg = bincode::config::standard().with_fixed_int_encoding();
            if let Ok(state) = bincode::serde::encode_to_vec(&self.hw.gs, cfg) {
                self.hw.gs.rec = Some((state, Vec::new()));
                // (the recorded state starts on PATH3's side)
                self.hw.gs.rec_sides = if self.hw.gs.side_now() == 1 { vec![(0, 1)] } else { Vec::new() };
                self.gs_rec_left = if rec_junk() { 1 } else { 2 };
            }
            let h = &self.hw;
            if let Ok(state) = bincode::serde::encode_to_vec((&h.vif1, &h.vu1, &h.vu1_code, &h.vu1_data), cfg) {
                self.hw.vif_rec = Some((state, Vec::new()));
            }
        }
        let lines = field_lines(self.hw.gs.pregs[gs::SMODE2], self.hw.gs.field);
        for line in 0..lines { self.run_line(line); }
        // VU1 on its own thread: done with the work queued by the last frame's end (all of
        // it with PS2_MTVU_LAG=0, or when this frame ends a recording or reports)
        if self.hw.gs.rec.is_some() {
            self.hw.vu1_sync_all(mtvu::W_FRAME);
        } else if !mtvu::lag() {
            self.hw.vu1_sync_for(mtvu::W_FRAME);
        } else {
            self.hw.vu1_frame_end();
        }
        // a frame being recorded ends here
        // (two vsyncs: a 30 fps game draws some passes on one and some on the other)
        if self.hw.gs.rec.is_some() {
            self.gs_rec_left = self.gs_rec_left.saturating_sub(1);
            if self.gs_rec_left == 0 {
                if rec_junk() && !self.rec_junk_done {
                    self.rec_junk_frame();
                } else {
                // (a frame that sent the GS nothing - a hung game - keeps the last recording
                // that did, VIF1's with it)
                let mut keep = true;
                if let Some((state, qs)) = self.hw.gs.rec.take() {
                    keep = !qs.is_empty();
                    if let Some(d) = crate::common::debug_log::data_dir().filter(|_| keep) {
                        let file = gs::frame_file(&state, &qs, &std::mem::take(&mut self.hw.gs.rec_sides), &self.hw.gs.pregs);
                        let _ = std::fs::write(d.join("GD_EMU").join("PS2").join("gs_frame.bin"), file);
                        crate::dlog!("PS2: GS / VIF1 frame recorded at frame {} ({} GS quadwords)", self.current_frame, qs.len());
                    }
                    self.hw.gs.rec_sides.clear();
                }
                if let Some((state, ev)) = self.hw.vif_rec.take() {
                    if let Some(d) = crate::common::debug_log::data_dir().filter(|_| keep) {
                        let _ = std::fs::write(d.join("GD_EMU").join("PS2").join("vif1_frame.bin"), hw::vif_frame_file(&state, &ev));
                    }
                }
                }
            }
        }
        // cheats, once a frame (writes tell the JIT, in case one patches code)
        if !self.cheats.is_empty() {
            self.cheats.apply(&mut self.hw.ram, &mut |pa| crate::common::cpu::r5900::jit::note_write(pa));
        }
        let (w, h, field) = self.hw.gs.display_queued(&mut self.frame);
        let mode = deint::env_mode().unwrap_or(self.deint_mode);
        let fields = deint::field_mode(self.hw.gs.pregs[2], h);
        self.size = self.deint.apply(&mut self.frame, w, h, field, fields, mode);
        self.host_ns[3] += t_frame.elapsed().as_nanos() as u64;
        self.hw.sio2.card_out = self.hw.sio2.card_out.saturating_sub(1);
        if debug() && self.current_frame % 300 == 299 { self.report(); }
        if self.current_frame % 300 == 299 {
            if let Some(d) = crate::common::debug_log::data_dir() {
                crate::common::cpu::r5900::value_trace_dump(&d.join("GD_EMU").join("PS2").join("value_trace.txt"));
            }
        }
        // PS2_REC_EVERY=n: record gs_frame.bin / vif1_frame.bin every n frames too (the last
        // one before quitting is kept), to catch a short-lived glitch
        if rec_junk() && !self.rec_junk_done && self.hw.gs.rec.is_none() { self.gs_rec_due = true; }
        if let Some(n) = rec_every() {
            if self.current_frame % n == n - 1 && self.hw.gs.rec.is_none() { self.gs_rec_due = true; }
        }
        self.current_frame += 1;
    }

    fn framebuffer(&self) -> &[u8] { &self.frame }

    fn display_info(&self) -> DisplayInfo {
        let (w, h) = self.size;
        DisplayInfo {
            buffer_width: w as i32,
            buffer_height: h as i32,
            visible_x: 0,
            visible_y: 0,
            visible_width: w as i32,
            visible_height: h as i32,
            target_aspect_ratio: 4.0 / 3.0,
            ..Default::default()
        }
    }

    fn drain_audio(&mut self) -> Vec<f32> { std::mem::take(&mut self.hw.spu2.out) }
    fn sample_rate(&self) -> u32 { 48_000 }
    /// The DualShock 2s, mapped like the PS1's pads (B = Cross, A = Circle, X = Square,
    /// Y = Triangle, L / R = L1 / R1, Z = L2, extras R2 / L3 / R3 / Analog); a pressed
    /// button reads full pressure.
    fn set_input(&mut self, input: u32) {
        let ext = self.ext;
        let pads = input::pads(input, ext);
        for k in 0..2 {
            let p = &pads[k];
            let [r2b, l3b, r3b, anb] = if k == 0 {
                [input::EXT_P1_R2, input::EXT_P1_L3, input::EXT_P1_R3, input::EXT_P1_ANALOG]
            } else {
                [input::EXT_P2_R2, input::EXT_P2_L3, input::EXT_P2_R3, input::EXT_P2_ANALOG]
            };
            let (r2, l3, r3) = (ext & r2b != 0, ext & l3b != 0, ext & r3b != 0);
            let analog_btn = ext & anb != 0;
            let pad = &mut self.hw.sio2.pads[k];
            if analog_btn && !self.analog_held[k] { pad.analog_button(); }
            self.analog_held[k] = analog_btn;
            let dir = crate::ps1::stick_or_dpad(pad.analog, pad.axes, [p.up, p.right, p.down, p.left]);
            let bits = [
                (p.coin, 0), (l3, 1), (r3, 2), (p.start, 3), (dir[0], 4), (dir[1], 5), (dir[2], 6), (dir[3], 7),
                (p.z, 8), (r2, 9), (p.l, 10), (p.r, 11), (p.y, 12), (p.a, 13), (p.b, 14), (p.x, 15),
            ];
            let mut v = 0u16;
            for (on, b) in bits { if on { v |= 1 << b; } }
            pad.buttons = !v;
            // right, left, up, down, triangle, circle, cross, square, L1, R1, L2, R2
            let order = [5, 7, 4, 6, 12, 13, 14, 15, 10, 11, 8, 9];
            pad.pressures = order.map(|b| if v >> b & 1 != 0 { 0xFF } else { 0 });
        }
    }

    fn set_extra_input(&mut self, ext: u32) { self.ext = ext; }

    fn memory_card(&self) -> Option<Vec<u8>> {
        self.hw.sio2.cards[0].as_ref().map(|c| c.data.clone())
    }

    /// Slot 1's card (an empty / wrong-sized image: a blank card). A swap takes the old
    /// card out for a second first.
    fn insert_memory_card(&mut self, data: &[u8], swap: bool) -> bool {
        let c = memcard::MemCard::new(data);
        if let Some(info) = memcard::summary(&c.data) { println!("PS2: memory card 1 put in ({})", info.join(", ")); }
        self.hw.sio2.cards[0] = Some(c);
        if swap { self.hw.sio2.card_out = 60; }
        true
    }

    fn memory_card_dirty(&mut self) -> bool {
        self.hw.sio2.cards[0].as_mut().is_some_and(|c| std::mem::take(&mut c.dirty))
    }

    fn set_analog(&mut self, port: usize, sticks: [u8; 4]) {
        if let Some(p) = self.hw.sio2.pads.get_mut(port) {
            let [lx, ly, rx, ry] = sticks;
            p.axes = [rx, ry, lx, ly];
        }
    }

    fn rumble(&self, port: usize) -> (u8, u8) {
        self.hw.sio2.pads.get(port).map_or((0, 0), |p| (if p.small { 0xFF } else { 0 }, p.large))
    }

    fn prepare_save_state(&mut self) { self.hw.vu1_sync_all(mtvu::W_OTHER); }

    fn save_state(&self) -> Vec<u8> {
        if self.hw.mt.as_deref().is_some_and(|m| !m.idle) {
            crate::dlog!("PS2: save state while VU1's thread still has work (prepare_save_state wasn't called): the state may be torn");
        }
        let s = (&self.ee, &self.iop, &self.hw, self.iop_owed, self.current_frame);
        crate::arcade::state::encode(&self.save_filename, STATE_VERSION, &s)
    }

    fn load_state(&mut self, data: &[u8]) -> Result<(), String> {
        let (mut ee, iop, mut hw, owed, frame): (R5900, R3000, Hw, i64, u64) =
            crate::arcade::state::decode(&self.save_filename, STATE_VERSION, data)?;
        hw.bios = std::mem::take(&mut self.hw.bios);
        hw.debug = self.hw.debug;
        hw.cdvd.disc = self.hw.cdvd.disc.take();
        // the cards in the slots stay (a state doesn't carry card images)
        for k in 0..2 {
            let old = self.hw.sio2.cards[k].take();
            hw.sio2.cards[k] = match (old, hw.sio2.cards[k].take()) {
                (Some(mut c), Some(saved)) => { c.term = saved.term; Some(c) }
                (old, _) => old,
            };
        }
        ee.rebuild_tlb();
        self.ee = ee;
        self.iop = iop;
        self.hw = hw;
        self.iop_owed = owed;
        self.current_frame = frame;
        Ok(())
    }

    fn load_sram(&mut self, _data: &[u8]) {}
    fn get_sram(&self) -> Option<&[u8]> { None }

    fn reset(&mut self) {
        let bios = std::mem::take(&mut self.hw.bios);
        let debug = self.hw.debug;
        let cards = std::mem::take(&mut self.hw.sio2.cards);
        let disc = self.hw.cdvd.disc.take();
        let (dt, dvd, serial) = (self.hw.cdvd.disc_type, self.hw.cdvd.dvd, self.hw.cdvd.serial.clone());
        self.hw = Hw::new(bios);
        self.hw.debug = debug;
        self.hw.sio2.cards = cards;
        self.hw.cdvd.disc = disc;
        (self.hw.cdvd.disc_type, self.hw.cdvd.dvd, self.hw.cdvd.serial) = (dt, dvd, serial);
        self.reset_cpus();
        if debug { self.ee.set_trace(true); }
    }

    fn has_battery(&self) -> bool { false }

    fn set_cheat_codes(&mut self, codes: &[String]) -> Option<Vec<String>> { Some(self.cheats.set(codes)) }

    fn supports_cheats(&mut self) -> bool { true }

    fn set_option(&mut self, key: &str, value: i64) {
        if key == "deinterlace" { self.deint_mode = (value.clamp(0, 2)) as u8; }
        if key == "ee_jit" { self.jit_on = value != 0 && !crate::common::cpu::r5900::watching(); }
        if key == "debug_report" {
            if value != 0 { crate::dlog!("PS2 core: patch {PATCH} (INT0 {:?}, VU stalls {})", int0_mode(), if vu::pcsx2_stalls() { "pcsx2" } else { "old" }); }
            DEBUG.store(value != 0, std::sync::atomic::Ordering::Relaxed);
            self.hw.debug = value != 0;
            self.ee.set_trace(value != 0);
            self.iop.set_trace(value != 0);
        }
    }

    fn save_battery_path(&self) -> &str { &self.save_path }
    fn save_filename(&self) -> &str { &self.save_filename }
    fn save_state_path(&self) -> &str { &self.save_path }
    fn power_on(&mut self) {}
    fn power_off(&mut self) {}
    fn is_sram_dirty(&self) -> bool { false }
    fn clear_sram_dirty(&mut self) {}
    fn get_current_frame(&self) -> i64 { self.current_frame as i64 }

    fn frame_time_usec(&self) -> i64 { (LINES as u64 * EE_PER_LINE as u64 * 1_000_000 / EE_HZ) as i64 }
}

/// PS2_IOP_WINDOW: a profile of the IOP between two addresses
#[derive(Default)]
struct IopWindow {
    start: u32,
    stop: u32,
    on: bool,
    /// times logged so far (the first few windows only)
    shown: u32,
    from: (u64, u32),
    steps: u64,
    idle: u64,
    blocks: std::collections::HashMap<u32, u64>,
    /// stack pointers by 4 KB: which threads ran
    stacks: std::collections::HashMap<u32, u64>,
    /// the order threads ran in (stack 4 KB pages, each change)
    order: Vec<u32>,
    /// on thread stacks (sp >= 10000h): exact pcs and the ra values seen
    pcs: std::collections::HashMap<u32, u64>,
    ras: std::collections::HashMap<u32, u64>,
}

impl IopWindow {
    fn step(&mut self, pc: u32, sp: u32, ra: u32, frame: u64, line: u32) {
        if self.shown >= 4 { return; }
        if !self.on {
            if pc == self.start { self.on = true; self.from = (frame, line); }
            else { return; }
        }
        if pc == self.stop {
            let mut v: Vec<_> = self.blocks.iter().map(|(&a, &n)| (n, a)).collect();
            v.sort_unstable_by(|x, y| y.cmp(x));
            let top: Vec<String> = v.iter().take(24).map(|(n, a)| format!("{a:X}:{n}")).collect();
            let mut st: Vec<_> = self.stacks.iter().map(|(&a, &n)| (n, a)).collect();
            st.sort_unstable_by(|x, y| y.cmp(x));
            let st: Vec<String> = st.iter().map(|(n, a)| format!("{a:X}:{n}")).collect();
            let ord: Vec<String> = self.order.iter().take(64).map(|a| format!("{a:X}")).collect();
            crate::dlog!("PS2: IOP window {:X}->{:X}: frame {} line {} to frame {} line {}, {} steps, {} idle cycles",
                self.start, self.stop, self.from.0, self.from.1, frame, line, self.steps, self.idle);
            crate::dlog!("PS2:   window blocks: {}", top.join(" "));
            crate::dlog!("PS2:   window stacks: {} | order: {}", st.join(" "), ord.join(" "));
            let top = |m: &std::collections::HashMap<u32, u64>, n: usize| {
                let mut v: Vec<_> = m.iter().map(|(&a, &k)| (k, a)).collect();
                v.sort_unstable_by(|x, y| y.cmp(x));
                v.iter().take(n).map(|(k, a)| format!("{a:X}:{k}")).collect::<Vec<_>>().join(" ")
            };
            crate::dlog!("PS2:   window thread pcs: {}", top(&self.pcs, 48));
            crate::dlog!("PS2:   window thread ras: {}", top(&self.ras, 24));
            let shown = self.shown + 1;
            *self = IopWindow { start: self.start, stop: self.stop, shown, ..Default::default() };
            return;
        }
        self.steps += 1;
        *self.blocks.entry(pc & 0x1F_FFC0).or_insert(0) += 1;
        let page = sp & 0x1F_F000;
        *self.stacks.entry(page).or_insert(0) += 1;
        if self.order.last() != Some(&page) && self.order.len() < 256 { self.order.push(page); }
        if sp & 0x1F_FFFF >= 0x1_0000 {
            *self.pcs.entry(pc & 0x1F_FFFF).or_insert(0) += 1;
            *self.ras.entry(ra & 0x1F_FFFF).or_insert(0) += 1;
        }
    }
}
