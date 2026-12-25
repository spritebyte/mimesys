//! Memory cards (EXI channel 0 / 1, device 0: slots A and B). A card is the raw flash image
//! Dolphin keeps in its .raw files: 8 KB blocks, the first five the header, two copies of
//! the directory and two of the block map. The flash chip's commands, status and timing are
//! after Dolphin's EXI_DeviceMemoryCard.cpp; the format of a new card after GCMemcard.cpp,
//! and the SRAM's flash IDs after Sram.cpp (GPL-2.0-or-later).

pub const BLOCK: usize = 0x2000;
/// bytes per megabit of card
pub const MBIT: usize = 1024 * 8 * 16;
/// the card a new file gets: 16 Mbit (2 MB), 251 blocks for saves
pub const DEFAULT_MBITS: u16 = 16;
/// the sizes cards come in, in megabits (59 to 2043 blocks)
pub const SIZES: [u16; 6] = [4, 8, 16, 32, 64, 128];

const STATUS_BUSY: u8 = 0x80;
const STATUS_UNLOCKED: u8 = 0x40;
const STATUS_ERASE_ERROR: u8 = 0x10;
const STATUS_PROGRAM_ERROR: u8 = 0x08;
const STATUS_READY: u8 = 0x01;

/// cycles after an erase or page program before the card says it's done
pub const CMD_TIME: u64 = 5000;
/// DMA: cycles per byte at the card's rates (512 KB/s reading, 96.125 KB/s writing)
pub const READ_CYCLES_PER_BYTE: u64 = super::hw::CPU_CLOCK / (512 * 1024);
pub const WRITE_CYCLES_PER_BYTE: u64 = super::hw::CPU_CLOCK / 98_432;

/// Nintendo's card ID (ReadID)
const CARD_ID: u16 = 0xC221;

pub struct MemoryCard {
    pub data: Vec<u8>,
    /// the game wrote to it since the frontend last looked
    pub dirty: bool,
    interrupt_switch: u8,
    pub interrupt_set: bool,
    command: u8,
    status: u8,
    position: u32,
    address: u32,
    buffer: [u8; 128],
    /// when a sector erase or page program finishes
    pub cmd_done_at: Option<u64>,
}

/// Is `len` bytes one of the card sizes? Its size in megabits.
pub fn mbits_of(len: usize) -> Option<u16> {
    SIZES.iter().copied().find(|&m| m as usize * MBIT == len)
}

impl MemoryCard {
    /// A card from its image (None: not a card size)
    pub fn new(data: Vec<u8>) -> Option<Self> {
        mbits_of(data.len())?;
        Some(MemoryCard {
            data, dirty: false, interrupt_switch: 0, interrupt_set: false, command: 0,
            status: STATUS_BUSY | STATUS_UNLOCKED | STATUS_READY, position: 0, address: 0,
            buffer: [0; 128], cmd_done_at: None,
        })
    }

    pub fn mbits(&self) -> u16 { (self.data.len() / MBIT) as u16 }

    fn size(&self) -> u32 { self.data.len() as u32 }

    fn in_bounds(&self, a: u32, n: u32) -> bool { a as u64 + n as u64 <= self.size() as u64 }

    fn read(&self, a: u32, out: &mut [u8]) {
        if self.in_bounds(a, out.len() as u32) { out.copy_from_slice(&self.data[a as usize..a as usize + out.len()]); }
    }

    fn write(&mut self, a: u32, bytes: &[u8]) {
        if self.in_bounds(a, bytes.len() as u32) {
            self.data[a as usize..a as usize + bytes.len()].copy_from_slice(bytes);
            self.dirty = true;
        }
    }

    pub fn is_interrupt_set(&self) -> bool { self.interrupt_switch != 0 && self.interrupt_set }

    /// The erase or program is done: ready, and the card's interrupt
    pub fn cmd_done(&mut self) {
        self.cmd_done_at = None;
        self.status |= STATUS_READY;
        self.status &= !STATUS_BUSY;
        self.interrupt_set = true;
    }

    /// Chip select: `on` starts a command; off ends one (an erase or program happens now)
    pub fn set_cs(&mut self, on: bool, now: u64) {
        if on { self.position = 0; return; }
        match self.command {
            0xF1 if self.position > 2 => {
                let a = self.address & (self.size() - 1);
                if a as usize % BLOCK == 0 && self.in_bounds(a, BLOCK as u32) {
                    self.data[a as usize..a as usize + BLOCK].fill(0xFF);
                    self.dirty = true;
                }
                self.status |= STATUS_BUSY;
                self.status &= !STATUS_READY;
                self.cmd_done_at = Some(now + CMD_TIME);
            }
            0xF4 if self.position > 2 => {
                self.data.fill(0xFF);
                self.dirty = true;
                self.status &= !STATUS_BUSY;
            }
            0xF2 if self.position >= 5 => {
                let count = self.position - 5;
                self.status &= !STATUS_BUSY;
                let mut i = 0usize;
                for _ in 0..count {
                    let b = self.buffer[i];
                    self.write(self.address, &[b]);
                    i = (i + 1) & 127;
                    self.address = (self.address & !0x1FF) | (self.address.wrapping_add(1) & 0x1FF);
                }
                self.cmd_done_at = Some(now + CMD_TIME);
            }
            _ => {}
        }
    }

    pub fn transfer(&mut self, byte: &mut u8) {
        if self.position == 0 {
            self.command = *byte;
            *byte = 0xFF;
            if self.command == 0x89 {
                // clear status
                self.status &= !(STATUS_PROGRAM_ERROR | STATUS_ERASE_ERROR);
                self.status |= STATUS_READY;
                self.interrupt_set = false;
                self.position = 0;
            }
        } else {
            let p = self.position;
            match self.command {
                // Nintendo ID: a dummy byte, then the size in megabits as a u32
                0x00 => *byte = if p == 1 { 0x80 } else { ((self.mbits() as u32) >> (24 - ((p - 2) & 3) * 8)) as u8 },
                // read array: three address bytes, the byte in the page, then data
                0x52 => {
                    match p {
                        1 => { self.address = (*byte as u32) << 17; *byte = 0xFF; }
                        2 => self.address |= (*byte as u32) << 9,
                        3 => self.address |= (*byte as u32 & 3) << 7,
                        4 => self.address |= *byte as u32 & 0x7F,
                        _ => {}
                    }
                    if p > 1 {
                        let mut b = [*byte];
                        self.read(self.address & (self.size() - 1), &mut b);
                        *byte = b[0];
                        if p >= 9 { self.address = (self.address & !0x1FF) | (self.address.wrapping_add(1) & 0x1FF); }
                    }
                }
                0x83 => *byte = self.status,
                0x85 => *byte = if p == 1 { (CARD_ID >> 8) as u8 } else if p & 1 != 0 { CARD_ID as u8 } else { (CARD_ID >> 8) as u8 },
                0xF1 => {
                    match p {
                        1 => self.address = (*byte as u32) << 17,
                        2 => self.address |= (*byte as u32) << 9,
                        _ => {}
                    }
                    *byte = 0xFF;
                }
                0x81 => {
                    if p == 1 { self.interrupt_switch = *byte; }
                    *byte = 0xFF;
                }
                0xF4 => *byte = 0xFF,
                0xF2 => {
                    match p {
                        1 => self.address = (*byte as u32) << 17,
                        2 => self.address |= (*byte as u32) << 9,
                        3 => self.address |= (*byte as u32 & 3) << 7,
                        4 => self.address |= *byte as u32 & 0x7F,
                        _ => self.buffer[((p - 5) & 0x7F) as usize] = *byte,
                    }
                    *byte = 0xFF;
                }
                c => {
                    if p == 1 { crate::dlog!("GC memory card: unknown command {c:02X}"); }
                    *byte = 0xFF;
                }
            }
        }
        self.position += 1;
    }

    /// DMA from the card (after a read array command): `out.len()` bytes from the address
    pub fn dma_read(&self, out: &mut [u8]) { self.read(self.address, out); }

    /// DMA to the card (after a page program command)
    pub fn dma_write(&mut self, bytes: &[u8]) { let a = self.address; self.write(a, bytes); }
}

// ---- a new card, and what's on one ----

/// The checksum and inverse checksum of a header / directory / block map: big-endian u16 sums
pub fn checksums(d: &[u8]) -> (u16, u16) {
    let (mut c, mut ci) = (0u16, 0u16);
    for w in d.chunks_exact(2) {
        let v = u16::from_be_bytes([w[0], w[1]]);
        c = c.wrapping_add(v);
        ci = ci.wrapping_add(v ^ 0xFFFF);
    }
    (if c == 0xFFFF { 0 } else { c }, if ci == 0xFFFF { 0 } else { ci })
}

/// The SDK's random numbers that the serial number hides the flash ID with
fn next_rand(r: u64) -> u64 { (r.wrapping_mul(0x41C6_4E6D).wrapping_add(0x3039)) >> 16 }

/// A freshly formatted card of `mbits`, as Dolphin makes one: the header (its serial from the
/// console's flash ID and the format time), empty directories and block maps, the rest erased.
pub fn format(mbits: u16, flash_id: &[u8; 12], rtc_bias: [u8; 4], language: u32, format_time: u64) -> Vec<u8> {
    let mut d = vec![0xFFu8; mbits as usize * MBIT];
    // header
    let h = &mut d[0..BLOCK];
    let mut rand = format_time;
    for i in 0..12 {
        rand = next_rand(rand);
        h[i] = flash_id[i].wrapping_add(rand as u8);
        rand = next_rand(rand) & 0x7FFF;
    }
    h[0x0C..0x14].copy_from_slice(&format_time.to_be_bytes());
    // (the SRAM's bias, its bytes as they are there)
    h[0x14..0x18].copy_from_slice(&rtc_bias);
    h[0x18..0x1C].copy_from_slice(&language.to_be_bytes());
    h[0x1C..0x20].fill(0); // DTV status
    h[0x20..0x22].fill(0); // formatted in slot A
    h[0x22..0x24].copy_from_slice(&mbits.to_be_bytes());
    h[0x24..0x26].fill(0); // encoding: ANSI
    let (c, ci) = checksums(&h[0..0x1FC]);
    h[0x1FC..0x1FE].copy_from_slice(&c.to_be_bytes());
    h[0x1FE..0x200].copy_from_slice(&ci.to_be_bytes());
    // two empty directories: all FF, update counter 0, checksum F003 / 0
    for b in 1..=2 {
        let dir = &mut d[b * BLOCK..(b + 1) * BLOCK];
        dir[0x1FFA..0x1FFC].fill(0);
        dir[0x1FFC..0x1FFE].copy_from_slice(&[0xF0, 0x03]);
        dir[0x1FFE..0x2000].fill(0);
    }
    // two empty block maps
    for b in 3..=4 {
        let bat = &mut d[b * BLOCK..(b + 1) * BLOCK];
        bat.fill(0);
        let free = mbits * 16 - 5;
        bat[6..8].copy_from_slice(&free.to_be_bytes());
        bat[8..10].copy_from_slice(&4u16.to_be_bytes());
        let (c, ci) = checksums(&bat[4..]);
        bat[0..2].copy_from_slice(&c.to_be_bytes());
        bat[2..4].copy_from_slice(&ci.to_be_bytes());
    }
    d
}

/// The console's flash ID for a card, from its header (the serial unscrambled), and the
/// checksum the SRAM keeps for it
pub fn flash_id_of(card: &[u8]) -> ([u8; 12], u8) {
    let mut id = [0u8; 12];
    if card.len() < 20 { return (id, 0xFF); }
    let mut rand = u64::from_be_bytes(card[12..20].try_into().unwrap());
    let mut sum = 0u8;
    for i in 0..12 {
        rand = next_rand(rand);
        id[i] = card[i].wrapping_sub(rand as u8);
        sum = sum.wrapping_add(id[i]);
        rand = next_rand(rand) & 0x7FFF;
    }
    (id, sum ^ 0xFF)
}

fn valid(block: &[u8], from: usize, to: usize, at: usize) -> bool {
    let (c, ci) = checksums(&block[from..to]);
    block[at..at + 2] == c.to_be_bytes() && block[at + 2..at + 4] == ci.to_be_bytes()
}

/// The directory and block map in use: the valid copy with the higher update counter
fn active(card: &[u8], first: usize, valid_of: impl Fn(&[u8]) -> bool, counter_at: usize) -> Option<&[u8]> {
    let a = &card[first * BLOCK..(first + 1) * BLOCK];
    let b = &card[(first + 1) * BLOCK..(first + 2) * BLOCK];
    let ctr = |x: &[u8]| i16::from_be_bytes([x[counter_at], x[counter_at + 1]]);
    match (valid_of(a), valid_of(b)) {
        (true, true) => Some(if ctr(b) > ctr(a) { b } else { a }),
        (true, false) => Some(a),
        (false, true) => Some(b),
        _ => None,
    }
}

fn text(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    b[..end].iter().map(|&c| if (0x20..0x7F).contains(&c) { c as char } else { '?' }).collect::<String>().trim().to_string()
}

/// What's on a card image: (free blocks, the saves' names). None: not a card, or not
/// formatted (a blank card shows as all its blocks free, so a new file reads as a card).
pub fn summary(card: &[u8]) -> Option<(usize, Vec<String>)> {
    let mbits = mbits_of(card.len())?;
    let total = mbits as usize * 16 - 5;
    // never formatted (a new file): the game will offer to format it
    if card[..5 * BLOCK].iter().all(|&b| b == 0xFF) || card[..5 * BLOCK].iter().all(|&b| b == 0) {
        return Some((total, Vec::new()));
    }
    let dir = active(card, 1, |x| valid(x, 0, 0x1FFC, 0x1FFC), 0x1FFA)?;
    let bat = active(card, 3, |x| valid(x, 4, BLOCK, 0), 4)?;
    let free = u16::from_be_bytes([bat[6], bat[7]]) as usize;
    let next = |b: u16| -> u16 {
        if !(5..=4091).contains(&b) { return 0; }
        let i = 0x0A + (b as usize - 5) * 2;
        u16::from_be_bytes([bat[i], bat[i + 1]])
    };
    let mut names = Vec::new();
    for e in dir[..127 * 0x40].chunks_exact(0x40) {
        if e[0..4] == [0xFF; 4] { continue; }
        let file = text(&e[8..0x28]);
        // the game's own title: the first comment line, in the file's data
        let first = u16::from_be_bytes([e[0x36], e[0x37]]);
        let comment = u32::from_be_bytes(e[0x3C..0x40].try_into().unwrap());
        let mut title = String::new();
        if comment != 0xFFFF_FFFF {
            let mut b = first;
            for _ in 0..comment as usize / BLOCK { b = next(b); }
            let at = b as usize * BLOCK + comment as usize % BLOCK;
            if (5..4096).contains(&b) && at + 32 <= card.len() { title = text(&card[at..at + 32]); }
        }
        let code = text(&e[0..4]);
        names.push(if title.is_empty() { format!("{file} ({code})") } else { format!("{title} ({code})") });
    }
    Some((free.min(total), names))
}
