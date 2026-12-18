//! N64 physical memory bus (`Vr4300Bus`), 8 MB RDRAM, SP DMEM/IMEM + DMA,
//! MI/VI/AI/PI/RI/SI routing, and IPL3 boot HLE.

use serde::{Deserialize, Serialize};
use crate::common::cpu::vr4300::{cop0, Vr4300, Vr4300Bus};
use crate::n64::save::N64Save;
use crate::n64::mi::{Mi, MI_INTR_AI, MI_INTR_SP};
use crate::n64::pi::Pi;
use crate::n64::pif::{detect_cic, CicChip, Pif};
use crate::n64::vi::Vi;

pub const RDRAM_SIZE: usize = 8 * 1024 * 1024; // 8 MB (Expansion Pak)
pub const SP_DMEM_SIZE: usize = 0x1000;
pub const SP_IMEM_SIZE: usize = 0x1000;
pub const SRAM_SIZE: usize = 32 * 1024;

#[derive(Serialize, Deserialize)]
pub struct N64Bus {
    #[serde(skip)]
    pub rom: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub rdram: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub sp_dmem: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub sp_imem: Vec<u8>,
    pub save: N64Save,
    pub cic: CicChip,

    // Interfaces
    pub mi: Mi,
    pub vi: Vi,
    pub pi: Pi,
    pub pif: Pif,

    // SP (RSP) DMA & status registers (Stage 4 plugs in real LLE RSP)
    pub sp_mem_addr: u32,
    pub sp_dram_addr: u32,
    pub sp_status: u32,
    pub sp_semaphore: u32,
    pub sp_pc: u32,

    // DPC / AI / RI / RDRAM register stubs
    pub dpc_regs: [u32; 8],
    pub ai_regs: [u32; 6],
    pub ri_regs: [u32; 8],
    pub rdram_regs: [u32; 10],
}

impl N64Bus {
    pub fn new(rom: Vec<u8>) -> Self {
        let cic = detect_cic(&rom);
        Self {
            rom: rom.clone(),
            rdram: vec![0; RDRAM_SIZE],
            sp_dmem: vec![0; SP_DMEM_SIZE],
            sp_imem: vec![0; SP_IMEM_SIZE],
            cic,
            mi: Mi::new(),
            vi: Vi::new(),
            pi: Pi::new(),
            pif: Pif::new(),
            sp_mem_addr: 0,
            sp_dram_addr: 0,
            sp_status: 1, // Halted
            sp_semaphore: 0,
            sp_pc: 0,
            dpc_regs: [0; 8],
            ai_regs: [0; 6],
            ri_regs: [0; 8],
            rdram_regs: [0; 10],
            save: N64Save::for_rom(&rom),
        }
    }

    pub fn keep_static(&mut self, old: &mut Self) {
        self.rom = std::mem::take(&mut old.rom);
        self.vi.framebuffer = std::mem::take(&mut old.vi.framebuffer);
    }

    /// Reset hardware and simulate PIF + IPL3 boot directly to the ROM's entry point.
    pub fn boot_hle(&mut self, cpu: &mut Vr4300) {
        self.rdram.fill(0);
        self.sp_dmem.fill(0);
        self.sp_imem.fill(0);
        self.mi.reset();
        self.vi.reset();
        self.pi.reset();
        self.pif.reset();
        self.sp_mem_addr = 0;
        self.sp_dram_addr = 0;
        self.sp_status = 1; // Halted
        self.sp_semaphore = 0;
        self.sp_pc = 0;
        self.dpc_regs = [0; 8];
        self.ai_regs = [0; 6];
        self.ri_regs = [0x0E, 0x40, 0x00, 0x14, 0x0006_3634, 0, 0, 0];
        self.rdram_regs = [0; 10];
        self.save.reset_volatile();
        self.cic = detect_cic(&self.rom);
        self.pif.init_boot_ram(self.cic);

        // 1. Copy first 4 KB of ROM (header + IPL3) into SP DMEM
        let hdr_len = self.rom.len().min(SP_DMEM_SIZE);
        self.sp_dmem[..hdr_len].copy_from_slice(&self.rom[..hdr_len]);

        // 2. Configure PI Domain 1 timing from ROM header bytes 0..4
        if self.rom.len() >= 4 {
            let pi_cfg = be32(&self.rom, 0);
            self.pi.bsd_dom1_lat = pi_cfg & 0xFF;
            self.pi.bsd_dom1_pwd = (pi_cfg >> 8) & 0xFF;
            self.pi.bsd_dom1_pgs = (pi_cfg >> 16) & 0x0F;
            self.pi.bsd_dom1_rls = (pi_cfg >> 20) & 0x03;
        }

        // 3. Resolve entry point (adjusting for CIC 6103 / 6106) and load first 1 MB of ROM
        let raw_entry = if self.rom.len() >= 12 { be32(&self.rom, 8) } else { 0x8000_0400 };
        let entry = raw_entry.wrapping_sub(self.cic.entry_offset());
        let dst_paddr = (entry & 0x1FFF_FFFF) as usize;
        if self.rom.len() > 0x1000 && dst_paddr < RDRAM_SIZE {
            let copy_len = (self.rom.len() - 0x1000).min(0x0010_0000).min(RDRAM_SIZE - dst_paddr);
            self.rdram[dst_paddr..dst_paddr + copy_len]
                .copy_from_slice(&self.rom[0x1000..0x1000 + copy_len]);
        }

        // 4. Write standard libultra osBoot globals in low RDRAM
        put_be32(&mut self.rdram, 0x0300, 1);                // osTvType = NTSC
        put_be32(&mut self.rdram, 0x0304, 0);                // osRomType = Cartridge
        put_be32(&mut self.rdram, 0x0308, 0xB000_0000);      // osRomBase
        put_be32(&mut self.rdram, 0x030C, 0);                // osResetType = Cold
        put_be32(&mut self.rdram, 0x0310, self.cic.seed() as u32);
        put_be32(&mut self.rdram, 0x0314, 0);                // osVersion
        let mem_off = if self.cic == CicChip::Cic6105 { 0x03F0 } else { 0x0318 };
        put_be32(&mut self.rdram, mem_off, RDRAM_SIZE as u32);

        // 5. Initialize VR4300 post-IPL3 register state
        cpu.reset();
        cpu.cop0.write(cop0::STATUS, 0x3400_0000); // CU1 | CU0 | FR, BEV=0
        cpu.cop0.write(cop0::CONFIG, 0x0006_E463);
        cpu.cop0.write(cop0::COUNT, 0x5000);
        cpu.cop0.write(cop0::COMPARE, 0);
        cpu.gpr[11] = 0xFFFF_FFFF_A400_0040; // $t3
        cpu.gpr[20] = 1;                     // $s4 = TV type (NTSC)
        cpu.gpr[22] = self.cic.seed() as u64; // $s6 = CIC seed
        cpu.gpr[29] = 0xFFFF_FFFF_A400_1FF0; // $sp
        cpu.gpr[31] = 0xFFFF_FFFF_A400_1550; // $ra
        cpu.set_pc(entry as i32 as i64 as u64);
    }

    fn sp_dma(&mut self, len_reg: u32, to_sp: bool) {
        let length = ((len_reg & 0xFFF) | 7) + 1;
        let count = ((len_reg >> 12) & 0xFF) + 1;
        let skip = (len_reg >> 20) & 0xFF8;

        let is_imem = (self.sp_mem_addr & 0x1000) != 0;
        let mut mem_off = (self.sp_mem_addr & 0x0FF8) as usize;
        let mut dram_off = (self.sp_dram_addr & 0x00FF_FFF8) as usize;
        let sp_buf = if is_imem { &mut self.sp_imem } else { &mut self.sp_dmem };

        for r in 0..count {
            for _ in 0..length {
                let mo = mem_off & 0xFFF;
                if to_sp {
                    sp_buf[mo] = self.rdram.get(dram_off).copied().unwrap_or(0);
                } else if let Some(slot) = self.rdram.get_mut(dram_off) {
                    *slot = sp_buf[mo];
                }
                mem_off = (mem_off + 1) & 0xFFF;
                dram_off = (dram_off + 1) & 0x00FF_FFFF;
            }
            if r + 1 < count {
                dram_off = (dram_off + skip as usize) & 0x00FF_FFFF;
            }
        }
        self.sp_mem_addr = (if is_imem { 0x1000 } else { 0 }) | (mem_off as u32 & 0xFFF);
        self.sp_dram_addr = dram_off as u32 & 0x00FF_FFFF;
    }

    fn read_sp32(&mut self, off: u32) -> u32 {
        match off & 0x1F {
            0x00 => self.sp_mem_addr,
            0x04 => self.sp_dram_addr,
            0x08 | 0x0C => 0x0000_0FF8,
            0x10 => self.sp_status,
            0x14 | 0x18 => 0, // SP_DMA_FULL / SP_DMA_BUSY
            0x1C => {
                let v = self.sp_semaphore;
                self.sp_semaphore = 1;
                v
            }
            _ => 0,
        }
    }

    fn write_sp32(&mut self, off: u32, val: u32) {
        match off & 0x1F {
            0x00 => self.sp_mem_addr = val & 0x1FF8,
            0x04 => self.sp_dram_addr = val & 0x00FF_FFF8,
            0x08 => self.sp_dma(val, true),  // RDRAM -> SP
            0x0C => self.sp_dma(val, false), // SP -> RDRAM
            0x10 => {
                // SP_STATUS paired clear/set bits
                if (val & (1 << 0)) != 0 {
                    // Stage 4: replace with real LLE RSP execution
                    self.sp_status &= !0x01;
                }
                if (val & (1 << 1)) != 0 { self.sp_status |= 0x01; }
                if (val & (1 << 2)) != 0 { self.sp_status &= !0x02; }
                if (val & (1 << 3)) != 0 { self.mi.clear_intr(MI_INTR_SP); }
                if (val & (1 << 4)) != 0 { self.mi.raise_intr(MI_INTR_SP); }
                let pairs = [
                    (5, 6, 0x0020u32),   // SSTEP
                    (7, 8, 0x0040),      // INTR_BREAK
                    (9, 10, 0x0080),     // SIG0
                    (11, 12, 0x0100),    // SIG1
                    (13, 14, 0x0200),    // SIG2
                    (15, 16, 0x0400),    // SIG3
                    (17, 18, 0x0800),    // SIG4
                    (19, 20, 0x1000),    // SIG5
                    (21, 22, 0x2000),    // SIG6
                    (23, 24, 0x4000),    // SIG7
                ];
                for (clr, set, mask) in pairs {
                    if (val & (1 << clr)) != 0 { self.sp_status &= !mask; }
                    if (val & (1 << set)) != 0 { self.sp_status |= mask; }
                }
                // Stage 2 placeholder: if unhalted without an RSP core, break immediately so games don't spin forever
                if (self.sp_status & 0x01) == 0 {
                    self.sp_status |= 0x03; // HALT | BROKE
                    if (self.sp_status & 0x40) != 0 {
                        self.mi.raise_intr(MI_INTR_SP);
                    }
                }
            }
            0x1C => self.sp_semaphore = 0,
            _ => {}
        }
    }

    fn read_mmio32(&mut self, paddr: u32) -> u32 {
        match paddr {
            0x03F0_0000..=0x03FF_FFFF => {
                let idx = ((paddr & 0x3F) >> 2) as usize;
                self.rdram_regs.get(idx).copied().unwrap_or(0)
            }
            0x0404_0000..=0x0404_FFFF => self.read_sp32(paddr),
            0x0408_0000..=0x0408_FFFF => if (paddr & 4) == 0 { self.sp_pc } else { 0 },
            0x0410_0000..=0x041F_FFFF => {
                let idx = ((paddr & 0x1F) >> 2) as usize;
                self.dpc_regs.get(idx).copied().unwrap_or(0)
            }
            0x0430_0000..=0x043F_FFFF => self.mi.read32(paddr),
            0x0440_0000..=0x044F_FFFF => self.vi.read32(paddr),
            0x0450_0000..=0x045F_FFFF => {
                let idx = ((paddr & 0x1F) >> 2) as usize;
                match idx {
                    1 => 0, // AI_LEN remaining (Stage 6)
                    3 => 0, // AI_STATUS (idle)
                    _ => self.ai_regs.get(idx).copied().unwrap_or(0),
                }
            }
            0x0460_0000..=0x046F_FFFF => self.pi.read32(paddr, &self.mi),
            0x0470_0000..=0x047F_FFFF => {
                let idx = ((paddr & 0x1F) >> 2) as usize;
                self.ri_regs.get(idx).copied().unwrap_or(0)
            }
            0x0480_0000..=0x048F_FFFF => self.pif.read_si32(paddr, &self.mi),
            _ => 0,
        }
    }

    fn write_mmio32(&mut self, paddr: u32, val: u32) {
        match paddr {
            0x03F0_0000..=0x03FF_FFFF => {
                let idx = ((paddr & 0x3F) >> 2) as usize;
                if let Some(r) = self.rdram_regs.get_mut(idx) {
                    *r = val;
                }
            }
            0x0404_0000..=0x0404_FFFF => self.write_sp32(paddr, val),
            0x0408_0000..=0x0408_FFFF => {
                if (paddr & 4) == 0 {
                    self.sp_pc = val & 0xFFC;
                }
            }
            0x0410_0000..=0x041F_FFFF => {
                let idx = ((paddr & 0x1F) >> 2) as usize;
                if let Some(r) = self.dpc_regs.get_mut(idx) {
                    *r = val;
                }
            }
            0x0430_0000..=0x043F_FFFF => self.mi.write32(paddr, val),
            0x0440_0000..=0x044F_FFFF => self.vi.write32(paddr, val, &mut self.mi),
            0x0450_0000..=0x045F_FFFF => {
                let idx = ((paddr & 0x1F) >> 2) as usize;
                if idx == 3 {
                    self.mi.clear_intr(MI_INTR_AI);
                } else if let Some(r) = self.ai_regs.get_mut(idx) {
                    *r = val;
                }
            }
            0x0460_0000..=0x046F_FFFF => {
                self.pi.write32(
                    paddr,
                    val,
                    &mut self.rdram,
                    &self.rom,
                    &mut self.save,
                    &mut self.mi,
                );
            }
            0x0470_0000..=0x047F_FFFF => {
                let idx = ((paddr & 0x1F) >> 2) as usize;
                if let Some(r) = self.ri_regs.get_mut(idx) {
                    *r = val;
                }
            }
            0x0480_0000..=0x048F_FFFF => {
                self.pif.write_si32(paddr, val, &mut self.rdram, &mut self.save, &mut self.mi);
            }
            _ => {}
        }
    }
}

impl Vr4300Bus for N64Bus {
    fn read8(&mut self, paddr: u32) -> u8 {
        match paddr {
            0x0000_0000..=0x007F_FFFF => self.rdram[paddr as usize],
            0x0400_0000..=0x0403_FFFF => {
                let o = (paddr & 0x1FFF) as usize;
                if o < 0x1000 { self.sp_dmem[o] } else { self.sp_imem[o - 0x1000] }
            }
            0x0800_0000..=0x0FFF_FFFF => self.save.read_cart8(paddr - 0x0800_0000),
            0x1000_0000..=0x1FBF_FFFF => {
                self.rom.get((paddr - 0x1000_0000) as usize).copied().unwrap_or(0)
            }
            0x1FC0_07C0..=0x1FC0_07FF => self.pif.ram[(paddr - 0x1FC0_07C0) as usize],
            _ => {
                let shift = (3 - (paddr & 3)) * 8;
                ((self.read_mmio32(paddr & !3) >> shift) & 0xFF) as u8
            }
        }
    }

    fn read16(&mut self, paddr: u32) -> u16 {
        let hi = self.read8(paddr) as u16;
        let lo = self.read8(paddr.wrapping_add(1)) as u16;
        (hi << 8) | lo
    }

    fn read32(&mut self, paddr: u32) -> u32 {
        let a = paddr & !3;
        match a {
            0x0000_0000..=0x007F_FFFF => be32(&self.rdram, a as usize),
            0x0400_0000..=0x0403_FFFF => {
                let o = (a & 0x1FFF) as usize;
                if o < 0x1000 { be32(&self.sp_dmem, o) } else { be32(&self.sp_imem, o - 0x1000) }
            }
            0x0800_0000..=0x0FFF_FFFF => self.save.read_cart32(a - 0x0800_0000),
            0x1000_0000..=0x1FBF_FFFF => {
                let o = (a - 0x1000_0000) as usize;
                if o + 4 <= self.rom.len() { be32(&self.rom, o) } else { 0 }
            }
            0x1FC0_07C0..=0x1FC0_07FF => be32(&self.pif.ram, (a - 0x1FC0_07C0) as usize),
            _ => self.read_mmio32(a),
        }
    }

    fn read64(&mut self, paddr: u32) -> u64 {
        let hi = self.read32(paddr) as u64;
        let lo = self.read32(paddr.wrapping_add(4)) as u64;
        (hi << 32) | lo
    }

    fn write8(&mut self, paddr: u32, val: u8) {
        match paddr {
            0x0000_0000..=0x007F_FFFF => self.rdram[paddr as usize] = val,
            0x0400_0000..=0x0403_FFFF => {
                let o = (paddr & 0x1FFF) as usize;
                if o < 0x1000 { self.sp_dmem[o] = val; } else { self.sp_imem[o - 0x1000] = val; }
            }
            0x0800_0000..=0x0FFF_FFFF => {
                self.save.write_cart8(paddr - 0x0800_0000, val);
            }
            0x1FC0_07C0..=0x1FC0_07FF => {
                let idx = (paddr - 0x1FC0_07C0) as usize;
                self.pif.ram[idx] = val;
                if idx == 63 {
                    self.pif.process_commands(&mut self.save);
                }
            }
            _ => {
                let a = paddr & !3;
                let shift = (3 - (paddr & 3)) * 8;
                let old = self.read_mmio32(a);
                let next = (old & !(0xFF << shift)) | ((val as u32) << shift);
                self.write_mmio32(a, next);
            }
        }
    }

    fn write16(&mut self, paddr: u32, val: u16) {
        let b = val.to_be_bytes();
        self.write8(paddr, b[0]);
        self.write8(paddr.wrapping_add(1), b[1]);
    }

    fn write32(&mut self, paddr: u32, val: u32) {
        let a = paddr & !3;
        match a {
            0x0000_0000..=0x007F_FFFF => put_be32(&mut self.rdram, a as usize, val),
            0x0400_0000..=0x0403_FFFF => {
                let o = (a & 0x1FFF) as usize;
                if o < 0x1000 {
                    put_be32(&mut self.sp_dmem, o, val);
                } else {
                    put_be32(&mut self.sp_imem, o - 0x1000, val);
                }
            }
            0x0800_0000..=0x0FFF_FFFF => {
                self.save.write_cart32(a - 0x0800_0000, val);
            }
            0x1FC0_07C0..=0x1FC0_07FF => {
                let idx = (a - 0x1FC0_07C0) as usize;
                put_be32(&mut self.pif.ram, idx, val);
                if idx == 60 {
                    self.pif.process_commands(&mut self.save);
                }
            }
            _ => self.write_mmio32(a, val),
        }
    }

    fn write64(&mut self, paddr: u32, val: u64) {
        self.write32(paddr, (val >> 32) as u32);
        self.write32(paddr.wrapping_add(4), val as u32);
    }

    fn irq_lines(&self) -> u8 {
        if self.mi.irq_pending() { 1 } else { 0 }
    }
}

#[inline]
pub fn be32(m: &[u8], o: usize) -> u32 {
    u32::from_be_bytes([m[o], m[o + 1], m[o + 2], m[o + 3]])
}

#[inline]
pub fn put_be32(m: &mut [u8], o: usize, v: u32) {
    m[o..o + 4].copy_from_slice(&v.to_be_bytes());
}
