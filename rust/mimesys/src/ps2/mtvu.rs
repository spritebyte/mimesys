//! VU1 on its own thread (like PCSX2's MTVU; on unless PS2_MTVU=0).
//!
//! VIF1 stays on the emulation thread: it decodes its stream, keeps its registers and
//! makes every timing decision (I-bit stalls, MSKPATH3, FLUSHA). What touches VU1 goes
//! to the VU1 thread as commands, in stream order: micro code (MPG), UNPACKs (run there,
//! with the ROW registers kept there while it's busy), STROW, program starts (MSCAL /
//! MSCNT / CMSAR1), and the GS data in between (DIRECT, and PATH3 while VU1 has work).
//! The VU1 thread runs them in order and hands back the GS data (XGKICK, and what it
//! was given) in order, so the GS gets exactly what the synchronous model gives it
//! (each program runs to its end before the next VIF word): only later.
//!
//! The emulation thread takes what's ready each tick (`Hw::vu1_drain`) and waits for
//! all of it (`Hw::vu1_sync`) before it looks at VU1 or at the GS's state: EE reads /
//! writes of VU1 memory and the GS's CSR / IMR / SIGLBLID / BUSDIR, VIF1_STAT /
//! GIF_STAT / VPU_STAT (a game asking whether VU1 or the paths are done), VIF1 reading
//! from the GS, save states, reports and recordings.
//!
//! Games hand VU1 a frame's work late in the frame (GTA3 lines 160-255, DMC 240-255)
//! and then idle, so VU1 runs on into the next frame while the EE works on that one
//! (as PCSX2's MTVU): at a frame's end the emulation thread only waits for the work
//! queued before the previous frame's end (`Mtvu::frame_mark`, at most a frame behind)
//! and before the display registers last changed (`Mtvu::flip_mark`: the shown buffer's
//! drawing; GTA3 flips without asking whether VU1 is done).
//! PS2_MTVU_LAG=0: wait for all of it at vblank and at the frame's end (patch 0343).
//!
//! The VU1 thread works on the Hw's own VU1 state and memory through pointers (sent
//! with each batch, so a moved Hw is fine between batches); the emulation thread
//! doesn't touch them until `vu1_sync`.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc};

use super::vif::{Vif, VifCtx};
use super::vu::Vu;

/// Why the emulation thread waited for VU1 (`Mtvu::why`)
pub const W_VBLANK: usize = 0;
pub const W_FRAME: usize = 1;
pub const W_GS_READ: usize = 2;
pub const W_GS_WRITE: usize = 3;
pub const W_VU_READ: usize = 4;
pub const W_VU_WRITE: usize = 5;
pub const W_READBACK: usize = 6;
pub const W_OTHER: usize = 7;
pub const W_STAT: usize = 8;
pub const W_FLIP: usize = 9;
pub const WHY: [&str; 10] = ["vblank", "frame end", "GS reg read", "GS reg write", "VU1 mem read", "VU1 mem write", "GS readback", "other", "VIF1/GIF/VPU status read", "frame end (work before the last flip)"];

/// Work for the VU1 thread
pub enum Cmd {
    /// MPG: micro code words from byte address `addr`
    Code { addr: u32, words: Vec<u32> },
    /// an UNPACK: VIF1's registers as it began, and all its data
    Unpack(Unpack),
    /// STROW
    Row([u32; 4]),
    /// start a program (None: MSCNT, where the last one stopped) with TOP / ITOP
    Call { pc: Option<u32>, top: Option<u16>, itop: Option<u16> },
    /// GS data in between (path for `gs::set_feed_path`)
    Gs(u8, Vec<u128>),
}

/// Batches' command lists, back from the VU1 thread (`ps2::pool`)
static CMDS: super::pool::Pool<Vec<Cmd>> = super::pool::Pool::new(16);

pub struct Unpack {
    pub code: u32,
    pub addr: u32,
    pub cl: u32,
    pub wl: u32,
    pub mode: u32,
    pub mask: u32,
    pub col: [u32; 4],
    pub buf: Vec<u32>,
}

/// The Hw's VU1 state and memory
#[derive(Clone, Copy)]
pub struct Ptrs {
    pub vu: *mut Vu,
    pub code: *mut u8,
    pub code_len: usize,
    pub data: *mut u8,
    pub data_len: usize,
}
unsafe impl Send for Ptrs {}

struct Batch(Ptrs, *mut Vif, Vec<Cmd>);
unsafe impl Send for Batch {}

pub struct Mtvu {
    tx: Option<mpsc::Sender<Batch>>,
    /// GS data from the VU1 thread: (batch index, path, quadwords)
    out: mpsc::Receiver<(u64, u8, Vec<u128>)>,
    /// PATH3 data that came while VU1 had work: (batches sent before it, path, quadwords),
    /// fed after those batches' GS data
    pending: std::collections::VecDeque<(u64, u8, Vec<u128>)>,
    /// GS data in order, not fed yet (`Hw::vu1_drain` stops at a FINISH / SIGNAL)
    pub ready: std::collections::VecDeque<(u8, Vec<u128>)>,
    /// CSR events (FINISH / SIGNAL) the GS data stopped at, until the EE clears them;
    /// drains spent waiting (a frame's worth lets it go on)
    pub barrier: u64,
    pub barrier_ticks: u32,
    /// batches finished by the VU1 thread / sent to it
    done: Arc<AtomicU64>,
    sent: u64,
    /// commands not sent yet
    pub batch: Vec<Cmd>,
    /// the VU1 thread's UNPACK state (its ROW is the real one while VU1 has work)
    pub vif: Box<Vif>,
    /// what a queued VifCtx points at (never used)
    pub dummy_code: Vec<u8>,
    pub dummy_data: Vec<u8>,
    pub dummy_vu: Box<Vu>,
    /// nothing sent since the last `sync`
    pub idle: bool,
    /// debugging: time spent waiting for the VU1 thread (host ns), syncs that waited
    pub wait_ns: u64,
    pub waits: u64,
    /// the same by reason (W_*): (ns, waits)
    pub why: [(u64, u64); 10],
    /// batches sent by the last frame's end
    pub frame_mark: u64,
    /// batches sent when the display registers last changed (the game flipped: the
    /// buffer it shows now got its drawing from those)
    pub flip_mark: u64,
    /// debugging: host ns feeding the VU1 thread's GS data to the GS
    /// (host clock ticks, `hclock`)
    pub feed_ns: u64,
    /// the emulation thread, parked while it waits (the VU1 thread unparks it)
    waiter: Arc<(AtomicBool, std::thread::Thread)>,
    /// VU1 programs queued by the line they were queued on (32-line buckets)
    pub calls_at: [u64; 9],
    join: Option<std::thread::JoinHandle<()>>,
}

impl Mtvu {
    pub fn new() -> Self {
        let (tx, rx) = mpsc::channel::<Batch>();
        let (otx, out) = mpsc::channel();
        let done = Arc::new(AtomicU64::new(0));
        let d = done.clone();
        let waiter = Arc::new((AtomicBool::new(false), std::thread::current()));
        let w = waiter.clone();
        let join = std::thread::Builder::new().name("ps2-vu1".into()).spawn(move || worker(rx, otx, d, w)).ok();
        Self {
            tx: Some(tx), out, pending: Default::default(), ready: Default::default(), barrier: 0, barrier_ticks: 0, done, sent: 0, batch: Vec::new(), vif: Box::new(Vif::new(true)),
            dummy_code: vec![0; 0x4000], dummy_data: vec![0; 0x4000], dummy_vu: Box::new(Vu::new(true)),
            idle: true, wait_ns: 0, waits: 0, why: [(0, 0); 10], calls_at: [0; 9], frame_mark: 0, flip_mark: 0, feed_ns: 0, waiter, join,
        }
    }

    /// Whether the thread started
    pub fn ok(&self) -> bool { self.join.is_some() }

    /// Send the queued commands
    pub fn send(&mut self, p: Ptrs) {
        if self.batch.is_empty() { return; }
        let cmds = std::mem::replace(&mut self.batch, CMDS.take().unwrap_or_else(|| Vec::with_capacity(64)));
        let vif: *mut Vif = &mut *self.vif;
        if let Some(tx) = &self.tx {
            if tx.send(Batch(p, vif, cmds)).is_ok() {
                self.sent += 1;
                self.idle = false;
            }
        }
    }

    /// Everything sent has been run
    pub fn finished(&self) -> bool { self.done.load(Ordering::Acquire) == self.sent }

    /// Batches sent so far
    pub fn sent(&self) -> u64 { self.sent }

    /// GS data that's ready, in order, onto `ready`
    pub fn collect(&mut self) {
        let done = self.done.load(Ordering::Acquire);
        while let Ok((b, p, q)) = self.out.try_recv() {
            while self.pending.front().is_some_and(|x| x.0 <= b) {
                let (_, p2, q2) = self.pending.pop_front().unwrap();
                self.ready.push_back((p2, q2));
            }
            self.ready.push_back((p, q));
        }
        // (the batches before these are done, and their GS data is all in)
        while self.pending.front().is_some_and(|x| x.0 <= done) {
            let (_, p2, q2) = self.pending.pop_front().unwrap();
            self.ready.push_back((p2, q2));
        }
    }

    /// All GS data that's ready, in order
    pub fn take(&mut self, mut f: impl FnMut(u8, Vec<u128>)) {
        self.collect();
        while let Some((p, q)) = self.ready.pop_front() { f(p, q); }
    }

    /// PATH3 data while VU1 has work: after the GS data of everything sent so far (kept
    /// here rather than sent: a batch per tick kept the VU1 thread waking up forever)
    pub fn defer(&mut self, path: u8, q: Vec<u128>) { self.pending.push_back((self.sent, path, q)); }

    /// Wait until everything sent has been run (its output is then all in `out`)
    pub fn wait(&mut self) { self.wait_for(W_OTHER); }

    pub fn wait_for(&mut self, why: usize) { self.wait_until(self.sent, why); }

    /// Wait until the first `n` batches sent have been run
    pub fn wait_until(&mut self, n: u64, why: usize) {
        let ready = |m: &Self| m.done.load(Ordering::Acquire) >= n;
        if ready(self) { return; }
        let t = std::time::Instant::now();
        let mut k = 0u32;
        while !ready(self) && k < 2000 { std::hint::spin_loop(); k += 1; }
        if !ready(self) {
            self.waiter.0.store(true, Ordering::SeqCst);
            while !ready(self) { std::thread::park_timeout(std::time::Duration::from_micros(500)); }
            self.waiter.0.store(false, Ordering::SeqCst);
        }
        let ns = t.elapsed().as_nanos() as u64;
        self.wait_ns += ns;
        self.waits += 1;
        self.why[why].0 += ns;
        self.why[why].1 += 1;
    }
}

impl Drop for Mtvu {
    fn drop(&mut self) {
        // (the VU1 thread may still be using the Hw's memory)
        self.wait();
        self.tx = None;
        if let Some(j) = self.join.take() { let _ = j.join(); }
    }
}

fn worker(rx: mpsc::Receiver<Batch>, out: mpsc::Sender<(u64, u8, Vec<u128>)>, done: Arc<AtomicU64>, waiter: Arc<(AtomicBool, std::thread::Thread)>) {
    let mut path1 = Vec::new();
    let mut none = Vec::new();
    let mut b = 0u64;
    while let Ok(Batch(p, vif, mut cmds)) = rx.recv() {
        // SAFETY: the emulation thread leaves these alone until this batch is done
        let (vu, code, data, vif) = unsafe {
            (&mut *p.vu, std::slice::from_raw_parts_mut(p.code, p.code_len), std::slice::from_raw_parts_mut(p.data, p.data_len), &mut *vif)
        };
        for c in cmds.drain(..) {
            match c {
                Cmd::Code { mut addr, words } => {
                    let mask = code.len() - 1;
                    for w in &words {
                        let a = addr as usize & mask;
                        code[a..a + 4].copy_from_slice(&w.to_le_bytes());
                        addr += 4;
                    }
                    vu.code_gen += words.len() as u64;
                    super::pool::give_u32s(words);
                }
                Cmd::Unpack(u) => {
                    let mut cx = VifCtx { code: &mut *code, data: &mut *data, vu: &mut *vu, gs: &mut none, gif_running: false, gif_held: false, q: None };
                    vif.run_unpack(u, &mut cx);
                }
                Cmd::Row(r) => vif.row = r,
                Cmd::Call { pc, top, itop } => {
                    if let Some(t) = top { vu.top = t; }
                    if let Some(t) = itop { vu.itop = t; }
                    let mscnt = pc.is_none();
                    let pc = pc.unwrap_or(vu.tpc);
                    let c0 = vu.total_cycles;
                    vu.start(pc);
                    vu.run(code, data, &mut path1);
                    // (how long it took: VIF1 waits about as long next time, `vif::vu_busy_on`)
                    let c = vu.total_cycles.wrapping_sub(c0);
                    super::vif::note_prog_cycles(if mscnt { None } else { Some(pc as u32) }, c);
                    if !path1.is_empty() { let _ = out.send((b, 2, std::mem::replace(&mut path1, super::pool::qs()))); }
                }
                Cmd::Gs(path, q) => { let _ = out.send((b, path, q)); }
            }
        }
        CMDS.give(cmds);
        b += 1;
        done.fetch_add(1, Ordering::SeqCst);
        if waiter.0.load(Ordering::SeqCst) { waiter.1.unpark(); }
    }
}

/// VU1 may run on into the next frame (PS2_MTVU_LAG=0: no, it's done by vblank)
pub fn lag() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_MTVU_LAG").map_or(true, |v| v != "0"))
}

/// PS2_MTVU=0: VU1 runs on the emulation thread, as each program starts
pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_MTVU").map_or(true, |v| v != "0"))
}
