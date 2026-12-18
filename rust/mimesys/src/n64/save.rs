//! N64 cartridge save hardware: EEPROM (4 Kbit / 16 Kbit), SRAM (32 KB),
//! and Macronix MX29L1100 FlashRAM (128 KB).

use serde::{Deserialize, Serialize};

pub const EEPROM_4K_SIZE: usize = 512;
pub const EEPROM_16K_SIZE: usize = 2048;
pub const SRAM_SIZE: usize = 32 * 1024;
pub const FLASHRAM_SIZE: usize = 128 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SaveType {
    Eeprom4k,
    Eeprom16k,
    Sram,
    FlashRam,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum FlashMode {
    Idle,
    Status,
    ReadArray,
    WriteBuffer,
    EraseSector,
    EraseChip,
    ProgramPage,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct N64Save {
    pub kind: SaveType,
    pub dirty: bool,
    #[serde(with = "serde_bytes")]
    pub eeprom: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub cart_ram: Vec<u8>, // 32 KB (SRAM) or 128 KB (FlashRAM)

    // FlashRAM state machine
    flash_mode: FlashMode,
    flash_status: u64,
    flash_offset: usize,
    #[serde(with = "serde_bytes")]
    flash_buf: Vec<u8>, // 128-byte page write buffer
}

impl N64Save {
    pub fn for_rom(rom: &[u8]) -> Self {
        let kind = detect_save_type(rom);
        let eeprom_len = match kind {
            SaveType::Eeprom16k => EEPROM_16K_SIZE,
            _ => EEPROM_4K_SIZE,
        };
        let (cart_len, fill) = match kind {
            SaveType::FlashRam => (FLASHRAM_SIZE, 0xFF),
            _ => (SRAM_SIZE, 0x00),
        };
        Self {
            kind,
            dirty: false,
            eeprom: vec![0xFF; eeprom_len],
            cart_ram: vec![fill; cart_len],
            flash_mode: FlashMode::Idle,
            flash_status: 0x1111_8001_00C2_001E,
            flash_offset: 0,
            flash_buf: vec![0xFF; 128],
        }
    }

    pub fn reset_volatile(&mut self) {
        self.flash_mode = FlashMode::Idle;
        self.flash_status = 0x1111_8001_00C2_001E;
        self.flash_offset = 0;
        self.flash_buf.fill(0xFF);
    }

    /// Dynamically promote Domain 2 to FlashRAM if a game writes to `0x0801_0000`.
    fn ensure_flashram(&mut self) {
        if self.kind != SaveType::FlashRam {
            self.kind = SaveType::FlashRam;
            self.cart_ram.resize(FLASHRAM_SIZE, 0xFF);
        }
    }

    // --- EEPROM (PIF channel 4) ---

    pub fn eeprom_probe(&self) -> Option<[u8; 3]> {
        match self.kind {
            SaveType::Eeprom4k => Some([0x00, 0x80, 0x00]),
            SaveType::Eeprom16k => Some([0x00, 0xC0, 0x00]),
            _ => None,
        }
    }

    pub fn eeprom_read_block(&self, block: u8, out: &mut [u8]) {
        let off = (block as usize) * 8;
        for (i, slot) in out.iter_mut().take(8).enumerate() {
            *slot = self.eeprom.get(off + i).copied().unwrap_or(0xFF);
        }
    }

    pub fn eeprom_write_block(&mut self, block: u8, data: &[u8]) {
        let off = (block as usize) * 8;
        if off + 8 <= self.eeprom.len() && data.len() >= 8 {
            self.eeprom[off..off + 8].copy_from_slice(&data[..8]);
            self.dirty = true;
        }
    }

    // --- Domain 2 (`0x0800_0000..=0x0FFF_FFFF`) CPU & PI DMA ---

    pub fn read_cart32(&self, off: u32) -> u32 {
        if self.kind == SaveType::FlashRam {
            if off < 8 {
                return if (off & 4) == 0 {
                    (self.flash_status >> 32) as u32
                } else {
                    self.flash_status as u32
                };
            }
            return 0;
        }
        let o = (off as usize) & (self.cart_ram.len() - 1) & !3;
        u32::from_be_bytes([
            self.cart_ram[o],
            self.cart_ram[o + 1],
            self.cart_ram[o + 2],
            self.cart_ram[o + 3],
        ])
    }

    pub fn read_cart8(&self, off: u32) -> u8 {
        if self.kind == SaveType::FlashRam {
            let shift = (3 - (off & 3)) * 8;
            return ((self.read_cart32(off & !3) >> shift) & 0xFF) as u8;
        }
        self.cart_ram[(off as usize) & (self.cart_ram.len() - 1)]
    }

    pub fn write_cart32(&mut self, off: u32, val: u32) {
        if off == 0x0001_0000 {
            self.ensure_flashram();
            self.exec_flash_cmd(val);
            return;
        }
        if self.kind == SaveType::FlashRam {
            return;
        }
        let o = (off as usize) & (self.cart_ram.len() - 1) & !3;
        self.cart_ram[o..o + 4].copy_from_slice(&val.to_be_bytes());
        self.dirty = true;
    }

    pub fn write_cart8(&mut self, off: u32, val: u8) {
        if self.kind == SaveType::FlashRam {
            return;
        }
        let o = (off as usize) & (self.cart_ram.len() - 1);
        self.cart_ram[o] = val;
        self.dirty = true;
    }

    /// PI DMA: Cart Domain 2 -> RDRAM (`PI_WR_LEN`).
    pub fn dma_read(&self, cart_off: u32, dst: &mut [u8]) {
        if self.kind == SaveType::FlashRam {
            match self.flash_mode {
                FlashMode::Status => {
                    let st = self.flash_status.to_be_bytes();
                    for (i, slot) in dst.iter_mut().enumerate() {
                        *slot = st[i & 7];
                    }
                }
                FlashMode::ReadArray => {
                    // FlashRAM Read Array addresses 128-byte pages in 16-bit halfwords
                    let base = ((cart_off & 0xFFFF) as usize) * 2;
                    let mask = self.cart_ram.len() - 1;
                    for (i, slot) in dst.iter_mut().enumerate() {
                        *slot = self.cart_ram[(base + i) & mask];
                    }
                }
                _ => dst.fill(0xFF),
            }
            return;
        }
        let mask = self.cart_ram.len() - 1;
        let base = cart_off as usize;
        for (i, slot) in dst.iter_mut().enumerate() {
            *slot = self.cart_ram[(base + i) & mask];
        }
    }

    /// PI DMA: RDRAM -> Cart Domain 2 (`PI_RD_LEN`).
    pub fn dma_write(&mut self, cart_off: u32, src: &[u8]) {
        if self.kind == SaveType::FlashRam {
            if self.flash_mode == FlashMode::WriteBuffer {
                let n = src.len().min(self.flash_buf.len());
                self.flash_buf[..n].copy_from_slice(&src[..n]);
            }
            return;
        }
        let mask = self.cart_ram.len() - 1;
        let base = cart_off as usize;
        for (i, &b) in src.iter().enumerate() {
            self.cart_ram[(base + i) & mask] = b;
        }
        self.dirty = true;
    }

    fn exec_flash_cmd(&mut self, cmd: u32) {
        match cmd >> 24 {
            0x3C => self.flash_mode = FlashMode::EraseChip,
            0x4B => self.flash_offset = ((cmd & 0xFFFF) as usize) * 128,
            0x78 => {
                self.flash_mode = FlashMode::EraseSector;
                self.flash_status = 0x1111_8008_00C2_001E;
            }
            0xA5 => {
                self.flash_offset = ((cmd & 0xFFFF) as usize) * 128;
                self.flash_mode = FlashMode::ProgramPage;
                self.flash_status = 0x1111_8004_00C2_001E;
            }
            0xB4 => self.flash_mode = FlashMode::WriteBuffer,
            0xD2 => {
                // Execute staged Erase / Program operation
                match self.flash_mode {
                    FlashMode::EraseChip => {
                        self.cart_ram.fill(0xFF);
                        self.dirty = true;
                    }
                    FlashMode::EraseSector => {
                        let start = self.flash_offset & !(0x4000 - 1);
                        let end = (start + 0x4000).min(self.cart_ram.len());
                        if start < end {
                            self.cart_ram[start..end].fill(0xFF);
                            self.dirty = true;
                        }
                    }
                    FlashMode::ProgramPage => {
                        let start = self.flash_offset;
                        let end = (start + 128).min(self.cart_ram.len());
                        if start < end {
                            self.cart_ram[start..end].copy_from_slice(&self.flash_buf[..end - start]);
                            self.dirty = true;
                        }
                    }
                    _ => {}
                }
                self.flash_mode = FlashMode::Idle;
            }
            0xE1 => {
                self.flash_mode = FlashMode::Status;
                self.flash_status = 0x1111_8001_00C2_001E;
            }
            0xF0 => {
                self.flash_mode = FlashMode::ReadArray;
                self.flash_status = 0x1111_8001_00C2_001E;
            }
            _ => {}
        }
    }

    // --- Battery Save Persistence (`System::get_sram` / `load_sram`) ---

    pub fn persist_slice(&self) -> &[u8] {
        match self.kind {
            SaveType::Eeprom4k | SaveType::Eeprom16k => &self.eeprom,
            SaveType::Sram | SaveType::FlashRam => &self.cart_ram,
        }
    }

    pub fn load_persist(&mut self, data: &[u8]) {
        match self.kind {
            SaveType::Eeprom4k | SaveType::Eeprom16k => {
                let n = data.len().min(self.eeprom.len());
                self.eeprom[..n].copy_from_slice(&data[..n]);
            }
            SaveType::Sram | SaveType::FlashRam => {
                let n = data.len().min(self.cart_ram.len());
                self.cart_ram[..n].copy_from_slice(&data[..n]);
            }
        }
        self.dirty = false;
    }
}

/// Detect cartridge save type from the 2-byte N64 Game ID (`rom[0x3C..0x3E]`).
/// Unknown FlashRAM titles also auto-promote dynamically on first `0x0801_0000` command.
fn detect_save_type(rom: &[u8]) -> SaveType {
    if rom.len() < 0x40 {
        return SaveType::Eeprom4k;
    }
    let id = [rom[0x3C], rom[0x3D]];
    match &id {
        // FlashRAM (128 KB)
        b"M6" // Mega Man 64
        | b"ZS" // Legend of Zelda: Majora's Mask
        | b"MQ" // Paper Mario
        | b"PO" // Pokemon Stadium
        | b"P3" // Pokemon Stadium 2
        | b"PF" // Pokemon Snap
        | b"PH" // Pokemon Puzzle League
        | b"JF" // Jet Force Gemini
        | b"CC" // Command & Conquer
        | b"KG" // Ken Griffey Jr.'s Slugfest
        | b"AF" // Animal Forest (Doubutsu no Mori)
        | b"DP" // Dinosaur Planet
        | b"W4" // WWF No Mercy
        | b"TJ" // Tom & Jerry
        | b"ST" // Starcraft 64
        | b"K4" // Kirby 64? (EEPROM4k on retail; keep only FlashRAM below)
        if &id != b"K4" => SaveType::FlashRam,

        // SRAM (32 KB)
        b"ZL" // Legend of Zelda: Ocarina of Time
        | b"AL" // Super Smash Bros.
        | b"FZ" // F-Zero X
        | b"OB" // Ogre Battle 64
        | b"RE" // Resident Evil 2
        | b"HM" // Harvest Moon 64
        | b"10" // 1080 Snowboarding
        | b"MF" // Mario Golf
        | b"WR" // Wave Race (SRAM/MemPak)
        | b"WC" // WCW/nWo Revenge
        | b"WX" // WWF WrestleMania 2000
        | b"NY" // New Tetris
        => SaveType::Sram,

        // EEPROM 16 Kbit (2 KB)
        b"DO" // Donkey Kong 64
        | b"B7" // Banjo-Tooie
        | b"FU" // Conker's Bad Fur Day
        | b"PD" // Perfect Dark
        | b"M8" // Mario Tennis
        | b"MV" // Mario Party 3
        | b"MW" // Mario Party 2
        | b"YS" // Yoshi's Story
        | b"MX" // Excitebike 64
        | b"EP" // Star Wars Episode I Racer
        | b"K2" // Kirby 64? (4K)
        if &id != b"K2" => SaveType::Eeprom16k,

        _ => SaveType::Eeprom4k,
    }
}
