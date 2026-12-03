//! Pre-handshake TCP admission using only the kernel-observed peer address.

use std::{
    collections::{BTreeMap, BTreeSet},
    net::IpAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use syntra_runtime::elapsed::ElapsedClock;

use crate::Error;

const NANOS_PER_SECOND: u128 = 1_000_000_000;
const MICROS_PER_ATTEMPT: u64 = 1_000_000;
// Keep the full product of elapsed nanoseconds and the fixed-point rate.
const ONE: u128 = NANOS_PER_SECOND * MICROS_PER_ATTEMPT as u128;
const MAX_RATE_OR_BURST: u32 = 100_000;
const MAX_TRACKED_IPS: u32 = 16_384;
const REAP_PER_ATTEMPT: usize = 8;

/// Whole attempts per second and initial/maximum burst for both TCP buckets.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TcpAttemptLimits {
    pub global_per_second: u32,
    pub global_burst: u32,
    pub per_ip_per_second: u32,
    pub per_ip_burst: u32,
    pub max_tracked_ips: u32,
}

/// Fixed-point TCP admission limits. Encode each rate by multiplying attempts
/// per second by 1,000,000 (`0.01` becomes `10_000`). Rates from `0.000001`
/// through `100_000` in increments of `0.000001` are exactly representable.
/// Reject out-of-range or nonrepresentable rates before converting; the SDK
/// does not round or clamp. The per-IP rate and burst cannot exceed their
/// global counterparts. Bursts are 1..=100,000; tracked IPs are 1..=16,384.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TcpFractionalAttemptLimits {
    pub global_micros_per_second: u64,
    pub per_ip_micros_per_second: u64,
    pub global_burst: u32,
    pub per_ip_burst: u32,
    pub max_tracked_ips: u32,
}

impl From<TcpAttemptLimits> for TcpFractionalAttemptLimits {
    fn from(limits: TcpAttemptLimits) -> Self {
        Self {
            global_micros_per_second: u64::from(limits.global_per_second) * MICROS_PER_ATTEMPT,
            per_ip_micros_per_second: u64::from(limits.per_ip_per_second) * MICROS_PER_ATTEMPT,
            global_burst: limits.global_burst,
            per_ip_burst: limits.per_ip_burst,
            max_tracked_ips: limits.max_tracked_ips,
        }
    }
}

/// Process-local attempt limiter. Share the returned `Arc` to give multiple
/// TCP listeners the same global and per-IP buckets. It cannot grant socket,
/// handshake, or application authority.
pub struct TcpAttemptLimiter {
    limits: TcpFractionalAttemptLimits,
    idle_ttl: Option<Duration>,
    clock: ElapsedClock,
    state: Mutex<State>,
}

impl TcpAttemptLimiter {
    /// Validate both buckets and the address-table bound without starting work.
    pub fn new(limits: TcpAttemptLimits) -> Result<Arc<Self>, Error> {
        Self::with_clock(limits, ElapsedClock::new())
    }

    /// Shared gateway policy. Charge the global bucket even on source denial.
    /// Reclaim a source only once both idle TTL and full refill have elapsed.
    pub fn shared(limits: TcpAttemptLimits, idle_ttl: Duration) -> Result<Arc<Self>, Error> {
        Self::shared_fractional(limits.into(), idle_ttl)
    }

    /// Fractional-rate version of [`Self::new`], with the same charging policy.
    pub fn new_fractional(limits: TcpFractionalAttemptLimits) -> Result<Arc<Self>, Error> {
        Self::build(limits, None, ElapsedClock::new())
    }

    /// Fractional-rate version of [`Self::shared`], with the same charging and
    /// retention policy. The idle TTL must be positive and at most 24 hours.
    pub fn shared_fractional(
        limits: TcpFractionalAttemptLimits,
        idle_ttl: Duration,
    ) -> Result<Arc<Self>, Error> {
        Self::build(limits, Some(idle_ttl), ElapsedClock::new())
    }

    pub(super) fn with_clock(
        limits: TcpAttemptLimits,
        clock: ElapsedClock,
    ) -> Result<Arc<Self>, Error> {
        Self::build(limits.into(), None, clock)
    }

    fn build(
        limits: TcpFractionalAttemptLimits,
        idle_ttl: Option<Duration>,
        clock: ElapsedClock,
    ) -> Result<Arc<Self>, Error> {
        if !(1..=u64::from(MAX_RATE_OR_BURST) * MICROS_PER_ATTEMPT)
            .contains(&limits.global_micros_per_second)
            || !(1..=MAX_RATE_OR_BURST).contains(&limits.global_burst)
            || !(1..=limits.global_micros_per_second).contains(&limits.per_ip_micros_per_second)
            || !(1..=limits.global_burst).contains(&limits.per_ip_burst)
            || !(1..=MAX_TRACKED_IPS).contains(&limits.max_tracked_ips)
            || idle_ttl.is_some_and(|ttl| ttl.is_zero() || ttl > Duration::from_secs(86_400))
        {
            return Err(Error::Configuration);
        }
        let now = clock.now();
        Ok(Arc::new(Self {
            limits,
            idle_ttl,
            clock,
            state: Mutex::new(State {
                global: Bucket::full(limits.global_burst, now),
                peers: BTreeMap::new(),
                expires: BTreeSet::new(),
            }),
        }))
    }

    pub(super) fn admit(&self, ip: IpAddr) -> bool {
        // Contention, poisoning, and elapsed discontinuity never admit work.
        let Ok(mut state) = self.state.try_lock() else {
            return false;
        };
        let now = self.clock.now();
        self.clock.is_continuous()
            && state.admit(self.limits, self.idle_ttl, ip.to_canonical(), now)
    }
}

#[derive(Clone, Copy)]
struct Bucket {
    at: Instant,
    credit: u128,
}

impl Bucket {
    fn full(burst: u32, at: Instant) -> Self {
        Self {
            at,
            credit: u128::from(burst) * ONE,
        }
    }

    fn refill(self, rate: u64, burst: u32, now: Instant) -> Self {
        // Even Duration::MAX at the maximum validated rate fits in u128.
        let credit =
            now.saturating_duration_since(self.at).as_nanos() * u128::from(rate) + self.credit;
        Self {
            at: now,
            credit: credit.min(u128::from(burst) * ONE),
        }
    }
}

struct State {
    global: Bucket,
    peers: BTreeMap<IpAddr, (Bucket, Instant)>,
    expires: BTreeSet<(Instant, IpAddr)>,
}

impl State {
    fn admit(
        &mut self,
        limits: TcpFractionalAttemptLimits,
        idle_ttl: Option<Duration>,
        ip: IpAddr,
        now: Instant,
    ) -> bool {
        self.global = self
            .global
            .refill(limits.global_micros_per_second, limits.global_burst, now);
        if self.global.credit < ONE {
            return false;
        }
        if idle_ttl.is_some() {
            self.global.credit -= ONE;
        }
        for _ in 0..REAP_PER_ATTEMPT {
            let Some(&(at, ip)) = self.expires.first().filter(|(at, _)| *at <= now) else {
                break;
            };
            self.expires.remove(&(at, ip));
            self.peers.remove(&ip);
        }
        let previous = self.peers.get(&ip).copied();
        let mut peer = match previous {
            Some((bucket, _)) => {
                bucket.refill(limits.per_ip_micros_per_second, limits.per_ip_burst, now)
            }
            None if self.peers.len() < limits.max_tracked_ips as usize => {
                Bucket::full(limits.per_ip_burst, now)
            }
            None => return false, // Never evict a partially depleted bucket.
        };
        let admitted = peer.credit >= ONE;
        if admitted {
            peer.credit -= ONE;
        } else if idle_ttl.is_none() {
            return false;
        }
        let deficit = u128::from(limits.per_ip_burst) * ONE - peer.credit;
        let nanos = deficit.div_ceil(u128::from(limits.per_ip_micros_per_second));
        // The largest deficit at the smallest rate takes at most 10^11 seconds.
        let refill = Duration::new(
            (nanos / NANOS_PER_SECOND) as u64,
            (nanos % NANOS_PER_SECOND) as u32,
        );
        let Some(expiry) = now.checked_add(refill.max(idle_ttl.unwrap_or_default())) else {
            return false;
        };
        if let Some((_, old)) = previous {
            self.expires.remove(&(old, ip));
        }
        self.peers.insert(ip, (peer, expiry));
        self.expires.insert((expiry, ip));
        if idle_ttl.is_none() {
            self.global.credit -= ONE;
        }
        admitted
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn tcp_attempt_buckets_refill_without_charging_peer_rejections_globally() {
        let limits = TcpAttemptLimits {
            global_per_second: 4,
            global_burst: 2,
            per_ip_per_second: 2,
            per_ip_burst: 1,
            max_tracked_ips: 8,
        };
        let clock = ElapsedClock::lifecycle_driven();
        let limiter = TcpAttemptLimiter::with_clock(limits, clock.clone()).unwrap();
        let a = "192.0.2.1".parse().unwrap();
        let b = "192.0.2.2".parse().unwrap();
        let c = "192.0.2.3".parse().unwrap();
        assert!(limiter.admit(a));
        assert!(!limiter.admit("::ffff:192.0.2.1".parse().unwrap()));
        assert!(limiter.admit(b));
        assert!(!limiter.admit(c));
        tokio::time::advance(Duration::from_millis(249)).await;
        assert!(!limiter.admit(c));
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(limiter.admit(c));
        assert!(!limiter.admit(a));
        tokio::time::advance(Duration::from_millis(250)).await;
        assert!(limiter.admit(a));
        clock.invalidate();
        assert!(!limiter.admit(b));
    }

    #[tokio::test(start_paused = true)]
    async fn tcp_attempt_table_reuses_only_fully_refilled_entries() {
        let limits = TcpAttemptLimits {
            global_per_second: 2,
            global_burst: 4,
            per_ip_per_second: 1,
            per_ip_burst: 2,
            max_tracked_ips: 1,
        };
        let limiter =
            TcpAttemptLimiter::with_clock(limits, ElapsedClock::lifecycle_driven()).unwrap();
        let a = "2001:db8::1".parse().unwrap();
        let b = "2001:db8::2".parse().unwrap();
        assert!(limiter.admit(a));
        tokio::time::advance(Duration::from_millis(500)).await;
        assert!(!limiter.admit(b));
        assert!(limiter.admit(a));
        tokio::time::advance(Duration::from_millis(1499)).await;
        assert!(!limiter.admit(b));
        assert_eq!(limiter.state.lock().unwrap().expires.len(), 1);
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(limiter.admit(b));
        assert!(!limiter.admit(a));
        let state = limiter.state.lock().unwrap();
        assert_eq!(state.peers.len(), 1);
        assert_eq!(state.expires.len(), 1);
    }

    #[test]
    fn shared_attempts_charge_source_and_full_table_denials() {
        let now = Instant::now();
        let limits: TcpFractionalAttemptLimits = TcpAttemptLimits {
            global_per_second: 4,
            global_burst: 3,
            per_ip_per_second: 1,
            per_ip_burst: 1,
            max_tracked_ips: 1,
        }
        .into();
        let ttl = Some(Duration::from_secs(2));
        let mut state = State {
            global: Bucket::full(limits.global_burst, now),
            peers: BTreeMap::new(),
            expires: BTreeSet::new(),
        };
        let a = "192.0.2.1".parse().unwrap();
        let b = "192.0.2.2".parse().unwrap();
        assert!(state.admit(limits, ttl, a, now));
        let denied = now + Duration::from_millis(250);
        assert!(!state.admit(limits, ttl, a, denied));
        assert!(!state.admit(limits, ttl, b, denied));
        assert!(!state.admit(limits, ttl, b, denied));
        assert_eq!(state.global.credit, 0);
        assert_eq!(state.peers.len(), 1);
        assert_eq!(state.expires.len(), 1);
        // A denied source attempt renewed its TTL. Full credit alone cannot
        // remove that entry, and a full-table denial does not track the new IP.
        assert!(!state.admit(limits, ttl, b, now + Duration::from_secs(2)));
        assert!(state.admit(limits, ttl, b, denied + ttl.unwrap()));
        assert!(!state.peers.contains_key(&a));
    }

    #[tokio::test(start_paused = true)]
    async fn fractional_tcp_attempts_refill_at_the_exact_boundary() {
        let a = "192.0.2.1".parse().unwrap();
        let b = "192.0.2.2".parse().unwrap();
        for (global_rate, next_ip, ttl) in [
            (10_000, b, None),
            (1_000_000, a, Some(Duration::from_secs(120))),
        ] {
            let limiter = TcpAttemptLimiter::build(
                TcpFractionalAttemptLimits {
                    global_micros_per_second: global_rate,
                    per_ip_micros_per_second: 10_000,
                    global_burst: 1,
                    per_ip_burst: 1,
                    max_tracked_ips: 2,
                },
                ttl,
                ElapsedClock::lifecycle_driven(),
            )
            .unwrap();
            assert!(limiter.admit(a));
            // Only the globally limited case can poll repeatedly without
            // charging the global token immediately before the boundary.
            if ttl.is_none() {
                tokio::time::advance(Duration::from_nanos(1)).await;
                assert!(!limiter.admit(b));
                tokio::time::advance(Duration::from_nanos(99_999_999_998)).await;
                assert!(!limiter.admit(b));
                tokio::time::advance(Duration::from_nanos(1)).await;
            } else {
                tokio::time::advance(Duration::from_secs(99)).await;
                assert!(!limiter.admit(a));
                assert!(!limiter.admit(b)); // The source rejection spent global credit.
                tokio::time::advance(Duration::from_secs(1)).await;
            }
            assert!(limiter.admit(next_ip));
            assert!(!limiter.admit(b));
        }
    }

    #[test]
    fn fractional_tcp_attempt_table_requires_full_refill_even_after_ttl() {
        let limits = TcpFractionalAttemptLimits {
            global_micros_per_second: 1_000_000,
            per_ip_micros_per_second: 30_000,
            global_burst: 2,
            per_ip_burst: 1,
            max_tracked_ips: 1,
        };
        let limiter = TcpAttemptLimiter::shared_fractional(limits, Duration::from_secs(1)).unwrap();
        let ttl = limiter.idle_ttl;
        let a = "192.0.2.1".parse().unwrap();
        let b = "192.0.2.2".parse().unwrap();
        let mut state = limiter.state.lock().unwrap();
        let now = state.global.at;
        assert!(state.admit(limits, ttl, a, now));
        let last_partial = now + Duration::from_nanos(33_333_333_333);
        assert!(!state.admit(limits, ttl, b, last_partial));
        assert!(state.peers.contains_key(&a));
        assert!(state.admit(limits, ttl, b, last_partial + Duration::from_nanos(1)));
        assert!(!state.peers.contains_key(&a));
    }

    #[test]
    fn tcp_attempt_policy_rejects_partial_or_out_of_range_settings() {
        let valid = TcpAttemptLimits {
            global_per_second: 2,
            global_burst: 4,
            per_ip_per_second: 1,
            per_ip_burst: 2,
            max_tracked_ips: 1,
        };
        for config in [
            TcpAttemptLimits::default(),
            TcpAttemptLimits {
                global_per_second: 100_001,
                ..valid
            },
            TcpAttemptLimits {
                per_ip_per_second: 3,
                ..valid
            },
            TcpAttemptLimits {
                per_ip_burst: 0,
                ..valid
            },
            TcpAttemptLimits {
                max_tracked_ips: 16_385,
                ..valid
            },
        ] {
            assert!(TcpAttemptLimiter::new(config).is_err());
        }
        assert!(TcpAttemptLimiter::new(valid).is_ok());
        assert!(TcpAttemptLimiter::shared(valid, Duration::ZERO).is_err());
        assert!(TcpAttemptLimiter::shared(valid, Duration::from_secs(86_401)).is_err());
    }

    #[test]
    fn fractional_tcp_attempt_policy_validates_both_rate_bounds() {
        let mut limits = TcpFractionalAttemptLimits {
            global_micros_per_second: 100_000_000_000,
            per_ip_micros_per_second: 1,
            global_burst: 100_000,
            per_ip_burst: 100_000,
            max_tracked_ips: 16_384,
        };
        assert!(TcpAttemptLimiter::new_fractional(limits).is_ok());
        limits.global_micros_per_second += 1;
        assert!(TcpAttemptLimiter::new_fractional(limits).is_err());
        limits.global_micros_per_second = 10_000;
        for rate in [0, 10_001] {
            limits.per_ip_micros_per_second = rate;
            assert!(TcpAttemptLimiter::new_fractional(limits).is_err());
        }
    }
}
