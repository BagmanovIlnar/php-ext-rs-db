//! Process-local connection pool and lease registry.
//!
//! Persistent leases are shared across the process. With `wait_when_exhausted`
//! (the PHP layer sets it for ZTS builds), an exhausted pool makes waiters join
//! a per-DSN FIFO queue and block until a slot is freed or `pool_wait_timeout_ms`
//! elapses ([`Error::PoolTimeout`]); otherwise [`Error::PoolExhausted`] is
//! returned immediately.
//!
//! # Locking rules
//!
//! The registry mutex protects **bookkeeping only**. Every operation that talks to
//! the network (connect, ping, rollback, session reset, query execution, close)
//! runs *outside* the lock: the physical connection is taken out of its slot for
//! the duration and put back afterwards (generation-checked), so concurrent PHP
//! threads never serialise on each other's queries.

pub mod slot;

use crate::config::{GlobalConfig, SessionResetMode};
use crate::driver::DatabaseConnection;
use crate::dsn::{DriverKind, Dsn};
use crate::error::Error;
use crate::metrics::metrics;
use crate::pool::slot::{ConnectionSlot, SlotStatus};
use once_cell::sync::Lazy;
use parking_lot::{Condvar, Mutex};
use std::collections::{HashMap, VecDeque};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// Upper bound for "rescan the pool" retries within one acquire (see
/// [`TakeFree::Retry`]); effectively never reached in practice.
const ACQUIRE_ATTEMPTS: usize = 8;

/// Handle identifying one leased connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseHandle {
    pub slot_id: u64,
    pub generation: u64,
    pub persistent: bool,
    pub canonical_key: String,
    pub masked_address: String,
    pub driver: DriverKind,
}

/// One row for `getConnections()` diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionSnapshot {
    pub address: String,
    pub status: String,
    pub persistent: bool,
    pub driver: String,
    pub idle_ms: Option<u64>,
}

struct DsnPool {
    slots: Vec<ConnectionSlot>,
    /// FIFO of waiter ids (ZTS). Empty on NTS in practice.
    waiters: VecDeque<u64>,
    next_waiter_id: u64,
}

impl DsnPool {
    fn new() -> Self {
        Self {
            slots: Vec::new(),
            waiters: VecDeque::new(),
            next_waiter_id: 1,
        }
    }

    fn active_count(&self) -> usize {
        self.slots
            .iter()
            .filter(|s| s.status != SlotStatus::Broken)
            .count()
    }

    fn remove_waiter(&mut self, waiter_id: u64) {
        self.waiters.retain(|&id| id != waiter_id);
    }
}

struct RegistryInner {
    owner_pid: u32,
    pools: HashMap<String, DsnPool>,
    /// Non-persistent leases keyed by slot id.
    detached: HashMap<u64, ConnectionSlot>,
    next_id: u64,
}

impl RegistryInner {
    fn new() -> Self {
        Self {
            owner_pid: std::process::id(),
            pools: HashMap::new(),
            detached: HashMap::new(),
            next_id: 1,
        }
    }

    fn ensure_pid(&mut self) {
        let pid = std::process::id();
        if pid != self.owner_pid {
            // After fork: abandon the inherited handles *without* closing them,
            // so the parent's sessions stay intact. Leaking the sockets in the
            // (usually short-lived) child is the safe trade-off; the registry
            // starts empty and the child opens its own connections on demand.
            for (_, pool) in self.pools.drain() {
                for mut slot in pool.slots {
                    if let Some(c) = slot.connection.take() {
                        std::mem::forget(c);
                    }
                }
            }
            for (_, mut slot) in self.detached.drain() {
                if let Some(c) = slot.connection.take() {
                    std::mem::forget(c);
                }
            }
            self.owner_pid = pid;
        }
    }

    fn alloc_id(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    /// Find a persistent slot by id (slots are always addressed by id, never by
    /// vector position: positions shift when slots are removed concurrently).
    fn slot_mut(&mut self, slot_id: u64) -> Option<&mut ConnectionSlot> {
        self.pools
            .values_mut()
            .find_map(|pool| pool.slots.iter_mut().find(|s| s.id == slot_id))
    }

    /// Atomically (check generation +) remove a persistent slot and return its
    /// connection so it can be closed outside the registry lock.
    /// `None` when the slot is gone or serves a newer lease (stale handle).
    fn take_broken_persistent(
        &mut self,
        lease: &LeaseHandle,
    ) -> Option<Option<DatabaseConnection>> {
        for pool in self.pools.values_mut() {
            let Some(pos) = pool.slots.iter().position(|s| s.id == lease.slot_id) else {
                continue;
            };
            if pool.slots[pos].lease_generation != lease.generation {
                return None; // stale handle: the slot serves another lease now
            }
            let mut slot = pool.slots.remove(pos);
            let conn = slot.connection.take();
            self.prune_empty();
            return Some(conn);
        }
        None
    }

    /// Drop the DSN entries with nothing left: every removal path calls it, so
    /// a process meeting many DSNs (one per tenant) does not keep their empty
    /// pools — nor pay for them in `slot_mut`'s scan.
    fn prune_empty(&mut self) {
        self.pools
            .retain(|_, p| !p.slots.is_empty() || !p.waiters.is_empty());
    }

    fn apply_persistent_timeouts(&mut self) -> Vec<DatabaseConnection> {
        let timeout_s = GlobalConfig::get().persistent_timeout_s;
        let mut closed = Vec::new();
        if timeout_s == 0 {
            return closed;
        }
        for pool in self.pools.values_mut() {
            let mut i = 0;
            while i < pool.slots.len() {
                let expired = pool.slots[i].status == SlotStatus::Free
                    && pool.slots[i].last_used.elapsed().as_secs() >= timeout_s;
                if expired {
                    let mut slot = pool.slots.remove(i);
                    if let Some(c) = slot.connection.take() {
                        metrics().removed_expired.fetch_add(1, Ordering::Relaxed);
                        closed.push(c);
                    }
                } else {
                    i += 1;
                }
            }
        }
        self.prune_empty();
        closed
    }
}

static REGISTRY: Lazy<(Mutex<RegistryInner>, Condvar)> =
    Lazy::new(|| (Mutex::new(RegistryInner::new()), Condvar::new()));

fn with_registry<F, R>(f: F) -> R
where
    F: FnOnce(&mut RegistryInner) -> R,
{
    let (lock, _) = &*REGISTRY;
    let mut guard = lock.lock();
    guard.ensure_pid();
    let expired = guard.apply_persistent_timeouts();
    let r = f(&mut guard);
    drop(guard);
    if !expired.is_empty() {
        for c in expired {
            c.close();
        }
        notify_waiters();
    }
    r
}

/// Wake every waiter. The condition variable is shared by all pools, so a
/// single `notify_one` could wake a waiter of an unrelated DSN and leave the
/// intended FIFO head asleep until its timeout (missed wakeup).
fn notify_waiters() {
    let (_, cvar) = &*REGISTRY;
    cvar.notify_all();
}

/// True when this caller may take or create a persistent slot.
///
/// If the FIFO is empty, anyone may acquire. If waiters exist, only the head
/// waiter (matched by `my_waiter`) may proceed.
fn may_acquire(pool: &DsnPool, my_waiter: Option<u64>) -> bool {
    match pool.waiters.front() {
        None => true,
        Some(&head) => my_waiter == Some(head),
    }
}

/// Build the lease handle from a just-leased slot (`touch_busy` already applied).
fn lease_from_slot(slot: &ConnectionSlot) -> LeaseHandle {
    LeaseHandle {
        slot_id: slot.id,
        generation: slot.lease_generation,
        persistent: true,
        canonical_key: slot.canonical_key.clone(),
        masked_address: slot.masked_address.clone(),
        driver: slot_driver(slot),
    }
}

fn slot_driver(slot: &ConnectionSlot) -> DriverKind {
    slot.connection
        .as_ref()
        .map(|c| c.driver_kind())
        .or_else(|| slot.stored_dsn.as_ref().map(|d| d.driver))
        .unwrap_or(DriverKind::Pg)
}

/// Acquire a lease for the given DSN string.
pub fn acquire(dsn_str: &str, persistent: bool) -> Result<LeaseHandle, Error> {
    let dsn = Dsn::parse(dsn_str)?;
    let canonical_key = dsn.canonical_key();
    let masked = dsn.masked_address();

    if !persistent {
        let driver = dsn.driver_kind();
        // Connect outside the registry lock. Counted like pooled connects
        // (non-persistent connections are never pooled, so no limit applies).
        let conn = match crate::driver::connect(&dsn) {
            Ok(c) => {
                metrics().connects.fetch_add(1, Ordering::Relaxed);
                c
            }
            Err(e) => {
                metrics().connect_errors.fetch_add(1, Ordering::Relaxed);
                return Err(e);
            }
        };
        return with_registry(|reg| {
            let id = reg.alloc_id();
            let mut slot =
                ConnectionSlot::new_reserved(id, false, masked.clone(), canonical_key.clone());
            slot.connection = Some(conn);
            slot.stored_dsn = Some(dsn);
            slot.touch_busy();
            let gen = slot.lease_generation;
            reg.detached.insert(id, slot);
            Ok(LeaseHandle {
                slot_id: id,
                generation: gen,
                persistent: false,
                canonical_key,
                masked_address: masked,
                driver,
            })
        });
    }

    if GlobalConfig::get().wait_when_exhausted {
        acquire_persistent_zts(dsn, canonical_key, masked)
    } else {
        acquire_persistent_nts(dsn, canonical_key, masked)
    }
}

fn acquire_persistent_nts(
    dsn: Dsn,
    canonical_key: String,
    masked: String,
) -> Result<LeaseHandle, Error> {
    let r = acquire_persistent_nts_inner(dsn, canonical_key, masked);
    if matches!(r, Err(Error::PoolExhausted)) {
        metrics().pool_exhausted.fetch_add(1, Ordering::Relaxed);
    }
    r
}

fn acquire_persistent_nts_inner(
    dsn: Dsn,
    canonical_key: String,
    masked: String,
) -> Result<LeaseHandle, Error> {
    for _ in 0..ACQUIRE_ATTEMPTS {
        match try_take_free_persistent(&canonical_key, None)? {
            TakeFree::Leased(handle) => return Ok(handle),
            TakeFree::None => {}
            // The candidate slot died during idle validation; rescan.
            TakeFree::Retry => continue,
        }

        let slot_id = reserve_persistent_slot(&canonical_key, &masked, &dsn, None)?;
        return finish_new_persistent(&dsn, &canonical_key, slot_id);
    }
    Err(Error::PoolExhausted)
}

fn acquire_persistent_zts(
    dsn: Dsn,
    canonical_key: String,
    masked: String,
) -> Result<LeaseHandle, Error> {
    let timeout_ms = GlobalConfig::get().pool_wait_timeout_ms;
    let started = Instant::now();
    // None: the timeout does not fit the clock (a huge INI value) — wait indefinitely.
    let deadline = started.checked_add(Duration::from_millis(timeout_ms));
    let mut my_waiter: Option<u64> = None;

    let mut attempts = 0;
    loop {
        match try_take_free_persistent(&canonical_key, my_waiter) {
            Ok(TakeFree::Leased(handle)) => {
                finish_waiter(&canonical_key, my_waiter);
                if my_waiter.is_some() {
                    record_wait(&started, false); // only a real wait counts
                }
                return Ok(handle);
            }
            Ok(TakeFree::Retry) => {
                attempts += 1;
                if attempts >= ACQUIRE_ATTEMPTS {
                    finish_waiter(&canonical_key, my_waiter);
                    metrics().pool_exhausted.fetch_add(1, Ordering::Relaxed);
                    return Err(Error::PoolExhausted);
                }
                continue;
            }
            Ok(TakeFree::None) => {}
            Err(e) => {
                finish_waiter(&canonical_key, my_waiter);
                return Err(e);
            }
        }

        match reserve_persistent_slot(&canonical_key, &masked, &dsn, my_waiter) {
            Ok(slot_id) => {
                let result = finish_new_persistent(&dsn, &canonical_key, slot_id);
                finish_waiter(&canonical_key, my_waiter);
                if my_waiter.is_some() {
                    record_wait(&started, false); // only a real wait counts
                }
                return result;
            }
            Err(Error::PoolExhausted) => {}
            Err(e) => {
                finish_waiter(&canonical_key, my_waiter);
                return Err(e);
            }
        }

        let (lock, cvar) = &*REGISTRY;
        let mut guard = lock.lock();
        guard.ensure_pid();
        let expired = guard.apply_persistent_timeouts();
        if !expired.is_empty() {
            drop(guard);
            for c in expired {
                c.close();
            }
            notify_waiters();
            guard = lock.lock();
        }

        let pool = guard
            .pools
            .entry(canonical_key.clone())
            .or_insert_with(DsnPool::new);

        let wid = match my_waiter {
            Some(id) => id,
            None => {
                let id = pool.next_waiter_id;
                pool.next_waiter_id = pool.next_waiter_id.saturating_add(1);
                pool.waiters.push_back(id);
                my_waiter = Some(id);
                id
            }
        };

        // No deadline that fits the clock: a year per wait, re-armed by the loop.
        let remaining = deadline.map_or(Duration::from_secs(365 * 86400), |d| {
            d.saturating_duration_since(Instant::now())
        });
        if remaining.is_zero() {
            pool.remove_waiter(wid);
            drop(guard);
            notify_waiters();
            record_wait(&started, true);
            return Err(Error::PoolTimeout);
        }

        // Head of FIFO and a free / creatable slot: drop lock and retry.
        if pool.waiters.front() == Some(&wid) {
            let max = GlobalConfig::get().max_connections_per_process;
            let can_progress = pool.slots.iter().any(|s| s.status == SlotStatus::Free)
                || pool.active_count() < max;
            if can_progress {
                drop(guard);
                continue;
            }
        }

        let timed_out = cvar.wait_for(&mut guard, remaining).timed_out();
        if timed_out {
            // A timed-out head must not leave the next waiter asleep: it may
            // have gone back to sleep after seeing the old head.
            if let Some(pool) = guard.pools.get_mut(&canonical_key) {
                pool.remove_waiter(wid);
            }
            drop(guard);
            notify_waiters();
            record_wait(&started, true);
            return Err(Error::PoolTimeout);
        }
    }
}

fn record_wait(started: &Instant, timed_out: bool) {
    let m = metrics();
    m.waits.fetch_add(1, Ordering::Relaxed);
    m.wait_ms_total
        .fetch_add(started.elapsed().as_millis() as u64, Ordering::Relaxed);
    if timed_out {
        m.pool_timeouts.fetch_add(1, Ordering::Relaxed);
    }
}

fn finish_waiter(canonical_key: &str, my_waiter: Option<u64>) {
    let Some(wid) = my_waiter else {
        return;
    };
    with_registry(|reg| {
        if let Some(pool) = reg.pools.get_mut(canonical_key) {
            pool.remove_waiter(wid);
        }
    });
    notify_waiters();
}

/// Reserve a fresh persistent slot (status `Connecting`, no connection yet) and
/// return its **slot id**. The physical connect happens afterwards, outside the
/// registry lock, in [`finish_new_persistent`].
fn reserve_persistent_slot(
    canonical_key: &str,
    masked: &str,
    dsn: &Dsn,
    my_waiter: Option<u64>,
) -> Result<u64, Error> {
    with_registry(|reg| {
        let cfg = GlobalConfig::get();
        // Slot ids are process-global: slots are looked up by id across pools
        // (`slot_mut`), so per-pool counters would hand one DSN another DSN's
        // connection.
        let slot_id = reg.alloc_id();
        let pool = reg
            .pools
            .entry(canonical_key.to_string())
            .or_insert_with(DsnPool::new);

        if !may_acquire(pool, my_waiter) {
            return Err(Error::PoolExhausted);
        }

        let active = pool.active_count();
        if active >= cfg.max_connections_per_process {
            return Err(Error::PoolExhausted);
        }

        let mut slot = ConnectionSlot::new_reserved(
            slot_id,
            true,
            masked.to_string(),
            canonical_key.to_string(),
        );
        slot.stored_dsn = Some(dsn.clone());
        pool.slots.push(slot);
        Ok(slot_id)
    })
}

/// Connect and lease the reserved slot in one final critical section. The
/// connect itself runs outside the lock; on any kind of registry change in
/// between (fork / shutdown) the reservation is gone and an error is returned.
fn finish_new_persistent(dsn: &Dsn, key: &str, slot_id: u64) -> Result<LeaseHandle, Error> {
    // Physical connect outside the registry lock.
    let connect_result = crate::driver::connect(dsn);
    match &connect_result {
        Ok(_) => metrics().connects.fetch_add(1, Ordering::Relaxed),
        Err(_) => metrics().connect_errors.fetch_add(1, Ordering::Relaxed),
    };

    // Single-use, immediately matched; boxing the connection would add noise.
    #[allow(clippy::large_enum_variant)]
    enum Out {
        Leased(LeaseHandle),
        Failed(Error),
        Gone(Result<DatabaseConnection, Error>),
    }

    let out = with_registry(|reg| {
        let Some(pool) = reg.pools.get_mut(key) else {
            return Out::Gone(connect_result);
        };
        let Some(pos) = pool.slots.iter().position(|s| s.id == slot_id) else {
            return Out::Gone(connect_result);
        };
        match connect_result {
            Ok(conn) => {
                let slot = &mut pool.slots[pos];
                debug_assert_eq!(slot.status, SlotStatus::Connecting);
                slot.connection = Some(conn);
                slot.stored_dsn = Some(dsn.clone());
                slot.touch_busy();
                Out::Leased(lease_from_slot(slot))
            }
            Err(e) => {
                pool.slots.remove(pos);
                reg.prune_empty();
                Out::Failed(e)
            }
        }
    });

    match out {
        Out::Leased(handle) => Ok(handle),
        Out::Failed(e) => {
            // Capacity freed: wake waiters of this DSN (ZTS).
            notify_waiters();
            Err(e)
        }
        Out::Gone(Ok(conn)) => {
            conn.close();
            Err(Error::Internal(
                "pool registry changed during connect (fork or shutdown?)".into(),
            ))
        }
        Out::Gone(Err(e)) => Err(e),
    }
}

/// Outcome of scanning the pool for a free persistent slot.
enum TakeFree {
    /// A free slot was leased to us.
    Leased(LeaseHandle),
    /// No free slot (or we are not the FIFO head).
    None,
    /// The candidate slot was removed during idle validation; rescan.
    Retry,
}

/// Take (and possibly revalidate) a free persistent slot.
///
/// Idle validation (`idle_validate_ms`) marks the slot `Validating` and runs
/// ping / reconnect **outside** the registry lock, then leases it in a second
/// critical section (checked by slot id, not by vector position).
fn try_take_free_persistent(
    canonical_key: &str,
    my_waiter: Option<u64>,
) -> Result<TakeFree, Error> {
    #[allow(clippy::large_enum_variant)]
    enum Pick {
        None,
        Leased(LeaseHandle),
        Validate {
            slot_id: u64,
            conn: Option<DatabaseConnection>,
            dsn: Option<Dsn>,
        },
    }

    let pick = with_registry(|reg| {
        let Some(pool) = reg.pools.get_mut(canonical_key) else {
            return Pick::None;
        };
        if !may_acquire(pool, my_waiter) {
            return Pick::None;
        }
        let Some(slot) = pool.slots.iter_mut().find(|s| s.status == SlotStatus::Free) else {
            return Pick::None;
        };
        let cfg = GlobalConfig::get();
        let idle_ms = slot.last_used.elapsed().as_millis() as u64;
        if cfg.idle_validate_ms > 0 && idle_ms > cfg.idle_validate_ms {
            slot.status = SlotStatus::Validating;
            let conn = slot.connection.take();
            let dsn = slot.stored_dsn.clone();
            Pick::Validate {
                slot_id: slot.id,
                conn,
                dsn,
            }
        } else {
            slot.touch_busy();
            Pick::Leased(lease_from_slot(slot))
        }
    });

    match pick {
        Pick::None => Ok(TakeFree::None),
        Pick::Leased(handle) => Ok(TakeFree::Leased(handle)),
        Pick::Validate { slot_id, conn, dsn } => {
            let Some(dsn) = dsn else {
                // Reserved slot without a stored DSN cannot be reconnected.
                let conn = remove_persistent_by_id(canonical_key, slot_id)
                    .and_then(|mut slot| slot.connection.take());
                if let Some(c) = conn {
                    c.close();
                }
                notify_waiters();
                return Err(Error::Connection("idle connection invalid".into()));
            };

            // Ping / reconnect outside the registry lock.
            let validated = match catch_unwind(AssertUnwindSafe(|| ensure_alive(conn, &dsn))) {
                Ok(v) => v,
                Err(payload) => {
                    remove_persistent_by_id(canonical_key, slot_id);
                    notify_waiters();
                    std::panic::resume_unwind(payload);
                }
            };

            #[allow(clippy::large_enum_variant)]
            enum Final {
                Leased(LeaseHandle),
                Failed(Error),
                Gone(Result<DatabaseConnection, Error>),
            }

            let final_state = with_registry(|reg| {
                let Some(pool) = reg.pools.get_mut(canonical_key) else {
                    return Final::Gone(validated);
                };
                let Some(pos) = pool.slots.iter().position(|s| s.id == slot_id) else {
                    return Final::Gone(validated);
                };
                match validated {
                    Ok(conn) => {
                        let slot = &mut pool.slots[pos];
                        if slot.status != SlotStatus::Validating {
                            return Final::Gone(Ok(conn));
                        }
                        slot.connection = Some(conn);
                        slot.touch_busy();
                        Final::Leased(lease_from_slot(slot))
                    }
                    Err(e) => {
                        pool.slots.remove(pos);
                        metrics()
                            .validation_failures
                            .fetch_add(1, Ordering::Relaxed);
                        Final::Failed(e)
                    }
                }
            });

            match final_state {
                Final::Leased(handle) => Ok(TakeFree::Leased(handle)),
                Final::Failed(e) => {
                    notify_waiters();
                    Err(e)
                }
                Final::Gone(Ok(conn)) => {
                    conn.close();
                    Ok(TakeFree::Retry)
                }
                Final::Gone(Err(e)) => Err(e),
            }
        }
    }
}

/// Return a live connection: ping the existing one first, transparently
/// reconnect when the ping fails.
fn ensure_alive(conn: Option<DatabaseConnection>, dsn: &Dsn) -> Result<DatabaseConnection, Error> {
    let Some(mut c) = conn else {
        return crate::driver::connect(dsn);
    };
    if c.ping().unwrap_or(false) {
        return Ok(c);
    }
    // Dead idle connection: replace it transparently (counted as a reconnect).
    c.close();
    let r = crate::driver::connect(dsn);
    if r.is_ok() {
        // A physical connect like any other (`connects` counts them all).
        metrics().connects.fetch_add(1, Ordering::Relaxed);
        metrics().reconnects.fetch_add(1, Ordering::Relaxed);
    }
    r
}

/// Remove a persistent slot by id (fork/shutdown-safe no-op when missing) and
/// return the whole slot so its connection can be closed by the caller.
fn remove_persistent_by_id(canonical_key: &str, slot_id: u64) -> Option<ConnectionSlot> {
    with_registry(|reg| {
        let pool = reg.pools.get_mut(canonical_key)?;
        let pos = pool.slots.iter().position(|s| s.id == slot_id)?;
        Some(pool.slots.remove(pos))
    })
}

/// Return a lease to the pool (persistent) or close the connection
/// (non-persistent). Broken persistent slots are removed from the pool so they
/// cannot accumulate. Rollback and session reset run outside the registry lock.
pub fn release(lease: LeaseHandle, broken: bool) {
    if lease.persistent {
        release_persistent(lease, broken);
    } else {
        release_detached(lease, broken);
    }
}

fn release_detached(lease: LeaseHandle, broken: bool) {
    let conn = with_registry(|reg| {
        let mut slot = reg.detached.remove(&lease.slot_id)?;
        if slot.lease_generation != lease.generation {
            // Stale handle racing a newer lease of the same slot: put it back.
            reg.detached.insert(lease.slot_id, slot);
            return None;
        }
        if broken {
            slot.mark_broken();
        }
        slot.connection.take()
    });
    if let Some(mut c) = conn {
        if !broken {
            let _ = c.rollback();
        }
        c.close();
    }
}

fn release_persistent(lease: LeaseHandle, broken: bool) {
    if broken {
        // Remove the slot entirely (broken slots must not accumulate) and close
        // the connection outside the lock.
        let conn = with_registry(|reg| reg.take_broken_persistent(&lease));
        if let Some(c) = conn.flatten() {
            c.close();
            metrics().removed_broken.fetch_add(1, Ordering::Relaxed);
        }
        notify_waiters();
        return;
    }

    // Phase 1: take the connection out; the slot stays Busy so nobody else can
    // lease it while we finalise outside the lock.
    let extracted = with_registry(|reg| {
        reg.slot_mut(lease.slot_id).and_then(|slot| {
            if slot.lease_generation != lease.generation || slot.status != SlotStatus::Busy {
                None // stale or duplicate release
            } else {
                slot.connection.take()
            }
        })
    });
    let Some(mut conn) = extracted else {
        return;
    };

    // Phase 2 (outside the lock): rollback + session reset. The reasons are
    // counted (bug.md §4 P1): a connection that fails either is dropped, so
    // "why do connections keep getting recreated" is answerable from stats.
    let cfg = GlobalConfig::get();
    let m = metrics();
    // Reuse or close is the code's decision (`getInstance($dsn, $persistent)`):
    // here a reused connection is only cleaned, never second-guessed. A panic
    // in the driver must still reach phase 3: a slot left Busy without a
    // connection would never be leased again (two of them exhaust a limit of 2).
    let outcome = catch_unwind(AssertUnwindSafe(|| -> bool {
        if conn.rollback().is_ok() {
            if cfg.session_reset != SessionResetMode::Off && !conn.session_reusable() {
                // The application altered Oracle session state RESET_PACKAGE cannot
                // undo (ALTER SESSION, SET ROLE): only this connection is closed,
                // the rest of the pool keeps reusing (bug.md §5.1).
                m.dirty_sessions_closed.fetch_add(1, Ordering::Relaxed);
                false
            } else if cfg.session_reset == SessionResetMode::Off
                || conn.discard_session(cfg.session_reset).is_ok()
            {
                true
            } else {
                m.resets_failed.fetch_add(1, Ordering::Relaxed);
                false
            }
        } else {
            m.rollbacks_failed.fetch_add(1, Ordering::Relaxed);
            false
        }
    }));
    let healthy = match &outcome {
        Ok(h) => *h,
        Err(_) => {
            m.panics.fetch_add(1, Ordering::Relaxed);
            false
        }
    };

    // Phase 3: put the connection back as Free, or drop the slot when the
    // connection turned out unhealthy. A connection that cannot go back is
    // returned out of the closure: it is dropped (closed — for Oracle a network
    // call) *outside* the registry lock, like everywhere else.
    let (freed_capacity, leftover) = with_registry(|reg| {
        for pool in reg.pools.values_mut() {
            let Some(pos) = pool.slots.iter().position(|s| s.id == lease.slot_id) else {
                continue;
            };
            let slot = &mut pool.slots[pos];
            if slot.lease_generation != lease.generation
                || slot.status != SlotStatus::Busy
                || slot.connection.is_some()
            {
                return (false, Some(conn)); // registry moved on
            }
            if healthy {
                slot.connection = Some(conn);
                slot.mark_free();
            } else {
                pool.slots.remove(pos);
                reg.prune_empty();
                return (true, Some(conn));
            }
            return (true, None);
        }
        (false, Some(conn))
    });
    drop(leftover);
    if freed_capacity {
        notify_waiters();
    }
    if let Err(payload) = outcome {
        std::panic::resume_unwind(payload);
    }
}

/// Diagnostic snapshot of connections in this process.
pub fn connection_snapshots() -> Vec<ConnectionSnapshot> {
    with_registry(|reg| {
        let mut out = Vec::new();
        for pool in reg.pools.values() {
            for slot in &pool.slots {
                out.push(snapshot_from_slot(slot));
            }
        }
        for slot in reg.detached.values() {
            out.push(snapshot_from_slot(slot));
        }
        out
    })
}

fn snapshot_from_slot(slot: &ConnectionSlot) -> ConnectionSnapshot {
    let status = match slot.status {
        SlotStatus::Busy => "busy",
        SlotStatus::Free => "free",
        SlotStatus::Connecting => "connecting",
        SlotStatus::Validating => "validating",
        SlotStatus::Broken => "broken",
    };
    let driver = slot
        .connection
        .as_ref()
        .map(|c| c.driver_kind())
        .or_else(|| slot.stored_dsn.as_ref().map(|d| d.driver))
        .map(|d| d.as_str().to_string())
        .unwrap_or_else(|| "unknown".into());
    ConnectionSnapshot {
        address: slot.masked_address.clone(),
        status: status.into(),
        persistent: slot.persistent,
        driver,
        idle_ms: if slot.status == SlotStatus::Free {
            Some(slot.idle_ms())
        } else {
            None
        },
    }
}

/// Run a closure against the leased physical connection (generation-checked).
///
/// The connection is taken out of the registry for the duration of `f`, so a
/// long query never holds the registry lock (other threads can use their own
/// connections in parallel). When `f` panics the connection is closed and its
/// slot removed (its state is unknown), then the panic is re-thrown.
pub fn with_connection<F, R>(lease: &LeaseHandle, f: F) -> Result<R, Error>
where
    F: FnOnce(&mut DatabaseConnection) -> R,
{
    #[allow(clippy::large_enum_variant)]
    enum Found {
        Missing,
        Stale,
        Took(Option<DatabaseConnection>),
    }

    // Phase 1: locate the slot and extract the connection.
    let found = with_registry(|reg| {
        if !lease.persistent {
            match reg.detached.get_mut(&lease.slot_id) {
                None => Found::Missing,
                Some(slot) => {
                    if slot.lease_generation != lease.generation {
                        Found::Stale
                    } else {
                        Found::Took(slot.connection.take())
                    }
                }
            }
        } else {
            match reg.slot_mut(lease.slot_id) {
                None => Found::Missing,
                Some(slot) => {
                    if slot.lease_generation != lease.generation {
                        Found::Stale
                    } else {
                        Found::Took(slot.connection.take())
                    }
                }
            }
        }
    });

    let mut conn = match found {
        Found::Missing => return Err(Error::Connection("lease not found".into())),
        Found::Stale => return Err(Error::Connection("stale lease".into())),
        Found::Took(None) => return Err(Error::Connection("connection closed".into())),
        Found::Took(Some(conn)) => conn,
    };

    // Phase 2: run the user closure outside the lock (panic-safe).
    let result = match catch_unwind(AssertUnwindSafe(|| f(&mut conn))) {
        Ok(r) => r,
        Err(payload) => {
            // A driver operation panicked: the physical connection's state is
            // unknown, so it is closed and its slot removed — never returned to
            // the pool (bug.md §4 P2). The panic still propagates to `guard()`.
            metrics().panics.fetch_add(1, Ordering::Relaxed);
            let removed = with_registry(|reg| {
                if lease.persistent {
                    reg.take_broken_persistent(lease).is_some()
                } else {
                    reg.detached.remove(&lease.slot_id).is_some()
                }
            });
            drop(conn);
            if removed {
                notify_waiters();
            }
            std::panic::resume_unwind(payload)
        }
    };

    // Phase 3: return the connection to its slot; if the slot is gone or serves
    // another lease, `conn` is handed back and closed outside the lock.
    let leftover = with_registry(|reg| {
        let slot = if lease.persistent {
            match reg.slot_mut(lease.slot_id) {
                Some(slot) => slot,
                None => return Some(conn),
            }
        } else {
            match reg.detached.get_mut(&lease.slot_id) {
                Some(slot) => slot,
                None => return Some(conn),
            }
        };
        if slot.lease_generation == lease.generation && slot.connection.is_none() {
            slot.connection = Some(conn);
            None
        } else {
            Some(conn)
        }
    });
    drop(leftover);
    Ok(result)
}

/// Close all pooled and detached connections (`MSHUTDOWN`).
pub fn shutdown_all() {
    let conns = with_registry(|reg| {
        let mut conns = Vec::new();
        for (_, mut pool) in reg.pools.drain() {
            pool.waiters.clear();
            for mut slot in pool.slots.drain(..) {
                if let Some(c) = slot.connection.take() {
                    conns.push(c);
                }
            }
        }
        for (_, mut slot) in reg.detached.drain() {
            if let Some(c) = slot.connection.take() {
                conns.push(c);
            }
        }
        conns
    });
    for c in conns {
        c.close();
    }
    notify_waiters();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    /// `GlobalConfig::set` reconfigures the parse cache: serialise with the
    /// parse-cache tests (they run in parallel threads).
    fn set_cfg(cfg: crate::config::Config) {
        let _pc = crate::sql::parse_cache::tests::TEST_SERIAL.lock().unwrap();
        GlobalConfig::set(cfg).unwrap();
    }

    #[test]
    fn pool_exhausted_when_at_max_without_free() {
        let _g = TEST_LOCK.lock().unwrap();
        shutdown_all();
        let mut cfg = GlobalConfig::get();
        cfg.max_connections_per_process = 1;
        set_cfg(cfg);

        // Without waiting (NTS): the second reservation at max = 1 is refused at once.
        let mut cfg = GlobalConfig::get();
        cfg.wait_when_exhausted = false;
        set_cfg(cfg);
        let dsn = Dsn::parse("pg://u:p@127.0.0.1:1/max").unwrap();
        let key = dsn.canonical_key();
        let busy = busy_slot(&dsn);
        assert!(matches!(
            reserve_persistent_slot(&key, "m", &dsn, None),
            Err(Error::PoolExhausted)
        ));
        assert_eq!(
            waiters_of(&key),
            0,
            "no waiter is queued when waiting is off"
        );
        // The busy slot goes away as broken: the capacity is free again.
        release(lease_of(busy, &key), true);
        let again = busy_slot(&dsn);
        release(lease_of(again, &key), true);
        set_cfg(crate::config::Config::default());
    }

    #[test]
    fn empty_pools_are_dropped_with_their_last_slot() {
        let _g = TEST_LOCK.lock().unwrap();
        shutdown_all();
        let a = Dsn::parse("pg://u:p@h:5432/a").unwrap();
        let b = Dsn::parse("pg://u:p@h:5432/b").unwrap();
        let id_a = reserve_persistent_slot(&a.canonical_key(), "m", &a, None).unwrap();
        let _id_b = reserve_persistent_slot(&b.canonical_key(), "m", &b, None).unwrap();
        assert_eq!(with_registry(|reg| reg.pools.len()), 2);
        let lease = with_registry(|reg| lease_from_slot(reg.slot_mut(id_a).unwrap()));
        assert!(with_registry(|reg| reg.take_broken_persistent(&lease)).is_some());
        assert_eq!(
            with_registry(|reg| reg.pools.len()),
            1,
            "the DSN entry with no slots and no waiters is gone"
        );
        shutdown_all();
    }

    #[test]
    fn slot_ids_are_unique_across_pools() {
        let _g = TEST_LOCK.lock().unwrap();
        shutdown_all();
        let a = Dsn::parse("pg://u:p@h:5432/a").unwrap();
        let b = Dsn::parse("pg://u:p@h:5432/b").unwrap();
        let id_a = reserve_persistent_slot(&a.canonical_key(), "m", &a, None).unwrap();
        let id_b = reserve_persistent_slot(&b.canonical_key(), "m", &b, None).unwrap();
        assert_ne!(id_a, id_b);
        let key = b.canonical_key();
        let found = with_registry(|reg| {
            reg.slot_mut(id_b)
                .map(|s| s.canonical_key.as_str() == key.as_str())
                .unwrap_or(false)
        });
        assert!(found, "slot lookup by id returned another pool's slot");
        shutdown_all();
    }

    #[test]
    fn threaded_reserve_release_leaves_no_slots() {
        // Registry bookkeeping only (no network): threads contend for the lock,
        // half of them hit capacity, releases remove slots.
        let _g = TEST_LOCK.lock().unwrap();
        shutdown_all();
        let dsn = Dsn::parse("pg://u:p@h:5432/stress").unwrap();
        let key = dsn.canonical_key();
        let max = GlobalConfig::get().max_connections_per_process;
        std::thread::scope(|s| {
            for _ in 0..8 {
                s.spawn(|| {
                    for _ in 0..300 {
                        match reserve_persistent_slot(&key, "m", &dsn, None) {
                            Ok(id) => {
                                let lease = with_registry(|reg| {
                                    let active: usize =
                                        reg.pools.values().map(|p| p.active_count()).sum();
                                    assert!(active <= max, "capacity exceeded: {active} > {max}");
                                    reg.slot_mut(id).map(|s| LeaseHandle {
                                        slot_id: id,
                                        generation: s.lease_generation,
                                        persistent: true,
                                        canonical_key: key.clone(),
                                        masked_address: "m".into(),
                                        driver: DriverKind::Pg,
                                    })
                                })
                                .expect("reserved slot vanished");
                                release(lease, true);
                            }
                            Err(Error::PoolExhausted) => {}
                            Err(e) => panic!("{e}"),
                        }
                    }
                });
            }
        });
        let left: usize = with_registry(|reg| reg.pools.values().map(|p| p.slots.len()).sum());
        assert_eq!(left, 0, "slots leaked");
        shutdown_all();
    }

    /// Poll `cond` every 5 ms for up to 2 s; panic when it never holds.
    fn wait_until(cond: impl Fn() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while !cond() {
            assert!(Instant::now() < deadline, "condition not reached in 2 s");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// One slot per pool, 300 ms wait, FIFO waiting on; the registry is empty.
    fn waiter_setup() {
        shutdown_all();
        let mut cfg = GlobalConfig::get();
        cfg.max_connections_per_process = 1;
        cfg.pool_wait_timeout_ms = 300;
        cfg.wait_when_exhausted = true;
        set_cfg(cfg);
    }

    fn waiter_teardown() {
        shutdown_all();
        set_cfg(crate::config::Config::default());
    }

    fn waiters_of(key: &str) -> usize {
        with_registry(|reg| reg.pools.get(key).map_or(0, |p| p.waiters.len()))
    }

    /// A reserved (busy, connection-less) slot stands in for a leased connection.
    fn busy_slot(dsn: &Dsn) -> u64 {
        reserve_persistent_slot(&dsn.canonical_key(), "m", dsn, None).unwrap()
    }

    fn lease_of(slot_id: u64, key: &str) -> LeaseHandle {
        let s = with_registry(|reg| {
            reg.slot_mut(slot_id)
                .map(|s| s.lease_generation)
                .unwrap_or(0)
        });
        LeaseHandle {
            slot_id,
            generation: s,
            persistent: true,
            canonical_key: key.into(),
            masked_address: "m".into(),
            driver: DriverKind::Pg,
        }
    }

    #[test]
    fn timed_out_head_wakes_the_next_waiter() {
        let _g = TEST_LOCK.lock().unwrap();
        waiter_setup();
        let url = "pg://u:p@127.0.0.1:1/wake";
        let dsn = Dsn::parse(url).unwrap();
        let key = dsn.canonical_key();
        // The condition variable is process-wide: a `notify_waiters()` of a test
        // running in another thread may wake the head *after* the slot was freed,
        // and the head then legitimately takes the slot instead of timing out.
        // That round proves nothing; the scenario is repeated until the head really
        // times out (bounded, so a real regression still fails).
        for attempt in 0..5 {
            shutdown_all();
            let busy = busy_slot(&dsn);
            let (r1, r2) = std::thread::scope(|s| {
                let h1 = s.spawn(|| acquire(url, true));
                wait_until(|| waiters_of(&key) == 1);
                let h2 = s.spawn(|| acquire(url, true));
                wait_until(|| waiters_of(&key) == 2);
                // The slot is freed *without* a wakeup: the state a release leaves behind when the
                // head consumed its notify with an already expired deadline. The head must time
                // out, and its removal must wake the second waiter, which takes the free slot.
                with_registry(|reg| {
                    reg.slot_mut(busy).unwrap().status = SlotStatus::Free;
                });
                (h1.join().unwrap(), h2.join().unwrap())
            });
            match r1 {
                Err(Error::PoolTimeout) => {
                    let lease = r2.expect("the next waiter must be woken by the timed-out head");
                    release(lease, true);
                    assert_eq!(waiters_of(&key), 0, "queue empty afterwards");
                    waiter_teardown();
                    return;
                }
                Ok(ref lease) => {
                    release(lease.clone(), true);
                    if let Ok(l2) = r2 {
                        release(l2, true);
                    }
                    assert!(
                        attempt < 4,
                        "the head never timed out in 5 attempts: {lease:?}"
                    );
                }
                other => panic!("head: {other:?}"),
            }
        }
    }

    #[test]
    fn sequential_timeouts_keep_the_queue_alive() {
        let _g = TEST_LOCK.lock().unwrap();
        waiter_setup();
        let url = "pg://u:p@127.0.0.1:1/timeouts";
        let dsn = Dsn::parse(url).unwrap();
        let key = dsn.canonical_key();
        let busy = busy_slot(&dsn);
        // Three staggered waiters all time out; nobody is stranded, the queue empties.
        std::thread::scope(|s| {
            let mut handles = Vec::new();
            for _ in 0..3 {
                handles.push(s.spawn(|| acquire(url, true)));
                let n = handles.len();
                wait_until(|| waiters_of(&key) == n);
            }
            for h in handles {
                assert!(matches!(h.join().unwrap(), Err(Error::PoolTimeout)));
            }
        });
        assert_eq!(waiters_of(&key), 0);
        // A release while a waiter is queued wakes it at once (no server here: it fails to
        // connect, which proves it was woken rather than timed out).
        let (r, elapsed) = std::thread::scope(|s| {
            let h = s.spawn(|| acquire(url, true));
            wait_until(|| waiters_of(&key) == 1);
            let started = Instant::now();
            release(lease_of(busy, &key), true);
            (h.join().unwrap(), started.elapsed())
        });
        assert!(
            !matches!(r, Err(Error::PoolTimeout)),
            "release must wake the waiter: {r:?}"
        );
        assert!(
            elapsed < Duration::from_millis(300),
            "woke after {} ms",
            elapsed.as_millis()
        );
        // shutdown_all() with a waiter queued: it returns at its deadline, never hangs.
        let _busy = busy_slot(&dsn);
        let (r, elapsed) = std::thread::scope(|s| {
            let h = s.spawn(|| acquire(url, true));
            wait_until(|| waiters_of(&key) == 1);
            let started = Instant::now();
            shutdown_all();
            (h.join().unwrap(), started.elapsed())
        });
        assert!(
            r.is_err() && elapsed < Duration::from_secs(2),
            "waiter stranded by shutdown_all(): {r:?} after {} ms",
            elapsed.as_millis()
        );
        waiter_teardown();
    }

    #[test]
    fn waiters_are_served_in_arrival_order() {
        let _g = TEST_LOCK.lock().unwrap();
        waiter_setup();
        let mut cfg = GlobalConfig::get();
        cfg.pool_wait_timeout_ms = 1000;
        set_cfg(cfg);
        let url = "pg://u:p@127.0.0.1:1/fifo";
        let dsn = Dsn::parse(url).unwrap();
        let key = dsn.canonical_key();
        let busy = busy_slot(&dsn);
        let served = std::thread::scope(|s| {
            let mut handles = Vec::new();
            for _ in 0..3 {
                handles.push(s.spawn(|| acquire(url, true)));
                let n = handles.len();
                wait_until(|| waiters_of(&key) == n);
            }
            let mut served = Vec::new();
            for h in handles {
                // The slot frees up once per round: only the head may take it, so every
                // waiter is served in arrival order and none of them times out.
                with_registry(|reg| {
                    if let Some(slot) = reg.slot_mut(busy) {
                        slot.status = SlotStatus::Free;
                    }
                });
                notify_waiters();
                let r = h.join().unwrap();
                assert!(r.is_ok(), "the head waiter must take the freed slot: {r:?}");
                served.push(r.unwrap().slot_id);
            }
            served
        });
        assert!(
            served.iter().all(|id| *id == busy),
            "all three served from the one slot: {served:?}"
        );
        assert_eq!(waiters_of(&key), 0);
        waiter_teardown();
    }

    #[test]
    fn may_acquire_fifo_head_only() {
        let mut pool = DsnPool::new();
        assert!(may_acquire(&pool, None));
        pool.waiters.push_back(10);
        pool.waiters.push_back(20);
        assert!(!may_acquire(&pool, None));
        assert!(may_acquire(&pool, Some(10)));
        assert!(!may_acquire(&pool, Some(20)));
    }

    #[test]
    fn broken_release_of_unknown_lease_is_noop() {
        let _g = TEST_LOCK.lock().unwrap();
        shutdown_all();
        let lease = LeaseHandle {
            slot_id: 999_999,
            generation: 1,
            persistent: true,
            canonical_key: "pg://u:***@h:5432/db".into(),
            masked_address: "pg://u:***@h:5432/db".into(),
            driver: DriverKind::Pg,
        };
        release(lease.clone(), true);
        release(lease, false);
        assert!(connection_snapshots().is_empty());
    }

    #[test]
    fn with_connection_unknown_lease_errors() {
        let _g = TEST_LOCK.lock().unwrap();
        shutdown_all();
        let lease = LeaseHandle {
            slot_id: 424_242,
            generation: 1,
            persistent: false,
            canonical_key: String::new(),
            masked_address: String::new(),
            driver: DriverKind::Pg,
        };
        let r = with_connection(&lease, |c| c.ping());
        assert!(r.is_err());
    }

    // ---- a connection is never dropped under the registry lock ----
    use crate::driver::{DatabaseDriver, ExecuteOutcome};
    use crate::tx::TxSnapshot;
    use std::sync::mpsc;
    use std::sync::{Arc, Condvar, Mutex as StdMutex};
    use std::time::Duration;

    /// A driver whose drop blocks until the test releases it. A connection
    /// dropped under the registry lock would keep every other thread out of
    /// `with_registry` for as long as the (network) close takes.
    struct BlockingDrop {
        dropping: mpsc::Sender<()>,
        go: Arc<(StdMutex<bool>, Condvar)>,
        unhealthy: bool,
        panic: bool,
    }

    impl Drop for BlockingDrop {
        fn drop(&mut self) {
            let _ = self.dropping.send(());
            let (lock, cvar) = &*self.go;
            let mut released = lock.lock().unwrap();
            while !*released {
                released = cvar.wait(released).unwrap();
            }
        }
    }

    impl DatabaseDriver for BlockingDrop {
        fn driver_kind(&self) -> DriverKind {
            DriverKind::Pg
        }
        fn ping(&mut self) -> Result<bool, Error> {
            Ok(true)
        }
        fn begin(&mut self) -> Result<(), Error> {
            Ok(())
        }
        fn commit(&mut self) -> Result<(), Error> {
            Ok(())
        }
        fn rollback(&mut self) -> Result<(), Error> {
            if self.panic {
                panic!("rollback boom");
            }
            if self.unhealthy {
                Err(Error::Driver("rollback failed".into()))
            } else {
                Ok(())
            }
        }
        fn savepoint(&mut self, _: &str) -> Result<(), Error> {
            Ok(())
        }
        fn release_savepoint(&mut self, _: &str) -> Result<(), Error> {
            Ok(())
        }
        fn rollback_to_savepoint(&mut self, _: &str) -> Result<(), Error> {
            Ok(())
        }
        fn named_savepoint(&mut self, _: &str) -> Result<(), Error> {
            Ok(())
        }
        fn tx_state(&self) -> TxSnapshot {
            TxSnapshot::default()
        }
        fn execute_simple(&mut self, _: &str) -> Result<ExecuteOutcome, Error> {
            unimplemented!()
        }
        fn prepare_execute_specs(
            &mut self,
            _: &str,
            _: &[crate::bind_value::BindSpec],
            _: crate::dsn::ColumnCase,
        ) -> Result<ExecuteOutcome, Error> {
            unimplemented!()
        }
        fn discard_session(&mut self, _: SessionResetMode) -> Result<(), Error> {
            Ok(())
        }
        fn close(self: Box<Self>) {}
    }

    /// A persistent slot holding a blocking-drop connection, leased.
    type DropGate = Arc<(StdMutex<bool>, Condvar)>;

    fn leased_blocking_slot(
        unhealthy: bool,
        panic: bool,
    ) -> (LeaseHandle, mpsc::Receiver<()>, DropGate) {
        shutdown_all();
        let dsn = Dsn::parse("pg://u:p@127.0.0.1:1/drop_lock").unwrap();
        let key = dsn.canonical_key();
        let slot_id = reserve_persistent_slot(&key, "m", &dsn, None).unwrap();
        let (tx, rx) = mpsc::channel();
        let go = Arc::new((StdMutex::new(false), Condvar::new()));
        with_registry(|reg| {
            reg.slot_mut(slot_id).unwrap().connection = Some(Box::new(BlockingDrop {
                dropping: tx,
                go: go.clone(),
                unhealthy,
                panic,
            }));
        });
        let lease = with_registry(|reg| {
            let slot = reg.slot_mut(slot_id).unwrap();
            slot.touch_busy(); // reserved → leased
            LeaseHandle {
                slot_id,
                generation: slot.lease_generation,
                persistent: true,
                canonical_key: key.clone(),
                masked_address: "m".into(),
                driver: DriverKind::Pg,
            }
        });
        (lease, rx, go)
    }

    /// While the drop is blocked, the registry lock must be free.
    fn assert_registry_free(go: &DropGate) {
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let n = connection_snapshots().len();
            let _ = tx.send(n);
        });
        assert!(
            rx.recv_timeout(Duration::from_secs(5)).is_ok(),
            "a connection is dropped while the registry lock is held"
        );
        let (lock, cvar) = &**go;
        *lock.lock().unwrap() = true;
        cvar.notify_all();
    }

    #[test]
    fn with_connection_drops_a_moved_on_connection_outside_the_lock() {
        let _g = TEST_LOCK.lock().unwrap();
        let (lease, dropping, go) = leased_blocking_slot(false, false);
        let l2 = lease.clone();
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let r = with_connection(&l2, |c| {
                // The registry "moves on" while the operation runs.
                with_registry(|reg| reg.slot_mut(l2.slot_id).unwrap().lease_generation += 1);
                c.ping()
            });
            let _ = done_tx.send(r.is_ok());
        });
        dropping.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_registry_free(&go);
        assert!(done_rx.recv_timeout(Duration::from_secs(5)).unwrap());
        waiter_teardown();
    }

    #[test]
    fn release_persistent_drops_an_unhealthy_connection_outside_the_lock() {
        let _g = TEST_LOCK.lock().unwrap();
        let (lease, dropping, go) = leased_blocking_slot(true, false);
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            release_persistent(lease, false);
            let _ = done_tx.send(());
        });
        dropping.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_registry_free(&go);
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(metrics().rollbacks_failed.load(Ordering::Relaxed) > 0);
        waiter_teardown();
    }

    #[test]
    fn release_persistent_survives_a_panicking_rollback() {
        let _g = TEST_LOCK.lock().unwrap();
        let (lease, dropping, go) = leased_blocking_slot(false, true);
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let (done_tx, done_rx) = mpsc::channel();
        std::thread::spawn(move || {
            let r = catch_unwind(AssertUnwindSafe(|| release_persistent(lease, false)));
            let _ = done_tx.send(r.is_err());
        });
        // The connection was dropped (outside the lock) and no Busy slot without a
        // connection is left behind.
        dropping.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_registry_free(&go);
        assert!(
            done_rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "the panic propagates after the cleanup"
        );
        std::panic::set_hook(prev);
        assert!(
            connection_snapshots().is_empty(),
            "{:?}",
            connection_snapshots()
        );
        assert!(metrics().panics.load(Ordering::Relaxed) > 0);
        waiter_teardown();
    }
}
