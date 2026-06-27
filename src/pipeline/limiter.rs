//! Fixed minimum gap between GraphQL harvest requests (PR7 stub; PR8 adaptive RPS).

use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, OwnedSemaphorePermit, Semaphore};
use tokio::time::sleep;

/// Enforces at least `min_gap` between successive [`wait`](Self::wait) calls.
#[derive(Debug, Clone)]
pub struct FixedDelayLimiter {
    min_gap: Duration,
    last: Option<Instant>,
}

impl FixedDelayLimiter {
    pub const DEFAULT_MIN_GAP_MS: u64 = 200;

    pub fn new(min_gap: Duration) -> Self {
        Self {
            min_gap,
            last: None,
        }
    }

    pub fn with_default_gap() -> Self {
        Self::new(Duration::from_millis(Self::DEFAULT_MIN_GAP_MS))
    }

    /// Minimum gap from target requests-per-second (`gap = 1000 / max(1, rps)` ms).
    pub fn from_max_rps(max_rps: u32) -> Self {
        let rps = max_rps.max(1);
        let gap_ms = (1000 / rps).max(1);
        Self::new(Duration::from_millis(gap_ms as u64))
    }

    /// Block until `min_gap` has elapsed since the previous call (no-op on first call).
    pub async fn wait(&mut self) {
        if let Some(last) = self.last {
            let elapsed = last.elapsed();
            if elapsed < self.min_gap {
                sleep(self.min_gap - elapsed).await;
            }
        }
        self.last = Some(Instant::now());
    }
}

/// Holds an in-flight slot (when capped) until dropped after the HTTP round-trip completes.
pub struct LimiterPermit {
    _in_flight: Option<OwnedSemaphorePermit>,
}

/// Cloneable handle to one [`FixedDelayLimiter`] shared across parallel cursor chains.
///
/// All chains share a single global pace: `begin_request()` holds the gap lock across its sleep,
/// then keeps an optional in-flight permit until the caller drops the returned
/// [`LimiterPermit`]. That serializes overlapping GraphQL POSTs on one account while still
/// interleaving slices round-robin.
#[derive(Clone)]
pub struct SharedLimiter {
    gap: Arc<Mutex<FixedDelayLimiter>>,
    in_flight: Option<Arc<Semaphore>>,
}

impl SharedLimiter {
    pub fn new(limiter: FixedDelayLimiter) -> Self {
        Self {
            gap: Arc::new(Mutex::new(limiter)),
            in_flight: None,
        }
    }

    pub fn from_max_rps(max_rps: u32) -> Self {
        Self::new(FixedDelayLimiter::from_max_rps(max_rps))
    }

    /// Parallel harvest: global RPS gap plus at most `max_in_flight` concurrent POSTs (default 1).
    pub fn for_parallel_harvest(max_rps: u32, max_in_flight: usize) -> Self {
        let mut s = Self::from_max_rps(max_rps);
        s.in_flight = Some(Arc::new(Semaphore::new(max_in_flight.max(1))));
        s
    }

    /// Enforce the global minimum gap before returning (serializes the gap across all chains).
    pub async fn wait(&self) {
        let mut guard = self.gap.lock().await;
        guard.wait().await;
    }

    /// Wait for gap + optional in-flight slot; keep the returned permit until the request finishes.
    pub async fn begin_request(&self) -> LimiterPermit {
        let in_flight = if let Some(sem) = &self.in_flight {
            Some(
                sem.clone()
                    .acquire_owned()
                    .await
                    .expect("in-flight semaphore closed"),
            )
        } else {
            None
        };
        let mut guard = self.gap.lock().await;
        guard.wait().await;
        drop(guard);
        LimiterPermit { _in_flight: in_flight }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_max_rps_uses_config_gap() {
        let limiter = FixedDelayLimiter::from_max_rps(10);
        assert_eq!(limiter.min_gap.as_millis(), 100);
    }

    #[tokio::test]
    async fn enforces_minimum_gap() {
        let mut limiter = FixedDelayLimiter::new(Duration::from_millis(50));
        limiter.wait().await;
        let start = Instant::now();
        limiter.wait().await;
        assert!(start.elapsed() >= Duration::from_millis(45));
    }

    #[tokio::test]
    async fn shared_limiter_paces_globally_across_clones() {
        let limiter = SharedLimiter::new(FixedDelayLimiter::new(Duration::from_millis(50)));
        limiter.wait().await; // primes `last`; no delay on first call
        let start = Instant::now();
        let a = limiter.clone();
        let b = limiter.clone();
        // Two waits via independent clones serialize on the one shared gap.
        a.wait().await;
        b.wait().await;
        assert!(start.elapsed() >= Duration::from_millis(80));
    }

    #[tokio::test]
    async fn parallel_in_flight_cap_serializes_overlapping_requests() {
        let limiter = SharedLimiter::for_parallel_harvest(1000, 1);
        let start = Instant::now();
        let p1 = limiter.begin_request().await;
        let p2_fut = limiter.begin_request();
        tokio::time::sleep(Duration::from_millis(30)).await;
        drop(p1);
        let _p2 = p2_fut.await;
        assert!(start.elapsed() >= Duration::from_millis(25));
    }
}
