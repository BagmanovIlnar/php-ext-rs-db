//! PHP exception classes and mapping from the core [`Error`] type.
//!
//! Hierarchy:
//!
//! ```text
//! \Exception
//! └── RsDataBaseException
//!     ├── RsDataBaseConnectionException   (connect failure, closed/broken connection)
//!     ├── RsDataBasePoolExhaustedException (pool is full, waiting is pointless - NTS)
//!     └── RsDataBasePoolTimeoutException   (pool_wait_timeout_ms elapsed - ZTS)
//! ```
//!
//! Classes are registered by [`register_classes`] (not `#[php_class]`) so file/line/trace work.
//!
//! `RsDataBaseException` is the only non-`final` class: the three specialised
//! exceptions extend it, so PHP code can `catch (RsDataBaseException $e)`.
//!
//! # Example (PHP)
//!
//! ```php
//! try {
//!     $db = RsDataBaseConnect::getInstance('pg://u:p@host/db');
//! } catch (RsDataBasePoolExhaustedException $e) {
//!     // too many leases for this DSN in this process
//! } catch (RsDataBaseConnectionException $e) {
//!     // cannot connect
//! } catch (RsDataBaseException $e) {
//!     // everything else (bad DSN, bad SQL usage, ...)
//! }
//! ```

use crate::error::Error;
use crate::php::convert::{assoc_zval, bool_zval, str_zval};
use ext_php_rs::builders::ClassBuilder;
use ext_php_rs::exception::PhpException;
use ext_php_rs::flags::ClassFlags;
use ext_php_rs::types::Zval;
use ext_php_rs::zend::{ce, ClassEntry};
use std::sync::atomic::{AtomicPtr, Ordering};

/// Names of the registered PHP exception classes.
pub const BASE: &str = "RsDataBaseException";
/// See [`register_classes`].
pub const CONNECTION: &str = "RsDataBaseConnectionException";
/// See [`register_classes`].
pub const POOL_EXHAUSTED: &str = "RsDataBasePoolExhaustedException";
/// See [`register_classes`].
pub const POOL_TIMEOUT: &str = "RsDataBasePoolTimeoutException";

/// Class entry of `RsDataBaseException`, stored at registration (class lookup by name
/// does not work yet during `MINIT`).
static BASE_CE: AtomicPtr<ClassEntry> = AtomicPtr::new(std::ptr::null_mut());

fn base_ce() -> &'static ClassEntry {
    let p = BASE_CE.load(Ordering::Acquire);
    if p.is_null() {
        ce::exception()
    } else {
        // SAFETY: pointer comes from zend_register_internal_class_ex and lives for the process.
        unsafe { &*p }
    }
}

/// Register the four exception classes (called from `MINIT`).
///
/// The classes are registered with `ClassBuilder` *without* a Rust-backed object, so they
/// inherit `\Exception`'s object constructor. That is what fills `file`, `line` and `trace`
/// of the exception (a `#[php_class]` exception would report line 0 / no trace).
///
/// - `RsDataBaseException` - base class, not final.
/// - `RsDataBaseConnectionException`, `RsDataBasePoolExhaustedException`,
///   `RsDataBasePoolTimeoutException` - `final`, extend the base class.
///
/// # Example (PHP)
///
/// ```php
/// try { RsDataBaseConnect::getInstance('bad'); }
/// catch (RsDataBaseException $e) { echo $e->getFile(), ':', $e->getLine(); }
/// ```
pub fn register_classes() -> Result<(), String> {
    ClassBuilder::new(BASE)
        .extends((ce::exception, "\\Exception"))
        .registration(|ce, _| BASE_CE.store(ce as *mut ClassEntry, Ordering::Release))
        .register()
        .map_err(|e| format!("cannot register {}: {:?}", BASE, e))?;
    for name in [CONNECTION, POOL_EXHAUSTED, POOL_TIMEOUT] {
        ClassBuilder::new(name)
            .extends((base_ce, BASE))
            .flags(ClassFlags::Final)
            .registration(|_, _| {})
            .register()
            .map_err(|e| format!("cannot register {}: {:?}", name, e))?;
    }
    Ok(())
}

/// Build an exception of the registered class `name` (falls back to `\Exception`).
fn exception_of(name: &str, msg: String) -> PhpException {
    let ce = ClassEntry::try_find(name).unwrap_or_else(ce::exception);
    PhpException::new(msg, 0, ce)
}

/// Message without the `Display` prefix (`"Driver error: "`, ...), as shown to PHP users.
///
/// # Example
///
/// ```ignore
/// assert_eq!(error_message(&Error::Sql("bad".into())), "bad");
/// ```
pub fn error_message(e: &Error) -> String {
    match e {
        Error::Dsn(m)
        | Error::Connection(m)
        | Error::Sql(m)
        | Error::Bind(m)
        | Error::Driver(m)
        | Error::Internal(m) => m.clone(),
        Error::Db(d) => d.message.clone(),
        Error::PoolExhausted | Error::PoolTimeout => e.to_string(),
    }
}

/// Split an error into `(server code or None, message)`; the code comes from the
/// classified `Error::Db` variant, never from message text.
///
/// # Example
///
/// ```ignore
/// let (code, msg) = error_parts(&Error::Db(DbError::pg("42P01", "no table")));
/// assert_eq!(code.as_deref(), Some("42P01"));
/// assert_eq!(msg, "no table");
/// ```
pub fn error_parts(e: &Error) -> (Option<String>, String) {
    (e.code().map(str::to_string), error_message(e))
}

/// `getErrorInfo()` array: classified error for programmatic decisions (bug.md §12C).
pub fn error_info_zval(e: &Error) -> Zval {
    let mut entries: Vec<(String, Zval)> = vec![("kind".into(), str_zval(e.kind().as_str()))];
    if let Some(c) = e.code() {
        entries.push(("code".into(), str_zval(c)));
    }
    entries.push(("message".into(), str_zval(&error_message(e))));
    entries.push(("retryable".into(), bool_zval(e.is_retryable())));
    entries.push(("connection_lost".into(), bool_zval(e.is_connection_lost())));
    entries.push((
        "transaction_aborted".into(),
        bool_zval(e.is_transaction_aborted()),
    ));
    assoc_zval(entries)
}

/// Map a core error to the matching PHP exception class (no `From` impl:
/// orphan rule — `Error` lives in `rs-db-core`, `PhpException` in ext-php-rs).
///
/// # Example
///
/// ```ignore
/// let ex = php_exception(Error::PoolExhausted); // RsDataBasePoolExhaustedException
/// ```
pub fn php_exception(e: Error) -> PhpException {
    let msg = error_message(&e);
    // A lost connection is `RsDataBaseConnectionException` whatever carries it:
    // `Error::Db` with its code (kept for `getErrorInfo()`), or the text of a
    // code-less driver error (a LOB read after the session was killed:
    // "DPI-1080: connection was closed by ORA-03113").
    let lost = e.is_connection_lost();
    match e {
        Error::PoolExhausted => exception_of(POOL_EXHAUSTED, msg),
        Error::PoolTimeout => exception_of(POOL_TIMEOUT, msg),
        _ if lost => exception_of(CONNECTION, msg),
        _ => exception_of(BASE, msg),
    }
}

/// Shortcut: plain `RsDataBaseException` with the given message.
///
/// # Example
///
/// ```ignore
/// return Err(usage_error("execute() must be called before fetchRow()"));
/// ```
pub fn usage_error(msg: impl Into<String>) -> PhpException {
    exception_of(BASE, msg.into())
}

/// Shortcut: `RsDataBaseConnectionException` with the given message.
///
/// # Example
///
/// ```ignore
/// return Err(connection_error("connection is closed"));
/// ```
pub fn connection_error(msg: impl Into<String>) -> PhpException {
    exception_of(CONNECTION, msg.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_code_sqlstate_and_ora() {
        use crate::error::DbError;
        let (code, msg) = error_parts(&Error::Db(DbError::pg("42P01", "no table")));
        assert_eq!(code.as_deref(), Some("42P01"));
        assert_eq!(msg, "no table");
        let (code, msg) = error_parts(&Error::Db(DbError::oracle(
            942,
            "table or view does not exist",
        )));
        assert_eq!(code.as_deref(), Some("ORA-00942"));
        assert_eq!(msg, "table or view does not exist");
        // Code-less driver errors (socket, ODPI-C) carry no server code.
        assert_eq!(
            error_parts(&Error::Driver("connection reset".into())).0,
            None
        );
    }
}
