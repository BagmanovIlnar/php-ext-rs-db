//! `RsDataBaseLob` — chunked LOB reader/writer (bug.md §5.3, §11.5).
//!
//! Created by `RsDataBasePrepare::fetchLobStream()` from a one-row SELECT.
//! PostgreSQL: the column is a large-object `oid`; Oracle: CLOB / NCLOB / BLOB.
//! The LOB stays open on the leased connection until `close()` (or the object is
//! destroyed); any other statement on that connection closes it first.
//!
//! # Example (PHP)
//!
//! ```php
//! $q = $db->prepare('SELECT document FROM docs WHERE id = :id');
//! $q->bindValue(':id', 42);
//! $lob = $q->fetchLobStream('document');
//! while (($chunk = $lob->read(65536)) !== null) { echo $chunk; }
//! $lob->close();
//! ```

use crate::driver::{DatabaseConnection, LobInfo};
use crate::error::Error;
use crate::php::connect::{note_failure, run_on_connection};
use crate::php::convert::{bytes_zval, guard, PhpResult};
use crate::php::exception::{php_exception, usage_error};
use crate::php::request::StateRef;
use ext_php_rs::flags::ClassFlags;
use ext_php_rs::prelude::*;
use ext_php_rs::types::Zval;

/// PHP class `RsDataBaseLob` (final). Created by the extension only.
#[php_class]
#[php(name = "RsDataBaseLob")]
#[php(flags = ClassFlags::Final)]
pub struct RsDataBaseLob {
    state: StateRef,
    /// Lease epoch the LOB belongs to; a reconnect invalidates it.
    epoch: u64,
    /// Identity of this LOB on the connection (`ConnState::open_lob`).
    id: u64,
    binary: bool,
    writable: bool,
    closed: bool,
}

impl RsDataBaseLob {
    pub fn new(state: StateRef, info: LobInfo) -> Self {
        static IDS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let id = IDS.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
        let epoch = state.borrow().epoch;
        state.borrow_mut().open_lob = id;
        Self {
            state,
            epoch,
            id,
            binary: info.binary,
            writable: info.writable,
            closed: false,
        }
    }

    fn check(&self) -> PhpResult<()> {
        if self.closed {
            return Err(usage_error("the LOB is closed"));
        }
        let s = self.state.borrow();
        if s.epoch != self.epoch || s.closed {
            return Err(usage_error(
                "the connection was reconnected or closed; the LOB is no longer valid",
            ));
        }
        // Only the newest LOB object addresses the connection's LOB: an older
        // object would otherwise read or write somebody else's data.
        if s.open_lob != self.id {
            return Err(usage_error(
                "the LOB is no longer active: another fetchLobStream() or statement replaced it",
            ));
        }
        Ok(())
    }

    fn with_conn<T>(
        &self,
        f: impl FnOnce(&mut DatabaseConnection) -> Result<T, Error>,
    ) -> PhpResult<T> {
        self.check()?;
        run_on_connection(&self.state, f).map_err(|e| php_exception(note_failure(&self.state, e)))
    }
}

impl RsDataBaseLob {
    /// Release the server-side LOB if this object is still the open one: an
    /// older object destroyed after a newer `fetchLobStream()` must not close it.
    fn release(state: &StateRef, id: u64) {
        if state.borrow_mut().open_lob == id {
            state.borrow_mut().open_lob = 0;
            // A fork() child does not hold the LOB: no new connection just to close it.
            if state.borrow().pid == std::process::id() {
                let _ = run_on_connection(state, |c| {
                    c.close_lob();
                    Ok(())
                });
            }
        }
    }
}

impl Drop for RsDataBaseLob {
    /// Like `RsDataBaseConnect::drop`: a panic must not escape a destructor
    /// (it would abort the process inside PHP's refcounting).
    fn drop(&mut self) {
        self.closed = true;
        let state = self.state.clone();
        let id = self.id;
        let _ =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| Self::release(&state, id)));
    }
}

#[php_impl]
impl RsDataBaseLob {
    /// Private constructor; use `RsDataBasePrepare::fetchLobStream()`.
    #[php(vis = "private")]
    pub fn __construct() -> PhpResult<Self> {
        Err(usage_error(
            "RsDataBaseLob cannot be instantiated; use RsDataBasePrepare::fetchLobStream()",
        ))
    }

    /// Read up to `$length` bytes at the current position; `null` at the end of the LOB.
    /// A CLOB returns whole characters: a `$length` shorter than the next
    /// character returns that one character (up to 4 bytes).
    /// CLOB content is returned as UTF-8 bytes.
    ///
    /// ```php
    /// while (($chunk = $lob->read(65536)) !== null) { echo $chunk; }
    /// ```
    #[php(defaults(length = 65536))]
    pub fn read(&mut self, length: i64) -> PhpResult<Option<Zval>> {
        guard(|| {
            if !(1..=1_048_576).contains(&length) {
                return Err(usage_error("read(): length must be 1..1048576"));
            }
            let data = self.with_conn(|c| c.read_lob(length as usize))?;
            Ok(if data.is_empty() {
                None
            } else {
                Some(bytes_zval(&data))
            })
        })
    }

    /// Read the whole remainder (bounded by `rs_database_connect.lob_max_bytes`).
    pub fn read_all(&mut self) -> PhpResult<Option<Zval>> {
        guard(|| {
            // Counted in bytes as read: a CLOB `getSize()` is in characters.
            // Over the limit → the position goes back to where it was, nothing is lost.
            let max = crate::config::GlobalConfig::get().lob_max_bytes as u64;
            let start = self.with_conn(|c| c.lob_position())?;
            let mut out: Vec<u8> = Vec::new();
            while let Some(chunk) = self.read(1_048_576)? {
                let bytes = chunk.binary::<u8>().unwrap_or_default();
                if out.len() as u64 + bytes.len() as u64 > max {
                    self.with_conn(|c| c.seek_lob(start))?;
                    return Err(usage_error(format!(
                        "readAll(): LOB exceeds lob_max_bytes={max}; read it in chunks"
                    )));
                }
                out.extend_from_slice(&bytes);
            }
            Ok(if out.is_empty() {
                None
            } else {
                Some(bytes_zval(&out))
            })
        })
    }

    /// Write `$data` at the current position; returns the number of bytes written.
    /// Oracle requires the row to be locked (`SELECT ... FOR UPDATE` inside a transaction).
    pub fn write(&mut self, data: &Zval) -> PhpResult<i64> {
        guard(|| {
            let bytes = data
                .dereference()
                .binary::<u8>()
                .ok_or_else(|| usage_error("write(): string expected"))?;
            if !self.writable {
                return Err(usage_error(
                    "write(): the LOB is read-only (PostgreSQL: access_mode=ro; Oracle: SELECT ... FOR UPDATE)",
                ));
            }
            let n = self.with_conn(|c| c.write_lob(&bytes))?;
            Ok(n as i64)
        })
    }

    /// Move the position to `$offset` (bytes; characters for CLOB / NCLOB — Oracle's unit).
    pub fn seek(&mut self, offset: i64) -> PhpResult<()> {
        guard(|| {
            if offset < 0 {
                return Err(usage_error("seek(): offset must be >= 0"));
            }
            self.with_conn(|c| c.seek_lob(offset as u64))?;
            Ok(())
        })
    }

    /// `true` when the position is at the end of the LOB.
    pub fn eof(&self) -> PhpResult<bool> {
        guard(|| self.with_conn(|c| c.lob_eof()))
    }

    /// Current size in bytes (characters for CLOB), live from the server after `write()`.
    pub fn get_size(&self) -> PhpResult<i64> {
        guard(|| Ok(self.with_conn(|c| c.lob_size())? as i64))
    }

    /// `false` for CLOB / NCLOB, `true` for BLOB (and PostgreSQL large objects).
    pub fn is_binary(&self) -> bool {
        self.binary
    }

    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Release the LOB on the server. Idempotent.
    pub fn close(&mut self) -> PhpResult<()> {
        guard(|| {
            if !self.closed {
                self.closed = true;
                Self::release(&self.state, self.id);
            }
            Ok(())
        })
    }
}
