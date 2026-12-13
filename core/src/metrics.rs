//! Process-wide counters (bug.md §4 P1, §11.3, §11.4): pool lifecycle, wait
//! times and query statistics. Monotonic atomics, written from the pool and the
//! PHP layer, read by `RsDataBaseConnect::getPoolStats()` and `phpinfo()`.

use once_cell::sync::Lazy;
use parking_lot::RwLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Why the last connection was discarded (bug.md §11.7): error text, never a password.
static LAST_BROKEN: Lazy<RwLock<Option<String>>> = Lazy::new(|| RwLock::new(None));

pub fn set_last_broken(reason: String) {
    *LAST_BROKEN.write() = Some(reason);
}

pub fn last_broken() -> Option<String> {
    LAST_BROKEN.read().clone()
}

#[derive(Debug, Default)]
pub struct Metrics {
    // pool lifecycle
    pub connects: AtomicU64,
    pub connect_errors: AtomicU64,
    pub reconnects: AtomicU64,
    pub validation_failures: AtomicU64,
    pub rollbacks_failed: AtomicU64,
    pub resets_failed: AtomicU64,
    pub dirty_sessions_closed: AtomicU64,
    pub removed_broken: AtomicU64,
    pub removed_expired: AtomicU64,
    pub panics: AtomicU64,
    // acquire
    pub pool_exhausted: AtomicU64,
    pub pool_timeouts: AtomicU64,
    pub waits: AtomicU64,
    pub wait_ms_total: AtomicU64,
    // queries
    pub queries: AtomicU64,
    pub query_errors: AtomicU64,
    pub rows_returned: AtomicU64,
    pub query_ms_total: AtomicU64,
    pub query_ms_max: AtomicU64,
}

static METRICS: Lazy<Metrics> = Lazy::new(Metrics::default);

pub fn metrics() -> &'static Metrics {
    &METRICS
}

/// Plain copy for `phpinfo()` / `getPoolStats()`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub connects: u64,
    pub connect_errors: u64,
    pub reconnects: u64,
    pub validation_failures: u64,
    pub rollbacks_failed: u64,
    pub resets_failed: u64,
    pub dirty_sessions_closed: u64,
    pub removed_broken: u64,
    pub removed_expired: u64,
    pub panics: u64,
    pub pool_exhausted: u64,
    pub pool_timeouts: u64,
    pub waits: u64,
    pub wait_ms_total: u64,
    pub queries: u64,
    pub query_errors: u64,
    pub rows_returned: u64,
    pub query_ms_total: u64,
    pub query_ms_max: u64,
}

impl MetricsSnapshot {
    pub fn collect() -> Self {
        let m = metrics();
        let g = |a: &AtomicU64| a.load(Ordering::Relaxed);
        Self {
            connects: g(&m.connects),
            connect_errors: g(&m.connect_errors),
            reconnects: g(&m.reconnects),
            validation_failures: g(&m.validation_failures),
            rollbacks_failed: g(&m.rollbacks_failed),
            resets_failed: g(&m.resets_failed),
            dirty_sessions_closed: g(&m.dirty_sessions_closed),
            removed_broken: g(&m.removed_broken),
            removed_expired: g(&m.removed_expired),
            panics: g(&m.panics),
            pool_exhausted: g(&m.pool_exhausted),
            pool_timeouts: g(&m.pool_timeouts),
            waits: g(&m.waits),
            wait_ms_total: g(&m.wait_ms_total),
            queries: g(&m.queries),
            query_errors: g(&m.query_errors),
            rows_returned: g(&m.rows_returned),
            query_ms_total: g(&m.query_ms_total),
            query_ms_max: g(&m.query_ms_max),
        }
    }

    pub fn reset() {
        let m = metrics();
        for a in [
            &m.connects,
            &m.connect_errors,
            &m.reconnects,
            &m.validation_failures,
            &m.rollbacks_failed,
            &m.resets_failed,
            &m.dirty_sessions_closed,
            &m.removed_broken,
            &m.removed_expired,
            &m.panics,
            &m.pool_exhausted,
            &m.pool_timeouts,
            &m.waits,
            &m.wait_ms_total,
            &m.queries,
            &m.query_errors,
            &m.rows_returned,
            &m.query_ms_total,
            &m.query_ms_max,
        ] {
            a.store(0, Ordering::Relaxed);
        }
    }
}

/// Record one statement execution (`prepare.rs`): count, duration, rows, errors.
pub fn record_query(elapsed_ms: u64, rows: u64, ok: bool) {
    let m = metrics();
    m.queries.fetch_add(1, Ordering::Relaxed);
    if !ok {
        m.query_errors.fetch_add(1, Ordering::Relaxed);
    }
    m.rows_returned.fetch_add(rows, Ordering::Relaxed);
    m.query_ms_total.fetch_add(elapsed_ms, Ordering::Relaxed);
    m.query_ms_max.fetch_max(elapsed_ms, Ordering::Relaxed);
}
