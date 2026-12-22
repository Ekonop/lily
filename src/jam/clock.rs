//! Clock agreement with the relay, and the rate limits the session keeps.

/// Estimates the relay's clock from `TIME` echoes, keeping the fastest trip.
#[derive(Debug, Default)]
pub struct JamClock {
    origin: Option<std::time::Instant>,
    offset: Option<i64>,
    best: i64,
}

impl JamClock {
    /// Milliseconds since this process started using the clock.
    pub fn ticks(&mut self) -> i64 {
        let now = std::time::Instant::now();
        let origin = *self.origin.get_or_insert(now);
        now.duration_since(origin).as_millis() as i64
    }

    pub fn reset(&mut self, seed: Option<i64>, at: i64) {
        self.best = i64::MAX;
        if let Some(seed) = seed
            && seed >= 0
            && at >= 0
        {
            self.offset = Some(seed - at);
        }
    }

    pub fn sample(&mut self, sent: i64, received: i64, relay: i64) {
        if sent < 0 || received < sent || relay < 0 {
            return;
        }
        let trip = received - sent;
        if trip > 1_000 || trip >= self.best {
            return;
        }
        self.best = trip;
        self.offset = Some(relay - (sent + trip / 2));
    }

    pub fn relay_time(&self, now: i64) -> Option<i64> {
        let offset = self.offset?;
        if now < 0 {
            return None;
        }
        Some(now.saturating_add(offset).max(0))
    }
}

/// Token bucket: `burst` sends, refilled at one send per `every_ms`.
#[derive(Debug, Clone)]
pub struct JamBucket {
    capacity: i64,
    interval: i64,
    credit: i64,
    last: i64,
}

impl JamBucket {
    pub fn new(burst: i64, every_ms: i64) -> Self {
        let capacity = burst * every_ms;
        Self {
            capacity,
            interval: every_ms,
            credit: capacity,
            last: 0,
        }
    }

    pub fn take(&mut self, at: i64) -> bool {
        if at < self.last {
            return false;
        }
        self.credit = self
            .capacity
            .min(self.credit + self.capacity.min(at - self.last));
        self.last = at;
        if self.credit < self.interval {
            return false;
        }
        self.credit -= self.interval;
        true
    }
}

/// A rolling minute: at most `limit` accepts in any 60-second window.
#[derive(Debug, Clone)]
pub struct JamMinute {
    limit: usize,
    times: Vec<i64>,
    oldest: usize,
}

impl JamMinute {
    pub fn new(limit: usize) -> Self {
        Self {
            limit: limit.max(1),
            times: Vec::new(),
            oldest: 0,
        }
    }

    pub fn next_ms(&self) -> i64 {
        if self.times.len() != self.limit {
            return 0;
        }
        self.times[self.oldest].min(i64::MAX - 60_000) + 60_000
    }

    pub fn accept(&mut self, at: i64) -> bool {
        if at < self.next_ms() {
            return false;
        }
        if self.times.len() < self.limit {
            self.times.push(at);
        } else {
            self.times[self.oldest] = at;
            self.oldest = (self.oldest + 1) % self.limit;
        }
        true
    }

    pub fn postpone_latest(&mut self, to: i64) {
        if self.times.is_empty() {
            return;
        }
        let latest = if self.oldest == 0 {
            self.times.len() - 1
        } else {
            self.oldest - 1
        };
        if to > self.times[latest] {
            self.times[latest] = to;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_clock_keeps_the_fastest_trip() {
        let mut clock = JamClock::default();
        let now = clock.ticks();
        clock.reset(None, now);
        assert_eq!(clock.relay_time(now), None);
        clock.sample(1_000, 1_200, 50_000);
        assert_eq!(clock.relay_time(2_000), Some(50_900));
        // A slower sample changes nothing.
        clock.sample(3_000, 3_500, 99_000);
        assert_eq!(clock.relay_time(2_000), Some(50_900));
    }

    #[test]
    fn buckets_and_minutes_limit_a_burst() {
        let mut bucket = JamBucket::new(2, 100);
        assert!(bucket.take(1_000));
        assert!(bucket.take(1_000));
        assert!(!bucket.take(1_000));
        assert!(bucket.take(1_100));

        let mut minute = JamMinute::new(2);
        assert!(minute.accept(0));
        assert!(minute.accept(10));
        assert!(!minute.accept(20));
        assert!(minute.accept(60_000));
        assert!(minute.accept(60_010));
    }
}
