//! Retrying a request that failed for a reason that may pass.
//!
//! Backoff uses randomized equal jitter (`[base/2, base]`) so parallel sub-agents hitting a rate
//! limit at the same time do not wake up on the same millisecond and stampede the endpoint again.

use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use crate::{Delta, DeltaSink, LlmError, Provider, Request, Response};

const MAX_ATTEMPTS: u32 = 5;
const LONGEST_WAIT: Duration = Duration::from_secs(60);
const RETRY_AFTER_JITTER_MS: u64 = 250;

/// Told to the caller before each wait, so the user can see why nothing is happening.
#[derive(Clone, Debug, PartialEq)]
pub struct RetryNotice {
    /// The attempt about to be made, counting the first as 1.
    pub attempt: u32,
    pub wait: Duration,
    pub reason: String,
}

/// Sends `request`, trying again after rate limits, provider failures and dropped connections.
///
/// A request that already delivered text or tool input is not retried: the caller has shown that
/// output, and a second attempt would produce a different answer under it.
pub async fn stream_with_retry(
    provider: &dyn Provider,
    request: &Request,
    deltas: DeltaSink<'_>,
    notify: &(dyn Fn(RetryNotice) + Send + Sync),
) -> Result<Response, LlmError> {
    let mut attempt = 1;
    loop {
        let delivered = std::sync::atomic::AtomicBool::new(false);
        let watch = |delta: Delta| {
            delivered.store(true, Ordering::Relaxed);
            deltas(delta);
        };
        match provider.stream(request, &watch).await {
            Ok(response) => return Ok(response),
            Err(error) => {
                let delivered = delivered.load(Ordering::Relaxed);
                if !error.retryable() || delivered || attempt >= MAX_ATTEMPTS {
                    return Err(error);
                }
                let unit = jitter_unit();
                let wait = match error.retry_after {
                    Some(hint) => retry_after_with_jitter(hint, unit),
                    None => backoff_with_jitter(attempt, unit),
                };
                attempt += 1;
                notify(RetryNotice { attempt, wait, reason: error.message });
                tokio::time::sleep(wait).await;
            }
        }
    }
}

fn base_backoff(attempt: u32) -> Duration {
    Duration::from_secs(1 << attempt.saturating_sub(1).min(5)).min(LONGEST_WAIT)
}

/// Equal jitter in `[base / 2, base]`, capped at [`LONGEST_WAIT`]. `unit` is in `[0.0, 1.0)`.
fn backoff_with_jitter(attempt: u32, unit: f64) -> Duration {
    let base_ms = base_backoff(attempt).as_millis() as u64;
    let half = base_ms / 2;
    let spread = ((base_ms - half) as f64 * unit.clamp(0.0, 1.0)) as u64;
    Duration::from_millis(half + spread).min(LONGEST_WAIT)
}

/// Honors a server's `Retry-After` / `retry-after-ms` hint, adding a small positive spread when
/// non-zero so parallel sub-agents with identical hints do not collide.
fn retry_after_with_jitter(hint: Duration, unit: f64) -> Duration {
    if hint.is_zero() {
        return Duration::ZERO;
    }
    let extra = Duration::from_millis((RETRY_AFTER_JITTER_MS as f64 * unit.clamp(0.0, 1.0)) as u64);
    hint.saturating_add(extra).min(LONGEST_WAIT)
}

/// Uniform-ish value in `[0.0, 1.0)` from std's per-call random hash seed plus a monotonic counter.
fn jitter_unit() -> f64 {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u64(n);
    hasher.write_u64(nanos);
    // Use the upper 53 bits for an exact f64 mantissa in [0.0, 1.0).
    let bits = hasher.finish() >> 11;
    (bits as f64) / ((1u64 << 53) as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base_waits_double_and_equal_jitter_stays_within_bounds() {
        assert_eq!(base_backoff(1), Duration::from_secs(1));
        assert_eq!(base_backoff(2), Duration::from_secs(2));
        assert_eq!(base_backoff(4), Duration::from_secs(8));

        assert_eq!(backoff_with_jitter(1, 0.0), Duration::from_millis(500));
        assert_eq!(backoff_with_jitter(1, 0.5), Duration::from_millis(750));
        assert_eq!(backoff_with_jitter(1, 1.0), Duration::from_millis(1000));
        assert_eq!(backoff_with_jitter(4, 0.0), Duration::from_secs(4));
        assert_eq!(backoff_with_jitter(4, 1.0), Duration::from_secs(8));
    }

    #[test]
    fn retry_after_respects_zero_cap_and_adds_small_spread() {
        assert_eq!(retry_after_with_jitter(Duration::ZERO, 0.9), Duration::ZERO);
        let spread = retry_after_with_jitter(Duration::from_secs(2), 0.5);
        assert!(spread >= Duration::from_secs(2) && spread <= Duration::from_millis(2250));
        assert_eq!(retry_after_with_jitter(Duration::from_secs(120), 0.9), LONGEST_WAIT);
    }

    #[test]
    fn jitter_spreads_parallel_retries() {
        let samples: std::collections::HashSet<u64> = (0..16).map(|_| (jitter_unit() * 1_000_000.0) as u64).collect();
        assert!(samples.len() > 8, "expected varied jitter samples, got {samples:?}");
    }
}
