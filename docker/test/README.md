# Docker test environment

Self-contained test stack for the extension: **PostgreSQL 16** and **Oracle 23ai Free**
in containers, plus a test image that builds the extension and runs the whole suite
against both databases. The only host requirement is Docker (with the compose plugin).

## Usage

```bash
cd docker/test

./run.sh          # build image, start DBs, run: unit tests + smoke (pg, oci8) + PHPT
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

## Credentials / DSNs

| Service | DSN |
| --- | --- |
| PostgreSQL | `pg://rsdb:rsdb@postgres:5432/rsdb_test` (host port 55432) |
| Oracle | `oci8://rsdb:rsdb@oracle:1521/FREEPDB1:dedicated` (host port 11521; `SYS`/`oracle` for admin) |

## Notes

- **First Oracle boot** seeds the database for ~2–4 minutes (`gvenzl/oracle-free:23-slim`);
  the `oradata` volume keeps it for subsequent runs.
- The OCI driver links `libclntsh` lazily, so building does not require Instant Client;
  the runtime libraries are copied from the public
  `container-registry.oracle.com/database/instantclient` image. On **arm64 hosts**
  override the base image if needed:
  `docker build --build-arg IC_IMAGE=<arm64-instantclient-image> -f docker/test/Dockerfile ..`
- Build artifacts stay inside the container (`CARGO_TARGET_DIR=/tmp/rsdb-target`);
  the bind-mounted source tree is never polluted.
- To test **DRCP**, connect as `SYS` and enable the pool, then use a `:pooled` DSN:
  ```sql
  ALTER SYSTEM SET shared_servers = 4;
  EXEC DBMS_POOL_ADMIN.START_POOL;
  -- oci8://rsdb:rsdb@oracle:1521/FREEPDB1:pooled
  ```
