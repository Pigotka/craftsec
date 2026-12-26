//! Finds out how much data the network carries, so that the picture gets
//! coarser instead of late. Runs on the client, which sees what arrives; the
//! host sets its encoder to the result.

use std::collections::VecDeque;

/// What the client saw since the last look, about 100 ms ago.
#[derive(Clone, Copy, Default)]
pub struct Seen {
    pub us: u64,
    /// Shortest round trip, or how long we have waited for one.
    pub rtt: u64,
    pub packets: u64,
    pub lost: u64,
    /// Bytes of picture data that arrived, and in how many frames.
    pub bytes: u64,
    pub frames: u64,
}

pub struct Throttle {
    /// All rates in kbit/s. `max` is what the user allows.
    max: f64,
    rate: f64,
    /// Frames per second that the host spreads the data over.
    fps: f64,
    /// Where the network was full last time, and when the picture proved it.
    full_at: f64,
    full_seen: Option<u64>,
    arriving: f64,
    /// Which part of the possible frames comes. The host uses only that part of
    /// the rate: its monitor may be slower than ours, or the screen may rest.
    part: f64,
    cut_at: u64,
    /// Looks in a row that found the network full, and cuts in short order. One
    /// of either may be a hiccup.
    bad: u32,
    cuts: u32,
    /// Recent round trips; the shortest shows the network without a queue.
    trips: VecDeque<(u64, u64)>,
}

/// Packets waiting this long somewhere mean that we send too much.
const QUEUE_US: u64 = 25_000;
const MIN: f64 = 700.0;
/// For how long to believe that the network takes no more than it did.
const BELIEVE_US: u64 = 60_000_000;

impl Throttle {
    pub fn new(max_kbps: u32, fps: u32) -> Throttle {
        let max = max_kbps as f64;
        Throttle {
            max, rate: max, fps: fps.max(1) as f64, full_at: max, full_seen: None, arriving: 0.0, part: 1.0, cut_at: 0, bad: 0, cuts: 0,
            trips: VecDeque::new(),
        }
    }

    /// Returns the rate the host should use from now on.
    pub fn update(&mut self, now: u64, s: &Seen) -> u32 {
        while self.trips.front().is_some_and(|t| now - t.0 > 30_000_000) {
            self.trips.pop_front();
        }
        self.trips.push_back((now, s.rtt));
        let base = self.trips.iter().map(|t| t.1).min().unwrap_or(0);
        let queue = s.rtt.saturating_sub(base);
        let loss = s.lost as f64 / (s.packets + s.lost).max(20) as f64;
        let new = s.bytes as f64 * 8000.0 / s.us.max(1) as f64;
        self.arriving += (new - self.arriving) * 0.3;

        // Wireless networks lose a little without being full.
        let full = queue > QUEUE_US || loss > 0.15 || (loss > 0.03 && queue > 5_000);
        let part = (s.frames as f64 * 1e6 / s.us.max(1) as f64 / self.fps).min(1.0);
        // On a full network frames are missing for another reason.
        if !full || part > self.part {
            self.part += (part - self.part) * 0.3;
        }
        // The rate that this much data stands for, if all frames came.
        let used = self.arriving / self.part.max(0.05);
        let since = now.saturating_sub(self.cut_at);
        self.bad = if full { self.bad + 1 } else { 0 };
        if since > 15_000_000 {
            self.cuts = 0;
        }
        if full {
            // Give each cut time to show its effect.
            if self.bad >= 3 && since > 200_000 + s.rtt {
                self.cuts += 1;
                let fits = self.rate.min(self.arriving.max(self.rate * 0.5));
                if used > self.rate * 0.5 && self.part > 0.2 {
                    (self.full_at, self.full_seen) = (fits, Some(now));
                }
                self.rate = (fits * 0.85).max(MIN).min(self.max);
                self.cut_at = now;
            }
        } else if since > 500_000 {
            // A picture that needs little neither fills the network nor proves
            // that there is room. So the rate returns to what is known to work,
            // and after a while beyond that, or every hiccup would make the
            // picture coarser for good.
            let busy = used > self.rate * 0.6;
            let known = self.full_seen.is_some_and(|t| now - t < BELIEVE_US);
            let step = if self.rate < self.full_at * 0.9 {
                1.05
            } else if busy {
                if self.cuts < 2 { 1.05 } else { 1.004 }
            } else if known {
                1.0
            } else {
                1.01
            };
            self.rate = (self.rate * step).min(self.max);
            self.full_at = self.full_at.max(self.rate);
        }
        self.rate as u32
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link with a limit, a queue of 100 ms and a delay, filled by a host
    /// that sends as told. Returns average rate and queue of the last half, and
    /// the lowest rate asked for.
    fn link(max: u32, kbps: f64, trip_us: u64, loss: f64, secs: u64, busy: bool) -> (f64, f64, f64) {
        let mut t = Throttle::new(max, 144);
        let (mut waiting, mut rate) = (0f64, max as f64);
        let (mut sum, mut queue, mut n, mut low) = (0.0, 0.0, 0.0, f64::MAX);
        for i in 0..secs * 10 {
            // Sound and packet headers come on top. Kilobits per 100 ms.
            let sent = if busy { rate * 1.07 } else { rate * 0.05 } / 10.0 + 100.0;
            waiting += sent;
            let through = waiting.min(kbps / 10.0);
            waiting -= through;
            let dropped = (waiting - kbps / 10.0).max(0.0);
            waiting -= dropped;
            let packets = (through / 11.0) as u64;
            let s = Seen {
                us: 100_000,
                rtt: trip_us + (waiting / kbps * 1e6) as u64,
                packets,
                lost: (dropped / 11.0) as u64 + (packets as f64 * loss) as u64,
                bytes: ((through - 100.0).max(0.0) / 1.07 * 125.0) as u64,
                frames: 15,
            };
            rate = t.update(1_000_000 + i * 100_000, &s) as f64;
            low = low.min(rate);
            if i > secs * 5 {
                (sum, queue, n) = (sum + rate, queue + waiting / kbps * 1000.0, n + 1.0);
            }
        }
        (sum / n, queue / n, low)
    }

    #[test]
    fn uses_what_a_slow_network_has_without_filling_it() {
        for (max, kbps) in [(80_000, 40_000.0), (80_000, 12_000.0), (10_000, 6_000.0), (4_000, 3_000.0)] {
            let (rate, queue, _) = link(max, kbps, 20_000, 0.0, 60, true);
            assert!(rate > (kbps - 1000.0) * 0.65, "{kbps}: only {rate:.0} used");
            assert!(rate < kbps && queue < 25.0, "{kbps}: {rate:.0} kbit/s, {queue:.0} ms waiting");
        }
    }

    #[test]
    fn leaves_a_good_network_alone() {
        for loss in [0.0, 0.02] {
            assert_eq!(link(80_000, 1_000_000.0, 500, loss, 20, true).2, 80_000.0);
        }
        assert_eq!(link(80_000, 1_000_000.0, 500, 0.0, 20, false).2, 80_000.0);
    }

    #[test]
    fn a_hiccup_costs_nothing_and_a_longer_one_little() {
        for (bad, slow) in [(1, 0), (2, 0), (4, 30)] {
            let (mut t, mut low) = (Throttle::new(80_000, 144), 0);
            for i in 0..200u64 {
                let rtt = if (50..50 + bad).contains(&i) { 90_000 } else { 400 };
                let bytes = if low == 0 { 1_000_000 } else { t.rate as u64 * 25 / 2 };
                let r = t.update(1_000_000 + i * 100_000, &Seen { us: 100_000, rtt, packets: 500, lost: 0, bytes, frames: 15 });
                low += (r < 79_000) as u64;
            }
            assert!(low <= slow, "{bad} looks: {low} slowed");
        }
    }

    #[test]
    fn recovers_when_the_network_does() {
        let mut t = Throttle::new(80_000, 144);
        let mut now = 1_000_000;
        let mut go = |t: &mut Throttle, n: u32, rtt: u64| {
            let mut r = 80_000;
            for _ in 0..n {
                now += 100_000;
                r = t.update(now, &Seen { us: 100_000, rtt, packets: 500, lost: 0, bytes: r as u64 * 25 / 2, frames: 15 });
            }
            r
        };
        go(&mut t, 10, 1_000);
        let low = go(&mut t, 20, 90_000);
        assert!((700..30_000).contains(&low), "{low}");
        assert_eq!(go(&mut t, 300, 1_000), 80_000);
    }

    /// A host whose monitor shows 60 pictures a second uses less than half of
    /// what a client that takes 144 allows, and a still screen next to nothing.
    #[test]
    fn hiccups_do_not_add_up_while_the_picture_needs_little() {
        for (frames, part) in [(6, 0.8 * 60.0 / 144.0), (1, 0.8 / 14.0), (0, 0.0)] {
            let (mut t, mut r) = (Throttle::new(80_000, 144), 80_000);
            // 15 minutes, with half a second of trouble every 20 seconds.
            for i in 0..9_150u64 {
                let rtt = if i % 200 < 5 && i < 9_000 { 90_000 } else { 800 };
                let bytes = (r as f64 * part * 12.5) as u64;
                r = t.update(1_000_000 + i * 100_000, &Seen { us: 100_000, rtt, packets: 500, lost: 0, bytes, frames });
            }
            assert_eq!(r, 80_000, "{frames} frames per look");
        }
    }

    /// Rest must not make us forget what a slow network can take.
    #[test]
    fn a_slow_network_stays_known_during_rest() {
        let (mut t, mut rate, mut waiting, mut late, mut n) = (Throttle::new(80_000, 144), 80_000f64, 0f64, 0, 0);
        const LINK: f64 = 6_000.0;
        for i in 0..1_800u64 {
            // 4 seconds of motion, then 11 of rest.
            let busy = i % 150 < 40;
            waiting += if busy { rate * 0.8 } else { rate * 0.02 } / 10.0;
            let through = waiting.min(LINK / 10.0);
            waiting = (waiting - through).min(LINK / 10.0);
            let s = Seen {
                us: 100_000, rtt: 10_000 + (waiting / LINK * 1e6) as u64, packets: 50, lost: 0,
                bytes: (through * 125.0) as u64, frames: if busy { 15 } else { 1 },
            };
            rate = t.update(1_000_000 + i * 100_000, &s) as f64;
            if i > 300 && busy {
                n += 1;
                late += (waiting / LINK > 0.05) as u32;
            }
        }
        println!("late in {late} of {n} looks");
        assert!(late * 5 < n, "late in {late} of {n} looks");
    }
}
