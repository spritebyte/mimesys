use serde::{Deserialize, Serialize};

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
static MAT_ACTIVE: AtomicBool = AtomicBool::new(false);
static MAT_LOG_CNT: AtomicU32 = AtomicU32::new(0);

// 3DO standard joypad bitmask (active-high, OR with JOYPAD_ID)
pub const JOYPAD_ID: u16    = 0x8000;
pub const JOYPAD_DOWN: u16  = 1 << 12;
pub const JOYPAD_UP: u16    = 1 << 11;
pub const JOYPAD_RIGHT: u16 = 1 << 10;
pub const JOYPAD_LEFT: u16  = 1 << 9;
pub const JOYPAD_A: u16     = 1 << 8;
pub const JOYPAD_B: u16     = 1 << 7;
pub const JOYPAD_C: u16     = 1 << 6;
pub const JOYPAD_P: u16     = 1 << 5; // Play/Pause
pub const JOYPAD_X: u16     = 1 << 4; // Stop (opens Storage Manager)
pub const JOYPAD_R: u16     = 1 << 3;
pub const JOYPAD_L: u16     = 1 << 2;


#[derive(Clone, Copy, Serialize, Deserialize)]
pub struct DmaChannel {
    pub cur_addr: u32,
    pub cur_len: u32,
    pub next_addr: u32,
    pub next_len: u32,
}

impl DmaChannel {
    pub const fn stopped() -> Self {
        Self {
            cur_addr: 0,
            cur_len: 0xFFFF_FFFC,
            next_addr: 0,
            next_len: 0xFFFF_FFFC,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Madam {
    pub msysbits: u32,
    pub mctl: u32,
    pub statbits: u32,
    pub pbus_in: [u32; 4],
    pub sprcntl: u32,
    pub regctl0: u32,
    pub regctl1: u32,
    pub regctl2: u32,
    pub regctl3: u32,
    pub cel_next_ccb: u32,
    pub cel_status: u32,
    pub cel_pending: bool,
    /// VDL DMA registers (0x0540 current, 0x0544 next)
    pub vdl_cur: u32,
    pub vdl_next: u32,
    pub pbus_out_addr: u32,
    pub pbus_in_addr: u32,
    pub pbus_len: u32,
    pub pbus_pending: bool,
    pub xbus_dma_addr: u32,
    pub xbus_dma_len: u32,
    pub xbus_dma_next_addr: u32,
    pub xbus_dma_next_len: u32,
    pub dspp_dma: [DmaChannel; 17],
    pub mat_regs: Vec<u32>,
    pub mat_pending: [u32; 4],
}

impl Madam {
    pub fn new() -> Self {
        Self {
            msysbits: 0x0000_0029, // 1 MB DRAM Set0 + 1 MB DRAM Set1 + 1 MB VRAM
            mctl: 0,
            statbits: 0,
            pbus_in: [0x8000_0000, 0, 0, 0],
            cel_next_ccb: 0,
            cel_status: 0,
            vdl_cur: 0,
            vdl_next: 0,
            pbus_out_addr: 0,
            pbus_in_addr: 0,
            pbus_len: 0,
            pbus_pending: false,
            sprcntl: 0,
            regctl0: 0, regctl1: 0, regctl2: 0, regctl3: 0,
            cel_pending: false,
            xbus_dma_addr: 0,
            xbus_dma_len: 0,
            xbus_dma_next_addr: 0,
            xbus_dma_next_len: 0,
            dspp_dma: [DmaChannel::stopped(); 17],
            mat_regs: vec![0; 128],
            mat_pending: [0; 4],
        }
    }

    pub fn reset(&mut self) {
        self.pbus_in = [0x8000_0000, 0, 0, 0];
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
        self.sprcntl = 0;
        self.regctl0 = 0;
        self.regctl1 = 0;
        self.regctl2 = 0;
        self.regctl3 = 0;
        self.cel_pending = false;
        self.xbus_dma_addr = 0;
        self.xbus_dma_len = 0;
        self.xbus_dma_next_addr = 0;
        self.xbus_dma_next_len = 0;
        self.dspp_dma = [DmaChannel::stopped(); 17];
        self.mat_regs.fill(0);
        self.mat_pending = [0; 4];
    }

    pub fn take_cel_kick(&mut self) -> bool {
        std::mem::take(&mut self.cel_pending)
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

    pub fn set_joypads(&mut self, p1_buttons: u16, p2_buttons: Option<u16>) {
        let p1 = JOYPAD_ID | (p1_buttons & 0x1FFC);
        let p2 = p2_buttons.map_or(0, |b| JOYPAD_ID | (b & 0x1FFC));
        self.pbus_in[0] = ((p1 as u32) << 16) | (p2 as u32);
    }

    /// Returns `(value, handled)` so the trace harness can log unmapped MADAM reads.
    pub fn read32(&self, addr: u32) -> (u32, bool) {
        let val = match addr & 0xFFFF {
            0x0000 => 0x0102_0000, // MADAM revision ID (Green/Anvil)
            0x0004 => self.msysbits,
            0x0008 => self.mctl,
            0x0010 => self.cel_status,
            0x0028 | 0x002C => self.statbits,
            0x0110 => self.sprcntl,
            0x0130 => self.regctl0,
            0x0134 => self.regctl1,
            0x0138 => self.regctl2,
            0x013C => self.regctl3,
            0x01C0 => self.pbus_in[0],
            0x01C4 => self.pbus_in[1],
            0x01C8 => self.pbus_in[2],
            0x01CC => self.pbus_in[3],
            0x0400..=0x04CF | 0x0500..=0x053F => {
                let off = addr & 0xFFFF;
                let ch = if off < 0x0500 {
                    ((off - 0x0400) >> 4) as usize
                } else {
                    13 + ((off - 0x0500) >> 4) as usize
                };
                let d = &self.dspp_dma[ch];
                match off & 0xF {
                    0x0 => d.cur_addr,
                    0x4 => d.cur_len,
                    0x8 => d.next_addr,
                    _ => d.next_len,
                }
            }
            0x0540 => self.xbus_dma_addr,
            0x0544 => self.xbus_dma_len,
            0x0548 => self.xbus_dma_next_addr,
            0x054C => self.xbus_dma_next_len,
            0x0570 => self.pbus_in_addr,
            0x0574 => self.pbus_len,
            0x0578 => self.pbus_out_addr,
            0x0580 => self.vdl_cur,
            0x0584 => self.vdl_next,
            0x05A4 => self.cel_next_ccb,
            0x0600..=0x07F4 => self.mat_regs[(((addr & 0xFFFF) - 0x0600) as usize) >> 2],
            0x07F8 => 0, // Matrix Engine status (0 = idle/done)
            0x07FC => self.mat_regs[0x7F],
            _ => return (0, false),
        };
        (val, true)
    }

    /// Returns `true` if the register was handled.
    pub fn write32(&mut self, addr: u32, val: u32) -> bool {
       let off = addr & 0xFFFF;

        match addr & 0xFFFF {
            0x0000 => {} // Revision ID is read-only
            0x0004 => self.msysbits = (val & !0x7F) | (self.msysbits & 0x7F),
            0x0008 => self.mctl = val,
            0x000C => {} // SLIP / bus timeout
            0x0020 => {} // ARBORTBITS clear
            0x0100 => {
                self.cel_pending = true;
                self.cel_status = 0; 
            }
            0x0104 => {} // SPRSTOP
            0x0108 => {} // SPRCNTU
            0x010C => {} // SPRPAUS
            0x0110 => self.sprcntl = val,
            0x0130 => self.regctl0 = val,
            0x0134 => self.regctl1 = val,
            0x0138 => self.regctl2 = val,
            0x013C => self.regctl3 = val,
            0x0200..=0x027F => {}   // Memory protection FENCE registers
            0x0400..=0x04CF | 0x0500..=0x053F => {
                let off = addr & 0xFFFF;
                let ch = if off < 0x0500 {
                    ((off - 0x0400) >> 4) as usize
                } else {
                    13 + ((off - 0x0500) >> 4) as usize
                };
                let d = &mut self.dspp_dma[ch];
                match off & 0xF {
                    0x0 => d.cur_addr = val,
                    0x4 => d.cur_len = val,
                    0x8 => d.next_addr = val,
                    _ => d.next_len = val,
                }
            }
            0x0540 => self.xbus_dma_addr = val,
            0x0544 => self.xbus_dma_len = val,
            0x0548 => self.xbus_dma_next_addr = val,
            0x054C => self.xbus_dma_next_len = val,
            0x0570 => self.pbus_in_addr = val,
            0x0574 => {
                self.pbus_len = val & 0xFFFF;
                if self.pbus_len > 0 {
                    self.pbus_pending = true;
                }
            }
            0x0578 => self.pbus_out_addr = val,
            0x0580 => self.vdl_cur = val,
            0x0584 => self.vdl_next = val,
            0x05A4 => self.cel_next_ccb = val,
            0x0588..=0x05BF => {} // Remaining VDL / XBUS DMA regs
            0x0600..=0x07F4 => {
                self.mat_regs[((off - 0x0600) as usize) >> 2] = val;
            }
            0x07F8 => {}
            0x07FC => {
                self.mat_regs[0x7F] = val;
                self.run_matrix_engine(val);
            }
            _ => return false,
        }
        true
    }

    fn run_matrix_engine(&mut self, cmd: u32) {
        // 1-stage pipeline: commit previous operation's result to 0x0660..=0x066C
        self.mat_regs[0x18..0x1C].copy_from_slice(&self.mat_pending);

        let regs = &self.mat_regs;
        let m = |idx: usize| regs[idx] as i32 as i64;
        let b = |idx: usize| regs[0x10 + idx] as i32 as i64; // 0x640..0x64C

        let mut out = [0u32; 4];
        match cmd & 0x3 {
            0 => return, // Flush / NOP: committed pending output above
            1 => {
                // 4x4 matrix * column vector (16.16 fixed-point): A[j] = row j dot B
                for j in 0..4 {
                    let row = j * 4;
                    let sum = m(row) * b(0)
                        + m(row + 1) * b(1)
                        + m(row + 2) * b(2)
                        + m(row + 3) * b(3);
                    out[j] = (sum >> 16) as i32 as u32;
                }
            }
            2 => {
                // 3x3 matrix * column vector (16.16 fixed-point): A[j] = row j dot B
                for j in 0..3 {
                    let row = j * 4;
                    let sum = m(row) * b(0) + m(row + 1) * b(1) + m(row + 2) * b(2);
                    out[j] = (sum >> 16) as i32 as u32;
                }
            }
            _ => {
                // 3x3 matrix * column vector + perspective divide (x*N / (z+D), y*N / (z+D), z)
                let x = (m(0) * b(0) + m(1) * b(1) + m(2) * b(2)) >> 16;
                let y = (m(4) * b(0) + m(5) * b(1) + m(6) * b(2)) >> 16;
                let z = (m(8) * b(0) + m(9) * b(1) + m(10) * b(2)) >> 16;
                let n = regs[0x20] as i32 as i128; // 0x0680
                let d = regs[0x21] as i32 as i128; // 0x0684
                let denom = (z as i128) + d;
                if denom != 0 {
                    out[0] = (((x as i128) * n) / denom) as i32 as u32;
                    out[1] = (((y as i128) * n) / denom) as i32 as u32;
                }
                out[2] = z as i32 as u32;
            }
        }
        self.mat_pending = out;
    }
}