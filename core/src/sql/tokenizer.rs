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
    /// Neither SELECT/WITH nor DML by its first keyword (`CALL`, `EXPLAIN`,
    /// `VALUES`, DDL …): executes, but is not a confirmed row-returning
    /// statement — streaming and LOB reading require that.
    Unknown,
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

/// Immutable parse result (safe to cache in `Arc`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedSql {
    pub original_sql: String,
    pub normalized_sql: String,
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
        let normalized = normalize_sql(driver, sql);
        let mut placeholders = find_placeholders(driver, &normalized);
        if driver == DriverKind::Oci8 {
            // OCI bind names are case-insensitive (`:foo` and `:FOO` are one
            // placeholder on the server) and at most 30 characters long.
            for ph in &mut placeholders {
                ph.name.make_ascii_lowercase();
            }
        }
        assign_pg_indices(&mut placeholders);

        let tokens = lex(driver, &normalized);
        // Oracle DDL takes no binds: the `:NEW.x` / `:OLD.x` of a trigger body
        // are pseudo-records the PL/SQL compiler reads, and anything else with a
        // colon is not a bind either — none is resolved, the server judges the text.
        if driver == DriverKind::Oci8
            && tokens
                .first()
                .and_then(|t| t.keyword())
                .is_some_and(|w| ORACLE_DDL.contains(&w.as_str()))
        {
            placeholders.clear();
        }
        let mut rejection = None;
        if driver == DriverKind::Oci8 {
            if let Some(ph) = placeholders.iter().find(|ph| ph.name.len() > 30) {
                rejection = Some(format!(
                    "Oracle bind name ':{}' is longer than 30 characters",
                    ph.name
                ));
            }
        }
        let is_plsql = detect_is_plsql(driver, &tokens, &mut rejection);
        let kind = if rejection.is_some() {
            QueryKind::Rejected
        } else {
            classify_kind(
                driver,
                &normalized,
                &tokens,
                is_plsql,
                &placeholders,
                &mut rejection,
            )
        };
        let kind = if rejection.is_some() {
            QueryKind::Rejected
        } else {
            kind
        };

        // One analysis over the token stream: transaction control behind the
        // bookkeeping and instance-wide statements are refused, session state a
        // reset cannot undo marks the connection. A PostgreSQL `DO` block is a
        // block too (its body sits inside the wrapper's `BEGIN … END`).
        let is_block = kind == QueryKind::Block
            || (driver == DriverKind::Pg && tokens.first().is_some_and(|t| t.is_kw("DO")));
        let analysis = analyze(driver, &tokens, is_block, 0);
        if rejection.is_none() {
            rejection = analysis.rejection;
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
            let range =
                returning_into_range(driver, &normalized).expect("RETURNING INTO without INTO");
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

        ParsedSql {
            original_sql: sql.to_string(),
            normalized_sql: normalized,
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
            if let Some(adv) = try_skip_non_code(DriverKind::Pg, sql, i) {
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
pub const PARSER_VERSION: u32 = 4;

fn normalize_sql(driver: DriverKind, sql: &str) -> String {
    // CRLF → LF outside strings, comments and quoted identifiers only: a line
    // ending inside a literal is data and reaches the server as written.
    let bytes = sql.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match try_skip_non_code(driver, sql, i) {
            Some(adv) if adv > 0 => {
                out.extend_from_slice(&bytes[i..i + adv]);
                i += adv;
            }
            _ => {
                if bytes[i] == b'\r' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                        i += 1;
                    }
                    out.push(b'\n');
                } else {
                    out.push(bytes[i]);
                }
                i += 1;
            }
        }
    }
    let mut s = String::from_utf8(out).expect("input is valid UTF-8");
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

fn find_placeholders(driver: DriverKind, sql: &str) -> Vec<Placeholder> {
    let mut out = Vec::new();
    let mut i = 0;
    let bytes = sql.as_bytes();
    while i < bytes.len() {
        if let Some(adv) = try_skip_non_code(driver, sql, i) {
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
            // touches a bracket or a bound. The one `[` that opens a constructor,
            // not a subscript, is `ARRAY[`: there `ARRAY[:a, :b]` and
            // `ANY(ARRAY[:id])` are binds.
            let prev = if i > 0 { bytes[i - 1] } else { b' ' };
            let array_ctor =
                prev == b'[' && word_ending_at(sql, i - 1).eq_ignore_ascii_case("ARRAY");
            let in_slice = (prev == b'[' && !array_ctor) || prev == b']' || is_ident_continue(prev);
            let start = i;
            i += 1;
            let name_start = i;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }
            // `$3` is the numeric form; `:3` is a slice bound.
            let numeric = bytes.get(name_start).is_some_and(|c| c.is_ascii_digit());
            if i > name_start && !numeric && !in_slice {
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

/// The identifier-like word ending right before `end` (`ARRAY` in `ARRAY[:a]`).
fn word_ending_at(sql: &str, end: usize) -> &str {
    let b = sql.as_bytes();
    let mut start = end;
    while start > 0 && is_ident_continue(b[start - 1]) {
        start -= 1;
    }
    &sql[start..end]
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

fn detect_is_plsql(driver: DriverKind, tokens: &[Token], rejection: &mut Option<String>) -> bool {
    let Some(first) = tokens.first() else {
        return false;
    };
    match first.keyword().as_deref() {
        Some("DECLARE") => !(driver == DriverKind::Pg && is_pg_cursor_declaration(tokens)),
        Some("BEGIN") => {
            let second = tokens.get(1);
            // PostgreSQL `BEGIN [WORK|TRANSACTION] [ISOLATION LEVEL …] [READ WRITE|ONLY]
            // [NOT] DEFERRABLE`; a PL/SQL block never starts with one of these words.
            if second.is_some_and(|t| {
                t.keyword().is_some_and(|w| {
                    matches!(
                        w.as_str(),
                        "TRANSACTION" | "WORK" | "ISOLATION" | "READ" | "DEFERRABLE" | "NOT"
                    )
                })
            }) {
                *rejection = Some(
                    "use RsDataBaseConnect::beginTransaction() instead of BEGIN TRANSACTION/WORK"
                        .into(),
                );
                false
            } else if second.is_none_or(|t| t.is_symbol(";")) {
                // PostgreSQL: the transaction statement, with nothing after it.
                *rejection = Some("use beginTransaction() instead of standalone BEGIN;".into());
                false
            } else {
                true
            }
        }
        // The extension owns the transaction: its bookkeeping (level, savepoints,
        // what a later commit()/rollBack() means) must not diverge from the server.
        Some(kw @ ("COMMIT" | "ROLLBACK" | "SAVEPOINT" | "RELEASE" | "END" | "ABORT")) => {
            *rejection = Some(format!(
                "standalone {kw} is not allowed; use beginTransaction(), commit(), rollBack(), savePoint(), rollBackTo(), releaseSavePoint()"
            ));
            false
        }
        Some("START") => {
            if tokens.get(1).is_some_and(|t| t.is_kw("TRANSACTION")) {
                *rejection = Some("use beginTransaction() instead of START TRANSACTION".into());
            }
            false
        }
        // PostgreSQL `COPY … FROM STDIN` / `TO STDOUT` speaks the COPY sub-protocol
        // the driver does not: the server's CopyIn/OutResponse desynchronises it
        // ("unexpected message from server", the connection is dead afterwards).
        // Refused before anything reaches the server; a file or program on the
        // server side (`COPY … FROM '/path'`) goes through the normal path.
        Some("COPY")
            if driver == DriverKind::Pg
                && tokens.iter().any(|t| t.is_kw("STDIN") || t.is_kw("STDOUT")) =>
        {
            *rejection = Some(
                "COPY ... FROM STDIN / TO STDOUT is not supported (the COPY wire protocol); use INSERT binds, or COPY ... FROM/TO a server-side file".into(),
            );
            false
        }
        // PostgreSQL two-phase commit: ends the transaction like COMMIT does.
        Some("PREPARE") if tokens.get(1).is_some_and(|t| t.is_kw("TRANSACTION")) => {
            *rejection = Some(
                "PREPARE TRANSACTION ends the transaction behind the extension's bookkeeping; use commit()".into(),
            );
            false
        }
        _ => false,
    }
}

/// PostgreSQL SQL cursor declaration `DECLARE name [BINARY] [INSENSITIVE] [[NO] SCROLL]
/// CURSOR …` against a PL/pgSQL variable list that starts with the same word
/// (`DECLARE name type [:= …]`, which may itself declare a cursor variable).
/// The statement is SQL when no `; BEGIN` follows: a block always has its BEGIN.
fn is_pg_cursor_declaration(tokens: &[Token]) -> bool {
    if tokens
        .windows(2)
        .any(|w| w[0].is_symbol(";") && w[1].is_kw("BEGIN"))
    {
        return false;
    }
    let Some(name) = tokens.get(1) else {
        return false;
    };
    if !matches!(name.kind, TokenKind::Word(_) | TokenKind::QuotedIdent(_)) {
        return false;
    }
    let mut j = 2;
    while tokens.get(j).is_some_and(|t| {
        matches!(
            t.keyword().as_deref(),
            Some("BINARY" | "INSENSITIVE" | "SCROLL" | "NO")
        )
    }) {
        j += 1;
    }
    tokens.get(j).is_some_and(|t| t.is_kw("CURSOR"))
}

fn classify_kind(
    driver: DriverKind,
    sql: &str,
    tokens: &[Token],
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
    let Some(kw) = tokens.iter().find_map(|t| t.keyword()) else {
        return QueryKind::Rejected;
    };
    match kw.as_str() {
        "SELECT" | "WITH" => QueryKind::Select,
        "INSERT" | "UPDATE" | "DELETE" | "MERGE" => {
            if has_returning_into(driver, sql) {
                QueryKind::ReturningInto
            } else {
                QueryKind::Dml
            }
        }
        _ => {
            if !placeholders.is_empty() {
                QueryKind::Dml
            } else {
                QueryKind::Unknown
            }
        }
    }
}

/// A lexical token with its byte span in the SQL text.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum TokenKind {
    /// Unquoted identifier or keyword, as written.
    Word(String),
    /// `"…"` identifier with `""` decoded.
    QuotedIdent(String),
    /// String literal of the dialect with its content: `'…'` (`''` decoded),
    /// PostgreSQL `E'…'` and `$tag$…$tag$`, Oracle `q'…'` / `nq'…'`.
    String(String),
    /// `:name`.
    Bind(String),
    /// Punctuation, one character per token, except `:=` `::` `||` `=>`.
    Symbol(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Token {
    pub kind: TokenKind,
    pub start: usize,
    pub end: usize,
}

impl Token {
    /// The keyword or word this token is, upper-cased; quoted identifiers,
    /// strings, binds and symbols are never words.
    fn keyword(&self) -> Option<String> {
        match &self.kind {
            TokenKind::Word(w) => Some(w.to_ascii_uppercase()),
            _ => None,
        }
    }

    fn is_kw(&self, kw: &str) -> bool {
        self.keyword().is_some_and(|w| w == kw)
    }

    fn is_symbol(&self, s: &str) -> bool {
        matches!(&self.kind, TokenKind::Symbol(x) if x == s)
    }

    /// Whether this token names the identifier `name`. An unquoted word compares
    /// ASCII-case-insensitively; a quoted identifier is that name only when the
    /// server folds unquoted names to the quoted spelling — Oracle folds to
    /// upper case, so `"DBMS_TRANSACTION"` is the package and
    /// `"dbms_transaction"` is not.
    fn names(&self, driver: DriverKind, name: &str) -> bool {
        match &self.kind {
            TokenKind::Word(w) => w.eq_ignore_ascii_case(name),
            TokenKind::QuotedIdent(q) => match driver {
                DriverKind::Oci8 => q == name,
                DriverKind::Pg => q.eq_ignore_ascii_case(name),
            },
            _ => false,
        }
    }
}

/// Tokenize `sql` by the dialect's rules: comments and whitespace disappear,
/// literals keep their content. An unterminated comment, string or identifier
/// runs to the end of the text — the server rejects the statement anyway; what
/// matters is that nothing inside it is taken for code. PostgreSQL nests
/// `/* */`, Oracle does not: there the comment ends at the first `*/`.
fn lex(driver: DriverKind, sql: &str) -> Vec<Token> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        let c = b[i];
        let word_start = i == 0 || !is_ident_continue(b[i - 1]);
        if c.is_ascii_whitespace() {
            i += 1;
        } else if let Some(adv) = try_skip_comment(driver, sql, i) {
            i += adv;
        } else if c == b'"' {
            let (end, text) = delimited(sql, i, b'"');
            out.push(Token {
                kind: TokenKind::QuotedIdent(text),
                start,
                end,
            });
            i = end;
        } else if c == b'\'' {
            let (end, text) = delimited(sql, i, b'\'');
            out.push(Token {
                kind: TokenKind::String(text),
                start,
                end,
            });
            i = end;
        } else if driver == DriverKind::Pg
            && word_start
            && (c == b'e' || c == b'E')
            && b.get(i + 1) == Some(&b'\'')
        {
            let (adv, closed) = skip_escape_string_literal(sql, i);
            let end = i + adv;
            // Unterminated: the rest of the text is the literal (no quote to cut off).
            let content = if closed {
                &sql[i + 2..end - 1]
            } else {
                &sql[i + 2..]
            };
            out.push(Token {
                kind: TokenKind::String(content.to_string()),
                start,
                end,
            });
            i = end;
        } else if driver == DriverKind::Pg
            && c == b'$'
            && word_start
            && dollar_quoted_end(sql, i).is_some()
        {
            let (end, tag_len) = dollar_quoted_end(sql, i).expect("checked above");
            out.push(Token {
                kind: TokenKind::String(sql[i + tag_len..end - tag_len].to_string()),
                start,
                end,
            });
            i = end;
        } else if driver == DriverKind::Oci8
            && word_start
            && (c == b'n' || c == b'N')
            && b.get(i + 1) == Some(&b'\'')
        {
            // National-character literal `N'…'`: a string, not the word `N` plus one.
            let (end, text) = delimited(sql, i + 1, b'\'');
            out.push(Token {
                kind: TokenKind::String(text),
                start,
                end,
            });
            i = end;
        } else if driver == DriverKind::Oci8 && word_start && lex_q_quote(sql, i).is_some() {
            let (end, text) = lex_q_quote(sql, i).expect("checked by the caller");
            out.push(Token {
                kind: TokenKind::String(text),
                start,
                end,
            });
            i = end;
        } else if c == b':' {
            match b.get(i + 1) {
                Some(b':') => {
                    out.push(Token {
                        kind: TokenKind::Symbol("::".into()),
                        start,
                        end: i + 2,
                    });
                    i += 2;
                }
                Some(b'=') => {
                    out.push(Token {
                        kind: TokenKind::Symbol(":=".into()),
                        start,
                        end: i + 2,
                    });
                    i += 2;
                }
                _ => {
                    let mut j = i + 1;
                    while j < b.len() && is_ident_continue(b[j]) {
                        j += 1;
                    }
                    if j > i + 1 {
                        out.push(Token {
                            kind: TokenKind::Bind(sql[i + 1..j].to_string()),
                            start,
                            end: j,
                        });
                        i = j;
                    } else {
                        out.push(Token {
                            kind: TokenKind::Symbol(":".into()),
                            start,
                            end: i + 1,
                        });
                        i += 1;
                    }
                }
            }
        } else if is_ident_start(c) || c >= 0x80 || c.is_ascii_digit() {
            let mut j = i + 1;
            while j < b.len() && (is_ident_continue(b[j]) || b[j] >= 0x80) {
                j += 1;
            }
            out.push(Token {
                kind: TokenKind::Word(sql[i..j].to_string()),
                start,
                end: j,
            });
            i = j;
        } else {
            let two = match (c, b.get(i + 1)) {
                (b'|', Some(b'|')) => Some("||"),
                (b'=', Some(b'>')) => Some("=>"),
                _ => None,
            };
            let sym: String = match two {
                Some(op) => op.to_string(),
                None => sql[i..i + 1].to_string(),
            };
            let len = sym.len();
            out.push(Token {
                kind: TokenKind::Symbol(sym),
                start,
                end: i + len,
            });
            i += len;
        }
    }
    out
}

/// `"…"` / `'…'` at `i`: the end of the token and its content with doubled
/// delimiters decoded. Unterminated: to the end of the text.
fn delimited(sql: &str, i: usize, q: u8) -> (usize, String) {
    let b = sql.as_bytes();
    let mut text = Vec::new();
    let mut j = i + 1;
    while j < b.len() {
        if b[j] == q {
            if b.get(j + 1) == Some(&q) {
                text.push(q);
                j += 2;
                continue;
            }
            return (j + 1, String::from_utf8_lossy(&text).into_owned());
        }
        text.push(b[j]);
        j += 1;
    }
    (b.len(), String::from_utf8_lossy(&text).into_owned())
}

/// `$tag$…$tag$` at `i`: the end of the literal and the tag length. The tag is
/// empty or identifier-like, so `$1 + $1` is two parameters, not a string.
fn dollar_quoted_end(sql: &str, i: usize) -> Option<(usize, usize)> {
    let tag_end = sql[i + 1..].find('$')?;
    let tag = &sql[i..=i + 1 + tag_end];
    let name = &tag[1..tag.len() - 1];
    if !valid_dollar_tag(name) {
        return None;
    }
    let close = sql[i + tag.len()..]
        .find(tag)
        .map(|rel| i + tag.len() + rel + tag.len())?;
    Some((close, tag.len()))
}

/// A dollar-quote tag: empty, or an identifier by PostgreSQL's rules — a
/// letter or `_` first, then letters, digits, `_`; any non-ASCII byte counts
/// (`$тег$…$тег$`).
fn valid_dollar_tag(name: &str) -> bool {
    let b = name.as_bytes();
    b.is_empty()
        || ((is_ident_start(b[0]) || b[0] >= 0x80)
            && b.iter().all(|&c| is_ident_continue(c) || c >= 0x80))
}

/// Oracle alternative quoting at a word start (`q'[…]'`, `Q'…'`, `nq'…'`,
/// `NQ'…'`): the end of the literal and its content.
fn lex_q_quote(sql: &str, i: usize) -> Option<(usize, String)> {
    let b = sql.as_bytes();
    let (q_at, _) = match (b.get(i), b.get(i + 1), b.get(i + 2)) {
        (Some(b'q') | Some(b'Q'), Some(b'\''), _) => (i, 0usize),
        (Some(b'n') | Some(b'N'), Some(b'q') | Some(b'Q'), Some(b'\'')) => (i + 1, 1),
        _ => return None,
    };
    let adv = skip_oracle_q_quote(sql, q_at)?;
    let delim_len = sql[q_at + 2..].chars().next()?.len_utf8();
    let paired = matches!(b[q_at + 2], b'[' | b'{' | b'(' | b'<');
    let start = q_at + 2 + delim_len;
    let end = q_at + adv - 1 - if paired { 1 } else { delim_len };
    Some((q_at + adv, sql[start..end].to_string()))
}

/// What a statement does to the connection beyond its rows.
#[derive(Debug, Default)]
pub struct Analysis {
    /// Transaction control behind the bookkeeping, instance-wide statements:
    /// refused at `prepare()`.
    pub rejection: Option<String>,
    /// Session state a reset cannot undo: the connection is closed at release.
    pub dirty: bool,
    /// Oracle: the statement commits, or might commit, outside the
    /// bookkeeping — DDL (implicit COMMIT before and after) or dynamic SQL
    /// whose text cannot be read. The driver refuses it while a transaction is
    /// open (`OracleConnection::prepare_execute_specs`).
    pub commits: bool,
}

const DBMS_MONITOR_MSG: &str = "DBMS_MONITOR is not allowed through the extension: its trace and statistics settings are instance-wide and are not undone by closing the connection";
const ALTER_SYSTEM_MSG: &str = "ALTER SYSTEM is not allowed through the extension: it changes instance-wide settings that are not undone by closing the connection";
const BLOCK_SAVEPOINT_MSG: &str = "savepoint management inside an anonymous block is not allowed: ROLLBACK TO / SAVEPOINT / RELEASE there remove or move savepoints the extension's bookkeeping still counts on (use savePoint(), rollBackTo(), releaseSavePoint(), nested beginTransaction())";
const DBMS_LOCK_ALLOCATE_MSG: &str =
    "DBMS_LOCK.ALLOCATE_UNIQUE is not allowed through the extension: it commits the transaction";
const SCS_PINNED_MSG: &str = "standard_conforming_strings is pinned to on: the extension parses string literals by that rule (SET and set_config() are refused)";

/// Oracle commits before and after every DDL statement: inside a transaction
/// one of these ends the transaction behind the bookkeeping.
const ORACLE_DDL: [&str; 13] = [
    "CREATE",
    "ALTER",
    "DROP",
    "TRUNCATE",
    "RENAME",
    "COMMENT",
    "GRANT",
    "REVOKE",
    "ANALYZE",
    "AUDIT",
    "NOAUDIT",
    "PURGE",
    "FLASHBACK",
];

/// Dynamic SQL inside dynamic SQL that we still read: bounded, so a crafted
/// literal cannot recurse forever.
const MAX_DYNAMIC_DEPTH: usize = 3;

/// Walk the tokens once. `block`: the statement is a PL/SQL or PL/pgSQL block,
/// where `COMMIT`/`ROLLBACK`/`SAVEPOINT`/`RELEASE` at a statement start are
/// transaction control. `depth`: nesting level of dynamic SQL literals.
///
/// Identifiers are judged by the dialect's rules (`Token::names`), keywords
/// only as unquoted words; so `"DBMS_TRANSACTION".COMMIT` is the package,
/// `rec.commit` and `:commit` are not statements, and `/* a /* b */ COMMIT; -- */`
/// is a COMMIT on Oracle (no nested comments) and a comment on PostgreSQL.
fn analyze(driver: DriverKind, tokens: &[Token], block: bool, depth: usize) -> Analysis {
    let mut a = Analysis::default();
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        let next = tokens.get(i + 1);
        match &t.kind {
            TokenKind::Word(_) | TokenKind::QuotedIdent(_) => {
                if driver == DriverKind::Oci8 && t.names(driver, "DBMS_MONITOR") {
                    a.rejection = Some(DBMS_MONITOR_MSG.into());
                    return a;
                }
                if driver == DriverKind::Oci8 && t.names(driver, "DBMS_SQL") {
                    // Cursor handles travel through package variables: the
                    // statement PARSE'd / EXECUTE'd is never readable here.
                    a.dirty = true;
                    a.commits = true;
                }
                if driver == DriverKind::Oci8
                    && i == 0
                    && t.keyword()
                        .is_some_and(|w| ORACLE_DDL.contains(&w.as_str()))
                {
                    a.commits = true;
                }
                // `DO $tag$ … $tag$`: the body is a string to SQL and a block to
                // PL/pgSQL — judged like dynamic SQL (the server refuses COMMIT
                // in it, but not SAVEPOINT / ROLLBACK TO).
                if driver == DriverKind::Pg && i == 0 && t.is_kw("DO") {
                    match judge_literal(driver, tokens, i + 1, depth) {
                        Err(msg) => {
                            a.rejection = Some(format!("DO block: {msg}"));
                            return a;
                        }
                        Ok((dirty, commits, after)) => {
                            a.dirty |= dirty;
                            a.commits |= commits;
                            i = after;
                            continue;
                        }
                    }
                }
                let setting = match next {
                    Some(n) if n.is_kw("SESSION") || n.is_kw("LOCAL") => tokens.get(i + 2),
                    _ => next,
                };
                if driver == DriverKind::Pg
                    && at_statement_start(tokens, i)
                    && t.is_kw("SET")
                    && setting.is_some_and(|n| n.names(driver, "standard_conforming_strings"))
                {
                    a.rejection = Some(SCS_PINNED_MSG.into());
                    return a;
                }
                if t.is_kw("ALTER") {
                    if next.is_some_and(|n| n.is_kw("SESSION")) {
                        a.dirty = true;
                    }
                    if next.is_some_and(|n| n.is_kw("SYSTEM")) && at_statement_start(tokens, i) {
                        a.rejection = Some(ALTER_SYSTEM_MSG.into());
                        return a;
                    }
                }
                // `SET CONSTRAINTS` lasts for the transaction only. `SET ROLE` is
                // undone by the PostgreSQL reset (`SET SESSION AUTHORIZATION DEFAULT`);
                // Oracle roles survive RESET_PACKAGE, so there the connection is closed.
                if t.is_kw("SET")
                    && at_statement_start(tokens, i)
                    && next.is_some_and(|n| n.is_kw("ROLE") && driver == DriverKind::Oci8)
                {
                    a.dirty = true;
                }
                // A named prepared statement outlives every reset that keeps the
                // client library's own statements (no DEALLOCATE ALL): the next
                // `PREPARE x` of the same name would fail, so the session is not reused.
                if driver == DriverKind::Pg
                    && at_statement_start(tokens, i)
                    && (t.is_kw("PREPARE") || t.is_kw("EXECUTE"))
                    && next.is_some_and(|n| {
                        matches!(n.kind, TokenKind::Word(_) | TokenKind::QuotedIdent(_))
                    })
                    && !tokens.get(i + 2).is_some_and(|n| n.is_kw("IMMEDIATE"))
                {
                    a.dirty = true;
                }
                // `pg_advisory_unlock_all()` is part of every reset, so advisory
                // locks keep the connection in the pool; `DISCARD`/`DEALLOCATE`
                // drop the client library's own prepared statements.
                if driver == DriverKind::Pg
                    && at_statement_start(tokens, i)
                    && (t.is_kw("DISCARD") || t.is_kw("DEALLOCATE"))
                {
                    a.dirty = true;
                }
                // `EXECUTE IMMEDIATE (…)` / PL/pgSQL `EXECUTE (…)`: the parenthesized text.
                let dynamic = if t.is_kw("EXECUTE") {
                    if driver == DriverKind::Oci8 {
                        next.filter(|n| n.is_kw("IMMEDIATE")).map(|_| i + 2)
                    } else if block {
                        Some(i + 1)
                    } else {
                        None
                    }
                } else {
                    None
                }
                .map(|k| {
                    if tokens.get(k).is_some_and(|p| p.is_symbol("(")) {
                        k + 1
                    } else {
                        k
                    }
                });
                if let Some(k) = dynamic {
                    match judge_literal(driver, tokens, k, depth) {
                        Err(msg) => {
                            a.rejection = Some(format!(
                                "EXECUTE IMMEDIATE: {msg} (dynamic SQL is judged by its one literal)"
                            ));
                            return a;
                        }
                        Ok((dirty, commits, after)) => {
                            a.dirty |= dirty;
                            a.commits |= commits;
                            i = after;
                            continue;
                        }
                    }
                }
                if block && at_statement_start(tokens, i) {
                    if let Some(msg) = transaction_control_at_start(tokens, i) {
                        a.rejection = Some(msg);
                        return a;
                    }
                }
            }
            TokenKind::Symbol(s) if s == "." && i > 0 => {
                let left = &tokens[i - 1];
                let Some(right) = next else {
                    i += 1;
                    continue;
                };
                // `DBMS_TRANSACTION.COMMIT` and the other procedures are COMMIT/
                // ROLLBACK/SAVEPOINT by package (Oracle documents COMMIT as the
                // equivalent of the SQL statement) — anywhere; only the two
                // read-only functions are left through.
                // `DBMS_STANDARD` is the package behind COMMIT / ROLLBACK /
                // SAVEPOINT (`COMMIT`, `COMMIT_CM`, `ROLLBACK_NR`, `ROLLBACK_SV`,
                // `SAVEPOINT`, and `INITIATE_AUTO_TRANSACTION`): everything but
                // `RAISE_APPLICATION_ERROR` is refused like `DBMS_TRANSACTION`.
                if left.names(driver, "DBMS_TRANSACTION")
                    && !right.names(driver, "LOCAL_TRANSACTION_ID")
                    && !right.names(driver, "TRANSACTION_ID")
                    || left.names(driver, "DBMS_STANDARD")
                        && !right.names(driver, "RAISE_APPLICATION_ERROR")
                {
                    let member = match &right.kind {
                        TokenKind::Word(w) => w.to_ascii_uppercase(),
                        TokenKind::QuotedIdent(q) => format!("\"{q}\""),
                        _ => String::new(),
                    };
                    let package = if left.names(driver, "DBMS_TRANSACTION") {
                        "DBMS_TRANSACTION"
                    } else {
                        "DBMS_STANDARD"
                    };
                    a.rejection = Some(format!(
                        "{package}.{member} inside an anonymous block is not allowed: it ends or splits the transaction the extension owns"
                    ));
                    return a;
                }
                if left.names(driver, "DBMS_SESSION") {
                    // SESSION_TRACE_ENABLE: SQL trace (optionally with bind values)
                    // stays on until SESSION_TRACE_DISABLE — the connection is
                    // closed instead of reused, like after `DBMS_SESSION.SET_*`.
                    if right
                        .keyword()
                        .is_some_and(|w| w.starts_with("SET_") || w == "SESSION_TRACE_ENABLE")
                    {
                        a.dirty = true;
                    }
                }
                // `DBMS_LOCK.REQUEST` holds a lock past the transaction (the
                // connection is closed at release); `ALLOCATE_UNIQUE` commits.
                if left.names(driver, "DBMS_LOCK") {
                    if right.names(driver, "ALLOCATE_UNIQUE") {
                        a.rejection = Some(DBMS_LOCK_ALLOCATE_MSG.into());
                        return a;
                    }
                    a.dirty = true;
                }
                // `DBMS_SESSION` / `DBMS_UTILITY` `.EXECUTE_DDL_STATEMENT('<literal>')`
                // is EXECUTE IMMEDIATE by package.
                if (left.names(driver, "DBMS_SESSION") || left.names(driver, "DBMS_UTILITY"))
                    && right.names(driver, "EXECUTE_DDL_STATEMENT")
                {
                    let k = if tokens.get(i + 2).is_some_and(|p| p.is_symbol("(")) {
                        i + 3
                    } else {
                        i + 2
                    };
                    match judge_literal(driver, tokens, k, depth) {
                        Err(msg) => {
                            a.rejection = Some(format!(
                                "EXECUTE_DDL_STATEMENT: {msg} (dynamic SQL is judged by its one literal)"
                            ));
                            return a;
                        }
                        Ok((dirty, commits, _)) => {
                            a.dirty |= dirty;
                            a.commits |= commits;
                        }
                    }
                }
            }
            // `set_config('standard_conforming_strings', …)`: the one other way
            // to flip the pinned setting.
            // (the literal compared in a SELECT is not an argument of `set_config(`)
            TokenKind::String(s)
                if driver == DriverKind::Pg
                    && s.eq_ignore_ascii_case("standard_conforming_strings")
                    && i >= 2
                    && tokens[i - 1].is_symbol("(")
                    && tokens[i - 2].names(driver, "set_config") =>
            {
                a.rejection = Some(SCS_PINNED_MSG.into());
                return a;
            }
            _ => {}
        }
        i += 1;
    }
    a
}

/// Whether `sql` is an anonymous PL/SQL or PL/pgSQL block (`detect_is_plsql`
/// for a driver that only holds the text).
pub fn is_anonymous_block(driver: DriverKind, sql: &str) -> bool {
    detect_is_plsql(driver, &lex(driver, sql), &mut None)
}

/// Whether the last token of `sql` is the statement terminator `;` (a trailing
/// comment does not count).
pub fn is_terminated(driver: DriverKind, sql: &str) -> bool {
    lex(driver, sql).last().is_some_and(|t| t.is_symbol(";"))
}

/// What `sql` does to the connection beyond its rows: session state a reset
/// cannot undo (`dirty`: the connection is closed at release), and whether it
/// commits behind the bookkeeping (`commits`: refused by the Oracle driver
/// inside a transaction).
pub fn statement_effects(driver: DriverKind, sql: &str) -> Analysis {
    analyze(driver, &lex(driver, sql), false, 0)
}

/// Whether the SELECT locks its rows (`FOR UPDATE [OF …] [NOWAIT | WAIT n | SKIP
/// LOCKED]`) — on Oracle only then are the row's LOBs writable (ORA-22920) and
/// a transaction is open. `'FOR UPDATE'` in a literal and `"FOR UPDATE"` as an
/// identifier are not the clause.
pub fn has_for_update(driver: DriverKind, sql: &str) -> bool {
    let tokens = lex(driver, sql);
    tokens
        .windows(2)
        .any(|w| w[0].is_kw("FOR") && w[1].is_kw("UPDATE"))
}

/// A statement-start keyword in a block that the extension must not see
/// executed behind its bookkeeping.
fn transaction_control_at_start(tokens: &[Token], i: usize) -> Option<String> {
    let t = &tokens[i];
    if t.is_kw("COMMIT") {
        return Some("COMMIT inside an anonymous block is not allowed".into());
    }
    // `ROLLBACK [WORK] TO [SAVEPOINT] x`: the optional `WORK` is transparent.
    let after = tokens
        .get(i + 1)
        .filter(|n| n.is_kw("WORK"))
        .and_then(|_| tokens.get(i + 2));
    if t.is_kw("ROLLBACK") && !after.or(tokens.get(i + 1)).is_some_and(|n| n.is_kw("TO")) {
        return Some("ROLLBACK inside an anonymous block is not allowed".into());
    }
    if t.is_kw("ROLLBACK") || t.is_kw("SAVEPOINT") || t.is_kw("RELEASE") {
        // `ROLLBACK TO [SAVEPOINT] x`, `SAVEPOINT x`, `RELEASE [SAVEPOINT] x`:
        // whether `x` is the user's or ours, the server's savepoint stack after
        // it no longer matches `TransactionState` (a `ROLLBACK TO` past a
        // nested level drops that level's savepoint on the server only).
        return Some(BLOCK_SAVEPOINT_MSG.into());
    }
    None
}

/// `<literal> (|| <literal>)*` at `k`, judged as SQL: `Err(reason)` refuses it,
/// `Ok((dirty, commits, index after the chain))` marks the connection. Anything
/// but a chain of literals (a variable, a bind, `'x' || v`) is unreadable: dirty
/// and committing — the documented limit, the connection is not reused and a
/// transaction is not kept open across it.
fn judge_literal(
    driver: DriverKind,
    tokens: &[Token],
    k: usize,
    depth: usize,
) -> Result<(bool, bool, usize), String> {
    let mut text = String::new();
    let mut j = k;
    loop {
        match tokens.get(j) {
            Some(Token {
                kind: TokenKind::String(s),
                ..
            }) => text.push_str(s),
            _ => return Ok((true, true, j)),
        }
        j += 1;
        match tokens.get(j) {
            Some(t) if t.is_symbol("||") => j += 1,
            _ => {
                if depth >= MAX_DYNAMIC_DEPTH {
                    return Ok((true, true, j));
                }
                let inner = analyze(driver, &lex(driver, &text), true, depth + 1);
                return match inner.rejection {
                    Some(msg) => Err(msg),
                    None => Ok((inner.dirty, inner.commits, j)),
                };
            }
        }
    }
}

/// `i` starts a statement: nothing, `;`, a block opener or a label `>>` precedes.
/// The user block is wrapped in `BEGIN … END`, so the first word counts too.
fn at_statement_start(tokens: &[Token], i: usize) -> bool {
    i == 0
        || tokens[i - 1].is_symbol(";")
        || (tokens[i - 1].is_symbol(">")
            && i >= 2
            && tokens[i - 2].is_symbol(">")
            && i >= 3
            && matches!(tokens[i - 3].kind, TokenKind::Word(_)))
        || tokens[i - 1]
            .keyword()
            .is_some_and(|w| matches!(w.as_str(), "BEGIN" | "THEN" | "ELSE" | "LOOP"))
}

fn has_returning_into(driver: DriverKind, sql: &str) -> bool {
    let upper = sql.to_ascii_uppercase();
    if !upper.contains("RETURNING") {
        return false;
    }
    find_returning_into_start(driver, sql).is_some()
}

/// The `INTO :a, :b` clause of a `RETURNING … INTO` statement: byte range of
/// the whole clause (`INTO` up to the last target, comments included).
fn returning_into_range(driver: DriverKind, sql: &str) -> Option<std::ops::Range<usize>> {
    let into_pos = find_returning_into_start(driver, sql)?;
    let mut end = into_pos + 4;
    loop {
        end = skip_blank(DriverKind::Pg, sql, end);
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
fn skip_blank(driver: DriverKind, sql: &str, mut i: usize) -> usize {
    loop {
        i = skip_space(sql, i);
        match try_skip_comment(driver, sql, i) {
            Some(0) | None => return i,
            Some(adv) => i += adv,
        }
    }
}

fn extract_returning_into_names(sql: &str) -> Vec<String> {
    let mut names = Vec::new();
    let Some(mut i) = find_returning_into_start(DriverKind::Pg, sql) else {
        return names;
    };
    i += 4; // INTO
    loop {
        i = skip_blank(DriverKind::Pg, sql, i);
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

fn find_returning_into_start(driver: DriverKind, sql: &str) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if let Some(adv) = try_skip_non_code(driver, sql, i) {
            i += adv;
            continue;
        }
        if is_word_at(sql, i, "RETURNING") {
            let mut j = i + 9;
            j = skip_space(sql, j);
            // Skip returning column list until INTO at paren depth 0
            let mut depth: i32 = 0;
            while j < bytes.len() {
                if let Some(adv) = try_skip_non_code(driver, sql, j) {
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
    let Some(range) = returning_into_range(DriverKind::Pg, sql) else {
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
fn try_skip_non_code(driver: DriverKind, sql: &str, i: usize) -> Option<usize> {
    let bytes = sql.as_bytes();
    if i >= bytes.len() {
        return Some(0);
    }
    if let Some(adv) = try_skip_comment(driver, sql, i) {
        return Some(adv);
    }
    // One dialect per driver, like `lex`: dollar quoting and `E'…'` are
    // PostgreSQL's, `q'…'` / `N'…'` are Oracle's — the two scanners must not
    // see a string where the other one does.
    // Dollar quoting $tag$...$tag$ — the tag is empty or an identifier
    // (`$$`, `$fn$`); `$1 + $1` is two parameters, not a `$1 + $`-quoted string.
    if driver == DriverKind::Pg && bytes[i] == b'$' && (i == 0 || !is_ident_continue(bytes[i - 1]))
    {
        if let Some(tag_end) = sql[i + 1..].find('$') {
            let tag = &sql[i..=i + 1 + tag_end];
            if valid_dollar_tag(&tag[1..tag.len() - 1]) {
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
    if driver == DriverKind::Oci8
        && word_start
        && (bytes[i] == b'q' || bytes[i] == b'Q')
        && i + 2 < bytes.len()
        && bytes[i + 1] == b'\''
    {
        if let Some(adv) = skip_oracle_q_quote(sql, i) {
            return Some(adv);
        }
    }
    // Oracle `N'…'`: a national-character literal, the prefix glued to the quote.
    if driver == DriverKind::Oci8
        && word_start
        && (bytes[i] == b'n' || bytes[i] == b'N')
        && bytes.get(i + 1) == Some(&b'\'')
    {
        return skip_string_literal(sql, i + 1).map(|adv| adv + 1);
    }
    // Oracle `nq'…'` (national-character q-quote): the prefix is `n` + `q'…'`.
    if driver == DriverKind::Oci8
        && word_start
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
    if driver == DriverKind::Pg
        && word_start
        && (bytes[i] == b'e' || bytes[i] == b'E')
        && i + 1 < bytes.len()
        && bytes[i + 1] == b'\''
    {
        return Some(skip_escape_string_literal(sql, i).0);
    }
    None
}

/// A `--` line comment or a `/* */` block comment — nesting on PostgreSQL only:
/// Oracle ends it at the first `*/`, so `/* a /* b */ COMMIT; -- */` is a COMMIT there.
fn try_skip_comment(driver: DriverKind, sql: &str, i: usize) -> Option<usize> {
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
            if driver == DriverKind::Pg && bytes[j] == b'/' && bytes[j + 1] == b'*' {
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
/// `E'…'` at `i`: the advance and whether the closing quote was found (an
/// unterminated literal runs to the end of the text).
fn skip_escape_string_literal(sql: &str, i: usize) -> (usize, bool) {
    let bytes = sql.as_bytes();
    let mut j = i + 2;
    while j < bytes.len() {
        match bytes[j] {
            b'\\' => j += 2,
            b'\'' if j + 1 < bytes.len() && bytes[j + 1] == b'\'' => j += 2,
            b'\'' => return (j + 1 - i, true),
            _ => j += 1,
        }
    }
    (bytes.len() - i, false)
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
    let j = skip_blank(DriverKind::Pg, sql, after_kw);
    j < sql.len() && sql.as_bytes()[j] == b';'
}

fn skip_after_bare_return(sql: &str, after_kw: usize) -> usize {
    let mut j = skip_blank(DriverKind::Pg, sql, after_kw);
    if j < sql.len() && sql.as_bytes()[j] == b';' {
        j += 1;
    }
    j
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The refusal a block gets, as `parse()` reports it.
    fn find_commit_rollback_in_block(driver: DriverKind, sql: &str) -> Option<String> {
        analyze(driver, &lex(driver, sql), true, 0).rejection
    }

    fn alters_session_state(driver: DriverKind, sql: &str) -> bool {
        statement_effects(driver, sql).dirty
    }

    /// Whether the Oracle driver refuses the statement while a transaction is open.
    fn commits(driver: DriverKind, sql: &str) -> bool {
        statement_effects(driver, sql).commits
    }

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
            assert!(has_for_update(DriverKind::Oci8, sql), "{sql}");
        }
        // real dollar quotes still are
        for sql in ["SELECT $$FOR UPDATE$$", "SELECT $fn$FOR UPDATE$fn$ AS z"] {
            assert!(!has_for_update(DriverKind::Oci8, sql), "{sql}");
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
        // `ARRAY[...]` is a constructor, not a subscript: its binds are binds
        for (sql, names) in [
            ("SELECT ARRAY[:a, :b] AS v", vec!["a", "b"]),
            ("SELECT * FROM t WHERE x = ANY(ARRAY[:id])", vec!["id"]),
            ("SELECT ARRAY[:a::int]", vec!["a"]),
        ] {
            let p = ParsedSql::parse(DriverKind::Pg, sql);
            assert_eq!(
                p.placeholders
                    .iter()
                    .map(|p| p.name.as_str())
                    .collect::<Vec<_>>(),
                names,
                "{sql}"
            );
        }
        assert!(is_terminated(DriverKind::Oci8, "BEGIN NULL; END;"));
        assert!(is_terminated(DriverKind::Oci8, "BEGIN NULL; END; -- done"));
        assert!(!is_terminated(DriverKind::Oci8, "BEGIN NULL; END -- done"));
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
        // In blocks: COMMIT/ROLLBACK/RELEASE in any form, and every savepoint
        // command (a `ROLLBACK TO` past a nested level drops the level's
        // savepoint on the server while the bookkeeping still counts it).
        for sql in [
            "BEGIN COMMIT WRITE IMMEDIATE; END;",
            "BEGIN COMMIT WORK /* x */ ; END;",
            "BEGIN ROLLBACK WORK; END;",
            "BEGIN RELEASE SAVEPOINT sp1; END;",
            "BEGIN RELEASE sp1; END;",
            "BEGIN IF 1 = 1 THEN COMMIT; END IF; END;",
            "BEGIN ROLLBACK TO SAVEPOINT sp1; END;",
            "BEGIN ROLLBACK -- keep the savepoint
 TO sp1; END;",
            "BEGIN SAVEPOINT sp2; NULL; END;",
            "BEGIN SAVEPOINT RSDB_1_2; END;",
            "BEGIN ROLLBACK TO RSDB_7_3; END;",
            "BEGIN SAVEPOINT /* c */ RSDB_x; END;",
        ] {
            for driver in [DriverKind::Oci8, DriverKind::Pg] {
                let p = ParsedSql::parse(driver, sql);
                assert_eq!(p.kind, QueryKind::Rejected, "{driver:?}: {sql}");
                assert!(p.rejection_reason.is_some(), "{driver:?}: {sql}");
            }
        }
        for sql in [
            "DECLARE committed_at DATE; BEGIN NULL; END;",
            "BEGIN :s := 'COMMIT;'; END;",
            "BEGIN INSERT INTO t (savepoint) VALUES (1); END;",
        ] {
            let p = ParsedSql::parse(DriverKind::Oci8, sql);
            assert_eq!(p.kind, QueryKind::Block, "{sql}: {:?}", p.rejection_reason);
        }
    }

    #[test]
    fn reject_copy_stdin_stdout() {
        for sql in [
            "COPY t FROM STDIN",
            "copy t to stdout",
            "COPY (SELECT 1) TO STDOUT WITH CSV",
            "COPY t FROM STDIN WITH (FORMAT csv)",
        ] {
            let p = ParsedSql::parse(DriverKind::Pg, sql);
            assert_eq!(p.kind, QueryKind::Rejected, "{sql}");
            assert!(
                p.rejection_reason.as_deref().unwrap().contains("COPY"),
                "{sql}"
            );
        }
        // A server-side file is the ordinary protocol.
        assert_ne!(
            ParsedSql::parse(DriverKind::Pg, "COPY t FROM '/tmp/f'").kind,
            QueryKind::Rejected
        );
        // Oracle has no COPY wire protocol (SQL*Plus only): the statement is the server's to judge.
        assert_ne!(
            ParsedSql::parse(DriverKind::Oci8, "COPY t FROM STDIN").kind,
            QueryKind::Rejected
        );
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
            "BEGIN EXECUTE IMMEDIATE 'ROLLBACK TO SAVEPOINT s'; END;",
            "BEGIN DBMS_UTILITY.EXECUTE_DDL_STATEMENT('COMMIT'); END;",
            "BEGIN SYS.DBMS_UTILITY.EXECUTE_DDL_STATEMENT('COMMIT'); END;",
            "BEGIN DBMS_LOCK.ALLOCATE_UNIQUE('x', 'y'); END;",
        ] {
            let msg = find_commit_rollback_in_block(DriverKind::Oci8, s).unwrap_or_default();
            assert!(!msg.is_empty(), "{s}");
            let p = ParsedSql::parse(DriverKind::Oci8, s);
            assert_eq!(p.kind, QueryKind::Rejected, "{s}");
        }
        // read-only functions of the package
        assert!(find_commit_rollback_in_block(
            DriverKind::Oci8,
            "BEGIN :id := DBMS_TRANSACTION.LOCAL_TRANSACTION_ID; END;"
        )
        .is_none());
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
            DriverKind::Oci8,
            "BEGIN DBMS_SESSION.SESSION_TRACE_ENABLE(waits => TRUE, binds => TRUE); END;"
        ));
        assert!(!alters_session_state(
            DriverKind::Oci8,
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
            assert!(alters_session_state(DriverKind::Oci8, sql), "{sql}");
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
        let strings = |sql: &str| {
            lex(DriverKind::Oci8, sql)
                .into_iter()
                .filter_map(|t| match t.kind {
                    TokenKind::String(s) => Some((s, t.start, t.end)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(strings("q'[COMMIT]'"), vec![("COMMIT".into(), 0, 11)]);
        assert_eq!(strings("nq'я it's я' x"), vec![(" it's ".into(), 0, 14)]);
        // not at a word start: `colq'[x]'` is the identifier `colq` and a string
        assert_eq!(strings("colq'[x]'"), vec![("[x]".into(), 4, 9)]);
        assert_eq!(strings("q'[x]'"), vec![("x".into(), 0, 6)]);
    }

    #[test]
    fn round18_block_writings_of_commit_are_refused() {
        // a label before COMMIT, the national literal in dynamic SQL, the package behind COMMIT
        for sql in [
            "BEGIN <<lbl>> COMMIT; END;",
            "BEGIN NULL; <<x>> ROLLBACK; END;",
            "BEGIN FOR i IN 1..2 LOOP <<l>> COMMIT; END LOOP; END;",
            "BEGIN EXECUTE IMMEDIATE 'BEGIN <<l>> COMMIT; END;'; END;",
            "BEGIN EXECUTE IMMEDIATE N'COMMIT'; END;",
            "begin execute immediate n'ROLLBACK'; end;",
            "BEGIN EXECUTE IMMEDIATE NQ'[COMMIT]'; END;",
            "BEGIN DBMS_STANDARD.COMMIT; END;",
            "BEGIN DBMS_STANDARD.ROLLBACK_NR; END;",
            "BEGIN DBMS_STANDARD.ROLLBACK_SV('s'); END;",
            "BEGIN DBMS_STANDARD.SAVEPOINT('s'); END;",
            "BEGIN DBMS_STANDARD.COMMIT_CM('x'); END;",
            "BEGIN DBMS_STANDARD.INITIATE_AUTO_TRANSACTION; END;",
            "BEGIN <<l>> SAVEPOINT s; END;",
            "BEGIN <<l>> ROLLBACK WORK TO SAVEPOINT s; END;",
        ] {
            assert_eq!(verdict(DriverKind::Oci8, sql), "refused", "{sql}");
        }
        let p = ParsedSql::parse(DriverKind::Oci8, "BEGIN EXECUTE IMMEDIATE N'COMMIT'; END;");
        assert!(p.rejection_reason.unwrap().contains("COMMIT inside"),);
        // harmless: the exception procedure, a commit after an ordinary `>>`-free path
        for sql in [
            "BEGIN DBMS_STANDARD.RAISE_APPLICATION_ERROR(-20001, 'x'); END;",
            "BEGIN EXECUTE IMMEDIATE N'INSERT INTO t VALUES (1)'; END;",
            "BEGIN IF a > > b THEN NULL; END IF; END;",
        ] {
            let p = ParsedSql::parse(DriverKind::Oci8, sql);
            assert_eq!(p.kind, QueryKind::Block, "{sql}: {:?}", p.rejection_reason);
        }
        // PostgreSQL has no national literals: `N'x'` is an identifier and a string
        let p = ParsedSql::parse(DriverKind::Pg, "SELECT N'x'");
        assert_eq!(p.kind, QueryKind::Select);
    }

    #[test]
    fn oracle_ddl_takes_no_binds() {
        for sql in [
            "CREATE OR REPLACE TRIGGER t BEFORE INSERT ON tab FOR EACH ROW BEGIN :NEW.id := 1; END;",
            "CREATE TABLE t (id NUMBER DEFAULT :d)",
            "ALTER TABLE t ADD (c VARCHAR2(10) DEFAULT :d)",
        ] {
            let p = ParsedSql::parse(DriverKind::Oci8, sql);
            assert!(p.placeholders.is_empty(), "{sql}: {:?}", p.placeholders);
        }
        // DML with a colon-prefixed column is still a bind
        let p = ParsedSql::parse(DriverKind::Oci8, "INSERT INTO t VALUES (:d)");
        assert_eq!(p.placeholders.len(), 1);
    }

    #[test]
    fn savepoint_management_inside_a_block_is_refused_for_every_name() {
        // The server's savepoint stack after the block no longer matches
        // `TransactionState`: a user name created before a nested level makes
        // `ROLLBACK TO` drop that level's savepoint, an internal name moves it.
        for sql in [
            "BEGIN SAVEPOINT RSDB_1_2; END;",
            "begin savepoint rsdb_1_2; end;",
            "BEGIN SAVEPOINT \"RSDB_1_2\"; END;",
            "BEGIN ROLLBACK TO SAVEPOINT RSDB_1_2; END;",
            "BEGIN ROLLBACK TO RSDB_7_3; END;",
            "BEGIN SAVEPOINT /* c */ RSDB_x; END;",
            "BEGIN SAVEPOINT sp1; END;",
            "BEGIN ROLLBACK TO SAVEPOINT sp1; END;",
            "BEGIN SAVEPOINT MY_RSDB_1; END;",
            "DO $x$ BEGIN SAVEPOINT s; ROLLBACK TO s; END $x$;",
        ] {
            for driver in [DriverKind::Oci8, DriverKind::Pg] {
                let msg = find_commit_rollback_in_block(driver, sql);
                assert!(msg.is_some(), "{driver:?}: {sql}");
            }
        }
        for sql in [
            "BEGIN EXECUTE IMMEDIATE 'SAVEPOINT s'; END;",
            "BEGIN EXECUTE IMMEDIATE 'ROLLBACK TO s'; END;",
        ] {
            assert!(
                find_commit_rollback_in_block(DriverKind::Oci8, sql).is_some(),
                "{sql}"
            );
        }
        // `savepoint` as a column, and savepoints in a literal, are ordinary code
        for sql in [
            "BEGIN INSERT INTO t (savepoint) VALUES (1); END;",
            "BEGIN :s := 'ROLLBACK TO SAVEPOINT x'; END;",
        ] {
            assert!(
                find_commit_rollback_in_block(DriverKind::Oci8, sql).is_none(),
                "{sql}"
            );
        }
    }

    #[test]
    fn oracle_ddl_and_unreadable_dynamic_sql_commit_behind_the_bookkeeping() {
        // DDL by its text (Oracle commits before and after every DDL statement),
        // dynamic SQL whose text cannot be read, and DBMS_SQL (cursor handles
        // travel through package variables): refused by the driver inside a
        // transaction, ordinary statements otherwise.
        for sql in [
            "CREATE TABLE t(id NUMBER)",
            "create or replace procedure p as begin null; end;",
            "ALTER TABLE t ADD (x NUMBER)",
            "ALTER SESSION SET NLS_DATE_FORMAT = 'X'",
            "DROP TABLE t",
            "TRUNCATE TABLE t",
            "RENAME t TO u",
            "COMMENT ON TABLE t IS 'x'",
            "GRANT SELECT ON t TO u",
            "REVOKE SELECT ON t FROM u",
            "ANALYZE TABLE t COMPUTE STATISTICS",
            "/* c */ CREATE INDEX i ON t(x)",
            "BEGIN EXECUTE IMMEDIATE 'TRUNCATE TABLE t'; END;",
            "BEGIN EXECUTE IMMEDIATE q'[DROP TABLE t]'; END;",
            "BEGIN EXECUTE IMMEDIATE 'CRE' || 'ATE TABLE t(x NUMBER)'; END;",
            "BEGIN DBMS_UTILITY.EXECUTE_DDL_STATEMENT('TRUNCATE TABLE t'); END;",
            "BEGIN EXECUTE IMMEDIATE v_sql; END;",
            "BEGIN EXECUTE IMMEDIATE :sql; END;",
            "BEGIN EXECUTE IMMEDIATE 'TRUNCATE TABLE ' || v; END;",
            "BEGIN SYS.DBMS_UTILITY.EXECUTE_DDL_STATEMENT('TRUNCATE TABLE ' || v); END;",
            "BEGIN DBMS_UTILITY.EXECUTE_DDL_STATEMENT(v); END;",
            "DECLARE c INTEGER; BEGIN c := DBMS_SQL.OPEN_CURSOR; END;",
        ] {
            assert!(commits(DriverKind::Oci8, sql), "{sql}");
        }
        for sql in [
            "SELECT 1 FROM dual",
            "INSERT INTO t VALUES (1)",
            "UPDATE t SET x = 1",
            "DELETE FROM t",
            "BEGIN INSERT INTO t VALUES (1); END;",
            "BEGIN EXECUTE IMMEDIATE 'SELECT 1 FROM dual'; END;",
            "BEGIN EXECUTE IMMEDIATE 'BEGIN p(); END'; END;",
            "BEGIN p(); END;",
            "CALL p()",
            "BEGIN DBMS_UTILITY.FORMAT_ERROR_BACKTRACE(); END;",
            "BEGIN EXECUTE IMMEDIATE 'SET ROLE r'; END;",
        ] {
            assert!(!commits(DriverKind::Oci8, sql), "{sql}");
        }
        // DDL is not a commit on PostgreSQL
        for sql in [
            "CREATE TABLE t(id int)",
            "TRUNCATE TABLE t",
            "ALTER TABLE t ADD COLUMN x int",
        ] {
            assert!(!commits(DriverKind::Pg, sql), "{sql}");
        }
    }

    #[test]
    fn dbms_lock_allocate_commits_and_request_holds_a_lock() {
        let p = ParsedSql::parse(
            DriverKind::Oci8,
            "BEGIN DBMS_LOCK.ALLOCATE_UNIQUE('x', 'y', 10); END;",
        );
        assert_eq!(p.kind, QueryKind::Rejected);
        assert!(p
            .rejection_reason
            .as_deref()
            .unwrap_or("")
            .contains("ALLOCATE_UNIQUE"));
        // `release_on_commit` defaults to FALSE: the lock outlives the transaction.
        assert!(alters_session_state(
            DriverKind::Oci8,
            "BEGIN :r := DBMS_LOCK.REQUEST(10, DBMS_LOCK.X_MODE, 10, FALSE); END;"
        ));
    }

    #[test]
    fn standard_conforming_strings_is_pinned_on_postgresql() {
        for sql in [
            "SET standard_conforming_strings = off",
            "set standard_conforming_strings to 'off'",
            "SET SESSION standard_conforming_strings = default",
            "SELECT set_config('standard_conforming_strings', 'off', false)",
            "DO $$ BEGIN SET standard_conforming_strings = off; END $$",
            "DO $x$ BEGIN EXECUTE 'SET standard_conforming_strings = off'; END $x$;",
            "SELECT set_config('STANDARD_CONFORMING_STRINGS', 'off', true)",
            "SELECT pg_catalog.set_config('standard_conforming_strings', 'off', false)",
        ] {
            let p = ParsedSql::parse(DriverKind::Pg, sql);
            assert_eq!(p.kind, QueryKind::Rejected, "{sql}");
        }
        // other settings, and the word as an identifier / column
        for sql in [
            "SET statement_timeout = 1000",
            "SELECT standard_conforming_strings FROM pg_settings",
            "SELECT * FROM pg_settings WHERE name = 'standard_conforming_strings'",
        ] {
            assert_ne!(
                ParsedSql::parse(DriverKind::Pg, sql).kind,
                QueryKind::Rejected,
                "{sql}"
            );
        }
        assert_ne!(
            ParsedSql::parse(
                DriverKind::Oci8,
                "SELECT 'standard_conforming_strings' FROM dual"
            )
            .kind,
            QueryKind::Rejected
        );
    }

    #[test]
    fn unterminated_escape_string_is_the_rest_of_the_text() {
        assert_eq!(
            kinds(DriverKind::Pg, "SELECT E'"),
            vec![
                TokenKind::Word("SELECT".into()),
                TokenKind::String(String::new())
            ]
        );
        // a trailing backslash escapes nothing: it is part of the literal
        assert_eq!(
            kinds(DriverKind::Pg, "E'\\"),
            vec![TokenKind::String("\\".into())]
        );
        // no closing quote to cut off, multibyte text included
        assert_eq!(
            kinds(DriverKind::Pg, "E'abc\u{e9}"),
            vec![TokenKind::String("abc\u{e9}".into())]
        );
        assert_eq!(
            kinds(DriverKind::Pg, "E'it\\'s'"),
            vec![TokenKind::String("it\\'s".into())]
        );
    }

    #[test]
    fn unicode_dollar_tags_quote_a_string() {
        for sql in [
            "SELECT $тег$ :not_a_bind $тег$;",
            "DO $ü$ BEGIN NULL; END $ü$;",
            "SELECT $日本$ x $日本$ AS s",
        ] {
            let p = ParsedSql::parse(DriverKind::Pg, sql);
            assert!(p.placeholders.is_empty(), "{sql}");
            assert_ne!(p.kind, QueryKind::Rejected, "{sql}");
        }
        // a bind after the literal is still a bind
        let p = ParsedSql::parse(DriverKind::Pg, "SELECT $тег$ :x $тег$, :id");
        assert_eq!(p.placeholders.len(), 1);
        assert_eq!(p.placeholders[0].name, "id");
        // `$1` stays a parameter: digits do not start a tag
        assert_eq!(
            kinds(DriverKind::Pg, "$1"),
            vec![TokenKind::Word("$1".into())]
        );
    }

    #[test]
    fn trigger_pseudo_records_are_not_binds() {
        let p = ParsedSql::parse(
            DriverKind::Oci8,
            "CREATE OR REPLACE TRIGGER t BEFORE INSERT ON tab FOR EACH ROW \
             BEGIN :new.id := seq.NEXTVAL; :OLD.x := 1; :parent.y := 2; END;",
        );
        assert!(p.placeholders.is_empty(), "{:?}", p.placeholders);
        assert_eq!(p.kind, QueryKind::Unknown);
        assert!(commits(DriverKind::Oci8, &p.original_sql));
        // the same names outside a trigger are ordinary binds
        let p = ParsedSql::parse(DriverKind::Oci8, "INSERT INTO t VALUES (:new, :old)");
        assert_eq!(p.placeholders.len(), 2);
    }

    #[test]
    fn unknown_first_keyword_is_not_a_select() {
        for sql in [
            "CALL p()",
            "EXPLAIN PLAN FOR SELECT 1",
            "VALUES (1)",
            "SHOW server_version",
        ] {
            assert_eq!(
                ParsedSql::parse(DriverKind::Oci8, sql).kind,
                QueryKind::Unknown,
                "{sql}"
            );
        }
        assert_eq!(
            ParsedSql::parse(DriverKind::Pg, "SELECT 1").kind,
            QueryKind::Select
        );
        assert_eq!(
            ParsedSql::parse(DriverKind::Pg, "WITH x AS (SELECT 1) SELECT * FROM x").kind,
            QueryKind::Select
        );
        assert_eq!(
            ParsedSql::parse(DriverKind::Pg, "INSERT INTO t VALUES (1)").kind,
            QueryKind::Dml
        );
        assert_eq!(
            ParsedSql::parse(DriverKind::Pg, "INSERT INTO t VALUES (:a)").kind,
            QueryKind::Dml
        );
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
            assert!(
                find_commit_rollback_in_block(DriverKind::Oci8, s).is_some(),
                "{s}"
            );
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
            assert!(
                find_commit_rollback_in_block(DriverKind::Oci8, s).is_none(),
                "{s}"
            );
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
        assert!(find_commit_rollback_in_block(DriverKind::Oci8, s)
            .unwrap()
            .starts_with("COMMIT"));
        let s = "BEGIN ROLLBACK -- undo\n; END;";
        assert!(find_commit_rollback_in_block(DriverKind::Oci8, s)
            .unwrap()
            .starts_with("ROLLBACK"));
        for s in [
            "BEGIN COMMIT WORK; END;",
            "BEGIN ROLLBACK WORK /* x */ ; END;",
        ] {
            assert!(
                find_commit_rollback_in_block(DriverKind::Oci8, s).is_some(),
                "{s}"
            );
        }
        // not standalone statements of their own
        for s in [
            "BEGIN :s := 'COMMIT;'; END;",
            "BEGIN COMMITMENT := 1; END;",
            "BEGIN COMMITTED_AT := now(); END;",
        ] {
            assert!(
                find_commit_rollback_in_block(DriverKind::Oci8, s).is_none(),
                "{s}"
            );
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
            DriverKind::Oci8,
            "SELECT doc FROM t WHERE id = :id FOR UPDATE"
        ));
        assert!(has_for_update(
            DriverKind::Oci8,
            "select doc from t for update of doc nowait"
        ));
        assert!(!has_for_update(
            DriverKind::Oci8,
            "SELECT doc FROM t WHERE id = :id"
        ));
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
    fn non_code_scanner_sees_strings_of_its_own_dialect_only() {
        // `lex` gates `q'…'` / `N'…'` to Oracle and `E'…'` / `$$…$$` to
        // PostgreSQL; `try_skip_non_code` (for-update, session state, block
        // checks) must agree, or the two scanners see a bind or a keyword
        // where the other one sees a string.
        let names = |driver, sql: &str| {
            ParsedSql::parse(driver, sql)
                .placeholders
                .iter()
                .map(|p| p.name.clone())
                .collect::<Vec<_>>()
        };
        // for PostgreSQL `'[it'` ends at the second quote and `:b` is a bind
        for sql in ["q'[it's :b]'", "nq'[x'y :b]'"] {
            assert!(names(DriverKind::Oci8, sql).is_empty(), "oracle {sql}");
            assert_eq!(names(DriverKind::Pg, sql), ["b"], "pg {sql}");
        }
        // for Oracle `E'a\'` ends at the escaped quote (standard rules) and
        // `:b` is a bind; `$$` is an identifier character there
        for sql in ["E'a\\' :b'", "$$ :b $$"] {
            assert!(names(DriverKind::Pg, sql).is_empty(), "pg {sql}");
            assert_eq!(names(DriverKind::Oci8, sql), ["b"], "oracle {sql}");
        }
        // ...and the gated strings hide FOR UPDATE only in their own dialect.
        assert!(has_for_update(DriverKind::Pg, "q'[it's FOR UPDATE]'"));
        assert!(!has_for_update(DriverKind::Oci8, "q'[it's FOR UPDATE]'"));
        assert!(!has_for_update(DriverKind::Pg, "$$ FOR UPDATE $$"));
    }

    /// Every SQL text the two scanners (`lex`, `try_skip_non_code`) must agree
    /// on, generated: no panic in any public entry point, and a string /
    /// quoted identifier starts exactly where the other scanner says it does.
    #[test]
    fn generated_sql_never_panics_and_both_scanners_agree() {
        struct Rng(u64);
        impl Rng {
            fn next(&mut self) -> u64 {
                self.0 ^= self.0 << 13;
                self.0 ^= self.0 >> 7;
                self.0 ^= self.0 << 17;
                self.0
            }
        }
        const FRAGMENTS: &[&str] = &[
            "SELECT",
            " ",
            "\n",
            "\r\n",
            "\t",
            "'",
            "''",
            "E'",
            "e'",
            "\\",
            "$",
            "$$",
            "$tag$",
            "$1",
            ":a",
            ":1",
            "::",
            ":=",
            "(",
            ")",
            "[",
            "]",
            "{",
            "}",
            "<",
            ">",
            ">>",
            "<<",
            "q'",
            "nq'",
            "N'",
            "n'",
            "Q'",
            "NQ'",
            "--",
            "/*",
            "*/",
            "/**/",
            "FOR",
            "UPDATE",
            "RETURNING",
            "INTO",
            "RETURN",
            ";",
            "\"",
            "\"\"",
            "я",
            "🙂",
            "e",
            "q",
            "n",
            "1",
            "||",
            "=>",
            "COMMIT",
            "x",
            "–",
            "!",
            "0x",
        ];
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for driver in [DriverKind::Pg, DriverKind::Oci8] {
            for _ in 0..30_000 {
                let n = 1 + (rng.next() % 14) as usize;
                let mut sql = String::new();
                for _ in 0..n {
                    sql.push_str(FRAGMENTS[(rng.next() as usize) % FRAGMENTS.len()]);
                }
                // no panic in any entry point
                ParsedSql::parse(driver, &sql);
                statement_effects(driver, &sql);
                has_for_update(driver, &sql);
                is_anonymous_block(driver, &sql);
                is_terminated(driver, &sql);
                // normalization: CRLF → LF, a trailing `/` line and blanks gone
                let norm = normalize_sql(driver, &sql);
                let lone_slash = sql.lines().any(|l| l.trim() == "/");
                let leading_blank = sql.lines().next().is_some_and(|l| l.trim().is_empty());
                if !sql.contains('\r') && !lone_slash && !leading_blank {
                    assert_eq!(norm, sql.trim_end(), "normalization changes {sql:?}");
                }
                let wrapped = ParsedSql::replace_bare_return_for_pg_wrap(&sql);
                if !sql.to_ascii_uppercase().contains("RETURN") {
                    assert_eq!(wrapped, sql, "wrap changes {sql:?}");
                }
                // at every token start the other scanner sees the same thing:
                // the same string / identifier span, or code (None) — never a
                // string where `lex` has a word, a bind or a symbol
                for t in lex(driver, &sql) {
                    let scanner = try_skip_non_code(driver, &sql, t.start);
                    match t.kind {
                        TokenKind::String(_) | TokenKind::QuotedIdent(_) => assert_eq!(
                            scanner,
                            Some(t.end - t.start),
                            "{driver:?} token {t:?} of {sql:?}"
                        ),
                        _ => assert!(
                            scanner.is_none(),
                            "{driver:?} token {t:?} of {sql:?} is a string for the scanner"
                        ),
                    }
                }
            }
        }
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
            "BEGIN EXECUTE IMMEDIATE 'ALTER SESSION SET SQL_TRACE = TRUE'; END;",
            "BEGIN dbms_session.set_nls('NLS_DATE_FORMAT', '''DD-MM-YYYY'''); END;",
            "DECLARE r VARCHAR2(30); BEGIN EXECUTE IMMEDIATE 'SET ROLE ' || r; END;",
        ] {
            assert!(alters_session_state(DriverKind::Oci8, sql), "{sql}");
        }
        for sql in [
            "SELECT * FROM t WHERE name = 'ALTER SESSION'",
            "UPDATE t SET role = 1",
            "INSERT INTO t (a) VALUES (:a)",
            "BEGIN DBMS_APPLICATION_INFO.SET_MODULE('m', 'a'); END;",
            "BEGIN EXECUTE IMMEDIATE 'TRUNCATE TABLE t'; END;",
            "SET TRANSACTION READ ONLY",
        ] {
            assert!(!alters_session_state(DriverKind::Oci8, sql), "{sql}");
        }
    }

    #[test]
    fn comments_and_layout_do_not_hide_session_state_or_for_update() {
        for sql in [
            "/* initialize application schema */ ALTER SESSION SET CURRENT_SCHEMA = SYSTEM",
            "ALTER\nSESSION SET CURRENT_SCHEMA = SYSTEM",
            "alter   session set nls_date_format = 'YYYY-MM-DD'",
            "-- switch role\nSET   ROLE APP_ROLE",
        ] {
            assert!(alters_session_state(DriverKind::Oci8, sql), "{sql}");
        }
        // Transaction-scoped on both drivers: nothing survives the transaction.
        for sql in [
            "SET CONSTRAINT ALL DEFERRED",
            "SET CONSTRAINTS ALL IMMEDIATE",
        ] {
            assert!(!alters_session_state(DriverKind::Oci8, sql), "{sql}");
            assert!(!alters_session_state(DriverKind::Pg, sql), "{sql}");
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
            assert!(!alters_session_state(DriverKind::Oci8, sql), "{sql}");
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
            assert!(alters_session_state(DriverKind::Oci8, sql), "{sql}");
        }
        for sql in [
            "SELECT doc FROM t WHERE id = :id FOR\n UPDATE",
            "SELECT doc FROM t WHERE id = :id FOR /* lock */ UPDATE",
            "SELECT doc FROM t WHERE id = :id FOR   UPDATE OF doc NOWAIT",
        ] {
            assert!(has_for_update(DriverKind::Oci8, sql), "{sql}");
        }
        assert!(!has_for_update(
            DriverKind::Oci8,
            "SELECT doc FROM t WHERE id = :id -- FOR UPDATE"
        ));
        assert!(!has_for_update(
            DriverKind::Oci8,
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
            assert!(!has_for_update(DriverKind::Oci8, sql), "{sql}");
        }
        assert!(has_for_update(
            DriverKind::Oci8,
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
    /// The whole decision for one statement: refused at `prepare()`, or dirty
    /// (connection closed at release), or clean.
    fn verdict(driver: DriverKind, sql: &str) -> &'static str {
        let p = ParsedSql::parse(driver, sql);
        if p.rejection_reason.is_some() {
            "refused"
        } else if alters_session_state(driver, &p.normalized_sql) {
            "dirty"
        } else {
            "clean"
        }
    }

    fn kinds(driver: DriverKind, sql: &str) -> Vec<TokenKind> {
        lex(driver, sql).into_iter().map(|t| t.kind).collect()
    }

    #[test]
    fn oracle_matrix_every_spelling_of_the_same_statement() {
        // Transaction control behind the bookkeeping and instance-wide settings:
        // refused — whatever the quoting, case, comments or concatenation.
        for sql in [
            "BEGIN COMMIT; END;",
            "begin commit; end;",
            "BEGIN COMMIT WORK; END;",
            "BEGIN COMMIT COMMENT 'x'; END;",
            "BEGIN DBMS_TRANSACTION.COMMIT; END;",
            "BEGIN \"DBMS_TRANSACTION\".COMMIT; END;",
            "BEGIN dbms_transaction.commit; END;",
            "BEGIN DBMS_TRANSACTION /* c */ . COMMIT; END;",
            "BEGIN SYS.DBMS_TRANSACTION.COMMIT; END;",
            "CALL DBMS_TRANSACTION.COMMIT()",
            "BEGIN EXECUTE IMMEDIATE 'COMMIT'; END;",
            "BEGIN EXECUTE IMMEDIATE q'[COMMIT]'; END;",
            "begin execute immediate NQ'!ROLLBACK!'; end;",
            "BEGIN EXECUTE IMMEDIATE ('COMMIT'); END;",
            "BEGIN EXECUTE IMMEDIATE 'COM' || 'MIT'; END;",
            "BEGIN EXECUTE IMMEDIATE 'co'||'mmit'; END;",
            "BEGIN EXECUTE IMMEDIATE '' || 'COMMIT'; END;",
            "BEGIN EXECUTE IMMEDIATE 'COMMIT' || ''; END;",
            "BEGIN EXECUTE IMMEDIATE 'BEGIN COMMIT; END;'; END;",
            "BEGIN EXECUTE IMMEDIATE 'BEGIN EXECUTE IMMEDIATE ''COMMIT''; END;'; END;",
            "BEGIN DBMS_SESSION.EXECUTE_DDL_STATEMENT('COMMIT'); END;",
            // Oracle does not nest block comments: the COMMIT is live code
            "BEGIN /* a /* b */ COMMIT; -- */\n END;",
            "BEGIN -- c\n COMMIT;\n END;",
            "BEGIN IF x THEN COMMIT; END IF; END;",
            "BEGIN CASE WHEN x THEN ROLLBACK; END CASE; END;",
            "BEGIN LOOP COMMIT; END LOOP; END;",
            "BEGIN FOR i IN 1..2 LOOP NULL; END LOOP; COMMIT; END;",
            "BEGIN EXCEPTION WHEN OTHERS THEN ROLLBACK; END;",
            "BEGIN ROLLBACK; END;",
            "BEGIN RELEASE SAVEPOINT s; END;",
            "BEGIN SAVEPOINT RSDB_1_2; END;",
            "BEGIN ROLLBACK TO SAVEPOINT rsdb_1_2; END;",
            "BEGIN SAVEPOINT \"RSDB_1_2\"; END;",
            "BEGIN ROLLBACK TO \"rsdb_1_2\"; END;",
            "BEGIN ROLLBACK TO SAVEPOINT s; END;",
            "BEGIN ROLLBACK TO s; END;",
            "BEGIN SAVEPOINT s; END;",
            "BEGIN SAVEPOINT \"user_rsdb_1\"; END;",
            "BEGIN DBMS_MONITOR.CLIENT_ID_TRACE_ENABLE('x', TRUE, TRUE); END;",
            "BEGIN \"DBMS_MONITOR\".SESSION_TRACE_ENABLE(TRUE); END;",
            "ALTER SYSTEM SET open_cursors = 100",
            "BEGIN EXECUTE IMMEDIATE 'ALTER SYSTEM SET open_cursors=100'; END;",
        ] {
            assert_eq!(verdict(DriverKind::Oci8, sql), "refused", "{sql}");
        }
        // Session state a reset cannot undo: the connection is closed at release.
        for sql in [
            "ALTER SESSION SET NLS_DATE_FORMAT = 'X'",
            "BEGIN DBMS_SESSION.SET_IDENTIFIER('x'); END;",
            "BEGIN SYS.DBMS_SESSION.SET_SQL_TRACE(TRUE); END;",
            "BEGIN \"DBMS_SESSION\".SET_SQL_TRACE(TRUE); END;",
            "BEGIN DBMS_SESSION /* x */ . SET_role('r'); END;",
            "BEGIN DBMS_SESSION.EXECUTE_DDL_STATEMENT('ALTER SESSION SET X=1'); END;",
            "BEGIN EXECUTE IMMEDIATE 'ALTER SESSION SET NLS_DATE_FORMAT=''X'''; END;",
            "BEGIN EXECUTE IMMEDIATE 'SET ROLE r'; END;",
            "BEGIN EXECUTE IMMEDIATE v_sql; END;",
            "BEGIN EXECUTE IMMEDIATE :sql; END;",
            "BEGIN EXECUTE IMMEDIATE 'SET ROLE ' || v; END;",
            "DECLARE c INTEGER; BEGIN c := DBMS_SQL.OPEN_CURSOR; END;",
        ] {
            assert_eq!(verdict(DriverKind::Oci8, sql), "dirty", "{sql}");
        }
        // Look-alikes are ordinary identifiers, literals and user code.
        for sql in [
            "BEGIN rec.commit := 1; :commit := 2; END;",
            "BEGIN SELECT commit INTO v FROM t; END;",
            "BEGIN x := COMMIT; END;",
            "BEGIN SELECT COUNT(*) INTO COMMIT FROM t; END;",
            "BEGIN x.y(); END;",
            "BEGIN my_pkg.commit_now; END;",
            "CALL my_pkg.process_all()",
            "BEGIN \"dbms_transaction\".commit; END;",
            "BEGIN DBMS_TRANSACTION.LOCAL_TRANSACTION_ID(1); END;",
            "BEGIN DBMS_TRANSACTION.TRANSACTION_ID(1); END;",
            "BEGIN EXECUTE IMMEDIATE 'SELECT 1 FROM dual'; END;",
            "BEGIN EXECUTE IMMEDIATE q'[TRUNCATE TABLE t]'; END;",
            "BEGIN EXECUTE IMMEDIATE 'BEGIN p(); END'; END;",
            "SELECT 'COMMIT' FROM dual",
            "SELECT \"COMMIT\" FROM dual",
            "SELECT commit FROM commits",
            "BEGIN DBMS_APPLICATION_INFO.SET_MODULE('a', 'b'); END;",
            "GRANT SELECT ON t TO u",
            "TRUNCATE TABLE t",
        ] {
            assert_eq!(verdict(DriverKind::Oci8, sql), "clean", "{sql}");
        }
    }

    #[test]
    fn pg_matrix_session_state_and_transaction_control() {
        for sql in [
            "COMMIT",
            "ROLLBACK",
            "BEGIN",
            "BEGIN WORK",
            "START TRANSACTION READ ONLY",
            "ABORT",
            "END",
            "COMMIT AND CHAIN",
            "SAVEPOINT s",
            "ALTER SYSTEM SET x = 1",
            "DO $$ BEGIN COMMIT; END $$",
            "DO $$ BEGIN EXECUTE 'COMMIT'; END $$",
            "DO $x$ BEGIN SAVEPOINT s; ROLLBACK TO s; END $x$;",
            "DO $$ BEGIN RELEASE SAVEPOINT s; END $$",
            "DO $$ BEGIN SET standard_conforming_strings = off; END $$",
            "PREPARE TRANSACTION 'x'",
            "COMMIT PREPARED 'x'",
            "ROLLBACK PREPARED 'x'",
        ] {
            assert_eq!(verdict(DriverKind::Pg, sql), "refused", "{sql}");
        }
        for sql in [
            // a named prepared statement outlives the reset that keeps the client's own
            "PREPARE p AS SELECT 1",
            "PREPARE \"p\" (int) AS SELECT $1",
            "EXECUTE p",
            "DISCARD ALL",
            "DEALLOCATE ALL",
            "DEALLOCATE /* c */ p",
        ] {
            assert_eq!(verdict(DriverKind::Pg, sql), "dirty", "{sql}");
        }
        // A multi-statement text cannot be prepared at all. `set_config`
        // follows `SET`: a reset undoes it. (The DO body with the nested
        // comment is a comment on PostgreSQL, a COMMIT on Oracle.)
        for sql in [
            // undone by the reset (`SET SESSION AUTHORIZATION DEFAULT`), or transaction-scoped
            "SET ROLE r",
            "SET LOCAL ROLE r",
            "SET CONSTRAINT ALL DEFERRED",
            "SET CONSTRAINTS ALL IMMEDIATE",
            // SQL cursor declaration, not a PL/pgSQL variable list
            "DECLARE c CURSOR FOR SELECT 1",
            "DECLARE c BINARY INSENSITIVE NO SCROLL CURSOR WITH HOLD FOR SELECT 1",
            "DECLARE \"c\" SCROLL CURSOR FOR SELECT 1",
            "DO $$ BEGIN /* /* */ COMMIT; */ END $$",
            "SELECT 1; COMMIT",
            "SELECT set_config('a', 'b', false)",
            // every reset runs pg_advisory_unlock_all()
            "SELECT pg_advisory_lock(1)",
            "SELECT pg_catalog.pg_advisory_lock_shared(1)",
            "SELECT pg_try_advisory_lock(1) FROM t",
            "SELECT pg_advisory_xact_lock(1)",
            "UPDATE t SET role = 1",
            "SELECT 'ALTER SESSION'",
            "SELECT \"COMMIT\" FROM t",
            "CALL p_commit()",
            "SELECT $$ :x $$",
        ] {
            assert_eq!(verdict(DriverKind::Pg, sql), "clean", "{sql}");
        }
    }

    #[test]
    fn lexer_tokens_carry_their_content_and_positions() {
        use TokenKind::*;
        assert_eq!(
            kinds(DriverKind::Oci8, "BEGIN \"DBMS_TRANSACTION\".commit; END;"),
            vec![
                Word("BEGIN".into()),
                QuotedIdent("DBMS_TRANSACTION".into()),
                Symbol(".".into()),
                Word("commit".into()),
                Symbol(";".into()),
                Word("END".into()),
                Symbol(";".into()),
            ]
        );
        assert_eq!(
            kinds(
                DriverKind::Oci8,
                "SELECT 'it''s :x', \"a\"\"b:c\", q'[y:z]', nq'!w!' FROM dual"
            ),
            vec![
                Word("SELECT".into()),
                String("it's :x".into()),
                Symbol(",".into()),
                QuotedIdent("a\"b:c".into()),
                Symbol(",".into()),
                String("y:z".into()),
                Symbol(",".into()),
                String("w".into()),
                Word("FROM".into()),
                Word("dual".into()),
            ]
        );
        assert_eq!(
            kinds(
                DriverKind::Pg,
                "SELECT E'it\\'s :x', $tag$ :y $tag$, $$:z$$, :real::text"
            ),
            vec![
                Word("SELECT".into()),
                String("it\\'s :x".into()),
                Symbol(",".into()),
                String(" :y ".into()),
                Symbol(",".into()),
                String(":z".into()),
                Symbol(",".into()),
                Bind("real".into()),
                Symbol("::".into()),
                Word("text".into()),
            ]
        );
        // `:=` is assignment, `a[1:2]` a slice, `$1 + $1` two parameters
        assert_eq!(
            kinds(DriverKind::Oci8, "BEGIN :a := 1; x := a[1:2]; END;"),
            vec![
                Word("BEGIN".into()),
                Bind("a".into()),
                Symbol(":=".into()),
                Word("1".into()),
                Symbol(";".into()),
                Word("x".into()),
                Symbol(":=".into()),
                Word("a".into()),
                Symbol("[".into()),
                Word("1".into()),
                Bind("2".into()),
                Symbol("]".into()),
                Symbol(";".into()),
                Word("END".into()),
                Symbol(";".into()),
            ]
        );
        assert_eq!(
            kinds(DriverKind::Pg, "$1 + $1"),
            vec![Word("$1".into()), Symbol("+".into()), Word("$1".into())]
        );
        // Unterminated constructs run to the end; nothing inside is code.
        assert_eq!(
            kinds(DriverKind::Oci8, "SELECT 'unterminated :x"),
            vec![Word("SELECT".into()), String("unterminated :x".into())]
        );
        assert_eq!(
            kinds(DriverKind::Pg, "SELECT /* unterminated :x"),
            vec![Word("SELECT".into())]
        );
        assert_eq!(
            kinds(DriverKind::Pg, "SELECT \"unterminated :x"),
            vec![Word("SELECT".into()), QuotedIdent("unterminated :x".into())]
        );
        // Oracle comments do not nest; PostgreSQL's do.
        assert_eq!(
            kinds(DriverKind::Oci8, "/* a /* b */ COMMIT; -- */"),
            vec![Word("COMMIT".into()), Symbol(";".into())]
        );
        assert_eq!(kinds(DriverKind::Pg, "/* a /* b */ COMMIT; -- */"), vec![]);
        // Byte offsets stay exact with multibyte text.
        let sql = "SELECT 'ünicode :x' AS \"поле\", :real FROM т";
        let tokens = lex(DriverKind::Pg, sql);
        let last = tokens.last().unwrap();
        assert_eq!(
            (last.start, last.end, &last.kind),
            (sql.len() - 2, sql.len(), &Word("т".into()))
        );
        let bind = tokens.iter().find(|t| matches!(t.kind, Bind(_))).unwrap();
        assert_eq!(&sql[bind.start..bind.end], ":real");
    }

    #[test]
    fn crlf_is_folded_outside_literals_only() {
        // Line endings inside strings (plain, E'', dollar-quoted) are data.
        let p = ParsedSql::parse(
            DriverKind::Pg,
            "SELECT 'a\r\nb', e'c\r\nd', $x$e\r\nf$x$, 'g\r' AS s\r\nFROM t -- c\r\n",
        );
        assert_eq!(
            p.normalized_sql,
            "SELECT 'a\r\nb', e'c\r\nd', $x$e\r\nf$x$, 'g\r' AS s\nFROM t -- c"
        );
        assert_eq!(p.converted_sql, p.normalized_sql);
        // The SQL*Plus terminator still goes with CRLF line endings.
        let o = ParsedSql::parse(DriverKind::Oci8, "SELECT 1 FROM dual\r\n/\r\n");
        assert_eq!(o.normalized_sql, "SELECT 1 FROM dual");
    }

    #[test]
    fn pg_declare_cursor_is_sql_not_a_block() {
        for sql in [
            "DECLARE c CURSOR FOR SELECT 1",
            "DECLARE c BINARY INSENSITIVE SCROLL CURSOR WITH HOLD FOR SELECT 1",
            "DECLARE \"c\" NO SCROLL CURSOR FOR SELECT 1",
        ] {
            let p = ParsedSql::parse(DriverKind::Pg, sql);
            assert!(!p.is_plsql && p.kind == QueryKind::Unknown, "{sql}");
        }
        // A PL/pgSQL variable list: the type follows the name, `CURSOR` is not next.
        for sql in [
            "DECLARE v int; BEGIN v := 1; END;",
            "DECLARE v refcursor; BEGIN END;",
            "DECLARE c CURSOR FOR SELECT 1; BEGIN END;",
        ] {
            assert!(ParsedSql::parse(DriverKind::Pg, sql).is_plsql, "{sql}");
        }
        assert!(
            ParsedSql::parse(
                DriverKind::Oci8,
                "DECLARE c CURSOR FOR SELECT 1; BEGIN NULL; END;"
            )
            .is_plsql
        );
    }
}
