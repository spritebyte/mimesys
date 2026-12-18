//! The vector units, VU0 and VU1: an interpreter for micro mode (64-bit upper + lower
//! instruction pairs) that VU0's COP2 macro mode shares.
//!
//! From ps2tek's VU pages; opcode tables and latencies checked against Play! (BSD-2,
//! `Source/ee/MA_VU_*.cpp`, `VUShared.*`). Floats follow the EE FPU's rules (no NaN /
//! Inf, round toward zero), using the same helpers.
//!
//! Timing model: one instruction pair per cycle. What programs can see of the pipeline
//! is kept: an FMAC result's MAC / status / clip flags arrive 4 cycles later, Q (DIV /
//! SQRT / RSQRT) and P (EFU) arrive after their latencies, and reading a VF register an
//! FMAC wrote in the last 4 cycles stalls until it's ready (so the flags line up as on
//! hardware). The upper instruction's result wins when both halves write one register,
//! and the lower half reads registers as they were before the upper half's write.
//! Programs run to completion when started (MSCAL / VCALLMS / CMSAR1).

use serde::{Deserialize, Serialize};

use crate::common::cpu::r5900::fpu::{from_f64, ps2_div, to_f64};

const MAC_LATENCY: u64 = 4;
/// one program's cap (cycles) in case one never ends
const MAX_CYCLES: u64 = 4_000_000;

// status flag bits
pub const ST_Z: u32 = 1;
pub const ST_S: u32 = 2;
pub const ST_U: u32 = 4;
pub const ST_O: u32 = 8;
pub const ST_I: u32 = 16;
pub const ST_D: u32 = 32;

/// A PATH1 transfer under way: the next quadword, the current GIFtag's quadwords left
/// (None: a tag is next), whether that tag ends the packet, the cycle of the next read
#[derive(Clone, Copy, Serialize, Deserialize)]
struct Kick { addr: u32, left: Option<u32>, eop: bool, at: u64, tags: u32 }

/// A result's flags on their way: MAC + status, or (`is_clip`) a CLIP judgement (shifted
/// in) or an FCSET (`clip` with `CLIP_SET`: replaces the clip flag)
#[repr(C)]
#[derive(Clone, Copy, Serialize, Deserialize, Default)]
pub(crate) struct Flags { pub at: u64, pub mac: u32, pub stat: u32, pub clip: u32, pub is_clip: u32 }

/// The flags pipeline: a ring (translated code pushes and pops it too)
#[repr(C)]
#[derive(Clone, Copy, Serialize, Deserialize, Default)]
pub(crate) struct FlagQ { pub q: [Flags; 16], pub head: u32, pub len: u32 }

impl FlagQ {
    pub fn front(&self) -> Option<&Flags> { (self.len > 0).then(|| &self.q[self.head as usize & 15]) }
    pub fn back(&self) -> Option<&Flags> { (self.len > 0).then(|| &self.q[(self.head + self.len - 1) as usize & 15]) }
    pub fn pop_front(&mut self) { if self.len > 0 { self.head = (self.head + 1) & 15; self.len -= 1; } }
    pub fn push_back(&mut self, f: Flags) {
        debug_assert!(self.len < 16);
        if self.len == 16 { self.pop_front(); }
        self.q[(self.head + self.len) as usize & 15] = f;
        self.len += 1;
    }
    /// Drop the CLIP entries (FCSET before 0443, `PS2_VU_FCSET_LATE=0`)
    pub fn drop_clips(&mut self) {
        let keep: Vec<Flags> = (0..self.len).map(|k| self.q[(self.head + k) as usize & 15]).filter(|f| f.is_clip == 0).collect();
        self.head = 0;
        self.len = 0;
        for f in keep { self.push_back(f); }
    }
}

/// A clip-flag entry that sets the flag (FCSET) instead of shifting a judgement in
pub(crate) const CLIP_SET: u32 = 0x8000_0000;

/// The clip flag after a clip entry lands
#[inline]
pub(crate) fn clip_land(old: u32, c: u32) -> u32 {
    if c & CLIP_SET != 0 { c & 0xFF_FFFF } else { (old << 6 | c) & 0xFF_FFFF }
}

/// FCSET goes through the clip pipeline like CLIP (4 cycles, in order; `PS2_VU_FCSET_LATE=0`:
/// at once, dropping CLIP judgements still on their way, as before 0443)
pub(crate) fn fcset_late() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_VU_FCSET_LATE").map_or(true, |v| v.trim() != "0"))
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Vu {
    pub vu1: bool,
    pub vf: [[u32; 4]; 32],
    pub vi: [u16; 16],
    pub acc: [u32; 4],
    pub q: u32,
    pub p: u32,
    pub i: u32,
    pub r: u32,
    pub status: u32,
    pub mac: u32,
    pub clip: u32,
    pub pc: u32,
    pub tpc: u32,
    pub running: bool,
    /// bumped by every write to micro memory (MPG, EE stores): translated blocks are
    /// checked against the code again only after one
    #[serde(skip)]
    pub code_gen: u64,
    /// micro-mode cycles run by translated blocks / by the interpreter with the JIT on
    #[serde(skip)]
    pub jit_cycles: u64,
    #[serde(skip)]
    pub interp_cycles: u64,
    /// cycle count of the current program
    pub cycle: u64,
    /// (unused: keeps the serialized layout of patch 0270 and earlier)
    vf_ready_old: [u64; 32],
    acc_ready_old: u64,
    /// per register and field (x y z w): the cycle an FMAC's result lands (always 0
    /// between programs)
    /// (u32: a program runs at most MAX_CYCLES; half the cache lines to clear and read)
    #[serde(skip)]
    vf_ready: [[u32; 4]; 32],
    #[serde(skip)]
    acc_ready: u64,
    #[serde(with = "flagq_serde")]
    pub(crate) flags: FlagQ,
    q_pend: Option<(u64, u32, u32)>,
    p_pend: Option<(u64, u32)>,
    /// branch target after the delay slot
    #[serde(with = "branch_serde")]
    pub(crate) branch: u32,
    /// E bit seen: stop after the next pair
    ending: u8,
    /// XGKICK in progress (PATH1 reads the packet a quadword a cycle while the program
    /// goes on, so stores just after the kick still make it into the packet)
    #[serde(default)]
    kick: Option<Kick>,
    /// debugging: where the last program started
    #[serde(skip)]
    pub start_pc: u32,
    /// host time spent running programs (ns)
    #[serde(skip)]
    pub host_ticks: u64,
    /// debugging: copy the VU and its data memory as program number `snap_at` starts
    #[serde(skip)]
    pub snap_at: u64,
    /// VU0 only: VU1's registers, which VU0 micro programs reach at quadwords 400h-43Fh
    /// (set by `Hw::run_vu0` around a program; 0: none)
    #[serde(skip)]
    pub peer: Peer,
    #[serde(skip)]
    pub snap: Option<(Box<Vu>, Vec<u8>, Vec<u8>)>,
    /// VU1: VIF1's TOP / ITOP, read by XTOP / XITOP
    pub top: u16,
    pub itop: u16,
    /// debugging
    #[serde(skip)]
    pub programs: u64,
    #[serde(skip)]
    pub kicks: u64,
    /// per instruction pair: the VF registers it reads (stall check), decoded once
    #[serde(skip)]
    reads: Vec<Reads>,
    /// per instruction pair: stall inputs and VI target, decoded once (PCSX2 stall model)
    #[serde(skip)]
    dec: Vec<Dec>,
    /// the last four pairs' VI writes (register, value before, a flag read)
    #[serde(skip)]
    pub(crate) vi_hist: [u32; 5],
    #[serde(skip)]
    br_stalled: bool,
    #[serde(skip)]
    pub illegal: u64,
    /// cycles run, all programs (speed report)
    #[serde(skip)]
    pub total_cycles: u64,
    /// the JIT's view: the earliest cycle a flag / Q / P result lands (never later than
    /// the truth; 0 = check), whether an XGKICK is running, the upper result waiting for
    /// its commit
    #[serde(skip)]
    next_due: u64,
    /// the earliest Q / P result (u64::MAX: none)
    #[serde(skip)]
    qp_due: u64,
    #[serde(skip)]
    kick_on: bool,
    #[serde(skip)]
    up_pend: Option<(Dst, [u32; 4], bool)>,
    #[serde(skip)]
    pub jit: JitCell,
    /// VU0: the EE has read status (CFC2 16) at least once; until then translated programs
    /// leave out the sticky bits of pushes nothing can see (`vu0_lazy_sticky`)
    #[serde(skip)]
    pub status_read: bool,
    /// VU0: frame of the last status read, and the current frame (set each line)
    #[serde(skip)]
    pub status_read_at: u64,
    #[serde(skip)]
    pub frame: u64,
}

/// The layouts recordings and states were saved with (flags as a VecDeque of
/// {at, mac, stat, clip: Option}, the branch as an Option)
mod flagq_serde {
    use super::{FlagQ, Flags};
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    #[derive(Serialize, Deserialize)]
    struct Old { at: u64, mac: u32, stat: u32, clip: Option<u32> }
    pub fn serialize<S: Serializer>(q: &FlagQ, s: S) -> Result<S::Ok, S::Error> {
        let v: std::collections::VecDeque<Old> = (0..q.len).map(|k| {
            let f = q.q[(q.head + k) as usize & 15];
            Old { at: f.at, mac: f.mac, stat: f.stat, clip: (f.is_clip != 0).then_some(f.clip) }
        }).collect();
        v.serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<FlagQ, D::Error> {
        let v = std::collections::VecDeque::<Old>::deserialize(d)?;
        let mut q = FlagQ::default();
        for o in v { q.push_back(Flags { at: o.at, mac: o.mac, stat: o.stat, clip: o.clip.unwrap_or(0), is_clip: o.clip.is_some() as u32 }); }
        Ok(q)
    }
}
mod branch_serde {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    pub fn serialize<S: Serializer>(b: &u32, s: S) -> Result<S::Ok, S::Error> { (*b != super::NO_BRANCH).then_some(*b).serialize(s) }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<u32, D::Error> { Ok(Option::<u32>::deserialize(d)?.unwrap_or(super::NO_BRANCH)) }
}

/// No branch waiting for its delay slot
pub(crate) const NO_BRANCH: u32 = u32::MAX;

/// PS2_VU_BRANCH_VI=0: branches read VI as it stands
pub(crate) fn branch_vi_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_VU_BRANCH_VI").map_or(true, |v| v != "0"))
}

/// A `vi_hist` entry: VI `r` was written (it held `old`), by a flag read or a load
/// (`vi_late`) when `flag`
pub(crate) fn hist(r: usize, old: u16, flag: bool) -> u32 { 1 << 31 | (flag as u32) << 24 | (r as u32) << 16 | old as u32 }

/// PS2_VU0_LAZY_STICKY=0: VU0 programs always keep the sticky status bits. Otherwise they
/// leave out those of dead pushes (pushes a later one replaces before anything can see
/// them) while the EE has never read VU0's status (CFC2 16) and no VU0 program can see
/// sticky bits (Jak and Daxter: ~20 K VU0 programs a frame, no CFC2 16 in its code).
/// The first status read switches them back; only the sticky bits of that one read can
/// miss earlier dead pushes'.
/// `=force`: leave them out even after status reads (a test: whether a game needs them).
/// A read keeps them only for `PS2_VU0_LAZY_AFTER` frames (default 600, 10 s): Jak reads
/// status 1.2 M times while it boots (pc 267028, frame 52 on) and never in game
pub fn vu0_lazy_after() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("PS2_VU0_LAZY_AFTER").ok().and_then(|v| v.parse().ok()).unwrap_or(600))
}
/// The settings `Vu::run` / `settle` look at on every program, read once
pub(crate) struct RunCfg {
    /// VU_JITCHECK
    pub check: bool,
    /// PS2_VU_JIT (not 0)
    pub jit: bool,
    /// PS2_VU_STALLS (not old)
    pub stalls: bool,
    pub lazy_after: u64,
    /// PS2_VU0_LAZY_STICKY: 0 off, 1 on, 2 force
    pub lazy_mode: u8,
    /// VU_CYC
    pub cyc_log: bool,
    /// a program with no XGKICK left skips the PATH1 pump (`PS2_VU_KICK_SKIP=0`: old)
    pub kick_skip: bool,
}
pub(crate) fn run_cfg() -> &'static RunCfg {
    static C: std::sync::OnceLock<RunCfg> = std::sync::OnceLock::new();
    C.get_or_init(|| {
        RunCfg {
            check: std::env::var("VU_JITCHECK").is_ok(), jit: super::vu_jit::enabled(), stalls: pcsx2_stalls(),
            lazy_after: vu0_lazy_after(), lazy_mode: vu0_lazy_mode(), cyc_log: std::env::var("VU_CYC").is_ok(),
            kick_skip: std::env::var("PS2_VU_KICK_SKIP").map_or(true, |v| v != "0"),
        }
    })
}
pub fn vu0_lazy_sticky() -> bool { vu0_lazy_mode() != 0 }
pub fn vu0_lazy_force() -> bool { vu0_lazy_mode() == 2 }
fn vu0_lazy_mode() -> u8 {
    static ON: std::sync::OnceLock<u8> = std::sync::OnceLock::new();
    *ON.get_or_init(|| match std::env::var("PS2_VU0_LAZY_STICKY").as_deref() { Ok("0") => 0, Ok("force") => 2, _ => 1 })
}

/// The VU JIT's translations (not copied with the VU)
#[derive(Default)]
pub struct JitCell(pub Option<Box<super::vu_jit::VuJit>>);
impl Clone for JitCell { fn clone(&self) -> Self { JitCell(None) } }

/// Field offsets for translated code
#[derive(Clone, Copy)]
pub(crate) struct JitOffsets {
    pub pc: usize, pub cycle: usize, pub vf_ready: usize, pub br_stalled: usize,
    pub next_due: usize, pub kick_on: usize, pub ending: usize, pub running: usize,
    pub vf: usize, pub vi: usize, pub acc: usize, pub acc_ready: usize, pub q: usize, pub i: usize,
    pub flags: usize, pub fl_head: usize, pub fl_len: usize, pub branch: usize, pub vi_hist: usize,
    pub qp_due: usize, pub mac: usize, pub status: usize, pub clip: usize, pub q_pend: usize, pub p_pend: usize, pub p: usize,
}

/// An FMAC op's (kind, source, to ACC) from a 2048-entry table of `up_class`
pub(crate) fn fmac_class(op: u32) -> Option<(u8, u8, bool)> {
    static T: std::sync::OnceLock<Vec<UpClass>> = std::sync::OnceLock::new();
    let t = T.get_or_init(|| (0..0x800).map(up_class).collect());
    match t[(op & 0x7FF) as usize] { UpClass::Fm(k, s, a) => Some((k, s, a)), _ => None }
}

/// FMAC macro ops may be done inline by the EE JIT: the direct path is on and the VU
/// adder rule (`vu_add_mask`, which `fmac4` then follows) is off
pub(crate) fn macro_inline_ok() -> bool { macro_direct() && !crate::common::cpu::r5900::fpu::vu_add_mask() }

/// PS2_VU0_MACRO_DIRECT=0: FMAC macro ops through `macro_op` (before 0467)
fn macro_direct() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| macro_fast() && std::env::var("PS2_VU0_MACRO_DIRECT").map_or(true, |v| v != "0"))
}

/// Upper macro ops take the settled short path (`Vu::macro_op`; PS2_VU0_MACRO_SLOW=1: off)
fn macro_fast() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("PS2_VU0_MACRO_SLOW").is_none())
}

/// How an `Option` of a tuple lies in memory, for translated code: per 8-byte word that
/// isn't the fields, its value when Some (to store) and a mask of its tag bytes with
/// their values when Some and when None (to test: other bytes there are padding), and
/// the fields' offsets. Found by looking at this build's values (`fields` makes a Some
/// from probe numbers); None if they don't come apart that way
#[allow(clippy::type_complexity)]
fn opt_layout<T: Copy>(fields: impl Fn(&[u64]) -> Option<T>, widths: &[usize]) -> Option<(Vec<(usize, u64, u64, u64, u64)>, Vec<usize>)> {
    let n = std::mem::size_of::<Option<T>>();
    if n % 8 != 0 { return None; }
    let bytes = |v: Option<T>| {
        let mut m = std::mem::MaybeUninit::<Option<T>>::zeroed();
        m.write(v);
        // SAFETY: n bytes of an initialised (zeroed, then written) value
        unsafe { std::slice::from_raw_parts(m.as_ptr() as *const u8, n) }.to_vec()
    };
    let probe: Vec<u64> = (0..widths.len() as u64).map(|k| 0x0102_0304_0506_0708u64.wrapping_add(k * 0x1010_1010_1010_1010)).collect();
    let s = bytes(fields(&probe));
    let offs: Option<Vec<usize>> = widths.iter().zip(&probe).map(|(&w, &p)| {
        let pat = &p.to_le_bytes()[..w];
        (0..=n - w).find(|&k| &s[k..k + w] == pat)
    }).collect();
    let offs = offs?;
    let in_field = |k: usize| widths.iter().zip(&offs).any(|(&w, &o)| (o..o + w).contains(&k));
    let some0 = bytes(fields(&vec![0; widths.len()]));
    let none = bytes(None);
    let word = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    // tag bytes: Some (both) and None differ there
    let tagb = |k: usize| !in_field(k) && some0[k] == s[k] && some0[k] != none[k];
    let words: Vec<(usize, u64, u64, u64, u64)> = (0..n / 8).filter(|w| !(8 * w..8 * w + 8).any(in_field)).map(|w| {
        let o = 8 * w;
        let mask = (0..8).fold(0u64, |m, b| if tagb(o + b) { m | 0xFF << (8 * b) } else { m });
        (o, word(&some0, o), mask, word(&some0, o) & mask, word(&none, o) & mask)
    }).collect();
    // every tag byte in a whole word (stores write whole words)
    let tags_in_words = (0..n).filter(|&k| tagb(k)).all(|k| words.iter().any(|&(o, ..)| (o..o + 8).contains(&k)));
    let differ = words.iter().any(|&(_, _, m, ..)| m != 0);
    (tags_in_words && differ).then_some((words, offs))
}

/// `opt_layout` of `Vu::q_pend` (at, value, D / I bits) and `Vu::p_pend` (at, value)
#[allow(clippy::type_complexity)]
pub(crate) fn pend_layouts() -> Option<((Vec<(usize, u64, u64, u64, u64)>, Vec<usize>), (Vec<(usize, u64, u64, u64, u64)>, Vec<usize>))> {
    #[allow(clippy::type_complexity)]
    static L: std::sync::OnceLock<Option<((Vec<(usize, u64, u64, u64, u64)>, Vec<usize>), (Vec<(usize, u64, u64, u64, u64)>, Vec<usize>))>> = std::sync::OnceLock::new();
    L.get_or_init(|| {
        let q = opt_layout(|p| Some((p[0], p[1] as u32, p[2] as u32)), &[8, 4, 4])?;
        let p = opt_layout(|p| Some((p[0], p[1] as u32)), &[8, 4])?;
        Some((q, p))
    }).clone()
}

impl Vu {
    pub fn new(vu1: bool) -> Self {
        let mut vf = [[0u32; 4]; 32];
        vf[0][3] = 0x3F80_0000;
        Self {
            vu1, vf, vi: [0; 16], acc: [0; 4], q: 0, p: 0, i: 0, r: 0, status: 0, mac: 0, clip: 0,
            pc: 0, tpc: 0, running: false, cycle: 0, vf_ready: [[0; 4]; 32], acc_ready: 0, vf_ready_old: [0; 32], acc_ready_old: 0,
            flags: FlagQ::default(), q_pend: None, p_pend: None, branch: NO_BRANCH, ending: 0,
            snap_at: 0, peer: Peer::default(), snap: None, host_ticks: 0, reads: Vec::new(), dec: Vec::new(), vi_hist: [0; 5], br_stalled: false, start_pc: 0, kick: None, top: 0, itop: 0, programs: 0, kicks: 0, illegal: 0, total_cycles: 0, next_due: 0, qp_due: 0, code_gen: 0, jit_cycles: 0, interp_cycles: 0, kick_on: false, up_pend: None, jit: JitCell(None), status_read: false, status_read_at: 0, frame: 0,
        }
    }

    pub fn get_vf(&self, r: usize) -> u128 {
        let v = &self.vf[r & 31];
        v.iter().enumerate().fold(0, |a, (k, &x)| a | (x as u128) << (32 * k))
    }
    pub fn set_vf(&mut self, r: usize, q: u128) {
        if r & 31 == 0 { return; }
        for k in 0..4 { self.vf[r & 31][k] = (q >> (32 * k)) as u32; }
    }

    /// COP2 control registers 16-31 (CFC2 / CTC2): everything pending lands first
    pub fn ctrl_read(&mut self, r: usize) -> u32 {
        // (status read: VU0 programs keep every sticky bit from now on)
        self.settle();
        match r {
            0..=15 => self.vi[r] as u32,
            16 => { self.status_read = true; self.status_read_at = self.frame; self.status }
            17 => self.mac,
            18 => self.clip,
            20 => self.r,
            21 => self.i,
            22 => self.q,
            23 => self.p,
            26 => self.tpc / 8,
            _ => 0,
        }
    }
    pub fn ctrl_write(&mut self, r: usize, v: u32) {
        self.settle();
        match r {
            1..=15 => self.vi[r] = v as u16,
            16 => self.status = (self.status & 0x3F) | (v & 0xFC0),
            17 => self.mac = v & 0xFFFF,
            18 => self.clip = v & 0xFF_FFFF,
            20 => self.r = v & 0x7F_FFFF,
            21 => self.i = v,
            22 => self.q = v,
            23 => self.p = v,
            _ => {}
        }
    }

    /// Land every result still in a pipeline (end of a program, or macro mode)
    pub fn settle(&mut self) {
        self.cycle = self.cycle.max(self.flags.back().map_or(0, |f| f.at));
        self.land_flags();
        if let Some((at, _, _)) = self.q_pend { self.cycle = self.cycle.max(at); }
        if let Some((at, _)) = self.p_pend { self.cycle = self.cycle.max(at); }
        self.land_q();
        self.land_p();
        self.vf_ready = [[0; 4]; 32];
        self.vi_hist = [0; 5];
        self.acc_ready = 0;
        self.cycle = 0;
    }

    pub(crate) fn land_flags(&mut self) {
        while let Some(f) = self.flags.front().copied() {
            if f.at > self.cycle { break; }
            self.flags.pop_front();
            if f.is_clip != 0 {
                self.clip = clip_land(self.clip, f.clip);
            } else {
                self.mac = f.mac;
                self.status = (self.status & !0xF) | f.stat | (f.stat << 6);
            }
        }
    }
    /// WAITQ's stall (before the pair runs)
    pub(crate) fn wait_q(&mut self) {
        if let Some((at, _, _)) = self.q_pend { self.cycle = self.cycle.max(at); }
    }

    fn land_q(&mut self) {
        if let Some((at, v, st)) = self.q_pend {
            if at <= self.cycle {
                self.q = v;
                self.status = (self.status & !(ST_I | ST_D)) | st | (st << 6);
                self.q_pend = None;
            }
        }
    }
    fn land_p(&mut self) {
        if let Some((at, v)) = self.p_pend {
            if at <= self.cycle { self.p = v; self.p_pend = None; }
        }
    }

    /// Start a micro program at `addr` (bytes)
    pub fn start(&mut self, addr: u32) {
        let addr = addr & self.pc_mask();
        self.start_pc = addr;
        self.pc = addr;
        self.running = true;
        self.branch = NO_BRANCH;
        self.ending = 0;
        self.programs += 1;
    }

    /// Run until the program ends. `code` / `data` are this VU's memories; XGKICK
    /// packets go to `path1`.
    pub fn run(&mut self, code: &[u8], data: &mut [u8], path1: &mut Vec<u128>) {
        if self.snap_at != 0 && self.snap_at == self.programs && self.snap.is_none() {
            let mut me = self.clone();
            me.snap_at = 0;
            self.snap = Some((Box::new(me), data.to_vec(), code.to_vec()));
        }
        let start = self.cycle;
        // (host time in TSC ticks: Instant::now twice a program cost ~3% of Jak's
        // emulation thread; `hclock::ns_per_tick` converts)
        let t0 = super::hclock::ticks();
        if self.dec.len() != code.len() / 8 { self.dec = vec![Dec::default(); code.len() / 8]; }
        let cfg = run_cfg();
        // debugging: VU_JITCHECK=1 runs each program on the interpreter too and reports
        // the first one whose results differ
        let reference = if cfg.check && cfg.jit {
            let mut v = self.clone();
            let mut d = data.to_vec();
            let mut p = path1.clone();
            v.snap_at = 1;      // (keeps the JIT out of it)
            v.programs = 0;
            let mut ti = Vec::new();
            while v.running {
                ti.push((v.pc, v.cycle, v.vi));
                v.step(code, &mut d, &mut p);
                if v.cycle - start > MAX_CYCLES { v.running = false; }
            }
            v.pump_kick(&d, &mut p, u64::MAX);
            Some((v, d, p, ti))
        } else { None };
        if cfg.jit && cfg.stalls && self.snap_at == 0 {
            self.kick_on = self.kick.is_some();
            self.recalc_due();
            let mut j = self.jit.0.take().unwrap_or_default();
            // (the EE reads VU0's status / MAC with CFC2: no flag shortcuts there, but for
            // the sticky bits of dead pushes until the EE has read status once)
            if !self.vu1 {
                let recent = self.status_read && self.frame.wrapping_sub(self.status_read_at) < cfg.lazy_after;
                j.set_vu0_mode((recent && cfg.lazy_mode != 2) || cfg.lazy_mode == 0);
            }
            let mut ctx = super::vu_jit::Ctx::new(self as *mut Vu, data, path1 as *mut _);
            ctx.limit = start + MAX_CYCLES;
            let mut tk = 0;
            let mut reported = false;
            let mut leader = true;
            while self.running {
                if let Some((_, _, _, ti)) = reference.as_ref() {
                    let st = (self.pc, self.cycle, self.vi);
                    while tk < ti.len() && ti[tk] != st { tk += 1; }
                    if tk == ti.len() && !reported {
                        reported = true;
                        println!("   JIT state unseen: pc {:04X} cycle {} (last block start {:04X?})", st.0, st.1, j.last);
                    }
                }
                match j.get(code, self.pc, leader, self.code_gen) {
                    // SAFETY: the block only touches the VU, data memory and path1 through ctx
                    Some(f) => {
                        let c0 = self.cycle;
                        unsafe { j.last = Some(self.pc); ctx.vu = self as *mut Vu; super::vu_jit::call_block(f, &mut ctx) };
                        self.jit_cycles += self.cycle - c0;
                        leader = true;
                    }
                    None => {
                        let next = self.pc.wrapping_add(8);
                        let c0 = self.cycle;
                        self.step(code, data, path1);
                        self.interp_cycles += self.cycle - c0;
                        self.kick_on = self.kick.is_some();
                        self.recalc_due();
                        leader = self.pc != next;
                    }
                }
                if self.cycle - start > MAX_CYCLES { self.running = false; }
            }
            self.jit.0 = Some(j);
        }
        while self.running {
            self.step(code, data, path1);
            if self.cycle - start > MAX_CYCLES { self.running = false; }
        }
        if self.kick.is_some() || !cfg.kick_skip { self.pump_kick(data, path1, u64::MAX); }
        if let Some((mut v, d, p, _)) = reference {
            // (translated code lands flags / Q / P only when read: compare with all due landed)
            v.jit_land();
            self.jit_land();
            let same = v.pc == self.pc && v.cycle == self.cycle && v.vf == self.vf && v.vi == self.vi && v.acc == self.acc
                && v.q == self.q && v.p == self.p && v.mac == self.mac && v.status == self.status && v.clip == self.clip
                && d == *data && p == *path1;
            if !same {
                println!("VU JIT differs in program {} (start {:04X}): pc {:04X}/{:04X} cycle {}/{} vi {:X?}/{:X?} data same {} out same {}",
                    self.programs, self.start_pc, v.pc, self.pc, v.cycle, self.cycle, v.vi, self.vi, d == *data, p == *path1);
                for r in 0..32 { if v.vf[r] != self.vf[r] { println!("   vf{r} {:08X?} / {:08X?}", v.vf[r], self.vf[r]); } }
            }
        }
        self.tpc = self.pc;
        self.total_cycles += self.cycle - start;
        {
            if cfg.cyc_log {
                println!("vu prog {} at {:04X}: {} cycles, pc {:04X}, out {}", self.programs, self.start_pc, self.cycle - start, self.pc, path1.len());
            }
        }
        self.host_ticks += super::hclock::ticks().wrapping_sub(t0);
        self.settle();
    }

    pub fn step(&mut self, code: &[u8], data: &mut [u8], path1: &mut Vec<u128>) {
        let a = self.pc as usize & (code.len() - 1) & !7;
        let lo = u32::from_le_bytes(code[a..a + 4].try_into().unwrap());
        let hi = u32::from_le_bytes(code[a + 4..a + 8].try_into().unwrap());
        // a branch in the pair before: this pair is its delay slot
        let delay = std::mem::replace(&mut self.branch, NO_BRANCH);
        self.pc = self.pc.wrapping_add(8) & self.pc_mask();

        // stalls: VF sources an FMAC is still writing
        // (per field, as PCSX2 does; vf0 never stalls; ACC chains don't stall)
        let mut ready = 0;
        let fine = pcsx2_stalls();
        let k = a >> 3;
        if k >= self.dec.len() { self.dec = vec![Dec::default(); code.len() / 8]; }
        let raw = (hi as u64) << 32 | lo as u64;
        if !self.dec[k].ok || self.dec[k].raw != raw { self.dec[k] = Dec::decode(lo, hi); }
        let d = self.dec[k];
        if fine {
            for &(r, m) in &d.rd[..d.n as usize] {
                let t = &self.vf_ready[r as usize];
                for f in 0..4 { if m & (8 >> f) != 0 { ready = ready.max(t[f] as u64); } }
            }
        } else {
            // patch 0270's model: whole registers (all fields share one time), vf0 included
            if self.reads.len() != code.len() / 8 { self.reads = vec![Reads::default(); code.len() / 8]; }
            let d = &mut self.reads[k];
            if d.lo != lo || d.hi != hi || !d.valid { *d = Reads::decode(lo, hi); }
            let (mut m, acc) = (d.vf, d.acc);
            while m != 0 {
                let r = m.trailing_zeros() as usize;
                m &= m - 1;
                ready = ready.max(self.vf_ready[r][0] as u64);
            }
            if acc { ready = ready.max(self.acc_ready); }
        }
        self.br_stalled = ready > self.cycle;
        self.cycle = self.cycle.max(ready);
        // WAITQ stalls the whole pair: the upper half reads the new Q (DDS's city: MULq
        // beside WAITQ after DIV used the previous vertex's Q). So does a DIV / SQRT /
        // RSQRT while the last one is still running (Katamari's clipper: MULq beside the
        // next vertex's DIV must read this vertex's 1/w)
        if hi & (1 << 31) == 0 && (is_waitq(lo) || (is_qop(lo) && qop_waits())) { self.wait_q(); }
        self.land_flags();
        self.land_q();
        self.land_p();
        if self.kick.is_some() { self.pump_kick(data, path1, self.cycle); }

        let up = (d.up)(self, hi);
        let h = &mut self.vi_hist;
        (h[4], h[3], h[2], h[1]) = (h[3], h[2], h[1], h[0]);
        if hi & (1 << 31) != 0 {
            self.i = lo;                                     // I bit: the lower word is I
            self.vi_hist[0] = 0;
        } else {
            // the VI this pair changed (if any), for the branch delay below
            let r = d.vit as usize;
            let before = self.vi[r];
            (d.lo)(self, lo, data, path1);
            self.vi_hist[0] = if r != 0 && self.vi[r] != before { hist(r, before, d.vflag) } else { 0 };
        }
        self.commit(up);
        self.cycle += 1;
        if delay != NO_BRANCH { self.pc = delay; }
        if self.ending > 0 {
            self.ending -= 1;
            if self.ending == 0 { self.running = false; }
        }
        if hi & (1 << 30) != 0 { self.ending = 1; }
    }

    // ------------------------------------------------------------ for the JIT

    pub(crate) fn jit_prepare(&mut self) { self.kick_on = self.kick.is_some(); self.recalc_due(); }
    fn recalc_due(&mut self) {
        let mut d = u64::MAX;
        if let Some((at, _, _)) = self.q_pend { d = d.min(at); }
        if let Some((at, _)) = self.p_pend { d = d.min(at); }
        self.qp_due = d;
        self.next_due = d.min(self.flags.front().map_or(u64::MAX, |f| f.at));
    }
    pub(crate) fn jit_offsets() -> JitOffsets {
        use std::mem::offset_of;
        JitOffsets { pc: offset_of!(Vu, pc), cycle: offset_of!(Vu, cycle), vf_ready: offset_of!(Vu, vf_ready),
            br_stalled: offset_of!(Vu, br_stalled), next_due: offset_of!(Vu, next_due), kick_on: offset_of!(Vu, kick_on),
            ending: offset_of!(Vu, ending), running: offset_of!(Vu, running),
            vf: offset_of!(Vu, vf), vi: offset_of!(Vu, vi), acc: offset_of!(Vu, acc), acc_ready: offset_of!(Vu, acc_ready),
            q: offset_of!(Vu, q), i: offset_of!(Vu, i), flags: offset_of!(Vu, flags) + offset_of!(FlagQ, q),
            fl_head: offset_of!(Vu, flags) + offset_of!(FlagQ, head), fl_len: offset_of!(Vu, flags) + offset_of!(FlagQ, len),
            branch: offset_of!(Vu, branch), vi_hist: offset_of!(Vu, vi_hist),
            qp_due: offset_of!(Vu, qp_due), mac: offset_of!(Vu, mac), status: offset_of!(Vu, status), clip: offset_of!(Vu, clip),
            q_pend: offset_of!(Vu, q_pend), p_pend: offset_of!(Vu, p_pend), p: offset_of!(Vu, p) }
    }
    pub(crate) fn jit_bvi(&self, r: usize) -> u32 { self.bvi(r) as u32 }
    pub(crate) fn jit_wait_q(&mut self) { self.wait_q(); self.recalc_due(); }
    /// The (register, fields) a pair waits for (as `step`)
    pub(crate) fn jit_reads(lo: u32, hi: u32) -> Vec<(usize, u32)> {
        let d = Dec::decode(lo, hi);
        d.rd[..d.n as usize].iter().map(|&(r, m)| (r as usize, m as u32)).collect()
    }
    pub(crate) fn jit_upper_fn(hi: u32) -> usize { up_handler(hi) as usize }
    pub(crate) fn jit_lower_fn(lo: u32) -> usize { lo_handler(lo) as usize }
    /// The VI the lower half may write, and bit 8: a flag read or ILW / ILWR (`vi_late`)
    pub(crate) fn jit_vit(lo: u32) -> u32 {
        lower_vi_target(lo) as u32 | (vi_late(lo) as u32) << 8
    }
    pub(crate) fn jit_land(&mut self) {
        self.land_flags();
        self.land_q();
        self.land_p();
        self.recalc_due();
    }
    pub(crate) fn jit_kick(&mut self, data: &[u8], path1: &mut Vec<u128>) {
        self.pump_kick(data, path1, self.cycle);
        self.kick_on = self.kick.is_some();
    }
    // (translated code lands MAC / status / CLIP only where they're read: the handlers
    // land what's due first)
    pub(crate) fn jit_upper(&mut self, hi: u32, f: fn(&mut Vu, u32) -> Option<(Dst, [u32; 4], bool)>) {
        self.land_flags();
        self.land_q();
        self.land_p();
        self.up_pend = f(self, hi);
        self.recalc_due();
    }
    pub(crate) fn jit_lower(&mut self, lo: u32, f: fn(&mut Vu, u32, &mut [u8], &mut Vec<u128>), vit: u32, data: &mut [u8], path1: &mut Vec<u128>) {
        self.land_flags();
        self.land_q();
        self.land_p();
        let h = &mut self.vi_hist;
        (h[4], h[3], h[2], h[1]) = (h[3], h[2], h[1], h[0]);
        let r = (vit & 0xFF) as usize;
        let before = self.vi[r];
        f(self, lo, data, path1);
        self.vi_hist[0] = if r != 0 && self.vi[r] != before { hist(r, before, vit & 0x100 != 0) } else { 0 };
        self.kick_on = self.kick.is_some();
        self.recalc_due();
    }
    pub(crate) fn jit_commit(&mut self) {
        let up = self.up_pend.take();
        self.commit(up);
    }

    /// Write an upper instruction's result (after the lower half has run)
    fn commit(&mut self, up: Option<(Dst, [u32; 4], bool)>) {
        let Some((r, v, flags)) = up else { return };
        match r {
            Dst::Vf(r, dest) => {
                if r != 0 {
                    for k in 0..4 { if dest & (8 >> k) != 0 { self.vf[r][k] = v[k]; } }
                }
                // every upper result takes the FMAC's 4 cycles (MAX / MINI / FTOI / ITOF /
                // ABS too, though they set no flags)
                if pcsx2_stalls() {
                    if r != 0 {
                        for k in 0..4 { if dest & (8 >> k) != 0 { self.vf_ready[r][k] = (self.cycle + MAC_LATENCY) as u32; } }
                    }
                } else if flags {
                    // (the model games ran with up to 0270: whole register, flag-setting ops)
                    self.vf_ready[r] = [(self.cycle + MAC_LATENCY) as u32; 4];
                }
            }
            Dst::Acc(dest) => {
                for k in 0..4 { if dest & (8 >> k) != 0 { self.acc[k] = v[k]; } }
                self.acc_ready = self.cycle + MAC_LATENCY;
            }
        }
    }

    /// One COP2 macro instruction (CO bit set) other than VCALLMS / VCALLMSR: results
    /// and flags land at once
    pub fn macro_op(&mut self, op: u32, data: &mut [u8]) { self.macro_op_with(op, data, macro_fast()) }

    /// Nothing in VU0's pipeline: a macro op's result and flags may go straight in
    #[inline]
    pub fn settled(&self) -> bool { self.flags.len == 0 && self.cycle == 0 && self.q_pend.is_none() && self.p_pend.is_none() }

    /// An FMAC macro op (ADD / SUB / MUL / MADD / MSUB with any source, to a VF or ACC)
    /// with everything settled, done directly: the same result and flags as
    /// `macro_op_with`'s short path without its layers (opcode table, flag queue push /
    /// pop). False: not such an op or not settled; the caller takes the usual way.
    /// `PS2_VU0_MACRO_DIRECT=0` off.
    #[inline]
    pub fn macro_fmac(&mut self, op: u32) -> bool {
        if !macro_direct() || !self.settled() { return false; }
        let Some((k, src, acc)) = fmac_class(op) else { return false };
        let dest = op >> 21 & 15;
        if dest == 0 { return false; }
        let ft = (op >> 16 & 31) as usize;
        let fs = (op >> 11 & 31) as usize;
        let fd = (op >> 6 & 31) as usize;
        let a = self.vf[fs];
        let b = match src { BC => [self.vf[ft][(op & 3) as usize]; 4], Q => [self.q; 4], I => [self.i; 4], _ => self.vf[ft] };
        use super::vu_simd as v;
        let (res, fl) = match k {
            ADD => v::fmac4::<{ v::ADD }>(a, b, self.acc),
            SUB => v::fmac4::<{ v::SUB }>(a, b, self.acc),
            MUL => v::fmac4::<{ v::MUL }>(a, b, self.acc),
            MADD => v::fmac4::<{ v::MADD }>(a, b, self.acc),
            _ => v::fmac4::<{ v::MSUB }>(a, b, self.acc),
        };
        if acc {
            for i in 0..4 { if dest & (8 >> i) != 0 { self.acc[i] = res[i]; } }
        } else if fd != 0 {
            for i in 0..4 { if dest & (8 >> i) != 0 { self.vf[fd][i] = res[i]; } }
        }
        let m4 = dest & 15;
        let mac = v::mac4(res, fl) & (m4 | m4 << 4 | m4 << 8 | m4 << 12);
        let stat = (mac & 0xF != 0) as u32 * ST_Z | (mac & 0xF0 != 0) as u32 * ST_S
            | (mac & 0xF00 != 0) as u32 * ST_U | (mac & 0xF000 != 0) as u32 * ST_O;
        self.mac = mac;
        self.status = (self.status & !0xF) | stat | (stat << 6);
        true
    }

    pub(crate) fn macro_op_with(&mut self, op: u32, data: &mut [u8], fast: bool) {
        let f = op & 0x3F;
        let upper = f < 0x30 || (f >= 0x3C && ((op >> 6 & 31) << 2 | (op & 3)) < 0x30);
        // an upper op with everything settled (as after any macro op): the result and its
        // flags straight in (no ready times to keep: settle clears them)
        if fast && upper && self.flags.len == 0 && self.cycle == 0 && self.q_pend.is_none() && self.p_pend.is_none() {
            if let Some((d, v, _)) = self.upper(op & 0x01FF_FFFF) {
                match d {
                    Dst::Vf(r, dest) => if r != 0 { for k in 0..4 { if dest & (8 >> k) != 0 { self.vf[r][k] = v[k]; } } },
                    Dst::Acc(dest) => for k in 0..4 { if dest & (8 >> k) != 0 { self.acc[k] = v[k]; } },
                }
            }
            // (one entry at most: an FMAC's MAC + status, or CLIP's judgement)
            if let Some(&fl) = self.flags.back() {
                self.flags.len = 0;
                if fl.is_clip != 0 {
                    self.clip = clip_land(self.clip, fl.clip);
                } else {
                    self.mac = fl.mac;
                    self.status = (self.status & !0xF) | fl.stat | (fl.stat << 6);
                }
            }
            return;
        }
        if upper {
            let up = self.upper(op & 0x01FF_FFFF);
            self.commit(up);
        } else {
            let mut none = Vec::new();
            self.lower(0x8000_0000 | (op & 0x01FF_FFFF), data, &mut none);
        }
        self.cycle += 1;
        self.settle();
    }

    // ================================================================ upper (FMAC)

    /// One upper instruction; returns where its result goes. Used by macro mode too
    /// (bits 0-24 are laid out alike).
    pub fn upper(&mut self, op: u32) -> Option<(Dst, [u32; 4], bool)> {
        up_table()[(op & 0x7FF) as usize](self, op)
    }

    /// An FMAC operation on the fields in `dest`, queueing its flags
    #[inline(always)]
    fn fmac(&mut self, d: Dst, dest: u32, a: [u32; 4], b: [u32; 4], k: Arith) -> Option<(Dst, [u32; 4], bool)> {
        let mut out = match d { Dst::Vf(r, _) => self.vf[r], Dst::Acc(_) => self.acc };
        use super::vu_simd as v;
        let (res, fl) = match k {
            Arith::Add => v::fmac4::<{ v::ADD }>(a, b, self.acc),
            Arith::Sub => v::fmac4::<{ v::SUB }>(a, b, self.acc),
            Arith::Mul => v::fmac4::<{ v::MUL }>(a, b, self.acc),
            Arith::Madd => v::fmac4::<{ v::MADD }>(a, b, self.acc),
            Arith::Msub => v::fmac4::<{ v::MSUB }>(a, b, self.acc),
        };
        for i in 0..4 { if dest & (8 >> i) != 0 { out[i] = res[i]; } }
        let m4 = dest & 15;
        let mac = v::mac4(res, fl) & (m4 | m4 << 4 | m4 << 8 | m4 << 12);
        let stat = (mac & 0xF != 0) as u32 * ST_Z | (mac & 0xF0 != 0) as u32 * ST_S
            | (mac & 0xF00 != 0) as u32 * ST_U | (mac & 0xF000 != 0) as u32 * ST_O;
        self.flags.push_back(Flags { at: self.cycle + MAC_LATENCY, mac, stat, clip: 0, is_clip: 0 });
        Some((d, out, true))
    }

    // ================================================================ lower

    pub fn lower(&mut self, op: u32, data: &mut [u8], path1: &mut Vec<u128>) {
        lo_handler(op)(self, op, data, path1)
    }

    /// `lower` with the opcode (op >> 25) and, for 40h, the special function (op & 3F,
    /// and n for 3C-3F) passed separately: handlers pass constants so each compiles to its
    /// own arm
    #[inline(always)]
    fn lower_k(&mut self, key: u32, sf: u32, sn: u32, op: u32, data: &mut [u8], path1: &mut Vec<u128>) {
        let dest = op >> 21 & 15;
        let it = (op >> 16 & 15) as usize;
        let is = (op >> 11 & 15) as usize;
        let ft = (op >> 16 & 31) as usize;
        let fs = (op >> 11 & 31) as usize;
        let imm11 = ((op as i32) << 21 >> 21) as u32;
        let fsf = (op >> 21 & 3) as usize;
        let ftf = (op >> 23 & 3) as usize;
        let vi = |me: &Self, r: usize| me.vi[r] as u32;
        let qmask = (data.len() / 16 - 1) as u32;
        match key {
            0x00 => {                                                     // LQ
                let a = vi(self, is).wrapping_add(imm11);
                let v = self.lq(data, a, qmask);
                self.write_vf(ft, dest, v);
            }
            0x01 => {                                                     // SQ
                let a = vi(self, it).wrapping_add(imm11);
                let v = self.vf[fs];
                self.sq(data, a, qmask, dest, v);
            }
            0x04 => {                                                     // ILW
                let a = vi(self, is).wrapping_add(imm11);
                let v = self.lq(data, a, qmask);
                self.set_vi(it, v[first_field(dest)]);
            }
            0x05 => {                                                     // ISW
                let a = vi(self, is).wrapping_add(imm11);
                let v = vi(self, it);
                self.sq(data, a, qmask, dest, [v; 4]);
            }
            0x08 => { let v = vi(self, is).wrapping_add(imm15(op)); self.set_vi(it, v); }   // IADDIU
            0x09 => { let v = vi(self, is).wrapping_sub(imm15(op)); self.set_vi(it, v); }   // ISUBIU
            0x10 => { let c = self.clip_now(); self.vi[1] = (c == op & 0xFF_FFFF) as u16; }  // FCEQ
            // FCSET: a clip-flag write with CLIP's latency (Guitar Hero's clipper: CLIP, CLIP,
            // 2 pairs, FCSET 0, FCGET: the second CLIP lands after FCSET's 0 and FCGET reads
            // the vertex's planes twice (bits 0-11; PCSX2 mVU: cFLAG.doFlag). Setting it at once
            // and dropping both CLIPs gave 0: nothing clipped, vertices behind the camera drawn
            0x11 => if fcset_late() {
                self.flags.push_back(Flags { at: self.cycle + MAC_LATENCY, mac: 0, stat: 0, clip: CLIP_SET | (op & 0xFF_FFFF), is_clip: 1 });
            } else {
                self.land_all_clip();
                self.clip = op & 0xFF_FFFF;
            },
            0x12 => { let c = self.clip_now(); self.vi[1] = (c & op & 0xFF_FFFF != 0) as u16; } // FCAND
            0x13 => { let c = self.clip_now(); self.vi[1] = ((c | op) & 0xFF_FFFF == 0xFF_FFFF) as u16; } // FCOR
            0x14 => { let s = self.status & 0xFFF; self.set_vi(it, (s == imm12(op)) as u32); } // FSEQ
            0x15 => self.status = (self.status & 0x3F) | (imm12(op) & 0xFC0),              // FSSET
            0x16 => { let s = self.status & 0xFFF; self.set_vi(it, s & imm12(op)); }       // FSAND
            0x17 => { let s = self.status & 0xFFF; self.set_vi(it, s | imm12(op)); }       // FSOR
            0x18 => { let m = self.mac; let v = (m == vi(self, is)) as u32; self.set_vi(it, v); } // FMEQ
            0x1A => { let v = self.mac & vi(self, is); self.set_vi(it, v); }               // FMAND
            0x1B => { let v = self.mac | vi(self, is); self.set_vi(it, v); }               // FMOR
            0x1C => { let c = self.clip_now(); self.set_vi(it, c & 0xFFF); }               // FCGET
            0x20 => self.jump_rel(imm11),                                                  // B
            0x21 => { let l = (self.pc.wrapping_add(8) & self.pc_mask()) / 8; self.set_vi(it, l); self.jump_rel(imm11); } // BAL
            0x24 => self.branch = vi(self, is) * 8 & self.pc_mask(),                 // JR
            0x25 => {                                                                      // JALR
                let t = vi(self, is) * 8 & self.pc_mask();
                let l = (self.pc.wrapping_add(8) & self.pc_mask()) / 8;
                self.set_vi(it, l);
                self.branch = t;
            }
            0x28 => if self.bvi(it) == self.bvi(is) { self.jump_rel(imm11) },             // IBEQ
            0x29 => if self.bvi(it) != self.bvi(is) { self.jump_rel(imm11) },             // IBNE
            0x2C => if (self.bvi(is) as i16) < 0 { self.jump_rel(imm11) },                // IBLTZ
            0x2D => if (self.bvi(is) as i16) > 0 { self.jump_rel(imm11) },                // IBGTZ
            0x2E => if (self.bvi(is) as i16) <= 0 { self.jump_rel(imm11) },               // IBLEZ
            0x2F => if (self.bvi(is) as i16) >= 0 { self.jump_rel(imm11) },               // IBGEZ
            0x40 => self.lower_special(sf, sn, op, data, path1, dest, ft, fs, it, is, fsf, ftf),
            _ => self.illegal += 1,
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    fn lower_special(&mut self, sf: u32, sn: u32, op: u32, data: &mut [u8], path1: &mut Vec<u128>, dest: u32,
                     ft: usize, fs: usize, it: usize, is: usize, fsf: usize, ftf: usize) {
        let id = (op >> 6 & 15) as usize;
        let vi = |me: &Self, r: usize| me.vi[r] as u32;
        let qmask = (data.len() / 16 - 1) as u32;
        match sf {
            0x30 => { let v = vi(self, is).wrapping_add(vi(self, it)); self.set_vi(id, v); }   // IADD
            0x31 => { let v = vi(self, is).wrapping_sub(vi(self, it)); self.set_vi(id, v); }   // ISUB
            0x32 => {                                                                       // IADDI
                let imm = ((op >> 6 & 31) as i32) << 27 >> 27;
                let v = vi(self, is).wrapping_add(imm as u32);
                self.set_vi(it, v);
            }
            0x34 => { let v = vi(self, is) & vi(self, it); self.set_vi(id, v); }               // IAND
            0x35 => { let v = vi(self, is) | vi(self, it); self.set_vi(id, v); }               // IOR
            0x3C..=0x3F => {
                let n = sn;
                let s = self.vf[fs];
                match n {
                    0x30 => self.write_vf(ft, dest, s),                                     // MOVE
                    0x31 => self.write_vf(ft, dest, [s[1], s[2], s[3], s[0]]),              // MR32
                    0x34 => {                                                               // LQI
                        let v = self.lq(data, vi(self, is), qmask);
                        self.write_vf(ft, dest, v);
                        if is != 0 { self.vi[is] = self.vi[is].wrapping_add(1); }
                    }
                    0x35 => {                                                               // SQI
                        self.sq(data, vi(self, it), qmask, dest, s);
                        if it != 0 { self.vi[it] = self.vi[it].wrapping_add(1); }
                    }
                    0x36 => {                                                               // LQD
                        if is != 0 { self.vi[is] = self.vi[is].wrapping_sub(1); }
                        let v = self.lq(data, vi(self, is), qmask);
                        self.write_vf(ft, dest, v);
                    }
                    0x37 => {                                                               // SQD
                        if it != 0 { self.vi[it] = self.vi[it].wrapping_sub(1); }
                        self.sq(data, vi(self, it), qmask, dest, s);
                    }
                    0x38..=0x3A => self.qop(op),                                           // DIV SQRT RSQRT
                    0x3B => {                                                               // WAITQ
                        if let Some((at, _, _)) = self.q_pend { self.cycle = self.cycle.max(at); }
                        self.land_q();
                    }
                    0x3C => self.set_vi(it, s[fsf] & 0xFFFF),                                // MTIR
                    0x3D => { let v = self.vi[is] as i16 as i32 as u32; self.write_vf(ft, dest, [v; 4]); } // MFIR
                    0x3E => {                                                               // ILWR
                        let v = self.lq(data, vi(self, is), qmask);
                        self.set_vi(it, v[first_field(dest)]);
                    }
                    0x3F => { let v = vi(self, it); self.sq(data, vi(self, is), qmask, dest, [v; 4]); } // ISWR
                    0x40 => {                                                               // RNEXT
                        let r = self.r;
                        let x = (r >> 4 & 1) ^ (r >> 22 & 1);
                        self.r = (r << 1 ^ x) & 0x7F_FFFF;
                        let v = self.r | 0x3F80_0000;
                        self.write_vf(ft, dest, [v; 4]);
                    }
                    0x41 => { let v = self.r | 0x3F80_0000; self.write_vf(ft, dest, [v; 4]); } // RGET
                    0x42 => self.r = s[fsf] & 0x7F_FFFF,                                    // RINIT
                    0x43 => self.r = (self.r ^ s[fsf]) & 0x7F_FFFF,                         // RXOR
                    0x64 => { let p = self.p; self.write_vf(ft, dest, [p; 4]); }            // MFP
                    0x68 => self.set_vi(it, self.top as u32),                                // XTOP
                    0x69 => self.set_vi(it, self.itop as u32),                               // XITOP
                    0x6C => self.xgkick(data, vi(self, is), path1),                         // XGKICK
                    0x70..=0x7E if n != 0x77 && n != 0x7F => self.efu(n, s, fsf),
                    _ => self.illegal += 1,
                }
            }
            _ => self.illegal += 1,
        }
    }

    /// The elementary function unit (VU1): results in P
    fn efu(&mut self, n: u32, s: [u32; 4], fsf: usize) {
        if n == 0x7B {                                                        // WAITP
            if let Some((at, _)) = self.p_pend { self.cycle = self.cycle.max(at); }
            self.land_p();
            return;
        }
        let f = |k: usize| to_f64(s[k]);
        let sq = f(0) * f(0) + f(1) * f(1) + f(2) * f(2);
        let x = f(fsf);
        let (v, lat) = match n {
            0x70 => (sq, 10),                                   // ESADD
            0x71 => (1.0 / sq, 17),                             // ERSADD
            0x72 => (sq.sqrt(), 17),                            // ELENG
            0x73 => (1.0 / sq.sqrt(), 23),                      // ERLENG
            0x74 => ((f(1) / f(0)).atan(), 53),                 // EATANxy
            0x75 => ((f(2) / f(0)).atan(), 53),                 // EATANxz
            0x76 => (f(0) + f(1) + f(2) + f(3), 11),            // ESUM
            0x78 => (x.abs().sqrt(), 11),                       // ESQRT
            0x79 => (1.0 / x.abs().sqrt(), 17),                 // ERSQRT
            0x7A => (1.0 / x, 11),                              // ERCPR
            0x7C => (x.sin(), 28),                              // ESIN
            0x7D => (x.atan(), 53),                             // EATAN
            0x7E => ((-x).exp(), 43),                           // EEXP
            _ => { self.illegal += 1; return; }
        };
        let v = if v.is_finite() { from_f64(v).0 } else { 0x7FFF_FFFF };
        if let Some((at, _)) = self.p_pend { self.cycle = self.cycle.max(at); self.land_p(); }
        self.p_pend = Some((self.cycle + lat, v));
    }

    /// DIV / SQRT / RSQRT (lower 40h special 3B8h-3BAh)
    fn qop(&mut self, op: u32) {
        let ft = (op >> 16 & 31) as usize;
        let fs = (op >> 11 & 31) as usize;
        let fsf = (op >> 21 & 3) as usize;
        let ftf = (op >> 23 & 3) as usize;
        let (x, y) = (self.vf[fs][fsf], self.vf[ft][ftf]);
        match (op >> 6 & 31) << 2 | (op & 3) {
            0x38 => {                                                               // DIV
                let (v, st) = vu_div(x, y);
                self.start_q(v, st, 7);
            }
            0x39 => {                                                               // SQRT
                let (v, st) = vu_sqrt(y);
                self.start_q(v, st, 7);
            }
            _ if y & 0x7F80_0000 == 0 => {                                          // RSQRT x / 0 (PCSX2)
                let sign = (x ^ y) & 0x8000_0000;
                let (v, st) = if x & 0x7F80_0000 == 0 { (sign, ST_D | ST_I) } else { (sign | 0x7F7F_FFFF, ST_D) };
                self.start_q(v, st, 13);
            }
            _ => {                                                                  // RSQRT
                let (r, st) = vu_sqrt(y);
                let (v, st2) = vu_div(x, r);
                let st = if st2 & ST_D != 0 { st | ST_D } else { st };
                self.start_q(v, st, 13);
            }
        }
    }

    /// `qop` from translated code (flags due first, as the lower handlers)
    pub(crate) fn jit_qop(&mut self, op: u32) {
        self.land_flags();
        self.qop(op);
        self.recalc_due();
    }

    fn start_q(&mut self, v: u32, st: u32, lat: u64) {
        // a second division waits for the first
        if let Some((at, _, _)) = self.q_pend { self.cycle = self.cycle.max(at); self.land_q(); }
        self.q_pend = Some((self.cycle + lat, v, st));
    }

    fn clip_now(&mut self) -> u32 { self.clip }
    fn land_all_clip(&mut self) { self.flags.drop_clips(); }

    fn jump_rel(&mut self, imm: u32) {
        // relative to the instruction after the branch, wrapping inside micro memory
        self.branch = self.pc.wrapping_add(imm.wrapping_mul(8)) & self.pc_mask();
    }

    /// Micro memory's address bits: the PC, branch targets and BAL / JALR links wrap inside
    /// it (Baldur's Gate: Dark Alliance branches back over address 0; the PC went to
    /// FFFFxxxx and BAL's link came out wrong)
    pub(crate) fn pc_mask(&self) -> u32 { if self.vu1 { 0x3FFF } else { 0xFFF } }

    /// A VI register as a branch sees it. Branches read VI a stage early (PCSX2's
    /// analyzeBranchVI): when the pair just before wrote it (not a flag read), the branch
    /// gets the value from before the oldest of the last four pairs that wrote it in a row
    /// back from there; not when the branch itself stalled. Conditional branches only (as
    /// PCSX2). PS2_VU_BRANCH_VI=0: off
    fn bvi(&self, r: usize) -> u16 {
        if r == 0 || !branch_vi_on() || self.br_stalled { return self.vi[r]; }
        // runs inside the branch's own pair, after its shift: [1..5] are the four pairs
        // before it, newest first ([0] is a copy of [1]); patch 0431: [1..4] lost the
        // fourth (Baldur's Gate's SQI clear loop compared vi2 - 3 and never ended)
        let h0 = self.vi_hist[1];
        if !(h0 >> 31 != 0 && (h0 >> 16 & 15) as usize == r && h0 >> 24 & 1 == 0) { return self.vi[r]; }
        let mut v = self.vi[r];
        for (k, &h) in self.vi_hist[1..].iter().enumerate() {
            if h >> 31 != 0 && (h >> 16 & 15) as usize == r {
                if h >> 24 & 1 != 0 && k > 0 { break; }
                v = h as u16;
            } else {
                // (only a run of writes back from the branch: PCSX2 also counts a write
                // further back in the same block; the games here come out the same)
                break;
            }
        }
        v
    }

    fn set_vi(&mut self, r: usize, v: u32) { if r != 0 { self.vi[r & 15] = v as u16; } }

    /// A lower instruction's VF result (LQ, MOVE, MR32, MFIR, MFP, RGET...): readers
    /// stall 4 cycles for it too (PCSX2's analysis)
    fn write_vf(&mut self, r: usize, dest: u32, v: [u32; 4]) {
        if r == 0 { return; }
        for k in 0..4 {
            if dest & (8 >> k) != 0 {
                self.vf[r][k] = v[k];
                if pcsx2_stalls() { self.vf_ready[r][k] = (self.cycle + MAC_LATENCY) as u32; }
            }
        }
    }

    /// A quadword load / store at `a` (VI units): VU0's 400h-43Fh are VU1's registers
    #[inline(always)]
    fn lq(&mut self, data: &[u8], a: u32, qmask: u32) -> [u32; 4] {
        if !self.vu1 && a & 0x400 != 0 && self.peer.vu != 0 { return self.peer_load(a); }
        self.load(data, a & qmask)
    }
    #[inline(always)]
    fn sq(&mut self, data: &mut [u8], a: u32, qmask: u32, dest: u32, v: [u32; 4]) {
        if !self.vu1 && a & 0x400 != 0 && self.peer.vu != 0 { return self.peer_store(a, dest, v); }
        self.store(data, a & qmask, dest, v)
    }

    /// VU1 (finished running, on its own thread too)
    fn peer_vu(&mut self) -> &mut Vu {
        PEER_HITS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if self.peer.mt != 0 {
            // SAFETY: Hw::run_vu0 set these from fields of Hw other than VU0's, alive
            // for the program's run
            let mt = unsafe { &mut *(self.peer.mt as *mut Option<Box<super::mtvu::Mtvu>>) };
            if let Some(m) = mt.as_deref_mut() { if !m.idle { m.wait_for(super::mtvu::W_OTHER); } }
        }
        unsafe { &mut *(self.peer.vu as *mut Vu) }
    }

    /// VU1's register `a & 3Fh` as VU0 reads it: VF00-VF31, then VI00-VI15 and the control
    /// registers in CTC2 order (status 16, MAC 17, clip 18, R 20, I 21, Q 22, P 23, TPC 26)
    #[cold]
    pub(crate) fn peer_load(&mut self, a: u32) -> [u32; 4] {
        let p = self.peer_vu();
        let r = (a & 0x3F) as usize;
        if r < 32 { return p.vf[r]; }
        let v = match r - 32 {
            k @ 0..=15 => p.vi[k] as u32,
            16 => p.status & 0xFFF, 17 => p.mac, 18 => p.clip, 20 => p.r, 21 => p.i, 22 => p.q, 23 => p.p,
            26 => p.tpc / 8,
            _ => 0,
        };
        [v, 0, 0, 0]
    }
    #[cold]
    pub(crate) fn peer_store(&mut self, a: u32, dest: u32, v: [u32; 4]) {
        let p = self.peer_vu();
        let r = (a & 0x3F) as usize;
        if r < 32 {
            if r == 0 { return; }
            for k in 0..4 { if dest & (8 >> k) != 0 { p.vf[r][k] = v[k]; } }
            return;
        }
        if dest & 8 == 0 { return; }                  // (registers live in the x field)
        match r - 32 {
            0 => {}
            k @ 1..=15 => p.vi[k] = v[0] as u16,
            16 => p.status = (p.status & !0xFC0) | (v[0] & 0xFC0),
            17 => p.mac = v[0] & 0xFFFF,
            18 => p.clip = v[0] & 0xFF_FFFF,
            20 => p.r = v[0] & 0x7F_FFFF,
            21 => p.i = v[0],
            22 => p.q = v[0],
            _ => {}
        }
    }

    fn load(&self, data: &[u8], qa: u32) -> [u32; 4] {
        let a = qa as usize * 16;
        std::array::from_fn(|k| u32::from_le_bytes(data[a + 4 * k..a + 4 * k + 4].try_into().unwrap()))
    }
    fn store(&self, data: &mut [u8], qa: u32, dest: u32, v: [u32; 4]) {
        let a = qa as usize * 16;
        for k in 0..4 {
            if dest & (8 >> k) != 0 { data[a + 4 * k..a + 4 * k + 4].copy_from_slice(&v[k].to_le_bytes()); }
        }
    }

    /// XGKICK: the GIF packet at `qa` (quadwords) goes to the GS as PATH1. The transfer
    /// runs alongside the program, a quadword a cycle; a second XGKICK waits for the first
    fn xgkick(&mut self, data: &[u8], qa: u32, path1: &mut Vec<u128>) {
        self.kicks += 1;
        if self.kick.is_some() {
            self.pump_kick(data, path1, u64::MAX);
        }
        let qmask = (data.len() / 16 - 1) as u32;
        // debugging: VU_KICK_LOG=1 prints each XGKICK (program, pc, address, output so far)
        static KL: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *KL.get_or_init(|| std::env::var_os("VU_KICK_LOG").is_some()) {
            let tag = u128::from_le_bytes(data[(qa & qmask) as usize * 16..(qa & qmask) as usize * 16 + 16].try_into().unwrap());
            println!("XGKICK prog {} (start {:04X}) pc {:04X} qa {:03X} out {} cycle {} tag {:032X}", self.programs, self.start_pc, self.pc, qa & qmask, path1.len(), self.cycle, tag);
        }
        self.kick = Some(Kick { addr: qa & qmask, left: None, eop: false, at: self.cycle + 1, tags: 0 });
    }

    /// Move the kicked packet's quadwords due by `until` (cycles); a wait (u64::MAX)
    /// finishes it and the VU stalls till then
    fn pump_kick(&mut self, data: &[u8], path1: &mut Vec<u128>, until: u64) { self.pump_kick_with(data, path1, until, kick_bulk_on()) }
    /// (`bulk`: a run of data quadwords at once, the same as one by one)
    fn pump_kick_with(&mut self, data: &[u8], path1: &mut Vec<u128>, until: u64, bulk: bool) {
        let qmask = (data.len() / 16 - 1) as u32;
        let rd = |a: u32| -> u128 { u128::from_le_bytes(data[a as usize * 16..a as usize * 16 + 16].try_into().unwrap()) };
        let Some(mut k) = self.kick else { return };
        path1.reserve(256);
        let mut guard = 0u32;
        let lim = (qmask + 1) * 4;
        loop {
            if k.at > until { self.kick = Some(k); return; }
            guard += 1;
            if guard > lim { break; }
            if let (true, Some(n)) = (bulk, k.left) {
                // m quadwords: each due by `until`, within the guard, before the memory's end
                let room_t = if until == u64::MAX { n as u64 } else { until - k.at + 1 };
                let m = (n as u64).min(room_t).min((lim - guard + 1) as u64).min((qmask + 1 - k.addr) as u64) as u32;
                let a = k.addr as usize * 16;
                path1.extend(data[a..a + m as usize * 16].chunks_exact(16).map(|c| u128::from_le_bytes(c.try_into().unwrap())));
                k.addr = (k.addr + m) & qmask;
                guard += m - 1;
                if m == n {
                    k.left = None;
                    if k.eop || k.tags >= 64 { k.at += (m - 1) as u64; break; }
                } else {
                    k.left = Some(n - m);
                }
                k.at += m as u64;
                continue;
            }
            match k.left {
                None => {
                    let tag = rd(k.addr);
                    path1.push(tag);
                    k.addr = (k.addr + 1) & qmask;
                    k.tags += 1;
                    let nloop = (tag & 0x7FFF) as u32;
                    k.eop = tag >> 15 & 1 != 0;
                    let flg = (tag >> 58 & 3) as u32;
                    let nreg = match (tag >> 60 & 15) as u32 { 0 => 16, n => n };
                    let n = match flg { 0 => nloop * nreg, 1 => (nloop * nreg).div_ceil(2), _ => nloop };
                    let n = n.min(qmask + 1);
                    k.left = if n > 0 { Some(n) } else { None };
                    if n == 0 && (k.eop || k.tags >= 64) { break; }
                }
                Some(n) => {
                    path1.push(rd(k.addr));
                    k.addr = (k.addr + 1) & qmask;
                    k.left = if n > 1 { Some(n - 1) } else { None };
                    if n == 1 && (k.eop || k.tags >= 64) { break; }
                }
            }
            k.at += 1;
        }
        // done: a waiting program stalls until the transfer ended
        if until == u64::MAX { self.cycle = self.cycle.max(k.at); }
        self.kick = None;
    }
}

#[derive(Clone, Copy)]
pub enum Dst { Vf(usize, u32), Acc(u32) }

#[derive(Clone, Copy)]
enum Arith { Add, Sub, Mul, Madd, Msub }

/// XGKICK data quadwords copied a run at a time (`VU_KICK_BULK=0`: one by one, as before
/// 0472)
fn kick_bulk_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("VU_KICK_BULK").map_or(true, |v| v != "0"))
}

/// MAX / MINI compare the bits as sign-magnitude integers: denormals are not zero here
/// (Iron Man builds GIF tags with LOI 1 / 6 / Eh and MAXi vf0, I). `PS2_VU_MM_DAZ=1`: the
/// old compare with denormals as 0
fn minmax(a: [u32; 4], b: [u32; 4], max: bool) -> [u32; 4] {
    if mm_daz() {
        return std::array::from_fn(|k| {
            let (x, y) = (to_f64(a[k]), to_f64(b[k]));
            if (x > y) == max { a[k] } else if x == y { a[k] } else { b[k] }
        });
    }
    std::array::from_fn(|k| {
        let (x, y) = (mm_key(a[k]), mm_key(b[k]));
        if (x > y) == max || x == y { a[k] } else { b[k] }
    })
}

/// MAX / MINI's order: sign-magnitude, -0 = +0
pub(crate) fn mm_key(x: u32) -> i32 { let m = (x & 0x7FFF_FFFF) as i32; if x >> 31 != 0 { -m } else { m } }

pub(crate) fn mm_daz() -> bool {
    static D: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *D.get_or_init(|| std::env::var("PS2_VU_MM_DAZ").is_ok_and(|v| v != "0"))
}

fn first_field(dest: u32) -> usize { (0..4).find(|k| dest & (8 >> k) != 0).unwrap_or(0) }

fn imm15(op: u32) -> u32 { (op >> 10 & 0x7800) | (op & 0x7FF) }
fn imm12(op: u32) -> u32 { (op >> 10 & 0x800) | (op & 0x7FF) }

/// WAITQ (lower 40h, special 3BFh)
pub(crate) fn is_waitq(lo: u32) -> bool { lo >> 25 == 0x40 && lo & 0x7FF == 0x3BF }

/// DIV / SQRT / RSQRT (lower 40h, special 3BCh-3BEh)
pub(crate) fn is_qop(lo: u32) -> bool { lo >> 25 == 0x40 && matches!(lo & 0x7FF, 0x3BC..=0x3BE) }

/// A DIV / SQRT / RSQRT waits for a running one before its pair (PS2_VU_QOP_WAIT=0: in
/// the lower half, after the upper half read Q, as before 0397)
pub(crate) fn qop_waits() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("PS2_VU_QOP_WAIT").map_or(true, |v| v != "0"))
}

/// DIV: x / y with the I (0 / 0) and D (x / 0) status bits
fn vu_div(x: u32, y: u32) -> (u32, u32) {
    // by zero: ±0x7F7FFFFF (the largest IEEE single, as PCSX2), not the PS2's 0x7FFFFFFF.
    // God of War's title: hidden bones (zero matrices) give w = 0; with 0x7FFFFFFF their
    // vertices were drawn as huge triangles
    if y & 0x7F80_0000 == 0 {
        let st = if x & 0x7F80_0000 == 0 { ST_I } else { ST_D };
        return ((x ^ y) & 0x8000_0000 | 0x7F7F_FFFF, st);
    }
    let (v, f) = ps2_div(x, y);
    use crate::common::cpu::r5900::fpu::{F_D, F_I};
    let st = if f & F_I != 0 { ST_I } else if f & F_D != 0 { ST_D } else { 0 };
    (v, st)
}

/// SQRT of |x| (I set for a negative input)
fn vu_sqrt(x: u32) -> (u32, u32) {
    let st = if x & 0x8000_0000 != 0 && x & 0x7F80_0000 != 0 { ST_I } else { 0 };
    (from_f64(to_f64(x & 0x7FFF_FFFF).sqrt()).0, st)
}

/// VF registers and fields (x 8, y 4, z 2, w 1) an upper instruction reads (for stalls)
fn upper_reads(op: u32) -> [(usize, u32); 2] {
    let ft = (op >> 16 & 31) as usize;
    let fs = (op >> 11 & 31) as usize;
    let dest = op >> 21 & 15;
    let bc = 8 >> (op & 3);
    let f = op & 0x3F;
    if f >= 0x3C {
        let n = (op >> 6 & 31) << 2 | (op & 3);
        return match n {
            0x00..=0x0F | 0x18..=0x1B => [(fs, dest), (ft, bc)],
            0x10..=0x17 | 0x1C..=0x27 => [(fs, dest), (0, 0)],
            0x1F => [(fs, 0xE), (ft, 1)],                         // CLIP
            0x2E => [(fs, 0xE), (ft, 0xE)],                       // OPMULA
            0x2F => [(0, 0), (0, 0)],
            _ => [(fs, dest), (ft, dest)],
        };
    }
    match f {
        0x00..=0x1B => [(fs, dest), (ft, bc)],
        0x1C..=0x27 => [(fs, dest), (0, 0)],
        0x2E => [(fs, 0xE), (ft, 0xE)],                           // OPMSUB
        _ => [(fs, dest), (ft, dest)],
    }
}
fn upper_reads_acc(op: u32) -> bool {
    let f = op & 0x3F;
    if f >= 0x3C {
        let n = (op >> 6 & 31) << 2 | (op & 3);
        return matches!(n, 0x08..=0x0F | 0x21 | 0x23 | 0x25 | 0x27 | 0x29 | 0x2D);
    }
    matches!(f, 0x08..=0x0F | 0x21 | 0x23 | 0x25 | 0x27 | 0x29 | 0x2D | 0x2E)
}

/// VU stall rules. Default (patch 0281): PCSX2 microVU's (per field, no vf0 / ACC
/// stalls, lower VF writes land +4): Legaia 2's first scene builds right with them, wrecked
/// with the old ones. PS2_VU_STALLS=old: the model up to 0280 (whole registers, ACC stalls,
/// only flag-setting upper ops wait). (0271's broken Spy Hunter / KH frames were 0270's
/// INT0 timing, not these.)
pub(crate) fn pcsx2_stalls() -> bool {
    static P: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *P.get_or_init(|| std::env::var("PS2_VU_STALLS").map_or(true, |v| v != "old"))
}

/// A pair decoded for `step`: the VF fields it reads (stalls), the VI its lower half
/// writes and whether that's a flag read (FCEQ..FCGET)
#[derive(Clone, Copy)]
struct Dec { raw: u64, ok: bool, n: u8, rd: [(u8, u8); 4], vit: u8, vflag: bool, up: UpH, lo: LoH }

type UpH = fn(&mut Vu, u32) -> Option<(Dst, [u32; 4], bool)>;
type LoH = fn(&mut Vu, u32, &mut [u8], &mut Vec<u128>);

impl Default for Dec {
    fn default() -> Self {
        Dec { raw: 0, ok: false, n: 0, rd: [(0, 0); 4], vit: 0, vflag: false, up: up_bad, lo: lo_any }
    }
}

impl Dec {
    fn decode(lo: u32, hi: u32) -> Self {
        let mut d = Dec { raw: (hi as u64) << 32 | lo as u64, ok: true, up: up_handler(hi), lo: lo_handler(lo), ..Default::default() };
        let lower = hi & (1 << 31) == 0;
        let mut all = upper_reads(hi).to_vec();
        if lower { all.extend(lower_reads(lo)); }
        for (r, m) in all {
            if m != 0 && r != 0 { d.rd[d.n as usize] = (r as u8, m as u8); d.n += 1; }
        }
        if lower {
            d.vit = lower_vi_target(lo) as u8;
            d.vflag = vi_late(lo);
        }
        d
    }
}

// ---------------------------------------------------------------- pair handlers
// `step` calls the handler picked when the pair was decoded: the common FMAC forms
// directly (same `fmac` as `upper`), everything else through `upper` / `lower`.

fn up_bad(vu: &mut Vu, _: u32) -> Option<(Dst, [u32; 4], bool)> { vu.illegal += 1; None }

/// MAX / MINI with a broadcast field, I, or ft
fn up_mm<const MAX: bool, const SRC: u8>(vu: &mut Vu, op: u32) -> Option<(Dst, [u32; 4], bool)> {
    let dest = op >> 21 & 15;
    let ft = (op >> 16 & 31) as usize;
    let s = vu.vf[(op >> 11 & 31) as usize];
    let b = match SRC { BC => [vu.vf[ft][(op & 3) as usize]; 4], I => [vu.i; 4], _ => vu.vf[ft] };
    Some((Dst::Vf((op >> 6 & 31) as usize, dest), minmax(s, b, MAX), false))
}
fn up_itof(vu: &mut Vu, op: u32) -> Option<(Dst, [u32; 4], bool)> {
    let sh = [0, 4, 12, 15][(op & 3) as usize];
    let s = vu.vf[(op >> 11 & 31) as usize];
    let v = s.map(|x| from_f64(x as i32 as f64 / (1u32 << sh) as f64).0);
    Some((Dst::Vf((op >> 16 & 31) as usize, op >> 21 & 15), v, false))
}
fn up_ftoi(vu: &mut Vu, op: u32) -> Option<(Dst, [u32; 4], bool)> {
    let sh = [0, 4, 12, 15][(op & 3) as usize];
    let s = vu.vf[(op >> 11 & 31) as usize];
    let v = s.map(|x| {
        let f = to_f64(x) * (1u32 << sh) as f64;
        f.trunc().clamp(i32::MIN as f64, i32::MAX as f64) as i32 as u32
    });
    Some((Dst::Vf((op >> 16 & 31) as usize, op >> 21 & 15), v, false))
}
fn up_abs(vu: &mut Vu, op: u32) -> Option<(Dst, [u32; 4], bool)> {
    let s = vu.vf[(op >> 11 & 31) as usize];
    Some((Dst::Vf((op >> 16 & 31) as usize, op >> 21 & 15), s.map(|x| x & 0x7FFF_FFFF), false))
}
fn up_clip(vu: &mut Vu, op: u32) -> Option<(Dst, [u32; 4], bool)> {
    let s = vu.vf[(op >> 11 & 31) as usize];
    let t = vu.vf[(op >> 16 & 31) as usize];
    let w = to_f64(t[3]).abs();
    let mut c = 0;
    for k in 0..3 {
        let v = to_f64(s[k]);
        if v > w { c |= 1 << (2 * k); }
        if v < -w { c |= 2 << (2 * k); }
    }
    vu.flags.push_back(Flags { at: vu.cycle + MAC_LATENCY, mac: 0, stat: 0, clip: c, is_clip: 1 });
    None
}
/// OPMULA (ACC) / OPMSUB (fd): the cross product's halves
fn up_op<const ACC: bool>(vu: &mut Vu, op: u32) -> Option<(Dst, [u32; 4], bool)> {
    let dest = op >> 21 & 15;
    let s = vu.vf[(op >> 11 & 31) as usize];
    let t = vu.vf[(op >> 16 & 31) as usize];
    let (a, b) = ([s[1], s[2], s[0], 0], [t[2], t[0], t[1], 0]);
    if ACC { vu.fmac(Dst::Acc(dest), dest, a, b, Arith::Mul) }
    else { vu.fmac(Dst::Vf((op >> 6 & 31) as usize, dest), dest, a, b, Arith::Msub) }
}
fn up_nop(_: &mut Vu, _: u32) -> Option<(Dst, [u32; 4], bool)> { None }
fn lo_k<const K: u32>(vu: &mut Vu, op: u32, data: &mut [u8], path1: &mut Vec<u128>) { vu.lower_k(K, 0, 0, op, data, path1) }
fn lo_sp<const F: u32, const N: u32>(vu: &mut Vu, op: u32, data: &mut [u8], path1: &mut Vec<u128>) { vu.lower_k(0x40, F, N, op, data, path1) }
/// anything else: the general path (same code, opcode not fixed)
fn lo_any(vu: &mut Vu, op: u32, data: &mut [u8], path1: &mut Vec<u128>) {
    vu.lower_k(op >> 25, op & 0x3F, (op >> 6 & 31) << 2 | (op & 3), op, data, path1)
}
fn lo_nop(_: &mut Vu, _: u32, _: &mut [u8], _: &mut Vec<u128>) {}

pub(crate) const ADD: u8 = 0;
pub(crate) const SUB: u8 = 1;
pub(crate) const MUL: u8 = 2;
pub(crate) const MADD: u8 = 3;
pub(crate) const MSUB: u8 = 4;
/// second operand: broadcast field of ft, Q, I, or all of ft
pub(crate) const BC: u8 = 0;
pub(crate) const Q: u8 = 1;
pub(crate) const I: u8 = 2;
pub(crate) const T: u8 = 3;

fn up_fm<const K: u8, const SRC: u8, const ACC: bool>(vu: &mut Vu, op: u32) -> Option<(Dst, [u32; 4], bool)> {
    let dest = op >> 21 & 15;
    let ft = (op >> 16 & 31) as usize;
    let fs = (op >> 11 & 31) as usize;
    let fd = (op >> 6 & 31) as usize;
    let s = vu.vf[fs];
    let b = match SRC { BC => [vu.vf[ft][(op & 3) as usize]; 4], Q => [vu.q; 4], I => [vu.i; 4], _ => vu.vf[ft] };
    let d = if ACC { Dst::Acc(dest) } else { Dst::Vf(fd, dest) };
    let k = match K { ADD => Arith::Add, SUB => Arith::Sub, MUL => Arith::Mul, MADD => Arith::Madd, _ => Arith::Msub };
    vu.fmac(d, dest, s, b, k)
}

/// What an upper instruction is, for the JIT: an FMAC form (`up_fm::<K, SRC, ACC>`), NOP,
/// or something else
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum UpClass { Fm(u8, u8, bool), Mm(bool, u8), Itof(u32), Ftoi(u32), Abs, Clip, Nop, Other }

pub(crate) fn up_class(op: u32) -> UpClass {
    use UpClass::*;
    let f = op & 0x3F;
    if f >= 0x3C {
        return match (op >> 6 & 31) << 2 | (op & 3) {
            0x00..=0x03 => Fm(ADD, BC, true),
            0x04..=0x07 => Fm(SUB, BC, true),
            0x08..=0x0B => Fm(MADD, BC, true),
            0x0C..=0x0F => Fm(MSUB, BC, true),
            0x18..=0x1B => Fm(MUL, BC, true),
            0x1C => Fm(MUL, Q, true),
            0x1E => Fm(MUL, I, true),
            0x20 => Fm(ADD, Q, true),
            0x21 => Fm(MADD, Q, true),
            0x22 => Fm(ADD, I, true),
            0x23 => Fm(MADD, I, true),
            0x24 => Fm(SUB, Q, true),
            0x25 => Fm(MSUB, Q, true),
            0x26 => Fm(SUB, I, true),
            0x27 => Fm(MSUB, I, true),
            0x28 => Fm(ADD, T, true),
            0x29 => Fm(MADD, T, true),
            0x2A => Fm(MUL, T, true),
            0x2C => Fm(SUB, T, true),
            0x2D => Fm(MSUB, T, true),
            0x10..=0x13 => Itof(op & 3),
            0x14..=0x17 => Ftoi(op & 3),
            0x1D => Abs,
            0x1F => Clip,
            0x2F => Nop,
            _ => Other,
        };
    }
    match f {
        0x00..=0x03 => Fm(ADD, BC, false),
        0x04..=0x07 => Fm(SUB, BC, false),
        0x08..=0x0B => Fm(MADD, BC, false),
        0x0C..=0x0F => Fm(MSUB, BC, false),
        0x18..=0x1B => Fm(MUL, BC, false),
        0x1C => Fm(MUL, Q, false),
        0x1E => Fm(MUL, I, false),
        0x20 => Fm(ADD, Q, false),
        0x21 => Fm(MADD, Q, false),
        0x22 => Fm(ADD, I, false),
        0x23 => Fm(MADD, I, false),
        0x24 => Fm(SUB, Q, false),
        0x25 => Fm(MSUB, Q, false),
        0x26 => Fm(SUB, I, false),
        0x27 => Fm(MSUB, I, false),
        0x28 => Fm(ADD, T, false),
        0x29 => Fm(MADD, T, false),
        0x2A => Fm(MUL, T, false),
        0x2C => Fm(SUB, T, false),
        0x2D => Fm(MSUB, T, false),
        0x10..=0x13 => Mm(true, BC),
        0x14..=0x17 => Mm(false, BC),
        0x1D => Mm(true, I),
        0x1F => Mm(false, I),
        0x2B => Mm(true, T),
        0x2F => Mm(false, T),
        _ => Other,
    }
}

/// `up_handler` for every function / bits 6-10 (all it looks at)
fn up_table() -> &'static [UpH; 2048] {
    static T: std::sync::OnceLock<Box<[UpH; 2048]>> = std::sync::OnceLock::new();
    T.get_or_init(|| Box::new(std::array::from_fn(|k| up_handler(k as u32))))
}

fn up_handler(op: u32) -> UpH {
    // the FMAC forms come from `up_class` (the JIT's view too)
    if let UpClass::Fm(k, s, a) = up_class(op) {
        macro_rules! fm { ($($k:ident)*) => { $( if k == $k {
            return match (s, a) {
                (BC, true) => up_fm::<$k, BC, true>, (Q, true) => up_fm::<$k, Q, true>,
                (I, true) => up_fm::<$k, I, true>, (_, true) => up_fm::<$k, T, true>,
                (BC, false) => up_fm::<$k, BC, false>, (Q, false) => up_fm::<$k, Q, false>,
                (I, false) => up_fm::<$k, I, false>, (_, false) => up_fm::<$k, T, false>,
            };
        } )* } }
        fm!(ADD SUB MUL MADD MSUB);
    }
    let f = op & 0x3F;
    if f >= 0x3C {
        return match (op >> 6 & 31) << 2 | (op & 3) {
            0x00..=0x03 => up_fm::<ADD, BC, true>,
            0x04..=0x07 => up_fm::<SUB, BC, true>,
            0x08..=0x0B => up_fm::<MADD, BC, true>,
            0x0C..=0x0F => up_fm::<MSUB, BC, true>,
            0x10..=0x13 => up_itof,
            0x14..=0x17 => up_ftoi,
            0x18..=0x1B => up_fm::<MUL, BC, true>,
            0x1C => up_fm::<MUL, Q, true>,
            0x1D => up_abs,
            0x1F => up_clip,
            0x1E => up_fm::<MUL, I, true>,
            0x20 => up_fm::<ADD, Q, true>,
            0x21 => up_fm::<MADD, Q, true>,
            0x22 => up_fm::<ADD, I, true>,
            0x23 => up_fm::<MADD, I, true>,
            0x24 => up_fm::<SUB, Q, true>,
            0x25 => up_fm::<MSUB, Q, true>,
            0x26 => up_fm::<SUB, I, true>,
            0x27 => up_fm::<MSUB, I, true>,
            0x28 => up_fm::<ADD, T, true>,
            0x29 => up_fm::<MADD, T, true>,
            0x2A => up_fm::<MUL, T, true>,
            0x2C => up_fm::<SUB, T, true>,
            0x2D => up_fm::<MSUB, T, true>,
            0x2E => up_op::<true>,
            0x2F => up_nop,
            _ => up_bad,
        };
    }
    match f {
        0x00..=0x03 => up_fm::<ADD, BC, false>,
        0x04..=0x07 => up_fm::<SUB, BC, false>,
        0x08..=0x0B => up_fm::<MADD, BC, false>,
        0x0C..=0x0F => up_fm::<MSUB, BC, false>,
        0x10..=0x13 => up_mm::<true, BC>,
        0x14..=0x17 => up_mm::<false, BC>,
        0x18..=0x1B => up_fm::<MUL, BC, false>,
        0x1C => up_fm::<MUL, Q, false>,
        0x1D => up_mm::<true, I>,
        0x1E => up_fm::<MUL, I, false>,
        0x1F => up_mm::<false, I>,
        0x20 => up_fm::<ADD, Q, false>,
        0x21 => up_fm::<MADD, Q, false>,
        0x22 => up_fm::<ADD, I, false>,
        0x23 => up_fm::<MADD, I, false>,
        0x24 => up_fm::<SUB, Q, false>,
        0x25 => up_fm::<MSUB, Q, false>,
        0x26 => up_fm::<SUB, I, false>,
        0x27 => up_fm::<MSUB, I, false>,
        0x28 => up_fm::<ADD, T, false>,
        0x29 => up_fm::<MADD, T, false>,
        0x2A => up_fm::<MUL, T, false>,
        0x2B => up_mm::<true, T>,
        0x2C => up_fm::<SUB, T, false>,
        0x2D => up_fm::<MSUB, T, false>,
        0x2E => up_op::<false>,
        0x2F => up_mm::<false, T>,
        _ => up_bad,
    }
}

fn lo_handler(op: u32) -> LoH {
    // MOVE / MR32 to vf0: nothing (the usual lower NOP)
    if op >> 25 == 0x40 && op & 0x3C == 0x3C && matches!((op >> 6 & 31) << 2 | (op & 3), 0x30 | 0x31) && op >> 16 & 31 == 0 {
        return lo_nop;
    }
    macro_rules! k { ($($v:literal)*) => { match op >> 25 { $($v => return lo_k::<$v>,)* _ => {} } } }
    k!(0x00 0x01 0x04 0x05 0x08 0x09 0x10 0x11 0x12 0x13 0x14 0x15 0x16 0x17 0x18 0x1A 0x1B 0x1C
       0x20 0x21 0x24 0x25 0x28 0x29 0x2C 0x2D 0x2E 0x2F);
    if op >> 25 == 0x40 {
        macro_rules! f { ($($v:literal)*) => { match op & 0x3F { $($v => return lo_sp::<$v, 0>,)* _ => {} } } }
        f!(0x30 0x31 0x32 0x34 0x35);
        if op & 0x3C == 0x3C {
            macro_rules! n { ($($v:literal)*) => { match (op >> 6 & 31) << 2 | (op & 3) { $($v => return lo_sp::<0x3C, $v>,)* _ => {} } } }
            n!(0x30 0x31 0x34 0x35 0x36 0x37 0x38 0x39 0x3A 0x3B 0x3C 0x3D 0x3E 0x3F 0x40 0x41 0x42 0x43
               0x64 0x68 0x69 0x6C 0x70 0x71 0x72 0x73 0x74 0x75 0x76 0x78 0x79 0x7A 0x7B 0x7C 0x7D 0x7E);
        }
    }
    lo_any
}

/// A lower instruction whose VI result a branch right after it reads as written,
/// not a stage early (`bvi`): flag reads, and ILW / ILWR. A load's VI lands 4 cycles
/// later, so the branch stalls for it and then sees the loaded value (PCSX2's
/// mVU_ILW: VI latency 4, and analyzeBranchVI skips a stalled branch). Splinter Cell's
/// VU1 dispatcher: `ILW.z vi2, 23(vi0)` / `IBNE vi2, vi0, 2960` read the old vi2 (the
/// command number, 2) and took the no-clip path for every mesh: the screen-covering
/// triangles. PS2_VU_ILW_BRANCH=0: loads as other writes (the old behaviour)
pub(crate) fn vi_late(op: u32) -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let load = op >> 25 == 0x04 || (op >> 25 == 0x40 && op & 0x7FF == 0x3FE);
    (0x10..=0x1C).contains(&(op >> 25))
        || (load && *ON.get_or_init(|| std::env::var("PS2_VU_ILW_BRANCH").map_or(true, |v| v != "0")))
}

/// The VI register a lower instruction may write (0: none)
pub(crate) fn lower_vi_target(op: u32) -> usize {
    let it = (op >> 16 & 15) as usize;
    let is = (op >> 11 & 15) as usize;
    match op >> 25 {
        0x04 | 0x08 | 0x09 | 0x14 | 0x16 | 0x17 | 0x18 | 0x1A | 0x1B | 0x1C | 0x21 | 0x25 => it,
        0x10 | 0x12 | 0x13 => 1,
        0x40 => match op & 0x3F {
            0x30 | 0x31 | 0x34 | 0x35 => (op >> 6 & 15) as usize,
            0x32 => it,
            0x3C..=0x3F => match (op >> 6 & 31) << 2 | (op & 3) {
                0x34 | 0x36 => is,
                0x35 | 0x37 | 0x3C | 0x3E | 0x68 | 0x69 => it,
                _ => 0,
            },
            _ => 0,
        },
        _ => 0,
    }
}

/// A pair's stall inputs (patch 0270's model), cached by address
#[derive(Clone, Copy, Default)]
struct Reads { lo: u32, hi: u32, valid: bool, vf: u32, acc: bool }

impl Reads {
    fn decode(lo: u32, hi: u32) -> Self {
        let mut vf = 0u32;
        for r in upper_reads_old(hi).into_iter().flatten() { vf |= 1 << r; }
        if hi & (1 << 31) == 0 { for r in lower_reads_old(lo).into_iter().flatten() { vf |= 1 << r; } }
        Reads { lo, hi, valid: true, vf, acc: upper_reads_acc(hi) }
    }
}

/// Patch 0270's read lists (registers, no fields)
fn upper_reads_old(op: u32) -> [Option<usize>; 2] {
    let ft = (op >> 16 & 31) as usize;
    let fs = (op >> 11 & 31) as usize;
    let f = op & 0x3F;
    if f >= 0x3C {
        let n = (op >> 6 & 31) << 2 | (op & 3);
        if n == 0x2F { return [None, None]; }
        if (0x10..=0x17).contains(&n) || n == 0x1D { return [Some(fs), None]; }
        return [Some(fs), Some(ft)];
    }
    match f {
        0x1C..=0x27 => [Some(fs), None],
        _ => [Some(fs), Some(ft)],
    }
}
fn lower_reads_old(op: u32) -> [Option<usize>; 2] {
    let ft = (op >> 16 & 31) as usize;
    let fs = (op >> 11 & 31) as usize;
    match op >> 25 {
        0x01 => [Some(fs), None],
        0x40 if op & 0x3C == 0x3C => {
            let n = (op >> 6 & 31) << 2 | (op & 3);
            match n {
                0x30 | 0x31 | 0x35 | 0x37 | 0x3C | 0x42 | 0x43 => [Some(fs), None],
                0x38 | 0x3A => [Some(fs), Some(ft)],
                0x39 => [Some(ft), None],
                0x70..=0x7E => [Some(fs), None],
                _ => [None, None],
            }
        }
        _ => [None, None],
    }
}

/// VF registers and fields a lower instruction reads
fn lower_reads(op: u32) -> [(usize, u32); 2] {
    let ft = (op >> 16 & 31) as usize;
    let fs = (op >> 11 & 31) as usize;
    let dest = op >> 21 & 15;
    let fsf = 8 >> (op >> 21 & 3);
    let ftf = 8 >> (op >> 23 & 3);
    let none = [(0, 0), (0, 0)];
    match op >> 25 {
        0x01 => [(fs, dest), (0, 0)],
        0x40 if op & 0x3C == 0x3C => {
            let n = (op >> 6 & 31) << 2 | (op & 3);
            match n {
                0x30 | 0x35 | 0x37 => [(fs, dest), (0, 0)],
                0x31 => [(fs, 0xF), (0, 0)],
                0x3C | 0x42 | 0x43 | 0x78..=0x7E => [(fs, fsf), (0, 0)],
                0x38 | 0x3A => [(fs, fsf), (ft, ftf)],
                0x39 => [(ft, ftf), (0, 0)],
                0x70..=0x73 => [(fs, 0xE), (0, 0)],
                0x74 => [(fs, 0xC), (0, 0)],
                0x75 => [(fs, 0xA), (0, 0)],
                0x76 => [(fs, 0xF), (0, 0)],
                _ => none,
            }
        }
        _ => none,
    }
}



/// VU0's accesses to VU1's registers (report line)
pub(crate) static PEER_HITS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `Vu::peer`: pointers (as usize: Vu stays Send) to VU1 and Hw's VU1 thread handle
#[derive(Clone, Copy, Default)]
pub struct Peer { pub vu: usize, pub mt: usize }

#[cfg(test)]
mod kick_tests {
    use super::*;

    /// Moving an XGKICK in bulk sends the same quadwords, ends at the same cycle and
    /// leaves the same state as one by one, however the moves are split (packets that
    /// wrap past the end of memory, run away or end early included)
    #[test]
    fn bulk_kicks_match_one_by_one() {
        let mut x = 0x1234_5678u32;
        let mut rnd = move || { x ^= x << 13; x ^= x >> 17; x ^= x << 5; x };
        for case in 0..3000 {
            let mut data: Vec<u8> = (0..16 * 1024).map(|_| rnd() as u8).collect();
            let p0 = rnd() % 0x400;
            let mut a = p0;
            let wild = rnd() % 8 == 0;
            // (wild: long packets that run into the pump's guard)
            let ntag = if wild { 4 + rnd() % 8 } else { 1 + rnd() % 4 };
            for t in 0..ntag {
                let nloop = if wild { rnd() & 0x7FFF } else { rnd() % 40 } as u128;
                let flg = (rnd() % 3) as u128;
                let nreg = (rnd() % 16) as u128;
                let eop = (t + 1 == ntag || (!wild && rnd() % 8 == 0)) as u128;
                let tag = nloop | eop << 15 | flg << 58 | nreg << 60 | (rnd() as u128) << 64;
                let o = a as usize * 16;
                data[o..o + 16].copy_from_slice(&tag.to_le_bytes());
                let nr = if nreg == 0 { 16 } else { nreg };
                let len = match flg { 0 => nloop * nr, 1 => (nloop * nr).div_ceil(2), _ => nloop } as u32;
                a = (a + 1 + len.min(0x400)) & 0x3FF;
            }
            let mut v = Vu::new(true);
            v.cycle = 100;
            v.kick = Some(Kick { addr: p0, left: None, eop: false, at: 101, tags: 0 });
            let (mut one, mut bulk) = (v.clone(), v);
            let (mut p1, mut p2) = (Vec::new(), Vec::new());
            let mut until = 100u64;
            for _ in 0..(1 + rnd() % 12) {
                until += (rnd() % 300) as u64;
                one.pump_kick_with(&data, &mut p1, until, false);
                bulk.pump_kick_with(&data, &mut p2, until, true);
                let st = |v: &Vu| v.kick.map(|k| (k.addr, k.left, k.eop, k.at, k.tags));
                assert_eq!((p1.len(), st(&one)), (p2.len(), st(&bulk)), "case {case} at {until}");
            }
            one.pump_kick_with(&data, &mut p1, u64::MAX, false);
            bulk.pump_kick_with(&data, &mut p2, u64::MAX, true);
            assert!(p1 == p2, "case {case}: {} / {} quadwords", p1.len(), p2.len());
            assert_eq!(one.cycle, bulk.cycle, "case {case}");
        }
    }
}
