//! DSP interface (0C00_5000): the mailboxes, the control register's interrupts, ARAM
//! (16 MB) and its DMA, and the audio DMA to the AI. After Dolphin's DSP.cpp
//! (GPL-2.0-or-later). The DSP itself (LLE, running the game's microcode) is stage 6;
//! until then a reset makes the "DSP" post its boot ROM's ready mail (8071FEED) and mail
//! to it is taken at once, so games get as far as uploading their microcode.

use super::ai::Ai;

pub const ARAM_SIZE: usize = 16 << 20;

const MAIL_TO_HI: u32 = 0x00;
const MAIL_TO_LO: u32 = 0x02;
const MAIL_FROM_HI: u32 = 0x04;
const MAIL_FROM_LO: u32 = 0x06;
const CONTROL: u32 = 0x0A;
const AR_INFO: u32 = 0x12;
const AR_MODE: u32 = 0x16;
const AR_REFRESH: u32 = 0x1A;
const AR_MM_H: u32 = 0x20;
const AR_MM_L: u32 = 0x22;
const AR_AR_H: u32 = 0x24;
const AR_AR_L: u32 = 0x26;
const AR_CNT_H: u32 = 0x28;
const AR_CNT_L: u32 = 0x2A;
const AUDIO_START_H: u32 = 0x30;
const AUDIO_START_L: u32 = 0x32;
const AUDIO_CONTROL: u32 = 0x36;
const AUDIO_LEFT: u32 = 0x3A;

// control bits
const RESET: u16 = 1 << 0;
const HALT: u16 = 1 << 2;
const INT_AID: u16 = 1 << 3;
const INT_ARAM: u16 = 1 << 5;
const INT_DSP: u16 = 1 << 7;
const DMA_STATE: u16 = 1 << 9;

pub struct Dsp {
    pub aram: Vec<u8>,
    control: u16,
    mail_to: u32,
    mail_from: std::collections::VecDeque<u32>,
    ar_info: u16,
    ar_mode: u16,
    ar_refresh: u16,
    ar_mm: u32,
    ar_ar: u32,
    ar_cnt: u32,
    /// the ARAM DMA's interrupt comes this many cycles after it starts
    ar_due: Option<u64>,
    audio_start: u32,
    audio_control: u16,
    audio_left: u16,
    audio_addr: u32,
    pub audio_due: Option<u64>,
    /// mails written to the DSP (for the log)
    pub mails_to: u64,
}

impl Dsp {
    pub fn new() -> Self {
        Dsp {
            aram: vec![0; ARAM_SIZE], control: 0, mail_to: 0, mail_from: Default::default(),
            ar_info: 0, ar_mode: 1, ar_refresh: 156, ar_mm: 0, ar_ar: 0, ar_cnt: 0, ar_due: None,
            audio_start: 0, audio_control: 0, audio_left: 0, audio_addr: 0, audio_due: None, mails_to: 0,
        }
    }

    pub fn irq(&self) -> bool { (self.control >> 1) & self.control & (INT_DSP | INT_ARAM | INT_AID) != 0 }

    pub fn read16(&mut self, o: u32, _ai: &mut Ai) -> u16 {
        match o {
            MAIL_TO_HI => (self.mail_to >> 16) as u16,
            MAIL_TO_LO => self.mail_to as u16,
            MAIL_FROM_HI => self.mail_from.front().map_or(0, |m| (m >> 16) as u16),
            MAIL_FROM_LO => {
                // reading the low half takes the mail
                self.mail_from.pop_front().map_or(0, |m| m as u16)
            }
            CONTROL => {
                // (the DMA state bit clears once the ARAM DMA's done)
                self.control
            }
            AR_INFO => self.ar_info,
            AR_MODE => self.ar_mode,
            AR_REFRESH => self.ar_refresh,
            AR_MM_H => (self.ar_mm >> 16) as u16,
            AR_MM_L => self.ar_mm as u16,
            AR_AR_H => (self.ar_ar >> 16) as u16,
            AR_AR_L => self.ar_ar as u16,
            AR_CNT_H => (self.ar_cnt >> 16) as u16,
            AR_CNT_L => self.ar_cnt as u16,
            AUDIO_START_H => (self.audio_start >> 16) as u16,
            AUDIO_START_L => self.audio_start as u16,
            AUDIO_CONTROL => self.audio_control,
            AUDIO_LEFT => self.audio_left,
            _ => 0,
        }
    }

    pub fn write16(&mut self, o: u32, v: u16, ram: &mut [u8], ai: &mut Ai, now: u64) {
        match o {
            MAIL_TO_HI => self.mail_to = (self.mail_to & 0xFFFF) | (v as u32) << 16,
            MAIL_TO_LO => {
                self.mail_to = (self.mail_to & 0xFFFF_0000) | v as u32;
                self.mails_to += 1;
                if self.mails_to <= 16 { crate::dlog!("GC DSP: mail {:08X} (no DSP yet)", self.mail_to); }
                // taken at once (bit 31 clear = the mailbox is free)
                self.mail_to &= 0x7FFF_FFFF;
            }
            CONTROL => {
                let was_reset = self.control & RESET != 0;
                let keep = RESET | 2 | HALT | (1 << 4) | (1 << 6) | (1 << 8) | (1 << 10) | (1 << 11);
                self.control = (self.control & !keep) | (v & keep);
                if v & INT_AID != 0 { self.control &= !INT_AID; }
                if v & INT_ARAM != 0 { self.control &= !INT_ARAM; }
                if v & INT_DSP != 0 { self.control &= !INT_DSP; }
                if v & RESET != 0 {
                    self.audio_control = 0;
                    self.mail_from.clear();
                    // the boot ROM's "ready" once it runs; the reset bit reads back clear
                    self.mail_from.push_back(0x8071_FEED);
                    self.control &= !RESET;
                    let _ = was_reset;
                }
            }
            AR_INFO => self.ar_info = v & 0x7F,
            AR_MODE => {}
            AR_REFRESH => self.ar_refresh = v & 0x7FF,
            AR_MM_H => self.ar_mm = (self.ar_mm & 0xFFFF) | ((v & 0x3FF) as u32) << 16,
            AR_MM_L => self.ar_mm = (self.ar_mm & 0xFFFF_0000) | (v & 0xFFE0) as u32,
            AR_AR_H => self.ar_ar = (self.ar_ar & 0xFFFF) | ((v & 0x3FF) as u32) << 16,
            AR_AR_L => self.ar_ar = (self.ar_ar & 0xFFFF_0000) | (v & 0xFFE0) as u32,
            AR_CNT_H => self.ar_cnt = (self.ar_cnt & 0xFFFF) | ((v & 0x83FF) as u32) << 16,
            AR_CNT_L => {
                self.ar_cnt = (self.ar_cnt & 0xFFFF_0000) | (v & 0xFFE0) as u32;
                self.aram_dma(ram, now);
            }
            AUDIO_START_H => self.audio_start = (self.audio_start & 0xFFFF) | ((v & 0x3FF) as u32) << 16,
            AUDIO_START_L => self.audio_start = (self.audio_start & 0xFFFF_0000) | (v & 0xFFE0) as u32,
            AUDIO_CONTROL => {
                let was = self.audio_control & 0x8000 != 0;
                self.audio_control = v;
                if !was && v & 0x8000 != 0 {
                    self.audio_addr = self.audio_start;
                    self.audio_left = v & 0x7FFF;
                    self.audio_due = Some(now + block_cycles(ai));
                } else if v & 0x8000 == 0 {
                    self.audio_due = None;
                }
            }
            _ => {}
        }
    }

    /// ARAM <-> RAM, done at once; the interrupt (and DMA state) after its time
    fn aram_dma(&mut self, ram: &mut [u8], now: u64) {
        let to_ram = self.ar_cnt & 0x8000_0000 != 0;
        let count = (self.ar_cnt & 0x7FFF_FFFF) as usize;
        let mm = (self.ar_mm & 0x03FF_FFFF) as usize;
        let ar = (self.ar_ar & 0x03FF_FFFF) as usize;
        for k in 0..count {
            let (m, a) = ((mm + k) % ram.len(), ar + k);
            if a >= ARAM_SIZE { break; }
            if to_ram { ram[m] = self.aram[a] } else { self.aram[a] = ram[m] }
        }
        self.ar_mm = self.ar_mm.wrapping_add(count as u32);
        self.ar_ar = self.ar_ar.wrapping_add(count as u32);
        self.ar_cnt &= 0x8000_0000;
        self.control |= DMA_STATE;
        self.ar_due = Some(now + (count as u64 / 32) * 246);
        // (with no scheduler entry of its own: finished the next time the DSP ticks)
        self.finish_aram(now);
    }

    fn finish_aram(&mut self, now: u64) {
        if self.ar_due.is_some_and(|t| t <= now) {
            self.ar_due = None;
            self.control &= !DMA_STATE;
            self.control |= INT_ARAM;
        }
    }

    /// Housekeeping at device-update time (the ARAM DMA's end)
    pub fn tick(&mut self, now: u64) { self.finish_aram(now); }

    pub fn aram_due(&self) -> u64 { self.ar_due.unwrap_or(u64::MAX) }

    /// One 32-byte block of audio DMA out to the AI; the AID interrupt when the blocks
    /// run out (and it starts over)
    pub fn audio_dma_step(&mut self, ram: &mut [u8], ai: &mut Ai) {
        let Some(due) = self.audio_due else { return };
        let a = (self.audio_addr & 0x01FF_FFE0) as usize;
        if a + 32 <= ram.len() { ai.push_dma(&ram[a..a + 32]); }
        if self.audio_left != 0 {
            self.audio_left -= 1;
            self.audio_addr = self.audio_addr.wrapping_add(32);
        }
        if self.audio_left == 0 {
            self.audio_addr = self.audio_start;
            self.audio_left = self.audio_control & 0x7FFF;
            self.control |= INT_AID;
        }
        self.audio_due = Some(due + block_cycles(ai));
    }
}

/// a 32-byte block is 8 stereo samples
fn block_cycles(ai: &Ai) -> u64 { super::hw::CPU_CLOCK * 8 / ai.dma_rate() }
