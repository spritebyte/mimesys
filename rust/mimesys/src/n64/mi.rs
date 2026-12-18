//! MIPS Interface (MI): RCP interrupt aggregator and mode/version registers (`0x0430_0000`).

use serde::{Deserialize, Serialize};

pub const MI_INTR_SP: u32 = 1 << 0;
pub const MI_INTR_SI: u32 = 1 << 1;
pub const MI_INTR_AI: u32 = 1 << 2;
pub const MI_INTR_VI: u32 = 1 << 3;
pub const MI_INTR_PI: u32 = 1 << 4;
pub const MI_INTR_DP: u32 = 1 << 5;

#[derive(Clone, Serialize, Deserialize)]
pub struct Mi {
    pub mode: u32,
    pub intr: u32,
    pub mask: u32,
}

impl Default for Mi {
    fn default() -> Self {
        Self::new()
    }
}

impl Mi {
    pub fn new() -> Self {
        Self { mode: 0, intr: 0, mask: 0 }
    }

    pub fn reset(&mut self) {
        self.mode = 0;
        self.intr = 0;
        self.mask = 0;
    }

    #[inline]
    pub fn raise_intr(&mut self, bit: u32) {
        self.intr |= bit & 0x3F;
    }

    #[inline]
    pub fn clear_intr(&mut self, bit: u32) {
        self.intr &= !(bit & 0x3F);
    }

    #[inline]
    pub fn irq_pending(&self) -> bool {
        (self.intr & self.mask) != 0
    }

    pub fn read32(&self, off: u32) -> u32 {
        match off & 0x0F {
            0x00 => self.mode & 0x3FF,
            0x04 => 0x0202_0102, // MI_VERSION (RCP 2.0)
            0x08 => self.intr & 0x3F,
            0x0C => self.mask & 0x3F,
            _ => 0,
        }
    }

    pub fn write32(&mut self, off: u32, val: u32) {
        match off & 0x0F {
            0x00 => {
                // MI_INIT_MODE
                self.mode = (self.mode & !0x7F) | (val & 0x7F);
                if (val & (1 << 7)) != 0 { self.mode &= !(1 << 7); }
                if (val & (1 << 8)) != 0 { self.mode |= 1 << 7; }
                if (val & (1 << 9)) != 0 { self.mode &= !(1 << 8); }
                if (val & (1 << 10)) != 0 { self.mode |= 1 << 8; }
                if (val & (1 << 11)) != 0 { self.clear_intr(MI_INTR_DP); }
                if (val & (1 << 12)) != 0 { self.mode &= !(1 << 9); }
                if (val & (1 << 13)) != 0 { self.mode |= 1 << 9; }
            }
            0x0C => {
                // MI_INTR_MASK: even bits clear, odd bits set
                for i in 0..6u32 {
                    if (val & (1 << (i * 2))) != 0 {
                        self.mask &= !(1 << i);
                    }
                    if (val & (1 << (i * 2 + 1))) != 0 {
                        self.mask |= 1 << i;
                    }
                }
            }
            _ => {}
        }
    }
}
