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
}

/// Vec<u32>: UNPACK data, micro code words
pub static U32: Pool<Vec<u32>> = Pool::new(512);
/// Vec<u128>: GS quadwords from / to the VU1 thread
pub static Q: Pool<Vec<u128>> = Pool::new(512);

// (a new Vec starts with room, so the first pushes don't grow it from nothing)
pub fn u32s() -> Vec<u32> { U32.take().unwrap_or_else(|| Vec::with_capacity(1024)) }
pub fn qs() -> Vec<u128> { Q.take().unwrap_or_else(|| Vec::with_capacity(256)) }
pub fn give_u32s(mut v: Vec<u32>) { if v.capacity() > 0 { v.clear(); U32.give(v); } }
pub fn give_qs(mut v: Vec<u128>) { if v.capacity() > 0 { v.clear(); Q.give(v); } }

pub fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("PS2_POOL").map_or(true, |v| v != "0"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_given_buffer_comes_back_empty_with_its_room() {
        let mut v = super::u32s();
        v.extend_from_slice(&[1; 1000]);
        let cap = v.capacity();
        super::give_u32s(v);
        if !super::on() { return; }
        // (other tests may use the pool too: look for ours among what's kept)
        let mut got = Vec::new();
        while let Some(x) = super::U32.take() { let hit = x.capacity() == cap; assert!(x.is_empty()); got.push(x); if hit { break; } }
        assert!(got.iter().any(|x| x.capacity() == cap));
        for x in got { super::U32.give(x); }
    }
}
