//! Database drivers (PostgreSQL, Oracle).

#[cfg(feature = "postgres")]
pub mod pg_codec;
#[cfg(feature = "postgres")]
pub mod postgres;

#[cfg(feature = "oracle")]
pub mod oracle;

use crate::bind_value::{BindSpec, BindValue};
use crate::config::SessionResetMode;
use crate::dsn::{ColumnCase, DriverKind, Dsn};
use crate::error::Error;
use crate::tx::TxSnapshot;

/// One cell in a fetched row.
#[derive(Debug, Clone, PartialEq)]
pub enum DbValue {
    Null,
    Integer(i64),
    Float(f64),
    Boolean(bool),
    String(String),
    Bytes(Vec<u8>),
    /// One-dimensional array (PostgreSQL arrays).
    Array(Vec<DbValue>),
}

/// Column metadata for a result set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnInfo {
    pub name: String,
}

/// In-memory result of a query (all rows fetched).
#[derive(Debug, Clone, PartialEq)]
pub struct RowSet {
    pub columns: Vec<ColumnInfo>,
    pub rows: Vec<Vec<DbValue>>,
}

/// Open LOB description (bug.md §5.3 / §11.5).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LobInfo {
    pub size: u64,
    /// BLOB (bytes) vs CLOB (text).
    pub binary: bool,
    /// Writes are possible (Oracle: requires `SELECT ... FOR UPDATE` in a transaction).
    pub writable: bool,
}

/// Outcome of a statement that may not return rows.
#[derive(Debug, Clone, PartialEq)]
pub struct ExecuteOutcome {
    pub rows_affected: u64,
    pub rowset: Option<RowSet>,
    pub sqlstate: Option<String>,
    pub message: Option<String>,
    /// OUT CURSOR / refcursor results keyed by bind name (without leading `:`).
    pub out_cursors: Vec<(String, RowSet)>,
    /// Scalar OUT/IN OUT values keyed by bind name (Oracle named OUT, etc.).
    pub out_binds: Vec<(String, BindValue)>,
}

impl ExecuteOutcome {
    pub fn empty_ok(rows_affected: u64) -> Self {
        Self {
            rows_affected,
            rowset: None,
            sqlstate: None,
            message: None,
            out_cursors: Vec::new(),
            out_binds: Vec::new(),
        }
    }

    pub fn with_rowset(rows_affected: u64, rowset: RowSet) -> Self {
        Self {
            rows_affected,
            rowset: Some(rowset),
            sqlstate: None,
            message: None,
            out_cursors: Vec::new(),
            out_binds: Vec::new(),
        }
    }
}

/// Driver contract (bug.md §12A). Every driver implements it; the pool, the PHP
/// layer and the transaction model only ever see `Box<dyn DatabaseDriver>`.
pub trait DatabaseDriver: Send {
    fn driver_kind(&self) -> DriverKind;

    /// Open a new physical connection. Not part of the object-safe surface:
    /// dispatch lives in [`crate::driver::connect`].
    fn ping(&mut self) -> Result<bool, Error>;
    fn begin(&mut self) -> Result<(), Error>;
    fn commit(&mut self) -> Result<(), Error>;
    fn rollback(&mut self) -> Result<(), Error>;
    /// Nested transaction level: `SAVEPOINT` + level + 1.
    fn savepoint(&mut self, name: &str) -> Result<(), Error>;
    /// `RELEASE SAVEPOINT` (Oracle: bookkeeping only) + level - 1.
    fn release_savepoint(&mut self, name: &str) -> Result<(), Error>;
    fn rollback_to_savepoint(&mut self, name: &str) -> Result<(), Error>;
    /// User-named savepoint; the nesting level is untouched.
    fn named_savepoint(&mut self, name: &str) -> Result<(), Error>;
    /// Snapshot of the driver-owned transaction state (level, physical, aborted).
    fn tx_state(&self) -> TxSnapshot;

    /// Open a streaming SELECT (bug.md §9 P3, §11.1); returns the column list and
    /// the id of the new stream. One stream per connection; any other statement
    /// closes it first.
    fn open_stream(
        &mut self,
        _sql: &str,
        _binds: &[BindSpec],
        _column_case: ColumnCase,
    ) -> Result<(Vec<ColumnInfo>, u64), Error> {
        Err(Error::Driver(
            "streaming is not supported by this driver".into(),
        ))
    }
    /// Fetch up to `batch` rows of the stream `id`; `Ok(None)` when exhausted.
    /// An error when that stream was closed by another operation before its end
    /// or replaced by a newer stream: a statement never reads another statement's rows.
    fn fetch_stream(&mut self, _id: u64, _batch: usize) -> Result<Option<RowSet>, Error> {
        Err(Error::Driver("no open stream".into()))
    }
    /// Drop the open stream (if any): every other operation on the connection calls this first.
    fn close_stream(&mut self) {}
    /// Drop the open stream only if it is `id`: a statement's `free()` must not end a newer stream.
    fn end_stream(&mut self, _id: u64) {}
    /// Whether the pool may hand this connection to the next lease after the
    /// session reset (false: the application changed state the reset undoes not).
    fn session_reusable(&self) -> bool {
        true
    }

    /// Run the one-row `sql` and keep the LOB of column `column` (first column
    /// when empty) open for chunked access. PostgreSQL: the column is a
    /// large-object `oid`; Oracle: CLOB / NCLOB / BLOB.
    fn open_lob(
        &mut self,
        _sql: &str,
        _binds: &[BindSpec],
        _column: &str,
    ) -> Result<LobInfo, Error> {
        Err(Error::Driver(
            "LOB streaming is not supported by this driver".into(),
        ))
    }
    /// Up to `len` bytes from the open LOB at the current position; empty at end.
    fn read_lob(&mut self, _len: usize) -> Result<Vec<u8>, Error> {
        Err(Error::Driver("no open LOB".into()))
    }
    /// Write `data` at the current position; returns the byte count written.
    fn write_lob(&mut self, _data: &[u8]) -> Result<usize, Error> {
        Err(Error::Driver("no open LOB".into()))
    }
    fn seek_lob(&mut self, _offset: u64) -> Result<(), Error> {
        Err(Error::Driver("no open LOB".into()))
    }
    fn lob_size(&self) -> Result<u64, Error> {
        Err(Error::Driver("no open LOB".into()))
    }
    fn lob_eof(&self) -> Result<bool, Error> {
        Err(Error::Driver("no open LOB".into()))
    }
    /// Current position in LOB units (bytes; characters for CLOB/NCLOB); `Err` when no LOB is open.
    fn lob_position(&self) -> Result<u64, Error> {
        Err(Error::Driver("no open LOB".into()))
    }
    /// Release the LOB.
    fn close_lob(&mut self) {}
    /// A LOB is open on this connection.
    fn lob_open(&self) -> bool {
        false
    }

    fn execute_simple(&mut self, sql: &str) -> Result<ExecuteOutcome, Error>;
    fn prepare_execute_specs(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column_case: ColumnCase,
    ) -> Result<ExecuteOutcome, Error>;
    fn discard_session(&mut self, mode: SessionResetMode) -> Result<(), Error>;
    /// Materialize a PostgreSQL refcursor portal into a [`RowSet`].
    fn fetch_refcursor(
        &mut self,
        _portal_name: &str,
        _column_case: ColumnCase,
    ) -> Result<RowSet, Error> {
        Err(Error::Driver("fetch_refcursor is PostgreSQL-only".into()))
    }
    /// Positional binds (`$1..$n` / Oracle named `p1..pn`), type inferred per value.
    fn prepare_execute(
        &mut self,
        sql: &str,
        binds: &[BindValue],
        column_case: ColumnCase,
    ) -> Result<ExecuteOutcome, Error> {
        let specs: Vec<BindSpec> = binds
            .iter()
            .enumerate()
            .map(|(i, v)| {
                BindSpec::new(
                    format!("p{}", i + 1),
                    v.clone(),
                    v.inferred_type_name(),
                    None,
                    false,
                )
            })
            .collect();
        self.prepare_execute_specs(sql, &specs, column_case)
    }
    fn close(self: Box<Self>);
}

/// Active physical connection (driver-specific, behind the contract).
pub type DatabaseConnection = Box<dyn DatabaseDriver>;

/// Open a connection from a parsed DSN.
pub fn connect(dsn: &Dsn) -> Result<DatabaseConnection, Error> {
    match dsn.driver {
        #[cfg(feature = "postgres")]
        DriverKind::Pg => Ok(Box::new(postgres::PgConnection::connect(dsn)?)),
        #[cfg(not(feature = "postgres"))]
        DriverKind::Pg => Err(Error::Driver("postgres feature disabled".into())),
        #[cfg(feature = "oracle")]
        DriverKind::Oci8 => Ok(Box::new(oracle::OracleConnection::connect(dsn)?)),
        #[cfg(not(feature = "oracle"))]
        DriverKind::Oci8 => Err(Error::Driver("oracle feature disabled".into())),
    }
}

#[cfg(feature = "postgres")]
impl DatabaseDriver for postgres::PgConnection {
    fn driver_kind(&self) -> DriverKind {
        DriverKind::Pg
    }
    fn ping(&mut self) -> Result<bool, Error> {
        postgres::PgConnection::ping(self)
    }
    fn begin(&mut self) -> Result<(), Error> {
        postgres::PgConnection::begin(self)
    }
    fn commit(&mut self) -> Result<(), Error> {
        postgres::PgConnection::commit(self)
    }
    fn rollback(&mut self) -> Result<(), Error> {
        postgres::PgConnection::rollback(self)
    }
    fn savepoint(&mut self, name: &str) -> Result<(), Error> {
        postgres::PgConnection::savepoint(self, name)
    }
    fn release_savepoint(&mut self, name: &str) -> Result<(), Error> {
        postgres::PgConnection::release_savepoint(self, name)
    }
    fn rollback_to_savepoint(&mut self, name: &str) -> Result<(), Error> {
        postgres::PgConnection::rollback_to_savepoint(self, name)
    }
    fn named_savepoint(&mut self, name: &str) -> Result<(), Error> {
        postgres::PgConnection::named_savepoint(self, name)
    }
    fn tx_state(&self) -> TxSnapshot {
        postgres::PgConnection::tx_state(self)
    }
    fn open_stream(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        cc: ColumnCase,
    ) -> Result<(Vec<ColumnInfo>, u64), Error> {
        postgres::PgConnection::open_stream(self, sql, binds, cc)
    }
    fn fetch_stream(&mut self, id: u64, batch: usize) -> Result<Option<RowSet>, Error> {
        postgres::PgConnection::fetch_stream(self, id, batch)
    }
    fn close_stream(&mut self) {
        postgres::PgConnection::close_stream(self)
    }
    fn end_stream(&mut self, id: u64) {
        postgres::PgConnection::end_stream(self, id)
    }
    fn open_lob(&mut self, sql: &str, binds: &[BindSpec], column: &str) -> Result<LobInfo, Error> {
        postgres::PgConnection::open_lob(self, sql, binds, column)
    }
    fn read_lob(&mut self, len: usize) -> Result<Vec<u8>, Error> {
        postgres::PgConnection::read_lob(self, len)
    }
    fn write_lob(&mut self, data: &[u8]) -> Result<usize, Error> {
        postgres::PgConnection::write_lob(self, data)
    }
    fn seek_lob(&mut self, offset: u64) -> Result<(), Error> {
        postgres::PgConnection::seek_lob(self, offset)
    }
    fn lob_size(&self) -> Result<u64, Error> {
        postgres::PgConnection::lob_size(self)
    }
    fn lob_eof(&self) -> Result<bool, Error> {
        postgres::PgConnection::lob_eof(self)
    }
    fn lob_position(&self) -> Result<u64, Error> {
        postgres::PgConnection::lob_position(self)
    }
    fn close_lob(&mut self) {
        postgres::PgConnection::close_lob(self)
    }
    fn lob_open(&self) -> bool {
        postgres::PgConnection::lob_open(self)
    }
    fn execute_simple(&mut self, sql: &str) -> Result<ExecuteOutcome, Error> {
        postgres::PgConnection::execute_simple(self, sql)
    }
    fn prepare_execute_specs(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column_case: ColumnCase,
    ) -> Result<ExecuteOutcome, Error> {
        postgres::PgConnection::prepare_execute_specs(self, sql, binds, column_case)
    }
    fn session_reusable(&self) -> bool {
        postgres::PgConnection::session_reusable(self)
    }
    fn discard_session(&mut self, mode: SessionResetMode) -> Result<(), Error> {
        postgres::PgConnection::discard_session(self, mode)
    }
    fn fetch_refcursor(&mut self, portal: &str, column_case: ColumnCase) -> Result<RowSet, Error> {
        postgres::PgConnection::fetch_refcursor(self, portal, column_case)
    }
    fn close(self: Box<Self>) {
        postgres::PgConnection::close(*self)
    }
}

#[cfg(feature = "oracle")]
impl DatabaseDriver for oracle::OracleConnection {
    fn driver_kind(&self) -> DriverKind {
        DriverKind::Oci8
    }
    fn ping(&mut self) -> Result<bool, Error> {
        oracle::OracleConnection::ping(self)
    }
    fn begin(&mut self) -> Result<(), Error> {
        oracle::OracleConnection::begin(self)
    }
    fn commit(&mut self) -> Result<(), Error> {
        oracle::OracleConnection::commit(self)
    }
    fn rollback(&mut self) -> Result<(), Error> {
        oracle::OracleConnection::rollback(self)
    }
    fn savepoint(&mut self, name: &str) -> Result<(), Error> {
        oracle::OracleConnection::savepoint(self, name)
    }
    fn release_savepoint(&mut self, name: &str) -> Result<(), Error> {
        oracle::OracleConnection::release_savepoint(self, name)
    }
    fn rollback_to_savepoint(&mut self, name: &str) -> Result<(), Error> {
        oracle::OracleConnection::rollback_to_savepoint(self, name)
    }
    fn named_savepoint(&mut self, name: &str) -> Result<(), Error> {
        oracle::OracleConnection::named_savepoint(self, name)
    }
    fn tx_state(&self) -> TxSnapshot {
        oracle::OracleConnection::tx_state(self)
    }
    fn open_stream(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        cc: ColumnCase,
    ) -> Result<(Vec<ColumnInfo>, u64), Error> {
        oracle::OracleConnection::open_stream(self, sql, binds, cc)
    }
    fn fetch_stream(&mut self, id: u64, batch: usize) -> Result<Option<RowSet>, Error> {
        oracle::OracleConnection::fetch_stream(self, id, batch)
    }
    fn close_stream(&mut self) {
        oracle::OracleConnection::close_stream(self)
    }
    fn end_stream(&mut self, id: u64) {
        oracle::OracleConnection::end_stream(self, id)
    }
    fn open_lob(&mut self, sql: &str, binds: &[BindSpec], column: &str) -> Result<LobInfo, Error> {
        oracle::OracleConnection::open_lob(self, sql, binds, column)
    }
    fn read_lob(&mut self, len: usize) -> Result<Vec<u8>, Error> {
        oracle::OracleConnection::read_lob(self, len)
    }
    fn write_lob(&mut self, data: &[u8]) -> Result<usize, Error> {
        oracle::OracleConnection::write_lob(self, data)
    }
    fn seek_lob(&mut self, offset: u64) -> Result<(), Error> {
        oracle::OracleConnection::seek_lob(self, offset)
    }
    fn lob_size(&self) -> Result<u64, Error> {
        oracle::OracleConnection::lob_size(self)
    }
    fn lob_eof(&self) -> Result<bool, Error> {
        oracle::OracleConnection::lob_eof(self)
    }
    fn lob_position(&self) -> Result<u64, Error> {
        oracle::OracleConnection::lob_position(self)
    }
    fn close_lob(&mut self) {
        oracle::OracleConnection::close_lob(self)
    }
    fn lob_open(&self) -> bool {
        oracle::OracleConnection::lob_open(self)
    }
    fn execute_simple(&mut self, sql: &str) -> Result<ExecuteOutcome, Error> {
        oracle::OracleConnection::execute_simple(self, sql)
    }
    fn prepare_execute_specs(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column_case: ColumnCase,
    ) -> Result<ExecuteOutcome, Error> {
        oracle::OracleConnection::prepare_execute_specs(self, sql, binds, column_case)
    }
    fn discard_session(&mut self, mode: SessionResetMode) -> Result<(), Error> {
        oracle::OracleConnection::discard_session(self, mode)
    }
    fn session_reusable(&self) -> bool {
        oracle::OracleConnection::session_reusable(self)
    }
    fn close(self: Box<Self>) {
        oracle::OracleConnection::close(*self)
    }
}
