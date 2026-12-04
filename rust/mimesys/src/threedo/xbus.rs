use std::collections::VecDeque;
use serde::{Deserialize, Serialize};
use crate::common::disc::{lba_to_msf, Disc};

// CLIO XBUS poll bits (0x0340_0540)
const POL_STAT_VALID: u8 = 0x10; // Status FIFO has data
const POL_DATA_VALID: u8 = 0x20; // Data FIFO has data
const POL_NEW_STATUS: u8 = 0x80; // New status ready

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
    #[serde(skip)]
    pub log: Vec<String>,
}

impl Xbus {
    pub fn new(disc: Option<Disc>) -> Self {
        Self {
            disc,
            selected_dev: 0,
            poll_ctrl: 0,
            cmd_buf: Vec::with_capacity(8),
            status_fifo: VecDeque::new(),
            data_fifo: VecDeque::new(),
            current_lba: 0,
            log: Vec::new(),
        }
    }

    pub fn reset(&mut self) {
        self.selected_dev = 0;
        self.poll_ctrl = 0;
        self.cmd_buf.clear();
        self.status_fifo.clear();
        self.data_fifo.clear();
        self.current_lba = 0;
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
                let mut p = 0u8;
                if !self.status_fifo.is_empty() {
                    p |= POL_STAT_VALID | POL_NEW_STATUS;
                }
                if !self.data_fifo.is_empty() {
                    p |= POL_DATA_VALID;
                }
                p
            }
            0x80..=0x8F => 0x00, // Internal XBUS control
            _ => 0xFF,           // Unpopulated expansion slot (floating bus)
        }
    }

    pub fn read32(&mut self, addr: u32) -> u32 {
        match addr & 0x1C0 {
            0x000 => 0x80 | (self.selected_dev as u32 & 0x0F),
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
                    self.data_fifo.pop_front().unwrap_or(0) as u32
                } else {
                    0xFF
                }
            }
            _ => 0,
        }
    }

    pub fn write32(&mut self, addr: u32, val: u32) {
        if self.log.len() < 80 {
            self.log.push(format!("W 0x{addr:08X} = 0x{val:02X} (sel={:02X})", self.selected_dev));
        }
        let byte = (val & 0xFF) as u8;
        match addr & 0x1C0 {
            // 0x0340_0500: XBSEL — select XBUS device (0 = internal CD-ROM)
            0x100 => {
                self.selected_dev = byte;
                self.cmd_buf.clear();
            }
            // 0x0340_0540: XBPOLL control
            0x140 => self.poll_ctrl = byte,
            // 0x0340_0580: Command FIFO (7-byte CR-560 packets)
            0x180 => {
                if (self.selected_dev & 0x0F) == 0 {
                    self.push_cd_cmd_byte(byte);
                }
            }
            // 0x0340_05C0: Data FIFO write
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
        let st = self.cd_status_byte();

        match cmd[0] {
            // 0x10: Read Data (cmd[1..4] = MSF, cmd[4..6] = sector count)
            0x10 => {
                let m = cmd[1] as u32;
                let s = cmd[2] as u32;
                let f = cmd[3] as u32;
                let count = ((cmd[4] as u32) << 8) | (cmd[5] as u32);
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
                self.status_fifo.push_back(st);
            }
            // 0x81: Read Status / Error (8 bytes + status)
            0x81 => {
                self.status_fifo.extend([0, 0, 0, 0, 0, 0, 0, 0, st]);
            }
            // 0x82: Read Disc Info (first/last track + leadout MSF + status)
            0x82 => {
                if let Some(disc) = &self.disc {
                    let first = disc.tracks.first().map_or(1, |t| t.number);
                    let last = disc.tracks.last().map_or(1, |t| t.number);
                    let (m, s, f) = lba_to_msf(disc.leadout);
                    self.status_fifo.extend([0x00, first, last, m, s, f, st]);
                } else {
                    self.status_fifo.extend([0, 0, 0, 0, 0, 0, st]);
                }
            }
            // 0x83: Read Device ID (echo 0x83 + 10-byte Panasonic CR-560 ID + status = 12 bytes)
            0x83 => {
                self.status_fifo.extend([
                    0x83,
                    0x00, 0x10, // Mfg ID: Matsushita
                    0x01, 0x00, // Device ID: CR-560
                    0x00, 0x01, // Revision
                    0x00, 0x00, // Flags
                    0x00, 0x00, // Driver size
                    st,
                ]);
            }
            // 0x86 / 0x87: Read TOC entry for track cmd[2]
            0x86 | 0x87 => {
                let trk_num = cmd[2];
                if let Some(t) = self.disc.as_ref().and_then(|d| d.tracks.iter().find(|t| t.number == trk_num)) {
                    let (m, s, f) = lba_to_msf(t.start);
                    let ctrl = if t.is_audio() { 0x00 } else { 0x40 };
                    self.status_fifo.extend([0x00, ctrl, t.number, 0x00, m, s, f, 0x00, st]);
                } else {
                    self.status_fifo.extend([0, 0, 0, 0, 0, 0, 0, 0, st]);
                }
            }
            // Seek / Spin / Pause / Stop / Door commands: acknowledge with status byte
            _ => {
                self.status_fifo.push_back(st);
            }
        }
    }
}