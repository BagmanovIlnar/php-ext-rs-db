//! `RsDataBaseConnect` - connection factory, lease holder and transaction manager.
//!
//! * `getInstance($address, $persistent = false)` returns the **same PHP object**
//!   for the same canonical DSN within one PHP request (request registry).
//! * `getNewInstance()` always takes a new lease; the object is *not* in the registry
//!   but is tracked so `RSHUTDOWN` releases it (and `Drop` equals `close()`).
//! * Transactions: `transaction_level`, savepoints `RSDB_{slot}_{level}` for nested
//!   levels, `tx_failed` handling (PostgreSQL).
//!
//! Shared mutable data lives in [`ConnState`] (`Rc<RefCell<..>>`) so that
//! `RsDataBasePrepare` / `RsDataBaseCursor` can validate the lease and update
//! transaction flags without borrowing the PHP object.
//!
//! # Example (PHP)
//!
//! ```php
//! $a = RsDataBaseConnect::getInstance('pg://u:p@host:5432/db', true);
//! $b = RsDataBaseConnect::getInstance('pg://u:p@host:5432/db', true);
//! var_dump($a === $b);        // true
//! $a->beginTransaction();     // level 1
//! $b->beginTransaction();     // level 2 -> SAVEPOINT RSDB_<slot>_2
//! $b->rollBack();             // ROLLBACK TO SAVEPOINT
//! $a->commit();               // COMMIT
//! ```

use crate::driver::DatabaseConnection;
use crate::dsn::{ColumnCase, DriverKind, Dsn};
use crate::error::Error;
use crate::metrics::MetricsSnapshot;
use crate::php::convert::{
    assoc_zval, bool_zval, float_zval, guard, list_zval, long_zval, str_zval, PhpResult,
};
use crate::php::exception::{
    connection_error, error_info_zval, error_message, error_parts, php_exception, usage_error,
};
use crate::php::prepare::RsDataBasePrepare;
use crate::php::request::{self, StateRef};
use crate::pool::{self, LeaseHandle};
use crate::sql;
use crate::tx::TxSnapshot;
use ext_php_rs::convert::IntoZval;
use ext_php_rs::exception::PhpException;
use ext_php_rs::ffi;
use ext_php_rs::flags::{ClassFlags, ErrorType};
use ext_php_rs::prelude::*;
use ext_php_rs::types::{ZendCallable, ZendClassObject, Zval};
use std::cell::RefCell;
use std::ffi::CString;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::rc::Rc;

/// Shared state of one connection lease (PHP object, statements and cursors all see it).
pub struct ConnState {
    /// Current lease; `None` after `close()`.
    pub lease: Option<LeaseHandle>,
    /// Original DSN string, kept **only** for `execute(reconnect: true)`. Never exposed.
    pub dsn_raw: String,
    /// DSN with the password masked (`getAddress()`).
    pub address: String,
    pub driver: DriverKind,
    pub persistent: bool,
    pub canonical_key: String,
    pub column_case: ColumnCase,
    /// DSN `statement_rollback` (PostgreSQL): when off, an error aborts the transaction.
    pub statement_rollback: bool,
    /// Mirror of the driver-owned transaction state (`core::tx`), refreshed by
    /// [`run_on_connection`] after every statement — never set by hand.
    pub tx: TxSnapshot,
    /// Last error, for `getErrorInfo()` (classified: kind, retryable, lost, aborted).
    pub last_error: Option<Error>,
    /// Process that owns the lease: after `fork()` the child cannot use the
    /// inherited handle (the parent owns the socket); it reconnects instead.
    pub pid: u32,
    pub closed: bool,
    /// Connection lost: every operation throws until `rollBack()` / `close()`.
    pub broken: bool,
    /// Incremented whenever the lease is replaced or released; children store it.
    pub epoch: u64,
    /// This state is the `getInstance()` object of `canonical_key`.
    pub in_registry: bool,
    pub error_code: Option<String>,
    pub error_message: Option<String>,
    /// Id of the `RsDataBaseLob` object whose LOB is open on the connection (0 =
    /// none); a destroyed stale object must not close a newer one.
    pub open_lob: u64,
}

impl ConnState {
    /// Create state for a freshly acquired lease.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let st = ConnState::new(lease, &dsn, "pg://u:p@h/db", true);
    /// ```
    pub fn new(lease: LeaseHandle, dsn: &Dsn, dsn_raw: &str, persistent: bool) -> Self {
        Self {
            address: lease.masked_address.clone(),
            driver: lease.driver,
            canonical_key: lease.canonical_key.clone(),
            lease: Some(lease),
            dsn_raw: dsn_raw.to_string(),
            persistent,
            column_case: dsn.column_case,
            statement_rollback: dsn.statement_rollback,
            tx: TxSnapshot::default(),
            last_error: None,
            pid: std::process::id(),
            closed: false,
            broken: false,
            epoch: 1,
            in_registry: false,
            error_code: None,
            error_message: None,
            open_lob: 0,
        }
    }

    /// Fail with `Error::Connection` if the connection is closed or broken.
    ///
    /// # Example
    ///
    /// ```ignore
    /// state.borrow().ensure_usable()?;
    /// ```
    pub fn ensure_usable(&self) -> Result<(), Error> {
        if self.closed || self.lease.is_none() {
            return Err(Error::Connection("connection is closed".into()));
        }
        if self.broken {
            return Err(Error::Connection(
                "connection is broken; call rollBack() or close()".into(),
            ));
        }
        Ok(())
    }

    /// Remember the last error (code + message) for `getErrorCode()` / `getErrorMessage()`.
    pub fn set_error(&mut self, e: &Error) {
        let (code, msg) = error_parts(e);
        self.error_code = code;
        self.error_message = Some(msg);
        self.last_error = Some(e.clone());
    }

    /// Reset the last error.
    pub fn clear_error(&mut self) {
        self.error_code = None;
        self.error_message = None;
        self.last_error = None;
    }

    /// Savepoint name for a nesting level: `RSDB_{slot}_{level}`.
    ///
    /// # Example
    ///
    /// ```ignore
    /// assert_eq!(state.savepoint_name(2), "RSDB_7_2");
    /// ```
    pub fn savepoint_name(&self, level: u32) -> String {
        let slot = self.lease.as_ref().map(|l| l.slot_id).unwrap_or(0);
        format!("RSDB_{}_{}", slot, level)
    }
}

/// Record a failure on the state: stores the error, marks the connection broken when
/// it was lost and returns the error (as `Error::Connection` when lost).
///
/// # Example
///
/// ```ignore
/// run_on_connection(&state, |c| c.begin()).map_err(|e| note_failure(&state, e))?;
/// ```
pub fn note_failure(state: &StateRef, e: Error) -> Error {
    let lost = e.is_connection_lost();
    let mut s = state.borrow_mut();
    s.set_error(&e);
    if lost {
        s.broken = true;
        crate::metrics::set_last_broken(error_message(&e));
        // The socket is gone: any server-side transaction was rolled back by
        // the server itself, so the implicit-transaction flag must not block
        // recovery (transparent replacement / execute(reconnect)).
        s.tx.physical_active = false;
    }
    // A server error that lost the connection stays `Error::Db`: its code
    // (57P01, DPI-1080) is what `getErrorCode()` of the statement reports.
    e
}

/// Run `f` on the physical connection of the state's lease (generation-checked).
///
/// The state borrow is released before the call, so `f` may take as long as it needs.
///
/// # Example
///
/// ```ignore
/// let ok = run_on_connection(&state, |c| c.ping())?;
/// ```
pub fn run_on_connection<R>(
    state: &StateRef,
    f: impl FnOnce(&mut DatabaseConnection) -> Result<R, Error>,
) -> Result<R, Error> {
    // fork() child: the inherited lease lives in the parent's registry. Replace
    // it like a lost connection (impossible inside an explicit transaction).
    if state.borrow().pid != std::process::id() {
        if state.borrow().tx.level > 0 {
            return Err(Error::Connection(
                "after fork(): a transaction opened before the fork cannot continue; call rollBack()".into(),
            ));
        }
        reconnect_state(state)?;
    }
    let lease = {
        let s = state.borrow();
        s.ensure_usable()?;
        s.lease
            .clone()
            .ok_or_else(|| Error::Connection("connection is closed".into()))?
    };
    let (r, tx, lob_open) = pool::with_connection(&lease, |c| {
        let r = f(c);
        // The driver is the single source of truth for the transaction and LOB state.
        (r, c.tx_state(), c.lob_open())
    })?;
    {
        let mut s = state.borrow_mut();
        s.tx = tx;
        // The operation ended the LOB (commit, ...): the object reports "no
        // longer active" instead of a driver "no open LOB". After a failure the
        // LOB object keeps its state, so a read() still reaches the driver and
        // reports what really happened (a lost connection, not an inactive LOB).
        if r.is_ok() && !lob_open {
            s.open_lob = 0;
        }
    }
    r
}

/// Release the lease of `state` (idempotent). Rolls back, then returns the slot to the pool
/// (persistent) or closes the physical connection (non-persistent); a broken lease is closed.
/// Also removes the `getInstance()` registry entry when this state owns it.
///
/// # Example
///
/// ```ignore
/// close_state(&state); // second call is a no-op
/// ```
pub fn close_state(state: &StateRef) {
    let (lease, broken, key, in_registry) = {
        let mut s = state.borrow_mut();
        if s.closed {
            return;
        }
        s.closed = true;
        s.epoch += 1;
        s.tx = TxSnapshot::default();
        (
            s.lease.take(),
            s.broken,
            s.canonical_key.clone(),
            std::mem::replace(&mut s.in_registry, false),
        )
    };
    if let Some(lease) = lease {
        pool::release(lease, broken);
    }
    if in_registry {
        let removed = request::remove_if(&key, state);
        drop(removed);
    }
}

/// Replace a dead lease by a new one for the same DSN (`execute(reconnect: true)`).
///
/// The old lease is discarded as broken, a new one is acquired, the epoch is bumped
/// (older cursors become invalid). On failure the state is closed.
///
/// # Example
///
/// ```ignore
/// reconnect_state(&state)?; // only called when no transaction is active
/// ```
pub fn reconnect_state(state: &StateRef) -> Result<(), Error> {
    let (old, dsn_raw, persistent) = {
        let mut s = state.borrow_mut();
        (s.lease.take(), s.dsn_raw.clone(), s.persistent)
    };
    if let Some(l) = old {
        pool::release(l, true);
    }
    match pool::acquire(&dsn_raw, persistent) {
        Ok(lease) => {
            // Counted like the pool's own replacement of a dead idle connection
            // (`connects` was already counted by the acquire itself).
            crate::metrics::metrics()
                .reconnects
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let mut s = state.borrow_mut();
            s.lease = Some(lease);
            s.epoch += 1;
            s.tx = TxSnapshot::default();
            s.broken = false;
            s.pid = std::process::id();
            s.clear_error();
            Ok(())
        }
        Err(e) => {
            close_state(state);
            Err(e)
        }
    }
}

/// `beginTransaction()` logic: level 1 sends nothing (PostgreSQL ensures `BEGIN`),
/// level >= 2 creates `SAVEPOINT RSDB_{slot}_{level}`.
pub fn begin_tx(state: &StateRef) -> Result<(), Error> {
    let (new_level, name) = {
        let s = state.borrow();
        s.ensure_usable()?;
        if s.tx.failed {
            return Err(Error::Sql(
                "transaction is in a failed state; call rollBack()".into(),
            ));
        }
        let level = s.tx.level + 1;
        (level, s.savepoint_name(level))
    };
    run_on_connection(state, |c| {
        if new_level == 1 {
            c.begin()
        } else {
            c.savepoint(&name)
        }
    })
    .map_err(|e| note_failure(state, e))?;
    state.borrow_mut().clear_error();
    Ok(())
}

/// `commit()` logic: level <= 1 commits the physical transaction; level >= 2 releases the
/// savepoint (PostgreSQL) or only decrements the level (Oracle).
pub fn commit_tx(state: &StateRef) -> Result<(), Error> {
    let (level, name) = {
        let s = state.borrow();
        s.ensure_usable()?;
        if s.tx.failed {
            return Err(Error::Sql(
                "cannot commit: transaction is in a failed state (25P02); call rollBack()".into(),
            ));
        }
        (s.tx.level, s.savepoint_name(s.tx.level))
    };
    if level >= 2 {
        // Oracle has no RELEASE SAVEPOINT: only the driver bookkeeping changes.
        run_on_connection(state, |c| c.release_savepoint(&name))
            .map_err(|e| note_failure(state, e))?;
    } else {
        run_on_connection(state, |c| c.commit()).map_err(|e| note_failure(state, e))?;
    }
    state.borrow_mut().clear_error();
    Ok(())
}

/// `rollBack()` logic: level <= 1 rolls back everything; level >= 2 rolls back to the savepoint
/// (+ release on PostgreSQL). Resets `tx_failed`. On a broken connection the server has
/// already rolled everything back: the dead lease is discarded and replaced, so the
/// connection is usable again (the documented recovery after a lost connection).
pub fn rollback_tx(state: &StateRef) -> Result<(), Error> {
    let (level, name) = {
        let mut s = state.borrow_mut();
        if s.closed || s.lease.is_none() {
            return Err(Error::Connection("connection is closed".into()));
        }
        // Also a fork() child with a transaction opened before the fork: the
        // inherited connection is unusable and `run_on_connection` would refuse
        // it — `rollBack()` is what that error tells the child to call.
        if s.broken || s.pid != std::process::id() {
            s.tx = TxSnapshot::default();
            drop(s);
            return reconnect_state(state);
        }
        (s.tx.level, s.savepoint_name(s.tx.level))
    };
    if level >= 2 {
        // Roll back to the level's savepoint and release it (Oracle: bookkeeping only).
        run_on_connection(state, |c| {
            c.rollback_to_savepoint(&name)?;
            c.release_savepoint(&name)
        })
        .map_err(|e| note_failure(state, e))?;
    } else {
        run_on_connection(state, |c| c.rollback()).map_err(|e| note_failure(state, e))?;
    }
    state.borrow_mut().clear_error();
    Ok(())
}

fn check_savepoint_name(driver: DriverKind, name: &str) -> Result<(), Error> {
    // `RSDB_<slot>_<level>` are the extension's own savepoints: a user savepoint
    // with the name of the current level would be released by commit() instead
    // of the internal one (PostgreSQL releases the newest of a name), leaving
    // the bookkeeping and the server out of step.
    // PostgreSQL keeps 63 bytes of an identifier (NAMEDATALEN - 1) and drops the
    // rest silently: two names sharing them would be one savepoint on the server
    // and two in the bookkeeping. Oracle 12.2+ allows 128.
    let max = if driver == DriverKind::Pg { 63 } else { 128 };
    // Unquoted on the server: a letter first (Oracle refuses `1abc` with ORA-03047).
    let ok = name.len() <= max
        && name.starts_with(|c: char| c.is_ascii_alphabetic())
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !name.to_ascii_uppercase().starts_with("RSDB_");
    if ok {
        Ok(())
    } else {
        Err(Error::Bind(format!(
            "savepoint name must be [A-Za-z][A-Za-z0-9_]{{0..{}}}, at most {max} characters, and must not start with the internal prefix 'RSDB_'",
            max - 1
        )))
    }
}

/// Emit a PHP `E_WARNING`.
fn php_warning(msg: &str) {
    if let Ok(c) = CString::new(msg.replace('\0', " ")) {
        // SAFETY: valid NUL-terminated C strings; "%s" consumes exactly one argument.
        unsafe {
            ffi::php_error_docref(
                std::ptr::null(),
                ErrorType::Warning.bits() as i32,
                c"%s".as_ptr(),
                c.as_ptr(),
            );
        }
    }
}

/// Acquire a lease and build the shared state (no PHP object yet).
fn lease_new_state(address: &str, persistent: bool) -> Result<StateRef, Error> {
    let dsn = Dsn::parse(address)?;
    let lease = pool::acquire(address, persistent)?;
    let state = Rc::new(RefCell::new(ConnState::new(
        lease, &dsn, address, persistent,
    )));
    request::track_state(&state);
    Ok(state)
}

/// Create the PHP object for a state; returns an owning zval (refcount 1).
fn new_connect_object(state: StateRef) -> PhpResult<Zval> {
    let obj = ZendClassObject::new(RsDataBaseConnect { state });
    obj.into_zval(false)
        .map_err(|e| usage_error(format!("cannot create RsDataBaseConnect object: {:?}", e)))
}

/// PHP class `RsDataBaseConnect` (final): factory, lease and transactions.
#[php_class]
#[php(name = "RsDataBaseConnect")]
#[php(flags = ClassFlags::Final)]
pub struct RsDataBaseConnect {
    pub(crate) state: StateRef,
}

impl Drop for RsDataBaseConnect {
    /// Last PHP reference gone == `close()` (idempotent; no-op after `RSHUTDOWN`).
    fn drop(&mut self) {
        let state = self.state.clone();
        let _ = catch_unwind(AssertUnwindSafe(|| close_state(&state)));
    }
}

#[php_impl]
impl RsDataBaseConnect {
    /// Private constructor; use `getInstance()` / `getNewInstance()`.
    ///
    /// ```php
    /// new RsDataBaseConnect(); // Error: Call to private RsDataBaseConnect::__construct()
    /// ```
    #[php(vis = "private")]
    pub fn __construct() -> PhpResult<Self> {
        Err(usage_error(
            "RsDataBaseConnect cannot be instantiated; use RsDataBaseConnect::getInstance()",
        ))
    }

    /// Request-wide shared connection: the same canonical DSN returns the same object (`===`).
    ///
    /// The `$persistent` flag of the first call wins; a differing flag on a later call emits
    /// `E_WARNING`. A broken connection without an active transaction is replaced transparently.
    ///
    /// ```php
    /// $db = RsDataBaseConnect::getInstance('pg://u:p@host:5432/db', true);
    /// $same = RsDataBaseConnect::getInstance('pg://u:p@host:5432/db');
    /// var_dump($db === $same); // true (+ E_WARNING: persistent flag differs)
    /// ```
    #[php(defaults(persistent = false))]
    pub fn get_instance(address: String, persistent: bool) -> PhpResult<Zval> {
        guard(|| {
            let dsn = Dsn::parse(&address).map_err(php_exception)?;
            let key = dsn.canonical_key();

            if let Some((zval, state)) = request::lookup(&key) {
                let (replace, differs) = {
                    let s = state.borrow();
                    // A broken lease is replaced when no *explicit* transaction is
                    // open (tx_level == 0). `physical_tx_active` is irrelevant for
                    // a broken connection — the server rolled everything back
                    // when the connection died.
                    (
                        s.closed || (s.broken && s.tx.level == 0),
                        s.persistent != persistent,
                    )
                };
                if !replace {
                    if differs {
                        php_warning(
                            "RsDataBaseConnect::getInstance(): connection for this address already \
                             exists in this request; the $persistent flag of the first call is used",
                        );
                    }
                    return Ok(zval);
                }
                // Replace the broken lease with a fresh one.
                drop(zval);
                close_state(&state);
            }

            let state = lease_new_state(&address, persistent).map_err(php_exception)?;
            state.borrow_mut().in_registry = true;
            let zval = new_connect_object(state.clone())?;
            let old = request::insert(key, zval.shallow_clone(), state);
            drop(old);
            Ok(zval)
        })
    }

    /// Always a new, independent lease and transaction; not part of the `getInstance()` registry.
    ///
    /// ```php
    /// $audit = RsDataBaseConnect::getNewInstance($dsn); // commits independently of $db
    /// ```
    #[php(defaults(persistent = false))]
    pub fn get_new_instance(address: String, persistent: bool) -> PhpResult<Zval> {
        guard(|| {
            let state = lease_new_state(&address, persistent).map_err(php_exception)?;
            new_connect_object(state)
        })
    }

    /// Diagnostics of all connections of this process (no passwords).
    ///
    /// ```php
    /// print_r(RsDataBaseConnect::getConnections());
    /// // [['address'=>'pg://u:***@h:5432/db','status'=>'busy','persistent'=>true,'driver'=>'pg','idle_ms'=>null]]
    /// ```
    pub fn get_connections() -> PhpResult<Zval> {
        guard(|| {
            let items = pool::connection_snapshots()
                .into_iter()
                .map(|c| {
                    assoc_zval(vec![
                        ("address".into(), str_zval(&c.address)),
                        ("status".into(), str_zval(&c.status)),
                        ("persistent".into(), bool_zval(c.persistent)),
                        ("driver".into(), str_zval(&c.driver)),
                        (
                            "idle_ms".into(),
                            c.idle_ms
                                .map(|v| long_zval(v as i64))
                                .unwrap_or_else(Zval::null),
                        ),
                    ])
                })
                .collect();
            Ok(list_zval(items))
        })
    }

    /// Number of connections (persistent slots + non-persistent leases) in this process.
    ///
    /// ```php
    /// echo RsDataBaseConnect::getConnectionCount();
    /// ```
    pub fn get_connection_count() -> PhpResult<i64> {
        guard(|| Ok(pool::connection_snapshots().len() as i64))
    }

    /// Whether a driver is compiled in: `isSupported()` (any), `isSupported('pg')`, `isSupported('oci8')`.
    ///
    /// ```php
    /// RsDataBaseConnect::isSupported('pg'); // true when built with the postgres feature
    /// ```
    #[php(defaults(scheme = None))]
    pub fn is_supported(scheme: Option<String>) -> PhpResult<bool> {
        guard(|| {
            let pg = cfg!(feature = "postgres");
            let oci = cfg!(feature = "oracle");
            Ok(match scheme.as_deref().map(|s| s.to_ascii_lowercase()) {
                None => pg || oci,
                Some(s) if s == "pg" => pg,
                Some(s) if s == "oci8" => oci,
                Some(_) => false,
            })
        })
    }

    /// SQL parse-cache statistics: `entries`, `bytes`, `hits`, `misses`, `evictions`.
    ///
    /// ```php
    /// ['hits' => $h, 'misses' => $m] = RsDataBaseConnect::getParseCacheStats();
    /// ```
    pub fn get_parse_cache_stats() -> PhpResult<Zval> {
        guard(|| {
            let s = sql::stats();
            Ok(assoc_zval(vec![
                ("entries".into(), long_zval(s.entries as i64)),
                ("bytes".into(), long_zval(s.bytes as i64)),
                ("hits".into(), long_zval(s.hits as i64)),
                ("misses".into(), long_zval(s.misses as i64)),
                ("evictions".into(), long_zval(s.evictions as i64)),
                ("hit_ratio".into(), float_zval(s.hit_ratio())),
                ("eviction_rate".into(), float_zval(s.eviction_rate())),
                ("avg_parse_us".into(), float_zval(s.avg_parse_us())),
                ("parse_ns_total".into(), long_zval(s.parse_ns_total as i64)),
            ]))
        })
    }

    /// Drop all cached SQL parse results of this process.
    ///
    /// ```php
    /// RsDataBaseConnect::clearParseCache();
    /// ```
    pub fn clear_parse_cache() -> PhpResult<()> {
        guard(|| {
            sql::clear();
            Ok(())
        })
    }

    /// `true` while the lease is open and not broken.
    ///
    /// ```php
    /// $db->isConnection(); // true
    /// $db->close();
    /// $db->isConnection(); // false
    /// ```
    pub fn is_connection(&self) -> bool {
        let s = self.state.borrow();
        !s.closed && !s.broken && s.lease.is_some()
    }

    /// DSN with the password masked as `***` (valid after `close()` too).
    ///
    /// ```php
    /// echo $db->getAddress(); // pg://DEV:***@192.168.241.137:5432/DEV
    /// ```
    pub fn get_address(&self) -> String {
        self.state.borrow().address.clone()
    }

    /// Driver name: `'pg'` or `'oci8'`.
    ///
    /// ```php
    /// echo $db->getDriver(); // pg
    /// ```
    pub fn get_driver(&self) -> String {
        self.state.borrow().driver.as_str().to_string()
    }

    /// Whether the lease was taken as persistent.
    ///
    /// ```php
    /// var_dump($db->isPersistent());
    /// ```
    pub fn is_persistent(&self) -> bool {
        self.state.borrow().persistent
    }

    /// Cheap liveness check; returns `false` for a closed or broken connection.
    ///
    /// ```php
    /// if (!$db->ping()) { $db->close(); }
    /// ```
    pub fn ping(&self) -> PhpResult<bool> {
        guard(|| {
            {
                let s = self.state.borrow();
                if s.closed || s.broken || s.lease.is_none() {
                    return Ok(false);
                }
            }
            match run_on_connection(&self.state, |c| c.ping()) {
                Ok(true) => Ok(true),
                Ok(false) => {
                    // The server did not answer: mark the connection broken so the
                    // next getInstance() replaces it transparently (as after an error).
                    let e =
                        note_failure(&self.state, Error::Connection("ping: no response".into()));
                    self.state.borrow_mut().set_error(&e);
                    Ok(false)
                }
                Err(e) => {
                    // The drivers report a dead connection as `Err(Connection)`;
                    // mark the lease broken exactly like the `Ok(false)` case.
                    let e = note_failure(&self.state, e);
                    self.state.borrow_mut().set_error(&e);
                    Ok(false)
                }
            }
        })
    }

    /// Create a statement. SQL that only controls transactions (`BEGIN;`, `COMMIT`, ...) is rejected.
    ///
    /// ```php
    /// $q = $db->prepare('SELECT id FROM t WHERE name = :name');
    /// ```
    pub fn prepare(
        self_: &mut ZendClassObject<RsDataBaseConnect>,
        sql: String,
    ) -> PhpResult<ext_php_rs::boxed::ZBox<ZendClassObject<RsDataBasePrepare>>> {
        guard(|| {
            let state = self_.state.clone();
            {
                let s = state.borrow();
                if s.closed || s.lease.is_none() {
                    return Err(php_exception(Error::Connection(
                        "connection is closed".into(),
                    )));
                }
                // Known-broken without a transaction (a persistent connection that
                // died in idle): replaced here, so the statement prepared now is
                // the one that runs — `execute(reconnect: true)` needed one prepared
                // before the break.
                if s.broken {
                    if s.tx.level > 0 || s.tx.physical_active {
                        return Err(php_exception(Error::Connection(
                            "connection is broken; call rollBack() or close()".into(),
                        )));
                    }
                    drop(s);
                    reconnect_state(&state).map_err(php_exception)?;
                }
            }
            let mut conn_obj = Zval::new();
            conn_obj.set_object(&mut self_.std);
            let prepare = RsDataBasePrepare::create(conn_obj, state, sql)?;
            Ok(ZendClassObject::new(prepare))
        })
    }

    /// Start a transaction (level 1) or a savepoint (level >= 2). Returns `$this`.
    ///
    /// ```php
    /// $db->beginTransaction();
    /// $db->beginTransaction(); // SAVEPOINT RSDB_<slot>_2
    /// ```
    pub fn begin_transaction(
        self_: &mut ZendClassObject<RsDataBaseConnect>,
    ) -> PhpResult<&mut ZendClassObject<RsDataBaseConnect>> {
        guard(|| {
            begin_tx(&self_.state).map_err(php_exception)?;
            Ok(())
        })?;
        Ok(self_)
    }

    /// Commit the transaction (level <= 1) or release the savepoint (level >= 2).
    /// Throws `RsDataBaseException` if the PostgreSQL transaction is in the failed state.
    ///
    /// ```php
    /// $db->commit();
    /// ```
    pub fn commit(
        self_: &mut ZendClassObject<RsDataBaseConnect>,
    ) -> PhpResult<&mut ZendClassObject<RsDataBaseConnect>> {
        guard(|| {
            commit_tx(&self_.state).map_err(php_exception)?;
            Ok(())
        })?;
        Ok(self_)
    }

    /// Roll back everything (level <= 1) or to the savepoint (level >= 2). Resets the failed state.
    ///
    /// ```php
    /// $db->rollBack();
    /// ```
    pub fn roll_back(
        self_: &mut ZendClassObject<RsDataBaseConnect>,
    ) -> PhpResult<&mut ZendClassObject<RsDataBaseConnect>> {
        guard(|| {
            rollback_tx(&self_.state).map_err(php_exception)?;
            Ok(())
        })?;
        Ok(self_)
    }

    /// `transaction_level > 0` (an implicit transaction after a bare `SELECT` does not count).
    ///
    /// ```php
    /// var_dump($db->inTransaction());
    /// ```
    pub fn in_transaction(&self) -> bool {
        self.state.borrow().tx.level > 0
    }

    /// Current explicit transaction nesting level.
    ///
    /// ```php
    /// echo $db->getTransactionLevel(); // 0, 1, 2, ...
    /// ```
    pub fn get_transaction_level(&self) -> i64 {
        i64::from(self.state.borrow().tx.level)
    }

    /// Run `$fn` inside a transaction (transaction guard): `beginTransaction()`,
    /// call, `commit()` when `$fn` returns; `rollBack()` when `$fn` throws (the
    /// exception is re-thrown) or returns `false` (returned as `false`). Nested
    /// calls use savepoints, so a guard inside a guard is safe.
    ///
    /// ```php
    /// $db->transaction(function () use ($db) {
    ///     $db->prepare("UPDATE t SET a = 1")->execute();
    /// }); // rolled back automatically on exception / false
    /// ```
    pub fn transaction(
        self_: &mut ZendClassObject<RsDataBaseConnect>,
        callback: &Zval,
    ) -> PhpResult<Zval> {
        guard(|| {
            let state = self_.state.clone();
            let callable = ZendCallable::new(callback)
                .map_err(|_| usage_error("transaction() expects a callable"))?;
            let outer = state.borrow().tx.level;
            begin_tx(&state).map_err(php_exception)?;
            let mine = outer + 1;
            // Unwind every level the callback left open on top of `outer` (its own
            // `beginTransaction()` calls too), so the guard's transaction always ends.
            let unwind = |commit: bool, warn: bool| -> Result<(), Error> {
                loop {
                    let level = state.borrow().tx.level;
                    if level < mine {
                        // The callback closed the guard's level itself (commit()/rollBack()).
                        return Ok(());
                    }
                    let r = if commit {
                        commit_tx(&state)
                    } else {
                        rollback_tx(&state)
                    };
                    if let Err(e) = r {
                        if warn {
                            php_warning(&format!(
                            "RsDataBaseConnect::transaction(): {} of the callback's transaction failed: {}",
                            if commit { "commit" } else { "rollback" },
                            e
                        ));
                            return Ok(());
                        }
                        return Err(e);
                    }
                    if level == mine {
                        return Ok(());
                    }
                }
            };
            match callable.try_call(vec![]) {
                Ok(rv) => {
                    let is_false = matches!(rv.bool(), Some(false));
                    // A failed transaction (25P02) cannot be committed: roll it back.
                    let failed = state.borrow().tx.failed;
                    if is_false || failed {
                        unwind(false, false).map_err(php_exception)?;
                        return Ok(bool_zval(false));
                    }
                    unwind(true, false).map_err(php_exception)?;
                    Ok(rv)
                }
                Err(e) => {
                    // Roll back what the callback started; the exception the callback
                    // threw is re-thrown as-is (`try_call` took it out of EG(exception)).
                    let _ = unwind(false, true);
                    // The user's exception stays pending in EG(exception) and is
                    // re-thrown as-is (`PhpException::throw` never replaces it).
                    Err(PhpException::from(e))
                }
            }
        })
    }

    /// Create a user-named savepoint inside the current transaction. The nesting
    /// level is unchanged; `rollBackTo($name)` / `releaseSavepoint($name)` act on it.
    ///
    /// ```php
    /// $db->beginTransaction();
    /// $db->savepoint('before_import');
    /// // ...
    /// $db->rollBackTo('before_import');
    /// ```
    pub fn savepoint(
        self_: &mut ZendClassObject<RsDataBaseConnect>,
        name: String,
    ) -> PhpResult<&mut ZendClassObject<RsDataBaseConnect>> {
        let state = self_.state.clone();
        let driver = state.borrow().driver;
        guard(|| {
            check_savepoint_name(driver, &name).map_err(php_exception)?;
            run_on_connection(&state, |c| c.named_savepoint(&name))
                .map_err(|e| php_exception(note_failure(&state, e)))?;
            Ok(())
        })?;
        Ok(self_)
    }

    /// Roll back to a named savepoint; the savepoint stays usable (PostgreSQL) and
    /// savepoints created after it are gone. A PostgreSQL aborted transaction is
    /// usable again afterwards.
    pub fn roll_back_to(
        self_: &mut ZendClassObject<RsDataBaseConnect>,
        name: String,
    ) -> PhpResult<&mut ZendClassObject<RsDataBaseConnect>> {
        let state = self_.state.clone();
        let driver = state.borrow().driver;
        guard(|| {
            check_savepoint_name(driver, &name).map_err(php_exception)?;
            run_on_connection(&state, |c| c.rollback_to_savepoint(&name))
                .map_err(|e| php_exception(note_failure(&state, e)))?;
            Ok(())
        })?;
        Ok(self_)
    }

    /// Release a named savepoint. PostgreSQL `RELEASE SAVEPOINT` also discards every
    /// savepoint created after it (nested `beginTransaction()` levels drop with it);
    /// Oracle has no RELEASE SAVEPOINT — the bookkeeping only forgets the name.
    pub fn release_savepoint(
        self_: &mut ZendClassObject<RsDataBaseConnect>,
        name: String,
    ) -> PhpResult<&mut ZendClassObject<RsDataBaseConnect>> {
        let state = self_.state.clone();
        let driver = state.borrow().driver;
        guard(|| {
            check_savepoint_name(driver, &name).map_err(php_exception)?;
            run_on_connection(&state, |c| c.release_savepoint(&name))
                .map_err(|e| php_exception(note_failure(&state, e)))?;
            Ok(())
        })?;
        Ok(self_)
    }

    /// Last error, classified — `kind` (`connection`, `authentication`, `timeout`,
    /// `transaction`, `constraint`, `syntax`, `bind`, `type_conversion`, `sql`,
    /// `internal`), `code`, `message`, `retryable`, `connection_lost`,
    /// `transaction_aborted` — or `null`.
    ///
    /// ```php
    /// if ($db->getErrorInfo()['kind'] === 'constraint') { ... }
    /// ```
    pub fn get_error_info(&self) -> PhpResult<Option<Zval>> {
        let s = self.state.borrow();
        Ok(s.last_error.as_ref().map(error_info_zval))
    }

    /// Process-wide pool and query counters: `connects` (every physical connect,
    /// persistent or not), `connect_errors`, `reconnects`, `validation_failures`,
    /// `rollbacks_failed`, `resets_failed`, `dirty_sessions_closed`, `removed_broken`,
    /// `removed_expired`, `panics`, `pool_exhausted`, `pool_timeouts`, `waits` (ZTS acquires
    /// that really waited), `wait_ms_total`, `queries`, `query_errors`,
    /// `rows_returned`, `query_ms_total`, `query_ms_max`, `last_broken_reason`
    /// (why the last connection was discarded), plus the live `open` / `busy` /
    /// `free` counts.
    ///
    /// ```php
    /// print_r(RsDataBaseConnect::getPoolStats());
    /// ```
    pub fn get_pool_stats() -> PhpResult<Zval> {
        guard(|| {
            let m = MetricsSnapshot::collect();
            let mut entries: Vec<(String, Zval)> = vec![
                ("connects".into(), long_zval(m.connects as i64)),
                ("connect_errors".into(), long_zval(m.connect_errors as i64)),
                ("reconnects".into(), long_zval(m.reconnects as i64)),
                (
                    "validation_failures".into(),
                    long_zval(m.validation_failures as i64),
                ),
                (
                    "rollbacks_failed".into(),
                    long_zval(m.rollbacks_failed as i64),
                ),
                ("resets_failed".into(), long_zval(m.resets_failed as i64)),
                (
                    "dirty_sessions_closed".into(),
                    long_zval(m.dirty_sessions_closed as i64),
                ),
                ("removed_broken".into(), long_zval(m.removed_broken as i64)),
                (
                    "removed_expired".into(),
                    long_zval(m.removed_expired as i64),
                ),
                ("panics".into(), long_zval(m.panics as i64)),
                ("pool_exhausted".into(), long_zval(m.pool_exhausted as i64)),
                ("pool_timeouts".into(), long_zval(m.pool_timeouts as i64)),
                ("waits".into(), long_zval(m.waits as i64)),
                ("wait_ms_total".into(), long_zval(m.wait_ms_total as i64)),
                ("queries".into(), long_zval(m.queries as i64)),
                ("query_errors".into(), long_zval(m.query_errors as i64)),
                ("rows_returned".into(), long_zval(m.rows_returned as i64)),
                ("query_ms_total".into(), long_zval(m.query_ms_total as i64)),
                ("query_ms_max".into(), long_zval(m.query_ms_max as i64)),
            ];
            entries.push((
                "last_broken_reason".into(),
                crate::metrics::last_broken()
                    .map(|r| str_zval(&r))
                    .unwrap_or_else(Zval::null),
            ));
            let snaps = pool::connection_snapshots();
            let busy = snaps.iter().filter(|c| c.status == "busy").count();
            let free = snaps.iter().filter(|c| c.status == "free").count();
            entries.push(("open".into(), long_zval(snaps.len() as i64)));
            entries.push(("busy".into(), long_zval(busy as i64)));
            entries.push(("free".into(), long_zval(free as i64)));
            Ok(assoc_zval(entries))
        })
    }

    /// Reset the process-wide counters of [`Self::get_pool_stats`].
    pub fn reset_pool_stats() -> PhpResult<()> {
        guard(|| {
            MetricsSnapshot::reset();
            Ok(())
        })
    }

    /// Roll back, release the lease and remove the object from the `getInstance()` registry.
    /// Idempotent; affects every holder of the object. Child statements become invalid.
    ///
    /// ```php
    /// $db->close();
    /// $db->close(); // no-op
    /// ```
    pub fn close(&self) -> PhpResult<()> {
        guard(|| {
            close_state(&self.state);
            Ok(())
        })
    }

    /// Last error code (SQLSTATE / ORA-xxxxx) or `null`.
    ///
    /// ```php
    /// echo $db->getErrorCode();
    /// ```
    pub fn get_error_code(&self) -> Option<String> {
        self.state.borrow().error_code.clone()
    }

    /// Last error message or `null`.
    ///
    /// ```php
    /// echo $db->getErrorMessage();
    /// ```
    pub fn get_error_message(&self) -> Option<String> {
        self.state.borrow().error_message.clone()
    }
}

/// Convenience used by statements: error for a closed/stale lease.
pub fn stale_lease_error() -> ext_php_rs::exception::PhpException {
    connection_error("connection was closed or replaced; statement is no longer valid")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn connection_lost_detection() {
        use crate::error::DbError;
        assert!(Error::Connection("closed".into()).is_connection_lost());
        assert!(Error::Db(DbError::oracle(3113, "eof")).is_connection_lost());
        assert!(Error::Db(DbError::oracle(-1080, "closed")).is_connection_lost());
        assert!(!Error::Db(DbError::oracle(942, "no table")).is_connection_lost());
        assert!(!Error::Db(DbError::pg("42P01", "no table")).is_connection_lost());
    }
}
