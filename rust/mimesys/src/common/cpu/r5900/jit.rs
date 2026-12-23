//! The EE's JIT: runs of R5900 code translated to host code with Cranelift.
//!
//! - A block runs from its start to the first branch and its delay slot (or a COP0
//!   instruction, SYSCALL / BREAK, a COP branch, or the end of the 4 KB page). Blocks are
//!   found by virtual address and translated once they've started `hot` times; until
//!   then the interpreter runs them.
//! - The registers stay in the `R5900`: translated code reads and writes them there, so
//!   the CPU is always up to date when anything else looks.
//! - The common ALU instructions, all the ordinary branches and jumps, and loads / stores
//!   that land in RAM or the scratchpad are translated. Anything else, and any load /
//!   store that isn't plain memory or would fault, calls the interpreter for that one
//!   instruction (`h_exec`); if that changed the flow (an exception, ERET, a COP branch)
//!   the block stops there.
//! - Code gets loaded and rewritten: every write to RAM (CPU stores, translated or not,
//!   and DMA) bumps its 4 KB page's generation if a block was translated from that page
//!   (`note_write`). A block whose page generation moved compares its code words with
//!   memory before it runs again. A TLB change or a new RAM throws the blocks away.
//! - Interrupts are taken between blocks; the COP0 timer advances a block at a time.
//! - Linking: a block that ends at a fixed address (fall-through, J / JAL, either side of
//!   a conditional branch) goes straight on to the translated block there through a link
//!   cell the dispatcher fills (`Link`), without coming back, while: the slice's cycles
//!   (and the cycles until the COP0 timer's Compare) last, the target's page generation is
//!   still the one it was checked at, and no store / load went through the interpreter in
//!   this run (it could have raised an interrupt). Never into a pure block (polling loops
//!   are spotted by the dispatcher). `PS2_EE_LINK=0` turns it off.

use super::*;
use cranelift_codegen::ir::{self, condcodes::{FloatCC, IntCC}, types, AbiParam, InstBuilder, MemFlagsData, Value};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext, Variable};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module};
use std::collections::HashMap;

/// Where the bus's RAM and ROM are, for translated code and for checking code words
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct JitMem {
    /// physical 0 up
    pub ram: *mut u8,
    pub ram_len: usize,
    /// code that never changes (the BIOS)
    pub rom: *const u8,
    pub rom_base: u32,
    pub rom_len: usize,
}

/// What a block gets: the CPU, the bus and where memory is
#[repr(C)]
pub struct Ctx {
    cpu: *mut R5900,
    bus: *mut u8,
    ram: *mut u8,
    /// host address of each virtual page loads / stores can use directly (0: not RAM /
    /// scratchpad, unmapped, or not writable): see `Jit::fill_pages`
    rd: *const usize,
    wr: *const usize,
    sp: *mut u8,
    ram_len: u64,
    /// added to by each block: the cycles it took
    cycles: u32,
    /// a block that loops to itself goes round again while it's taken fewer cycles than this
    budget: u32,
    /// linking goes on while blocks have taken fewer cycles than this (left)
    chain: u32,
    /// set when the interpreter ran a load / store: no more linking this run
    nochain: u32,
    /// blocks entered through links
    hops: u32,
    /// the last block run (its index), for filling its link cell
    last: u32,
    /// set by every block that isn't pure: the run wasn't only pure blocks
    impure: u32,
    /// SQC2: the VU0 register read
    q: [u64; 2],
}

/// A block's answer: the next block to run (a link), or 0 to go back to the dispatcher
type BlockFn = unsafe extern "C" fn(*mut Ctx) -> usize;

/// Where a block's fixed exit goes, filled by the dispatcher: the translated block there
/// and the page generation its code was last checked at
#[repr(C)]
struct Link {
    f: usize,
    genp: *const u32,
    pgen: u32,
    pc: u32,
}

/// The generation a block in ROM is checked against (never moves)
static ROM_GEN: u32 = 0;

/// PS2_EE_COP1=0: COP1 instructions through the interpreter (debugging)
/// COP2 moves / VU0 macro ops through `h_cop2` (no interpreter decode; `PS2_EE_COP2=0`:
/// through the interpreter)
fn cop2_off() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var("PS2_EE_COP2").is_ok_and(|v| v == "0"))
}

fn cop1_off() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var("PS2_EE_COP1").is_ok_and(|v| v == "0"))
}

/// PS2_EE_MMI=0: MMI instructions through the interpreter (debugging)
/// PS2_EE_UNAL_W=0: LWL / LWR / SWL / SWR through the interpreter (before 0465)
pub fn unal_w_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_EE_UNAL_W").map_or(true, |v| v != "0"))
}

/// PMADDH / PMSUBH / PMULTH and PMFHL (not SLW) translated (PS2_EE_MMI_MUL=0: interpreted)
fn mmi_mul_off() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var("PS2_EE_MMI_MUL").is_ok_and(|v| v == "0"))
}

fn mmi_off() -> bool {
    static OFF: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OFF.get_or_init(|| std::env::var("PS2_EE_MMI").is_ok_and(|v| v == "0"))
}

/// GPRs kept in host registers within a block (`PS2_EE_REGCACHE=1`; off by default: GTA3
/// ran slower with it in 0386 — short blocks, and Cranelift spills them around calls)
fn regcache_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_EE_REGCACHE").is_ok_and(|v| v == "1"))
}

/// The GPRs a block's translated code may read or write (`used`) and write (`written`),
/// as masks (supersets; never $0). Instructions the interpreter runs see memory, which
/// is brought up to date around each call.
fn block_regs(ins: &[u32]) -> (u32, u32) {
    let (mut used, mut written, mut twice) = (0u32, 0u32, 0u32);
    for &i in ins {
        // (the interpreter's instructions work on memory)
        if matches!(kind(i), K::Exec | K::End) && i >> 26 != 0x11 && i >> 26 != 0x1C { continue; }
        let (rs, rt, rd) = (1u32 << (i >> 21 & 31), 1u32 << (i >> 16 & 31), 1u32 << (i >> 11 & 31));
        let (u, w) = match i >> 26 {
            0x00 | 0x1C => (rs | rt | rd, rd),
            0x01 => (rs, 1 << 31),
            0x02 => (0, 0),
            0x03 => (1 << 31, 1 << 31),
            0x04..=0x07 | 0x14..=0x17 => (rs | rt, 0),
            0x11 => (rt, rt),
            0x12 | 0x13 => (0, 0),
            // stores (and CACHE / PREF)
            0x1F | 0x28..=0x2F | 0x33 | 0x38..=0x3F => (rs | rt, 0),
            // LWC1 / LQC2: rt isn't a GPR
            0x31 | 0x36 => (rs, 0),
            _ => (rs | rt, rt),
        };
        let m = u | w;
        twice |= used & m;
        used |= m;
        written |= w;
    }
    // a register used once gains nothing from a load at entry / store at exit
    (twice & !1, written & twice & !1)
}

/// The block at `va` ends with a branch back to its start
fn loops_to(va: u32, ins: &[u32]) -> bool {
    let Some(k) = ins.iter().position(|&i| kind(i) == K::Branch) else { return false };
    let (i, pc) = (ins[k], va.wrapping_add(4 * k as u32));
    let to = match i >> 26 {
        0x00 => return false,
        0x02 | 0x03 => (pc.wrapping_add(4) & 0xF000_0000) | (i & 0x03FF_FFFF) << 2,
        _ => pc.wrapping_add(4).wrapping_add(((i as i16 as i32) << 2) as u32),
    };
    to == va
}

/// Linking is on (not PS2_EE_LINK=0)
pub fn linking() -> bool { link_on() }

/// Links from a pure block forward to another (`PS2_EE_LINK_PURE=0`: never to a pure block)
fn link_pure_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_EE_LINK_PURE").map_or(true, |v| v != "0"))
}

fn link_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_EE_LINK").map_or(true, |v| v != "0"))
}

/// `h_exec`'s answer: the instruction changed the flow, stop the block
const EXIT: u32 = 0x8000_0000;
/// The longest block (instructions)
const MAX_LEN: usize = 128;
const SLOTS: usize = 1 << 16;
const NONE: u32 = u32::MAX;
/// Translated blocks before the code memory is thrown away and started again
const MAX_COMPILED: usize = 200_000;

/// RAM pages (4 KB, physical, 32 MB) blocks were translated from, and how often each has
/// been written since. Shared by every R5900 in the process: another one's writes only
/// cost a needless compare of the code words.
const PAGES: usize = 0x200_0000 >> 12;
static CODE_PAGE: [std::sync::atomic::AtomicU8; PAGES] = [const { std::sync::atomic::AtomicU8::new(0) }; PAGES];
static PAGE_GEN: [std::sync::atomic::AtomicU32; PAGES] = [const { std::sync::atomic::AtomicU32::new(0) }; PAGES];

/// RAM at physical `pa` was written: blocks from its page check their code before running
#[inline]
pub fn note_write(pa: u32) {
    use std::sync::atomic::Ordering::Relaxed;
    let p = (pa as usize >> 12) & (PAGES - 1);
    if CODE_PAGE[p].load(Relaxed) != 0 { PAGE_GEN[p].fetch_add(1, Relaxed); }
}

/// Link cells a block has: the fixed exits (the side exits of a superblock's branches,
/// then 2 for its last branch), then 1 for a register jump's (JR / JALR) last destination
const CELLS: usize = MAX_SIDE + 3;
const DYN: usize = MAX_SIDE + 2;

/// The most conditional branches a block runs on through (superblocks)
const MAX_SIDE: usize = 6;

/// Blocks run on through conditional branches that aren't taken (`PS2_EE_SUPER=0`: a
/// block ends at its first branch, as before 0497; never with the register cache)
fn super_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_EE_SUPER").map_or(true, |v| v != "0")) && !regcache_on()
}

/// A conditional branch with a fixed destination that a block may run on past (not one
/// that links a register, not BC1x, not one always taken): its destination
fn side_branch(pc: u32, i: u32) -> Option<u32> {
    let (op, rs, rt) = (i >> 26, i >> 21 & 31, i >> 16 & 31);
    let ok = match op {
        0x01 => rt <= 3 && !(rs == 0 && rt & 1 != 0),
        0x04 | 0x14 => rs != rt,
        0x05 | 0x15 => true,
        0x06 | 0x16 => rs != 0,
        0x07 | 0x17 => true,
        _ => false,
    };
    ok.then(|| pc.wrapping_add(4).wrapping_add(((i as i16 as i32) << 2) as u32))
}

/// A branch whose not-taken way skips its delay slot (the "likely" ones)
fn likely(i: u32) -> bool {
    match i >> 26 { 0x01 => i >> 16 & 2 != 0, op => (0x14..=0x17).contains(&op) }
}

fn no_links() -> Box<[Link; CELLS]> {
    Box::new([const { Link { f: 0, genp: &ROM_GEN, pgen: 0, pc: NONE } }; CELLS])
}

fn page_gen(p: usize) -> u32 { PAGE_GEN[p & (PAGES - 1)].load(std::sync::atomic::Ordering::Relaxed) }

struct Block {
    f: Option<BlockFn>,
    /// for code in RAM: its page (physical >> 12) and that page's generation when the code
    /// words were last known to match
    page: u32,
    pgen: u32,
    /// the code words as translated, and where they are now
    src: *const u32,
    words: Box<[u32]>,
    /// in RAM (ROM code doesn't change)
    check: bool,
    /// the exits' link cells (their addresses are in the code)
    links: Box<[Link; CELLS]>,
    /// ends in a JR / JALR (its cell `DYN` follows the last destination)
    dynx: bool,
    /// only ALU instructions, branches and ordinary loads: run again with the same
    /// registers (and the hardware still, as it is within a slice) it does the same
    pure: bool,
    /// where it starts
    va: u32,
    /// which translation this is (a background compile's result lands only on its own)
    ver: u32,
    /// runs in the interpreter while its translation is out (`boost`)
    wait: u32,
}

/// What a block's code calls (the bus's helpers) and how VU0 FMACs go: all a translation
/// needs of the bus type, so it can run on another thread
#[derive(Clone, Copy)]
struct Helpers {
    exec: usize, vfw: usize, vfr: usize, c2: usize, v0r: usize,
    v0l: Option<Vu0Layout>, v0c: fn(u32) -> Option<(u8, u8, bool)>,
}

impl Helpers {
    fn of<B: EeBus>() -> Self {
        Helpers {
            exec: h_exec::<B> as *const () as usize, vfw: h_vf_write::<B> as *const () as usize, vfr: h_vf_read::<B> as *const () as usize,
            c2: h_cop2::<B> as *const () as usize, v0r: h_vu0_ready::<B> as *const () as usize,
            v0l: if vu0_inline_on() { B::vu0_layout() } else { None }, v0c: B::vu0_fmac_class,
        }
    }
}

/// Cranelift's state for translating blocks (one per thread that translates)
struct Compiler { module: Option<JITModule>, fctx: FunctionBuilderContext, names: u64 }

/// A block for the background compiler, and its answer
struct Job { va: u32, idx: u32, ver: u32, epoch: u32, ins: Vec<u32>, links: usize, poll: bool, pure: bool, h: Helpers }
struct Done { idx: u32, ver: u32, epoch: u32, f: usize, targets: Vec<u32>, dynx: bool }
enum Msg { Job(Job), Free }

/// The background compiler: blocks are translated on thread `ee-jit` while the
/// interpreter runs them (`PS2_EE_JIT_BG=0`: on the emulation thread, as before 0471)
struct Bg {
    tx: Option<std::sync::mpsc::Sender<Msg>>,
    rx: std::sync::mpsc::Receiver<Done>,
    join: Option<std::thread::JoinHandle<()>>,
    /// blocks sent and not back yet
    pending: usize,
    /// the jobs for the compiler threads (`queue_on`; else `tx`, one thread in order)
    q: Option<std::sync::Arc<Queue>>,
    joins: Vec<std::thread::JoinHandle<()>>,
}

impl Drop for Bg {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(q) = &self.q { q.m.lock().unwrap_or_else(|e| e.into_inner()).quit = true; q.cv.notify_all(); }
        if let Some(j) = self.join.take() { let _ = j.join(); }
        for j in self.joins.drain(..) { let _ = j.join(); }
    }
}

/// Blocks waiting for a compiler thread: the ones the interpreter keeps running while
/// they wait (`Jit::boost`) first, then in the order sent. KFP's levels queue ~8000
/// blocks at once; in order, a block hot now waited behind all of them
struct Queue { m: std::sync::Mutex<QState>, cv: std::sync::Condvar }

#[derive(Default)]
struct QState {
    /// by (block << 32 | translation)
    jobs: HashMap<u64, Job>,
    order: std::collections::VecDeque<u64>,
    hot: std::collections::VecDeque<u64>,
    /// bumped when the compilers' code can go (`Msg::Free`)
    free_gen: u64,
    quit: bool,
}

impl QState {
    /// The next job: a hot one, else the oldest
    fn take(&mut self) -> Option<Job> {
        while let Some(k) = self.hot.pop_front() { if let Some(j) = self.jobs.remove(&k) { return Some(j); } }
        while let Some(k) = self.order.pop_front() { if let Some(j) = self.jobs.remove(&k) { return Some(j); } }
        None
    }
}

/// Runs in the interpreter while waiting that move a block to the front (`PS2_EE_JIT_BOOST=n`, 0: never)
fn boost_after() -> u32 {
    static N: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("PS2_EE_JIT_BOOST").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(32))
}

/// Compiler threads (`PS2_EE_JIT_THREADS=n`; default 2 with 12+ CPUs, else 1)
fn compile_threads() -> usize {
    static N: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("PS2_EE_JIT_THREADS").ok().and_then(|v| v.trim().parse().ok())
        .unwrap_or_else(|| default_compile_threads(std::thread::available_parallelism().map_or(1, |n| n.get()))).clamp(1, 8))
}

fn default_compile_threads(cpus: usize) -> usize { if cpus >= 12 { 2 } else { 1 } }

/// `PS2_EE_JIT_QUEUE=0`: one compiler thread taking blocks in the order sent (before 0508)
fn queue_on() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_EE_JIT_QUEUE").map_or(true, |v| v.trim() != "0"))
}

/// VCALLMS / VCALLMSR go straight to `EeBus::cop2_op` (as the interpreter calls it) rather
/// than through the interpreter's decode (Jak starts ~20 K VU0 programs a frame);
/// `PS2_EE_VCALLMS=0`: through the interpreter as before 0475
pub fn vcallms_on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("PS2_EE_VCALLMS").map_or(true, |v| v != "0"))
}

pub fn bg_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_EE_JIT_BG").map_or(true, |v| v != "0"))
}

pub struct Jit {
    comp: Compiler,
    bg: Option<Bg>,
    /// translations so far (`Block::ver`), and the generation `flush` bumps
    vers: u32,
    epoch: u32,
    /// a direct-mapped cache in front of `index`: (start, block)
    slots: Vec<(u32, u32)>,
    index: HashMap<u32, u32>,
    blocks: Vec<Block>,
    /// blocks not translated yet: how often they've started
    cold: HashMap<u32, u32>,
    /// starts before a block is translated
    pub hot: u32,
    tlb: u32,
    mem: Option<JitMem>,
    /// the host page tables (`Ctx::rd` / `wr`), what they were filled for (memory, TLB
    /// generation, scratchpad) and the page ranges filled
    rd: Vec<usize>,
    wr: Vec<usize>,
    pages_for: Option<(JitMem, u32, usize)>,
    filled: Vec<(u32, u32)>,
    compiled: usize,
    /// stats: blocks run, translated, thrown away for changed code
    pub runs: u64,
    /// of those, entered through a link
    pub linked: u64,
    /// blocks moved to the front of the compile queue (`boost`)
    pub boosted: u64,
    pub translated: u64,
    pub stale: u64,
    /// cycles skipped in polling loops (taken by the system's speed report)
    pub idle: u64,
    /// slices still to let pass in a yield spin (`R5900::yield_now`)
    pub yield_skip: u32,
    /// the run's end is an event's time (a scan line's end, INT0): stop on the instruction
    /// that reaches it, as the interpreter does, rather than after the block that passes it
    /// (an interrupt raised there then lands where it would have; set per run by the caller)
    pub exact: bool,
    /// stats: why runs came back to the dispatcher (slice end, the last block was pure,
    /// it ended in JR / JALR, other) and pure blocks entered / interpreter steps
    pub exits: [u64; 6],
    /// the polling loop the last run ended in (pc, registers): the next run skips its
    /// wait after one round that changes nothing
    poll: Option<(u32, [u128; 32], u128, u128)>,
}

unsafe impl Send for Jit {}

impl Default for Jit {
    fn default() -> Self { Self::new() }
}

/// One instruction through the interpreter, as if it were at `ipc` with the next PC
/// `expect` (`ipc + 4`, or for a delay slot the branch's destination)
unsafe extern "C" fn h_exec<B: EeBus>(c: *mut Ctx, ipc: u32, instr: u32, expect: u32, slot: u32) -> u32 {
    unsafe {
        // a store here may be I/O (start a DMA, raise an interrupt): back to the
        // dispatcher at the block's end; a load only when it raised an interrupt
        let op = instr >> 26;
        let mem = (0x1A..=0x3F).contains(&op);
        let load = matches!(op, 0x1A | 0x1B | 0x1E | 0x20..=0x27 | 0x31 | 0x35 | 0x36 | 0x37);
        if mem && !(load && io_load_link_on()) { (*c).nochain = 1; }
        count_exec(instr);
        let cpu = &mut *(*c).cpu;
        let bus = &mut *((*c).bus as *mut B);
        cpu.di_settle(ipc);
        cpu.cur_pc = ipc;
        cpu.delay_slot = slot != 0;
        cpu.branch_pending = false;
        cpu.pc = expect;
        cpu.next_pc = expect.wrapping_add(4);
        let n = cpu.execute(bus, instr).unwrap_or(1);
        if mem && cpu.irq_ready() { (*c).nochain = 1; }
        if cpu.pc != expect || cpu.branch_pending { n | EXIT } else { n }
    }
}

/// `PS2_EE_IO_LOAD_LINK=0`: a load through the interpreter (I/O) ends the run of linked
/// blocks, as stores do (before 0497)
fn io_load_link_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_EE_IO_LOAD_LINK").map_or(true, |v| v != "0"))
}

/// Instructions translated blocks ran through the interpreter, by kind: primary opcode
/// (0-63), SPECIAL function (64-127), MMI function (128-191), COP1 rs (192-223), COP1.S
/// function (224-287)
/// function (224-287), MMI0-3 sub-op (288-415), COP2 rs (416-447)
/// COP0 (448-489): MFC0 by register, MTC0, BC0F / T / FL / TL, EI, DI, ERET, other
/// (MTC0 by register: 490-521)
static EXEC_OPS: [std::sync::atomic::AtomicU64; 522] = [const { std::sync::atomic::AtomicU64::new(0) }; 522];

fn exec_kind(i: u32) -> usize {
    match i >> 26 {
        0x00 => 64 + (i & 0x3F) as usize,
        0x1C => match i & 0x3F {
            0x08 => 288 + (i >> 6 & 31) as usize,
            0x09 => 320 + (i >> 6 & 31) as usize,
            0x28 => 352 + (i >> 6 & 31) as usize,
            0x29 => 384 + (i >> 6 & 31) as usize,
            f => 128 + f as usize,
        },
        0x12 => 416 + (i >> 21 & 31) as usize,
        0x10 => 448 + match i >> 21 & 31 {
            0x00 => (i >> 11 & 31) as usize,
            0x04 => 42 + (i >> 11 & 31) as usize,
            0x08 => 33 + (i >> 16 & 3) as usize,
            0x10 => match i & 0x3F { 0x38 => 37, 0x39 => 38, 0x18 => 39, _ => 40 },
            _ => 41,
        },
        0x11 if i >> 21 & 31 == 0x10 => 224 + (i & 0x3F) as usize,
        0x11 => 192 + (i >> 21 & 31) as usize,
        op => op as usize,
    }
}

#[inline]
fn count_exec(i: u32) {
    // (one thread counts: no locked add)
    let c = &EXEC_OPS[exec_kind(i)];
    c.store(c.load(std::sync::atomic::Ordering::Relaxed) + 1, std::sync::atomic::Ordering::Relaxed);
}

/// The instruction kinds translated code ran through the interpreter most since the last
/// call (name, count), and the total
pub fn exec_top(n: usize) -> (Vec<(String, u64)>, u64) {
    let mut v: Vec<(usize, u64)> = (0..EXEC_OPS.len()).map(|k| (k, EXEC_OPS[k].swap(0, std::sync::atomic::Ordering::Relaxed))).filter(|x| x.1 > 0).collect();
    let total = v.iter().map(|x| x.1).sum();
    v.sort_by_key(|x| std::cmp::Reverse(x.1));
    v.truncate(n);
    let name = |k: usize| match k {
        0..=63 => format!("op {k:02X}"),
        64..=127 => format!("SPECIAL {:02X}", k - 64),
        128..=191 => format!("MMI {:02X}", k - 128),
        192..=223 => format!("COP1 rs {:02X}", k - 192),
        224..=287 => format!("COP1.S {:02X}", k - 224),
        // (funct 08 / 09 / 28 / 29 = MMI0 / MMI2 / MMI1 / MMI3)
        288..=415 => format!("MMI{} {:02X}", [0, 2, 1, 3][(k - 288) / 32], (k - 288) % 32),
        416..=447 => format!("COP2 rs {:02X}", k - 416),
        448..=479 => format!("MFC0 r{}", k - 448),
        490..=521 => format!("MTC0 r{}", k - 490),
        481..=484 => ["BC0F", "BC0T", "BC0FL", "BC0TL"][k - 481].into(),
        485 => "EI".into(), 486 => "DI".into(), 487 => "ERET".into(),
        _ => "COP0 other".into(),
    };
    (v.into_iter().map(|(k, c)| (name(k), c)).collect(), total)
}

/// A COP2 instruction straight to the bus (QMFC2 / CFC2 / QMTC2 / CTC2 / macro ops; COP2
/// usable already checked): its cycles
unsafe extern "C" fn h_cop2<B: EeBus>(c: *mut Ctx, op: u32) -> u32 {
    unsafe {
        let cpu = &mut *(*c).cpu;
        let bus = &mut *((*c).bus as *mut B);
        1 + bus.cop2_op(op, &mut cpu.gpr)
    }
}

/// VU0 settled (`EeBus::vu0_ready`): its address, or 0
unsafe extern "C" fn h_vu0_ready<B: EeBus>(c: *mut Ctx) -> usize {
    unsafe { (*((*c).bus as *mut B)).vu0_ready() as usize }
}

/// Byte offsets of VU0's registers (`EeBus::vu0_layout`)
#[derive(Clone, Copy, Debug)]
pub struct Vu0Layout { pub vf: usize, pub acc: usize, pub q: usize, pub i: usize, pub mac: usize, pub status: usize }

/// Cranelift settings for EE blocks: PS2_EE_JIT_OPT (speed / none), PS2_EE_JIT_RA
/// (backtracking / single_pass). Default speed + backtracking (0493): blocks compile on
/// the `ee-jit` thread since 0471, so the slower compile (real Jak blocks 0.93 ms vs 0.63
/// with none) no longer stalls the emulation thread; Greg's Jak A/B: EE ~0.4 ms a frame
/// less. (0469-0492 default was none. single_pass compiles faster still but its code is
/// ~50% longer.)
fn jit_flags() -> (&'static str, &'static str) {
    static F: std::sync::OnceLock<(&'static str, &'static str)> = std::sync::OnceLock::new();
    *F.get_or_init(|| {
        let opt = match std::env::var("PS2_EE_JIT_OPT").as_deref() { Ok("none") => "none", _ => "speed" };
        let ra = match std::env::var("PS2_EE_JIT_RA").as_deref() { Ok("single_pass") => "single_pass", _ => "backtracking" };
        (opt, ra)
    })
}

/// PS2_EE_VU0_EXACT=1: inline FMAC macro ops always take the f64-widening path (no fast
/// path with host f64 maths)
fn vu0_exact() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_EE_VU0_EXACT").is_ok_and(|v| v == "1"))
}

/// PS2_EE_VU0_INLINE=0: FMAC macro ops through `h_cop2` (before 0468)
fn vu0_inline_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_EE_VU0_INLINE").map_or(true, |v| v != "0"))
}

/// LQC2: VU0 register `reg` = (lo, hi)
unsafe extern "C" fn h_vf_write<B: EeBus>(c: *mut Ctx, reg: u32, lo: u64, hi: u64) {
    unsafe { (*((*c).bus as *mut B)).cop2_vf_write(reg, (hi as u128) << 64 | lo as u128); }
}
/// SQC2: VU0 register `reg` into `Ctx::q`
unsafe extern "C" fn h_vf_read<B: EeBus>(c: *mut Ctx, reg: u32) {
    unsafe {
        let v = (*((*c).bus as *mut B)).cop2_vf_read(reg);
        (*c).q = [v as u64, (v >> 64) as u64];
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum K {
    /// translated, can't fault
    Alu,
    /// a load / store with a fast path
    Mem,
    /// a branch or jump with a delay slot
    Branch,
    /// through the interpreter
    Exec,
    /// through the interpreter, then the block ends
    End,
}

fn kind(i: u32) -> K {
    let op = i >> 26;
    match op {
        0x00 => match i & 0x3F {
            0x00 | 0x02 | 0x03 | 0x04 | 0x06 | 0x07 | 0x0A | 0x0B | 0x0F | 0x10..=0x14 | 0x16 | 0x17
            | 0x21 | 0x23..=0x27 | 0x2A | 0x2B | 0x2D | 0x2F | 0x38 | 0x3A..=0x3C | 0x3E | 0x3F => K::Alu,
            0x08 | 0x09 => K::Branch,
            0x0C | 0x0D => K::End,
            _ => K::Exec,
        },
        0x01 => match i >> 16 & 31 { 0x00..=0x03 | 0x10..=0x13 => K::Branch, _ => K::Exec },
        0x02..=0x07 | 0x14..=0x17 => K::Branch,
        0x09..=0x0F | 0x19 | 0x2F | 0x33 => K::Alu,
        // MFC0 (not the debug / performance registers) changes nothing: translated
        0x10 if i >> 21 & 31 == 0 && !matches!(i >> 11 & 31, 24 | 25) => K::Exec,
        0x10 => K::End,
        // BC1F / BC1T / BC1FL / BC1TL
        0x11 if i >> 21 & 31 == 8 && i >> 16 & 31 <= 3 => K::Branch,
        // BC2x (and odd BC1s): the interpreter leaves the branch pending
        0x11 | 0x12 if i >> 21 & 31 == 8 => K::End,
        // LWC1 / SWC1, LQC2 / SQC2
        0x31 | 0x39 | 0x36 | 0x3E => K::Mem,
        // LDL / LDR (not into $0), SDL / SDR
        0x1A | 0x1B if i >> 16 & 31 != 0 => K::Mem,
        0x2C | 0x2D => K::Mem,
        // LWL / LWR (not into $0), SWL / SWR (`unal_w_on`)
        0x22 | 0x26 if i >> 16 & 31 != 0 && unal_w_on() => K::Mem,
        0x2A | 0x2E if unal_w_on() => K::Mem,
        0x1E | 0x1F | 0x20 | 0x21 | 0x23..=0x25 | 0x27 | 0x28 | 0x29 | 0x2B | 0x37 | 0x3F => {
            // a load into $0 still reads (FIFOs pop): the interpreter does those
            let load = !matches!(op, 0x1F | 0x28 | 0x29 | 0x2B | 0x3F);
            if load && i >> 16 & 31 == 0 { K::Exec } else { K::Mem }
        }
        _ => K::Exec,
    }
}

/// The GPRs a pure instruction (ALU, load, branch: see `kind`) reads and writes, as bit
/// masks (bit 32: HI / LO, which make it no polling loop)
fn regs_of(i: u32) -> (u64, u64) {
    let (rs, rt, rd) = (1u64 << (i >> 21 & 31), 1u64 << (i >> 16 & 31), 1u64 << (i >> 11 & 31));
    let (r, w) = match i >> 26 {
        0x00 => match i & 0x3F {
            0x08 => (rs, 0),
            0x09 => (rs, rd),
            0x10..=0x13 => (1 << 32, 1 << 32),
            _ => (rs | rt, rd),
        },
        0x01 => (rs, if matches!(i >> 16 & 31, 0x10..=0x13) { 1 << 31 } else { 0 }),
        0x02 => (0, 0),
        0x03 => (0, 1 << 31),
        0x04 | 0x05 | 0x14 | 0x15 => (rs | rt, 0),
        0x06 | 0x07 | 0x16 | 0x17 => (rs, 0),
        0x2F | 0x33 => (rs, 0),
        // LDL / LDR / LWL / LWR merge into rt: it's read too
        0x1A | 0x1B | 0x22 | 0x26 => (rs | rt, rt),
        // immediates and loads: rs in, rt out
        _ => (rs, rt),
    };
    (r & !1, w & !1)
}

/// A pure block that is a polling loop if it loops to itself: every register it reads is
/// either one it never writes or one it wrote earlier in the same round, so each round
/// gives the same result until memory changes. (A counting loop reads last round's value:
/// it goes round inside its block as before.)
fn polls(ins: &[u32]) -> bool {
    let all = ins.iter().fold(0u64, |m, &i| m | regs_of(i).1);
    if all & 1 << 32 != 0 { return false; }
    let mut done = 0u64;
    for &i in ins {
        let (r, w) = regs_of(i);
        if r & all & !done != 0 { return false; }
        done |= w;
    }
    true
}

fn off_gpr(r: u32) -> i32 { (std::mem::offset_of!(R5900, gpr) + 16 * r as usize) as i32 }
/// PS2_EE_MFC0=0: MFC0 through the interpreter (and ending the block, as before 0409)
fn mfc0_off() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_EE_MFC0").map_or(false, |v| v == "0"))
}

/// PS2_EE_ADDO=0: ADDI / DADDI / ADD / SUB / DADD / DSUB (overflow-trapping) through the
/// interpreter
fn addo_off() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_EE_ADDO").map_or(false, |v| v == "0"))
}

/// PS2_EE_CFC1=0: CFC1 / CTC1 through the interpreter
fn cfc1_off() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_EE_CFC1").map_or(false, |v| v == "0"))
}

/// PS2_EE_SA=0: the SA moves, QFSRV and MMI immediate shifts through the interpreter
fn sa_off() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_EE_SA").map_or(false, |v| v == "0"))
}

/// PS2_EE_YIELD_SKIP=n: slices let pass when the EE spins on RotateThreadReadyQueue
/// (default 8 = ~2000 cycles between rounds; 0 off)
fn yield_slices() -> u32 {
    static S: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_EE_YIELD_SKIP").ok().and_then(|v| v.parse().ok()).unwrap_or(8))
}

/// PS2_EE_MULDIV=0: MULT / DIV / MADD and the HI1 / LO1 moves through the interpreter
fn muldiv_off() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_EE_MULDIV").map_or(false, |v| v == "0"))
}

fn off_hi() -> i32 { std::mem::offset_of!(R5900, hi) as i32 }
fn off_lo() -> i32 { std::mem::offset_of!(R5900, lo) as i32 }
fn off_pc() -> i32 { std::mem::offset_of!(R5900, pc) as i32 }
fn off_next_pc() -> i32 { std::mem::offset_of!(R5900, next_pc) as i32 }
fn ctx_off(f: usize) -> i32 { f as i32 }
fn off_fpr(r: u32) -> i32 { (std::mem::offset_of!(R5900, fpr) + 4 * r as usize) as i32 }
fn off_fcr31() -> i32 { std::mem::offset_of!(R5900, fcr31) as i32 }
fn off_status() -> i32 { (std::mem::offset_of!(R5900, cop0) + 4 * STATUS) as i32 }

impl Jit {
    pub fn new() -> Self {
        Self {
            comp: Compiler { module: None, fctx: FunctionBuilderContext::new(), names: 0 }, bg: None, vers: 0, epoch: 0,
            slots: vec![(NONE, NONE); SLOTS], index: HashMap::new(), blocks: Vec::new(),
            cold: HashMap::new(), hot: 16, tlb: 0, mem: None, compiled: 0,
            rd: Vec::new(), wr: Vec::new(), pages_for: None, filled: Vec::new(),
            runs: 0, linked: 0, boosted: 0, translated: 0, stale: 0, idle: 0, yield_skip: 0, exact: false, exits: [0; 6], poll: None,
        }
    }

    /// Throw every block away
    pub fn flush(&mut self) {
        self.slots.fill((NONE, NONE));
        self.index.clear();
        self.blocks.clear();
        self.cold.clear();
        self.epoch = self.epoch.wrapping_add(1);
        let free = self.compiled > MAX_COMPILED;
        // (jobs still queued are for blocks just thrown away: dropped, not translated)
        if let Some(bg) = self.bg.as_mut() {
            if let Some(q) = &bg.q {
                let mut s = q.m.lock().unwrap_or_else(|e| e.into_inner());
                bg.pending -= s.jobs.len().min(bg.pending);
                s.jobs.clear();
                s.order.clear();
                s.hot.clear();
                if free { s.free_gen += 1; }
            }
        }
        if free {
            if let Some(m) = self.comp.module.take() { unsafe { m.free_memory(); } }
            if let Some(tx) = self.bg.as_ref().and_then(|b| b.tx.as_ref()) { let _ = tx.send(Msg::Free); }
            self.compiled = 0;
        }
    }

    /// Translate on a background thread from now on (blocks run in the interpreter until
    /// theirs is ready)
    pub fn use_background(&mut self) {
        if self.bg.is_some() || !bg_on() { return; }
        if queue_on() { return self.use_background_threads(compile_threads()); }
        let (tx, rx) = std::sync::mpsc::channel::<Msg>();
        let (dtx, drx) = std::sync::mpsc::channel::<Done>();
        let join = std::thread::Builder::new().name("ee-jit".into()).spawn(move || {
            let mut comp = Compiler { module: None, fctx: FunctionBuilderContext::new(), names: 0 };
            while let Ok(m) = rx.recv() {
                match m {
                    Msg::Job(j) => {
                        let (f, targets, dynx) = comp.emit(j.va, &j.ins, j.links, j.idx, j.poll, j.pure, j.h);
                        if dtx.send(Done { idx: j.idx, ver: j.ver, epoch: j.epoch, f: f as usize, targets, dynx }).is_err() { break; }
                    }
                    // (the dispatcher threw away every block: their code can go)
                    Msg::Free => if let Some(m) = comp.module.take() { unsafe { m.free_memory(); } },
                }
            }
        });
        match join {
            Ok(j) => {
                self.bg = Some(Bg { tx: Some(tx), rx: drx, join: Some(j), pending: 0, q: None, joins: Vec::new() });
                crate::dlog!("PS2: EE blocks are translated on their own thread (PS2_EE_JIT_BG=0 turns it off)");
            }
            Err(_) => crate::dlog!("PS2: the EE translation thread didn't start; translating here"),
        }
    }

    /// `n` compiler threads taking jobs from a `Queue`
    fn use_background_threads(&mut self, n: usize) {
        let q = std::sync::Arc::new(Queue { m: Default::default(), cv: Default::default() });
        let (dtx, drx) = std::sync::mpsc::channel::<Done>();
        let mut joins = Vec::new();
        for k in 0..n {
            let (q, dtx) = (q.clone(), dtx.clone());
            let name = if k == 0 { "ee-jit".to_string() } else { format!("ee-jit{}", k + 1) };
            let r = std::thread::Builder::new().name(name).spawn(move || {
                let mut comp = Compiler { module: None, fctx: FunctionBuilderContext::new(), names: 0 };
                let mut seen = 0;
                loop {
                    let (j, g) = {
                        let mut s = q.m.lock().unwrap_or_else(|e| e.into_inner());
                        loop {
                            if s.quit { return; }
                            if let Some(j) = s.take() { break (j, s.free_gen); }
                            s = q.cv.wait(s).unwrap_or_else(|e| e.into_inner());
                        }
                    };
                    // (the dispatcher threw away every block: this thread's code can go)
                    if g != seen { if let Some(m) = comp.module.take() { unsafe { m.free_memory(); } } seen = g; }
                    let (f, targets, dynx) = comp.emit(j.va, &j.ins, j.links, j.idx, j.poll, j.pure, j.h);
                    if dtx.send(Done { idx: j.idx, ver: j.ver, epoch: j.epoch, f: f as usize, targets, dynx }).is_err() { return; }
                }
            });
            match r { Ok(j) => joins.push(j), Err(_) => break }
        }
        if joins.is_empty() { crate::dlog!("PS2: the EE translation thread didn't start; translating here"); return; }
        crate::dlog!("PS2: EE blocks are translated on {} thread(s), blocks the interpreter keeps running first (PS2_EE_JIT_THREADS=n, PS2_EE_JIT_QUEUE=0 one in order, PS2_EE_JIT_BG=0 here)", joins.len());
        self.bg = Some(Bg { tx: None, rx: drx, join: None, pending: 0, q: Some(q), joins });
    }

    /// A block the interpreter keeps running while its translation is out: to the front
    /// of the queue
    #[cold]
    fn boost(&mut self, idx: u32) {
        let n = boost_after();
        let Some(b) = self.blocks.get_mut(idx as usize) else { return };
        b.wait = b.wait.saturating_add(1);
        if n == 0 || b.wait != n { return; }
        let key = (idx as u64) << 32 | b.ver as u64;
        if let Some(q) = self.bg.as_ref().and_then(|bg| bg.q.as_ref()) {
            let mut s = q.m.lock().unwrap_or_else(|e| e.into_inner());
            if s.jobs.contains_key(&key) { s.hot.push_back(key); self.boosted += 1; }
        }
    }

    /// Translations the background compiler finished: onto their blocks (unless the block
    /// was translated again or everything was thrown away since)
    fn take_done(&mut self) {
        let Some(bg) = self.bg.as_mut() else { return };
        if bg.pending == 0 { return; }
        while let Ok(d) = bg.rx.try_recv() {
            bg.pending -= 1;
            if d.epoch != self.epoch { continue; }
            let Some(b) = self.blocks.get_mut(d.idx as usize) else { continue };
            if b.ver != d.ver { continue; }
            // SAFETY: a block function from the compiler thread's module, which is kept
            // until a `flush` that has thrown this block away
            b.f = Some(unsafe { std::mem::transmute::<usize, BlockFn>(d.f) });
            for (k, t) in d.targets.into_iter().enumerate() { b.links[k].pc = t; }
            b.dynx = d.dynx;
        }
    }

    /// Until the background compiler has answered every block sent
    #[cfg(test)]
    fn wait_bg(&mut self) {
        while self.pending() > 0 {
            std::thread::sleep(std::time::Duration::from_micros(20));
            self.take_done();
        }
    }

    /// Whether blocks are translated on the background thread
    pub fn background(&self) -> bool { self.bg.is_some() }

    /// Blocks waiting for the background compiler
    pub fn pending(&self) -> usize { self.bg.as_ref().map_or(0, |b| b.pending) }

    pub fn len(&self) -> usize { self.index.len() }

    /// The host page tables for `cpu`'s TLB and `mem` (unless already so): RAM through
    /// KSEG0 / KSEG1, and the TLB's valid pages of RAM or the scratchpad (writable when
    /// dirty)
    fn fill_pages(&mut self, cpu: &mut R5900, mem: JitMem) {
        let key = (mem, cpu.tlb_gen, cpu.scratch.as_ptr() as usize);
        if self.pages_for == Some(key) { return; }
        self.pages_for = Some(key);
        if self.rd.len() != 1 << 20 { self.rd = vec![0; 1 << 20]; self.wr = vec![0; 1 << 20]; self.filled.clear(); }
        for &(a, b) in &self.filled { self.rd[a as usize..b as usize].fill(0); self.wr[a as usize..b as usize].fill(0); }
        self.filled.clear();
        let n = (mem.ram_len >> 12).min(0x2_0000) as u32;
        for seg in [0x8_0000u32, 0xA_0000] {
            for p in 0..n {
                let h = mem.ram as usize + ((p as usize) << 12);
                self.rd[(seg + p) as usize] = h;
                self.wr[(seg + p) as usize] = h;
            }
            self.filled.push((seg, seg + n));
        }
        if cpu.map.len() == 1 << 20 {
            let sp = cpu.scratch.as_mut_ptr() as usize;
            for &(a, b) in &cpu.mapped {
                for v in a..b {
                    let e = cpu.map[v as usize];
                    if e & (PG_MAPPED | PG_VALID) != PG_MAPPED | PG_VALID { continue; }
                    let pa = (e & 0xFFFF_F000) as usize;
                    let h = if e & PG_SCRATCH != 0 { sp + (e & 0x3000) as usize }
                        else if pa + 0x1000 <= mem.ram_len { mem.ram as usize + pa } else { continue };
                    self.rd[v as usize] = h;
                    if e & PG_DIRTY != 0 { self.wr[v as usize] = h; }
                }
                self.filled.push((a, b));
            }
        }
    }

    /// The block for `va`, if it's translated and its code is unchanged
    #[inline(always)]
    fn get<B: EeBus>(&mut self, cpu: &R5900, va: u32) -> Option<(BlockFn, u32, bool, u32, u32)> {
        let s = (va >> 2) as usize & (SLOTS - 1);
        let (sva, si) = self.slots[s];
        let idx = if sva == va { si } else {
            match self.index.get(&va) {
                Some(&i) => { self.slots[s] = (va, i); i }
                None => {
                    let n = self.cold.entry(va).or_insert(0);
                    *n += 1;
                    if *n < self.hot { return None; }
                    self.cold.remove(&va);
                    let i = self.blocks.len() as u32;
                    let b = self.translate::<B>(cpu, va, i);
                    self.blocks.push(b);
                    self.index.insert(va, i);
                    self.slots[s] = (va, i);
                    i
                }
            }
        };
        let b = &mut self.blocks[idx as usize];
        if b.check {
            let g = page_gen(b.page as usize);
            if g != b.pgen {
                let mut same = true;
                for (k, &w) in b.words.iter().enumerate() {
                    if unsafe { b.src.add(k).read_unaligned() } != w { same = false; break; }
                }
                if same {
                    b.pgen = g;
                } else {
                    self.stale += 1;
                    let nb = self.translate::<B>(cpu, va, idx);
                    self.blocks[idx as usize] = nb;
                }
            }
        }
        let b = &self.blocks[idx as usize];
        let Some(f) = b.f else { self.boost(idx); return None };
        Some((f, b.words[0], b.pure, idx, b.words.len() as u32))
    }

    /// Block `from` just ended at `pc` and block `to` starts there: point `from`'s link cell
    /// for `pc` at it. Not from a pure block back to a pure block at or before it
    /// (`link_pure_on`; before 0384 never to a pure block): a polling loop still comes back
    /// to the dispatcher at its backward jump, and blocks that aren't pure mark the run
    /// (`Ctx::impure`) so the loop check starts over
    #[inline]
    fn link(&mut self, from: u32, pc: u32, to: u32) {
        let Some(t) = self.blocks.get(to as usize) else { return };
        let Some(f) = t.f else { return };
        if t.pure {
            let Some(b) = self.blocks.get(from as usize) else { return };
            if !link_pure_on() || (b.pure && t.va <= b.va) { return; }
        }
        let genp: *const u32 = if t.check { PAGE_GEN[t.page as usize & (PAGES - 1)].as_ptr() } else { &ROM_GEN };
        let pgen = t.pgen;
        let Some(b) = self.blocks.get_mut(from as usize) else { return };
        let mut hit = false;
        for c in b.links[..DYN].iter_mut() {
            if c.pc == pc { c.f = f as usize; c.genp = genp; c.pgen = pgen; hit = true; }
        }
        // a JR / JALR: its cell remembers the last destination
        if !hit && b.dynx { b.links[DYN] = Link { f: f as usize, genp, pgen, pc }; }
    }

    /// The host address of the code at `va` and how many words are readable there (to
    /// the end of the page)
    fn code(&self, cpu: &R5900, va: u32) -> Option<(*const u32, usize)> {
        let mem = self.mem?;
        let seg = va >> 29;
        let pa = if seg == 4 || seg == 5 { va & 0x1FFF_FFFF } else {
            let e = *cpu.map.get((va >> 12) as usize)?;
            if e & (PG_MAPPED | PG_VALID | PG_SCRATCH) != PG_MAPPED | PG_VALID { return None; }
            (e & 0xFFFF_F000) | (va & 0xFFF)
        };
        let words = (0x1000 - (va & 0xFFF) as usize) / 4;
        let bytes = words * 4;
        if (pa as usize) + bytes <= mem.ram_len {
            return Some((unsafe { mem.ram.add(pa as usize) } as *const u32, words));
        }
        if pa >= mem.rom_base && (pa - mem.rom_base) as usize + bytes <= mem.rom_len {
            return Some((unsafe { mem.rom.add((pa - mem.rom_base) as usize) } as *const u32, words));
        }
        None
    }

    /// Translate the code at `va` as block number `idx`
    fn translate<B: EeBus>(&mut self, cpu: &R5900, va: u32, idx: u32) -> Block {
        self.vers = self.vers.wrapping_add(1);
        let ver = self.vers;
        let none = Block { f: None, page: 0, pgen: 0, src: std::ptr::null(), words: Box::new([]), check: false, pure: false, links: no_links(), dynx: false, va, ver, wait: 0 };
        let Some((src, avail)) = self.code(cpu, va) else { return none };
        let check = self.mem.is_some_and(|m| (src as usize).wrapping_sub(m.ram as usize) < m.ram_len);
        // watch the page for writes from now on, before reading the code
        let page = self.mem.map_or(0, |m| ((src as usize).wrapping_sub(m.ram as usize) >> 12) as u32);
        if check { CODE_PAGE[page as usize & (PAGES - 1)].store(1, std::sync::atomic::Ordering::Relaxed); }
        let pgen = page_gen(page as usize);
        let word = |k: usize| unsafe { src.add(k).read_unaligned() };
        let mut ins = Vec::new();
        let lim = avail.min(MAX_LEN);
        let mut sides = 0;
        while ins.len() < lim {
            let k = ins.len();
            let w = word(k);
            match kind(w) {
                K::Branch => {
                    // the delay slot must be on the page and an ordinary instruction
                    if k + 1 < avail && !matches!(kind(word(k + 1)), K::Branch | K::End) {
                        ins.push(w);
                        ins.push(word(k + 1));
                        // (a superblock: on past a conditional branch, when there's room)
                        let pc = va.wrapping_add(4 * k as u32);
                        // (not past a branch back to the block's start: that's its loop, and a
                        // polling loop must stay one block for the dispatcher to see it)
                        if super_on() && sides < MAX_SIDE && k + 2 < lim && side_branch(pc, w).is_some_and(|t| t != va) {
                            sides += 1;
                            continue;
                        }
                    }
                    break;
                }
                K::End => { ins.push(w); break; }
                _ => ins.push(w),
            }
        }
        let words: Box<[u32]> = ins.clone().into_boxed_slice();
        if ins.is_empty() { return Block { f: None, page, pgen, src, words, check, pure: false, links: no_links(), dynx: false, va, ver, wait: 0 }; }
        let pure = ins.iter().all(|&w| match kind(w) {
            // (not BC1x: it reads FCR31)
            K::Branch => w >> 26 != 0x11,
            K::Alu => true,
            // not LQ: the FIFOs are read by quadwords
            K::Mem => matches!(w >> 26, 0x20 | 0x21 | 0x23..=0x25 | 0x27 | 0x37),
            _ => false,
        });
        let poll = pure && polls(&ins);
        self.translated += 1;
        self.compiled += 1;
        let mut links = no_links();
        if let Some(bg) = self.bg.as_mut() {
            // (its code comes later: `take_done`; the interpreter runs it meanwhile)
            let job = Job { va, idx, ver, epoch: self.epoch, ins, links: links.as_ptr() as usize, poll, pure, h: Helpers::of::<B>() };
            if let Some(q) = &bg.q {
                let key = (idx as u64) << 32 | ver as u64;
                let mut s = q.m.lock().unwrap_or_else(|e| e.into_inner());
                s.jobs.insert(key, job);
                s.order.push_back(key);
                drop(s);
                q.cv.notify_one();
                bg.pending += 1;
                return Block { f: None, page, pgen, src, words, check, pure, links, dynx: false, va, ver, wait: 0 };
            }
            if bg.tx.as_ref().is_some_and(|tx| tx.send(Msg::Job(job)).is_ok()) {
                bg.pending += 1;
                return Block { f: None, page, pgen, src, words, check, pure, links, dynx: false, va, ver, wait: 0 };
            }
            return Block { f: None, page, pgen, src, words, check, pure: false, links, dynx: false, va, ver, wait: 0 };
        }
        let (f, targets, dynx) = self.comp.emit(va, &ins, links.as_ptr() as usize, idx, poll, pure, Helpers::of::<B>());
        for (k, t) in targets.into_iter().enumerate() { links[k].pc = t; }
        Block { f: Some(f), page, pgen, src, words, check, pure, links, dynx, va, ver, wait: 0 }
    }
}

impl Compiler {
    fn module(&mut self) -> &mut JITModule {
        if self.module.is_none() {
            let (opt, ra) = jit_flags();
            let mut b = JITBuilder::with_flags(&[("opt_level", opt), ("regalloc_algorithm", ra), ("enable_verifier", "false"), ("preserve_frame_pointers", "true")], cranelift_module::default_libcall_names()).expect("host ISA");
            crate::common::jit_mem::use_packed(&mut b);
            self.module = Some(JITModule::new(b));
        }
        self.module.as_mut().unwrap()
    }

    /// The host code for `ins` at `va` (block `idx`, link cells `links`), and the fixed
    /// exits in link cell order
    fn emit(&mut self, va: u32, ins: &[u32], links: usize, idx: u32, poll: bool, pure: bool, h: Helpers) -> (BlockFn, Vec<u32>, bool) {
        self.names += 1;
        let name = format!("ee{}", self.names);
        let mut fctx = std::mem::replace(&mut self.fctx, FunctionBuilderContext::new());
        let module = self.module();
        let tcfg = module.target_config();
        let ptr = tcfg.pointer_type();
        let cc = module.isa().default_call_conv();
        let mut ctx = module.make_context();
        ctx.func.signature = ir::Signature::new(cc);
        ctx.func.signature.params.push(AbiParam::new(ptr));
        ctx.func.signature.returns.push(AbiParam::new(ptr));
        let id = module.declare_function(&name, Linkage::Local, &ctx.func.signature).expect("declare block");
        let targets;
        let dynx;
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let c = b.block_params(entry)[0];
            let fl = MemFlagsData::trusted();
            let cpu = b.ins().load(ptr, fl, c, ctx_off(std::mem::offset_of!(Ctx, cpu)));
            if !pure {
                let one = b.ins().iconst(types::I32, 1);
                b.ins().store(fl, one, c, ctx_off(std::mem::offset_of!(Ctx, impure)));
            }
            let cyc = b.declare_var(types::I32);
            let z = b.ins().iconst(types::I32, 0);
            b.def_var(cyc, z);
            let (used, written) = if regcache_on() { block_regs(ins) } else { (0, 0) };
            let mut rv = [None; 32];
            for r in 1..32 {
                if used >> r & 1 != 0 {
                    let v = b.declare_var(types::I64);
                    let x = b.ins().load(types::I64, fl, cpu, off_gpr(r));
                    b.def_var(v, x);
                    rv[r as usize] = Some(v);
                }
            }
            let head = b.create_block();
            b.ins().jump(head, &[]);
            b.switch_to_block(head);
            let mut e = Em { b: &mut b, ptr, fl, ctx: c, cpu, cyc, n: 0, exec: h.exec, cc, sig: None, start: va, head,
                links, targets: Vec::new(), idx, poll, dynx: false,
                vfw: h.vfw, vfr: h.vfr, cu1: false, rv,
                c2: h.c2, cu2: false,
                v0r: h.v0r, v0l: h.v0l, v0c: h.v0c,
                // a block that goes round inside starts a round with any of them changed
                dirty: if loops_to(va, ins) && !poll { written & used } else { 0 }, inside: Vec::new() };
            e.block(va, ins);
            targets = std::mem::take(&mut e.targets);
            dynx = e.dynx;
            b.seal_all_blocks();
            b.finalize(tcfg);
        }
        module.define_function(id, &mut ctx).expect("translate block");
        let size = ctx.compiled_code().map_or(0, |c| c.code_info().total_size as usize);
        module.clear_context(&mut ctx);
        module.finalize_definitions().expect("finalize block");
        let code = module.get_finalized_function(id);
        if let Ok(d) = std::env::var("EE_JIT_DUMP") {
            let b = unsafe { std::slice::from_raw_parts(code, size) };
            let _ = std::fs::write(format!("{d}_{va:08x}.bin"), b);
        }
        crate::common::perf_map::note(code, size, format_args!("ee_{va:08x}"));
        self.fctx = fctx;
        (unsafe { std::mem::transmute::<*const u8, BlockFn>(code) }, targets, dynx)
    }
}

struct Em<'a, 'b> {
    b: &'a mut FunctionBuilder<'b>,
    ptr: ir::Type,
    fl: MemFlagsData,
    ctx: Value,
    cpu: Value,
    /// cycles beyond one an instruction (from the interpreter's answers)
    cyc: Variable,
    /// instructions so far on this path
    n: u32,
    exec: usize,
    cc: CallConv,
    sig: Option<ir::SigRef>,
    /// the block's address and its first instruction's IR block (for loops)
    start: u32,
    head: ir::Block,
    /// the link cells (2) and the fixed exits given one so far
    links: usize,
    targets: Vec<u32>,
    /// this block's number
    idx: u32,
    /// a polling loop (see `polls`): it doesn't go round by itself, so the dispatcher can
    /// see it's waiting and skip the wait
    poll: bool,
    /// a register jump's exit uses the dynamic link cell
    dynx: bool,
    /// LQC2 / SQC2 helpers (`h_vf_write` / `h_vf_read`)
    vfw: usize,
    vfr: usize,
    /// COP1 usable was checked earlier in this block (it can't change within one)
    cu1: bool,
    /// `h_cop2`, and COP2 usable checked earlier in this block
    c2: usize,
    cu2: bool,
    /// VU0 FMAC macro ops inline: `h_vu0_ready`, the register layout (None: not inline),
    /// the op classifier
    v0r: usize,
    v0l: Option<Vu0Layout>,
    v0c: fn(u32) -> Option<(u8, u8, bool)>,
    /// GPRs held in variables (see `block_regs`), and those that may differ from memory
    /// on the paths emitted so far (code is emitted in program order)
    rv: [Option<Variable>; 32],
    dirty: u32,
    /// branch destinations inside this block (superblocks): their IR block and the
    /// instructions counted before them on the way through (`n` there)
    inside: Vec<(u32, ir::Block, u32)>,
}

impl Em<'_, '_> {
    fn c32(&mut self, v: u32) -> Value { self.b.ins().iconst(types::I32, v as i32 as i64) }
    fn c64(&mut self, v: u64) -> Value { self.b.ins().iconst(types::I64, v as i64) }
    fn g64(&mut self, r: u32) -> Value {
        if r == 0 { return self.c64(0); }
        if let Some(v) = self.rv[r as usize] { return self.b.use_var(v); }
        self.b.ins().load(types::I64, self.fl, self.cpu, off_gpr(r))
    }
    fn g32(&mut self, r: u32) -> Value {
        if r == 0 { return self.c32(0); }
        if let Some(v) = self.rv[r as usize] { let x = self.b.use_var(v); return self.b.ins().ireduce(types::I32, x); }
        self.b.ins().load(types::I32, self.fl, self.cpu, off_gpr(r))
    }
    fn s64(&mut self, r: u32, v: Value) {
        if r == 0 { return; }
        match self.rv[r as usize] {
            Some(x) => { self.b.def_var(x, v); self.dirty |= 1 << r; }
            None => { self.b.ins().store(self.fl, v, self.cpu, off_gpr(r)); }
        }
    }
    /// The cached GPRs that may have changed back to memory
    fn spill(&mut self) {
        for r in 1..32 {
            if self.dirty >> r & 1 != 0 {
                if let Some(x) = self.rv[r] { let v = self.b.use_var(x); self.b.ins().store(self.fl, v, self.cpu, off_gpr(r as u32)); }
            }
        }
    }
    /// One cached GPR back to memory (before a 128-bit read)
    fn spill1(&mut self, r: u32) {
        if self.dirty >> r & 1 != 0 {
            if let Some(x) = self.rv[r as usize] { let v = self.b.use_var(x); self.b.ins().store(self.fl, v, self.cpu, off_gpr(r)); }
        }
    }
    fn reload1(&mut self, r: u32) {
        if let Some(x) = self.rv[r as usize] { let v = self.b.ins().load(types::I64, self.fl, self.cpu, off_gpr(r)); self.b.def_var(x, v); }
    }
    /// a 32-bit result, sign-extended to 64
    fn s32(&mut self, r: u32, v: Value) {
        if r != 0 { let x = self.b.ins().sextend(types::I64, v); self.s64(r, x); }
    }
    fn bool64(&mut self, cc: Value) -> Value { self.b.ins().uextend(types::I64, cc) }

    /// The cycles this block took; added to the run's count
    /// (Every way out of the block comes here first: the GPRs go back to memory.)
    fn count(&mut self) -> Value {
        self.spill();
        let x = self.b.use_var(self.cyc);
        let x = self.b.ins().iadd_imm_u(x, self.n as i64);
        let o = ctx_off(std::mem::offset_of!(Ctx, cycles));
        let t = self.b.ins().load(types::I32, self.fl, self.ctx, o);
        let t = self.b.ins().iadd(t, x);
        self.b.ins().store(self.fl, t, self.ctx, o);
        x
    }

    /// Count the cycles and go back to the dispatcher
    fn ret(&mut self) {
        self.count();
        let z = self.b.ins().iconst(self.ptr, 0);
        self.b.ins().return_(&[z]);
    }

    /// The block ends normally: on to `pc`, back to the dispatcher
    fn finish(&mut self, pc: Value) { self.finish_link(pc, &[]); }

    /// The block ends normally at `pc`, which is one of `targets` (fixed addresses): go
    /// straight on through that exit's link cell if it can (see the module notes)
    fn finish_link(&mut self, pc: Value, targets: &[u32]) {
        self.b.ins().store(self.fl, pc, self.cpu, off_pc());
        let np = self.b.ins().iadd_imm_u(pc, 4);
        self.b.ins().store(self.fl, np, self.cpu, off_next_pc());
        if targets.is_empty() || !link_on() { self.ret(); return; }
        let took = self.count();
        let fl = self.fl;
        // back to the dispatcher, which can fill this block's cell for `pc`
        let back = self.b.create_block();
        for &t in targets {
            let k = match self.targets.iter().position(|&x| x == t) {
                Some(k) => k,
                None => { self.targets.push(t); self.targets.len() - 1 }
            };
            assert!(k < DYN, "a block has at most {DYN} fixed exits");
            let cell = self.b.ins().iconst(self.ptr, (self.links + k * std::mem::size_of::<Link>()) as i64);
            let at = self.b.ins().icmp_imm_u(IntCC::Equal, pc, t as i64);
            self.try_cell(cell, at, took, back);
        }
        self.b.ins().jump(back, &[]);
        self.b.switch_to_block(back);
        let me = self.c32(self.idx);
        self.b.ins().store(fl, me, self.ctx, ctx_off(std::mem::offset_of!(Ctx, last)));
        let z = self.b.ins().iconst(self.ptr, 0);
        self.b.ins().return_(&[z]);
    }

    /// Go on through link `cell` if `at` (this exit is the cell's) and its block is there
    /// and still valid, within the slice and timer budget; else fall through
    fn try_cell(&mut self, cell: Value, at: Value, took: Value, back: ir::Block) {
        let fl = self.fl;
        let (this, next) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(at, this, &[], next, &[]);
        self.b.switch_to_block(this);
        let f = self.b.ins().load(self.ptr, fl, cell, std::mem::offset_of!(Link, f) as i32);
        let check = self.b.create_block();
        self.b.ins().brif(f, check, &[], back, &[]);
        self.b.switch_to_block(check);
        // the target's code unchanged, within the slice / timer, no interpreted load / store?
        let gp = self.b.ins().load(self.ptr, fl, cell, std::mem::offset_of!(Link, genp) as i32);
        let want = self.b.ins().load(types::I32, fl, cell, std::mem::offset_of!(Link, pgen) as i32);
        let g = self.b.ins().load(types::I32, fl, gp, 0);
        let same = self.b.ins().icmp(IntCC::Equal, g, want);
        let oc = ctx_off(std::mem::offset_of!(Ctx, chain));
        let left = self.b.ins().load(types::I32, fl, self.ctx, oc);
        let more = self.b.ins().icmp(IntCC::UnsignedLessThan, took, left);
        let nc = self.b.ins().load(types::I32, fl, self.ctx, ctx_off(std::mem::offset_of!(Ctx, nochain)));
        let free = self.b.ins().icmp_imm_u(IntCC::Equal, nc, 0);
        let ok = self.b.ins().band(same, more);
        let ok = self.b.ins().band(ok, free);
        let hop = self.b.create_block();
        self.b.ins().brif(ok, hop, &[], back, &[]);
        self.b.switch_to_block(hop);
        // the next block's budgets are what's left
        let rest = self.b.ins().isub(left, took);
        self.b.ins().store(fl, rest, self.ctx, oc);
        let ob = ctx_off(std::mem::offset_of!(Ctx, budget));
        let bud = self.b.ins().load(types::I32, fl, self.ctx, ob);
        let over = self.b.ins().icmp(IntCC::UnsignedLessThan, bud, took);
        let bl = self.b.ins().isub(bud, took);
        let z32 = self.c32(0);
        let bl = self.b.ins().select(over, z32, bl);
        self.b.ins().store(fl, bl, self.ctx, ob);
        let oh = ctx_off(std::mem::offset_of!(Ctx, hops));
        let h = self.b.ins().load(types::I32, fl, self.ctx, oh);
        let h = self.b.ins().iadd_imm_u(h, 1);
        self.b.ins().store(fl, h, self.ctx, oh);
        self.b.ins().return_(&[f]);
        self.b.switch_to_block(next);
    }

    /// A JR / JALR's end at `pc` (a register's value): on through the dynamic link cell
    /// when `pc` is its last destination
    fn finish_dyn(&mut self, pc: Value) {
        self.b.ins().store(self.fl, pc, self.cpu, off_pc());
        let np = self.b.ins().iadd_imm_u(pc, 4);
        self.b.ins().store(self.fl, np, self.cpu, off_next_pc());
        if !link_on() { self.ret(); return; }
        self.dynx = true;
        let took = self.count();
        let fl = self.fl;
        let back = self.b.create_block();
        let cell = self.b.ins().iconst(self.ptr, (self.links + DYN * std::mem::size_of::<Link>()) as i64);
        let cpc = self.b.ins().load(types::I32, fl, cell, std::mem::offset_of!(Link, pc) as i32);
        let at = self.b.ins().icmp(IntCC::Equal, pc, cpc);
        self.try_cell(cell, at, took, back);
        self.b.ins().jump(back, &[]);
        self.b.switch_to_block(back);
        let me = self.c32(self.idx);
        self.b.ins().store(fl, me, self.ctx, ctx_off(std::mem::offset_of!(Ctx, last)));
        let z = self.b.ins().iconst(self.ptr, 0);
        self.b.ins().return_(&[z]);
    }

    /// The end of a branch to `pc`, which can be the block's own start (`to`, the
    /// destination if taken): then round again while within the budget
    fn finish_to(&mut self, pc: Value, to: Option<u32>, targets: &[u32]) {
        let back = to.and_then(|t| self.inside.iter().find(|x| x.0 == t).copied());
        if let Some((t, blk, at)) = back.filter(|_| !self.poll) {
            let x = self.b.use_var(self.cyc);
            let total = self.b.ins().iadd_imm_u(x, self.n as i64);
            let bud = self.b.ins().load(types::I32, self.fl, self.ctx, ctx_off(std::mem::offset_of!(Ctx, budget)));
            let more = self.b.ins().icmp(IntCC::UnsignedLessThan, total, bud);
            let here = self.b.ins().icmp_imm_u(IntCC::Equal, pc, t as i64);
            let go = self.b.ins().band(more, here);
            let (back, out) = (self.b.create_block(), self.b.create_block());
            self.b.ins().brif(go, back, &[], out, &[]);
            self.b.switch_to_block(back);
            // (the round's cycles so far; the target's own count starts at `at`)
            let c = self.b.ins().iadd_imm_s(total, -(at as i64));
            self.b.def_var(self.cyc, c);
            self.b.ins().jump(blk, &[]);
            self.b.switch_to_block(out);
        }
        self.finish_link(pc, targets);
    }

    /// A taken side branch (not the block's last) to `t`: on inside the block when `t`
    /// is in it (going back only within the budget), else out through a link cell
    fn side_exit(&mut self, t: u32, here: usize, at_of: &[u32]) {
        let inside = self.inside.iter().find(|x| x.0 == t).copied();
        match inside {
            Some((_, blk, at)) if (t.wrapping_sub(self.start) / 4) as usize > here => {
                // forward: the instructions skipped aren't counted
                let x = self.b.use_var(self.cyc);
                let c = self.b.ins().iadd_imm_s(x, self.n as i64 - at as i64);
                self.b.def_var(self.cyc, c);
                self.b.ins().jump(blk, &[]);
            }
            Some(_) => {
                let tv = self.c32(t);
                self.finish_to(tv, Some(t), &[t]);
            }
            None => {
                let tv = self.c32(t);
                self.finish_link(tv, &[t]);
            }
        }
        let _ = at_of;
    }

    /// A conditional branch the block runs on past (see `side_branch`): its delay slot
    /// (when it runs), then out (or round) if taken
    fn side(&mut self, pc: u32, i: u32, slot: u32, here: usize, at_of: &[u32]) {
        let op = i >> 26;
        let (rs, rt) = (i >> 21 & 31, i >> 16 & 31);
        let rel = pc.wrapping_add(4).wrapping_add(((i as i16 as i32) << 2) as u32);
        let after = pc.wrapping_add(8);
        let c = match op {
            0x01 => {
                let a = self.g64(rs);
                let cc = if rt & 1 == 0 { IntCC::SignedLessThan } else { IntCC::SignedGreaterThanOrEqual };
                self.b.ins().icmp_imm_s(cc, a, 0)
            }
            _ => {
                let a = self.g64(rs);
                match op & 3 {
                    0 => { let b = self.g64(rt); self.b.ins().icmp(IntCC::Equal, a, b) }
                    1 => { let b = self.g64(rt); self.b.ins().icmp(IntCC::NotEqual, a, b) }
                    2 => self.b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, a, 0),
                    _ => self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, a, 0),
                }
            }
        };
        self.n += 1;
        let spc = pc.wrapping_add(4);
        let (yes, no) = (self.b.create_block(), self.b.create_block());
        if likely(i) {
            self.b.ins().brif(c, yes, &[], no, &[]);
            self.b.switch_to_block(yes);
            let n = self.n;
            let d = self.c32(rel);
            self.one(spc, slot, d, true);
            self.side_exit(rel, pc.wrapping_sub(self.start) as usize / 4, at_of);
            self.n = n;
        } else {
            let (d, a) = (self.c32(rel), self.c32(after));
            let next = self.b.ins().select(c, d, a);
            self.one(spc, slot, next, true);
            self.b.ins().brif(c, yes, &[], no, &[]);
            self.b.switch_to_block(yes);
            self.side_exit(rel, here, at_of);
        }
        self.b.switch_to_block(no);
    }

    /// The interpreter runs `i` (already counted in `n`); stop if the flow changed
    fn exec(&mut self, pc: u32, i: u32, expect: Value, slot: bool) {
        let sig = match self.sig {
            Some(s) => s,
            None => {
                let mut s = ir::Signature::new(self.cc);
                s.params.push(AbiParam::new(self.ptr));
                for _ in 0..4 { s.params.push(AbiParam::new(types::I32)); }
                s.returns.push(AbiParam::new(types::I32));
                let s = self.b.import_signature(s);
                self.sig = Some(s);
                s
            }
        };
        let f = self.b.ins().iconst(self.ptr, self.exec as i64);
        let (a, b, d) = (self.c32(pc), self.c32(i), self.c32(slot as u32));
        // all back to memory and read again after: no register value lives across the
        // call (the host has few registers a call keeps)
        self.spill();
        let call = self.b.ins().call_indirect(sig, f, &[self.ctx, a, b, expect, d]);
        let r = self.b.inst_results(call)[0];
        for r in 1..32 { self.reload1(r); }
        let n = self.b.ins().band_imm_u(r, 0xFFFF);
        let n = self.b.ins().iadd_imm_s(n, -1);
        let old = self.b.use_var(self.cyc);
        let sum = self.b.ins().iadd(old, n);
        self.b.def_var(self.cyc, sum);
        let ex = self.b.ins().band_imm_u(r, EXIT as i64);
        let (out, on) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(ex, out, &[], on, &[]);
        self.b.switch_to_block(out);
        self.ret();
        self.b.switch_to_block(on);
    }

    fn block(&mut self, va: u32, ins: &[u32]) {
        // the instructions counted before each one on the way through (a likely branch's
        // slot isn't on it), and the branch destinations inside the block
        let mut at_of = vec![0u32; ins.len() + 1];
        let mut slot = vec![false; ins.len()];
        let mut n = 0;
        let mut k = 0;
        while k < ins.len() {
            at_of[k] = n;
            n += 1;
            if kind(ins[k]) == K::Branch && k + 1 < ins.len() {
                slot[k + 1] = true;
                at_of[k + 1] = n;
                let last = k + 2 >= ins.len();
                if last || !likely(ins[k]) { n += 1; }
                k += 2;
            } else { k += 1; }
        }
        at_of[ins.len()] = n;
        self.inside.push((va, self.head, 0));
        if super_on() {
            for (k, &i) in ins.iter().enumerate() {
                if kind(i) != K::Branch || slot[k] { continue; }
                let Some(t) = side_branch(va.wrapping_add(4 * k as u32), i) else { continue };
                let d = t.wrapping_sub(va);
                let kt = (d / 4) as usize;
                if d % 4 != 0 || kt == 0 || kt >= ins.len() || slot[kt] || kt == k + 1 { continue; }
                if self.inside.iter().any(|x| x.0 == t) { continue; }
                let blk = self.b.create_block();
                self.inside.push((t, blk, at_of[kt]));
            }
        }
        let mut k = 0;
        while k < ins.len() {
            let pc = va.wrapping_add(4 * k as u32);
            let i = ins[k];
            if k > 0 {
                if let Some(&(_, blk, _)) = self.inside.iter().find(|x| x.0 == pc) {
                    self.b.ins().jump(blk, &[]);
                    self.b.switch_to_block(blk);
                }
            }
            debug_assert_eq!(self.n, at_of[k], "count at {pc:08X}");
            match kind(i) {
                K::Branch if k + 2 < ins.len() => {
                    self.side(pc, i, ins[k + 1], k, &at_of);
                    k += 2;
                    continue;
                }
                K::Branch => { self.branch(pc, i, ins[k + 1]); return; }
                K::End => {
                    self.n += 1;
                    let ex = self.c32(pc.wrapping_add(4));
                    self.exec(pc, i, ex, false);
                    let next = self.c32(pc.wrapping_add(4));
                    self.finish(next);
                    return;
                }
                _ => { let ex = self.c32(pc.wrapping_add(4)); self.one(pc, i, ex, false); }
            }
            k += 1;
        }
        let to = va.wrapping_add(4 * ins.len() as u32);
        let end = self.c32(to);
        self.finish_link(end, &[to]);
    }

    /// An instruction that isn't a branch; `expect` is the PC after it
    fn one(&mut self, pc: u32, i: u32, expect: Value, slot: bool) {
        self.n += 1;
        match kind(i) {
            K::Alu => self.alu(i),
            K::Mem => self.mem(pc, i, expect, slot),
            K::Exec if i >> 26 == 0x11 && !(cop1_off()) => self.cop1(pc, i, expect, slot),
            K::Exec if i >> 26 == 0x12 && !(cop2_off()) => self.cop2(pc, i, expect, slot),
            K::Exec if !muldiv_off() && self.muldiv(i) => {}
            K::Exec if !addo_off() && self.addo(pc, i, expect, slot) => {}
            K::Exec if i >> 26 == 0x10 && !mfc0_off() && self.mfc0(pc, i, expect, slot) => {}
            K::Exec if i >> 26 == 0x1C && !mmi_off() && self.mmi(i) => {}
            K::Exec if !sa_off() && self.sa_ops(i) => {}
            _ => self.exec(pc, i, expect, slot),
        }
    }

    /// Call a helper (no result)
    fn call_ptr(&mut self, f: usize, params: &[ir::Type], args: &[Value]) {
        let mut s = ir::Signature::new(self.cc);
        for &t in params { s.params.push(AbiParam::new(t)); }
        let sr = self.b.import_signature(s);
        let fv = self.b.ins().iconst(self.ptr, f as i64);
        self.b.ins().call_indirect(sr, fv, args);
    }

    /// MFC0 translated (not Random): the register, Cause with the interrupt lines, Count
    /// with the cycles so far in this run (the run's own are added at its end). COP0
    /// unusable: the interpreter raises the exception
    fn mfc0(&mut self, pc: u32, i: u32, expect: Value, slot: bool) -> bool {
        let (rt, rd) = (i >> 16 & 31, i >> 11 & 31 as u32);
        if rd as usize == super::RANDOM { return false; }
        // usable: kernel mode (EXL / ERL, or KSU 0) or Status.CU0
        let st = self.b.ins().load(types::I32, self.fl, self.cpu, off_status());
        let xl = self.b.ins().band_imm_u(st, (ST_EXL | ST_ERL | 1 << 28) as i64);
        let ksu = self.b.ins().band_imm_u(st, 0x18);
        let k0 = self.b.ins().icmp_imm_u(IntCC::Equal, ksu, 0);
        let k0 = self.b.ins().uextend(types::I32, k0);
        let ok = self.b.ins().bor(xl, k0);
        let (no, go) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(no);
        self.b.ins().brif(ok, go, &[], no, &[]);
        self.b.switch_to_block(no);
        self.exec(pc, i, expect, slot);
        self.ret();
        self.b.switch_to_block(go);
        let off = |r: usize| (std::mem::offset_of!(R5900, cop0) + 4 * r) as i32;
        let v = self.b.ins().load(types::I32, self.fl, self.cpu, off(rd as usize));
        let v = match rd as usize {
            super::COUNT => {
                let done = self.b.ins().load(types::I32, self.fl, self.ctx, ctx_off(std::mem::offset_of!(Ctx, cycles)));
                let c = self.b.use_var(self.cyc);
                let v = self.b.ins().iadd(v, done);
                let v = self.b.ins().iadd(v, c);
                self.b.ins().iadd_imm_u(v, (self.n - 1) as i64)
            }
            super::CAUSE => {
                let irq = self.b.ins().load(types::I32, self.fl, self.cpu, std::mem::offset_of!(R5900, irq) as i32);
                self.b.ins().bor(v, irq)
            }
            _ => v,
        };
        self.s32(rt, v);
        true
    }

    /// ADDI / DADDI / ADD / SUB / DADD / DSUB translated: the sum, or on signed overflow
    /// the interpreter (which raises the exception and leaves the register)
    fn addo(&mut self, pc: u32, i: u32, expect: Value, slot: bool) -> bool {
        let (rs, rt, rd) = (i >> 21 & 31, i >> 16 & 31, i >> 11 & 31);
        let imm = i as i16 as i64;
        // (64 bits, subtract, destination)
        let (wide, sub, dst) = match (i >> 26, i & 0x3F) {
            (0x08, _) => (false, false, rt),
            (0x18, _) => (true, false, rt),
            (0x00, 0x20) => (false, false, rd), (0x00, 0x22) => (false, true, rd),
            (0x00, 0x2C) => (true, false, rd), (0x00, 0x2E) => (true, true, rd),
            _ => return false,
        };
        let imm_form = i >> 26 != 0;
        let (a, b) = if wide {
            let a = self.g64(rs);
            let b = if imm_form { self.c64(imm as u64) } else { self.g64(rt) };
            (a, b)
        } else {
            let a = self.g32(rs);
            let b = if imm_form { self.c32(imm as u32) } else { self.g32(rt) };
            (a, b)
        };
        let (v, of) = if sub { self.b.ins().ssub_overflow(a, b) } else { self.b.ins().sadd_overflow(a, b) };
        let (no, go) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(no);
        self.b.ins().brif(of, no, &[], go, &[]);
        self.b.switch_to_block(no);
        self.exec(pc, i, expect, slot);
        self.ret();
        self.b.switch_to_block(go);
        if wide { self.s64(dst, v); } else { self.s32(dst, v); }
        true
    }

    /// MFSA / MTSA / MTSAB / MTSAH, QFSRV and the MMI lane shifts by an immediate
    /// (PSLLH / PSRLH / PSRAH / PSLLW / PSRLW / PSRAW) translated: true
    fn sa_ops(&mut self, i: u32) -> bool {
        let (rs, rt, rd, sa) = (i >> 21 & 31, i >> 16 & 31, i >> 11 & 31, i >> 6 & 31);
        let osa = std::mem::offset_of!(R5900, sa) as i32;
        match (i >> 26, i & 0x3F) {
            (0x00, 0x28) => {                                                    // MFSA
                let v = self.b.ins().load(types::I32, self.fl, self.cpu, osa);
                let v = self.b.ins().uextend(types::I64, v);
                self.s64(rd, v);
            }
            (0x00, 0x29) => {                                                    // MTSA
                let v = self.g32(rs);
                let v = self.b.ins().band_imm_u(v, 0xF);
                self.b.ins().store(self.fl, v, self.cpu, osa);
            }
            (0x01, _) if rt == 0x18 || rt == 0x19 => {                           // MTSAB / MTSAH
                let v = self.g32(rs);
                let v = self.b.ins().bxor_imm_u(v, (i & 0xFFFF) as i64);
                let v = if rt == 0x18 { self.b.ins().band_imm_u(v, 0xF) } else {
                    let v = self.b.ins().band_imm_u(v, 7);
                    self.b.ins().ishl_imm_u(v, 1)
                };
                self.b.ins().store(self.fl, v, self.cpu, osa);
            }
            (0x1C, 0x28) if sa == 0x1B => {                                      // QFSRV: (rs:rt) >> SA bytes
                if rd == 0 { return true; }
                self.spill1(rs);
                self.spill1(rt);
                let le = self.fl.with_endianness(ir::Endianness::Little);
                let x = self.b.ins().load(types::I128, le, self.cpu, off_gpr(rs));
                let y = self.b.ins().load(types::I128, le, self.cpu, off_gpr(rt));
                let s = self.b.ins().load(types::I32, self.fl, self.cpu, osa);
                let s = self.b.ins().ishl_imm_u(s, 3);
                let s64 = self.b.ins().uextend(types::I64, s);
                let hi = self.b.ins().ushr(y, s64);
                let n = self.c64(128);
                let back = self.b.ins().isub(n, s64);
                let lo = self.b.ins().ishl(x, back);
                let v = self.b.ins().bor(hi, lo);
                let z = self.b.ins().icmp_imm_u(IntCC::Equal, s, 0);
                let v = self.b.ins().select(z, y, v);
                self.b.ins().store(le, v, self.cpu, off_gpr(rd));
                self.reload1(rd);
            }
            (0x1C, f @ (0x34 | 0x36 | 0x37 | 0x3C | 0x3E | 0x3F)) => {
                if rd == 0 { return true; }
                let half = f < 0x38;
                let (ty, n) = if half { (types::I16X8, (sa & 15) as i64) } else { (types::I32X4, sa as i64) };
                let y = self.gvec(rt);
                let v = self.vt(ty, y);
                let v = match f & 7 {
                    4 => self.b.ins().ishl_imm_u(v, n),
                    6 => self.b.ins().ushr_imm_u(v, n),
                    _ => self.b.ins().sshr_imm_u(v, n),
                };
                let v = self.vt(types::I8X16, v);
                self.b.ins().store(self.fl.with_endianness(ir::Endianness::Little), v, self.cpu, off_gpr(rd));
                self.reload1(rd);
            }
            _ => return false,
        }
        true
    }

    // ---------------------------------------------------------------- HI / LO (as mod.rs)

    /// MULT / MULTU / DIV / DIVU, MADD / MADDU, their "1" forms (second pipeline: HI / LO's
    /// upper halves) and MFHI1 / MTHI1 / MFLO1 / MTLO1 translated: true. Same results and
    /// cycles as the interpreter (MULT / MADD 2, DIV 4)
    fn muldiv(&mut self, i: u32) -> bool {
        let (rs, rt, rd) = (i >> 21 & 31, i >> 16 & 31, i >> 11 & 31);
        let f = i & 0x3F;
        // (half, what: 0 mult, 1 madd, 2 div, 3 MFHI1, 4 MTHI1, 5 MFLO1, 6 MTLO1; signed)
        let (half, what, signed) = match (i >> 26, f) {
            (0x00, 0x18) => (0, 0, true), (0x00, 0x19) => (0, 0, false),
            (0x00, 0x1A) => (0, 2, true), (0x00, 0x1B) => (0, 2, false),
            (0x1C, 0x00) => (0, 1, true), (0x1C, 0x01) => (0, 1, false),
            (0x1C, 0x10) => (1, 3, false), (0x1C, 0x11) => (1, 4, false),
            (0x1C, 0x12) => (1, 5, false), (0x1C, 0x13) => (1, 6, false),
            (0x1C, 0x18) => (1, 0, true), (0x1C, 0x19) => (1, 0, false),
            (0x1C, 0x1A) => (1, 2, true), (0x1C, 0x1B) => (1, 2, false),
            (0x1C, 0x20) => (1, 1, true), (0x1C, 0x21) => (1, 1, false),
            _ => return false,
        };
        let (ohi, olo) = (off_hi() + 8 * half, off_lo() + 8 * half);
        match what {
            3 | 5 => { let v = self.b.ins().load(types::I64, self.fl, self.cpu, if what == 3 { ohi } else { olo }); self.s64(rd, v); return true; }
            4 | 6 => { let v = self.g64(rs); self.b.ins().store(self.fl, v, self.cpu, if what == 4 { ohi } else { olo }); return true; }
            _ => {}
        }
        let (a, b) = (self.g32(rs), self.g32(rt));
        let (lo, hi, extra) = if what == 2 {
            let z = self.b.ins().icmp_imm_u(IntCC::Equal, b, 0);
            let one = self.c32(1);
            if signed {
                // (divisor 1 where the host would trap: 0, and 8000_0000 / -1, whose
                // answer, 8000_0000 remainder 0, that gives)
                let nmin = self.b.ins().icmp_imm_u(IntCC::Equal, a, i32::MIN as i64);
                let m1 = self.b.ins().icmp_imm_u(IntCC::Equal, b, -1);
                let ov = self.b.ins().band(nmin, m1);
                let bad = self.b.ins().bor(z, ov);
                let d = self.b.ins().select(bad, one, b);
                let (q, r) = (self.b.ins().sdiv(a, d), self.b.ins().srem(a, d));
                // by zero: LO = -1 (1 for a negative dividend), HI = the dividend
                let neg = self.b.ins().icmp_imm_u(IntCC::SignedLessThan, a, 0);
                let (p1, m1v) = (self.c32(1), self.c32(-1i32 as u32));
                let qz = self.b.ins().select(neg, p1, m1v);
                (self.b.ins().select(z, qz, q), self.b.ins().select(z, a, r), 3)
            } else {
                let d = self.b.ins().select(z, one, b);
                let (q, r) = (self.b.ins().udiv(a, d), self.b.ins().urem(a, d));
                let all = self.c32(u32::MAX);
                (self.b.ins().select(z, all, q), self.b.ins().select(z, a, r), 3)
            }
        } else {
            let (x, y) = if signed { (self.b.ins().sextend(types::I64, a), self.b.ins().sextend(types::I64, b)) }
                else { (self.b.ins().uextend(types::I64, a), self.b.ins().uextend(types::I64, b)) };
            let mut p = self.b.ins().imul(x, y);
            if what == 1 {
                let h = self.b.ins().load(types::I64, self.fl, self.cpu, ohi);
                let l = self.b.ins().load(types::I64, self.fl, self.cpu, olo);
                let h = self.b.ins().ishl_imm_u(h, 32);
                let l = self.b.ins().band_imm_u(l, 0xFFFF_FFFF);
                let acc = self.b.ins().bor(h, l);
                p = self.b.ins().iadd(acc, p);
            }
            let l = self.b.ins().ireduce(types::I32, p);
            let h = self.b.ins().ushr_imm_u(p, 32);
            let h = self.b.ins().ireduce(types::I32, h);
            if what == 0 || what == 1 { self.s32(rd, l); }
            (l, h, 1)
        };
        let (lo, hi) = (self.b.ins().sextend(types::I64, lo), self.b.ins().sextend(types::I64, hi));
        self.b.ins().store(self.fl, lo, self.cpu, olo);
        self.b.ins().store(self.fl, hi, self.cpu, ohi);
        let old = self.b.use_var(self.cyc);
        let sum = self.b.ins().iadd_imm_u(old, extra);
        self.b.def_var(self.cyc, sum);
        true
    }

    // ---------------------------------------------------------------- MMI (as mmi.rs)

    fn gvec(&mut self, r: u32) -> Value {
        self.spill1(r);
        self.b.ins().load(types::I8X16, self.fl.with_endianness(ir::Endianness::Little), self.cpu, off_gpr(r))
    }
    fn sh(&mut self, a: Value, b: Value, m: [u8; 16]) -> Value {
        let imm = self.b.func.dfg.immediates.push(ir::ConstantData::from(m.to_vec()));
        self.b.ins().shuffle(a, b, imm)
    }
    fn vt(&mut self, ty: ir::Type, v: Value) -> Value { self.b.ins().bitcast(ty, MemFlagsData::new().with_endianness(ir::Endianness::Little), v) }

    /// A parallel (MMI0-3) instruction translated, if it's one of the common ones: true
    fn mmi(&mut self, i: u32) -> bool {
        let (rs, rt, rd, sa) = (i >> 21 & 31, i >> 16 & 31, i >> 11 & 31, i >> 6 & 31);
        let f = i & 0x3F;
        // lane sizes: words / halfwords / bytes (as byte indexes for shuffles)
        let wsh = |w: [u8; 4]| -> [u8; 16] { core::array::from_fn(|k| w[k / 4] * 4 + (k % 4) as u8) };
        let hsh = |h: [u8; 8]| -> [u8; 16] { core::array::from_fn(|k| h[k / 2] * 2 + (k % 2) as u8) };
        #[derive(Clone, Copy)]
        enum Op { Bin(u8, ir::Type), Sh([u8; 16]), Un([u8; 16]), And, Xor, Or, Nor }
        use types::{I16X8, I32X4, I8X16};
        // Bin: 0 add, 1 sub, 2 sadd_sat, 3 ssub_sat, 4 uadd_sat, 5 usub_sat, 6 cgt, 7 ceq, 8 smax, 9 smin
        // (Sh: shuffle(rt, rs); Un: shuffle of rt alone)
        if !mmi_mul_off() {
            match (f, sa) {
                (0x09, 0x10 | 0x14 | 0x1C) => { self.pmulth(i, sa); return true; }
                (0x30, 0 | 1 | 3 | 4) => { self.pmfhl(rd, sa); return true; }
                _ => {}
            }
        }
        let op = match (f, sa) {
            (0x08, 0x00) => Op::Bin(0, I32X4), (0x08, 0x01) => Op::Bin(1, I32X4),
            (0x08, 0x02) => Op::Bin(6, I32X4), (0x08, 0x03) => Op::Bin(8, I32X4),
            (0x08, 0x04) => Op::Bin(0, I16X8), (0x08, 0x05) => Op::Bin(1, I16X8),
            (0x08, 0x06) => Op::Bin(6, I16X8), (0x08, 0x07) => Op::Bin(8, I16X8),
            (0x08, 0x08) => Op::Bin(0, I8X16), (0x08, 0x09) => Op::Bin(1, I8X16),
            (0x08, 0x0A) => Op::Bin(6, I8X16),
            (0x08, 0x12) => Op::Sh(wsh([0, 4, 1, 5])),                                    // PEXTLW
            (0x08, 0x13) => Op::Sh(wsh([0, 2, 4, 6])),                                    // PPACW
            (0x08, 0x14) => Op::Bin(2, I16X8), (0x08, 0x15) => Op::Bin(3, I16X8),
            (0x08, 0x16) => Op::Sh(hsh([0, 8, 1, 9, 2, 10, 3, 11])),                      // PEXTLH
            (0x08, 0x17) => Op::Sh(hsh([0, 2, 4, 6, 8, 10, 12, 14])),                     // PPACH
            (0x08, 0x18) => Op::Bin(2, I8X16), (0x08, 0x19) => Op::Bin(3, I8X16),
            (0x08, 0x1A) => Op::Sh(core::array::from_fn(|k| if k & 1 == 0 { (k / 2) as u8 } else { 16 + (k / 2) as u8 })),  // PEXTLB
            (0x08, 0x1B) => Op::Sh(core::array::from_fn(|k| if k < 8 { 2 * k as u8 } else { 16 + 2 * (k - 8) as u8 })),     // PPACB
            (0x28, 0x02) => Op::Bin(7, I32X4), (0x28, 0x03) => Op::Bin(9, I32X4),
            (0x28, 0x06) => Op::Bin(7, I16X8), (0x28, 0x07) => Op::Bin(9, I16X8),
            (0x28, 0x0A) => Op::Bin(7, I8X16),
            (0x28, 0x12) => Op::Sh(wsh([2, 6, 3, 7])),                                    // PEXTUW
            (0x28, 0x14) => Op::Bin(4, I16X8), (0x28, 0x15) => Op::Bin(5, I16X8),
            (0x28, 0x16) => Op::Sh(hsh([4, 12, 5, 13, 6, 14, 7, 15])),                    // PEXTUH
            (0x28, 0x18) => Op::Bin(4, I8X16), (0x28, 0x19) => Op::Bin(5, I8X16),
            (0x28, 0x1A) => Op::Sh(core::array::from_fn(|k| if k & 1 == 0 { 8 + (k / 2) as u8 } else { 24 + (k / 2) as u8 })), // PEXTUB
            (0x09, 0x0E) => Op::Sh(wsh([0, 1, 4, 5])),                                    // PCPYLD
            (0x09, 0x12) => Op::And, (0x09, 0x13) => Op::Xor,
            (0x09, 0x1A) => Op::Un(hsh([2, 1, 0, 3, 6, 5, 4, 7])),                        // PEXEH
            (0x09, 0x1B) => Op::Un(hsh([3, 2, 1, 0, 7, 6, 5, 4])),                        // PREVH
            (0x09, 0x1E) => Op::Un(wsh([2, 1, 0, 3])),                                    // PEXEW
            (0x09, 0x1F) => Op::Un(wsh([1, 2, 0, 3])),                                    // PROT3W
            (0x29, 0x0E) => Op::Sh(wsh([6, 7, 2, 3])),                                    // PCPYUD
            (0x29, 0x12) => Op::Or, (0x29, 0x13) => Op::Nor,
            (0x29, 0x1A) => Op::Un(hsh([0, 2, 1, 3, 4, 6, 5, 7])),                        // PEXCH
            (0x29, 0x1B) => Op::Un(hsh([0, 0, 0, 0, 4, 4, 4, 4])),                        // PCPYH
            (0x29, 0x1E) => Op::Un(wsh([0, 2, 1, 3])),                                    // PEXCW
            _ => return false,
        };
        if rd == 0 { return true; }
        let (x, y) = (self.gvec(rs), self.gvec(rt));
        let v = match op {
            Op::Sh(m) => self.sh(y, x, m),
            Op::Un(m) => self.sh(y, y, m),
            Op::And => self.b.ins().band(x, y),
            Op::Xor => self.b.ins().bxor(x, y),
            Op::Or => self.b.ins().bor(x, y),
            Op::Nor => { let o = self.b.ins().bor(x, y); self.b.ins().bnot(o) }
            Op::Bin(k, ty) => {
                let (a, b) = (self.vt(ty, x), self.vt(ty, y));
                let r = match k {
                    0 => self.b.ins().iadd(a, b),
                    1 => self.b.ins().isub(a, b),
                    2 => self.b.ins().sadd_sat(a, b),
                    3 => self.b.ins().ssub_sat(a, b),
                    4 => self.b.ins().uadd_sat(a, b),
                    5 => self.b.ins().usub_sat(a, b),
                    6 => self.b.ins().icmp(IntCC::SignedGreaterThan, a, b),
                    7 => self.b.ins().icmp(IntCC::Equal, a, b),
                    8 => self.b.ins().smax(a, b),
                    _ => self.b.ins().smin(a, b),
                };
                self.vt(I8X16, r)
            }
        };
        self.b.ins().store(self.fl.with_endianness(ir::Endianness::Little), v, self.cpu, off_gpr(rd));
        self.reload1(rd);
        true
    }

    /// PMADDH / PMSUBH / PMULTH: the 8 halfword products (i16 × i16) into LO / HI words
    /// as mmi.rs lays them out (products 0 1 4 5 → LO, 2 3 6 7 → HI), added / subtracted /
    /// replacing; rd = LO0 HI0 LO2 HI2; 3 cycles
    fn pmulth(&mut self, i: u32, sa: u32) {
        use types::{I16X8, I32X4, I8X16};
        let (rs, rt, rd) = (i >> 21 & 31, i >> 16 & 31, i >> 11 & 31);
        let (x, y) = (self.gvec(rs), self.gvec(rt));
        let (a, b) = (self.vt(I16X8, x), self.vt(I16X8, y));
        let (al, ah) = (self.b.ins().swiden_low(a), self.b.ins().swiden_high(a));
        let (bl, bh) = (self.b.ins().swiden_low(b), self.b.ins().swiden_high(b));
        let (p0, p1) = (self.b.ins().imul(al, bl), self.b.ins().imul(ah, bh));
        let (p0, p1) = (self.vt(I8X16, p0), self.vt(I8X16, p1));
        let w = |l: [u8; 4]| -> [u8; 16] { core::array::from_fn(|k| l[k / 4] * 4 + (k % 4) as u8) };
        let mut lo = self.sh(p0, p1, w([0, 1, 4, 5]));
        let mut hi = self.sh(p0, p1, w([2, 3, 6, 7]));
        let le = self.fl.with_endianness(ir::Endianness::Little);
        if sa != 0x1C {
            let ol = self.b.ins().load(I32X4, le, self.cpu, off_lo());
            let oh = self.b.ins().load(I32X4, le, self.cpu, off_hi());
            let (l, h) = (self.vt(I32X4, lo), self.vt(I32X4, hi));
            let (l, h) = if sa == 0x10 { (self.b.ins().iadd(ol, l), self.b.ins().iadd(oh, h)) }
                else { (self.b.ins().isub(ol, l), self.b.ins().isub(oh, h)) };
            lo = self.vt(I8X16, l);
            hi = self.vt(I8X16, h);
        }
        self.b.ins().store(le, lo, self.cpu, off_lo());
        self.b.ins().store(le, hi, self.cpu, off_hi());
        if rd != 0 {
            let v = self.sh(lo, hi, w([0, 4, 2, 6]));
            self.b.ins().store(le, v, self.cpu, off_gpr(rd));
            self.reload1(rd);
        }
        let old = self.b.use_var(self.cyc);
        let sum = self.b.ins().iadd_imm_u(old, 2);
        self.b.def_var(self.cyc, sum);
    }

    /// PMFHL.LW / UW / LH / SH (sa 0 / 1 / 3 / 4; SLW stays interpreted)
    fn pmfhl(&mut self, rd: u32, sa: u32) {
        use types::{I32X4, I8X16};
        if rd == 0 { return; }
        let le = self.fl.with_endianness(ir::Endianness::Little);
        let l = self.b.ins().load(I8X16, le, self.cpu, off_lo());
        let h = self.b.ins().load(I8X16, le, self.cpu, off_hi());
        let w = |l: [u8; 4]| -> [u8; 16] { core::array::from_fn(|k| l[k / 4] * 4 + (k % 4) as u8) };
        let hh = |x: [u8; 8]| -> [u8; 16] { core::array::from_fn(|k| x[k / 2] * 2 + (k % 2) as u8) };
        let v = match sa {
            0 => self.sh(l, h, w([0, 4, 2, 6])),
            1 => self.sh(l, h, w([1, 5, 3, 7])),
            // LH: halfwords LO0 LO2 HI0 HI2 LO4 LO6 HI4 HI6 (HI's halfwords from 8)
            3 => self.sh(l, h, hh([0, 2, 8, 10, 4, 6, 12, 14])),
            _ => {
                // SH: each word saturated to 16 bits: LO0 LO1 HI0 HI1 LO2 LO3 HI2 HI3
                let a = self.sh(l, h, w([0, 1, 4, 5]));
                let b = self.sh(l, h, w([2, 3, 6, 7]));
                let (a, b) = (self.vt(I32X4, a), self.vt(I32X4, b));
                let n = self.b.ins().snarrow(a, b);
                self.vt(I8X16, n)
            }
        };
        self.b.ins().store(le, v, self.cpu, off_gpr(rd));
        self.reload1(rd);
    }

    // ---------------------------------------------------------------- COP1 (as fpu.rs)

    fn fpr(&mut self, r: u32) -> Value { self.b.ins().load(types::I32, self.fl, self.cpu, off_fpr(r)) }
    fn set_fpr(&mut self, r: u32, v: Value) { self.b.ins().store(self.fl, v, self.cpu, off_fpr(r)); }
    fn off_acc() -> i32 { std::mem::offset_of!(R5900, acc) as i32 }

    /// `fpu::to_f64`
    fn to_f64(&mut self, x: Value) -> Value {
        let x64 = self.b.ins().uextend(types::I64, x);
        let e = self.b.ins().ushr_imm_u(x64, 23);
        let e = self.b.ins().band_imm_u(e, 0xFF);
        let sign = self.b.ins().ushr_imm_u(x64, 31);
        let sign = self.b.ins().ishl_imm_u(sign, 63);
        let eb = self.b.ins().iadd_imm_u(e, 1023 - 127);
        let eb = self.b.ins().ishl_imm_u(eb, 52);
        let m = self.b.ins().band_imm_u(x64, 0x7F_FFFF);
        let m = self.b.ins().ishl_imm_u(m, 29);
        let bits = self.b.ins().bor(sign, eb);
        let bits = self.b.ins().bor(bits, m);
        let z = self.b.ins().icmp_imm_u(IntCC::Equal, e, 0);
        let bits = self.b.ins().select(z, sign, bits);
        self.b.ins().bitcast(types::F64, MemFlagsData::new(), bits)
    }

    /// `fpu::from_f64`: (value, O / U flag)
    fn from_f64(&mut self, v: Value) -> (Value, Value) {
        let bits = self.b.ins().bitcast(types::I64, MemFlagsData::new(), v);
        let sign = self.b.ins().ushr_imm_u(bits, 63);
        let sign = self.b.ins().ireduce(types::I32, sign);
        let sign = self.b.ins().ishl_imm_u(sign, 31);
        let e = self.b.ins().ushr_imm_u(bits, 52);
        let e = self.b.ins().band_imm_u(e, 0x7FF);
        let e = self.b.ins().ireduce(types::I32, e);
        let e = self.b.ins().iadd_imm_s(e, 127 - 1023);
        let m = self.b.ins().ushr_imm_u(bits, 29);
        let m = self.b.ins().ireduce(types::I32, m);
        let m = self.b.ins().band_imm_u(m, 0x7F_FFFF);
        let ex = self.b.ins().ishl_imm_u(e, 23);
        let norm = self.b.ins().bor(sign, ex);
        let norm = self.b.ins().bor(norm, m);
        let big = self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, e, 255);
        let small = self.b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, e, 0);
        let fmax = self.b.ins().bor_imm_u(sign, 0x7FFF_FFFF);
        let r = self.b.ins().select(small, sign, norm);
        let r = self.b.ins().select(big, fmax, r);
        let fo = self.c32(super::fpu::F_O);
        let fu = self.c32(super::fpu::F_U);
        let z = self.c32(0);
        let f = self.b.ins().select(small, fu, z);
        let f = self.b.ins().select(big, fo, f);
        // zero: a signed zero, no flag
        let zero = self.b.ins().f64const(0.0);
        let isz = self.b.ins().fcmp(FloatCC::Equal, v, zero);
        let r = self.b.ins().select(isz, sign, r);
        let f = self.b.ins().select(isz, z, f);
        (r, f)
    }

    /// FCR31 after an O / U result (`fset`): O U set as given, SO SU sticky
    fn fset_flags(&mut self, f: Value) {
        let c = self.b.ins().load(types::I32, self.fl, self.cpu, off_fcr31());
        let c = self.b.ins().band_imm_u(c, !(super::fpu::F_O | super::fpu::F_U) as i64);
        let c = self.b.ins().bor(c, f);
        let s = self.b.ins().ushr_imm_u(f, 11);
        let c = self.b.ins().bor(c, s);
        self.b.ins().store(self.fl, c, self.cpu, off_fcr31());
    }
    fn clear_ou(&mut self) {
        let c = self.b.ins().load(types::I32, self.fl, self.cpu, off_fcr31());
        let c = self.b.ins().band_imm_u(c, !(super::fpu::F_O | super::fpu::F_U) as i64);
        self.b.ins().store(self.fl, c, self.cpu, off_fcr31());
    }
    fn arith(&mut self, op: u32, a: Value, b: Value) -> (Value, Value) {
        let (a, b) = if op < 2 && super::fpu::ee_add_mask() { self.add_mask(a, b) } else { (a, b) };
        let (x, y) = (self.to_f64(a), self.to_f64(b));
        let v = match op { 0 => self.b.ins().fadd(x, y), 1 => self.b.ins().fsub(x, y), _ => self.b.ins().fmul(x, y) };
        self.from_f64(v)
    }

    /// `fpu::add_mask` on two PS2 floats
    fn add_mask(&mut self, a: Value, b: Value) -> (Value, Value) {
        let ea = self.b.ins().ushr_imm(a, 23);
        let ea = self.b.ins().band_imm_u(ea, 0xFF);
        let eb = self.b.ins().ushr_imm(b, 23);
        let eb = self.b.ins().band_imm_u(eb, 0xFF);
        let d = self.b.ins().isub(ea, eb);
        let nd = self.b.ins().isub(eb, ea);
        let mb = self.mask_for(d);
        let ma = self.mask_for(nd);
        (self.b.ins().band(a, ma), self.b.ins().band(b, mb))
    }
    /// The smaller operand's mask for an exponent lead `d`: all ones if d ≤ 0, sign only
    /// if d ≥ 25, else !0 << (d − 1)
    fn mask_for(&mut self, d: Value) -> Value {
        let k = self.b.ins().iadd_imm(d, -1);
        let k = self.b.ins().band_imm_u(k, 31);
        let ones = self.b.ins().iconst(types::I32, -1);
        let m = self.b.ins().ishl(ones, k);
        let gt0 = self.b.ins().icmp_imm(IntCC::SignedGreaterThan, d, 0);
        let m = self.b.ins().select(gt0, m, ones);
        let far = self.b.ins().icmp_imm(IntCC::SignedGreaterThan, d, 24);
        let sign = self.b.ins().iconst(types::I32, i32::MIN as i64);
        self.b.ins().select(far, sign, m)
    }

    /// A COP1 instruction (not BC1x): the common ones translated, the rest through the
    /// interpreter; COP1 usable checked first (once a block)
    /// COP2 moves, VU0 macro ops and VCALLMS / VCALLMSR (`vcallms_on`) through `h_cop2`
    fn cop2(&mut self, pc: u32, i: u32, expect: Value, slot: bool) {
        let rs = i >> 21 & 31;
        // (CFC2 of VU0's status through the interpreter: rare, and it notes where it was)
        let status = rs == 2 && i >> 11 & 31 == 16;
        let handled = !status && (matches!(rs, 1 | 2 | 5 | 6) || (rs >= 0x10 && (vcallms_on() || !matches!(i & 0x3F, 0x38 | 0x39))));
        if !handled { self.exec(pc, i, expect, slot); return; }
        if !self.cu2 {
            let st = self.b.ins().load(types::I32, self.fl, self.cpu, off_status());
            let cu = self.b.ins().band_imm_u(st, 1 << 30);
            let (no, go) = (self.b.create_block(), self.b.create_block());
            self.b.set_cold_block(no);
            self.b.ins().brif(cu, go, &[], no, &[]);
            self.b.switch_to_block(no);
            self.exec(pc, i, expect, slot);
            self.ret();
            self.b.switch_to_block(go);
            self.cu2 = true;
        }
        // an FMAC macro op: straight in when VU0 is settled (`vu0_fmac`)
        if rs >= 0x10 && i >> 21 & 15 != 0 {
            if let (Some(lay), Some((k, src, acc))) = (self.v0l, (self.v0c)(i)) {
                let mut sg = ir::Signature::new(self.cc);
                sg.params.push(AbiParam::new(self.ptr));
                sg.returns.push(AbiParam::new(self.ptr));
                let sr = self.b.import_signature(sg);
                let fv = self.b.ins().iconst(self.ptr, self.v0r as i64);
                let call = self.b.ins().call_indirect(sr, fv, &[self.ctx]);
                let p = self.b.inst_results(call)[0];
                let (fast, slow, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
                self.b.ins().brif(p, fast, &[], slow, &[]);
                self.b.switch_to_block(slow);
                self.cop2_call(i);
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(fast);
                self.vu0_fmac(p, i, k, src, acc, lay);
                self.b.ins().jump(join, &[]);
                self.b.switch_to_block(join);
                return;
            }
        }
        self.cop2_call(i);
    }

    /// A COP2 instruction through `h_cop2`
    fn cop2_call(&mut self, i: u32) {
        let mut s = ir::Signature::new(self.cc);
        s.params.push(AbiParam::new(self.ptr));
        s.params.push(AbiParam::new(types::I32));
        s.returns.push(AbiParam::new(types::I32));
        let sr = self.b.import_signature(s);
        let fv = self.b.ins().iconst(self.ptr, self.c2 as i64);
        let op = self.c32(i);
        // (QMFC2 / CFC2 write GPR rt, QMTC2 / CTC2 read it)
        self.spill();
        let call = self.b.ins().call_indirect(sr, fv, &[self.ctx, op]);
        let n = self.b.inst_results(call)[0];
        self.reload1(i >> 16 & 31);
        let n = self.b.ins().iadd_imm_s(n, -1);
        let old = self.b.use_var(self.cyc);
        let sum = self.b.ins().iadd(old, n);
        self.b.def_var(self.cyc, sum);
    }

    // ---- VU0 FMAC macro ops (the same steps as `vu_simd::fmac4`'s f64 path and the VU
    // JIT's `fmac_exact`: widen to f64, operate, chop back; then MAC / status)

    fn vcast(&mut self, ty: ir::Type, v: Value) -> Value {
        self.b.ins().bitcast(ty, MemFlagsData::new().with_endianness(ir::Endianness::Little), v)
    }
    fn sp32v(&mut self, k: u32) -> Value { let c = self.c32(k); self.b.ins().splat(types::I32X4, c) }
    fn sp64v(&mut self, k: u64) -> Value { let c = self.c64(k); self.b.ins().splat(types::I64X2, c) }
    fn vshuf(&mut self, a: Value, b: Value, m: [u8; 16]) -> Value {
        let a = self.vcast(types::I8X16, a);
        let b = self.vcast(types::I8X16, b);
        let imm = self.b.func.dfg.immediates.push(ir::ConstantData::from(m.to_vec()));
        let r = self.b.ins().shuffle(a, b, imm);
        self.vcast(types::I32X4, r)
    }
    fn vwiden(&mut self, x: Value) -> (Value, Value) {
        let em = self.sp32v(0x7F80_0000);
        let e = self.b.ins().band(x, em);
        let zero = self.sp32v(0);
        let ez = self.b.ins().icmp(IntCC::Equal, e, zero);
        let mm = self.sp32v(0x7FFF_FFFF);
        let mag = self.b.ins().band(x, mm);
        let mag = self.b.ins().band_not(mag, ez);
        let sm = self.sp32v(0x8000_0000);
        let sign = self.b.ins().band(x, sm);
        let nz = self.b.ins().bnot(ez);
        let bias = self.sp64v(896 << 52);
        let mut half = |e: &mut Self, hi: bool| {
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
            e.vcast(types::F64X2, r)
        };
        let lo = half(self, false);
        let hi = half(self, true);
        (lo, hi)
    }
    fn vnarrow(&mut self, lo: Value, hi: Value) -> (Value, Value) {
        let l = self.vcast(types::I64X2, lo);
        let h = self.vcast(types::I64X2, hi);
        let hw = self.vshuf(l, h, [4, 5, 6, 7, 12, 13, 14, 15, 20, 21, 22, 23, 28, 29, 30, 31]);
        let ml = self.b.ins().ushr_imm_u(l, 29);
        let mh = self.b.ins().ushr_imm_u(h, 29);
        let mw = self.vshuf(ml, mh, [0, 1, 2, 3, 8, 9, 10, 11, 16, 17, 18, 19, 24, 25, 26, 27]);
        let c = self.sp32v(0x7F_FFFF);
        let mant = self.b.ins().band(mw, c);
        let c = self.sp32v(0x8000_0000);
        let sign = self.b.ins().band(hw, c);
        let ex = self.b.ins().ushr_imm_u(hw, 20);
        let c = self.sp32v(0x7FF);
        let ex = self.b.ins().band(ex, c);
        let c = self.sp32v(896);
        let e = self.b.ins().isub(ex, c);
        let z = self.sp32v(0);
        let zero = self.b.ins().icmp(IntCC::Equal, ex, z);
        let one = self.sp32v(1);
        let lt = self.b.ins().icmp(IntCC::SignedLessThan, e, one);
        let under = self.b.ins().band_not(lt, zero);
        let c = self.sp32v(255);
        let over = self.b.ins().icmp(IntCC::SignedGreaterThan, e, c);
        let es = self.b.ins().ishl_imm_u(e, 23);
        let normal = self.b.ins().bor(es, mant);
        let small = self.b.ins().bor(zero, under);
        let v = self.b.ins().band_not(normal, small);
        let v = self.b.ins().band_not(v, over);
        let c = self.sp32v(0x7FFF_FFFF);
        let ov = self.b.ins().band(over, c);
        let v = self.b.ins().bor(v, ov);
        let v = self.b.ins().bor(v, sign);
        let u = self.b.ins().band(under, one);
        let two = self.sp32v(2);
        let o = self.b.ins().band(over, two);
        let fl = self.b.ins().bor(u, o);
        (v, fl)
    }
    fn vop2(&mut self, k: u8, a: (Value, Value), b: (Value, Value)) -> (Value, Value) {
        match k {
            0 => (self.b.ins().fadd(a.0, b.0), self.b.ins().fadd(a.1, b.1)),
            1 => (self.b.ins().fsub(a.0, b.0), self.b.ins().fsub(a.1, b.1)),
            _ => (self.b.ins().fmul(a.0, b.0), self.b.ins().fmul(a.1, b.1)),
        }
    }

    /// The FMAC as `vu_simd::fmac4` (any inputs): result, U / O per field
    fn vfmac_exact(&mut self, k: u8, s: Value, bv: Value, av: Option<Value>) -> (Value, Value) {
        let wa = self.vwiden(s);
        let wb = self.vwiden(bv);
        match k {
            0..=2 => { let r = self.vop2(k, wa, wb); self.vnarrow(r.0, r.1) }
            _ => {
                let m = self.vop2(2, wa, wb);
                let (mv, f1) = self.vnarrow(m.0, m.1);
                let wc = self.vwiden(av.unwrap());
                let wm = self.vwiden(mv);
                let r = self.vop2(if k == 3 { 0 } else { 1 }, wc, wm);
                let (v, f2) = self.vnarrow(r.0, r.1);
                (v, self.b.ins().bor(f1, f2))
            }
        }
    }
    /// exponent 0 -> ±0; whether any field's exponent is 255 (past f32)
    fn vsane(&mut self, x: Value) -> (Value, Value) {
        let em = self.sp32v(0x7F80_0000);
        let e = self.b.ins().band(x, em);
        let zero = self.sp32v(0);
        let ez = self.b.ins().icmp(IntCC::Equal, e, zero);
        let big = self.b.ins().icmp(IntCC::Equal, e, em);
        let mm = self.sp32v(0x7FFF_FFFF);
        let clr = self.b.ins().band(ez, mm);
        (self.b.ins().band_not(x, clr), big)
    }
    /// host f32 lanes -> two f64 pairs (exact)
    fn vpromote(&mut self, x: Value) -> (Value, Value) {
        let f = self.vcast(types::F32X4, x);
        let l = self.b.ins().fvpromote_low(f);
        let h = self.vshuf(x, x, [8, 9, 10, 11, 12, 13, 14, 15, 8, 9, 10, 11, 12, 13, 14, 15]);
        let h = self.vcast(types::F32X4, h);
        let h = self.b.ins().fvpromote_low(h);
        (l, h)
    }
    /// Round toward zero to 24 bits; whether every field is 0 or in f32's normal range
    fn vtrunc(&mut self, r: (Value, Value)) -> ((Value, Value), Value) {
        let m = self.sp64v(0xFFFF_FFFF_E000_0000);
        let t = |e: &mut Self, v: Value| {
            let i = e.vcast(types::I64X2, v);
            let i = e.b.ins().band(i, m);
            e.vcast(types::F64X2, i)
        };
        let (l, h) = (t(self, r.0), t(self, r.1));
        let li = self.vcast(types::I64X2, l);
        let hi = self.vcast(types::I64X2, h);
        let hw = self.vshuf(li, hi, [4, 5, 6, 7, 12, 13, 14, 15, 20, 21, 22, 23, 28, 29, 30, 31]);
        let ex = self.b.ins().ushr_imm_u(hw, 20);
        let c = self.sp32v(0x7FF);
        let ex = self.b.ins().band(ex, c);
        let zero = self.sp32v(0);
        let z = self.b.ins().icmp(IntCC::Equal, ex, zero);
        let c = self.sp32v(897);
        let e2 = self.b.ins().isub(ex, c);
        let c = self.sp32v(u32::MAX);
        let ge = self.b.ins().icmp(IntCC::SignedGreaterThan, e2, c);
        let c = self.sp32v(254);
        let lt = self.b.ins().icmp(IntCC::SignedLessThan, e2, c);
        let ok = self.b.ins().band(ge, lt);
        let ok = self.b.ins().bor(ok, z);
        ((l, h), self.b.ins().vall_true(ok))
    }
    /// two f64 pairs (already exact f32 values) -> 4 f32 lanes
    fn vdemote(&mut self, r: (Value, Value)) -> Value {
        let l = self.b.ins().fvdemote(r.0);
        let h = self.b.ins().fvdemote(r.1);
        self.vshuf(l, h, [0, 1, 2, 3, 4, 5, 6, 7, 16, 17, 18, 19, 20, 21, 22, 23])
    }
    /// As the VU JIT's `fmac_fast`: host f64 maths + truncation when every operand and
    /// result is ordinary, else (cold) `vfmac_exact`
    fn vfmac_fast(&mut self, k: u8, s: Value, bv: Value, av: Option<Value>) -> (Value, Value) {
        let (fast, slow, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(slow);
        self.b.append_block_param(join, types::I32X4);
        self.b.append_block_param(join, types::I32X4);
        let (sa, b1) = self.vsane(s);
        let (sb, b2) = self.vsane(bv);
        let mut big = self.b.ins().bor(b1, b2);
        let sc = av.map(|a| { let (x, b3) = self.vsane(a); big = self.b.ins().bor(big, b3); x });
        let any = self.b.ins().vany_true(big);
        self.b.ins().brif(any, slow, &[], fast, &[]);
        self.b.switch_to_block(fast);
        let pa = self.vpromote(sa);
        let pb = self.vpromote(sb);
        let r = match k {
            0..=2 => self.vop2(k, pa, pb),
            _ => {
                let m = self.vop2(2, pa, pb);
                let (m, ok) = self.vtrunc(m);
                let next = self.b.create_block();
                self.b.ins().brif(ok, next, &[], slow, &[]);
                self.b.switch_to_block(next);
                let pc = self.vpromote(sc.unwrap());
                self.vop2(if k == 3 { 0 } else { 1 }, pc, m)
            }
        };
        let (r, ok) = self.vtrunc(r);
        let done = self.b.create_block();
        self.b.ins().brif(ok, done, &[], slow, &[]);
        self.b.switch_to_block(done);
        let v = self.vdemote(r);
        let z = self.sp32v(0);
        self.b.ins().jump(join, &[ir::BlockArg::Value(v), ir::BlockArg::Value(z)]);
        self.b.switch_to_block(slow);
        let (v, f) = self.vfmac_exact(k, s, bv, av);
        self.b.ins().jump(join, &[ir::BlockArg::Value(v), ir::BlockArg::Value(f)]);
        self.b.switch_to_block(join);
        let p = self.b.block_params(join);
        (p[0], p[1])
    }

    /// FMAC macro op `i` (kind `k`, source `src`, to ACC) on VU0 at `p` (settled)
    fn vu0_fmac(&mut self, p: Value, i: u32, k: u8, src: u8, acc: bool, o: Vu0Layout) {
        let (dest, ft, fs, fd) = (i >> 21 & 15, (i >> 16 & 31) as usize, (i >> 11 & 31) as usize, (i >> 6 & 31) as usize);
        let vf = MemFlagsData::trusted();
        let ldv = |e: &mut Self, off: usize| e.b.ins().load(types::I32X4, vf, p, off as i32);
        let s = ldv(self, o.vf + fs * 16);
        let bv = match src {
            0 => { let x = self.b.ins().load(types::I32, vf, p, (o.vf + ft * 16 + (i & 3) as usize * 4) as i32); self.b.ins().splat(types::I32X4, x) }
            1 => { let x = self.b.ins().load(types::I32, vf, p, o.q as i32); self.b.ins().splat(types::I32X4, x) }
            2 => { let x = self.b.ins().load(types::I32, vf, p, o.i as i32); self.b.ins().splat(types::I32X4, x) }
            _ => ldv(self, o.vf + ft * 16),
        };
        let av = if k >= 3 { Some(ldv(self, o.acc)) } else { None };
        let (res, fl) = if vu0_exact() { self.vfmac_exact(k, s, bv, av) } else { self.vfmac_fast(k, s, bv, av) };
        // the result into the fields `dest` names
        let to = if acc { Some(o.acc) } else if fd != 0 { Some(o.vf + fd * 16) } else { None };
        if let Some(to) = to {
            let v = if dest == 15 { res } else {
                let old = ldv(self, to);
                let m: Vec<u8> = (0..16).map(|b| if dest & (8 >> (b / 4)) != 0 { 0xFF } else { 0 }).collect();
                let h = self.b.func.dfg.constants.insert(ir::ConstantData::from(m));
                let mask = self.b.ins().vconst(types::I32X4, h);
                self.b.ins().bitselect(mask, res, old)
            };
            self.b.ins().store(vf, v, p, to as i32);
        }
        // MAC: Z S U O groups, x in bit 3 of each
        const REV4: [u8; 16] = [12, 13, 14, 15, 8, 9, 10, 11, 4, 5, 6, 7, 0, 1, 2, 3];
        let rv = self.vshuf(res, res, REV4);
        let c = self.sp32v(0x7FFF_FFFF);
        let a = self.b.ins().band(rv, c);
        let z0 = self.sp32v(0);
        let zm = self.b.ins().icmp(IntCC::Equal, a, z0);
        let z = self.b.ins().vhigh_bits(types::I32, zm);
        let sg = self.b.ins().vhigh_bits(types::I32, rv);
        let sg = self.b.ins().ishl_imm_u(sg, 4);
        let rf = self.vshuf(fl, fl, REV4);
        let u = self.b.ins().ishl_imm_u(rf, 31);
        let u = self.b.ins().vhigh_bits(types::I32, u);
        let ov = self.b.ins().ishl_imm_u(rf, 30);
        let ov = self.b.ins().vhigh_bits(types::I32, ov);
        let u = self.b.ins().ishl_imm_u(u, 8);
        let ov = self.b.ins().ishl_imm_u(ov, 12);
        let mac = self.b.ins().bor(z, sg);
        let mac = self.b.ins().bor(mac, u);
        let mac = self.b.ins().bor(mac, ov);
        let m4 = dest & 15;
        let mac = self.b.ins().band_imm_u(mac, (m4 | m4 << 4 | m4 << 8 | m4 << 12) as i64);
        // status: Z S U O = whether each group has a bit; and the sticky copies (<< 6)
        let t = self.b.ins().ushr_imm_u(mac, 1);
        let t = self.b.ins().bor(mac, t);
        let t2 = self.b.ins().ushr_imm_u(t, 2);
        let t = self.b.ins().bor(t, t2);
        let t = self.b.ins().band_imm_u(t, 0x1111);
        let t = self.b.ins().imul_imm_u(t, 0x1248);
        let t = self.b.ins().ushr_imm_u(t, 12);
        let stat = self.b.ins().band_imm_u(t, 15);
        let st = self.b.ins().load(types::I32, vf, p, o.status as i32);
        let st = self.b.ins().band_imm_u(st, !0xFu32 as i32 as i64);
        let st = self.b.ins().bor(st, stat);
        let s6 = self.b.ins().ishl_imm_u(stat, 6);
        let st = self.b.ins().bor(st, s6);
        self.b.ins().store(vf, mac, p, o.mac as i32);
        self.b.ins().store(vf, st, p, o.status as i32);
    }

    fn cop1(&mut self, pc: u32, i: u32, expect: Value, slot: bool) {
        let (rs, rt, fs, fd) = (i >> 21 & 31, i >> 16 & 31, i >> 11 & 31, i >> 6 & 31);
        let f = i & 0x3F;
        let handled = match rs {
            0x00 | 0x04 => true,
            0x02 | 0x06 => !cfc1_off(),
            0x10 => matches!(f, 0x00..=0x02 | 0x05..=0x07 | 0x18..=0x1A | 0x1C..=0x1F | 0x24 | 0x28 | 0x29 | 0x30 | 0x32 | 0x34 | 0x36),
            0x14 => f == 0x20,
            _ => false,
        };
        if !handled { self.exec(pc, i, expect, slot); return; }
        if !self.cu1 {
            let st = self.b.ins().load(types::I32, self.fl, self.cpu, off_status());
            let cu = self.b.ins().band_imm_u(st, ST_CU1 as i64);
            let (no, go) = (self.b.create_block(), self.b.create_block());
            self.b.set_cold_block(no);
            self.b.ins().brif(cu, go, &[], no, &[]);
            self.b.switch_to_block(no);
            self.exec(pc, i, expect, slot);
            self.ret();
            self.b.switch_to_block(go);
            self.cu1 = true;
        }
        match rs {
            0x00 => { if rt != 0 { let v = self.fpr(fs); self.s32(rt, v); } }   // MFC1
            0x04 => { let v = self.g32(rt); self.set_fpr(fs, v); }              // MTC1
            0x02 => {                                                            // CFC1
                let v = match fs {
                    0 => self.c32(0x2E30),
                    31 => self.b.ins().load(types::I32, self.fl, self.cpu, off_fcr31()),
                    _ => self.c32(0),
                };
                self.s32(rt, v);
            }
            0x06 => if fs == 31 {                                                // CTC1
                let v = self.g32(rt);
                let v = self.b.ins().band_imm_u(v, 0x0083_C078);
                let v = self.b.ins().bor_imm_u(v, 0x0100_0000);
                self.b.ins().store(self.fl, v, self.cpu, off_fcr31());
            },
            0x14 => {                                                            // CVT.S.W
                let a = self.fpr(fs);
                let x = self.b.ins().fcvt_from_sint(types::F64, a);
                let (v, _) = self.from_f64(x);
                self.set_fpr(fd, v);
            }
            _ => {
                let (a, b) = (self.fpr(fs), self.fpr(rt));
                match f {
                    0x00..=0x02 => { let (v, fl) = self.arith(f, a, b); self.set_fpr(fd, v); self.fset_flags(fl); }
                    0x18..=0x1A => {
                        let (v, fl) = self.arith(f - 0x18, a, b);
                        self.b.ins().store(self.fl, v, self.cpu, Self::off_acc());
                        self.fset_flags(fl);
                    }
                    0x1C..=0x1F => {
                        let (p, pf) = self.arith(2, a, b);
                        let acc = self.b.ins().load(types::I32, self.fl, self.cpu, Self::off_acc());
                        let (v, vf) = self.arith(if f & 1 == 0 { 0 } else { 1 }, acc, p);
                        // an overflowing product wins (±Fmax)
                        let po = self.b.ins().band_imm_u(pf, super::fpu::F_O as i64);
                        let pv = if f & 1 == 0 { p } else { self.b.ins().bxor_imm_u(p, 0x8000_0000u32 as i64) };
                        let v = self.b.ins().select(po, pv, v);
                        let fl = self.b.ins().bor(vf, pf);
                        if f & 2 == 0 { self.set_fpr(fd, v); } else { self.b.ins().store(self.fl, v, self.cpu, Self::off_acc()); }
                        self.fset_flags(fl);
                    }
                    0x05 => { let v = self.b.ins().band_imm_u(a, 0x7FFF_FFFF); self.set_fpr(fd, v); self.clear_ou(); }
                    0x06 => self.set_fpr(fd, a),
                    0x07 => { let v = self.b.ins().bxor_imm_u(a, 0x8000_0000u32 as i64); self.set_fpr(fd, v); self.clear_ou(); }
                    0x24 => {
                        let x = self.to_f64(a);
                        let v = self.b.ins().fcvt_to_sint_sat(types::I32, x);
                        self.set_fpr(fd, v);
                    }
                    0x28 | 0x29 => {
                        // (as sign-magnitude integers: `fpu::fkey`)
                        let key = |e: &mut Self, v: Value| {
                            let m = e.b.ins().band_imm_u(v, 0x7FFF_FFFF);
                            let n = e.b.ins().bnot(m);
                            let neg = e.b.ins().icmp_imm(IntCC::SignedLessThan, v, 0);
                            e.b.ins().select(neg, n, m)
                        };
                        let (x, y) = (key(self, a), key(self, b));
                        let c = self.b.ins().icmp(if f == 0x28 { IntCC::SignedGreaterThanOrEqual } else { IntCC::SignedLessThanOrEqual }, x, y);
                        let v = self.b.ins().select(c, a, b);
                        self.set_fpr(fd, v);
                        self.clear_ou();
                    }
                    _ => {
                        // C.F / C.EQ / C.LT / C.LE
                        let c = if f == 0x30 { self.b.ins().iconst(types::I8, 0) } else {
                            let (x, y) = (self.to_f64(a), self.to_f64(b));
                            let cc = match f { 0x32 => FloatCC::Equal, 0x34 => FloatCC::LessThan, _ => FloatCC::LessThanOrEqual };
                            self.b.ins().fcmp(cc, x, y)
                        };
                        let c = self.b.ins().uextend(types::I32, c);
                        let c = self.b.ins().ishl_imm_u(c, 23);
                        let r = self.b.ins().load(types::I32, self.fl, self.cpu, off_fcr31());
                        let r = self.b.ins().band_imm_u(r, !super::fpu::FCR31_C as i64);
                        let r = self.b.ins().bor(r, c);
                        self.b.ins().store(self.fl, r, self.cpu, off_fcr31());
                    }
                }
            }
        }
    }

    fn alu(&mut self, i: u32) {
        let op = i >> 26;
        let (rs, rt, rd, sa) = (i >> 21 & 31, i >> 16 & 31, i >> 11 & 31, i >> 6 & 31);
        let imm = i as i16 as i64;
        let uimm = (i & 0xFFFF) as i64;
        if op == 0 {
            let f = i & 0x3F;
            match f {
                0x11 => { let a = self.g64(rs); self.b.ins().store(self.fl, a, self.cpu, off_hi()); return; }
                0x13 => { let a = self.g64(rs); self.b.ins().store(self.fl, a, self.cpu, off_lo()); return; }
                0x0F => return,
                _ => {}
            }
            if rd == 0 { return; }
            let v = match f {
                0x00 => { let x = self.g32(rt); let v = self.b.ins().ishl_imm_u(x, sa as i64); return self.s32(rd, v); }
                0x02 => { let x = self.g32(rt); let v = self.b.ins().ushr_imm_u(x, sa as i64); return self.s32(rd, v); }
                0x03 => { let x = self.g32(rt); let v = self.b.ins().sshr_imm_u(x, sa as i64); return self.s32(rd, v); }
                0x04 => { let (x, s) = (self.g32(rt), self.g32(rs)); let v = self.b.ins().ishl(x, s); return self.s32(rd, v); }
                0x06 => { let (x, s) = (self.g32(rt), self.g32(rs)); let v = self.b.ins().ushr(x, s); return self.s32(rd, v); }
                0x07 => { let (x, s) = (self.g32(rt), self.g32(rs)); let v = self.b.ins().sshr(x, s); return self.s32(rd, v); }
                0x0A | 0x0B => {
                    let (a, t, old) = (self.g64(rs), self.g64(rt), self.g64(rd));
                    let z = self.b.ins().icmp_imm_u(if f == 0x0A { IntCC::Equal } else { IntCC::NotEqual }, t, 0);
                    self.b.ins().select(z, a, old)
                }
                0x10 => self.b.ins().load(types::I64, self.fl, self.cpu, off_hi()),
                0x12 => self.b.ins().load(types::I64, self.fl, self.cpu, off_lo()),
                0x14 | 0x16 | 0x17 => {
                    let (x, s) = (self.g64(rt), self.g32(rs));
                    let s = self.b.ins().uextend(types::I64, s);
                    match f { 0x14 => self.b.ins().ishl(x, s), 0x16 => self.b.ins().ushr(x, s), _ => self.b.ins().sshr(x, s) }
                }
                0x21 | 0x23 => {
                    let (a, b) = (self.g32(rs), self.g32(rt));
                    let v = if f == 0x21 { self.b.ins().iadd(a, b) } else { self.b.ins().isub(a, b) };
                    return self.s32(rd, v);
                }
                0x24..=0x27 | 0x2A | 0x2B | 0x2D | 0x2F => {
                    let (a, b) = (self.g64(rs), self.g64(rt));
                    match f {
                        0x24 => self.b.ins().band(a, b),
                        0x25 => self.b.ins().bor(a, b),
                        0x26 => self.b.ins().bxor(a, b),
                        0x27 => { let o = self.b.ins().bor(a, b); self.b.ins().bnot(o) }
                        0x2A => { let c = self.b.ins().icmp(IntCC::SignedLessThan, a, b); self.bool64(c) }
                        0x2B => { let c = self.b.ins().icmp(IntCC::UnsignedLessThan, a, b); self.bool64(c) }
                        0x2D => self.b.ins().iadd(a, b),
                        _ => self.b.ins().isub(a, b),
                    }
                }
                0x38 | 0x3A | 0x3B | 0x3C | 0x3E | 0x3F => {
                    let x = self.g64(rt);
                    let s = if f >= 0x3C { sa + 32 } else { sa } as i64;
                    match f & 3 {
                        0 => self.b.ins().ishl_imm_u(x, s),
                        2 => self.b.ins().ushr_imm_u(x, s),
                        _ => self.b.ins().sshr_imm_u(x, s),
                    }
                }
                _ => unreachable!("special {f:02X}"),
            };
            self.s64(rd, v);
            return;
        }
        if op == 0x2F || op == 0x33 || rt == 0 { return; } // CACHE, PREF
        match op {
            0x09 => { let a = self.g32(rs); let v = self.b.ins().iadd_imm_u(a, imm as u32 as i64); self.s32(rt, v); }
            0x0F => { let v = self.c64(((i & 0xFFFF) << 16) as i32 as i64 as u64); self.s64(rt, v); }
            _ => {
                let a = self.g64(rs);
                let v = match op {
                    0x0A => { let c = self.b.ins().icmp_imm_s(IntCC::SignedLessThan, a, imm); self.bool64(c) }
                    0x0B => { let c = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, a, imm); self.bool64(c) }
                    0x0C => self.b.ins().band_imm_u(a, uimm),
                    0x0D => self.b.ins().bor_imm_u(a, uimm),
                    0x0E => self.b.ins().bxor_imm_u(a, uimm),
                    0x19 => self.b.ins().iadd_imm_s(a, imm),
                    _ => unreachable!("op {op:02X}"),
                };
                self.s64(rt, v);
            }
        }
    }

    /// A load or store: straight to RAM / the scratchpad when the address is there
    /// (and aligned and mapped), else the interpreter
    fn mem(&mut self, pc: u32, i: u32, expect: Value, slot: bool) {
        let op = i >> 26;
        let (rs, rt) = (i >> 21 & 31, i >> 16 & 31);
        let imm = i as i16 as i32 as u32;
        let (n, store) = match op {
            0x1E => (16, false), 0x1F => (16, true),
            0x20 | 0x24 => (1, false), 0x21 | 0x25 => (2, false), 0x23 | 0x27 => (4, false), 0x37 => (8, false),
            0x28 => (1, true), 0x29 => (2, true), 0x2B => (4, true), 0x31 => (4, false), 0x39 => (4, true),
            0x36 => (16, false), 0x3E => (16, true), 0x1A | 0x1B => (8, false), 0x2C | 0x2D => (8, true),
            0x22 | 0x26 => (4, false), 0x2A | 0x2E => (4, true), _ => (8, true),
        };
        let fpu = matches!(op, 0x31 | 0x39);
        let vf = matches!(op, 0x36 | 0x3E);
        let unal = matches!(op, 0x1A | 0x1B | 0x2C | 0x2D);
        let unal_w = matches!(op, 0x22 | 0x26 | 0x2A | 0x2E);
        let base = self.g32(rs);
        let va0 = self.b.ins().iadd_imm_u(base, imm as i64);
        let mut va = va0;
        if n == 16 { va = self.b.ins().band_imm_u(va, 0xFFFF_FFF0u32 as i64); }
        if unal { va = self.b.ins().band_imm_u(va, 0xFFFF_FFF8u32 as i64); }
        if unal_w { va = self.b.ins().band_imm_u(va, 0xFFFF_FFFCu32 as i64); }
        let fl = self.fl;
        // the host page (0: the interpreter)
        let idx = self.b.ins().ushr_imm_u(va, 12);
        let idx = self.b.ins().uextend(types::I64, idx);
        let idx = self.b.ins().ishl_imm_u(idx, 3);
        let to = if store { std::mem::offset_of!(Ctx, wr) } else { std::mem::offset_of!(Ctx, rd) };
        let tbl = self.b.ins().load(self.ptr, fl, self.ctx, ctx_off(to));
        let ea = self.b.ins().iadd(tbl, idx);
        let hp = self.b.ins().load(self.ptr, fl, ea, 0);
        let mut ok = self.b.ins().icmp_imm_u(IntCC::NotEqual, hp, 0);
        if n > 1 && n < 16 {
            let lo = self.b.ins().band_imm_u(va, n as i64 - 1);
            let al = self.b.ins().icmp_imm_u(IntCC::Equal, lo, 0);
            ok = self.b.ins().band(ok, al);
        }
        if fpu {
            // COP1 usable (else the interpreter raises the exception)
            let st = self.b.ins().load(types::I32, fl, self.cpu, off_status());
            let cu = self.b.ins().band_imm_u(st, ST_CU1 as i64);
            let cu = self.b.ins().icmp_imm_u(IntCC::NotEqual, cu, 0);
            ok = self.b.ins().band(ok, cu);
        }
        let (fast, slow, join) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        self.b.ins().brif(ok, fast, &[], slow, &[]);

        self.b.switch_to_block(fast);
        let off = self.b.ins().band_imm_u(va, 0xFFF);
        let off = self.b.ins().uextend(types::I64, off);
        let h = self.b.ins().iadd(hp, off);
        if store {
            // a page with translated code: bump its generation (RAM only)
            let ram = self.b.ins().load(self.ptr, fl, self.ctx, ctx_off(std::mem::offset_of!(Ctx, ram)));
            let rel = self.b.ins().isub(h, ram);
            let len = self.b.ins().load(types::I64, fl, self.ctx, ctx_off(std::mem::offset_of!(Ctx, ram_len)));
            let inram = self.b.ins().icmp(IntCC::UnsignedLessThan, rel, len);
            let inram = self.b.ins().uextend(types::I32, inram);
            let p = self.b.ins().ushr_imm_u(rel, 12);
            let p = self.b.ins().band_imm_u(p, PAGES as i64 - 1);
            let cp = self.b.ins().iconst(self.ptr, CODE_PAGE.as_ptr() as i64);
            let fa = self.b.ins().iadd(cp, p);
            let flag = self.b.ins().uload8(types::I32, fl, fa, 0);
            let hit = self.b.ins().band(flag, inram);
            let (bump, go) = (self.b.create_block(), self.b.create_block());
            self.b.ins().brif(hit, bump, &[], go, &[]);
            self.b.switch_to_block(bump);
            let gb = self.b.ins().iconst(self.ptr, PAGE_GEN.as_ptr() as i64);
            let p4 = self.b.ins().ishl_imm_u(p, 2);
            let ga = self.b.ins().iadd(gb, p4);
            let g = self.b.ins().load(types::I32, fl, ga, 0);
            let g = self.b.ins().iadd_imm_u(g, 1);
            self.b.ins().store(fl, g, ga, 0);
            self.b.ins().jump(go, &[]);
            self.b.switch_to_block(go);
            match n {
                1 => { let v = self.g64(rt); self.b.ins().istore8(fl, v, h, 0); }
                2 => { let v = self.g64(rt); self.b.ins().istore16(fl, v, h, 0); }
                4 if unal_w => {
                    // SWL / SWR: rt merged into the aligned word
                    let m = self.b.ins().load(types::I32, fl, h, 0);
                    let r = self.g64(rt);
                    let r = self.b.ins().ireduce(types::I32, r);
                    let s = self.b.ins().band_imm_u(va0, 3);
                    let s = self.b.ins().ishl_imm_u(s, 3);
                    let all = self.b.ins().iconst(types::I32, -1);
                    let z = self.b.ins().iconst(types::I32, 0);
                    let v = if op == 0x2A {
                        let s8 = self.b.ins().iadd_imm_u(s, 8);
                        let k = self.b.ins().ishl(all, s8);
                        let top = self.b.ins().icmp_imm_u(IntCC::Equal, s, 24);
                        let keep = self.b.ins().select(top, z, k);
                        let c24 = self.b.ins().iconst(types::I32, 24);
                        let sh = self.b.ins().isub(c24, s);
                        let mv = self.b.ins().ushr(r, sh);
                        let o = self.b.ins().band(m, keep);
                        self.b.ins().bor(o, mv)
                    } else {
                        let c32 = self.b.ins().iconst(types::I32, 32);
                        let sh = self.b.ins().isub(c32, s);
                        let k = self.b.ins().ushr(all, sh);
                        let bot = self.b.ins().icmp_imm_u(IntCC::Equal, s, 0);
                        let keep = self.b.ins().select(bot, z, k);
                        let mv = self.b.ins().ishl(r, s);
                        let o = self.b.ins().band(m, keep);
                        self.b.ins().bor(o, mv)
                    };
                    self.b.ins().store(fl, v, h, 0);
                }
                4 if fpu => { let v = self.b.ins().load(types::I32, fl, self.cpu, off_fpr(rt)); self.b.ins().store(fl, v, h, 0); }
                4 => { let v = self.g64(rt); self.b.ins().istore32(fl, v, h, 0); }
                8 if unal => {
                    // SDL / SDR: rt merged into the aligned doubleword
                    let m = self.b.ins().load(types::I64, fl, h, 0);
                    let r = self.g64(rt);
                    let s = self.b.ins().band_imm_u(va0, 7);
                    let s = self.b.ins().ishl_imm_u(s, 3);
                    let s = self.b.ins().uextend(types::I64, s);
                    let all = self.c64(u64::MAX);
                    let z = self.c64(0);
                    let v = if op == 0x2C {
                        let s8 = self.b.ins().iadd_imm_u(s, 8);
                        let k = self.b.ins().ishl(all, s8);
                        let top = self.b.ins().icmp_imm_u(IntCC::Equal, s, 56);
                        let keep = self.b.ins().select(top, z, k);
                        let c56 = self.c64(56);
                        let sh = self.b.ins().isub(c56, s);
                        let mv = self.b.ins().ushr(r, sh);
                        let o = self.b.ins().band(m, keep);
                        self.b.ins().bor(o, mv)
                    } else {
                        let c64 = self.c64(64);
                        let sh = self.b.ins().isub(c64, s);
                        let k = self.b.ins().ushr(all, sh);
                        let bot = self.b.ins().icmp_imm_u(IntCC::Equal, s, 0);
                        let keep = self.b.ins().select(bot, z, k);
                        let mv = self.b.ins().ishl(r, s);
                        let o = self.b.ins().band(m, keep);
                        self.b.ins().bor(o, mv)
                    };
                    self.b.ins().store(fl, v, h, 0);
                }
                8 => { let v = self.g64(rt); self.b.ins().store(fl, v, h, 0); }
                _ if vf => {
                    let rv = self.c32(rt);
                    self.call_ptr(self.vfr, &[self.ptr, types::I32], &[self.ctx, rv]);
                    let q = ctx_off(std::mem::offset_of!(Ctx, q));
                    let lo = self.b.ins().load(types::I64, fl, self.ctx, q);
                    let hi = self.b.ins().load(types::I64, fl, self.ctx, q + 8);
                    self.b.ins().store(fl, lo, h, 0);
                    self.b.ins().store(fl, hi, h, 8);
                }
                _ => {
                    let lo = self.g64(rt);
                    let hi = if rt == 0 { self.c64(0) } else { self.b.ins().load(types::I64, fl, self.cpu, off_gpr(rt) + 8) };
                    self.b.ins().store(fl, lo, h, 0);
                    self.b.ins().store(fl, hi, h, 8);
                }
            }
        } else if fpu {
            let v = self.b.ins().load(types::I32, fl, h, 0);
            self.b.ins().store(fl, v, self.cpu, off_fpr(rt));
        } else if vf {
            let lo = self.b.ins().load(types::I64, fl, h, 0);
            let hi = self.b.ins().load(types::I64, fl, h, 8);
            let rv = self.c32(rt);
            self.call_ptr(self.vfw, &[self.ptr, types::I32, types::I64, types::I64], &[self.ctx, rv, lo, hi]);
        } else if unal_w {
            // LWL / LWR: the aligned word merged into rt's low word (LWL and a whole-word
            // LWR sign-extend; a partial LWR keeps rt's high half)
            let m = self.b.ins().load(types::I32, fl, h, 0);
            let old = self.g64(rt);
            let o32 = self.b.ins().ireduce(types::I32, old);
            let s = self.b.ins().band_imm_u(va0, 3);
            let s = self.b.ins().ishl_imm_u(s, 3);
            let all = self.b.ins().iconst(types::I32, -1);
            let z = self.b.ins().iconst(types::I32, 0);
            if op == 0x22 {
                let s8 = self.b.ins().iadd_imm_u(s, 8);
                let k = self.b.ins().ushr(all, s8);
                let top = self.b.ins().icmp_imm_u(IntCC::Equal, s, 24);
                let keep = self.b.ins().select(top, z, k);
                let c24 = self.b.ins().iconst(types::I32, 24);
                let sh = self.b.ins().isub(c24, s);
                let mv = self.b.ins().ishl(m, sh);
                let o = self.b.ins().band(o32, keep);
                let v = self.b.ins().bor(o, mv);
                let v = self.b.ins().sextend(types::I64, v);
                self.s64(rt, v);
            } else {
                let c32 = self.b.ins().iconst(types::I32, 32);
                let sh = self.b.ins().isub(c32, s);
                let k = self.b.ins().ishl(all, sh);
                let bot = self.b.ins().icmp_imm_u(IntCC::Equal, s, 0);
                let keep = self.b.ins().select(bot, z, k);
                let mv = self.b.ins().ushr(m, s);
                let o = self.b.ins().band(o32, keep);
                let v = self.b.ins().bor(o, mv);
                let whole = self.b.ins().sextend(types::I64, v);
                let hi = self.b.ins().band_imm_u(old, 0xFFFF_FFFF_0000_0000u64 as i64);
                let lo = self.b.ins().uextend(types::I64, v);
                let part = self.b.ins().bor(hi, lo);
                let r = self.b.ins().select(bot, whole, part);
                self.s64(rt, r);
            }
        } else if unal {
            // LDL / LDR: the aligned doubleword merged into rt
            let m = self.b.ins().load(types::I64, fl, h, 0);
            let old = self.g64(rt);
            let s = self.b.ins().band_imm_u(va0, 7);
            let s = self.b.ins().ishl_imm_u(s, 3);
            let s = self.b.ins().uextend(types::I64, s);
            let all = self.c64(u64::MAX);
            let z = self.c64(0);
            let v = if op == 0x1A {
                let s8 = self.b.ins().iadd_imm_u(s, 8);
                let k = self.b.ins().ushr(all, s8);
                let top = self.b.ins().icmp_imm_u(IntCC::Equal, s, 56);
                let keep = self.b.ins().select(top, z, k);
                let c56 = self.c64(56);
                let sh = self.b.ins().isub(c56, s);
                let mv = self.b.ins().ishl(m, sh);
                let o = self.b.ins().band(old, keep);
                self.b.ins().bor(o, mv)
            } else {
                let c64 = self.c64(64);
                let sh = self.b.ins().isub(c64, s);
                let k = self.b.ins().ishl(all, sh);
                let bot = self.b.ins().icmp_imm_u(IntCC::Equal, s, 0);
                let keep = self.b.ins().select(bot, z, k);
                let mv = self.b.ins().ushr(m, s);
                let o = self.b.ins().band(old, keep);
                self.b.ins().bor(o, mv)
            };
            self.s64(rt, v);
        } else {
            let v = match op {
                0x20 => self.b.ins().sload8(types::I64, fl, h, 0),
                0x24 => self.b.ins().uload8(types::I64, fl, h, 0),
                0x21 => self.b.ins().sload16(types::I64, fl, h, 0),
                0x25 => self.b.ins().uload16(types::I64, fl, h, 0),
                0x23 => self.b.ins().sload32(fl, h, 0),
                0x27 => self.b.ins().uload32(fl, h, 0),
                0x37 => self.b.ins().load(types::I64, fl, h, 0),
                _ => {
                    let lo = self.b.ins().load(types::I64, fl, h, 0);
                    let hi = self.b.ins().load(types::I64, fl, h, 8);
                    self.b.ins().store(fl, hi, self.cpu, off_gpr(rt) + 8);
                    lo
                }
            };
            self.s64(rt, v);
        }
        self.b.ins().jump(join, &[]);

        self.b.switch_to_block(slow);
        self.exec(pc, i, expect, slot);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
    }

    /// A branch at `pc` with `slot` after it: the block ends
    fn branch(&mut self, pc: u32, i: u32, slot: u32) {
        let op = i >> 26;
        let (rs, rt, rd) = (i >> 21 & 31, i >> 16 & 31, i >> 11 & 31);
        let rel = pc.wrapping_add(4).wrapping_add(((i as i16 as i32) << 2) as u32);
        let after = pc.wrapping_add(8);
        // (condition or always, destination, likely, link register)
        let to = match op {
            0x00 => None,
            0x02 | 0x03 => Some((pc.wrapping_add(4) & 0xF000_0000) | (i & 0x03FF_FFFF) << 2),
            _ => Some(rel),
        };
        let (cond, dest, likely, link): (Option<Value>, Value, bool, u32) = match op {
            0x00 => { let t = self.g32(rs); (None, t, false, if i & 0x3F == 0x09 { rd } else { 0 }) }
            0x01 => {
                let a = self.g64(rs);
                let cc = if rt & 1 == 0 { IntCC::SignedLessThan } else { IntCC::SignedGreaterThanOrEqual };
                let c = self.b.ins().icmp_imm_s(cc, a, 0);
                let d = self.c32(rel);
                (Some(c), d, rt & 2 != 0, if rt & 0x10 != 0 { 31 } else { 0 })
            }
            0x02 | 0x03 => {
                let d = self.c32((pc.wrapping_add(4) & 0xF000_0000) | (i & 0x03FF_FFFF) << 2);
                (None, d, false, if op == 3 { 31 } else { 0 })
            }
            0x11 => {
                // BC1x: COP1 usable, else the interpreter (it raises the exception)
                let st = self.b.ins().load(types::I32, self.fl, self.cpu, off_status());
                let cu = self.b.ins().band_imm_u(st, ST_CU1 as i64);
                let (no, go) = (self.b.create_block(), self.b.create_block());
                self.b.set_cold_block(no);
                self.b.ins().brif(cu, go, &[], no, &[]);
                self.b.switch_to_block(no);
                let n = self.n;
                self.n += 1;
                let ex = self.c32(pc.wrapping_add(4));
                self.exec(pc, i, ex, false);
                self.ret();
                self.n = n;
                self.b.switch_to_block(go);
                let f = self.b.ins().load(types::I32, self.fl, self.cpu, off_fcr31());
                let cb = self.b.ins().band_imm_u(f, super::fpu::FCR31_C as i64);
                let c = self.b.ins().icmp_imm_u(if rt & 1 != 0 { IntCC::NotEqual } else { IntCC::Equal }, cb, 0);
                let d = self.c32(rel);
                (Some(c), d, rt & 2 != 0, 0)
            }
            _ => {
                let a = self.g64(rs);
                let c = match op & 3 {
                    0 => { let b = self.g64(rt); self.b.ins().icmp(IntCC::Equal, a, b) }
                    1 => { let b = self.g64(rt); self.b.ins().icmp(IntCC::NotEqual, a, b) }
                    2 => self.b.ins().icmp_imm_s(IntCC::SignedLessThanOrEqual, a, 0),
                    _ => self.b.ins().icmp_imm_s(IntCC::SignedGreaterThan, a, 0),
                };
                let d = self.c32(rel);
                (Some(c), d, op >= 0x14, 0)
            }
        };
        if link != 0 { let l = self.c64(after as i32 as i64 as u64); self.s64(link, l); }
        self.n += 1;
        let spc = pc.wrapping_add(4);
        match (cond, likely) {
            (None, _) => {
                self.one(spc, slot, dest, true);
                if to.is_none() { self.finish_dyn(dest); return; }
                let t: Vec<u32> = to.into_iter().collect();
                self.finish_to(dest, to, &t);
            }
            (Some(c), false) => {
                let a = self.c32(after);
                let next = self.b.ins().select(c, dest, a);
                self.one(spc, slot, next, true);
                self.finish_to(next, to, &[rel, after]);
            }
            (Some(c), true) => {
                let (yes, no) = (self.b.create_block(), self.b.create_block());
                self.b.ins().brif(c, yes, &[], no, &[]);
                self.b.switch_to_block(no);
                let a = self.c32(after);
                let n = self.n;
                self.finish_link(a, &[after]);
                self.b.switch_to_block(yes);
                self.n = n;
                self.one(spc, slot, dest, true);
                self.finish_to(dest, to, &[rel]);
            }
        }
    }
}

impl R5900 {
    /// Run about `target` cycles with the JIT (blocks not translated yet, interrupts and
    /// delay slots left pending go through the interpreter). Returns the cycles run.
    pub fn run_jit<B: EeBus>(&mut self, bus: &mut B, jit: &mut Jit, target: u32) -> u32 {
        let mut c = 0;
        // in a yield spin: the slice passes (an interrupt ends it)
        if jit.yield_skip > 0 {
            if !self.irq_ready() && !self.branch_pending && self.di_at.is_none() {
                jit.yield_skip -= 1;
                self.advance(target);
                jit.idle += target as u64;
                return target;
            }
            jit.yield_skip = 0;
        }
        let Some(mem) = bus.jit_mem() else {
            while c < target { c += self.step(bus); if super::slice_break() { break; } }
            return c;
        };
        jit.take_done();
        if jit.mem != Some(mem) || jit.tlb != self.tlb_gen {
            jit.flush();
            jit.mem = Some(mem);
            jit.tlb = self.tlb_gen;
        }
        let mut ctx = Ctx {
            cpu: std::ptr::null_mut(), bus: std::ptr::null_mut(), ram: mem.ram,
            rd: std::ptr::null(), wr: std::ptr::null(), sp: self.scratch.as_mut_ptr(), ram_len: mem.ram_len as u64, cycles: 0, budget: 0,
            chain: 0, nochain: 0, hops: 0, last: NONE, impure: 0, q: [0; 2],
        };
        // the block that ran last (for linking it to the next one)
        let mut prev = NONE;
        // polling loops: the registers at the start of a run of pure blocks
        let mut snap: Option<(u32, [u128; 32], u128, u128)> = None;
        let mut filled = false;
        let mut pure_run = 0u32;
        // still in the polling loop the last run skipped: one round, then compare
        if let Some(p) = jit.poll.take() {
            if p.0 == self.pc && p.1 == self.gpr && p.2 == self.hi && p.3 == self.lo {
                snap = Some(p);
                pure_run = 3;
            }
        }
        while c < target {
            // a DMA was started: end the slice so it runs now (not inside a delay slot)
            if c > 0 && !self.branch_pending && super::slice_break() { break; }
            self.di_settle(self.pc);
            if self.branch_pending || self.irq_ready() || self.map.len() != 1 << 20 {
                c += self.step(bus);
                pure_run = 0;
                prev = NONE;
                continue;
            }
            // a TLB write in the last block
            if jit.tlb != self.tlb_gen { jit.flush(); jit.tlb = self.tlb_gen; prev = NONE; filled = false; }
            // (the host page tables: once a run, and again after a TLB write)
            if !filled { jit.fill_pages(self, mem); filled = true; }
            let pc = self.pc;
            match jit.get::<B>(self, pc) {
                // an exact end closer than the block's length: the interpreter takes it there
                Some((_, _, _, _, len)) if jit.exact && target - c < len => {
                    c += self.step(bus);
                    pure_run = 0;
                    prev = NONE;
                }
                Some((f, w, pure, idx, len)) => {
                    if prev != NONE && link_on() { jit.link(prev, pc, idx); }
                    if !pure {
                        pure_run = 0;
                    } else if pure_run % 4 == 0 && pure_run > 0
                        && snap.as_ref().is_some_and(|s| s.0 == pc && s.1 == self.gpr && s.2 == self.hi && s.3 == self.lo) {
                        // round a loop that only reads, back where it was: it would
                        // go round the same way until the hardware moves (the slice's end)
                        let n = target - c;
                        self.advance(n);
                        jit.idle += n as u64;
                        jit.poll = snap;
                        return target;
                    } else {
                        // (snapshots and compares are spaced out: a counting loop pays for them)
                        // (and again when the run moved on to another loop)
                        if pure_run % 16 == 0 || (pure_run % 4 == 0 && snap.as_ref().is_some_and(|s| s.0 != pc)) {
                            snap = Some((pc, self.gpr, self.hi, self.lo));
                        }
                        pure_run += 1;
                    }
                    if !self.trace.is_empty() {
                        self.trace[self.trace_pos] = (pc, w, self.r32(29), self.r32(31));
                        self.trace_pos = (self.trace_pos + 1) % TRACE_LEN;
                    }
                    ctx.cpu = self as *mut R5900;
                    ctx.bus = bus as *mut B as *mut u8;
                    ctx.rd = jit.rd.as_ptr();
                    ctx.wr = jit.wr.as_ptr();
                    ctx.sp = self.scratch.as_mut_ptr();
                    ctx.cycles = 0;
                    ctx.budget = target - c;
                    // links stop at the COP0 timer's Compare, so it fires where it would have
                    let to_cmp = self.cop0[COMPARE].wrapping_sub(self.cop0[COUNT]);
                    ctx.chain = if to_cmp == 0 { ctx.budget } else { ctx.budget.min(to_cmp) };
                    if jit.exact {
                        // no loop round or link that could pass the end: rounds while under
                        // the budget, links while a whole block (MAX_LEN) still fits
                        ctx.budget = (ctx.budget - len).max(1);
                        ctx.chain = ctx.chain.min((target - c).saturating_sub(MAX_LEN as u32));
                    }
                    ctx.nochain = 0;
                    ctx.hops = 0;
                    ctx.impure = 0;
                    ctx.last = idx;
                    let mut f = f;
                    loop {
                        let next = unsafe { f(&mut ctx) };
                        if next == 0 { break; }
                        f = unsafe { std::mem::transmute::<usize, BlockFn>(next) };
                    }
                    jit.runs += 1 + ctx.hops as u64;
                    jit.linked += ctx.hops as u64;
                    // (a run through links with a block that isn't pure)
                    if ctx.hops > 0 && ctx.impure != 0 { pure_run = 0; }
                    prev = ctx.last;
                    let n = ctx.cycles;
                    {
                        let lb = jit.blocks.get(ctx.last as usize);
                        let why = if c + n >= target { 0 } else if lb.is_some_and(|b| b.pure) { 1 }
                            else if lb.is_some_and(|b| b.dynx) { 2 } else { 3 };
                        jit.exits[why] += 1;
                        if pure { jit.exits[4] += 1; }
                    }
                    self.advance(n);
                    c += n;
                    // a yield spin: this slice's rest and the next few pass
                    if std::mem::take(&mut self.yield_now) && yield_slices() > 0 && c < target {
                        jit.yield_skip = yield_slices();
                        let n = target - c;
                        self.advance(n);
                        jit.idle += n as u64;
                        return target;
                    }
                }
                None => {
                    jit.exits[5] += 1;
                    pure_run = 0;
                    prev = NONE;
                    // the interpreter, to the end of the next branch's delay slot
                    let mut k = 0;
                    loop {
                        let slot = self.branch_pending;
                        c += self.step(bus);
                        k += 1;
                        if slot || k >= MAX_LEN || c >= target { break; }
                    }
                }
            }
        }
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 4 MB of RAM; the JIT's fast path only sees the first 2 MB (the rest is "I/O")
    struct Ram(Vec<u8>);
    impl EeBus for Ram {
        fn read8(&mut self, pa: u32) -> u8 { self.0[pa as usize] }
        fn read16(&mut self, pa: u32) -> u16 { u16::from_le_bytes(self.0[pa as usize..pa as usize + 2].try_into().unwrap()) }
        fn read32(&mut self, pa: u32) -> u32 { u32::from_le_bytes(self.0[pa as usize..pa as usize + 4].try_into().unwrap()) }
        fn write8(&mut self, pa: u32, v: u8) { self.0[pa as usize] = v; }
        fn write16(&mut self, pa: u32, v: u16) { self.0[pa as usize..pa as usize + 2].copy_from_slice(&v.to_le_bytes()); }
        fn write32(&mut self, pa: u32, v: u32) { self.0[pa as usize..pa as usize + 4].copy_from_slice(&v.to_le_bytes()); }
        // (VU0 registers kept in RAM at 3E_0000, where the memory compare sees them)
        fn cop2_vf_read(&mut self, reg: u32) -> u128 { let a = 0x3E_0000 + 16 * reg as usize; u128::from_le_bytes(self.0[a..a + 16].try_into().unwrap()) }
        fn cop2_vf_write(&mut self, reg: u32, v: u128) { let a = 0x3E_0000 + 16 * reg as usize; self.0[a..a + 16].copy_from_slice(&v.to_le_bytes()); }
        fn jit_mem(&mut self) -> Option<JitMem> {
            Some(JitMem { ram: self.0.as_mut_ptr(), ram_len: 0x20_0000, rom: std::ptr::null(), rom_base: 0x1FC0_0000, rom_len: 0 })
        }
    }

    /// Compile time for real blocks: BENCH_RAM=ee_ram.bin BENCH_PCS=file (hex block
    /// addresses, one a line). Prints ms a block (PS2_EE_JIT_OPT / PS2_EE_JIT_RA apply)
    #[test]
    #[ignore]
    fn bench_translate() {
        let (Ok(rp), Ok(pp)) = (std::env::var("BENCH_RAM"), std::env::var("BENCH_PCS")) else { return };
        let mut bus = Ram(std::fs::read(rp).unwrap());
        let pcs: Vec<u32> = std::fs::read_to_string(pp).unwrap().lines().filter_map(|l| u32::from_str_radix(l.trim(), 16).ok()).collect();
        let mut jit = Jit::new();
        let mut m = bus.jit_mem().unwrap();
        m.ram_len = bus.0.len();
        jit.mem = Some(m);
        let cpu = R5900::new();
        let t = std::time::Instant::now();
        let mut n = 0;
        let mut ins = 0;
        for (k, &pc) in pcs.iter().enumerate() {
            let b = jit.translate::<Ram>(&cpu, 0x8000_0000 | (pc & 0x1FFF_FFFC), k as u32);
            if b.f.is_some() { n += 1; ins += b.words.len(); }
        }
        let el = t.elapsed();
        println!("{n} blocks ({ins} instructions) in {:.1} ms: {:.3} ms a block, {:?}", el.as_secs_f64() * 1e3, el.as_secs_f64() * 1e3 / n.max(1) as f64, jit_flags());
    }

    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; self.0 }
        fn below(&mut self, n: u32) -> u32 { (self.next() % n as u64) as u32 }
    }

    const BASE: u32 = 0x8000_1000;
    fn r(op: u32, rs: u32, rt: u32, rd: u32, sa: u32, f: u32) -> u32 { op << 26 | rs << 21 | rt << 16 | rd << 11 | sa << 6 | f }
    fn i(op: u32, rs: u32, rt: u32, imm: u32) -> u32 { op << 26 | rs << 21 | rt << 16 | (imm & 0xFFFF) }

    /// a random instruction that isn't a branch: registers 0-8, memory through r9 (fast
    /// RAM) or r10 (the slow part)
    fn plain(g: &mut Rng) -> u32 {
        let reg = |g: &mut Rng| g.below(9);
        match g.below(13) {
            // MFC0: Count (the cycles so far), Status, Cause, EPC
            12 if g.below(3) == 0 => match g.below(6) {
                // MFSA / MTSA / MTSAB / MTSAH, CFC1 / CTC1
                0 => r(0, 0, 0, reg(g), 0, 0x28),
                1 => r(0, reg(g), 0, 0, 0, 0x29),
                2 => i(0x01, reg(g), 0x18 + g.below(2), g.next() as u32),
                3 => r(0x11, 2, reg(g), [0, 31, 5][g.below(3) as usize], 0, 0),
                _ => r(0x11, 6, reg(g), [31, 31, 4][g.below(3) as usize], 0, 0),
            },
            12 => if g.below(2) == 0 { r(0x10, 0, reg(g), [9, 9, 12, 13, 14][g.below(5) as usize], 0, 0) } else {
                // ADDI / DADDI / ADD / SUB / DADD / DSUB on r11-r12 (small values: no overflow)
                match g.below(6) {
                    0 => i(0x08, 11 + g.below(2), 11 + g.below(2), g.next() as u32 & 0xFF),
                    1 => i(0x18, 11 + g.below(2), 11 + g.below(2), g.next() as u32 & 0xFF),
                    k => r(0, 11 + g.below(2), 11 + g.below(2), 11 + g.below(2), 0, [0x20, 0x22, 0x2C, 0x2E][k as usize - 2]),
                }
            },
            10 => {
                // COP1: MTC1 / MFC1 / ADD.S / MUL.S / C.EQ.S / C.LT.S / C.LE.S
                let (ft, fs, fd) = (g.below(8), g.below(8), g.below(8));
                match g.below(8) {
                    0 => r(0x11, 4, reg(g), fs, 0, 0),
                    1 => r(0x11, 0, reg(g), fs, 0, 0),
                    2 => r(0x11, 0x14, ft, fs, fd, 0x20),
                    3 => r(0x11, 0x10, ft, fs, fd, 0x03),             // DIV.S (interpreter)
                    _ => {
                        let f = [0x00, 0x01, 0x02, 0x05, 0x06, 0x07, 0x18, 0x19, 0x1A, 0x1C, 0x1D, 0x1E, 0x1F, 0x24, 0x28, 0x29,
                            0x30, 0x32, 0x34, 0x36][g.below(20) as usize];
                        r(0x11, 0x10, ft, fs, fd, f)
                    }
                }
            }
            11 => {
                // LWC1 / SWC1, LDL / LDR (any alignment)
                let base = if g.below(4) == 0 { 10 } else { 9 };
                match g.below(10) {
                    6 => i(0x2C, base, reg(g), g.below(0x1000)),
                    7 => i(0x2D, base, reg(g), g.below(0x1000)),
                    4 => i(0x36, base, g.below(32), g.below(0x400) * 16),
                    5 => i(0x3E, base, g.below(32), g.below(0x400) * 16),
                    0 => i(0x31, base, g.below(8), g.below(0x400) * 4),
                    1 => i(0x39, base, g.below(8), g.below(0x400) * 4),
                    2 => i(0x1A, base, reg(g), g.below(0x1000)),
                    3 => i(0x1B, base, reg(g), g.below(0x1000)),
                    // LWL / LWR / SWL / SWR (any alignment)
                    _ => i([0x22, 0x26, 0x2A, 0x2E][g.below(4) as usize], base, reg(g), g.below(0x1000)),
                }
            }
            0..=2 => {
                let op = [0x09, 0x19, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F][g.below(8) as usize];
                i(op, reg(g), reg(g), g.next() as u32)
            }
            3..=5 => {
                let f = [0x00, 0x02, 0x03, 0x04, 0x06, 0x07, 0x0A, 0x0B, 0x10, 0x11, 0x12, 0x13, 0x14, 0x16, 0x17,
                    0x21, 0x23, 0x24, 0x25, 0x26, 0x27, 0x2A, 0x2B, 0x2D, 0x2F, 0x38, 0x3A, 0x3B, 0x3C, 0x3E, 0x3F,
                    0x18, 0x19, 0x1A, 0x1B][g.below(35) as usize];
                r(0, reg(g), reg(g), reg(g), g.below(32), f)
            }
            6 => {
                // MMI0-3: the translated sub-ops and some interpreted ones
                const OPS: [(u32, u32); 79] = [
                    // PMADDH / PMSUBH / PMULTH (twice: often in a row), PMFHL LW / UW / LH / SH
                    (9, 0x10), (9, 0x14), (9, 0x1C), (9, 0x1C), (0x30, 0), (0x30, 1), (0x30, 3), (0x30, 4),
(8, 0), (8, 1), (8, 2), (8, 3), (8, 4), (8, 5), (8, 6), (8, 7), (8, 8), (8, 9), (8, 0x0A),
                    (8, 0x12), (8, 0x13), (8, 0x14), (8, 0x15), (8, 0x16), (8, 0x17), (8, 0x18), (8, 0x19), (8, 0x1A), (8, 0x1B), (8, 0x10),
                    (0x28, 2), (0x28, 3), (0x28, 6), (0x28, 7), (0x28, 0x0A), (0x28, 0x12), (0x28, 0x14), (0x28, 0x15), (0x28, 0x16),
                    (0x28, 0x18), (0x28, 0x19), (0x28, 0x1A), (0x28, 0x10), (0x28, 1),
                    (9, 0x0E), (9, 0x12), (9, 0x13), (9, 0x1A), (9, 0x1B), (9, 0x1E), (9, 0x1F), (9, 0x08),
                    (0x29, 0x0E), (0x29, 0x12), (0x29, 0x13), (0x29, 0x1A), (0x29, 0x1B), (0x29, 0x1E), (0x29, 0x08), (0x29, 0x09),
                    // MADD(U), MFHI1 / MTHI1 / MFLO1 / MTLO1, MULT1 / MULTU1 / DIV1 / DIVU1, MADD1 / MADDU1
                    (0, 0), (1, 0), (0x10, 0), (0x11, 0), (0x12, 0), (0x13, 0), (0x18, 0), (0x19, 0), (0x1A, 0), (0x1B, 0), (0x20, 0), (0x21, 0),
                    // PSLLH / PSRLH / PSRAH / PSLLW / PSRLW / PSRAW, QFSRV
                    (0x34, 3), (0x36, 5), (0x37, 15), (0x3C, 7), (0x3E, 31), (0x3F, 1), (0x28, 0x1B)];
                let (f, sa) = OPS[g.below(OPS.len() as u32) as usize];
                r(0x1C, reg(g), reg(g), reg(g), sa, f)
            }
            _ => {
                let (op, n) = [(0x1E, 16), (0x1F, 16), (0x20, 1), (0x24, 1), (0x21, 2), (0x25, 2), (0x23, 4), (0x27, 4),
                    (0x37, 8), (0x28, 1), (0x29, 2), (0x2B, 4), (0x3F, 8)][g.below(13) as usize];
                let base = if g.below(4) == 0 { 10 } else { 9 };
                i(op, base, reg(g), g.below(0x400) * n)
            }
        }
    }

    /// A random program of `len` instructions with forward branches, then `j END`
    fn program(g: &mut Rng, len: usize) -> Vec<u32> {
        let mut p = Vec::new();
        while p.len() < len {
            if g.below(6) == 0 && p.len() + 2 <= len {
                let k = p.len();
                // to somewhere after the slot, at most the final j
                let to = (k + 2 + g.below((len - k) as u32) as usize).min(len);
                let off = (to as i32 - k as i32 - 1) as u32;
                let (a, b) = (g.below(9), g.below(9));
                let w = match g.below(14) {
                    12 => i(0x11, 8, g.below(4), off),               // BC1F / BC1T / BC1FL / BC1TL
                    13 => i(0x11, 8, g.below(2), off),
                    0 => i(0x04, a, b, off), 1 => i(0x05, a, b, off), 2 => i(0x06, a, 0, off), 3 => i(0x07, a, 0, off),
                    4 => i(0x14, a, b, off), 5 => i(0x15, a, b, off), 6 => i(0x16, a, 0, off), 7 => i(0x17, a, 0, off),
                    8 => i(0x01, a, [0, 1, 2, 3, 0x10, 0x11, 0x12, 0x13][g.below(8) as usize], off),
                    9 => 2 << 26 | ((BASE + 4 * to as u32) >> 2 & 0x03FF_FFFF),
                    10 => 3 << 26 | ((BASE + 4 * to as u32) >> 2 & 0x03FF_FFFF),
                    _ => i(0x04, 0, 0, off),
                };
                p.push(w);
                p.push(plain(g));
            } else {
                p.push(plain(g));
            }
        }
        let end = BASE + 4 * (len as u32 + 2);
        p.push(2 << 26 | (end >> 2 & 0x03FF_FFFF));
        p.push(0);
        p.push(2 << 26 | (end >> 2 & 0x03FF_FFFF));
        p.push(0);
        p
    }

    fn setup(g: &mut Rng, code: &[u32]) -> (R5900, Ram) {
        let mut ram = Ram(vec![0; 0x40_0000]);
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        for k in (0x10_0000..0x10_4000).chain(0x30_0000..0x30_4000) { ram.0[k] = g.next() as u8; }
        let mut c = R5900::new();
        c.cop0[STATUS] = ST_CU1 | 1 << 30;
        // exceptions (overflow can't happen; nothing should fault) land on the end loop
        c.jump(BASE);
        for k in 1..9 { c.gpr[k] = (g.next() as u128) << 64 | g.next() as u128; if g.below(3) == 0 { c.gpr[k] &= 0xFF; } }
        c.gpr[9] = 0x8010_0000;
        c.gpr[10] = 0x8030_0000;
        c.gpr[11] = g.below(1000) as u128;
        c.gpr[12] = g.below(1000) as u128;
        c.hi = (g.next() as u128) << 64 | g.next() as u128;
        c.lo = (g.next() as u128) << 64 | g.next() as u128;
        // floats: small normal values (some equal), some huge / tiny / zero / denormal
        for k in 0..8 {
            c.fpr[k] = match g.below(6) {
                0 => [0x7F7F_FFFF, 0xFF00_0001, 0x0080_0000, 0x8000_0000, 0x0000_1234, 0x7FFF_FFFF][g.below(6) as usize],
                1 => g.next() as u32,
                _ => 0x3F80_0000 + (g.below(4) << 21) | (g.below(2) << 31),
            };
        }
        c.acc = g.next() as u32;
        if g.below(2) == 0 { c.fcr31 |= super::super::fpu::FCR31_C; }
        (c, ram)
    }

    #[test]
    #[ignore]
    fn dump_copy_loop() {
        let code = [i(0x23, 9, 3, 0), i(0x09, 9, 9, 4), i(0x2B, 10, 3, 0), i(0x09, 10, 10, 4), i(0x09, 2, 2, 0xFFFF), i(0x05, 2, 0, 0xFFFA), 0, 2 << 26 | ((BASE + 28) >> 2 & 0x03FF_FFFF), 0];
        let mut ram = Ram(vec![0; 0x40_0000]);
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        let mut c = R5900::new();
        c.jump(BASE);
        c.gpr[2] = 200_000; c.gpr[9] = 0x8010_0000; c.gpr[10] = 0x8020_0000;
        let mut jit = Jit::new();
        jit.hot = 1;
        let end = BASE + 28;
        let t = std::time::Instant::now();
        while c.pc != end { c.run_jit(&mut ram, &mut jit, 256); }
        println!("copy loop {:?}", t.elapsed());
    }
    #[test]
    #[ignore]
    fn bench_random_loops() {
        let n: u64 = std::env::var("RB_N").map_or(40, |v| v.parse().unwrap());
        let mut runs = 0;
        for seed in 1..n {
            let mut g = Rng(seed * 0x9E37_79B9_7F4A_7C15 | 1);
            let len = 8 + g.below(40) as usize;
            let mut code = program(&mut g, len);
            code.truncate(len);
            code.extend([i(0x09, 20, 20, 0xFFFF), i(0x05, 20, 0, (-(len as i32) - 2) as u32), 0]);
            let end = BASE + 4 * (len as u32 + 3);
            code.extend([2 << 26 | (end >> 2 & 0x03FF_FFFF), 0]);
            let mut g2 = Rng(seed);
            let (mut b, mut rb) = setup(&mut g2, &code);
            b.gpr[20] = 20000;
            let mut jit = Jit::new();
            jit.hot = 1;
            let mut k = 0;
            while b.pc != end && k < 10_000_000 { b.run_jit(&mut rb, &mut jit, 256); k += 1; }
            runs += jit.runs;
        }
        println!("runs {runs}");
    }
    #[test]
    fn tlb_pages_match_the_interpreter() {
        // r9: a TLB-mapped RAM page (writable, or read-only: TLB Mod), r10: the scratchpad
        let mut faults = 0;
        for seed in 1..400u64 {
            let mut g = Rng(seed * 0x9E37_79B9_7F4A_7C15 | 1);
            let len = 8 + g.below(40) as usize;
            let code = program(&mut g, len);
            let end = BASE + 4 * (len as u32 + 2);
            let prep = |c: &mut R5900, r: &mut Ram| {
                r.write32(0x180, 2 << 26 | (0x8000_0180u32 >> 2 & 0x03FF_FFFF));
                c.tlb[0] = TlbEntry { mask: 0x6000, hi: 0x0001_0000, lo0: 0x100 << 6 | 7, lo1: 0x104 << 6 | 7 };
                c.tlb[1] = TlbEntry { mask: 0, hi: 0x7000_0000, lo0: 0x8000_0007, lo1: 1 };
                c.tlb[2] = TlbEntry { mask: 0x6000, hi: 0x0004_0000, lo0: 0x110 << 6 | 3, lo1: 0x114 << 6 | 3 };
                c.rebuild_tlb();
                c.gpr[9] = if seed % 2 == 0 { 0x0001_0000 } else { 0x0004_0000 };
                c.gpr[10] = 0x7000_0000;
            };
            let mut g2 = Rng(seed);
            let (mut a, mut ra) = setup(&mut g2, &code);
            prep(&mut a, &mut ra);
            let mut g2 = Rng(seed);
            let (mut b, mut rb) = setup(&mut g2, &code);
            prep(&mut b, &mut rb);
            let mut k = 0;
            while a.pc != end && a.pc != 0x8000_0180 && k < 10_000 { a.step(&mut ra); k += 1; }
            let mut jit = Jit::new();
            jit.hot = 1;
            let mut k = 0;
            while b.pc != end && b.pc != 0x8000_0180 && k < 10_000 { b.run_jit(&mut rb, &mut jit, 1); k += 1; }
            let ctx = format!("seed {seed}: {:08X?}", code);
            assert_eq!(a.pc, b.pc, "{ctx}");
            if a.pc != end { faults += 1; }
            for r in 0..32 { assert_eq!(a.gpr[r], b.gpr[r], "r{r} {ctx}"); }
            assert_eq!((a.fpr, a.cop0[EPC], a.cop0[CAUSE]), (b.fpr, b.cop0[EPC], b.cop0[CAUSE]), "{ctx}");
            assert!(a.scratch == b.scratch, "scratchpad {ctx}");
            assert!(ra.0 == rb.0, "memory {ctx}");
        }
        assert!(faults > 20 && faults < 380, "{faults} faulted");
    }
    #[test]
    fn jit_matches_the_interpreter() {
        for seed in 1..300u64 {
            let mut g = Rng(seed * 0x9E37_79B9_7F4A_7C15 | 1);
            let len = 8 + g.below(40) as usize;
            let code = program(&mut g, len);
            let end = BASE + 4 * (len as u32 + 2);
            let mut g2 = Rng(seed);
            let (mut a, mut ra) = setup(&mut g2, &code);
            let mut g2 = Rng(seed);
            let (mut b, mut rb) = setup(&mut g2, &code);
            let mut k = 0;
            while a.pc != end && k < 10_000 { a.step(&mut ra); k += 1; }
            assert_eq!(a.pc, end, "seed {seed}: the interpreter didn't finish");
            let mut jit = Jit::new();
            jit.hot = 1;
            let mut k = 0;
            while b.pc != end && k < 10_000 { b.run_jit(&mut rb, &mut jit, 1); k += 1; }
            assert!(jit.translated > 0);
            let ctx = format!("seed {seed}: {:08X?}", code);
            assert_eq!(b.pc, end, "{ctx}");
            for r in 0..32 { assert_eq!(a.gpr[r], b.gpr[r], "r{r} {ctx}"); }
            assert_eq!((a.hi, a.lo, a.sa), (b.hi, b.lo, b.sa), "{ctx}");
            assert_eq!((a.fpr, a.fcr31, a.acc), (b.fpr, b.fcr31, b.acc), "fpu {ctx}");
            assert_eq!(a.cycles, b.cycles, "cycles {ctx}");
            assert_eq!(a.cop0[COUNT], b.cop0[COUNT], "{ctx}");
            assert!(ra.0 == rb.0, "memory {ctx}");
        }
    }

    /// The same with slices of 64 cycles, so blocks link to each other
    #[test]
    fn linked_blocks_match_the_interpreter() {
        let mut linked = 0;
        for seed in 1..300u64 {
            let mut g = Rng(seed * 0x9E37_79B9_7F4A_7C15 | 1);
            let len = 8 + g.below(40) as usize;
            let mut code = program(&mut g, len);
            // round the program 8 times (r20 counts; the program only uses r1-r10)
            code.truncate(len);
            code.extend([i(0x09, 20, 20, 0xFFFF), i(0x05, 20, 0, (-(len as i32) - 2) as u32), 0]);
            let end = BASE + 4 * (len as u32 + 3);
            code.extend([2 << 26 | (end >> 2 & 0x03FF_FFFF), 0]);
            let mut g2 = Rng(seed);
            let (mut a, mut ra) = setup(&mut g2, &code);
            let mut g2 = Rng(seed);
            let (mut b, mut rb) = setup(&mut g2, &code);
            a.gpr[20] = 8;
            b.gpr[20] = 8;
            let mut jit = Jit::new();
            jit.hot = 1;
            let mut k = 0;
            while b.pc != end && k < 10_000 { b.run_jit(&mut rb, &mut jit, 64); k += 1; }
            let ctx = format!("seed {seed}: {:08X?}", code);
            assert_eq!(b.pc, end, "{ctx}");
            // the interpreter to the same point (the end is a J-to-itself loop)
            let mut k = 0;
            while a.cycles < b.cycles && k < 100_000 { a.step(&mut ra); k += 1; }
            // (the JIT skips the wait in the end loop from its start: the interpreter can
            // be in its delay slot then)
            let apc = if a.pc == end + 4 { end } else { a.pc };
            assert_eq!((apc, a.cycles, a.cop0[COUNT]), (b.pc, b.cycles, b.cop0[COUNT]), "{ctx}");
            for r in 0..32 { assert_eq!(a.gpr[r], b.gpr[r], "r{r} {ctx}"); }
            assert_eq!((a.hi, a.lo, a.sa), (b.hi, b.lo, b.sa), "{ctx}");
            assert_eq!((a.fpr, a.fcr31, a.acc), (b.fpr, b.fcr31, b.acc), "fpu {ctx}");
            assert!(ra.0 == rb.0, "memory {ctx}");
            linked += jit.linked;
        }
        assert!(linked > 1000, "only {linked} linked runs");
    }

    /// 0497: superblocks (blocks running on past conditional branches) with branches back
    /// and forth inside them: random programs with counted loops (r13-r15 count down, a
    /// BGTZ goes back) and forward branches end as the interpreter does, cycle for cycle,
    /// with any slice size
    #[test]
    fn superblocks_match_the_interpreter() {
        let (mut runs, mut steps, mut multi) = (0u64, 0u64, 0usize);
        for seed in 1..400u64 {
            let mut g = Rng(seed * 0x9E37_79B9_7F4A_7C15 | 7);
            let len = 10 + g.below(50) as usize;
            let mut code = program(&mut g, len);
            code.truncate(len);
            // counted loops back to random earlier places (not into a delay slot): BGTZ c,
            // back with c's decrement in its slot (whatever jumps where, every round
            // through the branch counts down)
            for c in 13..16u32 {
                let k = 2 + g.below(len as u32 - 3) as usize;
                if kind(code[k - 1]) == K::Branch || kind(code[k]) == K::Branch || kind(code[k + 1]) == K::Branch { continue; }
                let mut to = g.below(k as u32) as usize;
                while to > 0 && kind(code[to - 1]) == K::Branch { to -= 1; }
                code[k] = i(0x07, c, 0, (to as i32 - k as i32 - 1) as u32);
                code[k + 1] = i(0x09, c, c, 0xFFFF);
            }
            let end = BASE + 4 * len as u32;
            code.extend([2 << 26 | (end >> 2 & 0x03FF_FFFF), 0]);
            let mut g2 = Rng(seed);
            let (mut a, mut ra) = setup(&mut g2, &code);
            let mut g2 = Rng(seed);
            let (mut b, mut rb) = setup(&mut g2, &code);
            for c in 13..16 { let v = g.below(6) as u128; a.gpr[c] = v; b.gpr[c] = v; }
            let slice = [1, 7, 64, 256][seed as usize % 4];
            let mut jit = Jit::new();
            jit.hot = 1;
            let mut k = 0;
            while b.pc != end && k < 100_000 { b.run_jit(&mut rb, &mut jit, slice); k += 1; }
            let ctx = format!("seed {seed} slice {slice}: {:08X?}", code);
            assert_eq!(b.pc, end, "{ctx}");
            let mut k = 0;
            while a.cycles < b.cycles && k < 1_000_000 { a.step(&mut ra); k += 1; }
            let apc = if a.pc == end + 4 { end } else { a.pc };
            assert_eq!((apc, a.cycles, a.cop0[COUNT]), (b.pc, b.cycles, b.cop0[COUNT]), "{ctx}");
            for r in 0..32 { assert_eq!(a.gpr[r], b.gpr[r], "r{r} {ctx}"); }
            assert_eq!((a.hi, a.lo, a.sa), (b.hi, b.lo, b.sa), "{ctx}");
            assert_eq!((a.fpr, a.fcr31, a.acc), (b.fpr, b.fcr31, b.acc), "fpu {ctx}");
            assert!(ra.0 == rb.0, "memory {ctx}");
            runs += jit.runs;
            steps += a.cycles;
            multi += jit.blocks.iter().filter(|b| b.words.iter().filter(|&&w| kind(w) == K::Branch).count() > 1).count();
        }
        // (blocks did run on past branches)
        assert!(multi > 300, "only {multi} superblocks");
        let _ = (runs, steps);
    }

    /// 0497: a loop polling I/O (loads the interpreter does) with work between, in two
    /// blocks, links block to block (it went back to the dispatcher after every load) and
    /// ends as the interpreter does
    #[test]
    fn io_loads_keep_blocks_linked() {
        // BASE: LW r2, 0(r10) (I/O); ADDIU r4, r4, 1; BEQ r4, r5, END; NOP; J BASE+24; NOP
        // BASE+24: LW r3, 4(r10); SW r3, 0(r9) (not pure); ADDIU r20, r20, -1;
        //       BNE r20, r0, BASE; NOP; J END; NOP; END: J END; NOP
        let end = BASE + 52;
        let code = [i(0x23, 10, 2, 0), i(0x09, 4, 4, 1), i(0x04, 4, 5, 10), 0,
            2 << 26 | ((BASE + 24) >> 2 & 0x03FF_FFFF), 0, i(0x23, 10, 3, 4), i(0x2B, 9, 3, 0), i(0x09, 20, 20, 0xFFFF),
            i(0x05, 20, 0, 0xFFF6), 0, 2 << 26 | (end >> 2 & 0x03FF_FFFF), 0, 2 << 26 | (end >> 2 & 0x03FF_FFFF), 0];
        let load = |ram: &mut Ram| { for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); } ram.write32(0x30_0000, 7); ram.write32(0x30_0004, 9); };
        let (mut ra, mut rb) = (Ram(vec![0; 0x40_0000]), Ram(vec![0; 0x40_0000]));
        load(&mut ra);
        load(&mut rb);
        let (mut a, mut b) = (R5900::new(), R5900::new());
        for c in [&mut a, &mut b] { c.jump(BASE); c.gpr[9] = 0x8010_0000; c.gpr[10] = 0x8030_0000; c.gpr[20] = 2000; c.gpr[5] = 1 << 40; }
        let mut jit = Jit::new();
        jit.hot = 1;
        let mut k = 0;
        while b.pc != end && k < 10_000 { b.run_jit(&mut rb, &mut jit, 256); k += 1; }
        assert_eq!(b.pc, end);
        while a.cycles < b.cycles { a.step(&mut ra); }
        let apc = if a.pc == end + 4 { end } else { a.pc };
        assert_eq!((apc, a.cycles, a.gpr[2], a.gpr[3], a.gpr[4]), (b.pc, b.cycles, b.gpr[2], b.gpr[3], b.gpr[4]));
        assert!(ra.0 == rb.0);
        // 4000 blocks: nearly all entered through links (a dispatcher pass a slice)
        assert!(jit.linked > 3000, "linked {} of {} runs", jit.linked, jit.runs);
    }

    /// 0497: a load that raises an interrupt (INTC_STAT's INT0 read) still ends the run
    /// of linked blocks: the interrupt is taken straight after its block
    #[test]
    fn an_interrupting_load_ends_the_linked_run() {
        struct IntRam(Ram);
        impl EeBus for IntRam {
            fn read8(&mut self, pa: u32) -> u8 { self.0.read8(pa) }
            fn read16(&mut self, pa: u32) -> u16 { self.0.read16(pa) }
            fn read32(&mut self, pa: u32) -> u32 { if pa >= 0x40_0000 { 4 } else { self.0.read32(pa) } }
            fn write8(&mut self, pa: u32, v: u8) { self.0.write8(pa, v) }
            fn write16(&mut self, pa: u32, v: u16) { self.0.write16(pa, v) }
            fn write32(&mut self, pa: u32, v: u32) { self.0.write32(pa, v) }
            fn cop2_vf_read(&mut self, reg: u32) -> u128 { self.0.cop2_vf_read(reg) }
            fn cop2_vf_write(&mut self, reg: u32, v: u128) { self.0.cop2_vf_write(reg, v) }
            fn jit_mem(&mut self) -> Option<JitMem> { self.0.jit_mem() }
            fn int0_on_read(&mut self, pa: u32) -> bool { pa == 0x1000_F000 }
        }
        // BASE: LW r2, 0(r10) (r10 = 0xB000_F000: INT0 on read); ADDIU r4, 1; J BASE+16;
        // NOP; BASE+16: ADDIU r5, 1; ADDIU r6, 1; J BASE; NOP
        let code = [i(0x23, 10, 2, 0), i(0x09, 4, 4, 1), 2 << 26 | ((BASE + 16) >> 2 & 0x03FF_FFFF), 0,
            i(0x09, 5, 5, 1), i(0x09, 6, 6, 1), 2 << 26 | (BASE >> 2 & 0x03FF_FFFF), 0];
        let mut ram = IntRam(Ram(vec![0; 0x40_0000]));
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        let mut c = R5900::new();
        c.jump(BASE);
        c.gpr[10] = 0xB000_F000;
        let mut jit = Jit::new();
        jit.hot = 1;
        // (translated first, interrupts off; then on: the first load raises INT0)
        c.run_jit(&mut ram, &mut jit, 64);
        while c.pc != BASE { c.step(&mut ram); }
        c.set_int0(false);
        c.cop0[STATUS] = (c.cop0[STATUS] & !(ST_EXL | ST_ERL)) | ST_IE | ST_EIE | IP_INT0;
        c.run_jit(&mut ram, &mut jit, 256);
        assert_eq!(c.cop0[EPC], BASE + 16, "taken after the load's block, cause {:08X}", c.cop0[CAUSE]);
    }

    /// A loop that goes round through JR (r21 = its start): the JR's dynamic link cell
    /// carries it on without the dispatcher, and it ends as the interpreter does
    #[test]
    fn register_jumps_link() {
        let mut total = 0;
        for seed in 1..120u64 {
            let mut g = Rng(seed * 0x2545_F491_4F6C_DD1D | 1);
            let len = 4 + g.below(20) as usize;
            let mut code: Vec<u32> = (0..len).map(|_| plain(&mut g)).collect();
            // ADDIU r20, -1; BEQ r20, r0, out; nop; JR r21; nop; out: J out; nop
            code.extend([i(0x09, 20, 20, 0xFFFF), i(0x04, 20, 0, 3), 0, r(0, 21, 0, 0, 0, 0x08), 0]);
            let end = BASE + 4 * code.len() as u32;
            code.extend([2 << 26 | (end >> 2 & 0x03FF_FFFF), 0]);
            let mut g2 = Rng(seed);
            let (mut a, mut ra) = setup(&mut g2, &code);
            let mut g2 = Rng(seed);
            let (mut b, mut rb) = setup(&mut g2, &code);
            for c in [&mut a, &mut b] { c.gpr[20] = 10; c.gpr[21] = BASE as i32 as i64 as u64 as u128; }
            let mut jit = Jit::new();
            jit.hot = 1;
            let mut k = 0;
            while b.pc != end && k < 10_000 { b.run_jit(&mut rb, &mut jit, 200); k += 1; }
            let ctx = format!("seed {seed}: {:08X?}", code);
            assert_eq!(b.pc, end, "{ctx}");
            let mut k = 0;
            while a.cycles < b.cycles && k < 100_000 { a.step(&mut ra); k += 1; }
            let apc = if a.pc == end + 4 { end } else { a.pc };
            assert_eq!((apc, a.cycles), (b.pc, b.cycles), "{ctx}");
            for r in 0..32 { assert_eq!(a.gpr[r], b.gpr[r], "r{r} {ctx}"); }
            assert_eq!((a.fpr, a.fcr31, a.acc), (b.fpr, b.fcr31, b.acc), "fpu {ctx}");
            assert!(ra.0 == rb.0, "memory {ctx}");
            total += jit.linked;
        }
        // (superblocks: fewer, longer blocks)
        assert!(total > 150, "only {total} linked runs");
    }

    #[test]
    fn a_block_that_loops_to_itself_goes_round_inside() {
        // r2 = 1000; loop: ADDIU r2, -1; BNE r2, r0, loop; ADDIU r3, 1 (slot); then J here
        let code = [i(0x09, 0, 2, 1000), i(0x09, 2, 2, 0xFFFF), i(0x05, 2, 0, 0xFFFE), i(0x09, 3, 3, 1),
            2 << 26 | ((BASE + 16) >> 2 & 0x03FF_FFFF), 0];
        let load = |ram: &mut Ram| for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); };
        let (mut ra, mut rb) = (Ram(vec![0; 0x40_0000]), Ram(vec![0; 0x40_0000]));
        load(&mut ra);
        load(&mut rb);
        let (mut a, mut b) = (R5900::new(), R5900::new());
        a.jump(BASE);
        b.jump(BASE);
        let mut jit = Jit::new();
        jit.hot = 1;
        // one call: the loop (and the J loop after it) stay inside their blocks
        b.run_jit(&mut rb, &mut jit, 10_000);
        assert!(jit.runs < 10, "runs {} idle {}", jit.runs, jit.idle);
        while a.cycles < b.cycles { a.step(&mut ra); }
        assert_eq!((b.gpr[2], b.gpr[3]), (0, 1000));
        // (the J loop is a polling loop: skipped from its start, the interpreter may be in
        // its delay slot)
        let apc = if a.pc == BASE + 20 { BASE + 16 } else { a.pc };
        assert_eq!((apc, a.gpr[3], a.cycles, a.cop0[COUNT]), (b.pc, b.gpr[3], b.cycles, b.cop0[COUNT]));
        while a.pc != BASE + 16 { a.step(&mut ra); }
        // a small budget: out to the run loop and back in
        let mut c = R5900::new();
        let mut rc = Ram(vec![0; 0x40_0000]);
        load(&mut rc);
        c.jump(BASE);
        while c.pc != BASE + 16 { c.run_jit(&mut rc, &mut jit, 7); }
        assert_eq!((c.gpr[2], c.gpr[3]), (0, 1000));
    }

    #[test]
    fn a_polling_loop_skips_its_wait() {
        // BASE: LW r2, 0(r9); BEQ r2, r0, BASE; NOP; ADDIU r3, r3, 1; J BASE+16; NOP
        let code = [i(0x23, 9, 2, 0), i(0x04, 2, 0, 0xFFFE), 0, i(0x09, 3, 3, 1), 2 << 26 | ((BASE + 16) >> 2 & 0x03FF_FFFF), 0];
        let mut ram = Ram(vec![0; 0x40_0000]);
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        let mut c = R5900::new();
        c.jump(BASE);
        c.gpr[9] = 0x8010_0000;
        let mut jit = Jit::new();
        jit.hot = 1;
        // a few rounds to see it changes nothing, then the rest of the budget is skipped
        assert_eq!(c.run_jit(&mut ram, &mut jit, 10_000), 10_000);
        let (runs, idle) = (jit.runs, jit.idle);
        assert!(runs < 12 && idle > 9_000, "runs {runs} idle {idle}");
        // the next run: one round to look at memory, then skipped again
        assert_eq!(c.run_jit(&mut ram, &mut jit, 10_000), 10_000);
        assert!(jit.runs - runs <= 2 && jit.idle - idle > 9_900, "runs {} idle {}", jit.runs - runs, jit.idle - idle);
        assert_eq!(c.pc, BASE);
        // memory changes (as an interrupt or DMA would): out of the loop
        ram.write32(0x10_0000, 1);
        c.run_jit(&mut ram, &mut jit, 10_000);
        assert_eq!(c.gpr[3], 1);
    }

    #[test]
    fn a_yield_spin_lets_slices_pass() {
        // BASE: ADDIU v1, r0, 2Bh; SYSCALL; LW r2, 0(r9); BEQ r2, r0, BASE; NOP; ADDIU r4, r4, 1; J (self); NOP
        let code = [i(0x09, 0, 3, 0x2B), 0x0C, i(0x23, 9, 2, 0), i(0x04, 2, 0, 0xFFFC), 0, i(0x09, 4, 4, 1),
            2 << 26 | ((BASE + 24) >> 2 & 0x03FF_FFFF), 0];
        let mut ram = Ram(vec![0; 0x40_0000]);
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        // the handler at 8000_0180: MFC0 k0, EPC; ADDIU k0, k0, 4; MTC0 k0, EPC; ERET
        let h = [r(0x10, 0, 26, 14, 0, 0), i(0x09, 26, 26, 4), r(0x10, 4, 26, 14, 0, 0), 0x4200_0018];
        for (k, w) in h.iter().enumerate() { ram.write32(0x180 + 4 * k as u32, *w); }
        let mut c = R5900::new();
        c.cop0[STATUS] = 1 << 30;
        c.jump(BASE);
        c.gpr[9] = 0x8010_0000;
        let mut jit = Jit::new();
        jit.hot = 1;
        // slices of 256 cycles: after three yields, most slices pass without running
        let mut ran = 0;
        for _ in 0..100 {
            let r0 = jit.runs;
            assert_eq!(c.run_jit(&mut ram, &mut jit, 256), 256);
            if jit.runs > r0 { ran += 1; }
        }
        assert!(ran <= 20 && jit.idle > 20_000, "slices that ran {ran}, idle {}", jit.idle);
        // the flag set (as an interrupt handler or DMA would): out of the loop
        ram.write32(0x10_0000, 1);
        for _ in 0..20 { c.run_jit(&mut ram, &mut jit, 256); }
        assert_eq!(c.gpr[4], 1);
    }

    #[test]
    fn an_exact_run_ends_where_the_interpreter_does() {
        // 40 x ADDIU r2, r2, 1; J BASE; NOP: a 42-instruction loop
        let mut code: Vec<u32> = vec![i(0x09, 2, 2, 1); 40];
        code.push(2 << 26 | (BASE >> 2 & 0x03FF_FFFF));
        code.push(0);
        let mut ram = Ram(vec![0; 0x40_0000]);
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        for target in [1u32, 7, 41, 100, 257, 1000] {
            // the interpreter
            let mut a = R5900::new();
            a.jump(BASE);
            let mut ca = 0;
            while ca < target { ca += a.step(&mut ram); }
            for exact in [false, true] {
                let mut b = R5900::new();
                b.jump(BASE);
                let mut jit = Jit::new();
                jit.hot = 1;
                jit.exact = exact;
                // (warm up: translate the block, then start over)
                b.run_jit(&mut ram, &mut jit, 1);
                b.gpr[2] = 0;
                b.jump(BASE);
                let cb = b.run_jit(&mut ram, &mut jit, target);
                if exact {
                    assert_eq!((cb, b.pc, b.gpr[2]), (ca, a.pc, a.gpr[2]), "target {target}");
                } else if target == 100 {
                    // (without: the block that passes the end runs to its end)
                    assert!(cb > ca, "target {target}: {cb} vs {ca}");
                }
            }
        }
    }

    #[test]
    fn rewritten_code_is_translated_again() {
        // ADDIU r2, r2, 1; J BASE+8 (a loop); NOP
        let mut ram = Ram(vec![0; 0x40_0000]);
        let code = [i(0x09, 2, 2, 1), 2 << 26 | (BASE >> 2 & 0x03FF_FFFF), 0];
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        let mut c = R5900::new();
        c.jump(BASE);
        let mut jit = Jit::new();
        jit.hot = 1;
        for _ in 0..4 { c.run_jit(&mut ram, &mut jit, 1); }
        assert_eq!(c.gpr[2], 4);
        ram.write32(0x1000, i(0x09, 2, 2, 0x100));
        // a write straight to the test's RAM: tell the JIT, as the CPU's stores and DMA do
        note_write(0x1000);
        for _ in 0..2 { c.run_jit(&mut ram, &mut jit, 1); }
        assert_eq!(c.gpr[2], 0x204);
        assert_eq!(jit.stale, 1);
    }

    /// Background translation: random looping programs end as the interpreter does,
    /// whenever the translations land (some runs wait for them, most don't)
    #[test]
    fn background_blocks_match_the_interpreter() {
        let (mut ran, mut linked) = (0, 0);
        for seed in 1..200u64 {
            let mut g = Rng(seed * 0x9E37_79B9_7F4A_7C15 | 1);
            let len = 8 + g.below(40) as usize;
            let mut code = program(&mut g, len);
            code.truncate(len);
            code.extend([i(0x09, 20, 20, 0xFFFF), i(0x05, 20, 0, (-(len as i32) - 2) as u32), 0]);
            let end = BASE + 4 * (len as u32 + 3);
            code.extend([2 << 26 | (end >> 2 & 0x03FF_FFFF), 0]);
            let mut g2 = Rng(seed);
            let (mut a, mut ra) = setup(&mut g2, &code);
            let mut g2 = Rng(seed);
            let (mut b, mut rb) = setup(&mut g2, &code);
            a.gpr[20] = 8;
            b.gpr[20] = 8;
            let mut jit = Jit::new();
            jit.hot = 1;
            // (every other seed: three compiler threads and the queue, 0508)
            if seed % 2 == 0 { jit.use_background_threads(3); } else { jit.use_background(); }
            assert!(jit.bg.is_some());
            let mut k = 0;
            while b.pc != end && k < 10_000 {
                if g.below(4) == 0 { jit.wait_bg(); }
                b.run_jit(&mut rb, &mut jit, 64);
                k += 1;
            }
            let ctx = format!("seed {seed}: {:08X?}", code);
            assert_eq!(b.pc, end, "{ctx}");
            let mut k = 0;
            while a.cycles < b.cycles && k < 100_000 { a.step(&mut ra); k += 1; }
            let apc = if a.pc == end + 4 { end } else { a.pc };
            assert_eq!((apc, a.cycles, a.cop0[COUNT]), (b.pc, b.cycles, b.cop0[COUNT]), "{ctx}");
            for r in 0..32 { assert_eq!(a.gpr[r], b.gpr[r], "r{r} {ctx}"); }
            assert_eq!((a.hi, a.lo, a.sa), (b.hi, b.lo, b.sa), "{ctx}");
            assert_eq!((a.fpr, a.fcr31, a.acc), (b.fpr, b.fcr31, b.acc), "fpu {ctx}");
            assert!(ra.0 == rb.0, "memory {ctx}");
            ran += jit.blocks.iter().filter(|b| b.f.is_some()).count();
            linked += jit.linked;
        }
        assert!(ran > 200, "only {ran} blocks translated in the background");
        // (their exits are known: they link to each other)
        assert!(linked > 150, "only {linked} linked runs");
    }

    /// 0508: a block the interpreter keeps running while its translation waits goes to the
    /// front of the compile queue; a flush drops what's still queued
    #[test]
    fn a_block_run_while_waiting_jumps_the_compile_queue() {
        let mut ram = Ram(vec![0; 0x40_0000]);
        // BASE: ADDIU r2, r2, 1; J BASE; NOP; first four other blocks at BASE + 0x40 ..,
        // each ADDIU r3, r3, 1; J next; NOP, the last on to BASE
        let code = [i(0x09, 2, 2, 1), 2 << 26 | (BASE >> 2 & 0x03FF_FFFF), 0];
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        for h in 0..4u32 {
            let next = if h == 3 { BASE } else { BASE + 0x40 + 0x10 * (h + 1) };
            let hop = [i(0x09, 3, 3, 1), 2 << 26 | (next >> 2 & 0x03FF_FFFF), 0];
            for (k, w) in hop.iter().enumerate() { ram.write32(0x1040 + 0x10 * h + 4 * k as u32, *w); }
        }
        let mut c = R5900::new();
        c.jump(BASE + 0x40);
        let mut jit = Jit::new();
        jit.hot = 1;
        // a queue with no compiler threads: the test looks at it
        let q = std::sync::Arc::new(Queue { m: Default::default(), cv: Default::default() });
        let (_dtx, drx) = std::sync::mpsc::channel::<Done>();
        jit.bg = Some(Bg { tx: None, rx: drx, join: None, pending: 0, q: Some(q.clone()), joins: Vec::new() });
        // (blocks from the other places a slice stopped in the loop go first in order)
        for _ in 0..16 { c.run_jit(&mut ram, &mut jit, 1); }
        let queued = q.m.lock().unwrap().jobs.len();
        assert!(queued >= 2 && jit.pending() == queued, "{queued} queued");
        let first = q.m.lock().unwrap().order.front().copied().unwrap();
        // the loop goes on in the interpreter: its block waits, run after run
        for _ in 0..(boost_after() as usize + 4) * 3 { c.run_jit(&mut ram, &mut jit, 1); }
        assert!(jit.boosted >= 1);
        let base = jit.blocks.iter().position(|b| b.va == BASE).unwrap() as u32;
        let next = q.m.lock().unwrap().take().map(|j| (j.idx, j.va));
        assert_eq!(next, Some((base, BASE)), "the loop's block is translated first");
        assert_ne!(first >> 32, base as u64, "(it wasn't first in order)");
        // a flush drops the rest, and they no longer count as waiting
        jit.flush();
        assert!(q.m.lock().unwrap().jobs.is_empty());
        assert_eq!(jit.pending(), 1, "only the one taken is still out");
    }

    #[test]
    fn compile_threads_are_two_on_a_big_machine() {
        assert_eq!([2, 8, 12, 16, 32].map(default_compile_threads), [1, 1, 2, 2, 2]);
    }

    /// A background translation that comes back after its block was translated again
    /// (the code changed) is thrown away; the newer one is used
    #[test]
    fn a_late_translation_of_old_code_is_dropped() {
        let mut ram = Ram(vec![0; 0x40_0000]);
        let code = [i(0x09, 2, 2, 1), 2 << 26 | (BASE >> 2 & 0x03FF_FFFF), 0];
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        let mut c = R5900::new();
        c.jump(BASE);
        let mut jit = Jit::new();
        jit.hot = 1;
        // the compiler thread is this test: it takes the jobs and answers when it likes
        let (jtx, jrx) = std::sync::mpsc::channel::<Msg>();
        let (dtx, drx) = std::sync::mpsc::channel::<Done>();
        jit.bg = Some(Bg { tx: Some(jtx), rx: drx, join: None, pending: 0, q: None, joins: Vec::new() });
        let mut comp = Compiler { module: None, fctx: FunctionBuilderContext::new(), names: 0 };
        let mut answer = |m: Msg| {
            let Msg::Job(j) = m else { panic!("not a job") };
            let (f, targets, dynx) = comp.emit(j.va, &j.ins, j.links, j.idx, j.poll, j.pure, j.h);
            Done { idx: j.idx, ver: j.ver, epoch: j.epoch, f: f as usize, targets, dynx }
        };
        // once round the loop (the interpreter stops after each instruction while there's
        // no translation)
        let round = |c: &mut R5900, ram: &mut Ram, jit: &mut Jit| {
            for _ in 0..8 { c.run_jit(ram, jit, 1); if c.pc == BASE { return; } }
            panic!("not round");
        };
        for _ in 0..4 { round(&mut c, &mut ram, &mut jit); }
        // (a block from each place a slice stopped in it)
        let old: Vec<Msg> = jrx.try_iter().collect();
        assert!(!old.is_empty() && jit.pending() == old.len());
        assert_eq!(c.gpr[2], 4);
        // the code changes before the translation is back
        ram.write32(0x1000, i(0x09, 2, 2, 0x100));
        note_write(0x1000);
        round(&mut c, &mut ram, &mut jit);
        assert_eq!(c.gpr[2], 0x104);
        assert_eq!(jit.stale, 1);
        let new: Vec<Msg> = jrx.try_iter().collect();
        assert!(!new.is_empty());
        // the old code's translations land: not used
        for m in old { dtx.send(answer(m)).unwrap(); }
        round(&mut c, &mut ram, &mut jit);
        assert_eq!(c.gpr[2], 0x204);
        // (a block whose words didn't change keeps its translation)
        let at_base = |jit: &Jit| jit.blocks.iter().find(|b| b.va == BASE).map(|b| b.f.is_some());
        assert_eq!(at_base(&jit), Some(false));
        // the new one's: used
        for m in new { dtx.send(answer(m)).unwrap(); }
        round(&mut c, &mut ram, &mut jit);
        assert_eq!(c.gpr[2], 0x304);
        assert_eq!(at_base(&jit), Some(true));
        assert_eq!(jit.pending(), 0);
        // and a flush throws away what is still out
        for b in jit.blocks.iter_mut() { b.f = None; }
        jit.flush();
        round(&mut c, &mut ram, &mut jit);
        let js: Vec<Msg> = jrx.try_iter().collect();
        assert!(!js.is_empty());
        for j in js {
            let mut d = answer(j);
            d.epoch = d.epoch.wrapping_sub(1);
            dtx.send(d).unwrap();
        }
        round(&mut c, &mut ram, &mut jit);
        assert!(jit.blocks.iter().all(|b| b.f.is_none()));
    }

    #[test]
    fn translated_stores_into_code_are_noticed() {
        // BASE: SW r3, 0x20(r4); J BASE+0x20; NOP   BASE+0x20: ADDIU r2, r2, 1; J BASE; NOP
        let mut ram = Ram(vec![0; 0x40_0000]);
        let add1 = i(0x09, 2, 2, 1);
        let code = [i(0x2B, 4, 3, 0x20), 2 << 26 | ((BASE + 0x20) >> 2 & 0x03FF_FFFF), 0];
        let tail = [add1, 2 << 26 | (BASE >> 2 & 0x03FF_FFFF), 0];
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        for (k, w) in tail.iter().enumerate() { ram.write32(0x1020 + 4 * k as u32, *w); }
        let mut c = R5900::new();
        c.jump(BASE);
        c.gpr[3] = add1 as u128;
        c.gpr[4] = BASE as i32 as i64 as u64 as u128;
        let mut jit = Jit::new();
        jit.hot = 1;
        // the store writes the same instruction back: checked, not translated again
        for _ in 0..6 { c.run_jit(&mut ram, &mut jit, 1); }
        assert_eq!(jit.stale, 0);
        let before = c.gpr[2];
        assert!(before >= 2, "{before}");
        // now it writes ADDIU r2, r2, 0x100 over the loop's first instruction
        c.gpr[3] = i(0x09, 2, 2, 0x100) as u128;
        for _ in 0..8 { c.run_jit(&mut ram, &mut jit, 1); }
        assert_eq!(jit.stale, 1);
        assert_eq!(c.gpr[2] & 0xFF, before & 0xFF, "the old ADDIU 1 ran after the rewrite");
        assert!(c.gpr[2] >= before + 0x100);
    }

    #[test]
    /// Speed: a loop of 4 blocks that store (not pure), linked or not
    #[test]
    #[ignore]
    fn bench_linked_blocks() {
        // 4 blocks: SW r3, k(r9); ADDIU r3, r3, 1; J next; NOP ... the last BNE r2 back
        let mut code = Vec::new();
        for k in 0..4u32 {
            let next = BASE + 16 * (k + 1);
            code.extend([i(0x2B, 9, 3, 4 * k), i(0x09, 3, 3, 1), 2 << 26 | (next >> 2 & 0x03FF_FFFF), 0]);
        }
        code.extend([i(0x09, 2, 2, 0xFFFF), i(0x05, 2, 0, (-(code.len() as i32) - 2) as u32), 0]);
        let end = BASE + 4 * code.len() as u32;
        code.extend([2 << 26 | (end >> 2 & 0x03FF_FFFF), 0]);
        let mut ram = Ram(vec![0; 0x40_0000]);
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        let mut c = R5900::new();
        c.jump(BASE);
        c.gpr[2] = 2_000_000;
        c.gpr[9] = 0x8010_0000;
        let mut jit = Jit::new();
        let t = std::time::Instant::now();
        while c.pc != end { c.run_jit(&mut ram, &mut jit, 256); }
        let el = t.elapsed();
        println!("{} block runs ({} linked) in {:?}: {:.1} ns a block", jit.runs, jit.linked, el, el.as_nanos() as f64 / jit.runs as f64);
    }

    #[test]
    fn exceptions_in_blocks_and_delay_slots() {
        // LW r3, 1(r9) (misaligned: AdEL) ... the handler at 8000_0180 is a loop
        let mut ram = Ram(vec![0; 0x40_0000]);
        let code = [i(0x09, 0, 2, 5), i(0x23, 9, 3, 1), i(0x09, 0, 4, 7)];
        for (k, w) in code.iter().enumerate() { ram.write32(0x1000 + 4 * k as u32, *w); }
        ram.write32(0x180, 2 << 26 | (0x8000_0180u32 >> 2 & 0x03FF_FFFF));
        let mut c = R5900::new();
        c.cop0[STATUS] = 1 << 30;
        c.gpr[9] = 0x8010_0000;
        c.jump(BASE);
        let mut jit = Jit::new();
        jit.hot = 1;
        c.run_jit(&mut ram, &mut jit, 1);
        assert_eq!((c.gpr[2], c.gpr[4]), (5, 0));
        assert_eq!(c.pc, 0x8000_0180);
        assert_eq!(c.cop0[EPC], BASE + 4);
        assert_eq!(c.cop0[CAUSE] >> 31, 0);
        // the same in a delay slot: EPC is the branch, Cause.BD set
        let code = [i(0x04, 0, 0, 4), i(0x23, 9, 3, 1)];
        for (k, w) in code.iter().enumerate() { ram.write32(0x2000 + 4 * k as u32, *w); }
        c.cop0[STATUS] = 1 << 30;
        c.jump(0x8000_2000);
        c.run_jit(&mut ram, &mut jit, 1);
        assert_eq!(c.pc, 0x8000_0180);
        assert_eq!(c.cop0[EPC], 0x8000_2000);
        assert_eq!(c.cop0[CAUSE] >> 31, 1);
        // ADDI r5, r6, 1 with r6 = 7FFF_FFFF: overflow (r5 kept); ADD after it never runs
        let code = [i(0x08, 7, 7, 1), i(0x08, 6, 5, 1), r(0, 7, 7, 8, 0, 0x20)];
        for (k, w) in code.iter().enumerate() { ram.write32(0x3000 + 4 * k as u32, *w); }
        c.cop0[STATUS] = 1 << 30;
        c.gpr[5] = 0x55;
        c.gpr[6] = 0x7FFF_FFFF;
        c.gpr[7] = 1;
        c.gpr[8] = 0;
        c.jump(0x8000_3000);
        c.run_jit(&mut ram, &mut jit, 1);
        assert_eq!(c.pc, 0x8000_0180);
        assert_eq!(c.cop0[EPC], 0x8000_3004);
        assert_eq!(c.cop0[CAUSE] >> 2 & 31, EXC_OV);
        assert_eq!((c.gpr[5], c.gpr[7], c.gpr[8]), (0x55, 2, 0));
    }
}
