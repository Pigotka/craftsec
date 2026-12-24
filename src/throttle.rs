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
    /// Bytes of picture data that arrived.
    pub bytes: u64,
}

pub struct Throttle {
    /// All rates in kbit/s. `max` is what the user allows.
    max: f64,
    rate: f64,
    /// Where the network was full last time.
    full_at: f64,
    arriving: f64,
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

impl Throttle {
    pub fn new(max_kbps: u32) -> Throttle {
        let max = max_kbps as f64;
        Throttle { max, rate: max, full_at: max, arriving: 0.0, cut_at: 0, bad: 0, cuts: 0, trips: VecDeque::new() }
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
        let since = now.saturating_sub(self.cut_at);
        self.bad = if full { self.bad + 1 } else { 0 };
        if since > 15_000_000 {
            self.cuts = 0;
        }
        if full {
            // Give each cut time to show its effect.
            if self.bad >= 3 && since > 200_000 + s.rtt {
                self.cuts += 1;
                self.full_at = self.rate.min(self.arriving.max(self.rate * 0.5));
                self.rate = (self.full_at * 0.85).max(MIN).min(self.max);
                self.cut_at = now;
            }
        } else if since > 500_000 && self.arriving > self.rate * 0.6 {
            // Only a busy picture proves that there is room for more.
            let step = if self.cuts < 2 || self.rate < self.full_at * 0.9 { 1.05 } else { 1.004 };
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
        let mut t = Throttle::new(max);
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
            let (mut t, mut low) = (Throttle::new(80_000), 0);
            for i in 0..200u64 {
                let rtt = if (50..50 + bad).contains(&i) { 90_000 } else { 400 };
                let bytes = if low == 0 { 1_000_000 } else { t.rate as u64 * 25 / 2 };
                let r = t.update(1_000_000 + i * 100_000, &Seen { us: 100_000, rtt, packets: 500, lost: 0, bytes });
                low += (r < 79_000) as u64;
            }
            assert!(low <= slow, "{bad} looks: {low} slowed");
        }
    }

    #[test]
    fn recovers_when_the_network_does() {
        let mut t = Throttle::new(80_000);
        let mut now = 1_000_000;
        let mut go = |t: &mut Throttle, n: u32, rtt: u64| {
            let mut r = 80_000;
            for _ in 0..n {
                now += 100_000;
                r = t.update(now, &Seen { us: 100_000, rtt, packets: 500, lost: 0, bytes: r as u64 * 25 / 2 });
            }
            r
        };
        go(&mut t, 10, 1_000);
        let low = go(&mut t, 20, 90_000);
        assert!((700..30_000).contains(&low), "{low}");
        assert_eq!(go(&mut t, 300, 1_000), 80_000);
    }
}
