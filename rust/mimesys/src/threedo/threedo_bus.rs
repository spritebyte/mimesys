use serde::{Deserialize, Serialize};
use crate::common::cpu::arm::arm7tdmi::{ArmBus, ACCESS_SEQ};
use crate::common::disc::Disc;
use crate::threedo::clio::Clio;
use crate::threedo::madam::Madam;
use crate::threedo::xbus::Xbus;

pub const CPU_CLOCK: u64 = 12_500_000;
pub const CYCLES_PER_FRAME: u64 = CPU_CLOCK / 60;

pub const DRAM_SIZE: usize = 2 * 1024 * 1024;  // 2 MB
pub const VRAM_SIZE: usize = 1 * 1024 * 1024;  // 1 MB
pub const BIOS_SIZE: usize = 1 * 1024 * 1024;  // 1 MB
pub const NVRAM_SIZE: usize = 32 * 1024;       // 32 KB

#[derive(Serialize, Deserialize)]
pub struct ThreeDoBus {
    #[serde(skip)]
    pub bios: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub dram: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub vram: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub nvram: Vec<u8>,
    pub nvram_dirty: bool,
    /// BIOS is aliased at 0x0000_0000 on reset until cleared by software.
    pub rom_overlay: bool,
    pub madam: Madam,
    pub clio: Clio,
    pub xbus: Xbus,
    pub cycles: u64,
    last_tick: u64,
    #[serde(skip)]
    pub trace_mmio: bool,
    #[serde(skip)]
    pub unhandled_mmio: std::collections::BTreeSet<(char, u32)>,
    #[serde(with = "serde_bytes")]
    pub slowbus: Vec<u8>,   // 0x0310_0000..=0x0313_FFFF (256 KB)
    pub sport_color: u32,
    pub sport_src: u32,
    #[serde(skip)]
    pub pbus_dma_count: u32,
}

impl ThreeDoBus {
    pub fn new(bios_data: Vec<u8>, disc: Option<Disc>) -> Self {
        let mut bios = vec![0u8; BIOS_SIZE];
        let n = bios_data.len().min(BIOS_SIZE);
        bios[..n].copy_from_slice(&bios_data[..n]);

        Self {
            bios,
            dram: vec![0u8; DRAM_SIZE],
            vram: vec![0u8; VRAM_SIZE],
            nvram: vec![0u8; NVRAM_SIZE],
            nvram_dirty: false,
            rom_overlay: true,
            madam: Madam::new(),
            clio: Clio::new(),
            xbus: Xbus::new(disc),
            cycles: 0,
            last_tick: 0,
            trace_mmio: false,
            unhandled_mmio: Default::default(),
            slowbus: vec![0u8; 0x40000],
            sport_color: 0,
            sport_src: 0,
            pbus_dma_count: 0,
        }
    }

    pub fn reset(&mut self) {
        self.dram.fill(0);
        self.vram.fill(0);
        self.rom_overlay = true;
        self.madam.reset();
        self.clio.reset();
        self.xbus.reset();
        self.cycles = 0;
        self.last_tick = 0;
    }

    /// Re-attach non-serialized assets after loading a save state.
    pub fn keep_static(&mut self, old: &mut Self) {
        self.bios = std::mem::take(&mut old.bios);
        self.xbus.disc = old.xbus.disc.take();
        self.clio.framebuffer = std::mem::take(&mut old.clio.framebuffer);
    }

    pub fn tick(&mut self) {
        let delta = (self.cycles - self.last_tick) as u32;
        self.last_tick = self.cycles;
        if delta > 0 {
            self.clio.step_timers(delta);
        }
    }

    #[inline]
    fn charge(&mut self, access: u8) {
        // ARM60: sequential = 1 cycle, non-sequential = 2 cycles (refined per region later)
        self.cycles += if access & ACCESS_SEQ != 0 { 1 } else { 2 };
    }

    fn read32_raw(&mut self, addr: u32) -> u32 {
        let a = addr & !3;
        match a {
            0x0000_0000..=0x000F_FFFF if self.rom_overlay => be32(&self.bios, a as usize),
            0x0000_0000..=0x001F_FFFF => be32(&self.dram, (a as usize) & (DRAM_SIZE - 1)),
            0x0020_0000..=0x002F_FFFF => be32(&self.vram, (a as usize - 0x0020_0000) & (VRAM_SIZE - 1)),
            0x0030_0000..=0x00FF_FFFF => 0, // Unpopulated RAM/VRAM probe space
            0x0300_0000..=0x030F_FFFF => be32(&self.bios, (a as usize - 0x0300_0000) & (BIOS_SIZE - 1)),
            0x0310_0000..=0x0313_FFFF => be32(&self.slowbus, (a - 0x0310_0000) as usize),
            0x0314_0000..=0x0317_FFFF => {
                let idx = ((a - 0x0314_0000) >> 2) as usize;
                self.nvram.get(idx).copied().unwrap_or(0) as u32
            }
            0x0318_0000..=0x031B_FFFF => 0, // Slowbus 2 / Diag
            0x0320_0000..=0x0320_FFFF => {
                // Latch 2 KB VRAM page (512 pages * 2048 bytes = 1 MB VRAM)
                self.sport_src = (a & 0x07FC) << 9;
                0
            }
            0x0330_0000..=0x033F_FFFF => {
                let (v, ok) = self.madam.read32(a);
                if !ok && self.trace_mmio { self.unhandled_mmio.insert(('R', a)); }
                v
            }
            0x0340_0000..=0x034F_FFFF => {
                let (v, ok) = self.clio.read32(a, &mut self.xbus);
                if !ok && self.trace_mmio { self.unhandled_mmio.insert(('R', a)); }
                v
            }
            _ => {
                if self.trace_mmio { self.unhandled_mmio.insert(('R', a)); }
                0
            }
        }
    }

    fn write32_raw(&mut self, addr: u32, val: u32) {
        let a = addr & !3;
        match a {
            0x0000_0000..=0x001F_FFFF => {
                self.rom_overlay = false;
                put_be32(&mut self.dram, (a as usize) & (DRAM_SIZE - 1), val);
            }
            0x0020_0000..=0x002F_FFFF => {
                put_be32(&mut self.vram, (a as usize - 0x0020_0000) & (VRAM_SIZE - 1), val);
            }
            0x0030_0000..=0x00FF_FFFF => {} // Unpopulated RAM/VRAM probe space
            0x0310_0000..=0x0313_FFFF => put_be32(&mut self.slowbus, (a - 0x0310_0000) as usize, val),
            0x0314_0000..=0x0317_FFFF => {
                let idx = ((a - 0x0314_0000) >> 2) as usize;
                if let Some(slot) = self.nvram.get_mut(idx) {
                    *slot = (val & 0xFF) as u8;
                    self.nvram_dirty = true;
                }
            }
            0x0318_0000..=0x031B_FFFF => {} // Slowbus 2 / Diag
            0x0320_0000..=0x0320_FFFF => self.sport_write(a, val),
            0x0330_0000..=0x033F_FFFF => {
                if !self.madam.write32(a, val) && self.trace_mmio {
                    self.unhandled_mmio.insert(('W', a));
                }
                if let Some((in_addr, len)) = self.madam.take_pbus_dma() {
                    self.run_pbus_dma(in_addr, len);
                }
            }
            0x0340_0000..=0x034F_FFFF => {
                if !self.clio.write32(a, val, &mut self.xbus) && self.trace_mmio {
                    self.unhandled_mmio.insert(('W', a));
                }
            }
            _ => {
                if self.trace_mmio { self.unhandled_mmio.insert(('W', a)); }
            }
        }
    }

    fn sport_write(&mut self, addr: u32, val: u32) {
       // Bits 14..13 select SVF/SPORT command:
        //   0 = Copy 2 KB page from sport_src -> page (val = bitmask)
        //   1 = Set color register (sport_color = val)
        //   2 = Flash-write 2 KB page with sport_color (val = bitmask)
        let cmd = (addr >> 13) & 0x3;
        let page = (((addr & 0x07FC) << 9) as usize) & (VRAM_SIZE - 1);
        match cmd {
            1 => self.sport_color = val,
            2 => {
                // Flash-write 2 KB VRAM page with sport_color (val = bitmask)
                for i in (0..2048).step_by(4) {
                    let o = (page + i) & (VRAM_SIZE - 1);
                    let old = be32(&self.vram, o);
                    put_be32(&mut self.vram, o, (old & !val) | (self.sport_color & val));
                }
            }
            0 => {
                // Copy 2 KB VRAM page from sport_src to page (val = bitmask)
                let src = (self.sport_src as usize) & (VRAM_SIZE - 1);
                for i in (0..2048).step_by(4) {
                    let so = (src + i) & (VRAM_SIZE - 1);
                    let doff = (page + i) & (VRAM_SIZE - 1);
                    let s = be32(&self.vram, so);
                    let old = be32(&self.vram, doff);
                    put_be32(&mut self.vram, doff, (old & !val) | (s & val));
                }
            }
            _ => {}
        }
    }

    pub fn read32_peek(&self, addr: u32) -> u32 {
        let a = (addr & !3) as usize;
        if a < DRAM_SIZE && !self.rom_overlay {
            be32(&self.dram, a)
        } else if a < BIOS_SIZE && self.rom_overlay {
            be32(&self.bios, a)
        } else if (0x0020_0000..0x0030_0000).contains(&a) {
            be32(&self.vram, (a - 0x0020_0000) & (VRAM_SIZE - 1))
        } else if (0x0300_0000..0x0310_0000).contains(&a) {
            be32(&self.bios, a - 0x0300_0000)
        } else {
            0
        }
    }

    fn run_pbus_dma(&mut self, in_addr: u32, len: u32) {
        self.pbus_dma_count += 1;
        let base = (in_addr as usize) & (DRAM_SIZE - 1);
        let count = (len as usize).min(DRAM_SIZE - base);
        self.dram[base..base + count].fill(0);
        let pads = self.madam.pbus_in[0].to_be_bytes();
        let n = count.min(4);
        self.dram[base..base + n].copy_from_slice(&pads[..n]);
    }
}

impl ArmBus for ThreeDoBus {
    fn read8(&mut self, addr: u32, access: u8) -> u8 {
        self.charge(access);
        match addr {
            0x0000_0000..=0x000F_FFFF if self.rom_overlay => self.bios[addr as usize],
            0x0000_0000..=0x001F_FFFF => self.dram[(addr as usize) & (DRAM_SIZE - 1)],
            0x0020_0000..=0x002F_FFFF => self.vram[(addr as usize - 0x0020_0000) & (VRAM_SIZE - 1)],
            0x0300_0000..=0x030F_FFFF => self.bios[(addr as usize - 0x0300_0000) & (BIOS_SIZE - 1)],
            _ => {
                let shift = (3 - (addr & 3)) * 8;
                ((self.read32_raw(addr) >> shift) & 0xFF) as u8
            }
        }
    }

    fn read16(&mut self, addr: u32, access: u8) -> u16 {
        self.charge(access);
        let shift = if addr & 2 == 0 { 16 } else { 0 };
        ((self.read32_raw(addr) >> shift) & 0xFFFF) as u16
    }

    fn read32(&mut self, addr: u32, access: u8) -> u32 {
        self.charge(access);
        self.read32_raw(addr)
    }

    fn write8(&mut self, addr: u32, val: u8, access: u8) {
        self.charge(access);
        match addr {
            0x0000_0000..=0x001F_FFFF => {
                self.rom_overlay = false;
                self.dram[(addr as usize) & (DRAM_SIZE - 1)] = val;
            }
            0x0020_0000..=0x002F_FFFF => {
                self.vram[(addr as usize - 0x0020_0000) & (VRAM_SIZE - 1)] = val;
            }
            _ => {
                let shift = (3 - (addr & 3)) * 8;
                let mask = !(0xFFu32 << shift);
                let old = self.read32_raw(addr);
                self.write32_raw(addr, (old & mask) | ((val as u32) << shift));
            }
        }
    }

    fn write16(&mut self, addr: u32, val: u16, access: u8) {
        self.charge(access);
        let shift = if addr & 2 == 0 { 16 } else { 0 };
        let mask = !(0xFFFFu32 << shift);
        let old = self.read32_raw(addr);
        self.write32_raw(addr, (old & mask) | ((val as u32) << shift));
    }

    fn write32(&mut self, addr: u32, val: u32, access: u8) {
        self.charge(access);
        self.write32_raw(addr, val);
    }

    fn idle(&mut self) {
        self.cycles += 1;
    }
}

#[inline]
fn be32(m: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([m[o], m[o + 1], m[o + 2], m[o + 3]])
}

#[inline]
fn put_be32(m: &mut [u8], o: usize, v: u32) {
    m[o..o + 4].copy_from_slice(&v.to_be_bytes());
}