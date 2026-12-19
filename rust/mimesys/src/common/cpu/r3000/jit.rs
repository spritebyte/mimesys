//! The R3000's JIT (used for the PS2's IOP): runs of MIPS I code in RAM translated to host
//! code with Cranelift, giving the same results, cycle for cycle, as `R3000::step`.
//!
//! - A block runs from its start to the first branch or jump and its delay slot, or up to
//!   the first instruction it doesn't translate (that one is left to the interpreter), at
//!   most `MAX_LEN` instructions. Only code in RAM (physical below 0080_0000) is translated.
//! - Translated: the ALU instructions, shifts, LUI, the branches and jumps, and the loads /
//!   stores LB LH LW LBU LHU SB SH SW (RAM straight; anything else through the bus as the
//!   interpreter would). Not: MULT / DIV and HI / LO (multiplier timing), LWL / LWR /
//!   SWL / SWR, COP0 / COP2, SYSCALL / BREAK, traps, reserved instructions.
//! - The load delay is followed as the interpreter does: a load's value is written one
//!   instruction later, unless that instruction writes the same register (or loads it).
//!   A block that ends with a load in flight leaves it in `R3000::load`.
//! - A misaligned access or an ADD / SUB / ADDI overflow stops the block before that
//!   instruction with the CPU exactly as the interpreter would have it there (delay slot
//!   included); the interpreter then runs it and takes the exception.
//! - Each instruction is one cycle; a block runs only if the cycles left in the run hold it
//!   whole, so interrupts and the rest of the machine see the same timing as when stepping.
//!   Interrupts are taken between blocks (nothing a block runs can raise one: the IOP's
//!   interrupt line only changes outside the CPU's run).
//! - Code can change (modules are loaded, DMA writes RAM): a block compares its code words
//!   with RAM before it runs, and is translated again if they differ. With write counters
//!   per 256-byte page (`PageGens`, `set_pages`: every writer of RAM counts its writes,
//!   translated stores too) it compares only when its pages were written since it last
//!   looked.

use super::*;
use cranelift_codegen::ir::{self, condcodes::IntCC, types, AbiParam, InstBuilder, MemFlagsData, Value};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{Linkage, Module};

/// A translated block: returns the instructions (cycles) it ran
pub type BlockFn = unsafe extern "C" fn(*mut Ctx) -> u32;

const MAX_LEN: usize = 32;

/// RAM pages for write counting: 256 bytes, 8192 of them (2 MB; larger RAMs share counters)
pub const PAGE_SHIFT: u32 = 8;
pub const PAGES: usize = 1 << 13;

/// Writes to RAM counted per page, for `IopJit::set_pages`: whoever writes RAM other than
/// the JIT's own stores (the interpreter's / other CPUs' stores through the bus, DMA) calls
/// `touch`. A new table (a loaded state) has a new `id`, so blocks check their code again.
pub struct PageGens { id: u64, g: Box<[u32]> }

impl Default for PageGens {
    fn default() -> Self {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        Self { id: N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1, g: vec![0; PAGES].into_boxed_slice() }
    }
}

impl PageGens {
    /// RAM at (physical / RAM offset) `pa` was written
    #[inline]
    pub fn touch(&mut self, pa: u32) {
        let p = (pa >> PAGE_SHIFT) as usize & (PAGES - 1);
        self.g[p] = self.g[p].wrapping_add(1);
    }
    pub fn view(&mut self) -> PageView { PageView { id: self.id, p: self.g.as_mut_ptr() } }
    /// Writes counted on `pa`'s page so far
    pub fn count(&self, pa: u32) -> u32 { self.g[(pa >> PAGE_SHIFT) as usize & (PAGES - 1)] }
}

/// `PageGens` as the JIT reads (and its stores count) them while it runs: the table must
/// stay alive and in place while given to `set_pages`
#[derive(Clone, Copy)]
pub struct PageView { id: u64, p: *mut u32 }

/// `PS2_IOP_JIT_PAGES=0`: blocks compare their code with RAM before every run (old)
fn pages_on() -> bool {
    #[cfg(test)]
    if let Some(v) = PAGES_TEST.with(|c| c.get()) { return v; }
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("PS2_IOP_JIT_PAGES").map_or(true, |v| v != "0"))
}

#[cfg(test)]
thread_local! { pub(crate) static PAGES_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) }; }
const MAX_COMPILED: usize = 100_000;

/// What a block gets
#[repr(C)]
pub struct Ctx {
    cpu: *mut R3000,
    /// a `*mut &mut dyn R3000Bus`
    bus: *mut u8,
    /// the RAM (physical 0 up, mirrored by `ram_mask`)
    ram: *mut u8,
    /// page write counters (`PAGES` of them): stores to RAM add 1
    pg: *mut u32,
}

struct Block {
    f: Option<BlockFn>,
    /// where it starts
    pc: u32,
    words: Box<[u32]>,
    /// RAM offset of the first word
    off: usize,
    /// which translation (a background result lands only on its own)
    ver: u32,
    /// waiting for the background compiler
    waiting: bool,
    /// the pages its code is on, and their write counts when it was last found unchanged
    pg: [usize; 2],
    seen: [u32; 2],
}

/// Cranelift's state for translating blocks (one per thread that translates)
struct Compiler { module: Option<JITModule>, fctx: FunctionBuilderContext, names: u64 }

struct Job { pc: u32, idx: u32, ver: u32, epoch: u32, ins: Vec<u32>, mask: u32 }
struct Done { idx: u32, ver: u32, epoch: u32, f: usize }
enum Msg { Job(Job), Free }

/// Blocks translated on thread `iop-jit` (`use_background`)
struct Bg {
    tx: Option<std::sync::mpsc::Sender<Msg>>,
    rx: std::sync::mpsc::Receiver<Done>,
    join: Option<std::thread::JoinHandle<()>>,
    pending: usize,
}

impl Drop for Bg {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(j) = self.join.take() { let _ = j.join(); }
    }
}

pub struct IopJit {
    comp: Compiler,
    bg: Option<Bg>,
    vers: u32,
    epoch: u32,
    /// block index + 1 (0: none) by RAM word: the block starting there (its `pc` tells
    /// which of RAM's mirrors)
    map: Vec<u32>,
    /// starts seen at each RAM word while no block is there (`hot`)
    heat: Vec<u8>,
    blocks: Vec<Block>,
    /// a block is translated once it has started this many times
    pub hot: u32,
    compiled: usize,
    /// counters: blocks run, instructions stepped by the interpreter, blocks translated,
    /// translated again (code changed)
    pub runs: u64,
    pub stepped: u64,
    pub translated: u64,
    pub stale: u64,
    /// why instructions were stepped: can't enter a block here, no block (cold / not
    /// translatable / waiting), the run's cycles too few, the block stopped at once
    pub why: [u64; 4],
    /// instructions stepped by kind (`op_key`)
    pub ops: Box<[u64; 128]>,
    /// the page write counters (`set_pages`), and their table's id
    pages: Option<PageView>,
    pg_id: u64,
    /// counters for translated stores with no `set_pages`
    scratch: Box<[u32]>,
    /// code checks: blocks whose words were compared with RAM
    pub compared: u64,
}

// (the module's code is only touched by the owner)
unsafe impl Send for IopJit {}

impl Default for IopJit {
    fn default() -> Self { Self::new() }
}

/// RAM mirror mask for a RAM of `len` bytes
fn ram_mask(len: usize) -> u32 { (len - 1) as u32 }

impl IopJit {
    pub fn new() -> Self {
        Self {
            comp: Compiler { module: None, fctx: FunctionBuilderContext::new(), names: 0 }, bg: None, vers: 0, epoch: 0,
            map: Vec::new(), heat: Vec::new(), blocks: Vec::new(), hot: 4, compiled: 0, runs: 0, stepped: 0, translated: 0, stale: 0,
            why: [0; 4], ops: Box::new([0; 128]),
            pages: None, pg_id: 0, scratch: vec![0; PAGES].into_boxed_slice(), compared: 0,
        }
    }

    /// The RAM's page write counters for the next `run`s (None: compare every time). A
    /// table with a new id (a new machine / a loaded state) makes every block check again.
    pub fn set_pages(&mut self, v: Option<PageView>) {
        let v = v.filter(|_| pages_on());
        if let Some(v) = v {
            if v.id != self.pg_id {
                self.pg_id = v.id;
                for b in &mut self.blocks { b.seen = [u32::MAX; 2]; }
            }
        }
        self.pages = v;
    }

    /// The write counts of a block's pages now (None: no counters)
    fn gens(&self, pg: [usize; 2]) -> Option<[u32; 2]> {
        // SAFETY: `set_pages`' table has PAGES counters and stays alive while it is set
        self.pages.map(|v| unsafe { [*v.p.add(pg[0]), *v.p.add(pg[1])] })
    }

    /// Forget every block (their code is freed once there are many)
    pub fn flush(&mut self) {
        self.map.fill(0);
        self.heat.fill(0);
        self.blocks.clear();
        self.epoch = self.epoch.wrapping_add(1);
        if self.compiled > MAX_COMPILED {
            if let Some(m) = self.comp.module.take() { unsafe { m.free_memory(); } }
            if let Some(tx) = self.bg.as_ref().and_then(|b| b.tx.as_ref()) { let _ = tx.send(Msg::Free); }
            self.compiled = 0;
        }
    }

    /// Translate on thread `iop-jit` from now on (blocks are stepped until theirs is ready)
    pub fn use_background(&mut self) {
        if self.bg.is_some() { return; }
        let (tx, rx) = std::sync::mpsc::channel::<Msg>();
        let (dtx, drx) = std::sync::mpsc::channel::<Done>();
        let join = std::thread::Builder::new().name("iop-jit".into()).spawn(move || {
            let mut comp = Compiler { module: None, fctx: FunctionBuilderContext::new(), names: 0 };
            while let Ok(m) = rx.recv() {
                match m {
                    Msg::Job(j) => {
                        let f = comp.emit(j.pc, &j.ins, j.mask);
                        if dtx.send(Done { idx: j.idx, ver: j.ver, epoch: j.epoch, f: f as usize }).is_err() { break; }
                    }
                    Msg::Free => if let Some(m) = comp.module.take() { unsafe { m.free_memory(); } },
                }
            }
        });
        if let Ok(j) = join { self.bg = Some(Bg { tx: Some(tx), rx: drx, join: Some(j), pending: 0 }); }
    }

    /// Translations back from the background thread onto their blocks
    fn take_done(&mut self) {
        let Some(bg) = self.bg.as_mut() else { return };
        if bg.pending == 0 { return; }
        while let Ok(d) = bg.rx.try_recv() {
            bg.pending -= 1;
            if d.epoch != self.epoch { continue; }
            let Some(b) = self.blocks.get_mut(d.idx as usize) else { continue };
            if b.ver != d.ver { continue; }
            // SAFETY: a `BlockFn` from the compiler thread's module, kept until a flush
            // that has thrown this block away
            b.f = Some(unsafe { std::mem::transmute::<usize, BlockFn>(d.f) });
            b.waiting = false;
        }
    }

    /// Tests: until the background thread has answered
    #[cfg(test)]
    pub fn wait_bg(&mut self) {
        while self.bg.as_ref().is_some_and(|b| b.pending > 0) {
            std::thread::sleep(std::time::Duration::from_micros(20));
            self.take_done();
        }
    }

    /// The most stepped instruction kinds (key, count), most first
    pub fn top_stepped(&self, n: usize) -> Vec<(usize, u64)> {
        let mut v: Vec<(usize, u64)> = self.ops.iter().copied().enumerate().filter(|x| x.1 > 0).collect();
        v.sort_by_key(|x| std::cmp::Reverse(x.1));
        v.truncate(n);
        v
    }

    /// Run `cpu` for `budget` cycles or a little more (as many as stepping would: it stops
    /// once `budget` is reached), translated blocks where it can. `ram` is the bus's RAM
    /// (a power of two long, mirrored below 0080_0000; reads and writes of it through the
    /// bus are plain). Returns the cycles run.
    pub fn run(&mut self, cpu: &mut R3000, bus: &mut dyn R3000Bus, ram: &mut [u8], budget: u32) -> u32 {
        let mut used = 0u32;
        let mut bus_ref: &mut dyn R3000Bus = bus;
        self.take_done();
        let mask = ram.len() - 1;
        let op_at = |cpu: &R3000, ram: &[u8]| -> usize {
            if cpu.pc >= 0xC000_0000 || (cpu.pc & 0x1FFF_FFFF) >= 0x80_0000 { return 127; }
            let o = cpu.pc as usize & mask & !3;
            op_key(u32::from_le_bytes(ram[o..o + 4].try_into().unwrap()))
        };
        while used < budget {
            let enter = Self::can_enter(cpu);
            let f = if enter { self.get(cpu.pc, ram) } else { None };
            let Some((f, len)) = f else {
                self.why[if enter { 1 } else { 0 }] += 1;
                self.ops[op_at(cpu, ram)] += 1;
                used += cpu.step(&mut *bus_ref);
                self.stepped += 1;
                continue;
            };
            // (a block that runs past the run's end is run whole: the caller owes the IOP
            // less next time, as after an interpreted instruction of several cycles; so
            // runs end where blocks do and the next starts where a block starts)
            if len > budget - used && !overrun_on() {
                self.why[2] += 1;
                self.ops[op_at(cpu, ram)] += 1;
                used += cpu.step(&mut *bus_ref);
                self.stepped += 1;
                continue;
            }
            let pg = match self.pages { Some(v) => v.p, None => self.scratch.as_mut_ptr() };
            let mut ctx = Ctx { cpu: &mut *cpu as *mut R3000, bus: &mut bus_ref as *mut &mut dyn R3000Bus as *mut u8, ram: ram.as_mut_ptr(), pg };
            // SAFETY: the block reads / writes the CPU, RAM (masked to its length) and calls
            // the bus through the context, all alive and exclusive here
            let n = unsafe { f(&mut ctx) };
            used += n;
            self.runs += 1;
            if n == 0 {
                // (stopped on its first instruction: the interpreter runs it)
                self.why[3] += 1;
                self.ops[op_at(cpu, ram)] += 1;
                used += cpu.step(&mut *bus_ref);
                self.stepped += 1;
            }
        }
        used
    }

    /// The CPU is where a block can start: not in a delay slot, no interrupt to take,
    /// kernel mode, cache not isolated (a load in flight is fine: the block lands it after
    /// its first instruction, `PS2_IOP_JIT_LOAD_IN=0`: stepped as before 0478). (The
    /// instruction trace kept for crash reports, `R3000::set_trace`, then only has the
    /// instructions stepped.)
    fn can_enter(cpu: &R3000) -> bool {
        !cpu.branch_pending && (cpu.load.0 == 0 || load_in_on()) && cpu.next_load.0 == 0 && cpu.next_pc == cpu.pc.wrapping_add(4)
            && !cpu.irq_ready() && cpu.cop0[SR] & (SR_KUC | SR_ISC) == 0 && cpu.pc & 3 == 0
            && cpu.pc < 0xC000_0000 && (cpu.pc & 0x1FFF_FFFF) < 0x80_0000
    }

    /// The block at `pc` and its length, once hot and translated (the code words checked)
    fn get(&mut self, pc: u32, ram: &[u8]) -> Option<(BlockFn, u32)> {
        if self.map.len() != ram.len() / 4 {
            self.map = vec![0; ram.len() / 4];
            self.heat = vec![0; ram.len() / 4];
        }
        let w = (pc & ram_mask(ram.len())) as usize >> 2;
        let e = self.map[w];
        let idx = if e != 0 && self.blocks[e as usize - 1].pc == pc { e - 1 } else {
            let h = &mut self.heat[w];
            *h = h.saturating_add(1);
            if (*h as u32) < self.hot { return None; }
            *h = 0;
            // (a block for another mirror of this RAM is replaced)
            let i = if e != 0 { e - 1 } else { self.blocks.len() as u32 };
            let b = self.translate(pc, ram, i);
            if i as usize == self.blocks.len() { self.blocks.push(b); } else { self.blocks[i as usize] = b; }
            self.map[w] = i + 1;
            i
        };
        let b = &self.blocks[idx as usize];
        if b.waiting { return None; }
        // (its pages not written since it last looked: the code is the same)
        let now = self.gens(b.pg);
        if now.is_some_and(|g| g == b.seen) { return Some((b.f?, b.words.len() as u32)); }
        self.compared += 1;
        let n = 4 * b.words.len();
        let same = if b.off + n <= ram.len() {
            // SAFETY: the words as their bytes (u32 has no padding; little-endian as RAM)
            let wb = unsafe { std::slice::from_raw_parts(b.words.as_ptr() as *const u8, n) };
            cfg!(target_endian = "little") && &ram[b.off..b.off + n] == wb
        } else {
            b.words.iter().enumerate().all(|(k, &w)| {
                let o = (b.off + 4 * k) & (ram.len() - 1);
                u32::from_le_bytes(ram[o..o + 4].try_into().unwrap()) == w
            })
        };
        if !same {
            self.stale += 1;
            let nb = self.translate(pc, ram, idx);
            self.blocks[idx as usize] = nb;
        } else if let Some(g) = now {
            self.blocks[idx as usize].seen = g;
        }
        let b = &self.blocks[idx as usize];
        Some((b.f?, b.words.len() as u32))
    }

    fn translate(&mut self, pc: u32, ram: &[u8], idx: u32) -> Block {
        let off = (pc & ram_mask(ram.len())) as usize;
        let ins = scan(ram, off);
        let last = (off + 4 * ins.len().max(1) - 1) & (ram.len() - 1);
        let pg = [off >> PAGE_SHIFT & (PAGES - 1), last >> PAGE_SHIFT & (PAGES - 1)];
        // (the counts as the words were read: a later write changes them)
        let seen = self.gens(pg).unwrap_or([u32::MAX; 2]);
        self.translated += 1;
        self.vers = self.vers.wrapping_add(1);
        let ver = self.vers;
        if ins.is_empty() {
            let o = off & (ram.len() - 1);
            let w = u32::from_le_bytes(ram[o..o + 4].try_into().unwrap());
            return Block { f: None, pc, words: Box::new([w]), off, ver, waiting: false, pg, seen };
        }
        let words: Box<[u32]> = ins.clone().into_boxed_slice();
        self.compiled += 1;
        let mask = ram_mask(ram.len());
        if let Some(bg) = self.bg.as_mut() {
            if bg.tx.as_ref().is_some_and(|tx| tx.send(Msg::Job(Job { pc, idx, ver, epoch: self.epoch, ins, mask })).is_ok()) {
                bg.pending += 1;
                return Block { f: None, pc, words, off, ver, waiting: true, pg, seen };
            }
            return Block { f: None, pc, words, off, ver, waiting: false, pg, seen };
        }
        let f = self.comp.emit(pc, &words, mask);
        Block { f: Some(f), pc, words, off, ver, waiting: false, pg, seen }
    }
}

/// The instructions of the block at RAM offset `off` (empty: the first isn't translated)
fn scan(ram: &[u8], off: usize) -> Vec<u32> {
    let word = |k: usize| { let o = (off + 4 * k) & (ram.len() - 1); u32::from_le_bytes(ram[o..o + 4].try_into().unwrap()) };
    let mut ins = Vec::new();
    while ins.len() < MAX_LEN {
        let i = word(ins.len());
        if !supported(i) { break; }
        if is_branch(i) {
            let d = word(ins.len() + 1);
            // (the delay slot too, if it's an ordinary instruction)
            if ins.len() + 2 > MAX_LEN || !supported(d) || is_branch(d) { break; }
            ins.push(i);
            ins.push(d);
            break;
        }
        ins.push(i);
        // (the RAM's end: blocks don't straddle its mirrors)
        if (off + 4 * ins.len()) & (ram.len() - 1) == 0 { break; }
    }
    ins
}

impl Compiler {
    fn module(&mut self) -> &mut JITModule {
        if self.module.is_none() {
            let mut b = JITBuilder::with_flags(&[("opt_level", "none"), ("enable_verifier", "false")], cranelift_module::default_libcall_names()).expect("host ISA");
            crate::common::jit_mem::use_packed(&mut b);
            self.module = Some(JITModule::new(b));
        }
        self.module.as_mut().unwrap()
    }

    fn emit(&mut self, pc: u32, ins: &[u32], mask: u32) -> BlockFn {
        self.names += 1;
        let name = format!("iop_{:08x}_{}", pc, self.names);
        let module = self.module();
        let ptr = module.target_config().pointer_type();
        let cc = module.target_config().default_call_conv;
        let tcfg = module.target_config();
        let mut ctx = module.make_context();
        ctx.func.signature.params.push(AbiParam::new(ptr));
        ctx.func.signature.returns.push(AbiParam::new(types::I32));
        let mut fctx = std::mem::replace(&mut self.fctx, FunctionBuilderContext::new());
        {
            let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            b.seal_block(entry);
            let c = b.block_params(entry)[0];
            let fl = MemFlagsData::trusted();
            let cpu = b.ins().load(ptr, fl, c, std::mem::offset_of!(Ctx, cpu) as i32);
            let ram = b.ins().load(ptr, fl, c, std::mem::offset_of!(Ctx, ram) as i32);
            let pg = b.ins().load(ptr, fl, c, std::mem::offset_of!(Ctx, pg) as i32);
            let mut e = Em { b, c, cpu, ram, pg, ptr, cc, fl, mask, pend: None, start: pc };
            e.block(ins);
            e.b.finalize(tcfg);
        }
        self.fctx = fctx;
        let module = self.module.as_mut().unwrap();
        let id = module.declare_function(&name, Linkage::Local, &ctx.func.signature).expect("declare");
        module.define_function(id, &mut ctx).expect("IOP JIT: define");
        module.clear_context(&mut ctx);
        module.finalize_definitions().expect("finalize");
        let code = module.get_finalized_function(id);
        // SAFETY: the function was built with the `BlockFn` signature
        unsafe { std::mem::transmute::<*const u8, BlockFn>(code) }
    }
}

/// Instructions the JIT translates (anything else: the interpreter)
fn supported(i: u32) -> bool {
    match i >> 26 {
        0x00 => matches!(i & 0x3F, 0x00 | 0x02 | 0x03 | 0x04 | 0x06 | 0x07 | 0x08 | 0x09 | 0x20..=0x27 | 0x2A | 0x2B),
        0x01..=0x0F => true,
        0x20 | 0x21 | 0x23 | 0x24 | 0x25 | 0x28 | 0x29 | 0x2B => true,
        _ => false,
    }
}

fn is_branch(i: u32) -> bool {
    match i >> 26 {
        0x00 => matches!(i & 0x3F, 0x08 | 0x09),
        0x01..=0x07 => true,
        _ => false,
    }
}

// ---- helpers translated code calls (slow memory paths)

unsafe fn parts<'a>(c: *mut Ctx) -> (&'a mut R3000, &'a mut dyn R3000Bus) {
    // SAFETY: `run` built the context from live, exclusive references
    unsafe { (&mut *(*c).cpu, &mut **((*c).bus as *mut &mut dyn R3000Bus)) }
}

/// A load that isn't RAM, as `R3000::loadN` (aligned, kernel mode: checked)
unsafe extern "C" fn h_load(c: *mut Ctx, va: u32, size: u32) -> u32 {
    let (cpu, bus) = unsafe { parts(c) };
    if R3000::scratch_hit(va) {
        let o = (va & 0x3FF) as usize;
        return match size { 1 => cpu.scratch[o] as u32, 2 => u16::from_le_bytes([cpu.scratch[o], cpu.scratch[o + 1]]) as u32,
            _ => u32::from_le_bytes(cpu.scratch[o..o + 4].try_into().unwrap()) };
    }
    if va >= 0xC000_0000 { return if size == 4 && va == 0xFFFE_0130 { cpu.cache_ctrl } else { 0 }; }
    let pa = va & SEG_MASK[(va >> 29) as usize];
    match size { 1 => bus.read8(pa) as u32, 2 => bus.read16(pa) as u32, _ => bus.read32(pa) }
}

/// A store that isn't RAM, as `R3000::storeN`
unsafe extern "C" fn h_store(c: *mut Ctx, va: u32, v: u32, size: u32, pc: u32) {
    let (cpu, bus) = unsafe { parts(c) };
    if va >= 0xC000_0000 {
        if size == 4 && va == 0xFFFE_0130 { cpu.cache_ctrl = v; }
        return;
    }
    if R3000::scratch_hit(va) {
        let o = (va & 0x3FF) as usize;
        match size { 1 => cpu.scratch[o] = v as u8, 2 => cpu.scratch[o..o + 2].copy_from_slice(&(v as u16).to_le_bytes()),
            _ => cpu.scratch[o..o + 4].copy_from_slice(&v.to_le_bytes()) }
        return;
    }
    IOP_PC.store(pc, std::sync::atomic::Ordering::Relaxed);
    let pa = va & SEG_MASK[(va >> 29) as usize];
    match size { 1 => bus.write8(pa, v as u8), 2 => bus.write16(pa, v as u16), _ => bus.write32(pa, v) }
}

struct Em<'a> {
    b: FunctionBuilder<'a>,
    c: Value,
    cpu: Value,
    ram: Value,
    /// the page write counters (`Ctx::pg`)
    pg: Value,
    ptr: ir::Type,
    cc: cranelift_codegen::isa::CallConv,
    fl: MemFlagsData,
    mask: u32,
    /// a load in flight (register, value): written after the next instruction
    pend: Option<(u32, Value)>,
    start: u32,
}

fn off_reg(r: u32) -> i32 { (std::mem::offset_of!(R3000, regs) + 4 * r as usize) as i32 }

impl Em<'_> {
    fn reg(&mut self, r: u32) -> Value {
        if r == 0 { return self.b.ins().iconst(types::I32, 0); }
        self.b.ins().load(types::I32, self.fl, self.cpu, off_reg(r))
    }
    fn put(&mut self, r: u32, v: Value) { if r != 0 { self.b.ins().store(self.fl, v, self.cpu, off_reg(r)); } }
    fn st32(&mut self, v: Value, off: usize) { self.b.ins().store(self.fl, v, self.cpu, off as i32); }
    fn c32(&mut self, v: u32) -> Value { self.b.ins().iconst(types::I32, v as i32 as i64) }

    /// The CPU as the interpreter has it just before instruction `k` (at `pc`), with `next`
    /// the address after it and `slot` whether it's a delay slot; `k` cycles run
    fn state_at(&mut self, pc: u32, next: Value, slot: bool, k: u32) {
        let p = self.c32(pc);
        self.st32(p, std::mem::offset_of!(R3000, pc));
        self.st32(next, std::mem::offset_of!(R3000, next_pc));
        let bp = self.b.ins().iconst(types::I8, slot as i64);
        self.b.ins().store(self.fl, bp, self.cpu, std::mem::offset_of!(R3000, branch_pending) as i32);
        let lo = std::mem::offset_of!(R3000, load);
        // (tuple (u8, u32): find the fields' offsets at run time once, see `load_layout`)
        let (o_r, o_v) = load_layout();
        // (before the first instruction the load in flight is the one the block came in with)
        if k > 0 {
            let (r, v) = match self.pend { Some((r, v)) => (r, v), None => (0, self.c32(0)) };
            let rr = self.b.ins().iconst(types::I8, r as i64);
            self.b.ins().store(self.fl, rr, self.cpu, (lo + o_r) as i32);
            self.b.ins().store(self.fl, v, self.cpu, (lo + o_v) as i32);
        }
        let nlo = std::mem::offset_of!(R3000, next_load);
        let z8 = self.b.ins().iconst(types::I8, 0);
        self.b.ins().store(self.fl, z8, self.cpu, (nlo + o_r) as i32);
        let cy = self.b.ins().load(types::I64, self.fl, self.cpu, std::mem::offset_of!(R3000, cycles) as i32);
        let cy = self.b.ins().iadd_imm(cy, k as i64);
        self.b.ins().store(self.fl, cy, self.cpu, std::mem::offset_of!(R3000, cycles) as i32);
    }

    /// Stop before instruction `k` if `cond` (cold): the interpreter runs it
    fn bail_if(&mut self, cond: Value, k: u32, pc: u32, slot_next: Option<Value>) {
        let (stop, go) = (self.b.create_block(), self.b.create_block());
        self.b.set_cold_block(stop);
        self.b.ins().brif(cond, stop, &[], go, &[]);
        self.b.seal_block(stop);
        self.b.seal_block(go);
        self.b.switch_to_block(stop);
        let (next, slot) = match slot_next { Some(n) => (n, true), None => (self.c32(pc.wrapping_add(4)), false) };
        self.state_at(pc, next, slot, k);
        let r = self.c32(k);
        self.b.ins().return_(&[r]);
        self.b.switch_to_block(go);
    }

    fn call(&mut self, f: usize, args: &[Value], ret: bool) -> Option<Value> {
        let mut s = ir::Signature::new(self.cc);
        s.params.push(AbiParam::new(self.ptr));
        for _ in args { s.params.push(AbiParam::new(types::I32)); }
        if ret { s.returns.push(AbiParam::new(types::I32)); }
        let sr = self.b.import_signature(s);
        let fv = self.b.ins().iconst(self.ptr, f as i64);
        let mut a = vec![self.c];
        a.extend_from_slice(args);
        let call = self.b.ins().call_indirect(sr, fv, &a);
        ret.then(|| self.b.inst_results(call)[0])
    }

    /// RAM address for `va` (known aligned, kernel mode), or None (go through the helper)
    /// as a branch: returns (ram block taken?, host address) via blocks
    fn mem<F: FnOnce(&mut Self, Value) -> Option<Value>, G: FnOnce(&mut Self) -> Option<Value>>(&mut self, va: Value, fast: F, slow: G, ret: bool) -> Option<Value> {
        // RAM: va below C0000000 and (va & 1FFFFFFF) below 0080_0000
        let hi = self.b.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, va, 0xC000_0000u32 as i32 as i64);
        let pa = self.b.ins().band_imm(va, 0x1FFF_FFFF);
        let io = self.b.ins().icmp_imm(IntCC::UnsignedGreaterThanOrEqual, pa, 0x80_0000);
        let not_ram = self.b.ins().bor(hi, io);
        let (fb, sb, done) = (self.b.create_block(), self.b.create_block(), self.b.create_block());
        if ret { self.b.append_block_param(done, types::I32); }
        self.b.set_cold_block(sb);
        self.b.ins().brif(not_ram, sb, &[], fb, &[]);
        self.b.seal_block(fb);
        self.b.seal_block(sb);
        self.b.switch_to_block(fb);
        let o = self.b.ins().band_imm(pa, self.mask as i64);
        let o = self.b.ins().uextend(self.ptr, o);
        let h = self.b.ins().iadd(self.ram, o);
        let v = fast(self, h);
        match v { Some(v) => { self.b.ins().jump(done, &[v.into()]); } None => { self.b.ins().jump(done, &[]); } }
        self.b.switch_to_block(sb);
        let v = slow(self);
        match v { Some(v) => { self.b.ins().jump(done, &[v.into()]); } None => { self.b.ins().jump(done, &[]); } }
        self.b.seal_block(done);
        self.b.switch_to_block(done);
        ret.then(|| self.b.block_params(done)[0])
    }

    fn block(&mut self, ins: &[u32]) {
        let n = ins.len();
        let branch = n >= 2 && is_branch(ins[n - 2]);
        // the branch's target (taken or not), set once it has run
        let mut next_after: Option<Value> = None;
        for (k, &i) in ins.iter().enumerate() {
            let pc = self.start.wrapping_add(4 * k as u32);
            let slot = branch && k == n - 1;
            let slot_next = if slot { next_after } else { None };
            let (wrote, load) = self.instr(i, pc, k as u32, slot_next, &mut next_after);
            if k == 0 { self.land_entry_load(wrote, load.map(|l| l.0)); }
            // the load in flight lands now, unless this instruction wrote / loads that register
            if let Some((pr, pv)) = self.pend.take() {
                if wrote != Some(pr) && load.map(|l| l.0) != Some(pr) { self.put(pr, pv); }
            }
            self.pend = load.filter(|l| l.0 != 0);
        }
        // the end: the next instruction, any load still in flight, the cycles
        let last = self.start.wrapping_add(4 * (n as u32 - 1));
        let next = match next_after { Some(t) if branch => t, _ => self.c32(last.wrapping_add(4)) };
        self.st32(next, std::mem::offset_of!(R3000, pc));
        let n4 = self.b.ins().iadd_imm(next, 4);
        self.st32(n4, std::mem::offset_of!(R3000, next_pc));
        let lpc = self.c32(last);
        self.st32(lpc, std::mem::offset_of!(R3000, cur_pc));
        let f = self.b.ins().iconst(types::I8, 0);
        self.b.ins().store(self.fl, f, self.cpu, std::mem::offset_of!(R3000, branch_pending) as i32);
        let (o_r, o_v) = load_layout();
        let lo = std::mem::offset_of!(R3000, load);
        let (r, v) = match self.pend { Some((r, v)) => (r, v), None => (0, self.c32(0)) };
        let rr = self.b.ins().iconst(types::I8, r as i64);
        self.b.ins().store(self.fl, rr, self.cpu, (lo + o_r) as i32);
        self.b.ins().store(self.fl, v, self.cpu, (lo + o_v) as i32);
        let cy = self.b.ins().load(types::I64, self.fl, self.cpu, std::mem::offset_of!(R3000, cycles) as i32);
        let cy = self.b.ins().iadd_imm(cy, n as i64);
        self.b.ins().store(self.fl, cy, self.cpu, std::mem::offset_of!(R3000, cycles) as i32);
        let r = self.c32(n as u32);
        self.b.ins().return_(&[r]);
    }

    /// The load the block came in with (`R3000::load`, register 0: none) lands after the
    /// first instruction, unless that wrote or loads the same register
    fn land_entry_load(&mut self, wrote: Option<u32>, loads: Option<u32>) {
        let (o_r, o_v) = load_layout();
        let lo = std::mem::offset_of!(R3000, load);
        let r = self.b.ins().uload8(types::I32, self.fl, self.cpu, (lo + o_r) as i32);
        let mut go = self.b.ins().icmp_imm(IntCC::NotEqual, r, 0);
        for w in [wrote, loads].into_iter().flatten() {
            let ne = self.b.ins().icmp_imm(IntCC::NotEqual, r, w as i64);
            go = self.b.ins().band(go, ne);
        }
        let (yes, done) = (self.b.create_block(), self.b.create_block());
        self.b.ins().brif(go, yes, &[], done, &[]);
        self.b.seal_block(yes);
        self.b.switch_to_block(yes);
        let v = self.b.ins().load(types::I32, self.fl, self.cpu, (lo + o_v) as i32);
        let a = self.b.ins().ishl_imm(r, 2);
        let a = self.b.ins().uextend(self.ptr, a);
        let a = self.b.ins().iadd(self.cpu, a);
        self.b.ins().store(self.fl, v, a, off_reg(0));
        self.b.ins().jump(done, &[]);
        self.b.seal_block(done);
        self.b.switch_to_block(done);
        // (`R3000::load` is rewritten by every exit after this: the block's end, `state_at`)
    }

    /// One instruction; returns (register written now, load started (register, value))
    fn instr(&mut self, i: u32, pc: u32, k: u32, slot_next: Option<Value>, next_after: &mut Option<Value>) -> (Option<u32>, Option<(u32, Value)>) {
        let op = i >> 26;
        let rs = (i >> 21) & 31;
        let rt = (i >> 16) & 31;
        let rd = (i >> 11) & 31;
        let sa = (i >> 6) & 31;
        let imm = i & 0xFFFF;
        let simm = imm as i16 as i32 as u32;
        let link = pc.wrapping_add(8);
        match op {
            0x00 => {
                let f = i & 0x3F;
                match f {
                    0x08 | 0x09 => {
                        let s = self.reg(rs);
                        *next_after = Some(s);
                        if f == 0x09 { let l = self.c32(link); self.put(rd, l); return (Some(rd), None); }
                        return (None, None);
                    }
                    _ => {}
                }
                let s = self.reg(rs);
                let t = self.reg(rt);
                let v = match f {
                    0x00 => self.b.ins().ishl_imm(t, sa as i64),
                    0x02 => self.b.ins().ushr_imm(t, sa as i64),
                    0x03 => self.b.ins().sshr_imm(t, sa as i64),
                    0x04 => { let a = self.b.ins().band_imm(s, 31); self.b.ins().ishl(t, a) }
                    0x06 => { let a = self.b.ins().band_imm(s, 31); self.b.ins().ushr(t, a) }
                    0x07 => { let a = self.b.ins().band_imm(s, 31); self.b.ins().sshr(t, a) }
                    0x20 | 0x22 => {
                        let (v, ov) = if f == 0x20 { self.b.ins().sadd_overflow(s, t) } else { self.b.ins().ssub_overflow(s, t) };
                        self.bail_if(ov, k, pc, slot_next);
                        v
                    }
                    0x21 => self.b.ins().iadd(s, t),
                    0x23 => self.b.ins().isub(s, t),
                    0x24 => self.b.ins().band(s, t),
                    0x25 => self.b.ins().bor(s, t),
                    0x26 => self.b.ins().bxor(s, t),
                    0x27 => { let o = self.b.ins().bor(s, t); self.b.ins().bnot(o) }
                    0x2A => { let c = self.b.ins().icmp(IntCC::SignedLessThan, s, t); self.b.ins().uextend(types::I32, c) }
                    0x2B => { let c = self.b.ins().icmp(IntCC::UnsignedLessThan, s, t); self.b.ins().uextend(types::I32, c) }
                    _ => unreachable!(),
                };
                self.put(rd, v);
                (Some(rd), None)
            }
            0x01 => {
                let s = self.reg(rs);
                let neg = self.b.ins().icmp_imm(IntCC::SignedLessThan, s, 0);
                let take = if rt & 1 != 0 { let one = self.b.ins().iconst(types::I8, 1); self.b.ins().bxor(neg, one) } else { neg };
                let wrote = if rt & 0x1E == 0x10 { let l = self.c32(link); self.put(31, l); Some(31) } else { None };
                self.branch_to(take, pc, simm, next_after);
                (wrote, None)
            }
            0x02 | 0x03 => {
                let t = (pc.wrapping_add(4) & 0xF000_0000) | (i & 0x03FF_FFFF) << 2;
                *next_after = Some(self.c32(t));
                if op == 0x03 { let l = self.c32(link); self.put(31, l); return (Some(31), None); }
                (None, None)
            }
            0x04..=0x07 => {
                let s = self.reg(rs);
                let take = match op {
                    0x04 => { let t = self.reg(rt); self.b.ins().icmp(IntCC::Equal, s, t) }
                    0x05 => { let t = self.reg(rt); self.b.ins().icmp(IntCC::NotEqual, s, t) }
                    0x06 => self.b.ins().icmp_imm(IntCC::SignedLessThanOrEqual, s, 0),
                    _ => self.b.ins().icmp_imm(IntCC::SignedGreaterThan, s, 0),
                };
                self.branch_to(take, pc, simm, next_after);
                (None, None)
            }
            0x08..=0x0F => {
                let s = self.reg(rs);
                let v = match op {
                    0x08 => {
                        let c = self.c32(simm);
                        let (v, ov) = self.b.ins().sadd_overflow(s, c);
                        self.bail_if(ov, k, pc, slot_next);
                        v
                    }
                    0x09 => self.b.ins().iadd_imm(s, simm as i32 as i64),
                    0x0A => { let c = self.b.ins().icmp_imm(IntCC::SignedLessThan, s, simm as i32 as i64); self.b.ins().uextend(types::I32, c) }
                    0x0B => { let c = self.b.ins().icmp_imm(IntCC::UnsignedLessThan, s, simm as i32 as i64); self.b.ins().uextend(types::I32, c) }
                    0x0C => self.b.ins().band_imm(s, imm as i64),
                    0x0D => self.b.ins().bor_imm(s, imm as i64),
                    0x0E => self.b.ins().bxor_imm(s, imm as i64),
                    _ => self.c32(imm << 16),
                };
                self.put(rt, v);
                (Some(rt), None)
            }
            0x20 | 0x21 | 0x23 | 0x24 | 0x25 => {
                let size: u32 = match op { 0x20 | 0x24 => 1, 0x21 | 0x25 => 2, _ => 4 };
                let s = self.reg(rs);
                let va = self.b.ins().iadd_imm(s, simm as i32 as i64);
                if size > 1 {
                    let mis = self.b.ins().band_imm(va, (size - 1) as i64);
                    self.bail_if(mis, k, pc, slot_next);
                }
                let fl = self.fl;
                let v = self.mem(va, |e, h| {
                    Some(match op {
                        0x20 => e.b.ins().sload8(types::I32, fl, h, 0),
                        0x24 => e.b.ins().uload8(types::I32, fl, h, 0),
                        0x21 => e.b.ins().sload16(types::I32, fl, h, 0),
                        0x25 => e.b.ins().uload16(types::I32, fl, h, 0),
                        _ => e.b.ins().load(types::I32, fl, h, 0),
                    })
                }, |e| {
                    let sz = e.c32(size);
                    let v = e.call(h_load as *const () as usize, &[va, sz], true).unwrap();
                    Some(match op {
                        0x20 => { let x = e.b.ins().ireduce(types::I8, v); e.b.ins().sextend(types::I32, x) }
                        0x21 => { let x = e.b.ins().ireduce(types::I16, v); e.b.ins().sextend(types::I32, x) }
                        _ => v,
                    })
                }, true).unwrap();
                (None, Some((rt, v)))
            }
            0x28 | 0x29 | 0x2B => {
                let size: u32 = match op { 0x28 => 1, 0x29 => 2, _ => 4 };
                let s = self.reg(rs);
                let t = self.reg(rt);
                let va = self.b.ins().iadd_imm(s, simm as i32 as i64);
                if size > 1 {
                    let mis = self.b.ins().band_imm(va, (size - 1) as i64);
                    self.bail_if(mis, k, pc, slot_next);
                }
                let fl = self.fl;
                self.mem(va, |e, h| {
                    match size { 1 => { e.b.ins().istore8(fl, t, h, 0); } 2 => { e.b.ins().istore16(fl, t, h, 0); } _ => { e.b.ins().store(fl, t, h, 0); } }
                    // count the write on its page (`PageGens`)
                    let o = e.b.ins().isub(h, e.ram);
                    let p = e.b.ins().ushr_imm(o, PAGE_SHIFT as i64);
                    let p = e.b.ins().band_imm(p, (PAGES - 1) as i64);
                    let p = e.b.ins().ishl_imm(p, 2);
                    let a = e.b.ins().iadd(e.pg, p);
                    let g = e.b.ins().load(types::I32, fl, a, 0);
                    let g = e.b.ins().iadd_imm(g, 1);
                    e.b.ins().store(fl, g, a, 0);
                    None
                }, |e| {
                    let sz = e.c32(size);
                    let p = e.c32(pc);
                    e.call(h_store as *const () as usize, &[va, t, sz, p], false);
                    None
                }, false);
                (None, None)
            }
            _ => unreachable!("not supported: {i:08X}"),
        }
    }

    fn branch_to(&mut self, take: Value, pc: u32, simm: u32, next_after: &mut Option<Value>) {
        let t = self.c32(pc.wrapping_add(4).wrapping_add(simm << 2));
        let f = self.c32(pc.wrapping_add(8));
        *next_after = Some(self.b.ins().select(take, t, f));
    }
}

/// Offsets of the register and value in `R3000::load`'s (u8, u32), found at run time
/// (tuple layout isn't fixed)
fn load_layout() -> (usize, usize) {
    static L: std::sync::OnceLock<(usize, usize)> = std::sync::OnceLock::new();
    *L.get_or_init(|| {
        let t: (u8, u32) = (0xA5, 0x1234_5678);
        let base = &t as *const _ as usize;
        (&t.0 as *const u8 as usize - base, &t.1 as *const u32 as usize - base)
    })
}

/// A block that doesn't fit the run's cycles still runs (`PS2_IOP_JIT_OVERRUN=0`: stepped
/// instead, exact to the cycle as in 0476-0478)
fn overrun_on() -> bool {
    #[cfg(test)]
    if let Some(v) = OVERRUN_TEST.with(|c| c.get()) { return v; }
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("PS2_IOP_JIT_OVERRUN").map_or(true, |v| v != "0"))
}

#[cfg(test)]
thread_local! { pub(crate) static OVERRUN_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) }; }

/// Blocks start with a load in flight (`IopJit::can_enter`)
fn load_in_on() -> bool {
    #[cfg(test)]
    if let Some(v) = LOAD_IN_TEST.with(|c| c.get()) { return v; }
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("PS2_IOP_JIT_LOAD_IN").map_or(true, |v| v != "0"))
}

#[cfg(test)]
thread_local! { pub(crate) static LOAD_IN_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) }; }

/// Blocks are translated on thread `iop-jit` (`PS2_IOP_JIT_BG=0`: on the emulation thread)
pub fn bg_on() -> bool { std::env::var("PS2_IOP_JIT_BG").map_or(true, |v| v != "0") }

/// The name of an `op_key`
pub fn op_name(k: usize) -> String {
    const OPS: [&str; 64] = ["SPECIAL", "REGIMM", "J", "JAL", "BEQ", "BNE", "BLEZ", "BGTZ", "ADDI", "ADDIU", "SLTI", "SLTIU", "ANDI", "ORI", "XORI", "LUI",
        "COP0", "COP1", "COP2", "COP3", "", "", "", "", "", "", "", "", "", "", "", "",
        "LB", "LH", "LWL", "LW", "LBU", "LHU", "LWR", "", "SB", "SH", "SWL", "SW", "", "", "SWR", "",
        "LWC0", "LWC1", "LWC2", "LWC3", "", "", "", "", "SWC0", "SWC1", "SWC2", "SWC3", "", "", "", ""];
    const FN: [&str; 64] = ["SLL", "", "SRL", "SRA", "SLLV", "", "SRLV", "SRAV", "JR", "JALR", "", "", "SYSCALL", "BREAK", "", "",
        "MFHI", "MTHI", "MFLO", "MTLO", "", "", "", "", "MULT", "MULTU", "DIV", "DIVU", "", "", "", "",
        "ADD", "ADDU", "SUB", "SUBU", "AND", "OR", "XOR", "NOR", "", "", "SLT", "SLTU", "", "", "", "",
        "", "", "", "", "", "", "", "", "", "", "", "", "", "", "", ""];
    if k == 127 { return "outside RAM".into(); }
    let n = if k >= 64 { FN[k - 64] } else { OPS[k] };
    if n.is_empty() { format!("op{k:02X}") } else { n.into() }
}

/// A key for counting instruction kinds: 0-63 the opcode, 64-127 SPECIAL's function
pub fn op_key(i: u32) -> usize { if i >> 26 == 0 { 64 + (i & 0x3F) as usize } else { (i >> 26) as usize } }

/// The IOP JIT is used (`PS2_IOP_JIT=0`: the interpreter steps every instruction, as
/// before 0476)
pub fn on() -> bool {
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("PS2_IOP_JIT").map_or(true, |v| v != "0"))
}

#[cfg(test)]
mod tests;
