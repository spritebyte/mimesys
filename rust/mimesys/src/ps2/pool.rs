//! Buffers handed between the emulation thread and the VU1 / GS threads go back to a
//! pool once used, instead of being freed on one thread and allocated again on the other
//! (malloc / free were ~7% of Jak's emulation thread). `PS2_POOL=0`: no pooling.

use std::sync::Mutex;

pub struct Pool<T> { v: Mutex<Vec<T>>, max: usize }

impl<T> Pool<T> {
    pub const fn new(max: usize) -> Self { Self { v: Mutex::new(Vec::new()), max } }

    /// A kept one, or None
    pub fn take(&self) -> Option<T> {
        if !on() { return None; }
        self.v.lock().ok()?.pop()
    }

    /// Keep `x` (already emptied) for reuse
    pub fn give(&self, x: T) {
        if !on() { return; }
        if let Ok(mut v) = self.v.lock() { if v.len() < self.max { v.push(x); } }
    }

    /// Up to `n` kept ones onto `out`, one lock
    fn take_many(&self, out: &mut Vec<T>, n: usize) {
        if let Ok(mut v) = self.v.lock() { let k = v.len().saturating_sub(n); out.extend(v.drain(k..)); }
    }

    /// Keep what fits of `xs` (emptied ones), one lock; the rest is dropped
    fn give_many(&self, xs: impl Iterator<Item = T>) {
        if let Ok(mut v) = self.v.lock() { let room = self.max.saturating_sub(v.len()); v.extend(xs.take(room)); }
    }
}

/// Each thread keeps up to `LOCAL` buffers of its own and goes to the shared pool only
/// `LOCAL / 2` at a time: taking and giving a lock per UNPACK, with the emulation thread
/// taking and the VU1 thread giving, cost ~3% of Jak's emulation thread (lock cache line
/// passed between them). `PS2_POOL_LOCAL=0`: the shared pool every time.
const LOCAL: usize = 64;

pub fn local_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_POOL_LOCAL").map_or(true, |v| v != "0"))
}

struct Local<T: 'static> { pool: &'static Pool<T>, v: Vec<T> }

impl<T> Local<T> {
    fn take(&mut self) -> Option<T> {
        if self.v.is_empty() { self.pool.take_many(&mut self.v, LOCAL / 2); }
        self.v.pop()
    }
    fn give(&mut self, x: T) {
        self.v.push(x);
        if self.v.len() > LOCAL { let k = self.v.len() - LOCAL / 2; self.pool.give_many(self.v.drain(k..)); }
    }
}

impl<T> Drop for Local<T> {
    // (a thread's leftovers go back to the shared pool when it ends)
    fn drop(&mut self) { self.pool.give_many(self.v.drain(..)); }
}

thread_local! {
    static LU32: std::cell::RefCell<Local<Vec<u32>>> = std::cell::RefCell::new(Local { pool: &U32, v: Vec::new() });
    static LQ: std::cell::RefCell<Local<Vec<u128>>> = std::cell::RefCell::new(Local { pool: &Q, v: Vec::new() });
}

fn take_u32() -> Option<Vec<u32>> {
    if !on() { return None; }
    if !local_on() { return U32.take(); }
    LU32.try_with(|l| l.borrow_mut().take()).ok().flatten()
}
fn take_q() -> Option<Vec<u128>> {
    if !on() { return None; }
    if !local_on() { return Q.take(); }
    LQ.try_with(|l| l.borrow_mut().take()).ok().flatten()
}
fn give_u32(v: Vec<u32>) {
    if !on() { return; }
    if !local_on() { return U32.give(v); }
    let _ = LU32.try_with(|l| l.borrow_mut().give(v));
}
fn give_q(v: Vec<u128>) {
    if !on() { return; }
    if !local_on() { return Q.give(v); }
    let _ = LQ.try_with(|l| l.borrow_mut().give(v));
}

/// Vec<u32>: UNPACK data, micro code words
pub static U32: Pool<Vec<u32>> = Pool::new(512);
/// Vec<u128>: GS quadwords from / to the VU1 thread
pub static Q: Pool<Vec<u128>> = Pool::new(512);

// (a new Vec starts with room, so the first pushes don't grow it from nothing)
pub fn u32s() -> Vec<u32> { take_u32().unwrap_or_else(|| Vec::with_capacity(1024)) }
pub fn qs() -> Vec<u128> { take_q().unwrap_or_else(|| Vec::with_capacity(256)) }
pub fn give_u32s(mut v: Vec<u32>) { if v.capacity() > 0 { v.clear(); give_u32(v); } }
pub fn give_qs(mut v: Vec<u128>) { if v.capacity() > 0 { v.clear(); give_q(v); } }

pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_POOL").map_or(true, |v| v != "0"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_given_buffer_comes_back_empty_with_its_room() {
        let mut v = super::u32s();
        v.extend_from_slice(&[1; 5000]);
        let cap = v.capacity();
        super::give_u32s(v);
        if !super::on() { return; }
        // (this thread's own buffers come first: the last one given is the next one taken)
        let x = super::u32s();
        assert!(x.is_empty());
        if super::local_on() { assert_eq!(x.capacity(), cap); }
    }

    /// Buffers given on one thread are taken on another, in groups through the shared pool
    #[test]
    fn buffers_cross_threads_in_groups() {
        if !super::on() || !super::local_on() { return; }
        // (a capacity no other test uses, to find ours)
        const CAP: usize = 7777;
        std::thread::spawn(|| for _ in 0..200 { super::give_qs(Vec::with_capacity(CAP)); }).join().unwrap();
        // the giving thread kept at most LOCAL; the rest reached the shared pool, and its
        // leftovers too when it ended
        let mut ours = 0;
        std::thread::spawn(move || {
            for _ in 0..200 { if super::qs().capacity() == CAP { ours += 1; } }
            assert!(ours >= 150, "only {ours} of 200 buffers came back on the other thread");
        }).join().unwrap();
    }
}
