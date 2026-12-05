use serde::{Deserialize, Serialize};
use std::time::{SystemTime, UNIX_EPOCH};

/// Maximum allowed clock skew between nodes (60 seconds in ms)
const MAX_CLOCK_SKEW_MS: u64 = 60_000;

/// Hybrid Logical Clock for distributed ordering of events.
/// Combines physical time with a logical counter to ensure unique, ordered timestamps
/// even when wall clocks are out of sync.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct HybridLogicalClock {
    /// Physical time in milliseconds since UNIX epoch
    pub physical_time: u64,
    /// Logical counter for tie-breaking
    pub logical_counter: u32,
    /// Node ID for final tie-breaking (ensures global uniqueness)
    pub node_id: String,
}

impl HybridLogicalClock {
    /// Create a new HLC with the current time
    pub fn now(node_id: &str) -> Self {
        Self {
            physical_time: current_time_ms(),
            logical_counter: 0,
            node_id: node_id.to_string(),
        }
    }

    /// Create an HLC from components (for deserialization/testing)
    pub fn new(physical_time: u64, logical_counter: u32, node_id: String) -> Self {
        Self {
            physical_time,
            logical_counter,
            node_id,
        }
    }

    /// Generate a new timestamp that is guaranteed to be greater than self
    /// and greater than the current wall clock
    pub fn tick(&self, node_id: &str) -> Self {
        let now = current_time_ms();

        if now > self.physical_time {
            // Wall clock has advanced, reset counter
            Self {
                physical_time: now,
                logical_counter: 0,
                node_id: node_id.to_string(),
            }
        } else {
            // Wall clock hasn't advanced, increment counter
            Self {
                physical_time: self.physical_time,
                logical_counter: self.logical_counter + 1,
                node_id: node_id.to_string(),
            }
        }
    }

    /// Update this clock after receiving a message with another clock.
    /// Returns a new clock that is greater than both self and the received clock.
    /// Remote times beyond MAX_CLOCK_SKEW_MS in the future are clamped to prevent
    /// a malicious peer from permanently wedging the clock.
    pub fn receive(&self, other: &HybridLogicalClock, node_id: &str) -> Self {
        let now = current_time_ms();
        let max_allowed_time = now.saturating_add(MAX_CLOCK_SKEW_MS);

        let (physical, logical) = if now > self.physical_time && now > other.physical_time {
            // Wall clock is ahead of both, reset counter
            (now, 0)
        } else if self.physical_time > other.physical_time {
            // Our clock is ahead
            if now >= self.physical_time {
                (now, 0)
            } else {
                (self.physical_time, self.logical_counter + 1)
            }
        } else if other.physical_time > self.physical_time {
            // Remote clock is ahead - clamp to prevent unbounded skew attack
            let clamped_remote = other.physical_time.min(max_allowed_time);
            (clamped_remote, other.logical_counter + 1)
        } else {
            // Same physical time, take max logical and increment
            (
                self.physical_time,
                self.logical_counter.max(other.logical_counter) + 1,
            )
        };

        Self {
            physical_time: physical,
            logical_counter: logical,
            node_id: node_id.to_string(),
        }
    }

    /// Compare two HLCs. Returns Ordering.
    pub fn compare(&self, other: &HybridLogicalClock) -> std::cmp::Ordering {
        match self.physical_time.cmp(&other.physical_time) {
            std::cmp::Ordering::Equal => match self.logical_counter.cmp(&other.logical_counter) {
                std::cmp::Ordering::Equal => self.node_id.cmp(&other.node_id),
                other => other,
            },
            other => other,
        }
    }

    /// Check if this HLC is greater than another
    pub fn is_newer_than(&self, other: &HybridLogicalClock) -> bool {
        self.compare(other) == std::cmp::Ordering::Greater
    }

    /// Serialize to a string for storage (sortable)
    pub fn to_string_key(&self) -> String {
        format!(
            "{:016x}-{:08x}-{}",
            self.physical_time, self.logical_counter, self.node_id
        )
    }

    /// Parse from a string key
    pub fn from_string_key(s: &str) -> Option<Self> {
        let parts: Vec<&str> = s.splitn(3, '-').collect();
        if parts.len() != 3 {
            return None;
        }

        let physical_time = u64::from_str_radix(parts[0], 16).ok()?;
        let logical_counter = u32::from_str_radix(parts[1], 16).ok()?;
        let node_id = parts[2].to_string();

        Some(Self {
            physical_time,
            logical_counter,
            node_id,
        })
    }
}

impl Ord for HybridLogicalClock {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.compare(other)
    }
}

impl PartialOrd for HybridLogicalClock {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// Thread-safe HLC generator for a single node. The physical time and the
/// counter move together under one lock: kept in two atomics, two threads
/// in the same millisecond could both read `(p, l)`, both swap `p` for `p`
/// and both return `(p, l + 1)`, one timestamp twice (card #1176).
pub struct HlcGenerator {
    node_id: String,
    /// The last (physical milliseconds, logical counter) handed out.
    last: parking_lot::Mutex<(u64, u64)>,
}

impl HlcGenerator {
    pub fn new(node_id: String) -> Self {
        Self {
            node_id,
            last: parking_lot::Mutex::new((0, 0)),
        }
    }

    fn stamp(&self, (physical, logical): (u64, u64)) -> HybridLogicalClock {
        HybridLogicalClock {
            physical_time: physical,
            logical_counter: logical as u32,
            node_id: self.node_id.clone(),
        }
    }

    /// Generate a new unique HLC timestamp
    pub fn now(&self) -> HybridLogicalClock {
        let now = current_time_ms();
        let mut last = self.last.lock();
        *last = if now > last.0 {
            (now, 0)
        } else {
            (last.0, last.1 + 1)
        };
        self.stamp(*last)
    }

    /// Update after receiving a remote HLC
    pub fn receive(&self, remote: &HybridLogicalClock) -> HybridLogicalClock {
        let now = current_time_ms();
        let mut last = self.last.lock();
        let (last_phys, last_log) = *last;
        *last = if now > last_phys && now > remote.physical_time {
            (now, 0)
        } else if last_phys > remote.physical_time {
            if now >= last_phys {
                (now, 0)
            } else {
                (last_phys, last_log + 1)
            }
        } else if remote.physical_time > last_phys {
            (remote.physical_time, remote.logical_counter as u64 + 1)
        } else {
            (last_phys, last_log.max(remote.logical_counter as u64) + 1)
        };
        self.stamp(*last)
    }

    pub fn node_id(&self) -> &str {
        &self.node_id
    }
}

fn current_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("Time went backwards")
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_hlc_ordering() {
        let hlc1 = HybridLogicalClock::new(1000, 0, "node-1".to_string());
        let hlc2 = HybridLogicalClock::new(1000, 1, "node-1".to_string());
        let hlc3 = HybridLogicalClock::new(1001, 0, "node-1".to_string());

        assert!(hlc2.is_newer_than(&hlc1));
        assert!(hlc3.is_newer_than(&hlc2));
        assert!(hlc3.is_newer_than(&hlc1));
    }

    #[test]
    fn test_hlc_string_key_roundtrip() {
        let hlc = HybridLogicalClock::new(1234567890, 42, "node-abc".to_string());
        let key = hlc.to_string_key();
        let parsed = HybridLogicalClock::from_string_key(&key).unwrap();

        assert_eq!(hlc, parsed);
    }

    #[test]
    fn test_generator_monotonic() {
        let gen = HlcGenerator::new("test-node".to_string());

        let mut last = gen.now();
        for _ in 0..1000 {
            let current = gen.now();
            assert!(current.is_newer_than(&last));
            last = current;
        }
    }

    /// Eight threads asking at once never get one timestamp twice, and
    /// each sees its own strictly increase (card #1176).
    #[test]
    fn concurrent_timestamps_are_unique() {
        let gen = std::sync::Arc::new(HlcGenerator::new("n".to_string()));
        let per_thread: Vec<Vec<(u64, u32)>> = (0..8)
            .map(|_| {
                let gen = gen.clone();
                std::thread::spawn(move || {
                    (0..20_000)
                        .map(|_| {
                            let t = gen.now();
                            (t.physical_time, t.logical_counter)
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect::<Vec<_>>()
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect();
        for stamps in &per_thread {
            assert!(stamps.windows(2).all(|w| w[0] < w[1]));
        }
        let all: std::collections::HashSet<(u64, u32)> =
            per_thread.iter().flatten().copied().collect();
        assert_eq!(all.len(), 8 * 20_000, "a timestamp was handed out twice");
    }
}

/// Clocks ahead of the wall clock: what `tick` and `receive` do when the
/// wall clock cannot be the answer.
#[cfg(test)]
mod ahead_of_the_wall_clock {
    use super::*;

    /// An hour ahead: the wall clock does not catch up during a test.
    fn ahead() -> u64 {
        current_time_ms() + 3_600_000
    }

    #[test]
    fn a_clock_ahead_counts_instead_of_moving() {
        let t = ahead();
        let c = HybridLogicalClock::new(t, 4, "a".into());
        let next = c.tick("b");
        assert_eq!((next.physical_time, next.logical_counter), (t, 5));
        assert_eq!(next.node_id, "b");
    }

    #[test]
    fn receive_takes_the_later_of_two_clocks_ahead() {
        let t = ahead();
        // Ours is the later.
        let ours = HybridLogicalClock::new(t + 10, 2, "a".into());
        let theirs = HybridLogicalClock::new(t, 9, "b".into());
        let r = ours.receive(&theirs, "a");
        assert_eq!((r.physical_time, r.logical_counter), (t + 10, 3));
        // Theirs is the later, within the skew allowed.
        let near = HybridLogicalClock::new(current_time_ms() + 30_000, 7, "b".into());
        let r =
            HybridLogicalClock::new(current_time_ms() + 20_000, 0, "a".into()).receive(&near, "a");
        assert_eq!(
            (r.physical_time, r.logical_counter),
            (near.physical_time, 8)
        );
        // Theirs too far ahead: held to the skew allowed.
        let far = HybridLogicalClock::new(t + 50, 1, "b".into());
        let before = current_time_ms();
        let r = HybridLogicalClock::new(t, 0, "a".into()).receive(&far, "a");
        assert!(r.physical_time <= current_time_ms() + MAX_CLOCK_SKEW_MS);
        assert!(r.physical_time >= before + MAX_CLOCK_SKEW_MS);
        assert_eq!(r.logical_counter, 2);
        // The same instant: the larger counter, plus one.
        let r = HybridLogicalClock::new(t, 3, "a".into())
            .receive(&HybridLogicalClock::new(t, 8, "b".into()), "a");
        assert_eq!((r.physical_time, r.logical_counter), (t, 9));
    }

    #[test]
    fn equal_times_and_counters_order_by_node() {
        let a = HybridLogicalClock::new(5, 1, "a".into());
        let b = HybridLogicalClock::new(5, 1, "b".into());
        assert!(b.is_newer_than(&a));
        assert!(a < b);
        assert_eq!(a.compare(&a.clone()), std::cmp::Ordering::Equal);
    }

    #[test]
    fn a_generator_follows_a_remote_clock_ahead() {
        let g = HlcGenerator::new("g".into());
        assert_eq!(g.node_id(), "g");
        let t = ahead();
        // The remote is ahead of both: its time, its counter plus one.
        let r = g.receive(&HybridLogicalClock::new(t, 4, "r".into()));
        assert_eq!((r.physical_time, r.logical_counter), (t, 5));
        // The same instant again: the larger counter plus one.
        let r = g.receive(&HybridLogicalClock::new(t, 9, "r".into()));
        assert_eq!((r.physical_time, r.logical_counter), (t, 10));
        // An older remote: ours goes on counting.
        let r = g.receive(&HybridLogicalClock::new(1, 0, "r".into()));
        assert_eq!((r.physical_time, r.logical_counter), (t, 11));
        // `now` too, while the wall clock is behind.
        let n = g.now();
        assert_eq!((n.physical_time, n.logical_counter), (t, 12));
    }
}
