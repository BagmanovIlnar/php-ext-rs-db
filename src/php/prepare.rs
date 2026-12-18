//! `RsDataBasePrepare` - a prepared SQL statement: binds, execute, fetch.
//!
//! Flow of `execute()`:
//!
//! 1. validate the lease (closed / stale / broken; optional reconnect);
//! 2. resolve binds against the placeholders of the cached [`ParsedSql`]
//!    (`sql::parse_cached` ran once in `RsDataBaseConnect::prepare()`; rejected SQL
//!    never becomes a statement);
//! 3. convert PHP values to owned [`BindValue`]s **before** touching the driver;
//! 4. run by query kind:
//!    * `select` / `dml` - `$1..$N` SQL straight to the driver;
//!    * `returning_into` (PostgreSQL) - `INTO` stripped, first row becomes OUT values;
//!    * `block` (PostgreSQL) - generated `DO` wrapper from [`crate::sql::pg_block`]:
//!      `set_config` IN values → `DO` → read OUT values, all inside one savepoint;
//! 5. only after complete success OUT values are written into the PHP references.
//!
//! # Example (PHP)
//!
//! ```php
//! $q = $db->prepare('SELECT id, name FROM organisation WHERE active = :active');
//! $q->bindValue('active', true, -1, RsDataBasePrepare::BOOLEAN);
//! if (!$q->execute()) { throw new RsDataBaseException($q->getErrorMessage()); }
//! foreach ($q->fetchAllRows() as $row) { echo $row['NAME']; }
//! ```

use crate::bind_value::{bind_type, BindSpec, BindValue};
use crate::driver::{DatabaseConnection, DbValue, ExecuteOutcome, RowSet};
use crate::dsn::{ColumnCase, DriverKind};
use crate::error::Error;
use crate::php::bind::{normalize_bind_name, BindState, RsDataBaseBind};
use crate::php::connect::{note_failure, reconnect_state, run_on_connection, stale_lease_error};
use crate::php::convert::{
    assoc_zval, bind_value_to_zval, bool_zval, current_arg_reference, decode_out_payload, guard,
    is_known_bind_type, list_zval, long_zval, str_zval, write_reference, zval_to_bind_value,
    PhpResult,
};
use crate::php::cursor::{RowCursor, RsDataBaseCursor};
use crate::php::exception::{
    connection_error, error_info_zval, error_parts, php_exception, usage_error,
};
use crate::php::lob::RsDataBaseLob;
use crate::php::request::{self, StateRef};
use crate::sql::pg_block;
use crate::sql::{self, ParsedSql, Placeholder, QueryKind};
use ext_php_rs::convert::IntoZval;
use ext_php_rs::flags::ClassFlags;
use ext_php_rs::prelude::*;
use ext_php_rs::types::{PhpRef, ZendClassObject, Zval};
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Instant;

/// Savepoint wrapping a PostgreSQL anonymous block / `RETURNING INTO` execution.
const BLOCK_SAVEPOINT: &str = "RSDB_BLK";

struct BindEntry {
    /// PHP object (`RsDataBaseBind`), returned by `getBinds()`.
    obj: Zval,
    state: Rc<RefCell<BindState>>,
}

struct LogEntry {
    sql: String,
    binds: usize,
    duration_ms: f64,
    success: bool,
    rows: u64,
    error_code: Option<String>,
    error_message: Option<String>,
}

/// One placeholder resolved to its bind and converted value.
struct Resolved {
    name: String,
    value: BindValue,
    type_name: String,
    tdo: Option<String>,
    by_ref: bool,
    /// Declared OUT buffer size (`-1` = unspecified).
    size: i64,
    state: Rc<RefCell<BindState>>,
}

impl Resolved {
    fn to_spec(&self) -> BindSpec {
        let mut value = self.value.clone();
        if self.type_name == bind_type::CURSOR {
            value = BindValue::CursorPlaceholder;
        } else if self.type_name == bind_type::COLLECTION {
            if let BindValue::Array(items) = value {
                value = BindValue::Collection {
                    tdo: self.tdo.clone().unwrap_or_default(),
                    items,
                };
            }
        }
        BindSpec::new(
            self.name.clone(),
            value,
            self.type_name.clone(),
            self.tdo.clone(),
            self.by_ref,
        )
        .with_size(self.size)
    }
}

/// What `run()` produced: the driver outcome plus OUT values `(index into resolved, value)`.
struct RunOutput {
    outcome: ExecuteOutcome,
    out_values: Vec<(usize, BindValue)>,
    /// `false` for kinds whose rowset is internal (blocks, RETURNING INTO).
    expose_rows: bool,
    /// The driver's id of the stream a streaming SELECT opened (`None` otherwise).
    stream_id: Option<u64>,
}

/// PHP class `RsDataBasePrepare` (final). Created only by `RsDataBaseConnect::prepare()`.
#[php_class]
#[php(name = "RsDataBasePrepare")]
#[php(flags = ClassFlags::Final)]
pub struct RsDataBasePrepare {
    conn_obj: Option<Zval>,
    state: StateRef,
    epoch: u64,
    parsed: ParsedSql,
    binds: Vec<BindEntry>,
    cursor: RowCursor,
    executed: bool,
    affected: u64,
    freed: bool,
    error_code: Option<String>,
    error_message: Option<String>,
    /// Last error, for `getErrorInfo()`.
    last_error: Option<Error>,
    log_enabled: bool,
    log: Vec<LogEntry>,
}

impl RsDataBasePrepare {
    /// Pull the next batch from the server when the current one is consumed.
    fn refill(&mut self) -> PhpResult<()> {
        if !self.cursor.needs_refill() {
            return Ok(());
        }
        let batch = self.cursor.batch();
        // `None` cannot happen here (`needs_refill` is streaming-only); 0 is never a real id.
        let id = self.cursor.stream_id().unwrap_or(0);
        match run_on_connection(&self.state, |c| c.fetch_stream(id, batch)) {
            Ok(Some(rs)) => {
                crate::metrics::metrics()
                    .rows_returned
                    .fetch_add(rs.rows.len() as u64, std::sync::atomic::Ordering::Relaxed);
                self.cursor.set(Some(rs))
            }
            Ok(None) => self.cursor.finish_stream(),
            Err(e) => {
                // The driver ended the stream (the failing row is consumed):
                // later fetches are end-of-data, not a second error.
                self.cursor.finish_stream();
                let e = note_failure(&self.state, e);
                // Opening the stream was not the query's success: the statement
                // (getErrorInfo(), its log entry) and the error counter report
                // the failed read the same way a failed execute().
                let (code, msg) = error_parts(&e);
                self.error_code = code.clone();
                self.error_message = Some(msg.clone());
                if let Some(last) = self.log.last_mut() {
                    last.success = false;
                    last.error_code = code;
                    last.error_message = Some(msg);
                }
                crate::metrics::metrics()
                    .query_errors
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                self.last_error = Some(e.clone());
                return Err(php_exception(e));
            }
        }
        Ok(())
    }
    /// Build a statement for `sql` on the connection `conn_obj` / `state`.
    ///
    /// Parses through the global cache; rejected SQL (`BEGIN;`, `COMMIT`, `COMMIT` inside a
    /// block, ...) fails here with `RsDataBaseException` before any DB access.
    ///
    /// # Example
    ///
    /// ```ignore
    /// let p = RsDataBasePrepare::create(conn_obj_zval, state, "SELECT 1".into())?;
    /// ```
    pub fn create(conn_obj: Zval, state: StateRef, sql_text: String) -> PhpResult<Self> {
        if sql_text.trim().is_empty() {
            return Err(usage_error("SQL must not be empty"));
        }
        let (driver, epoch) = {
            let s = state.borrow();
            (s.driver, s.epoch)
        };
        let parsed = sql::parse_cached(driver, &sql_text);
        if parsed.kind == QueryKind::Rejected {
            return Err(usage_error(
                parsed
                    .rejection_reason
                    .clone()
                    .unwrap_or_else(|| "SQL statement is rejected".to_string()),
            ));
        }
        Ok(Self {
            conn_obj: Some(conn_obj),
            state,
            epoch,
            parsed,
            binds: Vec::new(),
            cursor: RowCursor::default(),
            executed: false,
            affected: 0,
            freed: false,
            error_code: None,
            error_message: None,
            last_error: None,
            log_enabled: false,
            log: Vec::new(),
        })
    }

    fn check_not_freed(&self) -> PhpResult<()> {
        if self.freed {
            Err(usage_error("statement was freed"))
        } else {
            Ok(())
        }
    }

    /// The id of this statement's stream, when it still belongs to the current
    /// connection: after a reconnect the driver (and its id counter) is new, and
    /// an old id would hit a newer statement's stream.
    fn own_stream(&self) -> Option<u64> {
        let s = self.state.borrow();
        (!s.closed && s.lease.is_some() && s.epoch == self.epoch)
            .then(|| self.cursor.stream_id())
            .flatten()
    }

    /// Statement is usable: not freed, lease open, same epoch.
    fn check_lease(&self) -> PhpResult<()> {
        self.check_not_freed()?;
        let s = self.state.borrow();
        if s.closed || s.lease.is_none() || s.epoch != self.epoch {
            return Err(stale_lease_error());
        }
        Ok(())
    }

    fn check_fetch(&self) -> PhpResult<()> {
        self.check_lease()?;
        if !self.executed {
            return Err(usage_error(
                "execute() must be called successfully before fetching rows",
            ));
        }
        Ok(())
    }

    /// Append a bind (validating duplicate names) and return its PHP object (owning zval).
    fn add_bind(&mut self, st: BindState) -> PhpResult<Zval> {
        if let Some(name) = st.name.as_deref() {
            let dup = self.binds.iter().any(|b| {
                let s = b.state.borrow();
                s.attached && s.name.as_deref() == Some(name)
            });
            if dup {
                return Err(usage_error(format!("bind ':{}' already exists", name)));
            }
        }
        let state = Rc::new(RefCell::new(st));
        request::track_bind(&state);
        let obj = ZendClassObject::new(RsDataBaseBind::from_state(state.clone()));
        let zv = obj
            .into_zval(false)
            .map_err(|e| usage_error(format!("cannot create RsDataBaseBind: {:?}", e)))?;
        self.binds.push(BindEntry {
            obj: zv.shallow_clone(),
            state,
        });
        Ok(zv)
    }

    /// Validate / reconnect the lease before executing.
    fn prepare_lease(&mut self, reconnect: bool) -> PhpResult<()> {
        self.check_not_freed()?;
        {
            let s = self.state.borrow();
            if s.closed || s.lease.is_none() {
                return Err(stale_lease_error());
            }
            // The connection was replaced since this statement was created
            // (`rollBack()` after a lost connection). `execute(true)` is the
            // documented retry: it adopts the new connection; a plain
            // `execute()` makes the user notice the break.
            let replaced = s.epoch != self.epoch;
            if replaced && !reconnect {
                return Err(stale_lease_error());
            }
            // fork() child: the inherited lease is the parent's. Reconnect here,
            // before the cursor takes the epoch (run_on_connection() would bump
            // it behind this statement's back and fetchRow() would see it stale).
            if std::process::id() != s.pid {
                if s.tx.level > 0 {
                    return Err(connection_error(
                        "after fork(): a transaction opened before the fork cannot continue; call rollBack()",
                    ));
                }
                drop(s);
                reconnect_state(&self.state).map_err(php_exception)?;
                self.epoch = self.state.borrow().epoch;
                return Ok(());
            }
            // broken + no transaction: `execute(true)` reconnects; otherwise rollBack() is the way.
            if s.broken && !(reconnect && !s.tx.physical_active && s.tx.level == 0) {
                return Err(connection_error(
                    "connection is broken; call rollBack() or close()",
                ));
            }
            if reconnect && (s.tx.physical_active || s.tx.level > 0) {
                return Err(usage_error(
                    "execute(reconnect): reconnect is not allowed while a transaction is active",
                ));
            }
            if replaced {
                // Rows / stream ids of the previous connection mean nothing on the new one.
                self.cursor.clear();
                self.epoch = s.epoch;
            }
        }
        if reconnect {
            let alive = run_on_connection(&self.state, |c| c.ping()).unwrap_or(false);
            if !alive {
                reconnect_state(&self.state).map_err(php_exception)?;
                self.epoch = self.state.borrow().epoch;
            }
        }
        Ok(())
    }

    /// Match placeholders with attached binds and convert the values.
    fn resolve_binds(&self) -> PhpResult<Vec<Resolved>> {
        let mut names: Vec<String> = Vec::new();
        for ph in &self.parsed.placeholders {
            if ph.pg_index == names.len() + 1 {
                names.push(ph.name.clone());
            }
        }

        let attached: Vec<&BindEntry> = self
            .binds
            .iter()
            .filter(|b| b.state.borrow().attached)
            .collect();
        for b in &attached {
            if b.state.borrow().name.is_none() {
                return Err(usage_error("a bind has no name; call setName()"));
            }
        }

        // OCI bind names are case-insensitive; placeholders arrive lower-cased.
        let oci = self.state.borrow().driver == DriverKind::Oci8;
        let mut out = Vec::with_capacity(names.len());
        for name in &names {
            let matches: Vec<&&BindEntry> = attached
                .iter()
                .filter(|b| {
                    let st = b.state.borrow();
                    let n = st.name.as_deref().unwrap_or("");
                    if oci {
                        n.eq_ignore_ascii_case(name)
                    } else {
                        n == name.as_str()
                    }
                })
                .collect();
            let entry = match matches.len() {
                0 => return Err(usage_error(format!("placeholder ':{}' has no bind", name))),
                1 => matches[0],
                _ => return Err(usage_error(format!("duplicate bind ':{}'", name))),
            };
            let st = entry.state.borrow();
            let declared = st.type_name.clone();
            let tdo = st.tdo.clone();
            if declared.as_deref() == Some(bind_type::COLLECTION)
                && self.state.borrow().driver == DriverKind::Oci8
                && tdo.as_deref().unwrap_or("").is_empty()
            {
                return Err(usage_error(
                    "Oracle COLLECTION bind requires setTdo() (the object type name)",
                ));
            }
            let value = if declared.as_deref() == Some(bind_type::CURSOR) {
                BindValue::CursorPlaceholder
            } else {
                match st.value.as_ref() {
                    Some(z) => zval_to_bind_value(z, declared.as_deref()).map_err(php_exception)?,
                    None => BindValue::Null,
                }
            };
            let type_name = declared.unwrap_or_else(|| value.inferred_type_name().to_string());
            let size = st.size;
            out.push(Resolved {
                name: name.clone(),
                value,
                type_name,
                tdo,
                by_ref: st.by_ref,
                size,
                state: entry.state.clone(),
            });
        }

        for b in &attached {
            let st = b.state.borrow();
            let n = st.name.as_deref().unwrap_or("");
            let used = names.iter().any(|x| {
                if oci {
                    x.eq_ignore_ascii_case(n)
                } else {
                    x == n
                }
            });
            if !used {
                return Err(usage_error(format!("bind ':{}' is not used in the SQL", n)));
            }
        }
        Ok(out)
    }

    /// Execute according to the query kind. Pure Rust, no PHP values touched.
    fn run(&self, resolved: &[Resolved], stream_batch: Option<usize>) -> Result<RunOutput, Error> {
        let (driver, column_case) = {
            let s = self.state.borrow();
            (s.driver, s.column_case)
        };
        let parsed = &self.parsed;
        match parsed.kind {
            QueryKind::Rejected => Err(Error::Sql(
                parsed
                    .rejection_reason
                    .clone()
                    .unwrap_or_else(|| "SQL statement is rejected".into()),
            )),
            QueryKind::Select if stream_batch.is_some() => {
                // Streaming SELECT: the driver keeps the statement open and
                // `refill()` pulls batches on demand.
                let specs: Vec<BindSpec> = resolved.iter().map(|r| r.to_spec()).collect();
                let sql_text = parsed.converted_sql.clone();
                let (columns, stream_id) = run_on_connection(&self.state, |c| {
                    c.open_stream(&sql_text, &specs, column_case)
                })?;
                Ok(RunOutput {
                    outcome: ExecuteOutcome::with_rowset(
                        0,
                        RowSet {
                            columns,
                            rows: Vec::new(),
                        },
                    ),
                    out_values: Vec::new(),
                    expose_rows: true,
                    stream_id: Some(stream_id),
                })
            }
            // `Unknown` (CALL, EXPLAIN, VALUES, DDL …) executes like a
            // non-streaming statement; only streaming and LOB reading require
            // a confirmed SELECT (`kind != Select` is refused there).
            QueryKind::Select | QueryKind::Dml | QueryKind::Unknown => {
                let specs: Vec<BindSpec> = resolved.iter().map(|r| r.to_spec()).collect();
                let sql_text = parsed.converted_sql.clone();
                let outcome = run_on_connection(&self.state, |c| {
                    c.prepare_execute_specs(&sql_text, &specs, column_case)
                })?;
                Ok(RunOutput {
                    outcome,
                    out_values: Vec::new(),
                    expose_rows: true,
                    stream_id: None,
                })
            }
            QueryKind::ReturningInto if driver == DriverKind::Pg => {
                self.run_returning_into(resolved, column_case)
            }
            QueryKind::Block if driver == DriverKind::Pg => {
                self.run_pg_block(resolved, column_case)
            }
            // Oracle (or any driver executing the statement natively).
            QueryKind::ReturningInto | QueryKind::Block => {
                let specs: Vec<BindSpec> = resolved.iter().map(|r| r.to_spec()).collect();
                let sql_text = parsed.converted_sql.clone();
                let outcome = run_on_connection(&self.state, |c| {
                    c.prepare_execute_specs(&sql_text, &specs, column_case)
                })?;
                let mut out_values = Vec::new();
                for (name, val) in &outcome.out_binds {
                    if let Some(idx) = resolved.iter().position(|r| &r.name == name) {
                        out_values.push((idx, val.clone()));
                    }
                }
                Ok(RunOutput {
                    outcome,
                    out_values,
                    expose_rows: false,
                    stream_id: None,
                })
            }
        }
    }

    /// PostgreSQL `INSERT/UPDATE/DELETE ... RETURNING ... INTO :a, :b`.
    ///
    /// `INTO` is already stripped from `converted_sql`; the first returned row is mapped
    /// to the INTO binds (zero rows → NULLs, more than one → error with rollback).
    fn run_returning_into(
        &self,
        resolved: &[Resolved],
        column_case: ColumnCase,
    ) -> Result<RunOutput, Error> {
        let into = &self.parsed.returning_into_names;
        // Parameters of the stripped SQL in the server's order (`$1..$k`): every
        // placeholder outside the INTO clause, by position (the parser's lexer:
        // a literal `'$2'` is not a reference). A bind used both as input and
        // as INTO target (`SET a = :a … RETURNING a INTO :a`) stays an input.
        let sql_text = self.parsed.converted_sql.clone();
        let inputs = &self.parsed.returning_into_inputs;
        let mut seen = std::collections::HashSet::new();
        let params: Vec<BindValue> = self
            .parsed
            .placeholders
            .iter()
            .filter(|ph| seen.insert(ph.pg_index))
            .filter(|ph| inputs.contains(&ph.pg_index))
            .map(|ph| {
                resolved
                    .iter()
                    .find(|r| r.name == ph.name)
                    .map(|r| r.value.clone())
                    .ok_or_else(|| {
                        Error::Bind(format!(
                            "RETURNING ... INTO: parameter :{} is not bound",
                            ph.name
                        ))
                    })
            })
            .collect::<Result<_, _>>()?;
        let ncols = into.len();
        let outcome = run_on_connection(&self.state, |c| {
            // `named_savepoint`: internal, must not count towards the nesting level
            c.named_savepoint(BLOCK_SAVEPOINT)?;
            let res = c
                .prepare_execute(&sql_text, &params, column_case)
                .and_then(|o| {
                    let n = o.rowset.as_ref().map(|r| r.rows.len()).unwrap_or(0);
                    if n > 1 {
                        return Err(Error::Sql(
                            "RETURNING ... INTO matched more than one row".into(),
                        ));
                    }
                    // Extra columns would be lost, missing ones would turn into NULLs:
                    // the statement is rolled back to the savepoint instead.
                    if let Some(row) = o.rowset.as_ref().and_then(|r| r.rows.first()) {
                        if row.len() != ncols {
                            return Err(Error::Sql(format!(
                                "RETURNING ... INTO: the statement returned {} column(s) for {ncols} INTO target(s)",
                                row.len()
                            )));
                        }
                    }
                    Ok(o)
                });
            match res {
                Ok(o) => {
                    c.release_savepoint(BLOCK_SAVEPOINT)?;
                    Ok(o)
                }
                Err(e) => {
                    let _ = c.rollback_to_savepoint(BLOCK_SAVEPOINT);
                    let _ = c.release_savepoint(BLOCK_SAVEPOINT);
                    Err(e)
                }
            }
        })?;

        let row: Option<&Vec<DbValue>> = outcome.rowset.as_ref().and_then(|r| r.rows.first());
        let mut out_values = Vec::new();
        for (i, name) in into.iter().enumerate() {
            if let Some(idx) = resolved.iter().position(|r| &r.name == name) {
                let cell = row.map(|r| &r[i]).unwrap_or(&DbValue::Null);
                out_values.push((idx, db_to_bind_value(cell, &resolved[idx].type_name)));
            }
        }
        Ok(RunOutput {
            outcome,
            out_values,
            expose_rows: false,
            stream_id: None,
        })
    }

    /// PostgreSQL anonymous block via the `DO` wrapper (IN/OUT through transactional `set_config`).
    fn run_pg_block(
        &self,
        resolved: &[Resolved],
        column_case: ColumnCase,
    ) -> Result<RunOutput, Error> {
        let parsed = &self.parsed;
        let block_sql = substitute_block_placeholders(&parsed.normalized_sql, &parsed.placeholders);
        let decl_types: Vec<&'static str> = resolved
            .iter()
            .map(|r| {
                let items: &[BindValue] = match &r.value {
                    BindValue::Array(items) | BindValue::Collection { items, .. } => items,
                    _ => &[],
                };
                pg_block::pg_decl_type(Some(&r.type_name), items)
            })
            .collect();
        let out_indices: Vec<usize> = resolved
            .iter()
            .enumerate()
            .filter(|(_, r)| r.by_ref)
            .map(|(i, _)| i)
            .collect();
        let keys: Vec<String> = (0..resolved.len())
            .map(|i| pg_block::bind_config_key(i))
            .collect();
        let values: Vec<BindValue> = resolved.iter().map(|r| r.value.clone()).collect();
        let do_sql = pg_block::build_do_wrapper(&block_sql, &decl_types, &out_indices);
        let out_keys: Vec<String> = out_indices.iter().map(|&i| keys[i].clone()).collect();

        let payloads: Vec<Option<String>> = run_on_connection(&self.state, |c| {
            c.named_savepoint(BLOCK_SAVEPOINT)?; // internal: no nesting level
            let res = exec_pg_block_steps(c, &keys, &values, &do_sql, &out_keys, column_case);
            match res {
                Ok(v) => {
                    c.release_savepoint(BLOCK_SAVEPOINT)?;
                    Ok(v)
                }
                Err(e) => {
                    let _ = c.rollback_to_savepoint(BLOCK_SAVEPOINT);
                    let _ = c.release_savepoint(BLOCK_SAVEPOINT);
                    Err(e)
                }
            }
        })?;

        let mut out_values = Vec::new();
        for (k, &idx) in out_indices.iter().enumerate() {
            let payload = payloads.get(k).and_then(|p| p.as_deref());
            // Elements follow the declared variable type (`bigint[]` → int), never
            // the look of the text: a text[] of `'007'` stays `'007'`.
            let int_elems = pg_block::all_ints(match &resolved[idx].value {
                BindValue::Array(items) | BindValue::Collection { items, .. } => items,
                _ => &[],
            });
            out_values.push((
                idx,
                decode_out_payload(payload, &resolved[idx].type_name, int_elems)?,
            ));
        }
        Ok(RunOutput {
            outcome: ExecuteOutcome::empty_ok(0),
            out_values,
            expose_rows: false,
            stream_id: None,
        })
    }

    /// Resolve OUT CURSOR binds into `RsDataBaseCursor` objects. Runs before any
    /// OUT value is written: a failing `FETCH ALL` must leave the statement
    /// `executed === false` and every OUT variable untouched.
    fn apply_out_cursors(&self, resolved: &[Resolved], run: &RunOutput) -> Result<(), Error> {
        let column_case = self.state.borrow().column_case;
        let driver = self.state.borrow().driver;

        // Oracle / driver-provided cursor rowsets.
        let mut pending: Vec<(usize, Zval)> = Vec::new();
        for (name, rowset) in &run.outcome.out_cursors {
            if let Some(idx) = resolved
                .iter()
                .position(|r| &r.name == name)
                .filter(|idx| resolved[*idx].by_ref)
            {
                let cursor = RsDataBaseCursor::new_from_rowset(self.state.clone(), rowset.clone());
                pending.push((
                    idx,
                    ZendClassObject::new(cursor)
                        .into_zval(false)
                        .map_err(|e| Error::Driver(format!("cursor object: {e:?}")))?,
                ));
            }
        }

        // PostgreSQL: CURSOR OUT may arrive as portal name string in out_values.
        if driver == DriverKind::Pg {
            for (idx, val) in &run.out_values {
                let r = &resolved[*idx];
                if r.type_name != bind_type::CURSOR {
                    continue;
                }
                // A NULL refcursor (or an empty portal name) is a NULL result:
                // written like a cursor, never left as the previous value.
                if r.by_ref && !matches!(val, BindValue::String(s) if !s.is_empty()) {
                    pending.push((*idx, Zval::null()));
                    continue;
                }
                let BindValue::String(portal) = val else {
                    continue;
                };
                let rowset =
                    run_on_connection(&self.state, |c| c.fetch_refcursor(portal, column_case))?;
                if r.by_ref {
                    let cursor = RsDataBaseCursor::new_from_rowset(self.state.clone(), rowset);
                    pending.push((
                        *idx,
                        ZendClassObject::new(cursor)
                            .into_zval(false)
                            .map_err(|e| Error::Driver(format!("cursor object: {e:?}")))?,
                    ));
                }
            }
        }
        // Every FETCH succeeded: now (and only now) the references change.
        for (idx, z) in pending {
            if let Some(dst) = resolved[idx].state.borrow_mut().value.as_mut() {
                // The TypeError of a typed reference stays pending in the
                // executor; `php_exception` leaves it there and it propagates.
                if !write_reference(dst, z) {
                    return Err(Error::Bind(format!(
                        "OUT value of '{}' cannot be assigned to the typed reference",
                        resolved[idx].name
                    )));
                }
            }
        }
        Ok(())
    }

    fn execute_impl(&mut self, reconnect: bool, stream_batch: Option<usize>) -> PhpResult<bool> {
        self.prepare_lease(reconnect)?;
        // A stream left by the previous execution is ended now, while its id is
        // still known: a bind error below returns before the driver replaces it.
        if let Some(id) = self.own_stream() {
            let state = self.state.clone();
            let _ = run_on_connection(&state, |c| {
                c.end_stream(id);
                Ok(())
            });
        }
        self.cursor.clear();
        self.executed = false;
        self.affected = 0;
        self.error_code = None;
        self.error_message = None;
        self.last_error = None; // getErrorInfo() reports this execution only

        let resolved = self.resolve_binds()?;
        if stream_batch.is_some()
            && (self.parsed.kind != QueryKind::Select || resolved.iter().any(|r| r.by_ref))
        {
            return Err(usage_error(
                "executeStreaming() requires a single SELECT with named binds (no OUT binds)",
            ));
        }
        let started = Instant::now();
        // Nothing open on this lease before the statement, and the connection
        // not known broken (a known-broken one refuses `execute()` until
        // `execute(true)` / `rollBack()` — the documented contract).
        let fresh = {
            let s = self.state.borrow();
            !s.tx.physical_active && s.tx.level == 0 && !s.broken
        };
        // REF CURSORs are resolved inside the same success boundary: a failing
        // FETCH is a failed statement (OUT values untouched, `executed === false`).
        let attempt = |this: &mut Self| {
            this.run(&resolved, stream_batch)
                .and_then(|run| this.apply_out_cursors(&resolved, &run).map(|()| run))
        };
        let mut result = attempt(self);
        // A persistent connection that died in idle fails its first statement —
        // once per worker after a database restart (the FATAL 57P01 the idle
        // backend wrote before exiting is read by this statement) or a dropped
        // TCP connection. With nothing open before it and a plain SELECT, the
        // connection is replaced and the statement tried once more. DML is
        // never repeated; a volatile function in a SELECT (`nextval()`,
        // `pg_notify()`) may run twice — the documented cost of the recovery.
        let fresh_select = fresh
            && self.parsed.kind == QueryKind::Select
            && stream_batch.is_none()
            && !resolved.iter().any(|r| r.by_ref);
        if fresh_select
            && result
                .as_ref()
                .err()
                .is_some_and(|e| e.is_connection_lost())
        {
            result = match reconnect_state(&self.state) {
                Err(e) => Err(e),
                Ok(()) => {
                    self.epoch = self.state.borrow().epoch;
                    self.cursor.clear();
                    attempt(self)
                }
            };
        }
        let elapsed = started.elapsed();
        let duration_ms = elapsed.as_secs_f64() * 1000.0;
        crate::metrics::record_query(
            elapsed.as_millis() as u64,
            result
                .as_ref()
                .ok()
                .and_then(|r| r.outcome.rowset.as_ref())
                .map_or(0, |rs| rs.rows.len() as u64),
            result.is_ok(),
        );
        let sql_for_log = self.parsed.converted_sql.clone();
        let bind_count = resolved.len();

        match result {
            Ok(run) => {
                self.executed = true;
                self.affected = run.outcome.rows_affected;
                if run.expose_rows {
                    self.cursor.set(run.outcome.rowset.clone());
                }
                if let (Some(batch), Some(rs), Some(id)) =
                    (stream_batch, run.outcome.rowset.as_ref(), run.stream_id)
                {
                    self.cursor.start_stream(rs.columns.clone(), batch, id);
                }
                // OUT scalar values (non-cursor) after complete success (REF
                // CURSORs are already resolved above).
                for (idx, val) in &run.out_values {
                    let r = &resolved[*idx];
                    if r.type_name == bind_type::CURSOR {
                        continue;
                    }
                    if r.by_ref {
                        let assigned = r
                            .state
                            .borrow_mut()
                            .value
                            .as_mut()
                            .is_some_and(|z| write_reference(z, bind_value_to_zval(val)));
                        if !assigned {
                            // A TypeError of a typed reference is pending in the
                            // executor (never replaced by `PhpException::throw`).
                            return Err(php_exception(Error::Bind(format!(
                                "OUT value of '{}' cannot be assigned to the typed reference",
                                r.name
                            ))));
                        }
                    }
                }
                self.state.borrow_mut().clear_error();
                if self.log_enabled {
                    self.log.push(LogEntry {
                        sql: sql_for_log,
                        binds: bind_count,
                        duration_ms,
                        success: true,
                        rows: self.affected,
                        error_code: None,
                        error_message: None,
                    });
                }
                Ok(true)
            }
            Err(e) => {
                let lost = e.is_connection_lost();
                let e = note_failure(&self.state, e);
                let (code, msg) = error_parts(&e);
                self.error_code = code.clone();
                self.error_message = Some(msg.clone());
                self.last_error = Some(e.clone());
                if self.log_enabled {
                    self.log.push(LogEntry {
                        sql: sql_for_log,
                        binds: bind_count,
                        duration_ms,
                        success: false,
                        rows: 0,
                        error_code: code,
                        error_message: Some(msg),
                    });
                }
                if lost {
                    return Err(php_exception(e));
                }
                // `tx.failed` (PostgreSQL aborted transaction) is set by the
                // driver itself; the state was refreshed by `run_on_connection`.
                Ok(false)
            }
        }
    }
}

/// The three round-trips of a PostgreSQL block, inside the caller's savepoint:
/// `set_config` (IN values) → `DO` → read OUT settings. Returns OUT payloads
/// (`None` = SQL NULL) in `out_keys` order.
fn exec_pg_block_steps(
    c: &mut DatabaseConnection,
    keys: &[String],
    values: &[BindValue],
    do_sql: &str,
    out_keys: &[String],
    column_case: ColumnCase,
) -> Result<Vec<Option<String>>, Error> {
    if !keys.is_empty() {
        let (sql_text, params) = pg_block::build_set_config_batch(keys, values);
        let params: Vec<BindValue> = params.into_iter().map(BindValue::String).collect();
        c.prepare_execute(&sql_text, &params, column_case)?;
    }
    c.prepare_execute(do_sql, &[], column_case)?;
    if out_keys.is_empty() {
        return Ok(Vec::new());
    }
    let (sql_text, params) = pg_block::build_read_out_settings(out_keys);
    let params: Vec<BindValue> = params.into_iter().map(BindValue::String).collect();
    let outcome = c.prepare_execute(&sql_text, &params, column_case)?;
    let row = outcome
        .rowset
        .and_then(|rs: RowSet| rs.rows.into_iter().next())
        .ok_or_else(|| Error::Internal("OUT settings query returned no row".into()))?;
    Ok(row
        .into_iter()
        .map(|cell| match cell {
            DbValue::String(s) => pg_block::decode_nv(&s),
            _ => None,
        })
        .collect())
}

/// Replace `:name` placeholders of a block with the PL/pgSQL variables `rsdb_v{index}`.
///
/// # Example
///
/// ```ignore
/// // "BEGIN :a := :b; END;"  =>  "BEGIN rsdb_v0 := rsdb_v1; END;"
/// ```
fn substitute_block_placeholders(sql_text: &str, placeholders: &[Placeholder]) -> String {
    let mut out = String::with_capacity(sql_text.len() + placeholders.len() * 4);
    let mut last = 0;
    for ph in placeholders {
        out.push_str(&sql_text[last..ph.start]);
        out.push_str(&format!("rsdb_v{}", ph.pg_index - 1));
        last = ph.end;
    }
    out.push_str(&sql_text[last..]);
    out
}

/// Convert a driver cell to a [`BindValue`] honouring the declared OUT type.
fn db_to_bind_value(v: &DbValue, type_name: &str) -> BindValue {
    match (v, type_name) {
        (DbValue::Null, _) => BindValue::Null,
        (DbValue::String(s), bind_type::INTEGER) => s
            .trim()
            .parse::<i64>()
            .map(BindValue::Integer)
            .unwrap_or_else(|_| BindValue::String(s.clone())),
        (DbValue::String(s), bind_type::FLOAT) => s
            .trim()
            .parse::<f64>()
            .map(BindValue::Float)
            .unwrap_or_else(|_| BindValue::String(s.clone())),
        (DbValue::Integer(i), _) => BindValue::Integer(*i),
        (DbValue::Float(f), _) => BindValue::Float(*f),
        (DbValue::Boolean(b), _) => BindValue::Boolean(*b),
        (DbValue::String(s), _) => BindValue::String(s.clone()),
        (DbValue::Bytes(b), _) => BindValue::Bytes(b.clone()),
        (DbValue::Array(a), _) => {
            BindValue::Array(a.iter().map(|x| db_to_bind_value(x, type_name)).collect())
        }
    }
}

#[php_impl]
impl RsDataBasePrepare {
    /// Bind type: Oracle `REF CURSOR` OUT (value becomes `RsDataBaseCursor`).
    pub const CURSOR: &'static str = "cursor";
    /// Bind type: collection (Oracle TDO / PostgreSQL array).
    pub const COLLECTION: &'static str = "collection";
    /// Bind type: array.
    pub const ARRAY: &'static str = "array";
    /// Bind type: character LOB.
    pub const CLOB: &'static str = "clob";
    /// Bind type: binary LOB / `bytea`.
    pub const BLOB: &'static str = "blob";
    /// Bind type: integer.
    pub const INTEGER: &'static str = "integer";
    /// Bind type: float.
    pub const FLOAT: &'static str = "float";
    /// Bind type: string.
    pub const STRING: &'static str = "string";
    /// Bind type: boolean.
    pub const BOOLEAN: &'static str = "boolean";
    /// Bind type: SQL NULL.
    pub const NULL: &'static str = "null";

    /// Private constructor: statements come from `RsDataBaseConnect::prepare()`.
    ///
    /// ```php
    /// new RsDataBasePrepare(); // Error: Call to private ...
    /// ```
    #[php(vis = "private")]
    pub fn __construct() -> PhpResult<Self> {
        Err(usage_error(
            "RsDataBasePrepare can only be created by RsDataBaseConnect::prepare()",
        ))
    }

    /// Create an empty, attached bind; configure it with the fluent setters.
    ///
    /// ```php
    /// $id = 42;
    /// $q->createBind()->setName('id')->setValue($id)->setType(RsDataBasePrepare::INTEGER);
    /// ```
    pub fn create_bind(&mut self) -> PhpResult<Zval> {
        guard(|| {
            self.check_not_freed()?;
            self.add_bind(BindState::new())
        })
    }

    /// Bind a PHP variable by reference (IN / IN OUT). `id` and `:id` are equivalent.
    ///
    /// ```php
    /// $out = null;
    /// $q->bind('result', $out, 4000, RsDataBasePrepare::STRING);
    /// ```
    #[php(defaults(size = -1))]
    pub fn bind<'a>(
        self_: &'a mut ZendClassObject<RsDataBasePrepare>,
        variable_name: String,
        value: PhpRef<'_>,
        size: Option<i64>,
        r#type: Option<String>,
        tdo: Option<String>,
    ) -> PhpResult<&'a mut ZendClassObject<RsDataBasePrepare>> {
        let _ = &value;
        guard(|| {
            self_.check_not_freed()?;
            let name = normalize_bind_name(&variable_name).map_err(php_exception)?;
            check_type(r#type.as_deref())?;
            // SAFETY: synchronous call from this method body; `value` is argument #1.
            let reference = unsafe { current_arg_reference(1) }.ok_or_else(|| {
                usage_error("RsDataBasePrepare::bind() requires a variable passed by reference")
            })?;
            let mut st = BindState::new();
            st.name = Some(name);
            st.value = Some(reference);
            st.by_ref = true;
            st.size = size.unwrap_or(-1);
            st.type_name = r#type;
            st.tdo = tdo;
            self_.add_bind(st)?;
            Ok(())
        })?;
        Ok(self_)
    }

    /// Bind an owned copy of a value (IN only).
    ///
    /// ```php
    /// $q->bindValue('active', true, -1, RsDataBasePrepare::BOOLEAN);
    /// ```
    #[php(defaults(size = -1))]
    pub fn bind_value<'a>(
        self_: &'a mut ZendClassObject<RsDataBasePrepare>,
        variable_name: String,
        value: &Zval,
        size: Option<i64>,
        r#type: Option<String>,
        tdo: Option<String>,
    ) -> PhpResult<&'a mut ZendClassObject<RsDataBasePrepare>> {
        guard(|| {
            self_.check_not_freed()?;
            let name = normalize_bind_name(&variable_name).map_err(php_exception)?;
            check_type(r#type.as_deref())?;
            let mut st = BindState::new();
            st.name = Some(name);
            st.value = Some(value.dereference().shallow_clone());
            st.by_ref = false;
            st.size = size.unwrap_or(-1);
            st.type_name = r#type;
            st.tdo = tdo;
            self_.add_bind(st)?;
            Ok(())
        })?;
        Ok(self_)
    }

    /// Detach a bind by name (`'id'` / `':id'`) or by `RsDataBaseBind` object.
    /// Returns `false` if no such bind is attached.
    ///
    /// ```php
    /// $q->removeBind(':id');
    /// $q->removeBind($bindObject);
    /// ```
    pub fn remove_bind(&mut self, bind: &Zval) -> PhpResult<bool> {
        guard(|| {
            self.check_not_freed()?;
            let bind = bind.dereference();
            let pos = if bind.is_string() {
                let name = normalize_bind_name(bind.str().unwrap_or("")).map_err(php_exception)?;
                self.binds.iter().position(|b| {
                    let s = b.state.borrow();
                    s.attached && s.name.as_deref() == Some(name.as_str())
                })
            } else if let Some(obj) = bind.object() {
                let id = obj.get_id();
                self.binds
                    .iter()
                    .position(|b| b.obj.object().map(|o| o.get_id()) == Some(id))
            } else {
                return Err(usage_error(
                    "removeBind() expects a bind name or an RsDataBaseBind object",
                ));
            };
            match pos {
                Some(i) => {
                    let entry = self.binds.remove(i);
                    entry.state.borrow_mut().invalidate();
                    Ok(true)
                }
                None => Ok(false),
            }
        })
    }

    /// Attached binds in creation order.
    ///
    /// ```php
    /// foreach ($q->getBinds() as $bind) { /* RsDataBaseBind */ }
    /// ```
    pub fn get_binds(&self) -> PhpResult<Zval> {
        guard(|| {
            Ok(list_zval(
                self.binds
                    .iter()
                    .filter(|b| b.state.borrow().attached)
                    .map(|b| b.obj.shallow_clone())
                    .collect(),
            ))
        })
    }

    /// The SQL text given to `prepare()`; `null` after `free()`.
    ///
    /// ```php
    /// echo $q->getSql();
    /// ```
    pub fn get_sql(&self) -> Option<String> {
        if self.freed {
            None
        } else {
            Some(self.parsed.original_sql.clone())
        }
    }

    /// `true` for anonymous blocks (`BEGIN ...` / `DECLARE ...`).
    ///
    /// ```php
    /// var_dump($db->prepare('BEGIN :x := 1; END;')->isPLSQL()); // true
    /// ```
    #[php(name = "isPLSQL")]
    pub fn is_plsql(&self) -> bool {
        self.parsed.is_plsql
    }

    /// Execute with the current bind values. Returns `true` on success, `false` on a driver
    /// error (see `getErrorCode()` / `getErrorMessage()`). Usage errors and a closed/broken
    /// connection throw. `execute(true)` may reconnect only when no transaction is
    /// active — including a connection already marked broken (inside a transaction
    /// use `rollBack()`).
    ///
    /// ```php
    /// if (!$q->execute()) { $db->rollBack(); throw new RsDataBaseException($q->getErrorMessage()); }
    /// ```
    #[php(defaults(reconnect = false))]
    pub fn execute(&mut self, reconnect: bool) -> PhpResult<bool> {
        guard(|| self.execute_impl(reconnect, None))
    }

    /// Execute in **streaming mode** (bug.md §9 P3, §11.1): `fetchRow()` /
    /// `fetchRows()` pull `$batch_size` rows at a time from the server, so a
    /// large result never lives in memory as a whole. Single SELECT with named
    /// binds only. The connection stays leased until the statement is freed,
    /// executed again or closed (any other statement on the connection ends
    /// the stream).
    ///
    /// ```php
    /// $q = $db->prepare('SELECT id, body FROM big');
    /// $q->executeStreaming(1000);
    /// while (($row = $q->fetchRow()) !== null) { process($row); }
    /// ```
    #[php(defaults(batch_size = 500))]
    pub fn execute_streaming(&mut self, batch_size: i64) -> PhpResult<bool> {
        guard(|| {
            if batch_size < 1 {
                return Err(usage_error("executeStreaming(): batch_size must be >= 1"));
            }
            self.execute_impl(false, Some(batch_size as usize))
        })
    }

    /// Run this one-row SELECT and return its LOB as a chunked stream (bug.md §5.3 /
    /// §11.5). PostgreSQL: the column must be a large-object `oid`; Oracle: CLOB /
    /// NCLOB / BLOB. `$column` defaults to the first column. With `SELECT ... FOR
    /// UPDATE` inside a transaction the LOB is writable (`RsDataBaseLob::write()`).
    ///
    /// ```php
    /// $lob = $db->prepare('SELECT document FROM docs WHERE id = :id')->bindValue(':id', 7)->fetchLobStream('document');
    /// while (($chunk = $lob->read(65536)) !== null) { echo $chunk; }
    /// ```
    #[php(defaults(column = None))]
    pub fn fetch_lob_stream(&mut self, column: Option<String>) -> PhpResult<Zval> {
        guard(|| {
            self.check_not_freed()?;
            self.check_lease()?;
            if self.parsed.kind != QueryKind::Select {
                return Err(usage_error("fetchLobStream(): a single SELECT is required"));
            }
            let resolved = self.resolve_binds()?;
            let specs: Vec<BindSpec> = resolved.iter().map(|r| r.to_spec()).collect();
            let sql_text = self.parsed.converted_sql.clone();
            let column = column.unwrap_or_default();
            let info = run_on_connection(&self.state, |c| c.open_lob(&sql_text, &specs, &column))
                .map_err(|e| php_exception(note_failure(&self.state, e)))?;
            self.executed = false;
            self.cursor.clear();
            self.state.borrow_mut().clear_error();
            let obj = ZendClassObject::new(RsDataBaseLob::new(self.state.clone(), info));
            obj.into_zval(false)
                .map_err(|e| usage_error(format!("cannot create RsDataBaseLob object: {:?}", e)))
        })
    }

    /// Next row as an associative array (keys follow `column_case`), `null` after the last row.
    ///
    /// ```php
    /// while (($row = $q->fetchRow()) !== null) { echo $row['ID']; }
    /// ```
    pub fn fetch_row(&mut self) -> PhpResult<Option<Zval>> {
        guard(|| {
            self.check_fetch()?;
            self.refill()?;
            Ok(self.cursor.fetch_row())
        })
    }

    /// Up to `$count` next rows (batch fetch).
    ///
    /// ```php
    /// while ($rows = $q->fetchRows(500)) { process($rows); }
    /// ```
    pub fn fetch_rows(&mut self, count: i64) -> PhpResult<Zval> {
        guard(|| {
            self.check_fetch()?;
            if count < 0 {
                return Err(usage_error("fetchRows(): count must be >= 0"));
            }
            if !self.cursor.streaming() {
                return Ok(self.cursor.fetch_rows(count as usize));
            }
            // Streaming: row by row across batch boundaries.
            let mut rows = Vec::new();
            while rows.len() < count as usize {
                self.refill()?;
                let Some(row) = self.cursor.fetch_row() else {
                    break;
                };
                rows.push(row);
            }
            Ok(list_zval(rows))
        })
    }

    /// All remaining rows in memory.
    ///
    /// ```php
    /// $rows = $q->fetchAllRows();
    /// ```
    pub fn fetch_all_rows(&mut self) -> PhpResult<Zval> {
        guard(|| {
            self.check_fetch()?;
            if !self.cursor.streaming() {
                return Ok(self.cursor.fetch_all());
            }
            self.fetch_rows(i64::MAX)
        })
    }

    /// Rows affected (DML) or returned (SELECT) by the last `execute()`.
    ///
    /// ```php
    /// echo $q->getAffectedRows();
    /// ```
    pub fn get_affected_rows(&self) -> i64 {
        self.affected as i64
    }

    /// Number of result columns (0 when the statement returned no rows).
    ///
    /// ```php
    /// echo $q->getColumnCount();
    /// ```
    pub fn get_column_count(&self) -> i64 {
        self.cursor.column_count() as i64
    }

    /// The `RsDataBaseConnect` this statement belongs to (the same PHP object).
    ///
    /// ```php
    /// var_dump($q->getConnection() === $db); // true
    /// ```
    pub fn get_connection(&self) -> PhpResult<Zval> {
        guard(|| match self.conn_obj.as_ref() {
            Some(z) => Ok(z.shallow_clone()),
            None => Err(usage_error("statement was freed")),
        })
    }

    /// Release the result, the binds and the connection reference (not the connection itself).
    ///
    /// ```php
    /// $q->free();
    /// ```
    pub fn free(&mut self) -> PhpResult<()> {
        guard(|| {
            self.freed = true;
            // End this statement's streaming SELECT (by id: a newer statement's
            // stream is not ours to close) so the connection is free.
            let stream_id = self.own_stream();
            self.cursor.clear();
            if let Some(id) = stream_id {
                let state = self.state.clone();
                let _ = run_on_connection(&state, |c| {
                    c.end_stream(id);
                    Ok(())
                });
            }
            self.executed = false;
            for b in self.binds.drain(..) {
                b.state.borrow_mut().invalidate();
            }
            self.conn_obj = None;
            Ok(())
        })
    }

    /// Last error code (SQLSTATE / ORA-xxxxx) of this statement, or `null`.
    ///
    /// ```php
    /// echo $q->getErrorCode(); // 23505
    /// ```
    pub fn get_error_code(&self) -> Option<String> {
        self.error_code.clone()
    }

    /// Last error message of this statement, or `null`.
    ///
    /// ```php
    /// echo $q->getErrorMessage();
    /// ```
    pub fn get_error_message(&self) -> Option<String> {
        self.error_message.clone()
    }

    /// Last error of this statement, classified — `kind`, `code`, `message`,
    /// `retryable`, `connection_lost`, `transaction_aborted` — or `null`.
    ///
    /// ```php
    /// $info = $q->getErrorInfo();
    /// if ($info && $info['retryable']) { /* retry */ }
    /// ```
    pub fn get_error_info(&self) -> PhpResult<Option<Zval>> {
        guard(|| Ok(self.last_error.as_ref().map(error_info_zval)))
    }

    /// Start recording executions (SQL, bind count, duration, result; never bind values).
    ///
    /// ```php
    /// $q->enableLog();
    /// ```
    pub fn enable_log(&mut self) {
        self.log_enabled = true;
    }

    /// Stop recording (the collected log is kept).
    ///
    /// ```php
    /// $q->disableLog();
    /// ```
    pub fn disable_log(&mut self) {
        self.log_enabled = false;
    }

    /// Recorded executions: `sql`, `binds`, `duration_ms`, `success`, `rows`, `error_code`, `error_message`.
    ///
    /// ```php
    /// print_r($q->getLog());
    /// ```
    pub fn get_log(&self) -> PhpResult<Zval> {
        guard(|| {
            Ok(list_zval(
                self.log
                    .iter()
                    .map(|l| {
                        let mut duration = Zval::new();
                        duration.set_double(l.duration_ms);
                        assoc_zval(vec![
                            ("sql".into(), str_zval(&l.sql)),
                            ("binds".into(), long_zval(l.binds as i64)),
                            ("duration_ms".into(), duration),
                            ("success".into(), bool_zval(l.success)),
                            ("rows".into(), long_zval(l.rows as i64)),
                            (
                                "error_code".into(),
                                l.error_code
                                    .as_deref()
                                    .map(str_zval)
                                    .unwrap_or_else(Zval::null),
                            ),
                            (
                                "error_message".into(),
                                l.error_message
                                    .as_deref()
                                    .map(str_zval)
                                    .unwrap_or_else(Zval::null),
                            ),
                        ])
                    })
                    .collect(),
            ))
        })
    }
}

fn check_type(t: Option<&str>) -> PhpResult<()> {
    match t {
        Some(t) if !is_known_bind_type(t) => Err(usage_error(format!("unknown bind type '{}'", t))),
        _ => Ok(()),
    }
}
