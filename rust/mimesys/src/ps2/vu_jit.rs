//! The VUs' JIT: runs of micro-mode instruction pairs translated to host code with
//! Cranelift, doing exactly what `Vu::step` does pair by pair (VU_JITCHECK=1 runs every
//! program on the interpreter too and reports any difference).
//!
//! - A block runs from its start to the delay slot of the first jump / unconditional
//!   branch, the pair after an E bit, or `MAX_PAIRS`. Conditional branches leave the block
//!   after their delay slot when taken (VU_JIT_SUPER=0: blocks end at every branch).
//! - All state stays in the `Vu`. Translated code does the per-pair bookkeeping (PC,
//!   stalls, cycle, delay slots, E bit, flag landing) and the common instructions itself:
//!   FMACs (on host floats when nothing leaves f32's range, else the exact f64 path),
//!   MAX / MINI, ITOF / FTOI, ABS, CLIP, loads / stores, integer ops, moves and branches.
//!   Anything else goes through the interpreter's handlers.
//! - Stall checks are left out where the block shows a field can't be pending.
//! - Blocks are found by start PC and code words (MPG rewrites programs; up to
//!   `VERSIONS` kept per address). They're translated on a thread per VU while the
//!   interpreter runs on; after `MAX_BLOCKS` translations it all starts over.
//! - Only with the PCSX2 stall rules (the default). PS2_VU_JIT=0: interpreter only;
//!   PS2_VU_JIT_SYNC=1: translate on the emulation thread.

use super::vu::{Dst, UpClass, Vu};
use super::vu::{ADD, BC, I, MADD, MSUB, MUL, Q, SUB};
use cranelift_codegen::ir::{self, condcodes::IntCC, types, AbiParam, InstBuilder, MemFlagsData, Value};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module};
use std::collections::HashMap;

/// What a block gets
#[repr(C)]
pub struct Ctx {
    pub vu: *mut Vu,
    pub data: *mut u8,
    pub data_len: usize,
    pub path1: *mut Vec<u128>,
    /// the constants table (loaded once per pair, so constants stay local to their pair)
    pub ktab: *const u8,
    /// a branch back inside a block leaves it once the cycle is past this (as `Vu::run`'s
    /// cycle limit)
    pub limit: u64,
    /// `h_fmac`: the operands (fs, ft, ACC) in, the result and its U / O flags out
    pub fm: [[u32; 4]; 5],
}

impl Ctx {
    pub fn new(vu: *mut Vu, data: &mut [u8], path1: *mut Vec<u128>) -> Self {
        Ctx { vu, data: data.as_mut_ptr(), data_len: data.len(), path1, ktab: KT.0.as_ptr() as *const u8, limit: u64::MAX, fm: [[0; 4]; 5] }
    }
}

/// Translated code runs with the host rounding toward zero (MXCSR RC = 11), as the VU
/// does: a host f32 add / multiply then gives the VU's result whenever `fmac_rz`'s
/// checks pass (VU_JIT_RZ=0: f64 and truncation instead). Helpers go back to the
/// default rounding (`Rn`) while they run.
pub fn rz_on() -> bool {
    #[cfg(target_arch = "x86_64")]
    {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var("VU_JIT_RZ").map_or(true, |v| v != "0"))
    }
    #[cfg(not(target_arch = "x86_64"))]
    { false }
}

#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub fn csr_get() -> u32 {
    let mut v: u32 = 0;
    // SAFETY: stores MXCSR into a local
    unsafe { std::arch::asm!("stmxcsr [{}]", in(reg) &mut v, options(nostack, preserves_flags)) };
    v
}
#[cfg(target_arch = "x86_64")]
#[inline(always)]
pub fn csr_set(v: u32) {
    // SAFETY: loads MXCSR from a local (only the rounding bits ever change)
    unsafe { std::arch::asm!("ldmxcsr [{}]", in(reg) &v, options(nostack, readonly, preserves_flags)) };
}
#[cfg(not(target_arch = "x86_64"))]
pub fn csr_get() -> u32 { 0 }
#[cfg(not(target_arch = "x86_64"))]
pub fn csr_set(_: u32) {}

/// MXCSR's rounding control: toward zero
pub const RC_RZ: u32 = 0x6000;
/// MXCSR's denormals-are-zero: sub-normal inputs read as ±0, as the VU's (`daz_on`)
pub const DAZ: u32 = 0x40;

/// What translated blocks run with: RZ (and DAZ)
fn block_csr() -> u32 { if daz_on() { RC_RZ | DAZ } else { RC_RZ } }

/// `fmac_rz` with MXCSR.DAZ: sub-normal operands need no clearing, and an exponent-255
/// operand shows as an exponent-255 result (`VU_JIT_DAZ=0`: the per-operand checks)
fn daz_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("VU_JIT_DAZ").map_or(true, |v| v != "0"))
}

/// Run a translated block (rounding toward zero while it runs, `rz_on`)
///
/// # Safety
/// `ctx` must point at the VU, data memory and path1 the block was translated for
#[inline(always)]
pub unsafe fn call_block(f: unsafe extern "C" fn(*mut Ctx), ctx: &mut Ctx) {
    if rz_on() {
        let o = csr_get();
        csr_set(o | block_csr());
        unsafe { f(ctx) };
        csr_set(o);
    } else {
        unsafe { f(ctx) };
    }
}

/// The default rounding while a helper runs (back to what it was after)
struct Rn(u32);
impl Rn {
    #[inline(always)]
    fn enter() -> Self {
        if !rz_on() { return Rn(u32::MAX); }
        let o = csr_get();
        csr_set(o & !(RC_RZ | DAZ));
        Rn(o)
    }
}
impl Drop for Rn {
    #[inline(always)]
    fn drop(&mut self) { if self.0 != u32::MAX { csr_set(self.0); } }
}

type BlockFn = unsafe extern "C" fn(*mut Ctx);

/// The longest block (`VU_JIT_PAIRS=n`). 64 since 0451: with the VI history known when
/// translating and no pointers spanning helper calls, longer superblocks spill less
/// than they used to (32 before)
const MAX_PAIRS: usize = 64;
/// VI history entries known when translating (a pair with no VI write: 0) stay
/// constants instead of live variables; helpers other than `h_lower` / `h_bvi` don't
/// store or reload the history (`VU_JIT_HIST_KNOWN=0`: all five live, stored and
/// reloaded around every helper call)
fn hist_known_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VU_JIT_HIST_KNOWN").map_or(true, |v| v != "0"))
}

/// The context, VU and data memory pointers are variables reloaded after every helper
/// call (the context from a stack slot), so nothing long-lived spans a call and the
/// hot path can keep them in caller-saved registers; the constants table and the data
/// memory mask are constants (`VU_JIT_RELOAD=0`: values live through the block)
fn reload_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VU_JIT_RELOAD").map_or(true, |v| v != "0"))
}

fn const_hoist() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VU_JIT_CONST_HOIST").is_ok_and(|v| v != "0"))
}

fn max_pairs() -> usize { std::env::var("VU_JIT_PAIRS").ok().and_then(|v| v.parse().ok()).unwrap_or(MAX_PAIRS) }
/// Starts before a block is translated
const HOT: u32 = 2;
/// Translations kept per start address (programs MPG'd in and out)
const VERSIONS: usize = 8;
pub const NONE: u32 = super::vu::NO_BRANCH;

struct Block {
    f: BlockFn,
    pc: u32,
    /// micro memory byte address and the pairs as translated
    addr: usize,
    words: Box<[u64]>,
    /// the code_gen it was last found to match at
    seen: u64,
    hits: u64,
    /// how much of status it computes (`VuJit::nf`)
    nf: u8,
    /// micro memory read beyond the block by `dead_pushes_global` (address, word)
    foot: Box<[(u32, u64)]>,
}

/// To the translator thread: a block to translate, or start over (dropping all code)
enum Msg { Tr { pc: u32, addr: usize, words: Box<[u64]>, epoch: u32, nf: u8, vu0: bool, dead: Option<Vec<bool>>, foot: Box<[(u32, u64)]> }, Reset }
/// A translation (valid while its epoch is current)
struct Done { pc: u32, addr: usize, words: Box<[u64]>, f: usize, ns: u64, epoch: u32, nf: u8, foot: Box<[(u32, u64)]> }

/// FMAC flag pushes nobody sees (`dead_pushes`) skip their sticky status bits too when
/// micro memory has no instruction that reads status (`VU_JIT_NOFLAGS=0`: always kept;
/// also kept under VU_JITCHECK)
fn nf_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VU_JIT_NOFLAGS").map_or(true, |v| v != "0") && std::env::var_os("VU_JITCHECK").is_none())
}

/// FMACs compute all of status / all but the sticky bits of dead pushes (nothing reads
/// them: `status_read_mask`) / none (nothing reads status: `flags_unread`)
const NF_ALL: u8 = 0;
const NF_STICKY: u8 = 1;
const NF_NONE: u8 = 2;
/// Status bits an FMAC's push sets sticky (ZS / SS / US / OS)
const STICKY_PUSHED: u32 = 0x3C0;
/// VU_JIT_NOSTICKY=0: dead pushes keep their sticky bits unless no program reads status
fn nosticky_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VU_JIT_NOSTICKY").map_or(true, |v| v != "0"))
}

/// The status bits any program in `code` can see: FSAND's mask, FSOR's bits not forced to
/// 1 by its immediate, all of them for FSEQ. (Jak and Daxter's VU1 code only tests the
/// sign bit with FSAND 2, so its dead pushes needn't keep sticky bits)
fn status_read_mask(code: &[u8]) -> u32 {
    code.chunks_exact(8).fold(0, |m, p| {
        let w = u64::from_le_bytes(p.try_into().unwrap());
        let (lo, hi) = (w as u32, (w >> 32) as u32);
        if hi & (1 << 31) != 0 { return m; }
        let imm = (lo >> 21 & 1) << 11 | lo & 0x7FF;
        m | match lo >> 25 { 0x14 => 0xFFF, 0x16 => imm, 0x17 => !imm & 0xFFF, _ => 0 }
    })
}

/// No FSEQ / FSAND / FSOR anywhere in `code`: no program in micro memory can read the
/// status flag (the EE can't read VU1's), so its sticky bits are never seen. (The 7
/// recorded games have FMAND / FMEQ in micro memory, but none of these.)
fn flags_unread(code: &[u8]) -> bool {
    code.chunks_exact(8).all(|p| {
        let w = u64::from_le_bytes(p.try_into().unwrap());
        let (lo, hi) = (w as u32, (w >> 32) as u32);
        !(hi & (1 << 31) == 0 && matches!(lo >> 25, 0x14 | 0x16 | 0x17))
    })
}
/// Translations before starting over (bounds the code kept: games keep loading programs)
const MAX_BLOCKS: u64 = 1500;
fn max_blocks() -> u64 {
    static N: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("VU_JIT_MAX_BLOCKS").ok().and_then(|v| v.parse().ok()).unwrap_or(MAX_BLOCKS))
}

/// Cranelift and what it has translated (code lives as long as this)
struct Translator {
    module: JITModule,
    fctx: FunctionBuilderContext,
    names: u64,
}

pub struct VuJit {
    /// per pair address: the translations starting there
    table: Vec<Vec<Block>>,
    cold: Vec<u32>,
    pending: Vec<bool>,
    /// translating here (PS2_VU_JIT_SYNC=1, and VU_JITCHECK) rather than on a thread
    local: Option<Translator>,
    /// this VU's translator thread (ends, freeing its code, when this is dropped)
    worker: Option<(std::sync::mpsc::Sender<Msg>, std::sync::mpsc::Receiver<Done>)>,
    epoch: u32,
    in_epoch: u64,
    /// always translate here (tests)
    sync: bool,
    /// requests sent, not yet back
    in_flight: usize,
    /// micro memory's write count at this get
    cgen: u64,
    /// per slot, the last block found: (pc, cgen, version, f): no search while
    /// micro memory is unwritten
    quick: Vec<(u32, u64, usize, BlockFn)>,
    pub translated: u64,
    pub stale: u64,
    pub runs: u64,
    /// debugging: the last block run
    pub last: Option<u32>,
    /// host time spent translating (ns)
    pub compile_ns: u64,
    /// dead pushes skip the sticky status bits (`flags_unread`), as worked out at code
    /// generation `nf_gen`; `flags_always` (tests comparing with the interpreter) never
    nf: u8,
    nf_gen: u64,
    pub flags_always: bool,
    /// most this VU may leave out (VU0: never all of status, the EE can read it)
    nf_cap: u8,
    /// VU0's micro memory (4 KB): data accesses check for VU1's registers (`Vu::peer`)
    vu0: bool,
}

unsafe impl Send for VuJit {}

unsafe extern "C" fn nop_block(_: *mut Ctx) {}

/// Whether the JIT is on (PS2_VU_JIT=0: off)
pub fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_VU_JIT").map_or(true, |v| v != "0"))
}

// ------------------------------------------------------------------ helpers

unsafe fn parts<'a>(c: *mut Ctx) -> (&'a mut Vu, &'a mut [u8], &'a mut Vec<u128>) {
    unsafe {
        let c = &mut *c;
        (&mut *c.vu, std::slice::from_raw_parts_mut(c.data, c.data_len), &mut *c.path1)
    }
}

fn cycle_mem() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("VU_JIT_CYCLE_MEM").is_ok_and(|v| v != "0"))
}

/// ILWR / ISWR / MFP translated inline (Jak's hottest handler calls: ILWR about half);
/// `VU_JIT_LOWER_MORE=0`: through the lower handler as before 0472
fn lower_more_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("VU_JIT_LOWER_MORE").map_or(true, |v| v != "0"))
}

fn qp_inline_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("VU_JIT_QP_INLINE").map_or(true, |v| v != "0"))
}

fn kick_every() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("VU_JIT_KICK_EVERY").is_ok_and(|v| v != "0"))
}

fn land_every() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("VU_JIT_LAND_EVERY").is_ok_and(|v| v != "0"))
}

unsafe extern "C" fn h_land(c: *mut Ctx) {
    let _rn = Rn::enter();
    let (vu, _, _) = unsafe { parts(c) };
    vu.jit_land();
}
unsafe extern "C" fn h_kick(c: *mut Ctx) {
    let _rn = Rn::enter();
    let (vu, data, path1) = unsafe { parts(c) };
    vu.jit_kick(data, path1);
}
unsafe extern "C" fn h_upper(c: *mut Ctx, hi: u32, f: usize) {
    let _rn = Rn::enter();
    let (vu, _, _) = unsafe { parts(c) };
    let f: fn(&mut Vu, u32) -> Option<(Dst, [u32; 4], bool)> = unsafe { std::mem::transmute(f) };
    vu.jit_upper(hi, f);
}
unsafe extern "C" fn h_lower(c: *mut Ctx, lo: u32, f: usize, vit: u32) {
    let _rn = Rn::enter();
    let (vu, data, path1) = unsafe { parts(c) };
    let f: fn(&mut Vu, u32, &mut [u8], &mut Vec<u128>) = unsafe { std::mem::transmute(f) };
    vu.jit_lower(lo, f, vit, data, path1);
}
unsafe extern "C" fn h_peer_load(c: *mut Ctx, qa: u32) {
    let (vu, _, _) = unsafe { parts(c) };
    let v = vu.peer_load(qa);
    unsafe { (*c).fm[0] = v; }
}
unsafe extern "C" fn h_peer_store(c: *mut Ctx, qa: u32, dest: u32) {
    let v = unsafe { (*c).fm[0] };
    let (vu, _, _) = unsafe { parts(c) };
    vu.peer_store(qa, dest, v);
}
unsafe extern "C" fn h_qop(c: *mut Ctx, lo: u32) {
    let _rn = Rn::enter();
    let (vu, _, _) = unsafe { parts(c) };
    vu.jit_qop(lo);
}
/// DIV / SQRT / RSQRT through `h_qop` rather than the general lower handler
/// (`VU_JIT_QOP=0`: the general one)
fn qop_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("VU_JIT_QOP").map_or(true, |v| v != "0"))
}
unsafe extern "C" fn h_bvi(c: *mut Ctx, r: u32) -> u32 {
    let _rn = Rn::enter();
    let (vu, _, _) = unsafe { parts(c) };
    vu.jit_bvi(r as usize)
}
unsafe extern "C" fn h_wait_q(c: *mut Ctx) {
    let _rn = Rn::enter();
    let (vu, _, _) = unsafe { parts(c) };
    vu.jit_wait_q();
}
unsafe extern "C" fn h_commit(c: *mut Ctx) {
    let _rn = Rn::enter();
    let (vu, _, _) = unsafe { parts(c) };
    vu.jit_commit();
}
/// `fmac_rz`'s cold path: the FMAC as the interpreter does it (operands in `Ctx::fm`)
unsafe extern "C" fn h_fmac(c: *mut Ctx, k: u32) {
    use super::vu_simd::fmac4;
    let _rn = Rn::enter();
    let c = unsafe { &mut *c };
    let [a, b, acc] = [c.fm[0], c.fm[1], c.fm[2]];
    let (v, f) = match k as u8 {
        ADD => fmac4::<ADD>(a, b, acc),
        SUB => fmac4::<SUB>(a, b, acc),
        MUL => fmac4::<MUL>(a, b, acc),
        MADD => fmac4::<MADD>(a, b, acc),
        _ => fmac4::<MSUB>(a, b, acc),
    };
    c.fm[3] = v;
    c.fm[4] = f;
}

/// Translated code does the common instructions itself (VU_JIT_INLINE=0: everything
/// through the interpreter's handlers)
fn inline_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VU_JIT_INLINE").map_or(true, |v| v != "0"))
}

/// FMACs on host floats when the values allow (VU_JIT_FAST=0: always the exact path)
fn fast_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VU_JIT_FAST").map_or(true, |v| v != "0"))
}

/// A lower instruction that branches or jumps (its next pair is a delay slot)
/// Which pairs' inline FMAC MAC / status pushes nobody can see: a later inline FMAC push
/// (pair j) replaces them, j lands inside the block (pair j + 4 exists; each pair moves
/// the cycle on at least one), and nothing from this pair to j + 3 reads or writes the
/// MAC / status flags (FS* / FM*, or an upper half run by a handler). Mid-block exits only come
/// after pair 0, so a push there is kept. The flags' sticky status bits are ORed in at
/// once instead (nothing reads status in the window, and landings keep bits 6-11).
fn dead_pushes(words: &[u64], targets: &[bool]) -> Vec<bool> {
    let n = words.len();
    let mut dead = vec![false; n];
    if !inline_on() || std::env::var_os("VU_JIT_ALL_FLAGS").is_some() { return dead; }
    let cls = |w: u64| super::vu::up_class((w >> 32) as u32);
    let pushes: Vec<bool> = words.iter().map(|&w| matches!(cls(w), UpClass::Fm(..))).collect();
    let touch: Vec<bool> = words.iter().map(|&w| {
        let (lo, hi) = (w as u32, (w >> 32) as u32);
        let flag_op = hi & (1 << 31) == 0 && (0x14..=0x1B).contains(&(lo >> 25));     // FS* / FM* (FC* only see CLIP)
        let up_helper = !matches!(cls(w), UpClass::Nop | UpClass::Fm(..) | UpClass::Mm(..) | UpClass::Itof(_)
            | UpClass::Ftoi(_) | UpClass::Abs | UpClass::Clip);
        flag_op || up_helper
    }).collect();
    // (a branch may leave the block after its delay slot: the flags must be right there)
    let exit: Vec<bool> = (0..n).map(|k| {
        let br = |w: u64| (w >> 32) as u32 & (1 << 31) == 0 && is_branch(w as u32);
        br(words[k]) || (k > 0 && br(words[k - 1]))
    }).collect();
    let touch: Vec<bool> = (0..n).map(|k| touch[k] || exit[k] || targets[k]).collect();
    for i in 1..n {
        if !pushes[i] { continue; }
        let Some(j) = (i + 1..n).find(|&j| pushes[j]) else { continue };
        if j + 4 < n && !touch[i..=j + 3].iter().any(|&t| t) { dead[i] = true; }
    }
    dead
}

/// VU_JIT_DEAD_LOCAL=1: `dead_pushes` looks only inside the block (as before 0390)
fn dead_local() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VU_JIT_DEAD_LOCAL").is_some())
}

/// `dead_pushes`, following the code past the block's end (in micro memory, along both
/// ways of a conditional branch; B / BAL to their target): a push is dead when on every
/// way on another push comes before anything that reads the flags, up to 3 pairs after
/// it. JR / JALR, an E bit, or a long way (48 pairs) count as reading. Also the pairs
/// read (address, word): the answer holds while they're unchanged
/// 0451 fix: a push in a B / BAL delay slot is dead only if it is on the way through
/// too (`VU_JIT_DEAD_SLOT_ONLY=1`: only the branch's way, as before)
fn dead_slot_only() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VU_JIT_DEAD_SLOT_ONLY").is_ok_and(|v| v != "0"))
}

fn dead_pushes_global(code: &[u8], start: u32, words: &[u64]) -> (Vec<bool>, Vec<(u32, u64)>) {
    let n = words.len();
    let mut dead = vec![false; n];
    if !inline_on() || std::env::var_os("VU_JIT_ALL_FLAGS").is_some() { return (dead, Vec::new()); }
    let mask = code.len() as u32 - 1;
    let at = |a: u32| { let a = (a & mask & !7) as usize; u64::from_le_bytes(code[a..a + 8].try_into().unwrap()) };
    let cls = |w: u64| super::vu::up_class((w >> 32) as u32);
    let push = |w: u64| matches!(cls(w), UpClass::Fm(..));
    let touch = |w: u64| {
        let (lo, hi) = (w as u32, (w >> 32) as u32);
        let flag_op = hi & (1 << 31) == 0 && (0x14..=0x1B).contains(&(lo >> 25));
        let up_helper = !matches!(cls(w), UpClass::Nop | UpClass::Fm(..) | UpClass::Mm(..) | UpClass::Itof(_)
            | UpClass::Ftoi(_) | UpClass::Abs | UpClass::Clip);
        flag_op || up_helper
    };
    let mut foot: HashMap<u32, u64> = HashMap::new();
    // one pair on a way: Some(true) the way is settled dead, Some(false) seen, None go on.
    // `c`: pairs since the replacing push (None: not met yet)
    fn step(w: u64, c: &mut Option<u32>, push: &dyn Fn(u64) -> bool, touch: &dyn Fn(u64) -> bool) -> Option<bool> {
        if touch(w) { return Some(false); }
        match c {
            Some(k) if *k == 3 => return Some(true),
            Some(k) => *k += 1,
            None => if push(w) { *c = Some(0) },
        }
        None
    }
    fn walk(mut a: u32, mut c: Option<u32>, budget: &mut u32, at: &dyn Fn(u32) -> u64, foot: &mut HashMap<u32, u64>,
            push: &dyn Fn(u64) -> bool, touch: &dyn Fn(u64) -> bool) -> bool {
        loop {
            if *budget == 0 { return false; }
            *budget -= 1;
            let w = at(a);
            foot.insert(a, w);
            if let Some(r) = step(w, &mut c, push, touch) { return r; }
            let (lo, hi) = (w as u32, (w >> 32) as u32);
            let br = hi & (1 << 31) == 0 && is_branch(lo);
            let ebit = hi & (1 << 30) != 0;
            if br || ebit {
                // the delay slot / the pair after the E bit runs first
                let d = at(a.wrapping_add(8));
                foot.insert(a.wrapping_add(8), d);
                if let Some(r) = step(d, &mut c, push, touch) { return r; }
                if (d >> 32) as u32 & (1 << 31) == 0 && is_branch(d as u32) { return false; }
                if ebit || matches!(lo >> 25, 0x24 | 0x25) { return false; }
                let imm11 = ((lo as i32) << 21 >> 21) as u32;
                let t = a.wrapping_add(8).wrapping_add(imm11.wrapping_mul(8));
                if matches!(lo >> 25, 0x20 | 0x21) { a = t; continue; }
                if !walk(t, c, budget, at, foot, push, touch) { return false; }
                a = a.wrapping_add(16);
                continue;
            }
            a = a.wrapping_add(8);
        }
    }
    for i in 0..n {
        if !push(words[i]) || touch(words[i]) { continue; }
        let mut budget = 48;
        let a = start.wrapping_add(8 * i as u32);
        // (the pair itself may be a branch / E bit: start the way from it with nothing met)
        let w = words[i];
        let (lo, hi) = (w as u32, (w >> 32) as u32);
        if hi & (1 << 30) != 0 || (hi & (1 << 31) == 0 && is_branch(lo)) { continue; }
        // in a delay slot, the next pair is where the branch goes (Katamari Damacy: a
        // push in B's delay slot, FMAND at the target); after an E bit nothing follows
        let p = at(a.wrapping_sub(8));
        foot.insert(a.wrapping_sub(8), p);
        let (plo, phi) = (p as u32, (p >> 32) as u32);
        if phi & (1 << 30) != 0 { continue; }
        dead[i] = if phi & (1 << 31) == 0 && is_branch(plo) {
            if matches!(plo >> 25, 0x24 | 0x25) { false } else {
                let imm11 = ((plo as i32) << 21 >> 21) as u32;
                let t = a.wrapping_add(imm11.wrapping_mul(8));
                let taken = walk(t, None, &mut budget, &at, &mut foot, &push, &touch);
                // (after B / BAL too: the pair also runs on its own when something jumps
                // to it, e.g. B to its own delay slot; then the next pair follows)
                taken && ((matches!(plo >> 25, 0x20 | 0x21) && dead_slot_only())
                    || walk(a.wrapping_add(8), None, &mut budget, &at, &mut foot, &push, &touch))
            }
        } else {
            walk(a.wrapping_add(8), None, &mut budget, &at, &mut foot, &push, &touch)
        };
    }
    let mut f: Vec<(u32, u64)> = foot.into_iter().collect();
    f.sort_unstable();
    (dead, f)
}

/// Debugging: VU_JIT_PROF=file appends each block's code ranges by part (`Em::cat`)
fn prof_path() -> Option<&'static str> {
    static P: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    P.get_or_init(|| std::env::var("VU_JIT_PROF").ok()).as_deref()
}

/// Blocks run on through conditional branches (VU_JIT_SUPER=0: they end there)
fn super_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VU_JIT_SUPER").map_or(true, |v| v != "0"))
}
/// In-block branches jump (VU_JIT_LOOP=0: they leave the block)
fn loop_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("VU_JIT_LOOP").map_or(true, |v| v != "0"))
}
fn is_cond_branch(lo: u32) -> bool { matches!(lo >> 25, 0x28 | 0x29 | 0x2C..=0x2F) }

fn is_branch(lo: u32) -> bool { matches!(lo >> 25, 0x20 | 0x21 | 0x24 | 0x25 | 0x28 | 0x29 | 0x2C..=0x2F) }

impl Default for VuJit {
    fn default() -> Self { Self::new() }
}

/// Translate on this thread (deterministic timing; tests)
fn sync_mode() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_VU_JIT_SYNC").map_or(false, |v| v != "0") || std::env::var("VU_JITCHECK").is_ok())
}

fn spawn() -> Option<(std::sync::mpsc::Sender<Msg>, std::sync::mpsc::Receiver<Done>)> {
    let (tx, rx) = std::sync::mpsc::channel::<Msg>();
    let (dtx, drx) = std::sync::mpsc::channel::<Done>();
    std::thread::Builder::new().name("vu-jit".into()).spawn(move || {
        let mut t = Translator::new();
        while let Ok(m) = rx.recv() {
            match m {
                Msg::Tr { pc, addr, words, epoch, nf, vu0, dead, foot } => {
                    let t0 = std::time::Instant::now();
                    let f = t.emit(pc, &words, nf, vu0, dead) as usize;
                    let ns = t0.elapsed().as_nanos() as u64;
                    if dtx.send(Done { pc, addr, words, f, ns, epoch, nf, foot }).is_err() { break; }
                }
                Msg::Reset => t = Translator::new(),
            }
        }
    }).ok()?;
    Some((tx, drx))
}

impl VuJit {
    pub fn new() -> Self {
        Self { table: Vec::new(), cold: Vec::new(), pending: Vec::new(), local: None, worker: None, vu0: false, epoch: 0, in_epoch: 0, sync: false, in_flight: 0, cgen: 0, quick: Vec::new(),
               translated: 0, stale: 0, runs: 0, last: None, compile_ns: 0, nf: NF_ALL, nf_gen: u64::MAX, flags_always: false, nf_cap: NF_NONE }
    }

    /// One that translates on this thread
    pub fn new_sync() -> Self { Self { sync: true, flags_always: true, ..Self::new() } }

    pub fn in_flight(&self) -> usize { self.in_flight }
    /// Dead pushes skip status (no FS* reader in micro memory) at the last lookup
    pub fn status_skipped(&self) -> bool { self.nf == NF_NONE }
    /// VU0: all flags (`all`), or every flag but dead pushes' sticky bits; a change
    /// takes effect at the next lookup (blocks are kept per mode)
    pub fn set_vu0_mode(&mut self, all: bool) {
        self.nf_cap = NF_STICKY;
        if self.flags_always != all {
            self.flags_always = all;
            self.nf_gen = u64::MAX;
            for q in self.quick.iter_mut() { q.0 = u32::MAX; }
        }
    }
    /// What FMACs leave out of status at the last lookup (report)
    pub fn status_mode(&self) -> &'static str {
        match self.nf { NF_NONE => "yes", NF_STICKY => "sticky bits only (VU_JIT_NOSTICKY=0 keeps them)", _ => "no" }
    }
    pub fn epoch(&self) -> u32 { self.epoch }

    /// The most-run blocks: (start pc, pairs, runs) (debugging)
    pub fn hot(&self, n: usize) -> Vec<(u32, usize, u64)> {
        let mut v: Vec<_> = self.table.iter().flatten().map(|b| (b.pc, b.words.len(), b.hits)).collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.2));
        v.truncate(n);
        v
    }

    /// Wait for the translations asked for (tests)
    pub fn wait_idle(&mut self) {
        let n = self.table.len();
        while self.in_flight > 0 {
            let Some((_, rx)) = &self.worker else { break };
            let Ok(d) = rx.recv() else { break };
            self.in_flight -= 1;
            if d.epoch == self.epoch && n > 0 { self.add(d, n); }
        }
    }

    /// The block starting at `pc` once translated; None: interpret this pair. Blocks are
    /// asked for only at `leader`s (a program's start, a jump's target, the pair after a
    /// block), so a run of interpreted pairs doesn't queue a block at each one
    pub fn get(&mut self, code: &[u8], pc: u32, leader: bool, cgen: u64) -> Option<unsafe extern "C" fn(*mut Ctx)> {
        self.cgen = cgen;
        self.vu0 = code.len() == 0x1000;
        if self.nf_gen != cgen {
            self.nf_gen = cgen;
            self.nf = if self.flags_always || !nf_on() { NF_ALL }
                else if flags_unread(code) { NF_NONE }
                else if nosticky_on() && status_read_mask(code) & STICKY_PUSHED == 0 { NF_STICKY }
                else { NF_ALL }.min(self.nf_cap);
        }
        let n = code.len() / 8;
        if self.table.len() != n {
            self.table = (0..n).map(|_| Vec::new()).collect();
            self.cold = vec![0; n];
            self.pending = vec![false; n];
            self.quick = vec![(u32::MAX, u64::MAX, 0, nop_block as BlockFn); n];
        }
        let slot = (pc as usize / 8) & (n - 1);
        let q = self.quick[slot];
        if q.0 == pc && q.1 == cgen {
            self.table[slot][q.2].hits += 1;
            self.runs += 1;
            return Some(q.3);
        }
        if let Some(f) = self.find(code, slot, pc) { return Some(f); }
        // translations done meanwhile
        let mut got = false;
        let mut done = Vec::new();
        if self.in_flight > 0 {
            if let Some((_, rx)) = &self.worker { while let Ok(d) = rx.try_recv() { done.push(d); } }
            self.in_flight -= done.len().min(self.in_flight);
        }
        for d in done {
            if d.epoch != self.epoch { continue; }
            got |= (d.pc as usize / 8) & (n - 1) == slot;
            self.add(d, n);
        }
        if got { if let Some(f) = self.find(code, slot, pc) { return Some(f); } }
        if !leader || self.pending[slot] { return None; }
        self.cold[slot] += 1;
        if self.cold[slot] < HOT { return None; }
        self.cold[slot] = 0;
        if !self.table[slot].is_empty() { self.stale += 1; }
        if self.in_epoch >= max_blocks() { self.reset(); }
        let (addr, words) = Self::collect(code, pc);
        let (dead, foot) = if dead_local() { (None, Box::default()) } else {
            let (d, f) = dead_pushes_global(code, pc, &words);
            (Some(d), f.into_boxed_slice())
        };
        self.translated += 1;
        self.in_epoch += 1;
        if self.sync || sync_mode() {
            let t0 = std::time::Instant::now();
            let t = self.local.get_or_insert_with(Translator::new);
            let f = t.emit(pc, &words, self.nf, self.vu0, dead) as usize;
            let ns = t0.elapsed().as_nanos() as u64;
            self.add(Done { pc, addr, words, f, ns, epoch: self.epoch, nf: self.nf, foot }, n);
            return self.find(code, slot, pc);
        }
        if self.worker.is_none() { self.worker = spawn(); }
        let Some((tx, _)) = &self.worker else { return None };
        if tx.send(Msg::Tr { pc, addr, words, epoch: self.epoch, nf: self.nf, vu0: self.vu0, dead, foot }).is_ok() { self.pending[slot] = true; self.in_flight += 1; }
        None
    }

    /// Drop every translation (their code is freed)
    fn reset(&mut self) {
        for v in &mut self.table { v.clear(); }
        for q in &mut self.quick { q.1 = u64::MAX; }
        self.pending.iter_mut().for_each(|p| *p = false);
        self.epoch = self.epoch.wrapping_add(1);
        self.in_epoch = 0;
        if self.local.is_some() { self.local = Some(Translator::new()); }
        if let Some((tx, _)) = &self.worker { let _ = tx.send(Msg::Reset); }
    }

    fn find(&mut self, code: &[u8], slot: usize, pc: u32) -> Option<BlockFn> {
        let mask = code.len() - 1;
        let word = |a: usize| u64::from_le_bytes(code[a..a + 8].try_into().unwrap());
        // (compared again only after micro memory was written)
        let (cgen, nf) = (self.cgen, self.nf);
        for (i, b) in self.table[slot].iter_mut().enumerate() {
            if b.pc != pc || b.nf != nf { continue; }
            if b.seen == cgen || (b.words.iter().enumerate().all(|(k, &w)| word((b.addr + 8 * k) & mask) == w)
                && b.foot.iter().all(|&(a, w)| word(a as usize & mask & !7) == w)) {
                b.seen = cgen;
                b.hits += 1;
                self.runs += 1;
                self.quick[slot] = (pc, cgen, i, b.f);
                return Some(b.f);
            }
        }
        None
    }

    fn add(&mut self, d: Done, n: usize) {
        let slot = (d.pc as usize / 8) & (n - 1);
        self.compile_ns += d.ns;
        self.pending[slot] = false;
        self.quick[slot].1 = u64::MAX;
        let v = &mut self.table[slot];
        if v.len() >= VERSIONS { v.remove(0); }
        // SAFETY: `f` is a finished translation that lives as long as its translator
        v.push(Block { f: unsafe { std::mem::transmute::<usize, BlockFn>(d.f) }, pc: d.pc, addr: d.addr, words: d.words, seen: u64::MAX, hits: 0, nf: d.nf, foot: d.foot });
    }

    /// The pairs of the block at `pc`
    fn collect(code: &[u8], pc: u32) -> (usize, Box<[u64]>) {
        let mask = code.len() - 1;
        let addr = pc as usize & mask & !7;
        let mut words = Vec::new();
        loop {
            let a = (addr + 8 * words.len()) & mask;
            let w = u64::from_le_bytes(code[a..a + 8].try_into().unwrap());
            words.push(w);
            let (lo, hi) = (w as u32, (w >> 32) as u32);
            let lower = hi & (1 << 31) == 0;
            let ebit = hi & (1 << 30) != 0;
            let ends = (lower && is_branch(lo)) || ebit;
            if ends {
                let a = (addr + 8 * words.len()) & mask;
                let slot = u64::from_le_bytes(code[a..a + 8].try_into().unwrap());
                let slot_branch = (slot >> 32) as u32 & (1 << 31) == 0 && is_branch(slot as u32);
                let slot_ebit = (slot >> 32) as u32 & (1 << 30) != 0;
                // a conditional branch: on past its delay slot (left when taken)
                if super_on() && !ebit && is_cond_branch(lo) && !slot_branch && !slot_ebit && words.len() + 2 < max_pairs() {
                    words.push(slot);
                    continue;
                }
                // its delay slot / the pair after the E bit comes too
                let a = (addr + 8 * words.len()) & mask;
                words.push(u64::from_le_bytes(code[a..a + 8].try_into().unwrap()));
                break;
            }
            if words.len() >= max_pairs() { break; }
        }
        (addr, words.into_boxed_slice())
    }
}

impl Translator {
    fn new() -> Self {
        let opt = std::env::var("VU_JIT_OPT").unwrap_or_else(|_| "speed".into());
        let mut b = JITBuilder::with_flags(&[("opt_level", opt.as_str()), ("enable_alias_analysis", "false"),
            ("enable_verifier", "false"), ("preserve_frame_pointers", "true")],
            cranelift_module::default_libcall_names()).expect("host ISA");
        crate::common::jit_mem::use_packed(&mut b);
        Translator { module: JITModule::new(b), fctx: FunctionBuilderContext::new(), names: 0 }
    }

    fn emit(&mut self, pc: u32, words: &[u64], nf: u8, vu0: bool, dead: Option<Vec<bool>>) -> BlockFn {
        self.names += 1;
        let name = format!("vu{}", self.names);
        let mut fctx = std::mem::replace(&mut self.fctx, FunctionBuilderContext::new());
        let module = &mut self.module;
        let tcfg = module.target_config();
        let ptr = tcfg.pointer_type();
        let cc = module.isa().default_call_conv();
        let mut ctx = module.make_context();
        ctx.func.signature = ir::Signature::new(cc);
        ctx.func.signature.params.push(AbiParam::new(ptr));
        let id = module.declare_function(&name, Linkage::Local, &ctx.func.signature).expect("declare block");
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let c = b.block_params(entry)[0];
            let fl = MemFlagsData::trusted();
            let vu = b.ins().load(ptr, fl, c, std::mem::offset_of!(Ctx, vu) as i32);
            let data = b.ins().load(ptr, fl, c, std::mem::offset_of!(Ctx, data) as i32);
            let len = b.ins().load(ptr, fl, c, std::mem::offset_of!(Ctx, data_len) as i32);
            let len = b.ins().ireduce(types::I32, len);
            let qn = b.ins().ushr_imm_u(len, 4);
            let qmask = b.ins().iadd_imm_s(qn, -1);
            let (ctx_v, vu_v, data_v) = (b.declare_var(ptr), b.declare_var(ptr), b.declare_var(ptr));
            b.def_var(ctx_v, c);
            b.def_var(vu_v, vu);
            b.def_var(data_v, data);
            let slot = reload_on().then(|| {
                let s = b.create_sized_stack_slot(ir::StackSlotData::new(ir::StackSlotKind::ExplicitSlot, 8, 3));
                b.ins().stack_store(ptr, c, s, 0);
                s
            });
            let mut e = Em { b: &mut b, ptr, fl, ctx_v, vu_v, data_v, slot, cc, sigs: HashMap::new(), qmask, o: Vu::jit_offsets(), kb: c,
                             vwrites: Vec::new(), helper_lower: false, dead_push: false, cyc_var: None, hist_var: None, hk: [None; 5], nf, vu0 };
            if !cycle_mem() {
                let v = e.b.declare_var(types::I64);
                let x = e.ld(types::I64, e.o.cycle);
                e.b.def_var(v, x);
                e.cyc_var = Some(v);
                let h = [0, 1, 2, 3, 4].map(|k| {
                    let hv = e.b.declare_var(types::I32);
                    let x = e.ld(types::I32, e.o.vi_hist + 4 * k);
                    e.b.def_var(hv, x);
                    hv
                });
                e.hist_var = Some(h);
            }
            e.pairs(pc, words, dead);
            e.ret();
            b.seal_all_blocks();
            b.finalize(tcfg);
        }
        let ir_n = ctx.func.dfg.num_insts();
        module.define_function(id, &mut ctx).expect("translate block");
        if std::env::var("VU_JIT_SIZE").is_ok() {
            let sz = ctx.compiled_code().map_or(0, |c| c.code_info().total_size);
            println!("block {pc:04X}: {} pairs, {ir_n} IR, {sz} bytes", words.len());
        }
        if std::env::var("VU_JIT_DUMP").map_or(false, |v| v == format!("{pc:X}")) {
            if let Some(c) = ctx.compiled_code() { std::fs::write("vu_block.bin", c.code_buffer()).ok(); }
        }
        let size = ctx.compiled_code().map_or(0, |c| c.code_info().total_size as usize);
        let prof: Option<Vec<(u32, u32, u32)>> = prof_path().map(|_| {
            let base = ctx.func.params.base_srcloc();
            ctx.compiled_code().map_or(Vec::new(), |c| c.buffer.get_srclocs_sorted().iter()
                .map(|m| (m.start, m.end, if m.loc.is_rel() { m.loc.relocate(base).bits() } else { m.loc.as_abs().bits() }))
                .chain(std::iter::once((0, c.code_info().total_size, 1000))).collect())
        });
        module.clear_context(&mut ctx);
        module.finalize_definitions().expect("finalize block");
        let code = module.get_finalized_function(id);
        crate::common::perf_map::note(code, size, format_args!("vu_{pc:04x}"));
        if let (Some(path), Some(v)) = (prof_path(), prof) {
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
                let a = code as usize;
                let mut t = String::new();
                for (s0, e0, c) in v { t += &format!("{:x} {:x} {c} {pc:x}\n", a + s0 as usize, a + e0 as usize); }
                let _ = f.write_all(t.as_bytes());
            }
        }
        if std::env::var("VU_JIT_DUMP").map_or(false, |v| v == format!("{pc:X}")) { println!("block {pc:04X} at {code:p}"); }
        self.fctx = fctx;
        unsafe { std::mem::transmute::<*const u8, BlockFn>(code) }
    }
}

struct Em<'a, 'b> {
    b: &'a mut FunctionBuilder<'b>,
    ptr: ir::Type,
    fl: MemFlagsData,
    /// the context, VU and data memory pointers (variables: see `reload_on`)
    ctx_v: Variable,
    vu_v: Variable,
    data_v: Variable,
    /// the context pointer's stack slot (`reload_on`)
    slot: Option<ir::StackSlot>,
    cc: cranelift_codegen::isa::CallConv,
    sigs: HashMap<(Vec<types::Type>, bool), ir::SigRef>,
    qmask: Value,
    o: super::vu::JitOffsets,
    kb: Value,
    /// this pair's VF writes (register, fields); whether its lower half went to a handler
    vwrites: Vec<(usize, u32)>,
    helper_lower: bool,
    /// this pair's MAC / status push is never seen (see `dead_pushes`): only its sticky
    /// status bits are kept
    dead_push: bool,
    /// how much of status FMACs compute (`NF_ALL` / `NF_STICKY` / `NF_NONE`)
    nf: u8,
    /// VU0 code: quadwords 400h-43Fh are VU1's registers (`h_peer_load` / `h_peer_store`)
    vu0: bool,
    /// Vu::cycle, kept in a variable through the block: stored before helper calls and
    /// exits, reloaded after calls (`VU_JIT_CYCLE_MEM=1`: always in memory)
    cyc_var: Option<Variable>,
    /// Vu::vi_hist[0..5] the same way (`VU_JIT_CYCLE_MEM=1`: in memory)
    hist_var: Option<[Variable; 5]>,
    /// vi_hist entries known when translating (`hist_known_on`); None: in `hist_var`
    hk: [Option<u32>; 5],
}

/// Vector constants, loaded where used (shared values would stay live across the block
/// and spill)
/// Lanes reversed (x into the top lane: MAC's x is bit 3 of each group)
const REV4: [u8; 16] = [12, 13, 14, 15, 8, 9, 10, 11, 4, 5, 6, 7, 0, 1, 2, 3];
const K32: [u32; 23] = [0, 0x7F80_0000, 0x7F00_0000, 0x7FF, 0x7FFF_FFFF, 0x7F_FFFF, 0x8000_0000, 1, 2, 255, 896, 897, 254, u32::MAX,
    0x3F80_0000, 0x4180_0000, 0x4580_0000, 0x4700_0000,        // (f32 1, 16, 4096, 32768)
    0x7F7F_FFFF, 52 << 23, 104 << 23,                          // (f32 max; `add_bad`)
    0x3F00_0000, 24 << 23];                                  // (`add_mask_v`)
const K64: [u64; 8] = [0xFFFF_FFFF_E000_0000, 896 << 52, 0x4330_0000_0000_0000, 0x4330_0000_8000_0000,
    0x3FF0_0000_0000_0000, 0x3FB0_0000_0000_0000, 0x3F30_0000_0000_0000, 0x3F00_0000_0000_0000];  // (f64 2^52+2^31, 1, 1/16, 1/4096, 1/32768)
#[repr(C, align(16))]
struct KTab([[u32; 4]; K32.len() + K64.len() + 16]);
static KT: KTab = {
    let mut t = [[0u32; 4]; K32.len() + K64.len() + 16];
    let mut i = 0;
    while i < K32.len() { t[i] = [K32[i]; 4]; i += 1; }
    let mut j = 0;
    while j < K64.len() { let v = K64[j]; t[i + j] = [v as u32, (v >> 32) as u32, v as u32, (v >> 32) as u32]; j += 1; }
    let mut d = 0;
    while d < 16 {
        let mut k = 0;
        while k < 4 { t[i + j + d][k] = if d & (8 >> k) != 0 { u32::MAX } else { 0 }; k += 1; }
        d += 1;
    }
    KTab(t)
};

/// An upper result waiting for its commit (after the lower half)
enum Up { None, Helper, Fm { res: Value, acc: bool, fd: usize, dest: u32 } }

fn le() -> MemFlagsData { MemFlagsData::new().with_endianness(ir::Endianness::Little) }
/// VU fields aren't 16-byte aligned
fn vfl() -> MemFlagsData { MemFlagsData::new().with_notrap() }

impl Em<'_, '_> {
    fn c32(&mut self, v: u32) -> Value { self.b.ins().iconst(types::I32, v as i32 as i64) }
    fn cx(&mut self) -> Value { self.b.use_var(self.ctx_v) }
    fn vup(&mut self) -> Value { self.b.use_var(self.vu_v) }
    fn dat(&mut self) -> Value { self.b.use_var(self.data_v) }
    /// After a call: the pointers again (`reload_on`)
    fn reload(&mut self) {
        if let Some(s) = self.slot {
            let c = self.b.ins().stack_load(self.ptr, self.ptr, s, 0);
            self.b.def_var(self.ctx_v, c);
            let v = self.b.ins().load(self.ptr, self.fl, c, std::mem::offset_of!(Ctx, vu) as i32);
            self.b.def_var(self.vu_v, v);
            let d = self.b.ins().load(self.ptr, self.fl, c, std::mem::offset_of!(Ctx, data) as i32);
            self.b.def_var(self.data_v, d);
        }
    }

    /// Call a helper taking the context and `args` (32-bit, or pointer-sized when `wide`
    /// is set for the second), returning a u32 when `ret`
    fn call(&mut self, f: usize, args: &[Value], ret: bool) -> Option<Value> {
        // (keyed by the argument types: h_upper passes a pointer where others pass an i32)
        let key = (args.iter().map(|v| self.b.func.dfg.value_type(*v)).collect::<Vec<_>>(), ret);
        let sig = match self.sigs.get(&key) {
            Some(&s) => s,
            None => {
                let mut s = ir::Signature::new(self.cc);
                s.params.push(AbiParam::new(self.ptr));
                for v in args { s.params.push(AbiParam::new(self.b.func.dfg.value_type(*v))); }
                if ret { s.returns.push(AbiParam::new(types::I32)); }
                let s = self.b.import_signature(s);
                self.sigs.insert(key, s);
                s
            }
        };
        let fv = self.b.ins().iconst(self.ptr, f as i64);
        let mut all = vec![self.cx()];
        all.extend_from_slice(args);
        // (only h_lower changes the VI history and only it and h_bvi read it; the entries
        // not known when translating go through memory anyway, so they don't span the call)
        let lower = f == h_lower as *const () as usize;
        let hist = !hist_known_on() || lower || f == h_bvi as *const () as usize;
        self.cyc_out_with(hist);
        let call = self.b.ins().call_indirect(sig, fv, &all);
        let r = if ret { Some(self.b.inst_results(call)[0]) } else { None };
        self.reload();
        self.cyc_in_with(!hist_known_on() || lower);
        r
    }

    /// The cycle (from the variable, or memory)
    fn cyc(&mut self) -> Value {
        match self.cyc_var { Some(v) => self.b.use_var(v), None => self.ld(types::I64, self.o.cycle) }
    }
    fn set_cyc(&mut self, x: Value) {
        match self.cyc_var { Some(v) => self.b.def_var(v, x), None => self.st(x, self.o.cycle) }
    }
    /// The variables' cycle and VI history to memory (before an exit)
    fn cyc_out(&mut self) { self.cyc_out_with(true); }
    /// The cycle (and the VI history when `hist`) to memory
    fn cyc_out_with(&mut self, hist: bool) {
        if let Some(v) = self.cyc_var { let x = self.b.use_var(v); self.st(x, self.o.cycle); }
        if self.hist_var.is_some() {
            for k in 0..5 {
                if hist || self.hk[k].is_none() { let x = self.hist(k); self.st(x, self.o.vi_hist + 4 * k); }
            }
        }
    }
    /// The cycle (and the VI history when `hist`) back from memory (a helper may have
    /// changed them)
    fn cyc_in_with(&mut self, hist: bool) {
        if let Some(v) = self.cyc_var { let x = self.ld(types::I64, self.o.cycle); self.b.def_var(v, x); }
        if let Some(h) = self.hist_var {
            for k in 0..5 {
                if hist || self.hk[k].is_none() { let x = self.ld(types::I32, self.o.vi_hist + 4 * k); self.b.def_var(h[k], x); }
            }
            if hist { self.hk = [None; 5]; }
        }
    }
    fn hist(&mut self, k: usize) -> Value {
        if let Some(c) = self.hk[k] { return self.c32(c); }
        match self.hist_var { Some(h) => self.b.use_var(h[k]), None => self.ld(types::I32, self.o.vi_hist + 4 * k) }
    }
    fn set_hist(&mut self, k: usize, x: Value) {
        self.hk[k] = None;
        match self.hist_var { Some(h) => self.b.def_var(h[k], x), None => self.st(x, self.o.vi_hist + 4 * k) }
    }
    /// A history entry known when translating
    fn set_hist_c(&mut self, k: usize, c: u32) {
        if self.hist_var.is_some() && hist_known_on() { self.hk[k] = Some(c); } else { let x = self.c32(c); self.set_hist(k, x); }
    }
    /// Known history entries into their variables (before a jump to a loop head, where
    /// paths with different known entries meet); they stay known on this path
    fn hist_sync(&mut self) {
        if let Some(h) = self.hist_var {
            for k in 0..5 { if let Some(c) = self.hk[k] { let x = self.c32(c); self.b.def_var(h[k], x); } }
        }
    }
    /// Pump a running PATH1 transfer up to the cycle
    fn kick_check(&mut self) {
        self.cat(5);
        let k = self.ld(types::I8, self.o.kick_on);
        self.if_then(k, |e| { e.call(h_kick as *const () as usize, &[], false); });
    }

    /// Leave the block
    fn ret(&mut self) {
        self.kick_check();
        self.cyc_out();
        self.b.ins().return_(&[]);
    }

    /// Debugging (VU_JIT_PROF): the part of the pair the next instructions belong to
    fn cat(&mut self, c: u32) { if prof_path().is_some() { self.b.set_srcloc(ir::SourceLoc::new(c)); } }
    fn ld(&mut self, ty: ir::Type, off: usize) -> Value { let p = self.vup(); self.b.ins().load(ty, self.fl, p, off as i32) }
    fn st(&mut self, v: Value, off: usize) { let p = self.vup(); self.b.ins().store(self.fl, v, p, off as i32); }

    fn pairs(&mut self, start: u32, words: &[u64], dead: Option<Vec<bool>>) {
        let o = Vu::jit_offsets();
        let mut take_next = true;          // the first pair may be a delay slot
        let mut ending_next = true;        // the first pair may follow an E bit
        // the last pair in this block that wrote each VF field; the last that called a
        // handler that may write VF
        let mut written: HashMap<(usize, usize), usize> = HashMap::new();
        let mut barrier: Option<usize> = None;
        // conditional branches to a pair of this block: jump there rather than leave
        // (delay slot index -> target index)
        let n = words.len();
        let mut jumps: HashMap<usize, usize> = HashMap::new();
        let mut labels: HashMap<usize, ir::Block> = HashMap::new();
        if super_on() && loop_on() {
            for k in 1..n.saturating_sub(1) {
                let (lo, hi) = (words[k - 1] as u32, (words[k - 1] >> 32) as u32);
                if hi & (1 << 31) != 0 || !is_cond_branch(lo) { continue; }
                let imm11 = ((lo as i32) << 21 >> 21) as u32;
                let t = start.wrapping_add(8 * k as u32).wrapping_add(imm11.wrapping_mul(8)) & self.pcm();
                if let Some(ti) = (0..n).find(|&i| start.wrapping_add(8 * i as u32) == t) {
                    jumps.insert(k, ti);
                    labels.entry(ti).or_insert_with(|| self.b.create_block());
                }
            }
        }
        let targets: Vec<bool> = (0..n).map(|i| labels.contains_key(&i)).collect();
        let mut since_target: Option<usize> = None;
        let dead = dead.unwrap_or_else(|| dead_pushes(words, &targets));
        if std::env::var_os("VU_JIT_DEAD").is_some() {
            let pushes = words.iter().filter(|&&w| matches!(super::vu::up_class((w >> 32) as u32), UpClass::Fm(..))).count();
            println!("block {start:04X}: {} pairs, {pushes} FMAC pushes, {} dead", words.len(), dead.iter().filter(|&&d| d).count());
            if std::env::var("VU_JIT_DEAD").is_ok_and(|v| v == format!("{start:X}")) {
                for (k, &w) in words.iter().enumerate() {
                    let (lo, hi) = (w as u32, (w >> 32) as u32);
                    println!("  {:04X} {hi:08X} {lo:08X} up {:?} lo-key {:02X} dead {}", start + 8 * k as u32, super::vu::up_class(hi), lo >> 25, dead[k]);
                }
            }
        }
        for (i, &w) in words.iter().enumerate() {
            if let Some(&l) = labels.get(&i) {
                self.hist_sync();
                self.b.ins().jump(l, &[]);
                self.b.switch_to_block(l);
                self.hk = [None; 5];
                since_target = Some(i);
            }
            self.vwrites.clear();
            self.dead_push = dead[i];
            let (lo, hi) = (w as u32, (w >> 32) as u32);
            let lower = hi & (1 << 31) == 0;
            let a = start.wrapping_add(8 * i as u32);
            self.cat(2);
            // a branch in the pair before: this pair is its delay slot
            let delay = if take_next {
                let t = self.ld(types::I32, o.branch);
                let none = self.c32(NONE);
                self.st(none, o.branch);
                Some(t)
            } else { None };
            take_next = lower && is_branch(lo);
            self.kb = if reload_on() { self.b.ins().iconst(self.ptr, KT.0.as_ptr() as i64) } else {
                let c = self.cx();
                self.b.ins().load(self.ptr, self.fl, c, std::mem::offset_of!(Ctx, ktab) as i32)
            };
            let v = self.c32(a.wrapping_add(8) & self.pcm());
            self.st(v, o.pc);
            // stalls: the fields this pair reads that an FMAC / lower write hasn't finished.
            // Results land 4 cycles after their pair and the cycle moves on at least one a
            // pair, so only fields written in the last 3 pairs can stall: before the block
            // (pairs 0-2), or by this block's pairs (known), or by a handler's (not known)
            self.cat(3);
            let reads = Vu::jit_reads(lo, hi);
            let near = |w: usize| i - w <= 3;
            let mut fields = Vec::new();
            for (r, m) in reads {
                for f in 0..4 {
                    if m & (8 >> f) == 0 { continue; }
                    // (entered by a branch: what ran before isn't known)
                    let check = i < 3 || since_target.is_some_and(|t| i - t < 3) || barrier.is_some_and(near) || written.get(&(r, f)).is_some_and(|&w| near(w));
                    if check { fields.push(r * 4 + f); }
                }
            }
            // (read by a conditional branch in this pair)
            let cond_branch = lower && matches!(lo >> 25, 0x28 | 0x29 | 0x2C..=0x2F);
            if fields.is_empty() {
                if cond_branch { let f = self.b.ins().iconst(types::I8, 0); self.st(f, o.br_stalled); }
            } else {
                let cyc = self.cyc();
                let mut ready = self.b.ins().iconst(types::I64, 0);
                for k in fields {
                    let t = self.ld(types::I32, o.vf_ready + k * 4);
                    let t = self.b.ins().uextend(types::I64, t);
                    ready = self.b.ins().umax(ready, t);
                }
                if cond_branch {
                    let stalled = self.b.ins().icmp(IntCC::UnsignedGreaterThan, ready, cyc);
                    self.st(stalled, o.br_stalled);
                }
                let c2 = self.b.ins().umax(cyc, ready);
                self.set_cyc(c2);
            }
            // WAITQ stalls the whole pair (the upper half reads the new Q)
            if lower && super::vu::is_waitq(lo) { self.call(h_wait_q as *const () as usize, &[], false); }
            // so does a DIV / SQRT / RSQRT while the last one is still running
            if lower && super::vu::is_qop(lo) && super::vu::qop_waits() { self.wait_running_q(); }
            // Q / P due: landed only where read (Q-source FMACs, status reads, the
            // handlers), as the cycle only grows (`VU_JIT_LAND_EVERY=1`: every pair)
            if land_every() || !inline_on() {
                self.cat(4);
                let cyc = self.cyc();
                let due = self.ld(types::I64, o.qp_due);
                let d = self.b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, cyc, due);
                if inline_on() { self.if_then(d, |e| e.land()); }
                else { self.if_then(d, |e| { e.call(h_land as *const () as usize, &[], false); }); }
            }
            // PATH1 transfer in progress
            // a PATH1 transfer moves on: before data stores, lower handlers and exits only
            // (it reads data memory, which only those change; `VU_JIT_KICK_EVERY=1`: here)
            if kick_every() { self.kick_check(); }
            // the upper half (its result is committed after the lower half)
            self.cat(if matches!(super::vu::up_class(hi), UpClass::Fm(..)) { 6 } else { 8 });
            let up = match super::vu::up_class(hi) {
                UpClass::Nop => Up::None,
                UpClass::Fm(k, src, acc) if inline_on() => self.fm(hi, k, src, acc),
                UpClass::Mm(max, src) if inline_on() => self.minmax(hi, max, src),
                UpClass::Itof(sh) if inline_on() => self.itof(hi, sh),
                UpClass::Ftoi(sh) if inline_on() => self.ftoi(hi, sh),
                UpClass::Abs if inline_on() => {
                    let s = self.ldv(self.o.vf + (hi >> 11 & 31) as usize * 16);
                    let c = self.sp32(0x7FFF_FFFF);
                    let res = self.b.ins().band(s, c);
                    Up::Fm { res, acc: false, fd: (hi >> 16 & 31) as usize, dest: hi >> 21 & 15 }
                }
                UpClass::Clip if inline_on() => { self.clip(hi); Up::None }
                _ => {
                    let hv = self.c32(hi);
                    let uf = self.b.ins().iconst(self.ptr, Vu::jit_upper_fn(hi) as i64);
                    self.call(h_upper as *const () as usize, &[hv, uf], false);
                    Up::Helper
                }
            };
            // the lower half
            self.cat(9);
            if !lower {
                let v = self.c32(lo);
                self.st(v, o.i);
                self.hist_shift();
                self.set_hist_c(0, 0);
            }
            self.helper_lower = lower && !(inline_on() && self.lower_inline(lo, a));
            if self.helper_lower {
                self.cat(10);
                let lv = self.c32(lo);
                let lf = self.b.ins().iconst(self.ptr, Vu::jit_lower_fn(lo) as i64);
                let vit = self.c32(Vu::jit_vit(lo));
                self.kick_check();
                self.call(h_lower as *const () as usize, &[lv, lf, vit], false);
            }
            self.cat(11);
            match up {
                Up::None => {}
                Up::Helper => { self.call(h_commit as *const () as usize, &[], false); barrier = Some(i); }
                Up::Fm { res, acc, fd, dest } => self.commit(res, acc, fd, dest),
            }
            if self.helper_lower { barrier = Some(i); }
            for &(r, dest) in &self.vwrites {
                for f in 0..4 { if dest & (8 >> f) != 0 { written.insert((r, f), i); } }
            }
            self.cat(12);
            let cyc = self.cyc();
            let cyc = self.b.ins().iadd_imm_s(cyc, 1);
            self.set_cyc(cyc);
            if let Some(t) = delay {
                let none = self.c32(NONE);
                let taken = self.b.ins().icmp(IntCC::NotEqual, t, none);
                // the branch's destination; a block entered at a delay slot stops there
                let more = i + 1 < words.len();
                let ending_here = hi & (1 << 30) != 0;
                let jump = jumps.get(&i).map(|&ti| (ti, labels[&ti]));
                self.if_then(taken, |e| {
                    e.st(t, o.pc);
                    if let Some((ti, l)) = jump {
                        // (no E bit in the branch's pair or here: nothing to count down)
                        if ti <= i {
                            let cyc = e.cyc();
                            let c = e.cx();
                            let lim = e.b.ins().load(types::I64, e.fl, c, std::mem::offset_of!(Ctx, limit) as i32);
                            let over = e.b.ins().icmp(IntCC::UnsignedGreaterThan, cyc, lim);
                            let (out, go) = (e.b.create_block(), e.b.create_block());
                            e.b.ins().brif(over, out, &[], go, &[]);
                            e.b.switch_to_block(out);
                            e.ret();
                            e.b.switch_to_block(go);
                        }
                        e.hist_sync();
                        e.b.ins().jump(l, &[]);
                        let dead = e.b.create_block();
                        e.b.switch_to_block(dead);
                    } else if more {
                        // (the E bit / ending bookkeeping this pair would have done)
                        if ending_next { e.end_count(o, None); }
                        if ending_here { let one = e.b.ins().iconst(types::I8, 1); e.st(one, o.ending); }
                        e.ret();
                        let dead = e.b.create_block();
                        e.b.switch_to_block(dead);
                    }
                });
            }
            // (a block entered just after an E bit: the program may stop after this pair)
            if ending_next {
                let exit = (i + 1 < words.len()).then_some(hi & (1 << 30) != 0);
                self.end_count(o, exit);
            }
            ending_next = hi & (1 << 30) != 0;
            if ending_next {
                let one = self.b.ins().iconst(types::I8, 1);
                self.st(one, o.ending);
            }
        }
    }

    /// An E bit two pairs back: count down, stop the program at 0
    /// `exit`: more pairs follow, so leave the block when the program stops (and whether
    /// this pair has an E bit itself)
    fn end_count(&mut self, o: super::vu::JitOffsets, exit: Option<bool>) {
        let en = self.ld(types::I8, o.ending);
        self.if_then(en, |e| {
            let en = e.ld(types::I8, o.ending);
            let en = e.b.ins().iadd_imm_s(en, -1);
            e.st(en, o.ending);
            let zero = e.b.ins().icmp_imm_s(IntCC::Equal, en, 0);
            e.if_then(zero, |e| {
                let f = e.b.ins().iconst(types::I8, 0);
                e.st(f, o.running);
                if let Some(ebit) = exit {
                    if ebit { let one = e.b.ins().iconst(types::I8, 1); e.st(one, o.ending); }
                    e.ret();
                    let dead = e.b.create_block();
                    e.b.switch_to_block(dead);
                }
            });
        });
    }

    // ------------------------------------------------------------ inline pieces

    fn kload(&mut self, i: usize, ty: ir::Type) -> Value {
        let kb = self.kb;
        // (not `can_move`: Cranelift would share them across the block, hoisted to its
        // start, and they spilled; `VU_JIT_CONST_HOIST=1` allows it)
        let fl = MemFlagsData::new().with_notrap().with_aligned().with_readonly();
        let fl = if const_hoist() { fl.with_can_move() } else { fl };
        self.b.ins().load(ty, fl, kb, (i * 16) as i32)
    }
    fn sp32(&mut self, v: u32) -> Value {
        let i = K32.iter().position(|&k| k == v).expect("VU JIT constant");
        self.kload(i, types::I32X4)
    }
    fn sp64(&mut self, v: u64) -> Value {
        let i = K64.iter().position(|&k| k == v).expect("VU JIT constant");
        self.kload(K32.len() + i, types::I64X2)
    }
    fn spf64(&mut self, v: f64) -> Value {
        let i = K64.iter().position(|&k| k == v.to_bits()).expect("VU JIT constant");
        self.kload(K32.len() + i, types::F64X2)
    }
    fn spf32(&mut self, v: f32) -> Value {
        let i = K32.iter().position(|&k| k == v.to_bits()).expect("VU JIT constant");
        self.kload(i, types::F32X4)
    }
    fn cast(&mut self, ty: ir::Type, v: Value) -> Value { self.b.ins().bitcast(ty, le(), v) }
    fn shuf(&mut self, a: Value, b: Value, m: [u8; 16]) -> Value {
        let a = self.cast(types::I8X16, a);
        let b = self.cast(types::I8X16, b);
        let imm = self.b.func.dfg.immediates.push(ir::ConstantData::from(m.to_vec()));
        let r = self.b.ins().shuffle(a, b, imm);
        self.cast(types::I32X4, r)
    }
    /// lanes -1 where `dest` has the field (x = lane 0)
    fn dmask(&mut self, dest: u32) -> Value { self.kload(K32.len() + K64.len() + dest as usize, types::I32X4) }
    fn ldv(&mut self, off: usize) -> Value { let p = self.vup(); self.b.ins().load(types::I32X4, vfl(), p, off as i32) }
    fn stv(&mut self, v: Value, off: usize) { let p = self.vup(); self.b.ins().store(vfl(), v, p, off as i32); }

    /// 4 PS2 floats → two f64 pairs (as `vu_simd::widen`)
    fn widen(&mut self, x: Value) -> (Value, Value) {
        let em = self.sp32(0x7F80_0000);
        let e = self.b.ins().band(x, em);
        let zero = self.sp32(0);
        let ez = self.b.ins().icmp(IntCC::Equal, e, zero);
        let mm = self.sp32(0x7FFF_FFFF);
        let mag = self.b.ins().band(x, mm);
        let mag = self.b.ins().band_not(mag, ez);
        let sm = self.sp32(0x8000_0000);
        let sign = self.b.ins().band(x, sm);
        let nz = self.b.ins().bnot(ez);
        let bias = self.sp64(896 << 52);
        let half = |e: &mut Self, hi: bool| {
            let (m, s, n) = if hi {
                (e.b.ins().uwiden_high(mag), e.b.ins().uwiden_high(sign), e.b.ins().swiden_high(nz))
            } else {
                (e.b.ins().uwiden_low(mag), e.b.ins().uwiden_low(sign), e.b.ins().swiden_low(nz))
            };
            let m = e.b.ins().ishl_imm_u(m, 29);
            let bb = e.b.ins().band(n, bias);
            let s = e.b.ins().ishl_imm_u(s, 32);
            let r = e.b.ins().iadd(m, bb);
            let r = e.b.ins().bor(r, s);
            e.cast(types::F64X2, r)
        };
        let lo = half(self, false);
        let hi = half(self, true);
        (lo, hi)
    }

    /// Two f64 pairs → 4 PS2 floats and per-field U=1 / O=2 (as `vu_simd::narrow`)
    fn narrow(&mut self, lo: Value, hi: Value) -> (Value, Value) {
        let l = self.cast(types::I64X2, lo);
        let h = self.cast(types::I64X2, hi);
        let hw = self.shuf(l, h, [4, 5, 6, 7, 12, 13, 14, 15, 20, 21, 22, 23, 28, 29, 30, 31]);
        let ml = self.b.ins().ushr_imm_u(l, 29);
        let mh = self.b.ins().ushr_imm_u(h, 29);
        let mw = self.shuf(ml, mh, [0, 1, 2, 3, 8, 9, 10, 11, 16, 17, 18, 19, 24, 25, 26, 27]);
        let c = self.sp32(0x7F_FFFF);
        let mant = self.b.ins().band(mw, c);
        let c = self.sp32(0x8000_0000);
        let sign = self.b.ins().band(hw, c);
        let ex = self.b.ins().ushr_imm_u(hw, 20);
        let c = self.sp32(0x7FF);
        let ex = self.b.ins().band(ex, c);
        let c = self.sp32(896);
        let e = self.b.ins().isub(ex, c);
        let z = self.sp32(0);
        let zero = self.b.ins().icmp(IntCC::Equal, ex, z);
        let one = self.sp32(1);
        let lt = self.b.ins().icmp(IntCC::SignedLessThan, e, one);
        let under = self.b.ins().band_not(lt, zero);
        let c = self.sp32(255);
        let over = self.b.ins().icmp(IntCC::SignedGreaterThan, e, c);
        let es = self.b.ins().ishl_imm_u(e, 23);
        let normal = self.b.ins().bor(es, mant);
        let small = self.b.ins().bor(zero, under);
        let v = self.b.ins().band_not(normal, small);
        let v = self.b.ins().band_not(v, over);
        let c = self.sp32(0x7FFF_FFFF);
        let ov = self.b.ins().band(over, c);
        let v = self.b.ins().bor(v, ov);
        let v = self.b.ins().bor(v, sign);
        let u = self.b.ins().band(under, one);
        let two = self.sp32(2);
        let o = self.b.ins().band(over, two);
        let fl = self.b.ins().bor(u, o);
        (v, fl)
    }

    /// The FMAC as `vu_simd::fmac4` (any inputs): result, U / O per field
    fn fmac_exact(&mut self, k: u8, s: Value, bv: Value, av: Option<Value>) -> (Value, Value) {
        let va = self.widen(s);
        let vb = self.widen(bv);
        match k {
            ADD | SUB | MUL => { let r = self.op2(k, va, vb); self.narrow(r.0, r.1) }
            _ => {
                let m = self.op2(MUL, va, vb);
                let (mv, f1) = self.narrow(m.0, m.1);
                let wa = self.widen(av.unwrap());
                let wm = self.widen(mv);
                let r = self.op2(if k == MADD { ADD } else { SUB }, wa, wm);
                let (v, f2) = self.narrow(r.0, r.1);
                (v, self.b.ins().bor(f1, f2))
            }
        }
    }

    /// exponent 0 → ±0 (as `to_f64`); whether any field's exponent is 255 (past f32)
    fn sane(&mut self, x: Value) -> (Value, Value) {
        let em = self.sp32(0x7F80_0000);
        let e = self.b.ins().band(x, em);
        let zero = self.sp32(0);
        let ez = self.b.ins().icmp(IntCC::Equal, e, zero);
        let big = self.b.ins().icmp(IntCC::Equal, e, em);
        let mm = self.sp32(0x7FFF_FFFF);
        let clr = self.b.ins().band(ez, mm);
        (self.b.ins().band_not(x, clr), big)
    }
    /// host f32 lanes → two f64 pairs (exact)
    fn promote(&mut self, x: Value) -> (Value, Value) {
        let f = self.cast(types::F32X4, x);
        let l = self.b.ins().fvpromote_low(f);
        let h = self.shuf(x, x, [8, 9, 10, 11, 12, 13, 14, 15, 8, 9, 10, 11, 12, 13, 14, 15]);
        let h = self.cast(types::F32X4, h);
        let h = self.b.ins().fvpromote_low(h);
        (l, h)
    }
    /// Round toward zero to 24 bits; whether every field is 0 or in f32's normal range
    fn trunc(&mut self, r: (Value, Value)) -> ((Value, Value), Value) {
        let m = self.sp64(0xFFFF_FFFF_E000_0000);
        let t = |e: &mut Self, v: Value| {
            let i = e.cast(types::I64X2, v);
            let i = e.b.ins().band(i, m);
            e.cast(types::F64X2, i)
        };
        let (l, h) = (t(self, r.0), t(self, r.1));
        let li = self.cast(types::I64X2, l);
        let hi = self.cast(types::I64X2, h);
        let hw = self.shuf(li, hi, [4, 5, 6, 7, 12, 13, 14, 15, 20, 21, 22, 23, 28, 29, 30, 31]);
        let ex = self.b.ins().ushr_imm_u(hw, 20);
        let c = self.sp32(0x7FF);
        let ex = self.b.ins().band(ex, c);
        let zero = self.sp32(0);
        let z = self.b.ins().icmp(IntCC::Equal, ex, zero);
        let c = self.sp32(897);
        let e2 = self.b.ins().isub(ex, c);
        let c = self.sp32(u32::MAX);
        let ge = self.b.ins().icmp(IntCC::SignedGreaterThan, e2, c);
        let c = self.sp32(254);
        let lt = self.b.ins().icmp(IntCC::SignedLessThan, e2, c);
        let ok = self.b.ins().band(ge, lt);
        let ok = self.b.ins().bor(ok, z);
        ((l, h), self.b.ins().vall_true(ok))
    }
    /// two f64 pairs (already exact f32 values) → 4 f32 lanes
    fn demote(&mut self, r: (Value, Value)) -> Value {
        let l = self.b.ins().fvdemote(r.0);
        let h = self.b.ins().fvdemote(r.1);
        self.shuf(l, h, [0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23])
    }
    /// The FMAC: host floats when nothing leaves f32's range (no flags then), else
    /// `fmac_exact`
    fn fmac_fast(&mut self, k: u8, s: Value, bv: Value, av: Option<Value>) -> (Value, Value) {
        let (fast, slow, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(slow);
        self.b.append_block_param(join, types::I32X4);
        self.b.append_block_param(join, types::I32X4);
        let (sa, b1) = self.sane(s);
        let (sb, b2) = self.sane(bv);
        let mut big = self.b.ins().bor(b1, b2);
        let sc = av.map(|a| { let (x, b3) = self.sane(a); big = self.b.ins().bor(big, b3); x });
        let any = self.b.ins().vany_true(big);
        self.b.ins().brif(any, slow, &[], fast, &[]);
        self.b.switch_to_block(fast);
        let pa = self.promote(sa);
        let pb = self.promote(sb);
        let r = match k {
            ADD | SUB | MUL => self.op2(k, pa, pb),
            _ => {
                let m = self.op2(MUL, pa, pb);
                let (m, ok) = self.trunc(m);
                let next = self.b.create_block();
                self.b.ins().brif(ok, next, &[], slow, &[]);
                self.b.switch_to_block(next);
                let pc = self.promote(sc.unwrap());
                self.op2(if k == MADD { ADD } else { SUB }, pc, m)
            }
        };
        let (r, ok) = self.trunc(r);
        let done = self.b.create_block();
        self.b.ins().brif(ok, done, &[], slow, &[]);
        self.b.switch_to_block(done);
        let v = self.demote(r);
        let z = self.sp32(0);
        self.b.ins().jump(join, &[ir::BlockArg::Value(v), ir::BlockArg::Value(z)]);
        self.b.switch_to_block(slow);
        let (v, f) = self.fmac_exact(k, s, bv, av);
        self.b.ins().jump(join, &[ir::BlockArg::Value(v), ir::BlockArg::Value(f)]);
        self.b.switch_to_block(join);
        let p = self.b.block_params(join);
        (p[0], p[1])
    }

    /// `sane`, and the exponent fields (in place)
    fn sane_e(&mut self, x: Value) -> (Value, Value, Value) {
        let em = self.sp32(0x7F80_0000);
        let e = self.b.ins().band(x, em);
        let zero = self.sp32(0);
        let ez = self.b.ins().icmp(IntCC::Equal, e, zero);
        let big = self.b.ins().icmp(IntCC::Equal, e, em);
        let mm = self.sp32(0x7FFF_FFFF);
        let clr = self.b.ins().band(ez, mm);
        (self.b.ins().band_not(x, clr), big, e)
    }
    /// A host product (rounded toward zero) that isn't the VU's: past f32's top (toward
    /// zero gives the largest finite), or below its normal range from nonzero operands
    fn mul_bad(&mut self, m: Value, ea: Value, eb: Value) -> Value {
        let mm = self.sp32(0x7FFF_FFFF);
        let a = self.b.ins().band(m, mm);
        let top = self.sp32(0x7F7F_FFFF);
        let ovf = self.b.ins().icmp(IntCC::Equal, a, top);
        let em = self.sp32(0x7F80_0000);
        let e = self.b.ins().band(m, em);
        let zero = self.sp32(0);
        let ez = self.b.ins().icmp(IntCC::Equal, e, zero);
        // (and-not: x86 has no vector "not equal")
        let za = self.b.ins().icmp(IntCC::Equal, ea, zero);
        let zb = self.b.ins().icmp(IntCC::Equal, eb, zero);
        let und = self.b.ins().band_not(ez, za);
        let und = self.b.ins().band_not(und, zb);
        self.b.ins().bor(ovf, und)
    }
    /// A host sum (rounded toward zero) that isn't the VU's: past f32's top, below its
    /// normal range (nonzero), or nonzero operands more than 52 binades apart (the VU's
    /// f64 sum rounds there before truncating)
    fn add_bad(&mut self, r: Value, ea: Value, eb: Value) -> Value {
        let mm = self.sp32(0x7FFF_FFFF);
        let a = self.b.ins().band(r, mm);
        let top = self.sp32(0x7F7F_FFFF);
        let ovf = self.b.ins().icmp(IntCC::Equal, a, top);
        let em = self.sp32(0x7F80_0000);
        let e = self.b.ins().band(r, em);
        let zero = self.sp32(0);
        let ez = self.b.ins().icmp(IntCC::Equal, e, zero);
        let az = self.b.ins().icmp(IntCC::Equal, a, zero);
        let den = self.b.ins().band_not(ez, az);
        // |ea - eb| > 52 binades (exponent fields: no overflow), signed: pabsd + pcmpgtd
        let d = self.b.ins().isub(ea, eb);
        let d = self.b.ins().iabs(d);
        let t = self.sp32(52 << 23);
        let far = self.b.ins().icmp(IntCC::SignedGreaterThan, d, t);
        let za = self.b.ins().icmp(IntCC::Equal, ea, zero);
        let zb = self.b.ins().icmp(IntCC::Equal, eb, zero);
        let far = self.b.ins().band_not(far, za);
        let far = self.b.ins().band_not(far, zb);
        let x = self.b.ins().bor(ovf, den);
        self.b.ins().bor(x, far)
    }
    /// MAC's U / O groups (x in bit 3 of each) from per-field U=1 / O=2
    fn uo_bits(&mut self, fl: Value) -> Value {
        let rf = self.shuf(fl, fl, REV4);
        let u = self.b.ins().ishl_imm_u(rf, 31);
        let u = self.b.ins().vhigh_bits(types::I32, u);
        let ov = self.b.ins().ishl_imm_u(rf, 30);
        let ov = self.b.ins().vhigh_bits(types::I32, ov);
        let u = self.b.ins().ishl_imm_u(u, 8);
        let ov = self.b.ins().ishl_imm_u(ov, 12);
        self.b.ins().bor(u, ov)
    }

    /// The FMAC on host floats rounding toward zero (`rz_on`); `h_fmac` when a check fails.
    /// The result and MAC's U / O groups (`uo_bits`)
    fn orv(&mut self, a: Option<Value>, b: Value) -> Value {
        match a { Some(a) => self.b.ins().bor(a, b), None => b }
    }

    /// `fpu::add_mask` on four fields; `ea` / `eb` = the exponent fields (x & 0x7F80_0000).
    /// The smaller operand's mask for an exponent lead d (units of 1 << 23): sign only if
    /// d ≥ 25, else !0 << (d − 1) = −2^(d−1), with 2^(d−1) made as the float whose
    /// exponent field is d + 126 (converted with cvttps2dq)
    fn add_mask_v(&mut self, a: Value, b: Value, ea: Value, eb: Value) -> (Value, Value) {
        let d = self.b.ins().isub(ea, eb);
        let ad = self.b.ins().iabs(d);
        let half = self.sp32(0x3F00_0000);
        let p = self.b.ins().iadd(ad, half);
        let pf = self.cast(types::F32X4, p);
        #[cfg(target_arch = "x86_64")]
        let pi = self.b.ins().x86_cvtt2dq(types::I32X4, pf);
        #[cfg(not(target_arch = "x86_64"))]
        let pi = self.b.ins().fcvt_to_sint_sat(types::I32X4, pf);
        let zero = self.sp32(0);
        let m = self.b.ins().isub(zero, pi);
        // (m < 0 always; 25+ apart: keep only its sign bit)
        let t = self.sp32(24 << 23);
        let far = self.b.ins().icmp(IntCC::SignedGreaterThan, ad, t);
        let low = self.sp32(0x7FFF_FFFF);
        let far = self.b.ins().band(far, low);
        let m = self.b.ins().band_not(m, far);
        // x & !(lead & !m): the masked operand is the one behind
        let bs = self.b.ins().icmp(IntCC::SignedGreaterThan, d, zero);
        let as_ = self.b.ins().icmp(IntCC::SignedGreaterThan, zero, d);
        let cb = self.b.ins().band_not(bs, m);
        let ca = self.b.ins().band_not(as_, m);
        (self.b.ins().band_not(a, ca), self.b.ins().band_not(b, cb))
    }

    fn fmac_rz(&mut self, k: u8, s: Value, bv: Value, av: Option<Value>) -> (Value, Value) {
        let (slow, join) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(slow);
        self.b.append_block_param(join, types::I32X4);
        self.b.append_block_param(join, types::I32);
        let daz = daz_on();
        let (sa, sb, ea, eb, mut bad) = if daz {
            // (MXCSR.DAZ reads sub-normals as ±0; Inf / NaN operands give an exponent-255
            // result, checked below)
            let em = self.sp32(0x7F80_0000);
            let ea = self.b.ins().band(s, em);
            let eb = self.b.ins().band(bv, em);
            (s, bv, ea, eb, None)
        } else {
            let (sa, b1, ea) = self.sane_e(s);
            let (sb, b2, eb) = self.sane_e(bv);
            let bad = self.b.ins().bor(b1, b2);
            (sa, sb, ea, eb, Some(bad))
        };
        let mask = crate::common::cpu::r5900::fpu::vu_add_mask();
        let (sa, sb) = if mask && matches!(k, ADD | SUB) { self.add_mask_v(sa, sb, ea, eb) } else { (sa, sb) };
        let fa = self.cast(types::F32X4, sa);
        let fb = self.cast(types::F32X4, sb);
        let r = match k {
            ADD | SUB => {
                let r = if k == ADD { self.b.ins().fadd(fa, fb) } else { self.b.ins().fsub(fa, fb) };
                let ri = self.cast(types::I32X4, r);
                let x = self.add_bad(ri, ea, eb);
                bad = Some(self.orv(bad, x));
                ri
            }
            MUL => {
                let r = self.b.ins().fmul(fa, fb);
                let ri = self.cast(types::I32X4, r);
                let x = self.mul_bad(ri, ea, eb);
                bad = Some(self.orv(bad, x));
                ri
            }
            _ => {
                let (sc, ec) = if daz {
                    let a = av.unwrap();
                    let em = self.sp32(0x7F80_0000);
                    (a, self.b.ins().band(a, em))
                } else {
                    let (sc, b3, ec) = self.sane_e(av.unwrap());
                    bad = Some(self.orv(bad, b3));
                    (sc, ec)
                };
                let m = self.b.ins().fmul(fa, fb);
                let mi = self.cast(types::I32X4, m);
                let x = self.mul_bad(mi, ea, eb);
                bad = Some(self.orv(bad, x));
                let em = self.sp32(0x7F80_0000);
                let emm = self.b.ins().band(mi, em);
                let (sc, m) = if mask {
                    let (c, p) = self.add_mask_v(sc, mi, ec, emm);
                    (c, self.cast(types::F32X4, p))
                } else { (sc, m) };
                let fc = self.cast(types::F32X4, sc);
                let r = if k == MADD { self.b.ins().fadd(fc, m) } else { self.b.ins().fsub(fc, m) };
                let ri = self.cast(types::I32X4, r);
                let x = self.add_bad(ri, ec, emm);
                bad = Some(self.orv(bad, x));
                ri
            }
        };
        if daz {
            // an exponent-255 result: an Inf / NaN operand (RZ never overflows to Inf)
            let em = self.sp32(0x7F80_0000);
            let e = self.b.ins().band(r, em);
            let big = self.b.ins().icmp(IntCC::Equal, e, em);
            bad = Some(self.orv(bad, big));
        }
        let any = self.b.ins().vany_true(bad.expect("a check"));
        let z = self.c32(0);
        self.b.ins().brif(any, slow, &[], join, &[ir::BlockArg::Value(r), ir::BlockArg::Value(z)]);
        self.b.switch_to_block(slow);
        let off = std::mem::offset_of!(Ctx, fm) as i32;
        let fl = vfl();
        let c = self.cx();
        self.b.ins().store(fl, s, c, off);
        self.b.ins().store(fl, bv, c, off + 16);
        if let Some(a) = av { self.b.ins().store(fl, a, c, off + 32); }
        let kv = self.c32(k as u32);
        self.call(h_fmac as *const () as usize, &[kv], false);
        let c = self.cx();
        let v = self.b.ins().load(types::I32X4, fl, c, off + 48);
        let f = self.b.ins().load(types::I32X4, fl, c, off + 64);
        let uo = self.uo_bits(f);
        self.b.ins().jump(join, &[ir::BlockArg::Value(v), ir::BlockArg::Value(uo)]);
        self.b.switch_to_block(join);
        let p = self.b.block_params(join);
        (p[0], p[1])
    }

    fn op2(&mut self, k: u8, a: (Value, Value), b: (Value, Value)) -> (Value, Value) {
        match k {
            ADD => (self.b.ins().fadd(a.0, b.0), self.b.ins().fadd(a.1, b.1)),
            SUB => (self.b.ins().fsub(a.0, b.0), self.b.ins().fsub(a.1, b.1)),
            _ => (self.b.ins().fmul(a.0, b.0), self.b.ins().fmul(a.1, b.1)),
        }
    }

    /// An FMAC (`up_fm::<K, SRC, ACC>`): the result, its flags queued
    fn fm(&mut self, op: u32, k: u8, src: u8, acc: bool) -> Up {
        let o = self.o;
        let dest = op >> 21 & 15;
        let ft = (op >> 16 & 31) as usize;
        let fs = (op >> 11 & 31) as usize;
        let fd = (op >> 6 & 31) as usize;
        let s = self.ldv(o.vf + fs * 16);
        let bv = match src {
            BC => { let x = self.ld(types::I32, o.vf + ft * 16 + (op & 3) as usize * 4); self.b.ins().splat(types::I32X4, x) }
            Q => {
                self.land_qp();
                let x = self.ld(types::I32, o.q);
                self.b.ins().splat(types::I32X4, x)
            }
            I => { let x = self.ld(types::I32, o.i); self.b.ins().splat(types::I32X4, x) }
            _ => self.ldv(o.vf + ft * 16),
        };
        let av = if matches!(k, MADD | MSUB) { Some(self.ldv(o.acc)) } else { None };
        // (MAC's U / O groups: 0 on `fmac_rz`'s fast path)
        let (res, uo) = if rz_on() {
            self.fmac_rz(k, s, bv, av)
        } else {
            let (res, fl) = if fast_on() { self.fmac_fast(k, s, bv, av) } else { self.fmac_exact(k, s, bv, av) };
            (res, self.uo_bits(fl))
        };
        let _ = MSUB;
        if self.nf != NF_ALL && self.dead_push { return Up::Fm { res, acc, fd, dest }; }
        // MAC: Z S U O groups, x in bit 3 of each
        self.cat(7);
        let rv = self.shuf(res, res, REV4);
        let c = self.sp32(0x7FFF_FFFF);
        let a = self.b.ins().band(rv, c);
        let z0 = self.sp32(0);
        let zm = self.b.ins().icmp(IntCC::Equal, a, z0);
        let z = self.b.ins().vhigh_bits(types::I32, zm);
        let sg = self.b.ins().vhigh_bits(types::I32, rv);
        let sg = self.b.ins().ishl_imm_u(sg, 4);
        let mac = self.b.ins().bor(z, sg);
        let mac = self.b.ins().bor(mac, uo);
        let m4 = dest & 15;
        let mac = self.b.ins().band_imm_u(mac, (m4 | m4 << 4 | m4 << 8 | m4 << 12) as i64);
        // (no program can read status: its value doesn't matter)
        if self.nf == NF_NONE {
            let z = self.c32(0);
            self.push_flags(mac, z, z, z);
            return Up::Fm { res, acc, fd, dest };
        }
        // status: whether each group has a bit (bits 0 / 4 / 8 / 12 gathered by a multiply)
        let t = self.b.ins().ushr_imm_u(mac, 1);
        let t = self.b.ins().bor(mac, t);
        let t2 = self.b.ins().ushr_imm_u(t, 2);
        let t = self.b.ins().bor(t, t2);
        let t = self.b.ins().band_imm_u(t, 0x1111);
        let t = self.b.ins().imul_imm_u(t, 0x1248);
        let t = self.b.ins().ushr_imm_u(t, 12);
        let stat = self.b.ins().band_imm_u(t, 15);
        if self.dead_push {
            // nobody sees this MAC / status before a later push replaces them: only the
            // sticky bits stay (they'd have landed before anything could read them)
            let st = self.ld(types::I32, o.status);
            let s6 = self.b.ins().ishl_imm_u(stat, 6);
            let st = self.b.ins().bor(st, s6);
            self.st(st, o.status);
        } else {
            let z = self.c32(0);
            self.push_flags(mac, stat, z, z);
        }
        Up::Fm { res, acc, fd, dest }
    }

    /// Land Q / P (and the flags) when Q / P are due
    fn land_qp(&mut self) {
        let o = self.o;
        let qp = self.ld(types::I64, o.qp_due);
        let cyc = self.cyc();
        let d = self.b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, cyc, qp);
        self.if_then(d, |e| e.land_qp_now());
    }

    /// Q / P are due (`qp_due` passed): land them as `land_q` / `land_p` inline (the Option
    /// layouts known: `pend_layouts`), else through h_land. (The flags touch status bits
    /// 0-3 and 6-9, Q bits 4-5 and 10-11: landing Q before the flags gives the same.)
    /// `VU_JIT_QP_INLINE=0`: h_land as before 0472
    fn land_qp_now(&mut self) {
        let lay = if qp_inline_on() { super::vu::pend_layouts() } else { None };
        let Some(((qtag, qf), (ptag, pf))) = lay else {
            self.call(h_land as *const () as usize, &[], false);
            return;
        };
        let o = self.o;
        let cyc = self.cyc();
        let some = |e: &mut Self, base: usize, tag: &[(usize, u64, u64, u64, u64)]| -> Value {
            let mut s = e.b.ins().iconst(types::I8, 1);
            for &(off, _, mask, some, _) in tag {
                if mask == 0 { continue; }
                let w = e.ld(types::I64, base + off);
                let w = e.b.ins().band_imm_u(w, mask as i64);
                let x = e.b.ins().icmp_imm_s(IntCC::Equal, w, some as i64);
                s = e.b.ins().band(s, x);
            }
            s
        };
        let none = |e: &mut Self, base: usize, tag: &[(usize, u64, u64, u64, u64)]| {
            for &(off, _, mask, _, none) in tag {
                if mask == 0 { continue; }
                let t = e.b.ins().iconst(types::I64, none as i64);
                e.st(t, base + off);
            }
        };
        let never = self.b.ins().iconst(types::I64, -1);
        // Q
        let q_some = some(self, o.q_pend, &qtag);
        let q_at = self.ld(types::I64, o.q_pend + qf[0]);
        let q_due = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, q_at, cyc);
        let q_due = self.b.ins().band(q_some, q_due);
        self.if_then(q_due, |e| {
            let v = e.ld(types::I32, o.q_pend + qf[1]);
            let st = e.ld(types::I32, o.q_pend + qf[2]);
            e.st(v, o.q);
            let s0 = e.ld(types::I32, o.status);
            let s1 = e.b.ins().band_imm_u(s0, !(super::vu::ST_I | super::vu::ST_D) as i64);
            let s1 = e.b.ins().bor(s1, st);
            let s6 = e.b.ins().ishl_imm_u(st, 6);
            let s1 = e.b.ins().bor(s1, s6);
            e.st(s1, o.status);
            none(e, o.q_pend, &qtag);
        });
        let q_left = self.b.ins().band_not(q_some, q_due);
        let q_next = self.b.ins().select(q_left, q_at, never);
        // P
        let p_some = some(self, o.p_pend, &ptag);
        let p_at = self.ld(types::I64, o.p_pend + pf[0]);
        let p_due = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, p_at, cyc);
        let p_due = self.b.ins().band(p_some, p_due);
        self.if_then(p_due, |e| {
            let v = e.ld(types::I32, o.p_pend + pf[1]);
            e.st(v, o.p);
            none(e, o.p_pend, &ptag);
        });
        let p_left = self.b.ins().band_not(p_some, p_due);
        let p_next = self.b.ins().select(p_left, p_at, never);
        let lt = self.b.ins().icmp(IntCC::UnsignedLessThan, q_next, p_next);
        let due = self.b.ins().select(lt, q_next, p_next);
        self.st(due, o.qp_due);
    }

    /// Land Q / P when due (with the flags due first)
    fn land(&mut self) {
        self.land_fl();
        let o = self.o;
        let qp = self.ld(types::I64, o.qp_due);
        let cyc = self.cyc();
        let d = self.b.ins().icmp(IntCC::UnsignedGreaterThanOrEqual, cyc, qp);
        self.if_then(d, |e| e.land_qp_now());
    }

    /// Land the MAC / status / CLIP results due (as `land_flags`). Translated code does
    /// this only before reading them (handlers land for themselves): the same values as
    /// landing at every pair, as the cycle only grows
    fn land_fl(&mut self) {
        let o = self.o;
        let (head_b, pop_b, clip_b, macb, done_b) = (self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.ins().jump(head_b, &[]);
        self.b.switch_to_block(head_b);
        let len = self.ld(types::I32, o.fl_len);
        let head = self.ld(types::I32, o.fl_head);
        let idx = self.b.ins().imul_imm_u(head, 24);
        let idx = self.b.ins().uextend(self.ptr, idx);
        let p = self.vup();
        let ea = self.b.ins().iadd(p, idx);
        let fl0 = self.fl;
        let base = o.flags as i32;
        // (an empty ring: the slot is stale, len decides)
        let at = self.b.ins().load(types::I64, fl0, ea, base);
        let cyc = self.cyc();
        let due = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, at, cyc);
        let some = self.b.ins().icmp_imm_s(IntCC::NotEqual, len, 0);
        let go = self.b.ins().band(due, some);
        self.b.ins().brif(go, pop_b, &[], done_b, &[]);
        self.b.switch_to_block(pop_b);
        let h1 = self.b.ins().iadd_imm_s(head, 1);
        let h1 = self.b.ins().band_imm_u(h1, 15);
        self.st(h1, o.fl_head);
        let l1 = self.b.ins().iadd_imm_s(len, -1);
        self.st(l1, o.fl_len);
        let isc = self.b.ins().load(types::I32, fl0, ea, base + 20);
        self.b.ins().brif(isc, clip_b, &[], macb, &[]);
        self.b.switch_to_block(clip_b);
        let c = self.b.ins().load(types::I32, fl0, ea, base + 16);
        let old = self.ld(types::I32, o.clip);
        let old = self.b.ins().ishl_imm_u(old, 6);
        // (an FCSET entry, CLIP_SET: replaces the flag)
        let set = self.b.ins().band_imm_u(c, super::vu::CLIP_SET as i64);
        let zero = self.b.ins().iconst(types::I32, 0);
        let old = self.b.ins().select(set, zero, old);
        let n = self.b.ins().bor(old, c);
        let n = self.b.ins().band_imm_u(n, 0xFF_FFFF);
        self.st(n, o.clip);
        self.b.ins().jump(head_b, &[]);
        self.b.switch_to_block(macb);
        let m = self.b.ins().load(types::I32, fl0, ea, base + 8);
        self.st(m, o.mac);
        let stt = self.b.ins().load(types::I32, fl0, ea, base + 12);
        let st = self.ld(types::I32, o.status);
        let st = self.b.ins().band_imm_u(st, !0xFi64 & 0xFFFF_FFFF);
        let s6 = self.b.ins().ishl_imm_u(stt, 6);
        let st = self.b.ins().bor(st, stt);
        let st = self.b.ins().bor(st, s6);
        self.st(st, o.status);
        self.b.ins().jump(head_b, &[]);
        self.b.switch_to_block(done_b);
    }

    /// PS2 floats as sortable integers (exponent 0 = ±0 = 0, sign-magnitude)
    fn key(&mut self, x: Value) -> Value {
        let em = self.sp32(0x7F80_0000);
        let e = self.b.ins().band(x, em);
        let zero = self.sp32(0);
        let ez = self.b.ins().icmp(IntCC::Equal, e, zero);
        let mm = self.sp32(0x7FFF_FFFF);
        let mag = self.b.ins().band(x, mm);
        let mag = self.b.ins().band_not(mag, ez);
        let neg = self.b.ins().ineg(mag);
        let sg = self.b.ins().sshr_imm_u(x, 31);
        self.b.ins().bitselect(sg, neg, mag)
    }
    /// MAX / MINI's order (`vu::minmax`): sign-magnitude on the raw bits, denormals kept
    fn mm_key(&mut self, x: Value) -> Value {
        if super::vu::mm_daz() { return self.key(x); }
        let mm = self.sp32(0x7FFF_FFFF);
        let mag = self.b.ins().band(x, mm);
        let neg = self.b.ins().ineg(mag);
        let sg = self.b.ins().sshr_imm_u(x, 31);
        self.b.ins().bitselect(sg, neg, mag)
    }
    /// micro memory's address bits (`Vu::pc_mask`)
    fn pcm(&self) -> u32 { if self.vu0 { 0xFFF } else { 0x3FFF } }
    fn minmax(&mut self, op: u32, max: bool, src: u8) -> Up {
        let o = self.o;
        let ft = (op >> 16 & 31) as usize;
        let s = self.ldv(o.vf + (op >> 11 & 31) as usize * 16);
        let b = match src {
            BC => { let x = self.ld(types::I32, o.vf + ft * 16 + (op & 3) as usize * 4); self.b.ins().splat(types::I32X4, x) }
            I => { let x = self.ld(types::I32, o.i); self.b.ins().splat(types::I32X4, x) }
            _ => self.ldv(o.vf + ft * 16),
        };
        let (ka, kb) = (self.mm_key(s), self.mm_key(b));
        let pick_a = self.b.ins().icmp(if max { IntCC::SignedGreaterThanOrEqual } else { IntCC::SignedLessThanOrEqual }, ka, kb);
        let res = self.b.ins().bitselect(pick_a, s, b);
        Up::Fm { res, acc: false, fd: (op >> 6 & 31) as usize, dest: op >> 21 & 15 }
    }
    fn itof(&mut self, op: u32, sh: u32) -> Up {
        let o = self.o;
        let s = self.ldv(o.vf + (op >> 11 & 31) as usize * 16);
        // i32 → f64 exactly: 2^52 + 2^31 + x as a double's bits, less 2^52 + 2^31
        let c = self.sp32(0x8000_0000);
        let u = self.b.ins().bxor(s, c);
        let magic = self.sp64(0x4330_0000_0000_0000);
        let off = self.spf64(4503601774854144.0);
        let cv = |e: &mut Self, hi: bool| {
            let w = if hi { e.b.ins().uwiden_high(u) } else { e.b.ins().uwiden_low(u) };
            let w = e.b.ins().bor(w, magic);
            let f = e.cast(types::F64X2, w);
            e.b.ins().fsub(f, off)
        };
        let l = cv(self, false);
        let h = cv(self, true);
        let scale = [1.0f64, 1.0 / 16.0, 1.0 / 4096.0, 1.0 / 32768.0][sh as usize];
        let c = self.spf64(scale);
        let l = self.b.ins().fmul(l, c);
        let h = self.b.ins().fmul(h, c);
        let (res, _) = self.narrow(l, h);
        Up::Fm { res, acc: false, fd: (op >> 16 & 31) as usize, dest: op >> 21 & 15 }
    }
    fn ftoi(&mut self, op: u32, sh: u32) -> Up {
        let o = self.o;
        let x = self.ldv(o.vf + (op >> 11 & 31) as usize * 16);
        // as host f32: exponent 0 → ±0; exponent 255 (past f32's range) → ±2^127 (saturates too)
        let em = self.sp32(0x7F80_0000);
        let e = self.b.ins().band(x, em);
        let zero = self.sp32(0);
        let ez = self.b.ins().icmp(IntCC::Equal, e, zero);
        let emax = self.b.ins().icmp(IntCC::Equal, e, em);
        let sm = self.sp32(0x8000_0000);
        let sign = self.b.ins().band(x, sm);
        let v = self.b.ins().bitselect(ez, sign, x);
        let big = self.sp32(0x7F00_0000);
        let big = self.b.ins().bor(big, sign);
        let v = self.b.ins().bitselect(emax, big, v);
        let f = self.cast(types::F32X4, v);
        let scale = [1.0f32, 16.0, 4096.0, 32768.0][sh as usize];
        let c = self.spf32(scale);
        let f = self.b.ins().fmul(f, c);
        let res = self.b.ins().fcvt_to_sint_sat(types::I32X4, f);
        Up::Fm { res, acc: false, fd: (op >> 16 & 31) as usize, dest: op >> 21 & 15 }
    }
    /// CLIP: queue the judgement of fs.xyz against |ft.w|
    fn clip(&mut self, op: u32) {
        let o = self.o;
        let s = self.ldv(o.vf + (op >> 11 & 31) as usize * 16);
        let w = self.ld(types::I32, o.vf + (op >> 16 & 31) as usize * 16 + 12);
        let w = self.b.ins().band_imm_u(w, 0x7FFF_FFFF);
        let w = self.b.ins().splat(types::I32X4, w);
        let kv = self.key(s);
        let kw = self.key(w);
        let gt = self.b.ins().icmp(IntCC::SignedGreaterThan, kv, kw);
        let nkw = self.b.ins().ineg(kw);
        let lt = self.b.ins().icmp(IntCC::SignedLessThan, kv, nkw);
        let g = self.b.ins().vhigh_bits(types::I32, gt);
        let l = self.b.ins().vhigh_bits(types::I32, lt);
        let mut c = self.c32(0);
        for k in 0..3 {
            let gb = self.b.ins().band_imm_u(g, 1 << k);
            let gb = self.b.ins().ishl_imm_u(gb, k as i64);           // bit k → 2k
            let lb = self.b.ins().band_imm_u(l, 1 << k);
            let lb = self.b.ins().ishl_imm_u(lb, k as i64 + 1);       // bit k → 2k+1
            c = self.b.ins().bor(c, gb);
            c = self.b.ins().bor(c, lb);
        }
        let z = self.c32(0);
        let one = self.c32(1);
        self.push_flags(z, z, c, one);
    }

    /// Queue a Flags (as FlagQ::push_back), landing at cycle + 4
    fn push_flags(&mut self, mac: Value, stat: Value, clip: Value, is_clip: Value) {
        let o = self.o;
        let cyc = self.cyc();
        let at = self.b.ins().iadd_imm_s(cyc, 4);
        // a full ring: its oldest is long due (16 pairs back), land it
        let len = self.ld(types::I32, o.fl_len);
        let full = self.b.ins().icmp_imm_s(IntCC::Equal, len, 16);
        let (fold, go) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(fold);
        self.b.ins().brif(full, fold, &[], go, &[]);
        self.b.switch_to_block(fold);
        self.land_fl();
        self.b.ins().jump(go, &[]);
        self.b.switch_to_block(go);
        let head = self.ld(types::I32, o.fl_head);
        let len = self.ld(types::I32, o.fl_len);
        let idx = self.b.ins().iadd(head, len);
        let idx = self.b.ins().band_imm_u(idx, 15);
        let idx = self.b.ins().imul_imm_u(idx, 24);
        let idx = self.b.ins().uextend(self.ptr, idx);
        let p = self.vup();
        let ea = self.b.ins().iadd(p, idx);
        let fl0 = self.fl;
        let base = o.flags as i32;
        self.b.ins().store(fl0, at, ea, base);
        self.b.ins().store(fl0, mac, ea, base + 8);
        self.b.ins().store(fl0, stat, ea, base + 12);
        self.b.ins().store(fl0, clip, ea, base + 16);
        self.b.ins().store(fl0, is_clip, ea, base + 20);
        let len = self.b.ins().iadd_imm_s(len, 1);
        self.st(len, o.fl_len);
    }

    /// Write an FMAC result (as `commit`)
    fn commit(&mut self, res: Value, acc: bool, fd: usize, dest: u32) {
        let o = self.o;
        let cyc = self.cyc();
        let at = self.b.ins().iadd_imm_s(cyc, 4);
        if acc {
            self.merge(o.acc, dest, res);
            self.st(at, o.acc_ready);
        } else if fd != 0 {
            self.vwrites.push((fd, dest));
            self.merge(o.vf + fd * 16, dest, res);
            let at = self.b.ins().ireduce(types::I32, at);
            for k in 0..4 { if dest & (8 >> k) != 0 { self.st(at, o.vf_ready + (fd * 4 + k) * 4); } }
        }
    }
    /// The `dest` fields of the vector at `off` ← `v`
    fn merge(&mut self, off: usize, dest: u32, v: Value) {
        if dest == 0 { return; }
        if dest == 15 { self.stv(v, off); return; }
        let cur = self.ldv(off);
        let m = self.dmask(dest);
        let n = self.b.ins().bitselect(m, v, cur);
        self.stv(n, off);
    }
    /// A lower VF write (as `write_vf`)
    fn write_vf(&mut self, r: usize, dest: u32, v: Value) {
        if r == 0 || dest == 0 { return; }
        let o = self.o;
        self.vwrites.push((r, dest));
        self.merge(o.vf + r * 16, dest, v);
        let cyc = self.cyc();
        let at = self.b.ins().iadd_imm_s(cyc, 4);
        let at = self.b.ins().ireduce(types::I32, at);
        for k in 0..4 { if dest & (8 >> k) != 0 { self.st(at, o.vf_ready + (r * 4 + k) * 4); } }
    }

    fn vi(&mut self, r: usize) -> Value {
        if r == 0 { return self.c32(0); }
        let o = self.o;
        let p = self.vup();
        self.b.ins().uload16(types::I32, self.fl, p, (o.vi + r * 2) as i32)
    }
    fn set_vi(&mut self, r: usize, v: Value) {
        if r == 0 { return; }
        let o = self.o;
        let p = self.vup();
        self.b.ins().istore16(self.fl, v, p, (o.vi + r * 2) as i32);
    }
    /// data memory address of quadword `qa` (masked)
    fn daddr(&mut self, qa: Value) -> Value {
        let a = if reload_on() { self.b.ins().band_imm_u(qa, if self.vu0 { 0xFF } else { 0x3FF }) } else { self.b.ins().band(qa, self.qmask) };
        let a = self.b.ins().uextend(self.ptr, a);
        let a = self.b.ins().ishl_imm_u(a, 4);
        let d = self.dat();
        self.b.ins().iadd(d, a)
    }
    fn dload(&mut self, qa: Value) -> Value {
        if !self.vu0 { return self.dload_mem(qa); }
        // VU0: 400h-43Fh are VU1's registers (cold helper; its result in Ctx::fm[0])
        let peer = self.b.create_block();
        let mem = self.b.create_block();
        let join = self.b.create_block();
        self.b.append_block_param(join, types::I32X4);
        let bit = self.b.ins().band_imm_u(qa, 0x400);
        self.b.ins().brif(bit, peer, &[], mem, &[]);
        self.b.set_cold_block(peer);
        self.b.switch_to_block(peer);
        self.b.seal_block(peer);
        self.call(h_peer_load as *const () as usize, &[qa], false);
        let c = self.cx();
        let v = self.b.ins().load(types::I32X4, vfl(), c, std::mem::offset_of!(Ctx, fm) as i32);
        self.b.ins().jump(join, &[v.into()]);
        self.b.switch_to_block(mem);
        self.b.seal_block(mem);
        let v = self.dload_mem(qa);
        self.b.ins().jump(join, &[v.into()]);
        self.b.switch_to_block(join);
        self.b.seal_block(join);
        self.b.block_params(join)[0]
    }
    fn dload_mem(&mut self, qa: Value) -> Value {
        let p = self.daddr(qa);
        self.b.ins().load(types::I32X4, vfl(), p, 0)
    }
    fn dstore(&mut self, qa: Value, dest: u32, v: Value) {
        if dest == 0 { return; }
        self.kick_check();
        if !self.vu0 { return self.dstore_mem(qa, dest, v); }
        let peer = self.b.create_block();
        let mem = self.b.create_block();
        let join = self.b.create_block();
        let bit = self.b.ins().band_imm_u(qa, 0x400);
        self.b.ins().brif(bit, peer, &[], mem, &[]);
        self.b.set_cold_block(peer);
        self.b.switch_to_block(peer);
        self.b.seal_block(peer);
        let c = self.cx();
        self.b.ins().store(vfl(), v, c, std::mem::offset_of!(Ctx, fm) as i32);
        let d = self.c32(dest);
        self.call(h_peer_store as *const () as usize, &[qa, d], false);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(mem);
        self.b.seal_block(mem);
        self.dstore_mem(qa, dest, v);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
        self.b.seal_block(join);
    }
    fn dstore_mem(&mut self, qa: Value, dest: u32, v: Value) {
        let p = self.daddr(qa);
        if dest == 15 { self.b.ins().store(vfl(), v, p, 0); return; }
        let cur = self.b.ins().load(types::I32X4, vfl(), p, 0);
        let m = self.dmask(dest);
        let n = self.b.ins().bitselect(m, v, cur);
        self.b.ins().store(vfl(), n, p, 0);
    }

    /// vi_hist: (h4, h3, h2, h1) = (h3, h2, h1, h0)
    fn hist_shift(&mut self) {
        for k in (1..5).rev() {
            match self.hk[k - 1] {
                Some(c) => self.set_hist_c(k, c),
                None => { let x = self.hist(k - 1); self.set_hist(k, x); }
            }
        }
    }

    /// The common lower instructions (pair at `a`); false: not one of them
    fn lower_inline(&mut self, op: u32, a: u32) -> bool {
        let key = op >> 25;
        let sf = op & 0x3F;
        let sn = (op >> 6 & 31) << 2 | (op & 3);
        let ok = match key {
            0x00 | 0x01 | 0x04 | 0x05 | 0x08 | 0x09 | 0x20 | 0x21 | 0x24 | 0x25 | 0x28 | 0x29 | 0x2C..=0x2F => true,
            0x10 | 0x12 | 0x13 | 0x14 | 0x16 | 0x17 | 0x18 | 0x1A | 0x1B | 0x1C => true,
            0x40 => matches!(sf, 0x30 | 0x31 | 0x32 | 0x34 | 0x35)
                || (sf & 0x3C == 0x3C && matches!(sn, 0x30 | 0x31 | 0x34 | 0x35 | 0x36 | 0x37 | 0x3C | 0x3D))
                || (sf & 0x3C == 0x3C && qop_on() && matches!(sn, 0x38..=0x3A))
                || (sf & 0x3C == 0x3C && lower_more_on() && matches!(sn, 0x3E | 0x3F | 0x64)),
            _ => false,
        };
        if !ok { return false; }
        let o = self.o;
        let dest = op >> 21 & 15;
        let it = (op >> 16 & 15) as usize;
        let is = (op >> 11 & 15) as usize;
        let id = (op >> 6 & 15) as usize;
        let ft = (op >> 16 & 31) as usize;
        let fs = (op >> 11 & 31) as usize;
        let imm11 = ((op as i32) << 21 >> 21) as u32;
        let fsf = (op >> 21 & 3) as usize;
        let pcm = self.pcm();
        let pc = a.wrapping_add(8) & pcm;               // self.pc while the lower half runs
        self.hist_shift();
        let vt = super::vu::lower_vi_target(op);
        let before = if vt != 0 { Some(self.vi(vt)) } else { None };
        let first = (0..4).find(|k| dest & (8 >> k) != 0).unwrap_or(0);
        match key {
            0x00 => { let b = self.vi(is); let q = self.b.ins().iadd_imm_s(b, imm11 as i32 as i64); let v = self.dload(q); self.write_vf(ft, dest, v); }
            0x01 => { let b = self.vi(it); let q = self.b.ins().iadd_imm_s(b, imm11 as i32 as i64); let v = self.ldv(o.vf + fs * 16); self.dstore(q, dest, v); }
            0x04 => {
                let b = self.vi(is);
                let q = self.b.ins().iadd_imm_s(b, imm11 as i32 as i64);
                let v = if self.vu0 {
                    let x = self.dload(q);
                    self.b.ins().extractlane(x, first as u8)
                } else {
                    let p = self.daddr(q);
                    self.b.ins().load(types::I32, vfl(), p, (first * 4) as i32)
                };
                self.set_vi(it, v);
            }
            0x05 => {
                let b = self.vi(is);
                let q = self.b.ins().iadd_imm_s(b, imm11 as i32 as i64);
                let v = self.vi(it);
                let v = self.b.ins().splat(types::I32X4, v);
                self.dstore(q, dest, v);
            }
            // flag reads (FCEQ FCAND FCOR / FSEQ FSAND FSOR / FMEQ FMAND FMOR / FCGET)
            0x10 | 0x12 | 0x13 => {
                self.land_fl();
                let c = self.ld(types::I32, o.clip);
                let m = op & 0xFF_FFFF;
                let v = match key {
                    0x10 => self.b.ins().icmp_imm_u(IntCC::Equal, c, m as i64),
                    0x12 => { let x = self.b.ins().band_imm_u(c, m as i64); self.b.ins().icmp_imm_u(IntCC::NotEqual, x, 0) }
                    _ => { let x = self.b.ins().bor_imm_u(c, m as i64); let x = self.b.ins().band_imm_u(x, 0xFF_FFFF); self.b.ins().icmp_imm_u(IntCC::Equal, x, 0xFF_FFFF) }
                };
                let v = self.b.ins().uextend(types::I32, v);
                self.set_vi(1, v);
            }
            0x14 | 0x16 | 0x17 => {
                // (status: also the D / I bits Q brings)
                self.land_fl();
                self.land_qp();
                let s = self.ld(types::I32, o.status);
                let s = self.b.ins().band_imm_u(s, 0xFFF);
                let imm = ((op >> 10 & 0x800) | (op & 0x7FF)) as i64;
                let v = match key {
                    0x14 => { let x = self.b.ins().icmp_imm_u(IntCC::Equal, s, imm); self.b.ins().uextend(types::I32, x) }
                    0x16 => self.b.ins().band_imm_u(s, imm),
                    _ => self.b.ins().bor_imm_u(s, imm),
                };
                self.set_vi(it, v);
            }
            0x18 | 0x1A | 0x1B => {
                self.land_fl();
                let m = self.ld(types::I32, o.mac);
                let x = self.vi(is);
                let v = match key {
                    0x18 => { let c = self.b.ins().icmp(IntCC::Equal, m, x); self.b.ins().uextend(types::I32, c) }
                    0x1A => self.b.ins().band(m, x),
                    _ => self.b.ins().bor(m, x),
                };
                self.set_vi(it, v);
            }
            0x1C => {
                self.land_fl();
                let c = self.ld(types::I32, o.clip);
                let v = self.b.ins().band_imm_u(c, 0xFFF);
                self.set_vi(it, v);
            }
            0x08 | 0x09 => {
                let imm = (op >> 10 & 0x7800) | (op & 0x7FF);
                let b = self.vi(is);
                let v = if key == 0x08 { self.b.ins().iadd_imm_s(b, imm as i64) } else { self.b.ins().iadd_imm_s(b, -(imm as i64)) };
                self.set_vi(it, v);
            }
            0x20 => { let t = self.c32(pc.wrapping_add(imm11.wrapping_mul(8)) & pcm); self.st(t, o.branch); }
            0x21 => {
                let l = self.c32((pc.wrapping_add(8) & pcm) / 8);
                self.set_vi(it, l);
                let t = self.c32(pc.wrapping_add(imm11.wrapping_mul(8)) & pcm);
                self.st(t, o.branch);
            }
            0x24 | 0x25 => {
                let v = self.vi(is);
                let t = self.b.ins().ishl_imm_u(v, 3);
                let t = self.b.ins().band_imm_u(t, pcm as i64);
                if key == 0x25 { let l = self.c32((pc.wrapping_add(8) & pcm) / 8); self.set_vi(it, l); }
                self.st(t, o.branch);
            }
            0x28 | 0x29 | 0x2C..=0x2F => {
                let bvi = |e: &mut Self, r: usize| -> Value {
                    if r == 0 { return e.c32(0); }
                    if !crate::ps2::vu::branch_vi_on() { return e.vi(r); }
                    // `bvi`'s fast case inline: no stall and the last pair didn't write r
                    let (slow, join) = (e.b.create_block(), e.b.create_block());
                    e.b.set_cold_block(slow);
                    e.b.append_block_param(join, types::I32);
                    let st = e.ld(types::I8, o.br_stalled);
                    let h0 = e.hist(0);
                    let m = e.b.ins().band_imm_u(h0, 0x810F_0000u32 as i64);
                    let hit = e.b.ins().icmp_imm_u(IntCC::Equal, m, (0x8000_0000u32 | (r as u32) << 16) as i64);
                    let free = e.b.ins().icmp_imm_u(IntCC::Equal, st, 0);
                    let go = e.b.ins().band(hit, free);
                    let fast = e.vi(r);
                    e.b.ins().brif(go, slow, &[], join, &[ir::BlockArg::Value(fast)]);
                    e.b.switch_to_block(slow);
                    let rv = e.c32(r as u32);
                    let v = e.call(h_bvi as *const () as usize, &[rv], true).unwrap();
                    e.b.ins().jump(join, &[ir::BlockArg::Value(v)]);
                    e.b.switch_to_block(join);
                    e.b.block_params(join)[0]
                };
                let cond = match key {
                    0x28 | 0x29 => {
                        let x = bvi(self, it);
                        let y = bvi(self, is);
                        self.b.ins().icmp(if key == 0x28 { IntCC::Equal } else { IntCC::NotEqual }, x, y)
                    }
                    _ => {
                        let x = bvi(self, is);
                        let x = self.b.ins().ishl_imm_u(x, 16);
                        let cc = match key { 0x2C => IntCC::SignedLessThan, 0x2D => IntCC::SignedGreaterThan,
                                             0x2E => IntCC::SignedLessThanOrEqual, _ => IntCC::SignedGreaterThanOrEqual };
                        self.b.ins().icmp_imm_s(cc, x, 0)
                    }
                };
                let t = self.c32(pc.wrapping_add(imm11.wrapping_mul(8)) & pcm);
                let none = self.c32(NONE);
                let v = self.b.ins().select(cond, t, none);
                self.st(v, o.branch);
            }
            _ => match sf {
                0x30 | 0x31 | 0x34 | 0x35 => {
                    let x = self.vi(is);
                    let y = self.vi(it);
                    let v = match sf { 0x30 => self.b.ins().iadd(x, y), 0x31 => self.b.ins().isub(x, y),
                                       0x34 => self.b.ins().band(x, y), _ => self.b.ins().bor(x, y) };
                    self.set_vi(id, v);
                }
                0x32 => {
                    let imm = ((op >> 6 & 31) as i32) << 27 >> 27;
                    let x = self.vi(is);
                    let v = self.b.ins().iadd_imm_s(x, imm as i64);
                    self.set_vi(it, v);
                }
                _ => match sn {
                    0x30 => { let v = self.ldv(o.vf + fs * 16); self.write_vf(ft, dest, v); }
                    0x31 => { let v = self.ldv(o.vf + fs * 16); let r = self.shuf(v, v, [4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 0, 1, 2, 3]); self.write_vf(ft, dest, r); }
                    0x34 => {
                        let b = self.vi(is);
                        let v = self.dload(b);
                        self.write_vf(ft, dest, v);
                        if is != 0 { let n = self.b.ins().iadd_imm_s(b, 1); self.set_vi(is, n); }
                    }
                    0x35 => {
                        let b = self.vi(it);
                        let v = self.ldv(o.vf + fs * 16);
                        self.dstore(b, dest, v);
                        if it != 0 { let n = self.b.ins().iadd_imm_s(b, 1); self.set_vi(it, n); }
                    }
                    0x36 => {
                        if is != 0 { let b = self.vi(is); let n = self.b.ins().iadd_imm_s(b, -1); self.set_vi(is, n); }
                        let b = self.vi(is);
                        let v = self.dload(b);
                        self.write_vf(ft, dest, v);
                    }
                    0x37 => {
                        if it != 0 { let b = self.vi(it); let n = self.b.ins().iadd_imm_s(b, -1); self.set_vi(it, n); }
                        let b = self.vi(it);
                        let v = self.ldv(o.vf + fs * 16);
                        self.dstore(b, dest, v);
                    }
                    0x3C => {
                        let v = self.ld(types::I32, o.vf + fs * 16 + fsf * 4);
                        self.set_vi(it, v);
                    }
                    0x3E => {
                        // ILWR: as ILW, the address is vi[is]
                        let q = self.vi(is);
                        let v = if self.vu0 {
                            let x = self.dload(q);
                            self.b.ins().extractlane(x, first as u8)
                        } else {
                            let p = self.daddr(q);
                            self.b.ins().load(types::I32, vfl(), p, (first * 4) as i32)
                        };
                        self.set_vi(it, v);
                    }
                    0x3F => {
                        // ISWR: as ISW
                        let q = self.vi(is);
                        let v = self.vi(it);
                        let v = self.b.ins().splat(types::I32X4, v);
                        self.dstore(q, dest, v);
                    }
                    0x64 => {
                        // MFP: P (landed if due) to every dest field
                        self.land_qp();
                        let v = self.ld(types::I32, o.p);
                        let v = self.b.ins().splat(types::I32X4, v);
                        self.write_vf(ft, dest, v);
                    }
                    0x38..=0x3A => {
                        // DIV / SQRT / RSQRT: inline when nothing is pending (`qop_fast`),
                        // else a short handler (no VI, data or kick)
                        if !self.qop_fast(op, sn) {
                            let v = self.c32(op);
                            self.call(h_qop as *const () as usize, &[v], false);
                        }
                    }
                    _ => {
                        // MFIR: sign-extended VI to every dest field
                        let v = self.vi(is);
                        let v = self.b.ins().ishl_imm_u(v, 16);
                        let v = self.b.ins().sshr_imm_u(v, 16);
                        let v = self.b.ins().splat(types::I32X4, v);
                        self.write_vf(ft, dest, v);
                    }
                },
            },
        }
        // the VI this pair changed, for a branch in the next pair
        match before {
            None => self.set_hist_c(0, 0),
            Some(b) => {
                let now = self.vi(vt);
                let ch = self.b.ins().icmp(IntCC::NotEqual, now, b);
                let h = self.b.ins().bor_imm_u(b, super::vu::hist(vt, 0, super::vu::vi_late(op)) as i64);
                let z = self.c32(0);
                let h0 = self.b.ins().select(ch, h, z);
                self.set_hist(0, h0);
            }
        }
        true
    }

    /// DIV / SQRT / RSQRT on host f32 (the block's MXCSR is RZ + DAZ): for PS2 floats
    /// that are normal or zero the quotient / root can't lie within half an f64 ulp of
    /// an f32 value it isn't, so truncating the interpreter's f64 result is the same as
    /// the host's single rounding toward zero. Taken when Q and P are both idle
    /// (qp_due = MAX), or P is idle and the last Q is due (landed here first, as
    /// `start_q` / `land_q`); exponent-255 operands, a largest-finite result (overflow or the
    /// real value) go to `h_qop`. Results below the normal range are ±0 (as `from_f64`).
    /// Starts Q as `start_q`: q_pend = (cycle + 7 / 13, value, D / I bits)
    /// The cycle moves on to a running DIV / SQRT / RSQRT's end (`Vu::wait_q`)
    fn wait_running_q(&mut self) {
        let o = self.o;
        let Some(((qtag, qf), _)) = super::vu::pend_layouts() else {
            self.call(h_wait_q as *const () as usize, &[], false);
            return;
        };
        let mut q_some = self.b.ins().iconst(types::I8, 1);
        for &(off, _, mask, some, _) in &qtag {
            if mask == 0 { continue; }
            let w = self.ld(types::I64, o.q_pend + off);
            let w = self.b.ins().band_imm_u(w, mask as i64);
            let e = self.b.ins().icmp_imm_s(IntCC::Equal, w, some as i64);
            q_some = self.b.ins().band(q_some, e);
        }
        let q_at = self.ld(types::I64, o.q_pend + qf[0]);
        let cyc = self.cyc();
        let later = self.b.ins().icmp(IntCC::UnsignedGreaterThan, q_at, cyc);
        let w = self.b.ins().band(q_some, later);
        let c2 = self.b.ins().select(w, q_at, cyc);
        self.set_cyc(c2);
    }

    fn qop_fast(&mut self, op: u32, sn: u32) -> bool {
        if !rz_on() || !daz_on() || std::env::var_os("VU_JIT_QOP_HELPER").is_some() { return false; }
        let Some(((qtag, qf), (ptag, _))) = super::vu::pend_layouts() else { return false };
        let (ao, vo, so) = (qf[0], qf[1], qf[2]);
        let o = self.o;
        let ft = (op >> 16 & 31) as usize;
        let fs = (op >> 11 & 31) as usize;
        let (fsf, ftf) = ((op >> 21 & 3) as usize, (op >> 23 & 3) as usize);
        let x = self.ld(types::I32, o.vf + fs * 16 + fsf * 4);
        let y = self.ld(types::I32, o.vf + ft * 16 + ftf * 4);
        let em = 0x7F80_0000i64;
        let ex = self.b.ins().band_imm_u(x, em);
        let ey = self.b.ins().band_imm_u(y, em);
        let x255 = self.b.ins().icmp_imm_u(IntCC::Equal, ex, em);
        let y255 = self.b.ins().icmp_imm_u(IntCC::Equal, ey, em);
        let ex0 = self.b.ins().icmp_imm_u(IntCC::Equal, ex, 0);
        let ey0 = self.b.ins().icmp_imm_u(IntCC::Equal, ey, 0);
        let sign = self.b.ins().bxor(x, y);
        let sign = self.b.ins().band_imm_u(sign, 0x8000_0000u32 as i64);
        let fmax = self.c32(0x7F7F_FFFF);
        let zero = self.c32(0);
        let fl = le();
        // x / d (d normal, nonzero): the host quotient, ±0 below the normal range, and
        // whether it hit the largest finite
        let quot = |e: &mut Self, xv: Value, d: Value| -> (Value, Value) {
            let fx = e.b.ins().bitcast(types::F32, fl, xv);
            let fd = e.b.ins().bitcast(types::F32, fl, d);
            let q = e.b.ins().fdiv(fx, fd);
            let r = e.b.ins().bitcast(types::I32, fl, q);
            let er = e.b.ins().band_imm_u(r, em);
            let tiny = e.b.ins().icmp_imm_u(IntCC::Equal, er, 0);
            let sg = e.b.ins().band_imm_u(r, 0x8000_0000u32 as i64);
            let r = e.b.ins().select(tiny, sg, r);
            let a = e.b.ins().band_imm_u(r, 0x7FFF_FFFF);
            let big = e.b.ins().icmp_imm_u(IntCC::Equal, a, 0x7F7F_FFFF);
            (r, big)
        };
        let root = |e: &mut Self, v: Value| -> Value {
            let a = e.b.ins().band_imm_u(v, 0x7FFF_FFFF);
            let f = e.b.ins().bitcast(types::F32, fl, a);
            let r = e.b.ins().sqrt(f);
            e.b.ins().bitcast(types::I32, fl, r)
        };
        let (v, st, bad, lat) = match sn {
            0x38 => {
                // y = 0: ±largest with I (0 / 0) or D
                let (q, big) = quot(self, x, y);
                let dz = self.b.ins().bor(sign, fmax);
                let v = self.b.ins().select(ey0, dz, q);
                let i = self.c32(super::vu::ST_I);
                let d = self.c32(super::vu::ST_D);
                let stz = self.b.ins().select(ex0, i, d);
                let st = self.b.ins().select(ey0, stz, zero);
                let big = self.b.ins().band_not(big, ey0);
                let bad = self.b.ins().bor(x255, y255);
                (v, st, self.b.ins().bor(bad, big), 7)
            }
            0x39 => {
                let v = root(self, y);
                // a negative (nonzero) input: I
                let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, y, 0);
                let nz = self.b.ins().bnot(ey0);
                let neg = self.b.ins().band(neg, nz);
                let i = self.c32(super::vu::ST_I);
                let st = self.b.ins().select(neg, i, zero);
                (v, st, y255, 7)
            }
            _ => {
                let r = root(self, y);
                let (q, big) = quot(self, x, r);
                let neg = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, y, 0);
                let i = self.c32(super::vu::ST_I);
                let st = self.b.ins().select(neg, i, zero);
                // y = 0 (PCSX2): x = 0 gives ±0 with D | I, else ±largest with D
                let dz = self.b.ins().bor(sign, fmax);
                let vz = self.b.ins().select(ex0, sign, dz);
                let di = self.c32(super::vu::ST_D | super::vu::ST_I);
                let d = self.c32(super::vu::ST_D);
                let stz = self.b.ins().select(ex0, di, d);
                let v = self.b.ins().select(ey0, vz, q);
                let st = self.b.ins().select(ey0, stz, st);
                let big = self.b.ins().band_not(big, ey0);
                let bad = self.b.ins().bor(x255, y255);
                (v, st, self.b.ins().bor(bad, big), 13)
            }
        };
        let qp = self.ld(types::I64, o.qp_due);
        let idle = self.b.ins().icmp_imm_s(IntCC::Equal, qp, -1);
        let cyc = self.cyc();
        // P idle, Q pending and due: land it first
        let mut p_idle = self.b.ins().iconst(types::I8, 1);
        for &(off, _, mask, _, none) in &ptag {
            if mask == 0 { continue; }
            let w = self.ld(types::I64, o.p_pend + off);
            let w = self.b.ins().band_imm_u(w, mask as i64);
            let e = self.b.ins().icmp_imm_s(IntCC::Equal, w, none as i64);
            p_idle = self.b.ins().band(p_idle, e);
        }
        let mut q_some = self.b.ins().iconst(types::I8, 1);
        for &(off, _, mask, some, _) in &qtag {
            if mask == 0 { continue; }
            let w = self.ld(types::I64, o.q_pend + off);
            let w = self.b.ins().band_imm_u(w, mask as i64);
            let e = self.b.ins().icmp_imm_s(IntCC::Equal, w, some as i64);
            q_some = self.b.ins().band(q_some, e);
        }
        let q_at = self.ld(types::I64, o.q_pend + ao);
        let due = self.b.ins().icmp(IntCC::UnsignedLessThanOrEqual, q_at, cyc);
        let q_due = self.b.ins().band(q_some, due);
        let q_due = self.b.ins().band(q_due, p_idle);
        let go = self.b.ins().bor(idle, q_due);
        let ok = self.b.ins().band_not(go, bad);
        let (fast, slow, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(slow);
        self.b.ins().brif(ok, fast, &[], slow, &[]);
        self.b.switch_to_block(fast);
        // (the due Q: Q and its D / I bits, as `land_q`)
        let qv = self.ld(types::I32, o.q_pend + vo);
        let qs = self.ld(types::I32, o.q_pend + so);
        let q0 = self.ld(types::I32, o.q);
        let q1 = self.b.ins().select(q_due, qv, q0);
        self.st(q1, o.q);
        let s0 = self.ld(types::I32, o.status);
        let s1 = self.b.ins().band_imm_u(s0, !(super::vu::ST_I | super::vu::ST_D) as i64);
        let s1 = self.b.ins().bor(s1, qs);
        let s6 = self.b.ins().ishl_imm_u(qs, 6);
        let s1 = self.b.ins().bor(s1, s6);
        let s1 = self.b.ins().select(q_due, s1, s0);
        self.st(s1, o.status);
        let at = self.b.ins().iadd_imm_s(cyc, lat);
        let base = o.q_pend;
        for &(off, w, ..) in &qtag {
            let t = self.b.ins().iconst(types::I64, w as i64);
            self.st(t, base + off);
        }
        self.st(at, base + ao);
        self.st(v, base + vo);
        self.st(st, base + so);
        self.st(at, o.qp_due);
        let nd = self.ld(types::I64, o.next_due);
        let lt = self.b.ins().icmp(IntCC::UnsignedLessThan, at, nd);
        let nd = self.b.ins().select(lt, at, nd);
        self.st(nd, o.next_due);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(slow);
        let opv = self.c32(op);
        self.call(h_qop as *const () as usize, &[opv], false);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
        true
    }

    fn if_then(&mut self, cond: Value, f: impl FnOnce(&mut Self)) {
        let (then, next) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(cond, then, &[], next, &[]);
        self.b.switch_to_block(then);
        let hk = self.hk;
        f(self);
        debug_assert!(hk == self.hk, "VU JIT: known VI history changed on one path only");
        self.hk = hk;
        self.b.ins().jump(next, &[]);
        self.b.switch_to_block(next);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rng(u32);
    impl Rng {
        fn next(&mut self) -> u32 { let x = &mut self.0; *x ^= *x << 13; *x ^= *x >> 17; *x ^= *x << 5; *x }
        fn below(&mut self, n: u32) -> u32 { self.next() % n }
        /// a float with the exponents that need care (0, 255, results near the edges)
        fn float(&mut self) -> u32 {
            let r = self.next();
            const SPECIAL: [u32; 14] = [0, 0x8000_0000, 0x7FFF_FFFF, 0xFFFF_FFFF, 1, 0x0080_0000, 0x3F80_0000, 0xBF80_0000,
                0x7F80_0000, 0x0040_0000, 0x7F7F_FFFF, 0x0100_0000, 0x3F7F_FFFF, 0x7F00_0001];
            match r % 8 {
                0 => SPECIAL[(r >> 8) as usize % SPECIAL.len()],
                1 => r & 0x8FFF_FFFF | 0x3000_0000,          // moderate
                2 => r & 0x80FF_FFFF | 0x7F00_0000,          // huge
                3 => r & 0x80FF_FFFF | 0x0000_0000,          // tiny
                // exponents 100..163: sums with operands ~52 binades apart (`add_bad`)
                4 => r & 0x807F_FFFF | (100 + (r >> 23 & 63)) << 23,
                // near f32's top / bottom (products and sums leaving its range)
                5 => r & 0x807F_FFFF | if r & 0x4000_0000 != 0 { 0x7E80_0000 + (r >> 23 & 1) * 0x80_0000 } else { 0x0080_0000 + (r >> 23 & 3) * 0x80_0000 },
                _ => r,
            }
        }
    }

    fn upper(r: &mut Rng) -> u32 {
        let dest = r.below(16);
        let (ft, fs, fd) = (r.below(32), r.below(32), r.below(32));
        if r.below(3) == 0 {
            // special: ACC forms, ITOF / FTOI, ABS, CLIP, OPMULA, NOP
            let n = loop { let n = r.below(0x30); if n != 0x2B { break n; } };
            dest << 21 | ft << 16 | fs << 11 | (n >> 2) << 6 | 0x3C | (n & 3)
        } else {
            let f = r.below(0x30);
            dest << 21 | ft << 16 | fs << 11 | fd << 6 | f
        }
    }

    fn lower(r: &mut Rng) -> u32 {
        let dest = r.below(16);
        let (ft, fs) = (r.below(32), r.below(32));
        let sp = |n: u32| 0x40 << 25 | dest << 21 | ft << 16 | fs << 11 | (n >> 2) << 6 | 0x3C | (n & 3);
        match r.below(21) {
            0 => 0x8000_033C,
            19 => sp([0x70, 0x72, 0x76, 0x78, 0x79, 0x7A, 0x7C][r.below(7) as usize]),          // EFU ops (P)
            20 => sp(0x64),                                                                    // MFP
            18 => match r.below(5) {                                                           // FCEQ / FCSET / FCAND / FCOR / FCGET
                4 => 0x1C << 25 | (ft & 15) << 16,
                k => (0x10 + k) << 25 | r.below(0x100_0000),
            },
            16 => [0x14u32, 0x15, 0x16, 0x17][r.below(4) as usize] << 25 | r.below(2) << 21 | (ft & 15) << 16 | r.below(0x800), // FSEQ / FSSET / FSAND / FSOR
            17 => [0x18u32, 0x1A, 0x1B][r.below(3) as usize] << 25 | (ft & 15) << 16 | (fs & 15) << 11,                   // FMEQ / FMAND / FMOR
            1 => sp(0x30), 2 => sp(0x31), 3 => sp(0x34), 4 => sp(0x35), 5 => sp(0x36), 6 => sp(0x37),
            7 => sp(0x3C), 8 => sp(0x3D), 9 => sp([0x38, 0x39, 0x3A][r.below(3) as usize]), 10 => sp(0x3B),
            11 => 0x40 << 25 | r.below(16) << 16 | r.below(16) << 11 | r.below(16) << 6 | [0x30, 0x31, 0x34, 0x35, 0x32][r.below(5) as usize],
            12 => dest << 21 | ft << 16 | (fs & 15) << 11 | r.below(0x800),                 // LQ
            13 => 1 << 25 | dest << 21 | (ft & 15) << 16 | fs << 11 | r.below(0x800),       // SQ
            14 => if r.below(3) == 0 { sp([0x3E, 0x3F][r.below(2) as usize]) & !(0x10 << 16 | 0x10 << 11) }   // ILWR / ISWR
                  else { [4u32, 5][r.below(2) as usize] << 25 | dest << 21 | (ft & 15) << 16 | (fs & 15) << 11 | r.below(0x800) }, // ILW / ISW
            _ => [8u32, 9][r.below(2) as usize] << 25 | r.below(16) << 21 | (ft & 15) << 16 | (fs & 15) << 11 | r.below(0x800), // IADDIU / ISUBIU
        }
    }

    fn same(a: &Vu, b: &Vu) -> bool {
        let fq = |v: &Vu| (0..v.flags.len).map(|k| { let f = v.flags.q[(v.flags.head + k) as usize & 15]; (f.at, f.mac, f.stat, f.clip, f.is_clip) }).collect::<Vec<_>>();
        a.vf == b.vf && a.vi == b.vi && a.acc == b.acc && a.q == b.q && a.i == b.i && a.mac == b.mac && a.status == b.status
            && a.clip == b.clip && a.p == b.p && a.cycle == b.cycle && a.pc == b.pc && fq(a) == fq(b)
    }

    /// Q / P pending states can be read and written by translated code (`qop_fast`)
    #[test]
    fn pend_layouts_are_found() { assert!(super::super::vu::pend_layouts().is_some()); }

    /// Random straight-line programs: translated code ends exactly as the interpreter
    #[test]
    fn jit_matches_the_interpreter() { random_programs(0x2545_F491, false); }

    /// The same with forward branches (all kinds, any VI, often right after the VI was
    /// written): side exits, jumps inside a block, the branch's VI history
    #[test]
    fn jit_matches_the_interpreter_with_branches() { random_programs(0x1234_5679, true); }

    /// Programs whose status readers never look at the sticky bits (as Jak's FSAND 2): the
    /// JIT picks NF_STICKY on its own, and only those bits differ from the interpreter
    #[test]
    fn dead_pushes_skip_unread_sticky_bits() { random_programs_with(0x0BAD_5EED, true, true); }

    fn random_programs(seed: u32, branches: bool) { random_programs_with(seed, branches, false) }

    /// Which status bits FSAND / FSOR / FSEQ let a program see
    #[test]
    fn status_read_masks() {
        let pair = |lo: u32, hi: u32| { let mut c = vec![0u8; 8]; c[..4].copy_from_slice(&lo.to_le_bytes()); c[4..].copy_from_slice(&hi.to_le_bytes()); c };
        let fs = |op: u32, imm: u32| op << 25 | (imm >> 11 & 1) << 21 | 1 << 16 | imm & 0x7FF;
        assert_eq!(status_read_mask(&pair(fs(0x16, 2), 0x2FF)), 2);                  // FSAND 2 (Jak)
        assert_eq!(status_read_mask(&pair(fs(0x16, 0xFC0), 0x2FF)), 0xFC0);          // FSAND of sticky bits
        assert_eq!(status_read_mask(&pair(fs(0x17, 0xFFF), 0x2FF)), 0);              // FSOR all ones
        assert_eq!(status_read_mask(&pair(fs(0x17, 0x03F), 0x2FF)), 0xFC0);          // FSOR leaves sticky bits
        assert_eq!(status_read_mask(&pair(fs(0x14, 0), 0x2FF)), 0xFFF);              // FSEQ
        assert_eq!(status_read_mask(&pair(fs(0x15, 0xFC0), 0x2FF)), 0);              // FSSET writes only
        assert_eq!(status_read_mask(&pair(fs(0x16, 0xFC0), 0x8000_02FF)), 0);        // I bit: the lower word is a float
    }

    fn random_programs_with(seed: u32, branches: bool, sticky_free: bool) {
        let mut r = Rng(seed);
        let progs: usize = std::env::var("VU_JIT_PROGS").ok().and_then(|v| v.parse().ok()).unwrap_or(1500);
        // (programs whose dead pushes' sticky bits the JIT left out)
        let mut sticky_skipped = 0;
        for prog in 0..progs {
            let mut code = vec![0u8; 16 * 1024];
            let n = 8 + r.below(40) as usize;
            let mut after_branch = false;
            for k in 0..n + 2 {
                let (mut lo, mut hi) = (lower(&mut r), upper(&mut r));
                if k >= n { lo = 0x8000_033C; hi = 0x2FF; }
                if k == n { hi |= 1 << 30; }
                if k < n && !(sticky_free && k == 0) && r.below(12) == 0 { hi |= 1 << 31; lo = r.float(); }      // I bit
                else if branches && k + 1 < n && !after_branch && r.below(5) == 0 {
                    // B / IBEQ / IBNE / IBLTZ / IBGTZ / IBLEZ / IBGEZ to a later pair (0: the delay slot)
                    let op = [0x20u32, 0x28, 0x29, 0x2C, 0x2D, 0x2E, 0x2F][r.below(7) as usize];
                    let off = r.below((n - k - 1).min(8) as u32);
                    lo = op << 25 | r.below(16) << 16 | r.below(16) << 11 | off;
                }
                after_branch = hi & (1 << 31) == 0 && branches && k < n && (lo >> 25 == 0x20 || lo >> 25 >= 0x28 && lo >> 25 <= 0x2F);
                if sticky_free && k < n && hi & (1 << 31) == 0 {
                    // status readers see no sticky bit (FSAND masks them, FSOR sets them; no
                    // FSEQ); pair 0 always reads status, so micro memory has a reader
                    let op = lo >> 25;
                    let fs = op == 0x16 || op == 0x17 || op == 0x14 || k == 0;
                    if fs {
                        let mut imm = (lo >> 21 & 1) << 11 | lo & 0x7FF;
                        let op = if op == 0x17 { imm |= STICKY_PUSHED; 0x17 } else { imm &= !STICKY_PUSHED; 0x16 };
                        lo = op << 25 | (imm >> 11 & 1) << 21 | (lo & (15 << 16)) | imm & 0x7FF;
                    }
                }
                code[8 * k..8 * k + 4].copy_from_slice(&lo.to_le_bytes());
                code[8 * k + 4..8 * k + 8].copy_from_slice(&hi.to_le_bytes());
            }
            let mut v = Vu::new(true);
            for reg in 1..32 { for f in 0..4 { v.vf[reg][f] = r.float(); } }
            for f in 0..4 { v.acc[f] = r.float(); }
            for k in 1..16 { v.vi[k] = r.below(0x400) as u16; }
            v.q = r.float();
            v.i = r.float();
            let mut data: Vec<u8> = (0..16 * 1024).map(|_| r.next() as u8).collect();
            for q in 0..1024 { if r.below(2) == 0 { for f in 0..4 { let x = r.float().to_le_bytes(); data[16 * q + 4 * f..16 * q + 4 * f + 4].copy_from_slice(&x); } } }
            let (mut a, mut b) = (v.clone(), v);
            let (mut da, mut db) = (data.clone(), data);
            let (mut pa, mut pb) = (Vec::new(), Vec::new());
            a.start(0);
            let mut steps = 0;
            while a.running && steps < 500 { a.step(&code, &mut da, &mut pa); steps += 1; }
            let mut j = VuJit::new_sync();
            if sticky_free { j.flags_always = false; }
            assert!(j.get(&code, 0, true, 0).is_none());
            if sticky_free { assert_eq!(j.nf, if nosticky_on() { NF_STICKY } else { NF_ALL }, "program {prog}"); }
            b.start(0);
            b.jit_prepare();
            let mut guard = 0;
            while b.running && guard < 500 {
                match j.get(&code, b.pc, true, 0) {
                    Some(f) => { let mut ctx = Ctx::new(&mut b, &mut db, &mut pb); unsafe { call_block(f, &mut ctx) } }
                    None => { b.step(&code, &mut db, &mut pb); b.jit_prepare(); }
                }
                guard += 1;
            }
            assert!(j.runs > 0);
            // (translated code lands flags / Q / P only where they're read)
            a.jit_land();
            b.jit_land();
            if sticky_free {
                if a.status & STICKY_PUSHED != b.status & STICKY_PUSHED { sticky_skipped += 1; }
                a.status &= !STICKY_PUSHED;
                b.status &= !STICKY_PUSHED;
            }
            if !same(&a, &b) || da != db {
                for k in 0..n { let w = u64::from_le_bytes(code[8 * k..8 * k + 8].try_into().unwrap()); eprintln!("  {:08X} {:08X}", (w >> 32) as u32, w as u32); }
                for reg in 0..32 { if a.vf[reg] != b.vf[reg] { eprintln!("  vf{reg} {:08X?} / {:08X?}", a.vf[reg], b.vf[reg]); } }
                panic!("program {prog}: interpreter / JIT differ: vi {:X?}/{:X?} acc {:08X?}/{:08X?} mac {:X}/{:X} status {:X}/{:X} clip {:X}/{:X} cycle {}/{} pc {:X}/{:X} q {:X}/{:X} data same {}",
                    a.vi, b.vi, a.acc, b.acc, a.mac, b.mac, a.status, b.status, a.clip, b.clip, a.cycle, b.cycle, a.pc, b.pc, a.q, b.q, da == db);
            }
        }
        if sticky_free && nosticky_on() { assert!(sticky_skipped > progs / 20, "sticky bits skipped in {sticky_skipped} of {progs} programs"); }
    }
    /// VU0 micro mode reaches VU1's registers at qw 400h+ (Arc the Lad sets VU1 vf30 this
    /// way), in the interpreter and translated code alike
    #[test]
    fn vu0_reaches_vu1_registers() {
        let prog: [(u32, u32); 6] = [
            (1 << 25 | 0xF << 21 | 1 << 16 | 3 << 11 | 0x1E, 0x2FF),   // SQ.xyzw vf3, 1Eh(vi1)  → VU1 vf30
            (0xF << 21 | 2 << 16 | 1 << 11 | 0x05, 0x2FF),             // LQ.xyzw vf2, 05h(vi1)  ← VU1 vf5
            (4 << 25 | 8 << 21 | 2 << 16 | 1 << 11 | 0x23, 0x2FF),     // ILW.x vi2, 23h(vi1)    ← VU1 vi3
            (5 << 25 | 8 << 21 | 4 << 16 | 1 << 11 | 0x27, 0x2FF),     // ISW.x vi4, 27h(vi1)    → VU1 vi7
            (0x8000_033C, 0x2FF | 1 << 30),
            (0x8000_033C, 0x2FF),
        ];
        let mut code = vec![0u8; 4096];
        for (k, (lo, hi)) in prog.iter().enumerate() {
            code[8 * k..8 * k + 4].copy_from_slice(&lo.to_le_bytes());
            code[8 * k + 4..8 * k + 8].copy_from_slice(&hi.to_le_bytes());
        }
        let fresh = || {
            let mut one = Box::new(Vu::new(true));
            one.vf[5] = [5, 6, 7, 8];
            one.vi[3] = 0x123;
            let mut zero = Vu::new(false);
            zero.vi[1] = 0x400;
            zero.vi[4] = 0x77;
            zero.vf[3] = [0x3F80_0000, 2, 3, 4];
            (zero, one)
        };
        let check = |zero: &Vu, one: &Vu, what: &str| {
            assert_eq!(one.vf[30], [0x3F80_0000, 2, 3, 4], "{what}: VU1 vf30");
            assert_eq!(zero.vf[2], [5, 6, 7, 8], "{what}: VU0 vf2");
            assert_eq!(zero.vi[2], 0x123, "{what}: VU0 vi2");
            assert_eq!(one.vi[7], 0x77, "{what}: VU1 vi7");
        };
        // interpreter
        let (mut a, mut a1) = fresh();
        let (mut da, mut pa) = (vec![0u8; 4096], Vec::new());
        a.peer = crate::ps2::vu::Peer { vu: std::ptr::addr_of_mut!(*a1) as usize, mt: 0 };
        a.start(0);
        let mut steps = 0;
        while a.running && steps < 50 { a.step(&code, &mut da, &mut pa); steps += 1; }
        a.peer = Default::default();
        check(&a, &a1, "interpreter");
        assert!(da.iter().all(|&b| b == 0), "interpreter: VU0 memory untouched");
        // translated
        let (mut b, mut b1) = fresh();
        let (mut db, mut pb) = (vec![0u8; 4096], Vec::new());
        b.peer = crate::ps2::vu::Peer { vu: std::ptr::addr_of_mut!(*b1) as usize, mt: 0 };
        let mut j = VuJit::new_sync();
        assert!(j.get(&code, 0, true, 0).is_none());
        b.start(0);
        b.jit_prepare();
        let mut guard = 0;
        while b.running && guard < 50 {
            match j.get(&code, b.pc, true, 0) {
                Some(f) => { let mut ctx = Ctx::new(&mut b, &mut db, &mut pb); unsafe { call_block(f, &mut ctx) } }
                None => { b.step(&code, &mut db, &mut pb); b.jit_prepare(); }
            }
            guard += 1;
        }
        assert!(j.runs > 0);
        b.jit_land();
        b.peer = Default::default();
        check(&b, &b1, "JIT");
        assert!(db.iter().all(|&x| x == 0), "JIT: VU0 memory untouched");
    }

    /// MAXi vf0, I keeps a denormal I's bits (Iron Man builds GIF tags with LOI 1 / 6 / Eh
    /// and MAXi), in the interpreter and translated code alike
    #[test]
    fn max_keeps_denormal_bits() {
        let maxi = |dest: u32, fd: u32| dest << 21 | 0 << 11 | fd << 6 | 0x1D;    // MAXi.dest vfd, vf0, I
        let loi = 0x8000_033Cu32;                                            // (lower: NOP; I bit on upper)
        let prog: [(u32, u32); 7] = [
            (6, 1 << 31 | 0x2FF),                                            // LOI 6
            (1, 1 << 31 | maxi(0x2, 30)),                                    // MAXi.z vf30 = 6; LOI 1
            (0x8000_0000, 1 << 31 | maxi(0x8, 31)),                          // MAXi.x vf31 = 1; LOI -0 + 0 (8000_0000)
            (loi, maxi(0x4, 31)),                                            // MAXi.y vf31 = max(0, -0) = vf0.y (0)
            (loi, 0x2FF | 1 << 30),
            (loi, 0x2FF), (loi, 0x2FF),
        ];
        let mut code = vec![0u8; 16 * 1024];
        for (k, (lo, hi)) in prog.iter().enumerate() {
            code[8 * k..8 * k + 4].copy_from_slice(&lo.to_le_bytes());
            code[8 * k + 4..8 * k + 8].copy_from_slice(&hi.to_le_bytes());
        }
        let check = |v: &Vu, what: &str| {
            assert_eq!(v.vf[30][2], 6, "{what}: MAXi.z vf30 = I (6)");
            assert_eq!(v.vf[31][0], 1, "{what}: MAXi.x vf31 = I (1)");
            assert_eq!(v.vf[31][1], 0, "{what}: max(+0, -0) keeps vf0's +0");
        };
        let (mut a, mut da, mut pa) = (Vu::new(true), vec![0u8; 16 * 1024], Vec::new());
        a.start(0);
        let mut n = 0;
        while a.running && n < 50 { a.step(&code, &mut da, &mut pa); n += 1; }
        a.jit_land();
        check(&a, "interpreter");
        let (mut b, mut db, mut pb) = (Vu::new(true), vec![0u8; 16 * 1024], Vec::new());
        let mut j = VuJit::new_sync();
        assert!(j.get(&code, 0, true, 0).is_none());
        b.start(0);
        b.jit_prepare();
        let mut guard = 0;
        while b.running && guard < 50 {
            match j.get(&code, b.pc, true, 0) {
                Some(f) => { let mut ctx = Ctx::new(&mut b, &mut db, &mut pb); unsafe { call_block(f, &mut ctx) } }
                None => { b.step(&code, &mut db, &mut pb); b.jit_prepare(); }
            }
            guard += 1;
        }
        assert!(j.runs > 0);
        b.jit_land();
        check(&b, "JIT");
    }

    /// Baldur's Gate's clear loop: IADDIU vi3, vi2, 251; SQI x3; IBNE vi3, vi2; SQI (delay
    /// slot). Interpreter and translated code end it at the same vi2
    #[test]
    fn sqi_loop_ends_alike() {
        let nop = 0x8000_033Cu32;
        let sqi = |fs: u32| 0x40 << 25 | 0xF << 21 | 2 << 16 | fs << 11 | (0x35 >> 2) << 6 | 0x3C | (0x35 & 3);
        let ibne = |off: i32| 0x29 << 25 | 3 << 16 | 2 << 11 | (off as u32 & 0x7FF);
        let prog: Vec<(u32, u32)> = vec![
            (0x08 << 25 | 2 << 16 | 0 << 11, 0x2FF),                 // IADDIU vi2, vi0, 0
            (0x08 << 25 | 3 << 16 | 2 << 11 | 251, 0x2FF),          // IADDIU vi3, vi2, 251
            (sqi(1), 0x2FF), (sqi(2), 0x2FF), (sqi(3), 0x2FF),      // 2..4
            (ibne(-4), 0x2FF),                                      // 5: IBNE vi3, vi2, 2
            (sqi(4), 0x2FF),                                        // delay slot
            (nop, 0x2FF | 1 << 30), (nop, 0x2FF),
        ];
        let mut code = vec![0u8; 16 * 1024];
        for (k, (lo, hi)) in prog.iter().enumerate() {
            code[8 * k..8 * k + 4].copy_from_slice(&lo.to_le_bytes());
            code[8 * k + 4..8 * k + 8].copy_from_slice(&hi.to_le_bytes());
        }
        let (mut a, mut da, mut pa) = (Vu::new(true), vec![0u8; 16 * 1024], Vec::new());
        a.start(0);
        let mut n = 0;
        while a.running && n < 5_000 {
            a.step(&code, &mut da, &mut pa); n += 1;
        }
        let (mut b, mut db, mut pb) = (Vu::new(true), vec![0u8; 16 * 1024], Vec::new());
        let mut j = VuJit::new_sync();
        assert!(j.get(&code, 0, true, 0).is_none());
        b.start(0);
        b.jit_prepare();
        let mut guard = 0;
        while b.running && guard < 5_000 {
            match j.get(&code, b.pc, true, 0) {
                Some(f) => { let mut ctx = Ctx::new(&mut b, &mut db, &mut pb); unsafe { call_block(f, &mut ctx) } }
                None => { b.step(&code, &mut db, &mut pb); b.jit_prepare(); }
            }
            guard += 1;
        }
        assert!(!a.running && !b.running, "the loop ran away (interpreter vi2 {:X}, JIT vi2 {:X})", a.vi[2], b.vi[2]);
        assert_eq!(a.vi[2], b.vi[2], "interpreter / JIT end the loop at different vi2");
        // the last check reads vi2 from before the four SQIs back (FB) at vi2 = FF; the
        // delay slot's SQI makes it 100
        assert_eq!(a.vi[2], 0x100);
    }

}
