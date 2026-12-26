//! Drawing on a thread of its own while the CPU runs on. The GPU front end (gpu/mod.rs)
//! still reads commands, transforms vertices and queues triangles on the CPU's thread; what
//! a flush or an EFB copy then does to the EFB and RAM goes to this thread as a job, and the
//! jobs run in order.
//!
//! The results are the same as drawing at once, whatever the timing:
//! - RAM a copy will write, and RAM a job will still read (a texture made from such a copy),
//!   is kept in `ranges`. The bus marks those lines, and any access to them (the CPU's, a
//!   device's, the GPU front end's own) first waits for the last job concerned
//!   (`Gpu::touch`).
//! - The EFB is only used here; a CPU access to it waits for every job (`Gpu::finish`).
//! - Emulated time doesn't depend on the host's drawing time (gpu/mod.rs `busy_until`).

use super::efb::Efb;
use super::{pool::Pool, Batch, DrawStats};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};

/// A range's job when its batch is still queued on the CPU's side
pub const QUEUED: u64 = u64::MAX;

/// RAM lo .. hi, written (or only read) by jobs up to `job`
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Range { pub lo: usize, pub hi: usize, pub job: u64, pub read: bool }

impl Range {
    /// Does an access to lo .. hi have to wait for this? (reads don't wait for readers)
    pub fn blocks(&self, lo: usize, hi: usize, write: bool) -> bool { lo < self.hi && hi > self.lo && (write || !self.read) }
}

/// An EFB copy (BP 52) as the registers were
pub struct Copy { pub bp: Box<[u32; 0x100]>, pub rect: (usize, usize, usize, usize) }

impl Copy {
    /// The copy to RAM (if there's one) and the clear
    pub fn run(&self, efb: &mut Efb, ram: &mut [u8], pool: Option<&Pool>) {
        let (l, t, r, b) = self.rect;
        // (small copies aren't worth waking the threads)
        let pool = if (r - l) * (b - t) >= 20_000 { pool } else { None };
        let trig = self.bp[0x52];
        if self.bp[0x4D] & 0x3FF != 0 {
            if trig >> 14 & 1 != 0 { efb.copy_to_xfb(ram, &self.bp, self.rect, pool) } else { efb.copy_to_texture(ram, &self.bp, self.rect, pool) }
        }
        if trig >> 11 & 1 != 0 { efb.clear(self.rect, &self.bp); }
    }
}

pub struct Draw { pub(super) batches: Vec<Batch>, pub threads: usize, pub tmem: Option<Vec<u8>> }

/// The output picture, made from the XFB (the VI's registers as they were)
pub struct Picture { pub vi: crate::gamecube::vi::Vi, pub buf: Vec<u8>, pub w: usize, pub h: usize }

pub enum Job { Draw(Draw), Copy(Copy), Picture(Picture) }

/// Where the EFB and RAM are, for the jobs
#[derive(Clone, Copy)]
pub struct Target { pub efb: *mut Efb, pub ram: *mut u8, pub ram_len: usize }
// SAFETY: see `Background`
unsafe impl Send for Target {}

#[derive(Default)]
pub struct Shared {
    /// jobs finished
    done: AtomicU64,
    failed: AtomicBool,
    lock: Mutex<Results>,
    finished: Condvar,
    /// the ranges as the CPU's side last had them, for devices that can't reach the GPU
    ranges: Mutex<Vec<Range>>,
    any: AtomicBool,
    /// (tests) milliseconds each job takes to start
    #[cfg(test)]
    pub slow: AtomicU64,
}

#[derive(Default)]
struct Results {
    pixels: u64,
    stats: DrawStats,
    /// pictures made and not yet shown, oldest first
    pictures: Vec<Vec<u8>>,
}

impl Shared {
    pub fn done(&self) -> u64 { self.done.load(Ordering::Acquire) }

    fn wait(&self, job: u64) {
        if self.done() < job {
            let mut g = self.lock.lock().unwrap();
            while self.done() < job { g = self.finished.wait(g).unwrap(); }
        }
        if self.failed.load(Ordering::Relaxed) { panic!("the GC drawing thread panicked"); }
    }

    /// For the DSP's DMA, in the middle of its run: wait for the jobs using this RAM
    pub fn touch(&self, a: usize, n: usize, write: bool) {
        if !self.any.load(Ordering::Relaxed) { return; }
        let job = self.ranges.lock().unwrap().iter().filter(|r| r.job != QUEUED && r.blocks(a, a + n, write)).map(|r| r.job).max();
        if let Some(j) = job { self.wait(j); }
    }
}

/// The thread. SAFETY of the pointers it uses: the EFB is boxed and RAM is a Vec that is
/// never resized, so neither moves; `Drop` (and Hw's, whose RAM it is) waits for the thread
/// before they go. Neither side uses bytes the other may be writing: the EFB is only touched
/// after `finish`, and RAM in `ranges` only after `touch`.
pub struct Background {
    tx: Option<mpsc::Sender<(Job, Target)>>,
    thread: Option<std::thread::JoinHandle<()>>,
    pub shared: Arc<Shared>,
    pub submitted: u64,
    /// the last `done` the ranges were cleaned up for
    seen_done: u64,
    pub ranges: Vec<Range>,
    /// changes to the ranges since the bus last looked: (lo, hi, read, on)
    pub marks: Vec<(usize, usize, bool, bool)>,
    /// the last job of each of the last fields (a limit on how far drawing falls behind)
    fields: std::collections::VecDeque<u64>,
    /// time the CPU's side waited
    pub waited: std::time::Duration,
}

/// Fields drawing may be behind
const FIELDS_BEHIND: usize = 2;

impl Background {
    pub fn new(shared: Arc<Shared>) -> Self {
        let (tx, rx) = mpsc::channel::<(Job, Target)>();
        let s = shared.clone();
        let thread = std::thread::Builder::new().name("gc-draw".into()).spawn(move || {
            let mut pool = None;
            while let Ok((job, to)) = rx.recv() {
                #[cfg(test)]
                std::thread::sleep(std::time::Duration::from_millis(s.slow.load(Ordering::Relaxed)));
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // SAFETY: as described on `Background`
                    let (efb, ram) = unsafe { (&mut *to.efb, std::slice::from_raw_parts_mut(to.ram, to.ram_len)) };
                    let mut stats = DrawStats::default();
                    let mut picture = None;
                    let t = std::time::Instant::now();
                    let pixels = match job {
                        Job::Draw(d) => super::rasterize(efb, &mut pool, &d, ram, d.tmem.as_deref().unwrap_or(super::no_tmem()), &mut stats),
                        Job::Copy(c) => { c.run(efb, ram, pool.as_ref()); stats.copies += t.elapsed(); 0 }
                        Job::Picture(mut p) => {
                            p.vi.render(ram, &mut p.buf, p.w, p.h, pool.as_ref());
                            stats.pictures += t.elapsed();
                            picture = Some(p.buf);
                            0
                        }
                    };
                    (pixels, stats, picture)
                }));
                let mut g = s.lock.lock().unwrap();
                match r {
                    Ok((pixels, stats, picture)) => { g.pixels += pixels; g.stats.add(&stats); g.pictures.extend(picture); }
                    Err(_) => s.failed.store(true, Ordering::Relaxed),
                }
                s.done.fetch_add(1, Ordering::Release);
                s.finished.notify_all();
            }
        }).expect("GC drawing thread");
        Background {
            tx: Some(tx), thread: Some(thread), shared, submitted: 0, seen_done: 0, ranges: Vec::new(), marks: Vec::new(),
            fields: Default::default(), waited: Default::default(),
        }
    }

    /// Hand over a job; ranges of the queued batches are its (or, for work done on the
    /// CPU's side, nobody's: `None`)
    pub fn submit(&mut self, job: Job, to: Target) -> u64 {
        self.submitted += 1;
        self.tx.as_ref().unwrap().send((job, to)).expect("GC drawing thread gone");
        self.submitted
    }

    pub fn assign_queued(&mut self) {
        let mut any = false;
        for r in self.ranges.iter_mut().filter(|r| r.job == QUEUED) { r.job = self.submitted; any = true; }
        if any { self.publish(); }
    }

    /// RAM a job (`QUEUED`: the batches queued now) will write or read
    pub fn add(&mut self, lo: usize, hi: usize, job: u64, read: bool) {
        let r = Range { lo, hi, job, read };
        if lo >= hi || self.ranges.contains(&r) { return; }
        self.ranges.push(r);
        self.marks.push((lo, hi, read, true));
        self.publish();
    }

    fn publish(&self) {
        *self.shared.ranges.lock().unwrap() = self.ranges.clone();
        self.shared.any.store(!self.ranges.is_empty(), Ordering::Relaxed);
    }

    /// Drop the ranges of finished jobs
    pub fn clean(&mut self) {
        let done = self.shared.done();
        if done == self.seen_done || self.ranges.is_empty() { return; }
        self.seen_done = done;
        let (gone, live): (Vec<Range>, Vec<Range>) = self.ranges.iter().partition(|r| r.job <= done);
        if gone.is_empty() { return; }
        for r in &gone { self.marks.push((r.lo, r.hi, r.read, false)); }
        // (a mark another range still needs goes back; with room for the line before)
        for r in &live {
            if gone.iter().any(|g| g.read == r.read && r.lo < g.hi + 64 && r.hi + 64 > g.lo) { self.marks.push((r.lo, r.hi, r.read, true)); }
        }
        self.ranges = live;
        self.publish();
    }

    pub fn wait(&mut self, job: u64) {
        let t = std::time::Instant::now();
        self.shared.wait(job);
        self.waited += t.elapsed();
        self.clean();
    }

    /// A field ended: wait if drawing is more than FIELDS_BEHIND behind
    pub fn field(&mut self) {
        self.fields.push_back(self.submitted);
        if self.fields.len() > FIELDS_BEHIND { let j = self.fields.pop_front().unwrap(); self.wait(j); }
    }

    /// What finished jobs counted since last asked
    pub fn results(&mut self) -> (u64, DrawStats) {
        let mut g = self.shared.lock.lock().unwrap();
        (std::mem::take(&mut g.pixels), std::mem::take(&mut g.stats))
    }

    /// Pictures finished since last asked, oldest first (`patience`: wait that long for `job`)
    pub fn pictures(&mut self, job: u64, patience: std::time::Duration) -> Vec<Vec<u8>> {
        let mut g = self.shared.lock.lock().unwrap();
        if self.shared.done() < job && !patience.is_zero() {
            let t = std::time::Instant::now();
            g = self.shared.finished.wait_timeout_while(g, patience, |_| self.shared.done() < job).unwrap().0;
            self.waited += t.elapsed();
        }
        std::mem::take(&mut g.pictures)
    }
}

impl Drop for Background {
    fn drop(&mut self) {
        self.tx = None;
        if let Some(t) = self.thread.take() { let _ = t.join(); }
    }
}
