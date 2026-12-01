//! What time it is, for the runtime's work that runs on a clock.
//!
//! The daemon reads the system's clock ([`SystemClock`]). A test hands the
//! runtime a [`FakeClock`] instead ([`crate::runtime::start_with_clock`]) and
//! moves it on by hand, so what happens hours or days later — a routine due,
//! a window passed — is checked in milliseconds, without waiting or
//! back-dating what the squad keeps.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// Where the runtime reads the time from.
pub trait Clock: Send + Sync {
    /// Now, in unix seconds.
    fn now_secs(&self) -> u64;
}

/// The system's clock: what the daemon runs on.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_secs(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }
}

/// A clock that stands still until moved: for tests. Clones share one time,
/// so a test keeps one and hands the runtime the other.
#[derive(Debug, Clone, Default)]
pub struct FakeClock(Arc<AtomicU64>);

impl FakeClock {
    /// Standing at unix time `secs`.
    pub fn at(secs: u64) -> Self {
        Self(Arc::new(AtomicU64::new(secs)))
    }

    /// Move on by `secs`.
    pub fn advance(&self, secs: u64) {
        self.0.fetch_add(secs, Ordering::SeqCst);
    }

    /// Stand at unix time `secs`, earlier or later.
    pub fn set(&self, secs: u64) {
        self.0.store(secs, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now_secs(&self) -> u64 {
        self.0.load(Ordering::SeqCst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fake_clock_stands_still_until_moved_and_its_clones_share_the_time() {
        let clock = FakeClock::at(1_000);
        let runtimes: Arc<dyn Clock> = Arc::new(clock.clone());
        assert_eq!((clock.now_secs(), runtimes.now_secs()), (1_000, 1_000));
        clock.advance(3 * 86_400);
        assert_eq!(runtimes.now_secs(), 1_000 + 3 * 86_400);
        clock.set(5);
        assert_eq!(runtimes.now_secs(), 5, "set goes back as well as on");
    }

    #[test]
    fn the_system_clock_is_the_systems() {
        let before = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let now = SystemClock.now_secs();
        let after = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        assert!((before..=after).contains(&now), "{before} <= {now} <= {after}");
    }
}
