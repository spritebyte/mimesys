//! The Graphics Synthesizer: privileged registers (display, CSR / IMR), the general
//! registers written through the GIF, the vertex queue, host <-> local transfers, the CLUT
//! buffer, and the display read-out. Drawing is `draw.rs`, memory layouts `mem.rs`.
//! From the GS user's manual as summarised by ps2tek.
//!
//! The GIF (`feed`) takes 128-bit quadwords from PATH3 (the GIF DMA channel and the GIF
//! FIFO at 1000_6000): GIFtags, then PACKED / REGLIST / IMAGE data.

pub mod draw;
mod front;
pub use front::{thread_on as thread_on, Gs};
pub mod mem;
#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

// general registers
pub const PRIM: usize = 0x00;
pub const RGBAQ: usize = 0x01;
pub const ST: usize = 0x02;
pub const UV: usize = 0x03;
pub const XYZF2: usize = 0x04;
pub const XYZ2: usize = 0x05;
pub const TEX0_1: usize = 0x06;
pub const TEX0_2: usize = 0x07;
pub const CLAMP_1: usize = 0x08;
pub const FOG: usize = 0x0A;
pub const XYZF3: usize = 0x0C;
pub const XYZ3: usize = 0x0D;
pub const TEX1_1: usize = 0x14;
pub const TEX2_1: usize = 0x16;
pub const TEX2_2: usize = 0x17;
pub const XYOFFSET_1: usize = 0x18;
pub const PRMODECONT: usize = 0x1A;
pub const PRMODE: usize = 0x1B;
pub const TEXCLUT: usize = 0x1C;
pub const TEXA: usize = 0x3B;
pub const FOGCOL: usize = 0x3D;
pub const SCISSOR_1: usize = 0x40;
pub const ALPHA_1: usize = 0x42;
pub const DTHE: usize = 0x45;
pub const COLCLAMP: usize = 0x46;
pub const TEST_1: usize = 0x47;
pub const PABE: usize = 0x49;
pub const FBA_1: usize = 0x4A;
pub const FRAME_1: usize = 0x4C;
pub const ZBUF_1: usize = 0x4E;
pub const BITBLTBUF: usize = 0x50;
pub const TRXPOS: usize = 0x51;
pub const TRXREG: usize = 0x52;
pub const TRXDIR: usize = 0x53;
pub const HWREG: usize = 0x54;
pub const SIGNAL: usize = 0x60;
pub const FINISH: usize = 0x61;

/// EE cycles from a FINISH write to CSR.FINISH (`Gs::finish_wait`)
pub const FINISH_DELAY: u32 = 1000;
pub const LABEL: usize = 0x62;

// privileged registers (1200_0000 + 10h each)
pub const PMODE: usize = 0;
pub const SMODE2: usize = 2;
pub const DISPFB1: usize = 7;
pub const DISPLAY1: usize = 8;
pub const DISPFB2: usize = 9;
pub const DISPLAY2: usize = 10;
pub const BGCOLOR: usize = 14;

#[inline]
pub fn bits(v: u64, lo: u32, n: u32) -> u32 { ((v >> lo) & ((1u64 << n) - 1)) as u32 }

#[derive(Clone, Copy, Default, Serialize, Deserialize, Debug, PartialEq)]
pub struct Vertex {
    /// screen position, 12.4 fixed point, after XYOFFSET
    pub x: i32,
    pub y: i32,
    pub z: u32,
    pub f: u8,
    pub rgba: [u8; 4],
    pub q: f32,
    pub s: f32,
    pub t: f32,
    /// UV, 10.4 fixed point (texels × 16)
    pub u: u32,
    pub v: u32,
}

/// A host -> local transfer in progress
#[derive(Default, Clone, Serialize, Deserialize)]
struct Transfer {
    active: bool,
    x: u32,
    y: u32,
    /// leftover bytes of a partly sent pixel group
    pending: Vec<u8>,
}

/// Local -> local transfer (BITBLTBUF, TRXPOS, TRXREG as they were)
fn local_to_local(vram: &mut [u8], bb: u64, pos: u64, reg: u64) {
    let (sbp, sbw, spsm) = (bits(bb, 0, 14), bits(bb, 16, 6), bits(bb, 24, 6));
    let (dbp, dbw, dpsm) = (bits(bb, 32, 14), bits(bb, 48, 6), bits(bb, 56, 6));
    let (sx, sy, dx, dy) = (bits(pos, 0, 11), bits(pos, 16, 11), bits(pos, 32, 11), bits(pos, 48, 11));
    let (w, h) = (bits(reg, 0, 12), bits(reg, 32, 12));
    for y in 0..h {
        for x in 0..w {
            let p = mem::read(vram, spsm, sx + x, sy + y, sbp, sbw);
            mem::write(vram, dpsm, dx + x, dy + y, dbp, dbw, p);
        }
    }
}

/// A GIF path's tag state (the packet it is in)
#[derive(Default, Clone, Serialize, Deserialize)]
struct GifTag {
    active: bool,
    nloop: u32,
    flg: u32,
    nreg: u32,
    regs: u64,
    /// which register of the loop is next
    reg: u32,
    /// PACKED RGBAQ takes Q from the last ST
    q: f32,
}

/// The GS's drawing half: GIF packets → registers → primitives → batches. It runs on its
/// own thread when `Gs::use_thread` says so (`Gs` derefs to it, waiting for that thread
/// first); everything the EE can see stays in `Gs`
pub struct GsDraw {
    pub regs: Vec<u64>,
    pub vram: Vec<u8>,
    /// the vertex queue and how many are in it
    queue: [Vertex; 3],
    count: usize,
    /// for fans: the first vertex stays
    fan_first: Option<Vertex>,
    xfer: Transfer,
    /// local -> host transfer (TRXDIR 1) data packed into quadwords, for `Gs::readback`
    rb_out: std::collections::VecDeque<u128>,
    /// debugging: print register writes (vertices left out)
    pub trace: bool,
    /// debugging (GS_TRACE): quadwords fed so far (printed with each register write)
    pub trace_qw: u64,
    gif: GifTag,
    /// The VIF side's packet (PATH1 XGKICK / PATH2 DIRECT, in stream order), kept apart
    /// from PATH3's (`gif`): the GIF switches paths only between packets (and between
    /// IMAGE slices in IMT mode), so one path's data never lands inside another's packet.
    /// Baldur's Gate: Dark Alliance sends a DIRECT FINISH while a PATH3 IMT texture upload
    /// is half way: mixed into one tag state, the FINISH went in as image data and the
    /// rest of the image as register writes.
    gif_vif: GifTag,
    /// 1 while the VIF side's quadwords are being fed (`set_path`)
    side: u8,
    /// debugging (PS2_REC_JUNK): a FRAME register was given a pixel format that doesn't
    /// exist (GIF data taken for register writes)
    pub junk: bool,
    /// the CLUT buffer (raw entries, 16-bit formats in the low half), and the CBP0 / CBP1
    /// copies TEX0's CLD compares against
    pub clut: Vec<u32>,
    cbp: [u32; 2],
    /// debugging: primitives drawn, pixels written
    pub prims: u64,
    pub pixels: u64,
    /// primitives waiting to be drawn (drawn before anything reads local memory, and at
    /// the end of every frame)
    pub(crate) batch: draw::Batch,
    /// time spent drawing (speed report)
    pub draw_ns: u64,
    /// batches drawn
    pub flushes: u64,
    /// primitives drawn from a texture snapshot (`draw::SNAP_AREA`)
    pub snaps: u64,
    /// time the drawing threads spent (speed report)
    pub draw_busy_ns: u64,
    /// times the emulation waited for drawing
    pub syncs: u64,
    /// batches handed to the drawing threads
    pub(crate) pend: draw::Pending,
    /// host -> local bytes not yet queued, and the pixel they start at
    up: Vec<u8>,
    up_start: u64,
    /// the newest picture the drawing side has read out (RGBA8, width, height)
    shown: std::sync::Arc<std::sync::Mutex<Shown>>,
    /// display readouts done (`display_enqueue`; `Gs::display_queued` waits on it)
    pub(super) shown_n: std::sync::Arc<std::sync::atomic::AtomicU64>,
    /// the GS thread's readouts, by parity of their number (`Gs::display_queued`)
    pub(super) shown_k: [std::sync::Arc<std::sync::Mutex<Shown>>; 2],
    /// the queue position of the last frame's readout
    frame_mark: Option<u64>,
    /// the drawing settings (`ctx()`) since the last register write that changes them,
    /// and whether its filtering depends on RGBAQ's Q (then worked out per primitive)
    pub(super) ctx_cache: Option<(std::sync::Arc<draw::Ctx>, bool)>,
    /// bumped whenever the settings `ctx_now` hands out may differ from the last
    pub(super) ctx_gen: u64,
}

impl Drop for GsDraw {
    fn drop(&mut self) { self.sync(); }
}

impl Default for Gs {
    fn default() -> Self { Self::new() }
}

/// A recorded frame: "GSF1", the GS's state (bincode) at the frame's start, the
/// quadwords fed during it, the privileged registers at its end, then (optional) "GSP1",
/// a count and (quadword index, side) pairs where the feeding path changed (`set_path`;
/// none: all PATH3)
pub fn frame_file(state: &[u8], qs: &[u128], sides: &[(u64, u8)], pregs: &[u64; 15]) -> Vec<u8> {
    let mut out = b"GSF1".to_vec();
    out.extend_from_slice(&(state.len() as u64).to_le_bytes());
    out.extend_from_slice(state);
    out.extend_from_slice(&(qs.len() as u64).to_le_bytes());
    for q in qs { out.extend_from_slice(&q.to_le_bytes()); }
    for p in pregs { out.extend_from_slice(&p.to_le_bytes()); }
    if !sides.is_empty() {
        out.extend_from_slice(b"GSP1");
        out.extend_from_slice(&(sides.len() as u64).to_le_bytes());
        for &(i, s) in sides { out.extend_from_slice(&i.to_le_bytes()); out.extend_from_slice(&(s as u64).to_le_bytes()); }
    }
    out
}

/// `PS2_GS_SIGNAL_WAIT=0`: a SIGNAL lands at once even when CSR.SIGNAL is set (before 0447)
/// A GIF tag resets the PACKED Q to 1.0 (`feed_tag`)
fn tag_q_on() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_GS_TAG_Q").map_or(true, |v| v.trim() != "0"))
}

pub(super) fn sig_wait_on() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_GS_SIGNAL_WAIT").map_or(true, |v| v.trim() != "0"))
}

/// Play a recorded frame back: the GS after it
pub fn replay(file: &[u8]) -> Option<Gs> { replay_with(file, |_| ()).map(|r| r.0) }

/// `replay`, with `before` seeing the recorded state before the frame's data
pub fn replay_with<T>(file: &[u8], before: impl FnOnce(&Gs) -> T) -> Option<(Gs, T)> {
    if file.get(..4)? != b"GSF1" { return None; }
    let n = u64::from_le_bytes(file.get(4..12)?.try_into().ok()?) as usize;
    let cfg = bincode::config::standard().with_fixed_int_encoding();
    let (mut gs, _): (Gs, usize) = bincode::serde::decode_from_slice(file.get(12..12 + n)?, cfg).ok()?;
    gs.trace = std::env::var("GS_TRACE").is_ok();
    gs.sig_free = true;
    // GS_REPLAY_THREAD=1: the drawing half on its own thread, as in a game (`Gs::use_thread`)
    if std::env::var_os("GS_REPLAY_THREAD").is_some() { gs.use_thread(true); }
    let mut at = 12 + n;
    let count = u64::from_le_bytes(file.get(at..at + 8)?.try_into().ok()?) as usize;
    at += 8;
    let seen = before(&gs);
    let feed = std::env::var("GS_NOFEED").is_err();
    let limit = std::env::var("GS_LIMIT").ok().and_then(|v| v.parse::<usize>().ok()).unwrap_or(usize::MAX);
    // GS_ZERO=blocks: clear VRAM up to that block first (to see one frame's own drawing)
    if let Ok(b) = std::env::var("GS_ZERO") {
        let n = (usize::from_str_radix(&b, 16).unwrap_or(0) * 256).min(gs.vram.len());
        gs.vram[..n].fill(0);
    }
    let qat = at;
    at += 16 * count;
    let pregs: Vec<u64> = (0..15).map(|k| file.get(at + 8 * k..at + 8 * k + 8).map(|b| u64::from_le_bytes(b.try_into().unwrap()))).collect::<Option<_>>()?;
    at += 8 * 15;
    let mut sides = Vec::new();
    if file.get(at..at + 4) == Some(b"GSP1") {
        let n = u64::from_le_bytes(file.get(at + 4..at + 12)?.try_into().ok()?) as usize;
        for k in 0..n {
            let o = at + 12 + 16 * k;
            sides.push((u64::from_le_bytes(file.get(o..o + 8)?.try_into().ok()?), file.get(o + 8).copied()?));
        }
    }
    let mut si = 0;
    // (runs between path changes go in whole, as the emulation feeds them: `feed_all`;
    // GS_REPLAY_EACH=1: a quadword at a time)
    let each = std::env::var_os("GS_REPLAY_EACH").is_some();
    let mut run: Vec<u128> = Vec::new();
    for k in 0..count.min(if feed { limit } else { 0 }) {
        let q = u128::from_le_bytes(file.get(qat + 16 * k..qat + 16 * k + 16)?.try_into().ok()?);
        if si < sides.len() && sides[si].0 <= k as u64 {
            gs.feed_all(&run);
            run.clear();
            while si < sides.len() && sides[si].0 <= k as u64 { gs.set_path(if sides[si].1 == 1 { 2 } else { 3 }); si += 1; }
        }
        if each { gs.feed(q); } else { run.push(q); }
    }
    gs.feed_all(&run);
    gs.set_path(3);
    for k in 0..15 { gs.pregs[k] = pregs[k]; }
    Some((gs, seen))
}

impl GsDraw {
    pub fn new() -> Self {
        Self {
            regs: vec![0; 0x63], vram: vec![0; mem::VRAM_SIZE],
            queue: [Vertex::default(); 3], count: 0, fan_first: None,
            xfer: Transfer::default(), rb_out: Default::default(), trace: false, trace_qw: 0, gif: GifTag::default(), gif_vif: GifTag::default(), side: 0, junk: false,
            clut: vec![0; 512], cbp: [0; 2], prims: 0, pixels: 0, batch: Default::default(), draw_ns: 0, flushes: 0, snaps: 0, draw_busy_ns: 0, syncs: 0, pend: Default::default(), up: Vec::new(), up_start: 0, shown: Default::default(), shown_n: Default::default(), shown_k: Default::default(), frame_mark: None, ctx_cache: None, ctx_gen: 0,
        }.with_reset_regs()
    }

    /// Power-on values: PRMODECONT.AC = 1 (attributes from PRIM)
    fn with_reset_regs(mut self) -> Self {
        self.regs[PRMODECONT] = 1;
        self
    }

    /// CSR RESET: the GIF's packet state and any transfer start over
    pub(super) fn reset_gif(&mut self) {
        self.gif = GifTag::default(); self.gif_vif = GifTag::default(); self.xfer = Transfer::default();
    }

    /// The side the next quadwords come from (0 PATH3, 1 the VIF side)
    pub(super) fn set_side(&mut self, side: u8) { self.side = side; }

    /// One quadword of GIF data (`Gs::feed` saw to SIGNAL / FINISH / LABEL / readbacks)
    pub(super) fn feed_draw(&mut self, q: u128) {
        if self.trace { self.trace_qw += 1; }
        self.feed_now(q);
    }

    fn feed_now(&mut self, q: u128) {
        if self.side == 0 { return self.feed_tag(q); }
        // (PACKED's Q from ST is shared)
        let qv = self.gif.q;
        std::mem::swap(&mut self.gif, &mut self.gif_vif);
        self.gif.q = qv;
        self.feed_tag(q);
        let qv = self.gif.q;
        std::mem::swap(&mut self.gif, &mut self.gif_vif);
        self.gif.q = qv;
    }

    fn feed_tag(&mut self, q: u128) {
        let g = &mut self.gif;
        if !g.active {
            let lo = q as u64;
            g.nloop = bits(lo, 0, 15);
            g.flg = bits(lo, 58, 2);
            g.nreg = match bits(lo, 60, 4) { 0 => 16, n => n };
            g.regs = (q >> 64) as u64;
            g.reg = 0;
            g.active = g.nloop > 0;
            // a tag that sends anything starts Q (PACKED RGBAQ's Q) at 1.0 (as PCSX2's GIF
            // transfer; Maximo's PRESS START sends RGBAQ before its first ST: the P read the
            // logo's Q and came out as garbage). PS2_GS_TAG_Q=0: Q carries over
            if g.active && tag_q_on() { g.q = 1.0; }
            // PRE: PRIM comes with the tag (PACKED only)
            if lo >> 46 & 1 != 0 && g.flg == 0 { self.write_reg(PRIM, bits(lo, 47, 11) as u64); }
            return;
        }
        match g.flg {
            0 => {
                let r = (g.regs >> (4 * g.reg)) & 0xF;
                self.packed(r as u32, q);
                self.next_reg();
            }
            1 => {
                // REGLIST: two registers a quadword
                for half in 0..2 {
                    if !self.gif.active { break; }
                    let r = (self.gif.regs >> (4 * self.gif.reg)) & 0xF;
                    let v = (q >> (64 * half)) as u64;
                    if r != 0xE && r != 0xF { self.write_reg(r as usize, v); }
                    self.next_reg();
                }
            }
            _ => {
                // IMAGE: data for HWREG
                self.write_reg(HWREG, q as u64);
                self.write_reg(HWREG, (q >> 64) as u64);
                let g = &mut self.gif;
                g.nloop -= 1;
                if g.nloop == 0 { g.active = false; }
            }
        }
    }

    fn next_reg(&mut self) {
        let g = &mut self.gif;
        g.reg += 1;
        if g.reg >= g.nreg {
            g.reg = 0;
            g.nloop -= 1;
            if g.nloop == 0 { g.active = false; }
        }
    }

    /// A PACKED register
    fn packed(&mut self, r: u32, q: u128) {
        let lo = q as u64;
        let hi = (q >> 64) as u64;
        match r {
            0x0 => self.write_reg(PRIM, lo & 0x7FF),
            0x1 => {
                let v = bits(lo, 0, 8) as u64 | (bits(lo, 32, 8) as u64) << 8 | (bits(hi, 0, 8) as u64) << 16
                    | (bits(hi, 32, 8) as u64) << 24 | (self.gif.q.to_bits() as u64) << 32;
                self.write_reg(RGBAQ, v);
            }
            0x2 => {
                self.gif.q = f32::from_bits(hi as u32);
                self.write_reg(ST, lo);
            }
            0x3 => self.write_reg(UV, bits(lo, 0, 14) as u64 | (bits(lo, 32, 14) as u64) << 16),
            0x4 | 0xC => {
                let v = bits(lo, 0, 16) as u64 | (bits(lo, 32, 16) as u64) << 16
                    | (bits(hi, 4, 24) as u64) << 32 | (bits(hi, 36, 8) as u64) << 56;
                let adc = hi >> 47 & 1 != 0;
                self.write_reg(if r == 0xC || adc { XYZF3 } else { XYZF2 }, v);
            }
            0x5 | 0xD => {
                let v = bits(lo, 0, 16) as u64 | (bits(lo, 32, 16) as u64) << 16 | (hi & 0xFFFF_FFFF) << 32;
                let adc = hi >> 47 & 1 != 0;
                self.write_reg(if r == 0xD || adc { XYZ3 } else { XYZ2 }, v);
            }
            0xA => self.write_reg(FOG, (bits(hi, 36, 8) as u64) << 56),
            0xE => self.write_reg(bits(hi, 0, 8) as usize, lo),
            0xF => {}
            _ => self.write_reg(r as usize, lo),
        }
    }

    // ------------------------------------------------------------------ registers

    pub fn write_reg(&mut self, r: usize, v: u64) {
        if self.trace {
            println!("GS {:02X} = {v:016X} @{}", r, self.trace_qw);
        }
        if r >= self.regs.len() { return; }
        // (vertex data and transfers leave the drawing settings as they are)
        // (a register rewritten with its own value changes no setting: Jak and Daxter's
        // title writes the same TEX0 + CLUT load before nearly every primitive; the CLUT
        // version is tracked apart, `Ctx::cv`. PS2_GS_CTX_SAME=0: any write clears)
        if !matches!(r, RGBAQ | ST | UV | XYZF2 | XYZ2 | XYZF3 | XYZ3 | FOG | HWREG | SIGNAL | FINISH | LABEL
            | TEXFLUSH_REG | BITBLTBUF | TRXPOS | TRXREG | TRXDIR)
            && !(r < self.regs.len() && self.regs[r] == v && ctx_same_on() && !matches!(r, TEX2_1 | TEX2_2)) {
            self.ctx_cache = None;
        }
        match r {
            PRIM => {
                self.regs[PRIM] = v;
                self.count = 0;
                self.fan_first = None;
            }
            XYZF2 | XYZ2 | XYZF3 | XYZ3 => {
                self.regs[r] = v;
                let kick = r == XYZF2 || r == XYZ2;
                let with_f = r == XYZF2 || r == XYZF3;
                self.vertex(v, with_f, kick);
            }
            TEX0_1 | TEX0_2 => {
                self.regs[r] = v;
                self.load_clut(v);
            }
            TEX2_1 | TEX2_2 => {
                // TEX2 sets TEX0's PSM and CLUT fields (and loads the CLUT the same way):
                // KH2 loads its font's CLUT with it
                self.regs[r] = v;
                let t = if r == TEX2_1 { TEX0_1 } else { TEX0_2 };
                const MASK: u64 = 0x3F << 20 | !0u64 << 37;
                let v0 = (self.regs[t] & !MASK) | (v & MASK);
                self.regs[t] = v0;
                self.load_clut(v0);
            }
            TRXDIR => {
                self.regs[r] = v;
                self.start_transfer();
            }
            // a transfer's collected data lands with its own settings, before new ones
            // (Silent Hill 2 / 3 end a CLUT upload early and set up the next upload at
            // once: the rest went to the next texture's place, the CLUT stayed old)
            BITBLTBUF | TRXPOS | TRXREG => {
                if self.regs[r] != v { self.submit_upload(); }
                self.regs[r] = v;
            }
            HWREG => self.hwreg(v),
            // (their effects the EE sees: `Gs::ee_reg`)
            SIGNAL | FINISH | LABEL => self.regs[r] = v,
            TEXFLUSH_REG => {}
            FRAME_1 | 0x4D => {
                if !matches!(v >> 24 & 0x3F, 0x00 | 0x01 | 0x02 | 0x0A | 0x30 | 0x31 | 0x32 | 0x3A) { self.junk = true; }
                self.regs[r] = v;
            }
            _ => self.regs[r] = v,
        }
    }

    /// The drawing attributes: PRIM's, or PRMODE's when PRMODECONT.AC = 0
    pub fn prim_attr(&self) -> u64 {
        if self.regs[PRMODECONT] & 1 != 0 { self.regs[PRIM] } else { (self.regs[PRIM] & 7) | (self.regs[PRMODE] & !7) }
    }

    fn vertex(&mut self, xyz: u64, with_f: bool, kick: bool) {
        let attr = self.prim_attr();
        let ctx = bits(attr, 9, 1) as usize;
        let off = self.regs[XYOFFSET_1 + ctx];
        let rgbaq = self.regs[RGBAQ];
        let st = self.regs[ST];
        let uv = self.regs[UV];
        let vx = Vertex {
            x: bits(xyz, 0, 16) as i32 - bits(off, 0, 16) as i32,
            y: bits(xyz, 16, 16) as i32 - bits(off, 32, 16) as i32,
            z: if with_f { bits(xyz, 32, 24) } else { (xyz >> 32) as u32 },
            f: if with_f { bits(xyz, 56, 8) as u8 } else { bits(self.regs[FOG], 56, 8) as u8 },
            rgba: [rgbaq as u8, (rgbaq >> 8) as u8, (rgbaq >> 16) as u8, (rgbaq >> 24) as u8],
            q: f32::from_bits((rgbaq >> 32) as u32),
            s: f32::from_bits(st as u32),
            t: f32::from_bits((st >> 32) as u32),
            u: bits(uv, 0, 14),
            v: bits(uv, 16, 14),
        };
        let kind = attr & 7;
        let need = match kind { 0 => 1, 1 | 2 | 6 => 2, 7 => 0, _ => 3 };
        if need == 0 { return; }
        if self.count < 3 { self.queue[self.count] = vx; }
        self.count += 1;
        if kind == 5 && self.fan_first.is_none() { self.fan_first = Some(vx); }
        if self.count < need { return; }
        let q = self.queue;
        if kick {
            self.prims += 1;
            match kind {
                0 => self.draw_point(&q[0]),
                1 | 2 => self.draw_line(&q[0], &q[1]),
                6 => self.draw_sprite(&q[0], &q[1]),
                5 => { let f = self.fan_first.unwrap_or(q[0]); self.draw_triangle(&f, &q[1], &q[2]); }
                _ => self.draw_triangle(&q[0], &q[1], &q[2]),
            }
        }
        // what stays queued: strips keep the last vertices, fans the first and the last
        match kind {
            2 => { self.queue[0] = q[1]; self.count = 1; }
            4 => { self.queue[0] = q[1]; self.queue[1] = q[2]; self.count = 2; }
            5 => { self.queue[1] = q[2]; self.count = 2; }
            _ => self.count = 0,
        }
    }

    // ------------------------------------------------------------------ transfers

    fn start_transfer(&mut self) {
        // what came of a transfer cut short still lands first
        self.submit_upload();
        let dir = bits(self.regs[TRXDIR], 0, 2);
        xfer_log(dir, self.regs[BITBLTBUF], self.regs[TRXPOS], self.regs[TRXREG]);
        if crate::common::cpu::r5900::tl_on() {
            let (bb, reg) = (self.regs[BITBLTBUF], self.regs[TRXREG]);
            crate::common::cpu::r5900::tl(&format!("GS transfer dir {dir} DBP {:X} DBW {} PSM {:X} {}x{}",
                bits(bb, 32, 14), bits(bb, 48, 6), bits(bb, 56, 6), bits(reg, 0, 12), bits(reg, 32, 12)));
        }
        self.xfer = Transfer { active: false, x: 0, y: 0, pending: Vec::new() };
        self.up.clear();
        self.up_start = 0;
        match dir {
            // host -> local: the data is queued after what's queued now (no waiting)
            0 => { self.flush_for(draw::WHY_UPLOAD); self.xfer.active = true; }
            1 => self.local_to_host(),
            2 => {
                self.flush_for(draw::WHY_COPY);
                let (bb, pos, reg) = (self.regs[BITBLTBUF], self.regs[TRXPOS], self.regs[TRXREG]);
                self.queue_task(draw::TASK_COPY, move |vram, _| local_to_local(vram, bb, pos, reg));
            }
            _ => {}
        }
    }

    /// Host -> local data (HWREG or GIF IMAGE): 64 bits of packed pixels, collected and
    /// queued for the drawing side
    fn hwreg(&mut self, v: u64) {
        if !self.xfer.active { return; }
        xfer_data(v);
        self.up.extend_from_slice(&v.to_le_bytes());
        let reg = self.regs[TRXREG];
        let (w, h) = (bits(reg, 0, 12).max(1) as u64, bits(reg, 32, 12) as u64);
        let bpp = mem::xfer_bpp(bits(self.regs[BITBLTBUF], 56, 6)) as u64;
        let got = (self.up_start + self.up.len() as u64 * 8 / bpp).min(w * h);
        self.xfer.x = (got % w) as u32;
        self.xfer.y = (got / w) as u32;
        if got >= w * h {
            self.submit_upload();
            self.xfer.active = false;
        } else if self.up.len() >= 64 * 1024 {
            self.submit_upload();
        }
    }

    /// Queue the host -> local pixels collected so far (whole pixels; 4-bit: pairs)
    pub(super) fn submit_upload(&mut self) {
        if self.up.is_empty() { return; }
        let bb = self.regs[BITBLTBUF];
        let (dbp, dbw, dpsm) = (bits(bb, 32, 14), bits(bb, 48, 6), bits(bb, 56, 6));
        let pos = self.regs[TRXPOS];
        let (dx, dy) = (bits(pos, 32, 11), bits(pos, 48, 11));
        let reg = self.regs[TRXREG];
        let (w, h) = (bits(reg, 0, 12).max(1) as u64, bits(reg, 32, 12) as u64);
        let bpp = mem::xfer_bpp(dpsm) as u64;
        let left = (w * h).saturating_sub(self.up_start);
        let mut n = (self.up.len() as u64 * 8 / bpp).min(left);
        if bpp == 4 && n < left { n &= !1; }
        if n == 0 {
            if left == 0 { self.up.clear(); }
            return;
        }
        let used = ((n * bpp + 7) / 8) as usize;
        let data: Vec<u8> = self.up.drain(..used).collect();
        let start = self.up_start;
        self.up_start += n;
        if left == n { self.up.clear(); }
        self.queue_task(draw::TASK_UPLOAD, move |vram, _| {
            let vram: &mut [u8; mem::VRAM_SIZE] = vram.try_into().expect("VRAM size");
            let u = Upload { dbp, dbw, dx, dy, w, start, n, data: &data };
            match dpsm {
                mem::PSMCT32 if bpp == 32 => u.run::<{ mem::PSMCT32 }, 32>(vram),
                mem::PSMCT24 if bpp == 24 => u.run::<{ mem::PSMCT24 }, 24>(vram),
                mem::PSMCT16 if bpp == 16 => u.run::<{ mem::PSMCT16 }, 16>(vram),
                mem::PSMCT16S if bpp == 16 => u.run::<{ mem::PSMCT16S }, 16>(vram),
                mem::PSMT8 if bpp == 8 => u.run::<{ mem::PSMT8 }, 8>(vram),
                mem::PSMT4 if bpp == 4 => u.run::<{ mem::PSMT4 }, 4>(vram),
                _ => u.slow(vram, dpsm, bpp),
            }
        });
    }

    /// Local -> host: the source rectangle's pixels packed as a host -> local transfer
    /// would take them (32 / 24 / 16 / 8 / 4 bits), padded to whole quadwords
    fn local_to_host(&mut self) {
        // what's queued must be drawn before it's read
        self.flush();
        let bb = self.regs[BITBLTBUF];
        let (sbp, sbw, spsm) = (bits(bb, 0, 14), bits(bb, 16, 6), bits(bb, 24, 6));
        let pos = self.regs[TRXPOS];
        let (sx, sy) = (bits(pos, 0, 11), bits(pos, 16, 11));
        let reg = self.regs[TRXREG];
        let (w, h) = (bits(reg, 0, 12), bits(reg, 32, 12));
        let bpp = mem::xfer_bpp(spsm);
        let mut bytes: Vec<u8> = Vec::with_capacity((w * h * bpp / 8 + 16) as usize);
        let mut nibble: Option<u8> = None;
        for y in 0..h {
            for x in 0..w {
                let p = mem::read(&self.vram, spsm, sx + x, sy + y, sbp, sbw);
                match bpp {
                    32 => bytes.extend_from_slice(&p.to_le_bytes()),
                    24 => bytes.extend_from_slice(&p.to_le_bytes()[..3]),
                    16 => bytes.extend_from_slice(&(p as u16).to_le_bytes()),
                    8 => bytes.push(p as u8),
                    _ => match nibble.take() {
                        None => nibble = Some(p as u8 & 15),
                        Some(lo) => bytes.push(lo | (p as u8 & 15) << 4),
                    },
                }
            }
        }
        if let Some(lo) = nibble { bytes.push(lo); }
        while bytes.len() % 16 != 0 { bytes.push(0); }
        self.rb_out.clear();
        for q in bytes.chunks(16) { self.rb_out.push_back(u128::from_le_bytes(q.try_into().unwrap())); }
    }

    // ------------------------------------------------------------------ the CLUT

    /// TEX0's CLD: when the CLUT buffer loads from CBP (CSM1 layout only)
    fn load_clut(&mut self, tex0: u64) {
        let cbp = bits(tex0, 37, 14);
        let cld = bits(tex0, 61, 3);
        let load = match cld {
            1 => true,
            2 => { self.cbp[0] = cbp; true }
            3 => { self.cbp[1] = cbp; true }
            4 => { let l = self.cbp[0] != cbp; self.cbp[0] = cbp; l }
            5 => { let l = self.cbp[1] != cbp; self.cbp[1] = cbp; l }
            _ => false,
        };
        if !load { return; }
        let psm = bits(tex0, 20, 6);
        let cpsm = bits(tex0, 51, 4);
        let csa = bits(tex0, 56, 5);
        let eight = psm == mem::PSMT8 || psm == mem::PSMT8H;
        let cformat = if cpsm <= 1 { mem::PSMCT32 } else if cpsm == 0xA { mem::PSMCT16S } else { mem::PSMCT16 };
        let l = draw::ClutLoad { cbp, cformat, csa, eight };
        // inside the batch: the primitives after it read the new CLUT (no upload data
        // waiting here, and the batch hasn't drawn to the pages the load reads)
        if draw::clut_in_batch_on() && self.up.is_empty() && self.batch.has_cmds() && !self.batch.wrote(&l.pages()) {
            self.batch.cl.push(l);
            self.ctx_cache = None;
            return;
        }
        // queued: what's queued before draws with the old CLUT, what comes after with this
        self.flush_for(draw::WHY_CLUT);
        self.queue_task(draw::TASK_CLUT, move |vram, clut| l.apply(vram, clut));
    }

    // ------------------------------------------------------------------ the display

    /// The picture both read circuits show, as RGBA8, and its size
    pub fn display_with(&mut self, out: &mut Vec<u8>, pregs: &[u64; 15]) -> (usize, usize) {
        self.flush();
        display_from(&self.vram, pregs, out)
    }

    /// The display readout joins the drawing queue (the readout itself: `display_queued_with`)
    pub(super) fn display_enqueue(&mut self, pregs: [u64; 15], k: Option<u64>, field: bool) {
        self.flush_for(draw::WHY_DISPLAY);
        let shown = match k { Some(k) => self.shown_k[(k & 1) as usize].clone(), None => self.shown.clone() };
        let n = self.shown_n.clone();
        self.queue_task(draw::TASK_DISPLAY, move |vram, _| {
            let mut g = shown.lock().unwrap();
            let (w, h) = display_from(vram, &pregs, &mut g.0);
            g.1 = w;
            g.2 = h;
            g.3 = field;
            n.fetch_add(1, std::sync::atomic::Ordering::Release);
        });
        let mark = self.pend_submitted();
        if let Some(m) = self.frame_mark.replace(mark) { self.wait_until(m); }
    }

    /// The same with these display registers (PS2 VU1 thread: the last frame's, whose
    /// drawing is done)
    pub fn display_queued_with(&mut self, out: &mut Vec<u8>, pregs: [u64; 15], field: bool) -> (usize, usize, bool) {
        self.display_enqueue(pregs, None, field);
        if self.shown.lock().unwrap().1 == 0 { let m = self.pend_submitted(); self.wait_until(m); }
        let g = self.shown.lock().unwrap();
        out.clear();
        out.extend_from_slice(&g.0);
        super::cstat::note(super::cstat::DISPLAY, g.0.len());
        (g.1, g.2, g.3)
    }
}

/// A display readout: RGBA8 pixels, width, height and the field (CSR.FIELD) it was read in
pub(crate) type Shown = (Vec<u8>, usize, usize, bool);

/// One host -> local upload chunk: pixels `start..start + n` of a `w`-wide rectangle at
/// (dx, dy), packed in `data`
struct Upload<'a> { dbp: u32, dbw: u32, dx: u32, dy: u32, w: u64, start: u64, n: u64, data: &'a [u8] }

impl Upload<'_> {
    /// Pixel i of the data (bpp bits each; 4-bit: low nibble first)
    #[inline(always)]
    fn px(&self, bpp: u64, i: usize) -> u32 {
        let d = self.data;
        match bpp {
            32 => u32::from_le_bytes(d[4 * i..4 * i + 4].try_into().unwrap()),
            24 => d[3 * i] as u32 | (d[3 * i + 1] as u32) << 8 | (d[3 * i + 2] as u32) << 16,
            16 => u16::from_le_bytes([d[2 * i], d[2 * i + 1]]) as u32,
            8 => d[i] as u32,
            _ => (d[i / 2] >> (4 * (i & 1)) & 15) as u32,
        }
    }

    /// A row at a time, the format's addressing split into row and column parts (`Swz`)
    fn run<const P: u32, const BPP: u64>(&self, vram: &mut [u8; mem::VRAM_SIZE]) {
        let sw = mem::Swz::new(P, self.dbp, self.dbw);
        let (mut p, end) = (self.start, self.start + self.n);
        while p < end {
            let (x0, y) = (p % self.w, p / self.w);
            let x1 = self.w.min(x0 + end - p);
            let r = sw.row_as(P, self.dy + y as u32);
            let i0 = (p - self.start) as usize;
            for x in x0..x1 {
                let a = sw.at_as(P, r, sw.col_as(P, self.dx + x as u32));
                mem::write_at(vram, P, a, self.px(BPP, i0 + (x - x0) as usize));
            }
            p += x1 - x0;
        }
    }

    /// Any format, a pixel at a time
    fn slow(&self, vram: &mut [u8], dpsm: u32, bpp: u64) {
        for k in 0..self.n {
            let p = self.start + k;
            let (x, y) = ((p % self.w) as u32, (p / self.w) as u32);
            mem::write(vram, dpsm, self.dx + x, self.dy + y, self.dbp, self.dbw, self.px(bpp, k as usize));
        }
    }
}

/// The picture both read circuits show, as RGBA8, and its size
fn display_from(vram: &[u8], pregs: &[u64; 15], out: &mut Vec<u8>) -> (usize, usize) {
        let pmode = pregs[PMODE];
        let (en1, en2) = (pmode & 1 != 0, pmode & 2 != 0);
        let mut circuits: Vec<usize> = [(en1, 0usize), (en2, 1)].iter().filter(|c| c.0).map(|c| c.1).collect();
        if circuits.is_empty() { circuits.push(1); }      // nothing on: circuit 2's settings
        // each circuit's screen rectangle (display clocks across, lines down) and scale
        struct Rect { k: usize, x: u32, y: u32, w: u32, h: u32, mh: u32, mv: u32 }
        let rects: Vec<Rect> = circuits.iter().map(|&k| {
            let d = pregs[DISPLAY1 + 2 * k];
            Rect { k, x: bits(d, 0, 12), y: bits(d, 12, 11), w: bits(d, 32, 12) + 1, h: bits(d, 44, 11) + 1,
                   mh: bits(d, 23, 4) + 1, mv: bits(d, 27, 2) + 1 }
        }).collect();
        // the picture spans both rectangles, scaled like the bigger one (DMC shows a
        // 64-line strip on circuit 1 over a 448-line circuit 2)
        let r = rects.iter().max_by_key(|r| r.w as u64 * r.h as u64).unwrap();
        let (mh, mv) = (r.mh, r.mv);
        let x0 = rects.iter().map(|r| r.x).min().unwrap();
        let y0 = rects.iter().map(|r| r.y).min().unwrap();
        let x1 = rects.iter().map(|r| r.x + r.w).max().unwrap();
        let y1 = rects.iter().map(|r| r.y + r.h).max().unwrap();
        let w = ((x1 - x0) / mh).clamp(1, 1024) as usize;
        let mut h = ((y1 - y0) / mv).clamp(1, 1024) as usize;
        let smode2 = pregs[SMODE2];
        // interlaced field mode: each field reads half the lines
        let field = smode2 & 1 != 0 && smode2 & 2 != 0;
        let fstep = if field { 2 } else { 1 };
        if field { h = (h / 2).max(1); }
        // the screen has only so many lines (NTSC 240 a field, PAL 288; SMODE1 CMOD 3 =
        // PAL): a taller DH reads no further (Legaia 2 sets DH 896 over 224-line buffers)
        let pal = pregs[1] >> 13 & 3 == 3;
        let lines = if pal { 288 } else { 240 } * if field || smode2 & 1 == 0 { 1 } else { 2 };
        h = h.min(lines / if field { 1 } else { mv as usize }).max(1);
        out.resize(w * h * 4, 0);
        let bg = pregs[BGCOLOR];
        let alp = bits(pmode, 8, 8);
        let mmod = pmode >> 5 & 1;
        let both = rects.len() == 2;
        // circuit 1 alone still blends over the background colour by ALP when MMOD = 1
        // (Jak fades its loading screens to black with ALP 0)
        let alone_blends = mmod == 1 && fixed_alpha_alone();
        // circuits in one common format: a row at a time (`Disp`)
        let psms: Vec<u32> = rects.iter().map(|r| bits(pregs[DISPFB1 + 2 * r.k], 15, 5)).collect();
        if !slow_display() && psms.iter().all(|&p| p == psms[0]) {
            // circuit 2 first (the background), circuit 1 merged over it
            let circ: Vec<Circ> = rects.iter().rev().map(|r| {
                let fb = pregs[DISPFB1 + 2 * r.k];
                Circ { fbp: bits(fb, 0, 9) * 32, fbw: bits(fb, 9, 6), dbx: bits(fb, 32, 11), dby: bits(fb, 43, 11),
                    x: r.x, y: r.y, w: r.w, h: r.h, mh: r.mh, mv: r.mv, replace: r.k == 1 || (!both && !alone_blends) }
            }).collect();
            let d = Disp { circ, x0, y0, mh, mv, fstep, w, h, bg: [bits(bg, 0, 8), bits(bg, 8, 8), bits(bg, 16, 8)], mmod, alp };
            let done = match (psms[0], d.circ.len()) {
                (mem::PSMCT32, 1) => { d.rows::<{ mem::PSMCT32 }, 1>(vram, out); true }
                (mem::PSMCT24, 1) => { d.rows::<{ mem::PSMCT24 }, 1>(vram, out); true }
                (mem::PSMCT16, 1) => { d.rows::<{ mem::PSMCT16 }, 1>(vram, out); true }
                (mem::PSMCT16S, 1) => { d.rows::<{ mem::PSMCT16S }, 1>(vram, out); true }
                (mem::PSMCT32, 2) => { d.rows::<{ mem::PSMCT32 }, 2>(vram, out); true }
                (mem::PSMCT24, 2) => { d.rows::<{ mem::PSMCT24 }, 2>(vram, out); true }
                (mem::PSMCT16, 2) => { d.rows::<{ mem::PSMCT16 }, 2>(vram, out); true }
                (mem::PSMCT16S, 2) => { d.rows::<{ mem::PSMCT16S }, 2>(vram, out); true }
                _ => false,
            };
            if done { return (w, h); }
        }
        for y in 0..h {
            let sy = y0 + y as u32 * mv * fstep;
            for x in 0..w {
                let sx = x0 + x as u32 * mh;
                let mut c = [bits(bg, 0, 8), bits(bg, 8, 8), bits(bg, 16, 8)];
                // circuit 2 first (the background), circuit 1 merged over it
                for r in rects.iter().rev() {
                    if sx < r.x || sx >= r.x + r.w || sy < r.y || sy >= r.y + r.h { continue; }
                    let (px, py) = ((sx - r.x) / r.mh, (sy - r.y) / (r.mv * fstep));
                    let fb = pregs[DISPFB1 + 2 * r.k];
                    let fbp = bits(fb, 0, 9) * 32;
                    let fbw = bits(fb, 9, 6);
                    let psm = bits(fb, 15, 5);
                    let (dbx, dby) = (bits(fb, 32, 11), bits(fb, 43, 11));
                    let p = mem::read(vram, psm, dbx + px, dby + py, fbp, fbw);
                    let (rgb, a) = draw::to_rgba(p, psm);
                    if r.k == 1 || (!both && !alone_blends) {
                        c = [rgb[0] as u32, rgb[1] as u32, rgb[2] as u32];
                    } else {
                        let a = if mmod == 1 { alp } else { (a as u32 * 2).min(255) };
                        for i in 0..3 { c[i] = (rgb[i] as u32 * a + c[i] * (255 - a)) / 255; }
                    }
                }
                let o = (y * w + x) * 4;
                out[o..o + 4].copy_from_slice(&[c[0] as u8, c[1] as u8, c[2] as u8, 255]);
            }
        }
        (w, h)
}

/// `display_from` a pixel at a time (tests)
#[cfg(test)]
pub(crate) fn display_from_slow(vram: &[u8], pregs: &[u64; 15], out: &mut Vec<u8>) -> (usize, usize) {
        let pmode = pregs[PMODE];
        let (en1, en2) = (pmode & 1 != 0, pmode & 2 != 0);
        let mut circuits: Vec<usize> = [(en1, 0usize), (en2, 1)].iter().filter(|c| c.0).map(|c| c.1).collect();
        if circuits.is_empty() { circuits.push(1); }      // nothing on: circuit 2's settings
        // each circuit's screen rectangle (display clocks across, lines down) and scale
        struct Rect { k: usize, x: u32, y: u32, w: u32, h: u32, mh: u32, mv: u32 }
        let rects: Vec<Rect> = circuits.iter().map(|&k| {
            let d = pregs[DISPLAY1 + 2 * k];
            Rect { k, x: bits(d, 0, 12), y: bits(d, 12, 11), w: bits(d, 32, 12) + 1, h: bits(d, 44, 11) + 1,
                   mh: bits(d, 23, 4) + 1, mv: bits(d, 27, 2) + 1 }
        }).collect();
        // the picture spans both rectangles, scaled like the bigger one (DMC shows a
        // 64-line strip on circuit 1 over a 448-line circuit 2)
        let r = rects.iter().max_by_key(|r| r.w as u64 * r.h as u64).unwrap();
        let (mh, mv) = (r.mh, r.mv);
        let x0 = rects.iter().map(|r| r.x).min().unwrap();
        let y0 = rects.iter().map(|r| r.y).min().unwrap();
        let x1 = rects.iter().map(|r| r.x + r.w).max().unwrap();
        let y1 = rects.iter().map(|r| r.y + r.h).max().unwrap();
        let w = ((x1 - x0) / mh).clamp(1, 1024) as usize;
        let mut h = ((y1 - y0) / mv).clamp(1, 1024) as usize;
        let smode2 = pregs[SMODE2];
        // interlaced field mode: each field reads half the lines
        let field = smode2 & 1 != 0 && smode2 & 2 != 0;
        let fstep = if field { 2 } else { 1 };
        if field { h = (h / 2).max(1); }
        // the screen has only so many lines (NTSC 240 a field, PAL 288; SMODE1 CMOD 3 =
        // PAL): a taller DH reads no further (Legaia 2 sets DH 896 over 224-line buffers)
        let pal = pregs[1] >> 13 & 3 == 3;
        let lines = if pal { 288 } else { 240 } * if field || smode2 & 1 == 0 { 1 } else { 2 };
        h = h.min(lines / if field { 1 } else { mv as usize }).max(1);
        out.resize(w * h * 4, 0);
        let bg = pregs[BGCOLOR];
        let alp = bits(pmode, 8, 8);
        let mmod = pmode >> 5 & 1;
        let both = rects.len() == 2;
        // circuit 1 alone still blends over the background colour by ALP when MMOD = 1
        // (Jak fades its loading screens to black with ALP 0)
        let alone_blends = mmod == 1 && fixed_alpha_alone();
        for y in 0..h {
            let sy = y0 + y as u32 * mv * fstep;
            for x in 0..w {
                let sx = x0 + x as u32 * mh;
                let mut c = [bits(bg, 0, 8), bits(bg, 8, 8), bits(bg, 16, 8)];
                // circuit 2 first (the background), circuit 1 merged over it
                for r in rects.iter().rev() {
                    if sx < r.x || sx >= r.x + r.w || sy < r.y || sy >= r.y + r.h { continue; }
                    let (px, py) = ((sx - r.x) / r.mh, (sy - r.y) / (r.mv * fstep));
                    let fb = pregs[DISPFB1 + 2 * r.k];
                    let fbp = bits(fb, 0, 9) * 32;
                    let fbw = bits(fb, 9, 6);
                    let psm = bits(fb, 15, 5);
                    let (dbx, dby) = (bits(fb, 32, 11), bits(fb, 43, 11));
                    let p = mem::read(vram, psm, dbx + px, dby + py, fbp, fbw);
                    let (rgb, a) = draw::to_rgba(p, psm);
                    if r.k == 1 || (!both && !alone_blends) {
                        c = [rgb[0] as u32, rgb[1] as u32, rgb[2] as u32];
                    } else {
                        let a = if mmod == 1 { alp } else { (a as u32 * 2).min(255) };
                        for i in 0..3 { c[i] = (rgb[i] as u32 * a + c[i] * (255 - a)) / 255; }
                    }
                }
                let o = (y * w + x) * 4;
                out[o..o + 4].copy_from_slice(&[c[0] as u8, c[1] as u8, c[2] as u8, 255]);
            }
        }
        (w, h)
}

/// PS2_GS_DISPLAY_SLOW=1: the display readout a pixel at a time (as before 0408)
/// Circuit 1 shown alone with PMODE MMOD = 1 blends over BGCOLOR by ALP, as the GS does
/// (and PCSX2); `PS2_DISP_FIXED_ALPHA=0`: shown as is (old). (MMOD = 0, the pixels' own
/// alpha, is still shown as is when alone.)
fn fixed_alpha_alone() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_DISP_FIXED_ALPHA").map_or(true, |v| v != "0"))
}

fn slow_display() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var("PS2_GS_DISPLAY_SLOW").map_or(false, |v| v == "1"))
}

/// A read circuit for `Disp`: its frame buffer, screen rectangle and scale, and whether it
/// replaces what's under it (else merged by PMODE's alpha)
struct Circ { fbp: u32, fbw: u32, dbx: u32, dby: u32, x: u32, y: u32, w: u32, h: u32, mh: u32, mv: u32, replace: bool }

/// The display readout a row at a time (`display_from`, circuits in one format)
struct Disp { circ: Vec<Circ>, x0: u32, y0: u32, mh: u32, mv: u32, fstep: u32, w: usize, h: usize, bg: [u32; 3], mmod: u64, alp: u32 }

impl Disp {
    /// `N` circuits (1 or 2), all in format `P`
    fn rows<const P: u32, const N: usize>(&self, vram: &[u8], out: &mut [u8]) {
        let vram: &[u8; mem::VRAM_SIZE] = vram.try_into().expect("VRAM size");
        let c: [&Circ; N] = std::array::from_fn(|k| &self.circ[k]);
        let sws: [mem::Swz; N] = std::array::from_fn(|k| mem::Swz::new(P, c[k].fbp, c[k].fbw));
        // each circuit's columns inside its rectangle, and their address parts
        const NONE: (usize, u32) = (usize::MAX, 0);
        let cols: Vec<[(usize, u32); N]> = (0..self.w).map(|x| {
            let sx = self.x0 + x as u32 * self.mh;
            std::array::from_fn(|k| if sx >= c[k].x && sx < c[k].x + c[k].w { sws[k].col_as(P, c[k].dbx + (sx - c[k].x) / c[k].mh) } else { NONE })
        }).collect();
        let merge = |a: u32, rgb: [u8; 3], under: [u32; 3]| -> [u32; 3] {
            std::array::from_fn(|i| (rgb[i] as u32 * a + under[i] * (255 - a)) / 255)
        };
        // rows split over a few threads (the drawing threads are idle meanwhile)
        // (big pictures only: starting threads costs ~0.1 ms)
        let parts = if self.w * self.h >= 200_000 { draw::draw_threads().clamp(1, 4) } else { 1 };
        let per = self.h.div_ceil(parts).max(1);
        std::thread::scope(|sc| for (p, chunk) in out[..self.w * self.h * 4].chunks_mut(per * self.w * 4).enumerate() {
            let (cols, sws, c, merge) = (&cols, &sws, &c, &merge);
            sc.spawn(move || for (j, row) in chunk.chunks_exact_mut(self.w * 4).enumerate() {
            let y = p * per + j;
            let sy = self.y0 + y as u32 * self.mv * self.fstep;
            let rows: [Option<(usize, u32)>; N] = std::array::from_fn(|k|
                (sy >= c[k].y && sy < c[k].y + c[k].h).then(|| sws[k].row_as(P, c[k].dby + (sy - c[k].y) / (c[k].mv * self.fstep))));
            for (px, cp) in row.chunks_exact_mut(4).zip(cols.iter()) {
                let mut col = self.bg;
                for k in 0..N {
                    let Some(rp) = rows[k] else { continue };
                    if cp[k].0 == usize::MAX { continue; }
                    let (rgb, a) = draw::to_rgba(mem::read_at(vram, P, sws[k].at_as(P, rp, cp[k])), P);
                    col = if c[k].replace { [rgb[0] as u32, rgb[1] as u32, rgb[2] as u32] } else {
                        merge(if self.mmod == 1 { self.alp } else { (a as u32 * 2).min(255) }, rgb, col)
                    };
                }
                px.copy_from_slice(&[col[0] as u8, col[1] as u8, col[2] as u8, 255]);
            }
            });
        });
    }
}

const TEXFLUSH_REG: usize = 0x3F;

/// Debugging: PS2_GS_XFER=bp (hex block) logs GS transfers whose destination (host->local,
/// local->local) or source (local->host, local->local) starts within 80h blocks of `bp`
/// ("all": every transfer); the first 300. A host->local transfer's line says which GIF
/// path set it up; then its first 64 bytes, how many bytes came (of how many) and through
/// which paths.
pub static FEED_PATH: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(3);

/// Set by the feeders: 2 = PATH1 / PATH2 (VU1 XGKICK, VIF1 DIRECT), 3 = PATH3 (GIF DMA),
/// 4 = the EE writing the GIF FIFO
pub fn set_feed_path(p: u8) { FEED_PATH.store(p, std::sync::atomic::Ordering::Relaxed); }

/// Debugging (PS2_GS_XFER): EE address the quadword being fed came from (FFFFFFFF unknown)
pub static FEED_SRC: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);
pub fn set_feed_src(a: u32) { FEED_SRC.store(a, std::sync::atomic::Ordering::Relaxed); }

/// "from EE 00123450 (last EE store pc .. ra ..)" for a logged upload's data
fn src_text() -> String {
    let a = FEED_SRC.load(std::sync::atomic::Ordering::Relaxed);
    if a == u32::MAX { return "from an unknown address".into(); }
    let pa = if a & 0x8000_0000 != 0 { a & 0x8000_3FFF } else { a & 0x01FF_FFFF };
    let place = if a & 0x8000_0000 != 0 { format!("scratchpad {:04X}", a & 0x3FFF) } else { format!("EE {pa:08X}") };
    format!("from {place} ({})", crate::common::cpu::r5900::wr_describe(pa))
}

#[derive(Default)]
struct XferLog { on: bool, data: Vec<u64>, printed: bool, got: u64, want: u64, paths: u8 }
/// Some transfer is being logged (`XferLog::on` of any)
static XFER_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Transfer logging is on (PS2_GS_XFER: it reads the emulation thread's feed state)
pub fn xfer_logging() -> bool { XFER_ON.load(std::sync::atomic::Ordering::Relaxed) }
static XFER: std::sync::Mutex<XferLog> =
    std::sync::Mutex::new(XferLog { on: false, data: Vec::new(), printed: false, got: 0, want: 0, paths: 0 });

fn path_names(m: u8) -> String {
    let n: Vec<&str> = [(4u8, "PATH1/2"), (8, "PATH3"), (16, "GIF FIFO")].iter().filter(|(b, _)| m & b != 0).map(|(_, s)| *s).collect();
    if n.is_empty() { "none".into() } else { n.join("+") }
}

/// A logged host->local transfer's data
fn xfer_data(v: u64) {
    // (PS2_GS_XFER off: nothing to lock; every upload quadword comes here)
    if !XFER_ON.load(std::sync::atomic::Ordering::Relaxed) { return; }
    let Ok(mut x) = XFER.lock() else { return };
    if !x.on { return; }
    // the source of the first 4 quadwords (one qword = 2 dwords), and of the last
    if x.got % 16 == 0 && (x.got < 64 || x.got + 16 >= x.want) {
        crate::dlog!("GS:   bytes {}..{} {}", x.got, x.got + 16, src_text());
    }
    x.got += 8;
    x.paths |= 1 << FEED_PATH.load(std::sync::atomic::Ordering::Relaxed);
    if !x.printed {
        x.data.push(v);
        if x.data.len() == 8 { xfer_words(&mut x); }
    }
    if x.got >= x.want { xfer_end(&mut x); }
}

fn xfer_words(x: &mut XferLog) {
    if x.printed || x.data.is_empty() { return; }
    let w: Vec<String> = x.data.iter().flat_map(|&v| [v as u32, (v >> 32) as u32]).map(|v| format!("{v:08X}")).collect();
    crate::dlog!("GS:   data (32-bit words) {}", w.join(" "));
    x.printed = true;
}

fn xfer_end(x: &mut XferLog) {
    if !x.on { return; }
    xfer_words(x);
    if crate::common::cpu::r5900::tl_on() {
        crate::common::cpu::r5900::tl("GS upload done (details below)");
        crate::common::cpu::r5900::tl_flush();
    }
    crate::dlog!("GS:   received {} of {} bytes, through {}", x.got, x.want, path_names(x.paths));
    *x = XferLog::default();
}

fn xfer_log(dir: u32, bb: u64, pos: u64, reg: u64) {
    static CFG: std::sync::OnceLock<Option<Option<u32>>> = std::sync::OnceLock::new();
    static N: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let Some(want) = *CFG.get_or_init(|| {
        let v = std::env::var("PS2_GS_XFER").ok()?;
        Some(if v == "all" { None } else { u32::from_str_radix(v.trim_start_matches("0x"), 16).ok() })
    }) else { return };
    XFER_ON.store(true, std::sync::atomic::Ordering::Relaxed);
    let Ok(mut x) = XFER.lock() else { return };
    // the last logged transfer, cut short
    xfer_end(&mut x);
    let (sbp, dbp) = (bits(bb, 0, 14) as u32, bits(bb, 32, 14) as u32);
    let near = |b: u32| want.is_none_or(|w| b.abs_diff(w) < 0x80);
    let hit = match dir { 0 => near(dbp), 1 => near(sbp), 2 => near(sbp) || near(dbp), _ => false };
    if !hit || N.fetch_add(1, std::sync::atomic::Ordering::Relaxed) >= 300 { return; }
    let dirs = ["host->local", "local->host", "local->local", "off"];
    if crate::common::cpu::r5900::tl_on() {
        crate::common::cpu::r5900::tl(&format!("GS upload to {dbp:04X} set up (details below)"));
        crate::common::cpu::r5900::tl_flush();
    }
    crate::dlog!("GS transfer {}: src {:04X} bw {} psm {:02X} -> dst {:04X} bw {} psm {:02X} | src pos {},{} dst pos {},{} | size {}x{} | set up through {}",
        dirs[dir as usize & 3], sbp, bits(bb, 16, 6), bits(bb, 24, 6), dbp, bits(bb, 48, 6), bits(bb, 56, 6),
        bits(pos, 0, 11), bits(pos, 16, 11), bits(pos, 32, 11), bits(pos, 48, 11), bits(reg, 0, 12), bits(reg, 32, 12),
        path_names(1 << FEED_PATH.load(std::sync::atomic::Ordering::Relaxed)));
    if dir == 0 {
        let bytes = bits(reg, 0, 12) as u64 * bits(reg, 32, 12) as u64 * mem::xfer_bpp(bits(bb, 56, 6)) as u64 / 8;
        *x = XferLog { on: true, want: bytes, ..Default::default() };
    }
}

/// Keep the drawing-settings cache when a register is rewritten with its own value
fn ctx_same_on() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_GS_CTX_SAME").map_or(true, |v| v.trim() != "0"))
}
