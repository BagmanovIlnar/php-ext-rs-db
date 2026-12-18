//! PostgreSQL driver (`postgres` + `postgres-openssl`).
//!
//! Includes per-connection LRU statement cache, one-shot stale-plan retry,
//! COLLECTION/TDO mapping, LOB limits (via BindSpec), and refcursor FETCH.

use crate::bind_value::{bind_type, BindSpec, BindValue};
use crate::config::{GlobalConfig, SessionResetMode};
use crate::driver::pg_codec::{bind_to_text_param, decode_cell, Raw};
use crate::driver::{ColumnInfo, DbValue, ExecuteOutcome, LobInfo, RowSet};
use crate::dsn::{ColumnCase, DriverKind, Dsn, PgSslMode};
use crate::error::{DbError, Error};
use crate::sql::tokenizer::statement_effects;
use crate::tx::{TransactionState, TxSnapshot};
use fallible_iterator::FallibleIterator;
use postgres::{Client, NoTls, Row, RowIter, Statement};
use postgres_openssl::MakeTlsConnector;
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, Instant};

const STREAM_CLOSED: &str =
    "the stream was closed by another operation on this connection before all rows were fetched";
const STREAM_REPLACED: &str =
    "this statement's stream was replaced by another statement on this connection";
const STMT_SAVEPOINT: &str = "RSDB_STMT";
/// Hard timeout for session reset on release (plan: 5s).
const SESSION_RESET_TIMEOUT_MS: u64 = 5_000;

/// PostgreSQL physical connection wrapper.
pub struct PgConnection {
    /// Declared before `client`: fields drop in this order, and the stream
    /// borrows the client (see the `transmute` in `open_stream`).
    stream: Option<PgStream>,
    /// Boxed so its address is fixed: the open stream borrows it.
    client: Box<Client>,
    /// Open large object (bug.md §5.3 / §11.5): a server-side descriptor that
    /// lives inside the current transaction (`lo_open`/`loread`/`lowrite`).
    lob: Option<PgLob>,
    /// Single source of truth for transaction bookkeeping (bug.md §12B).
    tx: TransactionState,
    statement_rollback: bool,
    stmt_cache: StmtCache,
    /// `access_mode=ro`: large objects open read-only, `isWritable()` is false.
    read_only: bool,
    /// Inside `with_statement_savepoint`: a failed statement can be undone with
    /// `ROLLBACK TO SAVEPOINT` (the statement savepoint is raw SQL, so `tx`
    /// does not know it).
    stmt_savepoint_open: bool,
    /// Id of the next stream (never 0): a fetch names the stream it reads, so
    /// an old statement never reads (or ends) a newer stream.
    next_stream_id: u64,
    /// The stream `close_stream()` closed last and whether rows were left
    /// unread: its reader gets an error, not a silent end of data.
    closed_stream: Option<(u64, bool)>,
    /// The application changed session state a reset cannot undo (session-level
    /// advisory locks) or dropped the cached prepared statements (`DISCARD`,
    /// `DEALLOCATE`): closed at release instead of reused.
    session_dirty: bool,
}

struct PgLob {
    fd: i32,
    size: u64,
    pos: u64,
}

/// `INV_WRITE` (0x20000) | `INV_READ` (0x40000) — libpq-fs.h.
const LO_RW: i32 = 0x2_0000 | 0x4_0000;
/// `INV_READ` only: a read-only connection (`access_mode=ro`) cannot open a
/// large object for writing.
const LO_RO: i32 = 0x4_0000;

/// A lazily fetched SELECT (bug.md §9 P3 / §11.1). `iter` borrows the boxed
/// `Client`; nothing else may touch the client while the stream is open
/// (`close_stream` runs first in every other statement path).
struct PgStream {
    id: u64,
    iter: RowIter<'static>,
    /// Keeps the column metadata (types, names) for the batches.
    stmt: Statement,
    column_case: ColumnCase,
    done: bool,
}

struct StmtCache {
    max: usize,
    order: VecDeque<String>,
    map: HashMap<String, Statement>,
    // Server-side statements need no bookkeeping here: tokio-postgres sends
    // `Close` + `Sync` for a statement when its last `Statement` handle is dropped
    // (`StatementInner::drop`), so an evicted entry and a cache-off preparation
    // are deallocated on the server at once (bug.md §6.2 assumed otherwise —
    // refuted by test: 70 statements with `stmt_cache_size=0` leave 1 on the server).
}

impl StmtCache {
    /// `max == 0` disables caching entirely (bug.md §6.2).
    fn new(max: usize) -> Self {
        Self {
            max,
            order: VecDeque::new(),
            map: HashMap::new(),
        }
    }

    fn clear(&mut self) {
        self.order.clear();
        self.map.clear();
    }

    fn remove(&mut self, sql: &str) {
        self.map.remove(sql);
        self.order.retain(|s| s != sql);
    }

    fn get_cloned(&mut self, sql: &str) -> Option<Statement> {
        if self.map.contains_key(sql) {
            if let Some(pos) = self.order.iter().position(|s| s == sql) {
                let key = self.order.remove(pos).unwrap();
                self.order.push_back(key);
            }
            self.map.get(sql).cloned()
        } else {
            None
        }
    }

    /// Insert a freshly prepared statement, evicting the least recently used
    /// entries. No server call: dropping the evicted `Statement` is what
    /// deallocates it on the server (see the note on the struct).
    fn insert(&mut self, sql: String, stmt: Statement) {
        if self.max == 0 {
            return; // disabled: every statement is prepared, used and deallocated on drop
        }
        if let Some(slot) = self.map.get_mut(&sql) {
            *slot = stmt;
            return;
        }
        while self.map.len() >= self.max {
            match self.order.pop_front() {
                Some(old) => {
                    self.map.remove(&old);
                }
                None => break,
            }
        }
        self.order.push_back(sql.clone());
        self.map.insert(sql, stmt);
    }
}

/// The statements of `DISCARD ALL` that keep prepared statements. `SET SESSION
/// AUTHORIZATION DEFAULT` is the one `RESET ALL` does not cover: a committed
/// `SET ROLE` would otherwise survive into the next lease.
const SOFT_RESET_SQL: &str = "SET SESSION AUTHORIZATION DEFAULT; RESET ALL; CLOSE ALL; \
     UNLISTEN *; SELECT pg_advisory_unlock_all(); DISCARD TEMP; DISCARD SEQUENCES";

impl PgConnection {
    pub fn connect(dsn: &Dsn) -> Result<Self, Error> {
        let cfg = GlobalConfig::get();
        let connect_ms = dsn.connect_timeout_ms.unwrap_or(cfg.connect_timeout_ms);
        let call_ms = dsn.call_timeout_ms.unwrap_or(cfg.call_timeout_ms);

        let mut pg = postgres::Config::new();
        pg.host(&dsn.host);
        pg.port(dsn.port);
        pg.user(&dsn.user);
        pg.password(&dsn.password);
        pg.dbname(&dsn.service_or_database);
        // libpq semantics: 0 = no timeout (tokio-postgres would make it 1 ms).
        if connect_ms > 0 {
            pg.connect_timeout(Duration::from_millis(connect_ms));
        }
        let deadline = (connect_ms > 0).then(|| Instant::now() + Duration::from_millis(connect_ms));

        match dsn.keepalive_s {
            // 0 = keepalives off (libpq refuses `keepalives_idle=0`).
            Some(0) => {
                pg.keepalives(false);
            }
            Some(idle) => {
                pg.keepalives(true);
                pg.keepalives_idle(Duration::from_secs(idle));
            }
            None => {}
        }

        if let Some(ref app) = dsn.application_name {
            pg.application_name(app);
        }

        let mut options = Vec::new();
        if call_ms > 0 {
            options.push(format!("-c statement_timeout={}", call_ms));
        }
        if dsn.access_mode == crate::dsn::AccessMode::ReadOnly {
            // Every transaction on this session is read-only (bug.md §11.8).
            options.push("-c default_transaction_read_only=on".to_string());
        }
        // The lexer reads `'…'` by the standard rule (no backslash escapes);
        // a server or role default of `off` would make it see a string end
        // where PostgreSQL does not. A startup option is the reset value, so
        // `RESET ALL` / `DISCARD ALL` keep it; `SET` of it is refused.
        options.push("-c standard_conforming_strings=on".to_string());
        if !options.is_empty() {
            pg.options(&options.join(" "));
        }

        let sslmode = dsn.sslmode.unwrap_or(PgSslMode::Prefer);
        // tokio-postgres negotiates by *its* ssl_mode (default Prefer: a server
        // answering "no TLS" to the SSLRequest is accepted in plain text). Our
        // openssl connector only verifies; the mode must be on the config too,
        // or `require`/`verify-*` silently downgrade — password included.
        use postgres::config::SslMode;
        pg.ssl_mode(match sslmode {
            PgSslMode::Disable => SslMode::Disable,
            PgSslMode::Prefer => SslMode::Prefer,
            PgSslMode::Require | PgSslMode::VerifyCa | PgSslMode::VerifyFull => SslMode::Require,
        });
        let client = match sslmode {
            PgSslMode::Disable => pg.connect(NoTls).map_err(map_connect_err(dsn))?,
            _ => {
                use openssl::ssl::{SslConnector, SslMethod, SslVerifyMode};
                let mut builder = SslConnector::builder(SslMethod::tls())
                    .map_err(|e| Error::Connection(e.to_string()))?;
                match sslmode {
                    PgSslMode::Require | PgSslMode::Prefer => {
                        builder.set_verify(SslVerifyMode::NONE);
                    }
                    PgSslMode::VerifyCa | PgSslMode::VerifyFull => {
                        builder.set_verify(SslVerifyMode::PEER);
                        // libpq semantics: verify-ca checks the chain only,
                        // verify-full also the host name (openssl checks it by default).
                        if matches!(sslmode, PgSslMode::VerifyCa) {
                            // openssl 0.10.81 has no const for X509_V_ERR_HOSTNAME_MISMATCH (62)
                            // and X509_V_ERR_IP_ADDRESS_MISMATCH (64: the host was given as an IP).
                            builder.set_verify_callback(SslVerifyMode::PEER, |ok, ctx| {
                                ok || matches!(ctx.error().as_raw(), 62 | 64)
                            });
                        }
                        if let Some(ref path) = dsn.sslrootcert {
                            builder
                                .set_ca_file(path)
                                .map_err(|e| Error::Connection(e.to_string()))?;
                        }
                    }
                    PgSslMode::Disable => unreachable!(),
                }
                let tls = MakeTlsConnector::new(builder.build());
                let attempt = pg.connect(tls);
                match attempt {
                    Err(e) if sslmode == PgSslMode::Prefer && !server_answered(&e) => {
                        // libpq `prefer`: TLS negotiation failed (server without
                        // TLS, handshake error) — retry without TLS. A server
                        // that *answered* (SQLSTATE: wrong password, db missing)
                        // proves TLS works, so that is never downgraded. The
                        // retry shares the one deadline: an unreachable host
                        // costs `connect_timeout_ms`, not twice that.
                        if let Some(d) = deadline {
                            let left = d.saturating_duration_since(Instant::now());
                            if left.is_zero() {
                                return Err(map_connect_err(dsn)(e));
                            }
                            pg.connect_timeout(left);
                        }
                        pg.connect(NoTls).map_err(map_connect_err(dsn))?
                    }
                    other => other.map_err(map_connect_err(dsn))?,
                }
            }
        };

        Ok(Self {
            client: Box::new(client),
            stream: None,
            lob: None,
            tx: TransactionState::default(),
            statement_rollback: dsn.statement_rollback,
            read_only: dsn.access_mode == crate::dsn::AccessMode::ReadOnly,
            stmt_savepoint_open: false,
            next_stream_id: 1,
            closed_stream: None,
            session_dirty: false,
            stmt_cache: StmtCache::new(cfg.stmt_cache_size),
        })
    }

    pub fn ping(&mut self) -> Result<bool, Error> {
        self.close_stream();
        match self.client.simple_query("SELECT 1") {
            Ok(_) => Ok(true),
            // 25P02: the server answered — the connection is alive, only the
            // transaction is aborted (`statement_rollback=off`). Not a failure.
            Err(e) if e.code() == Some(&postgres::error::SqlState::IN_FAILED_SQL_TRANSACTION) => {
                Ok(true)
            }
            Err(e) => {
                let msg = Error::sanitize_message(&e.to_string(), None);
                Err(Error::Connection(msg))
            }
        }
    }

    fn ensure_physical_tx(&mut self) -> Result<(), Error> {
        if !self.tx.physical_active() {
            // `access_mode=ro`: the mode is the transaction's own, so no session
            // default (`SET default_transaction_read_only = off`) opens a write.
            let begin = if self.read_only {
                "BEGIN READ ONLY"
            } else {
                "BEGIN"
            };
            self.client.batch_execute(begin).map_err(map_driver_err)?;
            self.tx.statement_executed();
        }
        Ok(())
    }

    pub fn tx_state(&self) -> TxSnapshot {
        self.tx.snapshot()
    }

    pub fn begin(&mut self) -> Result<(), Error> {
        // One operation at a time: transaction operations close the open stream /
        // LOB first, so their RSDB_STMT savepoint is released *before* `began()`
        // clears the savepoint stack (and no user savepoint lands after it).
        self.close_stream();
        self.close_lob();
        self.ensure_physical_tx()?;
        self.tx.began();
        Ok(())
    }

    pub fn commit(&mut self) -> Result<(), Error> {
        self.close_stream();
        self.close_lob();
        self.lob = None; // the server closes large-object descriptors at COMMIT
        if self.tx.physical_active() {
            // A failed COMMIT (deferred constraint, timeout) left nothing to
            // commit on the server — it rolled the transaction back. The
            // bookkeeping must say so, or the next statement runs as autocommit
            // "inside" a phantom transaction and `beginTransaction()` fails (25P01).
            self.client.batch_execute("COMMIT").map_err(|e| {
                self.tx.ended();
                map_driver_err(e)
            })?;
        }
        self.tx.ended();
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<(), Error> {
        self.close_stream();
        self.close_lob();
        self.lob = None;
        if self.tx.physical_active() {
            // Same as COMMIT: after a failed ROLLBACK the connection is either
            // dead or clean — never "transaction open".
            self.client.batch_execute("ROLLBACK").map_err(|e| {
                self.tx.ended();
                map_driver_err(e)
            })?;
        }
        self.tx.ended();
        Ok(())
    }

    pub fn savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.close_stream();
        self.close_lob();
        self.ensure_physical_tx()?;
        self.run_tx_sql(&format!("SAVEPOINT {}", quote_ident(name)))?;
        self.tx.nested(name);
        Ok(())
    }

    pub fn named_savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.close_stream();
        self.close_lob();
        self.ensure_physical_tx()?;
        self.run_tx_sql(&format!("SAVEPOINT {}", quote_ident(name)))?;
        self.tx.named(name);
        Ok(())
    }

    pub fn release_savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.close_stream();
        self.close_lob();
        self.require_savepoint(name)?;
        self.run_tx_sql(&format!("RELEASE SAVEPOINT {}", quote_ident(name)))?;
        // RELEASE SAVEPOINT also discards every later savepoint on the server.
        self.tx.released(name, true);
        Ok(())
    }

    /// `ROLLBACK TO SAVEPOINT` keeps the savepoint (release it explicitly to
    /// end a nesting level); savepoints created after it are gone.
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.close_stream();
        self.close_lob();
        self.require_savepoint(name)?;
        self.run_tx_sql(&format!("ROLLBACK TO SAVEPOINT {}", quote_ident(name)))?;
        self.tx.rolled_back_to(name);
        Ok(())
    }

    /// An unknown name is refused before the server: its `savepoint "x" does not
    /// exist` aborts the transaction (`3B001`), and a `commit()` would then
    /// answer `ROLLBACK` with a success status.
    fn require_savepoint(&self, name: &str) -> Result<(), Error> {
        if self.tx.has_savepoint(name) {
            Ok(())
        } else {
            Err(Error::Sql(format!(
                "savepoint \"{}\" does not exist",
                name.trim_matches('"')
            )))
        }
    }

    /// A savepoint command the user asked for by name. A server error
    /// (deadlock, lost connection) aborts the transaction like any other
    /// statement error: flagged, or `COMMIT` would answer `ROLLBACK` with a
    /// success status and PHP would take it for a commit.
    fn run_tx_sql(&mut self, sql: &str) -> Result<(), Error> {
        let r = self.client.batch_execute(sql).map_err(map_driver_err);
        if let Err(e) = &r {
            self.tx.statement_failed(matches!(e, Error::Db(_)));
        }
        r
    }

    pub fn execute_simple(&mut self, sql: &str) -> Result<ExecuteOutcome, Error> {
        self.prepare_execute_specs(sql, &[], ColumnCase::Upper)
    }

    pub fn prepare_execute_specs(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column_case: ColumnCase,
    ) -> Result<ExecuteOutcome, Error> {
        self.note_session_state(sql);
        self.close_stream();
        self.close_lob();
        self.ensure_physical_tx()?;
        for b in binds {
            b.check_lob_limit()?;
        }

        let run = |c: &mut Self| c.execute_cached(sql, binds, column_case, true);
        // Without the statement savepoint any server error aborts the whole
        // transaction (`25P02` on the next statement) until `ROLLBACK`.
        let r = if self.statement_rollback && self.tx.physical_active() {
            self.with_statement_savepoint(run)
        } else {
            let r = run(self);
            if let Err(e) = &r {
                self.tx.statement_failed(matches!(e, Error::Db(_)));
            }
            r
        };
        if r.is_ok() {
            self.tx.statement_executed();
        }
        r
    }

    /// Prepared statement from the cache (or freshly prepared and cached).
    fn cached_statement(&mut self, sql: &str) -> Result<Statement, Error> {
        if let Some(s) = self.stmt_cache.get_cloned(sql) {
            return Ok(s);
        }
        let s = self.client.prepare(sql).map_err(map_driver_err)?;
        self.stmt_cache.insert(sql.to_string(), s.clone());
        Ok(s)
    }

    /// `statement_rollback` for the multi-call operations (stream, LOB): a
    /// savepoint opened before the first server call. It is released when the
    /// operation is closed normally and rolled back + released when a call fails
    /// (`fail_op_savepoint`, which ends the operation too). Tracked in
    /// `TransactionState` under `STMT_SAVEPOINT`, so `ROLLBACK TO` / `RELEASE` of an
    /// earlier user savepoint, `COMMIT` and `ROLLBACK` keep the bookkeeping honest.
    fn open_op_savepoint(&mut self) -> Result<(), Error> {
        if self.statement_rollback && self.tx.physical_active() {
            let sql = format!("SAVEPOINT {}", quote_ident(STMT_SAVEPOINT));
            self.client.batch_execute(&sql).map_err(map_driver_err)?;
            self.tx.named(STMT_SAVEPOINT);
        }
        Ok(())
    }

    /// A stream/LOB server call failed with `e`: roll the statement back so the
    /// transaction is not left aborted (`statement_rollback`), drop the savepoint.
    /// Without a savepoint (`statement_rollback=off`) a server error leaves the
    /// transaction aborted (`25P02`) until `ROLLBACK` — flag it, or a later
    /// `COMMIT` would answer `ROLLBACK` with a success status.
    fn fail_op_savepoint(&mut self, e: &Error) {
        self.stream = None;
        self.lob = None;
        if self.tx.has_savepoint(STMT_SAVEPOINT) {
            let sp = quote_ident(STMT_SAVEPOINT);
            // Failure here usually means a dead connection (the original error
            // says so); a server error on a live one (a cancel landing exactly
            // on the recovery) aborted the transaction: flag it.
            self.recover_stmt_savepoint(&sp);
            self.tx.rolled_back_to(STMT_SAVEPOINT);
            self.tx.released(STMT_SAVEPOINT, true);
        } else {
            self.tx.statement_failed(matches!(e, Error::Db(_)));
        }
    }

    /// The operation ended normally: release its savepoint. A failed RELEASE on a
    /// live connection means the transaction is aborted now — flag it.
    fn close_op_savepoint(&mut self) {
        if self.tx.has_savepoint(STMT_SAVEPOINT) {
            self.tx.released(STMT_SAVEPOINT, true);
            let sql = format!("RELEASE SAVEPOINT {}", quote_ident(STMT_SAVEPOINT));
            if let Err(e) = self.client.batch_execute(&sql) {
                let e = map_driver_err(e);
                if !e.is_connection_lost() {
                    self.tx.statement_failed(true);
                }
            }
        }
    }

    /// Open a streaming SELECT (bug.md §9 P3, §11.1): the server pushes rows as
    /// the client reads them, so memory stays bounded by the batch size.
    pub fn open_stream(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column_case: ColumnCase,
    ) -> Result<(Vec<ColumnInfo>, u64), Error> {
        self.note_session_state(sql);
        self.close_stream();
        self.close_lob();
        self.ensure_physical_tx()?;
        self.open_op_savepoint()?;
        let r = self.open_stream_inner(sql, binds, column_case);
        if let Err(e) = &r {
            self.fail_op_savepoint(e);
        }
        r
    }

    fn open_stream_inner(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column_case: ColumnCase,
    ) -> Result<(Vec<ColumnInfo>, u64), Error> {
        for b in binds {
            b.check_lob_limit()?;
        }
        let stmt = self.cached_statement(sql)?;
        let params = build_params(binds)?;
        let param_refs: Vec<&(dyn postgres::types::ToSql + Sync)> =
            params.iter().map(|p| p.as_ref()).collect();
        // SAFETY: the iterator borrows `self.client`, which lives in a `Box`
        // (fixed address) for the lifetime of the connection and is not used
        // while the stream is open; the stream is dropped by `close_stream`
        // and, on drop/close, before the client (field order, `close()`).
        let iter: RowIter<'static> = unsafe {
            std::mem::transmute(
                self.client
                    .query_raw(&stmt, param_refs)
                    .map_err(map_driver_err)?,
            )
        };
        let info: Vec<ColumnInfo> = stmt
            .columns()
            .iter()
            .map(|c| ColumnInfo {
                name: apply_column_case(c.name(), column_case),
            })
            .collect();
        self.tx.statement_executed();
        let id = self.next_stream_id;
        self.next_stream_id += 1;
        self.stream = Some(PgStream {
            id,
            iter,
            stmt,
            column_case,
            done: false,
        });
        Ok((info, id))
    }

    /// Fetch up to `batch` rows of the stream `id`; `Ok(None)` when exhausted.
    pub fn fetch_stream(&mut self, id: u64, batch: usize) -> Result<Option<RowSet>, Error> {
        let Some(st) = self.stream.as_mut() else {
            return match self.closed_stream {
                // Closed by another operation (`beginTransaction()`, `commit()`, ...)
                // before its end: an error, not a silent end of data.
                Some((closed, true)) if closed == id => Err(Error::Driver(STREAM_CLOSED.into())),
                // ... after the end was reached: end of data for the reader.
                Some((closed, false)) if closed == id => Ok(None),
                _ => Err(Error::Driver(STREAM_REPLACED.into())),
            };
        };
        if st.id != id {
            return Err(Error::Driver(STREAM_REPLACED.into()));
        }
        if st.done {
            return Ok(None);
        }
        let mut rows = Vec::new();
        for _ in 0..batch.max(1) {
            match st.iter.next() {
                Ok(Some(r)) => rows.push(r),
                Ok(None) => {
                    st.done = true;
                    break;
                }
                Err(e) => {
                    let e = map_driver_err(e);
                    self.fail_op_savepoint(&e);
                    return Err(e);
                }
            }
        }
        if rows.is_empty() {
            return Ok(None);
        }
        match rows_to_set(&rows, st.stmt.columns(), st.column_case) {
            Ok(rs) => Ok(Some(rs)),
            Err(e) => {
                self.fail_op_savepoint(&e);
                Err(e)
            }
        }
    }

    /// Drain and drop the open stream (if any) so the connection's protocol
    /// state is consistent again.
    pub fn close_stream(&mut self) {
        if let Some(mut st) = self.stream.take() {
            let mut failed: Option<Error> = None;
            let mut unread = false;
            while !st.done {
                match st.iter.next() {
                    Ok(Some(_)) => unread = true,
                    Ok(None) => st.done = true,
                    Err(e) => {
                        // the server aborted the transaction mid-stream: the
                        // reader had not seen the end — an error, not EOF
                        st.done = true;
                        failed = Some(map_driver_err(e));
                        unread = true;
                    }
                }
            }
            self.closed_stream = Some((st.id, unread));
            if let Some(e) = failed {
                self.fail_op_savepoint(&e);
            } else {
                self.close_op_savepoint();
            }
        }
    }

    /// `close_stream()` when `id` is the open stream (a statement's `free()`).
    pub fn end_stream(&mut self, id: u64) {
        if self.stream.as_ref().is_some_and(|st| st.id == id) {
            self.close_stream();
        }
    }

    /// One-value helper over the plain client (no statement bookkeeping).
    fn scalar<T: postgres::types::FromSqlOwned>(
        &mut self,
        sql: &str,
        params: &[&'_ (dyn postgres::types::ToSql + Sync + '_)],
    ) -> Result<Option<T>, Error> {
        let stmt = self.cached_statement(sql)?;
        let types: Vec<String> = stmt.params().iter().map(|t| t.name().to_string()).collect();
        let context = format!("{sql} [{}]: ", types.join(","));
        let rows = self
            .client
            .query(&stmt, params)
            .map_err(|e| match map_driver_err(e) {
                Error::Db(mut d) => {
                    d.message = format!("{context}{}", d.message);
                    Error::Db(d)
                }
                Error::Driver(m) => Error::Driver(format!("{context}{m}")),
                other => other,
            })?;
        match rows.first() {
            None => Ok(None),
            Some(row) => row
                .try_get::<_, Option<T>>(0)
                .map_err(|e| Error::Driver(format!("{sql}: {e}"))),
        }
    }

    /// Keep the large object of column `column` (an `oid`; first column when
    /// empty) open for chunked access. The `sql` must return one row.
    pub fn open_lob(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column: &str,
    ) -> Result<LobInfo, Error> {
        self.close_lob();
        self.close_stream();
        self.ensure_physical_tx()?;
        self.open_op_savepoint()?;
        let r = self.open_lob_inner(sql, binds, column);
        if let Err(e) = &r {
            self.fail_op_savepoint(e);
        }
        r
    }

    fn open_lob_inner(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column: &str,
    ) -> Result<LobInfo, Error> {
        for b in binds {
            b.check_lob_limit()?;
        }
        let stmt = self.cached_statement(sql)?;
        let params = build_params(binds)?;
        let param_refs: Vec<&(dyn postgres::types::ToSql + Sync)> =
            params.iter().map(|p| p.as_ref()).collect();
        // At most two rows are kept: the first for the LOB, the second to prove the query is
        // ambiguous. The rest of a wrong query is drained, not dropped, so the protocol stays in
        // sync — O(1) memory, wire time proportional to the result.
        // ponytail: cancel_token + ROLLBACK TO SAVEPOINT would make a huge wrong result fail fast.
        let rows: Vec<Row> = {
            let mut rows = Vec::with_capacity(2);
            let mut it = self
                .client
                .query_raw(&stmt, param_refs)
                .map_err(map_driver_err)?;
            loop {
                match it.next() {
                    Ok(Some(r)) => {
                        if rows.len() < 2 {
                            rows.push(r);
                        }
                    }
                    Ok(None) => break,
                    Err(e) => return Err(map_driver_err(e)),
                }
            }
            rows
        };
        if rows.len() != 1 {
            // More than one row is an ambiguous target: the wrong LOB could be written.
            let what = if rows.is_empty() {
                "no row"
            } else {
                "more than one row"
            };
            return Err(Error::Bind(format!(
                "fetchLobStream(): the query returned {what}, exactly one is required"
            )));
        }
        let row = &rows[0];
        let cols = stmt.columns();
        let idx = if column.is_empty() {
            0
        } else {
            cols.iter()
                .position(|c| c.name().eq_ignore_ascii_case(column))
                .ok_or_else(|| Error::Bind(format!("column '{}' not found", column)))?
        };
        // `oid` columns deserialize into `postgres::types::Oid` only.
        let loid: postgres::types::Oid = row
            .try_get::<_, Option<postgres::types::Oid>>(idx)
            .map_err(|_| {
                // The column is not a large-object `oid` (an int, text, ...):
                // say so, the deserializer's text ("error deserializing column 0") did not.
                let c = &cols[idx];
                Error::Bind(format!(
                    "fetchLobStream(): column '{}' ({}) is not a large object (the column must be a large-object oid)",
                    c.name(),
                    c.type_().name()
                ))
            })?
            .ok_or_else(|| Error::Bind(format!("column '{}' is NULL", column)))?;
        let writable = !self.read_only;
        let flags = if writable { LO_RW } else { LO_RO };
        let fd: i32 = self
            .scalar("SELECT lo_open($1, $2) AS fd", &[&loid, &flags])?
            .ok_or_else(|| Error::Driver("lo_open returned nothing".into()))?;
        // `lo_lseek64` (64-bit offsets) returns the new position; seeking to the end (whence 2) gives the size.
        let size: i64 = self
            .scalar("SELECT lo_lseek64($1, 0, 2) AS size", &[&fd])?
            .unwrap_or(0);
        self.scalar::<i64>("SELECT lo_lseek64($1, 0, 0) AS pos", &[&fd])?;
        self.tx.statement_executed();
        let size = size.max(0) as u64;
        self.lob = Some(PgLob { fd, size, pos: 0 });
        Ok(LobInfo {
            size,
            binary: true,
            writable,
        })
    }

    /// A LOB server call: on failure the LOB is closed and the statement rolled back.
    fn lob_op<T>(&mut self, f: impl FnOnce(&mut Self) -> Result<T, Error>) -> Result<T, Error> {
        let r = f(self);
        if let Err(e) = &r {
            self.fail_op_savepoint(e);
        }
        r
    }

    pub fn read_lob(&mut self, len: usize) -> Result<Vec<u8>, Error> {
        self.lob_op(|s| {
            let fd = s.lob_fd()?;
            let n = len.clamp(1, 1 << 20) as i32;
            let chunk: Option<Vec<u8>> = s.scalar("SELECT loread($1, $2) AS chunk", &[&fd, &n])?;
            let chunk = chunk.unwrap_or_default();
            s.lob_skip(chunk.len() as u64);
            Ok(chunk)
        })
    }

    pub fn write_lob(&mut self, data: &[u8]) -> Result<usize, Error> {
        self.lob_op(|s| {
            let fd = s.lob_fd()?;
            let n: Option<i32> = s.scalar("SELECT lowrite($1, $2) AS n", &[&fd, &data])?;
            let n = n.unwrap_or(0).max(0) as usize;
            s.lob_advance(n as u64);
            Ok(n)
        })
    }

    pub fn seek_lob(&mut self, offset: u64) -> Result<(), Error> {
        self.lob_op(|s| {
            let fd = s.lob_fd()?;
            let off = i64::try_from(offset)
                .map_err(|_| Error::Bind("LOB offset too large (max 8 EB)".into()))?;
            s.scalar::<i64>("SELECT lo_lseek64($1, $2, 0) AS pos", &[&fd, &off])?;
            // `lo_lseek64` accepts offsets past EOF (a write there zero-fills the gap).
            if let Some(l) = s.lob.as_mut() {
                l.pos = offset;
            }
            Ok(())
        })
    }

    fn lob_fd(&self) -> Result<i32, Error> {
        self.lob
            .as_ref()
            .map(|l| l.fd)
            .ok_or_else(|| Error::Driver("no open LOB".into()))
    }

    /// After a write: the position moves and the size covers it (a write past EOF
    /// zero-fills the gap).
    fn lob_advance(&mut self, n: u64) {
        if let Some(l) = self.lob.as_mut() {
            l.pos = l.pos.saturating_add(n);
            l.size = l.size.max(l.pos);
        }
    }

    /// After a read: only the position moves. A read at an offset past EOF returns
    /// nothing and leaves the object as it is, so the size must not grow to the position.
    fn lob_skip(&mut self, n: u64) {
        if let Some(l) = self.lob.as_mut() {
            l.pos = l.pos.saturating_add(n);
        }
    }

    pub fn lob_size(&self) -> Result<u64, Error> {
        self.lob
            .as_ref()
            .map(|l| l.size)
            .ok_or_else(|| Error::Driver("no open LOB".into()))
    }

    pub fn lob_eof(&self) -> Result<bool, Error> {
        let l = self
            .lob
            .as_ref()
            .ok_or_else(|| Error::Driver("no open LOB".into()))?;
        Ok(l.pos >= l.size)
    }

    pub fn lob_position(&self) -> Result<u64, Error> {
        self.lob
            .as_ref()
            .map(|l| l.pos)
            .ok_or_else(|| Error::Driver("no open LOB".into()))
    }

    /// `lo_close` + forget. The server closes descriptors at transaction end anyway.
    pub fn lob_open(&self) -> bool {
        self.lob.is_some()
    }

    pub fn close_lob(&mut self) {
        if let Some(l) = self.lob.take() {
            let _ = self.scalar::<i32>("SELECT lo_close($1) AS r", &[&l.fd]);
            self.close_op_savepoint();
        }
    }

    fn execute_cached(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column_case: ColumnCase,
        allow_retry: bool,
    ) -> Result<ExecuteOutcome, Error> {
        let params = build_params(binds)?;
        let param_refs: Vec<&(dyn postgres::types::ToSql + Sync)> =
            params.iter().map(|p| p.as_ref()).collect();

        let stmt = self.cached_statement(sql)?;

        let result = self.run_statement(&stmt, &param_refs, binds, column_case);
        match result {
            Ok(o) => Ok(o),
            Err(e) if allow_retry && is_stale_plan_error(&e) => {
                // The failed statement aborted the transaction: without the
                // statement savepoint (`statement_rollback=off`) nothing can be
                // done inside it — the original error is the honest answer.
                // With the savepoint: undo the statement (the savepoint survives
                // in PostgreSQL, the enclosing RELEASE still happens), re-prepare.
                // Dropped `Statement`s are closed server-side (tokio-postgres),
                // so no DEALLOCATE is needed.
                self.stmt_cache.remove(sql);
                if !self.stmt_savepoint_open {
                    return Err(e);
                }
                let sp = quote_ident(STMT_SAVEPOINT);
                self.client
                    .batch_execute(&format!("ROLLBACK TO SAVEPOINT {sp}"))
                    .map_err(map_driver_err)?;
                self.execute_cached(sql, binds, column_case, false)
            }
            Err(e) => Err(e),
        }
    }

    fn run_statement(
        &mut self,
        stmt: &Statement,
        param_refs: &[&(dyn postgres::types::ToSql + Sync)],
        binds: &[BindSpec],
        column_case: ColumnCase,
    ) -> Result<ExecuteOutcome, Error> {
        let ncol = stmt.columns().len();
        if ncol == 0 {
            let n = self
                .client
                .execute(stmt, param_refs)
                .map_err(map_driver_err)?;
            let out_cursors = self.fetch_out_cursors(binds, column_case)?;
            return Ok(ExecuteOutcome {
                rows_affected: n,
                rowset: None,
                out_cursors,
                out_binds: Vec::new(),
            });
        }
        let rows = self
            .client
            .query(stmt, param_refs)
            .map_err(map_driver_err)?;
        let rowset = rows_to_set(&rows, stmt.columns(), column_case)?;
        let affected = rows.len() as u64;
        let out_cursors = self.fetch_out_cursors(binds, column_case)?;
        Ok(ExecuteOutcome {
            rows_affected: affected,
            rowset: Some(rowset),
            out_cursors,
            out_binds: Vec::new(),
        })
    }

    /// After a statement that opened refcursors as OUT params: portal name is in
    /// a text OUT channel. For refcursor OUT we expect the bind value after execute
    /// to be obtained via a follow-up pattern: caller uses `fetch_refcursor`.
    ///
    /// Here we support explicit OUT cursor binds whose IN value is already a portal
    /// name string (set by PL/pgSQL `OPEN`), or CursorPlaceholder meaning the
    /// previous statement returned a single-column refcursor name.
    fn fetch_out_cursors(
        &mut self,
        binds: &[BindSpec],
        column_case: ColumnCase,
    ) -> Result<Vec<(String, RowSet)>, Error> {
        let mut out = Vec::new();
        for b in binds {
            if b.type_name != bind_type::CURSOR && !matches!(b.value, BindValue::CursorPlaceholder)
            {
                continue;
            }
            if !b.is_out && !matches!(b.value, BindValue::CursorPlaceholder) {
                continue;
            }
            let portal = match &b.value {
                BindValue::String(s) if !s.is_empty() => s.clone(),
                BindValue::CursorPlaceholder => continue, // filled by PHP after reading OUT text
                _ => continue,
            };
            let rs = self.fetch_refcursor_unguarded(&portal, column_case)?;
            out.push((b.name.clone(), rs));
        }
        Ok(out)
    }

    /// `FETCH ALL FROM "<portal>"` in the current transaction.
    pub fn fetch_refcursor(
        &mut self,
        portal_name: &str,
        column_case: ColumnCase,
    ) -> Result<RowSet, Error> {
        self.ensure_physical_tx()?;
        // Run on its own (PHP resolves a portal name after the statement): a server
        // error in the FETCH (division by zero in the cursor's query, ...) must not
        // abort the transaction when `statement_rollback` is on.
        let fetch = |c: &mut Self| c.fetch_refcursor_unguarded(portal_name, column_case);
        if self.statement_rollback && self.tx.physical_active() {
            self.with_statement_savepoint(fetch)
        } else {
            let r = fetch(self);
            if let Err(e) = &r {
                self.tx.statement_failed(matches!(e, Error::Db(_)));
            }
            r
        }
    }

    /// `FETCH ALL` without a savepoint of its own: for callers already inside
    /// the statement savepoint of the statement that opened the cursor.
    fn fetch_refcursor_unguarded(
        &mut self,
        portal_name: &str,
        column_case: ColumnCase,
    ) -> Result<RowSet, Error> {
        let sql = format!("FETCH ALL FROM {}", quote_ident(portal_name));
        let stmt = self.client.prepare(&sql).map_err(map_driver_err)?;
        let rows = self.client.query(&stmt, &[]).map_err(map_driver_err)?;
        // FETCH ALL moves the cursor to the end but keeps the portal (and its
        // resources) until the transaction ends: close it, or a loop of
        // cursor calls inside one transaction accumulates portals.
        let close = format!("CLOSE {}", quote_ident(portal_name));
        self.client.batch_execute(&close).map_err(map_driver_err)?;
        rows_to_set(&rows, stmt.columns(), column_case)
    }

    fn with_statement_savepoint<T>(
        &mut self,
        f: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        // Raw SQL, not the level-tracking API: the statement savepoint is
        // invisible to `beginTransaction()` nesting (bug.md §12B). On failure it
        // is rolled back *and released*: a surviving savepoint would be destroyed
        // by the next statement's same-name SAVEPOINT together with every user
        // savepoint created in between (PostgreSQL semantics), desyncing the levels.
        let sql = format!("SAVEPOINT {}", quote_ident(STMT_SAVEPOINT));
        self.client.batch_execute(&sql).map_err(map_driver_err)?;
        self.stmt_savepoint_open = true;
        let r = f(self);
        self.stmt_savepoint_open = false;
        match r {
            Ok(v) => {
                let sp = quote_ident(STMT_SAVEPOINT);
                if let Err(e) = self
                    .client
                    .batch_execute(&format!("RELEASE SAVEPOINT {sp}"))
                {
                    // The statement itself succeeded, but a failed RELEASE (a
                    // cancel landing on it) aborted the transaction: flag it, or
                    // `COMMIT` would answer `ROLLBACK` with a success status.
                    let e = map_driver_err(e);
                    self.tx.statement_failed(matches!(e, Error::Db(_)));
                    return Err(e);
                }
                Ok(v)
            }
            Err(e) => {
                let sp = quote_ident(STMT_SAVEPOINT);
                self.recover_stmt_savepoint(&sp);
                Err(e)
            }
        }
    }

    /// `ROLLBACK TO` + `RELEASE` of the statement savepoint after a failed
    /// statement. A server error here (a cancel landing exactly on the
    /// recovery) leaves the transaction aborted like the statement would have:
    /// flagged, so `commit()` refuses instead of reporting a rollback as a commit.
    fn recover_stmt_savepoint(&mut self, sp: &str) {
        if let Err(e) = self.client.batch_execute(&format!(
            "ROLLBACK TO SAVEPOINT {sp}; RELEASE SAVEPOINT {sp}"
        )) {
            let e = map_driver_err(e);
            if !e.is_connection_lost() {
                self.tx.statement_failed(matches!(e, Error::Db(_)));
            }
        }
    }

    /// Flagged even if the statement then fails: the session may be half-altered.
    fn note_session_state(&mut self, sql: &str) {
        if statement_effects(DriverKind::Pg, sql).dirty {
            self.session_dirty = true;
        }
    }

    pub fn session_reusable(&self) -> bool {
        !self.session_dirty
    }

    pub fn discard_session(&mut self, mode: SessionResetMode) -> Result<(), Error> {
        self.close_stream();
        self.lob = None;
        if mode == SessionResetMode::Off {
            // Nothing is sent: not the timeout cap below either — `Off` means
            // the session state (a user `SET statement_timeout` included) stays.
            self.tx.ended();
            return Ok(());
        }
        // Cap reset to 5s so a hung socket cannot block RSHUTDOWN.
        let _ = self.client.batch_execute(&format!(
            "SET statement_timeout = {}",
            SESSION_RESET_TIMEOUT_MS
        ));
        let result = match mode {
            SessionResetMode::Off => Ok(()),
            SessionResetMode::Full => {
                self.stmt_cache.clear();
                // The statements of DISCARD ALL except DEALLOCATE ALL, plus DISCARD
                // PLANS. DEALLOCATE ALL would also drop the prepared statements
                // tokio-postgres made for its own type lookups (enum / composite /
                // range columns): their names stay cached client-side and the next
                // such column fails with `prepared statement "__sN" does not exist`.
                self.client
                    .batch_execute(&format!("{SOFT_RESET_SQL}; DISCARD PLANS"))
                    .map_err(map_driver_err)
            }
            SessionResetMode::Soft => self
                .client
                .batch_execute(SOFT_RESET_SQL)
                .map_err(map_driver_err),
        };
        let _ = self.client.batch_execute("RESET statement_timeout");
        self.tx.ended();
        result
    }

    pub fn close(mut self) {
        // The stream borrows the client: drop it first.
        self.stream = None;
        drop(self.client);
    }
}

fn build_params(binds: &[BindSpec]) -> Result<Vec<Box<dyn postgres::types::ToSql + Sync>>, Error> {
    let mut out = Vec::with_capacity(binds.len());
    for b in binds {
        // Cursor OUT placeholders are not sent as SQL params when using DO wrappers;
        // for positional $n SQL, skip CursorPlaceholder (should not appear in converted SQL).
        if matches!(b.value, BindValue::CursorPlaceholder) {
            continue;
        }
        // Every parameter travels as text; PostgreSQL infers its type from the SQL
        // context. CLOB = text, BLOB = bytea, COLLECTION = ARRAY (no TDO in PG).
        let value = match (&b.type_name[..], &b.value) {
            (bind_type::BLOB, BindValue::String(s)) => BindValue::Bytes(s.as_bytes().to_vec()),
            _ => b.value.clone(),
        };
        out.push(Box::new(bind_to_text_param(&value)) as Box<dyn postgres::types::ToSql + Sync>);
    }
    Ok(out)
}

fn is_stale_plan_error(e: &Error) -> bool {
    match e.code() {
        Some("26000") => true, // invalid sql statement name
        Some("0A000") => e
            .to_string()
            .to_ascii_lowercase()
            .contains("cached plan must not change result type"),
        _ => false,
    }
}

/// Did the server already answer with a SQLSTATE? (Then TLS/TCP are fine.)
fn server_answered(e: &postgres::Error) -> bool {
    e.code().is_some()
}

fn map_connect_err(dsn: &Dsn) -> impl Fn(postgres::Error) -> Error {
    let pwd = dsn.password.clone();
    move |e: postgres::Error| {
        // tokio-postgres's `Display` is only "db error": the server's text and
        // SQLSTATE say why (wrong password, database missing).
        let mut msg = pg_message(&e);
        if let Some(code) = e.code() {
            msg = format!("{msg} ({})", code.code());
        }
        let msg = Error::sanitize_message(&msg, Some(&pwd));
        Error::Connection(msg)
    }
}

/// Server message of a tokio-postgres error (its `Display` is only "db error").
fn pg_message(e: &postgres::Error) -> String {
    match e.as_db_error() {
        Some(d) => d.message().to_string(),
        None => e.to_string(),
    }
}

fn map_driver_err(e: postgres::Error) -> Error {
    let msg = pg_message(&e);
    match e.code() {
        Some(c) => Error::Db(DbError::pg(c.code(), msg)),
        None => Error::Driver(msg),
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn rows_to_set(
    rows: &[Row],
    columns: &[postgres::Column],
    column_case: ColumnCase,
) -> Result<RowSet, Error> {
    let cols: Vec<ColumnInfo> = columns
        .iter()
        .map(|c| ColumnInfo {
            name: apply_column_case(c.name(), column_case),
        })
        .collect();
    let mut out_rows = Vec::with_capacity(rows.len());
    for row in rows {
        let mut cells = Vec::with_capacity(cols.len());
        for (i, col) in columns.iter().enumerate() {
            cells.push(read_cell(row, i, col)?);
        }
        out_rows.push(cells);
    }
    Ok(RowSet {
        columns: cols,
        rows: out_rows,
    })
}

fn apply_column_case(name: &str, case: ColumnCase) -> String {
    match case {
        ColumnCase::Upper => name.to_ascii_uppercase(),
        ColumnCase::Lower => name.to_ascii_lowercase(),
        ColumnCase::Native => name.to_string(),
    }
}

fn read_cell(row: &Row, idx: usize, col: &postgres::Column) -> Result<DbValue, Error> {
    let raw: Option<Raw<'_>> = row
        .try_get(idx)
        .map_err(|e| Error::Driver(format!("column '{}': {}", col.name(), e)))?;
    match raw {
        None => Ok(DbValue::Null),
        Some(Raw(bytes)) => decode_cell(col.name(), col.type_(), bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_plan_detection() {
        let e = Error::Db(DbError::pg(
            "0A000",
            "cached plan must not change result type",
        ));
        assert!(is_stale_plan_error(&e));
        let e2 = Error::Db(DbError::pg("0A000", "something else"));
        assert!(!is_stale_plan_error(&e2));
        let e3 = Error::Db(DbError::pg("26000", "invalid sql statement name"));
        assert!(is_stale_plan_error(&e3));
    }
}
