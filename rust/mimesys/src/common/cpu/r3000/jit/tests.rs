use super::*;

/// 2 MB RAM mirrored below 0080_0000 (as the PS2's IOP sees it), I/O logged, reads of I/O
/// give a value made from the address
struct Bus {
    ram: Vec<u8>,
    io: Vec<(u32, u32, u32)>,
    /// RAM writes counted per page (as the PS2's bus does for `IopJit::set_pages`)
    pg: PageGens,
}

impl Bus {
    fn new() -> Self { Self { ram: vec![0; 0x20_0000], io: Vec::new(), pg: PageGens::default() } }
    fn o(pa: u32) -> usize { (pa & 0x1F_FFFF) as usize }
}

impl R3000Bus for Bus {
    fn read8(&mut self, pa: u32) -> u8 { if pa < 0x80_0000 { self.ram[Self::o(pa)] } else { (pa ^ pa >> 8) as u8 } }
    fn read16(&mut self, pa: u32) -> u16 {
        if pa < 0x80_0000 { let o = Self::o(pa); u16::from_le_bytes([self.ram[o], self.ram[o + 1]]) } else { (pa ^ pa >> 12) as u16 }
    }
    fn read32(&mut self, pa: u32) -> u32 { if pa < 0x80_0000 { let o = Self::o(pa); u32::from_le_bytes(self.ram[o..o + 4].try_into().unwrap()) } else { pa.rotate_left(7) ^ 0x5A5A } }
    fn write8(&mut self, pa: u32, v: u8) { if pa < 0x80_0000 { self.pg.touch(pa); self.ram[Self::o(pa)] = v } else { self.io.push((pa, v as u32, 1)) } }
    fn write16(&mut self, pa: u32, v: u16) { if pa < 0x80_0000 { self.pg.touch(pa); let o = Self::o(pa); self.ram[o..o + 2].copy_from_slice(&v.to_le_bytes()) } else { self.io.push((pa, v as u32, 2)) } }
    fn write32(&mut self, pa: u32, v: u32) { if pa < 0x80_0000 { self.pg.touch(pa); let o = Self::o(pa); self.ram[o..o + 4].copy_from_slice(&v.to_le_bytes()) } else { self.io.push((pa, v, 4)) } }
}

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u32 { self.0 ^= self.0 << 13; self.0 ^= self.0 >> 7; self.0 ^= self.0 << 17; (self.0 >> 16) as u32 }
    fn below(&mut self, n: u32) -> u32 { self.next() % n }
}

const BASE: u32 = 0x1000;

/// A random program: ALU, shifts, loads / stores (RAM near r8, I/O through r9, the
/// scratchpad through r10, sometimes misaligned), ADD / ADDI overflows, MULT / DIV / HI /
/// LO and MFC0 (interpreted), forward branches with delay slots, jumps; ending in a loop
fn program(g: &mut Rng, len: usize) -> Vec<u32> {
    let reg = |g: &mut Rng| [1, 2, 3, 4, 5, 6, 7, 11, 12, 13, 31][g.below(11) as usize];
    let mut p: Vec<u32> = Vec::new();
    for k in 0..len {
        let (s, mut t, d) = (reg(g), reg(g), reg(g));
        // (often the register the instruction before loaded: load-delay corners)
        let prev = p.last().copied().unwrap_or(0);
        if matches!(prev >> 26, 0x20..=0x26) && g.below(2) == 0 { t = prev >> 16 & 31; }
        let w = match g.below(24) {
            0 => s << 21 | t << 16 | d << 11 | [0x21, 0x23, 0x24, 0x25, 0x26, 0x27, 0x2A, 0x2B][g.below(8) as usize],
            1 => t << 16 | d << 11 | g.below(32) << 6 | [0x00, 0x02, 0x03][g.below(3) as usize],
            2 => s << 21 | t << 16 | d << 11 | [0x04, 0x06, 0x07][g.below(3) as usize],
            3 => s << 21 | t << 16 | d << 11 | [0x20, 0x22][g.below(2) as usize],           // ADD / SUB (overflow)
            4 => [0x08, 0x09, 0x0A, 0x0B, 0x0C, 0x0D, 0x0E, 0x0F][g.below(8) as usize] << 26 | s << 21 | t << 16 | g.below(0x10000),
            5..=8 => {
                // loads near r8 (RAM), sometimes misaligned
                let op = [0x20, 0x21, 0x23, 0x24, 0x25][g.below(5) as usize];
                let off = g.below(64) * 4 + if g.below(8) == 0 { g.below(4) } else { 0 };
                op << 26 | 8 << 21 | t << 16 | off
            }
            9..=11 => {
                let op = [0x28, 0x29, 0x2B][g.below(3) as usize];
                let off = g.below(64) * 4 + if g.below(8) == 0 { g.below(4) } else { 0 };
                op << 26 | 8 << 21 | t << 16 | off
            }
            12 => [0x23, 0x2B, 0x21, 0x28][g.below(4) as usize] << 26 | [9, 10][g.below(2) as usize] << 21 | t << 16 | g.below(16) * 4,
            13 => s << 21 | t << 16 | [0x18, 0x19, 0x1A, 0x1B][g.below(4) as usize],       // MULT / DIV
            14 => d << 11 | [0x10, 0x12][g.below(2) as usize],                               // MFHI / MFLO
            15 => 0x4000_0000 | t << 16 | [12, 13, 14][g.below(3) as usize] << 11,          // MFC0
            16 => [0x22, 0x26][g.below(2) as usize] << 26 | 8 << 21 | t << 16 | g.below(64) * 4 + g.below(4), // LWL / LWR
            17..=19 => {
                // a forward branch (target inside the program or just past it)
                let off = 1 + g.below(((len - k) as u32).max(2));
                let op = [0x04, 0x05, 0x06, 0x07, 0x01][g.below(5) as usize];
                let rt = if op == 0x01 { [0, 1, 0x10, 0x11][g.below(4) as usize] } else if op >= 0x06 { 0 } else { t };
                op << 26 | s << 21 | rt << 16 | off
            }
            20 => {
                let off = 1 + g.below(((len - k) as u32).max(2));
                let target = BASE + 4 * (k as u32 + 1 + off);
                [0x02, 0x03][g.below(2) as usize] << 26 | (target >> 2 & 0x03FF_FFFF)
            }
            _ => 0,
        };
        p.push(w);
    }
    p
}

/// The interpreter and the JIT, given the same programs and the same run lengths, end
/// in the same state after every run: registers, HI / LO, pc / next pc / delay slot, the
/// load in flight, cycles, COP0, RAM, the scratchpad and the I/O seen
#[test]
fn jit_matches_the_interpreter() {
    let n: u64 = std::env::var("IOP_JIT_PROGS").ok().and_then(|v| v.parse().ok()).unwrap_or(3000);
    let mut ran = 0;
    for seed in 1..=n {
        let mut g = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let len = 4 + g.below(60) as usize;
        let mut code = program(&mut g, len);
        // the end: a jump to itself (with a delay slot), past any branch target
        let end = BASE + 4 * (code.len() as u32 + 2);
        code.extend([0, 0, 0x0800_0000 | (end >> 2), 0, 0x0800_0000 | (end >> 2), 0]);
        let mut a_bus = Bus::new();
        for (k, w) in code.iter().enumerate() { a_bus.write32(BASE + 4 * k as u32, *w); }
        // the exception handler: stays at 80 (`J 80`)
        a_bus.write32(0x80, 0x0800_0020);
        for k in 0..0x400 { a_bus.ram[0x8000 + k] = g.next() as u8; }
        let mut b_bus = Bus { ram: a_bus.ram.clone(), io: Vec::new(), pg: PageGens::default() };
        let mut a = R3000::new();
        a.cop0[SR] = 0;
        a.jump(0x8000_0000 | BASE);
        for r in 1..32 { a.regs[r] = g.next(); }
        a.regs[8] = 0x8000_8000;
        a.regs[9] = 0xBF80_1040;
        a.regs[10] = 0x1F80_0100;
        for k in 0..0x400 { a.scratch[k] = g.next() as u8; }
        // (the crash-report trace on for odd seeds: blocks still run, as the PS2 keeps it
        // on while reporting)
        if seed % 2 == 1 { a.set_trace(true); }
        let mut b = a.clone();
        let mut j = IopJit::new();
        j.hot = 1 + g.below(3);
        // (page write counters for three programs in four: the bus counts its writes)
        if seed % 4 != 0 { j.set_pages(Some(b_bus.pg.view())); }
        // (every third program translated on the background thread)
        if seed % 3 == 0 { j.use_background(); }
        // (every other program lets blocks run past a run's end: then the interpreter runs
        // as many cycles as the JIT did)
        let overrun = seed % 4 < 2;
        OVERRUN_TEST.with(|c| c.set(Some(overrun)));
        for run in 0..40 {
            let budget = 1 + g.below(48);
            let ram = unsafe { std::slice::from_raw_parts_mut(b_bus.ram.as_mut_ptr(), b_bus.ram.len()) };
            let ub = j.run(&mut b, &mut b_bus, ram, budget);
            let ctx = format!("seed {seed} run {run} (budget {budget}, overrun {overrun}): {:08X?}", code);
            let mut used = 0;
            let goal = if overrun { ub } else { budget };
            while used < goal { used += a.step(&mut a_bus); }
            assert_eq!(used, ub, "cycles run {ctx}");
            if overrun { assert!(ub >= budget && ub < budget + MAX_LEN as u32 + 40, "overran by {} {ctx}", ub - budget); }
            assert_eq!((a.pc, a.next_pc, a.branch_pending, a.cycles), (b.pc, b.next_pc, b.branch_pending, b.cycles), "pc {ctx}");
            assert_eq!(a.regs, b.regs, "registers {ctx}");
            assert_eq!((a.hi, a.lo, a.muldiv_done), (b.hi, b.lo, b.muldiv_done), "HI / LO {ctx}");
            assert_eq!((a.load.0, if a.load.0 != 0 { a.load.1 } else { 0 }), (b.load.0, if b.load.0 != 0 { b.load.1 } else { 0 }), "load in flight {ctx}");
            assert_eq!(a.next_load.0, b.next_load.0, "next load {ctx}");
            assert_eq!(a.cop0, b.cop0, "COP0 {ctx}");
            assert!(a.scratch == b.scratch, "scratchpad {ctx}");
            assert!(a_bus.ram == b_bus.ram, "RAM {ctx}");
            assert_eq!(a_bus.io, b_bus.io, "I/O {ctx}");
            j.wait_bg();
        }
        if j.runs > 0 { ran += 1; }
    }
    OVERRUN_TEST.with(|c| c.set(None));
    assert!(ran > n * 9 / 10, "translated blocks ran in only {ran} of {n} programs");
}

/// Code rewritten in RAM after its block was translated runs as the new code
#[test]
fn rewritten_code_is_translated_again() {
    OVERRUN_TEST.with(|c| c.set(Some(false)));
    let mut bus = Bus::new();
    // 1000: ADDIU r2, r2, 1; J 1000; NOP
    bus.write32(BASE, 0x2442_0001);
    bus.write32(BASE + 4, 0x0800_0000 | (BASE >> 2));
    bus.write32(BASE + 8, 0);
    let mut c = R3000::new();
    c.cop0[SR] = 0;
    c.jump(0x8000_0000 | BASE);
    let mut j = IopJit::new();
    j.hot = 1;
    let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
    j.run(&mut c, &mut bus, ram, 30);
    assert_eq!(c.regs[2], 10);
    assert!(j.runs > 0);
    bus.write32(BASE, 0x2442_0100);
    let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
    j.run(&mut c, &mut bus, ram, 30);
    assert_eq!(c.regs[2], 10 + 0x100 * 10);
    assert_eq!(j.stale, 1);
}

/// A loop whose block ends in a load (`LW r2; J` back with a delay slot that doesn't use
/// r2, then `ADDU` using it) enters its block with the load in flight, not by stepping
#[test]
fn blocks_start_with_a_load_in_flight() {
    let run = |load_in: bool| {
        LOAD_IN_TEST.with(|c| c.set(Some(load_in)));
        OVERRUN_TEST.with(|c| c.set(Some(false)));
        let mut bus = Bus::new();
        // 1000: ADDU r3, r3, r2; ADDIU r8, r8, 4; ANDI r8, r8, 0xFFC; BEQ r0, r0, 1000; LW r2, 0(r8)
        for (k, w) in [0x0062_1821u32, 0x2508_0004, 0x3108_0FFC, 0x1000_FFFC, 0x8D02_0000].iter().enumerate() {
            bus.write32(BASE + 4 * k as u32, *w);
        }
        for k in 0..0x400u32 { bus.write32(k * 4, k * 3 + 1); }
        let mut c = R3000::new();
        c.cop0[SR] = 0;
        c.jump(0x8000_0000 | BASE);
        let mut i = c.clone();
        let mut ibus = Bus { ram: bus.ram.clone(), io: Vec::new(), pg: PageGens::default() };
        let mut j = IopJit::new();
        j.hot = 1;
        let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
        let n = j.run(&mut c, &mut bus, ram, 500);
        let mut m = 0;
        while m < n { m += i.step(&mut ibus); }
        LOAD_IN_TEST.with(|c| c.set(None));
        assert_eq!((c.regs, c.pc, c.load.0, c.load.1, c.cycles), (i.regs, i.pc, i.load.0, i.load.1, i.cycles));
        j.stepped
    };
    let (on, off) = (run(true), run(false));
    assert!(on <= 2, "stepped {on} with blocks entered while a load is in flight");
    assert!(off >= 50, "stepped {off} without");
}

/// Short runs (as the PS2's: a few IOP cycles each) end where blocks end when blocks may
/// run past a run's end, so the loop is not stepped and no blocks start mid-loop
#[test]
fn short_runs_end_at_block_ends() {
    let run = |overrun: bool| {
        OVERRUN_TEST.with(|c| c.set(Some(overrun)));
        let mut bus = Bus::new();
        // 1000: 9 × ADDIU r2, r2, 1; BEQ r0, r0, 1000; NOP
        for k in 0..9u32 { bus.write32(BASE + 4 * k, 0x2442_0001); }
        bus.write32(BASE + 36, 0x1000_FFF6);
        bus.write32(BASE + 40, 0);
        let mut c = R3000::new();
        c.cop0[SR] = 0;
        c.jump(0x8000_0000 | BASE);
        let mut i = c.clone();
        let mut ibus = Bus { ram: bus.ram.clone(), io: Vec::new(), pg: PageGens::default() };
        let mut j = IopJit::new();
        j.hot = 1;
        let mut total = 0;
        for _ in 0..200 {
            let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
            total += j.run(&mut c, &mut bus, ram, 4);
        }
        let mut m = 0;
        while m < total { m += i.step(&mut ibus); }
        OVERRUN_TEST.with(|c| c.set(None));
        assert_eq!((c.regs, c.pc, c.cycles), (i.regs, i.pc, i.cycles));
        (j.stepped, j.translated)
    };
    let (on, off) = (run(true), run(false));
    assert!(on.0 <= 2 && on.1 == 1, "with overrun: stepped {} translated {}", on.0, on.1);
    assert!(off.0 >= 100, "without: stepped {}", off.0);
}

/// The same RAM run through two of its mirrors (0000_1000 and 8000_1000) gets a block for
/// each: block code holds its own addresses (links, jumps)
#[test]
fn mirrors_get_their_own_blocks() {
    let mut bus = Bus::new();
    // 1000: ADDIU r2, r2, 1; JAL 1000 (to the mirror it runs at); NOP
    bus.write32(BASE, 0x2442_0001);
    bus.write32(BASE + 4, 0x0C00_0000 | (BASE >> 2));
    bus.write32(BASE + 8, 0);
    for start in [BASE, 0x8000_0000 | BASE, BASE] {
        let mut c = R3000::new();
        c.cop0[SR] = 0;
        c.jump(start);
        let mut i = c.clone();
        let mut ibus = Bus { ram: bus.ram.clone(), io: Vec::new(), pg: PageGens::default() };
        let mut j = IopJit::new();
        j.hot = 1;
        for _ in 0..3 {
            let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
            let n = j.run(&mut c, &mut bus, ram, 9);
            let mut m = 0;
            while m < n { m += i.step(&mut ibus); }
        }
        assert_eq!((c.pc, c.regs[31], c.regs[2]), (i.pc, i.regs[31], i.regs[2]), "start {start:08X}");
    }
    // one JIT, both mirrors in turn
    let mut c = R3000::new();
    c.cop0[SR] = 0;
    let mut j = IopJit::new();
    j.hot = 1;
    for start in [BASE, 0x8000_0000 | BASE, BASE, 0x8000_0000 | BASE] {
        c.jump(start);
        let mut i = c.clone();
        let mut ibus = Bus { ram: bus.ram.clone(), io: Vec::new(), pg: PageGens::default() };
        let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
        let n = j.run(&mut c, &mut bus, ram, 9);
        let mut m = 0;
        while m < n { m += i.step(&mut ibus); }
        assert_eq!((c.pc, c.regs[31], c.regs[2]), (i.pc, i.regs[31], i.regs[2]), "start {start:08X} (shared JIT)");
    }
    assert!(j.runs > 0);
}

/// Bench: `bench_r3000_loop`'s loop through the JIT
#[test]
#[ignore]
fn bench_iop_jit_loop() {
    let mut bus = Bus::new();
    // LW r2, 0(r8); ADDU r3, r3, r2; ADDIU r8, r8, 4; ANDI r8, r8, 0xFFC; SW r3, 0x800(r8); ADDIU r4, r4, -1; BNE r4, r0, -7; NOP
    let prog = [0x8D02_0000, 0x0062_1821, 0x2508_0004, 0x3108_0FFC, 0xAD03_0800, 0x2484_FFFF, 0x1480_FFF9, 0, 0x0800_0000 | ((BASE + 32) >> 2), 0];
    for (k, w) in prog.iter().enumerate() { bus.write32(BASE + 4 * k as u32, *w); }
    let mut c = R3000::new();
    c.jump(BASE);
    c.cop0[SR] = 0;
    c.regs[4] = 2_000_000;
    c.regs[8] = 0x10000;
    let mut j = IopJit::new();
    let t = std::time::Instant::now();
    let mut cyc = 0u64;
    while c.regs[4] != 0 {
        let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
        cyc += j.run(&mut c, &mut bus, ram, 32) as u64;
    }
    let el = t.elapsed();
    println!("bench_iop_jit_loop: {cyc} cycles in {el:?} = {:.2} ns an instruction ({} blocks, {} stepped)", el.as_nanos() as f64 / cyc as f64, j.runs, j.stepped);
}

/// Bench: many short blocks (`IOP_BENCH_BLOCKS`, default 3000, 4 ALU instructions and a
/// jump each) in a random walk, run in short runs as the PS2 does: the dispatcher's cost
#[test]
#[ignore]
fn bench_iop_jit_many_blocks() {
    let n: u32 = std::env::var("IOP_BENCH_BLOCKS").ok().and_then(|v| v.parse().ok()).unwrap_or(3000);
    let rounds: u32 = std::env::var("IOP_BENCH_RUNS").ok().and_then(|v| v.parse().ok()).unwrap_or(200_000);
    let mut bus = Bus::new();
    let mut g = Rng(12345);
    let at = |k: u32| 0x1_0000 + 64 * k;
    // (one cycle through all blocks in a random order)
    let mut order: Vec<u32> = (0..n).collect();
    for k in (1..n as usize).rev() { order.swap(k, g.below(k as u32 + 1) as usize); }
    let mut next = vec![0u32; n as usize];
    for k in 0..n as usize { next[order[k] as usize] = order[(k + 1) % n as usize]; }
    for k in 0..n {
        let a = at(k);
        for i in 0..4 { bus.write32(a + 4 * i, 0x2442_0001 + (i << 16)); }
        let t = at(next[k as usize]);
        bus.write32(a + 16, 0x0800_0000 | (t >> 2));
        bus.write32(a + 20, 0);
    }
    let mut c = R3000::new();
    c.cop0[SR] = 0;
    c.jump(0x8000_0000 | at(0));
    let mut j = IopJit::new();
    // (IOP_BENCH_PAGES=1: with page write counters, as the PS2 runs it)
    if std::env::var("IOP_BENCH_PAGES").is_ok_and(|v| v == "1") { j.set_pages(Some(bus.pg.view())); }
    // warm: translate everything
    for _ in 0..(n * 6 * 5 / 32 + 1000) {
        let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
        j.run(&mut c, &mut bus, ram, 32);
    }
    let (r0, s0) = (j.runs, j.stepped);
    let t = std::time::Instant::now();
    let mut cyc = 0u64;
    for _ in 0..rounds {
        let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
        cyc += j.run(&mut c, &mut bus, ram, 32) as u64;
    }
    let el = t.elapsed();
    let runs = j.runs - r0;
    println!("bench_iop_jit_many_blocks: {cyc} cycles, {runs} blocks ({} stepped) in {el:?} = {:.1} ns a block, {} translated",
        j.stepped - s0, el.as_nanos() as f64 / runs.max(1) as f64, j.translated);
}

/// With page write counters (`set_pages`) a block compares its code with RAM only after
/// its page was written, and still sees every change: a translated store (SW) or an
/// interpreted one through the bus (SWR) rewriting another block, and RAM changed behind
/// the counters' back with a new table (a loaded state). Same results with the counters
/// off (`PS2_IOP_JIT_PAGES=0`)
#[test]
fn page_counts_catch_code_changes() {
    OVERRUN_TEST.with(|c| c.set(Some(false)));
    const A: u32 = BASE + 0x200;
    for pages in [true, false] {
        PAGES_TEST.with(|c| c.set(Some(pages)));
        // B (1000): ADDIU r2, r2, 1; J A; NOP. A (1200): SW / SWR r3, 0(r8) (B's first
        // word becomes ADDIU r2, r2, 100); J B; NOP. B runs once as it was, then rewritten.
        for store in [0xAD03_0000u32, 0xB903_0000] {
            let mut bus = Bus::new();
            for (a, w) in [(BASE, 0x2442_0001), (BASE + 4, 0x0800_0000 | A >> 2), (BASE + 8, 0),
                           (A, store), (A + 4, 0x0800_0000 | BASE >> 2), (A + 8, 0)] { bus.write32(a, w); }
            let mut c = R3000::new();
            c.cop0[SR] = 0;
            c.regs[8] = 0x8000_0000 | BASE;
            c.regs[3] = 0x2442_0100;
            c.jump(0x8000_0000 | BASE);
            let mut j = IopJit::new();
            j.hot = 1;
            j.set_pages(Some(bus.pg.view()));
            let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
            // (10 rounds of 6 instructions)
            j.run(&mut c, &mut bus, ram, 60);
            assert_eq!(c.regs[2], 1 + 9 * 0x100, "pages {pages} store {store:08X}");
            assert!(j.stale >= 1);
        }
        // a loop nobody writes: compared once at most with the counters (its code put in
        // RAM uncounted, so its page's count is 0 as in the new table below)
        let mut bus = Bus::new();
        for (a, w) in [(BASE, 0x2442_0001u32), (BASE + 4, 0x0800_0000 | BASE >> 2), (BASE + 8, 0)] {
            bus.ram[a as usize..a as usize + 4].copy_from_slice(&w.to_le_bytes());
        }
        let mut c = R3000::new();
        c.cop0[SR] = 0;
        c.jump(0x8000_0000 | BASE);
        let mut j = IopJit::new();
        j.hot = 1;
        j.set_pages(Some(bus.pg.view()));
        let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
        j.run(&mut c, &mut bus, ram, 300);
        assert_eq!(c.regs[2], 100);
        if pages { assert!(j.compared <= 1, "compared {}", j.compared); } else { assert!(j.compared >= 99); }
        // data written on the loop's page: one compare (unchanged), then quiet again
        bus.write32(BASE + 0x80, 0x1234);
        let before = j.compared;
        let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
        j.run(&mut c, &mut bus, ram, 300);
        assert_eq!(c.regs[2], 200);
        if pages { assert_eq!(j.compared - before, 1, "after a data write"); }
        // RAM rewritten without counting (a state loaded) and a new table: seen
        bus.ram[BASE as usize..BASE as usize + 4].copy_from_slice(&0x2442_0100u32.to_le_bytes());
        let mut fresh = PageGens::default();
        j.set_pages(Some(fresh.view()));
        let ram = unsafe { std::slice::from_raw_parts_mut(bus.ram.as_mut_ptr(), bus.ram.len()) };
        j.run(&mut c, &mut bus, ram, 30);
        assert_eq!(c.regs[2], 200 + 10 * 0x100, "pages {pages}: new table");
    }
    PAGES_TEST.with(|c| c.set(None));
}
