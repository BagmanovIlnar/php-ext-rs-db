//! PostgreSQL anonymous block wrapper (IN/OUT via transactional `set_config`).

use crate::bind_value::BindValue;
use crate::sql::tokenizer::ParsedSql;
use std::fmt::Write as _;

/// 16 hex chars identifying one block execution.
pub fn new_execution_id() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{:016x}", nanos as u64)
}

/// Config key `rsdb.p{index}` (0-based bind order). Fixed per connection on
/// purpose: PostgreSQL keeps every placeholder GUC it has seen for the life of
/// the backend, so a key per execution would grow a long-lived pooled backend
/// without bound. The values are transaction-local (`set_config(..., true)`),
/// so reuse is safe.
pub fn bind_config_key(bind_index: usize) -> String {
    format!("rsdb.p{}", bind_index)
}

/// `N` = SQL NULL, `V<text>` = value (distinguishes NULL from empty string).
pub fn encode_nv(value: &BindValue) -> String {
    crate::bind_value::encode_set_config_payload(value)
}

/// Decode `current_setting` payload back to optional string body (without V prefix).
pub fn decode_nv(payload: &str) -> Option<String> {
    if payload.is_empty() {
        return None;
    }
    if payload.starts_with('N') {
        None
    } else if let Some(rest) = payload.strip_prefix('V') {
        Some(rest.to_string())
    } else {
        Some(payload.to_string())
    }
}

/// Build `SELECT set_config($1,$2,true), ...` pairs for IN binds.
pub fn build_set_config_batch(keys: &[String], values: &[BindValue]) -> (String, Vec<String>) {
    debug_assert_eq!(keys.len(), values.len());
    if keys.is_empty() {
        return ("SELECT 1".to_string(), Vec::new());
    }
    let mut params = Vec::with_capacity(keys.len() * 2);
    let mut sql = String::from("SELECT ");
    for (i, (k, v)) in keys.iter().zip(values.iter()).enumerate() {
        if i > 0 {
            sql.push_str(", ");
        }
        let p_key = params.len() + 1;
        params.push(k.clone());
        let p_val = params.len() + 1;
        params.push(encode_nv(v));
        write!(sql, "set_config(${}, ${}, true)", p_key, p_val).unwrap();
    }
    (sql, params)
}

/// PL/pgSQL type for a block variable (plan section 7).
///
/// Scalars follow the declared bind type. An array is `bigint[]` when every
/// element is a PHP int (NULLs allowed; an empty array is `text[]`), else
/// `text[]`. The type is taken from the PHP values only and never guessed
/// from string contents, so `'007'` stays a string.
pub fn pg_decl_type(type_name: Option<&str>, items: &[BindValue]) -> &'static str {
    match type_name {
        Some("integer") => "bigint",
        Some("float") => "double precision",
        Some("boolean") => "boolean",
        Some("blob") => "bytea",
        Some("array") | Some("collection") => {
            if all_ints(items) {
                "bigint[]"
            } else {
                "text[]"
            }
        }
        // `refcursor` so that `OPEN :rc FOR …` works in the block; the OUT value
        // is the portal name (text cast of the variable), FETCH happens after.
        Some("cursor") => "refcursor",
        _ => "text",
    }
}

/// Whether [`pg_decl_type`] declares the array as `bigint[]`.
pub fn all_ints(items: &[BindValue]) -> bool {
    !items.is_empty()
        && items
            .iter()
            .all(|i| matches!(i, BindValue::Null | BindValue::Integer(_)))
}

/// Dollar tag of the DO wrapper. Constant on purpose: the wrapper text then
/// depends on the user SQL alone and is prepared once and cached like any
/// statement. (A tag per execution meant a new server-side prepared statement
/// every time and evicted every useful statement from the cache: 15 of 20.)
pub const DO_TAG: &str = "rsdb";

/// The tag for `user_block_sql`: [`DO_TAG`], or a unique one when the user SQL
/// already contains `$rsdb$` (that wrapper is not cached; the alternative is an error).
pub fn dollar_tag(user_block_sql: &str) -> String {
    if user_block_sql.contains(&format!("${DO_TAG}$")) {
        format!("{DO_TAG}_{}", new_execution_id())
    } else {
        DO_TAG.to_string()
    }
}

/// Generate full `DO $tag$ ... $tag$` wrapper for a user block.
pub fn build_do_wrapper(
    user_block_sql: &str,
    decl_types: &[&'static str],
    out_indices: &[usize],
) -> String {
    let tag = dollar_tag(user_block_sql);
    let body = ParsedSql::replace_bare_return_for_pg_wrap(user_block_sql);
    let mut sql = format!("DO ${tag}$\nDECLARE\n");
    for (i, &ty) in decl_types.iter().enumerate() {
        if i > 0 {
            sql.push_str("  ");
        }
        writeln!(sql, "rsdb_v{i} {ty};").unwrap();
    }
    sql.push_str("BEGIN\n");
    for (i, &ty) in decl_types.iter().enumerate() {
        let key = bind_config_key(i);
        writeln!(
            sql,
            "  rsdb_v{i} := CASE WHEN left(current_setting('{key}', true), 1) = 'N' THEN NULL \
             ELSE substr(current_setting('{key}', true), 2)::{ty} END;"
        )
        .unwrap();
    }
    sql.push_str("  <<rsdb_main>>\n  BEGIN\n    ");
    sql.push_str(body.trim());
    if !body.trim_end().ends_with(';') {
        sql.push(';');
    }
    sql.push_str("\n  END rsdb_main;\n");
    for &i in out_indices {
        let key = bind_config_key(i);
        writeln!(
            sql,
            "  PERFORM set_config('{key}', CASE WHEN rsdb_v{i} IS NULL THEN 'N' \
             ELSE 'V' || rsdb_v{i}::text END, true);"
        )
        .unwrap();
    }
    writeln!(sql, "END ${tag}$;").unwrap();
    sql
}

/// Read OUT values: `SELECT current_setting($1,true), ...`
pub fn build_read_out_settings(keys: &[String]) -> (String, Vec<String>) {
    if keys.is_empty() {
        return ("SELECT 1".to_string(), Vec::new());
    }
    let mut sql = String::from("SELECT ");
    for (i, _) in keys.iter().enumerate() {
        if i > 0 {
            sql.push_str(", ");
        }
        write!(sql, "current_setting(${}, true)", i + 1).unwrap();
    }
    (sql, keys.to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn execution_id_is_16_hex() {
        let id = new_execution_id();
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn bind_key_format() {
        assert_eq!(bind_config_key(0), "rsdb.p0");
        assert_eq!(bind_config_key(12), "rsdb.p12");
    }

    #[test]
    fn nv_roundtrip() {
        assert_eq!(decode_nv("N"), None);
        assert_eq!(decode_nv("Vhello"), Some("hello".into()));
    }

    #[test]
    fn do_wrapper_contains_tag_and_main() {
        let w = build_do_wrapper("BEGIN NULL; END;", &["bigint"], &[0]);
        assert!(w.starts_with("DO $rsdb$\n"));
        assert!(w.contains("<<rsdb_main>>"));
        assert!(w.contains("rsdb_v0 bigint;"));
        // The same block gives the same text: cacheable.
        assert_eq!(w, build_do_wrapper("BEGIN NULL; END;", &["bigint"], &[0]));
    }

    #[test]
    fn do_tag_is_constant_unless_the_user_sql_has_it() {
        assert_eq!(dollar_tag("BEGIN NULL; END;"), "rsdb");
        assert_eq!(dollar_tag("BEGIN NULL; $rsdb_x$ END;"), "rsdb");
        let unique = dollar_tag("SELECT '$rsdb$' ");
        assert!(unique.starts_with("rsdb_") && unique.len() == 5 + 16);
    }

    #[test]
    fn decl_type_follows_php_values_not_string_contents() {
        let int = |v: i64| BindValue::Integer(v);
        let s = |v: &str| BindValue::String(v.into());
        assert_eq!(pg_decl_type(Some("integer"), &[]), "bigint");
        assert_eq!(
            pg_decl_type(Some("array"), &[int(1), BindValue::Null]),
            "bigint[]"
        );
        assert_eq!(pg_decl_type(Some("collection"), &[int(1)]), "bigint[]");
        assert_eq!(pg_decl_type(Some("array"), &[s("1"), s("2")]), "text[]");
        assert_eq!(pg_decl_type(Some("array"), &[s("007"), s("8")]), "text[]");
        assert_eq!(pg_decl_type(Some("array"), &[int(1), s("a")]), "text[]");
        assert_eq!(
            pg_decl_type(Some("array"), &[BindValue::Float(1.5)]),
            "text[]"
        );
        assert_eq!(pg_decl_type(Some("array"), &[]), "text[]");
        assert_eq!(pg_decl_type(None, &[]), "text");
    }

    #[test]
    fn set_config_batch_empty() {
        let (sql, p) = build_set_config_batch(&[], &[]);
        assert_eq!(sql, "SELECT 1");
        assert!(p.is_empty());
    }
}
