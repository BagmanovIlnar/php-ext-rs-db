//! Error types for `rs_database_connect`. Display output must never include passwords.
//!
//! Server errors carry their code (SQLSTATE or `ORA-xxxxx`) and a derived
//! [`DbErrorKind`] with `retryable` / `connection_lost` / `transaction_aborted`
//! flags, so callers decide without parsing message text (bug.md §12C).

use std::fmt;

/// Top-level error enum for the extension core (Rust side).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    Dsn(String),
    Connection(String),
    PoolExhausted,
    PoolTimeout,
    Sql(String),
    Bind(String),
    /// Client-side driver failure without a server code (ODPI-C, rust-postgres I/O).
    Driver(String),
    /// Server answered with an error code.
    Db(DbError),
    Internal(String),
}

/// Coarse failure class shared by both drivers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DbErrorKind {
    Connection,
    Authentication,
    Timeout,
    Transaction,
    Constraint,
    Syntax,
    Bind,
    TypeConversion,
    /// Server rejected the statement, no more specific class (RAISE EXCEPTION, ORA-06512, ...).
    Sql,
    Internal,
}

impl DbErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            DbErrorKind::Connection => "connection",
            DbErrorKind::Authentication => "authentication",
            DbErrorKind::Timeout => "timeout",
            DbErrorKind::Transaction => "transaction",
            DbErrorKind::Constraint => "constraint",
            DbErrorKind::Syntax => "syntax",
            DbErrorKind::Bind => "bind",
            DbErrorKind::TypeConversion => "type_conversion",
            DbErrorKind::Sql => "sql",
            DbErrorKind::Internal => "internal",
        }
    }
}

/// A server error: `code` is a SQLSTATE (`23505`) or `ORA-00001`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DbError {
    pub kind: DbErrorKind,
    pub code: String,
    pub message: String,
    pub retryable: bool,
    /// The session is gone (socket closed, server shut down): the physical
    /// connection must be discarded, not returned to the pool.
    pub connection_lost: bool,
    /// PostgreSQL `25P02`: the transaction stays aborted until `ROLLBACK`.
    pub transaction_aborted: bool,
    pub is_postgres: bool,
}

impl DbError {
    /// Classify a PostgreSQL SQLSTATE.
    pub fn pg(sqlstate: impl Into<String>, message: impl Into<String>) -> Self {
        let code = sqlstate.into();
        let class = code.get(..2).unwrap_or("").to_string();
        let kind = match class.as_str() {
            "08" if code != "08P01" => DbErrorKind::Connection,
            "08" => DbErrorKind::Bind, // protocol violation: bind count mismatch etc.
            "28" => DbErrorKind::Authentication,
            "25" if code == "25P03" || code == "25P04" => DbErrorKind::Connection, // idle_in_transaction_session_timeout / transaction_timeout (PG 17+): FATAL, session gone
            "25" | "3B" => DbErrorKind::Transaction,
            "40" => DbErrorKind::Transaction, // serialization, deadlock
            "55" if code == "55P03" => DbErrorKind::Transaction, // lock not available
            "55" | "53" | "54" | "58" | "XX" | "F0" | "0Z" | "26" => DbErrorKind::Internal,
            "23" | "20" | "44" => DbErrorKind::Constraint,
            "22" => DbErrorKind::TypeConversion,
            "42" | "34" | "0A" | "0L" | "0P" | "3D" | "3F" => DbErrorKind::Syntax,
            "21" | "38" | "39" | "P0" | "HV" | "01" | "02" => DbErrorKind::Sql,
            "57" if code == "57014" => DbErrorKind::Timeout, // statement_timeout
            "57" => DbErrorKind::Connection, // admin/crash shutdown, cannot_connect_now, db dropped
            _ => DbErrorKind::Internal,
        };
        let retryable = matches!(
            code.as_str(),
            "40001" | "40P01" | "55P03" | "53000" | "53100" | "53200" | "57P03"
        );
        // 08P01 (protocol_violation) is an ERROR, not FATAL: the session survives it
        // (a bind-count mismatch reported by the server) — kind Bind, not lost.
        let connection_lost = (class == "08" && code != "08P01")
            || matches!(
                code.as_str(),
                "25P03" | "25P04" | "57P01" | "57P02" | "57P04" | "57P05"
            );
        let transaction_aborted = code == "25P02";
        Self {
            kind,
            code,
            message: message.into(),
            retryable,
            connection_lost,
            transaction_aborted,
            is_postgres: true,
        }
    }

    /// Classify an Oracle `ORA-` / `DPI-` code (`dpi` codes are negative).
    pub fn oracle(code: i32, message: impl Into<String>) -> Self {
        let code_text = if code < 0 {
            format!("DPI-{:04}", -code)
        } else {
            format!("ORA-{:05}", code)
        };
        let kind = match code {
            // session died / cannot be established
            -1080
            | -1014
            | 3113
            | 3114 // not connected to ORACLE
            | 3135
            | 27101
            | 27102
            | 12541
            | 12150..=12599
            | 1003
            | 1034
            | 1089
            | 1090
            | 1092
            | 28 // your session has been killed
            | 1012 // not logged on: every call after a kill / a lost session
            | 2396 // exceeded maximum idle time
            | -1010 // DPI-1010: not connected
            => DbErrorKind::Connection,
            1017 | 28000..=28099 => DbErrorKind::Authentication,
            1013 | 3006 | 54 | -1067 => DbErrorKind::Timeout, // call timeout, wait timeout, NOWAIT
            60 | 1456 | 1555 | 8176 | 8177 => DbErrorKind::Transaction, // deadlock, DML in a READ ONLY transaction, snapshot, serialize
            1 | 2290..=2292 | 1400 => DbErrorKind::Constraint,
            1722 | 932 | 1438 | 1439 | 1401 | 1489 | 1822 | 1858 => DbErrorKind::TypeConversion,
            1008 | 1745 => DbErrorKind::Bind,
            900..=999 | 1700..=1799 | 6550 | 4063 => DbErrorKind::Syntax,
            _ => DbErrorKind::Sql,
        };
        let retryable = matches!(code, 60 | 1555 | 8176 | 8177 | 3006 | 54);
        let connection_lost = matches!(
            code,
            -1080
                | -1014
                | 3113
                | 3114
                | 3135
                | 27101
                | 27102
                | 1089
                | 1090
                | 1092 // instance terminated, disconnection forced
                | 1034
                // TNS: on an established session every TNS error is the transport gone
                | 12150..=12599 | 28 | 1012 | 2396 | -1010 | -1067 // DPI-1067: call timeout exceeded — ODPI-C closes the connection
        );
        Self {
            kind,
            code: code_text,
            message: message.into(),
            retryable,
            connection_lost,
            transaction_aborted: false,
            is_postgres: false,
        }
    }

    pub fn is_connection_lost(&self) -> bool {
        self.connection_lost
    }
}

impl Error {
    /// Sanitize a message that might accidentally contain a password substring.
    pub fn sanitize_message(msg: &str, password: Option<&str>) -> String {
        let mut out = msg.to_string();
        if let Some(pwd) = password {
            if !pwd.is_empty() {
                out = out.replace(pwd, "***");
            }
        }
        out
    }

    /// Server code (SQLSTATE / `ORA-xxxxx` / `DPI-xxxx`) when known.
    pub fn code(&self) -> Option<&str> {
        match self {
            Error::Db(e) => Some(&e.code),
            _ => None,
        }
    }

    /// Failure class of any error (text heuristics only for code-less driver errors).
    pub fn kind(&self) -> DbErrorKind {
        match self {
            Error::Dsn(_) | Error::Sql(_) => DbErrorKind::Sql,
            Error::Connection(_) | Error::PoolExhausted | Error::PoolTimeout => {
                DbErrorKind::Connection
            }
            Error::Bind(_) => DbErrorKind::Bind,
            Error::Internal(_) => DbErrorKind::Internal,
            Error::Driver(m) => {
                if let Some(code) = sqlstate_prefix(m) {
                    return DbError::pg(code, "").kind;
                }
                if let Some(code) = ora_code(m) {
                    return DbError::oracle(code, "").kind;
                }
                if is_connection_text(m) {
                    DbErrorKind::Connection
                } else {
                    DbErrorKind::Internal
                }
            }
            Error::Db(e) => e.kind,
        }
    }

    /// Did the session die (socket closed, server shut down)? Code-less driver
    /// messages fall back to the historical text heuristic.
    pub fn is_connection_lost(&self) -> bool {
        match self {
            Error::Connection(_) => true,
            Error::Db(e) => e.connection_lost,
            Error::Driver(m) => !sqlstate_prefix(m).is_some() && is_connection_text(m),
            _ => false,
        }
    }

    /// PostgreSQL transaction aborted (`25P02`): only `ROLLBACK` is allowed now.
    pub fn is_transaction_aborted(&self) -> bool {
        match self {
            Error::Db(e) => e.transaction_aborted,
            Error::Driver(m) => m.starts_with("[25P02]"),
            _ => false,
        }
    }

    /// Transient failure worth a retry (deadlock, serialization, lock timeout).
    pub fn is_retryable(&self) -> bool {
        matches!(self, Error::Db(e) if e.retryable)
    }
}

fn sqlstate_prefix(m: &str) -> Option<&str> {
    let rest = m.strip_prefix('[')?;
    let end = rest.find(']')?;
    Some(&rest[..end])
}

fn ora_code(m: &str) -> Option<i32> {
    let rest = m.strip_prefix("ORA-")?;
    rest.get(..5)?.parse().ok()
}

/// Historical text heuristic for code-less driver errors (ODPI-C socket errors).
fn is_connection_text(m: &str) -> bool {
    let l = m.to_ascii_lowercase();
    l.contains("connection closed")
        || l.contains("connection was closed")
        || l.contains("connection reset")
        || l.contains("broken pipe")
        || l.contains("error communicating with the server")
        || l.contains("unexpected eof")
        // tokio-postgres after a protocol violation (a COPY sub-protocol it did
        // not expect): the connection is closed right after the error.
        || l.contains("unexpected message from server")
        || l.contains("ora-03113")
        || l.contains("ora-03135")
        || l.contains("ora-03114")
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Dsn(msg) => write!(f, "Invalid DSN: {}", msg),
            Error::Connection(msg) => write!(f, "Connection error: {}", msg),
            Error::PoolExhausted => {
                write!(f, "Connection pool exhausted for this DSN in this process")
            }
            Error::PoolTimeout => write!(f, "Timed out waiting for a free connection slot"),
            Error::Sql(msg) => write!(f, "SQL error: {}", msg),
            Error::Bind(msg) => write!(f, "Bind error: {}", msg),
            Error::Driver(msg) => write!(f, "Driver error: {}", msg),
            Error::Db(e) => {
                if e.is_postgres {
                    write!(f, "Driver error: [{}] {}", e.code, e.message)
                } else {
                    write!(f, "Driver error: {}: {}", e.code, e.message)
                }
            }
            Error::Internal(msg) => write!(f, "Internal error: {}", msg),
        }
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_desync_is_a_lost_connection() {
        assert!(Error::Driver("unexpected message from server".into()).is_connection_lost());
        assert!(!Error::Driver("unexpected database error".into()).is_connection_lost());
    }

    #[test]
    fn display_variants_no_secrets() {
        let e = Error::Dsn("bad scheme".into());
        assert_eq!(format!("{}", e), "Invalid DSN: bad scheme");
        assert_eq!(
            format!("{}", Error::PoolExhausted),
            "Connection pool exhausted for this DSN in this process"
        );
    }

    #[test]
    fn sanitize_strips_password() {
        let msg = "failed for user secret123@host";
        assert_eq!(
            Error::sanitize_message(msg, Some("secret123")),
            "failed for user ***@host"
        );
    }

    #[test]
    fn pg_classification() {
        let e = Error::Db(DbError::pg(
            "57P05",
            "terminating connection due to idle-session timeout",
        ));
        assert!(e.is_connection_lost() && e.kind() == DbErrorKind::Connection);
        // The extension keeps a session "idle in transaction" between statements: this is the common one.
        let e = Error::Db(DbError::pg(
            "25P03",
            "terminating connection due to idle-in-transaction timeout",
        ));
        assert!(e.is_connection_lost() && e.kind() == DbErrorKind::Connection);
        let e = Error::Db(DbError::pg("23505", "duplicate key"));
        assert_eq!(e.kind(), DbErrorKind::Constraint);
        assert_eq!(e.code(), Some("23505"));
        assert_eq!(e.to_string(), "Driver error: [23505] duplicate key");
        assert!(!e.is_retryable());
        let e = Error::Db(DbError::pg("25P02", "current transaction is aborted"));
        assert!(e.is_transaction_aborted());
        assert_eq!(e.kind(), DbErrorKind::Transaction);
        let e = Error::Db(DbError::pg("40P01", "deadlock"));
        assert!(e.is_retryable());
        let e = Error::Db(DbError::pg("08006", "connection failure"));
        assert!(e.is_connection_lost());
        let e = Error::Db(DbError::pg(
            "57014",
            "canceling statement due to statement timeout",
        ));
        assert_eq!(e.kind(), DbErrorKind::Timeout);
        assert_eq!(
            Error::Db(DbError::pg("28P01", "pw")).kind(),
            DbErrorKind::Authentication
        );
        assert_eq!(
            Error::Db(DbError::pg("42P01", "no table")).kind(),
            DbErrorKind::Syntax
        );
        assert_eq!(
            Error::Db(DbError::pg("22P02", "bad int")).kind(),
            DbErrorKind::TypeConversion
        );
        // 08P01 does not kill the session: kind Bind, connection kept.
        let e = Error::Db(DbError::pg("08P01", "bind message supplies 3 parameters"));
        assert!(!e.is_connection_lost());
        assert_eq!(e.kind(), DbErrorKind::Bind);
        // transaction_timeout (PG 17+): FATAL like idle_in_transaction_session_timeout.
        let e = Error::Db(DbError::pg(
            "25P04",
            "terminating connection due to transaction timeout",
        ));
        assert!(e.is_connection_lost() && e.kind() == DbErrorKind::Connection);
    }

    #[test]
    fn oracle_classification() {
        let e = Error::Db(DbError::oracle(3113, "eof"));
        assert!(e.is_connection_lost());
        assert_eq!(e.to_string(), "Driver error: ORA-03113: eof");
        let e = Error::Db(DbError::oracle(3114, "not connected to ORACLE"));
        assert!(e.is_connection_lost() && e.kind() == DbErrorKind::Connection);
        // ORA-01092 (instance terminated) and a TNS transport error on a live session
        // are connection losses: the lease must be marked broken and replaced.
        for code in [1092, 12547, 12570] {
            let e = Error::Db(DbError::oracle(code, "gone"));
            assert!(e.is_connection_lost(), "{code}");
            assert!(e.kind() == DbErrorKind::Connection, "{code}");
        }
        let e = Error::Db(DbError::oracle(-1080, "closed"));
        assert_eq!(e.code(), Some("DPI-1080"));
        assert!(e.is_connection_lost());
        // Session killed / not logged on afterwards / idle time exceeded: dead
        // sessions must never return to the pool. DPI-1010 (not connected) and
        // DPI-1067 (call timeout: ODPI-C closes the connection) likewise.
        for code in [28, 1012, 2396, -1010] {
            let e = Error::Db(DbError::oracle(code, "gone"));
            assert!(e.is_connection_lost(), "{code}");
            assert!(e.kind() == DbErrorKind::Connection, "{code}");
        }
        let e = Error::Db(DbError::oracle(-1067, "call timeout exceeded"));
        assert!(e.is_connection_lost() && e.kind() == DbErrorKind::Timeout);
        assert_eq!(
            Error::Db(DbError::oracle(1017, "pw")).kind(),
            DbErrorKind::Authentication
        );
        assert!(Error::Db(DbError::oracle(60, "deadlock")).is_retryable());
        assert_eq!(
            Error::Db(DbError::oracle(1, "dup")).kind(),
            DbErrorKind::Constraint
        );
        assert_eq!(
            Error::Db(DbError::oracle(904, "col")).kind(),
            DbErrorKind::Syntax
        );
        assert_eq!(
            Error::Db(DbError::oracle(1013, "cancel")).kind(),
            DbErrorKind::Timeout
        );
    }

    #[test]
    fn codeless_driver_text_heuristic() {
        assert!(Error::Driver("DPI-1080: connection was closed".into()).is_connection_lost());
        assert!(!Error::Driver("[42P01] no table".into()).is_connection_lost());
        assert!(!Error::Driver("ORA-00904: x".into()).is_connection_lost());
    }
}
