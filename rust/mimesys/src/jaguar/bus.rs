//! Atari Jaguar 24-bit system bus, memory map, and initial Tom/Jerry register layer.

use serde::{Deserialize, Serialize};
use crate::common::cpu::m68000::M68kBus;
use crate::jaguar::blitter::Blitter;
use crate::jaguar::jerry::{wave_rom, Jerry};
use crate::jaguar::jrisc::JriscState;

pub const DRAM_SIZE: usize = 2 * 1024 * 1024; // 2 MB
pub const GPU_RAM_SIZE: usize = 4 * 1024;     // 4 KB (0xF03000..0xF03FFF)
pub const DSP_RAM_SIZE: usize = 8 * 1024;     // 8 KB (0xF1B000..0xF1CFFF)
pub const CLUT_ENTRIES: usize = 256;          // 512 B (0xF00400..0xF005FF)

// Tom INT1 bits (0xF000E0): low byte = enable, high byte write = clear pending
pub const INT_VIDEO: u16 = 1 << 0; // VI == VC
pub const INT_GPU: u16   = 1 << 1; // GPU -> 68k
pub const INT_OP: u16    = 1 << 2; // Object Processor -> 68k
pub const INT_PIT: u16   = 1 << 3; // Tom Programmable Interval Timer
pub const INT_JERRY: u16 = 1 << 4; // Jerry -> 68k

#[derive(Clone, Serialize, Deserialize)]
pub struct JaguarBus {
    #[serde(with = "serde_bytes")]
    pub dram: Vec<u8>,
    #[serde(skip)]
    pub boot_rom: Vec<u8>,
    #[serde(skip)]
    pub cart_rom: Vec<u8>,

    // Tom state
    pub memcon1: u16, // 0xF00000: bit 0 = ROMHI (0 = Boot ROM at 0x0, 1 = DRAM at 0x0)
    pub memcon2: u16, // 0xF00002
    pub hc: u16,      // 0xF00004: Horizontal Counter
    pub vc: u16,      // 0xF00006: Vertical Counter (half-lines)
    pub olp: u32,     // 0xF00020 (lo) / 0xF00022 (hi): Object List Pointer
    pub vmode: u16,   // 0xF00028: Video Mode
    pub bord1: u16,   // 0xF0002A
    pub bord2: u16,   // 0xF0002C
    pub hdb1: u16,
    pub hdb2: u16,
    pub hde: u16,
    pub vdb: u16,     // 0xF00046
    pub vde: u16,     // 0xF00048
    pub vi: u16,      // 0xF0004E: Vertical Interrupt line
    pub bg: u16,      // 0xF00058: Background color
    pub pit0: u16,    // 0xF00050
    pub pit1: u16,    // 0xF00052
    pub int1_enable: u16,
    pub int1_pending: u16,
    pub int2_held: bool,
    pub clut: Vec<u16>,

    // GPU / DSP local SRAM + basic control registers (placeholders until Phase 2/5)
    #[serde(with = "serde_bytes")]
    pub gpu_ram: Vec<u8>,
    pub gpu: JriscState,
    pub dsp: JriscState,

    #[serde(with = "serde_bytes")]
    pub dsp_ram: Vec<u8>,

    // Jerry I/O
    pub jerry: Jerry,
    pub tom_pit_rem: i64,

    pub vp: u16,
    pub ob: [u16; 4],
    pub opflag: bool,

    pub blitter: Blitter,
    pub blitter_hi_latch: u16, // buffers high 16 bits when 68k writes 32-bit Blitter regs as 2 words
    #[serde(skip)]
    pub olp_writes: u32,
    pub vbb: u16,
    pub op_waiting_obf: bool,
    pub hp: u16,
    #[serde(skip)]
    pub watch_on: bool,
    #[serde(skip)]
    pub watch_hits: u32,
    #[serde(skip)]
    pub watch_tag: u8, // 0=68k, 1=GPU, 2=DSP, 3=Blitter
    #[serde(skip)]
    pub watch_68k_pc: u32,
}

impl JaguarBus {
    pub fn new(boot_rom: Vec<u8>, cart_rom: Vec<u8>) -> Self {
        Self {
            dram: vec![0; DRAM_SIZE],
            boot_rom,
            cart_rom,
            memcon1: 0, // ROMHI = 0 at reset so 68k reads vectors from Boot ROM
            memcon2: 0,
            hc: 0,
            vc: 0,
            olp: 0,
            vmode: 0,
            bord1: 0,
            bord2: 0,
            hdb1: 0,
            hdb2: 0,
            hde: 0,
            vdb: 0,
            vde: 0,
            vi: 0xFFFF,
            bg: 0,
            pit0: 0,
            pit1: 0,
            int1_enable: 0,
            int1_pending: 0,
            int2_held: false,
            clut: vec![0; CLUT_ENTRIES],
            gpu_ram: vec![0; GPU_RAM_SIZE],
            dsp_ram: vec![0; DSP_RAM_SIZE],
            jerry: Jerry::new(), tom_pit_rem: 0,
            blitter: Blitter::default(),
            blitter_hi_latch: 0,
            olp_writes: 0,
            vp: 0, ob: [0; 4], opflag: false,
            gpu: JriscState::new(false),
            dsp: JriscState::new(true),
            vbb: 0,
            op_waiting_obf: false,
            hp: 0,
            watch_on: false,
            watch_hits: 0,
            watch_tag: 0, // 0=68k, 1=GPU, 2=DSP, 3=Blitter
            watch_68k_pc: 0,
        }
    }

    pub fn reset(&mut self) {
        self.dram.fill(0);
        self.clut.fill(0);
        self.gpu_ram.fill(0);
        self.dsp_ram.fill(0);
        self.memcon1 = 0;
        self.memcon2 = 0;
        self.hc = 0;
        self.vc = 0;
        self.olp = 0;
        self.vmode = 0;
        self.vi = 0xFFFF;
        self.int1_enable = 0;
        self.int1_pending = 0;
        self.int2_held = false;
        self.olp_writes = 0;
        self.vp = 0;
        self.ob = [0; 4];
        self.opflag = false;
        self.gpu.reset(false);
        self.dsp.reset(true);
        self.blitter = Blitter::default();
        self.blitter_hi_latch = 0;
        self.jerry.reset();
        self.tom_pit_rem = 0;
        self.vbb = 0;
        self.op_waiting_obf = false;
        self.hp = 0;
    }

    #[inline]
    pub fn romhi(&self) -> bool {
        (self.memcon1 & 1) != 0
    }

  #[inline]
    pub fn raise_tom_irq(&mut self, bit: u16) {
        let b = bit & 0x1F;
        if (self.int1_enable & b) != 0 {
            self.int1_pending |= b;
        }
    }

    /// 68k IPL level driven by Tom's INT1 (Level 2 when any enabled interrupt is pending).
    #[inline]
    pub fn cpu_ipl(&self) -> u8 {
        if !self.int2_held && (self.int1_pending & self.int1_enable) != 0 {
            2
        } else {
            0
        }
    }

    fn read_boot_byte(&self, off: usize) -> u8 {
        if self.boot_rom.is_empty() {
            return 0xFF;
        }
        self.boot_rom[off % self.boot_rom.len()]
    }

    fn read_cart_byte(&self, off: usize) -> u8 {
        self.cart_rom.get(off).copied().unwrap_or(0xFF)
    }

    fn read_tom_word(&self, off: u32) -> u16 {
        match off {
            0x0000 => self.memcon1,
            0x0002 => self.memcon2,
            0x0004 => self.hc,
            0x0006 => self.vc,
            0x0010 => self.ob[0],
            0x0012 => self.ob[1],
            0x0014 => self.ob[2],
            0x0016 => self.ob[3],
            0x0020 => (self.olp & 0xFFFF) as u16, // OLP low word at F00020
            0x0022 => (self.olp >> 16) as u16,    // OLP high word at F00022
            0x0028 => self.vmode,
            0x0050 => {
                if self.pit0 == 0 { 0 } else { (self.tom_pit_rem.max(0) % ((self.pit0 as i64) + 1)) as u16 }
            }
            0x0052 => {
                if self.pit0 == 0 { 0 } else { (self.tom_pit_rem.max(0) / ((self.pit0 as i64) + 1)) as u16 }
            }
            0x00E0 => self.int1_pending & self.int1_enable & 0x1F,
            0x0400..=0x05FE => self.clut[((off - 0x0400) >> 1) as usize],
            // GPU registers (32-bit big-endian accessed as two 16-bit words by 68k)
            0x2100..=0x211E => {
                let v = self.gpu.read_reg32(off - 0x2100, false);
                if (off & 2) == 0 { (v >> 16) as u16 } else { v as u16 }
            }
            0x2200..=0x229E => {
                let v = self.blitter.read_reg32(off - 0x2200);
                if (off & 2) == 0 { (v >> 16) as u16 } else { v as u16 }
            }
            // GPU local SRAM (4 KB)
            0x3000..=0x3FFE | 0xB000..=0xBFFE => {
                let i = (off & 0x0FFF) as usize;
                u16::from_be_bytes([self.gpu_ram[i], self.gpu_ram[i + 1]])
            }
            _ => 0,
        }
    }

    fn write_tom_word(&mut self, off: u32, v: u16) {
        match off {
            0x0000 => self.memcon1 = v,
            0x0002 => self.memcon2 = v,            
            0x0020 => {
                self.olp = (self.olp & 0xFFFF_0000) | (v as u32);
                self.olp_writes += 1;
            }
            0x0022 => {
                self.olp = (self.olp & 0x0000_FFFF) | ((v as u32) << 16);
            }
            0x0026 => {
                self.opflag = (v & 1) != 0;
                self.op_waiting_obf = false;
            }
            0x0028 => self.vmode = v,
            0x002A => self.bord1 = v,
            0x002C => self.bord2 = v,
            0x002E => self.hp = v,
            0x0038 => self.hdb1 = v,
            0x003A => self.hdb2 = v,
            0x003C => self.hde = v,
            0x003E => self.vp = v,
            0x0040 => self.vbb = v,
            0x0046 => self.vdb = v,
            0x0048 => self.vde = v,
            0x004E => self.vi = v,
            0x0050 => {
                self.pit0 = v;
                self.tom_pit_rem = if v == 0 { 0 } else { ((self.pit0 as i64) + 1) * ((self.pit1 as i64) + 1) };
            }
            0x0052 => {
                self.pit1 = v;
                if self.pit0 != 0 {
                    self.tom_pit_rem = ((self.pit0 as i64) + 1) * ((self.pit1 as i64) + 1);
                }
            }
            0x0058 => self.bg = v,
            0x00E0 => {
                // Low 5 bits: enable mask; bits 8..12: write-1-to-clear pending
                self.int1_enable = v & 0x1F;
                self.int1_pending &= !((v >> 8) & 0x1F);
            }
            0x00E2 => {
                // INT2: resume bus priority after interrupt service
                self.int2_held = false;
            }
            0x0400..=0x05FE => self.clut[((off - 0x0400) >> 1) as usize] = v,
            // GPU registers
            0x2100..=0x211E => {
                if let Some(irq) = self.gpu.write_reg16(off - 0x2100, v, false) {
                    self.raise_tom_irq(irq);
                }
            }
            0x2200..=0x229E => {
                if (off & 2) == 0 {
                    self.blitter_hi_latch = v;
                } else {
                    let val = ((self.blitter_hi_latch as u32) << 16) | (v as u32);
                    if self.blitter.write_reg32((off - 0x2200) & !3, val) {
                        let mut b = self.blitter;
                        let prev = self.watch_tag;
                        self.watch_tag = 3;
                        b.execute(self);
                        self.watch_tag = prev;
                        self.blitter = b;
                    }
                }
            }
            // GPU local SRAM
            0x3000..=0x3FFE | 0xB000..=0xBFFE => {
                let i = (off & 0x0FFF) as usize;
                let b = v.to_be_bytes();
                self.gpu_ram[i] = b[0];
                self.gpu_ram[i + 1] = b[1];
            }
            _ => {}
        }
    }

    fn read_jerry_word(&mut self, off: u32) -> u16 {
        match off {
            0x0020 => self.jerry.int_pending & 0x3F,
            0x4000 => self.jerry.read_joystick(),
            0x4002 => self.jerry.read_joybuts(),
            0x4800..=0x4FFE => {
                self.jerry.eeprom.clock_bit(0);
                0
            }
            0x5000..=0x57FE => {
                self.jerry.eeprom.reset_cs();
                0
            }
            // DSP registers
            0xA100..=0xA122 => {
                let v = self.dsp.read_reg32(off - 0xA100, true);
                if (off & 2) == 0 { (v >> 16) as u16 } else { v as u16 }
            }
            // DSP local SRAM (8 KB)
            0xB000..=0xCFFE => {
                let i = (off - 0xB000) as usize;
                u16::from_be_bytes([self.dsp_ram[i], self.dsp_ram[i + 1]])
            }
            0xD000..=0xDFFE => {
                let w = wave_rom()[((off - 0xD000) >> 2) as usize];
                if (off & 2) == 0 { (w >> 16) as u16 } else { w as u16 }
            }
            _ => 0,
        }
    }

    fn write_jerry_word(&mut self, off: u32, v: u16) {
        match off {
            0x0000 => { self.jerry.jpit1 = v; }
            0x0002 => { self.jerry.jpit2 = v; }
            0x0004 => { self.jerry.jpit3 = v; }
            0x0006 => { self.jerry.jpit4 = v; }
            0x0020 => {
                self.jerry.int_enable = v & 0x3F;
                self.jerry.int_pending &= !((v >> 8) & 0x3F);
            }
            0x4000 => self.jerry.joy_write = v,
            0x4800..=0x4FFE => self.jerry.eeprom.clock_bit(v),
            0x5000..=0x57FE => self.jerry.eeprom.reset_cs(),
            0xA100..=0xA122 => {
                if let Some(irq) = self.dsp.write_reg16(off - 0xA100, v, true) {
                    self.raise_tom_irq(irq);
                }
            }
            0xA148 | 0xA14A => self.jerry.ltxd = v as i16,
            0xA14C | 0xA14E => self.jerry.rtxd = v as i16,
            0xA150 | 0xA152 => self.jerry.sclk = (v & 0xFF) as u32,
            0xA154 | 0xA156 => self.jerry.smode = (v & 0x3F) as u32,
            0xB000..=0xCFFE => {
                let i = (off - 0xB000) as usize;
                let b = v.to_be_bytes();
                self.dsp_ram[i] = b[0];
                self.dsp_ram[i + 1] = b[1];
            }
            _ => {}
        }
    }

    pub fn read_phrase(&self, addr: u32) -> u64 {
        let a = (addr & 0x00FF_FFF8) as usize;
        let mut b = [0u8; 8];
        match a {
            0x000000..=0x1FFFF8 => {
                if self.romhi() {
                    b.copy_from_slice(&self.dram[a..a + 8]);
                } else {
                    for i in 0..8 { b[i] = self.read_boot_byte(a + i); }
                }
            }
            0x800000..=0xDFFFF8 => {
                if self.romhi() {
                    let o = a - 0x800000;
                    for i in 0..8 { b[i] = self.read_cart_byte(o + i); }
                } else {
                    let o = a & (DRAM_SIZE - 8);
                    b.copy_from_slice(&self.dram[o..o + 8]);
                }
            }
            0xE00000..=0xE3FFF8 => {
                let o = a - 0xE00000;
                for i in 0..8 { b[i] = self.read_boot_byte(o + i); }
            }
            0xF03000..=0xF03FF8 | 0xF0B000..=0xF0BFF8 => {
                let o = a & 0x0FFF;
                b.copy_from_slice(&self.gpu_ram[o..o + 8]);
            }
            _ => {}
        }
        u64::from_be_bytes(b)
    }

    pub fn write_phrase_dram(&mut self, addr: u32, val: u64) {
        let a = (addr & 0x00FF_FFF8) as usize;
        let b = val.to_be_bytes();
        if a <= DRAM_SIZE - 8 && self.romhi() {
            self.dram[a..a + 8].copy_from_slice(&b);
        } else if (0xF03000..=0xF03FF8).contains(&a) || (0xF0B000..=0xF0BFF8).contains(&a) {
            let o = a & 0x0FFF;
            self.gpu_ram[o..o + 8].copy_from_slice(&b);
        }
    }

    pub fn read8(&mut self, addr: u32) -> u8 {
        M68kBus::read_byte(self, addr)
    }

    pub fn read16(&mut self, addr: u32) -> u16 {
        M68kBus::read_word(self, addr)
    }

    pub fn read32(&mut self, addr: u32) -> u32 {
        let a = addr & 0x00FF_FFFC;
        match a {
            0xF02100..=0xF0211C => self.gpu.read_reg32(a - 0xF02100, false),
            0xF02200..=0xF0229C => self.blitter.read_reg32(a - 0xF02200),
            0xF1A100..=0xF1A120 => self.dsp.read_reg32(a - 0xF1A100, true),
            0xF1D000..=0xF1DFFC => wave_rom()[((a - 0xF1D000) >> 2) as usize],
            _ => {
                let hi = M68kBus::read_word(self, a) as u32;
                let lo = M68kBus::read_word(self, a + 2) as u32;
                (hi << 16) | lo
            }
        }
    }

    pub fn write8(&mut self, addr: u32, v: u8) {
        M68kBus::write_byte(self, addr, v);
    }

    pub fn write16(&mut self, addr: u32, v: u16) {
        M68kBus::write_word(self, addr, v);
    }

    pub fn write32(&mut self, addr: u32, v: u32) {
        let a = addr & 0x00FF_FFFC;
        match a {
            0xF02100..=0xF0211C => {
                if let Some(irq) = self.gpu.write_reg32(a - 0xF02100, v, false) {
                    self.raise_tom_irq(irq);
                }
            }
            0xF02200..=0xF0229C => {
                if self.blitter.write_reg32(a - 0xF02200, v) {
                    let mut b = self.blitter;
                    let prev = self.watch_tag;
                    self.watch_tag = 3;
                    b.execute(self);
                    self.watch_tag = prev;
                    self.blitter = b;
                }
            }
            0xF1A100..=0xF1A120 => {
                if let Some(irq) = self.dsp.write_reg32(a - 0xF1A100, v, true) {
                    self.raise_tom_irq(irq);
                }
            }
            0xF1A148 => self.jerry.ltxd = v as i16,
            0xF1A14C => self.jerry.rtxd = v as i16,
            0xF1A150 => self.jerry.sclk = v & 0xFF,
            0xF1A154 => self.jerry.smode = v & 0x3F,
            _ => {
                M68kBus::write_word(self, a, (v >> 16) as u16);
                M68kBus::write_word(self, a + 2, v as u16);
            }
        }
    }

    pub fn tick_timers(&mut self, risc_cycles: u32) {
        self.blitter.tick(risc_cycles);
        // Tom PIT (0xF00050/0xF00052) -> GPU IRQ 4 + INT_PIT
        if self.pit0 != 0 {
            let period = ((self.pit0 as i64) + 1) * ((self.pit1 as i64) + 1);
            if self.tom_pit_rem <= 0 {
                self.tom_pit_rem = period;
            }
            self.tom_pit_rem -= risc_cycles as i64;
            while self.tom_pit_rem <= 0 {
                self.tom_pit_rem += period;
                self.gpu.raise_irq(4, false);
                self.raise_tom_irq(INT_PIT);
            }
        }
        // Jerry JPIT1/2 + I2S -> DSP IRQs 1..3 + INT_JERRY
        let dsp_irqs = self.jerry.tick(risc_cycles);
        if (dsp_irqs & (1 << 1)) != 0 { self.dsp.raise_irq(1, true); }
        if (dsp_irqs & (1 << 2)) != 0 { self.dsp.raise_irq(2, true); }
        if (dsp_irqs & (1 << 3)) != 0 { self.dsp.raise_irq(3, true); }
        if self.jerry.irq_to_68k() {
            self.raise_tom_irq(INT_JERRY);
        }
    }
}

impl M68kBus for JaguarBus {
    fn read_byte(&mut self, addr: u32) -> u8 {
        let a = addr & 0x00FF_FFFF;
        match a {
            0x000000..=0x1FFFFF => {
                if self.romhi() {
                    self.dram[a as usize]
                } else {
                    self.read_boot_byte(a as usize)
                }
            }
            0x800000..=0xDFFFFF => {
                if self.romhi() {
                    self.read_cart_byte((a - 0x800000) as usize)
                } else {
                    self.dram[(a as usize) & (DRAM_SIZE - 1)]
                }
            }
            0xE00000..=0xE3FFFF => self.read_boot_byte((a - 0xE00000) as usize),
            0xF00000..=0xF0FFFF => {
                let w = self.read_tom_word((a - 0xF00000) & !1);
                if (a & 1) == 0 { (w >> 8) as u8 } else { w as u8 }
            }
            0xF10000..=0xF1FFFF => {
                let w = self.read_jerry_word((a - 0xF10000) & !1);
                if (a & 1) == 0 { (w >> 8) as u8 } else { w as u8 }
            }
            _ => 0xFF,
        }
    }

    fn read_word(&mut self, addr: u32) -> u16 {
        let a = addr & 0x00FF_FFFE;
        match a {
            0x000000..=0x1FFFFE => {
                if self.romhi() {
                    let i = a as usize;
                    u16::from_be_bytes([self.dram[i], self.dram[i + 1]])
                } else {
                    let i = a as usize;
                    u16::from_be_bytes([self.read_boot_byte(i), self.read_boot_byte(i + 1)])
                }
            }
            0x800000..=0xDFFFFE => {
                if self.romhi() {
                    let i = (a - 0x800000) as usize;
                    u16::from_be_bytes([self.read_cart_byte(i), self.read_cart_byte(i + 1)])
                } else {
                    let i = (a as usize) & (DRAM_SIZE - 1);
                    u16::from_be_bytes([self.dram[i], self.dram[i + 1]])
                }
            }
            0xE00000..=0xE3FFFE => {
                let i = (a - 0xE00000) as usize;
                u16::from_be_bytes([self.read_boot_byte(i), self.read_boot_byte(i + 1)])
            }
            0xF00000..=0xF0FFFE => self.read_tom_word(a - 0xF00000),
            0xF10000..=0xF1FFFE => self.read_jerry_word(a - 0xF10000),
            _ => 0xFFFF,
        }
    }

    fn write_byte(&mut self, addr: u32, v: u8) {
        let a = addr & 0x00FF_FFFF;
        match a {
            0x000000..=0x1FFFFF if self.romhi() => {
                self.dram[a as usize] = v;
                if self.watch_on && self.watch_hits < 16 {
    let in_head = (0x0A3B20..0x0A4800).contains(&a)
        || (0x0AA888..0x0AB500).contains(&a)
        || (0x0B8358..0x0B9200).contains(&a)
        || (0x0C5E28..0x0C6800).contains(&a);
    if in_head {
        self.watch_hits += 1;
        let who = match self.watch_tag { 0 => "68K", 1 => "GPU", 2 => "DSP", _ => "BLIT" };
        println!(
            "WATCH #{:02} [{who}] addr={a:06X} val={v:04X} pc68={:06X} gpu_pc={:06X}",
            self.watch_hits, self.watch_68k_pc, self.gpu.pc
        );
    }
}
            }
            0x800000..=0x9FFFFF if !self.romhi() => self.dram[(a - 0x800000) as usize] = v,
            0xF03000..=0xF03FFF | 0xF0B000..=0xF0BFFF => self.gpu_ram[(a & 0x0FFF) as usize] = v,
            0xF14800..=0xF14FFF => self.jerry.eeprom.clock_bit(v as u16),
            0xF15000..=0xF157FF => self.jerry.eeprom.reset_cs(),
            0xF1B000..=0xF1CFFF => self.dsp_ram[(a - 0xF1B000) as usize] = v,
            0xF000E0 => self.int1_pending &= !((v as u16) & 0x1F), // INT1 high byte: clear pending only
            0xF000E1 => self.int1_enable = (v as u16) & 0x1F,      // INT1 low byte: enable mask only
            0xF10020 => self.jerry.int_pending &= !((v as u16) & 0x3F),
            0xF10021 => self.jerry.int_enable = (v as u16) & 0x3F,
            0xF00000..=0xF0FFFF => {
                let off = (a - 0xF00000) & !1;
                let cur = self.read_tom_word(off);
                let next = if (a & 1) == 0 {
                    (cur & 0x00FF) | ((v as u16) << 8)
                } else {
                    (cur & 0xFF00) | (v as u16)
                };
                self.write_tom_word(off, next);
            }
            0xF10000..=0xF1FFFF => {
                let off = (a - 0xF10000) & !1;
                let cur = self.read_jerry_word(off);
                let next = if (a & 1) == 0 {
                    (cur & 0x00FF) | ((v as u16) << 8)
                } else {
                    (cur & 0xFF00) | (v as u16)
                };
                self.write_jerry_word(off, next);
            }
            _ => {}
        }
    }

    fn write_word(&mut self, addr: u32, v: u16) {
        let a = addr & 0x00FF_FFFE;
        match a {
            0x000000..=0x1FFFFE if self.romhi() => {
                let i = a as usize;
                let b = v.to_be_bytes();
                self.dram[i] = b[0];
                self.dram[i + 1] = b[1];
if self.watch_on && self.watch_hits < 16 {
    let in_head = (0x0A3B20..0x0A4800).contains(&a)
        || (0x0AA888..0x0AB500).contains(&a)
        || (0x0B8358..0x0B9200).contains(&a)
        || (0x0C5E28..0x0C6800).contains(&a);
    if in_head {
        self.watch_hits += 1;
        let who = match self.watch_tag { 0 => "68K", 1 => "GPU", 2 => "DSP", _ => "BLIT" };
        println!(
            "WATCH #{:02} [{who}] addr={a:06X} val={v:04X} pc68={:06X} gpu_pc={:06X}",
            self.watch_hits, self.watch_68k_pc, self.gpu.pc
        );
    }
}                
            }
            0x800000..=0x9FFFFE if !self.romhi() => {
                let i = (a - 0x800000) as usize;
                let b = v.to_be_bytes();
                self.dram[i] = b[0];
                self.dram[i + 1] = b[1];
            }
            0xF00000..=0xF0FFFE => self.write_tom_word(a - 0xF00000, v),
            0xF10000..=0xF1FFFE => self.write_jerry_word(a - 0xF10000, v),
            _ => {}
        }
    }

    fn interrupt_ack(&mut self, _level: u8) -> Option<u8> {
        // Tom/Jerry supply user vector 64 (0x000100) rather than 68k autovector
        Some(64)
    }
}
