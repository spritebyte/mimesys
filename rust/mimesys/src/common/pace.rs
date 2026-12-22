//! Frame pacing for the emulation thread (godot/UI/main.gd `_thread_loop`).
//!
//! Each frame is due one period after the last. Before PS2 0500, a frame that ran
//! late reset the schedule to "now", so every slow frame (an I picture in a movie,
//! a heavy GS frame) and every oversleep was lost for good: GoW II's movie took
//! 16.2 ms a frame on average and still ran at 55 fps. Now a late frame is made up
//! by the next ones running without a sleep, as long as the run is no more than
//! `MIMESYS_PACE_CATCHUP` frames behind (default 4; 0 = the old reset).

use godot::prelude::*;

/// How far behind (in frames) the schedule may fall before it gives up and restarts
fn catchup_frames() -> i64 {
    static N: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *N.get_or_init(|| std::env::var("MIMESYS_PACE_CATCHUP").ok().and_then(|v| v.parse().ok()).unwrap_or(4).max(0))
}

#[derive(Clone, Copy, Debug)]
pub struct Pace {
    pub period: i64,
    pub next: i64,
    pub max_behind: i64,
}

impl Pace {
    pub fn new(period: i64, now: i64, frames_behind: i64) -> Self {
        Pace { period, next: now, max_behind: period * frames_behind }
    }
    /// A frame just finished at `now`: how long to sleep before the next one
    pub fn after_frame(&mut self, now: i64) -> i64 {
        self.next += self.period;
        if self.next > now { return self.next - now; }
        if now - self.next > self.max_behind { self.next = now; }
        0
    }
}

/// Godot side of `Pace` (all times in microseconds, Time.get_ticks_usec())
#[derive(GodotClass)]
#[class(base=RefCounted)]
pub struct FramePacer {
    pace: Pace,
}

#[godot_api]
impl IRefCounted for FramePacer {
    fn init(_base: Base<RefCounted>) -> Self {
        FramePacer { pace: Pace::new(16_743, 0, catchup_frames()) }
    }
}

#[godot_api]
impl FramePacer {
    /// Start the schedule now with this frame period
    #[func]
    fn restart(&mut self, period_usec: i64, now_usec: i64) {
        self.pace = Pace::new(period_usec, now_usec, catchup_frames());
    }
    /// A frame finished: microseconds to sleep (0 = run the next one at once). The
    /// period is passed each time: main.gd sets it after the thread has started
    #[func]
    fn after_frame(&mut self, now_usec: i64, period_usec: i64) -> i64 {
        if period_usec > 0 && period_usec != self.pace.period {
            self.pace.max_behind = period_usec * catchup_frames();
            self.pace.period = period_usec;
        }
        self.pace.after_frame(now_usec)
    }
}

#[cfg(test)]
mod tests {
    use super::Pace;

    #[test]
    fn a_late_frame_is_made_up_by_the_next_ones() {
        let mut p = Pace::new(100, 0, 4);
        // a frame that took 250 (2.5 periods), then frames of 50
        let mut now = 250;
        assert_eq!(p.after_frame(now), 0);
        now += 50; assert_eq!(p.after_frame(now), 0); // 300 vs due 200
        now += 50; assert_eq!(p.after_frame(now), 0); // 350 vs 300
        now += 50; let s = p.after_frame(now);        // 400 vs 400
        assert_eq!(s, 0);
        now += 50; assert_eq!(p.after_frame(now), 50); // 450 vs 500: on schedule again
        // over a long run of 50-unit frames the average is exactly one period
        let start = now + 50;
        now = start;
        for _ in 0..100 { now += 50; now += p.after_frame(now); }
        assert_eq!(now - start, 100 * 100);
    }

    #[test]
    fn far_behind_restarts_the_schedule() {
        let mut p = Pace::new(100, 0, 4);
        assert_eq!(p.after_frame(1000), 0); // 900 behind > 400: restart at 1000
        assert_eq!(p.after_frame(1010), 90);
        let mut old = Pace::new(100, 0, 0); // MIMESYS_PACE_CATCHUP=0: the old reset
        assert_eq!(old.after_frame(150), 0);
        assert_eq!(old.after_frame(160), 90);
    }
}
