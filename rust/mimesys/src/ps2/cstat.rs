//! Debug: bytes copied (or read across threads) at the big copy sites of the emulation
//! thread, to find what the profiles' `memmove` is (`PS2_COPY_STATS=1`; report line
//! "copies a frame"). Off: one relaxed load a site.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

pub const DMA_VIF: usize = 0;
pub const SPR_TO: usize = 1;
pub const SPR_FROM: usize = 2;
pub const UNPACK: usize = 3;
pub const MPG: usize = 4;
pub const GS_CHUNK: usize = 5;
pub const VU1_OUT: usize = 6;
pub const DISPLAY: usize = 7;
pub const DEINT: usize = 8;
/// (used by this module's test only)
const TEST: usize = 9;
const N: usize = 10;
const NAMES: [&str; N] = [
    "VIF DMA -> VIF queue", "SPR_TO", "SPR_FROM", "UNPACK buffer", "MPG to VU1 thread",
    "GS thread chunks (copied)", "VU1 output read here", "display picture", "deinterlace", "(test)",
];

static ON: AtomicBool = AtomicBool::new(false);
static B: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static C: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];

/// Reads `PS2_COPY_STATS` (at system start)
pub fn init() { ON.store(std::env::var("PS2_COPY_STATS").is_ok_and(|v| v == "1"), Relaxed); }

#[inline]
pub fn note(site: usize, bytes: usize) {
    if ON.load(Relaxed) {
        B[site].fetch_add(bytes as u64, Relaxed);
        C[site].fetch_add(1, Relaxed);
    }
}

/// The report line ("" when off), counts reset
pub fn report(frames: f64) -> String {
    if !ON.load(Relaxed) { return String::new(); }
    let mut parts = Vec::new();
    let mut tot = 0.0;
    for k in 0..N {
        let (b, c) = (B[k].swap(0, Relaxed) as f64 / frames, C[k].swap(0, Relaxed) as f64 / frames);
        tot += b;
        if c > 0.0 { parts.push(format!("{} {:.2} MB ({:.0} times)", NAMES[k], b / 1e6, c)); }
    }
    format!("copies a frame: {:.2} MB = {}", tot / 1e6, parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Counted bytes show per frame in the report, which then starts again from 0
    #[test]
    fn copies_are_reported_per_frame_and_reset() {
        ON.store(true, Relaxed);
        note(TEST, 3_000_000);
        note(TEST, 1_000_000);
        let r = report(2.0);
        assert!(r.contains("(test) 2.00 MB (1 times)"), "{r}");
        assert!(!report(1.0).contains("(test)"));
        ON.store(false, Relaxed);
        note(TEST, 5);
        assert_eq!(report(1.0), "");
    }
}
