//! Atari Jaguar Jerry ASIC: JPIT timers, I2S stereo audio DAC, DSP Wave ROM (`0xF1D000`),
//! active-low 17-button joypad matrix (`0xF14000`/`0xF14002`), and 93C46 cartridge EEPROM.

use std::sync::OnceLock;
use serde::{Deserialize, Serialize};

// Standard 17-button Jaguar controller bitmask (1 = pressed)
pub const JAG_UP: u32     = 1 << 0;
pub const JAG_DOWN: u32   = 1 << 1;
pub const JAG_LEFT: u32   = 1 << 2;
pub const JAG_RIGHT: u32  = 1 << 3;
pub const JAG_A: u32      = 1 << 4;
pub const JAG_B: u32      = 1 << 5;
pub const JAG_C: u32      = 1 << 6;
pub const JAG_OPTION: u32 = 1 << 7;
pub const JAG_PAUSE: u32  = 1 << 8;
pub const JAG_NUM0: u32   = 1 << 9;
pub const JAG_NUM1: u32   = 1 << 10;
pub const JAG_NUM2: u32   = 1 << 11;
pub const JAG_NUM3: u32   = 1 << 12;
pub const JAG_NUM4: u32   = 1 << 13;
pub const JAG_NUM5: u32   = 1 << 14;
pub const JAG_NUM6: u32   = 1 << 15;
pub const JAG_NUM7: u32   = 1 << 16;
pub const JAG_NUM8: u32   = 1 << 17;
pub const JAG_NUM9: u32   = 1 << 18;
pub const JAG_STAR: u32   = 1 << 19;
pub const JAG_HASH: u32   = 1 << 20;

/// Jerry's 4 KB internal DSP Wave ROM (`0xF1D000..=0xF1DFFF`, 8 x 128 x 32-bit sign-extended samples).
pub fn wave_rom() -> &'static [u32; 1024] {
    static ROM: OnceLock<[u32; 1024]> = OnceLock::new();
    ROM.get_or_init(|| {
        let mut t = [0u32; 1024];
        let pi2 = std::f64::consts::TAU;
        let mut lfsr: u16 = 0xACE1;

        for i in 0..128usize {
            let phase = (i as f64) / 128.0;
            // 0: ROM_TRI (0xF1D000)
            let tri = if i < 32 {
                (i as i32) * 1024
            } else if i < 96 {
                32767 - ((i as i32 - 32) * 1024)
            } else {
                -32768 + ((i as i32 - 96) * 1024)
            };
            t[i] = (tri.clamp(-32768, 32767) as i16 as i32) as u32;

            // 1: ROM_SINE (0xF1D200)
            let sine = (phase * pi2).sin() * 32767.0;
            t[128 + i] = (sine.round() as i16 as i32) as u32;

            // 2: ROM_AMSINE (0xF1D400)
            let am = (phase * pi2).sin() * (phase * pi2 * 2.0).sin() * 32767.0;
            t[256 + i] = (am.round() as i16 as i32) as u32;

            // 3: ROM_12W (0xF1D600)
            let w12 = (phase * pi2 * 12.0).sin() * 32767.0;
            t[384 + i] = (w12.round() as i16 as i32) as u32;

            // 4: ROM_CHIRP16 (0xF1D800)
            let chirp = (phase * phase * pi2 * 16.0).sin() * 32767.0;
            t[512 + i] = (chirp.round() as i16 as i32) as u32;

            // 5: ROM_NTRI (0xF1DA00)
            let bit = ((lfsr >> 0) ^ (lfsr >> 2) ^ (lfsr >> 3) ^ (lfsr >> 5)) & 1;
            lfsr = (lfsr >> 1) | (bit << 15);
            let ntri = (tri + (((lfsr as i16) as i32) >> 3)).clamp(-32768, 32767);
            t[640 + i] = (ntri as i16 as i32) as u32;

            // 6: ROM_DELTA (0xF1DC00)
            t[768 + i] = if i == 0 { 0x0000_7FFF } else { 0 };

            // 7: ROM_NOISE (0xF1DE00)
            let bit2 = ((lfsr >> 0) ^ (lfsr >> 2) ^ (lfsr >> 3) ^ (lfsr >> 5)) & 1;
            lfsr = (lfsr >> 1) | (bit2 << 15);
            t[896 + i] = (lfsr as i16 as i32) as u32;
        }
        t
    })
}

/// 93C46 128-byte (64 x 16-bit) microwire serial EEPROM wired to GPIO0/GPIO1 + JOYSTICK bit 0.
#[derive(Clone, Serialize, Deserialize)]
pub struct Eeprom93c46 {
    pub data: Vec<u16>,
    pub write_enabled: bool,
    shift_in: u32,
    bits_in: u8,
    shift_out: u16,
    bits_out: u8,
    reading: bool,
    pub dirty: bool,
}

impl Default for Eeprom93c46 {
    fn default() -> Self {
        Self::new()
    }
}

impl Eeprom93c46 {
    pub fn new() -> Self {
        Self {
            data: vec![0xFFFF; 64],
            write_enabled: false,
            shift_in: 0,
            bits_in: 0,
            shift_out: 0xFFFF,
            bits_out: 0,
            reading: false,
            dirty: false,
        }
    }

    /// GPIO1 (`0xF15000`) write: reset CS / start new transaction.
    pub fn reset_cs(&mut self) {
        self.shift_in = 0;
        self.bits_in = 0;
        self.reading = false;
        self.bits_out = 0;
    }

    /// Read DO pin (returned on `JOYSTICK` `0xF14000` bit 0).
    #[inline]
    pub fn read_do(&self) -> u16 {
        if self.reading && self.bits_out > 0 {
            (self.shift_out >> 15) & 1
        } else {
            1 // Idle / write-complete ready
        }
    }

    /// GPIO0 (`0xF14800`) write: clock SK with DI = `bit & 1`.
    pub fn clock_bit(&mut self, bit: u16) {
        if self.reading {
            if self.bits_out > 0 {
                self.shift_out <<= 1;
                self.bits_out -= 1;
                if self.bits_out == 0 {
                    self.reading = false;
                }
            }
            return;
        }

        let di = (bit & 1) as u32;
        // Wait for leading Start Bit (1)
        if self.bits_in == 0 && di == 0 {
            return;
        }
        self.shift_in = (self.shift_in << 1) | di;
        self.bits_in += 1;

        if self.bits_in == 9 {
            let op = (self.shift_in >> 6) & 3;
            let addr = (self.shift_in & 0x3F) as usize;
            match op {
                // 0b10: READ (6-bit address)
                2 => {
                    self.shift_out = self.data[addr];
                    self.bits_out = 16;
                    self.reading = true;
                }
                // 0b11: ERASE
                3 => {
                    if self.write_enabled {
                        self.data[addr] = 0xFFFF;
                        self.dirty = true;
                    }
                    self.bits_in = 0;
                    self.shift_in = 0;
                }
                // 0b00: EWDS / WRAL / ERAL / EWEN
                0 => match addr >> 4 {
                    0 => { self.write_enabled = false; self.bits_in = 0; self.shift_in = 0; }
                    3 => { self.write_enabled = true; self.bits_in = 0; self.shift_in = 0; }
                    2 => {
                        if self.write_enabled {
                            self.data.fill(0xFFFF);
                            self.dirty = true;
                        }
                        self.bits_in = 0;
                        self.shift_in = 0;
                    }
                    _ => {} // WRAL waits for 16 data bits (bits_in == 25)
                },
                _ => {} // 0b01 WRITE waits for 16 data bits (bits_in == 25)
            }
        } else if self.bits_in == 25 {
            let cmd = self.shift_in >> 16;
            let op = (cmd >> 6) & 3;
            let addr = (cmd & 0x3F) as usize;
            let word = (self.shift_in & 0xFFFF) as u16;
            if self.write_enabled {
                if op == 1 {
                    self.data[addr] = word;
                    self.dirty = true;
                } else if op == 0 && (addr >> 4) == 1 {
                    self.data.fill(word);
                    self.dirty = true;
                }
            }
            self.bits_in = 0;
            self.shift_in = 0;
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Jerry {
    // JPIT timers (0xF10000..0xF10007)
    pub jpit1: u16, // Timer 1 prescaler
    pub jpit2: u16, // Timer 1 divider
    pub jpit3: u16, // Timer 2 prescaler
    pub jpit4: u16, // Timer 2 divider
    pit1_rem: i64,
    pit2_rem: i64,

    // Jerry Interrupt Control (0xF10020)
    pub int_enable: u16,
    pub int_pending: u16,

    // I2S Serial Audio (0xF1A148..0xF1A157)
    pub ltxd: i16,
    pub rtxd: i16,
    pub sclk: u32,
    pub smode: u32,
    i2s_rem: i64,
    #[serde(skip)]
    pub audio_samples: Vec<i16>,
    #[serde(skip)]
    pub i2s_ticks: u64,

    // Joypads + NTSC/PAL + EEPROM
    pub joy_write: u16,
    pub buttons: [u32; 2],
    pub ntsc: bool,
    pub eeprom: Eeprom93c46,
}

impl Default for Jerry {
    fn default() -> Self {
        Self::new()
    }
}

impl Jerry {
    pub fn new() -> Self {
        Self {
            jpit1: 0,
            jpit2: 0,
            jpit3: 0,
            jpit4: 0,
            pit1_rem: 0,
            pit2_rem: 0,
            int_enable: 0,
            int_pending: 0,
            ltxd: 0,
            rtxd: 0,
            sclk: 0,
            smode: 0,
            i2s_rem: 0,
            audio_samples: Vec::new(),
            i2s_ticks: 0,
            joy_write: 0x8000,
            buttons: [0; 2],
            ntsc: true,
            eeprom: Eeprom93c46::new(),
        }
    }

    pub fn reset(&mut self) {
        self.jpit1 = 0;
        self.jpit2 = 0;
        self.jpit3 = 0;
        self.jpit4 = 0;
        self.pit1_rem = 0;
        self.pit2_rem = 0;
        self.int_enable = 0;
        self.int_pending = 0;
        self.ltxd = 0;
        self.rtxd = 0;
        self.sclk = 0;
        self.smode = 0;
        self.i2s_rem = 0;
        self.audio_samples.clear();
        self.i2s_ticks = 0;
        self.joy_write = 0x8000;
        self.eeprom.reset_cs();
    }

    #[inline]
    pub fn irq_to_68k(&self) -> bool {
        (self.int_pending & self.int_enable) != 0
    }

    /// Advance Jerry timers & I2S by `risc_cycles` (26.59 MHz).
    /// Returns bitmask of DSP IRQs fired (bit 1 = I2S, bit 2 = Timer 1, bit 3 = Timer 2).
    pub fn tick(&mut self, risc_cycles: u32) -> u8 {
        let mut dsp_irqs = 0u8;
        let c = risc_cycles as i64;

        // Timer 1 (JPIT1 prescaler * JPIT2 divider)
        if self.jpit1 != 0 {
            let period = ((self.jpit1 as i64) + 1) * ((self.jpit2 as i64) + 1);
            if self.pit1_rem <= 0 {
                self.pit1_rem = period;
            }
            self.pit1_rem -= c;
            while self.pit1_rem <= 0 {
                self.pit1_rem += period;
                dsp_irqs |= 1 << 2;
                self.int_pending |= 1 << 2;
            }
        }

        // Timer 2 (JPIT3 prescaler * JPIT4 divider)
        if self.jpit3 != 0 {
            let period = ((self.jpit3 as i64) + 1) * ((self.jpit4 as i64) + 1);
            if self.pit2_rem <= 0 {
                self.pit2_rem = period;
            }
            self.pit2_rem -= c;
            while self.pit2_rem <= 0 {
                self.pit2_rem += period;
                dsp_irqs |= 1 << 3;
                self.int_pending |= 1 << 3;
            }
        }

        // I2S Audio Serial Clock: period = 64 * (SCLK + 1) RISC cycles
        if self.sclk != 0 && (self.smode & 1) != 0 {
            let period = 64 * ((self.sclk as i64) + 1);
            if self.i2s_rem <= 0 {
                self.i2s_rem = period;
            }
            self.i2s_rem -= c;
            while self.i2s_rem <= 0 {
                self.i2s_rem += period;
                dsp_irqs |= 1 << 1;
                self.int_pending |= 1 << 1;
                self.i2s_ticks += 1;
                // Bit 8 of JOYSTICK unmutes audio on production consoles
                if (self.joy_write & 0x0100) != 0 {
                    self.audio_samples.push(self.ltxd);
                    self.audio_samples.push(self.rtxd);
                } else {
                    self.audio_samples.push(0);
                    self.audio_samples.push(0);
                }
            }
        }

        dsp_irqs
    }

    pub fn read_joystick(&self) -> u16 {
        let mut out = 0xFFFEu16 | self.eeprom.read_do();
        if (self.joy_write & 0x8000) == 0 {
            return out;
        }
        // Port 1 rows (bits 0..3 active-low) -> columns on bits 8..11
        let p1 = self.buttons[0];
        let rows1 = !self.joy_write & 0x0F;
        let mut col1 = 0u16;
        if (rows1 & 1) != 0 {
            if (p1 & JAG_UP) != 0 { col1 |= 1 << 0; }
            if (p1 & JAG_DOWN) != 0 { col1 |= 1 << 1; }
            if (p1 & JAG_LEFT) != 0 { col1 |= 1 << 2; }
            if (p1 & JAG_RIGHT) != 0 { col1 |= 1 << 3; }
        }
        if (rows1 & 2) != 0 {
            if (p1 & JAG_STAR) != 0 { col1 |= 1 << 0; }
            if (p1 & JAG_NUM7) != 0 { col1 |= 1 << 1; }
            if (p1 & JAG_NUM4) != 0 { col1 |= 1 << 2; }
            if (p1 & JAG_NUM1) != 0 { col1 |= 1 << 3; }
        }
        if (rows1 & 4) != 0 {
            if (p1 & JAG_NUM0) != 0 { col1 |= 1 << 0; }
            if (p1 & JAG_NUM8) != 0 { col1 |= 1 << 1; }
            if (p1 & JAG_NUM5) != 0 { col1 |= 1 << 2; }
            if (p1 & JAG_NUM2) != 0 { col1 |= 1 << 3; }
        }
        if (rows1 & 8) != 0 {
            if (p1 & JAG_HASH) != 0 { col1 |= 1 << 0; }
            if (p1 & JAG_NUM9) != 0 { col1 |= 1 << 1; }
            if (p1 & JAG_NUM6) != 0 { col1 |= 1 << 2; }
            if (p1 & JAG_NUM3) != 0 { col1 |= 1 << 3; }
        }
        out &= !(col1 << 8);

        // Port 2 rows (bits 4..7 active-low) -> columns on bits 12..15
        let p2 = self.buttons[1];
        let rows2 = !(self.joy_write >> 4) & 0x0F;
        let mut col2 = 0u16;
        if (rows2 & 1) != 0 {
            if (p2 & JAG_UP) != 0 { col2 |= 1 << 0; }
            if (p2 & JAG_DOWN) != 0 { col2 |= 1 << 1; }
            if (p2 & JAG_LEFT) != 0 { col2 |= 1 << 2; }
            if (p2 & JAG_RIGHT) != 0 { col2 |= 1 << 3; }
        }
        if (rows2 & 2) != 0 {
            if (p2 & JAG_STAR) != 0 { col2 |= 1 << 0; }
            if (p2 & JAG_NUM7) != 0 { col2 |= 1 << 1; }
            if (p2 & JAG_NUM4) != 0 { col2 |= 1 << 2; }
            if (p2 & JAG_NUM1) != 0 { col2 |= 1 << 3; }
        }
        if (rows2 & 4) != 0 {
            if (p2 & JAG_NUM0) != 0 { col2 |= 1 << 0; }
            if (p2 & JAG_NUM8) != 0 { col2 |= 1 << 1; }
            if (p2 & JAG_NUM5) != 0 { col2 |= 1 << 2; }
            if (p2 & JAG_NUM2) != 0 { col2 |= 1 << 3; }
        }
        if (rows2 & 8) != 0 {
            if (p2 & JAG_HASH) != 0 { col2 |= 1 << 0; }
            if (p2 & JAG_NUM9) != 0 { col2 |= 1 << 1; }
            if (p2 & JAG_NUM6) != 0 { col2 |= 1 << 2; }
            if (p2 & JAG_NUM3) != 0 { col2 |= 1 << 3; }
        }
        out &= !(col2 << 12);
        out
    }

    pub fn read_joybuts(&self) -> u16 {
        let mut out = if self.ntsc { 0xFF1Fu16 } else { 0xFF0Fu16 };
        if (self.joy_write & 0x8000) == 0 {
            return out;
        }
        let p1 = self.buttons[0];
        let rows1 = !self.joy_write & 0x0F;
        if (rows1 & 1) != 0 {
            if (p1 & JAG_PAUSE) != 0 { out &= !(1 << 0); }
            if (p1 & JAG_A) != 0 { out &= !(1 << 1); }
        }
        if (rows1 & 2) != 0 && (p1 & JAG_B) != 0 { out &= !(1 << 1); }
        if (rows1 & 4) != 0 && (p1 & JAG_C) != 0 { out &= !(1 << 1); }
        if (rows1 & 8) != 0 && (p1 & JAG_OPTION) != 0 { out &= !(1 << 1); }

        let p2 = self.buttons[1];
        let rows2 = !(self.joy_write >> 4) & 0x0F;
        if (rows2 & 1) != 0 {
            if (p2 & JAG_PAUSE) != 0 { out &= !(1 << 2); }
            if (p2 & JAG_A) != 0 { out &= !(1 << 3); }
        }
        if (rows2 & 2) != 0 && (p2 & JAG_B) != 0 { out &= !(1 << 3); }
        if (rows2 & 4) != 0 && (p2 & JAG_C) != 0 { out &= !(1 << 3); }
        if (rows2 & 8) != 0 && (p2 & JAG_OPTION) != 0 { out &= !(1 << 3); }
        out
    }
}
