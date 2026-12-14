#!/usr/bin/env bash
# ZTS stress (bug.md §10.2), executed INSIDE the test-zts container:
#   docker compose run --rm --no-deps -T test-zts bash docker/zts/stress.sh
set -euo pipefail
cd /src
php -v | head -n 1
php -r 'exit(PHP_ZTS && extension_loaded("parallel") ? 0 : 1);' || { echo "need ZTS PHP + parallel"; exit 1; }
echo '== build =='
cargo build --features postgres,oracle
EXT="$CARGO_TARGET_DIR/debug/librs_database_connect.so"
export RSDB_DSN="${RSDB_DSN:-pg://rsdb:rsdb@postgres:5432/rsdb_test}"
# Small pool so 30 threads really contend; generous wait; validate on every acquire.
INI=(-d "extension=$EXT" -d zend.assertions=1
     -d rs_database_connect.max_connections_per_process=4
     -d rs_database_connect.pool_wait_timeout_ms=20000
     -d rs_database_connect.idle_validate_ms=1)
echo '== ZTS stress =='
php "${INI[@]}" tests/stress_zts.php
if getent hosts oracle >/dev/null; then # Oracle phase: LOB locators across threads
  echo '== ZTS stress (Oracle LOB) =='
  RSDB_DSN=oci8://rsdb:rsdb@oracle:1521/FREEPDB1:dedicated php "${INI[@]}" tests/stress_zts.php
fi
echo '== PHPT suite on ZTS =='
export RSDB_STUB="${RSDB_STUB:-/src/stubs/rs_database_connect.stub.php}"   # 007_stub_sync.phpt: skipped without it
RT=/tmp/run-tests.php
PHP_BRANCH="PHP-$(php -r 'echo PHP_MAJOR_VERSION.".".PHP_MINOR_VERSION;')"
# A missing, empty or broken run-tests.php must never pass as a green PHPT run:
# only an explicit offline run may skip the suite.
if ! curl -fsSL --max-time 30 "https://raw.githubusercontent.com/php/php-src/${PHP_BRANCH}/run-tests.php" -o "$RT" \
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
  rm -rf /tmp/phpt && mkdir -p /tmp/phpt && cp tests/phpt/*.phpt /tmp/phpt/ && cd /tmp/phpt
  # options go after run-tests.php so it passes them to the child processes
  # default INI values (004_ini checks the defaults), only the pool size differs
  php "$RT" -n -d "extension=$EXT" -d zend.assertions=1 -d rs_database_connect.idle_validate_ms=1 .
fi
echo 'ZTS STRESS PASSED'
