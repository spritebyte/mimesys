//! The EE's DMA controller: ten channels (VIF0, VIF1, GIF, IPU_FROM, IPU_TO, SIF0, SIF1,
//! SIF2, SPR_FROM, SPR_TO), normal and chain modes, D_STAT interrupts (INT1), CPCOND0.
//! From ps2tek's DMAC pages.
//!
//! Transfers run as soon as the channel starts (no bus timing yet), except the SIF0 one,
//! which waits for the IOP to fill its FIFO. IPU data is dropped until it exists
//! (a later stage); VIF0's / VIF1's words go to `vif0_out` / `vif1_out`; `gif_out` collects GIF quadwords for the GS (stage 3).
//!
//! SIF tags: in both directions the tag crossing the FIFO is a whole quadword, 4 words
//! (SIF1: the EE DMAtag's bits 64-127 with TTE, then 2 padding words, read by the IOP as
//! its tag; SIF0: the 4 words the IOP sends from TADR + 8, read here as the EE DMAtag,
//! low 64 bits). Two-word tags left the Sony BIOS's first SIF1 packet two words out.

use serde::{Deserialize, Serialize};

use super::hw::Sif;

pub const VIF0: usize = 0;
pub const VIF1: usize = 1;
pub const GIF: usize = 2;
pub const IPU_FROM: usize = 3;
pub const IPU_TO: usize = 4;
pub const SIF0: usize = 5;
pub const SIF1: usize = 6;
pub const SIF2: usize = 7;
pub const SPR_FROM: usize = 8;
pub const SPR_TO: usize = 9;

/// Each channel's register block (offset from 1000_0000)
const BASES: [u32; 10] = [0x8000, 0x9000, 0xA000, 0xB000, 0xB400, 0xC000, 0xC400, 0xC800, 0xD000, 0xD400];

const STR: u32 = 1 << 8;

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Channel {
    pub chcr: u32,
    pub madr: u32,
    pub qwc: u32,
    pub tadr: u32,
    pub asr: [u32; 2],
    pub sadr: u32,
    /// chain mode: the last tag ends the transfer once QWC is done
    tag_end: bool,
    /// MFIFO drain: the data being sent lies in the ring buffer (wraps there)
    #[serde(default)]
    ring_data: bool,
    /// VIF1 source transfers: quadwords moved since the start, and the end still to come
    /// (`end_in` EE cycles; see `finish_later`)
    #[serde(default)]
    moved: u32,
    #[serde(default)]
    end_wait: bool,
    #[serde(default)]
    end_in: u32,
}

/// Words the SIF FIFO holds towards the IOP (`PS2_SIF1_FIFO`, 0 = no limit as before
/// 0359): EE SIF1 only moves data while there's room, so a transfer bigger than the FIFO
/// stays running until the IOP has taken most of it. Okami starts a SIF1 transfer and
/// then waits for sceSifDmaStat to say it's queued or in progress (>= 0); a transfer
/// that had already ended (-1) kept it waiting forever.
pub(crate) fn sif1_fifo_words() -> usize {
    static C: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *C.get_or_init(|| match std::env::var("PS2_SIF1_FIFO").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(128usize) {
        0 => usize::MAX,
        n => n,
    })
}

/// VIF1's DMA waits while the VIF is blocked (`PS2_VIF1_WAIT=0`: it doesn't, as before 0364)
pub fn vif1_waits_for_vif() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_VIF1_WAIT").map_or(true, |v| v.trim() != "0"))
}

/// VIF0's DMA waits for the VIF the same way (`PS2_VIF0_WAIT=0`: it doesn't, before 0441)
pub fn vif0_waits_for_vif() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_VIF0_WAIT").map_or(true, |v| v.trim() != "0"))
}

/// The MFIFO drain also waits for a tag's data SPR_FROM hasn't written yet
/// (`PS2_MFIFO_DATA_WAIT=0`: only for tags, before 0442)
fn mfifo_data_wait() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_MFIFO_DATA_WAIT").map_or(true, |v| v.trim() != "0"))
}

fn end_restart_on() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_DMA_END_RESTART").map_or(true, |v| v.trim() != "0"))
}

/// MFIFO drain: a CNT tag's TADR follows MADR through its data (`PS2_MFIFO_TADR_FOLLOW=0`:
/// TADR jumps past the data at the tag, as before 0445)
fn mfifo_tadr_follow() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_MFIFO_TADR_FOLLOW").map_or(true, |v| v.trim() != "0"))
}

/// EE cycles a VIF1 quadword takes to reach its device (`PS2_DMA_END`, 0 = the
/// transfer ends at once as before)
fn end_cost() -> u32 {
    static C: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_DMA_END").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1))
}

#[derive(Serialize, Deserialize)]
pub struct Dmac {
    pub ch: [Channel; 10],
    pub ctrl: u32,
    pub stat: u32,
    pub pcr: u32,
    pub sqwc: u32,
    pub rbsr: u32,
    pub rbor: u32,
    pub stadr: u32,
    /// D_ENABLER / D_ENABLEW (bit 16: everything held)
    pub enable: u32,
    /// GIF PATH3 quadwords for the GS
    #[serde(skip)]
    pub gif_out: Vec<u128>,
    /// debugging (PS2_GS_XFER): EE source address of each `gif_out` quadword
    #[serde(skip)]
    pub gif_src: Vec<u32>,
    /// words for VIF0's / VIF1's command streams
    #[serde(skip)]
    pub vif0_out: Vec<u32>,
    #[serde(skip)]
    pub vif1_out: Vec<u32>,
    /// debugging (PS2_VU1_SRC): the EE address each vif1_out word was read from (MAX: a tag)
    pub vif1_src: Vec<u32>,
    /// debugging: transfers finished per channel
    #[serde(skip)]
    pub done: [u64; 10],
    /// MFIFO: the drain channel caught up with SPR_FROM (D_STAT MEIS raised once)
    #[serde(default)]
    mfifo_empty: bool,
    /// PATH3 masked (GIF_MODE M3R, VIF1 MSKPATH3) or paused (GIF_CTRL PSE): the GIF
    /// channel waits
    #[serde(default)]
    pub gif_hold: bool,
    /// PATH3 just unmasked by the VIF: send the GIF channel's data up to the end of one
    /// GS packet (EOP) even if it's masked again, then stop
    #[serde(default)]
    pub gif_one_packet: bool,
    /// GIFtag parsing of what the channel sends: quadwords left in the current tag's data,
    /// that tag's EOP, and "a packet just ended" (stop for `gif_one_packet`)
    #[serde(default)]
    gif_left: u32,
    #[serde(default)]
    gif_eop: bool,
    #[serde(default)]
    gif_stop: bool,
    /// VIF1 can't take data now (`Vif::blocked`, set before each step): the VIF1 channel
    /// moves nothing and doesn't end until it can. Before, VIF1's chain ran into a backlog
    /// and ended at once; Bully then started the next frame's PATH3 texture uploads while
    /// the frame's last draws still waited in the VIF (at a FLUSHA): wrong textures
    #[serde(skip)]
    pub vif1_blocked: bool,
    /// quadwords VIF1 may still move this step while the VIF is blocked (its 16-qw FIFO's
    /// free room); `u32::MAX`: no limit
    #[serde(skip, default = "no_limit")]
    pub vif1_room: u32,
    /// VIF1 quadwords (tags included) the bus lets through before the next tick
    /// (`vif1_rate`); u32::MAX: no limit
    #[serde(skip, default = "no_limit")]
    pub vif1_credit: u32,
    /// VIF1 stopped at a tag whose VIF code has the I bit: while the VIF is blocked the
    /// channel doesn't fill its FIFO either (as PCSX2: Driver 3's next REF is a buffer
    /// slot the stall's handler is about to refill)
    #[serde(skip)]
    pub vif1_hold: bool,
    /// The same three for VIF0 (8-qw FIFO). Hitman: Blood Money's loader sends a VIF0
    /// chain of VU0 jobs with an I-bit FLUSHE after each; its one handler (DMAC channel 0
    /// and INTC VIF0) restarts a stalled VIF, and only a call that finds the VIF not
    /// stalled marks the chain done. Our chain ended as soon as it started, so the DMA
    /// end's call came at the first stall and the game waited forever after the intro
    #[serde(skip)]
    pub vif0_blocked: bool,
    #[serde(skip, default = "no_limit")]
    pub vif0_room: u32,
    #[serde(skip)]
    pub vif0_hold: bool,
}

impl Default for Dmac {
    fn default() -> Self {
        Self { ch: Default::default(), ctrl: 0, stat: 0, pcr: 0, sqwc: 0, rbsr: 0, rbor: 0, stadr: 0,
            enable: 0x1201, gif_out: Vec::new(), gif_src: Vec::new(), vif0_out: Vec::new(), vif1_out: Vec::new(), vif1_src: Vec::new(), done: [0; 10], mfifo_empty: false, gif_hold: false, gif_one_packet: false, gif_left: 0, gif_eop: false, gif_stop: false, vif1_blocked: false, vif1_room: u32::MAX, vif1_credit: u32::MAX, vif1_hold: false, vif0_blocked: false, vif0_room: u32::MAX, vif0_hold: false }
    }
}

/// RAM or (bit 31) the scratchpad
/// The VU memories DMA can reach at 1100_0000 (VU0 micro / data 1100_0000 / 1100_4000,
/// VU1 1100_8000 / 1100_C000), set by `set_vu_mem` around `Dmac::step`: (pointer, length)
/// each, 0 when not reachable now (VU1 while it runs on its own thread)
thread_local! {
    static VU_MEM: std::cell::Cell<[(usize, usize); 4]> = const { std::cell::Cell::new([(0, 0); 4]) };
    static VU_CODE_WRITTEN: std::cell::Cell<[bool; 2]> = const { std::cell::Cell::new([false; 2]) };
}

/// Let DMA reach these VU memories (VU1's only if given) until `clear_vu_mem`. Silent
/// Hill 2 / 3 and Bully copy VU0's transformed vertices into the scratchpad with SPR_TO
/// from 1100_4920; reading main RAM there instead gave zeros / garbage vertices.
pub fn set_vu_mem(vu0_code: &mut [u8], vu0_data: &mut [u8], vu1: Option<(&mut [u8], &mut [u8])>) {
    let p = |m: &mut [u8]| (m.as_mut_ptr() as usize, m.len());
    let (c1, d1) = match vu1 { Some((c, d)) => (p(c), p(d)), None => ((0, 0), (0, 0)) };
    VU_MEM.with(|v| v.set([p(vu0_code), p(vu0_data), c1, d1]));
}

pub fn clear_vu_mem() { VU_MEM.with(|v| v.set([(0, 0); 4])); }

/// Micro memory DMA wrote since the last call (VU0, VU1): their JITs must look again
pub fn take_vu_code_written() -> [bool; 2] { VU_CODE_WRITTEN.with(|v| v.replace([false; 2])) }

/// A VU memory quadword's place for DMA address `a` (1100_0000..1100_FFFF), if reachable
fn vu_slot(a: u32) -> Option<(*mut u8, usize)> {
    if a & 0x8000_0000 != 0 || a & 0x1FFF_0000 != 0x1100_0000 { return None; }
    let k = (a >> 14 & 3) as usize;
    let (ptr, len) = VU_MEM.with(|v| v.get())[k];
    if ptr == 0 || len < 16 { return None; }
    Some((ptr as *mut u8, (a as usize & 0x3FF0) & (len - 1)))
}

fn mem_read(ram: &[u8], spr: &[u8], a: u32) -> u128 {
    if let Some((p, o)) = vu_slot(a) {
        // SAFETY: set_vu_mem's slices outlive the step that uses them; o + 16 <= len
        return u128::from_le_bytes(unsafe { std::slice::from_raw_parts(p.add(o), 16) }.try_into().unwrap());
    }
    if a & 0x8000_0000 != 0 {
        let o = (a & 0x3FF0) as usize;
        u128::from_le_bytes(spr[o..o + 16].try_into().unwrap())
    } else {
        let o = (a & 0x01FF_FFF0) as usize;
        u128::from_le_bytes(ram[o..o + 16].try_into().unwrap())
    }
}

/// Debugging: PS2_DMA_WATCH=addr,addr,... (hex, physical; a quadword each) logs every
/// DMA write there with its channel, in the watch section of the report. The JIT stays on
/// (PS2_WATCH turns it off: use that for EE stores)
pub fn dma_watch() -> &'static [u32] {
    static W: std::sync::OnceLock<Vec<u32>> = std::sync::OnceLock::new();
    W.get_or_init(|| std::env::var("PS2_DMA_WATCH").map(|v| v.split(',')
        .filter_map(|x| u32::from_str_radix(x.trim().trim_start_matches("0x"), 16).ok())
        .map(|a| a & 0x01FF_FFF0).collect()).unwrap_or_default())
}

/// The channel whose write `mem_write` is doing (for PS2_DMA_WATCH)
static WCH: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(usize::MAX);
/// The IOP address of the SIF0 quadword being written (for PS2_DMA_WATCH)
static SIF0_SRC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);
fn wch(n: usize) { if !dma_watch().is_empty() { WCH.store(n, std::sync::atomic::Ordering::Relaxed); } }

/// PS2_VIF_TAG_IBIT=0: a VIF channel runs on past a tag whose VIF code has the I bit
fn tag_ibit_stop() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_VIF_TAG_IBIT").map_or(true, |v| v.trim() != "0"))
}

fn mem_write(ram: &mut [u8], spr: &mut [u8], a: u32, v: u128) {
    if let Some((p, o)) = vu_slot(a) {
        // SAFETY: as in mem_read
        unsafe { std::slice::from_raw_parts_mut(p.add(o), 16) }.copy_from_slice(&v.to_le_bytes());
        if a & 0x4000 == 0 { VU_CODE_WRITTEN.with(|w| { let mut x = w.get(); x[(a >> 15 & 1) as usize] = true; w.set(x); }); }
        return;
    }
    if a & 0x8000_0000 != 0 {
        let o = (a & 0x3FF0) as usize;
        spr[o..o + 16].copy_from_slice(&v.to_le_bytes());
    } else {
        let o = (a & 0x01FF_FFF0) as usize;
        if crate::common::cpu::r5900::watch_hit(o as u32, 16) && crate::common::cpu::r5900::watch_note() {
            crate::common::cpu::r5900::watch_log(format!("DMA write [{:08X}] = {:032X}", o, v));
            if crate::common::cpu::r5900::tl_on() { crate::common::cpu::r5900::tl(&format!("DMA write [{:08X}] = {:032X}", o, v)); }
        }
        if !dma_watch().is_empty() && dma_watch().contains(&(o as u32)) {
            let n = WCH.load(std::sync::atomic::Ordering::Relaxed);
            let old = u128::from_le_bytes(ram[o..o + 16].try_into().unwrap());
            let from = if n == SIF0 {
                let s = SIF0_SRC.load(std::sync::atomic::Ordering::Relaxed);
                if s == u32::MAX { String::new() } else {
                    let w = |k: u32| super::iop_dma::iop_wr_desc(s + 4 * k);
                    format!(" from IOP {s:06X} (last written by {} / {} / {} / {})", w(0), w(1), w(2), w(3))
                }
            } else { String::new() };
            crate::common::cpu::r5900::watch_log(format!("{} DMA write [{:08X}] = {:032X} (was {:032X}){from}",
                CH_NAMES.get(n).copied().unwrap_or("?"), o, v, old));
        }
        crate::common::cpu::r5900::wr_note(o as u32, 0, 0, crate::common::cpu::r5900::WR_DMA);
        crate::common::cpu::r5900::jit::note_write(o as u32);
        ram[o..o + 16].copy_from_slice(&v.to_le_bytes());
    }
}

const CH_NAMES: [&str; 10] = ["VIF0", "VIF1", "GIF", "IPU_FROM", "IPU_TO", "SIF0", "SIF1", "SIF2", "SPR_FROM", "SPR_TO"];

impl Dmac {
    pub fn read(&self, off: u32) -> u32 {
        match off {
            0xE000 => self.ctrl,
            0xE010 => self.stat,
            0xE020 => self.pcr,
            0xE030 => self.sqwc,
            0xE040 => self.rbsr,
            0xE050 => self.rbor,
            0xE060 => self.stadr,
            _ => match BASES.iter().position(|&b| off & !0xFF == b) {
                Some(n) => {
                    let c = &self.ch[n];
                    match off & 0xF0 {
                        0x00 => c.chcr,
                        0x10 => c.madr,
                        0x20 => c.qwc,
                        0x30 => c.tadr,
                        0x40 => c.asr[0],
                        0x50 => c.asr[1],
                        0x80 => c.sadr,
                        _ => 0,
                    }
                }
                None => 0,
            },
        }
    }

    pub fn write(&mut self, off: u32, v: u32, mask: u32) {
        match off {
            0xE000 => self.ctrl = v,
            0xE010 => {
                // status bits clear on 1, mask bits toggle on 1
                let v = v & mask;
                let was = self.stat;
                self.stat &= !(v & 0xE3FF);
                self.stat ^= v & 0x63FF_0000;
                if v & !0xE0 != 0 && crate::common::cpu::r5900::tl_on() {
                    let pc = crate::common::cpu::r5900::NOW_PC.load(std::sync::atomic::Ordering::Relaxed);
                    crate::common::cpu::r5900::tl(&format!("EE writes D_STAT {v:08X} (pc {pc:08X}): {was:08X} -> {:08X}", self.stat));
                }
            }
            0xE020 => self.pcr = v,
            0xE030 => self.sqwc = v,
            0xE040 => self.rbsr = v,
            0xE050 => self.rbor = v,
            0xE060 => self.stadr = v,
            _ => if let Some(n) = BASES.iter().position(|&b| off & !0xFF == b) {
                if off & 0xF0 <= 0x30 && !(SIF0..=SIF2).contains(&n) && crate::common::cpu::r5900::tl_on() {
                    let reg = ["CHCR", "MADR", "QWC", "TADR"][(off >> 4 & 3) as usize];
                    let pc = crate::common::cpu::r5900::NOW_PC.load(std::sync::atomic::Ordering::Relaxed);
                    crate::common::cpu::r5900::tl(&format!("EE writes {} {reg} = {:08X} (pc {pc:08X}; CHCR was {:08X})",
                        CH_NAMES[n], v & mask, self.ch[n].chcr));
                }
                // A transfer that has moved all its data and only waits to end (`finish_later`)
                // ends now when the EE starts the channel again (`PS2_DMA_END_RESTART=0`: the
                // start was ignored, as for a running channel). Soul Calibur II restarts VIF1
                // past each END tag once both paths' SIGNALs came in, ~1500 cycles after the
                // END tag's data: the start was dropped, the old transfer ended later, and
                // the rest of the frame (the character select menu) was never sent
                if off & 0xF0 == 0 && self.ch[n].chcr & STR != 0 && self.ch[n].end_wait
                    && mask & STR != 0 && v & STR != 0 && end_restart_on() {
                    self.ch[n].end_wait = false;
                    self.finish(n);
                }
                let c = &mut self.ch[n];
                let merge = |old: u32| (old & !mask) | (v & mask);
                match off & 0xF0 {
                    // A running channel's CHCR only takes STR = 0 (it stops; mode, direction,
                    // tag stay), other writes are ignored (EE manual: "fields other than STR
                    // can only be written when the DMA is stopped"; PCSX2 does the same).
                    // libmpeg pauses IPU_TO with CHCR = 1, saves CHCR, and resumes with
                    // saved | STR: it must read back chain mode, else the resumed transfer
                    // is normal mode and the rest of the chain is lost (Baldur's Gate:
                    // Dark Alliance's logo movie stopped mid-picture).
                    0x00 if c.chcr & STR != 0 => {
                        if mask & STR != 0 && v & STR == 0 { c.chcr &= !STR; c.end_wait = false; }
                    }
                    0x00 => {
                        let was = c.chcr & STR;
                        c.chcr = merge(c.chcr);
                        if was == 0 && c.chcr & STR != 0 {
                            crate::common::cpu::r5900::request_slice_break();
                            c.moved = 0;
                            c.end_wait = false;
                            // a chain resuming with QWC left: the TAG field's ID decides
                            // (destination chain, SIF0 / SPR_FROM: ID 0 is CNTS, only END ends)
                            let id = c.chcr >> 28 & 7;
                            let ends = if n == SIF0 || n == SPR_FROM { id == 7 } else { id == 0 || id == 7 };
                            c.tag_end = c.chcr >> 2 & 1 == 1 && c.qwc > 0 && ends;
                            if c.chcr >> 2 & 1 == 1 && c.qwc == 0 { c.tag_end = false; }
                        }
                    }
                    0x10 => c.madr = merge(c.madr) & !0xF,
                    0x20 => c.qwc = merge(c.qwc) & 0xFFFF,
                    0x30 => c.tadr = merge(c.tadr) & !0xF,
                    0x40 => c.asr[0] = merge(c.asr[0]) & !0xF,
                    0x50 => c.asr[1] = merge(c.asr[1]) & !0xF,
                    0x80 => c.sadr = merge(c.sadr) & 0x3FF0,
                    _ => {}
                }
            },
        }
    }

    /// INT1 for the EE
    pub fn int1(&self) -> bool {
        let s = self.stat;
        (s & 0x3FF & (s >> 16)) != 0 || (s >> 13 & 1 != 0 && s >> 29 & 1 != 0) || (s >> 14 & 1 != 0 && s >> 30 & 1 != 0) || s >> 15 & 1 != 0
    }

    /// BC0F / BC0T: every channel picked in D_PCR has finished
    pub fn cpcond0(&self) -> bool { (!self.pcr | self.stat) & 0x3FF == 0x3FF }

    /// A VIF1 transfer has moved its data: it ends (STR off, D_STAT, interrupt)
    /// `64 + moved * end_cost()` EE cycles later, not at once. Our DMA moves a whole
    /// transfer in one go, right after the EE starts it; Digimon World Data Squad's flip
    /// thread starts VIF1, then marks the buffer as shown, and the VIF1 end handler frees
    /// the shown buffer: ending at once came before the mark, so no buffer was ever freed
    /// again (black screen).
    /// Each tick: VIF1's bus credit grows by `ee` cycles' worth (none kept while it's idle)
    pub fn vif1_credit_tick(&mut self, ee: u32) {
        let r = vif1_rate();
        if r == 0 { self.vif1_credit = u32::MAX; return; }
        if self.ch[VIF1].chcr & STR == 0 { self.vif1_credit = 0; return; }
        let c = if self.vif1_credit == u32::MAX { 0 } else { self.vif1_credit };
        self.vif1_credit = (c + ee / r).min(1024);
    }

    fn finish_later(&mut self, n: usize) {
        let k = end_cost();
        // VIF0: ends once the VIF has taken its data (`end_tick`), no extra delay
        if n == VIF0 && vif0_waits_for_vif() {
            let c = &mut self.ch[n];
            c.end_wait = true;
            c.end_in = 0;
            return;
        }
        // (only VIF1: PATH3's end gates VIF1's FLUSHA / MSKPATH3 waits, left as they were)
        if k == 0 || n != VIF1 { self.finish(n); return; }
        let c = &mut self.ch[n];
        c.end_wait = true;
        // (with the bus rate the moving took its time already)
        c.end_in = if vif1_rate() > 0 { 64 } else { 64u32.saturating_add(c.moved.saturating_mul(k)) };
    }

    /// Time passing for transfers waiting to end (`finish_later`)
    pub fn end_tick(&mut self, ee: u32) {
        let c = &mut self.ch[VIF0];
        if c.end_wait && !self.vif0_blocked {
            c.end_wait = false;
            if c.chcr & STR != 0 { self.finish(VIF0); }
        }
        let c = &mut self.ch[VIF1];
        if !c.end_wait { return; }
        c.end_in = c.end_in.saturating_sub(ee);
        if c.end_in == 0 && !self.vif1_blocked {
            c.end_wait = false;
            if c.chcr & STR != 0 { self.finish(VIF1); }
        }
    }

    /// A VIF1 transfer that has moved its data but not ended yet
    pub fn ending(&self, n: usize) -> bool { self.ch[n].end_wait }

    fn finish(&mut self, n: usize) {
        self.ch[n].chcr &= !STR;
        self.stat |= 1 << n;
        if !(SIF0..=SIF2).contains(&n) && crate::common::cpu::r5900::tl_on() {
            crate::common::cpu::r5900::tl(&format!("DMA {} ends: D_STAT {:08X}", CH_NAMES[n], self.stat));
        }
        self.done[n] += 1;
    }

    /// VIF1 running towards memory (CHCR DIR 0): the GS's local -> host data
    pub fn vif1_from_gs(&mut self, ram: &mut [u8], spr: &mut [u8], src: &mut std::collections::VecDeque<u128>) {
        if self.ctrl & 1 == 0 || self.enable & 0x1_0000 != 0 { return; }
        let c = &mut self.ch[VIF1];
        if c.chcr & STR == 0 || c.chcr & 1 != 0 { return; }
        // (it waits for the GS's data, as the hardware does: the GS may get the
        // transfer's TRXDIR after the channel starts)
        while c.qwc > 0 {
            let Some(q) = src.pop_front() else { return };
            wch(VIF1);
            mem_write(ram, spr, c.madr, q);
            c.madr = c.madr.wrapping_add(16);
            c.qwc -= 1;
        }
        self.finish(VIF1);
    }

    /// Move data on every running channel
    pub fn step(&mut self, ram: &mut [u8], spr: &mut [u8], sif: &mut Sif) {
        if self.ctrl & 1 == 0 || self.enable & 0x1_0000 != 0 { return; }
        for n in 0..10 {
            if self.ch[n].chcr & STR == 0 || self.ch[n].end_wait { continue; }
            match n {
                SIF0 => self.sif0(ram, spr, sif),
                SPR_FROM => self.spr_from(ram, spr),
                IPU_FROM | IPU_TO | SIF2 => {}
                VIF1 if self.ch[n].chcr & 1 == 0 || self.vif1_blocked => {}
                VIF0 if self.vif0_blocked => {}
                GIF if self.gif_hold && !self.gif_one_packet => {}
                VIF1 | GIF if self.mfifo_drain() == Some(n) && self.ch[n].chcr >> 2 & 1 == 1 => self.mfifo(n, ram, spr, sif),
                _ => self.source(n, ram, spr, sif),
            }
        }
    }

    /// Only SIF0 (new IOP data for the EE, later in the same tick). The other channels
    /// wait for the next `step`: a GIF channel that just sent its one unmasked PATH3
    /// packet must not go on before the VIF has had its turn to mask PATH3 again.
    pub fn step_sif0(&mut self, ram: &mut [u8], spr: &mut [u8], sif: &mut Sif) {
        if self.ctrl & 1 == 0 || self.enable & 0x1_0000 != 0 { return; }
        if self.ch[SIF0].chcr & STR == 0 || self.ch[SIF0].end_wait { return; }
        self.sif0(ram, spr, sif);
    }

    /// A channel reading memory (normal or source chain) into its device
    fn source(&mut self, n: usize, ram: &mut [u8], spr: &mut [u8], sif: &mut Sif) {
        // MOD 1 is chain; the undefined MOD 3 also runs as chain (FF12 starts its MFIFO
        // drain, VIF1, with CHCR 14D: as a normal transfer it ended at once with QWC 0)
        let chain = self.ch[n].chcr >> 2 & 1 == 1;
        // interleave (SPR_TO, MOD 2): TQWC quadwords, then skip SQWC in memory
        let inter = n == SPR_TO && self.ch[n].chcr >> 2 & 3 == 2;
        let (tqwc, sqwc) = (self.sqwc >> 16 & 0xFF, self.sqwc & 0xFF);
        let mut run = 0;
        let mut guard = 0;
        loop {
            // the data: VIF0 / VIF1 from RAM in one copy as far as the FIFO room and the
            // bus credit allow (`bulk_on`), else a quadword at a time
            if (n == VIF1 || n == VIF0) && !inter && bulk_on() && self.ch[n].qwc > 0 {
                let a = self.ch[n].madr;
                let plain = a & 0x8000_0000 == 0 && a & 0x1E00_0000 == 0;
                if plain {
                    let o = (a & 0x01FF_FFF0) as usize;
                    let mut k = (self.ch[n].qwc as usize).min((ram.len() - o) / 16);
                    let room = if n == VIF1 { self.vif1_room } else { self.vif0_room };
                    if room != u32::MAX { k = k.min(room as usize); }
                    if n == VIF1 && self.vif1_credit != u32::MAX { k = k.min(self.vif1_credit as usize); }
                    if k > 0 {
                        let out = if n == VIF1 { &mut self.vif1_out } else { &mut self.vif0_out };
                        extend_words(out, &ram[o..o + 16 * k]);
                        super::cstat::note(super::cstat::DMA_VIF, 16 * k);
                        if room != u32::MAX { if n == VIF1 { self.vif1_room -= k as u32 } else { self.vif0_room -= k as u32 } }
                        if n == VIF1 && self.vif1_credit != u32::MAX { self.vif1_credit -= k as u32; }
                        let c = &mut self.ch[n];
                        c.madr = c.madr.wrapping_add(16 * k as u32);
                        c.qwc -= k as u32;
                        c.moved = c.moved.wrapping_add(k as u32);
                        guard += k;
                    }
                }
            }
            // SPR_TO from RAM: runs copied at once (up to the scratchpad's wrap, an
            // interleave run's end) (`spr_bulk_on`)
            if n == SPR_TO && spr_bulk_on() {
                while self.ch[n].qwc > 0 {
                    let c = &mut self.ch[n];
                    if c.madr & 0x8000_0000 != 0 || c.madr & 0x1E00_0000 != 0 { break; }
                    let o = (c.madr & 0x01FF_FFF0) as usize;
                    let mut k = (c.qwc as usize).min((ram.len() - o) / 16).min((0x4000 - c.sadr as usize) / 16);
                    if inter { k = k.min((tqwc - run) as usize); }
                    if k == 0 { break; }
                    let s0 = c.sadr as usize;
                    spr[s0..s0 + 16 * k].copy_from_slice(&ram[o..o + 16 * k]);
                    super::cstat::note(super::cstat::SPR_TO, 16 * k);
                    c.sadr = (c.sadr + 16 * k as u32) & 0x3FF0;
                    c.madr = c.madr.wrapping_add(16 * k as u32);
                    c.qwc -= k as u32;
                    c.moved = c.moved.wrapping_add(k as u32);
                    if inter {
                        run += k as u32;
                        if run == tqwc { run = 0; c.madr = c.madr.wrapping_add(sqwc * 16); }
                    }
                    guard += k;
                }
            }
            while self.ch[n].qwc > 0 {
                // SIF1 waits while the SIF FIFO is full (the IOP's SIF1 channel drains it)
                if n == SIF1 && sif.fifo1.len() >= sif1_fifo_words() { return; }
                // VIF1 into a blocked VIF: only what fits in its FIFO
                if n == VIF1 && self.vif1_room != u32::MAX {
                    if self.vif1_room == 0 { return; }
                    self.vif1_room -= 1;
                }
                if n == VIF0 && self.vif0_room != u32::MAX {
                    if self.vif0_room == 0 { return; }
                    self.vif0_room -= 1;
                }
                // VIF1 at the bus's pace
                if n == VIF1 && self.vif1_credit != u32::MAX {
                    if self.vif1_credit == 0 { return; }
                    self.vif1_credit -= 1;
                }
                let a = self.ch[n].madr;
                let q = mem_read(ram, spr, a);
                if (n == VIF1 || n == GIF) && crate::common::cpu::r5900::tl_on()
                    && crate::common::cpu::r5900::watch_hit(a & 0x1FFF_FFFF, 16) {
                    crate::common::cpu::r5900::tl(&format!("{} DMA reads [{a:08X}] = {q:032X}", if n == VIF1 { "VIF1" } else { "GIF" }));
                }
                if (n == VIF1 || n == GIF) && crate::common::cpu::r5900::value_trace().is_some() {
                    let t = self.ch[n].tadr;
                    crate::common::cpu::r5900::value_trace_note(q as u32, || format!("{} DMA reads [{a:08X}] = {q:032X} (TADR {t:08X})", if n == VIF1 { "VIF1" } else { "GIF" }));
                }
                self.sink(n, q, ram, spr, sif);
                let c = &mut self.ch[n];
                c.madr = c.madr.wrapping_add(16);
                c.qwc -= 1;
                c.moved = c.moved.wrapping_add(1);
                if inter {
                    run += 1;
                    if run == tqwc { run = 0; c.madr = c.madr.wrapping_add(sqwc * 16); }
                }
                guard += 1;
                if guard > 0x10_0000 { return; }
                // one PATH3 packet sent while masked: stop here (unless that was the end)
                if self.gif_stop && !(self.ch[n].qwc == 0 && (!chain || self.ch[n].tag_end)) {
                    self.gif_stop = false;
                    return;
                }
            }
            self.gif_stop = false;
            if !chain || self.ch[n].tag_end { self.finish_later(n); return; }
            // the next tag (a bus quadword too)
            if n == VIF1 && self.vif1_credit != u32::MAX {
                if self.vif1_credit == 0 { return; }
                self.vif1_credit -= 1;
            }
            let c = &mut self.ch[n];
            let tag = mem_read(ram, spr, c.tadr);
            let lo = tag as u64;
            c.chcr = (c.chcr & 0xFFFF) | ((lo as u32) & 0xFFFF_0000);
            c.qwc = (lo & 0xFFFF) as u32;
            let id = (lo >> 28 & 7) as u32;
            let irq = lo >> 31 & 1 != 0;
            let addr = (lo >> 32) as u32 & 0xFFFF_FFF0;
            let tadr = c.tadr;
            let asp = c.chcr >> 4 & 3;
            if (n == VIF1 || n == GIF) && crate::common::cpu::r5900::tl_on() {
                let ids = ["refe", "cnt", "next", "ref", "refs", "call", "ret", "end"];
                crate::common::cpu::r5900::tl(&format!("{} tag at {tadr:08X}: {} addr {addr:08X} qwc {} | {:016X}",
                    if n == VIF1 { "VIF1" } else { "GIF" }, ids[id as usize], lo & 0xFFFF, (tag >> 64) as u64));
            }
            // source tracking: a REF tag whose data the game never wrote (GoW II's bone
            // palettes): who built the tag
            if n == VIF1 && matches!(id, 0 | 3 | 4) && addr & 0x8000_0000 == 0 && c.qwc >= 4
                && crate::common::cpu::r5900::src_track() && crate::common::cpu::r5900::wr_untouched(addr) {
                use std::sync::atomic::{AtomicU32, Ordering};
                static HITS: AtomicU32 = AtomicU32::new(0);
                let k = HITS.fetch_add(1, Ordering::Relaxed) + 1;
                let ta = if tadr & 0x8000_0000 != 0 { 0x8000_0000 | tadr & 0x3FF0 } else { tadr & 0x01FF_FFF0 };
                let w = crate::common::cpu::r5900::wr_get(ta);
                // one line per (tag writer pc, qwc)
                let key = (w >> 32) as u32 ^ (lo as u32 & 0xFFFF) << 20;
                let place = if ta & 0x8000_0000 != 0 { format!("scratchpad {:04X}", ta & 0x3FF0) } else { format!("{ta:08X}") };
                let wt = crate::common::cpu::r5900::wr_describe(ta);
                crate::common::cpu::r5900::ref_log(key, format!(
                    "tag at {place} = {:016X} {:016X}: ref to {addr:08X} qwc {} ({}) | tag {} | hit #{k}",
                    lo, (tag >> 64) as u64, lo & 0xFFFF, crate::common::cpu::r5900::wr_describe(addr), wt));
            }
            let mut end = false;
            match id {
                0 => { c.madr = addr; c.tadr = tadr + 16; end = true; }                  // refe
                1 => { c.madr = tadr + 16; c.tadr = c.madr + c.qwc * 16; }               // cnt
                2 => { c.madr = tadr + 16; c.tadr = addr; }                              // next
                3 | 4 => { c.madr = addr; c.tadr = tadr + 16; }                          // ref / refs
                5 => {                                                                    // call
                    c.madr = tadr + 16;
                    if asp < 2 { c.asr[asp as usize] = c.madr + c.qwc * 16; }
                    c.tadr = addr;
                    c.chcr = (c.chcr & !0x30) | ((asp + 1).min(2) << 4);
                }
                6 => {                                                                    // ret
                    c.madr = tadr + 16;
                    if asp > 0 {
                        c.tadr = c.asr[asp as usize - 1];
                        c.chcr = (c.chcr & !0x30) | ((asp - 1) << 4);
                    } else {
                        end = true;
                    }
                }
                _ => { c.madr = tadr + 16; end = true; }                                 // end
            }
            if irq && c.chcr & (1 << 7) != 0 { end = true; }
            c.tag_end = end;
            // TTE: the tag's upper 64 bits go first
            if self.ch[n].chcr & (1 << 6) != 0 {
                if n == SPR_TO {
                    // the whole tag quadword lands in the scratchpad before its data (GTA3
                    // lays objects out after their tags and patches the tag IDs later)
                    self.sink(n, tag, ram, spr, sif);
                } else {
                    let hi = (tag >> 64) as u64;
                    self.sink_tag(n, hi, sif);
                    // a VIF code with the I bit in the tag: the VIF stalls on it, and the
                    // channel only goes on as far as the VIF's FIFO. Stop here so the VIF
                    // takes it (then `vif1_blocked` holds the channel). Driver 3's movie
                    // chain has NOP+I every 8 macroblocks: the handler refills the 8-slot
                    // buffer from the IPU before the next 8 REF uploads; running on read
                    // every slot of the picture before the first refill
                    // (a tag that ends the chain with no data is the transfer's end: it ends
                    // while the VIF stalls. Spy Hunter's chains end with END + I:FLUSHA and
                    // its VIF1 handler waits for the end before it clears the stall; held,
                    // every frame waited out libdma's 16 M-round timeout. `PS2_VIF_TAG_IBIT_END=0` old)
                    let ends_here = self.ch[n].tag_end && self.ch[n].qwc == 0 && ibit_end_on();
                    if (n == VIF1 || n == VIF0) && (hi as u32 >> 31 != 0 || hi >> 63 != 0) && tag_ibit_stop() && !ends_here {
                        if n == VIF1 { self.vif1_hold = true; } else { self.vif0_hold = true; }
                        return;
                    }
                }
            }
            guard += 1;
            if guard > 0x10_0000 { return; }
        }
    }

    fn sink(&mut self, n: usize, q: u128, ram: &mut [u8], spr: &mut [u8], sif: &mut Sif) {
        match n {
            SIF1 => for k in 0..4 { sif.fifo1.push_back((q >> (32 * k)) as u32); },
            SPR_TO => {
                let c = &mut self.ch[n];
                mem_write(ram, spr, 0x8000_0000 | c.sadr, q);
                c.sadr = (c.sadr + 16) & 0x3FF0;
            }
            GIF => {
                self.gif_out.push(q);
                if crate::common::cpu::r5900::src_track() { self.gif_src.push(self.ch[GIF].madr); }
                // follow the GIFtags to see where a packet ends
                let ended = if self.gif_left == 0 {
                    let lo = q as u64;
                    let (nloop, flg) = ((lo & 0x7FFF) as u32, (lo >> 58 & 3) as u32);
                    let nreg = match (lo >> 60) as u32 { 0 => 16, n => n };
                    self.gif_left = match flg { 0 => nloop * nreg, 1 => (nloop * nreg).div_ceil(2), _ => nloop };
                    self.gif_eop = lo >> 15 & 1 != 0;
                    self.gif_left == 0 && self.gif_eop
                } else {
                    self.gif_left -= 1;
                    self.gif_left == 0 && self.gif_eop
                };
                if ended && self.gif_one_packet {
                    self.gif_one_packet = false;
                    self.gif_stop = true;
                }
            }
            VIF0 => self.vif0_out.extend_from_slice(&[q as u32, (q >> 32) as u32, (q >> 64) as u32, (q >> 96) as u32]),
            VIF1 => {
                self.vif1_out.extend_from_slice(&[q as u32, (q >> 32) as u32, (q >> 64) as u32, (q >> 96) as u32]);
                if crate::common::cpu::r5900::src_track() {
                    let a = self.ch[VIF1].madr;
                    self.vif1_src.extend([a, a + 4, a + 8, a + 12]);
                }
            }
            _ => {}
        }
    }

    fn sink_tag(&mut self, n: usize, hi: u64, sif: &mut Sif) {
        // the SIF FIFO is a quadword wide on the EE's side: the tag's upper half travels as
        // a whole quadword (the IOP reads 4 words, using the first two)
        if n == SIF1 {
            sif.fifo1.extend([hi as u32, (hi >> 32) as u32, 0, 0]);
        }
        // VIF: the tag's upper two words are VIF codes
        if n == VIF0 { self.vif0_out.extend([hi as u32, (hi >> 32) as u32]); }
        if n == VIF1 {
            self.vif1_out.extend([hi as u32, (hi >> 32) as u32]);
            if crate::common::cpu::r5900::src_track() { self.vif1_src.extend([u32::MAX, u32::MAX]); }
        }
    }

    /// SIF0: destination chain, tags and data from the IOP through the FIFO
    fn sif0(&mut self, ram: &mut [u8], spr: &mut [u8], sif: &mut Sif) {
        loop {
            while self.ch[SIF0].qwc > 0 {
                if sif.fifo0.len() < 4 { return; }
                let mut q = 0u128;
                for k in 0..4 { q |= (sif.fifo0.pop_front().unwrap() as u128) << (32 * k); }
                if !sif.fifo0_src.is_empty() {
                    let s = sif.fifo0_src.pop_front().unwrap();
                    for _ in 1..4 { sif.fifo0_src.pop_front(); }
                    SIF0_SRC.store(s, std::sync::atomic::Ordering::Relaxed);
                }
                let c = &mut self.ch[SIF0];
                wch(SIF0);
                mem_write(ram, spr, c.madr, q);
                c.madr = c.madr.wrapping_add(16);
                c.qwc -= 1;
            }
            if self.ch[SIF0].tag_end { self.finish(SIF0); return; }
            // the tag is a whole quadword; its low 64 bits are the DMAtag
            if sif.fifo0.len() < 4 { return; }
            let lo = sif.fifo0.pop_front().unwrap() as u64 | (sif.fifo0.pop_front().unwrap() as u64) << 32;
            sif.fifo0.pop_front();
            sif.fifo0.pop_front();
            for _ in 0..4 { sif.fifo0_src.pop_front(); }
            let c = &mut self.ch[SIF0];
            c.chcr = (c.chcr & 0xFFFF) | ((lo as u32) & 0xFFFF_0000);
            c.qwc = (lo & 0xFFFF) as u32;
            c.madr = (lo >> 32) as u32 & 0xFFFF_FFF0;
            let id = lo >> 28 & 7;
            let irq = lo >> 31 & 1 != 0;
            c.tag_end = id == 7 || (irq && c.chcr & (1 << 7) != 0);
        }
    }

    /// SPR_FROM: scratchpad -> memory, normal, interleave (MOD 2) or destination chain
    /// (MOD 1: CNT / CNTS / END tags in the scratchpad, each followed by its data, ADDR
    /// = where in memory it goes). GoW II builds its skinning bone matrices in the
    /// scratchpad and sends them out this way; without chain mode they stayed zero
    fn spr_from(&mut self, ram: &mut [u8], spr: &mut [u8]) {
        let mfifo = self.mfifo_drain().is_some();
        let (rbor, rbsr) = (self.rbor, self.rbsr);
        // interleave (MOD 2): TQWC quadwords, then skip SQWC in memory (D_SQWC); the
        // scratchpad side is contiguous. MGS2's movies turn 16x16 macroblocks into lines so
        let inter = self.ch[SPR_FROM].chcr >> 2 & 3 == 2;
        let chain = self.ch[SPR_FROM].chcr >> 2 & 3 == 1;
        let (tqwc, sqwc) = (self.sqwc >> 16 & 0xFF, self.sqwc & 0xFF);
        let mut run = 0;
        let mut guard = 0u32;
        loop {
            let c = &mut self.ch[SPR_FROM];
            // to RAM: runs copied at once (up to the scratchpad's wrap, an interleave run's
            // end), the EE JIT told once a page (`spr_bulk_on`)
            if !mfifo && spr_bulk_on() {
                while c.qwc > 0 && c.madr & 0x8000_0000 == 0 && c.madr & 0x1E00_0000 == 0 {
                    let o = (c.madr & 0x01FF_FFF0) as usize;
                    let mut k = (c.qwc as usize).min((ram.len() - o) / 16).min((0x4000 - c.sadr as usize) / 16);
                    if inter { k = k.min((tqwc - run) as usize); }
                    if k == 0 { break; }
                    let s0 = c.sadr as usize;
                    ram[o..o + 16 * k].copy_from_slice(&spr[s0..s0 + 16 * k]);
                    super::cstat::note(super::cstat::SPR_FROM, 16 * k);
                    let mut p = o & !0xFFF;
                    while p < o + 16 * k { crate::common::cpu::r5900::jit::note_write(p as u32); p += 0x1000; }
                    c.sadr = (c.sadr + 16 * k as u32) & 0x3FF0;
                    c.madr = c.madr.wrapping_add(16 * k as u32);
                    c.qwc -= k as u32;
                    if inter {
                        run += k as u32;
                        if run == tqwc { run = 0; c.madr = c.madr.wrapping_add(sqwc * 16); }
                    }
                    guard += k as u32;
                }
            }
            while c.qwc > 0 {
                let q = mem_read(ram, spr, 0x8000_0000 | c.sadr);
                // MFIFO: SPR_FROM fills the ring buffer (RBOR + offset & RBSR)
                if mfifo { c.madr = rbor | (c.madr & rbsr); }
                wch(SPR_FROM);
                mem_write(ram, spr, c.madr & 0x7FFF_FFFF, q);
                // PS2_VU1_SRC: the copy keeps the scratchpad quadword's writer
                if crate::common::cpu::r5900::src_track() && c.madr & 0x8000_0000 == 0 {
                    let w = crate::common::cpu::r5900::wr_get(0x8000_0000 | c.sadr);
                    crate::common::cpu::r5900::wr_set_raw(c.madr & 0x01FF_FFF0, w & !3 | crate::common::cpu::r5900::WR_SPR_FROM);
                }
                c.sadr = (c.sadr + 16) & 0x3FF0;
                c.madr = c.madr.wrapping_add(16);
                if mfifo { c.madr = rbor | (c.madr & rbsr); }
                c.qwc -= 1;
                if inter {
                    run += 1;
                    if run == tqwc { run = 0; c.madr = c.madr.wrapping_add(sqwc * 16); }
                }
                guard += 1;
                if guard > 0x10_0000 { break; }
            }
            if !chain || c.tag_end || guard > 0x10_0000 { break; }
            // the next destination tag, read from the scratchpad at SADR
            let tag = mem_read(ram, spr, 0x8000_0000 | c.sadr);
            c.sadr = (c.sadr + 16) & 0x3FF0;
            let lo = tag as u64;
            c.chcr = (c.chcr & 0xFFFF) | ((lo as u32) & 0xFFFF_0000);
            c.qwc = (lo & 0xFFFF) as u32;
            c.madr = (lo >> 32) as u32 & 0xFFFF_FFF0;
            let id = lo >> 28 & 7;
            let irq = lo >> 31 & 1 != 0;
            c.tag_end = id == 7 || (irq && c.chcr & (1 << 7) != 0);
            guard += 1;
        }
        if mfifo { self.mfifo_empty = false; }
        self.finish(SPR_FROM);
    }

    /// IPU_TO (channel 4): the next quadword for the IPU's input FIFO (normal or source
    /// chain); the channel ends as soon as its last quadword goes
    pub fn ipu_to_pull(&mut self, ram: &mut [u8], spr: &mut [u8]) -> Option<u128> {
        if self.ctrl & 1 == 0 || self.enable & 0x1_0000 != 0 { return None; }
        let n = IPU_TO;
        if self.ch[n].chcr & STR == 0 { return None; }
        let chain = self.ch[n].chcr >> 2 & 1 == 1;
        for _ in 0..64 {
            if self.ch[n].qwc > 0 {
                let a = self.ch[n].madr;
                let q = mem_read(ram, spr, a);
                let c = &mut self.ch[n];
                c.madr = c.madr.wrapping_add(16);
                c.qwc -= 1;
                if c.qwc == 0 && (!chain || c.tag_end) { self.finish(n); }
                return Some(q);
            }
            if !chain || self.ch[n].tag_end { self.finish(n); return None; }
            self.load_tag(n, ram, spr);
        }
        None
    }

    /// A source chain's next tag (no TTE: the IPU's channel)
    fn load_tag(&mut self, n: usize, ram: &mut [u8], spr: &mut [u8]) {
        let c = &mut self.ch[n];
        let tag = mem_read(ram, spr, c.tadr);
        let lo = tag as u64;
        c.chcr = (c.chcr & 0xFFFF) | ((lo as u32) & 0xFFFF_0000);
        c.qwc = (lo & 0xFFFF) as u32;
        let id = (lo >> 28 & 7) as u32;
        let irq = lo >> 31 & 1 != 0;
        let addr = (lo >> 32) as u32 & 0xFFFF_FFF0;
        let tadr = c.tadr;
        let asp = c.chcr >> 4 & 3;
        let mut end = false;
        match id {
            0 => { c.madr = addr; c.tadr = tadr + 16; end = true; }
            1 => { c.madr = tadr + 16; c.tadr = c.madr + c.qwc * 16; }
            2 => { c.madr = tadr + 16; c.tadr = addr; }
            3 | 4 => { c.madr = addr; c.tadr = tadr + 16; }
            5 => {
                c.madr = tadr + 16;
                if asp < 2 { c.asr[asp as usize] = c.madr + c.qwc * 16; }
                c.tadr = addr;
                c.chcr = (c.chcr & !0x30) | ((asp + 1).min(2) << 4);
            }
            6 => {
                c.madr = tadr + 16;
                if asp > 0 {
                    c.tadr = c.asr[asp as usize - 1];
                    c.chcr = (c.chcr & !0x30) | ((asp - 1) << 4);
                } else {
                    end = true;
                }
            }
            _ => { c.madr = tadr + 16; end = true; }
        }
        if irq && c.chcr & (1 << 7) != 0 { end = true; }
        c.tag_end = end;
    }

    /// IPU_FROM (channel 3, normal mode): one quadword of the IPU's output to memory;
    /// false when the channel isn't taking any
    pub fn ipu_from_push(&mut self, ram: &mut [u8], spr: &mut [u8], q: u128) -> bool {
        if self.ctrl & 1 == 0 || self.enable & 0x1_0000 != 0 { return false; }
        let n = IPU_FROM;
        let c = &mut self.ch[n];
        if c.chcr & STR == 0 || c.qwc == 0 { return false; }
        wch(IPU_FROM);
        mem_write(ram, spr, c.madr, q);
        c.madr = c.madr.wrapping_add(16);
        c.qwc -= 1;
        if c.qwc == 0 { self.finish(n); }
        true
    }

    /// D_CTRL MFD: 2 = VIF1 drains the MFIFO, 3 = the GIF
    fn mfifo_drain(&self) -> Option<usize> {
        match self.ctrl >> 2 & 3 { 2 => Some(VIF1), 3 => Some(GIF), _ => None }
    }

    /// An address in the ring buffer
    fn ring(&self, a: u32) -> u32 { self.rbor | (a & self.rbsr) }

    /// The MFIFO drain (VIF1 or GIF in source chain mode): tags come from the ring buffer
    /// at TADR (wrapping), up to where SPR_FROM has written (its MADR); CNT / NEXT / END
    /// data follows the tag in the ring, REF / REFS / REFE data is read where it lies.
    /// Caught up (at a tag, or inside a tag's data): the channel waits (STR stays set),
    /// D_STAT MEIS once.
    fn mfifo(&mut self, n: usize, ram: &mut [u8], spr: &mut [u8], sif: &mut Sif) {
        let mut guard = 0;
        loop {
            while self.ch[n].qwc > 0 {
                let (a, rd) = (self.ch[n].madr, self.ch[n].ring_data);
                // a tag's data in the ring that SPR_FROM hasn't written yet: wait for it
                // (Guitar Hero writes each tag and its data with separate 1-qw SPR_FROM
                // transfers; reading on took stale data, ran TADR past MADR into an old
                // END tag and stopped VIF1, then the game waited for ring room forever)
                if rd && mfifo_data_wait() && self.ring(a) == self.ring(self.ch[SPR_FROM].madr) {
                    if !self.mfifo_empty { self.mfifo_empty = true; self.stat |= 1 << 14; }
                    return;
                }
                let q = mem_read(ram, spr, a);
                self.sink(n, q, ram, spr, sif);
                let next = a.wrapping_add(16);
                let c_madr = if rd { self.ring(next) } else { next };
                let c = &mut self.ch[n];
                c.madr = c_madr;
                // (a CNT's TADR is the read position in the ring: see the tag below)
                if rd && c.chcr >> 28 & 7 == 1 && mfifo_tadr_follow() { c.tadr = c_madr; }
                c.qwc -= 1;
                guard += 1;
                if guard > 0x10_0000 { return; }
            }
            if self.ch[n].tag_end { self.finish(n); return; }
            let tadr = self.ring(self.ch[n].tadr);
            if tadr == self.ring(self.ch[SPR_FROM].madr) {
                self.ch[n].tadr = tadr;
                if !self.mfifo_empty { self.mfifo_empty = true; self.stat |= 1 << 14; }
                return;
            }
            let tag = mem_read(ram, spr, tadr);
            let lo = tag as u64;
            let qwc = (lo & 0xFFFF) as u32;
            let id = (lo >> 28 & 7) as u32;
            let irq = lo >> 31 & 1 != 0;
            let addr = (lo >> 32) as u32 & 0xFFFF_FFF0;
            let after = self.ring(tadr + 16);
            let after_data = self.ring(tadr + 16 + qwc * 16);
            let c = &mut self.ch[n];
            c.chcr = (c.chcr & 0xFFFF) | ((lo as u32) & 0xFFFF_0000);
            c.qwc = qwc;
            let mut end = false;
            match id {
                0 => { c.madr = addr; c.ring_data = false; c.tadr = after; end = true; }   // refe
                // cnt: TADR moves with MADR through the data (ends at the next tag). Guitar
                // Hero ("I Wanna Be Sedated") measures ring room as (TADR - SPR_FROM MADR):
                // with TADR already past a CNT's unwritten data it saw too little room to
                // write that data, and the drain waited for it forever
                1 => {
                    c.madr = after;
                    c.ring_data = true;
                    c.tadr = if mfifo_tadr_follow() { after } else { after_data };
                }
                2 => { c.madr = after; c.ring_data = true; c.tadr = addr; }                // next
                3 | 4 => { c.madr = addr; c.ring_data = false; c.tadr = after; }           // ref / refs
                7 => { c.madr = after; c.ring_data = true; c.tadr = after_data; end = true; } // end
                _ => { c.madr = after; c.ring_data = true; c.tadr = after_data; }          // call / ret: as cnt
            }
            if irq && c.chcr & (1 << 7) != 0 { end = true; }
            c.tag_end = end;
            if self.ch[n].chcr & (1 << 6) != 0 {
                let hi = (tag >> 64) as u64;
                self.sink_tag(n, hi, sif);
            }
            guard += 1;
            if guard > 0x10_0000 { return; }
        }
    }
}

fn no_limit() -> u32 { u32::MAX }

/// PS2_VIF1_RATE=n: EE cycles a VIF1 DMA quadword takes on the bus (default 2: 128 bits a
/// bus cycle at half the EE's clock); 0: a chain moves at once (before 0462). Predator:
/// Concrete Jungle's vblank kick starts the frame's VIF1 chain while the game still
/// writes the frame buffer into the last ~24 material headers; read in one go, those
/// headers kept the other buffer and the HUD / Predator drew over the tutorial window
pub fn vif1_rate() -> u32 {
    static R: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *R.get_or_init(|| std::env::var("PS2_VIF1_RATE").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(2))
}

/// PS2_VIF_TAG_IBIT_END=0: an I-bit tag that ends the chain with no data holds the channel
/// like any other (0437-0463)
fn ibit_end_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_VIF_TAG_IBIT_END").map_or(true, |v| v != "0"))
}

/// PS2_DMA_BULK=0: VIF0 / VIF1 data a quadword at a time (before 0470). Off while the DMA
/// timeline, a value trace or VU1 source tracking watch each quadword
/// SPR_TO / SPR_FROM between RAM and the scratchpad a run at a time (`PS2_SPR_BULK=0`:
/// a quadword at a time, as before 0474; off while debugging DMA writes)
fn spr_bulk_on() -> bool {
    #[cfg(test)]
    if let Some(v) = SPR_BULK_TEST.with(|c| c.get()) { return v; }
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_SPR_BULK").map_or(true, |v| v != "0"))
        && !crate::common::cpu::r5900::src_track() && dma_watch().is_empty() && crate::common::cpu::r5900::watch_cfg().is_none()
}

#[cfg(test)]
thread_local! { pub(crate) static SPR_BULK_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) }; }

fn bulk_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_DMA_BULK").map_or(true, |v| v != "0"))
        && !crate::common::cpu::r5900::tl_on() && crate::common::cpu::r5900::value_trace().is_none() && !crate::common::cpu::r5900::src_track()
}

/// `bytes` (a multiple of 4) onto `out` as little-endian words, in one copy
pub(crate) fn extend_words(out: &mut Vec<u32>, bytes: &[u8]) {
    let n = bytes.len() / 4;
    if cfg!(target_endian = "little") {
        out.reserve(n);
        // SAFETY: room for n more words was reserved; any bytes are valid u32s
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.as_mut_ptr().add(out.len()) as *mut u8, 4 * n);
            out.set_len(out.len() + n);
        }
    } else {
        out.extend(bytes.chunks_exact(4).map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])));
    }
}
