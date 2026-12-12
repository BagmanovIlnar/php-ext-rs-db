# rs_database_connect

Synchronous PHP 8.2–8.6 extension (Rust / `ext-php-rs`) for **Oracle** and **PostgreSQL**:

| Class | Role |
| --- | --- |
| `RsDataBaseConnect` | Lease of a physical connection, process-local persistent pool, transactions |
| `RsDataBasePrepare` | SQL, binds, execute, fetch |
| `RsDataBaseBind` | One bind parameter (optional IN/OUT by reference) |
| `RsDataBaseCursor` | OUT REF CURSOR / refcursor result |

API mirrors capabilities of a Kernel `DataBase/Query` layer without depending on Kernel classes.

Design plan: [`RS_DATABASE_CONNECT_PLAN_RUST_HEARTBEAT.md`](RS_DATABASE_CONNECT_PLAN_RUST_HEARTBEAT.md).

## Features

- Named binds (`:id` / `id`), SQL lexer (not regex) with parse cache
- Persistent pool **per PHP process** (same model as `oci_pconnect` / `pg_pconnect`)
- Nested transactions via savepoints; PostgreSQL statement savepoints for Oracle-like error isolation
- PostgreSQL anonymous blocks with IN/OUT via transactional `set_config` + generated `DO`
- Password never appears in diagnostics (`***` in addresses / errors)
- No background heartbeat threads by default

## Requirements

| Component | Notes |
| --- | --- |
| PHP | 8.2–8.6 **NTS** and **ZTS** (separate binaries; match `php -i` Thread Safety) |
| Rust | 1.75+ (CI uses stable) |
| OpenSSL | For PostgreSQL TLS (`postgres-openssl`) |
| Oracle Instant Client | Runtime dependency for OCI DSN (`oci8://…`); not required to *load* the extension |

## Prebuilt releases

GitHub Releases (`v*`) attach archives (both drivers included):

- Linux/macOS: `rs_database_connect-<ver>-<os>-<arch>-php<x.y>-{nts|zts}.tar.gz`
- Windows: `rs_database_connect-<ver>-windows-x86_64-php<x.y>-{nts|zts}.zip`

Inside: `rs_database_connect.so` / `.dylib` / `.dll`, ini snippet, stub, `INSTALL.txt`.

## Build

```bash
export PHP_CONFIG="$(which php-config)"   # must match target PHP
# default features = postgres + oracle
cargo build --release
# or explicit:
cargo build --release --features postgres,oracle
# several LLVMs installed? keep libclang and `clang` on the same version:
#   eval "$(scripts/pin-clang.sh)"
```

Artifact (macOS): `target/release/librs_database_connect.dylib`  
Artifact (Linux): `target/release/librs_database_connect.so`

Install:

```bash
# copy into extension_dir, then enable
extension=rs_database_connect
```

Recommended production INI (see plan §4):

```ini
extension=rs_database_connect
zend.exception_ignore_args=On
rs_database_connect.max_connections_per_process=2
rs_database_connect.idle_validate_ms=60000
rs_database_connect.session_reset=1
rs_database_connect.lob_max_bytes=16777216
rs_database_connect.stmt_cache_size=20
```

`session_reset` runs when a persistent connection is returned to the pool: `0` = nothing, `1` = PostgreSQL `DISCARD ALL` / Oracle `DBMS_SESSION.RESET_PACKAGE`, `2` = soft (keep prepared statements), `3` = **close the connection instead of pooling it**. Oracle's `1` clears PL/SQL package state but *not* `ALTER SESSION`, `CURRENT_SCHEMA`, NLS parameters, roles or application context — if your code changes session state and must not leak it to the next request, use `3` (or set the state at the start of every request). `stmt_cache_size=0` disables the server-side statement cache.

**SAPI:** NTS (PHP-FPM) and ZTS (e.g. Apache worker). Use the matching archive; NTS/ZTS binaries are not interchangeable. On ZTS, exhausted pools wait up to `pool_wait_timeout_ms` (FIFO).

**Why one binary per PHP minor:** the Zend module API changes with every minor (`ZEND_MODULE_API_NO`: 8.2 → 20220829, 8.3 → 20230831, 8.4 → 20240924, 8.5 → 20250925, 8.6 → 20261112); PHP refuses an extension built for another API number, and `ext-php-rs` generates bindings from the installed PHP headers. One source, one matrix (`release.yml`); dropping ZTS halves it.

**Runtime:** OpenSSL for PostgreSQL TLS; Oracle Instant Client on `PATH` / `LD_LIBRARY_PATH` for OCI.

## DSN

```text
oci8://user:password@host:port/service:pooled
oci8://user:password@host:port/service:dedicated
pg://user:password@host:port/database
```

Query parameters (unknown or repeated keys are errors): `connect_timeout_ms`, `call_timeout_ms`, `keepalive_s`, `protocol`, `sslmode`, `sslrootcert`, `application_name`, `statement_rollback`, `column_case`, `access_mode` (`ro` = every transaction on this connection is read-only: PostgreSQL `default_transaction_read_only=on`, Oracle `SET TRANSACTION READ ONLY`; the basis for primary/replica routing — pick the DSN per request). Values are taken literally.

Percent-encode special characters in user/password (`@` → `%40`, `:` → `%3A`); non-ASCII credentials must be percent-encoded UTF-8 (`пароль` → `%D0%BF...`).

## Quick example

```php
$db = RsDataBaseConnect::getInstance('pg://DEV:secret@127.0.0.1:5432/DEV', true);

$q = $db->prepare('SELECT id, name FROM organisation WHERE active = :active');
$q->bindValue('active', true, -1, RsDataBasePrepare::BOOLEAN);

if (!$q->execute()) {
    throw new RsDataBaseException($q->getErrorMessage());
}

$rows = $q->fetchAllRows();
$db->close();
```

IDE stubs: [`stubs/rs_database_connect.stub.php`](stubs/rs_database_connect.stub.php).

## Diagnostics, errors, transactions

```php
$db = RsDataBaseConnect::getInstance('pg://u:p@127.0.0.1:5432/db');

// transaction guard: commit on return, rollBack() on exception (re-thrown) or `false`
$db->transaction(function () use ($db) { $db->prepare('UPDATE t SET a = 1')->execute(); });

// named savepoints (independent of the beginTransaction() nesting level)
$db->beginTransaction(); $db->savepoint('sp1'); $db->rollBackTo('sp1'); $db->releaseSavepoint('sp1'); $db->commit();

// classified errors: kind (connection|authentication|timeout|transaction|constraint|syntax|bind|type_conversion|sql|internal),
// code (SQLSTATE / ORA-xxxxx), retryable, connection_lost, transaction_aborted — no text parsing needed
try { $db->prepare('INSERT INTO t VALUES (1)')->execute(); }
catch (RsDataBaseException $e) { var_dump($db->getErrorInfo()); }

// process-wide counters (connects, reconnects, failed rollbacks/resets, slots removed, waits, timeouts, queries, rows, time)
print_r(RsDataBaseConnect::getPoolStats());   // also in phpinfo(); RsDataBaseConnect::resetPoolStats() zeroes them
```

Panics inside the extension are reported as `Internal error (panic)` with the details on stderr (php-fpm error log), never in the exception message. A panic inside a driver operation closes that connection instead of pooling it again.

## Large results and LOBs

```php
// Streaming SELECT: rows are pulled from the server in batches as you fetch them,
// so a million-row result never lives in memory as a whole (bug.md §9, §11.1).
$q = $db->prepare('SELECT id, body FROM big_table WHERE id > :from');
$q->bindValue(':from', 0);
$q->executeStreaming(1000);                  // batch size
while (($row = $q->fetchRow()) !== null) { process($row); }
// fetchRows($n) and fetchAllRows() keep pulling across batch boundaries;
// free(), re-executing or closing the connection ends the stream.

// LOBs in chunks (bug.md §5.3, §11.5): PostgreSQL large objects (oid columns),
// Oracle CLOB / NCLOB / BLOB. Writable with SELECT ... FOR UPDATE in a transaction.
$lob = $db->prepare('SELECT document FROM docs WHERE id = :id')->bindValue(':id', 7)->fetchLobStream('document');
while (($chunk = $lob->read(65536)) !== null) { echo $chunk; }   // null at the end
$lob->getSize(); $lob->eof(); $lob->seek(0); $lob->readAll(); $lob->write($data); $lob->close();
```

Oracle collections are bound natively as nested tables / VARRAYs when `setTdo()` / the `tdo` argument names an Oracle object type (e.g. `'RSDB.NUMBER_TAB_T'`); legacy `D_CL_ID` / `D_CL_STR` names without such a type keep the VARCHAR2 comma list. `TABLE(:ids)` works in SQL; OUT / IN OUT collections are not supported by the `oracle` crate.

## Tests

Self-contained (only Docker required; runs PostgreSQL 16 + Oracle 23ai Free + the full suite):

```bash
cd docker/test
./run.sh          # unit + smoke (pg, oci8) + PHPT against both databases
# memory leaks (valgrind, Zend allocator off): fails on definitely-lost blocks from the extension
docker compose run --rm --no-deps -T test bash docker/test/leak-check.sh
# ZTS: PHP --enable-zts from source + `parallel` threads — 30 threads on a 4-slot pool (FIFO
# waits, no exhaustion), several DSNs, thread death mid-transaction, reconnect after a server kill,
# wait timeouts, PHPT suite (builds the image from source, ~10 min the first time):
docker compose up -d postgres
docker compose run --rm --no-deps -T test-zts bash docker/zts/stress.sh
```

Without Docker (needs local PHP + Rust):

```bash
cargo test --workspace --all-features        # unit + robustness (fuzz-like DSN/tokenizer) tests
# PHPT (requires built extension + DSN env):
# RSDB_DSN='pg://…' php run-tests.php -n -d extension=/path/to/librs_database_connect.so tests/phpt
```

## Docker / CI

- `docker/test/` — one-command test environment: PostgreSQL + Oracle containers and a test image
- `docker/web/` — nginx + php-fpm playground: PHP 8.2–8.6, NTS **and** ZTS, one test page everywhere,
  with runnable query examples (edit SQL + binds, press a button, the card shows the same query
  as PHP code; `docker/web/public/examples.php`)
  (`docker/web/up.sh` → http://localhost:8085/php8_3/, ZTS: `/php8_3_zts/`)
- `docker/zts/` — ZTS test image (`Dockerfile` + `stress.sh`)
- `scripts/build.sh` — the single build/package script used by CI and releases (`PHP_VERSION`, `PHP_TS`, `TARGET_OS`, `TARGET_ARCH`, `DATABASE_FEATURES`): build → load in PHP → `ldd`/`otool -L` dependency list (`DEPS.txt`) → archive + SHA-256
- `.github/workflows/ci.yml` — `fmt`, `clippy -D warnings`, `cargo test --workspace`, feature combinations (postgres / oracle / both / none); PHP 8.2+8.6 × NTS/ZTS × Linux/macOS/Windows build; PostgreSQL smoke; **Oracle + PostgreSQL docker stack** (same as `run.sh`)
- `.github/workflows/nightly.yml` — full docker stack, ZTS stress and a valgrind leak check (`docker/test/leak-check.sh`) on schedule
- `.github/workflows/release.yml` — full 8.2–8.6 matrix via `scripts/build.sh`

## Supported PostgreSQL types

| PostgreSQL type | PHP value |
| --- | --- |
| `bool` | `bool` |
| `smallint`/`int`/`bigint`/`oid` | `int` |
| `real`/`double precision` | `float` |
| `numeric` | `string` (exact text, no precision loss) |
| `text`/`varchar`/`bpchar`/`name`/`"char"`/`json`/`jsonb` | `string` |
| `bytea` | `string` (raw bytes) |
| `uuid` | `string` |
| `date` | `string` `YYYY-MM-DD`; `infinity` / `-infinity` verbatim |
| `timestamp` | `string` `YYYY-MM-DD HH:MM:SS[.ffffff]` (server time zone, no zone); `infinity` / `-infinity` verbatim |
| `timestamptz` | `string` `YYYY-MM-DDTHH:MM:SS[.ffffff]+00:00` (always UTC, the binary format is UTC) |
| `time` | `string` `HH:MM:SS[.ffffff]` |
| one-dimensional arrays of the above (incl. NULL elements) | `array` (1-based, `NULL` for SQL NULL) |
| anything else (`timetz`, `interval`, multi-dimensional arrays, composite, range, `inet`, `xml`, `bit`, hstore) | only with an explicit `::text` cast, else a `TypeConversion` error |

Oracle: `NUMBER` → `int` when integral, else `string` (exact); `BINARY_FLOAT/DOUBLE` → `float`; `DATE`/timestamps → `string`; `CLOB`/`BLOB` → `string` (up to `lob_max_bytes`); `REF CURSOR` OUT → materialized result set; collections see Limitations.

## Limitations

- Oracle: OUT / IN OUT collections are not supported (the `oracle` crate cannot bind object types OUT); IN collections are native when the TDO names an Oracle type.
- `RsDataBaseLob` is an object with `read()` / `write()` / `seek()` / `eof()`, not a PHP stream resource.
- `sslmode=verify-ca` / `verify-full` need a CA (`sslrootcert` or the system store).
- `fork()`: NTS only (ZTS + fork is unsafe in PHP itself). A child reconnects transparently on first use; a transaction opened before the fork cannot continue in the child (`RsDataBaseConnectionException`).
- `parse_cache_max_bytes` is a soft limit (entry size is estimated: SQL strings + a flat per-item cost).
- `session_reset=1` does not undo Oracle `ALTER SESSION` / NLS / `CURRENT_SCHEMA` changes — use `session_reset=3` for strict isolation.
- While a stream or LOB is open, any other statement on the same connection ends it first.

## License

MIT — see [LICENSE](LICENSE).
