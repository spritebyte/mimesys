//! Audio interface (0C00_6C00): the streaming sample counter and its interrupt, and the
//! output mix: the DSP's audio DMA (32 / 48 kHz) and the DVD's streamed audio (DTK, at the
//! counter's rate, with the AIVR volume), resampled to OUT_RATE by the emulated clock. After
//! Dolphin's AudioInterface.cpp and Mixer.cpp (GPL-2.0-or-later).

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

/// The output rate: what the frontend's audio stream plays (Godot's default mix rate)
pub const OUT_RATE: u32 = 44_100;

/// Input samples an empty queue gathers before it plays again, so a block arriving a little
/// late doesn't cut the sound
const PRIME: usize = 64;
/// A queue longer than this (the output fell behind) is cut back to PRIME
const MAX_QUEUED: usize = 9600;

/// One input to the mix: stereo samples at their own rate, read with linear interpolation
#[derive(Default)]
pub struct Source {
    pub queue: std::collections::VecDeque<[f32; 2]>,
    /// how far between queue[0] and queue[1] the next output sample is
    frac: f64,
    playing: bool,
}

impl Source {
    pub fn push(&mut self, s: [f32; 2]) {
        self.queue.push_back(s);
        if self.queue.len() > MAX_QUEUED {
            let drop = self.queue.len() - PRIME;
            self.queue.drain(..drop);
        }
    }

    /// The next output sample, `step` input samples on from the last
    fn next(&mut self, step: f64) -> [f32; 2] {
        if !self.playing {
            if self.queue.len() < PRIME { return [0.0; 2]; }
            self.playing = true;
            self.frac = 0.0;
        }
        if self.queue.len() < 2 {
            self.playing = false;
            return self.queue.front().copied().unwrap_or([0.0; 2]);
        }
        let (a, b, t) = (self.queue[0], self.queue[1], self.frac as f32);
        let s = [a[0] + (b[0] - a[0]) * t, a[1] + (b[1] - a[1]) * t];
        self.frac += step;
        while self.frac >= 1.0 && self.queue.len() >= 2 {
            self.queue.pop_front();
            self.frac -= 1.0;
        }
        s
    }
}

pub struct Ai {
    cr: u32,
    vr: u32,
    counter: u32,
    timing: u32,
    /// the counter last counted up to this cycle
    last: u64,
    /// stereo f32 out (left, right), at OUT_RATE
    pub out: Vec<f32>,
    /// the DSP's audio DMA, at dma_rate()
    pub dma: Source,
    /// the DVD's streamed audio, at the counter's rate
    pub stream: Source,
    /// streamed samples counted (played) but not yet fetched from the drive
    pub stream_owed: u32,
    /// the output was made up to this cycle; the part of an output sample left over (in
    /// CPU cycles * OUT_RATE)
    rendered: u64,
    render_frac: u64,
}

impl Ai {
    pub fn new() -> Self {
        Ai { cr: 0, vr: 0, counter: 0, timing: 0, last: 0, out: Vec::new(), dma: Source::default(), stream: Source::default(), stream_owed: 0, rendered: 0, render_frac: 0 }
    }

    fn cycles_per_sample(&self) -> u64 { CPU_CLOCK / self.stream_rate() }

    /// the streaming (DTK) rate: AISFR
    pub fn stream_rate(&self) -> u64 { if self.cr & AISFR != 0 { 48_000 } else { 32_000 } }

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
        self.stream_owed = self.stream_owed.saturating_add(n);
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

    /// 8 stereo samples from the audio DMA: big-endian s16, right then left (Dolphin's mixer
    /// takes them "RL-ordered")
    pub fn push_dma(&mut self, block: &[u8]) {
        for s in block.chunks_exact(4) {
            let r = i16::from_be_bytes([s[0], s[1]]) as f32 / 32768.0;
            let l = i16::from_be_bytes([s[2], s[3]]) as f32 / 32768.0;
            self.dma.push([l, r]);
        }
    }

    /// Streamed (DTK) samples, (left, right), with the AIVR volume (left in bits 0-7, right
    /// 8-15; 255 is full, as Dolphin's v + v >> 7 over 256)
    pub fn push_stream(&mut self, samples: &[[i16; 2]]) {
        let vol = |v: u32| (v + (v >> 7)) as f32 / 256.0 / 32768.0;
        let (vl, vr) = (vol(self.vr & 0xFF), vol(self.vr >> 8 & 0xFF));
        for s in samples { self.stream.push([s[0] as f32 * vl, s[1] as f32 * vr]); }
    }

    /// Make the output up to `now`: OUT_RATE samples a second of emulated time, mixing the
    /// DMA and stream queues
    pub fn render(&mut self, now: u64) {
        if now <= self.rendered { return; }
        let total = (now - self.rendered) * OUT_RATE as u64 + self.render_frac;
        let n = total / CPU_CLOCK;
        self.render_frac = total % CPU_CLOCK;
        self.rendered = now;
        let dma_step = self.dma_rate() as f64 / OUT_RATE as f64;
        let stream_step = self.stream_rate() as f64 / OUT_RATE as f64;
        self.out.reserve(2 * n as usize);
        for _ in 0..n {
            let d = self.dma.next(dma_step);
            let s = self.stream.next(stream_step);
            self.out.push((d[0] + s[0]).clamp(-1.0, 1.0));
            self.out.push((d[1] + s[1]).clamp(-1.0, 1.0));
        }
    }
}
