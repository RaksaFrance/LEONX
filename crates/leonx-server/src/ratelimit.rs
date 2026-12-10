//! Seau à jetons : limite un débit moyen en tolérant de courtes rafales.

use std::time::Instant;

pub struct TokenBucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
}

impl TokenBucket {
    pub fn new(per_sec: f64, burst: f64) -> Self {
        let burst = burst.max(1.0);
        Self { rate: per_sec.max(0.0), burst, tokens: burst, last: Instant::now() }
    }

    /// Consomme un jeton. `false` si le débit est dépassé.
    pub fn take(&mut self) -> bool {
        self.take_at(Instant::now())
    }

    fn take_at(&mut self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + elapsed * self.rate).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn burst_then_rate() {
        let t0 = Instant::now();
        let mut b = TokenBucket::new(10.0, 5.0);
        b.last = t0;
        assert!((0..5).all(|_| b.take_at(t0)));
        assert!(!b.take_at(t0));
        // 10 jetons par seconde : 1 de plus après 100 ms.
        assert!(b.take_at(t0 + Duration::from_millis(100)));
        assert!(!b.take_at(t0 + Duration::from_millis(100)));
        // Jamais plus que la rafale, même après une longue pause.
        let later = t0 + Duration::from_secs(60);
        assert_eq!((0..10).filter(|_| b.take_at(later)).count(), 5);
    }
}
