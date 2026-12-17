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
    #[serde(skip)]
    pub cel_log: std::collections::BTreeSet<(u32, u32, u32, u32)>,
    pub pbus_delay: u32,
    pub pbus_pending_job: Option<(u32, u32)>,
    pub xbus_dma_delay: u32,
    #[serde(skip)]
    pub xbus_dma_count: u32,
    pub dspp_accum: u32,
    pub dspp_frame_accum: u32,
}

struct BitReader<'a> {
    bus: &'a ThreeDoBus,
    addr: u32,
    bit_pos: u8,
}

impl<'a> BitReader<'a> {
    fn new(bus: &'a ThreeDoBus, addr: u32) -> Self {
        Self { bus, addr, bit_pos: 0 }
    }

    fn read_bits(&mut self, n: u8) -> u32 {
        let mut out = 0u32;
        for _ in 0..n {
            let b = self.bus.cel_read8(self.addr);
            let bit = (b >> (7 - self.bit_pos)) & 1;
            out = (out << 1) | (bit as u32);
            self.bit_pos += 1;
            if self.bit_pos == 8 {
                self.bit_pos = 0;
                self.addr = self.addr.wrapping_add(1);
            }
        }
        out
    }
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
            cel_log: Default::default(),
            pbus_delay: 0,
            pbus_pending_job: None,
            xbus_dma_delay: 0,
            xbus_dma_count: 0,
            dspp_accum: 0,
            dspp_frame_accum: 0,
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
        self.pbus_delay = 0;
        self.pbus_pending_job = None;
        self.xbus_dma_delay = 0;
        self.xbus_dma_count = 0;
        self.dspp_accum = 0;
        self.dspp_frame_accum = 0;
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
        if self.pbus_delay > 0 {
            self.pbus_delay = self.pbus_delay.saturating_sub(delta);
            if self.pbus_delay == 0 {
                if let Some((in_addr, len)) = self.pbus_pending_job.take() {
                    self.run_pbus_dma(in_addr, len);
                }
            }
        }
        self.step_xbus_dma(delta);
        self.step_dspp_dma(delta);
    }

    #[inline]
    fn charge(&mut self, access: u8) {
        // ARM60: sequential = 1 cycle, non-sequential = 2 cycles (refined per region later)
        self.cycles += if access & ACCESS_SEQ != 0 { 1 } else { 2 };
    }

    fn read32_raw(&mut self, addr: u32) -> u32 {
        let a = addr & !3;
        let mut val = 0;

        match a {
            0x0000_0000..=0x000F_FFFF if self.rom_overlay => { val = be32(&self.bios, a as usize); },
            0x0000_0000..=0x001F_FFFF => {
                val = be32(&self.dram, (a as usize) & (DRAM_SIZE - 1));
            }
            0x0020_0000..=0x002F_FFFF => { val = be32(&self.vram, (a as usize - 0x0020_0000) & (VRAM_SIZE - 1)) },
            0x0030_0000..=0x00FF_FFFF => { val = 0 }, // Unpopulated RAM/VRAM probe space
            0x0300_0000..=0x030F_FFFF => { val = be32(&self.bios, (a as usize - 0x0300_0000) & (BIOS_SIZE - 1)) },
            0x0310_0000..=0x0313_FFFF => { val = be32(&self.slowbus, (a - 0x0310_0000) as usize); },
            0x0314_0000..=0x0317_FFFF => {
                let idx = ((a - 0x0314_0000) >> 2) as usize;
                val = self.nvram.get(idx).copied().unwrap_or(0) as u32;
            }
            0x0318_0000..=0x031B_FFFF => { val = 0; }, // Slowbus 2 / Diag
            0x0320_0000..=0x0320_FFFF => {
                self.sport_src = (a & 0x07FC) << 9;
                val = 0;
            }
            0x0330_0000..=0x033F_FFFF => {
                let (v, ok) = self.madam.read32(a);
                if !ok && self.trace_mmio { self.unhandled_mmio.insert(('R', a)); }
                val = v;
            }
            0x0340_0000..=0x034F_FFFF => {
                let (v, ok) = self.clio.read32(a, &mut self.xbus);
                if !ok && self.trace_mmio { self.unhandled_mmio.insert(('R', a)); }
                val = v;
            }
            _ => {
                if self.trace_mmio { self.unhandled_mmio.insert(('R', a)); }
                val = 0;
            }
        }
        
        val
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
                if let Some(job) = self.madam.take_pbus_dma() {
                    self.pbus_pending_job = Some(job);
                    self.pbus_delay = 1000; // ~1 scanline at 12.5 MHz
                }
                if self.madam.take_cel_kick() {
                    self.run_cel_engine();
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
        let in_base = (in_addr as usize) & (DRAM_SIZE - 1);
        let count = ((len as usize) + 4).min(DRAM_SIZE - in_base);

        self.dram[in_base..in_base + count].fill(0);
        if count > 4 {
            let pads = self.madam.pbus_in[0].to_be_bytes();
            let n = (count - 4).min(2); // Player 1 16-bit joypad packet at offset +4
            self.dram[in_base + 4..in_base + 4 + n].copy_from_slice(&pads[..n]);
        }

        self.madam.pbus_in_addr = in_addr.wrapping_add(count as u32);
        self.clio.raise_irq1(0);
    }

    fn cel_read8(&self, addr: u32) -> u8 {
        if addr < DRAM_SIZE as u32 && !self.rom_overlay {
            self.dram[addr as usize]
        } else if addr < BIOS_SIZE as u32 && self.rom_overlay {
            self.bios[addr as usize]
        } else if (0x0020_0000..0x0030_0000).contains(&addr) {
            self.vram[(addr as usize - 0x0020_0000) & (VRAM_SIZE - 1)]
        } else if (0x0300_0000..0x0310_0000).contains(&addr) {
            self.bios[(addr as usize - 0x0300_0000) & (BIOS_SIZE - 1)]
        } else {
            0
        }
    }

    fn cel_read16(&self, addr: u32) -> u16 {
        u16::from_be_bytes([self.cel_read8(addr), self.cel_read8(addr.wrapping_add(1))])
    }

    fn cel_read32(&self, addr: u32) -> u32 {
        self.read32_peek(addr)
    }

    fn run_cel_engine(&mut self) {
        let fb_base = self.madam.regctl3;
        if !(0x0020_0000..0x0030_0000).contains(&fb_base) {
            return;
        }
        let fb_off = (fb_base - 0x0020_0000) as usize;
        let row_bytes = (((self.madam.regctl0 & 0xFF) << 4) * 4) as usize;
        if row_bytes == 0 {
            return;
        }
        let clip_xmax = (self.madam.regctl1 & 0x3FF) as i32;
        let clip_ymax = ((self.madam.regctl1 >> 16) & 0x3FF) as i32;

        // Persistent Cel Engine state across chained CCBs
        let mut xpos: i64 = 0;
        let mut ypos: i64 = 0;
        let mut hdx: i64 = 1 << 20;
        let mut hdy: i64 = 0;
        let mut vdx: i64 = 0;
        let mut vdy: i64 = 1 << 16;
        let mut hddx: i64 = 0;
        let mut hddy: i64 = 0;
        let mut pixc: u32 = 0x1F00_1F00;
        let mut plut = [0u16; 32];

        let mut cur_ccb = self.madam.cel_next_ccb;
        let mut count = 0usize;

        while cur_ccb != 0 && count < 4096 {
            count += 1;
            let flags = self.cel_read32(cur_ccb);
            let next_raw = self.cel_read32(cur_ccb.wrapping_add(4));
            let src_raw = self.cel_read32(cur_ccb.wrapping_add(8));
            let plut_raw = self.cel_read32(cur_ccb.wrapping_add(12));

            let last = (flags & (1 << 30)) != 0;
            let skip = (flags & (1 << 31)) != 0;
            let npabs = (flags & (1 << 29)) != 0;
            let spabs = (flags & (1 << 28)) != 0;
            let ppabs = (flags & (1 << 27)) != 0;

            let next_ccb = if npabs { next_raw } else { cur_ccb.wrapping_add(8).wrapping_add(next_raw) };
            let src_ptr = if spabs { src_raw } else { cur_ccb.wrapping_add(12).wrapping_add(src_raw) };
            let plut_ptr = if ppabs { plut_raw } else { cur_ccb.wrapping_add(16).wrapping_add(plut_raw) };

            // Fixed CCB struct offsets (+0x10..+0x38)
            if (flags & (1 << 21)) != 0 {
                xpos = (self.cel_read32(cur_ccb.wrapping_add(0x10)) as i32) as i64;
                ypos = (self.cel_read32(cur_ccb.wrapping_add(0x14)) as i32) as i64;
            }
            if (flags & (1 << 26)) != 0 {
                hdx = (self.cel_read32(cur_ccb.wrapping_add(0x18)) as i32) as i64;
                hdy = (self.cel_read32(cur_ccb.wrapping_add(0x1C)) as i32) as i64;
                vdx = (self.cel_read32(cur_ccb.wrapping_add(0x20)) as i32) as i64;
                vdy = (self.cel_read32(cur_ccb.wrapping_add(0x24)) as i32) as i64;
            }
            if (flags & (1 << 25)) != 0 {
                hddx = (self.cel_read32(cur_ccb.wrapping_add(0x28)) as i32) as i64;
                hddy = (self.cel_read32(cur_ccb.wrapping_add(0x2C)) as i32) as i64;
            }
            if (flags & (1 << 24)) != 0 {
                pixc = self.cel_read32(cur_ccb.wrapping_add(0x30));
            }
            if (flags & (1 << 23)) != 0 && plut_ptr != 0 {
                for i in 0..32 {
                    plut[i] = self.cel_read16(plut_ptr.wrapping_add((i as u32) * 2));
                }
            }

            if !skip && src_ptr != 0 {
                let packed = (flags & (1 << 9)) != 0;
                let use_av = (flags & (1 << 10)) != 0;
                let pxor = (flags & (1 << 11)) != 0;
                let noblk = (flags & (1 << 4)) != 0;
                let pluta = flags & 0xF;
                let (pre0, pre1, data_ptr) = if (flags & (1 << 22)) != 0 {
                    (
                        self.cel_read32(cur_ccb.wrapping_add(0x34)),
                        self.cel_read32(cur_ccb.wrapping_add(0x38)),
                        src_ptr,
                    )
                } else if packed {
                    (self.cel_read32(src_ptr), 0, src_ptr.wrapping_add(4))
                } else {
                    (self.cel_read32(src_ptr), self.cel_read32(src_ptr.wrapping_add(4)), src_ptr.wrapping_add(8))
                };
                if self.trace_mmio && flags == 0x7FE7_C420 {
                    static DUMPED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                    if !DUMPED.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        println!("--- SSF2T CCB @ {cur_ccb:08X} (src={src_ptr:08X}) ---");
                        for off in (0..0x40u32).step_by(4) {
                            println!("  +{off:02X}: {:08X}", self.cel_read32(cur_ccb.wrapping_add(off)));
                        }
                        println!("  src[0..4]: {:08X} {:08X} {:08X} {:08X}",
                            self.cel_read32(src_ptr),
                            self.cel_read32(src_ptr.wrapping_add(4)),
                            self.cel_read32(src_ptr.wrapping_add(8)),
                            self.cel_read32(src_ptr.wrapping_add(12)),
                        );
                    }
                }
                if self.trace_mmio {
                    self.cel_log.insert((flags, pixc, pre0, pre1));
                }

                let bpp: u8 = match pre0 & 0x7 {
                    0 | 1 => 1,
                    2 => 2,
                    3 => 4,
                    4 => 6,
                    5 => 8,
                    6 => 16,
                    _ => 0,
                };
                if bpp > 0 {
                    let mut raw_hist = [0u32; 64];

                    let uncoded = (pre0 & (1 << 4)) != 0;
                    let rep8 = (pre0 & (1 << 3)) != 0;
                    let bgnd = ((flags & (1 << 5)) != 0) || ((pre0 & (1 << 30)) != 0);
                    let skipx = ((pre0 >> 24) & 0xF) as usize;
                    let vcnt = (((pre0 >> 6) & 0x3FF) as usize) + 1;
                    let pover = (flags >> 7) & 0x3;
                    let lrform = !packed && bpp == 16 && (pre1 & (1 << 11)) != 0;

                    let mut decode_texel = |raw: u32| -> Option<(u16, u8, u8)> {
                        if uncoded {
                            if !bgnd && raw == 0 {
                                return None;
                            }
                            if bpp == 16 {
                                let rgb = (raw & 0x7FFF) as u16;
                                let pmode = match pover {
                                    2 => 0,
                                    3 => 1,
                                    _ => ((raw >> 15) & 1) as u8,
                                };
                                Some((rgb, pmode, 0))
                            } else {
                                let r3 = (raw >> 5) & 0x7;
                                let g3 = (raw >> 2) & 0x7;
                                let b2 = raw & 0x3;
                                let (r, g, b) = if rep8 {
                                    ((r3 << 2) | (r3 >> 1), (g3 << 2) | (g3 >> 1), (b2 << 3) | (b2 << 1) | (b2 >> 1))
                                } else {
                                    (r3 << 2, g3 << 2, b2 << 3)
                                };
                                let pmode = match pover {
                                    2 => 0,
                                    3 => 1,
                                    _ => 0,
                                };
                                Some((((r << 10) | (g << 5) | b) as u16, pmode, 0))
                            }
                        } else {
                            let idx = match bpp {
                                1 => (((pluta & 0xF) << 1) | (raw & 1)) as usize,
                                2 => (((pluta & 0xE) << 1) | (raw & 3)) as usize,
                                4 => (((pluta & 0x8) << 1) | (raw & 0xF)) as usize,
                                _ => (raw & 0x1F) as usize,
                            };
                            let entry = plut[idx];
                            let dec_pmode = if bpp == 6 {
                                ((raw >> 5) & 1) as u8
                            } else {
                                ((entry >> 15) & 1) as u8
                            };
                            if !bgnd && (entry & 0x7FFF) == 0 && dec_pmode == 0 {
                                return None;
                            }
                            let pmode = match pover {
                                2 => 0,
                                3 => 1,
                                _ => dec_pmode,
                            };
                            let amv = if bpp == 8 { ((raw >> 5) & 0x7) as u8 } else { 0 };
                            Some((entry & 0x7FFF, pmode, amv))
                        }
                    };

                    let unpacked_width = ((pre1 & 0x7FF) as usize) + 1;
                    let unpacked_woff = if bpp < 8 {
                        (pre1 >> 24) & 0xFF
                    } else {
                        (pre1 >> 16) & 0x3FF
                    };
                    let unpacked_stride = (unpacked_woff + 2) * 4;
                    let total_rows = if lrform { vcnt * 2 } else { vcnt };
                    let mut line_ptr = data_ptr;

                    for ty in 0..total_rows {
                        let mut row_pixels: Vec<Option<(u16, u8, u8)>> = Vec::with_capacity(unpacked_width.min(512));
                        if lrform {
                            // Even row = upper 16 bits of each 32-bit word; odd row = lower 16 bits
                            let odd = (ty & 1) as u32;
                            for tx in 0..unpacked_width {
                                let paddr = line_ptr.wrapping_add((tx as u32) * 4 + odd * 2);
                                row_pixels.push(decode_texel(self.cel_read16(paddr) as u32));
                            }
                            if odd == 1 {
                                line_ptr = line_ptr.wrapping_add(unpacked_stride);
                            }
                        } else if !packed {
                            let mut br = BitReader::new(self, line_ptr);
                            for _ in 0..skipx {
                                br.read_bits(bpp);
                            }
                            for _ in 0..unpacked_width {
                                row_pixels.push(decode_texel(br.read_bits(bpp)));
                            }
                            line_ptr = line_ptr.wrapping_add(unpacked_stride);
                        } else {
                            let (word_off, bits_start) = if bpp < 8 {
                                (self.cel_read8(line_ptr) as u32 + 2, line_ptr.wrapping_add(1))
                            } else {
                                (((self.cel_read16(line_ptr) as u32) & 0x3FF) + 2, line_ptr.wrapping_add(2))
                            };
                            let next_line = line_ptr.wrapping_add(word_off * 4);
                            let mut br = BitReader::new(self, bits_start);
                            let mut skipped = 0usize;
                            while br.addr < next_line {
                                let pkt = br.read_bits(2);
                                if pkt == 0 {
                                    break;
                                }
                                let cnt = (br.read_bits(6) as usize) + 1;
                                match pkt {
                                    1 => {
                                        for _ in 0..cnt {
                                            let px = decode_texel(br.read_bits(bpp));
                                            if skipped < skipx { skipped += 1; } else { row_pixels.push(px); }
                                        }
                                    }
                                    2 => {
                                        for _ in 0..cnt {
                                            if skipped < skipx { skipped += 1; } else { row_pixels.push(None); }
                                        }
                                    }
                                    3 => {
                                        let px = decode_texel(br.read_bits(bpp));
                                        for _ in 0..cnt {
                                            if skipped < skipx { skipped += 1; } else { row_pixels.push(px); }
                                        }
                                    }
                                    _ => break,
                                }
                            }
                            line_ptr = next_line;
                        }

                        let ty_i = ty as i64;
                        let rx = xpos + ty_i * vdx;
                        let ry = ypos + ty_i * vdy;
                        let cur_hdx = hdx + ty_i * hddx; // 12.20
                        let cur_hdy = hdy + ty_i * hddy;
                        let next_rx = xpos + (ty_i + 1) * vdx;
                        let next_ry = ypos + (ty_i + 1) * vdy;
                        let next_hdx = hdx + (ty_i + 1) * hddx;
                        let next_hdy = hdy + (ty_i + 1) * hddy;

                        for (tx, texel) in row_pixels.into_iter().enumerate() {
                            let Some((rgb, pmode, amv)) = texel else { continue };
                            let tx_i = tx as i64;
                            let x00 = rx + ((tx_i * cur_hdx) >> 4);
                            let y00 = ry + ((tx_i * cur_hdy) >> 4);
                            let x10 = rx + (((tx_i + 1) * cur_hdx) >> 4);
                            let y10 = ry + (((tx_i + 1) * cur_hdy) >> 4);
                            let x01 = next_rx + ((tx_i * next_hdx) >> 4);
                            let y01 = next_ry + ((tx_i * next_hdy) >> 4);
                            let x11 = next_rx + (((tx_i + 1) * next_hdx) >> 4);
                            let y11 = next_ry + (((tx_i + 1) * next_hdy) >> 4);

                            let x_min_fp = x00.min(x10).min(x01).min(x11);
                            let x_max_fp = x00.max(x10).max(x01).max(x11);
                            let y_min_fp = y00.min(y10).min(y01).min(y11);
                            let y_max_fp = y00.max(y10).max(y01).max(y11);

                            let raw_min_x = ((x_min_fp + 0x7FFF) >> 16) as i32;
                            let raw_max_x = ((x_max_fp - 0x8001) >> 16) as i32;
                            let raw_min_y = ((y_min_fp + 0x7FFF) >> 16) as i32;
                            let raw_max_y = ((y_max_fp - 0x8001) >> 16) as i32;

                            // Reject degenerate or offscreen texels before clamping
                            if raw_min_x > raw_max_x
                                || raw_min_y > raw_max_y
                                || raw_max_x < 0
                                || raw_min_x > clip_xmax
                                || raw_max_y < 0
                                || raw_min_y > clip_ymax
                            {
                                continue;
                            }
                            let min_x = raw_min_x.max(0);
                            let max_x = raw_max_x.min(clip_xmax);
                            let min_y = raw_min_y.max(0);
                            let max_y = raw_max_y.min(clip_ymax);
                            let cfg = if pmode == 1 { (pixc >> 16) as u16 } else { pixc as u16 };
                            let prim_fb = (cfg & 0x8000) != 0;
                            let ms = (cfg >> 13) & 0x3;
                            let ccb_mf = (((cfg >> 10) & 0x7) + 1) as i32;
                            let ccb_df = match (cfg >> 8) & 0x3 {
                                0 => 16,
                                1 => 2,
                                2 => 4,
                                _ => 8,
                            };
                            let sec_src = (cfg >> 6) & 0x3;
                            let av_bits = ((cfg >> 1) & 0x1F) as i32;
                            let div2 = (cfg & 1) != 0;

                            let sdv = if use_av {
                                match (av_bits >> 3) & 0x3 {
                                    1 => 2,
                                    2 => 4,
                                    _ => 1,
                                }
                            } else {
                                1
                            };
                            let wrap = use_av && (av_bits & 0x04) != 0;
                            let sign_ext = use_av && (av_bits & 0x02) != 0;
                            let sub = use_av && (av_bits & 0x01) != 0;

                            let cel_c = [
                                ((rgb >> 10) & 0x1F) as i32,
                                ((rgb >> 5) & 0x1F) as i32,
                                (rgb & 0x1F) as i32,
                            ];

                            for sy in min_y..=max_y {
                                for sx in min_x..=max_x {
                                    let voff = fb_off
                                        + ((sy as usize) >> 1) * row_bytes
                                        + (sx as usize) * 4
                                        + ((sy as usize) & 1) * 2;
                                    if voff + 2 <= self.vram.len() {
                                        let mut out_px = if !pxor && (cfg == 0x1F00 || (cfg == 0x1F40 && !use_av)) {
                                            rgb
                                        } else {
                                            let dst = u16::from_be_bytes([self.vram[voff], self.vram[voff + 1]]);
                                            let dst_c = [
                                                ((dst >> 10) & 0x1F) as i32,
                                                ((dst >> 5) & 0x1F) as i32,
                                                (dst & 0x1F) as i32,
                                            ];
                                            let prim_c = if prim_fb { dst_c } else { cel_c };
                                            let mut res = [0u16; 3];
                                            for i in 0..3 {
                                                let (mf, df) = match ms {
                                                    1 => ((amv as i32) + 1, ccb_df),
                                                    2 => (
                                                        ((cel_c[i] >> 2) & 0x7) + 1,
                                                        match cel_c[i] & 0x3 {
                                                            0 => 16,
                                                            1 => 2,
                                                            2 => 4,
                                                            _ => 8,
                                                        },
                                                    ),
                                                    3 => (((cel_c[i] >> 2) & 0x7) + 1, ccb_df),
                                                    _ => (ccb_mf, ccb_df),
                                                };
                                                let p = (prim_c[i] * mf) / df;
                                                let mut s = match sec_src {
                                                    1 => if use_av { 0 } else { av_bits },
                                                    2 => dst_c[i],
                                                    3 => cel_c[i],
                                                    _ => 0,
                                                };
                                                if sign_ext && s >= 16 {
                                                    s -= 32;
                                                }
                                                s /= sdv;
                                                let mut v = if pxor {
                                                    p ^ s
                                                } else if sub {
                                                    p - s
                                                } else {
                                                    p + s
                                                };
                                                if div2 {
                                                    v >>= 1;
                                                }
                                                res[i] = if wrap {
                                                    (v & 31) as u16
                                                } else {
                                                    v.clamp(0, 31) as u16
                                                };
                                            }
                                            (res[0] << 10) | (res[1] << 5) | res[2]
                                        };
                                        if !noblk && out_px == 0 {
                                            out_px = 0x0400;
                                        }
                                        self.vram[voff..voff + 2].copy_from_slice(&out_px.to_be_bytes());
                                    }
                                }
                            }
                        }
                    }
                }
            }

            if last || next_ccb == 0 {
                break;
            }
            cur_ccb = next_ccb;
        }
    }

    fn step_xbus_dma(&mut self, delta: u32) {
        const DMA_EXP_EN: u32 = 1 << 20;
        if (self.clio.dma_enable & DMA_EXP_EN) == 0 || self.xbus.data_fifo.is_empty() {
            self.xbus_dma_delay = 0;
            return;
        }
        if self.xbus_dma_delay == 0 {
            self.xbus_dma_delay = 2000; // ~2 scanlines before completing
            return;
        }
        self.xbus_dma_delay = self.xbus_dma_delay.saturating_sub(delta);
        if self.xbus_dma_delay > 0 {
            return;
        }

        let target_len = (self.madam.xbus_dma_len.wrapping_add(4)) as usize;
        let to_copy = target_len.min(self.xbus.data_fifo.len());
        let mut addr = self.madam.xbus_dma_addr;

        for _ in 0..to_copy {
            let b = self.xbus.data_fifo.pop_front().unwrap();

            if addr < DRAM_SIZE as u32 {
                self.dram[addr as usize] = b;
            } else if (0x0020_0000..0x0030_0000).contains(&addr) {
                self.vram[(addr as usize - 0x0020_0000) & (VRAM_SIZE - 1)] = b;
            }
            addr = addr.wrapping_add(1);
        }

        self.madam.xbus_dma_addr = addr;
        self.xbus_dma_count += 1;

        if to_copy >= target_len {
            if self.madam.xbus_dma_next_addr != 0 && (self.madam.xbus_dma_next_len as i32) >= 0 {
                self.madam.xbus_dma_addr = self.madam.xbus_dma_next_addr;
                self.madam.xbus_dma_len = self.madam.xbus_dma_next_len;
                self.madam.xbus_dma_next_addr = 0;
                self.madam.xbus_dma_next_len = 0xFFFF_FFFC;
            } else {
                self.madam.xbus_dma_len = 0xFFFF_FFFC;
                self.clio.dma_enable &= !DMA_EXP_EN;
                self.clio.irq0_bits |= crate::threedo::clio::IRQ0_EXPDMA;
            }
        } else {
            self.madam.xbus_dma_len = self.madam.xbus_dma_len.wrapping_sub(to_copy as u32);
        }
        self.xbus.complete_read_status();
        if self.xbus.take_irq() {
            self.clio.irq0_bits |= crate::threedo::clio::IRQ0_EXP;
        }
    }

    fn step_dspp_dma(&mut self, delta: u32) {
        // Advance enabled DSPP DMA channels by 4 bytes every ~567 CPU cycles (44.1 kHz 16-bit mono)
        const WORD_CYCLES: u32 = 567;
        const FRAME_CYCLES: u32 = 283;
        self.dspp_frame_accum += delta;
        while self.dspp_frame_accum >= FRAME_CYCLES {
            self.dspp_frame_accum -= FRAME_CYCLES;
            self.clio.dspp_frame_count = self.clio.dspp_frame_count.wrapping_add(1);
        }

        self.dspp_accum += delta;
        while self.dspp_accum >= WORD_CYCLES {
            self.dspp_accum -= WORD_CYCLES;
            for ch in 0..17 {
                let en_bit = if ch < 13 { 1u32 << ch } else { 1u32 << (16 + (ch - 13)) };
                if (self.clio.dma_enable & en_bit) == 0 {
                    continue;
                }
                let d = &mut self.madam.dspp_dma[ch];
                if d.cur_addr == 0 || (d.cur_len as i32) < 0 {
                    continue;
                }
                // Skip Audio Folio's parked 32-byte silence/sink ring buffers
                let is_dummy_loop = d.next_addr != 0
                    && d.next_len <= 0x20
                    && d.cur_len <= 0x20
                    && d.cur_addr >= d.next_addr
                    && d.cur_addr <= d.next_addr.wrapping_add(0x24);
                if is_dummy_loop {
                    continue;
                }
                d.cur_addr = d.cur_addr.wrapping_add(4);
                d.cur_len = d.cur_len.wrapping_sub(4);
                if (d.cur_len as i32) < 0 {
                    if d.next_addr != 0 && (d.next_len as i32) >= 0 {
                        d.cur_addr = d.next_addr;
                        d.cur_len = d.next_len;
                    } else {
                        d.cur_len = 0xFFFF_FFFC;
                        self.clio.dma_enable &= !en_bit;
                    }
                    if ch < 13 {
                        self.clio.irq0_bits |= 1u32 << (16 + ch);
                    } else {
                        self.clio.irq1_bits |= 1u32 << (ch - 13);
                    }
                }
            }
        }
    }

    pub fn read8_peek(&self, addr: u32) -> u8 {
        ((self.read32_peek(addr & !3) >> (24 - (addr & 3) * 8)) & 0xFF) as u8
    }
}

impl ArmBus for ThreeDoBus {
    fn read8(&mut self, addr: u32, access: u8) -> u8 {
        self.charge(access);
        match addr {
            0x0000_0000..=0x000F_FFFF if self.rom_overlay => self.bios[addr as usize],
            0x0000_0000..=0x001F_FFFF => {
                let v = self.dram[(addr as usize) & (DRAM_SIZE - 1)];
                v
            }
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