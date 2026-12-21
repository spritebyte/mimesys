//! N64 physical memory bus (`Vr4300Bus`), 8 MB RDRAM, SP DMEM/IMEM + DMA,
//! MI/VI/AI/PI/RI/SI routing, and IPL3 boot HLE.

use serde::{Deserialize, Serialize};
use crate::common::cpu::vr4300::{cop0, Vr4300, Vr4300Bus};
use crate::n64::save::N64Save;
use crate::n64::ai::Ai;
use crate::n64::mi::Mi;
use crate::n64::rsp::{Rsp, SP_DMEM_SIZE};
use crate::n64::rdp::Rdp;
use crate::n64::pi::Pi;
use crate::n64::pif::{detect_cic, CicChip, Pif};
use crate::n64::vi::Vi;

pub const RDRAM_SIZE: usize = 8 * 1024 * 1024; // 8 MB (Expansion Pak)
pub const SRAM_SIZE: usize = 32 * 1024;

#[derive(Serialize, Deserialize)]
pub struct N64Bus {
    #[serde(skip)]
    pub rom: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub rdram: Vec<u8>,
    pub save: N64Save,
    pub cic: CicChip,

    // Interfaces
    pub mi: Mi,
    pub vi: Vi,
    pub pi: Pi,
    pub pif: Pif,

    pub rsp: Rsp,

    // DPC / AI / RI / RDRAM register stubs
    pub rdp: Rdp,
    pub ai: Ai,
    pub ri_regs: [u32; 8],
    pub rdram_regs: [u32; 10],
}

impl N64Bus {
    pub fn new(rom: Vec<u8>) -> Self {
        let cic = detect_cic(&rom);
        Self {
            rom: rom.clone(),
            rdram: vec![0; RDRAM_SIZE],
            cic,
            mi: Mi::new(),
            vi: Vi::new(),
            pi: Pi::new(),
            pif: Pif::new(),
            rsp: Rsp::new(),
            rdp: Rdp::new(),
            ai: Ai::new(),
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
        self.mi.reset();
        self.vi.reset();
        self.pi.reset();
        self.pif.reset();
        self.rsp.reset();
        self.rdp.reset();
        self.ai.reset();
        self.ri_regs = [0x0E, 0x40, 0x00, 0x14, 0x0006_3634, 0, 0, 0];
        self.rdram_regs = [0; 10];
        self.save.reset_volatile();
        self.cic = detect_cic(&self.rom);
        self.pif.init_boot_ram(self.cic);

        // 1. Copy first 4 KB of ROM (header + IPL3) into SP DMEM
        let hdr_len = self.rom.len().min(SP_DMEM_SIZE);
        self.rsp.dmem[..hdr_len].copy_from_slice(&self.rom[..hdr_len]);

        // 2. Configure PI Domain 1 timing from ROM header bytes 0..4
        if self.rom.len() >= 4 {
            let pi_cfg = be32(&self.rom, 0);
            self.pi.bsd_dom1_lat = pi_cfg & 0xFF;
            self.pi.bsd_dom1_pwd = (pi_cfg >> 8) & 0xFF;
            self.pi.bsd_dom1_pgs = (pi_cfg >> 16) & 0x0F;
            self.pi.bsd_dom1_rls = (pi_cfg >> 20) & 0x03;
        }

                // 1. Real IPL3 stage-2 relocation into low RDRAM (must happen BEFORE writing 0x300..0x31B)
        match self.cic {
            CicChip::Cic6105 => {
                // CIC-6105 copies ROM[0x554..0x888] -> RDRAM[0x004..0x338]
                // (populates RDRAM[0x2E8] = 0xC86E_2000 checked by DK64's heap GC)
                if self.rom.len() >= 0x888 {
                    self.rdram[0x004..0x338].copy_from_slice(&self.rom[0x554..0x888]);
                }
            }
            _ => {
                // CIC-6101/6102/6103/6106 copies ROM[0x4C0..0x764] -> RDRAM[0x000..0x2A4]
                // (populates RDRAM[0x200] = 0xAC29_0000 checked by Diddy Kong Racing)
                if self.rom.len() >= 0x764 {
                    self.rdram[0x000..0x2A4].copy_from_slice(&self.rom[0x4C0..0x764]);
                }
            }
        }

        // 2. OS boot globals at RDRAM 0x300..0x31B
        let tv_type: u32 = match self.rom.get(0x3E).copied().unwrap_or(b'E') {
            b'D' | b'F' | b'I' | b'P' | b'S' | b'U' | b'X' | b'Y' => 0, // PAL
            _ => 1, // NTSC
        };
        let mem_size = self.rdram.len() as u32;
        let cic_seed = self.cic.seed() as u32;

        let mut write_be32 = |off: usize, val: u32| {
            self.rdram[off..off + 4].copy_from_slice(&val.to_be_bytes());
        };
        write_be32(0x300, tv_type);
        write_be32(0x304, 0);
        write_be32(0x308, 0xB000_0000);
        write_be32(0x30C, 0);
        write_be32(0x310, cic_seed);
        write_be32(0x314, 0);
        write_be32(0x318, mem_size);

        // 3. CIC-specific IPL3 leftovers
        match self.cic {
            CicChip::Cic6103 => {
                // CIC-6103 clears DMEM/IMEM to 0xFF and leaves 0x0000_17D7 (6103) at IMEM[0]
                // (checked by Banjo-Kazooie's ucode_load before loading rspboot)
                self.rsp.dmem.fill(0xFF);
                self.rsp.imem.fill(0xFF);
                self.rsp.imem[0..4].copy_from_slice(&0x0000_17D7u32.to_be_bytes());
            }
            CicChip::Cic6105 => {
                write_be32(0x3F0, mem_size);
                write_be32(0x2FE1C0, 0xAD17_0014); // DK64 boot check
                write_be32(0x2FB1F4, 0xAD09_0010); // Banjo-Tooie boot check
            }
            _ => {}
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

    fn read_mmio32(&mut self, paddr: u32) -> u32 {
        match paddr {
            0x03F0_0000..=0x03FF_FFFF => {
                let idx = ((paddr & 0x3F) >> 2) as usize;
                self.rdram_regs.get(idx).copied().unwrap_or(0)
            }
            0x0404_0000..=0x0404_FFFF => self.rsp.read_sp_reg((paddr & 0x1F) >> 2),
            0x0408_0000..=0x0408_FFFF => if (paddr & 4) == 0 { self.rsp.pc } else { 0 },
            0x0410_0000..=0x041F_FFFF => self.rdp.read_dpc_reg((paddr & 0x1F) >> 2),
            0x0430_0000..=0x043F_FFFF => self.mi.read32(paddr),
            0x0440_0000..=0x044F_FFFF => self.vi.read32(paddr),
            0x0450_0000..=0x045F_FFFF => self.ai.read32(paddr),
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
            0x0404_0000..=0x0404_FFFF => { self.rsp.write_sp_reg((paddr & 0x1F) >> 2, val, &mut self.rdram, &mut self.mi); }
            0x0408_0000..=0x0408_FFFF => {
                if (paddr & 4) == 0 {
                    self.rsp.set_pc(val);
                }
            }
            0x0410_0000..=0x041F_FFFF => {
                self.rdp.write_dpc_reg((paddr & 0x1F) >> 2, val, &mut self.rdram, &self.rsp.dmem, &mut self.mi);
            }
            0x0430_0000..=0x043F_FFFF => self.mi.write32(paddr, val),
            0x0440_0000..=0x044F_FFFF => self.vi.write32(paddr, val, &mut self.mi),
            0x0450_0000..=0x045F_FFFF => self.ai.write32(paddr, val, &mut self.mi),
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

    #[inline]
    pub fn step_rsp(&mut self, steps: u32) {
        self.rsp.step_cycles(steps, &mut self.rdram, &mut self.rdp, &mut self.mi);
    }

    #[inline]
    pub fn step_ai(&mut self, cpu_cycles: u64) {
        self.ai.step(cpu_cycles, &self.rdram, &mut self.mi);
    }
}

impl Vr4300Bus for N64Bus {
    fn read8(&mut self, paddr: u32) -> u8 {
        match paddr {
            0x0000_0000..=0x007F_FFFF => self.rdram[paddr as usize],
            0x0400_0000..=0x0403_FFFF => {
                let o = (paddr & 0x1FFF) as usize;
                if o < 0x1000 { self.rsp.dmem[o] } else { self.rsp.imem[o - 0x1000] }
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
                if o < 0x1000 { be32(&self.rsp.dmem, o) } else { be32(&self.rsp.imem, o - 0x1000) }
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
                if o < 0x1000 { self.rsp.dmem[o] = val; } else { self.rsp.imem[o - 0x1000] = val; }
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
                    put_be32(&mut self.rsp.dmem, o, val);
                } else {
                    put_be32(&mut self.rsp.imem, o - 0x1000, val);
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
