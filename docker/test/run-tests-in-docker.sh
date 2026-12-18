#!/usr/bin/env bash
# Test runner executed INSIDE the rsdb-test container (see docker-compose.yml).
# Runs: unit tests -> smoke (PostgreSQL) -> smoke (Oracle) -> monkey -> PHPT suite.
set -euo pipefail
cd /src

php -v
php-config --version

echo '== build extension (postgres + oracle) =='
cargo build --features postgres,oracle
EXT="$CARGO_TARGET_DIR/debug/librs_database_connect.so"
test -f "$EXT"
PHP_EXT_FLAGS=(-d "extension=$EXT" -d zend.assertions=1)

php "${PHP_EXT_FLAGS[@]}" -r 'exit(class_exists("RsDataBaseConnect") ? 0 : 1);'
echo 'extension loads OK'

echo '== cargo unit tests =='
# The whole workspace: the core unit tests and `robustness` live in the `core`
# member — `--lib` of the root crate alone ran two tests and printed
# "ALL TESTS PASSED" over a red commit.
cargo test --workspace --all-features

echo '== smoke: PostgreSQL =='
RSDB_DSN="${RSDB_DSN:-pg://rsdb:rsdb@postgres:5432/rsdb_test}" \
  php "${PHP_EXT_FLAGS[@]}" tests/smoke_pg.php

echo '== smoke: Oracle =='
# The OCI driver links libclntsh lazily; without Instant Client the extension
# still loads, but oci8 connections cannot work - skip with a notice then.
if ls /opt/oracle/instantclient/libclntsh* >/dev/null 2>&1; then
  RSDB_ORA_DSN="${RSDB_ORA_DSN:-oci8://rsdb:rsdb@oracle:1521/FREEPDB1:dedicated}" \
    php "${PHP_EXT_FLAGS[@]}" tests/smoke_oracle.php
else
  echo 'skip: Oracle Instant Client not present (oci8 runtime unavailable)'
fi

echo '== monkey (random call sequences over the public API) =='
# Fixed seeds, reproducible: any Throwable is fine, a crash or a Rust panic is not.
# A statement timeout turns a row-lock wait between the two leases into an error
# instead of a hang.
for seed in 1 2 3; do
  RSDB_DSN="${RSDB_DSN:-pg://rsdb:rsdb@postgres:5432/rsdb_test}" \
    php "${PHP_EXT_FLAGS[@]}" -d rs_database_connect.call_timeout_ms=5000 tests/monkey.php "$seed" 2000 pg
  sleep 1
done
if ls /opt/oracle/instantclient/libclntsh* >/dev/null 2>&1; then
  for seed in 1 2 3; do
    RSDB_ORA_DSN="${RSDB_ORA_DSN:-oci8://rsdb:rsdb@oracle:1521/FREEPDB1:dedicated}" \
      php "${PHP_EXT_FLAGS[@]}" -d rs_database_connect.call_timeout_ms=5000 tests/monkey.php "$seed" 2000 oci8
    sleep 1
  done
fi

echo '== PHPT suite =='
RT=/tmp/run-tests.php
PHP_BRANCH="PHP-$(php -r 'echo PHP_MAJOR_VERSION.".".PHP_MINOR_VERSION;')"
# A missing, empty or broken run-tests.php must never pass as a green PHPT run:
# only an explicit offline run may skip the suite.
if ! curl -fsSL --max-time 30 \
  "https://raw.githubusercontent.com/php/php-src/${PHP_BRANCH}/run-tests.php" -o "$RT" \
  || ! php -l "$RT" >/dev/null 2>&1 \
  || ! grep -q '^function run_test' "$RT"; then
  rm -f "$RT"
  if [ "${RSDB_PHPT_OFFLINE:-0}" = 1 ]; then
    echo "note: could not fetch a valid run-tests.php (offline), PHPT skipped (RSDB_PHPT_OFFLINE=1)"
  else
    echo "error: could not fetch a valid run-tests.php; set RSDB_PHPT_OFFLINE=1 to skip PHPT explicitly" >&2
    exit 1
  fi
fi
if [ -s "$RT" ]; then
  # run-tests.php writes scratch files next to the tests; copy them away from
  # the bind-mounted source tree.
  rm -rf /tmp/phpt && mkdir -p /tmp/phpt
  cp tests/phpt/*.phpt /tmp/phpt/
  export RSDB_STUB="${RSDB_STUB:-/src/stubs/rs_database_connect.stub.php}"   # 007_stub_sync.phpt
  cd /tmp/phpt
  php "$RT" -n "${PHP_EXT_FLAGS[@]}" . || {
    code=$?
    echo "PHPT FAILED (exit $code); artifacts in /tmp/phpt of the container"
    exit "$code"
  }
fi

echo
echo 'ALL TESTS PASSED'
