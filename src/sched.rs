//! Fixed-rate frame scheduler: tick `n` is due at `t0 + n / fps`.
//!
//! Pure integer arithmetic with no OS calls, so it can be unit-tested on any machine. The recorder asks it
//! "is a frame due now?" and stamps each frame with the tick's exact time, which makes the video timeline
//! regular and independent of capture-API timestamps, scheduling jitter and long recordings (no drift).

/// A tick that is due.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Due {
    /// Tick index (the frame's timestamp is `Ticker::hns(tick)`).
    pub tick: i64,
    /// Ticks that were skipped (never emitted) because we were more than `max_catchup` ticks late.
    pub skipped: i64,
}

#[derive(Debug, Clone)]
pub struct Ticker {
    fps: i64,
    freq: i64,
    t0: i64,
    next: i64,
    max_catchup: i64,
}

impl Ticker {
    /// `freq`: clock ticks per second (QueryPerformanceFrequency). `t0`: clock value at recording start.
    /// After a stall, up to one second of late ticks are still emitted (so the timeline stays gap-free);
    /// beyond that the scheduler jumps ahead instead of flooding the encoder.
    pub fn new(fps: u32, freq: i64, t0: i64) -> Self {
        let fps = fps.max(1) as i64;
        Self {
            fps,
            freq: freq.max(1),
            t0,
            next: 1,
            max_catchup: fps,
        }
    }

    pub fn next_tick(&self) -> i64 {
        self.next
    }

    /// Clock value at which `tick` is due (rounded UP, so `now >= due` always means "tick reached").
    pub fn due_qpc(&self, tick: i64) -> i64 {
        let num = tick as i128 * self.freq as i128;
        self.t0 + ((num + self.fps as i128 - 1) / self.fps as i128) as i64
    }

    /// Timestamp of `tick` in 100 ns units (exact: no accumulated rounding error).
    pub fn hns(&self, tick: i64) -> i64 {
        (tick as i128 * 10_000_000 / self.fps as i128) as i64
    }

    /// Newest tick that is due at `now` (0 before the first).
    fn tick_at(&self, now: i64) -> i64 {
        if now <= self.t0 {
            0
        } else {
            ((now - self.t0) as i128 * self.fps as i128 / self.freq as i128) as i64
        }
    }

    /// How long to wait (in whole milliseconds, rounded up, at most `max_ms`) until the next tick is due.
    pub fn wait_ms(&self, now: i64, max_ms: u32) -> u32 {
        let due = self.due_qpc(self.next);
        if now >= due {
            return 0;
        }
        let ms = ((due - now) as i128 * 1000 + self.freq as i128 - 1) / self.freq as i128;
        (ms.min(max_ms as i128)) as u32
    }

    /// Is the next tick due at `now`? (Does not advance.)
    pub fn is_due(&self, now: i64) -> bool {
        now >= self.due_qpc(self.next)
    }

    /// If the next tick is due at `now`, return it and advance. Call repeatedly until it returns `None`.
    pub fn poll(&mut self, now: i64) -> Option<Due> {
        if now < self.due_qpc(self.next) {
            return None;
        }
        let latest = self.tick_at(now).max(self.next);
        if latest - self.next > self.max_catchup {
            let due = Due {
                tick: latest,
                skipped: latest - self.next,
            };
            self.next = latest + 1;
            Some(due)
        } else {
            let due = Due {
                tick: self.next,
                skipped: 0,
            };
            self.next += 1;
            Some(due)
        }
    }

    /// Jump to the current moment (used when the first picture arrives, so ticks that elapsed while there
    /// was nothing to encode are not emitted late).
    pub fn resync(&mut self, now: i64) {
        self.next = self.next.max(self.tick_at(now) + 1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FREQ: i64 = 10_000_000; // QueryPerformanceFrequency on current Windows

    /// Walk the clock forward in `step` increments and collect every tick that becomes due.
    fn run(t: &mut Ticker, from: i64, to: i64, step: i64) -> Vec<(i64, Due)> {
        let mut out = Vec::new();
        let mut now = from;
        while now <= to {
            while let Some(d) = t.poll(now) {
                out.push((now, d));
            }
            now += step;
        }
        out
    }

    #[test]
    fn emits_every_tick_exactly_once_and_on_time() {
        for fps in [24u32, 30, 50, 60, 72, 90, 120, 144, 240] {
            let mut t = Ticker::new(fps, FREQ, 1_000_000);
            let ticks = run(&mut t, 1_000_000, 1_000_000 + 10 * FREQ, 10_000); // 1 ms steps, 10 s
            assert_eq!(ticks.len() as u32, 10 * fps, "fps {fps}");
            for (i, (now, d)) in ticks.iter().enumerate() {
                assert_eq!(d.tick, i as i64 + 1, "fps {fps}: ticks must be consecutive");
                assert_eq!(d.skipped, 0);
                let due = t.due_qpc(d.tick);
                assert!(*now >= due, "never early");
                assert!(*now - due < 10_000 + 1, "at most one 1 ms step late (fps {fps})");
            }
        }
    }

    #[test]
    fn timestamps_are_exact_and_never_drift() {
        let t = Ticker::new(60, FREQ, 0);
        // 24 hours of 60 fps: tick N is exactly N/60 s, with no accumulated rounding error.
        let n = 24 * 3600 * 60;
        assert_eq!(t.hns(n), 24 * 3600 * 10_000_000);
        assert_eq!(t.hns(1), 166_666);
        assert_eq!(t.hns(3), 500_000);
        // strictly increasing
        let mut prev = 0;
        for k in 1..10_000 {
            assert!(t.hns(k) > prev);
            prev = t.hns(k);
        }
        // odd clock frequencies work too
        let t = Ticker::new(60, 3_579_545, 0);
        assert!(t.due_qpc(60) >= 3_579_545 && t.due_qpc(60) <= 3_579_546);
    }

    #[test]
    fn short_stall_is_caught_up_without_gaps() {
        let mut t = Ticker::new(60, FREQ, 0);
        let _ = run(&mut t, 0, FREQ, 10_000); // 1 s of normal operation -> ticks 1..=60
        assert_eq!(t.next_tick(), 61);
        // the thread is blocked for 0.5 s, then wakes up
        let now = FREQ + FREQ / 2;
        let mut got = Vec::new();
        while let Some(d) = t.poll(now) {
            got.push(d);
        }
        assert_eq!(got.len(), 30);
        assert!(
            got.iter().all(|d| d.skipped == 0),
            "a short stall is filled in, not skipped"
        );
        assert_eq!(got[0].tick, 61);
        assert_eq!(got.last().unwrap().tick, 90);
    }

    #[test]
    fn long_stall_jumps_ahead_instead_of_flooding() {
        let mut t = Ticker::new(60, FREQ, 0);
        let _ = run(&mut t, 0, FREQ, 10_000);
        let now = 6 * FREQ; // 5 s stall = 300 ticks late, more than the 60-tick allowance
        let first = t.poll(now).expect("a tick is due");
        assert_eq!(first.skipped, 360 - 61);
        assert_eq!(first.tick, 360);
        assert!(t.poll(now).is_none(), "caught up after the jump");
        // and normal cadence resumes right away
        let d = t.poll(now + FREQ / 60 + 1).unwrap();
        assert_eq!((d.tick, d.skipped), (361, 0));
    }

    #[test]
    fn wait_is_never_early_and_bounded() {
        let t = Ticker::new(60, FREQ, 0);
        for now in [0i64, 1, 5_000, 100_000, 166_665, 166_666, 166_667, 400_000] {
            let w = t.wait_ms(now, 100) as i64;
            if now >= t.due_qpc(1) {
                assert_eq!(w, 0);
            } else {
                assert!(w >= 1);
                assert!(now + w * FREQ / 1000 >= t.due_qpc(1), "waking after the due time");
                assert!(w <= 17);
            }
        }
        assert!(Ticker::new(1, FREQ, 0).wait_ms(0, 100) <= 100, "capped");
    }

    #[test]
    fn resync_skips_ticks_that_elapsed_before_the_first_picture() {
        let mut t = Ticker::new(60, FREQ, 0);
        t.resync(5 * FREQ); // first picture arrives after 5 s
        assert_eq!(t.next_tick(), 301);
        assert!(t.poll(5 * FREQ).is_none());
        assert_eq!(t.poll(5 * FREQ + 166_667).unwrap().tick, 301);
        // resync never moves backwards
        t.resync(0);
        assert_eq!(t.next_tick(), 302);
    }

    #[test]
    fn jittery_clock_still_gives_each_tick_once_in_order() {
        // pseudo-random wake-up times between 0 and 40 ms apart
        let mut t = Ticker::new(60, FREQ, 0);
        let (mut now, mut seed) = (0i64, 12345u64);
        let mut last = 0;
        let mut total = 0;
        while now < 20 * FREQ {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            now += ((seed >> 33) % 400_000) as i64;
            while let Some(d) = t.poll(now) {
                assert!(d.tick > last);
                last = d.tick;
                total += 1 + d.skipped;
            }
        }
        // every tick up to `last` was either emitted or explicitly counted as skipped
        assert_eq!(total, last);
    }
}
