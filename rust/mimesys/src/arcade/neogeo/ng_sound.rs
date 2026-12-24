//! Neo Geo sound: a Z80 at 4 MHz with the YM2610 at 8 MHz. After MAME snk/neogeo.cpp
//! (BSD-3-Clause).
//!
//! Z80 map: 0000-7FFF the BIOS's SM1 or the cartridge's M1 (system latch bit 5), 8000-BFFF
//! / C000-DFFF / E000-EFFF / F000-F7FF four windows into M1 (NEO-ZMC banking: IN from
//! port 0B / 0A / 09 / 08 selects the window's bank from the port address's high byte),
//! F800-FFFF RAM. Ports: 00 the 68000's command (read; the write clears it), 04-07 the
//! YM2610, 08 / 18 NMI on / off, 0C the reply to the 68000. A command raises NMI (when on);
//! the YM2610's timers drive INT (IM 1).

use serde::{Deserialize, Serialize};

use crate::common::audio::ym2610::Ym2610;
use crate::common::cpu::z80::{Bus, Z80Cpu, Z80State};

pub const YM_CLOCK: u32 = 8_000_000;
pub const OUT_RATE: u32 = 44100;

/// ROMs (not part of the save state)
#[derive(Default)]
pub struct SoundRoms {
    /// the cartridge's M1, as MAME's region (the ROM at 0 and again from 0x10000)
    pub m1: Vec<u8>,
    pub sm1: Vec<u8>,
    pub adpcm_a: Vec<u8>,
    /// ADPCM-B: its own V ROMs, or the same as ADPCM-A
    pub adpcm_b: Option<Vec<u8>>,
}

#[derive(Serialize, Deserialize)]
pub struct SoundBus {
    #[serde(skip)]
    pub roms: SoundRoms,
    #[serde(with = "serde_bytes")]
    ram: Vec<u8>,
    pub ym: Ym2610,
    /// the cartridge's M1 at 0000-7FFF (else the BIOS's SM1)
    pub use_cart: bool,
    /// bank of each window: F000, E000, C000, 8000
    banks: [u8; 4],
    pub command: u8,
    pub pending: bool,
    pub reply: u8,
    nmi_on: bool,
    #[serde(skip)]
    pub cmd_reads: u64,
}

impl SoundBus {
    fn bank_addr(&self, window: usize) -> usize {
        let len = self.roms.m1.len();
        if len <= 0x10000 { return 0; }
        let mask = (len - 0x10000 - 1) & 0x3FFFF;
        0x10000 + (((self.banks[window] as usize) << (11 + window)) & mask)
    }

    fn m1(&self, a: usize) -> u8 { self.roms.m1.get(a).copied().unwrap_or(0xFF) }
}

impl Bus for SoundBus {
    fn read(&mut self, addr: u16) -> u8 {
        let a = addr as usize;
        match addr {
            0x0000..=0x7FFF => if self.use_cart || self.roms.sm1.is_empty() { self.m1(a) } else { self.roms.sm1.get(a).copied().unwrap_or(0xFF) },
            0x8000..=0xBFFF => self.m1(self.bank_addr(3) + (a - 0x8000)),
            0xC000..=0xDFFF => self.m1(self.bank_addr(2) + (a - 0xC000)),
            0xE000..=0xEFFF => self.m1(self.bank_addr(1) + (a - 0xE000)),
            0xF000..=0xF7FF => self.m1(self.bank_addr(0) + (a - 0xF000)),
            _ => self.ram[a & 0x7FF],
        }
    }

    fn write(&mut self, addr: u16, val: u8) {
        if addr >= 0xF800 { self.ram[addr as usize & 0x7FF] = val; }
    }

    fn port_in(&mut self, port: u16) -> u8 {
        let p = port as u8;
        match p {
            0x00 => { self.pending = false; self.cmd_reads += 1; self.command }
            0x04..=0x07 => self.ym.read(p & 3),
            _ if p & 0x0F >= 0x08 && p & 0x0F <= 0x0B => {
                self.banks[(p & 3) as usize] = (port >> 8) as u8;
                0
            }
            _ => 0xFF,
        }
    }

    fn port_out(&mut self, port: u16, val: u8) {
        let p = port as u8;
        match p {
            0x00 => self.command = 0,
            0x04..=0x07 => {
                let roms = &self.roms;
                let b = roms.adpcm_b.as_deref().unwrap_or(&roms.adpcm_a);
                self.ym.write(p & 3, val, b);
            }
            0x08 | 0x18 => self.nmi_on = p & 0x10 == 0,
            0x0C => self.reply = val,
            _ => {}
        }
    }
}

pub struct NgSound {
    pub cpu: Z80Cpu,
    pub bus: SoundBus,
    owed: i64,
    nmi_line: bool,
}

#[derive(Serialize)]
pub struct SoundStateRef<'a> { cpu: Z80State, bus: &'a SoundBus, owed: i64, nmi_line: bool }
#[derive(Deserialize)]
pub struct SoundState { cpu: Z80State, bus: SoundBus, owed: i64, nmi_line: bool }

impl NgSound {
    pub fn new(roms: SoundRoms) -> Self {
        let mut s = Self {
            cpu: Z80Cpu::new(),
            bus: SoundBus {
                roms, ram: vec![0; 0x800], ym: Ym2610::new(YM_CLOCK, OUT_RATE), use_cart: false,
                // (MAME's starting banks: games with no banking see M1 straight through)
                banks: [0x1E, 0x0E, 0x06, 0x02], command: 0, pending: false, reply: 0, nmi_on: false, cmd_reads: 0,
            },
            owed: 0, nmi_line: false,
        };
        s.bus.ym.reset();
        s
    }

    pub fn reset(&mut self) {
        let roms = std::mem::take(&mut self.bus.roms);
        let use_cart = self.bus.use_cart;
        let out = std::mem::take(&mut self.bus.ym.out);
        *self = Self::new(roms);
        self.bus.use_cart = use_cart;
        self.bus.ym.out = out;
    }

    /// The 68000's command (320000): NMI if on.
    pub fn send_command(&mut self, v: u8) {
        self.bus.command = v;
        self.bus.pending = true;
    }

    /// Run `cycles` Z80 cycles (the YM2610 alongside at twice the rate).
    pub fn run(&mut self, cycles: i64) {
        self.owed += cycles;
        while self.owed > 0 {
            // NMI on the rising edge of (command pending and NMI on)
            let line = self.bus.pending && self.bus.nmi_on;
            let mut c = 0;
            if line && !self.nmi_line { c = self.cpu.nmi(&mut self.bus); }
            self.nmi_line = line;
            if c == 0 && self.bus.ym.irq() { c = self.cpu.irq(&mut self.bus, 0xFF); }
            if c == 0 { c = self.cpu.step(&mut self.bus); }
            self.owed -= c as i64;
            let b = &mut self.bus;
            let rb = b.roms.adpcm_b.as_deref().unwrap_or(&b.roms.adpcm_a);
            b.ym.run(c * 2, &b.roms.adpcm_a, rb);
        }
    }

    pub fn save(&self) -> SoundStateRef<'_> {
        SoundStateRef { cpu: self.cpu.save_state(), bus: &self.bus, owed: self.owed, nmi_line: self.nmi_line }
    }

    pub fn load(&mut self, s: SoundState) {
        let mut bus = s.bus;
        bus.roms = std::mem::take(&mut self.bus.roms);
        self.bus = bus;
        self.cpu.load_state(&s.cpu);
        self.owed = s.owed;
        self.nmi_line = s.nmi_line;
    }
}
