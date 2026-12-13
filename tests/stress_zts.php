<?php
/**
 * ZTS pool stress (bug.md §10.2). Needs a ZTS PHP with the `parallel` extension;
 * run via docker/zts/stress.sh (`docker compose run --rm --no-deps -T test-zts`).
 *
 * Phases (argv[1], default "main"):
 *   main    30 threads on one DSN over a small pool (FIFO waits, no exhaustion, no
 *           leaked leases), several DSNs, thread death inside a transaction
 *           (rollback on close), transparent reconnect after a server kill.
 *
 * Note: `parallel\run` threads do not run the extension's RSHUTDOWN and keep
 * the closure's objects alive after they return, so every thread closes its
 * connection explicitly (real SAPIs release leases at request shutdown).
 *   timeout all slots held by the main thread -> every waiter times out
 *           (run with -d rs_database_connect.pool_wait_timeout_ms=300).
 */
declare(strict_types=1);

if (!PHP_ZTS) {
    fwrite(STDERR, "skip: not a ZTS build\n");
    exit(0);
}
if (!extension_loaded('parallel')) {
    fwrite(STDERR, "skip: parallel extension not loaded\n");
    exit(0);
}
$baseDsn = getenv('RSDB_DSN') ?: 'pg://rsdb:rsdb@postgres:5432/rsdb_test';
if (str_starts_with($baseDsn, 'oci8')) {
    if (($argv[1] ?? 'main') !== 'main') {
        exit(0);
    }
    // Oracle: the kill/reconnect phases below use pg_terminate_backend. What matters
    // here on ZTS is the one `unsafe impl Send` that is not checked by the compiler:
    // LOB locators live inside the pooled connection, and a slot is used by one
    // thread, returned, then used by another (`unsafe impl Send for OraLob`).
    $setup = RsDataBaseConnect::getNewInstance($baseDsn, true);
    $setup->prepare("BEGIN EXECUTE IMMEDIATE 'CREATE TABLE rsdb_zts_lob (id NUMBER PRIMARY KEY, doc CLOB)'; EXCEPTION WHEN OTHERS THEN IF SQLCODE != -955 THEN RAISE; END IF; END;")->execute();
    $setup->prepare('DELETE FROM rsdb_zts_lob')->execute();
    $setup->commit();
    $setup->close();
    $done = run_threads(12, function (int $i) use ($baseDsn): int {
        $c = null;
        try {
            $c = RsDataBaseConnect::getInstance($baseDsn, true);
            $c->beginTransaction();
            $q = $c->prepare('INSERT INTO rsdb_zts_lob (id, doc) VALUES (:id, EMPTY_CLOB())');
            $q->bindValue(':id', $i);
            if (!$q->execute()) {
                throw new RuntimeException("insert failed in thread $i: " . (string) $q->getErrorMessage());
            }
            $lob = $c->prepare('SELECT doc FROM rsdb_zts_lob WHERE id = :id FOR UPDATE')->bindValue(':id', $i)->fetchLobStream('doc');
            $text = str_pad("thread $i: ", 100000, 'x'); // 100 KB, > one chunk
            if ($lob->write($text) !== strlen($text)) {
                throw new RuntimeException("short write in thread $i");
            }
            $lob->seek(0);
            $read = '';
            while (($chunk = $lob->read(65536)) !== null) {
                $read .= $chunk;
            }
            $lob->close();
            if ($read !== $text) {
                throw new RuntimeException("clob round-trip mismatch in thread $i: " . strlen($read));
            }
            $c->commit();
            return 1;
        } finally {
            $c?->close();
        }
    });
    $db = RsDataBaseConnect::getInstance($baseDsn, true);
    $len = (int) scalar($db, 'SELECT SUM(dbms_lob.getlength(doc)) AS n FROM rsdb_zts_lob');
    if (count($done) !== 12 || $len !== 12 * 100000) {
        fail("expected 12 CLOBs of 100000 bytes, got rows=" . count($done) . " len=$len");
    }
    if (count_status('busy') !== 1) {
        fail('leases leaked after threads finished: busy=' . count_status('busy'));
    }
    echo "phase O: 12 threads wrote and read back a CLOB each; waits=" . stats()['waits'] . "\n";
    echo "ZTS STRESS OK (oracle lob)\n";
    exit(0);
}
$phase = $argv[1] ?? 'main';

function fail(string $m): never
{
    fwrite(STDERR, "FAIL: $m\n");
    exit(1);
}
function stats(): array
{
    return RsDataBaseConnect::getPoolStats();
}
function count_status(string $st): int
{
    $n = 0;
    foreach (RsDataBaseConnect::getConnections() as $c) {
        if ($c['status'] === $st) {
            $n++;
        }
    }
    return $n;
}
function scalar(RsDataBaseConnect $db, string $sql): mixed
{
    $q = $db->prepare($sql);
    if (!$q->execute()) {
        fail("query failed: $sql " . (string) $q->getErrorMessage());
    }
    $row = array_change_key_case($q->fetchRow() ?? [], CASE_LOWER);
    return reset($row);
}
function run_threads(int $n, callable $body): array
{
    $futures = [];
    for ($i = 0; $i < $n; $i++) {
        $futures[] = \parallel\run($body, [$i]);
    }
    $out = [];
    foreach ($futures as $f) {
        $out[] = $f->value(); // rethrows the thread's exception
    }
    return $out;
}

if ($phase === 'timeout') {
    $max = (int) ini_get('rs_database_connect.max_connections_per_process');
    $held = [];
    for ($i = 0; $i < $max; $i++) {
        $held[] = RsDataBaseConnect::getNewInstance($baseDsn, true);
        $held[$i]->ping();
    }
    $results = run_threads(6, function (int $i) use ($baseDsn): string {
        try {
            $db = RsDataBaseConnect::getInstance($baseDsn, true);
            $db->ping();
            $db->close();
            return 'leased';
        } catch (RsDataBasePoolTimeoutException $e) {
            return 'timeout';
        } catch (RsDataBasePoolExhaustedException $e) {
            return 'exhausted';
        }
    });
    $counts = array_count_values($results);
    echo 'timeout phase: ' . json_encode($counts) . "\n";
    if (($counts['timeout'] ?? 0) !== 6) {
        fail('every waiter must time out: ' . json_encode($counts));
    }
    echo "TIMEOUT PHASE OK\n";
    exit(0);
}

// ------------------------------------------------------------------ main phase
$max = (int) ini_get('rs_database_connect.max_connections_per_process');
$db = RsDataBaseConnect::getInstance($baseDsn, true);
$db->prepare('CREATE TABLE IF NOT EXISTS rsdb_stress (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v text)')->execute();
$db->prepare('TRUNCATE rsdb_stress')->execute();
$db->commit(); // PostgreSQL: the implicit transaction of the main thread must end so other connections see the table
RsDataBaseConnect::resetPoolStats();

// 1) 30 threads, one DSN, $max slots: FIFO waits, nobody exhausted, nobody leaks a lease.
$t0 = microtime(true);
$done = run_threads(30, function (int $i) use ($baseDsn): int {
    $c = null;
    try {
        $c = RsDataBaseConnect::getInstance($baseDsn, true);
        for ($k = 0; $k < 10; $k++) {
            $q = $c->prepare('INSERT INTO rsdb_stress (v) VALUES (:v) RETURNING id');
            $q->bindValue(':v', "t$i-$k");
            if (!$q->execute()) {
                throw new RuntimeException("insert failed in thread $i: " . (string) $q->getErrorMessage());
            }
            $row = array_change_key_case($q->fetchRow() ?? [], CASE_LOWER);
            if (!isset($row['id'])) {
                throw new RuntimeException("no RETURNING id in thread $i");
            }
        }
        $c->commit(); // autocommit is off by design: uncommitted work is rolled back at close()
        return 1;
    } finally {
        $c?->close();
    }
});
$elapsed = microtime(true) - $t0;
$s = stats();
echo "phase 1: 30 threads / $max slots in {$elapsed}s; waits={$s['waits']} exhausted={$s['pool_exhausted']} timeouts={$s['pool_timeouts']}\n";
if (count($done) !== 30) {
    fail('threads did not all complete');
}
if ($s['waits'] < 1) {
    fail("with 30 threads on $max slots somebody must have waited");
}
if ($s['pool_exhausted'] !== 0 || $s['pool_timeouts'] !== 0) {
    fail('no exhaustion / timeout expected with a 20 s wait');
}
if (count_status('busy') !== 1) {
    fail('leases leaked after threads finished: busy=' . count_status('busy'));
}
$db->commit(); // the main thread's snapshot must be refreshed to see the threads' commits
$n = (int) scalar($db, 'SELECT count(*) AS n FROM rsdb_stress');
if ($n !== 300) {
    fail("expected 300 rows, got $n");
}
echo "phase 1 OK (300 rows, no leaks)\n";

// 2) Several DSNs (distinct pool keys via application_name): two more pools.
$sep = str_contains($baseDsn, '?') ? '&' : '?';
$dsnA = $baseDsn . $sep . 'application_name=stress_a';
$dsnB = $baseDsn . $sep . 'application_name=stress_b';
$before = RsDataBaseConnect::getConnectionCount();
run_threads(10, function (int $i) use ($dsnA, $dsnB): int {
    $dsn = $i % 2 === 0 ? $dsnA : $dsnB;
    $c = null;
    try {
        $c = RsDataBaseConnect::getInstance($dsn, true);
        // functions of the parent script are not visible in parallel threads: inline query
        $q = $c->prepare('SELECT 1 AS one');
        $row = $q->execute() ? array_change_key_case($q->fetchRow() ?? [], CASE_LOWER) : [];
        if (($row['one'] ?? 0) !== 1) {
            throw new RuntimeException("dsn query failed in thread $i");
        }
        $c->commit();
        return 1;
    } finally {
        $c?->close();
    }
});
$after = RsDataBaseConnect::getConnectionCount();
echo "phase 2: connections before=$before after=$after\n";
if ($after < $before + 2) {
    fail('two additional pools expected');
}
if (count_status('busy') !== 1) {
    fail('leases leaked after phase 2');
}
echo "phase 2 OK (several DSNs)\n";

// 3) Thread death inside a transaction: closing (the thread's cleanup) rolls
//    back and frees the slot; the exception still reaches the main thread.
$db->commit();
$n0 = (int) scalar($db, 'SELECT count(*) AS n FROM rsdb_stress');
$f = \parallel\run(function () use ($baseDsn): void {
    $c = RsDataBaseConnect::getInstance($baseDsn, true);
    try {
        $c->beginTransaction();
        $c->prepare("INSERT INTO rsdb_stress (v) VALUES ('doomed')")->execute();
        throw new RuntimeException('thread dies mid-transaction');
    } finally {
        $c?->close();
    }
});
try {
    $f->value();
    fail('the thread should have died');
} catch (Throwable $e) {
    echo 'phase 3: thread died as expected: ' . get_class($e) . "\n";
}
$db->commit();
$n1 = (int) scalar($db, 'SELECT count(*) AS n FROM rsdb_stress');
if ($n1 !== $n0) {
    fail("transaction of the dead thread was not rolled back ($n0 -> $n1)");
}
if (count_status('busy') !== 1) {
    fail('lease of the dead thread leaked: busy=' . count_status('busy'));
}
echo "phase 3 OK (rollback + slot freed on close)\n";

// 4) Transparent reconnect after a server-side kill of an idle pooled connection.
$pid = (int) scalar($db, 'SELECT pg_backend_pid() AS pid');
$db->commit();
$killer = RsDataBaseConnect::getNewInstance($baseDsn, true); // a different slot than $db's
$db->close();                                                            // $db's slot becomes free (pid)
$killer->prepare('SELECT pg_terminate_backend(:pid) AS killed')->bindValue(':pid', $pid)->execute();
$killer->close();
usleep(5000); // > idle_validate_ms: the next acquire validates the idle slot and reconnects
RsDataBaseConnect::resetPoolStats();
$db = RsDataBaseConnect::getInstance($baseDsn, true);
if ($db->ping() !== true) {
    fail('ping after kill');
}
$s = stats();
echo "phase 4: reconnects={$s['reconnects']} validation_failures={$s['validation_failures']}\n";
if ($s['reconnects'] < 1) {
    fail('the killed idle connection must have been replaced transparently');
}
echo "phase 4 OK (transparent reconnect)\n";

echo "ZTS STRESS OK\n";
