//! Fuzz-like robustness (bug.md §3.4, §7.2): deterministic pseudo-random inputs
//! must never panic the DSN parser or the SQL tokenizer. Runs on stable in
//! `cargo test`; for coverage-guided fuzzing wrap the same two functions in
//! cargo-fuzz targets.

use rs_db_core::dsn::{DriverKind, Dsn};
use rs_db_core::sql::tokenizer::ParsedSql;

/// xorshift64* — no dependency, reproducible.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const TOKENS: &[&str] = &[
    "pg",
    "oci8",
    "://",
    ":",
    "@",
    "/",
    "?",
    "&",
    "=",
    "[",
    "]",
    "%",
    "%41",
    "%FF",
    "u",
    "p",
    "h",
    "5432",
    "db",
    "sslmode",
    "prefer",
    "verify-full",
    "'",
    "\"",
    " ",
    "\\",
    "::",
    "$tag$",
    "/*",
    "*/",
    "--",
    "\n",
    "E'",
    "q'[",
    "]",
    "é",
    "🦀",
    "a",
    "1",
    "RETURNING",
    "INTO",
    "$1",
    "-",
    "*",
    "(",
    ")",
    ";",
    "SELECT",
    "FROM",
    "\0",
    " ",
];

fn random_input(rng: &mut Rng, max_tokens: usize) -> String {
    let n = rng.below(max_tokens) + 1;
    let mut s = String::new();
    for _ in 0..n {
        s.push_str(TOKENS[rng.below(TOKENS.len())]);
    }
    s
}

fn mutate(rng: &mut Rng, seed: &str) -> String {
    let mut bytes = seed.as_bytes().to_vec();
    for _ in 0..=rng.below(3) {
        if bytes.is_empty() {
            bytes.push(b'x');
            continue;
        }
        let i = rng.below(bytes.len());
        match rng.below(4) {
            0 => {
                bytes.remove(i);
            }
            1 => bytes.insert(i, TOKENS[rng.below(TOKENS.len())].as_bytes()[0]),
            2 => bytes.insert(i, bytes[i]),
            _ => bytes[i] = b"abc:/@?'\"$*["[rng.below(11)],
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

const DSN_SEEDS: &[&str] = &[
    "pg://u:p@h:5432/db?sslmode=require",
    "pg://u:p@[::1]:5432/db?application_name=x&statement_rollback=off",
    "oci8://u:p@h:1521/SVC:pooled?protocol=tcps",
    "oci8://u:p@h:1521/SVC:dedicated",
];
const SQL_SEEDS: &[&str] = &[
    "SELECT :a, ':b', E'c\\'d', $t$ :e $t$ FROM t WHERE x = :a",
    "BEGIN :x := :y; INSERT INTO t VALUES (:z) RETURNING id INTO :id; END;",
    "/* c /* nested :n */ */ SELECT 1::int, q'[it's :q]' FROM dual",
    "UPDATE t SET a = :a WHERE id = :id; SELECT :a",
];

#[test]
fn dsn_parser_never_panics_on_random_input() {
    let mut rng = Rng(0x5eed_1234);
    for _ in 0..20_000 {
        let s = random_input(&mut rng, 14);
        let _ = Dsn::parse(&s);
    }
}

#[test]
fn tokenizer_never_panics_on_random_input() {
    let mut rng = Rng(0x5eed_5678);
    for _ in 0..20_000 {
        let s = random_input(&mut rng, 24);
        for d in [DriverKind::Pg, DriverKind::Oci8] {
            let p = ParsedSql::parse(d, &s);
            if d == DriverKind::Pg {
                // `$n` indices start at 1 and never exceed the number of
                // occurrences (repeated names share one index).
                for (i, ph) in p.placeholders.iter().enumerate() {
                    assert!((1..=i + 1).contains(&ph.pg_index), "sql: {s:?}");
                }
            }
        }
    }
}

#[test]
fn mutated_valid_inputs_never_panic() {
    let mut rng = Rng(0xabad_1dea);
    for i in 0..20_000 {
        let m = mutate(&mut rng, DSN_SEEDS[i % DSN_SEEDS.len()]);
        let _ = Dsn::parse(&m);
        let m = mutate(&mut rng, SQL_SEEDS[i % SQL_SEEDS.len()]);
        for d in [DriverKind::Pg, DriverKind::Oci8] {
            let _ = ParsedSql::parse(d, &m);
        }
    }
}

#[test]
fn valid_seeds_still_parse() {
    for s in DSN_SEEDS {
        Dsn::parse(s).unwrap_or_else(|e| panic!("{s}: {e}"));
    }
    for s in SQL_SEEDS {
        for d in [DriverKind::Pg, DriverKind::Oci8] {
            let p = ParsedSql::parse(d, s);
            assert_ne!(
                p.kind,
                rs_db_core::sql::tokenizer::QueryKind::Rejected,
                "{s}"
            );
        }
    }
}
