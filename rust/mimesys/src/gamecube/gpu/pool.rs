//! A few threads kept for drawing: a flush hands each a band and waits for all of them,
//! without starting threads every time.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc;

type Job = Box<dyn FnOnce() + Send + 'static>;

pub struct Pool {
    jobs: Vec<mpsc::Sender<Job>>,
    done: mpsc::Receiver<bool>,
}

impl Pool {
    pub fn new(workers: usize) -> Self {
        let (done_tx, done) = mpsc::channel();
        let jobs = (0..workers).map(|k| {
            let (tx, rx) = mpsc::channel::<Job>();
            let done_tx = done_tx.clone();
            std::thread::Builder::new().name(format!("gc-gpu-{k}")).spawn(move || {
                while let Ok(job) = rx.recv() {
                    let ok = catch_unwind(AssertUnwindSafe(job)).is_ok();
                    if done_tx.send(ok).is_err() { break; }
                }
            }).expect("GPU thread");
            tx
        }).collect();
        Pool { jobs, done }
    }

    pub fn workers(&self) -> usize { self.jobs.len() }

    /// Cut `out` into runs of `unit`-byte pieces, one run a thread, and fill them:
    /// `f(index of the first piece, the run)`. Without a pool, all of it here.
    pub fn fill<F: Fn(usize, &mut [u8]) + Sync>(pool: Option<&Pool>, out: &mut [u8], unit: usize, f: F) {
        let pieces = out.len() / unit.max(1);
        let n = pool.map_or(1, |p| p.workers() + 1).min(pieces);
        if n <= 1 { f(0, out); return; }
        let per = pieces.div_ceil(n);
        let f = &f;
        let tasks = out.chunks_mut(per * unit).enumerate()
            .map(|(k, run)| Box::new(move || f(k * per, run)) as Box<dyn FnOnce() + Send + '_>).collect();
        pool.unwrap().run(tasks);
    }

    /// Run the first task here and the rest on the workers (one each, at most `workers()`),
    /// returning when all have finished
    pub fn run<'a>(&self, mut tasks: Vec<Box<dyn FnOnce() + Send + 'a>>) {
        assert!(tasks.len() <= self.jobs.len() + 1);
        if tasks.is_empty() { return; }
        let here = tasks.remove(0);
        let sent = tasks.len();
        for (tx, t) in self.jobs.iter().zip(tasks) {
            // SAFETY: the task may borrow from the caller ('a); this function doesn't return
            // until every sent task has finished (a panicking one too, caught in the
            // worker), so nothing it borrows goes away while it runs.
            let t: Job = unsafe { std::mem::transmute::<Box<dyn FnOnce() + Send + 'a>, Job>(t) };
            tx.send(t).expect("GPU thread gone");
        }
        let local = catch_unwind(AssertUnwindSafe(here));
        let mut ok = true;
        for _ in 0..sent { ok &= self.done.recv().expect("GPU thread gone"); }
        if local.is_err() || !ok { panic!("a GPU drawing thread panicked"); }
    }
}
