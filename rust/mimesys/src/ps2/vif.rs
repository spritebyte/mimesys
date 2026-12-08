//! VIF0 / VIF1: the VUs' DMA front ends (from ps2tek's VIF pages). Each word of the
//! stream is a command or its data:
//! - UNPACK (all formats: S / V2 / V3 / V4 × 32 / 16 / 8, V4-5) with the mask, the
//!   offset / difference modes, write-skipping and write-filling (STCYCL), and VIF1's
//!   double buffer (BASE / OFFSET / TOPS / DBF, the FLG bit)
//! - MPG into micro memory; MSCAL / MSCALF / MSCNT run the VU's program (to its end)
//! - VIF1's DIRECT / DIRECTHL go to the GS (PATH2), as do the VU1's XGKICKs (PATH1)
//!
//! - A command with the I bit (31) set raises the VIF's interrupt once it's done (unless
//!   ERR.MII) and stalls the VIF: later words wait in `pending` until FBRST.STC. The DMA
//!   channel has already finished by then; STAT's FQC shows the waiting words.
//!
//! Undefined fields (V2's Z / W, V3's W, write-filled rows with the mask off) are left
//! as they were.

use serde::{Deserialize, Serialize};
use std::collections::VecDeque;

use super::mtvu::{Cmd, Unpack};
use super::vu::Vu;

/// What a VIF writes to and starts
pub struct VifCtx<'a> {
    pub code: &'a mut [u8],
    pub data: &'a mut [u8],
    pub vu: &'a mut Vu,
    /// quadwords for the GS (DIRECT, and the VU program's XGKICKs)
    pub gs: &'a mut Vec<u128>,
    /// the GIF channel (PATH3) is running, and held by something other than MSKPATH3
    /// (GIF_MODE M3R / GIF_CTRL PSE): FLUSHA waits for an unmasked PATH3 to finish
    pub gif_running: bool,
    pub gif_held: bool,
    /// VU1 on its own thread (mtvu.rs): what would touch VU1 or the GS is queued here
    /// instead (`code`, `data`, `vu` are then unused stand-ins)
    pub q: Option<&'a mut Vec<Cmd>>,
}

impl VifCtx<'_> {
    /// A quadword for the GS (in order with VU1's XGKICKs)
    fn gs_push(&mut self, v: u128) {
        match self.q.as_deref_mut() {
            Some(q) => match q.last_mut() {
                Some(Cmd::Gs(2, g)) => g.push(v),
                _ => q.push(Cmd::Gs(2, vec![v])),
            },
            None => self.gs.push(v),
        }
    }

    /// Queued: micro code words from byte address `addr`
    fn code_push(&mut self, addr: u32, w: &[u32]) {
        let Some(q) = self.q.as_deref_mut() else { return };
        if let Some(Cmd::Code { addr: a, words }) = q.last_mut() {
            if *a + 4 * words.len() as u32 == addr { words.extend_from_slice(w); return; }
        }
        q.push(Cmd::Code { addr, words: w.to_vec() });
    }
}

#[derive(Default, Clone, Serialize, Deserialize)]
pub struct Vif {
    pub vif1: bool,
    /// STCYCL
    pub cl: u32,
    pub wl: u32,
    pub mode: u32,
    pub mask: u32,
    pub row: [u32; 4],
    pub col: [u32; 4],
    pub itop: u32,
    pub base: u32,
    pub ofst: u32,
    pub tops: u32,
    pub top: u32,
    pub dbf: bool,
    pub mark: u32,
    /// STAT.MRK: a MARK code ran since the EE last wrote the MARK register (not saved:
    /// save states and recordings keep their layout)
    #[serde(skip)]
    pub mrk: bool,
    /// ERR (bit 0 MII: no interrupts from the I bit)
    pub err: u32,
    /// VIF1's MSKPATH3: the GIF holds PATH3 (GIF_STAT M3P)
    #[serde(default)]
    pub mskpath3: bool,
    /// at a FLUSHA with PATH3 still sending: later words wait in `pending`
    #[serde(default)]
    pub flusha_wait: bool,
    /// just unmasked PATH3: waiting while it sends a packet
    #[serde(default)]
    pub p3_packet_wait: bool,
    /// stalled after an I-bit command (STAT VIS + INT) until FBRST.STC
    pub stalled: bool,
    /// words that arrived while stalled
    pub pending: VecDeque<u32>,
    /// the command being fed data (whole command word), and words still to come
    code: u32,
    left: u32,
    /// MPG / UNPACK destination
    addr: u32,
    /// DIRECT: words gathered for the current quadword; UNPACK: all its data
    buf: Vec<u32>,
    /// debugging
    #[serde(skip)]
    pub direct_qw: u64,
    #[serde(skip)]
    pub mscal: u64,
    #[serde(skip)]
    pub unpacks: u64,
    #[serde(skip)]
    pub irqs: u64,
    /// debugging (PS2_VU1_SRC): EE source address of each word not yet read, and of the
    /// current UNPACK's first data word
    #[serde(skip)]
    pub dbg_srcq: VecDeque<u32>,
    #[serde(skip)]
    dbg_first: u32,
    /// debugging (PS2_GS_XFER): the source of the word being read, and (index in the
    /// output, source) of each DIRECT quadword sent to the GS
    #[serde(skip)]
    dbg_word_src: u32,
    #[serde(skip)]
    pub dbg_gs_src: Vec<(usize, u32)>,
    /// debugging (PS2_VU1_WATCH): the last MPG / MSCAL / MSCNT codes
    #[serde(skip)]
    dbg_hist: std::collections::VecDeque<String>,
}

impl Vif {
    pub fn new(vif1: bool) -> Self { Self { vif1, ..Default::default() } }

    /// Debugging: the command being fed and what's left of it
    pub fn feeding(&self) -> String {
        format!("code {:08X} left {} addr {:X} buf {} | cl {} wl {} mode {} | pending {}", self.code, self.left, self.addr, self.buf.len(), self.cl, self.wl, self.mode, self.pending.len())
    }

    /// The VIF can't take more data now (an interrupt stall, a FLUSHA / MSKPATH3 wait for
    /// PATH3, or words already waiting): its DMA channel waits too
    pub fn blocked(&self) -> bool {
        self.stalled || self.flusha_wait || self.p3_packet_wait || !self.pending.is_empty()
    }

    /// VIF FIFO room (quadwords) while blocked: the DMA can still fill the 16-qw FIFO
    /// (Spy Hunter: a VIF1 chain ends while the VIF sits at an I-bit stall; stopping the
    /// DMA outright held its frames up until the interrupt handler gave up)
    pub fn fifo_room(&self) -> Option<u32> {
        if !self.blocked() { return None; }
        Some((64usize.saturating_sub(self.pending.len()) / 4) as u32)
    }

    /// STAT as the CPU reads it
    /// VIFn_CODE: the last VIFcode read (games pass flags to their VIF interrupt
    /// handler in its NUM field: Gran Turismo 3)
    pub fn code_reg(&self) -> u32 { self.code }

    pub fn stat(&self) -> u32 {
        let mut s = if self.left > 0 { 1 } else { 0 };   // VPS: waiting for data
        if self.stalled { s |= 1 << 10 | 1 << 11; }     // VIS, INT
        if self.mrk { s |= 1 << 6; }                     // MRK
        s | (self.pending.len().div_ceil(4).min(16) as u32) << 24
    }

    /// FBRST: RST (bit 0) drops everything; STC (bit 3) ends a stall
    pub fn fbrst(&mut self, v: u32) {
        if v & 1 != 0 {
            self.pending.clear();
            self.stalled = false;
            self.flusha_wait = false;
            self.p3_packet_wait = false;
            self.mrk = false;
            self.left = 0;
            self.buf.clear();
        }
        if v & 8 != 0 { self.stalled = false; }
    }

    /// Feed words; returns true if the VIF raised its interrupt (and stalled)
    pub fn feed(&mut self, words: &[u32], cx: &mut VifCtx) -> bool {
        if self.stalled || self.flusha_wait || self.p3_packet_wait || !self.pending.is_empty() {
            self.pending.extend(words);
            if self.stalled || self.flusha_wait || self.p3_packet_wait { return false; }
            while let Some(w) = self.pending.pop_front() {
                if self.word(w, cx) { return true; }
                if self.flusha_wait || self.p3_packet_wait { return false; }
            }
            return false;
        }
        let mut k = 0;
        while k < words.len() {
            // a command's data, many words at once
            let n = if self.left > 1 { self.bulk(&words[k..], cx) } else { 0 };
            let irq = if n > 0 {
                k += n;
                self.left == 0 && self.done()
            } else {
                k += 1;
                self.word(words[k - 1], cx)
            };
            if irq || self.flusha_wait || self.p3_packet_wait {
                self.pending.extend(&words[k..]);
                return irq;
            }
        }
        false
    }

    /// Data words of an UNPACK / DIRECT / MPG straight from the stream (as `data` word by
    /// word); the words used, 0: not one of these (or debugging)
    fn bulk(&mut self, words: &[u32], cx: &mut VifCtx) -> usize {
        if crate::common::cpu::r5900::src_track() || vif_log() { return 0; }
        let n = (self.left as usize).min(words.len());
        let w = &words[..n];
        match self.code >> 24 & 0x7F {
            0x60..=0x7F => {
                self.buf.extend_from_slice(w);
                self.left -= n as u32;
                if self.left == 0 { self.unpack(cx); }
            }
            0x50 | 0x51 if self.vif1 => {
                let mut i = 0;
                // finish a quadword begun earlier, then whole ones
                while i < n && !self.buf.is_empty() { self.data(w[i], cx); i += 1; }
                while i + 4 <= n {
                    let q = w[i] as u128 | (w[i + 1] as u128) << 32 | (w[i + 2] as u128) << 64 | (w[i + 3] as u128) << 96;
                    cx.gs_push(q);
                    self.direct_qw += 1;
                    self.left -= 4;
                    i += 4;
                }
                for &x in &w[i..] { self.data(x, cx); }
            }
            0x4A if cx.q.is_some() => {
                cx.code_push(self.addr, w);
                self.addr += 4 * n as u32;
                self.left -= n as u32;
            }
            0x4A => {
                let mask = cx.code.len() - 1;
                for &x in w {
                    let a = self.addr as usize & mask;
                    cx.code[a..a + 4].copy_from_slice(&x.to_le_bytes());
                    self.addr += 4;
                }
                cx.vu.code_gen += n as u64;
                self.left -= n as u32;
            }
            _ => return 0,
        }
        n
    }

    /// A command finished: its I bit stalls the VIF and interrupts
    fn done(&mut self) -> bool {
        if self.code & 0x8000_0000 != 0 && self.err & 1 == 0 {
            self.stalled = true;
            self.irqs += 1;
            return true;
        }
        false
    }

    /// Feed one word of the stream; true if a finished command interrupts
    pub fn word(&mut self, w: u32, cx: &mut VifCtx) -> bool {
        if self.vif1 && crate::common::cpu::r5900::src_track() {
            let src = self.dbg_srcq.pop_front().unwrap_or(u32::MAX);
            if self.left > 0 && self.buf.is_empty() { self.dbg_first = src; }
            self.dbg_word_src = src;
        }
        if self.left > 0 && self.vif1 && vif_log() && std::env::var_os("VIF_LOG_DATA").is_some() {
            println!("VIF1   data {w:08X}");
        }
        if self.left > 0 {
            self.data(w, cx);
            return self.left == 0 && self.done();
        }
        let cmd = (w >> 24) & 0x7F;
        let imm = w & 0xFFFF;
        let num = (w >> 16) & 0xFF;
        self.code = w;
        self.buf.clear();
        if self.vif1 && vif_log() {
            println!("VIF1 {w:08X} cl {} wl {} mode {} tops {:X} top {:X} itop {:X} mask {:08X} vu programs {}",
                self.cl, self.wl, self.mode, self.tops, self.top, self.itop, self.mask, cx.vu.programs);
        }
        match cmd {
            0x00 => {}                                              // NOP
            0x01 => { self.cl = imm & 0xFF; self.wl = imm >> 8 & 0xFF; }
            0x02 if self.vif1 => { self.ofst = imm & 0x3FF; self.dbf = false; self.tops = self.base; }
            0x03 if self.vif1 => self.base = imm & 0x3FF,
            0x04 => self.itop = imm & 0x3FF,
            0x05 => self.mode = imm & 3,
            0x06 => {                                                // MSKPATH3
                let mask = imm >> 15 & 1 != 0;
                // unmasked with PATH3 waiting: it gets the GS for (at least) one packet
                // before the VIF goes on
                if self.vif1 && self.mskpath3 && !mask && cx.gif_running && !cx.gif_held { self.p3_packet_wait = true; }
                if self.vif1 && crate::common::cpu::r5900::tl_on() {
                    crate::common::cpu::r5900::tl(&format!("VIF1 MSKPATH3 {} (GIF running {}, held {})", mask as u8, cx.gif_running, cx.gif_held));
                }
                self.mskpath3 = mask;
            }
            0x07 => { self.mark = imm; self.mrk = true; }
            0x10 | 0x11 => {}                                       // FLUSHE / FLUSH
            // FLUSHA: wait for PATH3 too (the textures a game unmasked PATH3 to send
            // must reach the GS before the draws after this)
            0x13 => if self.vif1 {
                if cx.gif_running && !self.mskpath3 && !cx.gif_held { self.flusha_wait = true; }
                if crate::common::cpu::r5900::tl_on() {
                    crate::common::cpu::r5900::tl(&format!("VIF1 FLUSHA (GIF running {}, held {}, MSKPATH3 {}): {}", cx.gif_running, cx.gif_held, self.mskpath3 as u8, if self.flusha_wait { "waits" } else { "goes on" }));
                }
            },
            0x14 | 0x15 => { self.hist(|| format!("MSCAL {:X}", imm * 8)); self.call(Some(imm * 8), cx) }   // MSCAL / MSCALF
            0x17 => { { let t = cx.vu.tpc; self.hist(|| format!("MSCNT at {t:X}")); } self.call(None, cx) }              // MSCNT
            0x20 => self.left = 1,                                  // STMASK
            0x30 | 0x31 => self.left = 4,                           // STROW / STCOL
            0x4A => {                                               // MPG
                let n = if num == 0 { 256 } else { num };
                self.hist(|| format!("MPG {:X}+{:X}", imm * 8, n * 8));
                self.addr = imm * 8;
                self.left = n * 2;
            }
            0x50 | 0x51 if self.vif1 => {                           // DIRECT / DIRECTHL
                let n = if imm == 0 { 65536 } else { imm };
                self.left = n * 4;
            }
            0x60..=0x7F => {                                        // UNPACK
                let (vn, vl) = (cmd >> 2 & 3, cmd & 3);
                let rows = self.rows_read(num);
                let bits = if vl == 3 { 16 } else { (32 >> vl) * (vn + 1) };
                self.left = (rows * bits).div_ceil(32);
                let mut a = imm & 0x3FF;
                if self.vif1 && w & (1 << 15) != 0 { a += self.tops; }
                self.addr = a;
                if self.left == 0 { self.unpack(cx); }
            }
            _ => {}
        }
        self.left == 0 && self.done()
    }

    /// Rows an UNPACK of `num` (0 = 256) writes that come from the stream
    fn rows_read(&self, num: u32) -> u32 {
        let n = if num == 0 { 256 } else { num };
        // WL 0 means 256 (PCSX2): with CL 1 that's one row read, the rest filled (KH2)
        let (cl, wl) = (self.cl, if self.wl == 0 { 256 } else { self.wl });
        if wl <= cl { n } else { cl * (n / wl) + (n % wl).min(cl) }
    }

    fn hist(&mut self, s: impl FnOnce() -> String) {
        if !self.vif1 || (super::hw::vu1_watch().is_empty() && super::hw::vu1_watch_vf().is_none()) { return; }
        if self.dbg_hist.len() >= 16 { self.dbg_hist.pop_front(); }
        self.dbg_hist.push_back(s());
    }

    fn call(&mut self, addr: Option<u32>, cx: &mut VifCtx) {
        self.mscal += 1;
        if self.vif1 {
            self.top = self.tops;
            self.dbf = !self.dbf;
            // (TOPS / TOP are 10-bit registers: BASE + OFST wraps; Jak and Daxter's
            // buffers wrap, its programs read TOP with XTOP)
            self.tops = (self.base + if self.dbf { self.ofst } else { 0 }) & 0x3FF;
            cx.vu.top = self.top as u16;
        }
        if let Some(q) = cx.q.as_deref_mut() {
            q.push(Cmd::Call { pc: addr, top: self.vif1.then_some(self.top as u16), itop: Some(self.itop as u16) });
            return;
        }
        cx.vu.itop = self.itop as u16;
        let pc = addr.unwrap_or(cx.vu.tpc);
        let vfw = if self.vif1 { super::hw::vu1_watch_vf() } else { None };
        let vf_before = vfw.map(|r| cx.vu.vf[r]);
        cx.vu.start(pc);
        cx.vu.run(cx.code, cx.data, cx.gs);
        if let (Some(r), Some(b)) = (vfw, vf_before) {
            if cx.vu.vf[r] != b {
                let hist = self.dbg_hist.iter().cloned().collect::<Vec<_>>().join(", ");
                crate::dlog!("PS2: VU1 watch: vf{r} {:X?} -> {:X?} by VU1 program {} from {pc:X} (ended at {:X}, TOP {:X}) | before: {hist}", b, cx.vu.vf[r], cx.vu.programs, cx.vu.pc, self.top);
            }
        }
        if self.vif1 && !super::hw::vu1_watch().is_empty() {
            let v = &*cx.vu;
            let ctx = format!("VIF1 code {:08X} TOP {:X} | vi {:X?} | vf28 {:X?} vf29 {:X?} vf30 {:X?} vf31 {:X?} | before: {}",
                self.code, self.top, v.vi, v.vf[28], v.vf[29], v.vf[30], v.vf[31],
                self.dbg_hist.iter().cloned().collect::<Vec<_>>().join(", "));
            super::hw::vu1_watch_note(cx.data, &format!("VU1 program {} from {:X} ended at {:X}", cx.vu.programs, pc, cx.vu.pc), &ctx);
        }
    }

    fn data(&mut self, w: u32, cx: &mut VifCtx) {
        self.left -= 1;
        match self.code >> 24 & 0x7F {
            0x20 => self.mask = w,
            0x30 => {
                self.row[3 - self.left as usize] = w;
                if self.left == 0 { if let Some(q) = cx.q.as_deref_mut() { q.push(Cmd::Row(self.row)); } }
            }
            0x31 => self.col[3 - self.left as usize] = w,
            0x4A if cx.q.is_some() => {
                cx.code_push(self.addr, &[w]);
                self.addr += 4;
            }
            0x4A => {
                let a = self.addr as usize & (cx.code.len() - 1);
                cx.code[a..a + 4].copy_from_slice(&w.to_le_bytes());
                cx.vu.code_gen += 1;
                self.addr += 4;
            }
            0x50 | 0x51 => {
                if self.buf.is_empty() && self.dbg_word_src != 0 && crate::common::cpu::r5900::src_track() {
                    self.dbg_gs_src.push((cx.gs.len(), self.dbg_word_src));
                }
                self.buf.push(w);
                if self.buf.len() == 4 {
                    let q = self.buf.iter().enumerate().fold(0u128, |a, (k, &x)| a | (x as u128) << (32 * k));
                    self.buf.clear();
                    cx.gs_push(q);
                    self.direct_qw += 1;
                }
            }
            0x60..=0x7F => {
                self.buf.push(w);
                if self.left == 0 { self.unpack(cx); }
            }
            _ => {}
        }
    }

    /// Write a whole UNPACK's rows into VU data memory
    fn unpack(&mut self, cx: &mut VifCtx) {
        self.unpacks += 1;
        if let Some(q) = cx.q.as_deref_mut() {
            q.push(Cmd::Unpack(Unpack {
                code: self.code, addr: self.addr, cl: self.cl, wl: self.wl, mode: self.mode, mask: self.mask, col: self.col,
                buf: std::mem::take(&mut self.buf),
            }));
            return;
        }
        self.unpack_now(cx);
        if self.vif1 && !super::hw::vu1_watch().is_empty() {
            let ctx = format!("TOPS {:X} cl {} wl {} mode {} mask {:08X} row {:X?}", self.tops, self.cl, self.wl, self.mode, self.mask, self.row);
            super::hw::vu1_watch_note(cx.data, &format!("UNPACK {:08X}", self.code), &ctx);
        }
    }

    /// The VU1 thread: an UNPACK queued by `unpack` (ROW is this Vif's own)
    pub(crate) fn run_unpack(&mut self, u: Unpack, cx: &mut VifCtx) {
        self.code = u.code;
        self.addr = u.addr;
        self.cl = u.cl;
        self.wl = u.wl;
        self.mode = u.mode;
        self.mask = u.mask;
        self.col = u.col;
        self.buf = u.buf;
        self.unpack_now(cx);
    }

    fn unpack_now(&mut self, cx: &mut VifCtx) {
        let c = self.code;
        let cmd = c >> 24 & 0x7F;
        let (vn, vl) = (cmd >> 2 & 3, cmd & 3);
        let num = match c >> 16 & 0xFF { 0 => 256, n => n };
        let masked = c & (1 << 28) != 0;
        let unsigned = c & (1 << 14) != 0;
        // WL 0 means 256 (PCSX2): with CL 1 that's one row read, the rest filled (KH2)
        let (cl, wl) = (self.cl, if self.wl == 0 { 256 } else { self.wl });
        let qmask = (cx.data.len() / 16 - 1) as u32;
        let mut buf = std::mem::take(&mut self.buf);
        if !masked && !(self.vif1 && crate::common::cpu::r5900::vu1_src_cfg().is_some()) && !slow_unpack() {
            let f = match (vn, vl) {
                (0, 0) => fast::<0, 0>, (0, 1) => fast::<0, 1>, (0, 2) => fast::<0, 2>,
                (1, 0) => fast::<1, 0>, (1, 1) => fast::<1, 1>, (1, 2) => fast::<1, 2>,
                (2, 0) => fast::<2, 0>, (2, 1) => fast::<2, 1>, (2, 2) => fast::<2, 2>,
                (3, 0) => fast::<3, 0>, (3, 1) => fast::<3, 1>, (3, 2) => fast::<3, 2>,
                _ => fast::<3, 3>,
            };
            f(self, &mut buf, cx.data, num, cl, wl, qmask, unsigned);
            buf.clear();
            self.buf = buf;
            return;
        }
        let mut bitpos = 0usize;
        // `bits` bits at bit `p` (elements never span more than two words)
        let peek = |p: usize, bits: usize| -> u32 {
            let lo = buf.get(p / 32).copied().unwrap_or(0) as u64;
            let hi = buf.get(p / 32 + 1).copied().unwrap_or(0) as u64;
            let v = (lo | hi << 32) >> (p % 32);
            (if bits >= 32 { v } else { v & ((1u64 << bits) - 1) }) as u32
        };
        let ext = |v: u32, bits: u32| -> u32 {
            if bits == 32 || unsigned { v } else { ((v << (32 - bits)) as i32 >> (32 - bits)) as u32 }
        };
        for n in 0..num {
            let in_cycle = n % wl;
            let addr = if wl <= cl { self.addr + (n / wl) * cl + in_cycle } else { self.addr + n };
            let has_data = wl <= cl || in_cycle < cl;
            // this row's values (None = undefined)
            let mut vals: [Option<u32>; 4] = [None; 4];
            let row_bit = bitpos;
            if has_data {
                if vl == 3 {
                    let v = peek(bitpos, 16); bitpos += 16;
                    vals = [Some((v & 0x1F) << 3), Some((v >> 5 & 0x1F) << 3), Some((v >> 10 & 0x1F) << 3), Some((v >> 15 & 1) << 7)];
                } else {
                    let bits = 32 >> vl;
                    let mut e = [0u32; 4];
                    for x in e.iter_mut().take(vn as usize + 1) { *x = ext(peek(bitpos, bits as usize), bits); bitpos += bits as usize; }
                    match vn {
                        0 => vals = [Some(e[0]); 4],
                        // V2 writes x y x y (games rely on the "undefined" half)
                        1 => vals = [Some(e[0]), Some(e[1]), Some(e[0]), Some(e[1])],
                        // V3 runs as V4: w is the next element in the stream (not consumed)
                        2 => {
                            let w = (bitpos + bits as usize <= buf.len() * 32).then(|| ext(peek(bitpos, bits as usize), bits));
                            vals = [Some(e[0]), Some(e[1]), Some(e[2]), w];
                        }
                        _ => for (k, &x) in e.iter().enumerate().take(vn as usize + 1) { vals[k] = Some(x); },
                    }
                }
            }
            let cyc = in_cycle.min(3);
            let a = ((addr & qmask) * 16) as usize;
            for k in 0..4 {
                let m = if masked { self.mask >> (cyc * 8 + k as u32 * 2) & 3 } else { 0 };
                let v = match m {
                    0 => match vals[k] {
                        Some(d) => match if vl == 3 { 0 } else { self.mode } {
                            1 => Some(d.wrapping_add(self.row[k])),
                            2 => { self.row[k] = self.row[k].wrapping_add(d); Some(self.row[k]) }
                            _ => Some(d),
                        },
                        None => None,
                    },
                    1 => Some(self.row[k]),
                    2 => Some(self.col[cyc as usize]),
                    _ => None,
                };
                if let Some(v) = v { cx.data[a + 4 * k..a + 4 * k + 4].copy_from_slice(&v.to_le_bytes()); }
            }
            if self.vif1 && has_data {
                if let Some((q, want)) = crate::common::cpu::r5900::vu1_src_cfg() {
                    let w3 = u32::from_le_bytes(cx.data[a + 12..a + 16].try_into().unwrap());
                    let w0 = u32::from_le_bytes(cx.data[a..a + 4].try_into().unwrap());
                    if (q == u32::MAX || q == addr & qmask) && want.is_none_or(|x| x == w3)
                        && crate::common::cpu::r5900::vu1_src_w0_ok(w0) {
                        let words: Vec<String> = (0..4).map(|k| format!("{:08X}", u32::from_le_bytes(cx.data[a + 4 * k..a + 4 * k + 4].try_into().unwrap()))).collect();
                        let src = if self.dbg_first == u32::MAX { u32::MAX } else { self.dbg_first.wrapping_add((row_bit / 8) as u32) };
                        let who = if src == u32::MAX { "unknown".to_string() } else { crate::common::cpu::r5900::wr_describe(src) };
                        crate::common::cpu::r5900::src_log(format!("qw {:03X} = {} from EE {:08X} (UNPACK {:08X} row {}, VU1 programs {}): {}",
                            addr & qmask, words.join(" "), src, c, n, cx.vu.programs, who));
                    }
                }
            }
        }
    }
}

/// An UNPACK without the mask (as `Vif::unpack`'s general loop): format VN / VL known
/// at compile time
#[allow(clippy::too_many_arguments)]
fn fast<const VN: usize, const VL: usize>(v: &mut Vif, buf: &mut Vec<u32>, data: &mut [u8], num: u32, cl: u32, wl: u32, qmask: u32, unsigned: bool) {
    let len_bits = buf.len() * 32;
    // (padding: an element read never runs past the end)
    buf.push(0);
    buf.push(0);
    let peek = |p: usize, bits: usize| -> u32 {
        let i = p / 32;
        let x = (buf[i] as u64 | (buf[i + 1] as u64) << 32) >> (p % 32);
        (if bits >= 32 { x } else { x & ((1u64 << bits) - 1) }) as u32
    };
    let bits = if VL == 3 { 16 } else { 32 >> VL };
    let ext = |x: u32| -> u32 {
        if bits == 32 || unsigned { x } else { ((x << (32 - bits)) as i32 >> (32 - bits)) as u32 }
    };
    let mode = if VL == 3 { 0 } else { v.mode };
    let mut bitpos = 0usize;
    for n in 0..num {
        let in_cycle = n % wl;
        if !(wl <= cl || in_cycle < cl) { continue; }       // write-filled, mask off: left as it was
        let addr = if wl <= cl { v.addr + (n / wl) * cl + in_cycle } else { v.addr + n };
        let mut vals = [0u32; 4];
        let mut w_ok = true;
        if VL == 3 {
            let x = peek(bitpos, 16);
            bitpos += 16;
            vals = [(x & 0x1F) << 3, (x >> 5 & 0x1F) << 3, (x >> 10 & 0x1F) << 3, (x >> 15 & 1) << 7];
        } else {
            let mut e = [0u32; 4];
            for x in e.iter_mut().take(VN + 1) { *x = ext(peek(bitpos, bits)); bitpos += bits; }
            match VN {
                0 => vals = [e[0]; 4],
                1 => vals = [e[0], e[1], e[0], e[1]],
                2 => {
                    w_ok = bitpos + bits <= len_bits;
                    vals = [e[0], e[1], e[2], if w_ok { ext(peek(bitpos, bits)) } else { 0 }];
                }
                _ => vals = e,
            }
        }
        let a = ((addr & qmask) * 16) as usize;
        let row = &mut data[a..a + 16];
        for k in 0..4 {
            if k == 3 && !w_ok { continue; }
            let d = vals[k];
            let x = match mode {
                1 => d.wrapping_add(v.row[k]),
                2 => { v.row[k] = v.row[k].wrapping_add(d); v.row[k] }
                _ => d,
            };
            row[4 * k..4 * k + 4].copy_from_slice(&x.to_le_bytes());
        }
    }
}

/// Debugging: VIF_SLOW_UNPACK=1 sends every UNPACK through the general loop
fn slow_unpack() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::var_os("VIF_SLOW_UNPACK").is_some())
}

/// Debugging (tests): VIF_LOG prints every VIF1 command
fn vif_log() -> bool {
    static L: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *L.get_or_init(|| std::env::var_os("VIF_LOG").is_some())
}
