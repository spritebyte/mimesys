//! Yamaha YM2610 (OPNB), the Neo Geo's sound chip: 4 FM channels (the OPN engine shared
//! with the YM2612, `Ym2612::new_opnb`), an SSG that is an AY-3-8910, 6 ADPCM-A channels
//! and one ADPCM-B channel reading sample ROM, and two timers. After Aaron Giles' ymfm
//! (BSD-3-Clause): ym2610, adpcm_a_engine / adpcm_b_engine.
//!
//! One FM sample = 144 input clocks (8 MHz -> 55.6 kHz); ADPCM-A steps on every third FM
//! sample (the envelope counter, 18.5 kHz), ADPCM-B on every FM sample. The SSG is an
//! AY-3-8910 at clock / 4. The busy flag isn't emulated (always ready).
//!
//! Ports: 0 address / 1 data for 0x00-0xFF (SSG 00-0D, ADPCM-B 10-1B, flag control 1C,
//! FM 1D-FF), 2 address / 3 data for 0x100-0x1FF (ADPCM-A 100-12F, FM 130-1FF). Reads: 0
//! status (timer flags), 1 SSG register, 2 end-of-sample flags.
//!
//! The sample ROMs aren't part of the state: `run` takes them (ADPCM-A, ADPCM-B).

use serde::{Deserialize, Serialize};

use super::ay8910::Ay8910;
use super::ym2612::Ym2612;

/// The FM channels the YM2610 has (1, 2, 4, 5 of the OPNA's six)
const FM_MASK: u32 = 0x36;
const EOS_FLAGS_MASK: u8 = 0xBF;

// ------------------------------------------------------------------ ADPCM-A

const A_STEPS: [u16; 49] = [
    16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66, 73, 80, 88, 97, 107,
    118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544,
    598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552,
];
const A_STEP_INC: [i8; 8] = [-1, -1, -1, -1, 2, 5, 7, 9];

#[derive(Clone, Default, Serialize, Deserialize)]
struct AdpcmAChannel {
    playing: bool,
    nibble: bool,
    byte: u8,
    address: u32,
    acc: i32,
    step: i32,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct AdpcmA {
    regs: Vec<u8>,
    ch: [AdpcmAChannel; 6],
}

impl AdpcmA {
    fn new() -> Self {
        let mut a = Self { regs: vec![0; 0x30], ch: Default::default() };
        a.reset();
        a
    }

    fn reset(&mut self) {
        self.regs.fill(0);
        // pans on and full instrument level by default (some homebrew relies on it)
        for r in 0x08..=0x0D { self.regs[r] = 0xDF; }
        for c in self.ch.iter_mut() { *c = AdpcmAChannel::default(); }
    }

    fn start(&self, c: usize) -> u32 { self.regs[0x10 + c] as u32 | (self.regs[0x18 + c] as u32) << 8 }
    fn end(&self, c: usize) -> u32 { self.regs[0x20 + c] as u32 | (self.regs[0x28 + c] as u32) << 8 }

    fn write(&mut self, r: usize, v: u8) {
        self.regs[r] = v;
        if r == 0 {
            for c in 0..6 {
                if v & (1 << c) == 0 { continue; }
                // bit 7: dump (key off); else key on
                let on = v & 0x80 == 0;
                let start = self.start(c) << 8;
                let ch = &mut self.ch[c];
                ch.playing = on;
                if on { *ch = AdpcmAChannel { playing: true, address: start, ..Default::default() }; }
            }
        }
    }

    /// One step of every channel; bit set = that channel reached its end.
    fn clock(&mut self, rom: &[u8]) -> u8 {
        let mut done = 0;
        for c in 0..6 {
            let end = (self.end(c) + 1) << 8;
            let ch = &mut self.ch[c];
            if !ch.playing { ch.acc = 0; continue; }
            let data = if !ch.nibble {
                // the end address is inclusive; only the low 20 bits are compared
                if (ch.address ^ end) & 0xFFFFF == 0 {
                    ch.playing = false;
                    ch.acc = 0;
                    done |= 1 << c;
                    continue;
                }
                ch.byte = rom.get(ch.address as usize).copied().unwrap_or(0);
                ch.address = ch.address.wrapping_add(1);
                ch.nibble = true;
                ch.byte >> 4
            } else {
                ch.nibble = false;
                ch.byte & 0x0F
            };
            let mut delta = (2 * (data & 7) as i32 + 1) * A_STEPS[ch.step as usize] as i32 / 8;
            if data & 8 != 0 { delta = -delta; }
            // the 12-bit accumulator wraps
            ch.acc = (ch.acc + delta) & 0xFFF;
            ch.step = (ch.step + A_STEP_INC[(data & 7) as usize] as i32).clamp(0, 48);
        }
        done
    }

    fn output(&self, out: &mut [i32; 2]) {
        let total = (self.regs[1] & 0x3F) as i32 ^ 0x3F;
        for c in 0..6 {
            let r = self.regs[0x08 + c];
            let vol = ((r & 0x1F) as i32 ^ 0x1F) + total;
            if vol >= 63 { continue; }
            let mul = 15 - (vol & 7);
            let shift = 4 + 1 + (vol >> 3);
            let value = ((((self.ch[c].acc << 4) as i16) as i32 * mul) >> shift) & !3;
            if r & 0x80 != 0 { out[0] += value; }
            if r & 0x40 != 0 { out[1] += value; }
        }
    }
}

// ------------------------------------------------------------------ ADPCM-B

const B_STEP_MIN: i32 = 127;
const B_STEP_MAX: i32 = 24576;
const B_STEP_SCALE: [i32; 8] = [57, 57, 57, 57, 77, 102, 128, 153];
const LATCH_ADDRESS: u32 = 0xFFFF_FFFF;
const ST_EOS: u8 = 0x01;
const ST_BRDY: u8 = 0x02;
const ST_PLAYING: u8 = 0x04;
const ST_EXTERNAL: u8 = ST_EOS | ST_BRDY | ST_PLAYING;
const ST_DRAIN: u8 = 0x08;
const ST_INTERNAL_PLAYING: u8 = 0x10;
const ST_SUPPRESS_WRITE: u8 = 0x20;

#[derive(Clone, Serialize, Deserialize)]
pub struct AdpcmB {
    regs: [u8; 0x11],
    status: u8,
    buffer: u32,
    nibbles: u8,
    position: u16,
    address: u32,
    acc: i32,
    out: i32,
    prev: i32,
    step: i32,
}

impl AdpcmB {
    fn new() -> Self {
        let mut b = Self { regs: [0; 0x11], status: ST_BRDY, buffer: 0, nibbles: 0, position: 0, address: 0,
                           acc: 0, out: 0, prev: 0, step: B_STEP_MIN };
        b.reset();
        b
    }

    fn reset(&mut self) {
        self.regs = [0; 0x11];
        // limit wide open
        self.regs[0x0C] = 0xFF;
        self.regs[0x0D] = 0xFF;
        self.status = ST_BRDY;
        self.buffer = 0;
        self.nibbles = 0;
        self.position = 0;
        self.address = 0;
        self.acc = 0;
        self.out = 0;
        self.prev = 0;
        self.step = B_STEP_MIN;
    }

    fn execute(&self) -> bool { self.regs[0] & 0x80 != 0 }
    fn record(&self) -> bool { self.regs[0] & 0x40 != 0 }
    fn external(&self) -> bool { self.regs[0] & 0x20 != 0 }
    fn repeat(&self) -> bool { self.regs[0] & 0x10 != 0 }
    fn resetflag(&self) -> bool { self.regs[0] & 0x01 != 0 }
    fn start(&self) -> u32 { self.regs[2] as u32 | (self.regs[3] as u32) << 8 }
    fn end(&self) -> u32 { self.regs[4] as u32 | (self.regs[5] as u32) << 8 }
    fn delta_n(&self) -> u32 { self.regs[9] as u32 | (self.regs[0x0A] as u32) << 8 }
    fn limit(&self) -> u32 { self.regs[0x0C] as u32 | (self.regs[0x0D] as u32) << 8 }
    fn set_reset(&mut self, set: u8, reset: u8) { self.status = (self.status & !reset) | set; }
    /// the YM2610's fixed address shift
    const SHIFT: u32 = 8;

    fn latch(&mut self) { self.address = if self.external() { self.start() << Self::SHIFT } else { 0 }; }

    fn append(&mut self, data: u8) {
        self.buffer |= (data as u32) << (24 - 4 * self.nibbles as u32);
        self.nibbles += 2;
    }

    fn consume(&mut self, count: u8) -> u32 {
        let r = self.buffer >> (32 - 4 * count as u32);
        self.buffer = self.buffer.wrapping_shl(4 * count as u32);
        self.nibbles = self.nibbles.saturating_sub(count);
        r
    }

    /// Next byte; true at the end address.
    fn advance(&mut self) -> bool {
        let mask = (1u32 << Self::SHIFT) - 1;
        if self.address & mask == mask {
            let unit = self.address >> Self::SHIFT;
            if unit == self.end() { return true; }
            if unit == self.limit() { self.address = 0; return false; }
        }
        self.address = (self.address + 1) & 0xFF_FFFF;
        false
    }

    fn request(&mut self, rom: &[u8]) -> bool {
        if self.address == LATCH_ADDRESS { self.latch(); }
        if !self.external() {
            if self.status & ST_BRDY == 0 { let d = self.regs[8]; self.append(d); }
            self.set_reset(ST_BRDY, 0);
            return false;
        }
        let data = rom.get(self.address as usize).copied().unwrap_or(0);
        self.append(data);
        self.regs[8] = data;
        self.advance()
    }

    fn clock(&mut self, rom: &[u8]) {
        if !self.execute() || self.record() || self.status & ST_INTERNAL_PLAYING == 0 {
            self.prev = self.out;
            self.position = 0;
            self.set_reset(0, ST_INTERNAL_PLAYING);
            return;
        }
        let pos = self.position as u32 + self.delta_n();
        self.position = pos as u16;
        if pos < 0x10000 { return; }
        if self.nibbles != 0 {
            let data = self.consume(1);
            let mut delta = (2 * (data & 7) as i32 + 1) * self.step / 8;
            if data & 8 != 0 { delta = -delta; }
            self.acc = (self.acc + delta).clamp(-32768, 32767);
            self.step = (self.step * B_STEP_SCALE[(data & 7) as usize] / 64).clamp(B_STEP_MIN, B_STEP_MAX);
            self.prev = self.out;
            self.out = self.acc;
            if self.nibbles == 0 {
                self.acc = 0;
                self.step = B_STEP_MIN;
                self.set_reset(ST_EOS, 0);
                if !self.repeat() { self.set_reset(0, ST_INTERNAL_PLAYING); }
            }
        }
        if self.status & ST_INTERNAL_PLAYING != 0 && self.nibbles < 3 && self.request(rom) {
            // the last 3 nibbles aren't played
            self.consume(3);
            if self.repeat() { self.latch(); }
        }
    }

    fn output(&self, out: &mut [i32; 2], rshift: u32) {
        let p = self.position as i32;
        let mut r = (self.prev * ((p ^ 0xFFFF) + 1) + self.out * p) >> 16;
        r = (r * self.regs[0x0B] as i32) >> (8 + rshift);
        if self.regs[1] & 0x80 != 0 { out[0] += r; }
        if self.regs[1] & 0x40 != 0 { out[1] += r; }
    }

    fn write(&mut self, r: usize, v: u8, rom: &[u8]) {
        self.regs[r] = v;
        if r == 0 {
            if self.resetflag() {
                let eos = if self.status & ST_INTERNAL_PLAYING != 0 { ST_EOS } else { 0 };
                self.set_reset(ST_BRDY | eos, ST_INTERNAL_PLAYING);
            } else {
                self.set_reset(ST_BRDY, ST_PLAYING | ST_DRAIN | ST_INTERNAL_PLAYING | ST_SUPPRESS_WRITE);
                self.address = LATCH_ADDRESS;
                if self.execute() {
                    self.buffer = 0;
                    self.nibbles = 0;
                    self.position = 0;
                    self.acc = 0;
                    self.step = B_STEP_MIN;
                    self.out = 0;
                    self.set_reset(ST_PLAYING | ST_INTERNAL_PLAYING, ST_EOS);
                }
            }
        } else if r == 8 && self.execute() && !self.record() && !self.external() {
            self.set_reset(0, ST_BRDY);
        } else if r == 8 && !self.execute() && !(self.external() && self.record()) {
            let _ = self.read_ram(rom);
        }
    }

    fn read_ram(&mut self, rom: &[u8]) -> u8 {
        if self.address == LATCH_ADDRESS {
            self.set_reset(0, ST_DRAIN);
            while self.nibbles < 4 { let d = self.regs[8]; self.append(d); }
        }
        let r = self.consume(2) as u8;
        self.set_reset(ST_BRDY, 0);
        if self.status & ST_DRAIN != 0 {
            if self.nibbles == 0 {
                self.set_reset(ST_EOS, ST_DRAIN);
                if self.repeat() {
                    let d = self.regs[8];
                    self.append(d);
                    self.address = self.start() << Self::SHIFT;
                    self.request(rom);
                } else {
                    self.address = LATCH_ADDRESS;
                }
            }
        } else if self.request(rom) {
            self.set_reset(ST_DRAIN, 0);
        }
        r
    }

    fn status(&self) -> u8 { self.status & ST_EXTERNAL }
    fn clear_status(&mut self, s: u8) { self.status &= !(s & ST_EXTERNAL); }
}

// ------------------------------------------------------------------ the chip

#[derive(Serialize, Deserialize)]
pub struct Ym2610 {
    fm: Ym2612,
    ssg: Ay8910,
    adpcm_a: AdpcmA,
    adpcm_b: AdpcmB,
    address: u16,
    eos_status: u8,
    flag_mask: u8,
    /// input clocks to the next FM sample and to the next SSG step
    fm_left: i32,
    ssg_left: i32,
    last: [i32; 2],
    acc: [i64; 2],
    acc_n: u32,
    /// output levels: SSG (each channel at full volume), FM + ADPCM (MAME's neogeo routes)
    ssg_mix: f32,
    fm_mix: f32,
    /// interleaved stereo at the output rate
    #[serde(skip)]
    pub out: Vec<f32>,
}

const FM_PERIOD: i32 = 144;
/// an AY step is 8 of its clocks, the AY at clock / 4
const SSG_PERIOD: i32 = 32;

impl Ym2610 {
    pub fn new(clock: u32, out_rate: u32) -> Self {
        let mut ssg = Ay8910::new(clock / 4, out_rate);
        ssg.gain = 1.0;
        Self {
            fm: Ym2612::new_opnb(), ssg, adpcm_a: AdpcmA::new(), adpcm_b: AdpcmB::new(),
            address: 0, eos_status: 0, flag_mask: EOS_FLAGS_MASK,
            fm_left: FM_PERIOD, ssg_left: SSG_PERIOD, last: [0; 2], acc: [0; 2], acc_n: 0,
            // ymfm's SSG peaks at half scale a channel, MAME routes it at 0.84; FM 0.98
            ssg_mix: 0.5 * 0.84, fm_mix: 0.98,
            out: Vec::with_capacity(4096),
        }
    }

    pub fn reset(&mut self) {
        self.fm.reset();
        self.ssg.reset();
        self.adpcm_a.reset();
        self.adpcm_b.reset();
        self.address = 0;
        self.eos_status = 0;
        self.flag_mask = EOS_FLAGS_MASK;
    }

    /// Bus write (port 0-3); `rom_b` for ADPCM-B register 8 reads over the bus.
    pub fn write(&mut self, port: u8, data: u8, rom_b: &[u8]) {
        match port & 3 {
            0 => self.address = data as u16,
            1 => {
                if self.address & 0x100 != 0 { return; }
                let a = self.address;
                match a {
                    0x00..=0x0D => { self.ssg.write_address(a as u8); self.ssg.write_data(data); }
                    0x0E..=0x0F => {}
                    0x10..=0x1B => {
                        // external mode forced on, no recording
                        let d = if a == 0x10 { (data | 0x20) & !0x40 } else { data };
                        self.adpcm_b.write((a & 0x0F) as usize, d, rom_b);
                    }
                    0x1C => {
                        self.flag_mask = !data & EOS_FLAGS_MASK;
                        self.eos_status &= !(data & EOS_FLAGS_MASK);
                        if data & 0x80 != 0 { self.adpcm_b.clear_status(ST_EOS); }
                    }
                    _ => self.fm.write_opnb(a, data),
                }
            }
            2 => self.address = 0x100 | data as u16,
            _ => {
                if self.address & 0x100 == 0 { return; }
                let a = self.address;
                if a < 0x130 { self.adpcm_a.write((a & 0x3F) as usize, data); }
                else { self.fm.write_opnb(a, data); }
            }
        }
    }

    /// Bus read (port 0-3).
    pub fn read(&mut self, port: u8) -> u8 {
        match port & 3 {
            0 => self.fm.status() & 3,
            1 => match self.address {
                0x00..=0x0D => { self.ssg.write_address(self.address as u8); self.ssg.read_data(0xFF) }
                0x0E..=0x0F => 0xFF,
                0xFF => 1,
                _ => 0,
            },
            2 => self.eos_status & self.flag_mask,
            _ => 0,
        }
    }

    /// The IRQ pin: a timer flag is up.
    pub fn irq(&self) -> bool { self.fm.status() & 3 != 0 }

    fn clock_fm(&mut self, rom_a: &[u8], rom_b: &[u8]) {
        let (mut o, env) = self.fm.generate_opnb(FM_MASK);
        if env & 3 == 0 { self.eos_status |= self.adpcm_a.clock(rom_a); }
        self.adpcm_b.clock(rom_b);
        // bit 6 tracks the live ADPCM-B end flag; a change shows in bit 7
        let live = if self.adpcm_b.status() & ST_EOS != 0 { 0x40 } else { 0 };
        if (live ^ self.eos_status) & 0x40 != 0 { self.eos_status = (self.eos_status & !0xC0) | live | (live << 1); }
        self.adpcm_a.output(&mut o);
        self.adpcm_b.output(&mut o, 1);
        self.last = [o[0].clamp(-32768, 32767), o[1].clamp(-32768, 32767)];
    }

    /// Advance by `clocks` input clocks; output lands in `out`.
    pub fn run(&mut self, clocks: u32, rom_a: &[u8], rom_b: &[u8]) {
        let mut left = clocks as i32;
        while left > 0 {
            let step = left.min(self.fm_left).min(self.ssg_left).max(1);
            left -= step;
            self.fm_left -= step;
            self.ssg_left -= step;
            if self.fm_left <= 0 {
                self.fm_left += FM_PERIOD;
                self.clock_fm(rom_a, rom_b);
                self.acc[0] += self.last[0] as i64;
                self.acc[1] += self.last[1] as i64;
                self.acc_n += 1;
            }
            if self.ssg_left <= 0 {
                self.ssg_left += SSG_PERIOD;
                let before = self.ssg.out.len();
                self.ssg.tick();
                if self.ssg.out.len() > before {
                    let fm = if self.acc_n > 0 {
                        [self.acc[0] as f32 / self.acc_n as f32, self.acc[1] as f32 / self.acc_n as f32]
                    } else { [self.last[0] as f32, self.last[1] as f32] };
                    self.acc = [0; 2];
                    self.acc_n = 0;
                    // the AY core gives (A + B + C) / 3
                    let s = self.ssg.out[before] * 3.0 * self.ssg_mix;
                    self.ssg.out.truncate(before);
                    for f in fm { self.out.push(s + f / 32768.0 * self.fm_mix); }
                }
            }
        }
    }

    #[cfg(test)]
    fn adpcm_a_playing(&self, c: usize) -> bool { self.adpcm_a.ch[c].playing }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An ADPCM-A sample plays from its start to its (inclusive) end address, sounds, and
    /// raises its end flag.
    #[test]
    fn adpcm_a_plays_to_its_end_and_flags_it() {
        let mut rom = vec![0u8; 0x1000];
        // a rising then falling pattern of nibbles at 0x100..0x2FF
        for (i, b) in rom[0x100..0x300].iter_mut().enumerate() { *b = if i < 0x100 { 0x77 } else { 0xFF }; }
        let mut y = Ym2610::new(8_000_000, 44100);
        let w = |y: &mut Ym2610, a: u8, v: u8| { y.write(2, a, &[]); y.write(3, v, &[]); };
        w(&mut y, 0x01, 0x3F); // total level max
        w(&mut y, 0x08, 0xDF); // channel 0: both pans, level max
        w(&mut y, 0x10, 0x01); w(&mut y, 0x18, 0x00); // start 0x0100
        w(&mut y, 0x20, 0x02); w(&mut y, 0x28, 0x00); // end 0x02FF
        w(&mut y, 0x00, 0x01); // key on channel 0
        assert!(y.adpcm_a_playing(0));
        // 0x200 bytes = 0x400 nibbles at 18.5 kHz: about 55 ms (the end is inclusive: half
        // as long without the end's own 256-byte unit)
        y.run(8_000_000 / 25, &rom, &[]);
        assert!(y.adpcm_a_playing(0), "still playing after 40 ms");
        let peak = y.out.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak > 0.05, "it sounds: {peak}");
        y.run(8_000_000 / 40, &rom, &[]);
        assert!(!y.adpcm_a_playing(0), "done after 65 ms");
        assert_eq!(y.read(2) & 1, 1, "end flag for channel 0");
        // flag reset through register 1C
        y.write(0, 0x1C, &[]); y.write(1, 0x01, &[]);
        assert_eq!(y.read(2) & 1, 0);
    }

    /// ADPCM-B plays at its delta-N rate from start to end and raises the end flag (bit 7).
    #[test]
    fn adpcm_b_plays_and_ends() {
        let mut rom = vec![0u8; 0x10000];
        for b in rom[0x100..0x200].iter_mut() { *b = 0x71; }
        let mut y = Ym2610::new(8_000_000, 44100);
        let w = |y: &mut Ym2610, a: u8, v: u8, rom: &[u8]| { y.write(0, a, rom); y.write(1, v, rom); };
        w(&mut y, 0x11, 0xC0, &rom); // pan both
        w(&mut y, 0x12, 0x01, &rom); w(&mut y, 0x13, 0x00, &rom); // start unit 1 (0x100)
        w(&mut y, 0x14, 0x01, &rom); w(&mut y, 0x15, 0x00, &rom); // end unit 1 (to 0x1FF)
        w(&mut y, 0x19, 0x00, &rom); w(&mut y, 0x1A, 0x80, &rom); // delta-N half rate
        w(&mut y, 0x1B, 0xFF, &rom); // level
        w(&mut y, 0x10, 0x80, &rom); // start
        // 0x100 bytes = 0x200 nibbles at 27.8 kHz: about 18 ms
        y.run(8_000_000 / 200, &rom, &rom);
        assert_eq!(y.read(2) & 0x80, 0, "not ended after 5 ms");
        let peak = y.out.iter().fold(0f32, |m, v| m.max(v.abs()));
        assert!(peak > 0.01, "it sounds: {peak}");
        y.run(8_000_000 / 25, &rom, &rom);
        assert_eq!(y.read(2) & 0x80, 0x80, "ended");
    }

    /// The FM part is OPNB: only channels 1, 2, 4, 5 sound, and 4 / 5 are on bank 1.
    #[test]
    fn fm_channels_are_the_opnb_four() {
        let note = |ch: u8| {
            let mut y = Ym2610::new(8_000_000, 44100);
            let (bank, c) = if ch < 3 { (0u8, ch) } else { (2u8, ch - 3) };
            let w = |y: &mut Ym2610, a: u8, v: u8| { y.write(bank, a, &[]); y.write(bank + 1, v, &[]); };
            for op in [0x00, 0x04, 0x08, 0x0C] {
                for (r, v) in [(0x30, 0x01), (0x40, 0x00), (0x50, 0x1F), (0x60, 0x00), (0x70, 0x00), (0x80, 0x0F)] {
                    w(&mut y, r + op + c, v);
                }
            }
            for (r, v) in [(0xB0 + c, 0x07), (0xB4 + c, 0xC0), (0xA4 + c, 0x22), (0xA0 + c, 0x69)] { w(&mut y, r, v); }
            // key on (bank 0's register 28; bit 2 = channels 4-6)
            y.write(0, 0x28, &[]);
            y.write(1, 0xF0 | (ch / 3) << 2 | ch % 3, &[]);
            y.run(8_000_000 / 20, &[], &[]);
            y.out.iter().fold(0f32, |m, v| m.max(v.abs()))
        };
        let peaks: Vec<f32> = (0..6).map(note).collect();
        let has = [false, true, true, false, true, true];
        for (ch, p) in peaks.iter().enumerate() { assert_eq!(*p > 0.05, has[ch], "channel {ch}: {p}"); }
    }

    /// Timer A counts FM samples (144 clocks) and sets its flag and the IRQ.
    #[test]
    fn timer_a_counts_fm_samples() {
        let mut y = Ym2610::new(8_000_000, 44100);
        for (r, v) in [(0x24, (1000 >> 2) as u8), (0x25, (1000 & 3) as u8), (0x27, 0x05)] { y.write(0, r, &[]); y.write(1, v, &[]); }
        y.run(144 * 20, &[], &[]);
        assert!(!y.irq(), "not yet");
        y.run(144 * 6, &[], &[]);
        assert!(y.irq(), "after 24 samples");
    }
}
