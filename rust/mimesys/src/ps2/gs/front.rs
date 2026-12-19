//! The GS as the EE sees it (`Gs`): CSR, IMR, SIGNAL / FINISH / LABEL, local -> host
//! readbacks, the privileged registers. The drawing half (`GsDraw`: packets, registers,
//! vertices, batches) may run on its own thread (`use_thread`), fed in chunks; `Gs` derefs
//! to it, waiting for that thread first, so nothing on this side touches it while it runs.
//! A light scan of each packet here finds the A+D writes the EE sees (only A+D reaches
//! SIGNAL / FINISH / LABEL / TRXDIR), so their timing is as without the thread.

use super::{bits, GifTag, GsDraw, Transfer, Vertex, FINISH, FINISH_DELAY, LABEL, SIGNAL, TRXDIR};
use serde::{Deserialize, Serialize};
use std::cell::{Cell, RefCell};
use std::sync::{Arc, Condvar, Mutex};

pub struct Gs {
    /// PMODE .. BGCOLOR
    pub pregs: [u64; 15],
    /// CSR flags: SIGNAL, FINISH, HSINT, VSINT, EDWINT
    pub csr: u64,
    pub imr: u64,
    pub busdir: u64,
    pub siglblid: u64,
    /// the field being displayed (CSR.FIELD)
    pub field: bool,
    /// EE cycles until a FINISH written shows in CSR (`finish_tick`)
    pub finish_wait: u32,
    /// local -> host transfer (TRXDIR 1): the rectangle packed into quadwords, read
    /// through VIF1 (DMA to memory, or the CPU at 1000_5000)
    pub readback: std::collections::VecDeque<u128>,
    /// debugging: recording one frame (the GS at its start, then every quadword fed)
    pub rec: Option<(Vec<u8>, Vec<u128>)>,
    /// debugging: while recording, (quadword index, side) where the side changed
    pub rec_sides: Vec<(u64, u8)>,
    /// A SIGNAL written while CSR.SIGNAL is still set waits (its value), and the GIF stops
    /// behind it until the EE clears CSR.SIGNAL (`sig_backlog`: the quadwords meanwhile,
    /// with their side). Soul Calibur II sends SIGNAL 1 twice in a row on PATH3 and counts
    /// one interrupt each: merged, its handler never saw the second and the frame's rest
    /// (the whole character select menu) was never queued
    sig_wait: Option<u64>,
    sig_backlog: std::collections::VecDeque<(u8, u128)>,
    /// replaying a recording: nobody clears CSR, so SIGNALs never wait
    pub sig_free: bool,
    /// 1 while the VIF side's quadwords are being fed (`set_path`)
    side: u8,
    /// the packet scan of each side (PATH3, the VIF side), as `GsDraw::feed_tag` walks them
    scan: [GifTag; 2],
    /// the drawing half (a raw pointer: the GS thread works on it while this side waits)
    d: std::ptr::NonNull<GsDraw>,
    th: Option<GsThread>,
    /// the GS thread's readouts by parity (`GsDraw::shown_k`)
    shown: [Arc<Mutex<super::Shown>>; 2],
    /// display readouts sent to the GS thread, and those done (`GsDraw::shown_n`)
    disp_sent: u64,
    shown_n: Arc<std::sync::atomic::AtomicU64>,
    /// time this side waited for the GS thread, and how often (speed report)
    pub thread_wait: Cell<(u64, u64)>,
    /// `shown_n` when `disp_sent` last started from 0
    shown_base: Cell<u64>,
}

// SAFETY: the drawing half is reached only through `Gs` (or by its thread while `Gs`
// waits for it), so moving `Gs` to another thread moves all of it
unsafe impl Send for Gs {}

/// What the GS thread is handed: quadwords, and the other items by the quadword they
/// come before (`at`)
#[derive(Default)]
struct Chunk { qs: Vec<u128>, ctrl: Vec<(usize, Ctrl)> }

/// Chunks' quadword buffers, back from the GS thread (`ps2::pool`)
static CHUNK_QS: crate::ps2::pool::Pool<Vec<u128>> = crate::ps2::pool::Pool::new(16);
enum Ctrl { Side(u8), Reset, Display(Box<([u64; 15], u64, bool)>) }

impl Chunk {
    fn new() -> Self { Chunk { qs: CHUNK_QS.take().unwrap_or_else(|| Vec::with_capacity(CHUNK + 1024)), ctrl: Vec::new() } }
    fn is_empty(&self) -> bool { self.qs.is_empty() && self.ctrl.is_empty() }
}

struct GsThread {
    tx: Option<std::sync::mpsc::Sender<Chunk>>,
    pend: RefCell<Chunk>,
    /// chunks sent, chunks done
    sent: Cell<u64>,
    done: Arc<(Mutex<u64>, Condvar)>,
    join: Option<std::thread::JoinHandle<()>>,
}

/// Items gathered before a chunk goes to the GS thread
const CHUNK: usize = 2048;

/// `PS2_GS_THREAD=0`: the drawing half runs on the emulation thread (before 0455)
/// `feed_slice` skips packets with no A+D register at once (`PS2_GS_SCAN_RUNS=0`: a
/// quadword at a time, as before 0474)
fn scan_runs_on() -> bool {
    #[cfg(test)]
    if let Some(v) = SCAN_RUNS_TEST.with(|c| c.get()) { return v; }
    static V: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *V.get_or_init(|| std::env::var("PS2_GS_SCAN_RUNS").map_or(true, |v| v != "0"))
}

#[cfg(test)]
thread_local! { pub(crate) static SCAN_RUNS_TEST: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) }; }

pub fn thread_on() -> bool {
    static C: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *C.get_or_init(|| std::env::var("PS2_GS_THREAD").map_or(true, |v| v.trim() != "0"))
}

struct DrawPtr(*mut GsDraw);
// SAFETY: see `Gs::d`
unsafe impl Send for DrawPtr {}

impl Gs {
    pub fn new() -> Self { Self::with_draw(Box::new(GsDraw::new())) }

    fn with_draw(d: Box<GsDraw>) -> Self {
        let (shown, shown_n) = (d.shown_k.clone(), d.shown_n.clone());
        let scan = [d.gif.clone(), GifTag::default()];
        Gs {
            pregs: [0; 15], csr: 0, imr: 0x7F00, busdir: 0, siglblid: 0, field: false, finish_wait: 0,
            readback: Default::default(), rec: None, rec_sides: Vec::new(), sig_wait: None, sig_backlog: Default::default(),
            sig_free: false, side: 0, scan,
            d: std::ptr::NonNull::new(Box::into_raw(d)).expect("GsDraw"), th: None, shown, disp_sent: 0, shown_n,
            thread_wait: Cell::new((0, 0)), shown_base: Cell::new(0),
        }
    }

    // ------------------------------------------------------------------ the GS thread

    /// Run the drawing half on its own thread (`on`) or here; `false` stops the thread
    pub fn use_thread(&mut self, on: bool) {
        if on == self.th.is_some() { return; }
        if !on {
            self.sync_draw();
            if let Some(mut t) = self.th.take() {
                t.tx = None;
                if let Some(j) = t.join.take() { let _ = j.join(); }
            }
            return;
        }
        self.disp_sent = 0;
        self.shown_base.set(self.shown_n.load(std::sync::atomic::Ordering::Acquire));
        let (tx, rx) = std::sync::mpsc::channel::<Chunk>();
        let done = Arc::new((Mutex::new(0u64), Condvar::new()));
        let (d, dn) = (DrawPtr(self.d.as_ptr()), done.clone());
        let join = std::thread::Builder::new().name("gs-front".into()).spawn(move || {
            let d = d;
            while let Ok(c) = rx.recv() {
                // SAFETY: `Gs` doesn't touch the drawing half until this chunk is counted done
                let g = unsafe { &mut *d.0 };
                let mut ctrl = c.ctrl.into_iter().peekable();
                for (i, &q) in c.qs.iter().enumerate() {
                    while let Some((_, k)) = ctrl.next_if(|(at, _)| *at <= i) { run_ctrl(g, k); }
                    g.feed_draw(q);
                }
                for (_, k) in ctrl { run_ctrl(g, k); }
                // (the chunk's room goes back for the next one)
                let mut qs = c.qs;
                qs.clear();
                CHUNK_QS.give(qs);
                let mut n = dn.0.lock().unwrap();
                *n += 1;
                dn.1.notify_all();
            }
        });
        match join {
            Ok(j) => {
                self.th = Some(GsThread { tx: Some(tx), pend: RefCell::new(Chunk::new()), sent: Cell::new(0), done, join: Some(j) });
                static ONCE: std::sync::Once = std::sync::Once::new();
                ONCE.call_once(|| crate::dlog!("PS2: GS drawing half on its own thread: yes (PS2_GS_THREAD=0 turns it off)"));
            }
            Err(_) => crate::dlog!("PS2: the GS thread didn't start; drawing stays on the emulation thread"),
        }
    }

    pub fn threaded(&self) -> bool { self.th.is_some() }

    /// Hand what's gathered to the GS thread
    fn send(&self) {
        let Some(t) = &self.th else { return };
        if t.pend.borrow().is_empty() { return; }
        let items = std::mem::replace(&mut *t.pend.borrow_mut(), Chunk::new());
        if let Some(tx) = &t.tx { if tx.send(items).is_ok() { t.sent.set(t.sent.get() + 1); } }
    }

    /// Wait until the GS thread has done everything handed to it (then the drawing half
    /// is this side's again)
    pub fn sync_draw(&self) {
        let Some(t) = &self.th else { return };
        self.send();
        self.wait_chunks(t.sent.get());
    }

    fn wait_chunks(&self, n: u64) {
        let Some(t) = &self.th else { return };
        let mut d = t.done.0.lock().unwrap();
        if *d >= n { return; }
        let t0 = std::time::Instant::now();
        while *d < n { d = t.done.1.wait(d).unwrap(); }
        let (ns, k) = self.thread_wait.get();
        self.thread_wait.set((ns + t0.elapsed().as_nanos() as u64, k + 1));
    }

    fn put_ctrl(&self, k: Ctrl) {
        let t = self.th.as_ref().expect("GS thread");
        let mut p = t.pend.borrow_mut();
        let at = p.qs.len();
        p.ctrl.push((at, k));
    }

    /// Quadwords to the drawing half (the GS thread's chunk, or drawn here)
    fn put_qs(&mut self, qs: &[u128]) {
        if let Some(t) = &self.th {
            super::super::cstat::note(super::super::cstat::GS_CHUNK, 16 * qs.len());
            let full = { let mut p = t.pend.borrow_mut(); p.qs.extend_from_slice(qs); p.qs.len() >= CHUNK };
            if full { self.send(); }
        } else {
            let d = unsafe { self.d.as_mut() };
            for &q in qs { d.feed_draw(q); }
        }
    }

    /// Give the GS thread what's gathered (the end of a tick: it can work meanwhile)
    pub fn pump(&self) { self.send(); }

    fn draw_mut(&mut self) -> &mut GsDraw { self.sync_draw(); unsafe { self.d.as_mut() } }

    // ------------------------------------------------------------------ CSR

    /// CSR as read: the flags, FIFO empty, FIELD, revision 1B, ID 55
    pub fn csr_read(&self) -> u64 {
        (self.csr & 0x1F) | 0x4000 | (self.field as u64) << 13 | 0x1B << 16 | 0x55 << 24
    }

    pub fn csr_write(&mut self, v: u64) {
        self.csr &= !(v & 0x1F);
        if v & 0x200 != 0 {
            self.csr = 0;
            self.scan = [GifTag::default(), GifTag::default()];
            if self.th.is_some() { self.put_ctrl(Ctrl::Reset); } else { unsafe { self.d.as_mut() }.reset_gif(); }
            self.sig_wait = None; self.sig_backlog.clear();
        }
        if v & 1 != 0 { self.sig_release(); }
    }

    /// CSR.SIGNAL cleared: a waiting SIGNAL lands (sets it again) and the GIF goes on
    /// until the next SIGNAL that has to wait
    fn sig_release(&mut self) {
        let Some(v) = self.sig_wait.take() else { return };
        self.signal(v);
        let side = self.side;
        while self.sig_wait.is_none() {
            let Some((sd, q)) = self.sig_backlog.pop_front() else { break };
            self.set_side(sd);
            self.feed_now(q);
        }
        self.set_side(side);
    }

    /// GIF stopped behind a waiting SIGNAL (GIF_STAT)
    pub fn sig_held(&self) -> bool { self.sig_wait.is_some() }

    fn signal(&mut self, v: u64) {
        let (id, mask) = (v as u32, (v >> 32) as u32);
        let old = self.siglblid as u32;
        self.siglblid = (self.siglblid & !0xFFFF_FFFF) | ((old & !mask) | (id & mask)) as u64;
        self.csr |= 1;
    }

    /// EE cycles passed: true when a FINISH showed in CSR now
    pub fn finish_tick(&mut self, ee: u32) -> bool {
        if self.finish_wait == 0 { return false; }
        self.finish_wait = self.finish_wait.saturating_sub(ee);
        if self.finish_wait > 0 { return false; }
        self.csr |= 2;
        true
    }

    /// CSR's SIGNAL / FINISH, with a FINISH on its way counted as there
    pub fn events(&self) -> u64 { self.csr & 3 | if self.finish_wait > 0 { 2 } else { 0 } }

    /// An unmasked flag (the GS interrupt line to INTC)
    pub fn irq(&self) -> bool { self.csr & 0x1F & !(self.imr >> 8) != 0 }

    // ------------------------------------------------------------------ the GIF

    /// Which path the next quadwords come from: 1 / 2 the VIF side, 3 / 4 PATH3 (the GIF
    /// channel / FIFO)
    pub fn set_path(&mut self, path: u8) {
        let side = (path == 1 || path == 2) as u8;
        if side == self.side { return; }
        if let Some((_, qs)) = &self.rec { self.rec_sides.push((qs.len() as u64, side)); }
        self.set_side(side);
    }

    pub fn side_now(&self) -> u8 { self.side }

    /// The side without noting it in a recording (replaying the SIGNAL backlog)
    fn set_side(&mut self, side: u8) {
        self.side = side;
        if self.th.is_some() { self.put_ctrl(Ctrl::Side(side)); } else { unsafe { self.d.as_mut() }.set_side(side); }
    }

    /// One quadword from the current path (`set_path`)
    pub fn feed(&mut self, q: u128) {
        if let Some((_, qs)) = &mut self.rec { qs.push(q); }
        if self.sig_wait.is_some() { self.sig_backlog.push_back((self.side, q)); return; }
        self.feed_now(q);
    }

    fn feed_now(&mut self, q: u128) {
        let ev = self.scan_q(q);
        self.put_qs(&[q]);
        if let Some((r, v)) = ev { self.ee_reg(r, v); }
    }

    /// Quadwords from the current path, up to and including the first the EE sees (a
    /// SIGNAL / FINISH / LABEL / readback write: then the caller can look at CSR before
    /// going on); how many were taken. Behind a waiting SIGNAL they all wait.
    pub fn feed_slice(&mut self, qs: &[u128]) -> usize {
        if qs.is_empty() { return 0; }
        if self.sig_wait.is_some() {
            if let Some((_, r)) = &mut self.rec { r.extend_from_slice(qs); }
            let s = self.side;
            self.sig_backlog.extend(qs.iter().map(|&q| (s, q)));
            return qs.len();
        }
        let (n, ev) = if scan_runs_on() { self.scan_run(qs) } else {
            let mut n = qs.len();
            let mut ev = None;
            for (i, &q) in qs.iter().enumerate() {
                if let Some(e) = self.scan_q(q) { n = i + 1; ev = Some(e); break; }
            }
            (n, ev)
        };
        if let Some((_, r)) = &mut self.rec { r.extend_from_slice(&qs[..n]); }
        self.put_qs(&qs[..n]);
        if let Some((r, v)) = ev { self.ee_reg(r, v); }
        n
    }

    /// All of `qs` (`feed_slice` until done)
    pub fn feed_all(&mut self, qs: &[u128]) {
        let mut at = 0;
        while at < qs.len() { at += self.feed_slice(&qs[at..]); }
    }

    /// `scan_q` over `qs` up to the first EE-visible write (how many taken, it), skipping
    /// in one step the rest of a packet that has no A+D register (IMAGE, REGLIST, PACKED
    /// without A+D: no SIGNAL / FINISH / LABEL / TRXDIR can be in it)
    fn scan_run(&mut self, qs: &[u128]) -> (usize, Option<(usize, u64)>) {
        let mut i = 0;
        while i < qs.len() {
            let g = &mut self.scan[self.side as usize];
            let ad = g.flg == 0 && (0..g.nreg).any(|k| (g.regs >> (4 * k)) & 0xF == 0xE);
            if g.active && !ad {
                // registers left in the packet; a quadword takes 1 (PACKED), 2 (REGLIST)
                // or a whole loop (IMAGE)
                let regs = (g.nloop as u64 - 1) * g.nreg as u64 + (g.nreg - g.reg) as u64;
                let (per, total) = match g.flg { 0 => (1, regs), 1 => (2, regs), _ => (0, g.nloop as u64) };
                let need = if per == 0 { total } else { total.div_ceil(per) };
                let k = need.min((qs.len() - i) as u64);
                if per == 0 {
                    g.nloop -= k as u32;
                } else {
                    let used = (k * per).min(regs);
                    let at = g.reg as u64 + used;
                    g.reg = (at % g.nreg as u64) as u32;
                    g.nloop -= (at / g.nreg as u64) as u32;
                }
                if g.nloop == 0 { g.active = false; g.reg = 0; }
                i += k as usize;
                continue;
            }
            let q = qs[i];
            i += 1;
            if let Some(e) = self.scan_q(q) { return (i, Some(e)); }
        }
        (qs.len(), None)
    }

    /// The packet walk of `GsDraw::feed_tag` without the drawing: an A+D write the EE sees
    fn scan_q(&mut self, q: u128) -> Option<(usize, u64)> {
        let g = &mut self.scan[self.side as usize];
        if !g.active {
            let lo = q as u64;
            g.nloop = bits(lo, 0, 15);
            g.flg = bits(lo, 58, 2);
            g.nreg = match bits(lo, 60, 4) { 0 => 16, n => n };
            g.regs = (q >> 64) as u64;
            g.reg = 0;
            g.active = g.nloop > 0;
            return None;
        }
        let step = |g: &mut GifTag| {
            g.reg += 1;
            if g.reg >= g.nreg {
                g.reg = 0;
                g.nloop -= 1;
                if g.nloop == 0 { g.active = false; }
            }
        };
        match g.flg {
            0 => {
                let r = (g.regs >> (4 * g.reg)) & 0xF;
                step(g);
                if r == 0xE {
                    let a = bits((q >> 64) as u64, 0, 8) as usize;
                    if matches!(a, SIGNAL | FINISH | LABEL | TRXDIR) { return Some((a, q as u64)); }
                }
            }
            // (REGLIST's 4-bit register numbers can't reach them)
            1 => for _ in 0..2 { if g.active { step(g); } },
            _ => {
                g.nloop -= 1;
                if g.nloop == 0 { g.active = false; }
            }
        }
        None
    }

    /// The EE's side of a register write (after the drawing half has it)
    fn ee_reg(&mut self, r: usize, v: u64) {
        match r {
            SIGNAL => {
                if crate::common::cpu::r5900::tl_on() {
                    crate::common::cpu::r5900::tl(&format!("GS SIGNAL {v:X} from {} (CSR {:X}, SIGLBLID {:X}){}",
                        if self.side == 1 { "the VIF side" } else { "PATH3" }, self.csr & 0x1F, self.siglblid,
                        if self.csr & 1 != 0 { ": waits" } else { "" }));
                }
                if self.csr & 1 != 0 && !self.sig_free && super::sig_wait_on() { self.sig_wait = Some(v); } else { self.signal(v); }
            }
            // FINISH shows once the GS is done drawing what came before: later than the
            // DMA end interrupt for the data that carried it. Games count on that order
            // (Baldur's Gate: Dark Alliance counts a FINISH only after the list's DMA end)
            FINISH => if self.finish_wait == 0 { self.finish_wait = FINISH_DELAY; },
            LABEL => {
                let (id, mask) = (v as u32, (v >> 32) as u32);
                let old = (self.siglblid >> 32) as u32;
                self.siglblid = (self.siglblid & 0xFFFF_FFFF) | (((old & !mask) | (id & mask)) as u64) << 32;
            }
            // local -> host: the drawing half packed the rectangle (after drawing all before)
            TRXDIR if v & 3 == 1 => {
                let d = self.draw_mut();
                let rb = std::mem::take(&mut d.rb_out);
                self.readback = rb;
            }
            _ => {}
        }
    }

    /// A register write from the EE side (tests, debugging): both halves see it
    pub fn write_reg(&mut self, r: usize, v: u64) {
        self.draw_mut().write_reg(r, v);
        if matches!(r, SIGNAL | FINISH | LABEL | TRXDIR) { self.ee_reg(r, v); }
    }

    // ------------------------------------------------------------------ the display

    /// The picture both read circuits show, as RGBA8, and its size
    pub fn display(&mut self, out: &mut Vec<u8>) -> (usize, usize) {
        let pregs = self.pregs;
        self.draw_mut().display_with(out, &pregs)
    }

    /// The display readout joins the queue; returns the newest finished picture (a frame
    /// behind). With the GS thread, the readout goes in the stream and this waits only
    /// until the GS thread has reached the last frame's
    pub fn display_queued(&mut self, out: &mut Vec<u8>) -> (usize, usize, bool) {
        let (pregs, field) = (self.pregs, self.field);
        if self.th.is_none() { return unsafe { self.d.as_mut() }.display_queued_with(out, pregs, field); }
        // the last frame's readout (the first: this one's), from the buffer of its parity:
        // the next readout into that one is only sent next frame
        let seq = self.disp_sent;
        self.disp_sent += 1;
        self.put_ctrl(Ctrl::Display(Box::new((pregs, seq, field))));
        self.send();
        let show = seq.saturating_sub(1);
        self.wait_shown(show + 1);
        let g = self.shown[(show & 1) as usize].lock().unwrap();
        out.clear();
        out.extend_from_slice(&g.0);
        super::super::cstat::note(super::super::cstat::DISPLAY, g.0.len());
        (g.1, g.2, g.3)
    }

    /// Wait until `n` readouts sent from here are done (they count from 0 at `use_thread`)
    fn wait_shown(&self, n: u64) {
        use std::sync::atomic::Ordering::Acquire;
        if self.shown_n.load(Acquire) >= n + self.shown_base.get() { return; }
        let t0 = std::time::Instant::now();
        let mut k = 0u32;
        while self.shown_n.load(Acquire) < n + self.shown_base.get() {
            if k < 2000 { std::hint::spin_loop(); k += 1; } else { std::thread::sleep(std::time::Duration::from_micros(50)); }
        }
        let (ns, c) = self.thread_wait.get();
        self.thread_wait.set((ns + t0.elapsed().as_nanos() as u64, c + 1));
    }

    /// The same with these display registers (PS2 VU1 thread: the last frame's)
    pub fn display_queued_with(&mut self, out: &mut Vec<u8>, pregs: [u64; 15]) -> (usize, usize, bool) {
        let field = self.field;
        self.draw_mut().display_queued_with(out, pregs, field)
    }
}

fn run_ctrl(g: &mut GsDraw, k: Ctrl) {
    match k {
        Ctrl::Side(s) => g.set_side(s),
        Ctrl::Reset => g.reset_gif(),
        Ctrl::Display(p) => g.display_enqueue(p.0, Some(p.1), p.2),
    }
}

impl Drop for Gs {
    fn drop(&mut self) {
        self.use_thread(false);
        // SAFETY: from Box::into_raw in `with_draw`; the thread is gone
        drop(unsafe { Box::from_raw(self.d.as_ptr()) });
    }
}

impl std::ops::Deref for Gs {
    type Target = GsDraw;
    fn deref(&self) -> &GsDraw { self.sync_draw(); unsafe { self.d.as_ref() } }
}

impl std::ops::DerefMut for Gs {
    fn deref_mut(&mut self) -> &mut GsDraw { self.draw_mut() }
}

// ---------------------------------------------------------------------- saved state

/// The saved fields, in the order the single `Gs` struct had them (save states and GS
/// recordings from before the split still load)
#[derive(Serialize)]
struct SerRef<'a> {
    pregs: &'a [u64; 15], csr: &'a u64, imr: &'a u64, busdir: &'a u64, siglblid: &'a u64, field: &'a bool, finish_wait: &'a u32,
    regs: &'a Vec<u64>, vram: &'a Vec<u8>, queue: &'a [Vertex; 3], count: &'a usize, fan_first: &'a Option<Vertex>,
    xfer: &'a Transfer, gif: &'a GifTag, clut: &'a Vec<u32>, cbp: &'a [u32; 2], flushes: &'a u64,
}

#[derive(Deserialize)]
struct SerOwned {
    pregs: [u64; 15], csr: u64, imr: u64, busdir: u64, siglblid: u64, field: bool, finish_wait: u32,
    regs: Vec<u64>, vram: Vec<u8>, queue: [Vertex; 3], count: usize, fan_first: Option<Vertex>,
    xfer: Transfer, gif: GifTag, clut: Vec<u32>, cbp: [u32; 2], flushes: u64,
}

impl Serialize for Gs {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let d: &GsDraw = self;
        SerRef {
            pregs: &self.pregs, csr: &self.csr, imr: &self.imr, busdir: &self.busdir, siglblid: &self.siglblid, field: &self.field,
            finish_wait: &self.finish_wait, regs: &d.regs, vram: &d.vram, queue: &d.queue, count: &d.count, fan_first: &d.fan_first,
            xfer: &d.xfer, gif: &d.gif, clut: &d.clut, cbp: &d.cbp, flushes: &d.flushes,
        }.serialize(s)
    }
}

impl<'de> Deserialize<'de> for Gs {
    fn deserialize<D: serde::Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        let o = SerOwned::deserialize(de)?;
        let mut d = Box::new(GsDraw::new());
        d.regs = o.regs; d.vram = o.vram; d.queue = o.queue; d.count = o.count; d.fan_first = o.fan_first;
        d.xfer = o.xfer; d.gif = o.gif; d.clut = o.clut; d.cbp = o.cbp; d.flushes = o.flushes;
        let mut g = Gs::with_draw(d);
        g.pregs = o.pregs; g.csr = o.csr; g.imr = o.imr; g.busdir = o.busdir; g.siglblid = o.siglblid; g.field = o.field;
        g.finish_wait = o.finish_wait;
        Ok(g)
    }
}

