use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub struct Madam {
    pub msysbits: u32,
    pub mctl: u32,
    pub statbits: u32,
    pub pbus_in: [u32; 4],
    pub cel_next_ccb: u32,
    pub cel_status: u32,
    /// VDL DMA registers (0x0540 current, 0x0544 next)
    pub vdl_cur: u32,
    pub vdl_next: u32,
    pub pbus_out_addr: u32,
    pub pbus_in_addr: u32,
    pub pbus_len: u32,
    pub pbus_pending: bool,
    #[serde(skip)]
    pub dma_log: Vec<String>,
}

impl Madam {
    pub fn new() -> Self {
        Self {
            msysbits: 0x0000_0029, // 1 MB DRAM Set0 + 1 MB DRAM Set1 + 1 MB VRAM
            mctl: 0,
            statbits: 0,
            pbus_in: [0; 4],
            cel_next_ccb: 0,
            cel_status: 0,
            vdl_cur: 0,
            vdl_next: 0,
            dma_log: Vec::new(),
            pbus_out_addr: 0,
            pbus_in_addr: 0,
            pbus_len: 0,
            pbus_pending: false,
        }
    }

    pub fn reset(&mut self) {
        self.mctl = 0;
        self.statbits = 0;
        self.cel_next_ccb = 0;
        self.cel_status = 0;
        self.vdl_cur = 0;
        self.vdl_next = 0;
        self.pbus_out_addr = 0;
        self.pbus_in_addr = 0;
        self.pbus_len = 0;
        self.pbus_pending = false;
    }

    /// Take a pending PBUS DMA request `(in_addr, len)` for the bus to execute.
    pub fn take_pbus_dma(&mut self) -> Option<(u32, u32)> {
        if self.pbus_pending {
            self.pbus_pending = false;
            let len = self.pbus_len;
            self.pbus_len = 0;
            Some((self.pbus_in_addr, len))
        } else {
            None
        }
    }

    pub fn set_joypads(&mut self, p1: u16, p2: u16) {
        self.pbus_in[0] = ((p1 as u32) << 16) | (p2 as u32);
    }

    /// Returns `(value, handled)` so the trace harness can log unmapped MADAM reads.
    pub fn read32(&self, addr: u32) -> (u32, bool) {
        let val = match addr & 0xFFFF {
            0x0000 => 0x0102_0000, // MADAM revision ID (Green/Anvil)
            0x0004 => self.msysbits,
            0x0008 => self.mctl,
            0x0010 => self.cel_status,
            0x002C => self.statbits,
            0x01C0 => self.pbus_in[0],
            0x01C4 => self.pbus_in[1],
            0x01C8 => self.pbus_in[2],
            0x01CC => self.pbus_in[3],
            0x0570 => self.pbus_out_addr,
            0x0574 => self.pbus_len,
            0x0578 => self.pbus_in_addr,
            0x0580 => self.vdl_cur,
            0x0584 => self.vdl_next,
            _ => return (0, false),
        };
        (val, true)
    }

    /// Returns `true` if the register was handled.
    pub fn write32(&mut self, addr: u32, val: u32) -> bool {
       let off = addr & 0xFFFF;
if (0x0580..=0x05BF).contains(&off) || (0x0100..=0x013F).contains(&off) {
    if self.dma_log.len() < 40 {
        self.dma_log.push(format!("W 0x0330{off:04X} = {val:08X}"));
    }
}
        match addr & 0xFFFF {
            0x0000 => {} // Revision ID is read-only
            0x0004 => self.msysbits = (val & !0x7F) | (self.msysbits & 0x7F),
            0x0008 => self.mctl = val,
            0x000C => {} // SLIP / bus timeout
            0x0020 => {} // ARBORTBITS clear
            0x0100 => self.cel_status = 0, // SPRSTRT (instant complete stub)
            0x0110 => self.cel_next_ccb = val,
            0x0200..=0x027F => {}   // Memory protection FENCE registers
            0x0540 => { 
                self.vdl_cur = val
            },
            0x0544 => {
                self.vdl_next = val
            },
            0x0570 => self.pbus_out_addr = val,
            0x0574 => {
                self.pbus_len = val & 0xFFFF;
                if self.pbus_len > 0 {
                    self.pbus_pending = true;
                }
            }
            0x0578 => self.pbus_in_addr = val,
            0x0580 => self.vdl_cur = val,
            0x0584 => self.vdl_next = val,
            0x0588..=0x05BF => {} // Remaining VDL / XBUS DMA regs
            _ => return false,
        }
        true
    }
}