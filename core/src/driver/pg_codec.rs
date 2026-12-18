//! PostgreSQL wire codec helpers for the `postgres` driver.
//!
//! * [`TextParam`] - sends any bind as a **text-format** parameter, so the server parses
//!   it according to the parameter type it inferred (`int4`, `numeric`, `date`, `uuid`,
//!   `jsonb`, arrays, ...). This avoids "cannot convert between Rust type i64 and int4"
//!   errors and gives a typed `NULL` for every parameter type.
//! * [`Raw`] + [`decode_cell`] - read a result cell from its binary representation by type.
//!
//! Result decoding (binary format, which `rust-postgres` always requests):
//!
//! | PostgreSQL                               | [`DbValue`]                         |
//! | ---------------------------------------- | ----------------------------------- |
//! | `int2/int4/int8/oid`                     | `Integer`                           |
//! | `float4/float8`                          | `Float`                             |
//! | `numeric`                                | `String` (no precision loss)        |
//! | `bool`                                   | `Boolean`                           |
//! | `text/varchar/bpchar/name/char`          | `String`                            |
//! | `bytea`                                  | `Bytes`                             |
//! | `uuid`, `json`, `jsonb`                  | `String`                            |
//! | `date`, `timestamp`                      | `String` `Y-m-d[ H:i:s[.u]]`        |
//! | `timestamptz`                            | `String` ISO-8601 with `+00:00`     |
//! | `time`                                   | `String` `H:i:s[.u]`                |
//! | one-dimensional arrays of the above      | `Array`                             |
//! | anything else                            | error naming the column and OID     |

use crate::bind_value::BindValue;
use crate::driver::DbValue;
use crate::error::Error;
use postgres::types::private::BytesMut;
use postgres::types::{to_sql_checked, FromSql, IsNull, ToSql, Type};
use std::error::Error as StdError;
use std::fmt::Write as _;

/// A bind parameter sent in text format (`None` = SQL `NULL`).
///
/// # Example
///
/// ```ignore
/// let p = bind_to_text_param(&BindValue::Integer(42)); // "42", parsed by the server as int4/int8/numeric...
/// ```
#[derive(Debug)]
pub struct TextParam(pub Option<String>);

impl ToSql for TextParam {
    fn to_sql(
        &self,
        _ty: &Type,
        out: &mut BytesMut,
    ) -> Result<IsNull, Box<dyn StdError + Sync + Send>> {
        match &self.0 {
            None => Ok(IsNull::Yes),
            Some(s) => {
                out.extend_from_slice(s.as_bytes());
                Ok(IsNull::No)
            }
        }
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }

    fn encode_format(&self, _ty: &Type) -> postgres::types::Format {
        postgres::types::Format::Text
    }

    to_sql_checked!();
}

/// Convert a [`BindValue`] to its PostgreSQL text input representation.
///
/// # Example
///
/// ```ignore
/// assert_eq!(bind_to_text_param(&BindValue::Boolean(true)).0.as_deref(), Some("true"));
/// assert_eq!(bind_to_text_param(&BindValue::Null).0, None);
/// ```
pub fn bind_to_text_param(v: &BindValue) -> TextParam {
    TextParam(match v {
        BindValue::Null | BindValue::CursorPlaceholder => None,
        BindValue::Integer(i) => Some(i.to_string()),
        BindValue::Float(f) => Some(f.to_string()),
        BindValue::Boolean(b) => Some(if *b { "true" } else { "false" }.to_string()),
        BindValue::String(s) => Some(s.clone()),
        BindValue::Bytes(b) => Some(format!("\\x{}", hex::encode(b))),
        BindValue::Array(items) | BindValue::Collection { items, .. } => Some(array_literal(items)),
    })
}

/// PostgreSQL array literal (`{"a","b",NULL}`) with correct escaping.
///
/// # Example
///
/// ```ignore
/// let s = array_literal(&[BindValue::String("a\"b".into()), BindValue::Null]);
/// assert_eq!(s, r#"{"a\"b",NULL}"#);
/// ```
pub fn array_literal(items: &[BindValue]) -> String {
    let mut out = String::from("{");
    for (i, it) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        match it {
            BindValue::Null => out.push_str("NULL"),
            BindValue::Integer(v) => out.push_str(&v.to_string()),
            BindValue::Float(v) => out.push_str(&v.to_string()),
            BindValue::Boolean(v) => out.push_str(if *v { "true" } else { "false" }),
            BindValue::String(s) => quote_array_elem(&mut out, s),
            BindValue::Bytes(b) => quote_array_elem(&mut out, &format!("\\x{}", hex::encode(b))),
            BindValue::Array(_) | BindValue::Collection { .. } | BindValue::CursorPlaceholder => {
                out.push_str("NULL")
            }
        }
    }
    out.push('}');
    out
}

fn quote_array_elem(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
}

/// Raw bytes of a binary-format result cell (accepts every type).
pub struct Raw<'a>(pub &'a [u8]);

impl<'a> FromSql<'a> for Raw<'a> {
    fn from_sql(_ty: &Type, raw: &'a [u8]) -> Result<Self, Box<dyn StdError + Sync + Send>> {
        Ok(Raw(raw))
    }

    fn accepts(_ty: &Type) -> bool {
        true
    }
}

fn bad(col: &str, ty: &Type, why: &str) -> Error {
    Error::Driver(format!(
        "cannot decode column '{}' of type '{}' (oid {}): {}",
        col,
        ty.name(),
        ty.oid(),
        why
    ))
}

/// Decode one non-NULL binary cell of type `ty`. `col` is only used in error messages.
///
/// # Example
///
/// ```ignore
/// let v = decode_cell("id", &Type::INT8, &42i64.to_be_bytes())?; // DbValue::Integer(42)
/// ```
pub fn decode_cell(col: &str, ty: &Type, raw: &[u8]) -> Result<DbValue, Error> {
    if let postgres::types::Kind::Array(elem) = ty.kind() {
        return decode_array(col, ty, elem, raw);
    }
    decode_scalar(col, ty, raw)
}

fn be_i16(col: &str, ty: &Type, raw: &[u8]) -> Result<i16, Error> {
    raw.try_into()
        .map(i16::from_be_bytes)
        .map_err(|_| bad(col, ty, "bad length"))
}
fn be_i32(col: &str, ty: &Type, raw: &[u8]) -> Result<i32, Error> {
    raw.try_into()
        .map(i32::from_be_bytes)
        .map_err(|_| bad(col, ty, "bad length"))
}
fn be_i64(col: &str, ty: &Type, raw: &[u8]) -> Result<i64, Error> {
    raw.try_into()
        .map(i64::from_be_bytes)
        .map_err(|_| bad(col, ty, "bad length"))
}

fn utf8(col: &str, ty: &Type, raw: &[u8]) -> Result<String, Error> {
    std::str::from_utf8(raw)
        .map(|s| s.to_string())
        .map_err(|_| bad(col, ty, "invalid UTF-8"))
}

fn decode_scalar(col: &str, ty: &Type, raw: &[u8]) -> Result<DbValue, Error> {
    let t = ty;
    match t.kind() {
        // An enum travels as its label (text); a domain as its base type.
        postgres::types::Kind::Enum(_) => return Ok(DbValue::String(utf8(col, t, raw)?)),
        postgres::types::Kind::Domain(base) => return decode_scalar(col, base, raw),
        _ => {}
    }
    if *t == Type::BOOL {
        Ok(DbValue::Boolean(raw.first().copied().unwrap_or(0) != 0))
    } else if *t == Type::INT2 {
        Ok(DbValue::Integer(i64::from(be_i16(col, t, raw)?)))
    } else if *t == Type::INT4 {
        Ok(DbValue::Integer(i64::from(be_i32(col, t, raw)?)))
    } else if *t == Type::INT8 {
        Ok(DbValue::Integer(be_i64(col, t, raw)?))
    } else if *t == Type::OID {
        Ok(DbValue::Integer(i64::from(be_i32(col, t, raw)? as u32)))
    } else if *t == Type::FLOAT4 {
        let bits = be_i32(col, t, raw)? as u32;
        Ok(DbValue::Float(f64::from(f32::from_bits(bits))))
    } else if *t == Type::FLOAT8 {
        Ok(DbValue::Float(f64::from_bits(be_i64(col, t, raw)? as u64)))
    } else if *t == Type::NUMERIC {
        Ok(DbValue::String(decode_numeric(col, t, raw)?))
    } else if *t == Type::TEXT
        || *t == Type::VARCHAR
        || *t == Type::BPCHAR
        || *t == Type::NAME
        || *t == Type::UNKNOWN
        || *t == Type::JSON
    {
        Ok(DbValue::String(utf8(col, t, raw)?))
    } else if *t == Type::CHAR {
        Ok(DbValue::String(
            raw.first()
                .map(|b| (*b as char).to_string())
                .unwrap_or_default(),
        ))
    } else if *t == Type::JSONB {
        match raw.split_first() {
            Some((1, rest)) => Ok(DbValue::String(utf8(col, t, rest)?)),
            _ => Err(bad(col, t, "unsupported jsonb version")),
        }
    } else if *t == Type::BYTEA {
        Ok(DbValue::Bytes(raw.to_vec()))
    } else if *t == Type::UUID {
        if raw.len() != 16 {
            return Err(bad(col, t, "bad length"));
        }
        let h = hex::encode(raw);
        Ok(DbValue::String(format!(
            "{}-{}-{}-{}-{}",
            &h[0..8],
            &h[8..12],
            &h[12..16],
            &h[16..20],
            &h[20..32]
        )))
    } else if *t == Type::DATE {
        let days = be_i32(col, t, raw)?;
        Ok(DbValue::String(match days {
            i32::MAX => "infinity".to_string(),
            i32::MIN => "-infinity".to_string(),
            d => format_date(i64::from(d)),
        }))
    } else if *t == Type::TIMESTAMP || *t == Type::TIMESTAMPTZ {
        let us = be_i64(col, t, raw)?;
        if us == i64::MAX {
            return Ok(DbValue::String("infinity".into()));
        }
        if us == i64::MIN {
            return Ok(DbValue::String("-infinity".into()));
        }
        let days = us.div_euclid(86_400_000_000);
        let rem = us.rem_euclid(86_400_000_000);
        let mut s = format!("{} {}", format_date(days), format_time(rem));
        if *t == Type::TIMESTAMPTZ {
            s = s.replacen(' ', "T", 1);
            s.push_str("+00:00");
        }
        Ok(DbValue::String(s))
    } else if *t == Type::TIME {
        Ok(DbValue::String(format_time(be_i64(col, t, raw)?)))
    } else if *t == Type::TIMETZ {
        // TimeTzADT: i64 local microseconds since midnight, i32 zone in seconds
        // (positive west of UTC): `12:00+03` is stored as 12:00 with zone -10800.
        if raw.len() != 12 {
            return Err(bad(col, t, "bad length"));
        }
        let us = be_i64(col, t, &raw[..8])?;
        let zone = be_i32(col, t, &raw[8..])?;
        let east = -zone;
        let mut s = format_time(us);
        let _ = write!(
            s,
            "{}{:02}{}",
            if east < 0 { "-" } else { "+" },
            east.abs() / 3600,
            if east.abs() % 3600 == 0 {
                String::new()
            } else {
                format!(":{:02}", (east.abs() % 3600) / 60)
            }
        );
        Ok(DbValue::String(s))
    } else if *t == Type::INTERVAL {
        // IntervalADT: i64 time (microseconds), i32 days, i32 months.
        if raw.len() != 16 {
            return Err(bad(col, t, "bad length"));
        }
        let time = be_i64(col, t, &raw[..8])?;
        let days = be_i32(col, t, &raw[8..12])?;
        let months = be_i32(col, t, &raw[12..])?;
        Ok(DbValue::String(format_interval(months, days, time)))
    } else if *t == Type::INET || *t == Type::CIDR {
        // Wire layout (verified against COPY … FORMAT binary): family byte, mask
        // bits byte, is_cidr byte, address length byte (4 or 16), then the address.
        if raw.len() < 4 || raw.len() != 4 + raw[3] as usize {
            return Err(bad(col, t, "bad length"));
        }
        let bits = raw[1];
        let addr = match &raw[4..] {
            a if a.len() == 4 => {
                std::net::IpAddr::from(std::net::Ipv4Addr::new(a[0], a[1], a[2], a[3]))
            }
            a if a.len() == 16 => {
                let o: [u8; 16] = a.try_into().unwrap();
                std::net::IpAddr::from(std::net::Ipv6Addr::from(o))
            }
            _ => return Err(bad(col, t, "bad address length")),
        };
        let max_bits = if addr.is_ipv4() { 32 } else { 128 };
        // `inet` omits a full-length mask, `cidr` always prints it.
        if *t == Type::INET && bits == max_bits {
            Ok(DbValue::String(addr.to_string()))
        } else {
            Ok(DbValue::String(format!("{addr}/{bits}")))
        }
    } else if *t == Type::VOID {
        // `SELECT pg_sleep(0)`, a void-returning function: an empty value, not an error.
        Ok(DbValue::Null)
    } else if t.name() == "citext" {
        // Extension type with a cluster-specific OID: text on the wire.
        Ok(DbValue::String(utf8(col, t, raw)?))
    } else {
        Err(bad(
            col,
            t,
            "unsupported type; cast it in SQL (e.g. `col::text`)",
        ))
    }
}

/// PostgreSQL `interval` text output (`IntervalStyle = postgres`, verified
/// against the server): years and months with different signs are printed as
/// total months (`-1 year 2 mons` → `-10 mons`); the singular is only for exactly 1
/// (`-1 days`); a positive part after a negative one gets an explicit `+`
/// (`-1 days +02:00:00`, `-1 mons +2 days`); a zero time is omitted unless the
/// interval is zero (`00:00:00`).
fn format_interval(months: i32, days: i32, us: i64) -> String {
    let plural = |n: i32, unit: &str| format!("{n} {unit}{}", if n == 1 { "" } else { "s" });
    let years = months / 12;
    let mons = months % 12;
    let mut parts: Vec<String> = Vec::new();
    if years != 0 && mons != 0 && (years < 0) != (mons < 0) {
        parts.push(plural(months, "mon"));
    } else {
        if years != 0 {
            parts.push(plural(years, "year"));
        }
        if mons != 0 {
            parts.push(plural(mons, "mon"));
        }
    }
    if days != 0 {
        parts.push(if days > 0 && months < 0 {
            format!("+{}", plural(days, "day"))
        } else {
            plural(days, "day")
        });
    }
    let sign = if us < 0 {
        "-"
    } else if us > 0 && (days < 0 || (days == 0 && months < 0)) {
        "+"
    } else {
        ""
    };
    let us = us.unsigned_abs();
    let mut time = format!(
        "{}{:02}:{:02}:{:02}",
        sign,
        us / 3_600_000_000,
        (us / 60_000_000) % 60,
        (us / 1_000_000) % 60
    );
    let frac = us % 1_000_000;
    if frac != 0 {
        let _ = write!(time, ".{}", format!("{frac:06}").trim_end_matches('0'));
    }
    // The time is printed when non-zero, or as the whole value of a zero interval.
    if us != 0 || parts.is_empty() {
        parts.push(time);
    }
    parts.join(" ")
}

/// Days since 2000-01-01 → `YYYY-MM-DD` (proleptic Gregorian).
fn format_date(days_since_2000: i64) -> String {
    // Howard Hinnant's civil_from_days, shifted from 1970 to 2000 (10957 days).
    let z = days_since_2000 + 10_957 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!("{:04}-{:02}-{:02}", y, m, d)
}

/// Microseconds since midnight → `HH:MM:SS[.uuuuuu]`.
fn format_time(us: i64) -> String {
    let secs = us / 1_000_000;
    let frac = us % 1_000_000;
    let mut s = format!(
        "{:02}:{:02}:{:02}",
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    );
    if frac != 0 {
        let _ = write!(s, ".{:06}", frac);
    }
    s
}

/// Binary `numeric` → decimal string without precision loss.
fn decode_numeric(col: &str, ty: &Type, raw: &[u8]) -> Result<String, Error> {
    if raw.len() < 8 {
        return Err(bad(col, ty, "bad numeric length"));
    }
    let ndigits = i16::from_be_bytes([raw[0], raw[1]]);
    if ndigits < 0 {
        return Err(bad(col, ty, "negative numeric digit count"));
    }
    let ndigits = ndigits as usize;
    let weight = i16::from_be_bytes([raw[2], raw[3]]) as i32;
    let sign = u16::from_be_bytes([raw[4], raw[5]]);
    let dscale = u16::from_be_bytes([raw[6], raw[7]]) as usize;
    match sign {
        0x0000 | 0x4000 => {} // positive / negative
        0xC000 => return Ok("NaN".into()),
        0xD000 => return Ok("Infinity".into()), // PostgreSQL 14+
        0xF000 => return Ok("-Infinity".into()),
        _ => return Err(bad(col, ty, "bad numeric sign code")),
    }
    if raw.len() < 8 + ndigits * 2 {
        return Err(bad(col, ty, "truncated numeric"));
    }
    // Base-10000 groups: every group is 0..=9999, anything else is a corrupted value.
    let digits: Vec<i32> = (0..ndigits)
        .map(|i| {
            let d = i32::from(i16::from_be_bytes([raw[8 + i * 2], raw[9 + i * 2]]));
            if (0..=9999).contains(&d) {
                Ok(d)
            } else {
                Err(bad(col, ty, "numeric digit out of range"))
            }
        })
        .collect::<Result<_, _>>()?;

    let mut int_part = String::new();
    let mut idx = 0usize;
    if weight < 0 {
        int_part.push('0');
    } else {
        for w in (0..=weight).rev() {
            let _ = w;
            let d = digits.get(idx).copied().unwrap_or(0);
            idx += 1;
            if int_part.is_empty() {
                let _ = write!(int_part, "{}", d);
            } else {
                let _ = write!(int_part, "{:04}", d);
            }
        }
    }
    let mut frac = String::new();
    if dscale > 0 {
        // Leading zero groups when weight < -1.
        let mut w = weight + 1;
        while w < 0 {
            frac.push_str("0000");
            w += 1;
        }
        while idx < digits.len() {
            let _ = write!(frac, "{:04}", digits[idx]);
            idx += 1;
        }
        while frac.len() < dscale {
            frac.push('0');
        }
        frac.truncate(dscale);
    }
    let mut s = String::new();
    if sign == 0x4000 {
        s.push('-');
    }
    s.push_str(&int_part);
    if dscale > 0 {
        s.push('.');
        s.push_str(&frac);
    }
    Ok(s)
}

fn decode_array(col: &str, ty: &Type, elem: &Type, raw: &[u8]) -> Result<DbValue, Error> {
    if raw.len() < 12 {
        return Err(bad(col, ty, "bad array header"));
    }
    let ndim = be_i32(col, ty, &raw[0..4])?;
    if ndim == 0 {
        return Ok(DbValue::Array(Vec::new()));
    }
    if ndim != 1 {
        return Err(bad(col, ty, "multi-dimensional arrays are not supported"));
    }
    if raw.len() < 20 {
        return Err(bad(col, ty, "bad array header"));
    }
    let len = be_i32(col, ty, &raw[12..16])?;
    if len < 0 {
        return Err(bad(col, ty, "negative array length"));
    }
    let len = len as usize;
    // Header: ndim, hasnull, element OID, dim, lbound — 20 bytes, then the
    // elements. There is no null bitmap on the wire (it exists only in the
    // in-memory ArrayType): a NULL element is the length -1 (`array_send`,
    // postgres-protocol `array_from_sql`).
    let mut pos: usize = 20;
    // Every element carries a 4-byte length: a count the buffer cannot hold is
    // a corrupted header, refused before any allocation is sized from it.
    let min_bytes = len
        .checked_mul(4)
        .ok_or_else(|| bad(col, ty, "bad array length"))?;
    if pos.checked_add(min_bytes).is_none_or(|end| end > raw.len()) {
        return Err(bad(col, ty, "truncated array"));
    }
    let mut out = Vec::with_capacity(len);
    for _ in 0..len {
        let l = be_i32(
            col,
            ty,
            raw.get(pos..pos + 4)
                .ok_or_else(|| bad(col, ty, "truncated array"))?,
        )?;
        pos += 4;
        match l {
            -1 => out.push(DbValue::Null),
            0.. => {
                let cell = raw
                    .get(pos..pos + l as usize)
                    .ok_or_else(|| bad(col, ty, "truncated array"))?;
                pos += l as usize;
                out.push(decode_scalar(col, elem, cell)?);
            }
            _ => return Err(bad(col, ty, "negative array element length")),
        }
    }
    Ok(DbValue::Array(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_params() {
        assert_eq!(
            bind_to_text_param(&BindValue::Integer(-5)).0.as_deref(),
            Some("-5")
        );
        assert_eq!(bind_to_text_param(&BindValue::Null).0, None);
        assert_eq!(
            bind_to_text_param(&BindValue::Bytes(vec![0xde, 0xad]))
                .0
                .as_deref(),
            Some("\\xdead")
        );
    }

    #[test]
    fn array_literals_escape() {
        let s = array_literal(&[
            BindValue::String("a\"b".into()),
            BindValue::Null,
            BindValue::Integer(3),
        ]);
        assert_eq!(s, "{\"a\\\"b\",NULL,3}");
    }

    #[test]
    fn void_is_null() {
        assert!(matches!(
            decode_cell("pg_sleep", &Type::VOID, &[]).unwrap(),
            DbValue::Null
        ));
    }

    #[test]
    fn dates() {
        assert_eq!(format_date(0), "2000-01-01");
        assert_eq!(format_date(366), "2001-01-01");
        assert_eq!(format_date(-1), "1999-12-31");
        assert_eq!(format_time(3_661_000_500), "01:01:01.000500");
    }

    #[test]
    fn numeric_decoding() {
        // 12345.678 : ndigits=3 weight=1 sign=0 dscale=3 digits [1, 2345, 6780]
        let mut raw = Vec::new();
        for v in [3i16, 1, 0, 3, 1, 2345, 6780] {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(
            decode_numeric("n", &Type::NUMERIC, &raw).unwrap(),
            "12345.678"
        );
        // 0.05 : ndigits=1 weight=-1 dscale=2 digits [500]
        let mut raw = Vec::new();
        for v in [1i16, -1, 0, 2, 500] {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        assert_eq!(decode_numeric("n", &Type::NUMERIC, &raw).unwrap(), "0.05");
    }

    #[test]
    fn corrupted_numeric_headers_are_refused() {
        // ndigits = -1 (0xFFFF)
        let raw = [0xFFu8, 0xFF, 0, 0, 0, 0, 0, 0];
        assert!(decode_numeric("n", &Type::NUMERIC, &raw).is_err());
        // ndigits = 30000 with no digits behind: truncated, never an allocation by the count
        let raw = [0x75u8, 0x30, 0, 0, 0, 0, 0, 0];
        assert!(decode_numeric("n", &Type::NUMERIC, &raw).is_err());
        // one digit group outside 0..=9999 is not a number, whatever the bytes look like
        for d in [-1i16, 10000, 32767] {
            let mut raw = Vec::new();
            for v in [1i16, 0, 0, 0, d] {
                raw.extend_from_slice(&v.to_be_bytes());
            }
            assert!(decode_numeric("n", &Type::NUMERIC, &raw).is_err(), "{d}");
        }
    }

    #[test]
    fn corrupted_array_headers_are_refused() {
        let elem = Type::INT4;
        // ndim=1, hasnull=0, elemtype=23, dim=2_000_000_000, lbound=0
        let mut raw = Vec::new();
        for v in [1i32, 0, 23, 2_000_000_000, 0] {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        assert!(decode_array("a", &Type::INT4_ARRAY, &elem, &raw).is_err());
        // dim = -1
        let mut raw = Vec::new();
        for v in [1i32, 0, 23, -1, 0] {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        assert!(decode_array("a", &Type::INT4_ARRAY, &elem, &raw).is_err());
        // dim = i32::MAX: elements × 4 bytes must not overflow into "fits the buffer"
        let mut raw = Vec::new();
        for v in [1i32, 0, 23, i32::MAX, 0] {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        assert!(decode_array("a", &Type::INT4_ARRAY, &elem, &raw).is_err());
        // ndim = 2: multi-dimensional arrays are refused by contract
        let mut raw = Vec::new();
        for v in [2i32, 0, 23, 1, 1, 1, 1] {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        assert!(decode_array("a", &Type::INT4_ARRAY, &elem, &raw).is_err());
        // ndim = 0: an empty array is an empty list
        let raw: Vec<u8> = [0i32, 0, 23].iter().flat_map(|v| v.to_be_bytes()).collect();
        assert!(matches!(
            decode_array("a", &Type::INT4_ARRAY, &elem, &raw),
            Ok(DbValue::Array(v)) if v.is_empty()
        ));
    }

    #[test]
    fn enum_domain_timetz_interval_inet_citext_decode() {
        use postgres::types::Kind;
        let mood = Type::new(
            "mood".into(),
            20224,
            Kind::Enum(vec!["sad".into(), "ok".into()]),
            "public".into(),
        );
        assert_eq!(
            decode_cell("m", &mood, b"ok").unwrap(),
            DbValue::String("ok".into())
        );
        let dom = Type::new(
            "posint".into(),
            20225,
            Kind::Domain(Type::INT4),
            "public".into(),
        );
        assert_eq!(
            decode_cell("d", &dom, &42i32.to_be_bytes()).unwrap(),
            DbValue::Integer(42)
        );
        // Byte strings copied from `COPY (SELECT …) TO STDOUT (FORMAT binary)`.
        let tz: [u8; 12] = [
            0, 0, 0, 0x0a, 0x0e, 0xeb, 0xb0, 0x00, 0xff, 0xff, 0xd5, 0xd0,
        ];
        assert_eq!(
            decode_cell("t", &Type::TIMETZ, &tz).unwrap(),
            DbValue::String("12:00:00+03".into())
        );
        let iv = |time: i64, days: i32, months: i32| -> Vec<u8> {
            let mut v = time.to_be_bytes().to_vec();
            v.extend_from_slice(&days.to_be_bytes());
            v.extend_from_slice(&months.to_be_bytes());
            v
        };
        for (raw, text) in [
            (iv(7_200_000_000, 1, 0), "1 day 02:00:00"),
            (iv(14_706_700_000, 3, 14), "1 year 2 mons 3 days 04:05:06.7"),
            (iv(-2_500_000, 0, 0), "-00:00:02.5"),
            (iv(0, -365, 24), "2 years -365 days"),
            (iv(0, 0, 0), "00:00:00"),
            // sign rules (all compared with `SELECT …::interval::text`)
            (iv(10_800_000_000, 2, -1), "-1 mons +2 days 03:00:00"),
            (iv(90_000_000_000, -2, 3), "3 mons -2 days +25:00:00"),
            (iv(10_800_000_000, 0, -12), "-1 years +03:00:00"),
            (iv(0, 0, -10), "-10 mons"),
            (iv(0, 0, 10), "10 mons"),
            (iv(7_200_000_000, -1, 0), "-1 days +02:00:00"),
        ] {
            assert_eq!(
                decode_cell("i", &Type::INTERVAL, &raw).unwrap(),
                DbValue::String(text.into()),
                "{text}"
            );
        }
        // |i64::MIN| microseconds is a valid interval (the regression tests have
        // it); `abs()` would overflow. Text compared with the server.
        assert_eq!(
            decode_cell("i", &Type::INTERVAL, &iv(i64::MIN, 0, 0)).unwrap(),
            DbValue::String("-2562047788:00:54.775808".into())
        );
        assert!(decode_cell("i", &Type::INTERVAL, &iv(0, 0, 0)[..15]).is_err());
        let inet = |hdr: [u8; 4], addr: &[u8]| -> Vec<u8> {
            let mut v = hdr.to_vec();
            v.extend_from_slice(addr);
            v
        };
        assert_eq!(
            decode_cell("n", &Type::INET, &inet([2, 24, 0, 4], &[10, 0, 0, 1])).unwrap(),
            DbValue::String("10.0.0.1/24".into())
        );
        assert_eq!(
            decode_cell(
                "n",
                &Type::INET,
                &inet(
                    [3, 128, 0, 16],
                    &[0x20, 1, 0x0d, 0xb8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]
                )
            )
            .unwrap(),
            DbValue::String("2001:db8::1".into()) // full mask omitted for inet
        );
        assert_eq!(
            decode_cell("n", &Type::CIDR, &inet([2, 24, 1, 4], &[192, 168, 0, 0])).unwrap(),
            DbValue::String("192.168.0.0/24".into())
        );
        assert!(decode_cell("n", &Type::INET, &inet([2, 24, 0, 4], &[10, 0, 0])).is_err());
        let citext = Type::new("citext".into(), 20235, Kind::Simple, "public".into());
        assert_eq!(
            decode_cell("c", &citext, "École".as_bytes()).unwrap(),
            DbValue::String("École".into())
        );
    }

    #[test]
    fn array_element_length_minus_one_is_null_below_is_corruption() {
        let elem = Type::INT4;
        let header: Vec<u8> = [1i32, 0, 23, 2, 0]
            .iter()
            .flat_map(|v| v.to_be_bytes())
            .collect();
        // {NULL, 7}
        let mut raw = header.clone();
        raw.extend_from_slice(&(-1i32).to_be_bytes());
        raw.extend_from_slice(&4i32.to_be_bytes());
        raw.extend_from_slice(&7i32.to_be_bytes());
        assert!(matches!(
            decode_array("a", &Type::INT4_ARRAY, &elem, &raw),
            Ok(DbValue::Array(v)) if v == vec![DbValue::Null, DbValue::Integer(7)]
        ));
        // an element length of -2 is not NULL: the value is corrupted
        let mut raw = header;
        raw.extend_from_slice(&(-2i32).to_be_bytes());
        assert!(decode_array("a", &Type::INT4_ARRAY, &elem, &raw).is_err());
    }

    #[test]
    fn numeric_special_values() {
        // ndigits=0 weight=0 dscale=0 + the sign code
        let raw = |sign: u16| -> Vec<u8> {
            [0u16, 0, sign, 0]
                .iter()
                .flat_map(|v| v.to_be_bytes())
                .collect()
        };
        assert_eq!(
            decode_numeric("n", &Type::NUMERIC, &raw(0xC000)).unwrap(),
            "NaN"
        );
        assert_eq!(
            decode_numeric("n", &Type::NUMERIC, &raw(0xD000)).unwrap(),
            "Infinity"
        );
        assert_eq!(
            decode_numeric("n", &Type::NUMERIC, &raw(0xF000)).unwrap(),
            "-Infinity"
        );
        assert!(decode_numeric("n", &Type::NUMERIC, &raw(0xE000)).is_err());
    }

    #[test]
    fn array_with_null_elements() {
        // int4[] '{1,NULL,3}' as `COPY (SELECT …) TO STDOUT (FORMAT binary)` sends
        // it: ndim=1, hasnull=1, oid=23, dim=3, lbound=1, then the elements — no
        // bitmap; NULL is the element length -1.
        let mut raw = Vec::new();
        for v in [1i32, 1, 23, 3, 1] {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        for v in [4i32, 1, -1, 4, 3] {
            raw.extend_from_slice(&v.to_be_bytes());
        }
        let v = decode_array("c", &Type::INT4_ARRAY, &Type::INT4, &raw).unwrap();
        assert_eq!(
            v,
            DbValue::Array(vec![
                DbValue::Integer(1),
                DbValue::Null,
                DbValue::Integer(3)
            ])
        );
    }

    #[test]
    fn scalars() {
        assert_eq!(
            decode_cell("c", &Type::INT4, &7i32.to_be_bytes()).unwrap(),
            DbValue::Integer(7)
        );
        assert_eq!(
            decode_cell("c", &Type::BOOL, &[1]).unwrap(),
            DbValue::Boolean(true)
        );
    }
}
