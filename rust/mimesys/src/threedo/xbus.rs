use std::collections::VecDeque;
use serde::{Deserialize, Serialize};
use crate::common::disc::{lba_to_msf, Disc};

// CLIO XBUS poll bits (0x0340_0540)
const POL_STAT_VALID: u8 = 0x10; // Status FIFO has data
const POL_DATA_VALID: u8 = 0x20; // Data FIFO has data
const POL_MEDIA_ACCESS: u8 = 0x80; // New status ready

// Panasonic CR-560 status byte bits
const CD_DOOR_CLOSED: u8 = 0x80;
const CD_DISC_IN: u8 = 0x40;
const CD_SPINNING: u8 = 0x20;
const CD_DOUBLE_SPEED: u8 = 0x02;
const CD_READY: u8 = 0x01;

#[derive(Serialize, Deserialize)]
pub struct Xbus {
    #[serde(skip)]
    pub disc: Option<Disc>,
    pub selected_dev: u8,
    pub poll_ctrl: u8,
    pub cmd_buf: Vec<u8>,
    pub status_fifo: VecDeque<u8>,
    pub data_fifo: VecDeque<u8>,
    pub current_lba: u32,
    pub irq_pending: bool,
    pub read_status_pending: bool,
    #[serde(skip)]
    pub cmd_log: Vec<String>,
    pub media_access: bool,
    #[serde(skip)]
    pub cmd_count: u32,
}

impl Xbus {
    pub fn new(disc: Option<Disc>) -> Self {
        let media_access = disc.is_some();
        Self {
            disc,
            selected_dev: 0,
            poll_ctrl: 0,
            cmd_buf: Vec::with_capacity(8),
            status_fifo: VecDeque::new(),
            data_fifo: VecDeque::new(),
            current_lba: 0,
            irq_pending: false,
            cmd_log: Vec::new(),
            read_status_pending: false,
            media_access,
            cmd_count: 0,
        }
    }

    pub fn reset(&mut self) {
        self.selected_dev = 0;
        self.poll_ctrl = 0;
        self.cmd_buf.clear();
        self.status_fifo.clear();
        self.data_fifo.clear();
        self.current_lba = 0;
        self.irq_pending = false;
        self.read_status_pending = false;
        self.media_access = self.disc.is_some();
        self.cmd_count = 0;
    }

    pub fn take_irq(&mut self) -> bool {
        std::mem::take(&mut self.irq_pending)
    }

    /// 3DO Opera filesystem signature in sector 0 (`0x01, 0x5A x5, 0x01`).
    pub fn is_3do_disc(sector0: &[u8; 2048]) -> bool {
        sector0[0] == 0x01 && sector0[1..6] == [0x5A; 5] && sector0[6] == 0x01
    }

    fn cd_status_byte(&self) -> u8 {
        if self.disc.is_some() {
            CD_DOOR_CLOSED | CD_DISC_IN | CD_SPINNING | CD_DOUBLE_SPEED | CD_READY
        } else {
            CD_DOOR_CLOSED | CD_READY
        }
    }

    fn poll_byte(&self) -> u8 {
        match self.selected_dev {
            0x00 => {
                let mut p = self.poll_ctrl & 0x0F;
                if !self.status_fifo.is_empty() {
                    p |= POL_STAT_VALID;
                }
                if !self.data_fifo.is_empty() {
                    p |= POL_DATA_VALID;
                }
                if self.media_access {
                    p |= POL_MEDIA_ACCESS;
                }
                p
            }
            0x80..=0x8F => 0x00, // Internal XBUS control
            _ => 0x70,           // Empty slot: status lines float high, IRQ enables = 0
        }
    }

    pub fn read32(&mut self, addr: u32) -> u32 {
        match addr & 0x1C0 {
            0x000 => match addr & 0x3F {
                0x00 => 0x80 | (self.selected_dev as u32 & 0x0F), // SETEXPCTL (CPUHASXBUS)
                0x10 => if self.media_access { 0x4000 } else { 0 },    // DIPIR1 latch
                _ => 0,                                           // DIPIR2 (0x14), etc.
            },
            0x100 => self.selected_dev as u32,
            0x140 => self.poll_byte() as u32,
            0x180 => {
                if self.selected_dev == 0x00 {
                    self.status_fifo.pop_front().unwrap_or(0) as u32
                } else {
                    0xFF
                }
            }
            0x1C0 => {
                if self.selected_dev == 0x00 {
                    let b = self.data_fifo.pop_front().unwrap_or(0) as u32;
                    self.complete_read_status();
                    b
                } else {
                    0xFF
                }
            }
            _ => 0,
        }
    }

    pub fn write32(&mut self, addr: u32, val: u32) {
        let byte = (val & 0xFF) as u8;
        match addr & 0x1C0 {
            0x100 => {
                self.selected_dev = byte;
                self.cmd_buf.clear();
            }
            0x140 => {
                if self.selected_dev == 0x00 {
                    self.poll_ctrl = byte & 0x0F;
                    if ((self.poll_ctrl & 0x01) != 0 && !self.status_fifo.is_empty())
                        || ((self.poll_ctrl & 0x02) != 0 && !self.data_fifo.is_empty())
                    {
                        self.irq_pending = true;
                    }
                }
            }
            0x180 => {
                if (self.selected_dev & 0x0F) == 0 {
                    self.push_cd_cmd_byte(byte);
                }
            }
            0x1C0 => self.data_fifo.push_back(byte),
            _ => {}
        }
    }

    fn push_cd_cmd_byte(&mut self, b: u8) {
        self.cmd_buf.push(b);
        if self.cmd_buf.len() < 7 {
            return;
        }
        let cmd = [
            self.cmd_buf[0], self.cmd_buf[1], self.cmd_buf[2], self.cmd_buf[3],
            self.cmd_buf[4], self.cmd_buf[5], self.cmd_buf[6],
        ];
        self.cmd_buf.clear();
        self.exec_cd_cmd(cmd);
    }

    fn exec_cd_cmd(&mut self, cmd: [u8; 7]) {
        self.status_fifo.clear();
        self.read_status_pending = false;
        let st = self.cd_status_byte();
        self.cmd_count += 1;

        match cmd[0] {
            // 0x10: Read Data (cmd[1..4] = MSF, cmd[4..6] = sector count)
            0x10 => {
                self.data_fifo.clear();
                let m = cmd[1] as u32;
                let s = cmd[2] as u32;
                let f = cmd[3] as u32;
                let count = ((cmd[4] as u32) << 16) | ((cmd[5] as u32) << 8) | (cmd[6] as u32);
                let lba = (m * 60 + s) * 75 + f;
                self.current_lba = lba.saturating_sub(150);
                if let Some(disc) = self.disc.as_mut() {
                    for _ in 0..count.max(1) {
                        if let Some(sector) = disc.read_data(self.current_lba) {
                            self.data_fifo.extend(sector);
                            self.current_lba += 1;
                        }
                    }
                }
                if self.data_fifo.is_empty() {
                    self.status_fifo.extend([0x10, st]);
                } else {
                    self.read_status_pending = true;
                }
            }
            // 0x80: Data Path Check (echo + 0xAA + 0x55 + status = 4 bytes)
            0x80 => {
                self.status_fifo.extend([0x80, 0xAA, 0x55, st]);
            }
            // 0x81: Read Status (echo + status = 2 bytes)
            0x81 => {
                self.status_fifo.extend([0x81, st]);
            }
            // 0x82: Read Error (echo + 8 error bytes + status = 10 bytes; clears POLMA)
            0x82 => {
                self.media_access = false;
                self.status_fifo.extend([0x82, 0, 0, 0, 0, 0, 0, 0, 0, st]);
            }
            // 0x83: Read Device ID (echo + 10-byte CR-560 ID + status = 12 bytes)
            0x83 => {
                self.status_fifo.extend([
                    0x83,
                    0x00, 0x10, // Mfg ID: Matsushita / MEI
                    0x00, 0x01, // Device ID: CR-560
                    0x00, 0x01, // Revision
                    0x00, 0x00, // Flags
                    0x00, 0x00, // Driver size
                    st,
                ]);
            }
            // 0x85: Read Capacity (echo + leadout MSF + 2048-byte block size + status = 7 bytes)
            0x85 => {
                let leadout = self.disc.as_ref().map(|d| d.leadout).unwrap_or(150);
                let (m, s, f) = lba_to_msf(leadout);
                self.status_fifo.extend([0x85, m, s, f, 0x08, 0x00, st]);
            }
            // 0x8B: Read Disc Info (echo + disc_id + first/last track + leadout MSF + status = 8 bytes)
            0x8B => {
                if let Some(disc) = &self.disc {
                    let first = disc.tracks.first().map_or(1, |t| t.number);
                    let last = disc.tracks.last().map_or(1, |t| t.number);
                    let (m, s, f) = lba_to_msf(disc.leadout);
                    self.status_fifo.extend([0x8B, 0x00, first, last, m, s, f, st]);
                } else {
                    self.status_fifo.extend([0x8B, 0, 0, 0, 0, 0, 0, st]);
                }
            }
            // 0x8C: Read TOC entry for track cmd[2] (echo + 8 bytes + status = 10 bytes)
            0x8C => {
                let trk_num = cmd[2];
                if let Some(t) = self.disc.as_ref().and_then(|d| d.tracks.iter().find(|t| t.number == trk_num)) {
                    let (m, s, f) = lba_to_msf(t.start);
                    let ctrl = if t.is_audio() { 0x10 } else { 0x14 }; // ADR=1 (high nibble), Control=4 for data (low nibble)
                    self.status_fifo.extend([0x8C, 0x00, ctrl, t.number, 0x00, m, s, f, 0x00, st]);
                } else {
                    self.status_fifo.extend([0x8C, 0, 0, 0, 0, 0, 0, 0, 0, st]);
                }
            }
            // 0x8D: Read Session Info (echo + 6 bytes + status = 8 bytes)
            0x8D => {
                self.status_fifo.extend([0x8D, 0, 0, 0, 0, 0, 0, st]);
            }
            // Seek / Spin / Pause / Stop / Door / Mode commands: echo + status
            op => {
                self.status_fifo.extend([op, st]);
            }
        }
        if ((self.poll_ctrl & 0x01) != 0 && !self.status_fifo.is_empty())
            || ((self.poll_ctrl & 0x02) != 0 && !self.data_fifo.is_empty())
        {
            self.irq_pending = true;
        }
        if self.cmd_log.len() >= 30 {
            self.cmd_log.remove(0);
        }
        self.cmd_log.push(format!(
            "#{:04} dev={:02X} cmd={:02X?} st={st:02X} -> stat={} data={}",
            self.cmd_count, self.selected_dev, cmd, self.status_fifo.len(), self.data_fifo.len()
        ));
    }

    pub fn complete_read_status(&mut self) {
        if self.read_status_pending && self.data_fifo.is_empty() {
            self.read_status_pending = false;
            let st = self.cd_status_byte();
            self.status_fifo.extend([0x10, st]);
            if (self.poll_ctrl & 0x01) != 0 {
                self.irq_pending = true;
            }
        }
    }
}