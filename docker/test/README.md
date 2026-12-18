# Docker test environment

Self-contained test stack for the extension: **PostgreSQL 16** and **Oracle 23ai Free**
in containers, plus a test image that builds the extension and runs the whole suite
against both databases. The only host requirement is Docker (with the compose plugin).

## Usage

```bash
cd docker/test

./run.sh          # build image, start DBs, run: unit tests + smoke (pg, oci8) + PHPT + valgrind + ZTS stress
./run.sh --shell  # start DBs and drop into a shell in the test image
./run.sh --down   # stop everything and remove volumes
```

Ports published to the host (for connecting from outside): PostgreSQL `localhost:55432`,
Oracle `localhost:11521`.

## What runs

| Step | Details |
| --- | --- |
| Build | `cargo build --features postgres,oracle` inside the container (PHP dev headers via sury, Rust toolchain) |
| Unit | `cargo test --lib --features postgres,oracle` |
| Smoke PG | `tests/smoke_pg.php` against `postgres:5432/rsdb_test` |
| Smoke OCI | `tests/smoke_oracle.php` against `oracle:1521/FREEPDB1` (skipped with a notice when Instant Client libs are absent) |
| PHPT | `tests/phpt/*.phpt` via `run-tests.php` fetched from php-src (skipped offline) |

## Web playground: nginx + php-fpm 8.1–8.6 (NTS and ZTS)

`docker/web/up.sh` builds 12 php-fpm images (PHP 8.1, 8.2, 8.3, 8.4, 8.5, 8.6 × NTS/ZTS, each with the
extension and the Oracle Instant Client), starts them behind nginx and reuses the
database containers of this stack. NTS uses the official `php:X-fpm` images; for ZTS
PHP is built from source with `--enable-zts --enable-fpm` (`docker/web/Dockerfile-zts`),
because Docker ships ZTS only as cli images. The official `php:8.6` images are ZTS, so
both 8.6 variants are built from source (`PHP_TS=nts` / `zts`). All serve the same page, `docker/web/public/index.php`:
environment, INI, pool / parse-cache state, PostgreSQL and Oracle checks (binds, streaming,
transaction guard, savepoints, classified errors, LOB streaming), and the catalogue of
runnable query examples (`docker/web/public/examples.php`): every card is a query with binds
(scalars, arrays, collections, OUT binds, ref cursors, blocks, streaming, DML … RETURNING,
classified errors, `access_mode=ro`, LOBs, savepoints) — edit the SQL and the values, press
«Выполнить», the result / `getErrorInfo()` / OUT values appear under the card. Writes run in a
transaction that is rolled back. Every card also shows the equivalent PHP code (`getInstance`,
`prepare`, `bind` / `bindValue`, `execute`, `getErrorInfo()`, fetch), regenerated as you edit.
The page is split into tabs (`#tab-pg`, `#tab-ora`, `#tab-check-pg`, `#tab-check-ora`, `#tab-state`).

```bash
docker/web/up.sh                 # build (~1–2 min per variant after the first) + start
open http://localhost:8085/php8_3/
# http://localhost:8085/php8_2/  /php8_3/  /php8_4/  /php8_5/        NTS
# http://localhost:8085/php8_2_zts/ ... /php8_5_zts/                  ZTS
# http://localhost:8085/php8_X/phpinfo, /php8_X_zts/phpinfo         phpinfo()
docker compose -f docker/test/docker-compose.yml --profile web down   # stop
```

## Credentials / DSNs

| Service | DSN |
| --- | --- |
| PostgreSQL | `pg://rsdb:rsdb@postgres:5432/rsdb_test` (host port 55432) |
| Oracle | `oci8://rsdb:rsdb@oracle:1521/FREEPDB1:dedicated` (host port 11521; `SYS`/`oracle` for admin) |

## Notes

- **First Oracle boot** seeds the database for ~2–4 minutes (`gvenzl/oracle-free:23-slim`);
  the `oradata` volume keeps it for subsequent runs.
- The OCI driver links `libclntsh` lazily, so building does not require Instant Client;
  the runtime libraries come from the public Instant Client 23.7 zip (x64 and arm64).
- Build artifacts stay inside the container (`CARGO_TARGET_DIR=/tmp/rsdb-target`);
  the bind-mounted source tree is never polluted.
- To test **DRCP**, connect as `SYS` and enable the pool, then use a `:pooled` DSN:
  ```sql
  ALTER SYSTEM SET shared_servers = 4;
  EXEC DBMS_POOL_ADMIN.START_POOL;
  -- oci8://rsdb:rsdb@oracle:1521/FREEPDB1:pooled
  ```
