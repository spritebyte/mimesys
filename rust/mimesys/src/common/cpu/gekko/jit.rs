//! Gekko recompiler (JIT): straight runs of PowerPC code turned into host code with
//! Cranelift, one function per block.
//!
//! - A block starts at a PC whose code is in RAM and runs to a branch (included), an
//!   instruction that may change how later code runs (mtmsr, mtspr other than LR / CTR,
//!   rfi, sc, mtsr, tlbie, isync, icbi: included, then the block ends), the end of a 4 KB
//!   page, or `MAX_INSNS`. An unconditional b / bl to RAM is followed: the block goes on at
//!   its target (bl sets LR). A block returns the cycles it ran (Dolphin's counts, as the
//!   interpreter's `cycles_of`), leaves the next PC in the CPU and the PC of the
//!   instruction it left at in `Ctx::from`. `Jit::run` goes on to the next block while the
//!   code goes forward, and returns at a backward branch (for the run loop's idle-loop
//!   check), an exception, or the stop time; interrupts are taken between blocks.
//! - Links: an optimised block jumps straight to the next one (a tail call) when that one is
//!   optimised too (`Jit::links`, looked up by the next PC), short of the stop time. A
//!   helper that left the run loop something to do (an interrupt line up, code written
//!   over) sets the stop time to 0 (`attend`). Not linked: exits after an instruction that
//!   changes how code runs, and a branch back that closes an idle loop.
//! - The guest registers stay in the CPU's memory: each read is a load and each write a
//!   store (every instruction reads what it needs before it writes, so a fault leaves
//!   them as before it). Exits and calls into the interpreter need nothing stored.
//! - Inline: integer arithmetic, logic, rotates, shifts, compares and divides (not the OE
//!   forms), CR logic, mfcr / mtcrf / mcrf, LR / CTR moves, the branches, and the integer
//!   loads and stores (byte-reversed and update forms too); in optimised blocks also
//!   floating point and paired singles (`fp.rs`). Everything else (string / multiple,
//!   SPRs, traps, ...) is a call into the interpreter from inside the block (`h_exec`);
//!   when it takes an exception or branches, the block leaves.
//! - Two tiers: a block is interpreted its first `HOT` runs, then translated quickly
//!   (Cranelift without optimisation, its single-pass register allocator, FP by the
//!   interpreter), and after `OPT_RUNS` more translated again with optimisation and the
//!   FP inline.
//! - Memory: with data translation off, or on with the data BATs mapping 80000000 onto
//!   RAM as every GameCube game sets them, accesses inside the 24 MB of RAM go to it
//!   directly; anything else (hardware registers, other mappings, the page table) through
//!   the interpreter's own access functions, which also raise the DSI. After a faulting
//!   access the block leaves with the PC at the instruction; the run loop takes the
//!   exception, as `step` does.
//! - Helpers bring the bus clock to the cycle the instruction starts at (the interpreter
//!   sets it once per instruction).
//! - Self-modifying code: the bus marks the 32-byte RAM lines (`CODE_SHIFT`) code was
//!   translated from. CPU writes to a marked line (direct stores check the mark and take
//!   the helper), DMA into one, and icbi on one make the bus report it, and the blocks
//!   whose bytes overlap it are dropped before the next block runs.
//! - A change to address translation (BATs, segment registers, SDR1, tlbie:
//!   `Gekko::mmu_gen`) or to the bus's memory (a state load) flushes everything. Blocks are
//!   keyed by PC, MSR.IR / DR / FP / FE0 / FE1 and HID2.PSE / LSQE.

use super::mmu::{Access, BAT_MAPPED, BAT_RESULT_MASK, BAT_SHIFT};
use super::{cycles_of, rotation_mask, Gekko, GekkoBus, Inst, EXC_DECREMENTER, EXC_EXTERNAL, HID2_LSQE, HID2_PSE, MSR_DR, MSR_FE0, MSR_FE1, MSR_FP, MSR_IR, MSR_EE, MSR_PR, MSR_RI, SPR_DAR, SPR_DSISR, SPR_SRR0, SPR_SRR1, SPR_CTR, SPR_HID2, SPR_LR};
use cranelift_codegen::ir::{self, condcodes::IntCC, types, AbiParam, InstBuilder, MemFlagsData, Value};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module};
use std::collections::HashMap;

/// RAM lines are marked in units of 1 << CODE_SHIFT bytes
pub const CODE_SHIFT: u32 = 5;
/// The bits of a line's mark. CODE: translated code came from it. BUSY_WRITE / BUSY_READ: a
/// device is still writing / reading it behind the CPU's back (GameCube drawing in the
/// background); a load goes through the bus on BUSY_WRITE, a store on any mark. The bus also
/// marks the line before, so an access is covered by the mark of the line it starts in.
pub const CODE: u8 = 1;
pub const BUSY_WRITE: u8 = 2;
pub const BUSY_READ: u8 = 4;
/// The RAM the blocks may touch directly (a GameCube's 24 MB)
pub const RAM_SIZE: u32 = 0x0180_0000;

/// What the bus lets translated code touch directly.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct JitMem {
    /// RAM, physical address 0 (at least `RAM_SIZE` bytes)
    pub ram: *mut u8,
    /// one byte per RAM line (`CODE_SHIFT`): its marks (`CODE`, `BUSY_WRITE`, `BUSY_READ`)
    pub code: *const u8,
}

/// A bus the JIT can run on.
pub trait GekkoJitBus: GekkoBus {
    /// None: no direct memory (the JIT stays off)
    fn jit_mem(&mut self) -> Option<JitMem>;
    /// The bus clock: the CPU cycle the next access happens at
    fn set_now(&mut self, now: u64);
    /// Code was translated from RAM line `line`: report writes to it
    fn jit_code(&mut self, line: u32);
    /// No translated code left from the line
    fn jit_uncode(&mut self, line: u32);
    /// The marked lines written since the last call (appended to `out`)
    fn jit_dirty(&mut self, out: &mut Vec<u32>);
    /// Whether `jit_dirty` has anything
    fn jit_any_dirty(&self) -> bool;
    /// Is the short loop from `to` to the branch at `from` one the run loop must see each
    /// time round (an idle loop, whose wait it skips)?
    fn jit_idle(&mut self, _to: u32, _from: u32) -> bool { true }
}

/// What a block function gets.
#[repr(C)]
struct Ctx {
    cpu: *mut Gekko,
    bus: *mut u8,
    /// the CPU's cycle count when the block started
    base: u64,
    /// lines icbi named (physical addresses), for the run loop to drop
    icbi: *mut Vec<u32>,
    /// set at every exit: the PC of the instruction the block left at (the branch, for
    /// the run loop's idle check)
    from: u32,
    /// a 64-bit load's value, from its helper
    tmp: u64,
    /// blocks go on to the next one before this cycle (0: always back to the run loop)
    stop: u64,
    /// an interrupt was waiting for MSR.EE when the blocks were entered (one that comes
    /// later stops the links: `attend`)
    pending: u32,
}

/// Where an optimised block's code is, by its key (1: empty)
#[repr(C)]
#[derive(Clone, Copy)]
struct Link { key: u64, code: usize }

/// A translated block: `extern "C" fn(*mut Ctx) -> u32` (cycles run).
/// (An optimised block has Cranelift's tail-call convention instead, and is only entered
/// through `Jit::enter` or from another.)
type BlockFn = unsafe extern "C" fn(*mut Ctx) -> u32;
type EnterFn = unsafe extern "C" fn(*mut Ctx, usize) -> u32;

/// Loops this short (bytes from the start to the branch back) may be idle loops
const IDLE_SPAN: u32 = 20;

/// Longest block.
const MAX_INSNS: usize = 64;
/// Blocks before everything is thrown away (Cranelift's JIT can't free single functions).
const MAX_BLOCKS: usize = 1 << 16;
/// Runs (interpreted) before a block is worth translating.
const HOT: u8 = 8;
/// Runs of a quickly translated block before it's translated again with optimisation
/// (Cranelift's "speed" level and its backtracking register allocator: about a quarter
/// less work when running, about twice the translation time).
const OPT_RUNS: u32 = 4096;
/// Entries in the lookup cache.
const CACHE: usize = 1 << 16;
/// Exceptions the run loop takes after a block (as `step` after an instruction).
const SYNC: u32 = !(EXC_EXTERNAL | EXC_DECREMENTER);

#[derive(Clone, Copy)]
struct Block {
    /// None: nothing translated here (not RAM): the interpreter runs it
    f: Option<BlockFn>,
    /// the PC of its last instruction
    end: u32,
    /// runs (from the lookup cache) while quickly translated, and whether it was translated
    /// again with optimisation (after `OPT_RUNS`)
    runs: u32,
    opt: bool,
    /// its code has the tail-call convention
    tail: bool,
}

impl Block {
    const NONE: Block = Block { f: None, end: 0, runs: 0, opt: false, tail: false };
    /// not translated yet: interpret it (end 1: no instruction is at an odd address)
    const WARM: Block = Block { f: None, end: 1, runs: 0, opt: false, tail: false };
}

pub struct Jit {
    module: Option<JITModule>,
    /// the module for the optimised translations
    module_opt: Option<JITModule>,
    /// direct-mapped front for `blocks`, by (pc >> 2) & (CACHE - 1); key 1 is empty
    cache: Vec<(u64, Block)>,
    /// the optimised blocks run lately, by the same index, for the links between them (its
    /// address is in the code: never resized)
    links: Vec<Link>,
    /// into an optimised block
    enter: Option<EnterFn>,
    blocks: HashMap<u64, Block>,
    heat: HashMap<u64, u8>,
    /// runs before translating (HOT; 1 translates at once)
    pub hot: u8,
    /// runs before translating again with optimisation (OPT_RUNS)
    pub opt_runs: u32,
    /// `run` goes on from block to block while the code goes forward
    pub chain: bool,
    /// RAM line -> the blocks translated from it
    pages: HashMap<u32, Vec<u64>>,
    /// block -> the RAM its code came from (first byte, byte after the last; one range for
    /// each straight run: a block follows b / bl)
    ranges: HashMap<u64, Vec<(u32, u32)>>,
    mem: Option<JitMem>,
    mmu_gen: u32,
    fctx: FunctionBuilderContext,
    names: u64,
    dirty: Vec<u32>,
    icbi: Vec<u32>,
    /// debug: blocks translated, instructions in them, flushes, dropped blocks
    pub compiled: u64,
    pub compiled_insns: u64,
    /// blocks translated again with optimisation
    pub optimized: u64,
    /// FP / paired-single instructions translated inline
    pub fp_inline: u64,
    pub flushes: u64,
    pub evicted: u64,
    /// time spent translating, in microseconds
    pub compile_us: u64,
    /// blocks run, and instructions handed to the interpreter from inside blocks (counted
    /// at translation, per run)
    pub runs: u64,
    /// those of quickly translated blocks, and instructions the run loop interpreted
    pub quick_runs: u64,
    pub interpreted: u64,
    pub exits: HashMap<u32, u32>,
}

// The raw pointers are the bus's own memory, and translated code only runs on the thread
// that runs the CPU.
unsafe impl Send for JitMem {}
unsafe impl Send for Jit {}

impl Default for Jit {
    fn default() -> Self { Self::new() }
}

// ---- helpers the blocks call ----

#[inline(always)]
unsafe fn parts<'a, B: GekkoJitBus>(c: *mut Ctx, cyc: u32) -> (&'a mut Gekko, &'a mut B) {
    unsafe {
        let c = &mut *c;
        let bus = &mut *(c.bus as *mut B);
        bus.set_now(c.base + cyc as u64);
        (&mut *c.cpu, bus)
    }
}

/// After an access that may have reached a device: with an interrupt line up or code written
/// over, the block goes back to the run loop when it's done.
#[inline(always)]
unsafe fn attend<B: GekkoJitBus>(c: *mut Ctx, bus: &B) {
    if bus.external_interrupt() || bus.jit_any_dirty() { unsafe { (*c).stop = 0; } }
}

/// A load through the interpreter's access functions: the value (zero-extended), with bit
/// 32 set when it faulted (a DSI pending; the PC is the instruction's).
unsafe extern "C" fn h_read<B: GekkoJitBus, const N: u32>(c: *mut Ctx, ea: u32, pc: u32, cyc: u32) -> u64 {
    unsafe {
        let (cpu, bus) = parts::<B>(c, cyc);
        cpu.pc = pc;
        cpu.npc = pc.wrapping_add(4);
        let v = match N { 1 => cpu.read_u8(bus, ea) as u32, 2 => cpu.read_u16(bus, ea) as u32, _ => cpu.read_u32(bus, ea) };
        attend(c, bus);
        v as u64 | ((cpu.exceptions & SYNC != 0) as u64) << 32
    }
}

/// A store through the interpreter's access functions: 1 when it faulted.
unsafe extern "C" fn h_write<B: GekkoJitBus, const N: u32>(c: *mut Ctx, ea: u32, v: u32, pc: u32, cyc: u32) -> u32 {
    unsafe {
        let (cpu, bus) = parts::<B>(c, cyc);
        cpu.pc = pc;
        cpu.npc = pc.wrapping_add(4);
        match N { 1 => cpu.write_u8(bus, ea, v as u8), 2 => cpu.write_u16(bus, ea, v as u16), _ => cpu.write_u32(bus, ea, v) }
        attend(c, bus);
        (cpu.exceptions & SYNC != 0) as u32
    }
}

/// An instruction by the interpreter, on the stored registers: 1 when the block must leave
/// (an exception taken or a branch: the CPU's PC is where to).
unsafe extern "C" fn h_exec<B: GekkoJitBus>(c: *mut Ctx, pc: u32, inst: u32, cyc: u32) -> u32 {
    unsafe {
        let base = (*c).base;
        let (cpu, bus) = parts::<B>(c, cyc);
        cpu.pc = pc;
        // (mftb, mtdec and the rest see the time this instruction starts at)
        cpu.cycles = base + cyc as u64;
        let leave = cpu.exec_one(bus, inst);
        cpu.cycles = base;
        attend(c, bus);
        leave as u32
    }
}

/// A 64-bit load through the interpreter's access functions: the value goes to `Ctx::tmp`;
/// 1 when it faulted.
unsafe extern "C" fn h_read64<B: GekkoJitBus>(c: *mut Ctx, ea: u32, pc: u32, cyc: u32) -> u32 {
    unsafe {
        let (cpu, bus) = parts::<B>(c, cyc);
        cpu.pc = pc;
        cpu.npc = pc.wrapping_add(4);
        (*c).tmp = cpu.read_u64(bus, ea);
        attend(c, bus);
        (cpu.exceptions & SYNC != 0) as u32
    }
}

/// A 64-bit store through the interpreter's access functions: 1 when it faulted.
unsafe extern "C" fn h_write64<B: GekkoJitBus>(c: *mut Ctx, ea: u32, v: u64, pc: u32, cyc: u32) -> u32 {
    unsafe {
        let (cpu, bus) = parts::<B>(c, cyc);
        cpu.pc = pc;
        cpu.npc = pc.wrapping_add(4);
        cpu.write_u64(bus, ea, v);
        attend(c, bus);
        (cpu.exceptions & SYNC != 0) as u32
    }
}

/// A quantised load / store (psq_*) at `ea`, by the interpreter (without the update of rA):
/// 1 when it faulted.
unsafe extern "C" fn h_psq<B: GekkoJitBus>(c: *mut Ctx, pc: u32, inst: u32, ea: u32, cyc: u32) -> u32 {
    unsafe {
        let (cpu, bus) = parts::<B>(c, cyc);
        cpu.pc = pc;
        cpu.npc = pc.wrapping_add(4);
        cpu.psq_at(bus, Inst(inst), ea);
        attend(c, bus);
        (cpu.exceptions & SYNC != 0) as u32
    }
}

/// An FP access at an unaligned `ea`: the alignment exception (pending; the PC is the
/// instruction's). Returns 1.
unsafe extern "C" fn h_align<B: GekkoJitBus>(c: *mut Ctx, pc: u32, inst: u32, ea: u32, cyc: u32) -> u32 {
    unsafe {
        let (cpu, _) = parts::<B>(c, cyc);
        cpu.pc = pc;
        cpu.npc = pc.wrapping_add(4);
        cpu.last_inst = inst;
        cpu.alignment_exception(ea);
        1
    }
}

/// icbi: the line goes to the run loop's list (as a physical address).
unsafe extern "C" fn h_icbi<B: GekkoJitBus>(c: *mut Ctx, ea: u32, cyc: u32) -> u32 {
    unsafe {
        let icbi = (*c).icbi;
        let (cpu, bus) = parts::<B>(c, cyc);
        let pa = if cpu.msr & MSR_DR != 0 { cpu.translate(bus, ea, Access::Read) } else { Some(ea) };
        if let Some(pa) = pa { (*icbi).push(pa); }
        0
    }
}

// ---- what each instruction is to the translator ----

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// translated inline
    Inline,
    /// a branch, inline: the block ends with it
    Branch,
    /// the interpreter's, and the block goes on
    Call,
    /// the interpreter's, and the block ends after it
    CallEnd,
    /// isync: nothing, the block ends
    Isync,
    /// icbi: the line is dropped, the block ends
    Icbi,
    /// floating point / paired singles, inline (`fp.rs`): fast paths, with the interpreter
    /// for the rare cases (it touches no GPR there, so nothing is stored for it)
    Fp,
    /// b / bl followed: the block goes on at its target
    Follow,
    /// mtmsr, inline when it only turns interrupts on or off: the block ends, and links on
    Msr,
}

/// What a block may do inline with the floating-point unit, from the MSR and HID2 it was
/// translated under (they're in its key)
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Mode {
    /// MSR.FP on and FP exceptions off (FE0 = FE1 = 0)
    fp: bool,
    /// paired singles (HID2.PSE)
    ps: bool,
    /// and the quantised loads / stores (HID2.LSQE)
    psq: bool,
    /// supervisor mode (MSR.PR off), which system registers need
    sup: bool,
}

impl Mode {
    fn of(cpu: &Gekko) -> Mode {
        let fp = cpu.msr & MSR_FP != 0 && cpu.msr & (MSR_FE0 | MSR_FE1) == 0;
        let h = cpu.spr[SPR_HID2];
        Mode { fp, ps: fp && h & HID2_PSE != 0, psq: fp && h & HID2_PSE != 0 && h & HID2_LSQE != 0, sup: cpu.msr & MSR_PR == 0 }
    }
}

/// A block's key: its PC, and what of MSR / HID2 its translation depends on
fn key_of(cpu: &Gekko) -> u64 {
    let m = cpu.msr & (MSR_IR | MSR_DR | MSR_FP | MSR_FE0 | MSR_FE1 | MSR_PR);
    let h = cpu.spr[SPR_HID2] & (HID2_PSE | HID2_LSQE);
    cpu.pc as u64 | (m as u64) << 32 | ((h >> 29) as u64) << 48
}

/// The floating-point instructions `fp.rs` translates
fn fp_kind(i: Inst, m: Mode) -> bool {
    if !m.fp { return false; }
    match i.opcd() {
        48..=55 | 59 | 63 => true,
        56 | 57 | 60 | 61 => m.psq,
        4 => m.ps && i.subop10() != 1014,
        31 => matches!(i.subop10(), 535 | 567 | 599 | 631 | 663 | 695 | 727 | 759 | 983),
        _ => false,
    }
}

fn spr_of(i: Inst) -> usize {
    let f = i.0 >> 11 & 0x3FF;
    ((f & 31) << 5 | f >> 5) as usize
}

/// System registers that only hold a value: SRR0 / 1, SPRG0-3, DSISR, DAR, the GQRs
fn plain_spr(n: usize) -> bool { matches!(n, SPR_SRR0 | SPR_SRR1 | 272..=275 | SPR_DSISR | SPR_DAR | 912..=919) }

/// Quantised loads / stores: made for the GQR's value at translation
fn is_psq(i: Inst) -> bool { matches!(i.opcd(), 56 | 57 | 60 | 61) || i.opcd() == 4 && matches!(i.subop10() & 0x3F, 6 | 7 | 38 | 39) }

fn kind(i: Inst, m: Mode) -> Kind {
    if fp_kind(i, m) {
        let ok = match i.opcd() {
            59 => matches!(i.subop5(), 18 | 20 | 21 | 24 | 25 | 28..=31),
            63 => matches!(i.subop10(), 0 | 32 | 12 | 14 | 15 | 40 | 72 | 136 | 264 | 38 | 64 | 70 | 134 | 583 | 711)
                || matches!(i.subop5(), 18 | 20 | 21 | 23 | 25 | 26 | 28..=31),
            4 => {
                let x = i.subop10();
                matches!(x, 0 | 32 | 64 | 96 | 40 | 72 | 136 | 264 | 528 | 560 | 592 | 624) || matches!(x & 0x3F, 6 | 7 | 38 | 39)
                    || matches!(x & 31, 10..=15 | 18 | 20 | 21 | 23 | 24 | 25 | 26 | 28..=31)
            }
            _ => true,
        };
        // (the illegal ones are the interpreter's)
        return if ok { Kind::Fp } else { Kind::Call };
    }
    match i.opcd() {
        7 | 8 | 10..=15 | 20 | 21 | 23..=29 | 32..=45 => Kind::Inline,
        16 | 18 => Kind::Branch,
        17 => Kind::CallEnd,
        19 => match i.subop10() {
            0 | 33 | 129 | 193 | 225 | 257 | 289 | 417 | 449 => Kind::Inline,
            16 | 528 => Kind::Branch,
            150 => Kind::Isync,
            _ => Kind::CallEnd, // rfi, and illegal ones
        },
        31 => match i.subop10() {
            0 | 8 | 10 | 11 | 19 | 24 | 26 | 28 | 32 | 40 | 60 | 75 | 104 | 124 | 136 | 138 | 144 | 200 | 202 | 232 | 234 | 235
            | 266 | 284 | 316 | 412 | 444 | 476 | 536 | 792 | 824 | 922 | 954 | 459 | 491 => Kind::Inline,
            // loads / stores (integer, byte-reversed)
            23 | 55 | 87 | 119 | 279 | 311 | 343 | 375 | 151 | 183 | 215 | 247 | 407 | 439 | 534 | 662 | 790 | 918 => Kind::Inline,
            // sync, eieio, dcbst, dcbf, dcbtst, dcbt
            598 | 854 | 54 | 86 | 246 | 278 => Kind::Inline,
            339 => if matches!(spr_of(i), SPR_LR | SPR_CTR) || m.sup && plain_spr(spr_of(i)) { Kind::Inline } else { Kind::Call },
            83 if m.sup => Kind::Inline,
            146 if m.sup => Kind::Msr,
            467 => if matches!(spr_of(i), SPR_LR | SPR_CTR) || m.sup && plain_spr(spr_of(i)) { Kind::Inline } else { Kind::CallEnd },
            982 => Kind::Icbi,
            // mtmsr, mtsr, mtsrin, tlbie
            146 | 210 | 242 | 306 => Kind::CallEnd,
            _ => Kind::Call,
        },
        _ => Kind::Call,
    }
}


// ---- variables ----

const V_CR: usize = 32;
const V_CA: usize = 33;
const V_SOOV: usize = 34;
const V_LR: usize = 35;
const V_CTR: usize = 36;
const NV: usize = 37;

fn off(i: usize) -> i32 {
    (match i {
        0..=31 => std::mem::offset_of!(Gekko, gpr) + 4 * i,
        V_CR => std::mem::offset_of!(Gekko, cr),
        V_CA => std::mem::offset_of!(Gekko, xer_ca),
        V_SOOV => std::mem::offset_of!(Gekko, xer_so_ov),
        V_LR => std::mem::offset_of!(Gekko, spr) + 4 * SPR_LR,
        _ => std::mem::offset_of!(Gekko, spr) + 4 * SPR_CTR,
    }) as i32
}
fn off_spr(n: usize) -> i32 { (std::mem::offset_of!(Gekko, spr) + 4 * n) as i32 }
fn off_msr() -> i32 { std::mem::offset_of!(Gekko, msr) as i32 }
fn off_pc() -> i32 { std::mem::offset_of!(Gekko, pc) as i32 }

const H_R8: usize = 0;
const H_R16: usize = 1;
const H_R32: usize = 2;
const H_W8: usize = 3;
const H_W16: usize = 4;
const H_W32: usize = 5;
const H_EXEC: usize = 6;
const H_ICBI: usize = 7;
const H_R64: usize = 8;
const H_W64: usize = 9;
const H_PSQ: usize = 10;
const H_ALIGN: usize = 11;
const NH: usize = 12;

impl Jit {
    pub fn new() -> Self {
        Self {
            module: None, module_opt: None, optimized: 0, fp_inline: 0, cache: vec![(1, Block::NONE); CACHE], links: vec![Link { key: 1, code: 0 }; CACHE], enter: None, blocks: HashMap::new(), heat: HashMap::new(), hot: HOT, opt_runs: OPT_RUNS, chain: true,
            pages: HashMap::new(), ranges: HashMap::new(), mem: None, mmu_gen: 0, fctx: FunctionBuilderContext::new(), names: 0, dirty: Vec::new(),
            icbi: Vec::new(), compiled: 0, compiled_insns: 0, flushes: 0, evicted: 0, compile_us: 0, runs: 0, quick_runs: 0, interpreted: 0, exits: HashMap::new(),
        }
    }

    /// Forget every block (the memory layout or translation changed, or a state was loaded).
    pub fn flush(&mut self) {
        self.cache.fill((1, Block::NONE));
        self.links.fill(Link { key: 1, code: 0 });
        self.enter = None;
        self.blocks.clear();
        self.heat.clear();
        self.pages.clear();
        self.ranges.clear();
        if let Some(m) = self.module.take() { unsafe { m.free_memory(); } }
        if let Some(m) = self.module_opt.take() { unsafe { m.free_memory(); } }
        self.mem = None;
        self.flushes += 1;
    }

    /// Forget every block, and unmark their lines on the bus.
    fn flush_on<B: GekkoJitBus>(&mut self, bus: &mut B) {
        for &l in self.pages.keys() { bus.jit_uncode(l); }
        self.flush();
    }

    pub fn len(&self) -> usize { self.blocks.len() }

    /// Run a block (or, where there's none yet, interpret to the next branch) from the CPU's
    /// PC, or take a pending interrupt. Returns the PC of the last instruction run (the
    /// branch, for the run loop's idle check). `stop`: the cycle the interpreted run stops at.
    pub fn run<B: GekkoJitBus>(&mut self, cpu: &mut Gekko, bus: &mut B, stop: u64) -> u32 {
        loop {
            bus.set_now(cpu.cycles);
            if cpu.poll_interrupts(bus) { return cpu.pc; }
            if bus.jit_any_dirty() || !self.icbi.is_empty() { self.evict(bus); }
            if cpu.mmu_gen != self.mmu_gen {
                self.flush_on(bus);
                self.mmu_gen = cpu.mmu_gen;
            }
            let pc = cpu.pc;
            let key = key_of(cpu);
            let slot = (pc >> 2) as usize & (CACHE - 1);
            let c = self.cache[slot];
            let mut b = if c.0 == key { c.1 } else { self.block_slow(cpu, bus, key) };
            if b.f.is_some() && !b.opt {
                let e = &mut self.cache[slot].1;
                e.runs += 1;
                if e.runs >= self.opt_runs { b = self.optimize(cpu, bus, key, slot); }
            }
            if let Some(f) = b.f {
                // (between linked blocks nothing polls the decrementer either)
                let until = if self.chain { stop.min(cpu.dec_fire.unwrap_or(u64::MAX)) } else { 0 };
                let pending = cpu.exceptions & (EXC_EXTERNAL | EXC_DECREMENTER);
                let mut ctx = Ctx { cpu, bus: bus as *mut B as *mut u8, base: cpu.cycles, icbi: &mut self.icbi, from: b.end, tmp: 0, stop: until,
                    pending };
                let n = if b.opt && let Some(enter) = self.enter.filter(|_| b.tail) {
                    if self.links[slot].key != key { self.links[slot] = Link { key, code: f as usize }; }
                    unsafe { enter(&mut ctx, f as usize) }
                } else {
                    self.quick_runs += 1;
                    unsafe { f(&mut ctx) }
                };
                cpu.cycles = ctx.base + n as u64;
                self.runs += 1;
                // (a sample of where linked blocks stop short, for the log)
                if self.runs & 63 == 0 && b.opt && cpu.cycles < stop { *self.exits.entry(ctx.from).or_insert(0) += 1; }
                if cpu.exceptions & SYNC != 0 { cpu.check_exceptions(); return ctx.from; }
                // on to the next block, unless it's a backward branch (the caller's idle-loop
                // check) or time's up
                if !self.chain || cpu.cycles >= stop || cpu.pc <= ctx.from { return ctx.from; }
                continue;
            }
            // the interpreter, to the next branch
            loop {
                let at = cpu.pc;
                bus.set_now(cpu.cycles);
                cpu.step(bus);
                self.interpreted += 1;
                if cpu.pc != at.wrapping_add(4) || cpu.cycles >= stop { return at; }
            }
        }
    }

    /// One block a run (the tests compare one block at a time)
    #[cfg(test)]
    pub fn single() -> Self { let mut j = Self::new(); j.chain = false; j }

    #[inline(never)]
    fn block_slow<B: GekkoJitBus>(&mut self, cpu: &mut Gekko, bus: &mut B, key: u64) -> Block {
        let pc = key as u32;
        let slot = (pc >> 2) as usize & (CACHE - 1);
        if let Some(b) = self.blocks.get(&key).copied() {
            self.cache[slot] = (key, b);
            return b;
        }
        let Some(mem) = bus.jit_mem() else { return Block::NONE };
        if self.mem != Some(mem) {
            if self.mem.is_some() { self.flush_on(bus); }
            self.mem = Some(mem);
        }
        let h = self.heat.entry(key).or_insert(0);
        *h = h.saturating_add(1);
        if *h < self.hot { return Block::WARM; }
        self.heat.remove(&key);
        if self.blocks.len() >= MAX_BLOCKS { self.flush_on(bus); self.mem = Some(mem); }
        let b = self.translate(cpu, bus, pc, key, mem, false);
        self.blocks.insert(key, b);
        self.cache[slot] = (key, b);
        b
    }

    /// A hot block, translated again with optimisation
    #[inline(never)]
    fn optimize<B: GekkoJitBus>(&mut self, cpu: &mut Gekko, bus: &mut B, key: u64, slot: usize) -> Block {
        let Some(mem) = self.mem else { return self.cache[slot].1 };
        let mut b = self.translate(cpu, bus, key as u32, key, mem, true);
        if b.f.is_none() { b = self.cache[slot].1; }
        b.opt = true;
        self.optimized += 1;
        self.blocks.insert(key, b);
        self.cache[slot] = (key, b);
        b
    }

    /// Drop the blocks on RAM lines written (or icbi'd) since the last look.
    fn evict<B: GekkoJitBus>(&mut self, bus: &mut B) {
        self.dirty.clear();
        bus.jit_dirty(&mut self.dirty);
        let mut lines: Vec<u32> = std::mem::take(&mut self.dirty);
        lines.extend(self.icbi.drain(..).map(|pa| (pa & 0x01FF_FFFF) >> CODE_SHIFT));
        for line in lines.iter().copied() {
            let (lo, hi) = (line << CODE_SHIFT, (line + 1) << CODE_SHIFT);
            let Some(v) = self.pages.get(&line) else { continue };
            let gone: Vec<u64> = v.iter().copied()
                .filter(|k| self.ranges.get(k).is_some_and(|r| r.iter().any(|&(a, b)| a < hi && lo < b)))
                .collect();
            for key in gone { self.drop_block(bus, key); }
        }
        lines.clear();
        self.dirty = lines;
    }

    fn drop_block<B: GekkoJitBus>(&mut self, bus: &mut B, key: u64) {
        self.evicted += 1;
        self.blocks.remove(&key);
        let c = &mut self.cache[(key as u32 >> 2) as usize & (CACHE - 1)];
        if c.0 == key { *c = (1, Block::NONE); }
        let l = &mut self.links[(key as u32 >> 2) as usize & (CACHE - 1)];
        if l.key == key { *l = Link { key: 1, code: 0 }; }
        for (a, b) in self.ranges.remove(&key).unwrap_or_default() {
            for l in a >> CODE_SHIFT..=(b - 1) >> CODE_SHIFT {
                if let Some(w) = self.pages.get_mut(&l) {
                    w.retain(|&x| x != key);
                    if w.is_empty() { self.pages.remove(&l); bus.jit_uncode(l); }
                }
            }
        }
    }

    /// The module for quick translations (no optimisation, the single-pass register
    /// allocator) or optimised ones
    fn module(&mut self, opt: bool) -> &mut JITModule {
        let m = if opt { &mut self.module_opt } else { &mut self.module };
        if m.is_none() {
            let (level, ra) = if opt { ("speed", "backtracking") } else { ("none", "single_pass") };
            let mut b = JITBuilder::with_flags(&[("opt_level", level), ("regalloc_algorithm", ra), ("enable_verifier", "false"), ("preserve_frame_pointers", "true")], cranelift_module::default_libcall_names()).expect("host ISA");
            crate::common::jit_mem::use_packed(&mut b);
            *m = Some(JITModule::new(b));
        }
        m.as_mut().unwrap()
    }

    /// Where blocks may go to RAM directly: data address `base` is RAM offset 0 (with data
    /// translation on, only when the data BATs map 80000000 onto RAM one to one).
    fn fast_base(cpu: &Gekko) -> Option<u32> {
        if cpu.msr & MSR_DR == 0 { return Some(0); }
        let first = (0x8000_0000u32 >> BAT_SHIFT) as usize;
        let ok = (0..(RAM_SIZE >> BAT_SHIFT) as usize).all(|k| {
            let b = cpu.bats.dbat[first + k];
            b & BAT_MAPPED != 0 && b & BAT_RESULT_MASK == (k as u32) << BAT_SHIFT
        });
        ok.then_some(0x8000_0000)
    }

    /// The physical address of instruction address `pc` (None: not RAM, or not translated)
    fn code_pa<B: GekkoJitBus>(cpu: &mut Gekko, bus: &mut B, pc: u32) -> Option<u32> {
        let pa = if cpu.msr & MSR_IR != 0 { cpu.translate(bus, pc, Access::Fetch)? } else { pc };
        (pa < RAM_SIZE && pc & 3 == 0).then_some(pa)
    }

    fn translate<B: GekkoJitBus>(&mut self, cpu: &mut Gekko, bus: &mut B, start: u32, key: u64, mem: JitMem, opt: bool) -> Block {
        let Some(mut pa) = Self::code_pa(cpu, bus, start) else { return Block::NONE };
        // (quick translations leave FP to the interpreter: it's cheap to call now, and inline
        // FP is the larger part of translating; hot blocks get it when optimised)
        let mode = if opt { Mode::of(cpu) } else { Mode { fp: false, ps: false, psq: false, sup: false } };
        let mut ins: Vec<(u32, u32, Kind)> = Vec::new();
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        let mut gqr_set = false;
        let (mut pc, mut seg_pc, mut seg_pa) = (start, start, pa);
        loop {
            let at = pa.wrapping_add(pc.wrapping_sub(seg_pc));
            let w = bus.fetch(at);
            // (the GQRs as this block sets them aren't known yet: a new block)
            if gqr_set && is_psq(Inst(w)) { break; }
            let mut k = kind(Inst(w), mode);
            gqr_set |= Inst(w).opcd() == 31 && Inst(w).subop10() == 467 && matches!(spr_of(Inst(w)), 912..=919);
            // b / bl: go on at the target when it's RAM, not in this block yet, and there's room
            let mut target = None;
            if k == Kind::Branch && Inst(w).opcd() == 18 && ins.len() + 1 < MAX_INSNS {
                let li = ((w & 0x03FF_FFFC) << 6) as i32 >> 6;
                let t = if w & 2 != 0 { li as u32 } else { (li as u32).wrapping_add(pc) };
                if !ins.iter().any(|x| x.0 == t) && t != pc {
                    if let Some(tpa) = Self::code_pa(cpu, bus, t) { k = Kind::Follow; target = Some((t, tpa)); }
                }
            }
            ins.push((pc, w, k));
            pc = pc.wrapping_add(4);
            if let Some((t, tpa)) = target {
                ranges.push((seg_pa, at + 4));
                pc = t;
                seg_pc = t;
                seg_pa = tpa;
                pa = tpa;
                if ins.len() >= MAX_INSNS { break; }
                continue;
            }
            if !matches!(k, Kind::Inline | Kind::Call | Kind::Fp) { break; }
            // (the next page may be mapped elsewhere, or not be RAM)
            if ins.len() >= MAX_INSNS || pc & 0xFFF == 0 { break; }
        }
        let last_at = pa.wrapping_add(pc.wrapping_sub(seg_pc));
        if last_at != seg_pa { ranges.push((seg_pa, last_at)); }
        for &(a, b) in &ranges {
            for p in a >> CODE_SHIFT..=(b - 1) >> CODE_SHIFT {
                bus.jit_code(p);
                let v = self.pages.entry(p).or_default();
                if !v.contains(&key) { v.push(key); }
            }
        }
        self.ranges.insert(key, ranges);
        self.fp_inline += ins.iter().filter(|x| x.2 == Kind::Fp).count() as u64;
        if !opt {
            self.compiled += 1;
            self.compiled_insns += ins.len() as u64;
        }
        let t = std::time::Instant::now();
        let fast = Self::fast_base(cpu);
        // a short branch back may close an idle loop: those go back to the run loop
        let &(last, w, k) = ins.last().unwrap();
        let idle = opt && k == Kind::Branch && static_target(Inst(w), last)
            .is_some_and(|t| t <= last && last - t <= IDLE_SPAN && bus.jit_idle(t, last));
        let f = self.emit::<B>(cpu, &ins, mem, fast, opt, key, idle);
        self.compile_us += t.elapsed().as_micros() as u64;
        Block { f: Some(f), end: ins.last().unwrap().0, runs: 0, opt, tail: opt }
    }

    /// The way into an optimised block: calls one with its own convention
    fn make_enter(&mut self) -> EnterFn {
        let mut fctx = FunctionBuilderContext::new();
        let module = self.module(true);
        let tcfg = module.target_config();
        let ptr = tcfg.pointer_type();
        let mut ctx = module.make_context();
        ctx.func.signature = ir::Signature::new(module.isa().default_call_conv());
        ctx.func.signature.params.extend([AbiParam::new(ptr), AbiParam::new(ptr)]);
        ctx.func.signature.returns.push(AbiParam::new(types::I32));
        let id = module.declare_function("enter", Linkage::Local, &ctx.func.signature).expect("declare enter");
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            b.seal_block(entry);
            let (c, f) = (b.block_params(entry)[0], b.block_params(entry)[1]);
            let sig = b.import_signature(block_sig(ptr));
            let call = b.ins().call_indirect(sig, f, &[c]);
            let n = b.inst_results(call)[0];
            b.ins().return_(&[n]);
            b.finalize(tcfg);
        }
        module.define_function(id, &mut ctx).expect("translate enter");
        module.clear_context(&mut ctx);
        module.finalize_definitions().expect("finalize enter");
        unsafe { std::mem::transmute::<*const u8, EnterFn>(module.get_finalized_function(id)) }
    }

    fn emit<B: GekkoJitBus>(&mut self, cpu: &Gekko, ins: &[(u32, u32, Kind)], mem: JitMem, fast: Option<u32>, opt: bool, key: u64, idle: bool) -> BlockFn {
        self.names += 1;
        let name = format!("g{}", self.names);
        if opt && self.enter.is_none() { self.enter = Some(self.make_enter()); }
        let links = self.links.as_ptr() as usize;
        let mut fctx = std::mem::replace(&mut self.fctx, FunctionBuilderContext::new());
        let module = self.module(opt);
        let tcfg = module.target_config();
        let ptr = tcfg.pointer_type();
        let host_cc = module.isa().default_call_conv();
        let mut ctx = module.make_context();
        ctx.func.signature = ir::Signature::new(if opt { CallConv::Tail } else { host_cc });
        ctx.func.signature.params.push(AbiParam::new(ptr));
        ctx.func.signature.returns.push(AbiParam::new(types::I32));
        let id = module.declare_function(&name, Linkage::Local, &ctx.func.signature).expect("declare block");
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
            let mut e = Emit::new(&mut b, ptr, mem, fast, host_cc);
            e.gqr = std::array::from_fn(|k| cpu.spr[super::SPR_GQR0 + k]);
            e.helpers = [
                h_read::<B, 1> as *const () as usize, h_read::<B, 2> as *const () as usize, h_read::<B, 4> as *const () as usize,
                h_write::<B, 1> as *const () as usize, h_write::<B, 2> as *const () as usize, h_write::<B, 4> as *const () as usize,
                h_exec::<B> as *const () as usize, h_icbi::<B> as *const () as usize,
                h_read64::<B> as *const () as usize, h_write64::<B> as *const () as usize, h_psq::<B> as *const () as usize,
                h_align::<B> as *const () as usize,
            ];
            if opt { e.links = Some((links, key & !0xFFFF_FFFF)); }
            e.idle = idle;
            e.block(ins);
            e.finish();
            drop(e);
            b.finalize(tcfg);
        }
        module.define_function(id, &mut ctx).expect("translate block");
        module.clear_context(&mut ctx);
        module.finalize_definitions().expect("finalize block");
        let code = module.get_finalized_function(id);
        self.fctx = fctx;
        unsafe { std::mem::transmute::<*const u8, BlockFn>(code) }
    }
}

/// An optimised block's signature
fn block_sig(ptr: ir::Type) -> ir::Signature {
    let mut s = ir::Signature::new(CallConv::Tail);
    s.params.push(AbiParam::new(ptr));
    s.returns.push(AbiParam::new(types::I32));
    s
}

/// Where a b / bc at `pc` goes when taken (None: LR / CTR)
fn static_target(i: Inst, pc: u32) -> Option<u32> {
    let d = match i.opcd() {
        18 => (((i.0 & 0x03FF_FFFC) << 6) as i32 >> 6) as u32,
        16 => (i.0 & 0xFFFC) as u16 as i16 as i32 as u32,
        _ => return None,
    };
    Some(if i.0 & 2 != 0 { d } else { d.wrapping_add(pc) })
}

// ---- the emitter ----

struct Emit<'a, 'b> {
    b: &'a mut FunctionBuilder<'b>,
    ptr: ir::Type,
    mem: JitMem,
    /// data address that is RAM offset 0 for direct accesses (None: always the helpers)
    fast: Option<u32>,
    fl: MemFlagsData,
    ctx: Value,
    cpu: Value,
    /// the shared exits: (next PC, cycles, from) and, with the PC as a helper left it,
    /// (cycles, from)
    exit_blk: Option<ir::Block>,
    leave_blk: Option<ir::Block>,
    /// linked blocks: where `Jit::links` is, and the key's upper half (this block's mode)
    links: Option<(usize, u64)>,
    /// the branch at the end closes an idle loop
    idle: bool,
    helpers: [usize; NH],
    host_cc: CallConv,
    sigs: [Option<ir::SigRef>; 7],
    /// FPSCR.NI off (fp.rs)
    ni_var: Variable,
    /// the pending FPRF: kind (0 none, 1 double, 2 single) and the result's bits (fp.rs)
    pk: Variable,
    pb: Variable,
    /// the block has inline FP
    fp_block: bool,
    /// the shared slow exit for FP (fp.rs)
    slow_blk: Option<ir::Block>,
    /// the GQRs when the block was translated (quantised accesses are made for them, with a
    /// check)
    gqr: [u32; 8],
    /// the instruction being emitted: its PC, and the cycles before it and through it
    pc: u32,
    cyc: u32,
    cyc_end: u32,
}

impl<'a, 'b> Emit<'a, 'b> {
    fn new(b: &'a mut FunctionBuilder<'b>, ptr: ir::Type, mem: JitMem, fast: Option<u32>, host_cc: CallConv) -> Self {
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        b.seal_block(entry);
        let ctx = b.block_params(entry)[0];
        let fl = MemFlagsData::trusted();
        let cpu = b.ins().load(ptr, fl, ctx, std::mem::offset_of!(Ctx, cpu) as i32);
        let ni_var = b.declare_var(types::I8);
        let pk = b.declare_var(types::I32);
        let pb = b.declare_var(types::I64);
        Self { b, ptr, mem, fast, fl, ctx, cpu, exit_blk: None, leave_blk: None, links: None, idle: false, helpers: [0; NH], host_cc, sigs: [None; 7], gqr: [0; 8], ni_var, pk, pb, fp_block: false, slow_blk: None, pc: 0, cyc: 0, cyc_end: 0 }
    }

    // The registers live in the CPU's memory: each read is a load and each write a store
    // (an instruction reads all it needs before it writes, so a fault leaves them as before
    // it). Exits and calls into the interpreter then need nothing stored, which keeps the
    // translation small and quick.

    fn get(&mut self, i: usize) -> Value { self.b.ins().load(types::I32, self.fl, self.cpu, off(i)) }
    fn set(&mut self, i: usize, x: Value) { self.b.ins().store(self.fl, x, self.cpu, off(i)); }
    fn c(&mut self, k: u32) -> Value { self.b.ins().iconst(types::I32, k as i32 as i64) }
    fn r(&mut self, n: usize) -> Value { self.get(n) }
    /// rA, or 0 for r0 (the D- and X-form address base)
    fn ra0(&mut self, n: usize) -> Value { if n == 0 { self.c(0) } else { self.get(n) } }

    /// Leave: store what's written, the next PC, and return the cycles (through the shared
    /// exit).
    fn exit(&mut self, next: Value, cycles: u32) {
        let blk = *self.exit_blk.get_or_insert_with(|| {
            let k = self.b.create_block();
            for _ in 0..3 { self.b.append_block_param(k, types::I32); }
            k
        });
        let (n, from) = (self.c(cycles), self.c(self.pc));
        self.b.ins().jump(blk, &[next.into(), n.into(), from.into()]);
    }

    /// Leave for `next`, straight to its block if it can be linked: before the stop time, and
    /// an optimised block in `Jit::links`
    fn go(&mut self, next: Value, cycles: u32) {
        let Some((links, mode)) = self.links else { return self.exit(next, cycles) };
        self.materialize();
        let known = self.b.func.dfg.value_def(next).inst().and_then(|i| match self.b.func.dfg.insts[i] {
            ir::InstructionData::UnaryImm { opcode: ir::Opcode::Iconst, imm } => Some(imm.bits() as u32),
            _ => None,
        });
        let back = self.b.create_block();
        let look = self.b.create_block();
        let jump = self.b.create_block();
        let (o_base, o_stop) = (std::mem::offset_of!(Ctx, base) as i32, std::mem::offset_of!(Ctx, stop) as i32);
        // (the context isn't the guest's memory or registers, but calls may change it)
        let base = self.b.ins().load(types::I64, self.fl, self.ctx, o_base);
        let now = self.b.ins().iadd_imm_u(base, cycles as i64);
        let stop = self.b.ins().load(types::I64, self.fl, self.ctx, o_stop);
        let on = self.b.ins().icmp(IntCC::UnsignedLessThan, now, stop);
        self.b.ins().brif(on, look, &[], back, &[]);
        self.b.switch_to_block(look);
        self.b.seal_block(look);
        const SIZE: i64 = std::mem::size_of::<Link>() as i64;
        let (link, key) = match known {
            Some(t) => {
                let slot = (t >> 2) as i64 & (CACHE as i64 - 1);
                (self.b.ins().iconst(self.ptr, links as i64 + slot * SIZE), self.b.ins().iconst(types::I64, (mode | t as u64) as i64))
            }
            None => {
                let slot = self.b.ins().ushr_imm_u(next, 2);
                let slot = self.b.ins().band_imm_u(slot, CACHE as i64 - 1);
                let slot = self.b.ins().uextend(self.ptr, slot);
                let at = self.b.ins().ishl_imm_u(slot, SIZE.trailing_zeros() as i64);
                let t = self.b.ins().iconst(self.ptr, links as i64);
                let n = self.b.ins().uextend(types::I64, next);
                let m = self.b.ins().iconst(types::I64, mode as i64);
                (self.b.ins().iadd(t, at), self.b.ins().bor(n, m))
            }
        };
        let k = self.b.ins().load(types::I64, self.fl, link, std::mem::offset_of!(Link, key) as i32);
        let same = self.b.ins().icmp(IntCC::Equal, k, key);
        self.b.ins().brif(same, jump, &[], back, &[]);
        self.b.switch_to_block(jump);
        self.b.seal_block(jump);
        self.b.ins().store(self.fl, now, self.ctx, o_base);
        let f = self.b.ins().load(self.ptr, self.fl, link, std::mem::offset_of!(Link, code) as i32);
        let sig = block_sig(self.ptr);
        let sig = self.b.import_signature(sig);
        self.b.ins().return_call_indirect(sig, f, &[self.ctx]);
        self.b.switch_to_block(back);
        self.b.seal_block(back);
        self.exit(next, cycles);
    }

    /// Leave with the PC as a helper set it (an exception taken or pending).
    fn exit_as_is(&mut self, cycles: u32) {
        let blk = self.leave_block();
        let (n, from) = (self.c(cycles), self.c(self.pc));
        self.b.ins().jump(blk, &[n.into(), from.into()]);
    }

    fn leave_block(&mut self) -> ir::Block {
        *self.leave_blk.get_or_insert_with(|| {
            let k = self.b.create_block();
            for _ in 0..2 { self.b.append_block_param(k, types::I32); }
            k
        })
    }

    /// Leave (`exit_as_is`, through the current instruction) when `cond` is nonzero.
    fn leave_if(&mut self, cond: Value) {
        let out = self.leave_block();
        let on = self.b.create_block();
        let (n, from) = (self.c(self.cyc_end), self.c(self.pc));
        self.b.ins().brif(cond, out, &[n.into(), from.into()], on, &[]);
        self.b.switch_to_block(on);
        self.b.seal_block(on);
    }

    /// The shared exits, after the block's code (the registers are in memory already;
    /// FPRF is brought up to date)
    fn finish(&mut self) {
        let fo = std::mem::offset_of!(Ctx, from) as i32;
        if let Some(blk) = self.slow_blk { self.slow_exit(blk); }
        for (blk, with_pc) in [(self.exit_blk, true), (self.leave_blk, false)] {
            let Some(blk) = blk else { continue };
            self.b.switch_to_block(blk);
            self.b.seal_block(blk);
            let p: Vec<Value> = self.b.block_params(blk).to_vec();
            self.materialize();
            let (cyc, from) = if with_pc {
                self.b.ins().store(self.fl, p[0], self.cpu, off_pc());
                (p[1], p[2])
            } else { (p[0], p[1]) };
            self.b.ins().store(self.fl, from, self.ctx, fo);
            self.b.ins().return_(&[cyc]);
        }
    }

    fn sig(&mut self, kind: usize) -> ir::SigRef {
        if let Some(s) = self.sigs[kind] { return s; }
        let mut s = ir::Signature::new(self.host_cc);
        s.params.push(AbiParam::new(self.ptr));
        // read: ea pc cyc -> i64; write: ea v pc cyc -> i32; exec: pc inst cyc -> i32; icbi: ea cyc -> i32;
        // read64: ea pc cyc -> i32; write64: ea v64 pc cyc -> i32; psq: pc inst ea cyc -> i32
        let (i32, i64) = (types::I32, types::I64);
        let params: &[ir::Type] = match kind { 0 | 2 | 4 => &[i32, i32, i32], 1 => &[i32; 4], 3 => &[i32, i32], 5 => &[i32, i64, i32, i32], _ => &[i32; 4] };
        for &t in params { s.params.push(AbiParam::new(t)); }
        s.returns.push(AbiParam::new(if kind == 0 { types::I64 } else { types::I32 }));
        let r = self.b.import_signature(s);
        self.sigs[kind] = Some(r);
        r
    }

    fn call(&mut self, h: usize, args: &[Value]) -> Value {
        let kind = match h { H_R8 | H_R16 | H_R32 => 0, H_W8 | H_W16 | H_W32 => 1, H_EXEC => 2, H_ICBI => 3, H_R64 => 4, H_W64 => 5, _ => 6 };
        let sig = self.sig(kind);
        let f = self.b.ins().iconst(self.ptr, self.helpers[h] as i64);
        let mut a = vec![self.ctx];
        a.extend_from_slice(args);
        let call = self.b.ins().call_indirect(sig, f, &a);
        self.b.inst_results(call)[0]
    }

    /// The host address of RAM offset `o` (an I32 below RAM_SIZE)
    fn host(&mut self, o: Value) -> Value {
        let o = self.b.ins().uextend(self.ptr, o);
        let base = self.b.ins().iconst(self.ptr, self.mem.ram as i64);
        self.b.ins().iadd(base, o)
    }

    /// When direct: the RAM offset of `ea` and whether all `size` bytes are in RAM
    fn direct(&mut self, ea: Value, size: u32) -> Option<(Value, Value)> {
        let base = self.fast?;
        let o = if base == 0 { ea } else { self.b.ins().iadd_imm_u(ea, (base.wrapping_neg()) as i64) };
        let ok = self.b.ins().icmp_imm_u(IntCC::UnsignedLessThanOrEqual, o, (RAM_SIZE - size) as i64);
        Some((o, ok))
    }

    /// On to `fast` if the access is direct (`ok`) and its line isn't being written by a
    /// device, else to `slow`
    fn load_check(&mut self, o: Value, ok: Value, fast: cranelift_codegen::ir::Block, slow: cranelift_codegen::ir::Block) {
        let check = self.b.create_block();
        self.b.ins().brif(ok, check, &[], slow, &[]);
        self.b.switch_to_block(check);
        self.b.seal_block(check);
        let cb = self.b.ins().iconst(self.ptr, self.mem.code as i64);
        let l = self.b.ins().ushr_imm_u(o, CODE_SHIFT as i64);
        let l = self.b.ins().uextend(self.ptr, l);
        let p = self.b.ins().iadd(cb, l);
        let m = self.b.ins().uload8(types::I32, self.fl, p, 0);
        let m = self.b.ins().band_imm_u(m, BUSY_WRITE as i64);
        self.b.ins().brif(m, slow, &[], fast, &[]);
    }

    /// A load of 1, 2 or 4 bytes, zero-extended (big-endian)
    fn read(&mut self, size: u32, ea: Value) -> Value {
        let (pc, cyc) = (self.c(self.pc), self.c(self.cyc));
        let h = match size { 1 => H_R8, 2 => H_R16, _ => H_R32 };
        let Some((o, ok)) = self.direct(ea, size) else {
            let r = self.call(h, &[ea, pc, cyc]);
            let f = self.b.ins().ushr_imm_u(r, 32);
            self.leave_if(f);
            return self.b.ins().ireduce(types::I32, r);
        };
        let fast = self.b.create_block();
        let slow = self.b.create_block();
        let join = self.b.create_block();
        self.b.append_block_param(join, types::I32);
        self.load_check(o, ok, fast, slow);
        self.b.switch_to_block(fast);
        self.b.seal_block(fast);
        let p = self.host(o);
        let fl = self.fl;
        let x = match size {
            1 => self.b.ins().uload8(types::I32, fl, p, 0),
            2 => { let x = self.b.ins().load(types::I16, fl, p, 0); let x = self.b.ins().bswap(x); self.b.ins().uextend(types::I32, x) }
            _ => { let x = self.b.ins().load(types::I32, fl, p, 0); self.b.ins().bswap(x) }
        };
        self.b.ins().jump(join, &[x.into()]);
        self.b.switch_to_block(slow);
        self.b.seal_block(slow);
        let r = self.call(h, &[ea, pc, cyc]);
        let f = self.b.ins().ushr_imm_u(r, 32);
        self.leave_if(f);
        let y = self.b.ins().ireduce(types::I32, r);
        self.b.ins().jump(join, &[y.into()]);
        self.b.switch_to_block(join);
        self.b.seal_block(join);
        self.b.block_params(join)[0]
    }

    /// A store of the low 1, 2 or 4 bytes of `x`; RAM directly unless a line it touches
    /// holds translated code.
    fn write(&mut self, size: u32, ea: Value, x: Value) {
        let (pc, cyc) = (self.c(self.pc), self.c(self.cyc));
        let h = match size { 1 => H_W8, 2 => H_W16, _ => H_W32 };
        let Some((o, ok)) = self.direct(ea, size) else {
            let f = self.call(h, &[ea, x, pc, cyc]);
            self.leave_if(f);
            return;
        };
        let check = self.b.create_block();
        let fast = self.b.create_block();
        let slow = self.b.create_block();
        let join = self.b.create_block();
        self.b.ins().brif(ok, check, &[], slow, &[]);
        self.b.switch_to_block(check);
        self.b.seal_block(check);
        let cb = self.b.ins().iconst(self.ptr, self.mem.code as i64);
        let l0 = self.b.ins().ushr_imm_u(o, CODE_SHIFT as i64);
        let l0 = self.b.ins().uextend(self.ptr, l0);
        let p0 = self.b.ins().iadd(cb, l0);
        let mut flag = self.b.ins().uload8(types::I32, self.fl, p0, 0);
        if size > 1 {
            let last = self.b.ins().iadd_imm_u(o, size as i64 - 1);
            let l1 = self.b.ins().ushr_imm_u(last, CODE_SHIFT as i64);
            let l1 = self.b.ins().uextend(self.ptr, l1);
            let p1 = self.b.ins().iadd(cb, l1);
            let f1 = self.b.ins().uload8(types::I32, self.fl, p1, 0);
            flag = self.b.ins().bor(flag, f1);
        }
        self.b.ins().brif(flag, slow, &[], fast, &[]);
        self.b.switch_to_block(fast);
        self.b.seal_block(fast);
        let p = self.host(o);
        let fl = self.fl;
        match size {
            1 => { self.b.ins().istore8(fl, x, p, 0); }
            2 => { let y = self.b.ins().ireduce(types::I16, x); let y = self.b.ins().bswap(y); self.b.ins().store(fl, y, p, 0); }
            _ => { let y = self.b.ins().bswap(x); self.b.ins().store(fl, y, p, 0); }
        }
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(slow);
        self.b.seal_block(slow);
        let f = self.call(h, &[ea, x, pc, cyc]);
        self.leave_if(f);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
        self.b.seal_block(join);
    }

    /// An instruction by the interpreter.
    fn callout(&mut self, inst: u32) {
        let (pc, w, cyc) = (self.c(self.pc), self.c(inst), self.c(self.cyc));
        let leave = self.call(H_EXEC, &[pc, w, cyc]);
        self.leave_if(leave);
    }

    // ---- CR / XER ----

    /// LT / GT / EQ of `x` against 0 (signed), as a CR field value with SO
    fn cr_of(&mut self, lt: Value, gt: Value) -> Value {
        let (k8, k4, k2) = (self.c(8), self.c(4), self.c(2));
        let g = self.b.ins().select(gt, k4, k2);
        let f = self.b.ins().select(lt, k8, g);
        let so = self.get(V_SOOV);
        let so = self.b.ins().ushr_imm_u(so, 1);
        self.b.ins().bor(f, so)
    }

    fn set_crf(&mut self, n: u32, f: Value) {
        let sh = 28 - 4 * n;
        let cr = self.get(V_CR);
        let cr = self.b.ins().band_imm_u(cr, !(0xFu32 << sh) as i32 as i64);
        let f = self.b.ins().ishl_imm_u(f, sh as i64);
        let cr = self.b.ins().bor(cr, f);
        self.set(V_CR, cr);
    }

    fn cr0(&mut self, x: Value) {
        let lt = self.b.ins().icmp_imm_u(IntCC::SignedLessThan, x, 0);
        let gt = self.b.ins().icmp_imm_u(IntCC::SignedGreaterThan, x, 0);
        let f = self.cr_of(lt, gt);
        self.set_crf(0, f);
    }

    fn cr_bit(&mut self, bit: u32) -> Value {
        let cr = self.get(V_CR);
        let x = self.b.ins().ushr_imm_u(cr, (31 - bit) as i64);
        self.b.ins().band_imm_u(x, 1)
    }

    fn set_cr_bit(&mut self, bit: u32, v: Value) {
        let m = 1u32 << (31 - bit);
        let cr = self.get(V_CR);
        let cr = self.b.ins().band_imm_u(cr, !m as i32 as i64);
        let v = self.b.ins().ishl_imm_u(v, (31 - bit) as i64);
        let cr = self.b.ins().bor(cr, v);
        self.set(V_CR, cr);
    }

    /// rD = a + b + carry (carry: a 0 / 1 value); with CA when `ca`; CR0 when `rc`
    fn add(&mut self, rd: usize, a: Value, b: Value, carry: Value, ca: bool, rc: bool) {
        let a64 = self.b.ins().uextend(types::I64, a);
        let b64 = self.b.ins().uextend(types::I64, b);
        let c64 = self.b.ins().uextend(types::I64, carry);
        let s = self.b.ins().iadd(a64, b64);
        let s = self.b.ins().iadd(s, c64);
        let r = self.b.ins().ireduce(types::I32, s);
        if ca {
            let hi = self.b.ins().ushr_imm_u(s, 32);
            let hi = self.b.ins().ireduce(types::I32, hi);
            self.set(V_CA, hi);
        }
        self.set(rd, r);
        if rc { self.cr0(r); }
    }

    fn logic_result(&mut self, ra: usize, v: Value, rc: bool) {
        self.set(ra, v);
        if rc { self.cr0(v); }
    }

    /// The block: load, every instruction, and the exit at the end.
    fn block(&mut self, ins: &[(u32, u32, Kind)]) {
        if ins.iter().any(|x| x.2 == Kind::Fp) {
            self.fp_block = true;
            self.read_ni();
            let (z, z64) = (self.c(0), self.b.ins().iconst(types::I64, 0));
            self.b.def_var(self.pk, z);
            self.b.def_var(self.pb, z64);
        }
        let mut cyc = 0;
        for &(pc, w, k) in ins {
            let n = cycles_of(Inst(w));
            self.pc = pc;
            self.cyc = cyc;
            self.cyc_end = cyc + n;
            cyc += n;
            let next = pc.wrapping_add(4);
            match k {
                Kind::Inline => self.one(Inst(w)),
                Kind::Call => self.callout(w),
                Kind::CallEnd => { self.callout(w); let x = self.c(next); return self.exit(x, cyc); }
                Kind::Msr => {
                    let new = self.r(Inst(w).rs());
                    let old = self.b.ins().load(types::I32, self.fl, self.cpu, off_msr());
                    let diff = self.b.ins().bxor(old, new);
                    // (only EE and RI may change here, with FP exceptions off)
                    let diff = self.b.ins().band_imm_u(diff, !(MSR_EE | MSR_RI) as i64);
                    let fe = self.b.ins().band_imm_u(old, (MSR_FE0 | MSR_FE1) as i64);
                    let slow = self.b.ins().bor(diff, fe);
                    let (fast_b, slow_b, back) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                    self.b.ins().brif(slow, slow_b, &[], fast_b, &[]);
                    self.b.switch_to_block(slow_b);
                    self.b.seal_block(slow_b);
                    self.callout(w);
                    self.b.ins().jump(back, &[]);
                    self.b.switch_to_block(fast_b);
                    self.b.seal_block(fast_b);
                    self.b.ins().store(self.fl, new, self.cpu, off_msr());
                    // (an interrupt waiting for EE: the run loop takes it)
                    let ee = self.b.ins().band_imm_u(new, MSR_EE as i64);
                    let pend = self.b.ins().load(types::I32, self.fl, self.ctx, std::mem::offset_of!(Ctx, pending) as i32);
                    let z = self.c(0);
                    let on = self.b.ins().icmp(IntCC::NotEqual, ee, z);
                    let take = self.b.ins().select(on, pend, z);
                    let link = self.b.create_block();
                    self.b.ins().brif(take, back, &[], link, &[]);
                    self.b.switch_to_block(link);
                    self.b.seal_block(link);
                    let x = self.c(next);
                    self.go(x, cyc);
                    self.b.switch_to_block(back);
                    self.b.seal_block(back);
                    let x = self.c(next);
                    return self.exit(x, cyc);
                }
                Kind::Isync => { let x = self.c(next); return self.exit(x, cyc); }
                Kind::Icbi => {
                    let i = Inst(w);
                    let ea = self.ea_x(i);
                    let cy = self.c(self.cyc);
                    self.call(H_ICBI, &[ea, cy]);
                    let x = self.c(next);
                    return self.exit(x, cyc);
                }
                Kind::Branch => {
                    let (taken, dest) = self.branch(Inst(w));
                    let Some(t) = taken else { return if self.idle { self.exit(dest, cyc) } else { self.go(dest, cyc) } };
                    if self.links.is_none() {
                        let fall = self.c(next);
                        let to = self.b.ins().select(t, dest, fall);
                        return self.exit(to, cyc);
                    }
                    // (each way has its own link)
                    let (on, off) = (self.b.create_block(), self.b.create_block());
                    self.b.ins().brif(t, on, &[], off, &[]);
                    self.b.switch_to_block(on);
                    self.b.seal_block(on);
                    if self.idle { self.exit(dest, cyc) } else { self.go(dest, cyc) }
                    self.b.switch_to_block(off);
                    self.b.seal_block(off);
                    let fall = self.c(next);
                    return self.go(fall, cyc);
                }
                Kind::Fp => self.fp_one(Inst(w)),
                Kind::Follow => { if w & 1 != 0 { let l = self.c(next); self.set(V_LR, l); } }
            }
        }
        let &(last, w, k) = ins.last().unwrap();
        let next = if k == Kind::Follow {
            let li = ((w & 0x03FF_FFFC) << 6) as i32 >> 6;
            if w & 2 != 0 { li as u32 } else { (li as u32).wrapping_add(last) }
        } else { last.wrapping_add(4) };
        let x = self.c(next);
        self.go(x, cyc);
    }

    fn ea_d(&mut self, i: Inst) -> Value {
        let a = self.ra0(i.ra());
        self.b.ins().iadd_imm_u(a, i.simm() as i32 as i64)
    }

    fn ea_x(&mut self, i: Inst) -> Value {
        let b = self.r(i.rb());
        if i.ra() == 0 { b } else { let a = self.r(i.ra()); self.b.ins().iadd(a, b) }
    }

    /// The branch: sets LR / CTR, returns whether it's taken (None: always) and where to
    fn branch(&mut self, i: Inst) -> (Option<Value>, Value) {
        let pc = self.pc;
        let lk = i.0 & 1 != 0;
        let link = self.c(pc.wrapping_add(4));
        if i.opcd() == 18 {
            let li = ((i.0 & 0x03FF_FFFC) << 6) as i32 >> 6;
            let dest = if i.0 & 2 != 0 { li as u32 } else { (li as u32).wrapping_add(pc) };
            if lk { self.set(V_LR, link); }
            return (None, self.c(dest));
        }
        let bo = i.rd() as u32;
        let bi = i.ra() as u32;
        let sub = i.subop10();
        let is_bcctr = i.opcd() == 19 && sub == 528;
        // CTR (not for bcctr)
        let ctr_ok = if bo & 4 == 0 && !is_bcctr {
            let ctr = self.get(V_CTR);
            let ctr = self.b.ins().iadd_imm_u(ctr, -1);
            self.set(V_CTR, ctr);
            let cc = if bo & 2 != 0 { IntCC::Equal } else { IntCC::NotEqual };
            Some(self.b.ins().icmp_imm_u(cc, ctr, 0))
        } else { None };
        let cond_ok = if bo & 16 == 0 {
            let bit = self.cr_bit(bi);
            Some(self.b.ins().icmp_imm_u(IntCC::Equal, bit, (bo >> 3 & 1) as i64))
        } else { None };
        let taken = match (ctr_ok, cond_ok) {
            (Some(a), Some(b)) => Some(self.b.ins().band(a, b)),
            (Some(a), None) | (None, Some(a)) => Some(a),
            (None, None) => None,
        };
        let dest = if i.opcd() == 16 {
            let d = (i.0 & 0xFFFC) as u16 as i16 as i32 as u32;
            let d = if i.0 & 2 != 0 { d } else { d.wrapping_add(pc) };
            self.c(d)
        } else if is_bcctr {
            let ctr = self.get(V_CTR);
            self.b.ins().band_imm_u(ctr, !3i64 as i32 as i64)
        } else {
            // bclr: LR is read before it's written
            let lr = self.get(V_LR);
            self.b.ins().band_imm_u(lr, !3i64 as i32 as i64)
        };
        if lk {
            let nl = match taken {
                None => link,
                Some(t) => { let lr = self.get(V_LR); self.b.ins().select(t, link, lr) }
            };
            self.set(V_LR, nl);
        }
        (taken, dest)
    }

    fn one(&mut self, i: Inst) {
        let (rd, ra, rb) = (i.rd(), i.ra(), i.rb());
        let rc = i.rc();
        match i.opcd() {
            7 => { let a = self.r(ra); let k = self.c(i.simm()); let v = self.b.ins().imul(a, k); self.set(rd, v); }
            8 => { let a = self.r(ra); let na = self.b.ins().bnot(a); let k = self.c(i.simm()); let one = self.c(1); self.add(rd, na, k, one, true, false); }
            10 | 11 => {
                let a = self.r(ra);
                let (lt, gt) = if i.opcd() == 11 {
                    (IntCC::SignedLessThan, IntCC::SignedGreaterThan)
                } else {
                    (IntCC::UnsignedLessThan, IntCC::UnsignedGreaterThan)
                };
                let k = if i.opcd() == 11 { i.simm() } else { i.uimm() } as i32 as i64;
                let l = self.b.ins().icmp_imm_u(lt, a, k);
                let g = self.b.ins().icmp_imm_u(gt, a, k);
                let f = self.cr_of(l, g);
                self.set_crf(i.crfd(), f);
            }
            12 | 13 => {
                let a = self.r(ra);
                let k = self.c(i.simm());
                let z = self.c(0);
                self.add(rd, a, k, z, true, i.opcd() == 13);
            }
            14 | 15 => {
                let k = if i.opcd() == 14 { i.simm() } else { i.uimm() << 16 };
                let v = if ra == 0 { self.c(k) } else { let a = self.r(ra); self.b.ins().iadd_imm_u(a, k as i32 as i64) };
                self.set(rd, v);
            }
            20 => {
                let m = rotation_mask(i.mb(), i.me());
                let s = self.r(rd);
                let r = self.b.ins().rotl_imm_u(s, i.sh() as i64);
                let r = self.b.ins().band_imm_u(r, m as i32 as i64);
                let a = self.r(ra);
                let a = self.b.ins().band_imm_u(a, !m as i32 as i64);
                let v = self.b.ins().bor(a, r);
                self.logic_result(ra, v, rc);
            }
            21 => {
                let s = self.r(rd);
                let r = self.b.ins().rotl_imm_u(s, i.sh() as i64);
                let v = self.b.ins().band_imm_u(r, rotation_mask(i.mb(), i.me()) as i32 as i64);
                self.logic_result(ra, v, rc);
            }
            23 => {
                let s = self.r(rd);
                let n = self.r(rb);
                let n = self.b.ins().band_imm_u(n, 31);
                let r = self.b.ins().rotl(s, n);
                let v = self.b.ins().band_imm_u(r, rotation_mask(i.mb(), i.me()) as i32 as i64);
                self.logic_result(ra, v, rc);
            }
            24..=29 => {
                let s = self.r(rd);
                let k = match i.opcd() { 24 | 26 | 28 => i.uimm(), _ => i.uimm() << 16 } as i32 as i64;
                let v = match i.opcd() {
                    24 | 25 => self.b.ins().bor_imm_u(s, k),
                    26 | 27 => self.b.ins().bxor_imm_u(s, k),
                    _ => self.b.ins().band_imm_u(s, k),
                };
                self.logic_result(ra, v, i.opcd() >= 28);
            }
            32..=45 => self.load_store_d(i),
            19 => self.op19(i),
            31 => self.op31(i),
            _ => unreachable!("jit: not inline: {:08X}", i.0),
        }
    }

    fn op19(&mut self, i: Inst) {
        match i.subop10() {
            0 => {
                let src = i.ra() as u32 >> 2;
                let cr = self.get(V_CR);
                let f = self.b.ins().ushr_imm_u(cr, (28 - 4 * src) as i64);
                let f = self.b.ins().band_imm_u(f, 15);
                self.set_crf(i.crfd(), f);
            }
            x => {
                let a = self.cr_bit(i.ra() as u32);
                let b = self.cr_bit(i.rb() as u32);
                let v = match x {
                    257 => self.b.ins().band(a, b),
                    129 => { let nb = self.b.ins().bxor_imm_u(b, 1); self.b.ins().band(a, nb) }
                    289 => { let t = self.b.ins().bxor(a, b); self.b.ins().bxor_imm_u(t, 1) }
                    225 => { let t = self.b.ins().band(a, b); self.b.ins().bxor_imm_u(t, 1) }
                    33 => { let t = self.b.ins().bor(a, b); self.b.ins().bxor_imm_u(t, 1) }
                    449 => self.b.ins().bor(a, b),
                    417 => { let nb = self.b.ins().bxor_imm_u(b, 1); self.b.ins().bor(a, nb) }
                    _ => self.b.ins().bxor(a, b), // 193 crxor
                };
                self.set_cr_bit(i.rd() as u32, v);
            }
        }
    }

    fn load_store_d(&mut self, i: Inst) {
        let op = i.opcd();
        let update = op & 1 != 0;
        let ea = if update { let a = self.r(i.ra()); self.b.ins().iadd_imm_u(a, i.simm() as i32 as i64) } else { self.ea_d(i) };
        match op {
            32 | 33 => self.load(i, ea, 4, false, update),
            34 | 35 => self.load(i, ea, 1, false, update),
            40 | 41 => self.load(i, ea, 2, false, update),
            42 | 43 => self.load(i, ea, 2, true, update),
            36 | 37 => self.store(i, ea, 4, update),
            38 | 39 => self.store(i, ea, 1, update),
            _ => self.store(i, ea, 2, update), // 44 / 45
        }
    }

    fn load(&mut self, i: Inst, ea: Value, size: u32, sign: bool, update: bool) {
        let mut v = self.read(size, ea);
        if sign {
            let h = self.b.ins().ireduce(types::I16, v);
            v = self.b.ins().sextend(types::I32, h);
        }
        self.set(i.rd(), v);
        if update { self.set(i.ra(), ea); }
    }

    fn store(&mut self, i: Inst, ea: Value, size: u32, update: bool) {
        let s = self.r(i.rs());
        self.write(size, ea, s);
        if update { self.set(i.ra(), ea); }
    }

    fn op31(&mut self, i: Inst) {
        let (rd, ra, rb) = (i.rd(), i.ra(), i.rb());
        let rc = i.rc();
        let x = i.subop10();
        match x {
            0 | 32 => {
                let (a, b) = (self.r(ra), self.r(rb));
                let (lt, gt) = if x == 0 { (IntCC::SignedLessThan, IntCC::SignedGreaterThan) } else { (IntCC::UnsignedLessThan, IntCC::UnsignedGreaterThan) };
                let l = self.b.ins().icmp(lt, a, b);
                let g = self.b.ins().icmp(gt, a, b);
                let f = self.cr_of(l, g);
                self.set_crf(i.crfd(), f);
            }
            // adds (no OE)
            8 | 10 | 40 | 104 | 136 | 138 | 200 | 202 | 232 | 234 | 266 => {
                let a = self.r(ra);
                let na = self.b.ins().bnot(a);
                let (zero, one, ones) = (self.c(0), self.c(1), self.c(0xFFFF_FFFF));
                let (p, q, carry, ca) = match x {
                    266 => { let b = self.r(rb); (a, b, zero, false) }
                    10 => { let b = self.r(rb); (a, b, zero, true) }
                    138 => { let b = self.r(rb); let c = self.get(V_CA); (a, b, c, true) }
                    234 => { let c = self.get(V_CA); (a, ones, c, true) }
                    202 => { let c = self.get(V_CA); (a, zero, c, true) }
                    104 => (na, zero, one, false),
                    40 => { let b = self.r(rb); (na, b, one, false) }
                    8 => { let b = self.r(rb); (na, b, one, true) }
                    136 => { let b = self.r(rb); let c = self.get(V_CA); (na, b, c, true) }
                    232 => { let c = self.get(V_CA); (na, ones, c, true) }
                    _ => { let c = self.get(V_CA); (na, zero, c, true) } // 200 subfze
                };
                self.add(rd, p, q, carry, ca, rc);
            }
            235 => { let (a, b) = (self.r(ra), self.r(rb)); let v = self.b.ins().imul(a, b); self.logic_result(rd, v, rc); }
            // divwu / divw (b = 0 and 0x80000000 / -1 give the interpreter's values)
            459 => {
                let (a, b) = (self.r(ra), self.r(rb));
                let zero = self.b.ins().icmp_imm_u(IntCC::Equal, b, 0);
                let one = self.c(1);
                let sb = self.b.ins().select(zero, one, b);
                let q = self.b.ins().udiv(a, sb);
                let z = self.c(0);
                let v = self.b.ins().select(zero, z, q);
                self.logic_result(rd, v, rc);
            }
            491 => {
                let (a, b) = (self.r(ra), self.r(rb));
                let zero = self.b.ins().icmp_imm_u(IntCC::Equal, b, 0);
                let amin = self.b.ins().icmp_imm_u(IntCC::Equal, a, i32::MIN as i64);
                let bm1 = self.b.ins().icmp_imm_u(IntCC::Equal, b, -1);
                let both = self.b.ins().band(amin, bm1);
                let over = self.b.ins().bor(zero, both);
                let one = self.c(1);
                let sb = self.b.ins().select(over, one, b);
                let q = self.b.ins().sdiv(a, sb);
                let sign = self.b.ins().sshr_imm_u(a, 31);
                let v = self.b.ins().select(over, sign, q);
                self.logic_result(rd, v, rc);
            }
            75 => { let (a, b) = (self.r(ra), self.r(rb)); let v = self.b.ins().smulhi(a, b); self.logic_result(rd, v, rc); }
            11 => { let (a, b) = (self.r(ra), self.r(rb)); let v = self.b.ins().umulhi(a, b); self.logic_result(rd, v, rc); }
            19 => { let v = self.get(V_CR); self.set(rd, v); }
            144 => {
                let crm = i.0 >> 12 & 0xFF;
                let mut mask = 0u32;
                for k in 0..8 { if crm & 1 << k != 0 { mask |= 0xF << (k * 4); } }
                let s = self.r(rd);
                let s = self.b.ins().band_imm_u(s, mask as i32 as i64);
                let cr = self.get(V_CR);
                let cr = self.b.ins().band_imm_u(cr, !mask as i32 as i64);
                let v = self.b.ins().bor(cr, s);
                self.set(V_CR, v);
            }
            // logic: rA = f(rS, rB)
            28 | 60 | 124 | 284 | 316 | 412 | 444 | 476 => {
                let (s, b) = (self.r(rd), self.r(rb));
                let v = match x {
                    28 => self.b.ins().band(s, b),
                    60 => self.b.ins().band_not(s, b),
                    124 => { let t = self.b.ins().bor(s, b); self.b.ins().bnot(t) }
                    284 => { let t = self.b.ins().bxor(s, b); self.b.ins().bnot(t) }
                    316 => self.b.ins().bxor(s, b),
                    412 => self.b.ins().bor_not(s, b),
                    444 => self.b.ins().bor(s, b),
                    _ => { let t = self.b.ins().band(s, b); self.b.ins().bnot(t) } // 476 nand
                };
                self.logic_result(ra, v, rc);
            }
            26 => { let s = self.r(rd); let v = self.b.ins().clz(s); self.logic_result(ra, v, rc); }
            922 => { let s = self.r(rd); let h = self.b.ins().ireduce(types::I16, s); let v = self.b.ins().sextend(types::I32, h); self.logic_result(ra, v, rc); }
            954 => { let s = self.r(rd); let h = self.b.ins().ireduce(types::I8, s); let v = self.b.ins().sextend(types::I32, h); self.logic_result(ra, v, rc); }
            24 | 536 => {
                let (s, n) = (self.r(rd), self.r(rb));
                let sh = self.b.ins().band_imm_u(n, 31);
                let v = if x == 24 { self.b.ins().ishl(s, sh) } else { self.b.ins().ushr(s, sh) };
                let big = self.b.ins().band_imm_u(n, 0x20);
                let z = self.c(0);
                let v = self.b.ins().select(big, z, v);
                self.logic_result(ra, v, rc);
            }
            792 | 824 => {
                let s = self.r(rd);
                let neg = self.b.ins().icmp_imm_u(IntCC::SignedLessThan, s, 0);
                let (v, ca) = if x == 824 {
                    let n = i.sh();
                    let v = self.b.ins().sshr_imm_u(s, n as i64);
                    let lost = self.b.ins().band_imm_u(s, ((1u64 << n) - 1) as i64);
                    let lost = self.b.ins().icmp_imm_u(IntCC::NotEqual, lost, 0);
                    (v, self.b.ins().band(neg, lost))
                } else {
                    let nb = self.r(rb);
                    let n = self.b.ins().band_imm_u(nb, 31);
                    let small = self.b.ins().sshr(s, n);
                    let one = self.c(1);
                    let m = self.b.ins().ishl(one, n);
                    let m = self.b.ins().iadd_imm_u(m, -1);
                    let lost = self.b.ins().band(s, m);
                    let lost = self.b.ins().icmp_imm_u(IntCC::NotEqual, lost, 0);
                    let ca_small = self.b.ins().band(neg, lost);
                    let all = self.b.ins().sshr_imm_u(s, 31);
                    let big = self.b.ins().band_imm_u(nb, 0x20);
                    let v = self.b.ins().select(big, all, small);
                    let ca = self.b.ins().select(big, neg, ca_small);
                    (v, ca)
                };
                let ca = self.b.ins().uextend(types::I32, ca);
                self.set(V_CA, ca);
                self.logic_result(ra, v, rc);
            }
            339 => { let v = self.b.ins().load(types::I32, self.fl, self.cpu, off_spr(spr_of(i))); self.set(rd, v); }
            467 => { let v = self.r(rd); self.b.ins().store(self.fl, v, self.cpu, off_spr(spr_of(i))); }
            83 => { let v = self.b.ins().load(types::I32, self.fl, self.cpu, off_msr()); self.set(rd, v); }
            598 | 854 | 54 | 86 | 246 | 278 => {}
            // loads / stores
            23 | 55 | 87 | 119 | 279 | 311 | 343 | 375 | 151 | 183 | 215 | 247 | 407 | 439 => {
                let update = matches!(x, 55 | 119 | 311 | 375 | 183 | 247 | 439);
                let ea = if update { let (a, b) = (self.r(ra), self.r(rb)); self.b.ins().iadd(a, b) } else { self.ea_x(i) };
                match x {
                    23 | 55 => self.load(i, ea, 4, false, update),
                    87 | 119 => self.load(i, ea, 1, false, update),
                    279 | 311 => self.load(i, ea, 2, false, update),
                    343 | 375 => self.load(i, ea, 2, true, update),
                    151 | 183 => self.store(i, ea, 4, update),
                    215 | 247 => self.store(i, ea, 1, update),
                    _ => self.store(i, ea, 2, update),
                }
            }
            534 => { let ea = self.ea_x(i); let v = self.read(4, ea); let v = self.b.ins().bswap(v); self.set(rd, v); }
            790 => {
                let ea = self.ea_x(i);
                let v = self.read(2, ea);
                let h = self.b.ins().ireduce(types::I16, v);
                let h = self.b.ins().bswap(h);
                let v = self.b.ins().uextend(types::I32, h);
                self.set(rd, v);
            }
            662 => { let ea = self.ea_x(i); let s = self.r(rd); let v = self.b.ins().bswap(s); self.write(4, ea, v); }
            918 => {
                let ea = self.ea_x(i);
                let s = self.r(rd);
                let h = self.b.ins().ireduce(types::I16, s);
                let h = self.b.ins().bswap(h);
                let v = self.b.ins().uextend(types::I32, h);
                self.write(2, ea, v);
            }
            _ => unreachable!("jit: not inline: {:08X}", i.0),
        }
    }
}

mod fp;

#[cfg(test)]
mod tests;
