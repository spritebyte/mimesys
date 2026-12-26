//! DSP interface (0C00_5000): the mailboxes, the control register's interrupts, ARAM
//! (16 MB) and its DMA, and the audio DMA to the AI, after Dolphin's DSP.cpp and DSPLLE
//! (GPL-2.0-or-later). The DSP runs the game's microcode itself (core.rs / interp.rs, LLE),
//! from Dolphin's free boot ROM.

pub mod core;
pub mod interp;
pub mod tables;
#[cfg(test)]
mod ref_tests;

use super::ai::Ai;
use self::core::*;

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
const INT_AID: u16 = 1 << 3;
const INT_ARAM: u16 = 1 << 5;
const INT_DSP: u16 = 1 << 7;
const DMA_STATE: u16 = 1 << 9;
/// the init code's "running" bit (InitCode) reads set for this long (Dolphin: 130 time
/// base ticks, measured on a Wii)
const INIT_CODE_CYCLES: u64 = 130 * 12;

pub struct Dsp {
    /// the DSP itself, with ARAM (the accelerator reads it)
    pub core: DspCore,
    /// RAM written by ARAM DMA since the hardware last looked: (address, length)
    pub dma_log: Vec<(u32, u32)>,
    /// the CPU side of DSPCR (the DSP's own bits come from the core)
    control: u16,
    /// CPU cycles the DSP may still run in this slice (Dolphin's m_dsp_slice: mailbox
    /// polls take 72 from it early)
    slice: u64,
    /// when the next slice is handed out
    pub next_slice: u64,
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

/// the DSPCR bits the DSP owns (Dolphin's DSP_CONTROL_MASK)
const DSP_OWNED: u16 = 0x0C07;
/// CPU cycles per DSP instruction (81 MHz)
const CYCLES_PER_DSP_STEP: u64 = 6;
/// CPU cycles a slice (Dolphin's DSP_UpdateRate for LLE)
pub const SLICE_CYCLES: u64 = 12600;
/// what a mailbox poll gives the DSP from its slice
const MAIL_SLICE: u64 = 72;

impl Dsp {
    pub fn new() -> Self {
        Dsp {
            core: DspCore::new(ARAM_SIZE), dma_log: Vec::new(), control: 0, slice: 0, next_slice: SLICE_CYCLES,
            ar_info: 0, ar_mode: 1, ar_refresh: 156, ar_mm: 0, ar_ar: 0, ar_cnt: 0, ar_due: None,
            audio_start: 0, audio_control: 0, audio_left: 0, audio_addr: 0, audio_due: None, mails_to: 0,
        }
    }

    pub fn irq(&self) -> bool { (self.control >> 1) & self.control & (INT_DSP | INT_ARAM | INT_AID) != 0 }

    /// Run the DSP for this many CPU cycles' worth (Dolphin's DSP_Update)
    fn run(&mut self, cycles: u64, ram: &mut [u8]) {
        let n = cycles / CYCLES_PER_DSP_STEP;
        if n == 0 { return; }
        self.core.with_ram(ram, |c| c.run_cycles(n as i32));
        if self.core.irq_to_cpu {
            self.core.irq_to_cpu = false;
            self.control |= INT_DSP;
        }
    }

    /// A mailbox poll: the DSP runs a bit ahead, out of its slice
    fn mail_slice(&mut self, ram: &mut [u8]) {
        if self.slice > MAIL_SLICE {
            self.run(MAIL_SLICE, ram);
            self.slice -= MAIL_SLICE;
        }
    }

    /// The slices due by `now` (Dolphin's UpdateDSPSlice: the rest of the last one runs,
    /// then the new one is the budget)
    fn slices(&mut self, now: u64, ram: &mut [u8]) {
        while now >= self.next_slice {
            let s = self.slice;
            self.run(s, ram);
            self.slice = s % CYCLES_PER_DSP_STEP + SLICE_CYCLES;
            self.next_slice += SLICE_CYCLES;
        }
    }

    fn control_value(&mut self, now: u64) -> u16 {
        if self.core.control_reg & CR_INIT_CODE != 0 && now >= self.core.init_code_clear { self.core.control_reg &= !CR_INIT_CODE; }
        (self.control & !DSP_OWNED) | (self.core.control_reg & DSP_OWNED)
    }

    pub fn read16(&mut self, o: u32, _ai: &mut Ai, ram: &mut [u8], now: u64) -> u16 {
        match o {
            // (polling a mailbox gives the DSP its time first)
            MAIL_TO_HI => { self.mail_slice(ram); self.core.read_mailbox_high(MBOX_CPU) }
            MAIL_TO_LO => self.core.read_mailbox_low(MBOX_CPU),
            MAIL_FROM_HI => { self.mail_slice(ram); self.core.read_mailbox_high(MBOX_DSP) }
            MAIL_FROM_LO => self.core.read_mailbox_low(MBOX_DSP),
            CONTROL => self.control_value(now),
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
            MAIL_TO_HI => self.core.write_mailbox_high(MBOX_CPU, v),
            MAIL_TO_LO => {
                self.core.write_mailbox_low(MBOX_CPU, v);
                self.mails_to += 1;
            }
            CONTROL => {
                // the DSP's side (Dolphin's LLE WriteControlRegister)
                let mut cv = v;
                if cv & CR_RESET != 0 {
                    self.core.reset();
                    cv &= !CR_RESET;
                }
                if self.core.control_reg & CR_INIT != 0 && cv & CR_INIT == 0 {
                    self.core.pc = 0;
                    self.core.with_ram(ram, |c| c.load_init_code());
                    cv &= !CR_INIT;
                    cv |= CR_INIT_CODE;
                    self.core.init_code_clear = now + INIT_CODE_CYCLES;
                }
                self.core.control_reg = cv;
                if v & CR_EXTERNAL_INT != 0 {
                    self.core.check_external_interrupt();
                    self.core.check_exceptions();
                }
                let tmp = (v & !DSP_OWNED) | (self.control_value(now) & DSP_OWNED);
                if v & RESET != 0 { self.audio_control = 0; self.audio_due = None; }
                let keep = DSP_OWNED | 1 << 4 | 1 << 6 | 1 << 8;
                self.control = (self.control & !keep) | (tmp & keep);
                if tmp & INT_AID != 0 { self.control &= !INT_AID; }
                if tmp & INT_ARAM != 0 { self.control &= !INT_ARAM; }
                if tmp & INT_DSP != 0 { self.control &= !INT_DSP; }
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
        if to_ram { self.dma_log.push((mm as u32, count as u32)); }
        for k in 0..count {
            let (m, a) = ((mm + k) % ram.len(), ar + k);
            if a >= ARAM_SIZE { break; }
            if to_ram { ram[m] = self.core.aram[a] } else { self.core.aram[a] = ram[m] }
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

    /// At device-update time: the DSP runs, the ARAM DMA ends
    pub fn tick(&mut self, now: u64, ram: &mut [u8]) {
        self.slices(now, ram);
        self.finish_aram(now);
    }

    /// The next block of audio DMA's address
    pub fn audio_block(&self) -> u32 { self.audio_addr & 0x01FF_FFE0 }

    /// The RAM an ARAM DMA uses when the low half of its count is written as `v`: address,
    /// bytes, and whether RAM is written
    pub fn aram_block(&self, v: u16) -> (u32, u32, bool) {
        (self.ar_mm & 0x01FF_FFFF, (self.ar_cnt & 0x7FFF_0000) | v as u32, self.ar_cnt & 0x8000_0000 != 0)
    }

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
