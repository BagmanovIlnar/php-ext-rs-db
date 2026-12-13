#!/usr/bin/env bash
# Memory-leak check (bug.md §10.4), executed INSIDE the rsdb-test container:
#   docker compose run --rm --no-deps -T test bash docker/test/leak-check.sh
# Runs the PostgreSQL smoke test under valgrind with Zend's allocator disabled
# (so Rust and libc allocations are visible). Fails when the smoke test does not
# pass, when valgrind/php exit abnormally, or when any valgrind record (leak or
# other error) has a frame inside the extension.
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
rc=0
USE_ZEND_ALLOC=0 valgrind --leak-check=full --show-leak-kinds=definite \
  --errors-for-leak-kinds=definite --error-exitcode=9 --num-callers=24 \
  php -d "extension=$EXT" -d zend.assertions=1 tests/smoke_pg.php >"$LOG" 2>&1 || rc=$?
fail() { echo "LEAK CHECK FAILED: $1"; tail -80 "$LOG"; exit 1; }
# The smoke test itself must pass (a crash, a kill or a failed check aborts it
# before "smoke_pg OK"); valgrind exits 0 when clean, 9 when it reported leaks.
grep -q '^smoke_pg OK' "$LOG" || fail "tests/smoke_pg.php did not pass under valgrind (exit $rc)"
[ "$rc" -eq 0 ] || [ "$rc" -eq 9 ] || fail "valgrind/php exit code $rc"
grep -E "^(smoke_pg OK|==.*(definitely|indirectly|possibly) lost:|==.*ERROR SUMMARY)" "$LOG" || true
# Every valgrind record (header `==PID== <Kind> ...` + frames): a record with a
# frame inside the extension is a failure — leaks and all other errors (invalid
# access, uninitialised value, ...) alike. PHP's own "still reachable" blocks
# and the one-time MINIT allocations of ext-php-rs's INI registration (~4 KB)
# are tolerated.
# (the `Command:` banner mentions the extension's .so — only records with stack frames count)
awk '
  function bad() { return (rec ~ /\n==[0-9]+ +at 0x/) && rec ~ EXT && rec !~ /lifecycle::(minit|register_ini)|IniEntryDef|zend_register/ }
  /^==[0-9]+== [^ ]/ { if (bad()) print head; head = $0; rec = $0; next }
  /^==[0-9]+==/ { rec = rec "\n" $0 }
  END { if (bad()) print head }
' EXT='rs_database_connect|rs_db_core|odpi|DPI|oracle::|postgres::' "$LOG" > /tmp/valgrind-records.txt
if [ -s /tmp/valgrind-records.txt ]; then
  head -40 /tmp/valgrind-records.txt
  grep -A24 -F -f /tmp/valgrind-records.txt "$LOG" | head -120
  fail "valgrind records with frames inside rs_database_connect (full log: $LOG)"
fi
echo 'LEAK CHECK PASSED'
