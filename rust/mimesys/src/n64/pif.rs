//! PIF RAM, Serial Interface (SI) 64-byte DMA (`0x0480_0000`), CIC detection/6105 challenge,
//! 4-port Joybus controllers, Controller Pak, Rumble Pak, and EEPROM routing.

use serde::{Deserialize, Serialize};
use crate::n64::mi::{Mi, MI_INTR_SI};
use crate::n64::save::N64Save;

pub const MEMPAK_SIZE: usize = 32 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CicChip {
    Cic6101,
    Cic6102,
    Cic6103,
    Cic6105,
    Cic6106,
}

impl CicChip {
    pub fn seed(self) -> u8 {
        match self {
            CicChip::Cic6101 | CicChip::Cic6102 => 0x3F,
            CicChip::Cic6103 => 0x78,
            CicChip::Cic6105 => 0x91,
            CicChip::Cic6106 => 0x85,
        }
    }

    pub fn entry_offset(self) -> u32 {
        match self {
            CicChip::Cic6103 => 0x0010_0000,
            CicChip::Cic6106 => 0x0020_0000,
            _ => 0,
        }
    }
}

/// Detect CIC chip from IEEE CRC32 of IPL3 (`rom[0x40..0x1000]`).
pub fn detect_cic(rom: &[u8]) -> CicChip {
    if rom.len() < 0x1000 {
        return CicChip::Cic6102;
    }
    match crc32(&rom[0x40..0x1000]) {
        0x6170_A4A1 | 0x009E_9EA3 => CicChip::Cic6101,
        0x90BB_6CB5 => CicChip::Cic6102,
        0x0B05_0EE0 => CicChip::Cic6103,
        0x98BC_2C86 => CicChip::Cic6105,
        0xACC8_580A => CicChip::Cic6106,
        _ => CicChip::Cic6102,
    }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = if (crc & 1) != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// N64 Joybus 8-bit data CRC (polynomial `0x85`) over a 32-byte Pak block.
pub fn joybus_data_crc(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for i in 0..=32 {
        let byte = data.get(i).copied().unwrap_or(0);
        for bit in (0..8).rev() {
            let xor_tap = if (crc & 0x80) != 0 { 0x85 } else { 0x00 };
            crc <<= 1;
            if i < 32 && ((byte >> bit) & 1) != 0 {
                crc |= 1;
            }
            crc ^= xor_tap;
        }
    }
    crc
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum PakType {
    None,
    MemPak,
    RumblePak,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ControllerPort {
    pub connected: bool,
    pub buttons: u16,
    pub stick_x: i8,
    pub stick_y: i8,
    pub pak: PakType,
    pub rumble: bool,
    #[serde(with = "serde_bytes")]
    pub mempak: Vec<u8>,
    pub mempak_dirty: bool,
}

impl ControllerPort {
    pub fn new(connected: bool, pak: PakType) -> Self {
        let mut mempak = if connected { vec![0; MEMPAK_SIZE] } else { Vec::new() };
        format_mempak_if_empty(&mut mempak);
        Self {
            connected,
            buttons: 0,
            stick_x: 0,
            stick_y: 0,
            pak,
            rumble: false,
            mempak,
            mempak_dirty: false,
        }
    }

    pub fn pack_state(&self) -> [u8; 4] {
        let b = self.buttons.to_be_bytes();
        [b[0], b[1], self.stick_x as u8, self.stick_y as u8]
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Pif {
    #[serde(with = "serde_bytes")]
    pub ram: Vec<u8>, // 64 bytes (`0x1FC0_07C0..=0x1FC0_07FF`)
    pub si_dram_addr: u32,
    pub ports: [ControllerPort; 4],
    #[serde(skip)]
    pub si_dma_count: u32,
    pub joybus_ready: bool,
}

impl Default for Pif {
    fn default() -> Self {
        Self::new()
    }
}

impl Pif {
    pub fn new() -> Self {
        Self {
            ram: vec![0; 64],
            si_dram_addr: 0,
            ports: [
                ControllerPort::new(true, PakType::MemPak),
                ControllerPort::new(false, PakType::None),
                ControllerPort::new(false, PakType::None),
                ControllerPort::new(false, PakType::None),
            ],
            si_dma_count: 0,
            joybus_ready: false,
        }
    }

    pub fn reset(&mut self) {
        self.ram.fill(0);
        self.si_dram_addr = 0;
        self.si_dma_count = 0;
        for p in &mut self.ports {
            p.buttons = 0;
            p.stick_x = 0;
            p.stick_y = 0;
            p.rumble = false;
        }
        self.joybus_ready = false;
    }

    pub fn init_boot_ram(&mut self, cic: CicChip) {
        self.ram.fill(0);
        let seed = cic.seed();
        self.ram[0x24] = 0x00;
        self.ram[0x25] = 0x04;
        self.ram[0x26] = seed;
        self.ram[0x27] = seed;
    }

    pub fn read_si32(&self, off: u32, mi: &Mi) -> u32 {
        match off & 0x1F {
            0x00 => self.si_dram_addr,
            0x18 => if (mi.intr & MI_INTR_SI) != 0 { 1 << 12 } else { 0 },
            _ => 0,
        }
    }

    pub fn write_si32(
        &mut self,
        off: u32,
        val: u32,
        rdram: &mut [u8],
        save: &mut N64Save,
        mi: &mut Mi,
    ) {
        match off & 0x1F {
            0x00 => self.si_dram_addr = val & 0x00FF_FFF8,
            0x04 => {
                if self.joybus_ready {
                    self.exec_joybus(save);
                }
                // SI_PIF_ADDR_RD64B: PIF RAM -> RDRAM (64 bytes)
                //self.process_commands(save);
                let base = (self.si_dram_addr as usize) & (rdram.len() - 1);
                let end = (base + 64).min(rdram.len());
                let n = end - base;
                rdram[base..end].copy_from_slice(&self.ram[..n]);
                self.si_dma_count += 1;
                mi.raise_intr(MI_INTR_SI);
            }
            0x10 => {
                // SI_PIF_ADDR_WR64B: RDRAM -> PIF RAM (64 bytes)
                let base = (self.si_dram_addr as usize) & (rdram.len() - 1);
                let end = (base + 64).min(rdram.len());
                let n = end - base;
                self.ram[..n].copy_from_slice(&rdram[base..end]);
                self.process_commands(save);
                self.si_dma_count += 1;
                mi.raise_intr(MI_INTR_SI);
            }
            0x18 => mi.clear_intr(MI_INTR_SI),
            _ => {}
        }
    }

    pub fn process_commands(&mut self, save: &mut N64Save) {
        let ctrl = self.ram[63];

        // CIC-6105 challenge/response (`ctrl & 0x02`)
        if (ctrl & 0x02) != 0 {
            if std::env::var_os("N64_DIAG").is_some() {
                println!("PIF_CIC6105_CHALLENGE");
            }
            self.run_cic6105_challenge();
            self.ram[63] &= !0x02;
            self.joybus_ready = false;
            return;
        }
        if (ctrl & 0x08) != 0 {
            self.ram[63] &= !0x08;
        }
        if (ctrl & 0x20) != 0 {
            self.ram[63] = (self.ram[63] & !0x20) | 0x80;
        }
        if (ctrl & 0x01) != 0 {
            self.ram[63] &= !0x01;
            self.joybus_ready = true;
            self.exec_joybus(save);
        }
    }

    fn exec_joybus(&mut self, save: &mut N64Save) {
        let mut i = 0usize;
        let mut ch = 0usize;
        while i < 63 {
            let tx = self.ram[i];
            match tx {
                0xFE => break,
                0xFF => { i += 1; continue; }
                0x00 | 0xFD => { ch += 1; i += 1; continue; }
                _ => {}
            }
            if i + 1 >= 63 {
                break;
            }
            let rx = self.ram[i + 1];
            if rx == 0xFE {
                break;
            }
            // Clear stale error flags from previous RD64B polls
            self.ram[i + 1] = rx & 0x3F;
            let tx_len = (tx & 0x3F) as usize;
            let rx_len = (rx & 0x3F) as usize;
            let cmd_start = i + 2;
            let res_start = cmd_start + tx_len;
            if res_start + rx_len > 63 {
                break;
            }

            if ch < 4 {
                self.handle_controller(ch, i + 1, cmd_start, tx_len, res_start, rx_len);
            } else if ch == 4 {
                self.handle_eeprom(save, i + 1, cmd_start, tx_len, res_start, rx_len);
            } else {
                self.ram[i + 1] |= 0x80;
            }

            i = res_start + rx_len;
            ch += 1;
        }
    }

    fn handle_controller(
        &mut self,
        port_idx: usize,
        rx_pos: usize,
        cmd_start: usize,
        tx_len: usize,
        res_start: usize,
        rx_len: usize,
    ) {
        if !self.ports[port_idx].connected || tx_len == 0 {
            self.ram[rx_pos] |= 0x80; // No response
            return;
        }
        let cmd = self.ram[cmd_start];
        match cmd {
            // 0x00 Info / 0xFF Reset
            0x00 | 0xFF => {
                let pak_flag = match self.ports[port_idx].pak {
                    PakType::None => 0x02,
                    PakType::MemPak | PakType::RumblePak => 0x01,
                };
                let reply = [0x05u8, 0x00, pak_flag];
                let n = rx_len.min(3);
                self.ram[res_start..res_start + n].copy_from_slice(&reply[..n]);
            }
            // 0x01 Read Buttons & Analog Stick
            0x01 => {
                let reply = self.ports[port_idx].pack_state();
                let n = rx_len.min(4);
                self.ram[res_start..res_start + n].copy_from_slice(&reply[..n]);
            }
            // 0x02 Read Controller/Rumble Pak (32 bytes + CRC)
            0x02 if tx_len >= 3 && rx_len >= 33 => {
                let raw_addr = u16::from_be_bytes([self.ram[cmd_start + 1], self.ram[cmd_start + 2]]);
                let addr = (raw_addr & 0xFFE0) as usize;
                let mut buf = [0u8; 32];
                let mut crc_xor = 0u8;
                match self.ports[port_idx].pak {
                    PakType::MemPak => {
                        let pak = &self.ports[port_idx].mempak;
                        if addr + 32 <= pak.len() {
                            buf.copy_from_slice(&pak[addr..addr + 32]);
                        }
                    }
                    PakType::RumblePak => {
                        if (0x8000..0x9000).contains(&addr) {
                            buf.fill(0x80);
                        }
                    }
                    PakType::None => {
                        crc_xor = 0xFF;
                    }
                }
                self.ram[res_start..res_start + 32].copy_from_slice(&buf);
                self.ram[res_start + 32] = joybus_data_crc(&buf) ^ crc_xor;
            }
            // 0x03 Write Controller/Rumble Pak (32 bytes -> 1-byte CRC)
            0x03 if tx_len >= 35 && rx_len >= 1 => {
                let raw_addr = u16::from_be_bytes([self.ram[cmd_start + 1], self.ram[cmd_start + 2]]);
                let addr = (raw_addr & 0xFFE0) as usize;
                let mut buf = [0u8; 32];
                buf.copy_from_slice(&self.ram[cmd_start + 3..cmd_start + 35]);
                let mut crc_xor = 0u8;
                match self.ports[port_idx].pak {
                    PakType::MemPak => {
                        let pak = &mut self.ports[port_idx].mempak;
                        if pak.len() < MEMPAK_SIZE {
                            pak.resize(MEMPAK_SIZE, 0);
                        }
                        if addr + 32 <= pak.len() {
                            pak[addr..addr + 32].copy_from_slice(&buf);
                            self.ports[port_idx].mempak_dirty = true;
                        }
                    }
                    PakType::RumblePak => {
                        if addr >= 0xC000 {
                            self.ports[port_idx].rumble = (buf[0] & 1) != 0;
                        }
                    }
                    PakType::None => {
                        crc_xor = 0xFF;
                    }
                }
                self.ram[res_start] = joybus_data_crc(&buf) ^ crc_xor;
            }
            _ => {
                self.ram[res_start..res_start + rx_len].fill(0);
            }
        }
    }

    fn handle_eeprom(
        &mut self,
        save: &mut N64Save,
        rx_pos: usize,
        cmd_start: usize,
        tx_len: usize,
        res_start: usize,
        rx_len: usize,
    ) {
        let Some(probe) = save.eeprom_probe() else {
            self.ram[rx_pos] |= 0x80;
            return;
        };
        if tx_len == 0 {
            self.ram[rx_pos] |= 0x80;
            return;
        }
        match self.ram[cmd_start] {
            0x00 | 0xFF => {
                let n = rx_len.min(3);
                self.ram[res_start..res_start + n].copy_from_slice(&probe[..n]);
            }
            0x04 if tx_len >= 2 && rx_len >= 8 => {
                let block = self.ram[cmd_start + 1];
                let mut tmp = [0u8; 8];
                save.eeprom_read_block(block, &mut tmp);
                self.ram[res_start..res_start + 8].copy_from_slice(&tmp);
            }
            0x05 if tx_len >= 10 && rx_len >= 1 => {
                let block = self.ram[cmd_start + 1];
                let mut tmp = [0u8; 8];
                tmp.copy_from_slice(&self.ram[cmd_start + 2..cmd_start + 10]);
                save.eeprom_write_block(block, &tmp);
                self.ram[res_start] = 0x00;
            }
            _ => self.ram[rx_pos] |= 0x80,
        }
    }

    /// Standard X-Scale CIC-NUS-6105 30-nibble PIF challenge/response (`ram[0x30..=0x3E]`).
    fn run_cic6105_challenge(&mut self) {
        const LUT0: [u8; 16] = [
            0x4, 0x7, 0xA, 0x7, 0xE, 0x5, 0xE, 0x1,
            0xC, 0xF, 0x8, 0xF, 0x6, 0x3, 0x6, 0x9,
        ];
        const LUT1: [u8; 16] = [
            0x4, 0x1, 0xA, 0x7, 0xE, 0x5, 0xE, 0x1,
            0xC, 0x9, 0x8, 0x5, 0x6, 0x3, 0xC, 0x9,
        ];

        let mut chl = [0u8; 30];
        for i in 0..15 {
            chl[i * 2] = (self.ram[0x30 + i] >> 4) & 0xF;
            chl[i * 2 + 1] = self.ram[0x30 + i] & 0xF;
        }

        let mut rsp = [0u8; 30];
        let mut key = 0xBu8;
        let mut use_lut1 = false;

        for i in 0..30 {
            let r = (key.wrapping_add(5u8.wrapping_mul(chl[i]))) & 0xF;
            rsp[i] = r;
            key = if use_lut1 { LUT1[r as usize] } else { LUT0[r as usize] };
            let sgn = (r >> 3) & 1;
            let mag = if sgn == 1 { (!r) & 0x7 } else { r & 0x7 };
            let mut m = if mag % 3 == 1 { sgn } else { 1 - sgn };
            if use_lut1 {
                if r == 0x1 || r == 0x9 { m = 1; }
                if r == 0xB || r == 0xE { m = 0; }
            }
            use_lut1 = m == 1;
        }

        self.ram[0x2E] = 0;
        self.ram[0x2F] = 0;
        for i in 0..15 {
            self.ram[0x30 + i] = (rsp[i * 2] << 4) | rsp[i * 2 + 1];
        }
    }
}

/// Format an all-zero 32 KB N64 Controller Pak with a valid libultra PFS
    /// ID area (pages 0x20/0x60/0x80/0xC0) and dual inode tables (pages 1 & 2).
    pub fn format_mempak_if_empty(pak: &mut [u8]) {
        if pak.len() < MEMPAK_SIZE || pak.iter().any(|&b| b != 0) {
            return;
        }

        // 32-byte __OSPackId block
        let mut id = [0u8; 32];
        id[0x00..0x04].copy_from_slice(&[0x81, 0x01, 0x02, 0x03]);
        id[0x04..0x18].copy_from_slice(b"MIMESYS_N64_MEMPAK01");
        id[0x18] = 0x00;
        id[0x19] = 0x01; // deviceid = 1 (Controller Pak)
        id[0x1A] = 0x01; // banks = 1 (32 KB)
        id[0x1B] = 0x00; // version = 0

        let mut sum = 0u16;
        for i in (0..0x1C).step_by(2) {
            sum = sum.wrapping_add(u16::from_be_bytes([id[i], id[i + 1]]));
        }
        let sum_inv = 0xFFF2u16.wrapping_sub(sum);
        id[0x1C..0x1E].copy_from_slice(&sum.to_be_bytes());
        id[0x1E..0x20].copy_from_slice(&sum_inv.to_be_bytes());

        for off in [0x0020usize, 0x0060, 0x0080, 0x00C0] {
            pak[off..off + 32].copy_from_slice(&id);
        }

        // Page 1 (0x0100) + Page 2 backup (0x0200): Inode table
        // Entries 5..=127 = 0x0003 (free); checksum byte @ +1 = (123 * 3) & 0xFF = 0x71
        for base in [0x0100usize, 0x0200] {
            pak[base + 1] = 0x71;
            for entry in 5..128usize {
                pak[base + entry * 2] = 0x00;
                pak[base + entry * 2 + 1] = 0x03;
            }
        }
    }
