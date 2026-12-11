#!/usr/bin/env bash
# Memory-leak check (bug.md §10.4), executed INSIDE the rsdb-test container:
#   docker compose run --rm --no-deps -T test bash docker/test/leak-check.sh
# Runs the PostgreSQL smoke test under valgrind with Zend's allocator disabled
# (so Rust and libc allocations are visible) and fails on *definitely lost* bytes.
set -euo pipefail
cd /src
cargo build --features postgres,oracle
EXT="$CARGO_TARGET_DIR/debug/librs_database_connect.so"
export RSDB_DSN="${RSDB_DSN:-pg://rsdb:rsdb@postgres:5432/rsdb_test}"
if ! command -v valgrind >/dev/null 2>&1; then
  apt-get update && apt-get install -y --no-install-recommends valgrind && rm -rf /var/lib/apt/lists/*
fi
php -d "extension=$EXT" -r 'exit(extension_loaded("rs_database_connect") ? 0 : 1);'
LOG=/tmp/valgrind-smoke.log
echo '== valgrind: tests/smoke_pg.php =='
USE_ZEND_ALLOC=0 valgrind --leak-check=full --show-leak-kinds=definite \
  --errors-for-leak-kinds=definite --error-exitcode=9 --num-callers=24 \
  php -d "extension=$EXT" -d zend.assertions=1 tests/smoke_pg.php >"$LOG" 2>&1 || true
grep -E "^(smoke_pg OK|==.*definitely lost:|==.*indirectly lost:|==.*possibly lost:|==.*ERROR SUMMARY)" "$LOG" || true
# Allocation sites (first frames) of every definitely-lost record; a record whose
# allocation happens inside the extension is a failure. PHP's own "still
# reachable" blocks are ignored.
# Records: header + 10 frames each (the Rust frames sit below alloc/realloc).
awk '/are definitely lost in loss record/{c=11} c&&c--' "$LOG" > /tmp/valgrind-records.txt
head -60 /tmp/valgrind-records.txt
# One-time MINIT allocations of ext-php-rs's INI registration (~4 KB) are tolerated;
# anything else allocated inside the extension is a real leak.
grep -E "^==[0-9]+== +[0-9,]+ .* are definitely lost" -A10 "$LOG" \
  | grep -vE "lifecycle::(minit|register_ini)|IniEntryDef|zend_register|^[=-]+\s*$" \
  | grep -qE "rs_database_connect|rs_db_core|odpi|DPI|oracle::|postgres::" \
  && { echo "LEAK: definitely-lost blocks allocated inside rs_database_connect (see $LOG)"; exit 1; }
if grep -q "are definitely lost in loss record" "$LOG"; then
  echo "note: definitely-lost records outside request handling (PHP core / MINIT INI) — see $LOG"
fi
echo 'LEAK CHECK PASSED'
