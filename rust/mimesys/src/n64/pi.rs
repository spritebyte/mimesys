//! Peripheral Interface (PI): Cartridge ROM/SRAM DMA (`0x0460_0000`).

use serde::{Deserialize, Serialize};
use crate::n64::mi::{Mi, MI_INTR_PI};

#[derive(Clone, Serialize, Deserialize)]
pub struct Pi {
    pub dram_addr: u32,
    pub cart_addr: u32,
    pub rd_len: u32,
    pub wr_len: u32,
    pub bsd_dom1_lat: u32,
    pub bsd_dom1_pwd: u32,
    pub bsd_dom1_pgs: u32,
    pub bsd_dom1_rls: u32,
    pub bsd_dom2_lat: u32,
    pub bsd_dom2_pwd: u32,
    pub bsd_dom2_pgs: u32,
    pub bsd_dom2_rls: u32,
    #[serde(skip)]
    pub dma_count: u32,
}

impl Default for Pi {
    fn default() -> Self {
        Self::new()
    }
}

impl Pi {
    pub fn new() -> Self {
        Self {
            dram_addr: 0,
            cart_addr: 0,
            rd_len: 0,
            wr_len: 0,
            bsd_dom1_lat: 0x40,
            bsd_dom1_pwd: 0x12,
            bsd_dom1_pgs: 0x07,
            bsd_dom1_rls: 0x03,
            bsd_dom2_lat: 0x05,
            bsd_dom2_pwd: 0x0C,
            bsd_dom2_pgs: 0x0D,
            bsd_dom2_rls: 0x02,
            dma_count: 0,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::new();
    }

    pub fn read32(&self, off: u32, mi: &Mi) -> u32 {
        match off & 0x3F {
            0x00 => self.dram_addr,
            0x04 => self.cart_addr,
            0x08 => self.rd_len,
            0x0C => self.wr_len,
            0x10 => if (mi.intr & MI_INTR_PI) != 0 { 0x08 } else { 0x00 }, // PI_STATUS
            0x14 => self.bsd_dom1_lat,
            0x18 => self.bsd_dom1_pwd,
            0x1C => self.bsd_dom1_pgs,
            0x20 => self.bsd_dom1_rls,
            0x24 => self.bsd_dom2_lat,
            0x28 => self.bsd_dom2_pwd,
            0x2C => self.bsd_dom2_pgs,
            0x30 => self.bsd_dom2_rls,
            _ => 0,
        }
    }

    pub fn write32(
        &mut self,
        off: u32,
        val: u32,
        rdram: &mut [u8],
        rom: &[u8],
        save: &mut crate::n64::save::N64Save,
        mi: &mut Mi,
    ) {
        match off & 0x3F {
            0x00 => self.dram_addr = val & 0x00FF_FFFE,
            0x04 => self.cart_addr = val & 0xFFFF_FFFE,
            0x08 => {
                // PI_RD_LEN: RDRAM -> Cart (SRAM/FlashRAM)
                self.rd_len = val & 0x00FF_FFFF;
                let len = self.rd_len + 1;
                let dram = self.dram_addr & 0x00FF_FFFE;
                let cart = self.cart_addr & 0xFFFF_FFFE;
                if (0x0800_0000..0x1000_0000).contains(&cart) {
                    let mut tmp = vec![0u8; len as usize];
                    for (i, slot) in tmp.iter_mut().enumerate() {
                        *slot = rdram.get((dram as usize).wrapping_add(i)).copied().unwrap_or(0);
                    }
                    save.dma_write(cart - 0x0800_0000, &tmp);
                }
                let adv = (len + 1) & !1;
                self.dram_addr = self.dram_addr.wrapping_add(adv) & 0x00FF_FFFE;
                self.cart_addr = self.cart_addr.wrapping_add(adv) & 0xFFFF_FFFE;
                self.dma_count += 1;
                mi.raise_intr(MI_INTR_PI);
            }
            0x0C => {
                // PI_WR_LEN: Cart (ROM/SRAM/FlashRAM) -> RDRAM
                self.wr_len = val & 0x00FF_FFFF;
                let len = self.wr_len + 1;
                let dram = self.dram_addr & 0x00FF_FFFE;
                let cart = self.cart_addr & 0xFFFF_FFFE;
                if (0x0800_0000..0x1000_0000).contains(&cart) {
                    let mut tmp = vec![0u8; len as usize];
                    save.dma_read(cart - 0x0800_0000, &mut tmp);
                    for (i, b) in tmp.into_iter().enumerate() {
                        if let Some(slot) = rdram.get_mut((dram as usize).wrapping_add(i)) {
                            *slot = b;
                        }
                    }
                } else if (0x1000_0000..0x1FC0_0000).contains(&cart) {
                    for i in 0..len {
                        let c = cart.wrapping_add(i) - 0x1000_0000;
                        let b = rom.get(c as usize).copied().unwrap_or(0);
                        if let Some(slot) = rdram.get_mut((dram.wrapping_add(i)) as usize) {
                            *slot = b;
                        }
                    }
                }
                let adv = (len + 1) & !1;
                self.dram_addr = self.dram_addr.wrapping_add(adv) & 0x00FF_FFFE;
                self.cart_addr = self.cart_addr.wrapping_add(adv) & 0xFFFF_FFFE;
                self.dma_count += 1;
                mi.raise_intr(MI_INTR_PI);
            }
            0x10 => {
                // PI_STATUS: bit 1 clears PI interrupt
                if (val & 0x02) != 0 {
                    mi.clear_intr(MI_INTR_PI);
                }
            }
            0x14 => self.bsd_dom1_lat = val & 0xFF,
            0x18 => self.bsd_dom1_pwd = val & 0xFF,
            0x1C => self.bsd_dom1_pgs = val & 0x0F,
            0x20 => self.bsd_dom1_rls = val & 0x03,
            0x24 => self.bsd_dom2_lat = val & 0xFF,
            0x28 => self.bsd_dom2_pwd = val & 0xFF,
            0x2C => self.bsd_dom2_pgs = val & 0x0F,
            0x30 => self.bsd_dom2_rls = val & 0x03,
            _ => {}
        }
    }
}
