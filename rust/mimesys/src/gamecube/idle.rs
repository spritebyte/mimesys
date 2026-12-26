//! Idle loops: a game waiting for an interrupt spins in a few instructions that read a
//! flag from RAM, compare it and branch back (`lwz r0, x(r13); cmplwi r0, 0; beq -8`, the
//! SDK's thread-idle `__OSRunQueueBits` wait, PPCHalt's endless loop). Every time round
//! such a loop computes the same thing from memory nothing else touches until the next
//! event, so the time until then can be skipped at once (as Dolphin's idle skipping).
//!
//! A loop counts when it is 1-6 instructions ending in a branch back to its start that
//! doesn't touch CTR or LR, and every other instruction is a RAM load (lbz / lhz / lwz,
//! not into its own base), a compare, `li` / `lis` or a nop, or `rlwinm` / `ori` / `andi.`
//! of other registers. No register may be read before it is written in the loop and then
//! written later (so nothing carries from one time round to the next), and the loads must
//! be from RAM, not hardware registers.

use super::hw::Hw;
use std::collections::HashMap;

/// A loop found at a start address: (base register, offset) of each of its loads
#[derive(Clone)]
pub struct IdleLoop {
    loads: Vec<(usize, i32)>,
}

#[derive(Default)]
pub struct IdleCache {
    /// by start address: the words seen there, and the loop they make (if they do)
    loops: HashMap<u32, (Vec<u32>, Option<IdleLoop>)>,
}

fn ram_ea(ea: u32) -> bool {
    // (cached / uncached RAM, or physical with translation off; not 0C00_0000 hardware)
    matches!(ea >> 28, 0x0 | 0x8 | 0xC) && ea & 0x0FFF_FFFF < 0x0180_0000
}

/// The loop at `start` of `n` instructions, if it is an idle loop (registers aside)
pub fn decode(words: &[u32]) -> Option<IdleLoop> {
    let n = words.len();
    if n == 0 || n > 6 { return None; }
    let back = -(4 * (n as i32 - 1));
    let last = words[n - 1];
    let op = last >> 26;
    match op {
        // bc: BO bit 2 set (CTR not used), LK = 0, AA = 0, offset back to the start
        16 => {
            let bo = last >> 21 & 0x1F;
            let bd = ((last & 0xFFFC) as i16) as i32;
            if bo & 4 == 0 || last & 3 != 0 || bd != back { return None; }
        }
        18 => {
            let li = (((last & 0x03FF_FFFC) << 6) as i32) >> 6;
            if last & 3 != 0 || li != back { return None; }
        }
        _ => return None,
    }
    let mut written = [false; 32];
    let mut read_first = [false; 32];
    let mut loads = Vec::new();
    let mut use_reg = |r: usize, written: &[bool; 32], read_first: &mut [bool; 32]| { if !written[r] { read_first[r] = true; } };
    for &w in &words[..n - 1] {
        let (op, d, a, b) = (w >> 26, (w >> 21 & 31) as usize, (w >> 16 & 31) as usize, (w >> 11 & 31) as usize);
        let simm = (w & 0xFFFF) as i16 as i32;
        let dest: Option<usize> = match op {
            32 | 34 | 40 => {
                // lwz / lbz / lhz: not into its own base
                if a == d { return None; }
                if a != 0 { use_reg(a, &written, &mut read_first); }
                loads.push((a, simm));
                Some(d)
            }
            10 | 11 => { use_reg(a, &written, &mut read_first); None } // cmpli / cmpi
            31 if matches!(w >> 1 & 0x3FF, 0 | 32) => {
                // cmp / cmpl
                use_reg(a, &written, &mut read_first);
                use_reg(b, &written, &mut read_first);
                None
            }
            14 | 15 if a == 0 => Some(d), // li / lis
            24 if w == 0x6000_0000 => None, // nop
            21 | 24 | 28 => {
                // rlwinm / ori / andi.: rS is bits 21-25, rA the destination
                let (s, ra) = (d, a);
                if s == ra { return None; }
                use_reg(s, &written, &mut read_first);
                Some(ra)
            }
            _ => return None,
        };
        if let Some(r) = dest { written[r] = true; }
    }
    // (a register read before it's written, and written later, carries between rounds)
    if (0..32).any(|r| read_first[r] && written[r]) { return None; }
    Some(IdleLoop { loads })
}

impl IdleCache {
    /// Is the CPU, just branched back from `from` to `pc`, in an idle loop?
    pub fn check(&mut self, hw: &Hw, pc: u32, from: u32, gpr: &[u32; 32]) -> bool {
        if from <= pc || from - pc > 20 || !ram_ea(pc) { return false; }
        let n = ((from - pc) / 4 + 1) as usize;
        let mut buf = [0u32; 6];
        for (k, w) in buf[..n].iter_mut().enumerate() { *w = hw.ram32(pc + 4 * k as u32); }
        let words = &buf[..n];
        let entry = self.loops.entry(pc).or_insert_with(|| (words.to_vec(), decode(words)));
        if entry.0 != words { *entry = (words.to_vec(), decode(words)); }
        let Some(l) = &entry.1 else { return false };
        l.loads.iter().all(|&(a, off)| ram_ea((if a == 0 { 0 } else { gpr[a] }).wrapping_add(off as u32)))
    }
}

/// Do the instructions from `pc` to the branch back at `from` make an idle loop, whatever
/// the registers hold? (the JIT asks: it links other loops to themselves)
pub fn is_idle_loop(hw: &Hw, pc: u32, from: u32) -> bool {
    if from <= pc || from - pc > 20 || !ram_ea(pc) { return false; }
    let words: Vec<u32> = (0..(from - pc) / 4 + 1).map(|k| hw.ram32(pc + 4 * k)).collect();
    decode(&words).is_some()
}

/// PPCHalt's loop (`sync` before it): `nop; li r3, 0; nop; b -12`
pub fn is_halt(hw: &Hw, pc: u32) -> bool {
    hw.ram32(pc.wrapping_sub(4)) == 0x7C00_04AC
        && (0..4).map(|k| hw.ram32(pc + 4 * k)).eq([0x6000_0000, 0x3860_0000, 0x6000_0000, 0x4BFF_FFF4])
}
