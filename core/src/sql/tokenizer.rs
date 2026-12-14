//! SQL lexer and query classification for bind placeholders.

use crate::dsn::DriverKind;
use std::collections::HashMap;

/// Classified query kind after lexing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryKind {
    Select,
    Dml,
    Block,
    ReturningInto,
    Rejected,
}

/// Named bind placeholder (`:name`) location in the original SQL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placeholder {
    pub name: String,
    pub start: usize,
    pub end: usize,
    /// 1-based index for PostgreSQL `$n`.
    pub pg_index: usize,
}

/// A segment of the original SQL: literal text or placeholder slot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SqlSegment {
    Literal { start: usize, end: usize },
    Placeholder { pg_index: usize },
}

/// Immutable parse result (safe to cache in `Arc`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSql {
    pub original_sql: String,
    pub normalized_sql: String,
    pub segments: Vec<SqlSegment>,
    pub placeholders: Vec<Placeholder>,
    pub kind: QueryKind,
    pub is_plsql: bool,
    pub converted_sql: String,
    pub rejection_reason: Option<String>,
    /// Bind names from `RETURNING ... INTO :a, :b` (without leading `:`).
    pub returning_into_names: Vec<String>,
    /// PostgreSQL `RETURNING … INTO`: `$n` indices of the placeholders that
    /// remain parameters of the stripped statement (INTO targets are not).
    pub returning_into_inputs: Vec<usize>,
}

impl ParsedSql {
    /// Parse and classify SQL for the given driver.
    pub fn parse(driver: DriverKind, sql: &str) -> Self {
        let normalized = normalize_sql(sql);
        let mut placeholders = find_placeholders(&normalized);
        if driver == DriverKind::Oci8 {
            // OCI bind names are case-insensitive (`:foo` and `:FOO` are one
            // placeholder on the server) and at most 30 characters long.
            for ph in &mut placeholders {
                ph.name.make_ascii_lowercase();
            }
        }
        assign_pg_indices(&mut placeholders);

        let mut rejection = None;
        if driver == DriverKind::Oci8 {
            if let Some(ph) = placeholders.iter().find(|ph| ph.name.len() > 30) {
                rejection = Some(format!(
                    "Oracle bind name ':{}' is longer than 30 characters",
                    ph.name
                ));
            } else if code_words(&normalized).any(|w| w.eq_ignore_ascii_case("DBMS_MONITOR")) {
                // CLIENT_ID_TRACE_ENABLE, SERV_MOD_ACT_TRACE_ENABLE, *_STAT_ENABLE
                // … change the *instance*'s trace / statistics settings: they
                // outlive the connection, so closing it (the session-state
                // policy) would not undo them.
                rejection = Some(
                    "DBMS_MONITOR is not allowed through the extension: its trace and statistics settings are instance-wide and are not undone by closing the connection"
                        .into(),
                );
            }
        }
        let is_plsql = detect_is_plsql(&normalized, &mut rejection);
        let kind = if rejection.is_some() {
            QueryKind::Rejected
        } else {
            classify_kind(&normalized, is_plsql, &placeholders, &mut rejection)
        };

        if kind == QueryKind::Block && rejection.is_none() {
            if let Some(msg) = find_commit_rollback_in_block(&normalized) {
                rejection = Some(msg);
            }
        }

        let kind = if rejection.is_some() {
            QueryKind::Rejected
        } else {
            kind
        };

        let returning_into_names = if kind == QueryKind::ReturningInto {
            extract_returning_into_names(&normalized)
        } else {
            Vec::new()
        };
        // `$n` indices of the placeholders the server still receives: every one
        // outside the stripped INTO clause. By position, so a literal `'$2'`
        // is not a reference and `:a` used as input *and* target stays an input.
        let returning_into_inputs = if kind == QueryKind::ReturningInto {
            let range = returning_into_range(&normalized).expect("RETURNING INTO without INTO");
            placeholders
                .iter()
                .filter(|ph| !range.contains(&ph.start))
                .map(|ph| ph.pg_index)
                .collect::<std::collections::BTreeSet<_>>()
                .into_iter()
                .collect()
        } else {
            Vec::new()
        };

        let converted_sql = if kind == QueryKind::Rejected {
            normalized.clone()
        } else {
            build_converted_sql(
                driver,
                &normalized,
                &placeholders,
                kind,
                &returning_into_names,
            )
        };

        let segments = build_segments(&normalized, &placeholders);

        ParsedSql {
            original_sql: sql.to_string(),
            normalized_sql: normalized,
            segments,
            placeholders,
            kind,
            is_plsql,
            converted_sql,
            rejection_reason: rejection,
            returning_into_names,
            returning_into_inputs,
        }
    }

    /// Replace bare `RETURN;` with `EXIT rsdb_main;` for PostgreSQL block wrapping.
    pub fn replace_bare_return_for_pg_wrap(sql: &str) -> String {
        // Byte buffer: identifiers may be non-ASCII (PostgreSQL allows it),
        // so never push single bytes as chars.
        let mut out = Vec::with_capacity(sql.len() + 16);
        let bytes = sql.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if let Some(adv) = try_skip_non_code(sql, i) {
                if adv == 0 {
                    out.push(bytes[i]);
                    i += 1;
                } else {
                    out.extend_from_slice(&bytes[i..i + adv]);
                    i += adv;
                }
                continue;
            }
            if is_word_at(sql, i, "RETURN") {
                let after_kw = i + 6;
                if is_bare_return_statement(sql, after_kw) {
                    // With its `;`: the statement separator is consumed below.
                    out.extend_from_slice(b"EXIT rsdb_main;");
                    i = skip_after_bare_return(sql, after_kw);
                    continue;
                }
            }
            out.push(bytes[i]);
            i += 1;
        }
        String::from_utf8(out).expect("input is valid UTF-8")
    }
}

/// Version tag stored with cached parse results.
pub const PARSER_VERSION: u32 = 2;

fn normalize_sql(sql: &str) -> String {
    let mut s = sql.replace("\r\n", "\n").replace('\r', "\n");
    // Strip SQL*Plus terminator: `/` alone on the last non-empty line.
    let lines: Vec<&str> = s.lines().collect();
    if let Some(last) = lines.iter().rfind(|l| !l.trim().is_empty()) {
        if last.trim() == "/" {
            let mut kept = Vec::new();
            for line in lines {
                if !line.trim().is_empty() || !kept.is_empty() {
                    kept.push(line);
                }
            }
            if kept.last().map(|l| l.trim()) == Some("/") {
                kept.pop();
            }
            s = kept.join("\n");
        }
    }
    s.trim_end().to_string()
}

fn find_placeholders(sql: &str) -> Vec<Placeholder> {
    let mut out = Vec::new();
    let mut i = 0;
    let bytes = sql.as_bytes();
    while i < bytes.len() {
        if let Some(adv) = try_skip_non_code(sql, i) {
            i += adv;
            continue;
        }
        if bytes[i] == b':' {
            if i + 1 < bytes.len() && bytes[i + 1] == b':' {
                i += 2;
                continue;
            }
            if i + 1 < bytes.len() && bytes[i + 1] == b'=' {
                i += 2;
                continue;
            }
            // PostgreSQL array slices: `a[1:n]`, `a[1 : n]`, `a[:n]` — the colon
            // touches a bracket or a bound, or the name ends before `]`.
            let prev = if i > 0 { bytes[i - 1] } else { b' ' };
            let in_slice = prev == b'[' || prev == b']' || is_ident_continue(prev);
            let start = i;
            i += 1;
            let name_start = i;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }
            if i > name_start && !in_slice && !(i < bytes.len() && bytes[i] == b']') {
                out.push(Placeholder {
                    name: sql[name_start..i].to_string(),
                    start,
                    end: i,
                    pg_index: 0,
                });
            }
            continue;
        }
        if bytes[i] == b'?' {
            i += 1;
            continue;
        }
        i += 1;
    }
    out
}

fn assign_pg_indices(placeholders: &mut [Placeholder]) {
    let mut map: HashMap<String, usize> = HashMap::new();
    let mut next = 1usize;
    for ph in placeholders.iter_mut() {
        let idx = *map.entry(ph.name.clone()).or_insert_with(|| {
            let n = next;
            next += 1;
            n
        });
        ph.pg_index = idx;
    }
}

fn detect_is_plsql(sql: &str, rejection: &mut Option<String>) -> bool {
    let Some(kw) = first_significant_word(sql) else {
        return false;
    };
    match kw.as_str() {
        "DECLARE" => true,
        "BEGIN" => {
            if is_begin_transaction(sql) {
                *rejection = Some(
                    "use RsDataBaseConnect::beginTransaction() instead of BEGIN TRANSACTION/WORK"
                        .into(),
                );
                false
            } else if is_begin_semicolon_only(sql) {
                *rejection = Some("use beginTransaction() instead of standalone BEGIN;".into());
                false
            } else {
                true
            }
        }
        // The extension owns the transaction: its bookkeeping (level, savepoints,
        // what a later commit()/rollBack() means) must not diverge from the server.
        "COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" | "END" | "ABORT" => {
            *rejection = Some(format!(
                "standalone {} is not allowed; use beginTransaction(), commit(), rollBack(), savePoint(), rollBackTo(), releaseSavePoint()",
                kw
            ));
            false
        }
        "START" => {
            if matches!(second_significant_word(sql).as_deref(), Some("TRANSACTION")) {
                *rejection = Some("use beginTransaction() instead of START TRANSACTION".into());
            }
            false
        }
        _ => false,
    }
}

fn classify_kind(
    sql: &str,
    is_plsql: bool,
    placeholders: &[Placeholder],
    rejection: &mut Option<String>,
) -> QueryKind {
    if rejection.is_some() {
        return QueryKind::Rejected;
    }
    if is_plsql {
        return QueryKind::Block;
    }
    let Some(kw) = first_significant_word(sql) else {
        return QueryKind::Rejected;
    };
    match kw.to_ascii_uppercase().as_str() {
        "SELECT" | "WITH" => QueryKind::Select,
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" => {
            if has_returning_into(sql) {
                QueryKind::ReturningInto
            } else {
                QueryKind::Dml
            }
        }
        _ => {
            if !placeholders.is_empty() {
                QueryKind::Dml
            } else {
                QueryKind::Select
            }
        }
    }
}

/// Whether `sql` changes Oracle session state that `DBMS_SESSION.RESET_PACKAGE`
/// cannot undo, so the connection must not be reused: `ALTER SESSION …`,
/// `SET ROLE …`, `SET CONSTRAINT[S] …`, `DBMS_SESSION.SET_*` — as a statement
/// or inside a PL/SQL block. Judged by words outside comments, string literals
/// and quoted identifiers: `:result := 'ALTER SESSION'` assigns a value and
/// keeps the connection reusable.
///
/// Dynamic SQL (`EXECUTE IMMEDIATE`, `DBMS_SQL`): the text is known only when
/// it is one string literal — then its words decide. Anything else (a variable,
/// a bind, `'ALTER ' || 'SESSION …'`) may change the session and is dirty.
/// Still invisible, and forbidden by the contract: a nested `EXECUTE IMMEDIATE`
/// running a variable inside a clean-looking literal.
pub fn alters_session_state(sql: &str) -> bool {
    let bytes = sql.as_bytes();
    let mut prev = String::new();
    let mut prev_is_first = false;
    let mut i = 0;
    while i < bytes.len() {
        if let Some(adv) = try_skip_non_code(sql, i) {
            i += adv;
            continue;
        }
        if !is_ident_start(bytes[i]) {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && is_ident_continue(bytes[i]) {
            i += 1;
        }
        let word = sql[start..i].to_ascii_uppercase();
        if state_word_pair(&prev, &word, prev_is_first) || word == "DBMS_SQL" {
            return true;
        }
        if prev == "EXECUTE" && word == "IMMEDIATE" && dynamic_sql_is_dirty(sql, i) {
            return true;
        }
        // the word just read starts a statement iff nothing or EXECUTE IMMEDIATE preceded it
        prev_is_first = prev.is_empty() || prev == "IMMEDIATE";
        prev = word;
    }
    false
}

/// Two consecutive words that change the session: `ALTER SESSION`,
/// `DBMS_SESSION` followed by one of its `SET_*` calls — anywhere; `SET ROLE`,
/// `SET CONSTRAINT[S]` — only at a statement start (`at_start`).
fn state_word_pair(prev: &str, word: &str, at_start: bool) -> bool {
    match (prev, word) {
        ("ALTER", "SESSION") => true,
        ("SET", "ROLE" | "CONSTRAINT" | "CONSTRAINTS") => at_start,
        // SESSION_TRACE_ENABLE: SQL trace (optionally with bind values) stays on
        // until SESSION_TRACE_DISABLE — not undone by RESET_PACKAGE, so the
        // connection is closed instead of reused.
        ("DBMS_SESSION", w) => w.starts_with("SET_") || w == "SESSION_TRACE_ENABLE",
        _ => false,
    }
}

/// `EXECUTE IMMEDIATE <text>` starting at `from`: dirty unless `<text>` is one
/// string literal (not concatenated) whose words are clean.
fn dynamic_sql_is_dirty(sql: &str, from: usize) -> bool {
    let i = skip_blank(sql, from);
    // `q'[…]'` / `nq'…'`: the content, not the quote prefix, is the statement.
    let (adv, text) = match alt_quoted_at(sql, i) {
        Some((adv, content)) => (adv, content),
        None => {
            let Some(adv) = try_skip_non_code(sql, i).filter(|adv| *adv > 0) else {
                return true;
            };
            (adv, sql[i..i + adv].to_string())
        }
    };
    if sql[skip_blank(sql, i + adv)..].starts_with("||") {
        return true;
    }
    let mut prev = String::new();
    let mut prev_is_first = false;
    text.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$'))
        .filter(|w| !w.is_empty())
        .map(str::to_ascii_uppercase)
        .any(|w| {
            let hit = state_word_pair(&prev, &w, prev_is_first) || w == "DBMS_SQL";
            prev_is_first = prev.is_empty() || prev == "IMMEDIATE";
            prev = w;
            hit
        })
}

/// Whether the SELECT locks its rows (`FOR UPDATE [OF …] [NOWAIT | WAIT n | SKIP
/// LOCKED]`) — on Oracle only then are the row's LOBs writable (ORA-22920) and
/// a transaction is open. Word-based: `FOR /* lock */ UPDATE` is the same
/// statement, `'FOR UPDATE'` in a literal or a quoted identifier is not one.
pub fn has_for_update(sql: &str) -> bool {
    let mut prev = String::new();
    code_words(sql).map(|w| w.to_ascii_uppercase()).any(|w| {
        let hit = prev == "FOR" && w == "UPDATE";
        prev = w;
        hit
    })
}

/// Identifiers and keywords of `sql` outside comments, string literals and
/// quoted identifiers (a `$n` parameter is a word too).
fn code_words(sql: &str) -> impl Iterator<Item = &str> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    std::iter::from_fn(move || {
        while i < bytes.len() {
            if let Some(adv) = try_skip_non_code(sql, i) {
                i += adv;
                continue;
            }
            if !is_ident_start(bytes[i]) {
                i += 1;
                continue;
            }
            let start = i;
            i += 1;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }
            return Some(&sql[start..i]);
        }
        None
    })
}

fn has_returning_into(sql: &str) -> bool {
    let upper = sql.to_ascii_uppercase();
    if !upper.contains("RETURNING") {
        return false;
    }
    find_returning_into_start(sql).is_some()
}

/// The `INTO :a, :b` clause of a `RETURNING … INTO` statement: byte range of
/// the whole clause (`INTO` up to the last target, comments included).
fn returning_into_range(sql: &str) -> Option<std::ops::Range<usize>> {
    let into_pos = find_returning_into_start(sql)?;
    let mut end = into_pos + 4;
    loop {
        end = skip_blank(sql, end);
        if end >= sql.len() {
            break;
        }
        let b = sql.as_bytes()[end];
        // Original `:name` or already-converted `$n` after placeholder rewrite.
        if b == b':' || b == b'$' {
            end += 1;
            while end < sql.len() && is_ident_continue(sql.as_bytes()[end]) {
                end += 1;
            }
            continue;
        }
        if b == b',' {
            end += 1;
            continue;
        }
        break;
    }
    Some(into_pos..end)
}

/// Whitespace and comments — what the lexer sees as "nothing" between two words.
fn skip_blank(sql: &str, mut i: usize) -> usize {
    loop {
        i = skip_space(sql, i);
        match try_skip_comment(sql, i) {
            Some(0) | None => return i,
            Some(adv) => i += adv,
        }
    }
}

fn extract_returning_into_names(sql: &str) -> Vec<String> {
    let mut names = Vec::new();
    let Some(mut i) = find_returning_into_start(sql) else {
        return names;
    };
    i += 4; // INTO
    loop {
        i = skip_blank(sql, i);
        if i >= sql.len() {
            break;
        }
        if sql.as_bytes()[i] == b',' {
            i += 1;
            continue;
        }
        if sql.as_bytes()[i] == b':' {
            i += 1;
            let start = i;
            while i < sql.len() && is_ident_continue(sql.as_bytes()[i]) {
                i += 1;
            }
            if i > start {
                names.push(sql[start..i].to_string());
            }
            continue;
        }
        break;
    }
    names
}

fn find_returning_into_start(sql: &str) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(adv) = try_skip_non_code(sql, i) {
            i += adv;
            continue;
        }
        if is_word_at(sql, i, "RETURNING") {
            let mut j = i + 9;
            j = skip_space(sql, j);
            // Skip returning column list until INTO at paren depth 0
            let mut depth: i32 = 0;
            while j < bytes.len() {
                if let Some(adv) = try_skip_non_code(sql, j) {
                    j += adv;
                    continue;
                }
                if bytes[j] == b'(' {
                    depth += 1;
                    j += 1;
                    continue;
                }
                if bytes[j] == b')' {
                    depth = depth.saturating_sub(1);
                    j += 1;
                    continue;
                }
                if depth == 0 && is_word_at(sql, j, "INTO") {
                    return Some(j);
                }
                j += 1;
            }
        }
        i += 1;
    }
    None
}

fn find_commit_rollback_in_block(sql: &str) -> Option<String> {
    let mut i = 0;
    let bytes = sql.as_bytes();
    // The previous code word (`;` after a statement separator) and whether the
    // word being read is qualified (`:commit` bind, `rec.commit` field).
    let mut prev = String::new();
    let mut qualified = false;
    while i < bytes.len() {
        // `EXECUTE IMMEDIATE '<one string literal>'`: the literal is judged like
        // the block itself (`'COMMIT'`, `'BEGIN … COMMIT; END'`) — refused here,
        // like every other transaction control behind the bookkeeping. Checked
        // before the generic skip, which would consume the literal.
        if prev == "IMMEDIATE" {
            // `'COMMIT'`, `q'[COMMIT]'`, `nq'!COMMIT!'`: one literal of any Oracle
            // quoting form, judged like the block itself.
            let text = if bytes[i] == b'\'' {
                skip_string_literal(sql, i).map(|adv| sql[i + 1..i + adv - 1].replace("''", "'"))
            } else {
                alt_quoted_at(sql, i).map(|(_, content)| content)
            };
            if let Some(msg) = text.as_deref().and_then(find_commit_rollback_in_block) {
                return Some(format!(
                    "EXECUTE IMMEDIATE: {msg} (dynamic SQL is judged by its one literal)"
                ));
            }
        }
        if let Some(adv) = try_skip_non_code(sql, i) {
            i += adv;
            continue;
        }
        let b = bytes[i];
        if b == b';' {
            prev = ";".into();
            i += 1;
            continue;
        }
        if b == b':' || b == b'.' {
            qualified = true;
            i += 1;
            continue;
        }
        if !is_ident_start(b) {
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        while i < bytes.len() && is_ident_continue(bytes[i]) {
            i += 1;
        }
        let word = sql[start..i].to_ascii_uppercase();
        // `DBMS_TRANSACTION.COMMIT` and the other procedures are COMMIT/ROLLBACK/
        // SAVEPOINT by package (Oracle documents COMMIT as the equivalent of the
        // SQL statement) — anywhere in the block; only the two read-only functions
        // are left through.
        if prev == "DBMS_TRANSACTION"
            && qualified
            && !matches!(word.as_str(), "LOCAL_TRANSACTION_ID" | "TRANSACTION_ID")
        {
            return Some(format!(
                "DBMS_TRANSACTION.{word} inside an anonymous block is not allowed: it ends or splits the transaction the extension owns"
            ));
        }
        // `COMMIT`/`ROLLBACK`/`RELEASE` are statements only at the start of a
        // statement: after `;` or a block opener (the user block is wrapped in
        // `BEGIN … END`, so the first word counts). As column, variable or field
        // names (`SELECT commit FROM commits`, `:commit`, `rec.commit`) they are
        // ordinary identifiers in PostgreSQL and in SQL inside PL/SQL.
        let at_start =
            !qualified && matches!(prev.as_str(), "" | ";" | "BEGIN" | "THEN" | "ELSE" | "LOOP");
        if at_start {
            if word == "COMMIT" {
                return Some("COMMIT inside an anonymous block is not allowed".into());
            }
            if word == "ROLLBACK" && !rolls_back_to_savepoint(sql, i) {
                return Some("ROLLBACK inside an anonymous block is not allowed".into());
            }
            // `SAVEPOINT rsdb_1_2` / `ROLLBACK TO SAVEPOINT rsdb_1_2`: the extension's
            // own savepoints are off limits in SQL too (a same-named SAVEPOINT
            // moves the point; a user rollback into it undoes part of the level).
            if word == "SAVEPOINT" || (word == "ROLLBACK" && rolls_back_to_savepoint(sql, i)) {
                let internal = savepoint_name_after(sql, i)
                    .is_some_and(|name| name.to_ascii_uppercase().starts_with("RSDB_"));
                if internal {
                    return Some(
                        "savepoint name uses the internal prefix 'RSDB_' and is not allowed in SQL"
                            .into(),
                    );
                }
            }
            if word == "RELEASE" {
                return Some(
                    "RELEASE SAVEPOINT inside an anonymous block is not allowed: the extension owns the savepoints (use nested BEGIN … EXCEPTION)"
                        .into(),
                );
            }
        }
        qualified = false;
        prev = word;
    }
    None
}

/// `ROLLBACK TO [SAVEPOINT] name` keeps every savepoint (and so the extension's
/// bookkeeping) intact: the one rollback form allowed inside a block.
fn rolls_back_to_savepoint(sql: &str, after_kw: usize) -> bool {
    let mut i = after_kw;
    loop {
        if let Some(adv) = try_skip_non_code(sql, i) {
            if adv == 0 {
                return false;
            }
            i += adv;
        } else if sql.as_bytes()[i].is_ascii_whitespace() {
            i += 1;
        } else {
            return is_word_at(sql, i, "TO");
        }
    }
}

fn build_converted_sql(
    driver: DriverKind,
    sql: &str,
    placeholders: &[Placeholder],
    kind: QueryKind,
    returning_into: &[String],
) -> String {
    let mut base = if driver == DriverKind::Pg {
        replace_placeholders_pg(sql, placeholders)
    } else {
        sql.to_string()
    };
    if kind == QueryKind::ReturningInto && driver == DriverKind::Pg {
        base = strip_returning_into_clause(&base);
        let _ = returning_into;
    }
    base
}

fn strip_returning_into_clause(sql: &str) -> String {
    let Some(range) = returning_into_range(sql) else {
        return sql.to_string();
    };
    let (into_pos, end) = (range.start, range.end);
    let mut out = String::new();
    out.push_str(&sql[..into_pos]);
    out.push_str(&sql[end..]);
    out
}

fn replace_placeholders_pg(sql: &str, placeholders: &[Placeholder]) -> String {
    if placeholders.is_empty() {
        return sql.to_string();
    }
    let mut out = String::with_capacity(sql.len());
    let mut last = 0;
    for ph in placeholders {
        out.push_str(&sql[last..ph.start]);
        out.push('$');
        out.push_str(&ph.pg_index.to_string());
        last = ph.end;
    }
    out.push_str(&sql[last..]);
    out
}

fn build_segments(sql: &str, placeholders: &[Placeholder]) -> Vec<SqlSegment> {
    let mut segs = Vec::new();
    let mut last = 0;
    for ph in placeholders {
        if ph.start > last {
            segs.push(SqlSegment::Literal {
                start: last,
                end: ph.start,
            });
        }
        segs.push(SqlSegment::Placeholder {
            pg_index: ph.pg_index,
        });
        last = ph.end;
    }
    if last < sql.len() {
        segs.push(SqlSegment::Literal {
            start: last,
            end: sql.len(),
        });
    }
    segs
}

fn first_significant_word(sql: &str) -> Option<String> {
    let mut i = 0;
    while i < sql.len() {
        if let Some(adv) = try_skip_non_code(sql, i) {
            i += adv;
            continue;
        }
        if is_ident_start(sql.as_bytes()[i]) {
            let start = i;
            i += 1;
            while i < sql.len() && is_ident_continue(sql.as_bytes()[i]) {
                i += 1;
            }
            return Some(sql[start..i].to_ascii_uppercase());
        }
        i += 1;
    }
    None
}

fn second_significant_word(sql: &str) -> Option<String> {
    let mut seen = 0;
    let mut i = 0;
    while i < sql.len() {
        if let Some(adv) = try_skip_non_code(sql, i) {
            i += adv;
            continue;
        }
        if is_ident_start(sql.as_bytes()[i]) {
            let start = i;
            i += 1;
            while i < sql.len() && is_ident_continue(sql.as_bytes()[i]) {
                i += 1;
            }
            seen += 1;
            if seen == 2 {
                return Some(sql[start..i].to_ascii_uppercase());
            }
            continue;
        }
        i += 1;
    }
    None
}

fn is_begin_transaction(sql: &str) -> bool {
    // PostgreSQL `BEGIN [WORK|TRANSACTION] [ISOLATION LEVEL …] [READ WRITE|ONLY]
    // [NOT] DEFERRABLE`; a PL/SQL block never starts with one of these words.
    matches!(
        word_after_begin(sql).as_deref(),
        Some("TRANSACTION" | "WORK" | "ISOLATION" | "READ" | "DEFERRABLE" | "NOT")
    )
}

fn is_begin_semicolon_only(sql: &str) -> bool {
    let mut i = 0;
    while i < sql.len() {
        if let Some(adv) = try_skip_non_code(sql, i) {
            i += adv;
            continue;
        }
        if is_word_at(sql, i, "BEGIN") {
            let mut j = i + 5;
            j = skip_space(sql, j);
            return j < sql.len() && sql.as_bytes()[j] == b';';
        }
        return false;
    }
    false
}

fn word_after_begin(sql: &str) -> Option<String> {
    let mut i = 0;
    while i < sql.len() {
        if let Some(adv) = try_skip_non_code(sql, i) {
            i += adv;
            continue;
        }
        if is_word_at(sql, i, "BEGIN") {
            let mut j = i + 5;
            j = skip_space(sql, j);
            if j >= sql.len() {
                return None;
            }
            if !is_ident_start(sql.as_bytes()[j]) {
                return None;
            }
            let start = j;
            j += 1;
            while j < sql.len() && is_ident_continue(sql.as_bytes()[j]) {
                j += 1;
            }
            return Some(sql[start..j].to_ascii_uppercase());
        }
        return None;
    }
    None
}

fn is_word_at(sql: &str, i: usize, word: &str) -> bool {
    // ASCII-case-insensitive byte comparison (`commit;` in a block is a
    // transaction control as much as `COMMIT;`): `i` may sit inside a
    // multi-byte char.
    if !sql.as_bytes()[i..]
        .get(..word.len())
        .is_some_and(|w| w.eq_ignore_ascii_case(word.as_bytes()))
    {
        return false;
    }
    let end = i + word.len();
    if i > 0 && is_ident_continue(sql.as_bytes()[i - 1]) {
        return false;
    }
    if end < sql.len() && is_ident_continue(sql.as_bytes()[end]) {
        return false;
    }
    true
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_' || b == b'$'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'$'
}

fn skip_space(sql: &str, mut i: usize) -> usize {
    while i < sql.len() && sql.as_bytes()[i].is_ascii_whitespace() {
        i += 1;
    }
    i
}

/// Skip comments, strings, identifiers. Returns bytes advanced, or 0 if not at skippable token.
fn try_skip_non_code(sql: &str, i: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    if i >= bytes.len() {
        return Some(0);
    }
    if let Some(adv) = try_skip_comment(sql, i) {
        return Some(adv);
    }
    // Dollar quoting $tag$...$tag$ — the tag is empty or an identifier
    // (`$$`, `$fn$`); `$1 + $1` is two parameters, not a `$1 + $`-quoted string.
    if bytes[i] == b'$' && (i == 0 || !is_ident_continue(bytes[i - 1])) {
        if let Some(tag_end) = sql[i + 1..].find('$') {
            let tag = &sql[i..=i + 1 + tag_end];
            let name = &tag[1..tag.len() - 1];
            let valid = name.is_empty()
                || (is_ident_start(name.as_bytes()[0]) && name.bytes().all(is_ident_continue));
            if valid {
                if let Some(rel) = sql[i + tag.len()..].find(tag) {
                    return Some(tag.len() + rel + tag.len());
                }
            }
        }
    }
    // Double-quoted identifier
    if bytes[i] == b'"' {
        let mut j = i + 1;
        while j < bytes.len() {
            if bytes[j] == b'"' {
                if j + 1 < bytes.len() && bytes[j + 1] == b'"' {
                    j += 2;
                    continue;
                }
                return Some(j + 1 - i);
            }
            j += 1;
        }
        return Some(bytes.len() - i);
    }
    // Oracle q'[...]' style. The prefix is a token of its own: `ELSE'...'`,
    // `WHEN'...'` end with an identifier character, so their literal is a plain one.
    let word_start = i == 0 || !is_ident_continue(bytes[i - 1]);
    if word_start
        && (bytes[i] == b'q' || bytes[i] == b'Q')
        && i + 2 < bytes.len()
        && bytes[i + 1] == b'\''
    {
        if let Some(adv) = skip_oracle_q_quote(sql, i) {
            return Some(adv);
        }
    }
    // Oracle `nq'…'` (national-character q-quote): the prefix is `n` + `q'…'`.
    if word_start
        && (bytes[i] == b'n' || bytes[i] == b'N')
        && i + 2 < bytes.len()
        && (bytes[i + 1] == b'q' || bytes[i + 1] == b'Q')
        && bytes[i + 2] == b'\''
    {
        if let Some(adv) = skip_oracle_q_quote(sql, i + 1) {
            return Some(adv + 1);
        }
    }
    // String literal '
    if bytes[i] == b'\'' {
        return skip_string_literal(sql, i);
    }
    // PostgreSQL E'...' (backslash escapes, so not `skip_string_literal`)
    if word_start
        && (bytes[i] == b'e' || bytes[i] == b'E')
        && i + 1 < bytes.len()
        && bytes[i + 1] == b'\''
    {
        return Some(skip_escape_string_literal(sql, i));
    }
    None
}

/// A `--` line comment or a (nesting, PostgreSQL-style) `/* */` block comment.
fn try_skip_comment(sql: &str, i: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    if i >= bytes.len() {
        return Some(0);
    }
    if i + 1 < bytes.len() && bytes[i] == b'-' && bytes[i + 1] == b'-' {
        let mut j = i + 2;
        while j < bytes.len() && bytes[j] != b'\n' {
            j += 1;
        }
        return Some(j - i);
    }
    if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
        let mut j = i + 2;
        let mut depth = 1usize;
        while j + 1 < bytes.len() {
            if bytes[j] == b'/' && bytes[j + 1] == b'*' {
                depth += 1;
                j += 2;
                continue;
            }
            if bytes[j] == b'*' && bytes[j + 1] == b'/' {
                depth -= 1;
                if depth == 0 {
                    return Some(j + 2 - i);
                }
                j += 2;
                continue;
            }
            j += 1;
        }
        return Some(bytes.len() - i);
    }
    None
}

/// Length of a PostgreSQL escape string `E'...'` starting at `i`: a backslash
/// makes the next byte literal (`\'` does not end the string), `''` is a quote.
fn skip_escape_string_literal(sql: &str, i: usize) -> usize {
    let bytes = sql.as_bytes();
    let mut j = i + 2;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j += 2,
            b'\'' if j + 1 < bytes.len() && bytes[j + 1] == b'\'' => j += 2,
            b'\'' => return j + 1 - i,
            _ => j += 1,
        }
    }
    bytes.len() - i
}

fn skip_string_literal(sql: &str, i: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    if bytes[i] != b'\'' {
        return None;
    }
    let mut j = i + 1;
    while j < bytes.len() {
        if bytes[j] == b'\'' {
            if j + 1 < bytes.len() && bytes[j + 1] == b'\'' {
                j += 2;
                continue;
            }
            return Some(j + 1 - i);
        }
        j += 1;
    }
    Some(bytes.len() - i)
}

/// Oracle alternative quoting at `i` (`q'[…]'`, `Q'…'`, `nq'…'`, `NQ'…'`): the
/// advance over the whole literal and its content. `i` must be a word start.
fn alt_quoted_at(sql: &str, i: usize) -> Option<(usize, String)> {
    let bytes = sql.as_bytes();
    if i > 0 && is_ident_continue(bytes[i - 1]) {
        return None;
    }
    let (q_at, prefix) = match (bytes.get(i), bytes.get(i + 1), bytes.get(i + 2)) {
        (Some(b'q') | Some(b'Q'), Some(b'\''), _) => (i, 0),
        (Some(b'n') | Some(b'N'), Some(b'q') | Some(b'Q'), Some(b'\'')) => (i + 1, 1),
        _ => return None,
    };
    let adv = skip_oracle_q_quote(sql, q_at)?;
    let delim_len = sql[q_at + 2..].chars().next()?.len_utf8();
    let paired = matches!(bytes[q_at + 2], b'[' | b'{' | b'(' | b'<');
    let start = q_at + 2 + delim_len;
    let end = q_at + adv - 1 - if paired { 1 } else { delim_len };
    Some((adv + prefix, sql[start..end].to_string()))
}

/// The savepoint named after `SAVEPOINT` / `ROLLBACK TO [SAVEPOINT]` at `i`
/// (identifier or double-quoted identifier), lower-cased prefix aside.
fn savepoint_name_after(sql: &str, i: usize) -> Option<String> {
    let mut j = skip_blank(sql, i);
    let bytes = sql.as_bytes();
    if bytes.get(j) == Some(&b'T') && bytes.get(j + 1) == Some(&b'O') {
        j = skip_blank(sql, j + 2);
    }
    let bytes = sql.as_bytes();
    if bytes.get(j) == Some(&b'S')
        && sql[j..]
            .get(..9)
            .is_some_and(|s| s.eq_ignore_ascii_case("SAVEPOINT"))
    {
        j = skip_blank(sql, j + 9);
    }
    let bytes = sql.as_bytes();
    if bytes.get(j) == Some(&b'"') {
        let mut k = j + 1;
        while k < bytes.len() {
            if bytes[k] == b'"' {
                if bytes.get(k + 1) == Some(&b'"') {
                    k += 2;
                    continue;
                }
                return Some(sql[j + 1..k].replace("\"\"", "\""));
            }
            k += 1;
        }
        return None;
    }
    let start = j;
    while j < bytes.len() && (is_ident_continue(bytes[j]) || bytes[j] == b'$') {
        j += 1;
    }
    (j > start).then(|| sql[start..j].to_string())
}

fn skip_oracle_q_quote(sql: &str, i: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    if i + 3 >= bytes.len() {
        return None;
    }
    let delim = bytes[i + 2];
    if bytes[i + 1] != b'\'' {
        return None;
    }
    // Paired delimiters close with their partner: q'[...]' q'{...}' q'(...)' q'<...>';
    // any other character — single- or multi-byte (Oracle allows both, e.g.
    // q'я…я') — closes with itself.
    let delim_len = sql[i + 2..].chars().next()?.len_utf8();
    let close: &[u8] = match delim {
        b'[' => b"]",
        b'{' => b"}",
        b'(' => b")",
        b'<' => b">",
        _ => &bytes[i + 2..i + 2 + delim_len],
    };
    let mut j = i + 2 + delim_len;
    while j < bytes.len() {
        if bytes[j..].starts_with(close) && bytes[j + close.len()..].starts_with(b"'") {
            return Some(j + close.len() + 1 - i);
        }
        j += 1;
    }
    None
}

fn is_bare_return_statement(sql: &str, after_kw: usize) -> bool {
    // Comment-aware: `RETURN /* done */;` and `RETURN -- done\n;` are bare too,
    // and a RETURN that stays a RETURN leaves the wrapper before the OUT
    // variables are saved.
    let j = skip_blank(sql, after_kw);
    j < sql.len() && sql.as_bytes()[j] == b';'
}

fn skip_after_bare_return(sql: &str, after_kw: usize) -> usize {
    let mut j = skip_blank(sql, after_kw);
    if j < sql.len() && sql.as_bytes()[j] == b';' {
        j += 1;
    }
    j
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn placeholder_in_string_ignored() {
        let sql = "SELECT ':foo' AS x, :bar FROM t";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.placeholders.len(), 1);
        assert_eq!(p.placeholders[0].name, "bar");
    }

    #[test]
    fn pg_cast_and_assign_skipped() {
        let sql = "SELECT 1::int, x := :v FROM t WHERE :a = 1";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.placeholders.len(), 2);
        assert!(p.placeholders.iter().any(|ph| ph.name == "v"));
        assert!(p.placeholders.iter().any(|ph| ph.name == "a"));
    }

    #[test]
    fn lexer_boundaries() {
        // `$1 + $1 … $1 + $1`: a repeated fragment between two `$` is not a dollar
        // quote (the swallowed text would hide FOR UPDATE / placeholders from the lexer)
        for sql in [
            "SELECT $1 + $1 AS a, $1 + $1 AS b FROM t FOR UPDATE",
            "SELECT COALESCE($1, 0) AS a, COALESCE($1, 0) AS b FROM t FOR UPDATE",
        ] {
            assert!(has_for_update(sql), "{sql}");
        }
        // real dollar quotes still are
        for sql in ["SELECT $$FOR UPDATE$$", "SELECT $fn$FOR UPDATE$fn$ AS z"] {
            assert!(!has_for_update(sql), "{sql}");
        }
        let p = ParsedSql::parse(DriverKind::Pg, "SELECT $$ :a $$, :b");
        assert_eq!(p.placeholders.len(), 1);
        assert_eq!(p.placeholders[0].name, "b");
        // PostgreSQL array slices are not named placeholders
        for sql in [
            "SELECT (ARRAY[1,2,3])[1:2]",
            "SELECT (ARRAY[1,2,3])[:3]",
            "SELECT (ARRAY[1,2,3])[1:]",
            "SELECT (ARRAY[1,2,3])[1 : 2]",
            "SELECT (ARRAY[1,2,3])[1:2][2:2]",
        ] {
            let p = ParsedSql::parse(DriverKind::Pg, sql);
            assert!(p.placeholders.is_empty(), "{sql}: {:?}", p.placeholders);
        }
        // a parameter after a literal glued to a keyword is still found
        let sql = "SELECT CASE WHEN :a > 0 THEN 'y' ELSE'O''Brien' END AS c, :b::text AS d";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.placeholders.len(), 2, "{:?}", p.placeholders);
        // a backslash in that literal: still one plain literal, not an E'…' string
        let sql = r"SELECT CASE WHEN :a > 0 THEN 'y' ELSE'C:\' END AS c, :b::text AS d";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.placeholders.len(), 2, "{:?}", p.placeholders);
        assert_eq!(
            p.converted_sql,
            r"SELECT CASE WHEN $1 > 0 THEN 'y' ELSE'C:\' END AS c, $2::text AS d"
        );
        let sql = r"SELECT CASE WHEN :a > 0 THEN 'y' ELSE q'[it's]' END AS c, :b FROM dual";
        let p = ParsedSql::parse(DriverKind::Oci8, sql);
        assert_eq!(p.placeholders.len(), 2, "{:?}", p.placeholders);
    }

    #[test]
    fn json_question_mark_not_placeholder() {
        let sql = "SELECT data ? 'key' FROM t WHERE :id = 1";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.placeholders.len(), 1);
    }

    #[test]
    fn pg_named_to_dollar() {
        let sql = "SELECT :a, :b, :a";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.converted_sql, "SELECT $1, $2, $1");
    }

    #[test]
    fn reject_standalone_commit() {
        let p = ParsedSql::parse(DriverKind::Pg, "COMMIT");
        assert_eq!(p.kind, QueryKind::Rejected);
        assert!(p.rejection_reason.is_some());
    }

    #[test]
    fn transaction_control_is_refused_in_every_form() {
        for driver in [DriverKind::Pg, DriverKind::Oci8] {
            for sql in [
                "COMMIT",
                "COMMIT WORK;",
                "/* done */ COMMIT;",
                "COMMIT WRITE IMMEDIATE",
                "ROLLBACK",
                "ROLLBACK WORK",
                "ROLLBACK TO SAVEPOINT sp1",
                "ROLLBACK TO sp1;",
                "SAVEPOINT sp1",
                "SAVEPOINT sp1;",
                "RELEASE SAVEPOINT sp1",
                "RELEASE sp1",
                "END;",
                "ABORT",
                "BEGIN WORK;",
                "BEGIN ISOLATION LEVEL SERIALIZABLE;",
                "BEGIN READ ONLY;",
                "BEGIN NOT DEFERRABLE;",
            ] {
                let p = ParsedSql::parse(driver, sql);
                assert_eq!(p.kind, QueryKind::Rejected, "{driver:?}: {sql}");
                assert!(p.rejection_reason.is_some(), "{driver:?}: {sql}");
            }
        }
        // In blocks: COMMIT/ROLLBACK/RELEASE in any form; ROLLBACK TO and SAVEPOINT stay.
        for sql in [
            "BEGIN COMMIT WRITE IMMEDIATE; END;",
            "BEGIN COMMIT WORK /* x */ ; END;",
            "BEGIN ROLLBACK WORK; END;",
            "BEGIN RELEASE SAVEPOINT sp1; END;",
            "BEGIN RELEASE sp1; END;",
            "BEGIN IF 1 = 1 THEN COMMIT; END IF; END;",
        ] {
            let p = ParsedSql::parse(DriverKind::Oci8, sql);
            assert_eq!(p.kind, QueryKind::Rejected, "{sql}");
        }
        for sql in [
            "BEGIN ROLLBACK TO SAVEPOINT sp1; END;",
            "BEGIN ROLLBACK -- keep the savepoint
 TO sp1; END;",
            "BEGIN SAVEPOINT sp2; NULL; END;",
            "DECLARE committed_at DATE; BEGIN NULL; END;",
            "BEGIN :s := 'COMMIT;'; END;",
        ] {
            let p = ParsedSql::parse(DriverKind::Oci8, sql);
            assert_eq!(p.kind, QueryKind::Block, "{sql}: {:?}", p.rejection_reason);
        }
    }

    #[test]
    fn reject_begin_transaction() {
        let p = ParsedSql::parse(DriverKind::Pg, "BEGIN TRANSACTION");
        assert_eq!(p.kind, QueryKind::Rejected);
    }

    #[test]
    fn block_detect_plsql() {
        let p = ParsedSql::parse(DriverKind::Pg, "BEGIN :x := 1; END;");
        assert_eq!(p.kind, QueryKind::Block);
        assert!(p.is_plsql);
    }

    #[test]
    fn commit_inside_block_rejected() {
        let sql = "BEGIN NULL; COMMIT; END;";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.kind, QueryKind::Rejected);
    }

    #[test]
    fn transaction_control_by_package_or_dynamic_sql_is_refused() {
        for s in [
            "BEGIN DBMS_TRANSACTION.COMMIT; END;",
            "begin dbms_transaction.commit; end;",
            "BEGIN DBMS_TRANSACTION.ROLLBACK; END;",
            "BEGIN DBMS_TRANSACTION.COMMIT_COMMENT('x'); END;",
            "BEGIN DBMS_TRANSACTION.SAVEPOINT('s'); END;",
            "BEGIN EXECUTE IMMEDIATE 'COMMIT'; END;",
            "begin execute immediate 'BEGIN INSERT INTO t VALUES (1); COMMIT; END'; end;",
            "BEGIN EXECUTE IMMEDIATE 'ROLLBACK'; END;",
        ] {
            let msg = find_commit_rollback_in_block(s).unwrap_or_default();
            assert!(!msg.is_empty(), "{s}");
            let p = ParsedSql::parse(DriverKind::Oci8, s);
            assert_eq!(p.kind, QueryKind::Rejected, "{s}");
        }
        // read-only functions of the package, and the allowed savepoint form in dynamic SQL
        for s in [
            "BEGIN :id := DBMS_TRANSACTION.LOCAL_TRANSACTION_ID; END;",
            "BEGIN EXECUTE IMMEDIATE 'ROLLBACK TO SAVEPOINT s'; END;",
        ] {
            assert!(find_commit_rollback_in_block(s).is_none(), "{s}");
        }
    }

    #[test]
    fn oracle_nq_and_multibyte_q_delimiters() {
        for s in [
            "SELECT nq'!it's :not_a_bind!' AS s, :id AS i FROM dual",
            "SELECT q'я it's я' AS s, :id AS i FROM dual",
            "SELECT Q'≤ a '' b ≥' AS s, :id AS i FROM dual",
        ] {
            let p = ParsedSql::parse(DriverKind::Oci8, s);
            assert_eq!(p.placeholders.len(), 1, "{s}");
            assert_eq!(p.placeholders[0].name, "id", "{s}");
        }
        // an identifier starting with nq is not a literal prefix
        let p = ParsedSql::parse(DriverKind::Oci8, "SELECT nq_value, :id FROM dual");
        assert_eq!(p.placeholders.len(), 1);
    }

    #[test]
    fn sql_trace_is_session_state_the_reset_cannot_undo() {
        assert!(alters_session_state(
            "BEGIN DBMS_SESSION.SESSION_TRACE_ENABLE(waits => TRUE, binds => TRUE); END;"
        ));
        assert!(!alters_session_state(
            "BEGIN DBMS_SESSION.RESET_PACKAGE; END;"
        ));
    }

    #[test]
    fn dbms_monitor_is_refused_not_closed() {
        // instance-wide trace / statistics settings outlive the connection
        for sql in [
            "BEGIN DBMS_MONITOR.CLIENT_ID_TRACE_ENABLE(client_id => 'shared-app', waits => TRUE, binds => TRUE); END;",
            "begin dbms_monitor.serv_mod_act_stat_enable('a', 'b', 'c'); end;",
            "CALL DBMS_MONITOR.DATABASE_TRACE_ENABLE()",
        ] {
            let p = ParsedSql::parse(DriverKind::Oci8, sql);
            assert_eq!(p.kind, QueryKind::Rejected, "{sql}");
            assert!(p.rejection_reason.as_deref().unwrap_or("").contains("DBMS_MONITOR"), "{sql}");
        }
        // PostgreSQL has no such package: the word is ordinary there
        let p = ParsedSql::parse(DriverKind::Pg, "SELECT dbms_monitor FROM t");
        assert_ne!(p.kind, QueryKind::Rejected);
    }

    #[test]
    fn execute_immediate_alternative_quoting_is_judged() {
        // session state inside an alternative-quoted literal: dirty → connection closed
        for sql in [
            "BEGIN EXECUTE IMMEDIATE q'<ALTER SESSION SET SQL_TRACE = TRUE>'; END;",
            "BEGIN EXECUTE IMMEDIATE nq'<DBMS_SESSION.SET_ROLE(\"R\")>'; END;",
        ] {
            assert!(alters_session_state(sql), "{sql}");
        }
        for sql in [
            "BEGIN EXECUTE IMMEDIATE q'[COMMIT]'; END;",
            "begin execute immediate NQ'!ROLLBACK!'; end;",
            "BEGIN EXECUTE IMMEDIATE q'я BEGIN NULL; COMMIT; END я'; END;",
        ] {
            let p = ParsedSql::parse(DriverKind::Oci8, sql);
            assert_eq!(p.kind, QueryKind::Rejected, "{sql}");
        }
        for sql in [
            "BEGIN EXECUTE IMMEDIATE q'[TRUNCATE TABLE t]'; END;",
            "BEGIN EXECUTE IMMEDIATE q'[BEGIN p(); END]'; END;",
            "DECLARE v VARCHAR2(30); BEGIN EXECUTE IMMEDIATE q'[SELECT :x FROM dual]' INTO v USING 1; END;",
        ] {
            let p = ParsedSql::parse(DriverKind::Oci8, sql);
            assert_ne!(p.kind, QueryKind::Rejected, "{sql}: {:?}", p.rejection_reason);
        }
        let (adv, content) = alt_quoted_at("q'[COMMIT]'", 0).unwrap();
        assert_eq!((adv, content.as_str()), (11, "COMMIT"));
        let (adv, content) = alt_quoted_at("nq'я it's я' x", 0).unwrap();
        assert_eq!((adv, content.as_str()), (14, " it's "));
        assert!(
            alt_quoted_at("colq'[x]'", 0).is_none(),
            "not at a word start"
        );
        assert!(alt_quoted_at("q'[x]'", 0).unwrap().0 == 6);
    }

    #[test]
    fn internal_savepoint_names_are_refused_in_sql() {
        for sql in [
            "BEGIN SAVEPOINT RSDB_1_2; END;",
            "begin savepoint rsdb_1_2; end;",
            "BEGIN SAVEPOINT \"RSDB_1_2\"; END;",
            "BEGIN ROLLBACK TO SAVEPOINT RSDB_1_2; END;",
            "BEGIN ROLLBACK TO RSDB_7_3; END;",
            "BEGIN SAVEPOINT /* c */ RSDB_x; END;",
        ] {
            let msg = find_commit_rollback_in_block(sql);
            assert!(
                msg.clone().is_some_and(|m| m.contains("RSDB_")),
                "{sql}: {msg:?}"
            );
        }
        for sql in [
            "BEGIN SAVEPOINT sp1; END;",
            "BEGIN ROLLBACK TO SAVEPOINT sp1; END;",
            "BEGIN SAVEPOINT MY_RSDB_1; END;",
            "BEGIN INSERT INTO t (savepoint) VALUES (1); END;",
        ] {
            assert!(find_commit_rollback_in_block(sql).is_none(), "{sql}");
        }
    }

    #[test]
    fn oracle_bind_names_are_case_insensitive_and_short() {
        let p = ParsedSql::parse(DriverKind::Oci8, "SELECT :foo, :FOO FROM dual");
        assert_eq!(p.placeholders.len(), 2);
        assert!(p.placeholders.iter().all(|ph| ph.name == "foo"));
        assert_eq!(p.placeholders[0].pg_index, p.placeholders[1].pg_index);
        let p = ParsedSql::parse(DriverKind::Oci8, "SELECT :Foo FROM dual");
        assert_eq!(p.placeholders[0].name, "foo");
        let p = ParsedSql::parse(
            DriverKind::Oci8,
            "SELECT :abcdefghijklmnopqrstuvwxyz01234 FROM dual",
        );
        assert_eq!(p.kind, QueryKind::Rejected);
        assert!(p
            .rejection_reason
            .as_deref()
            .unwrap_or("")
            .contains("30 characters"));
        let p = ParsedSql::parse(
            DriverKind::Oci8,
            "SELECT :abcdefghijklmnopqrstuvwxyz01 FROM dual",
        );
        assert_ne!(p.kind, QueryKind::Rejected);
        // PostgreSQL keeps the case and the length
        let p = ParsedSql::parse(DriverKind::Pg, "SELECT :foo, :FOO");
        assert_eq!(p.placeholders[0].pg_index, 1);
        assert_eq!(p.placeholders[1].pg_index, 2);
        let p = ParsedSql::parse(DriverKind::Pg, "SELECT :abcdefghijklmnopqrstuvwxyz0123");
        assert_ne!(p.kind, QueryKind::Rejected);
    }

    #[test]
    fn commit_rollback_in_block_any_case_only_at_statement_start() {
        // Any letter case: a lowercase `commit;` used to pass the lexer and
        // commit the transaction behind the extension's bookkeeping.
        for s in [
            "begin commit; end;",
            "BEGIN Commit; END;",
            "DECLARE n int; begin rollback; end;",
            "BEGIN IF x THEN COMMIT; END IF; END;",
            "BEGIN LOOP COMMIT; END LOOP; END;",
            "BEGIN EXCEPTION WHEN OTHERS THEN ROLLBACK; END;",
            "BEGIN CASE WHEN x THEN NULL; ELSE COMMIT; END CASE; END;",
            "begin release savepoint s; end;",
        ] {
            assert!(find_commit_rollback_in_block(s).is_some(), "{s}");
        }
        // Identifiers named like the keywords are not statements (PostgreSQL
        // does not reserve them; in SQL inside PL/SQL they are plain columns).
        for s in [
            "BEGIN INSERT INTO t (COMMIT, RELEASE) VALUES (1, 2); END;",
            "begin insert into t (commit) values (1); end;",
            "DO $b$ BEGIN SELECT commit INTO n FROM commits; END $b$",
            "BEGIN :commit := 1; END;",
            "BEGIN rec.commit := 1; END;",
            "BEGIN UPDATE t SET release = 'x' WHERE commit = 1; END;",
            "BEGIN ORDER_BY_COMMIT := 1; END;",
        ] {
            assert!(find_commit_rollback_in_block(s).is_none(), "{s}");
        }
    }

    #[test]
    fn bare_return_with_comment_is_rewritten_for_pg_wrap() {
        for s in [
            "BEGIN :o := 1; RETURN /* done */; END;",
            "BEGIN :o := 1; return -- done\n; END;",
        ] {
            assert!(
                ParsedSql::replace_bare_return_for_pg_wrap(s).contains("EXIT rsdb_main"),
                "{s}"
            );
        }
        assert!(
            !ParsedSql::replace_bare_return_for_pg_wrap("BEGIN RETURN x; END;")
                .contains("EXIT rsdb_main")
        );
        // the separator is part of the replacement: `EXIT rsdb_main END;` is a syntax error
        assert_eq!(
            ParsedSql::replace_bare_return_for_pg_wrap("BEGIN :o := 1; RETURN /* done */; END;"),
            "BEGIN :o := 1; EXIT rsdb_main; END;"
        );
        assert_eq!(
            ParsedSql::replace_bare_return_for_pg_wrap("BEGIN :o := 1; return -- done\n; END;"),
            "BEGIN :o := 1; EXIT rsdb_main; END;"
        );
    }

    #[test]
    fn commit_rollback_cannot_hide_behind_comment_or_work() {
        let s = "BEGIN UPDATE t SET a = 1; COMMIT /* bypass */; END;";
        assert!(find_commit_rollback_in_block(s)
            .unwrap()
            .starts_with("COMMIT"));
        let s = "BEGIN ROLLBACK -- undo\n; END;";
        assert!(find_commit_rollback_in_block(s)
            .unwrap()
            .starts_with("ROLLBACK"));
        for s in [
            "BEGIN COMMIT WORK; END;",
            "BEGIN ROLLBACK WORK /* x */ ; END;",
        ] {
            assert!(find_commit_rollback_in_block(s).is_some(), "{s}");
        }
        // not standalone statements of their own
        for s in [
            "BEGIN :s := 'COMMIT;'; END;",
            "BEGIN COMMITMENT := 1; END;",
            "BEGIN COMMITTED_AT := now(); END;",
        ] {
            assert!(find_commit_rollback_in_block(s).is_none(), "{s}");
        }
    }

    #[test]
    fn returning_into_names() {
        let sql = "INSERT INTO t(a) VALUES(1) RETURNING a INTO :out1, :out2";
        let p = ParsedSql::parse(DriverKind::Oci8, sql);
        assert_eq!(p.kind, QueryKind::ReturningInto);
        assert_eq!(p.returning_into_names, vec!["out1", "out2"]);
    }

    #[test]
    fn returning_into_pg_strips_converted_placeholders() {
        let sql = "INSERT INTO t(name, active) VALUES(:name, :active) RETURNING id INTO :newId";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.kind, QueryKind::ReturningInto);
        assert_eq!(p.returning_into_names, vec!["newId"]);
        let upper = p.converted_sql.to_ascii_uppercase();
        assert!(
            upper.contains("RETURNING"),
            "RETURNING clause must remain: {}",
            p.converted_sql
        );
        assert!(
            !upper.contains("RETURNING ID INTO") && !upper.contains("RETURNING ID  INTO"),
            "RETURNING ... INTO must be stripped to plain RETURNING: {}",
            p.converted_sql
        );
        assert!(
            !p.converted_sql
                .trim_end()
                .to_ascii_uppercase()
                .ends_with("INTO"),
            "trailing INTO must be removed: {}",
            p.converted_sql
        );
        assert!(
            !p.converted_sql.contains("$3"),
            "OUT bind must not remain as $n: {}",
            p.converted_sql
        );
        assert!(p.converted_sql.contains("$1") && p.converted_sql.contains("$2"));
        assert_eq!(p.returning_into_inputs, vec![1, 2]);
    }

    #[test]
    fn returning_into_clause_is_one_lexical_unit() {
        // Comments anywhere in the INTO list used to leave the clause half-parsed
        // (PostgreSQL: syntax error at or near "$2").
        let p = ParsedSql::parse(
            DriverKind::Pg,
            "UPDATE t SET name = 'new' WHERE id = :id RETURNING name, id INTO /* out */ :result /* 2nd */, :id2",
        );
        assert_eq!(p.kind, QueryKind::ReturningInto);
        assert_eq!(p.returning_into_names, vec!["result", "id2"]);
        assert_eq!(p.returning_into_inputs, vec![1]);
        assert_eq!(
            p.converted_sql,
            "UPDATE t SET name = 'new' WHERE id = $1 RETURNING name, id "
        );

        // A literal `'$2'` is not a parameter reference: the server gets one.
        let p = ParsedSql::parse(
            DriverKind::Pg,
            "UPDATE t SET name = 'new' WHERE id = :id RETURNING name || '$2' AS v INTO :result",
        );
        assert_eq!(p.kind, QueryKind::ReturningInto);
        assert_eq!(p.returning_into_names, vec!["result"]);
        assert_eq!(p.returning_into_inputs, vec![1]);
        assert_eq!(
            p.converted_sql,
            "UPDATE t SET name = 'new' WHERE id = $1 RETURNING name || '$2' AS v "
        );

        // Input and target with the same name: still a parameter.
        let p = ParsedSql::parse(
            DriverKind::Pg,
            "UPDATE t SET a = :a WHERE id = :id RETURNING a INTO :a",
        );
        assert_eq!(p.returning_into_names, vec!["a"]);
        assert_eq!(p.returning_into_inputs, vec![1, 2]);
    }

    #[test]
    fn normalize_trailing_slash() {
        let sql = "BEGIN NULL; END\n/\n";
        let p = ParsedSql::parse(DriverKind::Oci8, sql);
        assert!(!p.normalized_sql.ends_with('/'));
    }

    #[test]
    fn for_update_detection() {
        assert!(has_for_update(
            "SELECT doc FROM t WHERE id = :id FOR UPDATE"
        ));
        assert!(has_for_update("select doc from t for update of doc nowait"));
        assert!(!has_for_update("SELECT doc FROM t WHERE id = :id"));
    }

    #[test]
    fn replace_bare_return() {
        let sql = "BEGIN RETURN; END;";
        let out = ParsedSql::replace_bare_return_for_pg_wrap(sql);
        assert!(out.contains("EXIT rsdb_main"));
        assert!(!out.contains("RETURN;"));
    }

    #[test]
    fn e_string_literal_ignored() {
        let sql = "SELECT E'\\t' AS sep, :a FROM t WHERE s = 'x:1'";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.placeholders.len(), 1);
        assert_eq!(p.placeholders[0].name, "a");
        assert_eq!(
            p.converted_sql,
            "SELECT E'\\t' AS sep, $1 FROM t WHERE s = 'x:1'"
        );
    }

    #[test]
    fn non_ascii_identifiers_do_not_panic() {
        // PostgreSQL allows non-ASCII unquoted identifiers.
        let p = ParsedSql::parse(
            DriverKind::Pg,
            "INSERT INTO t(имя) VALUES (:a) RETURNING id INTO :new",
        );
        assert_eq!(p.kind, QueryKind::ReturningInto);
        assert_eq!(p.returning_into_names, vec!["new"]);
        assert!(!p.converted_sql.contains("$2"), "{}", p.converted_sql);
        let w = ParsedSql::replace_bare_return_for_pg_wrap("BEGIN RETURN; имя := 1; END;");
        assert!(w.contains("имя := 1"), "{}", w);
        assert!(w.contains("EXIT rsdb_main"));
    }

    #[test]
    fn dollar_quoting_skips_colon_inside() {
        let sql = "SELECT $x$ :notbind $x$, :yes";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.placeholders.len(), 1);
        assert_eq!(p.placeholders[0].name, "yes");
    }

    #[test]
    fn nested_pg_block_comments() {
        // PostgreSQL block comments nest: :hidden is still inside the outer comment.
        let sql = "SELECT /* outer /* inner */ :hidden */ :real_bind";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.placeholders.len(), 1);
        assert_eq!(p.placeholders[0].name, "real_bind");
        assert_eq!(
            &sql[p.placeholders[0].start..p.placeholders[0].end],
            ":real_bind"
        );
    }

    #[test]
    fn dollar_quoted_and_escape_strings() {
        let sql = "SELECT $tag$ :not_a_bind $tag$, E'escaped \\\\ string', :real_bind";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.placeholders.len(), 1);
        assert_eq!(p.placeholders[0].name, "real_bind");
    }

    #[test]
    fn session_state_detection() {
        for sql in [
            "ALTER SESSION SET CURRENT_SCHEMA = SYSTEM",
            "alter session set nls_date_format = 'YYYY-MM-DD'",
            "  SET ROLE APP_ROLE",
            "SET CONSTRAINT ALL DEFERRED",
            "BEGIN EXECUTE IMMEDIATE 'ALTER SESSION SET SQL_TRACE = TRUE'; END;",
            "BEGIN dbms_session.set_nls('NLS_DATE_FORMAT', '''DD-MM-YYYY'''); END;",
            "DECLARE r VARCHAR2(30); BEGIN EXECUTE IMMEDIATE 'SET ROLE ' || r; END;",
        ] {
            assert!(alters_session_state(sql), "{sql}");
        }
        for sql in [
            "SELECT * FROM t WHERE name = 'ALTER SESSION'",
            "UPDATE t SET role = 1",
            "INSERT INTO t (a) VALUES (:a)",
            "BEGIN DBMS_APPLICATION_INFO.SET_MODULE('m', 'a'); END;",
            "BEGIN EXECUTE IMMEDIATE 'TRUNCATE TABLE t'; END;",
            "SET TRANSACTION READ ONLY",
        ] {
            assert!(!alters_session_state(sql), "{sql}");
        }
    }

    #[test]
    fn comments_and_layout_do_not_hide_session_state_or_for_update() {
        for sql in [
            "/* initialize application schema */ ALTER SESSION SET CURRENT_SCHEMA = SYSTEM",
            "ALTER\nSESSION SET CURRENT_SCHEMA = SYSTEM",
            "alter   session set nls_date_format = 'YYYY-MM-DD'",
            "-- switch role\nSET   ROLE APP_ROLE",
            "SET   CONSTRAINT ALL DEFERRED",
        ] {
            assert!(alters_session_state(sql), "{sql}");
        }
        // A literal that merely mentions the command is a value, not a command
        // (it used to cost one reconnect per execution of such a block).
        for sql in [
            "BEGIN :result := 'ALTER SESSION'; END;",
            "BEGIN :r := q'[SET ROLE DBA]'; END;",
            "DECLARE v VARCHAR2(10) := 'SET CONSTRAINT'; BEGIN NULL; END;",
            "BEGIN EXECUTE IMMEDIATE 'BEGIN p(); END'; END;",
            "BEGIN EXECUTE IMMEDIATE 'CREATE TABLE t (id NUMBER)'; END;",
            "BEGIN EXECUTE IMMEDIATE 'ALTER TABLE t ADD (x NUMBER)'; END;",
            "SELECT 'ALTER SESSION SET CURRENT_SCHEMA = SYSTEM' AS s FROM dual",
            "SELECT \"SET ROLE\" FROM t",
            // a column named `role`: not the statement
            "UPDATE users SET role = :role WHERE id = :id",
            "BEGIN UPDATE users SET role = :role WHERE id = :id; END;",
            "BEGIN EXECUTE IMMEDIATE 'UPDATE users SET role = :r WHERE id = :id' USING :r, :id; END;",
        ] {
            assert!(!alters_session_state(sql), "{sql}");
        }
        // Dynamic SQL: known only when it is one literal — then by its words.
        for sql in [
            "BEGIN EXECUTE IMMEDIATE 'ALTER SESSION SET NLS_DATE_FORMAT = ''YYYY'''; END;",
            "BEGIN EXECUTE IMMEDIATE 'BEGIN DBMS_SESSION.SET_ROLE(''DBA''); END;'; END;",
            "BEGIN EXECUTE IMMEDIATE q'[SET ROLE DBA]'; END;",
            "BEGIN EXECUTE IMMEDIATE 'ALTER ' || 'SESSION SET CURRENT_SCHEMA = SYSTEM'; END;",
            "BEGIN EXECUTE IMMEDIATE v_sql; END;",
            "BEGIN EXECUTE IMMEDIATE :sql; END;",
            "BEGIN EXECUTE IMMEDIATE (v_sql); END;",
            "DECLARE c NUMBER; BEGIN c := DBMS_SQL.OPEN_CURSOR; END;",
            "BEGIN DBMS_SESSION.SET_IDENTIFIER('x'); END;",
            "CALL DBMS_SESSION.SET_IDENTIFIER('x')",
            "BEGIN EXECUTE IMMEDIATE 'SET ROLE DBA'; END;",
            "BEGIN EXECUTE IMMEDIATE 'BEGIN EXECUTE IMMEDIATE ''SET ROLE DBA''; END;'; END;",
            "BEGIN EXECUTE IMMEDIATE 'BEGIN EXECUTE IMMEDIATE ''ALTER SESSION SET NLS_LANGUAGE = ''''ENGLISH''''; END;'; END;",
        ] {
            assert!(alters_session_state(sql), "{sql}");
        }
        for sql in [
            "SELECT doc FROM t WHERE id = :id FOR\n UPDATE",
            "SELECT doc FROM t WHERE id = :id FOR /* lock */ UPDATE",
            "SELECT doc FROM t WHERE id = :id FOR   UPDATE OF doc NOWAIT",
        ] {
            assert!(has_for_update(sql), "{sql}");
        }
        assert!(!has_for_update(
            "SELECT doc FROM t WHERE id = :id -- FOR UPDATE"
        ));
        assert!(!has_for_update(
            "SELECT doc FROM t WHERE note = 'FOR' AND x = 'UPDATE'"
        ));
        // A literal or a quoted identifier mentioning FOR UPDATE locks nothing
        // (it used to report isWritable() === true and mark a transaction open).
        for sql in [
            "SELECT doc, CASE WHEN 1 = 1 THEN 'FOR UPDATE' END AS note FROM t WHERE id = :id",
            "SELECT \"FOR UPDATE\" FROM t",
            "SELECT q'[FOR UPDATE]' AS note FROM t",
            "SELECT E'for\\' update' AS note FROM t",
        ] {
            assert!(!has_for_update(sql), "{sql}");
        }
        assert!(has_for_update(
            "SELECT 'FOR UPDATE' AS note FROM t FOR UPDATE"
        ));
    }

    #[test]
    fn escape_string_backslash_quote_is_not_a_bind() {
        // \' inside E'...' used to end the literal, exposing :not_a_bind
        for sql in [
            r"SELECT E'abc\' :not_a_bind' AS s, :real_bind",
            r"SELECT E'a\\' AS s, E'd\'e:1' AS t, :real_bind",
            r"SELECT E'a''b:1' AS s, E'\n:2 \:' AS t, :real_bind",
        ] {
            let p = ParsedSql::parse(DriverKind::Pg, sql);
            let names: Vec<&str> = p.placeholders.iter().map(|ph| ph.name.as_str()).collect();
            assert_eq!(names, vec!["real_bind"], "{sql}");
            let literal = &sql[..sql.find(":real_bind").unwrap()];
            assert!(
                p.converted_sql.starts_with(literal),
                "literal must survive: {}",
                p.converted_sql
            );
        }
        // unterminated: the rest of the text is still inside the literal
        let p = ParsedSql::parse(DriverKind::Pg, r"SELECT E'unterminated \' :x");
        assert!(p.placeholders.is_empty());
    }

    #[test]
    fn unicode_text_keeps_byte_offsets() {
        let sql = "SELECT 'ünicode :x' AS \"поле\", :real FROM т WHERE имя = :name";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        let names: Vec<&str> = p.placeholders.iter().map(|ph| ph.name.as_str()).collect();
        assert_eq!(names, vec!["real", "name"]);
        for ph in &p.placeholders {
            assert_eq!(&sql[ph.start..ph.end], format!(":{}", ph.name));
        }
    }

    #[test]
    fn multiple_statements_all_scanned() {
        let sql = "INSERT INTO t VALUES (:a); INSERT INTO u VALUES (:b); SELECT :a";
        let p = ParsedSql::parse(DriverKind::Pg, sql);
        assert_eq!(p.placeholders.len(), 3);
        assert_eq!(
            p.converted_sql,
            "INSERT INTO t VALUES ($1); INSERT INTO u VALUES ($2); SELECT $1"
        );
    }

    #[test]
    fn oracle_q_quoted_string_hides_binds() {
        let sql = "SELECT q'[it's :not_a_bind]' FROM t WHERE :real_bind = 1";
        let p = ParsedSql::parse(DriverKind::Oci8, sql);
        assert_eq!(p.placeholders.len(), 1);
        assert_eq!(p.placeholders[0].name, "real_bind");
    }
}
