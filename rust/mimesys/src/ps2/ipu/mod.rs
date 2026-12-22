//! The IPU (image processing unit): the MPEG-2 decoder games play their movies with.
//!
//! The EE gives it commands at 1000_2000 (IPU_CMD); the bitstream comes in through its
//! input FIFO (DMA channel 4, IPU_TO, or the CPU at 1000_7010) and pictures go out through
//! its output FIFO (channel 3, IPU_FROM, or the CPU at 1000_7000). Commands (ps2tek):
//! - BCLR: empty the input FIFO, set the bit pointer
//! - IDEC: decode a whole intra slice to RGB (macroblock types, quantiser codes, DCT blocks,
//!   colour conversion), until a start code
//! - BDEC: decode one macroblock's blocks to 16-bit YCbCr (the EE's libmpeg does motion
//!   compensation itself)
//! - VDEC: decode one VLC symbol (address increment, macroblock type, motion code, dmvector)
//! - FDEC: show the next 32 bits; SETIQ / SETVQ: load a quantiser matrix / the VQ palette
//! - CSC: 8-bit YCbCr macroblocks to RGB32 / RGB16; PACK: RGB32 to RGB16 / 4-bit VQ indices
//! - SETTH: the alpha thresholds for CSC
//!
//! Decoding follows the hardware as PCSX2 and Play! (BSD-2) model it: matrices in scan
//! order, libmpeg2's dequantisation, the IPU's fixed-point BT.601 conversion.
//!
//! The input: while a command runs it pulls quadwords from channel 4 as it needs them (the
//! hardware refills its 8-quadword FIFO the same way). If the stream runs dry, the command
//! is rolled back to where it started (IDEC: to its last finished macroblock) and tried
//! again once more data arrives. Output is kept until channel 3 takes it.

pub mod vlc;
#[cfg(test)]
mod tests;

use std::collections::VecDeque;
use std::sync::OnceLock;

use serde::{Deserialize, Serialize};

use super::dmac::Dmac;
use vlc::Vlc;

// IPU_CTRL fields
const CTRL_ECD: u32 = 1 << 14;
const CTRL_SCD: u32 = 1 << 15;
const CTRL_RST: u32 = 1 << 30;

const BCLR: u32 = 0;
const IDEC: u32 = 1;
const BDEC: u32 = 2;
const VDEC: u32 = 3;
const FDEC: u32 = 4;
const SETIQ: u32 = 5;
const SETVQ: u32 = 6;
const CSC: u32 = 7;
const PACK: u32 = 8;
const SETTH: u32 = 9;

struct Tables {
    dc_luma: Vlc,
    dc_chroma: Vlc,
    cbp: Vlc,
    dct0: Vlc,
    dct1: Vlc,
    mbai: Vlc,
    mbtype: [Vlc; 3],
    motion: Vlc,
    dmv: Vlc,
    idct: [[f32; 8]; 8],
}

fn tables() -> &'static Tables {
    static T: OnceLock<Tables> = OnceLock::new();
    T.get_or_init(|| {
        let mut idct = [[0f32; 8]; 8];
        for (u, row) in idct.iter_mut().enumerate() {
            for (x, c) in row.iter_mut().enumerate() {
                let cu = if u == 0 { std::f32::consts::FRAC_1_SQRT_2 } else { 1.0 };
                *c = cu / 2.0 * (((2 * x + 1) as f32 * u as f32 * std::f32::consts::PI) / 16.0).cos();
            }
        }
        Tables {
            dc_luma: Vlc::from_strs(vlc::DC_LUMA),
            dc_chroma: Vlc::from_strs(vlc::DC_CHROMA),
            cbp: Vlc::from_strs(vlc::CBP),
            dct0: vlc::dct_zero(),
            dct1: vlc::dct_one(),
            mbai: vlc::vdec(vlc::MBAI),
            mbtype: [vlc::vdec(vlc::MBTYPE_I), vlc::vdec(vlc::MBTYPE_P), vlc::vdec(vlc::MBTYPE_B)],
            motion: vlc::vdec(vlc::MOTION),
            dmv: vlc::vdec(vlc::DMV),
            idct,
        }
    })
}

/// Why a command stopped
#[derive(Debug, PartialEq)]
enum Stop {
    /// not enough data yet
    Stall,
    /// a code that isn't in the table (ECD)
    Error,
}

type R<T> = Result<T, Stop>;

/// Host time spent decoding (speed report; host clock ticks, `ps2::hclock::ns_per_tick`),
/// wherever a command runs (the tick, or at once in the IPU_CMD write)
pub static IPU_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The input bitstream: the FIFO's quadwords (bytes in memory order, each MSB first) from
/// bit `pos`, topped up from IPU_TO as needed
struct Bits<'a> {
    fifo: &'a mut VecDeque<u128>,
    pos: u32,
    pull: &'a mut dyn FnMut() -> Option<u128>,
}

impl Bits<'_> {
    fn avail(&self) -> u32 { (self.fifo.len() as u32 * 128).saturating_sub(self.pos) }

    fn ensure(&mut self, n: u32) -> bool {
        while self.avail() < n {
            match (self.pull)() {
                Some(q) => self.fifo.push_back(q),
                None => return false,
            }
        }
        true
    }

    fn byte(&self, k: u32) -> u32 {
        self.fifo.get((k / 16) as usize).map_or(0, |q| (q >> (8 * (k % 16)) & 0xFF) as u32)
    }

    /// The next n (<= 32) bits, zeros past the end (the quadwords byte-swapped: the stream's
    /// first byte on top)
    fn raw(&self, n: u32) -> u32 {
        if n == 0 { return 0; }
        let (qi, b) = ((self.pos / 128) as usize, self.pos % 128);
        let mut v = self.fifo.get(qi).map_or(0, |q| q.swap_bytes()) << b;
        if b + n > 128 { v |= self.fifo.get(qi + 1).map_or(0, |q| q.swap_bytes()) >> (128 - b); }
        (v >> (128 - n)) as u32
    }

    /// `raw` a byte at a time (tests)
    #[cfg(test)]
    fn raw_ref(&self, n: u32) -> u32 {
        if n == 0 { return 0; }
        let first = self.pos / 8;
        let last = (self.pos + n - 1) / 8;
        let mut acc = 0u64;
        for k in first..=last { acc = acc << 8 | self.byte(k) as u64; }
        let total = (last - first + 1) * 8;
        ((acc >> (total - self.pos % 8 - n)) & ((1u64 << n) - 1)) as u32
    }

    fn peek(&mut self, n: u32) -> R<u32> {
        if !self.ensure(n) { return Err(Stop::Stall); }
        Ok(self.raw(n))
    }

    fn get(&mut self, n: u32) -> R<u32> {
        let v = self.peek(n)?;
        self.pos += n;
        Ok(v)
    }

    fn skip(&mut self, n: u32) -> R<()> {
        if !self.ensure(n) { return Err(Stop::Stall); }
        self.pos += n;
        Ok(())
    }

    /// n bits as a signed number
    fn sget(&mut self, n: u32) -> R<i32> {
        let v = self.get(n)?;
        Ok(((v << (32 - n)) as i32) >> (32 - n))
    }

    fn align(&mut self) { self.pos = (self.pos + 7) & !7; }

    /// One VLC symbol: (code length, value)
    fn vlc(&mut self, t: &Vlc) -> R<(u32, i32)> {
        self.ensure(t.bits);
        let have = self.avail();
        let (len, val) = t.lut[self.raw(t.bits) as usize];
        if len == 0 {
            return Err(if have < t.bits { Stop::Stall } else { Stop::Error });
        }
        if len as u32 > have { return Err(Stop::Stall); }
        self.pos += len as u32;
        Ok((len as u32, val))
    }
}

/// The decoding settings from IPU_CTRL and the command
#[derive(Clone, Copy)]
struct Mode {
    mpeg1: bool,
    alt_scan: bool,
    intra_vlc: bool,
    q_nonlinear: bool,
    idp: u32,
}

/// Debugging: PS2_IPU_REC=file records register writes ('W' addr value), CPU FIFO writes
/// ('F' qw) and IPU_TO quadwords as the IPU takes them ('Q' qw), up to 64 MB, for the
/// ignored test `ipu_replay` (IPU_REC=file)
fn rec_file() -> Option<&'static std::sync::Mutex<(std::io::BufWriter<std::fs::File>, usize)>> {
    static F: std::sync::OnceLock<Option<std::sync::Mutex<(std::io::BufWriter<std::fs::File>, usize)>>> = std::sync::OnceLock::new();
    F.get_or_init(|| std::env::var("PS2_IPU_REC").ok().and_then(|p| std::fs::File::create(p).ok())
        .map(|f| std::sync::Mutex::new((std::io::BufWriter::new(f), 0)))).as_ref()
}
fn rec(tag: u8, words: &[u32]) {
    let Some(m) = rec_file() else { return };
    use std::io::Write;
    let mut g = m.lock().unwrap();
    if g.1 > 64 << 20 { return; }
    let mut b = vec![tag];
    for w in words { b.extend(w.to_le_bytes()); }
    g.1 += b.len();
    let _ = g.0.write_all(&b);
    if tag == b'W' { let _ = g.0.flush(); }
}
fn rec_q(tag: u8, q: u128) {
    if rec_file().is_none() { return; }
    rec(tag, &[q as u32, (q >> 32) as u32, (q >> 64) as u32, (q >> 96) as u32]);
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Ipu {
    /// IPU_CTRL's writable bits (16-29) and ECD / SCD
    pub ctrl: u32,
    /// the command running (BUSY)
    pub busy: bool,
    pub cmd: u32,
    /// IPU_CMD's data (VDEC / FDEC results)
    pub data: u32,
    last: u32,
    /// the coded block pattern of the last BDEC (IPU_CTRL CBP)
    cbp: u32,
    iq: Vec<u8>,
    niq: Vec<u8>,
    vq: Vec<u16>,
    th0: u32,
    th1: u32,
    dc: [i32; 3],
    /// IDEC's progress: macroblocks done, the quantiser scale code
    idec_mbs: u32,
    idec_qsc: u32,
    /// the input FIFO (bit `bp` of its first quadword is next) and the output FIFO
    #[serde(skip)]
    fifo_in: VecDeque<u128>,
    pub bp: u32,
    #[serde(skip)]
    pub fifo_out: VecDeque<u128>,
    /// debugging: commands run, by number
    #[serde(skip)]
    pub counts: [u64; 10],
    #[serde(skip)]
    pub errors: u64,
    /// the running command wants more input than the FIFO and IPU_TO have: on the
    /// hardware it has taken in the FIFO's quadwords, so IPU_BP / IPU_CTRL show IFC 0
    #[serde(default)]
    starved: bool,
    /// the input FIFO's size when the command starved (no retry until it changes)
    #[serde(skip)]
    starved_len: usize,
    /// IDEC pacing: steps (ticks) saved up for the next macroblock (`idec_ticks`)
    #[serde(skip)]
    idec_credit: u32,
    /// IDEC pacing off (the replay test)
    #[serde(skip)]
    pub no_pace: bool,
    /// a command's output before it goes to the output FIFO (kept: no allocation a
    /// macroblock)
    #[serde(skip)]
    obuf: Vec<u128>,
}

impl Default for Ipu {
    fn default() -> Self {
        Self {
            ctrl: 0, busy: false, cmd: 0, data: 0, last: u32::MAX, cbp: 0, iq: vec![16; 64], niq: vec![16; 64],
            vq: vec![0; 16], th0: 0, th1: 0, dc: [128; 3], idec_mbs: 0, idec_qsc: 0, fifo_in: VecDeque::new(), bp: 0,
            fifo_out: VecDeque::new(), counts: [0; 10], errors: 0, starved: false, starved_len: 0,
            idec_credit: 0, no_pace: false, obuf: Vec::new(),
        }
    }
}

impl Ipu {
    fn mode(&self) -> Mode {
        Mode {
            mpeg1: self.ctrl >> 23 & 1 != 0,
            alt_scan: self.ctrl >> 20 & 1 != 0,
            intra_vlc: self.ctrl >> 21 & 1 != 0,
            q_nonlinear: self.ctrl >> 22 & 1 != 0,
            idp: (self.ctrl >> 16 & 3).min(2),
        }
    }

    /// Input FIFO state: (BP, IFC, FP) as IPU_BP shows it
    fn fifo_state(&self) -> (u32, u32, u32) {
        // Gran Turismo 3 polls IFC while a BDEC runs and refills IPU_TO at 0
        if self.busy && self.starved { return (self.bp, 0, 0); }
        let mut ifc = (self.fifo_in.len() as u32).min(8);
        let mut fp = 0;
        if self.bp != 0 && ifc != 0 { fp = 1; ifc -= 1; }
        (self.bp, ifc, fp)
    }

    /// The next 32 bits in the FIFO (zeros past what's there)
    fn top(&mut self) -> u32 {
        let mut none = || None;
        let b = Bits { fifo: &mut self.fifo_in, pos: self.bp, pull: &mut none };
        b.raw(32)
    }

    fn bits_ready(&self) -> u32 { (self.fifo_in.len() as u32 * 128).saturating_sub(self.bp) }

    pub fn read(&mut self, a: u32) -> u32 {
        match a & 0xFF {
            0x00 => if self.last == VDEC || self.last == FDEC { self.data } else { self.top() },
            0x04 => if self.busy { 0x8000_0000 } else { 0 },
            0x10 => {
                let (_, ifc, _) = self.fifo_state();
                let ofc = (self.fifo_out.len() as u32).min(8);
                (self.ctrl & 0x3FFF_C000) | ifc | ofc << 4 | (self.cbp & 0x3F) << 8 | if self.busy { 0x8000_0000 } else { 0 }
            }
            0x20 => { let (bp, ifc, fp) = self.fifo_state(); bp | ifc << 8 | fp << 16 }
            0x30 => if self.busy { 0 } else { self.top() },
            0x34 => if self.busy || self.bits_ready() < 32 { 0x8000_0000 } else { 0 },
            _ => 0,
        }
    }

    /// A register write; true when it finished a command at once (an IPU interrupt)
    pub fn write(&mut self, a: u32, v: u32) -> bool {
        rec(b'W', &[a & 0xFF, v]);
        match a & 0xFF {
            0x00 => {
                self.ctrl &= !(CTRL_ECD | CTRL_SCD);
                let c = v >> 28;
                self.last = c;
                if (c as usize) < self.counts.len() { self.counts[c as usize] += 1; }
                match c {
                    BCLR => {
                        self.fifo_in.clear();
                        self.bp = v & 0x7F;
                        self.busy = false;
                        true
                    }
                    SETTH => {
                        self.th0 = v & 0x1FF;
                        self.th1 = v >> 16 & 0x1FF;
                        self.busy = false;
                        true
                    }
                    _ => {
                        self.cmd = v;
                        self.busy = true;
                        self.starved = false;
                        self.idec_mbs = 0;
                        self.idec_qsc = v >> 16 & 0x1F;
                        self.idec_credit = idec_ticks();
                        // FDEC / VDEC take a few cycles on the hardware: done at once when
                        // the input FIFO holds the bits (else on the next step, which can
                        // pull from IPU_TO). Gran Turismo 3's decoder issues ~100 K FDECs a
                        // second and polls BUSY after each; a step per command made its
                        // opening movie crawl (a picture every few seconds).
                        if (c == FDEC || c == VDEC) && immediate() {
                            let mut none = || None;
                            if self.run(&mut none) { self.busy = false; return true; }
                            // (IPU_TO may still have the bits: the step pulls them)
                            self.starved = false;
                        }
                        false
                    }
                }
            }
            0x10 => {
                if v & CTRL_RST != 0 { self.reset(); }
                self.ctrl = (self.ctrl & !0x3FFF_0000) | (v & 0x3FFF_0000 & !CTRL_RST);
                false
            }
            _ => false,
        }
    }

    fn reset(&mut self) {
        self.busy = false;
        self.last = u32::MAX;
        self.th0 = 0;
        self.th1 = 0;
        self.fifo_in.clear();
        self.fifo_out.clear();
        self.bp = 0;
        self.data = 0;
        self.ctrl &= !(CTRL_ECD | CTRL_SCD);
    }

    pub fn fifo_in_len(&self) -> usize { self.fifo_in.len() }

    /// Debugging (timeline): the last command, its result, IPU_CTRL, BP and FIFO fill
    pub fn tl_state(&self) -> String {
        format!("[cmd {:08X} busy {} data {:08X} ctrl {:08X} bp {} in {} out {}]", self.cmd, self.busy as u8, self.data,
            self.ctrl, self.bp, self.fifo_in.len(), self.fifo_out.len())
    }

    /// The CPU writing the input FIFO (1000_7010)
    pub fn fifo_write(&mut self, q: u128) { rec_q(b'F', q); self.fifo_in.push_back(q); }

    /// The CPU reading the output FIFO (1000_7000)
    pub fn fifo_read(&mut self) -> u128 { self.fifo_out.pop_front().unwrap_or(0) }

    /// Run: top up the input FIFO from IPU_TO, work on the command, hand output to IPU_FROM.
    /// True when a command finished (an IPU interrupt).
    pub fn step(&mut self, dmac: &mut Dmac, ram: &mut [u8], spr: &mut [u8]) -> bool {
        while self.fifo_in.len() < 8 {
            match dmac.ipu_to_pull(ram, spr) {
                Some(q) => { rec_q(b'Q', q); self.fifo_in.push_back(q) }
                None => break,
            }
        }
        let mut done = false;
        // (no decoding while a macroblock waits in the output FIFO)
        if self.busy && self.cmd >> 28 == IDEC && self.fifo_out.len() < 64 { self.idec_credit = (self.idec_credit + 1).min(64); }
        // a starved command waits for new input (decoding it again every step cost
        // Gran Turismo 3 ~30 ms a frame while its decoder waited)
        let waiting = self.starved && self.fifo_in.len() == self.starved_len && self.fifo_in.len() < 8;
        if self.busy && !waiting {
            let mut pull = || { let q = dmac.ipu_to_pull(ram, spr); if let Some(q) = q { rec_q(b'Q', q); } q };
            done = self.run(&mut pull);
            if done { self.busy = false; }
        }
        while let Some(&q) = self.fifo_out.front() {
            if !dmac.ipu_from_push(ram, spr, q) { break; }
            self.fifo_out.pop_front();
        }
        done
    }

    /// Work on the command; true when it's finished (timed: `IPU_NS`)
    fn run(&mut self, pull: &mut dyn FnMut() -> Option<u128>) -> bool {
        let t = crate::ps2::hclock::ticks();
        let done = self.run_inner(pull);
        IPU_NS.fetch_add(crate::ps2::hclock::ticks().wrapping_sub(t), std::sync::atomic::Ordering::Relaxed);
        done
    }

    fn run_inner(&mut self, pull: &mut dyn FnMut() -> Option<u128>) -> bool {
        let v = self.cmd;
        let c = v >> 28;
        let fb = v & 0x3F;
        let mode = self.mode();
        if c == IDEC { return self.idec(pull, mode); }
        let start = self.bp;
        let mut fifo = std::mem::take(&mut self.fifo_in);
        let fast = fast_out();
        let mut out: Vec<u128> = if fast { std::mem::take(&mut self.obuf) } else { Vec::new() };
        out.clear();
        let result = {
            let mut b = Bits { fifo: &mut fifo, pos: start, pull };
            let r: R<()> = (|| {
                match c {
                    BDEC => {
                        b.skip(fb)?;
                        let mbi = v >> 27 & 1 != 0;
                        let dcr = v >> 26 & 1 != 0;
                        let dt = v >> 25 & 1 != 0;
                        let qsc = v >> 16 & 0x1F;
                        let mut dc = self.dc;
                        if dcr { dc = [128 << mode.idp; 3]; }
                        let (blocks, cbp) = decode_mb(&mut b, mode, mbi, qsc, &mut dc, &self.iq, &self.niq)?;
                        self.dc = dc;
                        self.cbp = cbp;
                        let mb = arrange(&blocks, dt, mbi);
                        if fast { raw16_into(&mb, &mut out); } else { out = raw16_out(&mb); }
                        self.check_start_code(&mut b)?;
                    }
                    VDEC => {
                        b.skip(fb)?;
                        let t = tables();
                        let kind = v >> 26 & 3;
                        let pct = ((self.ctrl >> 24 & 7).max(1)).min(3);
                        let table = match kind {
                            0 => &t.mbai,
                            1 => &t.mbtype[pct as usize - 1],
                            2 => &t.motion,
                            _ => &t.dmv,
                        };
                        // macroblock stuffing is MPEG-1 only
                        let stuffing = kind == 0 && !mode.mpeg1 && b.ensure(11) && b.raw(11) == 0xF;
                        match if stuffing { Err(Stop::Error) } else { b.vlc(table) } {
                            Ok((_, val)) => self.data = vdec_data(kind, pct, val as u32),
                            Err(Stop::Error) => { self.data = 0; }
                            Err(e) => return Err(e),
                        }
                        if self.data == 0 { self.ctrl |= CTRL_ECD; }
                    }
                    FDEC => {
                        b.skip(fb)?;
                        self.data = b.peek(32)?;
                    }
                    SETIQ => {
                        b.skip(fb)?;
                        let mut m = vec![0u8; 64];
                        for x in m.iter_mut() { *x = b.get(8)? as u8; }
                        if v >> 27 & 1 != 0 { self.niq = m; } else { self.iq = m; }
                    }
                    SETVQ => {
                        let mut m = vec![0u16; 16];
                        for x in m.iter_mut() { *x = b.get(16)? as u16; }
                        // the palette is little-endian halfwords in memory
                        self.vq = m.iter().map(|h| h.swap_bytes()).collect();
                    }
                    CSC => {
                        let mbc = v & 0x7FF;
                        let (dte, ofm) = (v >> 26 & 1 != 0, v >> 27 & 1 != 0);
                        // all the macroblocks' data must be there first
                        if !b.ensure(mbc * 384 * 8) { return Err(Stop::Stall); }
                        if fast { out.reserve(mbc as usize * if ofm { 32 } else { 64 }); }
                        for _ in 0..mbc {
                            let mut mb = [0u8; 384];
                            if fast && b.pos % 128 == 0 {
                                // (on a quadword: the 24 quadwords as they are)
                                let qi = (b.pos / 128) as usize;
                                for (j, d) in mb.chunks_exact_mut(16).enumerate() {
                                    d.copy_from_slice(&b.fifo[qi + j].to_le_bytes());
                                }
                                b.pos += 384 * 8;
                            } else if b.pos % 8 == 0 {
                                // (byte-aligned, all there already: the bytes as they are)
                                let base = b.pos / 8;
                                for (k, x) in mb.iter_mut().enumerate() { *x = b.byte(base + k as u32) as u8; }
                                b.pos += 384 * 8;
                            } else {
                                for x in mb.iter_mut() { *x = b.get(8)? as u8; }
                            }
                            let rgb = csc(&mb, self.th0, self.th1, false);
                            if fast { rgb_into(&rgb, ofm, dte, &mut out); } else { out.extend(rgb_out(&rgb, ofm, dte)); }
                        }
                    }
                    PACK => {
                        let mbc = v & 0x7FF;
                        let (dte, ofm) = (v >> 26 & 1 != 0, v >> 27 & 1 != 0);
                        if !b.ensure(mbc * 1024 * 8) { return Err(Stop::Stall); }
                        for _ in 0..mbc {
                            let mut rgb = [0u32; 256];
                            for x in rgb.iter_mut() {
                                let w = b.get(32)?;
                                *x = w.swap_bytes();
                            }
                            if ofm { out.extend(rgb_out(&rgb, true, dte)); } else { out.extend(self.vq_out(&rgb, dte)); }
                        }
                    }
                    _ => {}
                }
                Ok(())
            })();
            match r {
                Err(Stop::Stall) => None,
                other => Some((other, b.pos)),
            }
        };
        self.fifo_in = fifo;
        let done = match result {
            None => {
                // not enough data: try again from the start later
                self.bp = start;
                self.starved = true;
                self.starved_len = self.fifo_in.len();
                false
            }
            Some((r, pos)) => {
                self.starved = false;
                if r == Err(Stop::Error) { self.ctrl |= CTRL_ECD; self.errors += 1; }
                self.commit(pos);
                self.fifo_out.extend(out.drain(..));
                true
            }
        };
        if fast { self.obuf = out; }
        done
    }

    /// The input consumed up to `pos`: whole quadwords leave the FIFO
    fn commit(&mut self, pos: u32) {
        let n = (pos / 128) as usize;
        for _ in 0..n.min(self.fifo_in.len()) { self.fifo_in.pop_front(); }
        self.bp = pos % 128;
    }

    /// After a macroblock: SCD if a start code follows
    /// After BDEC: SCD if a start code follows. A look only: the bits stay where the
    /// macroblock ended (the next macroblock can start with zero bits; skipping them
    /// threw the stream off and Metal Gear Solid 2's movie stalled)
    fn check_start_code(&mut self, b: &mut Bits) -> R<()> {
        let pos = b.pos;
        if start_code_after(b) { self.ctrl |= CTRL_SCD; }
        b.pos = pos;
        Ok(())
    }

    /// IDEC: macroblocks to RGB until a start code, resumable after each one
    fn idec(&mut self, pull: &mut dyn FnMut() -> Option<u128>, mode: Mode) -> bool {
        let v = self.cmd;
        let fb = v & 0x3F;
        let dtd = v >> 24 & 1 != 0;
        let sgn = v >> 25 & 1 != 0;
        let dte = v >> 26 & 1 != 0;
        let ofm = v >> 27 & 1 != 0;
        loop {
            // the hardware decodes a macroblock in a while and holds 8 quadwords of output:
            // one macroblock waits in the FIFO, and the next is decoded `idec_ticks` steps
            // later. Driver 3 reuses an 8-macroblock buffer (IPU_FROM fills it, then a GIF
            // chain uploads it): a whole picture decoded at once overwrote it 120 times
            // before the first upload read it
            let pace = idec_ticks();
            if pace > 0 && !self.no_pace {
                if self.fifo_out.len() >= 64 || self.idec_credit < pace { return false; }
                self.idec_credit -= pace;
            }
            let start = self.bp;
            let mut fifo = std::mem::take(&mut self.fifo_in);
            let mut qsc = self.idec_qsc;
            let mut dc = self.dc;
            let first = self.idec_mbs == 0;
            let (r, pos, finished, out) = {
                let mut b = Bits { fifo: &mut fifo, pos: start, pull: &mut *pull };
                let mut finished = false;
                let mut out = Vec::new();
                let r = (|| -> R<()> {
                    let t = tables();
                    if first {
                        b.skip(fb)?;
                        dc = [128 << mode.idp; 3];
                    } else {
                        // the next macroblock's address increment, or the slice's end
                        let mut inc = 0u32;
                        loop {
                            let full = b.ensure(16);
                            let code = b.raw(16);
                            if !full {
                                // a stream ending in eight zero bits ends the slice
                                if b.avail() >= 8 && b.raw(8) == 0 { finished = true; return Ok(()); }
                                return Err(Stop::Stall);
                            }
                            if code >= 0x0300 {
                                inc += (b.vlc(&t.mbai)?.1 & 0xFFFF) as u32;
                                break;
                            }
                            match code >> 5 {
                                0x08 => { b.pos += 11; inc += 33; }   // escape
                                0x0F => { b.pos += 11; }              // stuffing
                                _ => { finished = true; return Ok(()); }
                            }
                        }
                        if inc > 1 { dc = [128 << mode.idp; 3]; }
                    }
                    let (_, mbtype) = b.vlc(&t.mbtype[0])?;
                    let interlaced = if dtd { b.get(1)? == 1 } else { false };
                    if mbtype & 0x10 != 0 { qsc = b.get(5)?; }
                    let (blocks, _) = decode_mb(&mut b, mode, true, qsc, &mut dc, &self.iq, &self.niq)?;
                    let mb = arrange(&blocks, interlaced, true);
                    let mut raw8 = [0u8; 384];
                    for (k, x) in raw8.iter_mut().enumerate() { *x = mb[k].clamp(0, 255) as u8; }
                    let rgb = csc(&raw8, self.th0, self.th1, sgn);
                    if fast_out() { out.clear(); rgb_into(&rgb, ofm, dte, &mut out); } else { out = rgb_out(&rgb, ofm, dte); }
                    Ok(())
                })();
                let mut scd = false;
                if finished || r == Err(Stop::Error) { scd = start_code_after(&mut b); }
                if scd { self.ctrl |= CTRL_SCD; }
                (r, b.pos, finished, out)
            };
            self.fifo_in = fifo;
            match r {
                Err(Stop::Stall) => { self.bp = start; return false; }
                Err(Stop::Error) => { self.commit(pos); self.ctrl |= CTRL_ECD; self.errors += 1; return true; }
                Ok(()) => {
                    self.commit(pos);
                    if finished { return true; }
                    self.dc = dc;
                    self.idec_qsc = qsc;
                    self.idec_mbs += 1;
                    self.fifo_out.extend(out);
                }
            }
        }
    }

    /// PACK to 4-bit indices: the nearest VQ palette colour (RGB555)
    fn vq_out(&self, rgb: &[u32; 256], dte: bool) -> Vec<u128> {
        let c16 = to_rgb16(rgb, dte);
        let pal: Vec<(i32, i32, i32)> = self.vq.iter().map(|&p| ((p & 31) as i32, (p >> 5 & 31) as i32, (p >> 10 & 31) as i32)).collect();
        let near = |p: u16| -> u8 {
            let (r, g, b) = ((p & 31) as i32, (p >> 5 & 31) as i32, (p >> 10 & 31) as i32);
            let mut best = (i32::MAX, 0u8);
            for (k, &(pr, pg, pb)) in pal.iter().enumerate() {
                let d = (r - pr).pow(2) + (g - pg).pow(2) + (b - pb).pow(2);
                if d < best.0 { best = (d, k as u8); }
            }
            best.1
        };
        let mut bytes = Vec::with_capacity(128);
        for i in 0..16 {
            for j in 0..8 { bytes.push(near(c16[i * 16 + 2 * j]) | near(c16[i * 16 + 2 * j + 1]) << 4); }
        }
        bytes.chunks(16).map(|c| u128::from_le_bytes(c.try_into().unwrap())).collect()
    }
}

/// Eight zero bits next mean a start code follows: skip to it (byte-aligned, past zero
/// bytes); true when 00 00 01 is there
/// FDEC / VDEC finish at once when their bits are in the FIFO (`PS2_IPU_NOW=0`: on the
/// next step as before)
/// IPU steps (EE slices) per IDEC macroblock; PS2_IPU_IDEC_TICKS=0: the whole slice at once
/// (before 0436)
fn idec_ticks() -> u32 {
    static V: OnceLock<u32> = OnceLock::new();
    *V.get_or_init(|| std::env::var("PS2_IPU_IDEC_TICKS").ok().and_then(|v| v.parse().ok()).unwrap_or(4))
}

fn immediate() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| std::env::var("PS2_IPU_NOW").map_or(true, |v| v != "0"))
}

/// VDEC's result as the hardware (and PCSX2) give it, from a table entry
/// `(length << 16) | value`:
/// - macroblock types: I and P pictures give the type bits alone, B pictures keep the
///   code length; frame prediction (motion type 2, bit 7) is set on P types with forward
///   motion and on every B type;
/// - motion codes and dmvectors: negative values are sign-extended over the length.
/// Gran Turismo 3's own MPEG decoder reads these; with the length on P types and no
/// motion type its opening movie lost sync after the first picture.
fn vdec_data(kind: u32, pct: u32, e: u32) -> u32 {
    match kind {
        1 => {
            let modes = e & 0xFFFF;
            match pct {
                1 => modes,
                2 => if modes & 8 != 0 { modes | 0x80 } else { modes },
                _ => e | 0x80,
            }
        }
        2 | 3 => (e & 0xFFFF) as u16 as i16 as i32 as u32 | (e & 0xFFFF_0000),
        _ => e,
    }
}

fn start_code_after(b: &mut Bits) -> bool {
    if !(b.ensure(8) && b.raw(8) == 0) { return false; }
    b.align();
    loop {
        if !b.ensure(24) { return false; }
        match b.raw(24) {
            0 => b.pos += 8,
            1 => return true,
            _ => return false,
        }
    }
}

/// A macroblock's six blocks (raster order, after the IDCT) and its coded block pattern
fn decode_mb(b: &mut Bits, mode: Mode, intra: bool, qsc: u32, dc: &mut [i32; 3], iq: &[u8], niq: &[u8]) -> R<([[i32; 64]; 6], u32)> {
    let t = tables();
    let cbp = if intra { 0x3F } else { b.vlc(&t.cbp)?.1 as u32 };
    let qs = if mode.q_nonlinear { vlc::NONLINEAR_Q[qsc as usize & 31] } else { (qsc as i32 & 31) * 2 };
    let mut blocks = [[0i32; 64]; 6];
    for (k, blk) in blocks.iter_mut().enumerate() {
        if cbp & (0x20 >> k) == 0 { continue; }
        let cc = if k < 4 { 0 } else { k - 3 };
        let mut coef = [0i32; 64];
        if intra { intra_block(b, mode, cc, qs, dc, iq, &mut coef)?; } else { non_intra_block(b, mode, qs, niq, &mut coef)?; }
        idct(&coef, blk);
    }
    Ok((blocks, cbp))
}

fn saturate(v: i32) -> i32 { v.clamp(-2048, 2047) }

fn intra_block(b: &mut Bits, mode: Mode, cc: usize, qs: i32, dc: &mut [i32; 3], w: &[u8], out: &mut [i32; 64]) -> R<()> {
    let t = tables();
    let scan = if mode.alt_scan { &vlc::ALTERNATE } else { &vlc::ZIGZAG };
    // DC: its size, then the difference
    let size = b.vlc(if cc == 0 { &t.dc_luma } else { &t.dc_chroma })?.1 as u32;
    let diff = if size == 0 {
        0
    } else {
        let v = b.get(size)? as i32;
        if v < 1 << (size - 1) { v + 1 - (1 << size) } else { v }
    };
    dc[cc] += diff;
    out[0] = dc[cc] << (3 - mode.idp);
    let table = if mode.intra_vlc && !mode.mpeg1 { &t.dct1 } else { &t.dct0 };
    let mut i = 1usize;
    loop {
        let (_, sym) = b.vlc(table)?;
        if sym == vlc::EOB { break; }
        let val;
        if sym == vlc::ESCAPE {
            let run = b.get(6)? as usize;
            i += run;
            if i >= 64 { return Err(Stop::Error); }
            let wi = w[i] as i32;
            if !mode.mpeg1 {
                val = (b.sget(12)? * qs * wi) >> 4;
            } else {
                let mut l = b.sget(8)?;
                if l & 0x7F == 0 { l = b.get(8)? as i32 + 2 * l; }
                let v = (l * qs * wi) >> 4;
                val = (v + !(v >> 31)) | 1;
            }
        } else {
            i += (sym >> 8) as usize;
            if i >= 64 { return Err(Stop::Error); }
            let level = sym & 0xFF;
            let mut v = (level * qs * w[i] as i32) >> 4;
            if mode.mpeg1 { v = (v - 1) | 1; }
            if b.get(1)? == 1 { v = -v; }
            val = v;
        }
        out[scan[i]] = saturate(val);
        i += 1;
    }
    Ok(())
}

fn non_intra_block(b: &mut Bits, mode: Mode, qs: i32, w: &[u8], out: &mut [i32; 64]) -> R<()> {
    let t = tables();
    let scan = if mode.alt_scan { &vlc::ALTERNATE } else { &vlc::ZIGZAG };
    let mut i = 0usize;
    loop {
        // the first coefficient: "1s" is run 0, level 1 (there's no EOB before it)
        let sym = if i == 0 && b.peek(1)? == 1 {
            b.pos += 1;
            1
        } else {
            b.vlc(&t.dct0)?.1
        };
        if sym == vlc::EOB { break; }
        let val;
        if sym == vlc::ESCAPE {
            let run = b.get(6)? as usize;
            i += run;
            if i >= 64 { return Err(Stop::Error); }
            let wi = w[i] as i32;
            if !mode.mpeg1 {
                let l = b.sget(12)?;
                val = ((2 * (l + (l >> 31)) + 1) * qs * wi) >> 5;
            } else {
                let mut l = b.sget(8)?;
                if l & 0x7F == 0 { l = b.get(8)? as i32 + 2 * l; }
                let v = ((2 * (l + (l >> 31)) + 1) * qs * wi) / 32;
                val = (v + !(v >> 31)) | 1;
            }
        } else {
            i += (sym >> 8) as usize;
            if i >= 64 { return Err(Stop::Error); }
            let level = sym & 0xFF;
            let mut v = ((2 * level + 1) * qs * w[i] as i32) >> 5;
            if mode.mpeg1 { v = (v - 1) | 1; }
            if b.get(1)? == 1 { v = -v; }
            val = v;
        }
        out[scan[i]] = saturate(val);
        i += 1;
    }
    Ok(())
}

/// The 8×8 inverse DCT (separable, in floats; rounded and clipped as IEEE 1180 asks).
/// Rows of 8 at a time, zero coefficients and zero rows skipped: the same sums in the same
/// order as `idct_ref` (a skipped term is ±0, which changes no sum), so the same results
fn idct(input: &[i32; 64], out: &mut [i32; 64]) {
    let c = &tables().idct;
    let mut tmp = [[0f32; 8]; 8];
    let mut rows = [0usize; 8];
    let mut nr = 0;
    for y in 0..8 {
        let mut acc = [0f32; 8];
        let mut any = false;
        for u in 0..8 {
            let v = input[y * 8 + u];
            if v == 0 { continue; }
            any = true;
            let f = v as f32;
            for x in 0..8 { acc[x] += c[u][x] * f; }
        }
        if any { tmp[y] = acc; rows[nr] = y; nr += 1; }
    }
    if nr == 0 { *out = [0; 64]; return; }
    for y in 0..8 {
        let mut acc = [0f32; 8];
        for &v in &rows[..nr] {
            let k = c[v][y];
            for x in 0..8 { acc[x] += k * tmp[v][x]; }
        }
        for x in 0..8 { out[y * 8 + x] = round_away(acc[x]).clamp(-256, 255); }
    }
}

/// `x.round() as i32` (halves away from zero) without the library call (SSE2 has no
/// rounding instruction): the part after the point is exact
#[inline(always)]
fn round_away(x: f32) -> i32 {
    let t = x as i32;
    let f = x - t as f32;
    t + (f >= 0.5) as i32 - (f <= -0.5) as i32
}

/// `idct` as a plain triple loop (tests)
#[cfg(test)]
fn idct_ref(input: &[i32; 64], out: &mut [i32; 64]) {
    let c = &tables().idct;
    if input.iter().all(|&x| x == 0) { *out = [0; 64]; return; }
    let mut tmp = [0f32; 64];
    for y in 0..8 {
        for x in 0..8 {
            let mut s = 0f32;
            for u in 0..8 { s += c[u][x] * input[y * 8 + u] as f32; }
            tmp[y * 8 + x] = s;
        }
    }
    for x in 0..8 {
        for y in 0..8 {
            let mut s = 0f32;
            for v in 0..8 { s += c[v][y] * tmp[v * 8 + x]; }
            out[y * 8 + x] = (s.round() as i32).clamp(-256, 255);
        }
    }
}

/// Blocks to a macroblock: Y 16×16 then Cb 8×8, Cr 8×8 (field DCT: blocks 0 / 1 are the
/// even lines, 2 / 3 the odd ones). Intra values clip to 0-255.
fn arrange(blocks: &[[i32; 64]; 6], field: bool, intra: bool) -> [i32; 384] {
    let mut mb = [0i32; 384];
    for y in 0..16 {
        for x in 0..16 {
            let (blk, by) = if field {
                ((y & 1) * 2 + x / 8, y / 2)
            } else {
                ((y / 8) * 2 + x / 8, y % 8)
            };
            mb[y * 16 + x] = blocks[blk][by * 8 + x % 8];
        }
    }
    for k in 0..64 {
        mb[256 + k] = blocks[4][k];
        mb[320 + k] = blocks[5][k];
    }
    if intra { for v in mb.iter_mut() { *v = (*v).clamp(0, 255); } }
    mb
}

/// `PS2_IPU_FAST_OUT=0`: output through a new Vec a macroblock, CSC input read byte by
/// byte (before 0498)
fn fast_out() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_IPU_FAST_OUT").map_or(true, |v| v != "0"))
}

/// `raw16_out` onto the end of `out`
fn raw16_into(mb: &[i32; 384], out: &mut Vec<u128>) {
    out.extend(mb.chunks_exact(8).map(|c| c.iter().enumerate().fold(0u128, |q, (j, &v)| q | (v as i16 as u16 as u128) << (16 * j))));
}

fn raw16_out(mb: &[i32; 384]) -> Vec<u128> {
    mb.chunks_exact(8).map(|c| c.iter().enumerate().fold(0u128, |q, (j, &v)| q | (v as i16 as u16 as u128) << (16 * j))).collect()
}

/// YCbCr (8-bit macroblock) to RGBA32 with the IPU's fixed-point coefficients (as PCSX2:
/// Y 1.1640625 above 16, R 1.59375 Cr, G -0.8125 Cr - 0.390625 Cb, B 2.015625 Cb); alpha
/// 80h, 40h under TH1, 0 (the whole pixel) under TH0; SGN flips the colour's top bits
fn csc(mb: &[u8; 384], th0: u32, th1: u32, sgn: bool) -> [u32; 256] {
    #[cfg(target_arch = "x86_64")]
    if csc_sse_on() { return unsafe { csc_sse(mb, th0, th1, sgn) }; }
    // the chroma terms once a chroma sample (each covers 2 x 2 pixels)
    let mut ch = [(0i32, 0i32, 0i32); 64];
    for (k, c) in ch.iter_mut().enumerate() {
        let (cb, cr) = (mb[256 + k] as i32 - 128, mb[320 + k] as i32 - 128);
        *c = ((0xCC * cr) >> 6, ((-0x68 * cr) >> 6) + ((-0x32 * cb) >> 6), (0x102 * cb) >> 6);
    }
    let mut out = [0u32; 256];
    for y in 0..16 {
        for x in 0..16 {
            let yy = mb[y * 16 + x] as i32;
            let (rcr, gc, bcb) = ch[(y / 2) * 8 + x / 2];
            let lum = (0x95 * (yy - 16).max(0)) >> 6;
            let r = ((lum + rcr + 1) >> 1).clamp(0, 255) as u32;
            let g = ((lum + gc + 1) >> 1).clamp(0, 255) as u32;
            let b = ((lum + bcb + 1) >> 1).clamp(0, 255) as u32;
            let mut p = r | g << 8 | b << 16 | 0x80 << 24;
            if th0 > 0 && r < th0 && g < th0 && b < th0 {
                p = 0;
            } else if th1 > 0 && r < th1 && g < th1 && b < th1 {
                p = (p & 0xFF_FFFF) | 0x40 << 24;
            }
            if sgn { p ^= 0x80_8080; }
            out[y * 16 + x] = p;
        }
    }
    out
}

/// `PS2_IPU_CSC_SSE=0`: the per-pixel CSC loop (before 0498)
#[cfg(target_arch = "x86_64")]
fn csc_sse_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_IPU_CSC_SSE").map_or(true, |v| v != "0"))
}

/// `csc` 16 pixels (a row) at a time in 16-bit lanes (SSE2): every product fits (the
/// blue one as 4 cb + (cb >> 5) = (258 cb) >> 6), packus is the 0-255 clamp
#[cfg(target_arch = "x86_64")]
unsafe fn csc_sse(mb: &[u8; 384], th0: u32, th1: u32, sgn: bool) -> [u32; 256] {
    use std::arch::x86_64::*;
    let z = _mm_setzero_si128();
    let one = _mm_set1_epi16(1);
    // chroma terms of the 8 rows of samples, as 16-bit lanes
    let mut rc = [z; 8];
    let mut gc = [z; 8];
    let mut bc = [z; 8];
    for r in 0..8 {
        let cb8 = _mm_loadl_epi64(mb.as_ptr().add(256 + 8 * r) as *const __m128i);
        let cr8 = _mm_loadl_epi64(mb.as_ptr().add(320 + 8 * r) as *const __m128i);
        let off = _mm_set1_epi16(128);
        let cb = _mm_sub_epi16(_mm_unpacklo_epi8(cb8, z), off);
        let cr = _mm_sub_epi16(_mm_unpacklo_epi8(cr8, z), off);
        rc[r] = _mm_srai_epi16(_mm_mullo_epi16(cr, _mm_set1_epi16(0xCC)), 6);
        gc[r] = _mm_add_epi16(_mm_srai_epi16(_mm_mullo_epi16(cr, _mm_set1_epi16(-0x68)), 6),
            _mm_srai_epi16(_mm_mullo_epi16(cb, _mm_set1_epi16(-0x32)), 6));
        bc[r] = _mm_add_epi16(_mm_slli_epi16(cb, 2), _mm_srai_epi16(cb, 5));
    }
    // thresholds: m < th as min(m, th - 1) == m (th 0: never; above 255: always)
    let lim = |t: u32| -> Option<__m128i> { (t > 0).then(|| _mm_set1_epi8((t.min(256) - 1) as u8 as i8)) };
    let (l0, l1) = (lim(th0), lim(th1));
    let flip = _mm_set1_epi32(if sgn { 0x80_8080 } else { 0 });
    let mut out = [0u32; 256];
    for y in 0..16 {
        let yy = _mm_loadu_si128(mb.as_ptr().add(16 * y) as *const __m128i);
        let lum = |h: __m128i| _mm_srli_epi16(_mm_mullo_epi16(_mm_subs_epu16(h, _mm_set1_epi16(16)), _mm_set1_epi16(0x95)), 6);
        let (ll, lh) = (lum(_mm_unpacklo_epi8(yy, z)), lum(_mm_unpackhi_epi8(yy, z)));
        let r = y / 2;
        let ch = |c: __m128i| -> __m128i {
            // each sample covers 2 pixels: lanes doubled, 8 low pixels then 8 high
            let (lo, hi) = (_mm_unpacklo_epi16(c, c), _mm_unpackhi_epi16(c, c));
            let a = _mm_srai_epi16(_mm_add_epi16(_mm_add_epi16(ll, lo), one), 1);
            let b = _mm_srai_epi16(_mm_add_epi16(_mm_add_epi16(lh, hi), one), 1);
            _mm_packus_epi16(a, b)
        };
        let (rr, gg, bb) = (ch(rc[r]), ch(gc[r]), ch(bc[r]));
        let m = _mm_max_epu8(_mm_max_epu8(rr, gg), bb);
        let below = |l: Option<__m128i>| l.map_or(z, |l| _mm_cmpeq_epi8(_mm_min_epu8(m, l), m));
        let (u0, u1) = (below(l0), below(l1));
        // alpha 80h, 40h under TH1; the whole pixel 0 under TH0
        let a = _mm_andnot_si128(u1, _mm_set1_epi8(0x80u8 as i8));
        let a = _mm_or_si128(a, _mm_and_si128(u1, _mm_set1_epi8(0x40)));
        let keep = |v: __m128i| _mm_andnot_si128(u0, v);
        let (rr, gg, bb, a) = (keep(rr), keep(gg), keep(bb), keep(a));
        let (rg_l, rg_h) = (_mm_unpacklo_epi8(rr, gg), _mm_unpackhi_epi8(rr, gg));
        let (ba_l, ba_h) = (_mm_unpacklo_epi8(bb, a), _mm_unpackhi_epi8(bb, a));
        let px = [_mm_unpacklo_epi16(rg_l, ba_l), _mm_unpackhi_epi16(rg_l, ba_l),
            _mm_unpacklo_epi16(rg_h, ba_h), _mm_unpackhi_epi16(rg_h, ba_h)];
        for (k, p) in px.iter().enumerate() {
            _mm_storeu_si128(out.as_mut_ptr().add(16 * y + 4 * k) as *mut __m128i, _mm_xor_si128(*p, flip));
        }
    }
    out
}

/// RGBA32 to RGB555 + A (alpha bit when the alpha was 40h), dithered when DTE
fn to_rgb16(rgb: &[u32; 256], dte: bool) -> [u16; 256] {
    const DITHER: [[i32; 4]; 4] = [[-4, 0, -3, 1], [2, -2, 3, -1], [-3, 1, -4, 0], [3, -1, 2, -2]];
    let mut out = [0u16; 256];
    for i in 0..16 {
        for j in 0..16 {
            let p = rgb[i * 16 + j];
            let d = if dte { DITHER[i & 3][j & 3] } else { 0 };
            let c = |s: u32| (((p >> s & 0xFF) as i32 + d).clamp(0, 255) >> 3) as u16;
            let a = (p >> 24 == 0x40) as u16;
            out[i * 16 + j] = c(0) | c(8) << 5 | c(16) << 10 | a << 15;
        }
    }
    out
}

/// `rgb_out` onto the end of `out`
fn rgb_into(rgb: &[u32; 256], ofm: bool, dte: bool, out: &mut Vec<u128>) {
    if ofm {
        let h = to_rgb16(rgb, dte);
        out.extend(h.chunks_exact(8).map(|c| c.iter().enumerate().fold(0u128, |q, (j, &v)| q | (v as u128) << (16 * j))));
    } else {
        out.extend(rgb.chunks_exact(4).map(|c| c.iter().enumerate().fold(0u128, |q, (j, &v)| q | (v as u128) << (32 * j))));
    }
}

fn rgb_out(rgb: &[u32; 256], ofm: bool, dte: bool) -> Vec<u128> {
    if ofm {
        let h = to_rgb16(rgb, dte);
        h.chunks_exact(8).map(|c| c.iter().enumerate().fold(0u128, |q, (j, &v)| q | (v as u128) << (16 * j))).collect()
    } else {
        rgb.chunks_exact(4).map(|c| c.iter().enumerate().fold(0u128, |q, (j, &v)| q | (v as u128) << (32 * j))).collect()
    }
}

/// `rgb_out` through bytes (tests)
#[cfg(test)]
fn rgb_out_ref(rgb: &[u32; 256], ofm: bool, dte: bool) -> Vec<u128> {
    let bytes: Vec<u8> = if ofm {
        to_rgb16(rgb, dte).iter().flat_map(|p| p.to_le_bytes()).collect()
    } else {
        rgb.iter().flat_map(|p| p.to_le_bytes()).collect()
    };
    bytes.chunks(16).map(|c| u128::from_le_bytes(c.try_into().unwrap())).collect()
}
