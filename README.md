# rs_database_connect

**[English](README.md) · [Русский](README.ru.md)**

Synchronous PHP 8.2–8.6 extension (Rust, `ext-php-rs`) for **Oracle** and **PostgreSQL**:
a persistent connection pool per PHP process, named binds, nested transactions with
savepoints, streaming of large results and LOBs, classified errors — without background
threads or dependencies on any framework.

| Class | Role |
| --- | --- |
| `RsDataBaseConnect` | Connection lease from the process pool (`getInstance()`), transactions and savepoints, pool statistics, error info |
| `RsDataBasePrepare` | SQL, binds, `execute()` / `executeStreaming()`, fetch, LOB streaming (`fetchLobStream()`) |
| `RsDataBaseBind` | One bind parameter created with `createBind()` (fluent alternative to `bind()` / `bindValue()`) |
| `RsDataBaseCursor` | Result of an OUT `REF CURSOR` / `refcursor` bind |
| `RsDataBaseLob` | Chunked read / write of PostgreSQL large objects and Oracle `CLOB` / `NCLOB` / `BLOB` |
| `RsDataBaseException` ← `RsDataBaseConnectionException`, `RsDataBasePoolExhaustedException`, `RsDataBasePoolTimeoutException` | Errors; `getErrorInfo()` returns the class (`kind`, `code`, `retryable`, `connection_lost`, `transaction_aborted`) |

The API mirrors the capabilities of a Kernel `DataBase/Query` layer without depending on
Kernel classes. IDE stubs: [`stubs/rs_database_connect.stub.php`](stubs/rs_database_connect.stub.php).
Design plan (Russian): [`RS_DATABASE_CONNECT_PLAN_RUST_HEARTBEAT.md`](RS_DATABASE_CONNECT_PLAN_RUST_HEARTBEAT.md).
Detailed, runnable examples (connections, binds, transactions, streaming, errors, per-driver notes) — in the
[repository wiki](https://github.com/BagmanovIlnar/php-ext-rs-db/wiki) (sources: [`wiki/`](wiki/)).

## Features

- Named binds (`:id` / `id`), IN by value, IN/OUT by reference, REF CURSOR, arrays (PostgreSQL) and collections (Oracle)
- SQL lexer (not regex) with a parse cache; PL/SQL blocks and PostgreSQL anonymous blocks with OUT parameters
- Persistent pool **per PHP process** (the `oci_pconnect` / `pg_pconnect` model): lazy growth, idle validation, transparent reconnect, FIFO waits on ZTS
- Nested transactions via savepoints; PostgreSQL statement savepoints for Oracle-like error isolation; `transaction()` guard with automatic commit / rollback
- `executeStreaming()`: large result sets are fetched from the server in batches; LOBs are read and written in chunks
- Streaming of `access_mode=ro` connections (read-only transactions) — the basis for primary/replica routing
- Classified errors and process-wide metrics (`getPoolStats()`, `phpinfo()`)
- Password never appears in diagnostics (`***` in addresses / error messages)
- `fork()` safe on NTS (the child reconnects); panics inside the extension never kill the request

## Requirements

| Component | Notes |
| --- | --- |
| PHP | 8.2–8.6, **NTS** and **ZTS** (separate binaries; match `php -i` → *Thread Safety*) |
| Rust | **1.95+** (CI and releases use stable) — only to build from source |
| OpenSSL | Runtime dependency for PostgreSQL TLS (`libssl` / `libcrypto`) |
| Oracle Instant Client | Runtime dependency for `oci8://` DSNs (`libclntsh` is loaded by ODPI-C); not required to *load* the extension |
| clang / libclang | Build time only (`bindgen` reads the PHP headers) |

## Installation

### 1. Prebuilt binaries (recommended)

GitHub Releases (`v*`) attach archives for every PHP minor, NTS and ZTS, both drivers included:

- Linux / macOS: `rs_database_connect-<ver>-<os>-<arch>-php<x.y>-{nts|zts}.tar.gz` (`os` = `linux` | `macos`, `arch` = `x86_64` | `aarch64`)
- Windows: `rs_database_connect-<ver>-windows-x86_64-php<x.y>-{nts|zts}.zip`

Archive contents: `rs_database_connect.so` / `.dylib` / `.dll` (Windows: also `php_rs_database_connect.dll`), `rs_database_connect.ini`
(Windows: `php.ini.snippet`), the IDE stub, `DEPS.txt` (dynamic dependencies), `INSTALL.txt`; `<archive>.sha256` next to it.

```bash
# 1. Pick the archive for your PHP: version and thread safety must match exactly
php -i | grep -E "^PHP Version|Thread Safety|extension_dir"
# PHP Version => 8.3.14   Thread Safety => disabled   →  php8.3-nts   (enabled → php8.3-zts)

# 2. Linux: copy the binary into extension_dir (PHP looks for <name>.so on every Unix)
tar -xzf rs_database_connect-v*-linux-x86_64-php8.3-nts.tar.gz
sudo install rs_database_connect/rs_database_connect.so "$(php-config --extension-dir)/rs_database_connect.so"

# 2. macOS: the archive has a .dylib, install it as .so
sudo install rs_database_connect/rs_database_connect.dylib "$(php-config --extension-dir)/rs_database_connect.so"

# 2. Windows: extract php_rs_database_connect.dll into extension_dir (C:\php\ext)
#    and load it as extension=rs_database_connect (PHP adds php_ and .dll itself)

# 3. Enable: put the INI snippet into the ini scan dir (or php.ini), e.g. /etc/php/8.3/fpm/conf.d/rs_database_connect.ini
cat rs_database_connect/rs_database_connect.ini

# 4. Oracle only: install the Instant Client and make libclntsh reachable
#    Linux: LD_LIBRARY_PATH or ldconfig; macOS: DYLD_LIBRARY_PATH or ~/lib; Windows: PATH

# 5. Restart the SAPI (php-fpm) and check
php -m | grep rs_database_connect
php -r 'var_dump(extension_loaded("rs_database_connect"), class_exists("RsDataBaseConnect"));'
```

A wrong pair (e.g. an NTS build in a ZTS PHP) is refused by PHP with
`Module compiled with build ID=API20230829,NTS` vs `...ZTS` or with `undefined symbol`; take the other archive.

### 2. Build from source

Needs the PHP dev headers (`php-config`), Rust ≥ 1.95, `libclang`, `pkg-config` + OpenSSL dev files
(`apt install php-dev clang libclang-dev pkg-config libssl-dev`, on macOS `brew install php rustup openssl`).

```bash
git clone https://github.com/BagmanovIlnar/php-ext-rs-db && cd php-ext-rs-db
export PHP_CONFIG="$(which php-config)"        # must be the php-config of the target PHP
cargo build --release                          # default features = postgres + oracle
# explicit: cargo build --release --features postgres,oracle   (postgres / oracle alone also work)
# several LLVMs installed? keep libclang and `clang` on the same version:
#   eval "$(scripts/pin-clang.sh)"
```

Artifacts: Linux `target/release/librs_database_connect.so`, macOS `librs_database_connect.dylib`,
Windows `rs_database_connect.dll` — install as in step 2 above.

`scripts/build.sh` does the whole pipeline the releases use (build → load test → dependency list → archive + SHA-256):
`PHP_VERSION=8.3 PHP_TS=nts TARGET_OS=linux TARGET_ARCH=x86_64 DATABASE_FEATURES=postgres,oracle scripts/build.sh`.

### 3. Docker (nothing to install)

```bash
docker/web/up.sh        # nginx + php-fpm 8.2–8.6, NTS and ZTS, with a test page and runnable examples:
                        #   http://localhost:8085/php8_3/   (… /php8_2/ … /php8_6/, ZTS: /php8_3_zts/)
cd docker/test && ./run.sh   # PostgreSQL 16 + Oracle 23ai Free + the whole test suite
```

## Configuration

All settings are `PHP_INI_SYSTEM`: `php.ini` or a file in the ini scan dir, no `ini_set()`.
Invalid values (negative, unknown mode, `max_connections_per_process=0`) refuse to load the extension with a message on stderr.

| INI (`rs_database_connect.`) | Default | Meaning |
| --- | --- | --- |
| `max_connections_per_process` | `2` | Max simultaneous **persistent** connections to one DSN **inside one PHP process** (≥ 1; non-persistent connections are never pooled and not counted here). A ceiling, not a preallocated number: connections are opened lazily. Total for a server = `pm.max_children × this × number of distinct DSNs`. |
| `pool_wait_timeout_ms` | `30000` | ZTS only: when all slots of the DSN are busy, threads wait in FIFO up to this long, then `RsDataBasePoolTimeoutException`. NTS fails immediately with `RsDataBasePoolExhaustedException` (one request at a time — waiting would deadlock). `0` = fail immediately. |
| `idle_validate_ms` | `60000` | A slot idle longer than this is validated (`ping`) before being handed out again; a dead connection is reconnected transparently. `0` disables validation. |
| `persistent_timeout_s` | `0` | A slot idle longer than this is closed (checked on pool access and at request shutdown). `0` = never (like `oci8.persistent_timeout=−1`). |
| `connect_timeout_ms` | `10000` | Connect timeout; the DSN parameter `connect_timeout_ms` overrides it per DSN. |
| `call_timeout_ms` | `0` | Statement / call timeout: Oracle *call timeout*, PostgreSQL `statement_timeout`. `0` = unlimited; the DSN parameter overrides it. |
| `session_reset` | `1` | Whether the session is cleaned before a pooled connection is handed to the next request (see below). |
| `parse_cache_entries` | `512` | Parse cache: max cached SQL texts; `0` disables the cache (every statement is lexed again). |
| `parse_cache_max_bytes` | `4194304` | Soft memory limit of the parse cache (4 MiB); `0` = no byte limit. |
| `parse_cache_max_sql_bytes` | `65536` | SQL texts longer than this are parsed but never cached. |
| `lob_max_bytes` | `16777216` | Max bytes when a `CLOB` / `BLOB` / large object is read **as a whole** into a string (16 MiB). Larger values need `fetchLobStream()` with chunked `read()`. Oracle CLOB / NCLOB / BLOB (columns and OUT binds) are checked by the locator **before** any data is read, so the limit also bounds the memory; legacy `LONG` / `LONG RAW` columns and PostgreSQL `bytea` are transferred with the row regardless. |
| `stmt_cache_size` | `20` | Server-side statement cache entries per connection (Oracle ODPI-C / PostgreSQL prepared statements). `0` disables reuse (nothing accumulates on the server: a statement no longer cached is deallocated at once). |

Recommended production INI:

```ini
extension=rs_database_connect
zend.exception_ignore_args=On            ; DSN arguments never end up in stack traces
rs_database_connect.max_connections_per_process=2
rs_database_connect.pool_wait_timeout_ms=30000
rs_database_connect.idle_validate_ms=60000
rs_database_connect.session_reset=1
rs_database_connect.lob_max_bytes=16777216
rs_database_connect.stmt_cache_size=20
```

Sizing: a php-fpm pool with `pm.max_children=20` and `max_connections_per_process=2` may open up to
40 connections per DSN; in practice about 20, because a worker runs one request at a time. Size the
database `max_connections` (Oracle `PROCESSES`/`SESSIONS`, PostgreSQL `max_connections`) accordingly.

Two independent switches decide what happens to a connection:

| Switch | Decides | Values |
| --- | --- | --- |
| Code: `getInstance($dsn, $persistent)` | reuse or close | `true` — the connection returns to the pool and is taken by the next request; `false` — physically closed on `close()` / end of request |
| INI: `session_reset` | clean the session before a pooled connection is reused | `0`, `1`, `2` below; ignored for `persistent=false` (a connection being closed has nothing to clean) |

`session_reset` modes (an open transaction is always rolled back first):

| Value | Cleans the session on the server? | PostgreSQL | Oracle |
| --- | --- | --- | --- |
| `0` | no | nothing — for PgBouncer in transaction mode, or when every request sets its own state | nothing |
| `1` (default) | yes | `DISCARD ALL` | `DBMS_SESSION.RESET_PACKAGE` (PL/SQL package state) + `DBMS_APPLICATION_INFO` MODULE / ACTION / CLIENT_INFO cleared; `ALTER SESSION` — see below |
| `2` | yes, but prepared statements survive | `RESET ALL; CLOSE ALL; UNLISTEN *; pg_advisory_unlock_all(); DISCARD TEMP; DISCARD SEQUENCES` | same as `1` |

If the cleanup itself fails, the connection is closed instead of pooled (`resets_failed`).

**Oracle: `ALTER SESSION` in modes `1` and `2`.** `RESET_PACKAGE` does not undo `ALTER SESSION` / `SET ROLE`,
so a connection that ran one is not reused:

| Step | What happens |
| --- | --- |
| inside the request | `ALTER SESSION …`, `SET ROLE …`, `SET CONSTRAINT …` — as a statement or inside a block (`EXECUTE IMMEDIATE 'ALTER SESSION …'`, `DBMS_SESSION.SET_*`) — runs as usual; the connection is flagged and keeps working to the end of the request |
| `close()` / end of request | `ROLLBACK`, then this connection is **physically closed** instead of returning to the pool (`getPoolStats()['dirty_sessions_closed']`) |
| next `getInstance(…, true)` | the slot is empty → a new connection with a clean session; from then on it lives in the pool like any other |

One `ALTER SESSION` = one reconnect, paid by the next request; connections that never ran it are reused and never
reconnect. Not detected: `DBMS_APPLICATION_INFO`, or a statement whose text comes entirely from a variable or
table — set such state at the start of every request.

**SAPI:** NTS (php-fpm, CLI) and ZTS (Apache `worker`/`event` with `mod_php`, CLI with `parallel`) need
their own binary; NTS / ZTS archives are not interchangeable. One binary per PHP minor: the Zend module API
changes with every minor (`ZEND_MODULE_API_NO`: 8.2 → 20220829, 8.3 → 20230831, 8.4 → 20240924,
8.5 → 20250925, 8.6 → 20261112), and `ext-php-rs` generates the bindings from the installed PHP headers.

**Runtime:** OpenSSL for PostgreSQL TLS; Oracle Instant Client on `LD_LIBRARY_PATH` / `DYLD_LIBRARY_PATH` / `PATH` for OCI.

## DSN

```text
oci8://user:password@host:port/service:pooled        ; DRCP
oci8://user:password@host:port/service:dedicated      ; dedicated server process
pg://user:password@host:port/database
```

| Query parameter | Driver | Meaning |
| --- | --- | --- |
| `connect_timeout_ms` | pg | Connect timeout (overrides the INI). Oracle: not applicable — the `oracle` driver has no connect timeout; use Oracle Net (`SQLNET.OUTBOUND_CONNECT_TIMEOUT` in `sqlnet.ora` or `(CONNECT_TIMEOUT=…)` in a descriptor connect string) |
| `call_timeout_ms` | both | Oracle call timeout / PostgreSQL `statement_timeout` |
| `keepalive_s` | both | TCP keepalive interval (Oracle `expire_time` is in minutes: rounded up, min 1) |
| `protocol=tcp\|tcps` | oci8 | TLS for Oracle |
| `sslmode=disable\|prefer\|require\|verify-ca\|verify-full`, `sslrootcert` | pg | TLS for PostgreSQL |
| `application_name` | pg | `application_name` |
| `statement_rollback` | pg | Statement-level savepoints: a failed statement (also a streaming SELECT or a LOB operation) does not abort the transaction (Oracle-like behaviour) |
| `column_case` | both | Case of column names in result rows: `upper` (default, Oracle style) / `lower` (PostgreSQL style) / `native` (as the server returns them) |
| `access_mode=ro` | both | Every transaction on this connection is read-only: PostgreSQL `default_transaction_read_only=on`, Oracle `SET TRANSACTION READ ONLY`; LOBs open read-only (`isWritable() === false`, `write()` is refused) — pick the DSN per request to route primary/replica |

Unknown or repeated parameters are errors. Values are percent-decoded like user / password (`@` → `%40`, `:` → `%3A`,
space → `%20`: `application_name=My%20App`, `sslrootcert=/path/my%20ca.pem`); non-ASCII must be percent-encoded UTF-8
(`пароль` → `%D0%BF...`). IPv6 hosts go in brackets: `pg://u:p@[::1]:5432/db`, `oci8://u:p@[::1]:1521/service`.
`sslmode=require` / `verify-ca` / `verify-full` never fall back to plain text: a server without TLS is a connection
error (only `prefer` falls back).

## Quick example

```php
$db = RsDataBaseConnect::getInstance('pg://DEV:secret@127.0.0.1:5432/DEV', true);   // true = persistent (pooled)

$q = $db->prepare('SELECT id, name FROM organisation WHERE active = :active');
$q->bindValue('active', true, -1, RsDataBasePrepare::BOOLEAN);

if (!$q->execute()) {
    throw new RsDataBaseException($q->getErrorMessage());
}

foreach ($q->fetchAllRows() as $row) { /* ... */ }
$db->close();   // returns the connection to the pool
```

```php
// Oracle PL/SQL block with OUT parameters (PostgreSQL: anonymous blocks work the same way)
$db->beginTransaction();
$msg = '';                                           // OUT: gets its value after execute()
$q = $db->prepare('BEGIN :msg := upper(:src); END;');
$q->bind('src', $src = 'hello');                     // IN/OUT binds use bind() by reference
$q->bind('msg', $msg, 200, RsDataBasePrepare::STRING);   // 200 = OUT buffer size (setSize())
$q->execute();
echo $msg;                                           // HELLO
$db->rollBack();
```

## IDE autocompletion (PhpStorm, VS Code, Zed, phpactor, …)

No IDE knows this extension out of the box. The API is described by a plain PHP stub with full
docblocks — [`stubs/rs_database_connect.stub.php`](stubs/rs_database_connect.stub.php) (also inside every
release archive): class, method and constant declarations with empty bodies. An IDE that knows nothing about
the extension reads classes, signatures, parameter names, `@return` / `@throws` from it, with no IDE setup:

1. **Composer — nothing to do per project.** The repository is a Composer package whose only payload is the stub
   (no `autoload`, nothing is loaded at runtime); `vendor/` is indexed by every IDE:
   ```bash
   composer require --dev bagmanovilnar/php-ext-rs-db
   # until the package is on Packagist:
   # composer config repositories.php-ext-rs-db vcs https://github.com/BagmanovIlnar/php-ext-rs-db
   ```
2. **Copy the file** into the project (e.g. an `ide/` folder): `*.stub.php` is matched by the `*.php` file type,
   so PhpStorm, VS Code + Intelephense, Zed and phpactor index it as PHP.
3. **Never `require` / autoload the stub at runtime** — the classes are declared by the extension; the stub is
   for the editor only (that is why the package has an empty `autoload`).

PHPStan / Psalm: `stubFiles: - vendor/bagmanovilnar/php-ext-rs-db/stubs/rs_database_connect.stub.php` in
`phpstan.neon` / `psalm.xml`.

The stub cannot drift: `tests/phpt/007_stub_sync.phpt` compares it with the live classes (methods, parameter
names and defaults, by-reference marks, static flags, constants, `final`, parents) and fails the suite on any
difference.

## Diagnostics, errors, transactions

```php
$db = RsDataBaseConnect::getInstance('pg://u:p@127.0.0.1:5432/db');

// transaction guard: commit on return, rollBack() on exception (re-thrown) or `false`;
// every level the callback left open (beginTransaction() without commit()) is closed with it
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

Panics inside the extension are reported as `Internal error (panic)`; the panic **location** goes to stderr (php-fpm error log), never the exception message. The panic message itself may contain SQL, bind values or a DSN, so it is logged only with the environment variable `RSDB_PANIC_VERBOSE=1`. A panic inside a driver operation closes that connection instead of pooling it again.

## Large results and LOBs

```php
// Streaming SELECT: rows are pulled from the server in batches as you fetch them,
// so a million-row result never lives in memory as a whole.
$q = $db->prepare('SELECT id, body FROM big_table WHERE id > :from');
$q->bindValue(':from', 0);
$q->executeStreaming(1000);                  // batch size
while (($row = $q->fetchRow()) !== null) { process($row); }
// fetchRows($n) and fetchAllRows() keep pulling across batch boundaries;
// free(), re-executing or closing the connection ends the stream.

// LOBs in chunks: PostgreSQL large objects (oid columns), Oracle CLOB / NCLOB / BLOB.
// Writable with SELECT ... FOR UPDATE inside a transaction (Oracle: isWritable() is true only then).
$lob = $db->prepare('SELECT document FROM docs WHERE id = :id')->bindValue(':id', 7)->fetchLobStream('document');
while (($chunk = $lob->read(65536)) !== null) { echo $chunk; }   // null at the end
$lob->getSize(); $lob->eof(); $lob->seek(0); $lob->readAll(); $lob->write($data); $lob->close();
```

Oracle collections are bound natively as nested tables / VARRAYs when `setTdo()` / the `tdo` argument names an Oracle object type (e.g. `'RSDB.NUMBER_TAB_T'`); only the legacy labels `D_CL_ID` / `D_CL_STR` keep the VARCHAR2 comma list (integers, strings and NULL — anything else is a bind error). Any other `tdo` must name an existing collection type: a typo or a type without privileges is a bind error, never a comma list. `TABLE(:ids)` works in SQL; OUT / IN OUT collections are not supported by the `oracle` crate.
PostgreSQL has no TDO: there `COLLECTION` is an alias of `ARRAY` (`$tdo` is ignored) and the element type comes from the SQL context — `id = ANY(:ids)`, `:ids::bigint[]`. Inside a `DO` block the array variable is typed from the PHP values: all-`int` → `bigint[]`, anything else → `text[]` (cast in the block for other element types); string contents are never sniffed, so `'007'` stays a string.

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

Details: [`docker/test/README.md`](docker/test/README.md).

### Rules for every change

1. Every change — a fix, a feature, a refactor — runs the whole set, not only the tests of the
   files it touched: `fmt`, `clippy -D warnings`, unit tests, `smoke_pg`, `smoke_oracle`, PHPT;
   ZTS stress and the valgrind check on top of it when the pool, LOB/stream lifetimes or the
   request shutdown are involved (`cd docker/test && ./run.sh` is the minimum).
2. Every fixed defect gets a regression test that fails on the old code and passes on the new one;
   the commit body names the test.
3. Every new behaviour, method, INI key or DSN option ships with its tests in the same commit:
   the happy path, the refusal path and the edge of the range (0, max, past the end).
4. Tests are deterministic: no random sleeps, no reliance on rows or settings left by an earlier
   run — they must pass on a freshly created database (`RSDB_DSN=…/rsdb_fresh`).
5. A test is never deleted or weakened because it is in the way of a change. A change of the
   public contract updates the test, the stub (`007_stub_sync.phpt` guards it) and the docs
   together, and says so in the commit.

## Docker / CI

- `docker/test/` — one-command test environment: PostgreSQL + Oracle containers and a test image
- `docker/web/` — nginx + php-fpm playground: PHP 8.2–8.6, NTS **and** ZTS, one test page everywhere,
  with runnable query examples (edit SQL + binds, press a button, the card shows the same query
  as PHP code; `docker/web/public/examples.php`)
  (`docker/web/up.sh` → http://localhost:8085/php8_3/, ZTS: `/php8_3_zts/`)
- `docker/zts/` — ZTS test image (`Dockerfile` + `stress.sh`)
- `scripts/build.sh` — the single build/package script used by CI and releases (`PHP_VERSION`, `PHP_TS`, `TARGET_OS`, `TARGET_ARCH`, `DATABASE_FEATURES`): build → load in PHP → `ldd`/`otool -L` dependency list (`DEPS.txt`) → archive + SHA-256
- `.github/workflows/ci.yml` — `fmt`, `clippy -D warnings`, `cargo test --workspace`, feature combinations (postgres / oracle / both / none); PHP 8.2+8.6 × NTS/ZTS × Linux/macOS/Windows build; PostgreSQL smoke; **Oracle + PostgreSQL docker stack** (same as `run.sh`) with the valgrind leak check; **ZTS stress** (PHP ZTS from source, 30 threads, PHPT on ZTS)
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
| `timetz` | `string` `HH:MM:SS[.ffffff]+HH[:MM]` |
| `interval` | `string` in the server's text form (`1 year 2 mons 3 days 04:05:06.7`, zero is `00:00:00`) |
| `inet` / `cidr` | `string` (`10.0.0.1/24`; `inet` without a full-length mask) |
| enum types, domains | as their labels / base types |
| `citext` | `string` |
| one-dimensional arrays of the above (incl. NULL elements) | `array` (1-based, `NULL` for SQL NULL) |
| anything else (multi-dimensional arrays, composite, range, `xml`, `bit`, hstore) | only with an explicit `::text` cast, else a `TypeConversion` error |

Oracle: `NUMBER` → `int` when integral, else `string` (exact); `BINARY_FLOAT/DOUBLE` → `float`; `DATE`/timestamps → `string`; `CLOB`/`BLOB` → `string` (up to `lob_max_bytes`); `REF CURSOR` OUT → materialized result set; collections see Limitations.

## Limitations

- Oracle: OUT / IN OUT collections are not supported (the `oracle` crate cannot bind object types OUT); IN collections are native when the TDO names an Oracle type.
- `RsDataBaseLob` is an object with `read()` / `write()` / `seek()` / `eof()`, not a PHP stream resource. `read()` returns UTF-8 bytes; for Oracle `CLOB`/`NCLOB` `seek()` / `getSize()` / `eof()` count characters (UTF-16 units), for `BLOB` and PostgreSQL large objects — bytes.
- `sslmode=verify-ca` / `verify-full` need a CA (`sslrootcert` or the system store).
- `fork()`: NTS only (ZTS + fork is unsafe in PHP itself). A child reconnects transparently on first use; a transaction opened before the fork cannot continue in the child — there `rollBack()` (even as the child's first call) resets the state and reconnects.
- `parse_cache_max_bytes` is a soft limit (entry size is estimated: SQL strings + a flat per-item cost).
- Oracle `ALTER SESSION` / `SET ROLE` (also inside a block): the connection is closed at release and the next request reconnects — see the `session_reset` section above.
- Oracle IN/OUT `CLOB` / `BLOB` binds: a `NULL` input binds a locator (the block assigns the LOB, read back whole under `lob_max_bytes`); a non-NULL input travels as `VARCHAR2` / `RAW` with the `setSize()` headroom (default 4000, max 32767) and comes back as text / bytes — for real LOB writes inside the block bind `NULL` and use `DBMS_LOB`, or use `fetchLobStream()`.
- Oracle bind names are case-insensitive like OCI (`:Foo`, `:FOO`, `bind('foo')` are one bind) and at most 30 characters (refused at `prepare()`); PostgreSQL names keep their case.
- The savepoint prefix `RSDB_` is reserved in SQL too: `SAVEPOINT RSDB_…` / `ROLLBACK TO SAVEPOINT RSDB_…` inside a block is refused at `prepare()` (a same-named `SAVEPOINT` moves the point).
- Bind names are ASCII identifiers as the lexer reads them (`[A-Za-z0-9_$]`); anything else is refused at `bind()` / `bindValue()` as "invalid bind name". OUT parameters holding a nested array literal (`{{1,2},{3}}`) are refused, not returned as strings.
- Transaction control inside an anonymous block is refused at `prepare()` in **any letter case** — `COMMIT`, `ROLLBACK`, `RELEASE [SAVEPOINT]` as statements, the `DBMS_TRANSACTION.*` procedures however spelled (`DBMS_TRANSACTION.COMMIT`, `"DBMS_TRANSACTION".COMMIT`, `SYS.DBMS_TRANSACTION.COMMIT`; only the two read-only functions pass), and `EXECUTE IMMEDIATE` / `DBMS_SESSION.EXECUTE_DDL_STATEMENT` of **string literals** in any Oracle quoting form, joined by `||` or not (`'COMMIT'`, `q'[COMMIT]'`, `nq'!COMMIT!'`, `'COM' || 'MIT'`), nested up to 3 levels; columns, variables and fields named `commit` / `release` are ordinary identifiers and are not refused.
- While a stream or LOB is open, any other statement or transaction operation (`beginTransaction()`, `savepoint()`, `rollBackTo()`, `releaseSavepoint()`, `commit()`, `rollBack()`) on the same connection ends it first: the rows already fetched stay readable, the next `fetchRow()` **throws** `RsDataBaseException` ("the stream was closed by another operation … before all rows were fetched") — a `while (fetchRow())` loop that runs statements on the same connection is never cut short silently; a stream that had reached its end is plain `null`. The stream belongs to the statement that opened it: after a newer `executeStreaming()` on the same connection the old statement's `fetchRow()` throws ("replaced by another statement") and its `free()` leaves the newer stream open. An older `RsDataBaseLob` object answers "no longer active" (also after `commit()` / `rollBack()`) instead of addressing the newer LOB.
- `RsDataBaseLob::write()` on a LOB that is not writable (`isWritable() === false`) is refused before the driver is called.
- `fetchLobStream()` requires exactly one row: 0 or several rows is a `bind` error (an ambiguous query must not write the first LOB).
- The transaction belongs to the extension: a transaction-control statement as such is refused at `prepare()` in every form — `COMMIT [WORK]`, `ROLLBACK [WORK | TO SAVEPOINT …]`, `SAVEPOINT …`, `RELEASE [SAVEPOINT] …`, `BEGIN [WORK | TRANSACTION | …]`, `START TRANSACTION`, `END`, `ABORT`, with or without comments. Use `beginTransaction()`, `commit()`, `rollBack()`, `savePoint()`, `rollBackTo()`, `releaseSavePoint()`. Inside an anonymous block `COMMIT`, `ROLLBACK` (other than `ROLLBACK TO <savepoint>`) and `RELEASE [SAVEPOINT]` are refused in any form (`COMMIT WRITE IMMEDIATE`, a comment between the words, …); `SAVEPOINT` and `ROLLBACK TO <savepoint>` are allowed.
- Oracle: DDL inside `transaction()` commits implicitly (Oracle semantics): the callback cannot undo DML that ran before a DDL statement.
- **The transaction guarantee stops where the text stops being readable.** Judged: every spelling of a statement — identifiers by the dialect's rules (`"DBMS_TRANSACTION"` is the package, `"dbms_transaction"` is a different user name), `rec.commit` / `:commit` are identifiers, `'COM' || 'MIT'` is one literal, Oracle's `/* */` comments do not nest (`/* a /* b */ COMMIT; -- */` is a COMMIT). Not judged — a limit to respect, not a check: `EXECUTE IMMEDIATE` of a variable or a bind, `DBMS_SQL`, and **the body of any stored procedure, package, `CALL` or trigger** — a `COMMIT` inside `my_pkg.process_data()` commits behind `getTransactionLevel()`; unreadable dynamic SQL also closes the connection, a procedure call does not. `ALTER SYSTEM` is refused like `DBMS_MONITOR`.
- Oracle SQL trace (`DBMS_SESSION.SESSION_TRACE_ENABLE`) is session state the reset cannot undo: like `ALTER SESSION`, such a connection is closed at release instead of reused. `DBMS_MONITOR` (instance-wide trace / statistics settings that outlive the connection) is refused at `prepare()`.
- The lexer follows the dialect: Oracle does not nest `/* */` comments, PostgreSQL does; unterminated comments, strings and quoted identifiers run to the end of the text (the server rejects the statement anyway). PostgreSQL session-level advisory locks (`pg_advisory_lock`, `pg_advisory_lock_shared`, `pg_try_advisory_lock[_shared]`) survive every reset, and `DISCARD` / `DEALLOCATE` drop the connection's cached prepared statements: such a connection is closed at release instead of reused.
- Oracle session state through dynamic SQL: `EXECUTE IMMEDIATE` / `DBMS_SESSION.EXECUTE_DDL_STATEMENT` of a string literal or a `||` chain of literals (parenthesized or not) is judged by its words, recursively; a variable, a bind, a concatenation with a variable and any `DBMS_SQL` call close the connection without analysis. Invisible and forbidden: a nested `EXECUTE IMMEDIATE` that runs a variable inside a clean-looking literal.
- Array binds are flat: an array element that is an array is rejected before any conversion (a self-referencing array is a `bind` error, not a crash).

## License

MIT — see [LICENSE](LICENSE).
