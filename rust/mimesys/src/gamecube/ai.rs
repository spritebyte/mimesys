//! Audio interface (0C00_6C00): the streaming sample counter and its interrupt, and the
//! output mix (samples from the DSP's audio DMA). After Dolphin's AudioInterface.cpp
//! (GPL-2.0-or-later). The DVD's streamed audio itself comes with stage 6.

use super::hw::CPU_CLOCK;

const AICR: u32 = 0x00;
const AIVR: u32 = 0x04;
const AISCNT: u32 = 0x08;
const AIIT: u32 = 0x0C;

const PSTAT: u32 = 1 << 0;
const AISFR: u32 = 1 << 1;
const AIINTMSK: u32 = 1 << 2;
const AIINT: u32 = 1 << 3;
const AIINTVLD: u32 = 1 << 4;
const SCRESET: u32 = 1 << 5;
const AIDFR: u32 = 1 << 6;

/// The output rate (DMA audio is resampled to it)
pub const OUT_RATE: u32 = 48_000;

pub struct Ai {
    cr: u32,
    vr: u32,
    counter: u32,
    timing: u32,
    /// the counter last counted up to this cycle
    last: u64,
    /// stereo f32 out
    pub out: Vec<f32>,
    /// resampling position (DMA rate -> OUT_RATE), in 1/65536 of an output sample
    phase: u64,
}

impl Ai {
    pub fn new() -> Self { Ai { cr: 0, vr: 0, counter: 0, timing: 0, last: 0, out: Vec::new(), phase: 0 } }

    fn cycles_per_sample(&self) -> u64 { CPU_CLOCK / if self.cr & AISFR != 0 { 48_000 } else { 32_000 } }

    /// the rate the DSP's audio DMA plays at
    pub fn dma_rate(&self) -> u64 { if self.cr & AIDFR != 0 { 32_000 } else { 48_000 } }

    pub fn irq(&self) -> bool { self.cr & AIINT != 0 && self.cr & AIINTMSK != 0 }

    fn playing(&self) -> bool { self.cr & PSTAT != 0 }

    /// Count samples up to `now`; the interrupt when the counter passes AIIT
    pub fn update(&mut self, now: u64) {
        if !self.playing() { self.last = now; return; }
        let per = self.cycles_per_sample();
        let n = (now.saturating_sub(self.last) / per) as u32;
        if n == 0 { return; }
        self.last += n as u64 * per;
        let old = self.counter.wrapping_add(1);
        self.counter = self.counter.wrapping_add(n);
        if self.timing.wrapping_sub(old) <= self.counter.wrapping_sub(old) { self.cr |= AIINT; }
    }

    pub fn next_due(&self) -> u64 {
        if !self.playing() { return u64::MAX; }
        let per = self.cycles_per_sample();
        let left = self.timing.wrapping_sub(self.counter) as u64;
        self.last + per * left.clamp(1, 4800)
    }

    pub fn read32(&mut self, o: u32, now: u64) -> u32 {
        match o {
            AICR => self.cr,
            AIVR => self.vr,
            AISCNT => {
                if self.playing() { self.counter.wrapping_add((now.saturating_sub(self.last) / self.cycles_per_sample()) as u32) } else { self.counter }
            }
            AIIT => self.timing,
            _ => 0,
        }
    }

    pub fn write32(&mut self, o: u32, v: u32, now: u64) {
        match o {
            AICR => {
                self.update(now);
                let keep = PSTAT | AISFR | AIINTMSK | AIINTVLD | AIDFR;
                if (v ^ self.cr) & PSTAT != 0 { self.last = now; }
                self.cr = (self.cr & !keep) | (v & keep);
                if v & AIINT != 0 { self.cr &= !AIINT; }
                if v & SCRESET != 0 { self.counter = 0; self.last = now; }
            }
            AIVR => self.vr = v,
            AISCNT => { self.counter = v; self.last = now; }
            AIIT => self.timing = v,
            _ => {}
        }
    }

    /// 8 stereo samples (big-endian s16, left then right) from the audio DMA
    pub fn push_dma(&mut self, block: &[u8]) {
        let step = (self.dma_rate() << 16) / OUT_RATE as u64;
        for s in block.chunks_exact(4) {
            let l = i16::from_be_bytes([s[0], s[1]]) as f32 / 32768.0;
            let r = i16::from_be_bytes([s[2], s[3]]) as f32 / 32768.0;
            // (nearest-sample resampling from 32 / 48 kHz)
            self.phase += 1 << 16;
            while self.phase >= step {
                self.phase -= step;
                self.out.push(l);
                self.out.push(r);
            }
        }
    }
}
