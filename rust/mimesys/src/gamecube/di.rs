//! DVD interface (0C00_6000): command registers, DMA into RAM, the transfer-complete and
//! error interrupts, the cover. After Dolphin's DVDInterface.cpp (GPL-2.0-or-later).
//! Reads complete after a delay from the drive's rough speed. Audio streaming (DTK, the
//! AudioStream / RequestAudioStatus commands) is in dtk.rs.

use super::disc::DiscImage;
use super::dtk::Dtk;

const DISR: u32 = 0x00;
const DICVR: u32 = 0x04;
const DICMDBUF0: u32 = 0x08;
const DIMAR: u32 = 0x14;
const DILENGTH: u32 = 0x18;
const DICR: u32 = 0x1C;
const DIIMMBUF: u32 = 0x20;
const DICFG: u32 = 0x24;

// DISR bits
const BREAK: u32 = 1 << 0;
const DEINTMASK: u32 = 1 << 1;
const DEINT: u32 = 1 << 2;
const TCINTMASK: u32 = 1 << 3;
const TCINT: u32 = 1 << 4;
const BRKINTMASK: u32 = 1 << 5;
const BRKINT: u32 = 1 << 6;

// drive error codes (RequestError's low 24 bits)
const ERR_NONE: u32 = 0;
const ERR_INVALID_COMMAND: u32 = 0x05_2000;
const ERR_BLOCK_OUT_OF_RANGE: u32 = 0x05_2100;
const ERR_INVALID_AUDIO_COMMAND: u32 = 0x05_2001;

/// about 3.1 MB/s plus a seek
const BYTES_PER_SECOND: u64 = 3_100_000;
const SEEK_CYCLES: u64 = 486_000_000 / 1000 * 3;

pub struct Di {
    disc: Option<Box<dyn DiscImage>>,
    sr: u32,
    cvr: u32,
    cmd: [u32; 3],
    pub mar: u32,
    length: u32,
    cr: u32,
    imm: u32,
    error: u32,
    /// the drive state for RequestError (0 = ready)
    state: u32,
    /// a command in flight: when it completes, and what it does then
    pub due: Option<u64>,
    pending: Option<Pending>,
    /// commands executed (for the log), and the last few: (CPU cycle, command words, address, length)
    pub commands: u64,
    pub recent: std::collections::VecDeque<(u64, [u32; 3], u32, u32)>,
    /// the drive's audio stream
    pub dtk: Dtk,
}

enum Pending {
    /// DMA these bytes to `mar`, then TCINT
    Read(Vec<u8>),
    /// just the interrupt (TC or error)
    Done { error: bool },
}

impl Di {
    pub fn new(disc: Option<Box<dyn DiscImage>>) -> Self {
        // cover closed if there's a disc
        let cvr = if disc.is_some() { 0 } else { 1 };
        Di { disc, sr: 0, cvr, cmd: [0; 3], mar: 0, length: 0, cr: 0, imm: 0, error: 0, state: 0, due: None, pending: None, commands: 0, recent: Default::default(), dtk: Dtk::default() }
    }

    /// A read straight from the disc (the HLE boot uses this)
    pub fn read_disc(&mut self, offset: u64, out: &mut [u8]) -> bool {
        self.disc.as_mut().is_some_and(|d| d.read(offset, out))
    }

    pub fn has_disc(&self) -> bool { self.disc.is_some() }

    /// `n` streamed audio samples (left, right) for the AI: silence while nothing streams
    pub fn dtk_samples(&mut self, n: usize) -> Vec<[i16; 2]> { self.dtk.take(n, self.disc.as_mut()) }

    pub fn irq(&self) -> bool {
        (self.sr & DEINT != 0 && self.sr & DEINTMASK != 0)
            || (self.sr & TCINT != 0 && self.sr & TCINTMASK != 0)
            || (self.sr & BRKINT != 0 && self.sr & BRKINTMASK != 0)
            || (self.cvr & 4 != 0 && self.cvr & 2 != 0)
    }

    pub fn read32(&mut self, o: u32) -> u32 {
        match o {
            DISR => self.sr,
            DICVR => self.cvr,
            DICMDBUF0..=0x10 => self.cmd[((o - DICMDBUF0) / 4) as usize],
            DIMAR => self.mar,
            DILENGTH => self.length,
            DICR => self.cr,
            DIIMMBUF => self.imm,
            DICFG => 0,
            _ => 0,
        }
    }

    pub fn write32(&mut self, o: u32, v: u32, now: u64) {
        match o {
            DISR => {
                self.sr = (self.sr & !(DEINTMASK | TCINTMASK | BRKINTMASK | BREAK)) | (v & (DEINTMASK | TCINTMASK | BRKINTMASK | BREAK));
                if v & DEINT != 0 { self.sr &= !DEINT; }
                if v & TCINT != 0 { self.sr &= !TCINT; }
                if v & BRKINT != 0 { self.sr &= !BRKINT; }
            }
            DICVR => {
                self.cvr = (self.cvr & !2) | (v & 2);
                if v & 4 != 0 { self.cvr &= !4; }
            }
            DICMDBUF0..=0x10 => self.cmd[((o - DICMDBUF0) / 4) as usize] = v,
            DIMAR => self.mar = v & 0x03FF_FFE0,
            DILENGTH => self.length = v & !0x1F,
            DICR => {
                self.cr = v & 7;
                if self.cr & 1 != 0 { self.execute(now); }
            }
            DIIMMBUF => self.imm = v,
            _ => {}
        }
    }

    /// The last commands, oldest first, for the log
    pub fn recent_lines(&self) -> Vec<String> {
        self.recent.iter().map(|(t, c, m, l)| format!("@{t} {:08X} {:08X} {:08X} -> {m:08X} +{l:X}", c[0], c[1], c[2])).collect()
    }

    fn execute(&mut self, now: u64) {
        self.commands += 1;
        if self.recent.len() == 6 { self.recent.pop_front(); }
        self.recent.push_back((now, self.cmd, self.mar, self.length));
        let c0 = self.cmd[0];
        let op = c0 >> 24;
        if op != 0xE0 { self.error = ERR_NONE; }
        let mut delay = 486_000_000 / 10_000; // 0.1 ms for the simple ones
        let pending = match op {
            0x12 => {
                // Inquiry: revision, date, version
                let mut b = vec![0u8; 0x20];
                b[0..4].copy_from_slice(&0x0000_0002u32.to_be_bytes());
                b[4..8].copy_from_slice(&0x2006_0526u32.to_be_bytes());
                b[8..12].copy_from_slice(&0x4100_0000u32.to_be_bytes());
                b.truncate(self.length.min(0x20) as usize);
                Pending::Read(b)
            }
            0xA8 => {
                let (offset, len) = match c0 & 0xFF {
                    0x40 => (0u64, 0x20u32), // disc ID
                    _ => ((self.cmd[1] as u64) << 2, self.cmd[2]),
                };
                let len = len.min(self.length);
                let mut buf = vec![0u8; len as usize];
                if self.disc.as_mut().is_some_and(|d| d.read(offset, &mut buf)) {
                    delay = SEEK_CYCLES + len as u64 * 486_000_000 / BYTES_PER_SECOND;
                    Pending::Read(buf)
                } else {
                    crate::dlog!("GC DI: read {offset:X} + {len:X} failed");
                    self.error = ERR_BLOCK_OUT_OF_RANGE;
                    Pending::Done { error: true }
                }
            }
            0xAB => { delay = SEEK_CYCLES; Pending::Done { error: false } } // seek
            0xA9 => Pending::Read({ let mut b = vec![0u8; 0x40]; b[0x33] = 1; b.truncate(self.length.min(0x40) as usize); b }), // BCA
            0xE0 => {
                self.imm = self.state << 24 | self.error;
                self.error = ERR_NONE;
                Pending::Done { error: false }
            }
            // audio stream: sub-command in byte 1, offset (words) and length
            0xE1 => {
                let ok = self.dtk.command(c0 >> 16 & 0xFF, (self.cmd[1] as u64) << 2, self.cmd[2]);
                crate::dlog!("GC DI: audio stream {} {:X} + {:X}", match c0 >> 16 & 0xFF { 0 => "play", 1 => "stop", _ => "?" },
                    (self.cmd[1] as u64) << 2, self.cmd[2]);
                if !ok { self.error = ERR_INVALID_AUDIO_COMMAND; }
                Pending::Done { error: !ok }
            }
            // audio status: playing, position, start, length
            0xE2 => match self.dtk.status(c0 >> 16 & 0xFF) {
                Some(v) => { self.imm = v; Pending::Done { error: false } }
                None => { self.error = ERR_INVALID_AUDIO_COMMAND; Pending::Done { error: true } }
            },
            0xE3 => { self.state = 3; Pending::Done { error: false } } // stop motor
            0xE4 => Pending::Done { error: false }, // audio buffer config
            _ => {
                crate::dlog!("GC DI: unknown command {:08X} {:08X} {:08X}", self.cmd[0], self.cmd[1], self.cmd[2]);
                self.error = ERR_INVALID_COMMAND;
                Pending::Done { error: true }
            }
        };
        self.pending = Some(pending);
        self.due = Some(now + delay);
    }

    /// Bytes the command in flight will write to RAM
    pub fn dma_bytes(&self) -> usize { match &self.pending { Some(Pending::Read(d)) if self.cr & 2 != 0 => d.len(), _ => 0 } }

    /// The command in flight finishes: DMA, then the interrupt.
    pub fn complete(&mut self, ram: &mut [u8]) {
        self.due = None;
        let Some(p) = self.pending.take() else { return };
        match p {
            Pending::Read(data) => {
                let a = (self.mar & 0x01FF_FFFF) as usize;
                if self.cr & 2 != 0 {
                    let n = data.len().min(ram.len().saturating_sub(a));
                    ram[a..a + n].copy_from_slice(&data[..n]);
                    self.mar = self.mar.wrapping_add(data.len() as u32);
                    self.length = self.length.saturating_sub(data.len() as u32);
                } else if data.len() >= 4 {
                    // (immediate mode: the first word)
                    self.imm = u32::from_be_bytes(data[0..4].try_into().unwrap());
                }
                self.sr |= TCINT;
            }
            Pending::Done { error } => self.sr |= if error { DEINT } else { TCINT },
        }
        self.cr &= !1;
    }
}
