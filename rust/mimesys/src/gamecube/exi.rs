//! Expansion interface (0C00_6800): three channels of serial devices. Channel 0 device 1
//! is the IPL chip: the boot ROM (its fonts, if an IPL dump was given), the real-time
//! clock, 64 bytes of SRAM (settings) and the UART that OSReport writes to (the game's
//! messages go to the debug log). Memory cards are channel 0 / 1 device 0 (slots A and B,
//! memcard.rs). After Dolphin's EXI_Channel.cpp, EXI_DeviceIPL.cpp, Sram.cpp
//! (GPL-2.0-or-later).

use super::memcard::{self, MemoryCard};

const CSR: u32 = 0x00;
const MAR: u32 = 0x04;
const LEN: u32 = 0x08;
const CR: u32 = 0x0C;
const DATA: u32 = 0x10;

// CSR bits
const EXIINTMASK: u32 = 1 << 0;
const EXIINT: u32 = 1 << 1;
const TCINTMASK: u32 = 1 << 2;
const TCINT: u32 = 1 << 3;
const EXTINTMASK: u32 = 1 << 10;
const EXTINT: u32 = 1 << 11;
const ROMDIS: u32 = 1 << 13;

/// seconds from 1970 to 2000 (the GameCube's epoch)
const GC_EPOCH: u64 = 0x386D_4380;

pub struct Ipl {
    rom: Option<Vec<u8>>,
    pub sram: [u8; 0x44],
    command: u32,
    command_bytes: u32,
    cursor: u32,
    /// what OSReport has written since the last newline
    pub(crate) uart: String,
    /// seconds since 2000 at power on, and the emulated seconds since
    pub rtc_base: u32,
    pub seconds: u32,
}

impl Ipl {
    fn new(rom: Option<Vec<u8>>) -> Self {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(GC_EPOCH);
        let mut ipl = Ipl { rom, sram: default_sram(), command: 0, command_bytes: 0, cursor: 0, uart: String::new(), rtc_base: (now.saturating_sub(GC_EPOCH)) as u32, seconds: 0 };
        ipl.update_rtc();
        ipl
    }

    pub fn rtc(&self) -> u32 { self.rtc_base.wrapping_add(self.seconds) }

    fn update_rtc(&mut self) {
        let t = self.rtc();
        self.sram[0..4].copy_from_slice(&t.to_be_bytes());
    }

    fn select(&mut self) {
        self.command_bytes = 0;
        self.cursor = 0;
    }

    fn transfer(&mut self, data: &mut u8) {
        if self.command_bytes < 4 {
            self.command = self.command << 8 | *data as u32;
            *data = 0xFF;
            self.command_bytes += 1;
            if self.command_bytes == 4 { self.update_rtc(); }
            return;
        }
        let write = self.command >> 31 != 0;
        let address = self.command >> 6 & 0x1FF_FFFF;
        if address < 0x20_0000 {
            if !write {
                let a = (address + self.cursor) % 0x20_0000;
                self.cursor += 1;
                *data = self.rom.as_ref().and_then(|r| r.get(a as usize).copied()).unwrap_or(0);
            }
        } else if (0x80_0000..0x80_0044).contains(&address) {
            let a = ((address - 0x80_0000 + self.cursor) % 0x44) as usize;
            self.cursor += 1;
            if write { self.sram[a] = *data } else { *data = self.sram[a] }
        } else if (0x80_0400..0x80_0450).contains(&address) {
            if address == 0x80_0400 {
                if write {
                    match *data {
                        0 => {}
                        b'\r' | b'\n' => {
                            if !self.uart.is_empty() { crate::dlog!("GC OSReport: {}", self.uart); }
                            self.uart.clear();
                        }
                        c => self.uart.push(c as char),
                    }
                } else {
                    *data = 0;
                }
            }
        } else if write {
            crate::dlog!("GC EXI IPL: write to {address:06X}");
        }
    }
}

/// Dolphin's default SRAM (stereo, setup done), with its checksums
fn default_sram() -> [u8; 0x44] {
    let mut s = [0u8; 0x44];
    // flags at 0x17: 0x20 | setup done (8) | stereo (4)
    s[0x17] = 0x2C;
    s[0x18..0x24].copy_from_slice(b"DOLPHINSLOTA");
    s[0x24..0x30].copy_from_slice(b"DOLPHINSLOTB");
    s[0x3E] = 0x6E;
    s[0x3F] = 0x6D;
    fix_sram_checksums(&mut s);
    s
}

/// Checksum and inverse over the u16s from rtc_bias (0x10) to the end of the settings (0x18)
pub fn fix_sram_checksums(s: &mut [u8; 0x44]) {
    let (mut c, mut ci) = (0u16, 0u16);
    for k in (0x10..0x18).step_by(2) {
        let v = u16::from_be_bytes([s[k], s[k + 1]]);
        c = c.wrapping_add(v);
        ci = ci.wrapping_add(!v);
    }
    s[4..6].copy_from_slice(&c.to_be_bytes());
    s[6..8].copy_from_slice(&ci.to_be_bytes());
}

#[derive(Default)]
struct Channel {
    csr: u32,
    mar: u32,
    len: u32,
    cr: u32,
    data: u32,
}

pub struct Exi {
    ch: [Channel; 3],
    pub ipl: Ipl,
    /// RAM written by DMA since the hardware last looked: (address, length)
    pub dma_log: Vec<(u32, u32)>,
    /// the memory cards in slots A and B
    pub cards: [Option<MemoryCard>; 2],
    /// a card going in after a swap: (when, the card; None: the slot stays empty)
    pub card_due: [Option<(u64, Option<MemoryCard>)>; 2],
    /// when a card's DMA finishes (its transfer complete interrupt)
    pub tc_due: [Option<u64>; 2],
    /// the time now (the hardware sets it before each access)
    pub now: u64,
}

/// how long a swapped card is out of its slot: a second, as in Dolphin
pub const SWAP_TIME: u64 = super::hw::CPU_CLOCK;

impl Exi {
    pub fn new(rom: Option<Vec<u8>>) -> Self {
        let mut ch: [Channel; 3] = Default::default();
        // the card slots start with "a device changed" (Dolphin)
        ch[0].csr = EXTINT;
        ch[1].csr = EXTINT;
        Exi { ch, ipl: Ipl::new(rom), dma_log: Vec::new(), cards: [None, None], card_due: [None, None], tc_due: [None, None], now: 0 }
    }

    /// Put a card in a slot (None: take it out). `swap`: the slot is empty for a second
    /// first, so the game sees the change. The console's SRAM takes the card's flash ID.
    pub fn insert_card(&mut self, slot: usize, card: Option<MemoryCard>, swap: bool) {
        if swap {
            self.cards[slot] = None;
            self.tc_due[slot] = None;
            self.ch[slot].csr |= EXTINT;
            self.card_due[slot] = Some((self.now + SWAP_TIME, card));
        } else {
            let changed = self.cards[slot].is_some() != card.is_some();
            self.place(slot, card);
            if changed { self.ch[slot].csr |= EXTINT; }
        }
    }

    fn place(&mut self, slot: usize, card: Option<MemoryCard>) {
        if let Some(c) = &card {
            let (id, sum) = memcard::flash_id_of(&c.data);
            self.ipl.sram[0x18 + 12 * slot..0x24 + 12 * slot].copy_from_slice(&id);
            self.ipl.sram[0x3E + slot] = sum;
        }
        self.cards[slot] = card;
        self.card_due[slot] = None;
        self.tc_due[slot] = None;
    }

    /// The cards' timed work: erases and programs finishing, DMA finishing, a swapped card going in
    pub fn update(&mut self, now: u64) {
        self.now = now;
        for slot in 0..2 {
            if self.card_due[slot].as_ref().is_some_and(|d| d.0 <= now) {
                let (_, card) = self.card_due[slot].take().unwrap();
                self.place(slot, card);
                self.ch[slot].csr |= EXTINT;
            }
            if let Some(c) = &mut self.cards[slot] {
                if c.cmd_done_at.is_some_and(|t| t <= now) { c.cmd_done(); }
            }
            if self.tc_due[slot].is_some_and(|t| t <= now) {
                self.tc_due[slot] = None;
                self.ch[slot].csr |= TCINT;
            }
        }
        self.card_irqs();
    }

    /// The earliest time a card has work due
    pub fn next_due(&self) -> u64 {
        let mut t = u64::MAX;
        for slot in 0..2 {
            if let Some((d, _)) = &self.card_due[slot] { t = t.min(*d); }
            if let Some(d) = self.tc_due[slot] { t = t.min(d); }
            if let Some(d) = self.cards[slot].as_ref().and_then(|c| c.cmd_done_at) { t = t.min(d); }
        }
        t
    }

    /// A card with its interrupt up sets its channel's EXIINT (whatever is selected)
    fn card_irqs(&mut self) {
        for slot in 0..2 {
            if self.cards[slot].as_ref().is_some_and(|c| c.is_interrupt_set()) { self.ch[slot].csr |= EXIINT; }
        }
    }

    /// The card the chip select picks on channel `n`, if one is in
    fn card_selected(&mut self, n: usize) -> Option<&mut MemoryCard> {
        if n < 2 && self.selected(n) == Some(0) { self.cards[n].as_mut() } else { None }
    }

    pub fn irq(&self) -> bool {
        self.ch.iter().any(|c| {
            (c.csr & EXIINT != 0 && c.csr & EXIINTMASK != 0)
                || (c.csr & TCINT != 0 && c.csr & TCINTMASK != 0)
                || (c.csr & EXTINT != 0 && c.csr & EXTINTMASK != 0)
        })
    }

    /// Which device of channel `n` the chip select picks: 0 / 1 / 2, or None
    fn selected(&self, n: usize) -> Option<u32> {
        let cs = self.ch[n].csr >> 7 & 7;
        if cs & 1 != 0 { Some(0) } else if cs & 2 != 0 { Some(1) } else if cs & 4 != 0 { Some(2) } else { None }
    }

    fn is_ipl(&self, n: usize) -> bool { n == 0 && self.selected(0) == Some(1) }

    pub fn read32(&mut self, o: u32) -> u32 {
        let n = (o / 0x14) as usize;
        if n >= 3 { return 0; }
        let c = &self.ch[n];
        match o % 0x14 {
            // EXT (bit 12): a memory card in the slot
            CSR => (c.csr & !(1 << 12)) | ((n < 2 && self.cards[n].is_some()) as u32) << 12,
            MAR => c.mar,
            LEN => c.len,
            CR => c.cr,
            DATA => c.data,
            _ => 0,
        }
    }

    /// The RAM a DMA uses that starts by writing `v` to register `o`: address, bytes, and
    /// whether RAM is written
    pub fn dma_block(&self, o: u32, v: u32) -> Option<(usize, usize, bool)> {
        let n = (o / 0x14) as usize;
        if n >= 3 || o % 0x14 != 0x0C || v & 3 != 3 { return None; }
        Some((self.ch[n].mar as usize & 0x01FF_FFFF, self.ch[n].len as usize, v >> 2 & 3 == 0))
    }

    pub fn write32(&mut self, o: u32, v: u32, ram: &mut [u8]) {
        let n = (o / 0x14) as usize;
        if n >= 3 { return; }
        match o % 0x14 {
            CSR => {
                let c = &mut self.ch[n];
                let mut keep = EXIINTMASK | TCINTMASK | (7 << 4);
                if n < 2 { keep |= EXTINTMASK; }
                if n == 0 { keep |= ROMDIS; }
                let old_cs = c.csr >> 7 & 7;
                c.csr = (c.csr & !keep) | (v & keep);
                if v & EXIINT != 0 { c.csr &= !EXIINT; }
                if v & TCINT != 0 { c.csr &= !TCINT; }
                if n < 2 && v & EXTINT != 0 { c.csr &= !EXTINT; }
                let cs = v >> 7 & 7;
                c.csr = (c.csr & !(7 << 7)) | cs << 7;
                // selecting the IPL starts a new command
                if n == 0 && cs & 2 != 0 && old_cs & 2 == 0 { self.ipl.select(); }
                // a card: selecting starts a command, deselecting ends it
                if n < 2 && (cs ^ old_cs) & 1 != 0 {
                    let now = self.now;
                    if let Some(c) = self.cards[n].as_mut() { c.set_cs(cs & 1 != 0, now); }
                }
                self.card_irqs();
            }
            MAR => self.ch[n].mar = v & 0x03FF_FFE0,
            LEN => self.ch[n].len = v & 0x03FF_FFE0,
            DATA => self.ch[n].data = v,
            CR => {
                self.ch[n].cr = v & 0x3F;
                if v & 1 != 0 { self.transfer(n, ram); }
            }
            _ => {}
        }
    }

    fn transfer(&mut self, n: usize, ram: &mut [u8]) {
        let cr = self.ch[n].cr;
        let dma = cr & 2 != 0;
        let rw = cr >> 2 & 3;
        let ipl = self.is_ipl(n);
        if self.card_selected(n).is_some() {
            self.card_transfer(n, dma, rw, ram);
            self.ch[n].cr &= !1;
            return;
        }
        if !dma {
            let len = ((cr >> 4) & 3) + 1;
            if ipl {
                let mut out = 0u32;
                let data = self.ch[n].data;
                for k in 0..len {
                    let mut b = (data >> (24 - 8 * k)) as u8;
                    // (read: send zeros, keep what comes back)
                    if rw == 0 { b = 0; }
                    self.ipl.transfer(&mut b);
                    out |= (b as u32) << (24 - 8 * k);
                }
                if rw != 1 { self.ch[n].data = out; }
            } else if rw != 1 {
                // nothing there: the bus floats high
                self.ch[n].data = 0xFFFF_FFFF;
            }
        } else {
            let (mar, len) = (self.ch[n].mar as usize & 0x01FF_FFFF, self.ch[n].len as usize);
            if rw == 0 { self.dma_log.push((mar as u32, len as u32)); }
            for k in 0..len {
                let a = mar + k;
                if a >= ram.len() { break; }
                if ipl {
                    let mut b = if rw == 1 { ram[a] } else { 0 };
                    self.ipl.transfer(&mut b);
                    if rw == 0 { ram[a] = b; }
                } else if rw == 0 {
                    ram[a] = 0xFF;
                }
            }
        }
        self.ch[n].cr &= !1;
        self.ch[n].csr |= TCINT;
    }

    /// A transfer with a card: immediate ones byte by byte (and no transfer complete
    /// interrupt, as in Dolphin); DMA all at once, its interrupt when the card's rate says
    fn card_transfer(&mut self, n: usize, dma: bool, rw: u32, ram: &mut [u8]) {
        let now = self.now;
        let (mar, len) = (self.ch[n].mar as usize & 0x01FF_FFFF, self.ch[n].len as usize);
        let data = self.ch[n].data;
        let len_imm = ((self.ch[n].cr >> 4) & 3) + 1;
        let c = self.cards[n].as_mut().unwrap();
        if !dma {
            match rw {
                0 => {
                    let mut out = 0u32;
                    for k in 0..len_imm {
                        let mut b = 0u8;
                        c.transfer(&mut b);
                        out |= (b as u32) << (24 - 8 * k);
                    }
                    self.ch[n].data = out;
                }
                1 => for k in 0..len_imm {
                    let mut b = (data >> (24 - 8 * k)) as u8;
                    c.transfer(&mut b);
                },
                // (read and write: Dolphin's cards do nothing)
                _ => {}
            }
            return;
        }
        let end = (mar + len).min(ram.len());
        let mar = mar.min(end);
        match rw {
            0 => {
                c.dma_read(&mut ram[mar..end]);
                self.dma_log.push((mar as u32, (end - mar) as u32));
                self.tc_due[n] = Some(now + len as u64 * memcard::READ_CYCLES_PER_BYTE);
            }
            1 => {
                c.dma_write(&ram[mar..end]);
                self.tc_due[n] = Some(now + len as u64 * memcard::WRITE_CYCLES_PER_BYTE);
            }
            _ => {}
        }
    }
}
