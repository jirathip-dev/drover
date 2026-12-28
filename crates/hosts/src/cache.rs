use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

const CIRCUIT_OPEN_THRESHOLD: u32 = 3;
const CIRCUIT_BASE_BACKOFF: Duration = Duration::from_secs(30);
const CIRCUIT_MAX_BACKOFF: Duration = Duration::from_secs(120);
const MAX_CACHE_ENTRIES: usize = 256;

static PROCESS_EPOCH: OnceLock<Instant> = OnceLock::new();

pub(crate) fn monotonic_now() -> Duration {
    PROCESS_EPOCH.get_or_init(Instant::now).elapsed()
}

#[derive(Debug, Clone)]
pub struct CacheEntry {
    pub body: String,
    pub etag: Option<String>,
    pub fetched_at: Duration,
    pub fresh_until: Duration,
}

#[derive(Debug, Default)]
struct Inner {
    entries: HashMap<String, CacheEntry>,
    backoff_until: Option<Duration>,
    backoff_reason: Option<String>,
    consecutive_failures: u32,
    circuit_open_until: Option<Duration>,
    cleared_at: Option<Duration>,
}

impl Inner {
    fn backoff(&self, now: Duration) -> Option<(Duration, String)> {
        if let Some(until) = self.backoff_until.filter(|&u| now < u) {
            let reason = self.backoff_reason.clone().unwrap_or_else(|| "rate limited".into());
            return Some((until, reason));
        }
        let until = self.circuit_open_until.filter(|&u| now < u)?;
        Some((until, "circuit breaker open after consecutive host errors".into()))
    }
}

/// Shared per-repo ETag/TTL cache, rate-limit backoff tracker, and circuit breaker.
#[derive(Debug, Default)]
pub struct HostCache {
    inner: Mutex<Inner>,
}

impl HostCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lookup(&self, key: &str, now: Duration) -> CacheLookup {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let entry = g.entries.get(key).cloned();
        if let Some((until, reason)) = g.backoff(now) {
            return CacheLookup::BackedOff {
                until,
                reason,
                stale: entry,
            };
        }
        match entry {
            Some(e) if now < e.fresh_until => CacheLookup::Fresh(e),
            Some(e) => CacheLookup::Stale(e),
            None => CacheLookup::Miss,
        }
    }

    pub(crate) fn backoff_reason(&self, now: Duration) -> Option<String> {
        let g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.backoff(now).map(|(_, reason)| reason)
    }

    pub fn store(&self, key: String, body: String, etag: Option<String>, now: Duration, fresh_ttl: Duration) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.consecutive_failures = 0;
        g.circuit_open_until = None;
        if g.cleared_at.is_some_and(|cleared| now <= cleared) {
            return;
        }
        if g.entries.len() >= MAX_CACHE_ENTRIES && !g.entries.contains_key(&key) {
            if let Some(oldest) = g
                .entries
                .iter()
                .min_by_key(|(_, v)| v.fetched_at)
                .map(|(k, _)| k.clone())
            {
                g.entries.remove(&oldest);
            }
        }
        g.entries.insert(
            key,
            CacheEntry {
                body,
                etag,
                fetched_at: now,
                fresh_until: now + fresh_ttl,
            },
        );
    }

    pub(crate) fn touch_not_modified(&self, key: &str, now: Duration, fresh_ttl: Duration) -> Option<String> {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.consecutive_failures = 0;
        g.circuit_open_until = None;
        let entry = g.entries.get_mut(key)?;
        entry.fetched_at = now;
        entry.fresh_until = now + fresh_ttl;
        Some(entry.body.clone())
    }

    pub(crate) fn record_rate_limit(&self, now: Duration, wait: Duration, reason: String) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        let bounded = wait.clamp(Duration::from_secs(5), Duration::from_secs(300));
        g.backoff_until = Some(now + bounded);
        g.backoff_reason = Some(reason);
    }

    pub(crate) fn record_transport_failure(&self, now: Duration) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.consecutive_failures = g.consecutive_failures.saturating_add(1);
        if g.consecutive_failures >= CIRCUIT_OPEN_THRESHOLD {
            let shift = g.consecutive_failures.saturating_sub(CIRCUIT_OPEN_THRESHOLD).min(3);
            let factor = 1u32.checked_shl(shift).unwrap_or(8);
            let delay = CIRCUIT_BASE_BACKOFF.saturating_mul(factor).min(CIRCUIT_MAX_BACKOFF);
            g.circuit_open_until = Some(now + delay);
        }
    }

    pub(crate) fn invalidate(&self) {
        let mut g = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        g.entries.clear();
        g.cleared_at = Some(monotonic_now());
    }
}

pub enum CacheLookup {
    Fresh(CacheEntry),
    Stale(CacheEntry),
    Miss,
    BackedOff {
        until: Duration,
        reason: String,
        stale: Option<CacheEntry>,
    },
}

static REGISTRY: OnceLock<Mutex<HashMap<String, Arc<HostCache>>>> = OnceLock::new();

#[must_use]
pub(crate) fn shared_cache(key: &str) -> Arc<HostCache> {
    let map = REGISTRY.get_or_init(|| Mutex::new(HashMap::new()));
    let mut g = map.lock().unwrap_or_else(PoisonError::into_inner);
    Arc::clone(g.entry(key.to_string()).or_insert_with(|| Arc::new(HostCache::new())))
}

pub fn invalidate_shared_cache(key: &str) {
    let Some(map) = REGISTRY.get() else { return };
    let cache = {
        let g = map.lock().unwrap_or_else(PoisonError::into_inner);
        g.get(key).cloned()
    };
    if let Some(c) = cache {
        c.invalidate();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn circuit_breaker_opens_after_three_failures_and_resets_on_success() {
        let cache = HostCache::new();
        let now = Duration::from_secs(100);
        cache.store(
            "k".into(),
            "ok".into(),
            Some("\"e1\"".into()),
            now,
            Duration::from_secs(10),
        );
        cache.record_transport_failure(now);
        cache.record_transport_failure(now);
        assert!(matches!(cache.lookup("k", now), CacheLookup::Fresh(_)));
        cache.record_transport_failure(now);
        assert!(matches!(
            cache.lookup("k", now),
            CacheLookup::BackedOff { stale: Some(_), .. }
        ));
        cache.store("k".into(), "ok2".into(), None, now, Duration::from_secs(10));
        assert!(matches!(cache.lookup("k", now), CacheLookup::Fresh(_)));
    }

    #[test]
    fn invalidation_clears_entries() {
        let cache = HostCache::new();
        let now = Duration::from_secs(100);
        cache.store("k".into(), "v".into(), None, now, Duration::from_secs(60));
        cache.invalidate();
        assert!(matches!(cache.lookup("k", now), CacheLookup::Miss));
    }

    #[test]
    fn an_answer_asked_for_before_the_cache_was_cleared_is_not_kept() {
        let cache = HostCache::new();
        let asked = monotonic_now();
        cache.invalidate();
        cache.store("k".into(), "old".into(), None, asked, Duration::from_secs(60));
        assert!(matches!(cache.lookup("k", asked), CacheLookup::Miss));
        let later = monotonic_now() + Duration::from_secs(1);
        cache.store("k".into(), "new".into(), None, later, Duration::from_secs(60));
        assert!(matches!(cache.lookup("k", later), CacheLookup::Fresh(e) if e.body == "new"));
    }
}
