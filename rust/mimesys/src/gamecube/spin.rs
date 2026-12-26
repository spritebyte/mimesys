//! Longer waits than `idle.rs` knows: a loop that calls functions while it waits (Paper
//! Mario's main loop calls OSYieldThread, which saves and reloads the whole thread, until
//! the retrace handler sets a flag). Its shape can't tell, but one time round can: if the
//! CPU's registers and all of RAM are the same as a full turn earlier, and the turn used
//! nothing but RAM (no hardware registers, no time base), then every turn is the same until
//! something outside the CPU acts, which is the next event at the earliest. The time until
//! then can be skipped.
//!
//! The turn is run by the interpreter on a bus that notes what it reads and writes. That
//! costs a few microseconds, so only places the CPU keeps being found at are tried, less
//! and less often while they fail. After an event that ran no code, a loop needn't be
//! tried again if what it read is unchanged.

use super::hw::{self, Hw};
use crate::common::cpu::gekko::{Gekko, GekkoBus, Fpr};
use std::collections::HashMap;

/// Instructions in the longest turn looked for
const TURN: usize = 2000;
/// ... and visits to the start in one turn (a function called from two places)
const VISITS: usize = 4;
/// Places remembered, and how often one must be among them to be tried
const SEEN: usize = 32;
const OFTEN: usize = 3;

/// The CPU state a turn must bring back (all but the clocks)
#[derive(PartialEq)]
struct Regs {
    gpr: [u32; 32],
    misc: [u32; 11],
    fpr: [Fpr; 32],
    sr: [u32; 16],
    spr: Vec<u32>,
}

impl Regs {
    fn of(c: &Gekko) -> Regs {
        Regs {
            gpr: c.gpr,
            misc: [c.cr, c.xer_ca, c.xer_so_ov, c.xer_stringctrl, c.fpscr, c.msr, c.exceptions, c.faults as u32, c.reserve as u32, c.reserve_address, c.mmu_gen],
            fpr: c.fpr, sr: c.sr, spr: c.spr.to_vec(),
        }
    }
}

/// A turn proven to repeat: where it starts, the time the CPU was left at there, and the
/// RAM it reads (index, bytes, value) before writing it itself
struct Proof { pc: u32, cycles: u64, reads: Vec<(u32, u32, u32)> }

#[derive(Default)]
pub struct Spin {
    seen: [u32; SEEN],
    at: usize,
    /// places tried: (failures in a row, not again before this many looks)
    tried: HashMap<u32, (u32, u64)>,
    looks: u64,
    proof: Option<Proof>,
    /// waits skipped, and turns run to see
    pub skips: u64,
    pub probes: u64,
}

/// The bus while a turn is watched
struct Watch<'a> {
    hw: &'a mut Hw,
    reads: Vec<(u32, u32, u32)>,
    /// RAM bytes written, with what was there first
    written: HashMap<u32, u8>,
    /// something but RAM was used
    outside: bool,
}

/// RAM accesses wholly inside the 24 MB
fn in_ram(a: u32, n: u32) -> Option<u32> {
    let i = a & 0x01FF_FFFF;
    (matches!(a >> 24, 0x00..=0x01 | 0x80..=0x81 | 0xC0..=0xC1) && i + n <= hw::RAM_SIZE as u32).then_some(i)
}

impl Watch<'_> {
    fn read(&mut self, a: u32, n: u32, v: u32) {
        match in_ram(a, n) {
            // (what the turn wrote itself says nothing new)
            Some(i) if !(i..i + n).any(|k| self.written.contains_key(&k)) => self.reads.push((i, n, v)),
            Some(i) => for k in 0..n {
                if !self.written.contains_key(&(i + k)) { self.reads.push((i + k, 1, v >> (8 * (n - 1 - k)) & 0xFF)); }
            },
            None => self.outside = true,
        }
    }
    fn write(&mut self, a: u32, n: u32) {
        match in_ram(a, n) {
            Some(i) => for k in i..i + n { let old = self.hw.read8(k); self.written.entry(k).or_insert(old); },
            None => self.outside = true,
        }
    }
}

impl GekkoBus for Watch<'_> {
    fn read8(&mut self, a: u32) -> u8 { let v = self.hw.read8(a); self.read(a, 1, v as u32); v }
    fn read16(&mut self, a: u32) -> u16 { let v = self.hw.read16(a); self.read(a, 2, v as u32); v }
    fn read32(&mut self, a: u32) -> u32 { let v = self.hw.read32(a); self.read(a, 4, v); v }
    fn write8(&mut self, a: u32, v: u8) { self.write(a, 1); self.hw.write8(a, v) }
    fn write16(&mut self, a: u32, v: u16) { self.write(a, 2); self.hw.write16(a, v) }
    fn write32(&mut self, a: u32, v: u32) { self.write(a, 4); self.hw.write32(a, v) }
    fn write64(&mut self, a: u32, v: u64) { self.write(a, 8); self.hw.write64(a, v) }
    fn external_interrupt(&self) -> bool { self.hw.external_interrupt() }
    fn reset_gather_pipe(&mut self) { self.outside = true; self.hw.reset_gather_pipe() }
}

/// Instructions whose result changes with time, or that set a clock
fn uses_time(w: u32) -> bool {
    if w >> 26 != 31 { return false; }
    let spr = (w >> 16 & 31) | (w >> 6 & 0x3E0);
    match w >> 1 & 0x3FF {
        371 => true,
        // DEC, the time base, the performance monitor, THRM
        339 | 467 => matches!(spr, 22 | 268 | 269 | 284 | 285 | 936..=959 | 1020..=1022),
        _ => false,
    }
}

impl Spin {
    /// The CPU ran up to an event at `stop` (the next one may be later still)
    fn quiet(cpu: &Gekko, hw: &Hw) -> bool { !hw.external_interrupt() && cpu.exceptions == 0 }

    /// Before the CPU runs on: is it still at the start of a turn proven to repeat, with
    /// nothing changed? (Nothing ran since: the event was some device's own business.)
    pub fn still(&mut self, cpu: &Gekko, hw: &mut Hw) -> bool {
        let Some(p) = &self.proof else { return false };
        if p.cycles != cpu.cycles || p.pc != cpu.pc || !Self::quiet(cpu, hw)
            || !p.reads.iter().all(|&(i, n, v)| match n { 1 => hw.read8(i) as u32 == v, 2 => hw.read16(i) as u32 == v, _ => hw.read32(i) == v }) {
            self.proof = None;
            return false;
        }
        true
    }

    /// The CPU is to be left at `cycles` (it was skipped there)
    pub fn skipped_to(&mut self, cycles: u64) {
        self.skips += 1;
        if let Some(p) = &mut self.proof { p.cycles = cycles; }
    }

    /// At an event: worth a look at where the CPU is? Then run a turn. True: it repeats.
    pub fn look(&mut self, cpu: &mut Gekko, hw: &mut Hw, stop: u64) -> bool {
        let pc = cpu.pc;
        self.looks += 1;
        self.seen[self.at] = pc;
        self.at = (self.at + 1) % SEEN;
        let known = self.tried.get(&pc).copied();
        match known {
            Some((_, before)) if self.looks < before => return false,
            Some((0, _)) => {}
            _ => if self.seen.iter().filter(|&&p| p == pc).count() < OFTEN { return false; },
        }
        if !Self::quiet(cpu, hw) || cpu.cycles >= stop { return false; }
        self.probes += 1;
        // (the first turn after something changed may only settle into it: once more)
        self.proof = turn(cpu, hw, stop).or_else(|settling| if settling { turn(cpu, hw, stop) } else { Err(false) }).ok();
        let ok = self.proof.is_some();
        if self.tried.len() > 4096 { self.tried.clear(); }
        let fails = if ok { 0 } else { known.map_or(0, |k| k.0) + 1 };
        self.tried.insert(pc, (fails, if ok { 0 } else { self.looks + (16u64 << fails.min(12)) }));
        ok
    }
}

/// Run the CPU from where it is until it's back there, at most until `stop`: a proof if
/// everything is as it was; Err(true) if it did come back, but not the same. (What it runs is run: the CPU and RAM go on from there.)
fn turn(cpu: &mut Gekko, hw: &mut Hw, stop: u64) -> Result<Proof, bool> {
    let pc = cpu.pc;
    let before = Regs::of(cpu);
    let mut bus = Watch { hw, reads: Vec::new(), written: HashMap::new(), outside: false };
    let mut visits = 0;
    for _ in 0..TURN {
        if cpu.cycles >= stop { return Err(false); }
        bus.hw.now = cpu.cycles;
        cpu.step(&mut bus);
        if bus.outside || uses_time(cpu.last_inst) { return Err(false); }
        if cpu.pc != pc { continue; }
        if cpu.gpr == before.gpr && Regs::of(cpu) == before && bus.written.iter().all(|(&k, &v)| bus.hw.ram[k as usize] == v) {
            let mut reads = bus.reads;
            reads.sort_unstable();
            reads.dedup();
            return Ok(Proof { pc, cycles: cpu.cycles, reads });
        }
        visits += 1;
        if visits == VISITS { return Err(true); }
    }
    Err(visits > 0)
}
