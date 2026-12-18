//! Oracle driver via crate `oracle` (ODPI-C).
//!
//! Named binds, OUT/IN OUT, LOB (to `lob_max_bytes`), COLLECTION via TDO,
//! OUT REF CURSOR → [`RowSet`], DRCP connection class `RS_DATABASE_CONNECT`.

use crate::bind_value::{bind_type, BindSpec, BindValue};
use crate::config::{GlobalConfig, SessionResetMode};
use crate::driver::{ColumnInfo, DbValue, ExecuteOutcome, LobInfo, RowSet};
use crate::dsn::DriverKind;
use crate::dsn::{AccessMode, ColumnCase, Dsn, OracleMode, OracleProtocol};
use crate::error::{DbError, DbErrorKind, Error};
use crate::sql::tokenizer::{has_for_update, is_anonymous_block, is_terminated, statement_effects};
use crate::tx::{TransactionState, TxSnapshot};
use oracle::sql_type::Lob;
use oracle::sql_type::{OracleType, RefCursor, ToSql};
use oracle::{Connection, Connector, Row, Statement, StatementType};
use std::time::Duration;

/// Oracle physical connection.
pub struct OracleConnection {
    conn: Connection,
    /// Single source of truth for transaction bookkeeping (bug.md §12B).
    tx: TransactionState,
    access_mode: AccessMode,
    /// Open row stream (bug.md §9 P3 / §11.1), at most one per connection.
    stream: Option<OraStream>,
    /// Id of the next stream (never 0): a fetch names the stream it reads, so
    /// an old statement never reads (or ends) a newer stream.
    next_stream_id: u64,
    /// The stream `close_stream()` closed last and whether rows were left
    /// unread: its reader gets an error, not a silent end of data.
    closed_stream: Option<(u64, bool)>,
    /// Open LOB (bug.md §5.3 / §11.5): ODPI-C locators are ref-counted handles
    /// independent of the statement, so they are plain owned values here.
    lob: Option<OraLob>,
    /// The application ran something `DBMS_SESSION.RESET_PACKAGE` cannot undo
    /// (`ALTER SESSION`, `SET ROLE`, …): the pool closes this connection at
    /// release instead of leaking its state to the next lease.
    session_dirty: bool,
    /// Session-scoped global temporary tables of the schema (`ON COMMIT PRESERVE
    /// ROWS`), looked up once at the first reset: their rows outlive every
    /// reset, so the reset deletes them. ponytail: `user_tables` only — tables
    /// of other schemas the application writes to need `all_tables` + privileges.
    session_temp_tables: Option<Vec<String>>,
}

/// The wrapper's `RAISE_APPLICATION_ERROR` code (see `tx_watch_wrapper`).
const TX_WATCH_ERR: i32 = 20099;
const TX_WATCH_MSG: &str =
    "the block committed or rolled back the transaction behind the extension";

/// Oracle cannot refuse a COMMIT inside a block, and no lexer over PL/SQL sees
/// every writing of it (labels, `N'…'`, packages, stored procedures, dynamic
/// SQL): so the server is asked. The user block runs inside a wrapper that
/// notes the transaction id before and compares it after — a different or
/// missing id means the block ended or replaced the transaction, and the
/// error discards the bookkeeping instead of letting a later `commit()` /
/// `rollBack()` act on a stack the server no longer has. No extra round trip.
fn tx_watch_wrapper(sql: &str) -> String {
    // The user block is a statement of the wrapper: it needs its `;` (a text
    // ending in a comment gets it on the next line, outside the comment).
    let semi = if is_terminated(DriverKind::Oci8, sql) {
        ""
    } else {
        "\n;"
    };
    format!(
        "DECLARE rsdb_$tx VARCHAR2(64) := DBMS_TRANSACTION.LOCAL_TRANSACTION_ID;\n\
         BEGIN\n{sql}{semi}\n\
         IF rsdb_$tx IS NOT NULL AND (DBMS_TRANSACTION.LOCAL_TRANSACTION_ID IS NULL \
            OR DBMS_TRANSACTION.LOCAL_TRANSACTION_ID <> rsdb_$tx) THEN\n\
           RAISE_APPLICATION_ERROR(-{code}, '{msg}');\n\
         END IF;\n\
         EXCEPTION WHEN OTHERS THEN\n\
           IF rsdb_$tx IS NOT NULL AND (DBMS_TRANSACTION.LOCAL_TRANSACTION_ID IS NULL \
              OR DBMS_TRANSACTION.LOCAL_TRANSACTION_ID <> rsdb_$tx) THEN\n\
             RAISE_APPLICATION_ERROR(-{code}, '{msg}, then failed: ' || SQLERRM);\n\
           END IF;\n\
           RAISE;\n\
         END;",
        code = TX_WATCH_ERR,
        msg = TX_WATCH_MSG,
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OracleKindChoice {
    Clob,
    Nclob,
    Blob,
}

// SAFETY: the locator is only ever touched by the thread holding the lease of
// its connection (the pool never leases one connection twice); ODPI-C handles
// may move between threads when not in use concurrently.
unsafe impl Send for OraLob {}

struct OraLob {
    lob: OracleLobKind,
    /// Position and size in Oracle's units (bytes for BLOB, UTF-16 code units
    /// for CLOB/NCLOB) — always read back from the locator, never counted in
    /// UTF-8 bytes: `read()` returns bytes, `seek()`/`getSize()`/`eof()` use these.
    pos: u64,
    size: u64,
}

#[allow(clippy::large_enum_variant)]
enum OracleLobKind {
    Clob(oracle::sql_type::Clob),
    Nclob(oracle::sql_type::Nclob),
    Blob(oracle::sql_type::Blob),
}

impl OracleLobKind {
    fn size(&self) -> Result<u64, Error> {
        match self {
            OracleLobKind::Clob(l) => l.size(),
            OracleLobKind::Nclob(l) => l.size(),
            OracleLobKind::Blob(l) => l.size(),
        }
        .map_err(map_err)
    }
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::io::Read;
        match self {
            OracleLobKind::Clob(l) => l.read(buf),
            OracleLobKind::Nclob(l) => l.read(buf),
            OracleLobKind::Blob(l) => l.read(buf),
        }
    }
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        use std::io::Write;
        match self {
            OracleLobKind::Clob(l) => l.write(data),
            OracleLobKind::Nclob(l) => l.write(data),
            OracleLobKind::Blob(l) => l.write(data),
        }
    }
    /// Current locator position (Oracle units); no round trip.
    fn position(&mut self) -> Result<u64, Error> {
        use oracle::io::SeekInChars;
        use std::io::Seek;
        let r = match self {
            OracleLobKind::Clob(l) => l.stream_position_in_chars(),
            OracleLobKind::Nclob(l) => l.stream_position_in_chars(),
            OracleLobKind::Blob(l) => l.stream_position(),
        };
        r.map_err(|e| Error::Driver(Error::sanitize_message(&e.to_string(), None)))
    }
    fn seek(&mut self, pos: u64) -> Result<(), Error> {
        use oracle::io::SeekInChars;
        use std::io::Seek;
        use std::io::SeekFrom;
        let r = match self {
            OracleLobKind::Clob(l) => l.seek_in_chars(SeekFrom::Start(pos)),
            OracleLobKind::Nclob(l) => l.seek_in_chars(SeekFrom::Start(pos)),
            OracleLobKind::Blob(l) => l.seek(SeekFrom::Start(pos)),
        };
        r.map(|_| ())
            .map_err(|e| Error::Driver(Error::sanitize_message(&e.to_string(), None)))
    }
}

/// A lazily fetched SELECT. `rs` borrows `stmt`: the statement is boxed so its
/// address never moves, and `rs` is declared first so it is dropped first.
struct OraStream {
    id: u64,
    rs: oracle::ResultSet<'static, Row>,
    kinds: Vec<ColKind>,
    columns: Vec<ColumnInfo>,
    done: bool,
    /// Keeps the statement alive for `rs` (the result set borrows it).
    #[allow(dead_code)]
    stmt: Box<oracle::Statement>,
}

const STREAM_CLOSED: &str =
    "the stream was closed by another operation on this connection before all rows were fetched";
const STREAM_REPLACED: &str =
    "this statement's stream was replaced by another statement on this connection";

impl OracleConnection {
    pub fn connect(dsn: &Dsn) -> Result<Self, Error> {
        let protocol = match dsn.protocol.unwrap_or(OracleProtocol::Tcp) {
            OracleProtocol::Tcp => "",
            OracleProtocol::Tcps => "tcps://",
        };
        let mut service = dsn.service_or_database.clone();
        if dsn.oracle_mode == Some(OracleMode::Pooled) {
            // DRCP must be requested in the connect string itself: Easy Connect
            // `host:port/service:POOLED`. The `oracle` crate Connector has no
            // `pooled()` flag, and `connection_class()` alone would still get a
            // dedicated session.
            service.push_str(":POOLED");
        }
        let mut connect_string = easy_connect_string(protocol, &dsn.host, dsn.port, &service);
        // Easy Connect Plus parameters (Oracle Client 19c+; an older client
        // rejects the connect string — loud, like an ignored timeout would not be).
        let mut params: Vec<String> = Vec::new();
        if let Some(idle) = dsn.keepalive_s {
            // EXPIRE_TIME is minutes; round up, minimum 1.
            let minutes = idle.div_ceil(60).max(1);
            params.push(format!("expire_time={minutes}"));
        }
        if let Some(ms) = dsn.connect_timeout_ms {
            // CONNECT_TIMEOUT is seconds.
            params.push(format!("connect_timeout={}", ms.div_ceil(1000).max(1)));
        }
        if !params.is_empty() {
            connect_string.push('?');
            connect_string.push_str(&params.join("&"));
        }

        let mut connector = Connector::new(&dsn.user, &dsn.password, &connect_string);
        if dsn.oracle_mode == Some(OracleMode::Pooled) {
            connector.connection_class("RS_DATABASE_CONNECT");
        }
        let conn = connector.connect().map_err(|e| {
            Error::Connection(Error::sanitize_message(&e.to_string(), Some(&dsn.password)))
        })?;

        // ODPI-C's statement cache (default 20 = our default): `stmt_cache_size`
        // is documented for both drivers, so it is applied here too.
        let stmt_cache_size = GlobalConfig::get().stmt_cache_size;
        conn.set_stmt_cache_size(stmt_cache_size.min(u32::MAX as usize) as u32)
            .map_err(map_err)?;

        let call_ms = dsn
            .call_timeout_ms
            .unwrap_or_else(|| GlobalConfig::get().call_timeout_ms);
        if call_ms > 0 {
            // Fail loudly: a silently ignored timeout (Oracle client < 18c)
            // would leave the user believing a statement_timeout is in place.
            conn.set_call_timeout(Some(std::time::Duration::from_millis(call_ms)))
                .map_err(|e| {
                    Error::Connection(Error::sanitize_message(
                        &format!("call_timeout_ms={call_ms}: {e}"),
                        Some(&dsn.password),
                    ))
                })?;
        }

        Ok(Self {
            conn,
            tx: TransactionState::default(),
            access_mode: dsn.access_mode,
            stream: None,
            next_stream_id: 1,
            closed_stream: None,
            lob: None,
            session_dirty: false,
            session_temp_tables: None,
        })
    }

    /// [`tx_watch_wrapper`] detected a block that ended or replaced the open
    /// transaction: whatever is open now is rolled back and the bookkeeping
    /// starts over — the next `beginTransaction()` is clean, no stale savepoint
    /// is ever targeted.
    fn tx_discarded(&mut self, detail: &str) -> Error {
        self.close_stream();
        self.close_lob();
        let r = self.conn.rollback();
        self.tx.ended();
        Error::Sql(match r {
            Ok(()) => format!("{detail}; the transaction was discarded, call beginTransaction() again"),
            Err(e) => format!(
                "{detail}; the transaction was discarded, call beginTransaction() again (ROLLBACK: {})",
                map_err(e)
            ),
        })
    }

    pub fn ping(&mut self) -> Result<bool, Error> {
        self.conn.ping().map(|_| true).map_err(map_err)
    }

    pub fn tx_state(&self) -> TxSnapshot {
        self.tx.snapshot()
    }

    /// Oracle starts a transaction with the first DML; `begin` is bookkeeping only —
    /// except for `access_mode=ro`: `SET TRANSACTION READ ONLY` has to be sent
    /// while no physical transaction is open, and `began()` marks one as open.
    pub fn begin(&mut self) -> Result<(), Error> {
        // One operation at a time: transaction operations close the open stream / LOB.
        self.close_stream();
        self.close_lob();
        self.begin_readonly_if_needed()?;
        self.tx.began();
        Ok(())
    }

    pub fn commit(&mut self) -> Result<(), Error> {
        // A LOB write needs the row lock and the stream's cursor the transaction:
        // both end with it (the PHP objects get "no longer active" on the next call).
        self.close_stream();
        self.close_lob();
        // A failed COMMIT (deferred constraint, cancelled call, lost session)
        // leaves no transaction to continue: ended either way.
        self.conn.commit().map_err(|e| {
            self.tx.ended();
            map_err(e)
        })?;
        self.tx.ended();
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<(), Error> {
        self.close_stream();
        self.close_lob();
        self.conn.rollback().map_err(|e| {
            self.tx.ended();
            map_err(e)
        })?;
        self.tx.ended();
        Ok(())
    }

    pub fn savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.close_stream();
        self.close_lob();
        let name = savepoint_name(name);
        self.execute_simple(&format!("SAVEPOINT {name}"))?;
        self.tx.nested(&name);
        Ok(())
    }

    pub fn named_savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.close_stream();
        self.close_lob();
        let name = savepoint_name(name);
        self.execute_simple(&format!("SAVEPOINT {name}"))?;
        self.tx.named(&name);
        Ok(())
    }

    /// Oracle has no `RELEASE SAVEPOINT`: only the bookkeeping changes.
    pub fn release_savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.close_stream();
        self.close_lob();
        let name = savepoint_name(name);
        self.require_savepoint(&name)?;
        self.tx.released(&name, false);
        Ok(())
    }

    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<(), Error> {
        self.close_stream();
        self.close_lob();
        let name = savepoint_name(name);
        self.require_savepoint(&name)?;
        self.execute_simple(&format!("ROLLBACK TO SAVEPOINT {name}"))?;
        self.tx.rolled_back_to(&name);
        Ok(())
    }

    /// An unknown name is refused before the server (`ORA-01086` there): the
    /// bookkeeping would otherwise silently disagree with the server.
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

    /// Oracle commits before and after DDL and cannot be made not to: inside a
    /// transaction such a statement ends it behind the bookkeeping (a later
    /// `rollBack()` would not undo what the app committed to). Refused before
    /// anything reaches the server.
    fn refuse_commit_in_tx(&self, sql: &str) -> Result<(), Error> {
        if self.tx.physical_active() && statement_effects(DriverKind::Oci8, sql).commits {
            return Err(Error::Sql(
                "DDL and dynamic SQL the extension cannot read commit the transaction in Oracle; \
                 it is not allowed while a transaction is open (commit() / rollBack() first)"
                    .into(),
            ));
        }
        Ok(())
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
        self.close_stream();
        self.close_lob();
        self.refuse_commit_in_tx(sql)?;
        // Flagged even if the statement then fails: the session may be half-altered.
        let effects = statement_effects(DriverKind::Oci8, sql);
        if effects.dirty {
            self.session_dirty = true;
        }
        self.prepare_execute_specs_inner(sql, binds, column_case, effects.commits)
    }

    pub fn session_reusable(&self) -> bool {
        !self.session_dirty
    }

    fn prepare_execute_specs_inner(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column_case: ColumnCase,
        commits: bool,
    ) -> Result<ExecuteOutcome, Error> {
        self.begin_readonly_if_needed()?;
        for b in binds {
            b.check_lob_limit()?;
        }

        let watched = is_anonymous_block(DriverKind::Oci8, sql) && self.tx.physical_active();
        let text: &str = if watched { &tx_watch_wrapper(sql) } else { sql };
        let mut stmt = self.build_statement(text, binds)?;
        let is_query = matches!(stmt.statement_type(), StatementType::Select);
        // A plain SELECT opens no Oracle transaction (nothing to lose or to roll
        // back), `SELECT … FOR UPDATE` and every other statement does.
        let starts_tx = !is_query || has_for_update(DriverKind::Oci8, sql);

        if is_query {
            // `Statement::execute()` rejects SELECT statements in the `oracle`
            // crate, so a SELECT always goes straight to `query()`. Positional
            // (`:1`-style) binds pass values here; named binds were already
            // bound in the loop above.
            let positional = binds.iter().any(|b| {
                let n = b.name.trim_start_matches(':');
                !n.is_empty() && n.chars().all(|c| c.is_ascii_digit())
            });
            let rows = if positional {
                let owned: Vec<Box<dyn ToSql>> = binds
                    .iter()
                    .filter(|b| b.type_name != bind_type::CURSOR)
                    .map(|b| bind_to_box(&self.conn, &b.value, &b.type_name, b.tdo.as_deref()))
                    .collect::<Result<Vec<_>, _>>()?;
                let refs: Vec<&dyn ToSql> = owned.iter().map(|b| b.as_ref()).collect();
                stmt.query(&refs).map_err(map_err)?
            } else {
                stmt.query(&[]).map_err(map_err)?
            };
            let info = rows.column_info();
            let kinds: Vec<ColKind> = info.iter().map(|c| col_kind(c.oracle_type())).collect();
            let columns: Vec<ColumnInfo> = info
                .iter()
                .map(|c| ColumnInfo {
                    name: apply_case(c.name(), column_case),
                })
                .collect();
            let ncol = columns.len();
            let mut out_rows = Vec::new();
            for row_res in rows {
                let row = row_res.map_err(map_err)?;
                let mut cells = Vec::with_capacity(ncol);
                for (i, kind) in kinds.iter().enumerate().take(ncol) {
                    cells.push(cell_from_row(&row, i, *kind)?);
                }
                out_rows.push(cells);
            }
            if starts_tx {
                self.tx.statement_executed();
            }
            Ok(ExecuteOutcome::with_rowset(
                out_rows.len() as u64,
                RowSet {
                    columns,
                    rows: out_rows,
                },
            ))
        } else {
            stmt.execute(&[]).map_err(|e| {
                if watched && is_tx_watch(&e) {
                    self.tx_discarded(&e.to_string())
                } else {
                    map_err(e)
                }
            })?;
            let affected = stmt.row_count().unwrap_or(0);
            let mut out_cursors = Vec::new();
            let mut out_binds = Vec::new();

            for b in binds {
                if !b.is_out && b.type_name != bind_type::CURSOR {
                    continue;
                }
                let bind_name = b.name.trim_start_matches(':');
                if b.type_name == bind_type::CURSOR {
                    let mut cursor: RefCursor = stmt.bind_value(bind_name).map_err(map_err)?;
                    let rs = cursor.query().map_err(map_err)?;
                    let kinds: Vec<ColKind> = rs
                        .column_info()
                        .iter()
                        .map(|c| col_kind(c.oracle_type()))
                        .collect();
                    let rowset = resultset_to_rowset(rs, &kinds, column_case)?;
                    out_cursors.push((bind_name.to_string(), rowset));
                } else {
                    let val = read_out_bind(&stmt, bind_name, &b.type_name)?;
                    out_binds.push((bind_name.to_string(), val));
                }
            }

            // DDL committed: nothing is open on the server afterwards.
            if commits {
                self.tx.ended();
            } else {
                self.tx.statement_executed();
            }
            Ok(ExecuteOutcome {
                rows_affected: affected,
                rowset: None,
                out_cursors,
                out_binds,
            })
        }
    }

    /// Build the statement and apply named binds (the loop shared by the
    /// materialized and the streaming SELECT paths).
    /// LOB columns are defined as **locators** in every statement (one define
    /// mode for all: the statement cache, keyed by SQL text, would otherwise hand
    /// out a statement with the other define — ORA-03106). Nothing is transferred
    /// at fetch time; `cell_from_row` reads the data after the size check.
    fn build_statement(&mut self, sql: &str, binds: &[BindSpec]) -> Result<Statement, Error> {
        let mut builder = self.conn.statement(sql);
        builder.lob_locator();
        // A float NUMBER cannot hold is bound as BINARY_DOUBLE (`bind_to_box`).
        // The statement cache is keyed by the SQL text, and the parsed cursor of
        // a statement prepared with a NUMBER bind converts the placeholder to
        // NUMBER for good: the first rebind with BINARY_DOUBLE fails (ORA-01426,
        // Infinity does not fit). Such statements live under a tag of their own,
        // so both flavours of the same SQL are cached separately.
        if binds.iter().any(|b| {
            b.type_name == bind_type::FLOAT
                && matches!(&b.value, BindValue::Float(f) if !number_can_hold(*f))
        }) {
            builder.tag(format!("{sql}\n-- rsdb: BINARY_DOUBLE bind"));
        }
        let mut stmt = builder.build().map_err(map_err)?;
        for b in binds {
            let bind_name = b.name.trim_start_matches(':');
            if bind_name.is_empty() {
                return Err(Error::Bind("bind name must not be empty".into()));
            }
            let null = matches!(b.value, BindValue::Null);
            match b.type_name.as_str() {
                bind_type::CURSOR => {
                    stmt.bind(bind_name, &OracleType::RefCursor)
                        .map_err(map_err)?;
                }
                // NULL (OUT or typed NULL IN): an empty locator. A by-reference bind
                // with a value is an IN (IN/OUT) bind: the value goes through the
                // generic arm below — binding a locator there silently dropped it.
                bind_type::CLOB if null => {
                    stmt.bind(bind_name, &OracleType::CLOB).map_err(map_err)?;
                }
                bind_type::BLOB if null => {
                    stmt.bind(bind_name, &OracleType::BLOB).map_err(map_err)?;
                }
                // Typed NULL sized by `setSize()` (default 4000): a plain NULL
                // would size the OUT buffer to 1 byte and ORA-06502 on write.
                bind_type::STRING if b.is_out && null => {
                    let size = out_varchar2_size(b.size);
                    stmt.bind(bind_name, &OracleType::Varchar2(size))
                        .map_err(map_err)?;
                }
                // OUT without a declared type and a NULL input: the same
                // headroom — the 1-byte buffer of an untyped NULL ORA-06502s on
                // the first write longer than one character.
                t if b.is_out && null && (t.is_empty() || t == bind_type::NULL) => {
                    let size = out_varchar2_size(b.size);
                    stmt.bind(bind_name, &OracleType::Varchar2(size))
                        .map_err(map_err)?;
                }
                // IN/OUT string: a plain `String` bind sizes the OUT buffer to the
                // current value (ORA-06502 when the block writes more); keep the
                // `setSize()` / 4000 headroom like the NULL case.
                bind_type::STRING if b.is_out => {
                    let s = match &b.value {
                        BindValue::String(s) => s.as_str(),
                        _ => "",
                    };
                    stmt.bind(bind_name, &OutString(s, out_varchar2_size(b.size)))
                        .map_err(map_err)?;
                }
                // IN/OUT LOB *with a value*: no temporary locator is created — the
                // value travels as VARCHAR2 / RAW (PL/SQL converts), sized with the
                // `setSize()` headroom like IN/OUT strings, and the OUT side is
                // read back as text / bytes (see `read_out_bind`).
                bind_type::CLOB if b.is_out && matches!(b.value, BindValue::String(_)) => {
                    let BindValue::String(s) = &b.value else {
                        unreachable!()
                    };
                    stmt.bind(bind_name, &OutString(s.as_str(), out_varchar2_size(b.size)))
                        .map_err(map_err)?;
                }
                bind_type::BLOB if b.is_out && matches!(b.value, BindValue::Bytes(_)) => {
                    let BindValue::Bytes(bts) = &b.value else {
                        unreachable!()
                    };
                    stmt.bind(
                        bind_name,
                        &OutBytes(bts.as_slice(), out_varchar2_size(b.size)),
                    )
                    .map_err(map_err)?;
                }
                // Numeric OUT with a NULL input: bind a typed zero placeholder,
                // the OUT assignment overwrites it.
                bind_type::INTEGER if b.is_out && null => {
                    stmt.bind(bind_name, &0i64).map_err(map_err)?;
                }
                bind_type::FLOAT if b.is_out && null => {
                    stmt.bind(bind_name, &0.0f64).map_err(map_err)?;
                }
                bind_type::BOOLEAN if b.is_out && null => {
                    stmt.bind(bind_name, &0i64).map_err(map_err)?;
                }
                _ => {
                    let owned = bind_to_box(&self.conn, &b.value, &b.type_name, b.tdo.as_deref())?;
                    stmt.bind(bind_name, owned.as_ref()).map_err(map_err)?;
                }
            }
        }
        Ok(stmt)
    }

    /// `access_mode=ro`: Oracle has no session-level read-only mode, so each
    /// transaction starts with `SET TRANSACTION READ ONLY` (bug.md §11.8).
    fn begin_readonly_if_needed(&mut self) -> Result<(), Error> {
        if self.access_mode == AccessMode::ReadOnly && !self.tx.physical_active() {
            self.conn
                .execute("SET TRANSACTION READ ONLY", &[])
                .map_err(map_err)?;
            self.tx.statement_executed();
        }
        Ok(())
    }

    /// Open a streaming SELECT (bug.md §9 P3, §11.1): rows are fetched from the
    /// server in batches by [`Self::fetch_stream`] (ODPI-C prefetches
    /// `fetchArraySize` rows at a time). Named binds only.
    pub fn open_stream(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column_case: ColumnCase,
    ) -> Result<(Vec<ColumnInfo>, u64), Error> {
        self.close_stream();
        self.close_lob();
        self.refuse_commit_in_tx(sql)?;
        for b in binds {
            b.check_lob_limit()?;
            let n = b.name.trim_start_matches(':');
            if n.chars().all(|c| c.is_ascii_digit()) {
                return Err(Error::Bind(
                    "streaming SELECT supports named binds only (:name)".into(),
                ));
            }
        }
        self.begin_readonly_if_needed()?;
        let mut stmt = Box::new(self.build_statement(sql, binds)?);
        // SAFETY: `rs` borrows `stmt`, which lives in a Box (fixed address) in
        // `OraStream`; `rs` is dropped before `stmt` (field order).
        let rs: oracle::ResultSet<'static, Row> =
            unsafe { std::mem::transmute(stmt.query(&[]).map_err(map_err)?) };
        let info = rs.column_info();
        let kinds: Vec<ColKind> = info.iter().map(|c| col_kind(c.oracle_type())).collect();
        let columns: Vec<ColumnInfo> = info
            .iter()
            .map(|c| ColumnInfo {
                name: apply_case(c.name(), column_case),
            })
            .collect();
        if has_for_update(DriverKind::Oci8, sql) {
            self.tx.statement_executed();
        }
        let id = self.next_stream_id;
        self.next_stream_id += 1;
        self.stream = Some(OraStream {
            id,
            rs,
            kinds,
            columns,
            done: false,
            stmt,
        });
        let columns = self
            .stream
            .as_ref()
            .map(|s| s.columns.clone())
            .unwrap_or_default();
        Ok((columns, id))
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
        let ncol = st.columns.len();
        let mut rows = Vec::new();
        let mut failure = None;
        for _ in 0..batch.max(1) {
            match st.rs.next() {
                Some(Ok(row)) => {
                    let mut cells = Vec::with_capacity(ncol);
                    for (i, kind) in st.kinds.iter().enumerate().take(ncol) {
                        match cell_from_row(&row, i, *kind) {
                            Ok(c) => cells.push(c),
                            Err(e) => {
                                failure = Some(e);
                                break;
                            }
                        }
                    }
                    if failure.is_some() {
                        break;
                    }
                    rows.push(cells);
                }
                Some(Err(e)) => {
                    failure = Some(map_err(e));
                    break;
                }
                None => {
                    st.done = true;
                    break;
                }
            }
        }
        if let Some(e) = failure {
            // The failing row is consumed by the iterator: continuing with the next
            // fetch would silently skip it. The stream ends here.
            self.stream = None;
            return Err(e);
        }
        if rows.is_empty() {
            return Ok(None);
        }
        Ok(Some(RowSet {
            columns: st.columns.clone(),
            rows,
        }))
    }

    /// Drop the open stream (if any); the statement handle is released.
    pub fn close_stream(&mut self) {
        if let Some(mut st) = self.stream.take() {
            // Exact: one more row means the reader had not seen the end.
            // An error on the probe row is not the end of the data either.
            let unread = !st.done && st.rs.next().is_some();
            self.closed_stream = Some((st.id, unread));
        }
    }

    /// `close_stream()` when `id` is the open stream (a statement's `free()`).
    pub fn end_stream(&mut self, id: u64) {
        if self.stream.as_ref().is_some_and(|st| st.id == id) {
            self.close_stream();
        }
    }

    /// Run the one-row `sql` and keep the LOB of column `column` (first column
    /// when empty; names compared case-insensitively) open for chunked access.
    /// Writable when the row is locked (`SELECT ... FOR UPDATE` in a transaction).
    pub fn open_lob(
        &mut self,
        sql: &str,
        binds: &[BindSpec],
        column: &str,
    ) -> Result<LobInfo, Error> {
        self.close_lob();
        self.close_stream();
        self.refuse_commit_in_tx(sql)?;
        for b in binds {
            b.check_lob_limit()?;
        }
        self.begin_readonly_if_needed()?;
        let mut stmt = self.build_statement(sql, binds)?;
        // Exactly one row: with several, the LOB written could be the wrong one.
        let mut rs = stmt.query(&[]).map_err(map_err)?;
        let row = rs.next().transpose().map_err(map_err)?.ok_or_else(|| {
            Error::Bind(
                "fetchLobStream(): the query returned no row, exactly one is required".into(),
            )
        })?;
        if rs.next().transpose().map_err(map_err)?.is_some() {
            return Err(Error::Bind(
                "fetchLobStream(): the query returned more than one row, exactly one is required"
                    .into(),
            ));
        }
        let info = row.column_info();
        let idx = if column.is_empty() {
            0
        } else {
            info.iter()
                .position(|c| c.name().eq_ignore_ascii_case(column))
                .ok_or_else(|| Error::Bind(format!("column '{}' not found", column)))?
        };
        let (kind, binary) = match info[idx].oracle_type() {
            OracleType::CLOB => (OracleKindChoice::Clob, false),
            OracleType::NCLOB => (OracleKindChoice::Nclob, false),
            OracleType::BLOB => (OracleKindChoice::Blob, true),
            other => {
                return Err(Error::Bind(format!(
                    "column '{}' is not a LOB ({})",
                    column, other
                )))
            }
        };
        let lob = match kind {
            OracleKindChoice::Clob => {
                OracleLobKind::Clob(row.get::<_, oracle::sql_type::Clob>(idx).map_err(map_err)?)
            }
            OracleKindChoice::Nclob => OracleLobKind::Nclob(
                row.get::<_, oracle::sql_type::Nclob>(idx)
                    .map_err(map_err)?,
            ),
            OracleKindChoice::Blob => {
                OracleLobKind::Blob(row.get::<_, oracle::sql_type::Blob>(idx).map_err(map_err)?)
            }
        };
        drop(rs);
        drop(stmt);
        drop(row);
        let size = lob.size()?;
        // Writing needs the row lock: ORA-22920 otherwise. And only a locked row
        // opens a transaction — a plain SELECT does not, here or in `execute()`.
        let writable = has_for_update(DriverKind::Oci8, sql);
        if writable {
            self.tx.statement_executed();
        }
        self.lob = Some(OraLob { lob, pos: 0, size });
        Ok(LobInfo {
            size,
            binary,
            writable,
        })
    }

    /// Up to `len` bytes from the open LOB; empty at end.
    pub fn read_lob(&mut self, len: usize) -> Result<Vec<u8>, Error> {
        let l = self
            .lob
            .as_mut()
            .ok_or_else(|| Error::Driver("no open LOB".into()))?;
        let len = len.clamp(1, 1 << 20);
        // Character LOBs: whole characters within `len` bytes. The crate's small
        // buffer path (<= 400 bytes) cuts the text mid-character — an "invalid
        // utf-8" error on `read(10)` of `Привет🙂` — so read through its large
        // buffer path and give the surplus characters back.
        let binary = matches!(l.lob, OracleLobKind::Blob(_));
        let mut buf = vec![0u8; if binary { len } else { len.max(401) }];
        let n = l
            .lob
            .read(&mut buf)
            .map_err(|e| Error::Driver(Error::sanitize_message(&e.to_string(), None)))?;
        l.pos = l.lob.position()?;
        let mut out = buf;
        if !binary && n > len {
            let (cut, surplus) = cut_to_whole_chars(&out[..n], len);
            out.truncate(cut);
            l.pos -= surplus;
            l.lob.seek(l.pos)?;
        } else {
            out.truncate(n);
        }
        Ok(out)
    }

    /// Append `data` at the current position; returns the byte count written.
    pub fn write_lob(&mut self, data: &[u8]) -> Result<usize, Error> {
        let l = self
            .lob
            .as_mut()
            .ok_or_else(|| Error::Driver("no open LOB".into()))?;
        let n = l
            .lob
            .write(data)
            .map_err(|e| Error::Driver(Error::sanitize_message(&e.to_string(), None)))?;
        l.pos = l.lob.position()?;
        l.size = l.size.max(l.pos);
        Ok(n)
    }

    /// Jump to `offset` (bytes for BLOB, characters for CLOB/NCLOB).
    pub fn seek_lob(&mut self, offset: u64) -> Result<(), Error> {
        let l = self
            .lob
            .as_mut()
            .ok_or_else(|| Error::Driver("no open LOB".into()))?;
        l.lob.seek(offset)?;
        l.pos = offset;
        Ok(())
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

    /// Release the LOB (Oracle needs no round trip; the locator is ref-counted).
    pub fn lob_open(&self) -> bool {
        self.lob.is_some()
    }

    pub fn close_lob(&mut self) {
        self.lob.take();
    }

    pub fn discard_session(&mut self, mode: SessionResetMode) -> Result<(), Error> {
        if mode == SessionResetMode::Off {
            return Ok(());
        }
        // Soft == Full for Oracle (plan). Cap the reset at 5 s so a hung socket
        // cannot block RSHUTDOWN, then restore the original call timeout (it
        // may come from the DSN `call_timeout_ms`).
        let saved = self.conn.call_timeout().unwrap_or(None);
        let _ = self.conn.set_call_timeout(Some(Duration::from_secs(5)));
        // Not through `execute_simple`: with `access_mode=ro` that would open the
        // next transaction with `SET TRANSACTION READ ONLY` first, and the
        // bookkeeping below would end what the server still holds open — the next
        // lease's `SET TRANSACTION` then fails with ORA-01453. The block does no
        // DML, so it runs in autocommit and starts no transaction.
        // RESET_PACKAGE undoes package state only: MODULE / ACTION / CLIENT_INFO
        // (DBMS_APPLICATION_INFO) are session attributes the next lease would
        // otherwise inherit. `SET_MODULE(NULL, NULL)` / `SET_CLIENT_INFO(NULL)`
        // clear them.
        // Rows of session-scoped global temporary tables (`ON COMMIT PRESERVE
        // ROWS`) outlive ROLLBACK and RESET_PACKAGE: the next lease of this
        // connection would read them. Deleted, not truncated: only this
        // session's rows are touched either way, and TRUNCATE is DDL (locks,
        // an implicit commit). The list is looked up once per connection.
        let known = self.session_temp_tables.clone();
        let lookup = match known {
            Some(t) => Ok(t),
            None => self
                .conn
                .query(
                    "SELECT table_name FROM user_tables \
                     WHERE temporary = 'Y' AND duration = 'SYS$SESSION'",
                    &[],
                )
                .map_err(map_err)
                .and_then(|rows| {
                    rows.map(|r| r.map_err(map_err)?.get::<_, String>(0).map_err(map_err))
                        .collect::<Result<Vec<String>, Error>>()
                })
                .inspect(|t| self.session_temp_tables = Some(t.clone())),
        };
        let reset = match lookup {
            Ok(temps) => {
                let mut sql = String::from(
                    "BEGIN DBMS_APPLICATION_INFO.SET_MODULE(NULL, NULL); \
                     DBMS_APPLICATION_INFO.SET_CLIENT_INFO(NULL); \
                     DBMS_SESSION.RESET_PACKAGE;",
                );
                for t in &temps {
                    sql.push_str(&format!(
                        "EXECUTE IMMEDIATE 'DELETE FROM \"{}\"';",
                        t.replace('"', "\"\"")
                    ));
                }
                if !temps.is_empty() {
                    sql.push_str("COMMIT;");
                }
                sql.push_str("END;");
                self.conn.execute(&sql, &[]).map(|_| ()).map_err(map_err)
            }
            Err(e) => Err(e),
        };
        let _ = self.conn.set_call_timeout(saved);
        self.tx.ended();
        reset
    }

    pub fn close(self) {
        let _ = self.conn.close();
    }
}

/// Easy Connect `host:port/service`; an IPv6 literal host is bracketed
/// (`//\[::1\]:1521/service` — without brackets OCI reads `::1:1521/service` as a host name).
fn easy_connect_string(protocol: &str, host: &str, port: u16, service: &str) -> String {
    if host.contains(':') {
        format!("{protocol}[{host}]:{port}/{service}")
    } else {
        format!("{protocol}{host}:{port}/{service}")
    }
}

fn sanitize_ident(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

/// Oracle folds an unquoted savepoint name to upper case (`foo` and `FOO` are
/// one savepoint on the server); the bookkeeping compares names exactly, so it
/// stores the server's spelling. `check_savepoint_name` allows `[A-Za-z0-9_]` only.
fn savepoint_name(name: &str) -> String {
    sanitize_ident(name).to_ascii_uppercase()
}

/// OUT VARCHAR2 buffer size from `setSize()` (default 4000, capped at 32767).
fn out_varchar2_size(size: i64) -> u32 {
    if size > 0 {
        // clamp in i64: `size as u32` would wrap for sizes above u32::MAX
        size.min(32_767) as u32
    } else {
        4_000
    }
}

/// The ORA code of a server error (`20099` for ORA-02099).
fn oracle_code(e: &oracle::Error) -> Option<i32> {
    e.db_error().map(|db| db.code())
}

/// The error is the [`tx_watch_wrapper`]'s report. `-20099` is in the range
/// `RAISE_APPLICATION_ERROR` reserves for *applications*: an application's own
/// ORA-02099 (unchanged transaction, its message) must not read as "the block
/// ended the transaction" — that rolled a live transaction back. The wrapper's
/// fixed message tells them apart.
fn is_tx_watch(e: &oracle::Error) -> bool {
    tx_watch_report(oracle_code(e), &e.to_string())
}

fn tx_watch_report(code: Option<i32>, text: &str) -> bool {
    code == Some(TX_WATCH_ERR) && text.contains(TX_WATCH_MSG)
}

fn map_err(e: oracle::Error) -> Error {
    let msg = Error::sanitize_message(&e.to_string(), None);
    // ODPI-C errors (DPI-nnnn) carry code 0 in `db_error()`: the number is in
    // the message, and the classification needs it (DPI-1080 = connection closed).
    if let Some(code) = e.dpi_code() {
        let text = e.to_string();
        let mut err = DbError::oracle(-code, text.clone());
        // Instant Client 23 reports a call timeout as DPI-1080 "connection was
        // closed by ORA-03156": a timeout (the connection is closed all the same).
        if code == -1080 && text.contains("ORA-03156") {
            err.kind = DbErrorKind::Timeout;
        }
        return Error::Db(err);
    }
    match e.db_error() {
        Some(db) => Error::Db(DbError::oracle(db.code(), db.message().to_string())),
        None => Error::Driver(msg),
    }
}

/// Convert PHP items into a native Oracle collection (nested table / VARRAY) of
/// the object type `tdo` (bug.md §5.2). IN only: the `oracle` crate cannot bind
/// object types OUT.
fn native_collection(
    conn: &Connection,
    tdo: &str,
    items: &[BindValue],
) -> Result<oracle::sql_type::Collection, Error> {
    let ot = conn.object_type(tdo).map_err(map_err)?;
    if !ot.is_collection() {
        return Err(Error::Bind(format!(
            "Oracle type '{}' is not a collection (nested table / VARRAY)",
            tdo
        )));
    }
    let elem = ot.element_oracle_type().cloned();
    let mut coll = ot.new_collection().map_err(map_err)?;
    for item in items {
        match (item, elem.as_ref()) {
            (BindValue::Null, None) => {
                return Err(Error::Bind(
                    "NULL element in collection without element type".into(),
                ))
            }
            (BindValue::Null, Some(t)) => coll.push(t).map_err(map_err)?,
            (BindValue::Integer(i), _) => coll.push(i).map_err(map_err)?,
            (BindValue::Float(f), _) => coll.push(f).map_err(map_err)?,
            (BindValue::Boolean(b), _) => coll.push(&i64::from(*b)).map_err(map_err)?,
            (BindValue::String(s), _) => coll.push(s).map_err(map_err)?,
            (BindValue::Bytes(b), _) => coll.push(&b.as_slice()).map_err(map_err)?,
            (other, _) => {
                return Err(Error::Bind(format!(
                    "unsupported collection element {:?}",
                    other
                )))
            }
        }
    }
    Ok(coll)
}

fn is_legacy_collection_label(tdo: &str) -> bool {
    tdo.trim().eq_ignore_ascii_case("D_CL_ID") || tdo.trim().eq_ignore_ascii_case("D_CL_STR")
}

fn bind_to_box(
    conn: &Connection,
    v: &BindValue,
    type_name: &str,
    tdo: Option<&str>,
) -> Result<Box<dyn ToSql>, Error> {
    match (type_name, v) {
        // A typed NULL keeps its type: PL/SQL picks the overloaded subprogram by
        // the bind's type, so `:n INTEGER := NULL` must not arrive as VARCHAR2.
        (bind_type::INTEGER, BindValue::Null) => Ok(Box::new(None::<i64>)),
        (bind_type::FLOAT, BindValue::Null) => Ok(Box::new(None::<f64>)),
        (bind_type::BOOLEAN, BindValue::Null) => Ok(Box::new(None::<i64>)),
        (_, BindValue::Null) | (_, BindValue::CursorPlaceholder) => {
            Ok(Box::new(OracleType::Varchar2(1)))
        }
        (bind_type::INTEGER, BindValue::Integer(i)) => Ok(Box::new(*i)),
        // The crate binds `f64` as NUMBER, which has no Infinity / NaN
        // (DPI-1043 "invalid number"), overflows at 1e125 (ORA-01426) and
        // silently underflows below 1e-130: everything NUMBER cannot hold
        // travels as BINARY_DOUBLE.
        (bind_type::FLOAT, BindValue::Float(f)) if number_can_hold(*f) => Ok(Box::new(*f)),
        (bind_type::FLOAT, BindValue::Float(f)) => Ok(Box::new(DoubleVal(*f))),
        (bind_type::BOOLEAN, BindValue::Boolean(b)) => Ok(Box::new(if *b { 1i64 } else { 0i64 })),
        (bind_type::STRING, BindValue::String(s)) | (bind_type::CLOB, BindValue::String(s)) => {
            Ok(Box::new(s.clone()))
        }
        (bind_type::BLOB, BindValue::Bytes(b)) => Ok(Box::new(b.clone())),
        (bind_type::BLOB, BindValue::String(s)) => Ok(Box::new(s.as_bytes().to_vec())),
        (bind_type::ARRAY, BindValue::Array(items))
        | (bind_type::COLLECTION, BindValue::Array(items))
        | (bind_type::COLLECTION, BindValue::Collection { items, .. }) => {
            let tdo =
                tdo.ok_or_else(|| Error::Bind("Oracle COLLECTION requires setTdo()".into()))?;
            // The legacy extension's `D_CL_ID` / `D_CL_STR` labels are a VARCHAR2
            // comma list (documented). Every other name must be an Oracle
            // collection type: a typo or a type the user cannot see is a bind
            // error, never a comma list built from `{:?}` of the elements.
            if !is_legacy_collection_label(tdo) {
                let coll = native_collection(conn, tdo, items)?;
                return Ok(Box::new(coll));
            }
            let mut parts = Vec::with_capacity(items.len());
            for i in items {
                parts.push(match i {
                    BindValue::Null => String::new(),
                    BindValue::Integer(n) => n.to_string(),
                    BindValue::String(s) => s.clone(),
                    other => {
                        return Err(Error::Bind(format!(
                            "a comma-list collection ({tdo}) binds integers, strings and NULL only, got {other:?}"
                        )))
                    }
                });
            }
            Ok(Box::new(parts.join(",")))
        }
        (_, BindValue::Integer(i)) => Ok(Box::new(*i)),
        (_, BindValue::Float(f)) => Ok(Box::new(*f)),
        (_, BindValue::Boolean(b)) => Ok(Box::new(if *b { 1i64 } else { 0i64 })),
        (_, BindValue::String(s)) => Ok(Box::new(s.clone())),
        (_, BindValue::Bytes(b)) => Ok(Box::new(b.clone())),
        _ => Err(Error::Bind(format!(
            "unsupported Oracle bind type '{}' / {:?}",
            type_name, v
        ))),
    }
}

/// IN/OUT RAW bind with an explicit buffer size (a BLOB-typed bind that carries a value).
struct OutBytes<'a>(&'a [u8], u32);

impl ToSql for OutBytes<'_> {
    fn oratype(&self, _conn: &Connection) -> oracle::Result<OracleType> {
        Ok(OracleType::Raw(self.1.max(self.0.len() as u32)))
    }
    fn to_sql(&self, val: &mut oracle::SqlValue) -> oracle::Result<()> {
        val.set(&self.0.to_vec())
    }
}

/// NUMBER's range: 38 significant digits, |x| < 1e126, the smallest positive 1e-130.
fn number_can_hold(f: f64) -> bool {
    let a = f.abs();
    f.is_finite() && (a == 0.0 || (1e-130..1e126).contains(&a))
}

/// `Infinity` / `NaN` / out of NUMBER's range, as `BINARY_DOUBLE` (see `bind_to_box`).
struct DoubleVal(f64);

impl ToSql for DoubleVal {
    fn oratype(&self, _conn: &Connection) -> oracle::Result<OracleType> {
        Ok(OracleType::BinaryDouble)
    }
    fn to_sql(&self, val: &mut oracle::SqlValue) -> oracle::Result<()> {
        val.set(&self.0)
    }
}

/// IN/OUT VARCHAR2 bind with an explicit buffer size (see [`oracle::sql_type::ToSql`]).
struct OutString<'a>(&'a str, u32);

impl ToSql for OutString<'_> {
    fn oratype(&self, _conn: &Connection) -> oracle::Result<OracleType> {
        Ok(OracleType::Varchar2(self.1.max(self.0.len() as u32)))
    }
    fn to_sql(&self, val: &mut oracle::SqlValue) -> oracle::Result<()> {
        val.set(&self.0)
    }
}

fn read_out_bind(
    stmt: &oracle::Statement,
    name: &str,
    type_name: &str,
) -> Result<BindValue, Error> {
    // OUT LOBs are fetched whole: enforce lob_max_bytes so a huge LOB cannot
    // exhaust process memory.
    let max = GlobalConfig::get().lob_max_bytes;
    match type_name {
        bind_type::INTEGER => {
            let v: Option<i64> = stmt.bind_value(name).map_err(map_err)?;
            Ok(v.map(BindValue::Integer).unwrap_or(BindValue::Null))
        }
        bind_type::FLOAT => {
            let v: Option<f64> = stmt.bind_value(name).map_err(map_err)?;
            Ok(v.map(BindValue::Float).unwrap_or(BindValue::Null))
        }
        bind_type::BOOLEAN => {
            let v: Option<i64> = stmt.bind_value(name).map_err(map_err)?;
            Ok(match v {
                Some(0) => BindValue::Boolean(false),
                Some(_) => BindValue::Boolean(true),
                None => BindValue::Null,
            })
        }
        bind_type::BLOB => {
            // A locator bind (NULL input) is read as the LOB; a RAW bind (a value
            // input, see `build_statement`) comes back as bytes.
            let locator: Result<Option<oracle::sql_type::Blob>, _> = stmt.bind_value(name);
            match locator {
                Ok(Some(b)) => Ok(BindValue::Bytes(read_whole_lob(
                    OracleLobKind::Blob(b),
                    max,
                    name,
                )?)),
                Ok(None) => Ok(BindValue::Null),
                Err(_) => {
                    let v: Option<Vec<u8>> = stmt.bind_value(name).map_err(map_err)?;
                    Ok(v.map(BindValue::Bytes).unwrap_or(BindValue::Null))
                }
            }
        }
        bind_type::CLOB => {
            // A locator bind (NULL input) is read as the LOB; a VARCHAR2 bind (a
            // value input) comes back as text.
            let locator: Result<Option<oracle::sql_type::Clob>, _> = stmt.bind_value(name);
            match locator {
                Ok(None) => Ok(BindValue::Null),
                Ok(Some(c)) => {
                    let bytes = read_whole_lob(OracleLobKind::Clob(c), max, name)?;
                    Ok(match String::from_utf8(bytes) {
                        Ok(s) => BindValue::String(s),
                        Err(e) => BindValue::Bytes(e.into_bytes()),
                    })
                }
                Err(_) => {
                    let v: Option<String> = stmt.bind_value(name).map_err(map_err)?;
                    Ok(v.map(BindValue::String).unwrap_or(BindValue::Null))
                }
            }
        }
        _ => {
            let v: Option<String> = stmt.bind_value(name).map_err(map_err)?;
            Ok(v.map(BindValue::String).unwrap_or(BindValue::Null))
        }
    }
}

/// A whole OUT LOB into memory, bounded by `lob_max_bytes`: the size is checked
/// before any data is read (characters for CLOB/NCLOB — a lower bound of the
/// bytes), then the data comes in chunks of at most 1 MiB and the limit is
/// re-checked while it grows. Memory stays ≤ limit + chunk.
/// Read a whole LOB through its locator: the size is checked **before** any data
/// transfer, then the data is read in chunks with the limit re-checked, so the
/// peak memory is bounded by `max` whatever the LOB size is. `what` names the
/// value in the error (`OUT bind 'x'` / `column 'doc'`).
/// `text` is valid UTF-8 read as characters; the longest prefix of at most `max`
/// bytes that ends on a character boundary — one character if `max` is shorter
/// than the first. Returns that length and the surplus in UTF-16 code units
/// (Oracle's unit for CLOB/NCLOB positions).
fn cut_to_whole_chars(text: &[u8], max: usize) -> (usize, u64) {
    let mut cut = max.min(text.len());
    // a boundary starts no continuation byte (10xxxxxx)
    while cut > 0 && cut < text.len() && text[cut] & 0xC0 == 0x80 {
        cut -= 1;
    }
    if cut == 0 && max < text.len() {
        // `max` is shorter than the first character: that one character, the
        // rest goes back (returning everything left made `read(1)` swallow
        // the whole LOB and the next read() hit the end).
        cut = (1..text.len())
            .find(|&i| text[i] & 0xC0 != 0x80)
            .unwrap_or(text.len());
    }
    let surplus = std::str::from_utf8(&text[cut..])
        .map(|s| s.chars().map(char::len_utf16).sum::<usize>())
        .unwrap_or(0) as u64;
    (cut, surplus)
}

fn read_whole_lob(mut lob: OracleLobKind, max: usize, what: &str) -> Result<Vec<u8>, Error> {
    let size = lob.size()?;
    if size > max as u64 {
        return Err(Error::Bind(format!(
            "{what} is {size} characters/bytes and exceeds lob_max_bytes={max}; use fetchLobStream()"
        )));
    }
    let mut out = Vec::new();
    let mut buf = vec![0u8; max.saturating_add(1).min(1 << 20)];
    loop {
        let n = lob
            .read(&mut buf)
            .map_err(|e| Error::Driver(Error::sanitize_message(&e.to_string(), None)))?;
        if n == 0 {
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n]);
        if out.len() > max {
            return Err(Error::Bind(format!(
                "{what} exceeds lob_max_bytes={max}; use fetchLobStream()"
            )));
        }
    }
}

/// How to decode one column, derived from its Oracle type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ColKind {
    /// NUMBER / INT64: canonical numeric text (exact; `inf` stays text too).
    Number,
    /// BINARY_FLOAT / BINARY_DOUBLE: a real float, `INF` / `NAN` included (the
    /// documented `float`; the text of a BINARY_DOUBLE is no more exact than
    /// the float itself).
    Double,
    /// `BOOLEAN` (Oracle 23ai): a PHP `bool`, as on PostgreSQL (was `'TRUE'` text).
    Bool,
    /// CLOB / NCLOB / BLOB: fetched as a locator, size checked before any data is read.
    Lob(OracleKindChoice),
    /// Character-ish types: never converted to numbers (keeps `'007'` intact).
    Text,
    /// Binary types.
    Bytes,
    /// Anything else: try text, fall back to bytes.
    Other,
}

fn col_kind(t: &OracleType) -> ColKind {
    match t {
        OracleType::Number(_, _) | OracleType::Float(_) | OracleType::Int64 => ColKind::Number,
        OracleType::BinaryFloat | OracleType::BinaryDouble => ColKind::Double,
        OracleType::Boolean => ColKind::Bool,
        OracleType::Raw(_) | OracleType::LongRaw | OracleType::BFILE => ColKind::Bytes,
        OracleType::CLOB => ColKind::Lob(OracleKindChoice::Clob),
        OracleType::NCLOB => ColKind::Lob(OracleKindChoice::Nclob),
        OracleType::BLOB => ColKind::Lob(OracleKindChoice::Blob),
        OracleType::Object(_) | OracleType::RefCursor => ColKind::Other,
        _ => ColKind::Text,
    }
}

/// Decode the canonical text of a NUMBER column: integer when it fits `i64`,
/// float when it has a fraction, otherwise the exact text (no precision loss).
fn parse_oracle_number(s: &str) -> DbValue {
    let t = s.trim();
    let numeric = !t.is_empty()
        && t.chars()
            .all(|c| c.is_ascii_digit() || c == '-' || c == '.');
    if !numeric {
        return DbValue::String(s.to_string());
    }
    if !t.contains('.') {
        return match t.parse::<i64>() {
            Ok(i) => DbValue::Integer(i),
            // NUMBER(38) can exceed i64: keep the exact text.
            Err(_) => DbValue::String(s.to_string()),
        };
    }
    // A fraction stays text: NUMBER carries up to 38 significant digits, a PHP
    // float 15–17 — money must not be rounded on the way (PostgreSQL `numeric` is text too).
    DbValue::String(s.to_string())
}

fn resultset_to_rowset(
    rs: oracle::ResultSet<'_, Row>,
    kinds: &[ColKind],
    column_case: ColumnCase,
) -> Result<RowSet, Error> {
    let columns: Vec<ColumnInfo> = rs
        .column_info()
        .iter()
        .map(|c| ColumnInfo {
            name: apply_case(c.name(), column_case),
        })
        .collect();
    let ncol = columns.len();
    let mut rows = Vec::new();
    for row_res in rs {
        let row = row_res.map_err(map_err)?;
        let mut cells = Vec::with_capacity(ncol);
        for (i, kind) in kinds.iter().enumerate().take(ncol) {
            cells.push(cell_from_row(&row, i, *kind)?);
        }
        rows.push(cells);
    }
    Ok(RowSet { columns, rows })
}

fn cell_from_row(row: &Row, idx: usize, kind: ColKind) -> Result<DbValue, Error> {
    // `lob_max_bytes` bounds LOBs only: a VARCHAR2 / LONG / RAW column is a
    // column like any other (README: transferred with the row regardless).
    let text = |row: &Row| -> Result<DbValue, Error> {
        match row.get::<_, Option<String>>(idx) {
            Ok(Some(s)) => Ok(DbValue::String(s)),
            Ok(None) => Ok(DbValue::Null),
            Err(e) => Err(map_err(e)),
        }
    };
    let bytes = |row: &Row| -> Result<DbValue, Error> {
        match row.get::<_, Option<Vec<u8>>>(idx) {
            Ok(Some(b)) => Ok(DbValue::Bytes(b)),
            Ok(None) => Ok(DbValue::Null),
            Err(e) => Err(map_err(e)),
        }
    };
    let lob = |row: &Row, choice: OracleKindChoice| -> Result<DbValue, Error> {
        // The locator is already in the row (ODPI-C fetches LOB columns as
        // locators); nothing is transferred until `read_whole_lob` reads it.
        let name = format!("column '{}'", row.column_info()[idx].name());
        match choice {
            OracleKindChoice::Clob => match row.get::<_, Option<oracle::sql_type::Clob>>(idx) {
                Ok(Some(l)) => {
                    let b = read_whole_lob(
                        OracleLobKind::Clob(l),
                        GlobalConfig::get().lob_max_bytes,
                        &name,
                    )?;
                    String::from_utf8(b).map(DbValue::String).map_err(|_| {
                        Error::Driver(format!(
                            "{name}: CLOB is not valid UTF-8 (check the client character set)"
                        ))
                    })
                }
                Ok(None) => Ok(DbValue::Null),
                Err(e) => Err(map_err(e)),
            },
            OracleKindChoice::Nclob => match row.get::<_, Option<oracle::sql_type::Nclob>>(idx) {
                Ok(Some(l)) => {
                    let b = read_whole_lob(
                        OracleLobKind::Nclob(l),
                        GlobalConfig::get().lob_max_bytes,
                        &name,
                    )?;
                    String::from_utf8(b).map(DbValue::String).map_err(|_| {
                        Error::Driver(format!(
                            "{name}: NCLOB is not valid UTF-8 (check the client character set)"
                        ))
                    })
                }
                Ok(None) => Ok(DbValue::Null),
                Err(e) => Err(map_err(e)),
            },
            OracleKindChoice::Blob => match row.get::<_, Option<oracle::sql_type::Blob>>(idx) {
                Ok(Some(l)) => Ok(DbValue::Bytes(read_whole_lob(
                    OracleLobKind::Blob(l),
                    GlobalConfig::get().lob_max_bytes,
                    &name,
                )?)),
                Ok(None) => Ok(DbValue::Null),
                Err(e) => Err(map_err(e)),
            },
        }
    };
    match kind {
        ColKind::Lob(choice) => lob(row, choice),
        ColKind::Number => match row.get::<_, Option<String>>(idx) {
            Ok(Some(s)) => Ok(parse_oracle_number(&s)),
            Ok(None) => Ok(DbValue::Null),
            Err(e) => Err(map_err(e)),
        },
        ColKind::Double => match row.get::<_, Option<f64>>(idx) {
            Ok(Some(v)) => Ok(DbValue::Float(v)),
            Ok(None) => Ok(DbValue::Null),
            Err(e) => Err(map_err(e)),
        },
        ColKind::Bool => match row.get::<_, Option<bool>>(idx) {
            Ok(Some(v)) => Ok(DbValue::Boolean(v)),
            Ok(None) => Ok(DbValue::Null),
            Err(e) => Err(map_err(e)),
        },
        ColKind::Text => text(row),
        ColKind::Bytes => bytes(row),
        ColKind::Other => match text(row) {
            Err(_) => bytes(row),
            other => other,
        },
    }
}

fn apply_case(name: &str, case: ColumnCase) -> String {
    match case {
        ColumnCase::Upper => name.to_ascii_uppercase(),
        ColumnCase::Lower => name.to_ascii_lowercase(),
        ColumnCase::Native => name.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn number_range_decides_the_bind_type() {
        for f in [0.0, -0.0, 1.5, -1e125, 1e125, 1.0000001e125, 1e-130] {
            assert!(number_can_hold(f), "{f}");
        }
        for f in [
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            1e126,
            -1e126,
            1e130,
            1e-131,
            f64::from_bits(1),
        ] {
            assert!(!number_can_hold(f), "{f}");
        }
    }

    #[test]
    fn number_text_decoding_keeps_fidelity() {
        assert_eq!(parse_oracle_number("42"), DbValue::Integer(42));
        assert_eq!(parse_oracle_number("-7"), DbValue::Integer(-7));
        // exact, never a float (the documented contract)
        assert_eq!(
            parse_oracle_number("12345678901234567890.123456789"),
            DbValue::String("12345678901234567890.123456789".into())
        );
        assert_eq!(parse_oracle_number("2.5"), DbValue::String("2.5".into()));
        // NUMBER(38) beyond i64: exact text, no float rounding.
        let huge = "12345678901234567890123456789012345678";
        assert_eq!(parse_oracle_number(huge), DbValue::String(huge.to_string()));
        // Non-numeric text from a NUMBER column (NLS oddities) stays text.
        assert_eq!(
            parse_oracle_number("NaN"),
            DbValue::String("NaN".to_string())
        );
    }

    #[test]
    fn out_varchar2_size_bounds() {
        assert_eq!(out_varchar2_size(-1), 4_000);
        assert_eq!(out_varchar2_size(0), 4_000);
        assert_eq!(out_varchar2_size(100), 100);
        assert_eq!(out_varchar2_size(400_000), 32_767);
        assert_eq!(out_varchar2_size(1 << 40), 32_767);
    }

    #[test]
    fn tx_watch_is_recognised_by_code_and_message() {
        let report = format!("ORA-02099: {TX_WATCH_MSG}");
        assert!(tx_watch_report(Some(20099), &report));
        assert!(tx_watch_report(
            Some(20099),
            &format!("ORA-02099: {TX_WATCH_MSG}, then failed: ORA-06502")
        ));
        // an application's own ORA-02099: not the watch's report
        assert!(!tx_watch_report(
            Some(20099),
            "ORA-02099: business rule violated"
        ));
        assert!(!tx_watch_report(Some(20098), &report));
        assert!(!tx_watch_report(None, &report));
    }

    #[test]
    fn tx_watch_wrapper_nests_the_block_and_its_terminator() {
        let w = tx_watch_wrapper("BEGIN NULL; END;");
        assert!(
            w.contains("DECLARE rsdb_$tx VARCHAR2(64) := DBMS_TRANSACTION.LOCAL_TRANSACTION_ID;\nBEGIN\nBEGIN NULL; END;\nIF rsdb_$tx IS NOT NULL"),
            "{w}"
        );
        assert!(
            w.contains("EXCEPTION WHEN OTHERS THEN") && w.trim_end().ends_with("END;"),
            "{w}"
        );
        // unterminated text (a trailing comment after END): the `;` lands on the next line, outside the comment
        let w = tx_watch_wrapper("BEGIN NULL; END -- done");
        assert!(w.contains("BEGIN NULL; END -- done\n;\n"), "{w}");
        assert!(is_anonymous_block(DriverKind::Oci8, "BEGIN NULL; END;"));
        assert!(!is_anonymous_block(DriverKind::Oci8, "SELECT 1 FROM dual"));
    }

    #[test]
    fn savepoint_names_take_oracles_upper_case() {
        // `foo` and `FOO` are one savepoint on the server: one in the stack too.
        assert_eq!(savepoint_name("foo"), "FOO");
        assert_eq!(savepoint_name("Foo_1"), "FOO_1");
        let mut tx = TransactionState::default();
        tx.named(&savepoint_name("foo"));
        assert!(tx.rolled_back_to(&savepoint_name("FOO")));
        tx.nested(&savepoint_name("lvl2"));
        assert!(tx.released(&savepoint_name("LVL2"), false));
    }

    #[test]
    fn character_reads_cut_on_character_boundaries() {
        // 'Привет🙂' = 16 bytes (2 per Cyrillic letter, 4 for the emoji), 8 UTF-16 units
        let text = "Привет🙂".as_bytes();
        assert_eq!(cut_to_whole_chars(text, 11), (10, 3)); // 'Приве' stays, 'т🙂' goes back
        assert_eq!(cut_to_whole_chars(text, 12), (12, 2)); // 'Привет' stays
        assert_eq!(cut_to_whole_chars(text, 16), (16, 0));
        assert_eq!(cut_to_whole_chars(text, 3), (2, 7)); // shorter than the second character: 'П' only
        assert_eq!(cut_to_whole_chars(text, 1), (2, 7)); // shorter than the first: 'П' only, the rest goes back
        assert_eq!(cut_to_whole_chars("🙂".as_bytes(), 1), (4, 0)); // one 4-byte character, nothing after it
        assert_eq!(cut_to_whole_chars("abc".as_bytes(), 2), (2, 1));
    }
}
