//! Toshiba / Sony R5900 "Emotion Engine" core (PS2, 294.912 MHz): MIPS III plus some MIPS
//! IV, 128-bit general registers with the MMI SIMD instructions (`mmi.rs`), COP0 with a
//! 48-entry TLB, the non-IEEE single-precision FPU (`fpu.rs`) and a 16 KB scratchpad.
//! Written from the EE Core user's / instruction manuals as summarised by ps2tek.
//!
//! - Branch delay as in `r3000`: `pc` is the instruction about to run, `next_pc` the one
//!   after; a branch rewrites `next_pc`. A *branch likely* that isn't taken skips its delay
//!   slot. There are no load delay slots.
//! - Registers are 128 bits. Ordinary instructions write the low 64 (32-bit results are
//!   sign-extended to 64) and leave the high 64 alone; MMI and LQ write all 128.
//!   LO / HI are 128 bits too: MULT1 / DIV1 and friends use their high halves.
//! - Addresses: KSEG0 (8000_0000) and KSEG1 (A000_0000) map straight to physical memory;
//!   KUSEG and KSEG2/3 go through the TLB, flattened into a 4 KB page table (`map`). A
//!   TLB entry with EntryLo0.S maps the scratchpad (16 KB, inside the CPU).
//! - Exceptions: TLB refill at base + 000, common at + 180, interrupt at + 200; base is
//!   8000_0000 or (Status.BEV) BFC0_0200. ERET returns from EPC, or ErrorEPC when ERL.
//! - Interrupts: Cause.IP2 = INTC (INT0), IP3 = DMAC (INT1), IP7 = Count / Compare; taken
//!   when Status IE, EIE, not EXL / ERL, and the IP bit unmasked.
//! - COP2 (VU0 in macro mode) is reached through the bus (`EeBus::cop2_*`), so the PS2 side
//!   owns the VU.
//! - Timing: one cycle an instruction (the EE dual-issues; this is a rough average).
//!   Caches aren't modelled: CACHE and SYNC do nothing.

// the PS2 system (stage 2) is the first user
#![allow(dead_code)]

use serde::{Deserialize, Serialize};

pub mod fpu;
pub mod jit;

/// Debugging: PS2_WATCH=address[,length[,value]] (hex, physical) logs every EE store and
/// DMA write there (only those writing `value` in the low 32 bits, if given); the JIT is
/// off while watching
pub fn watch() -> Option<(u32, u32)> { watch_cfg().map(|(a, l, _)| (a, l)) }

pub(crate) fn watch_cfg() -> Option<(u32, u32, Option<u32>)> {
    static W: std::sync::OnceLock<Option<(u32, u32, Option<u32>)>> = std::sync::OnceLock::new();
    *W.get_or_init(|| {
        let v = std::env::var("PS2_WATCH").ok()?;
        let hex = |x: &str| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok();
        let mut it = v.split(',');
        let a = hex(it.next()?)?;
        let l = it.next().and_then(hex).unwrap_or(4);
        let val = it.next().and_then(hex);
        Some((a & 0x1FFF_FFFF, l.max(1), val))
    })
}

pub fn watch_hit(pa: u32, n: u32) -> bool {
    match watch_cfg() { Some((a, l, _)) => pa < a + l && a < pa + n, None => false }
}

/// Debugging: PS2_VU1_SRC=qw[,w] (hex): the VIF notes which EE address each UNPACK writing
/// VU1 data quadword `qw` read its data from (only rows whose 4th word is `w`, if given),
/// and who last wrote that address: every EE store / DMA write is remembered per quadword
/// while this is on (`wr_note`). JIT off.
pub fn vu1_src() -> Option<u32> { vu1_src_cfg().map(|(q, _)| q) }

pub fn vu1_src_cfg() -> Option<(u32, Option<u32>)> {
    static W: std::sync::OnceLock<Option<(u32, Option<u32>)>> = std::sync::OnceLock::new();
    *W.get_or_init(|| {
        let v = std::env::var("PS2_VU1_SRC").ok()?;
        let hex = |x: &str| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok();
        let mut it = v.split(',');
        let q = it.next()?;
        let q = if q.trim() == "*" { u32::MAX } else { hex(q)? };
        // (a second field starting with ~ is a prefix for word 3: `vu1_src_w3_ok`)
        Some((q, it.next().filter(|x| !x.trim().starts_with('~')).and_then(hex)))
    })
}

/// PS2_VU1_SRC=*,~prefix: keep rows whose word 3, in hex, starts with the prefix (e.g.
/// ~4B0004 for float-magic ints 400h-4FFh); *,~>4B0000FF: word 3 above that value with
/// the same top byte (float-magic colours past 255)
pub fn vu1_src_w3_ok(w3: u32) -> bool {
    static W: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let p = W.get_or_init(|| {
        let v = std::env::var("PS2_VU1_SRC").ok()?;
        v.split(',').nth(1).map(|s| s.trim()).filter(|s| s.starts_with('~')).map(|s| s[1..].to_uppercase())
    });
    p.as_ref().is_none_or(|p| match p.strip_prefix('>') {
        // ~>hex: above that value, with the same top byte (float-magic ints past it)
        Some(h) => u32::from_str_radix(h, 16).is_ok_and(|v| w3 > v && w3 >> 24 == v >> 24),
        None => format!("{w3:08X}").starts_with(p.as_str()),
    })
}

/// PS2_VU1_SRC=qw|*,w3|*,prefix: a third field keeps only rows whose word 0, in hex,
/// starts with it (a float's sign / exponent / mantissa top: e.g. C47 for -768 to -1023.x)
pub fn vu1_src_w0_ok(w0: u32) -> bool {
    static W: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    let p = W.get_or_init(|| {
        let v = std::env::var("PS2_VU1_SRC").ok()?;
        v.split(',').nth(2).map(|s| s.trim().to_uppercase()).filter(|s| !s.is_empty())
    });
    p.as_ref().is_none_or(|p| format!("{w0:08X}").starts_with(p.as_str()))
}

/// A fixed (PS2_WATCH), source (PS2_VU1_SRC), pc (PS2_PC_LOG) or value (PS2_VALUE_TRACE)
/// watch is on: the JIT stays off
pub fn watching() -> bool { watch().is_some() || src_track() || pc_log().is_some() || value_trace().is_some() }

/// Debugging: PS2_VALUE_TRACE=v[,v...] (hex): EE stores whose low 32 bits are one of these,
/// and VIF1 / GIF DMA reads of quadwords whose low 32 bits are, anywhere in RAM, with the
/// frame, scan line, pc / channel addresses; the last `VT_MAX` go to
/// GD_EMU/PS2/value_trace.txt at each report (`value_trace_dump`). JIT off.
pub fn value_trace() -> Option<&'static [u32]> {
    static W: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    let v = W.get_or_init(|| {
        let Ok(v) = std::env::var("PS2_VALUE_TRACE") else { return Vec::new() };
        v.split(',').filter_map(|x| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok()).collect()
    });
    if v.is_empty() { None } else { Some(v.as_slice()) }
}

const VT_MAX: usize = 40_000;
static VT_LOG: std::sync::Mutex<std::collections::VecDeque<String>> = std::sync::Mutex::new(std::collections::VecDeque::new());
/// The frame and scan line now (set by the PS2 system each line)
pub static VT_FRAME: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static VT_LINE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// `v` is a traced value: keep `line()` with the frame and scan line
pub fn value_trace_note(v: u32, line: impl FnOnce() -> String) {
    let Some(vals) = value_trace() else { return };
    if !vals.contains(&v) { return; }
    use std::sync::atomic::Ordering::Relaxed;
    let s = format!("f{} l{:3} {}", VT_FRAME.load(Relaxed), VT_LINE.load(Relaxed), line());
    if let Ok(mut l) = VT_LOG.lock() {
        if l.len() >= VT_MAX { l.pop_front(); }
        l.push_back(s);
    }
}

/// Write the kept value-trace lines to `path`
pub fn value_trace_dump(path: &std::path::Path) {
    if value_trace().is_none() { return; }
    if let Ok(l) = VT_LOG.lock() {
        let mut out = String::new();
        for x in l.iter() { out += x; out.push('\n'); }
        let _ = std::fs::write(path, out);
    }
}

/// Debugging: PS2_PC_LOG=pc[,pc...] (hex, virtual) counts every time the EE runs each of
/// these addresses and keeps the first 4 and the last 4 hits: COP0 Status / Cause, the
/// main registers and the cycle (printed in each report, `pc_log_take`). JIT off.
pub fn pc_log() -> Option<&'static [u32]> {
    static W: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    let v = W.get_or_init(|| {
        let Ok(v) = std::env::var("PS2_PC_LOG") else { return Vec::new() };
        v.split(',').filter_map(|x| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok()).collect()
    });
    if v.is_empty() { None } else { Some(v.as_slice()) }
}

struct PcHits { pc: u32, n: u64, first: Vec<String>, last: std::collections::VecDeque<String> }

static PC_HITS: std::sync::Mutex<Vec<PcHits>> = std::sync::Mutex::new(Vec::new());

/// `pc` is one of PS2_PC_LOG's: count it, keep `line()` if it's among the first / last 4
fn pc_log_note(pc: u32, line: impl FnOnce() -> String) {
    let Some(l) = pc_log() else { return };
    if !l.contains(&pc) { return; }
    let Ok(mut h) = PC_HITS.lock() else { return };
    let k = match h.iter().position(|e| e.pc == pc) {
        Some(k) => k,
        None => { h.push(PcHits { pc, n: 0, first: Vec::new(), last: Default::default() }); h.len() - 1 }
    };
    let e = &mut h[k];
    e.n += 1;
    if e.first.len() < 4 { e.first.push(line()); } else {
        if e.last.len() >= 4 { e.last.pop_front(); }
        e.last.push_back(line());
    }
}

/// PS2_PC_LOG's counts and kept hits, in the order the addresses were given
pub fn pc_log_take() -> Vec<String> {
    let mut out = Vec::new();
    let (Some(l), Ok(h)) = (pc_log(), PC_HITS.lock()) else { return out };
    for &pc in l {
        match h.iter().find(|e| e.pc == pc) {
            None => out.push(format!("{pc:08X}: never run")),
            Some(e) => {
                out.push(format!("{pc:08X}: run {} times", e.n));
                for x in e.first.iter().chain(e.last.iter()) { out.push(format!("  {x}")); }
            }
        }
    }
    out
}

/// Source tracking (who wrote each quadword, where DMA data came from) is on: PS2_VU1_SRC,
/// or PS2_GS_XFER (each logged GS upload names its EE source and that memory's writer)
pub fn src_track() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| vu1_src().is_some() || std::env::var_os("PS2_GS_XFER").is_some())
}

/// Who last wrote each quadword: RAM (32 MB) then the scratchpad (16 KB)
const WR_SPR: usize = 0x20_0000;
fn writers() -> Option<&'static Vec<std::sync::atomic::AtomicU64>> {
    static T: std::sync::OnceLock<Option<Vec<std::sync::atomic::AtomicU64>>> = std::sync::OnceLock::new();
    T.get_or_init(|| src_track().then(|| (0..WR_SPR + 0x400).map(|_| std::sync::atomic::AtomicU64::new(0)).collect())).as_ref()
}

/// Writer kinds
pub const WR_EE: u64 = 1;
pub const WR_DMA: u64 = 2;
pub const WR_SPR_FROM: u64 = 3;

fn wr_index(a: u32) -> usize {
    if a & 0x8000_0000 != 0 { WR_SPR + (a as usize >> 4 & 0x3FF) } else { a as usize >> 4 & (WR_SPR - 1) }
}

/// Remember who wrote the quadword at `a` (physical; 8000_0000 | offset = scratchpad)
#[inline]
pub fn wr_note(a: u32, pc: u32, ra: u32, kind: u64) {
    if let Some(t) = writers() {
        t[wr_index(a)].store((pc as u64) << 32 | ((ra >> 2) as u64 & 0x3FFF_FFFF) << 2 | kind, std::sync::atomic::Ordering::Relaxed);
    }
}

/// A raw writer entry (for copies: SPR_FROM keeps the scratchpad writer)
pub fn wr_get(a: u32) -> u64 { writers().map_or(0, |t| t[wr_index(a)].load(std::sync::atomic::Ordering::Relaxed)) }

pub fn wr_set_raw(a: u32, v: u64) { if let Some(t) = writers() { t[wr_index(a)].store(v, std::sync::atomic::Ordering::Relaxed); } }

/// The writer of `a` as text
pub fn wr_describe(a: u32) -> String {
    let v = wr_get(a);
    let (pc, ra, kind) = ((v >> 32) as u32, ((v >> 2) as u32 & 0x3FFF_FFFF) << 2, v & 3);
    match kind {
        WR_EE => format!("last EE store pc {pc:08X} ra {ra:08X}"),
        WR_DMA => "last written by DMA".to_string(),
        WR_SPR_FROM => format!("copied by SPR_FROM; scratchpad written by pc {pc:08X} ra {ra:08X}"),
        _ => "never written since boot".to_string(),
    }
}

static SRC_LOG: std::sync::Mutex<std::collections::VecDeque<String>> = std::sync::Mutex::new(std::collections::VecDeque::new());

/// PS2_VU1_SRC: keep a line about where a VU1 quadword came from (last 48)
pub fn src_log(s: String) {
    if let Ok(mut l) = SRC_LOG.lock() {
        if l.len() >= 48 { l.pop_front(); }
        l.push_back(s);
    }
}

static REF_LOG: std::sync::Mutex<Vec<(u32, String)>> = std::sync::Mutex::new(Vec::new());

/// Source tracking: a VIF1 REF tag points at memory the game never wrote (only the
/// kernel's boot clear). One line per tag writer pc (first 24), with a count
pub fn ref_log(key: u32, s: String) {
    if let Ok(mut l) = REF_LOG.lock() {
        if let Some(e) = l.iter_mut().find(|e| e.0 == key) { e.1 = s; return; }
        if l.len() < 24 { l.push((key, s)); }
    }
}

pub fn ref_take() -> Vec<String> {
    REF_LOG.lock().map(|l| l.iter().map(|e| e.1.clone()).collect()).unwrap_or_default()
}

/// Memory at `a` was never written by the game: nothing, or only kernel code (pc 8xxx_xxxx)
pub fn wr_untouched(a: u32) -> bool {
    let v = wr_get(a);
    v & 3 == 0 || (v & 3 == WR_EE && (v >> 32) as u32 >= 0x8000_0000)
}

pub fn src_take() -> Vec<String> {
    SRC_LOG.lock().map(|l| l.iter().cloned().collect()).unwrap_or_default()
}

/// The value filter passes `v`
pub fn watch_value(v: u128) -> bool {
    match watch_cfg() { Some((_, _, Some(x))) => v as u32 == x, _ => true }
}

static WATCH_LOG: std::sync::Mutex<std::collections::VecDeque<String>> = std::sync::Mutex::new(std::collections::VecDeque::new());

/// Keep a watch hit (the last 64 are kept, see `watch_take`)
pub fn watch_log(s: String) {
    if let Ok(mut l) = WATCH_LOG.lock() {
        if l.len() >= 64 { l.pop_front(); }
        l.push_back(s);
    }
}

/// The watch hits kept so far
pub fn watch_take() -> Vec<String> {
    WATCH_LOG.lock().map(|l| l.iter().cloned().collect()).unwrap_or_default()
}

/// A hit counts (always: the log keeps the last ones)
pub fn watch_note() -> bool { true }

/// Set when the EE starts a DMA channel: the EE's slice ends after the current block /
/// instruction so the DMA runs within a few cycles, as on hardware. The PS2 BIOS copies a
/// font CLUT into a shared buffer, starts a VIF1 DMA from it and overwrites the buffer
/// ~40 cycles later: a DMA that waited for the slice's end read the next upload's data
/// Debugging: EE reads of VU0's status (CFC2 16): how many, and the first 8 places
/// (pc, ra, frame line count `VT_FRAME`) — they turn off VU0's lazy sticky bits
pub static STATUS_READS: std::sync::Mutex<(u64, Vec<(u32, u32, u64)>)> = std::sync::Mutex::new((0, Vec::new()));
pub fn status_read_note(pc: u32, ra: u32) {
    if let Ok(mut s) = STATUS_READS.lock() {
        s.0 += 1;
        if s.1.len() < 8 && !s.1.iter().any(|x| x.0 == pc) { s.1.push((pc, ra, VT_FRAME.load(std::sync::atomic::Ordering::Relaxed))); }
    }
}

pub static SLICE_BREAK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn request_slice_break() { SLICE_BREAK.store(true, std::sync::atomic::Ordering::Relaxed); }

/// The slice should end now (clears the request)
#[inline]
pub fn slice_break() -> bool {
    SLICE_BREAK.load(std::sync::atomic::Ordering::Relaxed) && SLICE_BREAK.swap(false, std::sync::atomic::Ordering::Relaxed)
}

/// Debugging timeline (PS2_DMA_TL=1, or PS2_GS_XFER and PS2_WATCH both set; also D_STAT
/// reads / writes and DMA channel ends; printed at an EE crash too): EE stores into the watched
/// range, the EE's VIF1 / GIF DMA register writes, VIF1 / GIF DMA tags, DMA reads from the
/// watched range, kept in order with the EE cycle; the last 1000 are printed when a logged
/// GS upload starts or ends (`tl_flush`)
pub static NOW: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
pub static NOW_PC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

pub fn tl_on() -> bool {
    static T: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *T.get_or_init(|| std::env::var_os("PS2_DMA_TL").is_some()
        || (src_track() && watch().is_some() && std::env::var_os("PS2_GS_XFER").is_some()))
}

pub fn set_now(c: u64) { NOW.store(c, std::sync::atomic::Ordering::Relaxed); }

static TL: std::sync::Mutex<std::collections::VecDeque<String>> = std::sync::Mutex::new(std::collections::VecDeque::new());

/// PS2_DMA_TL_SKIP=word[,word...]: leave out events containing any of these (e.g.
/// SPR_FROM,SPR_TO); PS2_DMA_TL_N=n: keep the last n events (default 1000)
fn tl_filter() -> &'static (Vec<String>, usize) {
    static F: std::sync::OnceLock<(Vec<String>, usize)> = std::sync::OnceLock::new();
    F.get_or_init(|| {
        let skip = std::env::var("PS2_DMA_TL_SKIP").map(|v| v.split(',').map(|w| w.trim().to_string()).filter(|w| !w.is_empty()).collect()).unwrap_or_default();
        let n = std::env::var("PS2_DMA_TL_N").ok().and_then(|v| v.parse().ok()).unwrap_or(1000);
        (skip, n)
    })
}

pub fn tl(s: &str) {
    let (skip, n) = tl_filter();
    if skip.iter().any(|w| s.contains(w.as_str())) { return; }
    if let Ok(mut l) = TL.lock() {
        if l.len() >= *n { l.pop_front(); }
        l.push_back(format!("T {:>11} {}", NOW.load(std::sync::atomic::Ordering::Relaxed), s));
    }
}

/// Print the kept timeline
pub fn tl_flush() {
    if let Ok(mut l) = TL.lock() {
        for s in l.drain(..) { crate::dlog!("{}", s); }
    }
}
mod mmi;
#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub use fpu::{ps2_add, ps2_div, ps2_mul, ps2_sub, to_f64, from_f64};

/// Physical addresses (29 bits).
pub trait EeBus {
    fn read8(&mut self, pa: u32) -> u8;
    fn read16(&mut self, pa: u32) -> u16;
    fn read32(&mut self, pa: u32) -> u32;
    fn read64(&mut self, pa: u32) -> u64 { self.read32(pa) as u64 | (self.read32(pa + 4) as u64) << 32 }
    fn read128(&mut self, pa: u32) -> u128 { self.read64(pa) as u128 | (self.read64(pa + 8) as u128) << 64 }
    fn write8(&mut self, pa: u32, v: u8);
    fn write16(&mut self, pa: u32, v: u16);
    fn write32(&mut self, pa: u32, v: u32);
    fn write64(&mut self, pa: u32, v: u64) { self.write32(pa, v as u32); self.write32(pa + 4, (v >> 32) as u32); }
    fn write128(&mut self, pa: u32, v: u128) { self.write64(pa, v as u64); self.write64(pa + 8, (v >> 64) as u64); }
    fn fetch32(&mut self, pa: u32) -> u32 { self.read32(pa) }
    /// For the JIT: where RAM (and ROM) are in host memory
    fn jit_mem(&mut self) -> Option<jit::JitMem> { None }
    /// After a store to I/O: if it changed the interrupt controllers, the INT0 / INT1
    /// lines now (they drop at once when software acknowledges)
    fn irq_lines(&mut self) -> Option<(bool, bool)> { None }
    /// A load from `pa` saw an interrupt that hasn't reached the CPU yet: take it now
    /// (after this instruction)
    fn int0_on_read(&mut self, _pa: u32) -> bool { false }
    /// BC0F / BC0T test CPCOND0 (the DMAC: all channels named in D_PCR finished)
    fn cpcond0(&mut self) -> bool { true }
    /// A COP2 (VU0 macro mode) instruction other than LQC2 / SQC2: QMFC2 / QMTC2 / CFC2 /
    /// CTC2 read and write `gpr`. Returns extra cycles.
    fn cop2_op(&mut self, op: u32, gpr: &mut [u128; 32]) -> u32 { let _ = (op, gpr); 0 }
    /// BC2F / BC2T test this (VU0 running)
    fn cop2_cond(&mut self) -> bool { false }
    fn cop2_vf_read(&mut self, reg: u32) -> u128 { let _ = reg; 0 }
    fn cop2_vf_write(&mut self, reg: u32, v: u128) { let _ = (reg, v); }
    /// VU0 FMAC macro ops inline in the EE JIT: where the registers are in the struct
    /// `vu0_ready` points at (None: not inline)
    fn vu0_layout() -> Option<jit::Vu0Layout> where Self: Sized { None }
    /// An FMAC macro op's (kind 0-4 ADD SUB MUL MADD MSUB, source 0-3 bc Q I vector, to
    /// ACC), or None
    fn vu0_fmac_class(op: u32) -> Option<(u8, u8, bool)> where Self: Sized { let _ = op; None }
    /// VU0 settled (an FMAC macro op may go straight in): its address; else null
    fn vu0_ready(&mut self) -> *mut u8 { std::ptr::null_mut() }
}

// COP0 registers
pub const INDEX: usize = 0;
pub const RANDOM: usize = 1;
pub const ENTRYLO0: usize = 2;
pub const ENTRYLO1: usize = 3;
pub const CONTEXT: usize = 4;
pub const PAGEMASK: usize = 5;
pub const WIRED: usize = 6;
pub const BADVADDR: usize = 8;
pub const COUNT: usize = 9;
pub const ENTRYHI: usize = 10;
pub const COMPARE: usize = 11;
pub const STATUS: usize = 12;
pub const CAUSE: usize = 13;
pub const EPC: usize = 14;
pub const PRID: usize = 15;
pub const CONFIG: usize = 16;
pub const BADPADDR: usize = 23;
pub const ERROREPC: usize = 30;

// exception codes
pub const EXC_INT: u32 = 0;
pub const EXC_MOD: u32 = 1;
pub const EXC_TLBL: u32 = 2;
pub const EXC_TLBS: u32 = 3;
pub const EXC_ADEL: u32 = 4;
pub const EXC_ADES: u32 = 5;
pub const EXC_SYSCALL: u32 = 8;

/// EE syscalls by number (v1 + 128), for the speed report (`syscall_top`)
static SYSCALLS: [std::sync::atomic::AtomicU64; 256] = [const { std::sync::atomic::AtomicU64::new(0) }; 256];

/// The most frequent syscalls since the last call: (number, count), and the total
pub fn syscall_top(n: usize) -> (Vec<(i32, u64)>, u64) {
    let mut v: Vec<(i32, u64)> = (0..256).map(|k| (k as i32 - 128, SYSCALLS[k].swap(0, std::sync::atomic::Ordering::Relaxed))).filter(|x| x.1 > 0).collect();
    let total = v.iter().map(|x| x.1).sum();
    v.sort_by_key(|x| std::cmp::Reverse(x.1));
    v.truncate(n);
    (v, total)
}
pub const EXC_BREAK: u32 = 9;
pub const EXC_RI: u32 = 10;
pub const EXC_CPU: u32 = 11;
pub const EXC_OV: u32 = 12;
pub const EXC_TRAP: u32 = 13;

pub const ST_IE: u32 = 1;
pub const ST_EXL: u32 = 1 << 1;
pub const ST_ERL: u32 = 1 << 2;
pub const ST_EIE: u32 = 1 << 16;
pub const ST_EDI: u32 = 1 << 17;
pub const ST_BEV: u32 = 1 << 22;
pub const ST_CU1: u32 = 1 << 29;

/// Cause.IP bits: INTC, DMAC, the COP0 timer
pub const IP_INT0: u32 = 1 << 10;
pub const IP_INT1: u32 = 1 << 11;
pub const IP_TIMER: u32 = 1 << 15;

const TRACE_LEN: usize = 256;

// page-table entry flags (the low 12 bits; the high 20 are the physical page)
const PG_MAPPED: u32 = 1;
const PG_VALID: u32 = 2;
const PG_DIRTY: u32 = 4;
const PG_SCRATCH: u32 = 8;

#[derive(Clone, Copy, Default, Serialize, Deserialize, Debug, PartialEq)]
pub struct TlbEntry {
    pub mask: u32,
    pub hi: u32,
    pub lo0: u32,
    pub lo1: u32,
}

impl TlbEntry {
    /// The size of each of its two pages
    fn page_size(&self) -> u32 { ((self.mask >> 13 & 0xFFF) + 1) << 12 }
    fn global(&self) -> bool { self.lo0 & self.lo1 & 1 != 0 }
    fn vbase(&self) -> u32 { self.hi & !((self.mask | 0x1FFF) & 0x01FF_FFFF) }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct R5900 {
    pub gpr: [u128; 32],
    pub hi: u128,
    pub lo: u128,
    /// QFSRV's shift, in bytes
    pub sa: u32,
    pub pc: u32,
    pub next_pc: u32,
    cur_pc: u32,
    branch_pending: bool,
    delay_slot: bool,
    pub cop0: [u32; 32],
    /// COP1: the registers (raw bits), the accumulator, FCR31
    pub fpr: [u32; 32],
    pub acc: u32,
    pub fcr31: u32,
    pub tlb: Vec<TlbEntry>,
    /// the TLB flattened to 4 KB pages (rebuilt on load: `rebuild_tlb`)
    #[serde(skip)]
    map: Vec<u32>,
    #[serde(skip)]
    mapped: Vec<(u32, u32)>,
    pub scratch: Vec<u8>,
    /// INT0 / INT1 lines (Cause.IP2 / IP3)
    irq: u32,
    pub cycles: u64,
    /// COP0 25: the performance counter control (PCCR) and the two counters (PCR0/1),
    /// counted up to `pc_sync` cycles
    #[serde(default)]
    pccr: u32,
    #[serde(default)]
    pcr: [u32; 2],
    #[serde(default)]
    pc_sync: u64,
    /// A DI waiting to land: the EE's DI takes effect one instruction late, so the
    /// instruction after it (at this address) still sees EIE set. The BIOS's ExecPS2 does
    /// DI, then MFC0 / ORI / MTC0 Status, ERET: the read-modify-write puts EIE back, so a
    /// game starts with interrupts on (Digimon World Data Squad's crt0 needs it). A DI
    /// straight before an ERET does nothing (as PCSX2's recompiler).
    #[serde(default)]
    pub(crate) di_at: Option<u32>,
    /// RotateThreadReadyQueue (syscall 2Bh, a yield) in a tight loop: the pc and cycle of
    /// the last one, how many came in a row; `yield_now` once that's a spin (the JIT then
    /// lets a few slices pass: `Jit::yield_skip`)
    #[serde(skip)]
    pub(crate) yield_at: (u32, u64, u32),
    #[serde(skip)]
    pub(crate) yield_now: bool,
    #[serde(skip)]
    trace: Vec<(u32, u32, u32, u32)>,
    #[serde(skip)]
    trace_pos: usize,
    #[serde(skip)]
    pub trace_dumped: bool,
    /// debugging: the last exception taken (code, EPC, BadVAddr)
    #[serde(skip)]
    pub last_exception: Option<(u32, u32, u32)>,
    /// changes whenever the TLB does (the JIT's blocks are by virtual address)
    #[serde(skip)]
    tlb_gen: u32,
}

impl Default for R5900 {
    fn default() -> Self { Self::new() }
}

/// A fault inside an instruction: the exception has been taken, stop executing it.
pub(crate) struct Fault;
pub(crate) type Res<T> = Result<T, Fault>;

/// Where a virtual address lands
enum Target {
    Phys(u32),
    Scratch(usize),
}

#[inline]
fn sext32(v: u32) -> u64 { v as i32 as i64 as u64 }

impl R5900 {
    pub fn new() -> Self {
        let mut c = Self {
            gpr: [0; 32], hi: 0, lo: 0, sa: 0,
            pc: 0, next_pc: 0, cur_pc: 0, branch_pending: false, delay_slot: false,
            cop0: [0; 32], fpr: [0; 32], acc: 0, fcr31: 0,
            tlb: vec![TlbEntry::default(); 48],
            map: vec![0; 1 << 20], mapped: Vec::new(),
            scratch: vec![0; 0x4000], irq: 0, cycles: 0, pccr: 0, pcr: [0; 2], pc_sync: 0, di_at: None, yield_at: (0, 0, 0), yield_now: false,
            trace: Vec::new(), trace_pos: 0, trace_dumped: false, last_exception: None, tlb_gen: 0,
        };
        c.reset();
        c
    }

    pub fn reset(&mut self) {
        self.pc = 0xBFC0_0000;
        self.next_pc = self.pc + 4;
        self.branch_pending = false;
        self.cop0 = [0; 32];
        self.cop0[STATUS] = ST_ERL | ST_BEV;
        self.cop0[PRID] = 0x0000_2E20;
        self.cop0[CONFIG] = 0x0000_0440;
        self.cop0[RANDOM] = 47;
        self.fcr31 = 0x0100_0000;
        self.tlb = vec![TlbEntry::default(); 48];
        self.rebuild_tlb();
    }

    /// Start running at `pc` (tests, or an ELF side-load)
    pub fn jump(&mut self, pc: u32) {
        self.pc = pc;
        self.next_pc = pc.wrapping_add(4);
        self.branch_pending = false;
    }

    /// The INTC's (INT0) and DMAC's (INT1) lines
    pub fn set_int0(&mut self, on: bool) { self.irq = (self.irq & !IP_INT0) | if on { IP_INT0 } else { 0 }; }
    pub fn set_int1(&mut self, on: bool) { self.irq = (self.irq & !IP_INT1) | if on { IP_INT1 } else { 0 }; }

    pub fn cause(&self) -> u32 { self.cop0[CAUSE] | self.irq }

    // ------------------------------------------------------------------ registers

    #[inline]
    pub fn r64(&self, r: u32) -> u64 { self.gpr[r as usize] as u64 }
    #[inline]
    fn r32(&self, r: u32) -> u32 { self.gpr[r as usize] as u32 }
    /// the low 64 bits; the high 64 stay
    #[inline]
    fn set64(&mut self, r: u32, v: u64) {
        if r != 0 { let g = &mut self.gpr[r as usize]; *g = (*g & !(u64::MAX as u128)) | v as u128; }
    }
    #[inline]
    fn set32(&mut self, r: u32, v: u32) { self.set64(r, sext32(v)); }
    #[inline]
    fn set128(&mut self, r: u32, v: u128) { if r != 0 { self.gpr[r as usize] = v; } }

    fn lo64(&self, half: usize) -> u64 { (self.lo >> (64 * half)) as u64 }
    fn hi64(&self, half: usize) -> u64 { (self.hi >> (64 * half)) as u64 }
    fn set_lo64(&mut self, half: usize, v: u64) {
        let s = 64 * half;
        self.lo = (self.lo & !((u64::MAX as u128) << s)) | (v as u128) << s;
    }
    fn set_hi64(&mut self, half: usize, v: u64) {
        let s = 64 * half;
        self.hi = (self.hi & !((u64::MAX as u128) << s)) | (v as u128) << s;
    }

    // ------------------------------------------------------------------ exceptions

    fn kernel(&self) -> bool { let s = self.cop0[STATUS]; s & (ST_EXL | ST_ERL) != 0 || s >> 3 & 3 == 0 }

    /// A level 1 exception (`refill`: a TLB miss, which has its own vector unless EXL)
    pub fn exception_l1(&mut self, code: u32, refill: bool) {
        if code == EXC_SYSCALL {
            // a yield from the same place, soon after the last one: a spin (any other
            // syscall breaks the run)
            if self.gpr[3] as u32 == 0x2B {
                let (pc, cyc, n) = self.yield_at;
                let n = if pc == self.cur_pc && self.cycles.wrapping_sub(cyc) < 4000 { n + 1 } else { 1 };
                self.yield_at = (self.cur_pc, self.cycles, n);
                if n >= 3 { self.yield_now = true; }
            } else {
                self.yield_at.2 = 0;
            }
            // (speed report: syscalls by number, v1 -128..127)
            let k = ((self.gpr[3] as u32 as i32).clamp(-128, 127) + 128) as usize;
            let c = &SYSCALLS[k];
            c.store(c.load(std::sync::atomic::Ordering::Relaxed) + 1, std::sync::atomic::Ordering::Relaxed);
        }
        if code == EXC_SYSCALL && tl_on() {
            let r = &self.gpr;
            tl(&format!("EE syscall {:X} a0 {:X} a1 {:X} a2 {:X} (pc {:08X} ra {:08X})", r[3] as u32 as i32, r[4] as u32, r[5] as u32, r[6] as u32, self.cur_pc, r[31] as u32));
        }
        if !matches!(code, EXC_INT | EXC_SYSCALL | EXC_BREAK) {
            self.dump_trace(&format!("exception {code} at {:08X} (BadVAddr {:08X})", self.cur_pc, self.cop0[BADVADDR]), 64);
        }
        let st = self.cop0[STATUS];
        let mut cause = self.cop0[CAUSE] & !(0x8000_0000 | 0x7C | 0x3000_0000);
        cause |= code << 2;
        let off = if st & ST_EXL == 0 {
            self.cop0[EPC] = if self.delay_slot {
                cause |= 0x8000_0000;
                self.cur_pc.wrapping_sub(4)
            } else {
                self.cur_pc
            };
            if refill { 0x000 } else if code == EXC_INT { 0x200 } else { 0x180 }
        } else if code == EXC_INT { 0x200 } else { 0x180 };
        self.cop0[CAUSE] = cause;
        self.cop0[STATUS] = st | ST_EXL;
        let base = if st & ST_BEV != 0 { 0xBFC0_0200 } else { 0x8000_0000 };
        self.last_exception = Some((code, self.cop0[EPC], self.cop0[BADVADDR]));
        self.jump(base + off);
    }

    fn fault(&mut self, code: u32) -> Fault { self.exception_l1(code, false); Fault }

    /// A coprocessor-unusable fault: Cause.CE = the unit
    fn cop_unusable(&mut self, unit: u32) -> Fault {
        self.exception_l1(EXC_CPU, false);
        self.cop0[CAUSE] = (self.cop0[CAUSE] & !0x3000_0000) | (unit & 3) << 28;
        Fault
    }

    fn tlb_fault(&mut self, code: u32, va: u32, refill: bool) -> Fault {
        self.cop0[BADVADDR] = va;
        self.cop0[CONTEXT] = (self.cop0[CONTEXT] & 0xFF80_0000) | (va >> 9 & 0x007F_FFF0);
        self.cop0[ENTRYHI] = (va & 0xFFFF_E000) | (self.cop0[ENTRYHI] & 0xFF);
        self.exception_l1(code, refill);
        Fault
    }

    fn addr_fault(&mut self, code: u32, va: u32) -> Fault {
        self.cop0[BADVADDR] = va;
        self.fault(code)
    }

    /// Debugging: keep the last instructions (for `dump_trace`), or stop
    pub fn set_trace(&mut self, on: bool) {
        self.trace = if on { vec![(0, 0, 0, 0); TRACE_LEN] } else { Vec::new() };
        self.trace_pos = 0;
    }

    pub fn dump_trace(&mut self, why: &str, n: usize) {
        if self.trace_dumped || self.trace.len() != TRACE_LEN { return; }
        self.trace_dumped = true;
        if tl_on() { crate::dlog!("R5900: {why}; the DMA timeline before it:"); tl_flush(); }
        crate::dlog!("R5900: {why}; the last {n} instructions (pc instr sp ra):");
        let n = n.min(TRACE_LEN);
        for k in TRACE_LEN - n..TRACE_LEN {
            let (pc, i, sp, ra) = self.trace[(self.trace_pos + k) % TRACE_LEN];
            crate::dlog!("  {pc:08X} {i:08X} sp {sp:08X} ra {ra:08X}");
        }
    }

    /// Debugging: the last `n` instructions as (pc, instr), oldest first (empty with the
    /// trace off)
    pub fn recent(&self, n: usize) -> Vec<(u32, u32)> {
        if self.trace.len() != TRACE_LEN { return Vec::new(); }
        let n = n.min(TRACE_LEN);
        (TRACE_LEN - n..TRACE_LEN).map(|k| { let t = self.trace[(self.trace_pos + k) % TRACE_LEN]; (t.0, t.1) }).collect()
    }

    // ------------------------------------------------------------------ TLB

    /// Flatten the TLB into the page table (after a TLB write, an ASID change, or a load)
    pub fn rebuild_tlb(&mut self) {
        static GEN: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        self.tlb_gen = GEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.map.len() != 1 << 20 { self.map = vec![0; 1 << 20]; self.mapped.clear(); }
        for &(a, b) in &self.mapped { self.map[a as usize..b as usize].fill(0); }
        self.mapped.clear();
        let asid = self.cop0[ENTRYHI] & 0xFF;
        // the lowest index wins where entries overlap (fill from the top down)
        for e in self.tlb.iter().rev() {
            if !e.global() && e.hi & 0xFF != asid { continue; }
            // a scratchpad entry (EntryLo0.S) always maps the whole 16 KB, whatever
            // PageMask says (the Sony BIOS sets PageMask 0)
            let sp = e.lo0 >> 31 != 0;
            let size = if sp { 0x4000 } else { e.page_size() };
            let base = if sp { e.hi & 0xFFFF_C000 } else { e.vbase() };
            for (k, lo) in [e.lo0, e.lo1].into_iter().enumerate() {
                let vstart = base.wrapping_add(size * k as u32);
                // KSEG0 / KSEG1 are never mapped
                if (0x8000_0000..0xC000_0000).contains(&vstart) { continue; }
                let scratch = k == 0 && e.lo0 >> 31 != 0;
                if k == 1 && e.lo0 >> 31 != 0 { continue; }
                let pfn = (lo >> 6 & 0xF_FFFF) << 12;
                let mut flags = PG_MAPPED;
                if lo & 2 != 0 { flags |= PG_VALID; }
                if lo & 4 != 0 { flags |= PG_DIRTY; }
                if scratch { flags |= PG_SCRATCH; }
                let first = vstart >> 12;
                let pages = size >> 12;
                for p in 0..pages {
                    let pa = if scratch { p << 12 & 0x3000 } else { pfn.wrapping_add(p << 12) & 0xFFFF_F000 };
                    self.map[(first + p) as usize & 0xF_FFFF] = pa | flags;
                }
                self.mapped.push((first, (first + pages).min(1 << 20)));
            }
        }
    }

    #[inline]
    fn translate(&mut self, va: u32, store: bool) -> Res<Target> {
        let seg = va >> 29;
        if seg == 4 || seg == 5 { return Ok(Target::Phys(va & 0x1FFF_FFFF)); }
        let e = self.map[(va >> 12) as usize];
        let code = if store { EXC_TLBS } else { EXC_TLBL };
        if e & PG_MAPPED == 0 { return Err(self.tlb_fault(code, va, true)); }
        if e & PG_VALID == 0 { return Err(self.tlb_fault(code, va, false)); }
        if store && e & PG_DIRTY == 0 { return Err(self.tlb_fault(EXC_MOD, va, false)); }
        if e & PG_SCRATCH != 0 { return Ok(Target::Scratch(((e & 0x3000) | (va & 0xFFF)) as usize)); }
        Ok(Target::Phys((e & 0xFFFF_F000) | (va & 0xFFF)))
    }

    /// The physical address a virtual one maps to, if any (debugging, DMA from the CPU's view)
    pub fn virt_to_phys(&self, va: u32) -> Option<u32> {
        let seg = va >> 29;
        if seg == 4 || seg == 5 { return Some(va & 0x1FFF_FFFF); }
        let e = self.map[(va >> 12) as usize];
        if e & PG_MAPPED == 0 || e & PG_SCRATCH != 0 { return None; }
        Some((e & 0xFFFF_F000) | (va & 0xFFF))
    }

    fn tlb_write(&mut self, i: usize) {
        let i = i % 48;
        self.tlb[i] = TlbEntry {
            mask: self.cop0[PAGEMASK] & 0x01FF_E000,
            hi: self.cop0[ENTRYHI] & !(self.cop0[PAGEMASK] & 0x01FF_E000) & 0xFFFF_E0FF,
            lo0: self.cop0[ENTRYLO0] & 0x83FF_FFFF,
            lo1: self.cop0[ENTRYLO1] & 0x03FF_FFFF,
        };
        self.rebuild_tlb();
    }

    // ------------------------------------------------------------------ memory

    fn check(&mut self, va: u32, align: u32, code: u32) -> Res<()> {
        if va & align != 0 { return Err(self.addr_fault(code, va)); }
        Ok(())
    }

    fn sp_read(&self, o: usize, n: usize) -> u128 {
        let mut b = [0u8; 16];
        b[..n].copy_from_slice(&self.scratch[o..o + n]);
        u128::from_le_bytes(b)
    }

    fn sp_write(&mut self, o: usize, n: usize, v: u128) {
        self.scratch[o..o + n].copy_from_slice(&v.to_le_bytes()[..n]);
    }

    pub(crate) fn load(&mut self, bus: &mut dyn EeBus, va: u32, n: u32) -> Res<u128> {
        self.check(va, n - 1, EXC_ADEL)?;
        Ok(match self.translate(va, false)? {
            Target::Scratch(o) => self.sp_read(o & (0x4000 - n as usize), n as usize),
            Target::Phys(pa) => {
                let v = match n {
                    1 => bus.read8(pa) as u128,
                    2 => bus.read16(pa) as u128,
                    4 => bus.read32(pa) as u128,
                    8 => bus.read64(pa) as u128,
                    _ => bus.read128(pa),
                };
                if pa >= 0x1000_0000 && bus.int0_on_read(pa) { self.set_int0(true); }
                v
            }
        })
    }

    pub(crate) fn store(&mut self, bus: &mut dyn EeBus, va: u32, n: u32, v: u128) -> Res<()> {
        self.check(va, n - 1, EXC_ADES)?;
        match self.translate(va, true)? {
            Target::Scratch(o) => {
                let o = o & (0x4000 - n as usize);
                wr_note(0x8000_0000 | o as u32, self.cur_pc, self.gpr[31] as u32, WR_EE);
                self.sp_write(o, n as usize, v)
            }
            Target::Phys(pa) => {
                if src_track() || tl_on() {
                    NOW.store(self.cycles, std::sync::atomic::Ordering::Relaxed);
                    NOW_PC.store(self.cur_pc, std::sync::atomic::Ordering::Relaxed);
                }
                if pa < 0x0200_0000 {
                    jit::note_write(pa);
                    wr_note(pa, self.cur_pc, self.gpr[31] as u32, WR_EE);
                }
                if n >= 4 && value_trace().is_some() {
                    let (pc, ra) = (self.cur_pc, self.gpr[31] as u32);
                    value_trace_note(v as u32, || format!("EE store{} [{pa:08X}] = {:X} pc {pc:08X} ra {ra:08X}", n * 8, v & (u128::MAX >> (128 - 8 * n))));
                }
                match n {
                    _ if watch_hit(pa, n) && watch_value(v) && watch_note() => {
                        if tl_on() {
                            tl(&format!("EE store{} [{:08X}] = {:X} pc {:08X} ra {:08X}",
                                n * 8, pa, v & (u128::MAX >> (128 - 8 * n)), self.cur_pc, self.gpr[31] as u32));
                        }
                        watch_log(format!("EE store{} [{:08X}] = {:X} at pc {:08X} ra {:08X} sp {:08X} (va {:08X}) cycle {}",
                            n * 8, pa, v & (u128::MAX >> (128 - 8 * n)), self.cur_pc, self.gpr[31] as u32, self.gpr[29] as u32, va, self.cycles));
                        match n { 1 => bus.write8(pa, v as u8), 2 => bus.write16(pa, v as u16), 4 => bus.write32(pa, v as u32),
                                  8 => bus.write64(pa, v as u64), _ => bus.write128(pa, v) }
                    }
                    1 => bus.write8(pa, v as u8),
                    2 => bus.write16(pa, v as u16),
                    4 => bus.write32(pa, v as u32),
                    8 => bus.write64(pa, v as u64),
                    _ => bus.write128(pa, v),
                }
            }
        }
        // an acknowledged interrupt mustn't be taken again before the system's next look;
        // INT1 also rises at once (D_STAT: unmasking a channel whose transfer already ended).
        // The Thing enables VIF1's interrupt with VIF1's status bit set, and its handler only
        // copes if it runs straight after the EI that follows, before the queue is armed
        if let Some((i0, i1)) = bus.irq_lines() {
            if !i0 { self.set_int0(false); }
            self.set_int1(i1);
        }
        Ok(())
    }

    // ------------------------------------------------------------------ running

    /// Run one instruction (or take an interrupt). Returns cycles.
    pub fn step(&mut self, bus: &mut dyn EeBus) -> u32 {
        self.di_settle(self.pc);
        self.cur_pc = self.pc;
        self.delay_slot = self.branch_pending;
        self.branch_pending = false;
        let cycles = self.step_inner(bus);
        self.advance(cycles);
        cycles
    }

    /// Time passing: the COP0 timer (Count / Compare) and the cycle count
    #[inline]
    fn advance(&mut self, cycles: u32) {
        let old = self.cop0[COUNT];
        self.cop0[COUNT] = old.wrapping_add(cycles);
        let cmp = self.cop0[COMPARE];
        if cmp.wrapping_sub(old.wrapping_add(1)) < cycles { self.cop0[CAUSE] |= IP_TIMER; }
        self.cycles += cycles as u64;
    }

    /// `cycles` go by without running anything (the CPU is in an idle loop that only an
    /// interrupt ends)
    pub fn idle(&mut self, cycles: u32) { self.advance(cycles); }

    /// A pending DI (`di_at`) lands once anything but the instruction straight after it
    /// is about to run
    #[inline]
    pub(crate) fn di_settle(&mut self, pc: u32) {
        if let Some(at) = self.di_at {
            if pc != at {
                self.cop0[STATUS] &= !ST_EIE;
                self.di_at = None;
            }
        }
    }

    /// The next step would take an interrupt (never with a DI pending)
    pub fn irq_ready(&self) -> bool {
        let st = self.cop0[STATUS];
        st & (ST_IE | ST_EIE) == ST_IE | ST_EIE && st & (ST_EXL | ST_ERL) == 0 && self.di_at.is_none()
            && st & self.cause() & (IP_INT0 | IP_INT1 | IP_TIMER) != 0
    }

    fn step_inner(&mut self, bus: &mut dyn EeBus) -> u32 {
        let st = self.cop0[STATUS];
        if st & (ST_IE | ST_EIE) == ST_IE | ST_EIE && st & (ST_EXL | ST_ERL) == 0 && self.di_at.is_none()
            && st & self.cause() & (IP_INT0 | IP_INT1 | IP_TIMER) != 0
        {
            self.exception_l1(EXC_INT, false);
            return 1;
        }
        let pc = self.pc;
        if pc & 3 != 0 { let _ = self.addr_fault(EXC_ADEL, pc); return 1; }
        if pc_log().is_some() {
            let g = |r: usize| self.gpr[r] as u32;
            pc_log_note(pc, || format!(
                "status {:08X} cause {:08X} | v0 {:X} v1 {:X} a0 {:X} a1 {:X} s0 {:X} s1 {:X} ra {:08X} sp {:08X} | cycle {}",
                self.cop0[STATUS], self.cop0[CAUSE], g(2), g(3), g(4), g(5), g(16), g(17), g(31), g(29), self.cycles));
        }
        let instr = match self.translate(pc, false) {
            Ok(Target::Phys(pa)) => bus.fetch32(pa),
            Ok(Target::Scratch(o)) => self.sp_read(o & 0x3FFC, 4) as u32,
            Err(_) => return 1,
        };
        if !self.trace.is_empty() {
            self.trace[self.trace_pos] = (pc, instr, self.r32(29), self.r32(31));
            self.trace_pos = (self.trace_pos + 1) % TRACE_LEN;
        }
        self.pc = self.next_pc;
        self.next_pc = self.pc.wrapping_add(4);
        match self.execute(bus, instr) {
            Ok(c) => c,
            Err(Fault) => 1,
        }
    }

    // ------------------------------------------------------------------ branches

    #[inline]
    fn branch(&mut self, taken: bool, instr: u32) {
        self.branch_pending = true;
        if taken {
            let off = ((instr as i16 as i32) << 2) as u32;
            self.next_pc = self.cur_pc.wrapping_add(4).wrapping_add(off);
        }
    }

    /// A branch likely: not taken, the delay slot is skipped
    #[inline]
    fn branch_likely(&mut self, taken: bool, instr: u32) {
        if taken {
            self.branch(true, instr);
        } else {
            self.pc = self.next_pc;
            self.next_pc = self.pc.wrapping_add(4);
        }
    }

    #[inline]
    fn link(&mut self, r: u32) { self.set64(r, self.cur_pc.wrapping_add(8) as i32 as i64 as u64); }

    // ------------------------------------------------------------------ the instructions

    fn execute(&mut self, bus: &mut dyn EeBus, i: u32) -> Res<u32> {
        let op = i >> 26;
        let rs = i >> 21 & 31;
        let rt = i >> 16 & 31;
        let rd = i >> 11 & 31;
        let sa = i >> 6 & 31;
        let imm = i as i16 as i64 as u64;
        let uimm = (i & 0xFFFF) as u64;
        match op {
            0x00 => return self.special(i, rs, rt, rd, sa),
            0x01 => return self.regimm(i, rs, rt),
            0x02 | 0x03 => {
                if op == 3 { self.link(31); }
                self.next_pc = (self.cur_pc.wrapping_add(4) & 0xF000_0000) | (i & 0x03FF_FFFF) << 2;
                self.branch_pending = true;
            }
            0x04 => self.branch(self.r64(rs) == self.r64(rt), i),
            0x05 => self.branch(self.r64(rs) != self.r64(rt), i),
            0x06 => self.branch(self.r64(rs) as i64 <= 0, i),
            0x07 => self.branch(self.r64(rs) as i64 > 0, i),
            0x08 => {
                let (v, o) = (self.r32(rs) as i32).overflowing_add(imm as i32);
                if o { return Err(self.fault(EXC_OV)); }
                self.set32(rt, v as u32);
            }
            0x09 => self.set32(rt, self.r32(rs).wrapping_add(imm as u32)),
            0x0A => self.set64(rt, ((self.r64(rs) as i64) < imm as i64) as u64),
            0x0B => self.set64(rt, (self.r64(rs) < imm) as u64),
            0x0C => self.set64(rt, self.r64(rs) & uimm),
            0x0D => self.set64(rt, self.r64(rs) | uimm),
            0x0E => self.set64(rt, self.r64(rs) ^ uimm),
            0x0F => self.set32(rt, (i & 0xFFFF) << 16),
            0x10 => return self.cop0_op(bus, i, rs, rt, rd),
            0x11 => {
                if self.cop0[STATUS] & ST_CU1 == 0 { return Err(self.cop_unusable(1)); }
                return self.cop1(i, rs, rt);
            }
            0x12 => return self.cop2(bus, i, rs),
            0x14 => self.branch_likely(self.r64(rs) == self.r64(rt), i),
            0x15 => self.branch_likely(self.r64(rs) != self.r64(rt), i),
            0x16 => self.branch_likely(self.r64(rs) as i64 <= 0, i),
            0x17 => self.branch_likely(self.r64(rs) as i64 > 0, i),
            0x18 => {
                let (v, o) = (self.r64(rs) as i64).overflowing_add(imm as i64);
                if o { return Err(self.fault(EXC_OV)); }
                self.set64(rt, v as u64);
            }
            0x19 => self.set64(rt, self.r64(rs).wrapping_add(imm)),
            0x1A => {
                // LDL
                let a = self.r32(rs).wrapping_add(imm as u32);
                let m = self.load(bus, a & !7, 8)? as u64;
                let s = (a & 7) * 8;
                let keep = if s == 56 { 0 } else { u64::MAX >> (s + 8) };
                self.set64(rt, (self.r64(rt) & keep) | m << (56 - s));
            }
            0x1B => {
                // LDR
                let a = self.r32(rs).wrapping_add(imm as u32);
                let m = self.load(bus, a & !7, 8)? as u64;
                let s = (a & 7) * 8;
                let keep = if s == 0 { 0 } else { u64::MAX << (64 - s) };
                self.set64(rt, (self.r64(rt) & keep) | m >> s);
            }
            0x1C => return self.mmi(i, rs, rt, rd, sa),
            0x1E => {
                let a = self.r32(rs).wrapping_add(imm as u32) & !15;
                let v = self.load(bus, a, 16)?;
                self.set128(rt, v);
            }
            0x1F => {
                let a = self.r32(rs).wrapping_add(imm as u32) & !15;
                self.store(bus, a, 16, self.gpr[rt as usize])?;
            }
            0x20 => { let v = self.load(bus, self.r32(rs).wrapping_add(imm as u32), 1)? as u8; self.set64(rt, v as i8 as i64 as u64); }
            0x21 => { let v = self.load(bus, self.r32(rs).wrapping_add(imm as u32), 2)? as u16; self.set64(rt, v as i16 as i64 as u64); }
            0x22 => {
                // LWL
                let a = self.r32(rs).wrapping_add(imm as u32);
                let m = self.load(bus, a & !3, 4)? as u32;
                let s = (a & 3) * 8;
                let keep = if s == 24 { 0 } else { u32::MAX >> (s + 8) };
                self.set32(rt, (self.r32(rt) & keep) | m << (24 - s));
            }
            0x23 => { let v = self.load(bus, self.r32(rs).wrapping_add(imm as u32), 4)? as u32; self.set32(rt, v); }
            0x24 => { let v = self.load(bus, self.r32(rs).wrapping_add(imm as u32), 1)? as u64; self.set64(rt, v); }
            0x25 => { let v = self.load(bus, self.r32(rs).wrapping_add(imm as u32), 2)? as u64; self.set64(rt, v); }
            0x26 => {
                // LWR: a whole word sign-extends; otherwise the high half of the 64 stays
                let a = self.r32(rs).wrapping_add(imm as u32);
                let m = self.load(bus, a & !3, 4)? as u32;
                let s = (a & 3) * 8;
                if s == 0 {
                    self.set32(rt, m);
                } else {
                    let v = (self.r32(rt) & (u32::MAX << (32 - s))) | m >> s;
                    self.set64(rt, (self.r64(rt) & 0xFFFF_FFFF_0000_0000) | v as u64);
                }
            }
            0x27 => { let v = self.load(bus, self.r32(rs).wrapping_add(imm as u32), 4)? as u64; self.set64(rt, v); }
            0x28 => self.store(bus, self.r32(rs).wrapping_add(imm as u32), 1, self.gpr[rt as usize])?,
            0x29 => self.store(bus, self.r32(rs).wrapping_add(imm as u32), 2, self.gpr[rt as usize])?,
            0x2A => {
                // SWL
                let a = self.r32(rs).wrapping_add(imm as u32);
                let m = self.load(bus, a & !3, 4)? as u32;
                let s = (a & 3) * 8;
                let keep = if s == 24 { 0 } else { u32::MAX << (s + 8) };
                self.store(bus, a & !3, 4, ((m & keep) | self.r32(rt) >> (24 - s)) as u128)?;
            }
            0x2B => self.store(bus, self.r32(rs).wrapping_add(imm as u32), 4, self.gpr[rt as usize])?,
            0x2C => {
                // SDL
                let a = self.r32(rs).wrapping_add(imm as u32);
                let m = self.load(bus, a & !7, 8)? as u64;
                let s = (a & 7) * 8;
                let keep = if s == 56 { 0 } else { u64::MAX << (s + 8) };
                self.store(bus, a & !7, 8, ((m & keep) | self.r64(rt) >> (56 - s)) as u128)?;
            }
            0x2D => {
                // SDR
                let a = self.r32(rs).wrapping_add(imm as u32);
                let m = self.load(bus, a & !7, 8)? as u64;
                let s = (a & 7) * 8;
                let keep = if s == 0 { 0 } else { u64::MAX >> (64 - s) };
                self.store(bus, a & !7, 8, ((m & keep) | self.r64(rt) << s) as u128)?;
            }
            0x2E => {
                // SWR
                let a = self.r32(rs).wrapping_add(imm as u32);
                let m = self.load(bus, a & !3, 4)? as u32;
                let s = (a & 3) * 8;
                let keep = if s == 0 { 0 } else { u32::MAX >> (32 - s) };
                self.store(bus, a & !3, 4, ((m & keep) | self.r32(rt) << s) as u128)?;
            }
            0x2F => {} // CACHE
            0x31 => {
                if self.cop0[STATUS] & ST_CU1 == 0 { return Err(self.cop_unusable(1)); }
                let v = self.load(bus, self.r32(rs).wrapping_add(imm as u32), 4)? as u32;
                self.fpr[rt as usize] = v;
            }
            0x33 => {} // PREF
            0x36 => {
                // LQC2
                let a = self.r32(rs).wrapping_add(imm as u32) & !15;
                let v = self.load(bus, a, 16)?;
                bus.cop2_vf_write(rt, v);
            }
            0x37 => { let v = self.load(bus, self.r32(rs).wrapping_add(imm as u32), 8)? as u64; self.set64(rt, v); }
            0x39 => {
                if self.cop0[STATUS] & ST_CU1 == 0 { return Err(self.cop_unusable(1)); }
                self.store(bus, self.r32(rs).wrapping_add(imm as u32), 4, self.fpr[rt as usize] as u128)?;
            }
            0x3E => {
                // SQC2
                let a = self.r32(rs).wrapping_add(imm as u32) & !15;
                let v = bus.cop2_vf_read(rt);
                self.store(bus, a, 16, v)?;
            }
            0x3F => self.store(bus, self.r32(rs).wrapping_add(imm as u32), 8, self.gpr[rt as usize])?,
            _ => return Err(self.fault(EXC_RI)),
        }
        Ok(1)
    }

    fn special(&mut self, i: u32, rs: u32, rt: u32, rd: u32, sa: u32) -> Res<u32> {
        let (a, b) = (self.r64(rs), self.r64(rt));
        match i & 0x3F {
            0x00 => self.set32(rd, self.r32(rt) << sa),
            0x02 => self.set32(rd, self.r32(rt) >> sa),
            0x03 => self.set32(rd, ((self.r32(rt) as i32) >> sa) as u32),
            0x04 => self.set32(rd, self.r32(rt) << (self.r32(rs) & 31)),
            0x06 => self.set32(rd, self.r32(rt) >> (self.r32(rs) & 31)),
            0x07 => self.set32(rd, ((self.r32(rt) as i32) >> (self.r32(rs) & 31)) as u32),
            0x08 => { self.next_pc = self.r32(rs); self.branch_pending = true; }
            0x09 => {
                let t = self.r32(rs);
                self.link(rd);
                self.next_pc = t;
                self.branch_pending = true;
            }
            0x0A => if b == 0 { self.set64(rd, a) },
            0x0B => if b != 0 { self.set64(rd, a) },
            0x0C => return Err(self.fault(EXC_SYSCALL)),
            0x0D => return Err(self.fault(EXC_BREAK)),
            0x0F => {} // SYNC
            0x10 => self.set64(rd, self.hi64(0)),
            0x11 => self.set_hi64(0, a),
            0x12 => self.set64(rd, self.lo64(0)),
            0x13 => self.set_lo64(0, a),
            0x14 => self.set64(rd, b << (self.r32(rs) & 63)),
            0x16 => self.set64(rd, b >> (self.r32(rs) & 63)),
            0x17 => self.set64(rd, ((b as i64) >> (self.r32(rs) & 63)) as u64),
            0x18 => { self.mult(0, rd, rs, rt, true); return Ok(2); }
            0x19 => { self.mult(0, rd, rs, rt, false); return Ok(2); }
            0x1A => { self.div(0, rs, rt, true); return Ok(4); }
            0x1B => { self.div(0, rs, rt, false); return Ok(4); }
            0x20 => {
                let (v, o) = (self.r32(rs) as i32).overflowing_add(self.r32(rt) as i32);
                if o { return Err(self.fault(EXC_OV)); }
                self.set32(rd, v as u32);
            }
            0x21 => self.set32(rd, self.r32(rs).wrapping_add(self.r32(rt))),
            0x22 => {
                let (v, o) = (self.r32(rs) as i32).overflowing_sub(self.r32(rt) as i32);
                if o { return Err(self.fault(EXC_OV)); }
                self.set32(rd, v as u32);
            }
            0x23 => self.set32(rd, self.r32(rs).wrapping_sub(self.r32(rt))),
            0x24 => self.set64(rd, a & b),
            0x25 => self.set64(rd, a | b),
            0x26 => self.set64(rd, a ^ b),
            0x27 => self.set64(rd, !(a | b)),
            0x28 => self.set64(rd, self.sa as u64),
            0x29 => self.sa = self.r32(rs) & 0xF,
            0x2A => self.set64(rd, ((a as i64) < b as i64) as u64),
            0x2B => self.set64(rd, (a < b) as u64),
            0x2C => {
                let (v, o) = (a as i64).overflowing_add(b as i64);
                if o { return Err(self.fault(EXC_OV)); }
                self.set64(rd, v as u64);
            }
            0x2D => self.set64(rd, a.wrapping_add(b)),
            0x2E => {
                let (v, o) = (a as i64).overflowing_sub(b as i64);
                if o { return Err(self.fault(EXC_OV)); }
                self.set64(rd, v as u64);
            }
            0x2F => self.set64(rd, a.wrapping_sub(b)),
            0x30 => if a as i64 >= b as i64 { return Err(self.fault(EXC_TRAP)); },
            0x31 => if a >= b { return Err(self.fault(EXC_TRAP)); },
            0x32 => if (a as i64) < b as i64 { return Err(self.fault(EXC_TRAP)); },
            0x33 => if a < b { return Err(self.fault(EXC_TRAP)); },
            0x34 => if a == b { return Err(self.fault(EXC_TRAP)); },
            0x36 => if a != b { return Err(self.fault(EXC_TRAP)); },
            0x38 => self.set64(rd, b << sa),
            0x3A => self.set64(rd, b >> sa),
            0x3B => self.set64(rd, ((b as i64) >> sa) as u64),
            0x3C => self.set64(rd, b << (sa + 32)),
            0x3E => self.set64(rd, b >> (sa + 32)),
            0x3F => self.set64(rd, ((b as i64) >> (sa + 32)) as u64),
            _ => return Err(self.fault(EXC_RI)),
        }
        Ok(1)
    }

    /// MULT / MULTU (and MULT1 / MULTU1 with `half` 1): LO / HI get the product's halves,
    /// sign-extended, and rd gets LO too
    pub(crate) fn mult(&mut self, half: usize, rd: u32, rs: u32, rt: u32, signed: bool) {
        let p = if signed {
            (self.r32(rs) as i32 as i64 * self.r32(rt) as i32 as i64) as u64
        } else {
            self.r32(rs) as u64 * self.r32(rt) as u64
        };
        self.set_lo64(half, sext32(p as u32));
        self.set_hi64(half, sext32((p >> 32) as u32));
        self.set64(rd, sext32(p as u32));
    }

    /// MADD / MADDU (and the "1" forms): {HI, LO} += rs * rt
    pub(crate) fn madd(&mut self, half: usize, rd: u32, rs: u32, rt: u32, signed: bool) {
        let acc = (self.hi64(half) << 32) | (self.lo64(half) & 0xFFFF_FFFF);
        let p = if signed {
            (self.r32(rs) as i32 as i64 * self.r32(rt) as i32 as i64) as u64
        } else {
            self.r32(rs) as u64 * self.r32(rt) as u64
        };
        let r = acc.wrapping_add(p);
        self.set_lo64(half, sext32(r as u32));
        self.set_hi64(half, sext32((r >> 32) as u32));
        self.set64(rd, sext32(r as u32));
    }

    /// DIV / DIVU (and DIV1 / DIVU1). Dividing by zero: LO = -1 (or 1 for a negative
    /// signed dividend), HI = the dividend; 8000_0000 / -1 = 8000_0000 remainder 0
    pub(crate) fn div(&mut self, half: usize, rs: u32, rt: u32, signed: bool) {
        let (n, d) = (self.r32(rs), self.r32(rt));
        let (q, r) = if signed {
            let (n, d) = (n as i32, d as i32);
            if d == 0 { (if n < 0 { 1 } else { -1i32 } as u32, n as u32) }
            else if n == i32::MIN && d == -1 { (n as u32, 0) }
            else { ((n / d) as u32, (n % d) as u32) }
        } else if d == 0 { (u32::MAX, n) } else { (n / d, n % d) };
        self.set_lo64(half, sext32(q));
        self.set_hi64(half, sext32(r));
    }

    fn regimm(&mut self, i: u32, rs: u32, rt: u32) -> Res<u32> {
        let a = self.r64(rs) as i64;
        let imm = i as i16 as i64;
        match rt {
            0x00 => self.branch(a < 0, i),
            0x01 => self.branch(a >= 0, i),
            0x02 => self.branch_likely(a < 0, i),
            0x03 => self.branch_likely(a >= 0, i),
            0x08 => if a >= imm { return Err(self.fault(EXC_TRAP)); },
            0x09 => if a as u64 >= imm as u64 { return Err(self.fault(EXC_TRAP)); },
            0x0A => if a < imm { return Err(self.fault(EXC_TRAP)); },
            0x0B => if (a as u64) < imm as u64 { return Err(self.fault(EXC_TRAP)); },
            0x0C => if a == imm { return Err(self.fault(EXC_TRAP)); },
            0x0E => if a != imm { return Err(self.fault(EXC_TRAP)); },
            0x10 => { self.link(31); self.branch(a < 0, i); }
            0x11 => { self.link(31); self.branch(a >= 0, i); }
            0x12 => { self.link(31); self.branch_likely(a < 0, i); }
            0x13 => { self.link(31); self.branch_likely(a >= 0, i); }
            0x18 => self.sa = (self.r32(rs) ^ i) & 0xF,              // MTSAB
            0x19 => self.sa = ((self.r32(rs) ^ i) & 7) * 2,          // MTSAH
            _ => return Err(self.fault(EXC_RI)),
        }
        Ok(1)
    }

    /// Brings the performance counters up to now. Counting events are approximated as
    /// one per cycle (event 1, processor cycles, is the one games time with: GTA3's
    /// CTimer turns PCR0 into milliseconds at 294912 a ms); 0 and 15 count nothing.
    /// The four mode bits (EXL/K/S/U) aren't told apart: any of them counts. A counter
    /// sets bit 31 when it overflows 31 bits (no interrupt)
    fn perf_sync(&mut self) {
        let n = self.cycles.wrapping_sub(self.pc_sync);
        self.pc_sync = self.cycles;
        if self.pccr >> 31 == 0 || n == 0 { return; }
        for k in 0..2 {
            let ctl = self.pccr >> (k * 10);
            let event = ctl >> 5 & 31;
            if ctl & 0x1E == 0 || event == 0 || event == 15 { continue; }
            let v = (self.pcr[k] & 0x7FFF_FFFF) as u64 + n;
            let ovf = if v > 0x7FFF_FFFF { 1 << 31 } else { 0 };
            self.pcr[k] = (v as u32 & 0x7FFF_FFFF) | ovf | (self.pcr[k] & 1 << 31);
        }
    }

    fn cop0_op(&mut self, bus: &mut dyn EeBus, i: u32, rs: u32, rt: u32, rd: u32) -> Res<u32> {
        if !self.kernel() && self.cop0[STATUS] & (1 << 28) == 0 { return Err(self.cop_unusable(0)); }
        match rs {
            0x00 => {
                // MFC0 (MFPS / MFPC for 25: the low bits pick PCCR, PCR0 or PCR1; the
                // debug registers (24) read 0)
                let v = match rd as usize {
                    24 => 0,
                    25 => {
                        self.perf_sync();
                        match i & 0x3F { 1 => self.pcr[0], 3 => self.pcr[1], _ => self.pccr }
                    }
                    RANDOM => self.random(),
                    r => self.cop0[r],
                };
                let v = if rd as usize == CAUSE { v | self.irq } else { v };
                self.set32(rt, v);
            }
            0x04 => {
                let v = self.r32(rt);
                let r = rd as usize;
                match r {
                    COMPARE => { self.cop0[COMPARE] = v; self.cop0[CAUSE] &= !IP_TIMER; }
                    CAUSE => self.cop0[CAUSE] = (self.cop0[CAUSE] & !0x300) | (v & 0x300),
                    PRID | RANDOM | BADVADDR => {}
                    ENTRYHI => {
                        let asid = self.cop0[ENTRYHI] & 0xFF;
                        self.cop0[ENTRYHI] = v & 0xFFFF_E0FF;
                        if v & 0xFF != asid && self.tlb.iter().any(|e| !e.global() && e.mask | e.hi | e.lo0 | e.lo1 != 0) {
                            self.rebuild_tlb();
                        }
                    }
                    WIRED => { self.cop0[WIRED] = v & 0x3F; self.cop0[RANDOM] = 47; }
                    24 => {}
                    // MTPS / MTPC
                    25 => {
                        self.perf_sync();
                        match i & 0x3F { 1 => self.pcr[0] = v, 3 => self.pcr[1] = v, _ => self.pccr = v }
                    }
                    _ => self.cop0[r] = v,
                }
            }
            0x08 => {
                // BC0F / BC0T / BC0FL / BC0TL
                let c = bus.cpcond0();
                match rt {
                    0 => self.branch(!c, i),
                    1 => self.branch(c, i),
                    2 => self.branch_likely(!c, i),
                    3 => self.branch_likely(c, i),
                    _ => return Err(self.fault(EXC_RI)),
                }
            }
            0x10 => match i & 0x3F {
                0x01 => {
                    // TLBR
                    let e = self.tlb[(self.cop0[INDEX] & 0x3F) as usize % 48];
                    self.cop0[PAGEMASK] = e.mask;
                    self.cop0[ENTRYHI] = e.hi;
                    self.cop0[ENTRYLO0] = e.lo0 & !1 | (e.global() as u32);
                    self.cop0[ENTRYLO1] = e.lo1 & !1 | (e.global() as u32);
                }
                0x02 => self.tlb_write((self.cop0[INDEX] & 0x3F) as usize),
                0x06 => { let r = self.random() as usize; self.tlb_write(r); }
                0x08 => {
                    // TLBP
                    let hi = self.cop0[ENTRYHI];
                    let found = self.tlb.iter().position(|e| {
                        let m = !((e.mask | 0x1FFF) & 0x01FF_FFFF) & 0xFFFF_E000;
                        (e.hi & m) == (hi & m) && (e.global() || e.hi & 0xFF == hi & 0xFF)
                    });
                    self.cop0[INDEX] = match found { Some(k) => k as u32, None => 0x8000_0000 };
                }
                0x18 => {
                    // ERET (a DI just before it is dropped)
                    self.di_at = None;
                    let st = self.cop0[STATUS];
                    if st & ST_ERL != 0 {
                        self.cop0[STATUS] = st & !ST_ERL;
                        self.jump(self.cop0[ERROREPC]);
                    } else {
                        self.cop0[STATUS] = st & !ST_EXL;
                        self.jump(self.cop0[EPC]);
                    }
                }
                // EI / DI do nothing in user mode unless Status.EDI is set
                0x38 if self.kernel() || self.cop0[STATUS] & ST_EDI != 0 => { self.di_at = None; self.cop0[STATUS] |= ST_EIE }
                // DI lands after the next instruction (`di_at`)
                0x39 if self.kernel() || self.cop0[STATUS] & ST_EDI != 0 => {
                    if self.cop0[STATUS] & ST_EIE != 0 { self.di_at = Some(self.pc); }
                }
                0x38 | 0x39 => {}
                _ => return Err(self.fault(EXC_RI)),
            },
            _ => return Err(self.fault(EXC_RI)),
        }
        Ok(1)
    }

    /// Random counts down from 47 to Wired with the cycle counter
    fn random(&self) -> u32 {
        let wired = self.cop0[WIRED].min(47);
        let span = 48 - wired;
        47 - (self.cycles % span as u64) as u32
    }

    fn cop2(&mut self, bus: &mut dyn EeBus, i: u32, rs: u32) -> Res<u32> {
        if self.cop0[STATUS] & (1 << 30) == 0 { return Err(self.cop_unusable(2)); }
        if rs == 0x08 {
            let c = bus.cop2_cond();
            match i >> 16 & 31 {
                0 => self.branch(!c, i),
                1 => self.branch(c, i),
                2 => self.branch_likely(!c, i),
                3 => self.branch_likely(c, i),
                _ => return Err(self.fault(EXC_RI)),
            }
            return Ok(1);
        }
        if rs == 2 && i >> 11 & 31 == 16 && i >> 16 & 31 != 0 { status_read_note(self.cur_pc, self.gpr[31] as u32); }
        Ok(1 + bus.cop2_op(i, &mut self.gpr))
    }
}
