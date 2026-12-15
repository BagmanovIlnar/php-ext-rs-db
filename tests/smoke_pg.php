<?php
/**
 * Smoke test against a live PostgreSQL (CI / local).
 *
 * Env: RSDB_DSN (required), extension loaded via -d extension=…
 *
 * Do not put side effects inside assert(): on CI zend.assertions=-1 skips them.
 */
declare(strict_types=1);

function fail(string $msg): never
{
    fwrite(STDERR, $msg . "\n");
    exit(1);
}

function must_true(bool $ok, string $msg): void
{
    if (!$ok) {
        fail($msg);
    }
}
function q1(RsDataBaseConnect $db, string $sql): mixed
{
    $st = $db->prepare($sql);
    must_true($st->execute(), $st->getErrorMessage() ?? 'execute');
    $row = $st->fetchRow();
    return $row === null ? null : array_values($row)[0];
}

$dsn = getenv('RSDB_DSN') ?: 'pg://rsdb:rsdb@127.0.0.1:5432/rsdb_test';

if (!extension_loaded('rs_database_connect')) {
    fail('extension not loaded');
}

must_true(RsDataBaseConnect::isSupported('pg'), 'pg driver not supported');

$db = RsDataBaseConnect::getInstance($dsn, true);
must_true($db->isConnection(), 'not connected');
must_true($db->getDriver() === 'pg', 'driver != pg');
must_true(str_contains($db->getAddress(), '***'), 'password not masked');

$same = RsDataBaseConnect::getInstance($dsn, true);
must_true($same === $db, 'getInstance must return same object');

$db->beginTransaction();

$ddl = $db->prepare('CREATE TABLE IF NOT EXISTS smoke_org (id serial PRIMARY KEY, name text, active boolean)');
must_true($ddl->execute(), $ddl->getErrorMessage() ?? 'ddl failed');

$ins = $db->prepare(
    'INSERT INTO smoke_org (name, active) VALUES (:name, :active) RETURNING id INTO :newId'
);
$newId = null;
$ins->bindValue('name', 'Acme', -1, RsDataBasePrepare::STRING);
$ins->bindValue('active', true, -1, RsDataBasePrepare::BOOLEAN);
$ins->bind('newId', $newId, -1, RsDataBasePrepare::INTEGER);
must_true(
    $ins->execute(),
    sprintf('[%s] %s', (string) $ins->getErrorCode(), (string) $ins->getErrorMessage())
);
must_true(is_int($newId) && $newId > 0, 'RETURNING INTO did not set newId');

// regression: a failing INTO statement (and a failing DO block) inside a transaction left
// the level at 2, so rollBack() targeted a savepoint that never existed
$bad = $db->prepare('INSERT INTO smoke_org_no_such (name) VALUES (:name) RETURNING id INTO :id');
$id = null;
$bad->bind('id', $id, -1, RsDataBasePrepare::INTEGER)->bindValue('name', 'x');
must_true(!$bad->execute() && $db->getTransactionLevel() === 1, 'level after a failed RETURNING INTO');
$blk = $db->prepare('BEGIN :resultMessage := upper(:sourceMessage); END;');
$msg = null;
$blk->bind('resultMessage', $msg, -1, RsDataBasePrepare::STRING)->bindValue('sourceMessage', 'x');
must_true($blk->execute() && $db->getTransactionLevel() === 1, 'level after a block');

// regression: the statement cache (20 entries) deallocated everything *after* preparing the
// statement that crossed the eviction threshold, so executing it failed with "prepared
// statement does not exist"
for ($i = 0; $i < 25; $i++) {
    must_true((int) q1($db, "SELECT $i AS x") === $i, "statement cache churn at $i");
}
must_true(q1($db, 'SELECT 42 AS x') === 42, 'statement after cache churn');
// ...and an evicted statement is deallocated on the server when its last handle is dropped:
// 30 distinct statements through a 20-entry cache leave at most the 20 cached ones (+ this count)
$c = RsDataBaseConnect::getNewInstance($dsn, false);
for ($i = 0; $i < 30; $i++) {
    q1($c, "SELECT $i AS x");
}
$n = q1($c, 'SELECT count(*) FROM pg_prepared_statements');
$c->close();
must_true($n <= 21, 'evicted statements are deallocated on the server: ' . $n . ' left');

$sel = $db->prepare('SELECT id, name, active FROM smoke_org WHERE id = :id');
$sel->bindValue('id', $newId, -1, RsDataBasePrepare::INTEGER);
must_true(
    $sel->execute(),
    sprintf('select failed: [%s] %s', (string) $sel->getErrorCode(), (string) $sel->getErrorMessage())
);
$row = $sel->fetchRow();
must_true(is_array($row), 'fetchRow expected array');
must_true(($row['ID'] ?? $row['id'] ?? null) == $newId, 'id mismatch');
must_true(($row['NAME'] ?? $row['name'] ?? null) === 'Acme', 'name mismatch');

$blk = $db->prepare(<<<'SQL'
BEGIN
    :resultMessage := upper(:sourceMessage);
    :resultLength := length(:resultMessage);
END;
SQL);
$blk->bindValue('sourceMessage', 'документ', 4000, RsDataBasePrepare::STRING);
$resultMessage = null;
$resultLength = null;
$blk->bind('resultMessage', $resultMessage, 4000, RsDataBasePrepare::STRING)
    ->bind('resultLength', $resultLength, -1, RsDataBasePrepare::INTEGER);
must_true($blk->execute(), $blk->getErrorMessage() ?? 'block failed');
must_true($resultMessage === 'ДОКУМЕНТ', 'OUT resultMessage mismatch');
must_true($resultLength === 8, 'OUT resultLength mismatch');

$arr = $db->prepare('SELECT :ids::bigint[] AS ids');
$arr->bindValue('ids', [10, 20, 30], -1, RsDataBasePrepare::COLLECTION, 'D_CL_ID');   // legacy Oracle label: ignored by PG
must_true($arr->execute(), $arr->getErrorMessage() ?? 'collection failed');
$arow = $arr->fetchRow();
must_true(is_array($arow), 'collection fetchRow');
$ids = $arow['IDS'] ?? $arow['ids'] ?? null;
must_true(is_array($ids) && count($ids) === 3, 'collection result');

// PG has no TDO: COLLECTION without one is a plain array too
$arr = $db->prepare('SELECT :ids::bigint[] AS ids');
$arr->bindValue('ids', [10, 20, 30], -1, RsDataBasePrepare::COLLECTION);
must_true($arr->execute(), $arr->getErrorMessage() ?? 'collection without TDO failed');
must_true(array_values($arr->fetchRow()['IDS'] ?? []) === [10, 20, 30], 'collection without TDO result');

// DO block: an all-int array is declared bigint[] (plan §7), anything else text[].
// Only the row inserted above can match (0 / -1 never exist in a serial column), so the
// test does not depend on what earlier runs left in the table.
$ids = [$newId, 0, -1]; $n = 0;
$blk = $db->prepare('BEGIN :n := (SELECT count(*) FROM smoke_org WHERE id = ANY(:ids)); END;');
$blk->bindValue('ids', $ids, -1, RsDataBasePrepare::ARRAY)->bind('n', $n, -1, RsDataBasePrepare::INTEGER);
must_true($blk->execute(), $blk->getErrorMessage() ?? 'block int array failed');
must_true($n === 1, "block int array: expected 1 row, got " . var_export($n, true));
$codes = ['007', '8']; $joined = '';
$blk = $db->prepare("BEGIN :s := array_to_string(:ids, '|'); END;");
$blk->bindValue('ids', $codes, -1, RsDataBasePrepare::ARRAY)->bind('s', $joined, 4000, RsDataBasePrepare::STRING);
must_true($blk->execute(), $blk->getErrorMessage() ?? 'block text array failed');
must_true($joined === '007|8', "block text array: leading zero lost? got " . var_export($joined, true));
// OUT array elements follow the declared variable type, never the look of the text
$out = [];
$blk = $db->prepare("BEGIN :o := ARRAY['007','8']::text[]; END;");
$blk->bind('o', $out, -1, RsDataBasePrepare::ARRAY);
must_true($blk->execute(), $blk->getErrorMessage() ?? 'block OUT text array failed');
must_true($out === ['007', '8'], "OUT text array sniffed into ints? got " . json_encode($out));
$out = [0];
$blk = $db->prepare('BEGIN :o := ARRAY[4,5,6]::bigint[]; END;');
$blk->bind('o', $out, -1, RsDataBasePrepare::ARRAY);
must_true($blk->execute(), $blk->getErrorMessage() ?? 'block OUT int array failed');
must_true($out === [4, 5, 6], "OUT int array: expected [4,5,6], got " . json_encode($out));
// a nested array literal in an OUT parameter is refused, not returned as "{1", "2}", ... (audit round 14)
$out = [];
$blk = $db->prepare("BEGIN :o := '{{1,2},{3,4}}'::text; END;");
$blk->bind('o', $out, -1, RsDataBasePrepare::ARRAY);
$nested = null;
try {
    if ($blk->execute() === false) {
        $nested = (string) $blk->getErrorMessage();
    }
} catch (RsDataBaseException $e) {
    $nested = $e->getMessage();
}
must_true($nested !== null && str_contains($nested, 'nested arrays are not supported'), 'nested OUT array refused: ' . var_export([$nested, $out], true));

$clob = $db->prepare('SELECT length(:body) AS n');
$clob->bindValue('body', str_repeat('я', 100), -1, RsDataBasePrepare::CLOB);
must_true($clob->execute(), $clob->getErrorMessage() ?? 'clob failed');
$crow = $clob->fetchRow();
must_true(($crow['N'] ?? $crow['n'] ?? null) == 100, 'clob length');

$bad = $db->prepare('SELECT * FROM smoke_org_missing_table_xyz');
$okBad = $bad->execute();
must_true($okBad === false, 'expected failing execute');
$ok2 = $db->prepare('SELECT 1 AS x');
must_true($ok2->execute(), 'tx should still work with statement_rollback=on');
// the failed statement's RSDB_STMT must be gone: a leftover would be destroyed by the next statement's
// same-name SAVEPOINT together with the user savepoint created in between → commit() of a dead savepoint
$db->beginTransaction();
must_true($db->getTransactionLevel() === 2, 'nested level after a failed statement');
must_true($db->prepare('SELECT 1 AS x')->execute(), 'statement after the nested begin');
must_true($db->commit() && $db->getTransactionLevel() === 1, 'nested commit after a failed statement: ' . ($db->getErrorMessage() ?? 'ok'));

// ---- executeStreaming: rows pulled in batches (bug.md §9 P3 / §11.1) ----
$db->prepare('CREATE TABLE IF NOT EXISTS smoke_stream (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, v text)')->execute();
$db->prepare('TRUNCATE smoke_stream')->execute();
$ins = $db->prepare('INSERT INTO smoke_stream (v) VALUES (:v)');
$v = '';
$ins->bind('v', $v); // by reference: the value is read at execute()
for ($i = 0; $i < 250; $i++) {
    $v = "row$i";
    must_true($ins->execute(), $ins->getErrorMessage() ?? 'insert');
}
$st = $db->prepare('SELECT id, v FROM smoke_stream ORDER BY id');
must_true($st->executeStreaming(40), $st->getErrorMessage() ?? 'executeStreaming');
$n = 0;
$lastId = 0;
while (($r = $st->fetchRow()) !== null) {
    $n++;
    $id = (int) ($r['ID'] ?? $r['id']);
    must_true($id > $lastId, 'stream order');
    $lastId = $id;
}
must_true($n === 250, "streamed rows: $n");
must_true($st->fetchRow() === null, 'fetchRow after the end');
must_true($st->fetchRows(10) === [], 'fetchRows after the end');
$st->executeStreaming(7);
must_true(count($st->fetchAllRows()) === 250, 'fetchAllRows while streaming');
$st->executeStreaming(7);
$b = $st->fetchRows(50);
must_true(count($b) === 50, 'fetchRows(50) across batch boundaries');
$b2 = $st->fetchRows(50);
must_true(count($b2) === 50 && $b2[0]['ID'] === $b[49]['ID'] + 1, 'fetchRows continues');
// a plain execute() on the same statement after streaming works, and free() ends the stream
must_true($st->execute() && count($st->fetchAllRows()) === 250, 'execute after streaming');
$st->executeStreaming(5);
$st->free();
$other = $db->prepare('SELECT count(*) AS n FROM smoke_stream');
must_true($other->execute() && (int) $other->fetchRow()['N'] === 250, 'statement after a freed stream');

// ---- transaction guard + named savepoints (bug.md §11.2 / §11.6) ----
// (the outer explicit transaction is still open here: the guard nests via a savepoint)
$lvl = $db->getTransactionLevel();
$r = $db->transaction(function () use ($db, $lvl) {
    return $db->prepare('SELECT 1 AS one')->execute() && $db->getTransactionLevel() === $lvl + 1 ? 'ok' : 'no';
});
must_true($r === 'ok' && $db->getTransactionLevel() === $lvl, 'transaction guard commit: ' . var_export($r, true) . ' level=' . $db->getTransactionLevel());
$threw = false;
try {
    $db->transaction(function () use ($db) {
        $db->prepare("INSERT INTO smoke_stream (v) VALUES ('rolled back')")->execute();
        throw new RuntimeException('boom');
    });
} catch (RuntimeException $e) {
    $threw = true;
}
must_true($threw && $db->getTransactionLevel() === $lvl, 'transaction guard rollback on exception');
$cnt = $db->prepare("SELECT count(*) AS n FROM smoke_stream WHERE v = 'rolled back'");
$cnt->execute();
must_true((int) $cnt->fetchRow()['N'] === 0, 'guard rolled the insert back');
must_true($db->transaction(function () { return false; }) === false && $db->getTransactionLevel() === $lvl, 'guard on false');
// the guard owns its level: a callback that leaves beginTransaction() open does not leak it
$r = $db->transaction(function () use ($db) {
    $db->beginTransaction();
    return 'left open';
});
must_true($r === 'left open' && $db->getTransactionLevel() === $lvl, 'guard closes the level the callback left open: level=' . $db->getTransactionLevel());
$r = $db->transaction(function () use ($db) {
    $db->beginTransaction();
    $db->prepare("INSERT INTO smoke_stream (v) VALUES ('guard-unbalanced')")->execute();
    return false;
});
$cnt->execute();
must_true($r === false && (int) $cnt->fetchRow()['N'] === 0 && $db->getTransactionLevel() === $lvl, 'guard rolls back the unbalanced level on false');
$db->beginTransaction();
$db->savepoint('sp1');
$db->prepare("INSERT INTO smoke_stream (v) VALUES ('after sp')")->execute();
$db->rollBackTo('sp1');
$cnt = $db->prepare("SELECT count(*) AS n FROM smoke_stream WHERE v = 'after sp'");
$cnt->execute();
must_true((int) $cnt->fetchRow()['N'] === 0, 'rollBackTo(sp1)');
$db->prepare("INSERT INTO smoke_stream (v) VALUES ('kept')")->execute();
$db->savepoint('sp2');
$db->prepare("INSERT INTO smoke_stream (v) VALUES ('dropped')")->execute();
$db->rollBackTo('sp2');
// a savepoint survives rollBackTo() and can be used again
$db->prepare("INSERT INTO smoke_stream (v) VALUES ('dropped2')")->execute();
$db->rollBackTo('sp2');
$db->releaseSavepoint('sp2');
$db->releaseSavepoint('sp1');
must_true($db->getTransactionLevel() === $lvl + 1, 'named savepoints leave the level alone: ' . $db->getTransactionLevel());
$db->commit();
$cnt = $db->prepare("SELECT count(*) AS n FROM smoke_stream WHERE v LIKE 'dropped%'");
$cnt->execute();
must_true((int) $cnt->fetchRow()['N'] === 0, 'named savepoint effects');
$cnt = $db->prepare("SELECT count(*) AS n FROM smoke_stream WHERE v = 'kept'");
$cnt->execute();
must_true((int) $cnt->fetchRow()['N'] === 1, 'named savepoint keeps earlier work');

// ---- releaseSavepoint() of a non-last savepoint: the server discards every later one, the level follows ----
$db->savepoint('outer_sp');
$db->beginTransaction(); // nested: SAVEPOINT after outer_sp, level + 1
$db->savepoint('inner_sp');
must_true($db->getTransactionLevel() === $lvl + 1, 'nested level before release');
$db->releaseSavepoint('outer_sp'); // outer_sp, the nested savepoint and inner_sp are all gone on the server
must_true($db->getTransactionLevel() === $lvl, 'level after releasing an earlier savepoint: ' . $db->getTransactionLevel());
$db->beginTransaction(); // must target a fresh savepoint, not the vanished one
$db->commit();
must_true($db->getTransactionLevel() === $lvl, 'level after a nested commit following the release');

// ---- execute(reconnect: true) recovers a connection the server killed (level 0) ----
$r = RsDataBaseConnect::getNewInstance($dsn, true);
$q = $r->prepare('SELECT 1 AS one');
$lost = false;
try { $r->prepare('SELECT pg_terminate_backend(pg_backend_pid())')->execute(); } catch (RsDataBaseConnectionException $e) { $lost = true; }
must_true($lost && !empty($r->getErrorInfo()['connection_lost']), 'server-closed session reported as lost: ' . var_export($r->getErrorInfo(), true));
$refused = false;
try { $q->execute(); } catch (RsDataBaseConnectionException $e) { $refused = str_contains($e->getMessage(), 'broken'); }
must_true($refused, 'broken connection refuses execute() without reconnect');
$ok = false;
try { $ok = $q->execute(true); } catch (Throwable $e) { }
must_true($ok === true && (int) $q->fetchRow()['ONE'] === 1, 'execute(true) reconnects a broken connection: ' . ($q->getErrorMessage() ?? 'ok'));
$r->close();

// ---- lost inside a transaction: prepare() refuses at once, execute(true) does not reconnect under an open transaction, rollBack() + beginTransaction() do ----
$r = RsDataBaseConnect::getNewInstance($dsn, false);
$r->beginTransaction();
$q = $r->prepare('SELECT 1 AS one');
try { $r->prepare('SELECT pg_terminate_backend(pg_backend_pid())')->execute(); } catch (RsDataBaseConnectionException $e) { /* the backend is gone */ }
$msg = 'no exception';
try { $r->prepare('SELECT 1 AS one'); } catch (RsDataBaseException $e) { $msg = $e->getMessage(); }
must_true(str_contains($msg, 'broken'), 'prepare() on a lost connection refuses immediately: ' . $msg);
$msg = 'no exception';
try { $q->execute(true); } catch (RsDataBaseException $e) { $msg = $e->getMessage(); }
must_true(str_contains($msg, 'broken') && $r->getTransactionLevel() === 1, 'execute(true) does not reconnect under an open transaction, the level is kept: ' . $msg . ' level=' . $r->getTransactionLevel());
$msg = 'no exception';
try { $r->rollBack(); $r->beginTransaction(); $fresh = $r->prepare('SELECT 1 AS one')->execute(); } catch (RsDataBaseException $e) { $msg = $e->getMessage(); }
must_true($msg === 'no exception' && $fresh === true && $r->getTransactionLevel() === 1, 'rollBack() then beginTransaction() recover the connection: ' . $msg . ' level=' . $r->getTransactionLevel());
$msg = 'no exception';
try { $q->execute(true); } catch (RsDataBaseException $e) { $msg = $e->getMessage(); }
must_true(str_contains($msg, 'no longer valid'), 'a statement prepared before the recovery refuses: ' . $msg);
$r->rollBack();
$r->close();

// ---- the statement rollback itself fails (the connection died under the statement): rollBackTo() reports the loss, rollBack() recovers ----
$r = RsDataBaseConnect::getNewInstance($dsn, false);
$one = $r->prepare('SELECT 1 AS one');
$r->beginTransaction();
$r->savepoint('sp');
try { $r->prepare('SELECT pg_terminate_backend(pg_backend_pid())')->execute(); } catch (RsDataBaseConnectionException $e) { /* the backend is gone */ }
$msg = 'no exception';
try { $r->rollBackTo('sp'); } catch (RsDataBaseException $e) { $msg = $e->getMessage(); }
must_true(str_contains($msg, 'broken') && $r->getTransactionLevel() === 1, 'rollBackTo() on a dead connection reports the loss, the level is kept: ' . $msg . ' level=' . $r->getTransactionLevel());
$msg = 'no exception';
try { $r->rollBack(); $fresh = $r->prepare('SELECT 1 AS one')->execute(); } catch (RsDataBaseException $e) { $msg = $e->getMessage(); }
must_true($msg === 'no exception' && $fresh === true && $r->getTransactionLevel() === 0 && q1($r, 'SELECT 1 AS one') === 1, 'rollBack() recovers after a failed statement rollback: ' . $msg . ' level=' . $r->getTransactionLevel());
$r->close();

// ---- a full pool (max_connections_per_process = 2: $db + one more) and a lost connection: the broken lease is replaced in place ----
$p1 = RsDataBaseConnect::getNewInstance($dsn, true);
$full = false;
try { RsDataBaseConnect::getNewInstance($dsn, true); } catch (RsDataBasePoolExhaustedException $e) { $full = true; }
must_true($full, 'a full pool refuses a third connection');
$one = $p1->prepare('SELECT 1 AS one');
try { $p1->prepare('SELECT pg_terminate_backend(pg_backend_pid())')->execute(); } catch (RsDataBaseConnectionException $e) { /* the backend is gone */ }
must_true($one->execute(true) && (int) $one->fetchRow()['ONE'] === 1, 'the broken lease is replaced while the pool is full: ' . ($p1->getErrorMessage() ?? 'ok'));
$p1->close();

// ---- the server ends an idle session: 25P03 idle-in-transaction (the normal state between statements here) and 57P05 idle after commit() ----
$i = RsDataBaseConnect::getNewInstance($dsn, false); // not pooled: DISCARD ALL would reset the settings
$i->prepare("SET idle_in_transaction_session_timeout = '1s'")->execute();
usleep(1500000);
$q = $i->prepare('SELECT 1 AS one');
$msg = 'no exception';
try { $q->execute(); } catch (RsDataBaseConnectionException $e) { $msg = $e->getMessage(); }
must_true(($i->getErrorInfo()['code'] ?? '') === '25P03', "idle_in_transaction_session_timeout → 25P03 connection_lost: $msg " . var_export($i->getErrorInfo(), true));
must_true($q->execute(true) && (int) $q->fetchRow()['ONE'] === 1, 'reconnected after 25P03');
$i->prepare("SET idle_session_timeout = '1s'")->execute(); // PG >= 14
$i->commit(); // idle outside a transaction
$q = $i->prepare('SELECT 1 AS one'); // prepared before the loss: prepare() refuses a broken connection
usleep(1500000);
$msg = 'no exception';
try { $i->prepare('SELECT 1 AS one')->execute(); } catch (RsDataBaseConnectionException $e) { $msg = $e->getMessage(); }
must_true(($i->getErrorInfo()['code'] ?? '') === '57P05', "idle_session_timeout → 57P05 connection_lost: $msg " . var_export($i->getErrorInfo(), true));
must_true($q->execute(true) && (int) $q->fetchRow()['ONE'] === 1, 'reconnected after 57P05');
$i->close();

// ---- statement_rollback covers the streaming and LOB paths: an SQL error there must not abort the transaction ----
$db->beginTransaction(); // nested: the outer transaction is still open here
$lvl = $db->getTransactionLevel();
$code = 'no error';
try { if (!$db->prepare('SELECT * FROM smoke_missing_table_xyz')->executeStreaming(2)) { $code = $db->getErrorInfo()['code'] ?? ''; } } catch (RsDataBaseException $e) { $code = $db->getErrorInfo()['code'] ?? ''; }
must_true($code === '42P01', "streaming open error 42P01: $code");
$ok = $db->prepare('SELECT 1 AS x')->execute();
must_true($ok && $db->getTransactionLevel() === $lvl, "transaction usable after a failed streaming open: ok=" . var_export($ok, true) . " level=" . $db->getTransactionLevel() . " err=" . ($db->getErrorMessage() ?? 'none'));
$st = $db->prepare('SELECT 1 / (i - 3) AS d FROM generate_series(1, 10) AS i');
must_true($st->executeStreaming(2), 'stream with a future division by zero opened');
$rows = 0;
$code = 'no error';
try { while ($st->fetchRow() !== null) { $rows++; } } catch (RsDataBaseException $e) { $code = $db->getErrorInfo()['code'] ?? ''; }
if ($code === 'no error') { $code = $st->getErrorInfo()['code'] ?? $db->getErrorInfo()['code'] ?? ''; }
must_true($rows === 2 && $code === '22012', "mid-stream error after $rows rows: $code");
must_true($db->prepare('SELECT 1 AS x')->execute(), 'transaction usable after a mid-stream error: ' . ($db->getErrorMessage() ?? 'ok'));
$code = 'no error';
try { if (!$db->prepare('SELECT CAST(4294967 AS oid) AS doc')->fetchLobStream('doc')) { $code = $db->getErrorInfo()['code'] ?? ''; } } catch (RsDataBaseException $e) { $code = $db->getErrorInfo()['code'] ?? ''; }
must_true($code === '42704', "lo_open of a missing large object 42704: $code");
must_true($db->prepare('SELECT 1 AS x')->execute() && $db->getTransactionLevel() === $lvl, 'transaction usable after a failed fetchLobStream: ' . ($db->getErrorMessage() ?? 'ok'));
$db->rollBack();

// ---- one operation at a time: transaction operations close the open stream (its service savepoint goes first) ----
$outer = $db->getTransactionLevel();
$st = $db->prepare('SELECT i FROM generate_series(1, 5) AS i');
must_true($st->executeStreaming(2) && (int) $st->fetchRow()['I'] === 1, 'stream opened');
$db->beginTransaction();
$rest = 0; $cut = null;
try { while ($st->fetchRow() !== null) { $rest++; } } catch (RsDataBaseException $e) { $cut = $e->getMessage(); }
must_true($rest === 1 && $cut !== null && str_contains($cut, 'closed by another operation') && $st->fetchRow() === null, "beginTransaction() closed the stream: the buffered row remains, then an error instead of a silent end (rest=$rest, " . var_export($cut, true) . ')');
must_true($db->prepare('SELECT 1 AS x')->execute() && $db->getTransactionLevel() === $outer + 1, 'statement works at level + 1: ' . ($db->getErrorMessage() ?? 'ok'));
$db->commit();
must_true($db->getTransactionLevel() === $outer && $db->prepare('SELECT 1 AS x')->execute(), 'commit back to the level, no stray savepoint: ' . ($db->getErrorMessage() ?? 'ok'));

// ---- REF CURSOR: FETCH ALL is a statement of its own; a failing cursor query is a failed statement, OUT values untouched ----
$db->beginTransaction();
$cur = null; $out = 'untouched';
$blk = $db->prepare("BEGIN OPEN :rc FOR SELECT 1 / (i - 3) FROM generate_series(1, 10) AS i; :s := 'changed'; END;");
$blk->bind('rc', $cur, -1, RsDataBasePrepare::CURSOR)->bind('s', $out, 4000, RsDataBasePrepare::STRING);
must_true(!$blk->execute() && (string) $blk->getErrorCode() === '22012', 'FETCH ALL of a failing cursor: ' . (string) $blk->getErrorCode() . ' ' . (string) $blk->getErrorMessage());
must_true($out === 'untouched' && $cur === null, 'OUT values untouched when FETCH ALL fails: ' . var_export($out, true));
must_true($db->prepare('SELECT 1 AS x')->execute() && $db->getTransactionLevel() === $outer + 1, 'transaction usable after a failing FETCH ALL: ' . ($db->getErrorMessage() ?? 'ok'));
$db->rollBack();

// ---- ping() on a dead backend marks the connection lost; the next execute(true) replaces it ----
$j = RsDataBaseConnect::getNewInstance($dsn, false);
$one = $j->prepare('SELECT 1 AS one'); // prepare() refuses a broken connection: prepare before the loss
try { $j->prepare('SELECT pg_terminate_backend(pg_backend_pid())')->execute(); } catch (RsDataBaseConnectionException $e) { /* the backend is gone */ }
usleep(300000);
must_true($j->ping() === false && ($j->getErrorInfo()['connection_lost'] ?? false), 'ping() on a killed backend: ' . var_export($j->getErrorInfo(), true));
must_true($one->execute(true) && (int) $one->fetchRow()['ONE'] === 1, 'reconnected after ping()');
$j->close();

// ---- statement_timeout (call_timeout_ms) survives discard_session() on return to the pool ----
$t = RsDataBaseConnect::getNewInstance($dsn, true);
$show = $t->prepare('SHOW statement_timeout');
$before = $show->execute() ? $show->fetchRow()['STATEMENT_TIMEOUT'] : null;
$t->close(); // released to the pool: SET statement_timeout=5000 ... DISCARD ALL ... RESET statement_timeout
$t = RsDataBaseConnect::getNewInstance($dsn, true);
$show = $t->prepare('SHOW statement_timeout');
$after = $show->execute() ? $show->fetchRow()['STATEMENT_TIMEOUT'] : null;
must_true($before !== null && $after === $before, "statement_timeout kept after reset: before=$before after=$after");
fwrite(STDOUT, "statement_timeout: before=$before after=$after\n");
$t->close();

// ---- classified errors (bug.md §12C) ----
$bad = $db->prepare('SELECT * FROM smoke_missing_table_xyz');
must_true($bad->execute() === false, 'missing table must fail');
$info = $bad->getErrorInfo();
must_true(is_array($info) && $info['kind'] === 'syntax' && $info['code'] === '42P01' && !$info['retryable'] && empty($info['connection_lost']), var_export($info, true));
must_true($db->getErrorInfo()['code'] === '42P01', 'connection error info mirrors the statement');
$db->prepare('CREATE TABLE IF NOT EXISTS smoke_uniq (k text PRIMARY KEY)')->execute();
$db->prepare('TRUNCATE smoke_uniq')->execute();
$db->prepare("INSERT INTO smoke_uniq VALUES ('a')")->execute();
$u = $db->prepare("INSERT INTO smoke_uniq VALUES ('a')");
must_true($u->execute() === false && $u->getErrorInfo()['kind'] === 'constraint' && $u->getErrorInfo()['code'] === '23505', 'unique violation classified: ' . var_export($u->getErrorInfo(), true));
must_true($db->prepare('SELECT 1 AS x')->execute(), 'statement_rollback keeps the transaction usable');

// ---- numeric special values (PostgreSQL 14+): Infinity / -Infinity / NaN must not decode as numbers ----
$q = $db->prepare("SELECT 'Infinity'::numeric AS a, '-Infinity'::numeric AS b, 'NaN'::numeric AS c");
$q->execute();
$row = $q->fetchRow();
must_true($row['A'] === 'Infinity' && $row['B'] === '-Infinity' && $row['C'] === 'NaN', 'numeric special values: ' . var_export($row, true));

// ---- fetchLobStream() needs exactly one row: an ambiguous query must not open (and let write) the first LOB ----
$twoRows = 'SELECT 1::oid AS doc UNION ALL SELECT 2::oid AS doc';
$n = 0;
$q = $db->prepare($twoRows);
if ($q->execute()) {
    while ($q->fetchRow() !== null) {
        $n++;
    }
}
must_true($n === 2, 'the fixture returns two rows: ' . $n . ' ' . ($db->getErrorMessage() ?? ''));
$level = $db->getTransactionLevel();
$lobErr = false;
try {
    $db->prepare($twoRows)->fetchLobStream('doc');
} catch (RsDataBaseException $e) {
    $lobErr = str_contains($e->getMessage(), 'more than one row, exactly one is required');
}
must_true($lobErr, 'fetchLobStream() on a multi-row query is refused: ' . ($e->getMessage() ?? 'no exception'));
must_true($db->getTransactionLevel() === $level && $db->prepare('SELECT 1 AS x')->execute(), 'connection and transaction level intact after the refused fetchLobStream: ' . ($db->getErrorMessage() ?? 'ok'));
$lobErr = false;
try {
    $db->prepare('SELECT 1::oid AS doc WHERE false')->fetchLobStream('doc');
} catch (RsDataBaseException $e) {
    $lobErr = str_contains($e->getMessage(), 'no row, exactly one is required');
}
must_true($lobErr, 'fetchLobStream() on a query without rows is refused: ' . ($e->getMessage() ?? 'no exception'));
// ...and an ambiguous query over many rows is refused without materialising them (RSS is Linux-only: skipped elsewhere)
$rss = static function (): int {
    preg_match('/VmRSS:\s+(\d+)/', (string) @file_get_contents('/proc/self/status'), $m);
    return (int) ($m[1] ?? 0);
};
$before = $rss();
if ($before > 0) {
    $lobErr = false;
    try {
        $db->prepare('SELECT g::oid AS doc FROM generate_series(1, 300000) AS g')->fetchLobStream('doc');
    } catch (RsDataBaseException $e) {
        $lobErr = str_contains($e->getMessage(), 'more than one row');
    }
    $grew = $rss() - $before;
    must_true($lobErr && $grew < 8192, 'a 300k-row ambiguous query is refused without materialising it: grew ' . $grew . ' kB');
}

// ---- transaction control belongs to the extension: every raw form is refused at prepare(), level and savepoints untouched ----
$level0 = $db->getTransactionLevel();
$db->beginTransaction();
$db->savePoint('sp_a');
$prepared = [];
foreach (['COMMIT WORK', '/* done */ COMMIT', 'COMMIT WRITE IMMEDIATE', 'ROLLBACK TO SAVEPOINT sp_a', 'ROLLBACK WORK', 'SAVEPOINT sp_b', 'RELEASE SAVEPOINT sp_a', 'RELEASE sp_a', 'END', 'ABORT', 'BEGIN WORK', 'BEGIN READ ONLY', 'BEGIN ISOLATION LEVEL SERIALIZABLE'] as $sql) {
    try {
        $db->prepare($sql);
        $prepared[] = $sql;
    } catch (RsDataBaseException $e) {
        // expected
    }
}
must_true($prepared === [] && $db->getTransactionLevel() === $level0 + 1 && $db->rollBackTo('sp_a') !== null && $db->getTransactionLevel() === $level0 + 1, 'raw transaction control is refused, the level and the savepoint survive: ' . json_encode($prepared) . ' level=' . $db->getTransactionLevel());
must_true($db->releaseSavePoint('sp_a') !== null && $db->rollBack() !== null && $db->getTransactionLevel() === $level0 && q1($db, 'SELECT 1 AS x') === 1, 'the transaction API still works after the refusals');

// ---- RETURNING … INTO: a name used as input and as target stays an input; a column count mismatch undoes the statement ----
$db->prepare('CREATE TABLE IF NOT EXISTS smoke_ret (id int PRIMARY KEY, a int, b int)')->execute();
$db->beginTransaction();
$db->prepare('DELETE FROM smoke_ret')->execute();
$db->prepare('INSERT INTO smoke_ret VALUES (1, 10, 100)')->execute();
$a = 10;
$st = $db->prepare('UPDATE smoke_ret SET a = :a + 1 WHERE id = 1 RETURNING a INTO :a')->bind('a', $a);
$ok = $st->execute();
must_true($ok === true && $a === 11 && q1($db, 'SELECT a FROM smoke_ret WHERE id = 1') === 11, 'RETURNING INTO with the same name as input: ' . var_export([$ok, $a, $st->getErrorMessage()], true));
$st = $db->prepare('UPDATE smoke_ret SET b = b + 1 WHERE id = 1 RETURNING id, a, b INTO :x')->bindValue('x', 0);
$ok = $st->execute();
$msg = (string) $st->getErrorMessage();
must_true($ok === false && str_contains($msg, 'returned 3 column(s) for 1 INTO target') && q1($db, 'SELECT b FROM smoke_ret WHERE id = 1') === 100, 'column count mismatch is an error and the statement is undone: ' . var_export([$ok, $msg, q1($db, 'SELECT b FROM smoke_ret WHERE id = 1')], true));
// a literal '$2' is not a parameter reference; comments anywhere in the INTO list are one clause
$st = $db->prepare("UPDATE smoke_ret SET a = a + 1 WHERE id = 1 RETURNING a || '\$2' AS v INTO :result");
$r = null;
$st->bind('result', $r);
$ok = $st->execute();
must_true($ok === true && $r === '12$2', "RETURNING INTO with a literal '\\$2' in the list: " . var_export([$ok, $r, $st->getErrorMessage()], true));
$st = $db->prepare('UPDATE smoke_ret SET b = b + 1 WHERE id = 1 RETURNING b INTO /* output value */ :result');
$r = null;
$st->bind('result', $r);
$ok = $st->execute();
must_true($ok === true && $r === 101, 'RETURNING INTO with a comment before the target: ' . var_export([$ok, $r, $st->getErrorMessage()], true));
$st = $db->prepare('UPDATE smoke_ret SET a = a + 1, b = b + 1 WHERE id = 1 RETURNING a /* first */, b INTO :x /* second */, :y');
$x = null;
$y = null;
$st->bind('x', $x);
$st->bind('y', $y);
$ok = $st->execute();
must_true($ok === true && $x === 13 && $y === 102, 'RETURNING INTO with comments between the targets: ' . var_export([$ok, $x, $y, $st->getErrorMessage()], true));
$db->rollBack();

// ---- access_mode=ro: a LOB opens read-only (INV_READ), reads work, write() is refused before the server ----
// ($db sits in an open transaction: the LOB is created and committed on a connection of its own)
$w = RsDataBaseConnect::getNewInstance($dsn, false);
$loid = (int) q1($w, 'SELECT lo_create(0) AS loid');
$lob = $w->prepare('SELECT CAST(:loid AS oid) AS doc')->bindValue('loid', $loid)->fetchLobStream('doc');
$lob->write('read-only test');
$lob->close();
$w->commit();
$w->close();
$ro = RsDataBaseConnect::getNewInstance($dsn . (str_contains($dsn, '?') ? '&' : '?') . 'access_mode=ro', false);
$roLob = $ro->prepare('SELECT CAST(:loid AS oid) AS doc')->bindValue('loid', $loid)->fetchLobStream('doc');
$roRead = $roLob->readAll();
$roWritable = $roLob->isWritable();
try {
    $roLob->seek(0);
    $roLob->write('x');
    $roWrite = 'written';
} catch (RsDataBaseException $e) {
    $roWrite = $e->getMessage();
}
$roLob->close();
$roOk = $ro->prepare('SELECT 1 AS x')->execute();
$ro->close();
must_true($roRead === 'read-only test' && $roWritable === false && str_contains($roWrite, 'read-only') && $roOk === true, 'access_mode=ro: LOB opens read-only, reads work, write() is refused: ' . var_export([$roRead, $roWritable, $roWrite, $roOk], true));

// ---- a self-referencing array bind is refused without recursion ----
$cyc = [];
$cyc[] = &$cyc;
$bindErr = false;
try {
    $db->prepare("SELECT unnest(:items ::bigint[]) AS v")->bindValue('items', $cyc)->execute();
} catch (RsDataBaseException $e) {
    $bindErr = str_contains($e->getMessage(), 'nested arrays');
}
must_true($bindErr, 'self-referencing array bind is refused');
unset($cyc[0], $cyc); // break the cycle: plain PHP leaks it at shutdown, valgrind would count it

// ---- array binds ignore keys (assoc, sparse): the values go in order; a nested array is refused before any conversion ----
$st = $db->prepare('SELECT unnest(:items ::text[]) AS v')->bindValue('items', ['a' => 'x', 7 => 'y']);
must_true($st->execute() && array_column($st->fetchAllRows(), 'V') === ['x', 'y'], 'assoc/sparse array binds its values in order: ' . ($db->getErrorMessage() ?? 'ok'));
$nested = false;
try { $db->prepare('SELECT unnest(:items ::text[]) AS v')->bindValue('items', [['a'], ['b']])->execute(); } catch (RsDataBaseException $e) { $nested = str_contains($e->getMessage(), 'nested arrays'); }
must_true($nested, 'nested array is a bind error before any conversion');
// string binds keep NUL and Unicode: the server refuses NUL in text, Unicode roundtrips byte-exact
$st = $db->prepare('SELECT :s AS s')->bindValue('s', "Привет\0x");
$nulErr = !$st->execute() && (str_starts_with((string) $st->getErrorInfo()['code'], '22') || str_contains((string) $st->getErrorMessage(), 'null byte'));
must_true($nulErr, 'NUL in a text bind is refused, not truncated: ' . var_export($st->getErrorInfo(), true));
$st = $db->prepare('SELECT :s AS s')->bindValue('s', 'Привет🙂');
must_true($st->execute() && $st->fetchRow()['S'] === 'Привет🙂', 'Unicode string bind roundtrips');

// ---- LOB streaming (bug.md §5.3 / §11.5): large object read/write in chunks ----
$db->prepare('CREATE TABLE IF NOT EXISTS smoke_lob (id int PRIMARY KEY, doc oid)')->execute();
$loidQ = $db->prepare('SELECT lo_create(0) AS loid');
must_true($loidQ->execute(), $loidQ->getErrorMessage() ?? 'lo_create');
$loid = (int) $loidQ->fetchRow()['LOID'];
must_true($loid > 0, 'loid');
$db->prepare('TRUNCATE smoke_lob')->execute();
$insLob = $db->prepare('INSERT INTO smoke_lob (id, doc) VALUES (:id, :loid)');
$insLob->bindValue('id', 1);
$insLob->bindValue('loid', $loid);
must_true($insLob->execute(), $insLob->getErrorMessage() ?? 'insert lob');
$lob = $db->prepare('SELECT doc FROM smoke_lob WHERE id = :id')->bindValue('id', 1)->fetchLobStream('doc');
must_true($lob instanceof RsDataBaseLob && $lob->isBinary() && $lob->getSize() === 0, 'lob stream');
$written = 0;
for ($i = 0; $i < 3; $i++) {
    $written += $lob->write(str_repeat(chr(65 + $i), 100000));
}
must_true($written === 300000 && $lob->getSize() === 300000, 'lob write');
$lob->seek(299990);
must_true($lob->read(100) === str_repeat('C', 10) && $lob->eof(), 'lob seek + eof');
$lob->seek(0);
$total = 0;
$chunks = 0;
while (($chunk = $lob->read(65536)) !== null) {
    $total += strlen($chunk);
    $chunks++;
}
must_true($total === 300000 && $chunks === 5 && $lob->eof(), "lob read $total/$chunks");
$lob->seek(0);
must_true(strlen($lob->readAll()) === 300000, 'lob readAll');
// seek past EOF is legal for a large object: the gap is zero-filled on write
$lob->seek(300010);
must_true($lob->eof() && $lob->read(1) === null && $lob->write('X') === 1 && $lob->getSize() === 300011, 'seek past EOF then write: size ' . $lob->getSize());
$lob->seek(300005);
must_true($lob->read(6) === "\0\0\0\0\0X" && $lob->getSize() === 300011, 'zero-filled gap: ' . $lob->getSize());
// an older LOB object must not address the newer LOB of the same connection
$lob2 = $db->prepare('SELECT doc FROM smoke_lob WHERE id = :id')->bindValue('id', 1)->fetchLobStream('doc');
$staleErr = false;
try {
    $lob->read(10);
} catch (RsDataBaseException $e) {
    $staleErr = str_contains($e->getMessage(), 'no longer active');
}
must_true($staleErr && $lob2->getSize() === 300011, 'older LOB object is inactive after a newer fetchLobStream()');
$far = [];
try { $lob2->seek(2 ** 31 + 100); $far['read'] = var_export($lob2->read(1), true); $far['eof'] = $lob2->eof(); $far['size'] = $lob2->getSize(); $lob2->seek(0); $far['back'] = var_export($lob2->read(1), true); } catch (RsDataBaseException $e) { $far['error'] = $e->getMessage(); }
must_true($far === ['read' => 'NULL', 'eof' => true, 'size' => 300011, 'back' => "'A'"], 'seek past 2 GiB: 64-bit offset, size unchanged, back to the start: ' . var_export($far, true));
$lob2->close();
$lob->close();
$closedErr = false;
try {
    $lob->read(10);
} catch (RsDataBaseException $e) {
    $closedErr = true;
}
must_true($closedErr, 'closed LOB rejects reads');
$lob->close(); // idempotent
$db->commit();

// ---- a failed fetchLobStream() leaves the connection ready for the next LOB ----
$fail = $db->prepare('SELECT CAST(4294967 AS oid) AS doc');
$failed = false;
try { $failed = !$fail->fetchLobStream('doc'); } catch (RsDataBaseException $e) { $failed = true; }
$lob3 = $db->prepare('SELECT CAST(:loid AS oid) AS doc')->bindValue('loid', $loid)->fetchLobStream('doc');
must_true($failed && $lob3 instanceof RsDataBaseLob && $lob3->getSize() === 300011, 'a new LOB opens after a failed fetchLobStream(): ' . ($db->getErrorMessage() ?? 'ok'));
$lob3->close();

// ---- the backend dies under an open LOB: the next read() reports the lost connection ----
$k = RsDataBaseConnect::getNewInstance($dsn, false);
$lk = (int) q1($k, 'SELECT lo_create(0) AS loid');
$klob = $k->prepare('SELECT CAST(:loid AS oid) AS doc')->bindValue('loid', $lk)->fetchLobStream('doc');
try { $k->prepare('SELECT pg_terminate_backend(pg_backend_pid())')->execute(); } catch (RsDataBaseConnectionException $e) { /* the backend is gone */ }
$lobLost = false;
try { $klob->read(10); } catch (RsDataBaseConnectionException $e) { $lobLost = true; }
must_true($lobLost && !empty($k->getErrorInfo()['connection_lost']), 'LOB read on a dead backend reports the lost connection: ' . var_export($k->getErrorInfo(), true));
$k->close();

// ---- two connections, two LOBs at the same time: reads and sizes never mix ----
$a = RsDataBaseConnect::getNewInstance($dsn, false);
$b = RsDataBaseConnect::getNewInstance($dsn, false);
$lobA = $a->prepare('SELECT CAST(:loid AS oid) AS doc')->bindValue('loid', (int) q1($a, 'SELECT lo_create(0) AS loid'))->fetchLobStream('doc');
$lobB = $b->prepare('SELECT CAST(:loid AS oid) AS doc')->bindValue('loid', (int) q1($b, 'SELECT lo_create(0) AS loid'))->fetchLobStream('doc');
$lobA->write(str_repeat('A', 10));
$lobB->write(str_repeat('B', 20));
$lobA->seek(0);
$lobB->seek(0);
$mixed = [$lobA->read(5), $lobB->read(5), $lobA->getSize(), $lobB->getSize(), $lobA->readAll(), $lobB->readAll()];
must_true($mixed === ['AAAAA', 'BBBBB', 10, 20, 'AAAAA', 'BBBBBBBBBBBBBBB'], 'two LOBs on two connections do not mix: ' . var_export($mixed, true));
$a->close();
$b->close();

// ---- audit round 13 ----
// sslmode=require/verify-* never connects in plain text (tokio-postgres's own default is Prefer)
$sslOn = q1($db, 'SHOW ssl') === 'on';
$tlsState = null;
$tlsErr = null;
try {
    $t = RsDataBaseConnect::getNewInstance(preg_replace('/\?.*/', '', $dsn) . '?sslmode=require', false);
    $tlsState = q1($t, 'SELECT ssl FROM pg_stat_ssl WHERE pid = pg_backend_pid()');
    $t->close();
} catch (RsDataBaseConnectionException $e) {
    $tlsErr = $e->getMessage();
}
must_true($sslOn ? $tlsState === true : $tlsErr !== null, 'sslmode=require: ssl=' . var_export($sslOn, true) . ' state=' . var_export($tlsState, true) . ' err=' . var_export($tlsErr, true));

// a failed COMMIT (deferred constraint) ends the transaction: no phantom level, next BEGIN works
$c = RsDataBaseConnect::getNewInstance($dsn, false);
$c->beginTransaction();
$c->prepare('CREATE TABLE IF NOT EXISTS smoke_dc (id int PRIMARY KEY, ref int REFERENCES smoke_dc DEFERRABLE INITIALLY DEFERRED)')->execute();
$c->commit();
$c->beginTransaction();
$c->prepare('INSERT INTO smoke_dc VALUES (1, 2)')->execute();
$commitFailed = false;
try {
    $c->commit();
} catch (RsDataBaseException $e) {
    $commitFailed = ($c->getErrorInfo()['code'] ?? null) === '23503';
}
must_true($commitFailed && $c->getTransactionLevel() === 0 && !$c->inTransaction(), 'a failed COMMIT ends the transaction: level=' . $c->getTransactionLevel() . ' err=' . var_export($c->getErrorInfo(), true));
$c->beginTransaction();
$c->rollBack();
$c->close();

// ping() inside an aborted transaction (statement_rollback=off): the server answered, the connection is alive
$p = RsDataBaseConnect::getNewInstance($dsn . (str_contains($dsn, '?') ? '&' : '?') . 'statement_rollback=off', false);
$p->beginTransaction();
$bad = $p->prepare('SELECT * FROM smoke_no_such_table_13');
$bad->execute();
$aborted = $p->prepare('SELECT 1');
$aborted->execute();
must_true(($aborted->getErrorInfo()['transaction_aborted'] ?? false) === true && $p->ping() === true, 'ping() inside an aborted transaction is true (statement: ' . var_export($aborted->getErrorInfo(), true) . ', ping: ' . var_export($p->ping(), true) . ')');
$p->rollBack();
must_true((int) q1($p, 'SELECT 1') === 1, 'after the aborted transaction: rollback + SELECT');
$p->close();

// getErrorInfo() of a statement reports the last execution, not an older failure
$s = $db->prepare("INSERT INTO smoke_uniq VALUES ('a')");
must_true($s->execute() === false && $s->getErrorInfo()['code'] === '23505', 'duplicate fails');
$db->prepare('DELETE FROM smoke_uniq')->execute();
must_true($s->execute() === true && $s->getErrorInfo() === null && $s->getErrorCode() === null, 'a successful execution clears the stale error: ' . var_export($s->getErrorInfo(), true));

// a stale cached plan is re-prepared and the statement succeeds (statement savepoint kept)
$r = RsDataBaseConnect::getNewInstance($dsn, false);
$r->beginTransaction();
$sp = $r->prepare('SELECT * FROM smoke_ret');
$sp->execute();
$sp->free();
$r->prepare('ALTER TABLE smoke_ret ADD COLUMN c13 int')->execute();
$sp2 = $r->prepare('SELECT * FROM smoke_ret');
must_true($sp2->execute() && $sp2->getColumnCount() === 4, 'stale plan retried: ' . var_export($sp2->getErrorInfo(), true));
$sp2->free();
$r->rollBack();
$r->close();

// lexer boundaries: array slices, a literal glued to ELSE, percent-encoded DSN values
must_true(q1($db, 'SELECT (ARRAY[10,20,30])[2:3]::text AS s') === '{20,30}', 'array slice is not a named placeholder');
$lb = $db->prepare("SELECT CASE WHEN :a > 0 THEN 'y' ELSE'O''Brien' END AS c, :b AS d");
$lb->bindValue('a', 1)->bindValue('b', 'x');
must_true($lb->execute() && $lb->fetchRow() === ['C' => 'y', 'D' => 'x'], 'literal glued to ELSE keeps the placeholders: ' . var_export($lb->getErrorInfo(), true));
$lb2 = $db->prepare("SELECT CASE WHEN :a > 0 THEN 'y' ELSE'C:\' END AS c, :b AS d");
$lb2->bindValue('a', 1)->bindValue('b', 'x');
must_true($lb2->execute() && $lb2->fetchRow() === ['C' => 'y', 'D' => 'x'], 'literal with a backslash glued to ELSE: ' . var_export($lb2->getErrorInfo(), true));
$pa = RsDataBaseConnect::getNewInstance(preg_replace('/\?.*/', '', $dsn) . '?application_name=My%20App', false);
must_true(q1($pa, 'SELECT application_name FROM pg_stat_activity WHERE pid = pg_backend_pid()') === 'My App', 'query parameter values are percent-decoded');
$pa->close();

// explicit `integer` type: a numeric string binds, anything else is refused (PHP would cast "abc" to 0)
$iv = '42 ';
$ib = $db->prepare('SELECT :v AS v')->bind('v', $iv, -1, 'integer');
must_true($ib->execute() && (int) $ib->fetchRow()['V'] === 42, 'numeric string as integer');
$iv = 'abc';
$ib = $db->prepare('SELECT :v AS v')->bind('v', $iv, -1, 'integer');
$refused = false;
try {
    $ib->execute();
} catch (RsDataBaseException $e) {
    $refused = true;
}
must_true($refused, '"abc" is refused for the integer type');

// result types decoded from the binary wire format (enum, domain, interval, timetz, inet, citext)
$t = RsDataBaseConnect::getNewInstance($dsn, false);
$t->beginTransaction();
$t->prepare('DROP TYPE IF EXISTS smoke_mood')->execute();
$t->prepare("CREATE TYPE smoke_mood AS ENUM ('sad','ok','happy')")->execute();
$t->prepare('DROP DOMAIN IF EXISTS smoke_posint')->execute();
$t->prepare('CREATE DOMAIN smoke_posint AS int CHECK (VALUE > 0)')->execute();
$citext = true;
try {
    $t->prepare('CREATE EXTENSION IF NOT EXISTS citext')->execute();
} catch (RsDataBaseException $e) {
    $citext = false;
}
$t->commit();
$ct = $t->prepare("SELECT 'ok'::smoke_mood AS mood, 5::smoke_posint AS pos, '1 day 02:00:00'::interval AS iv, '12:00+03'::timetz AS tz, '10.0.0.1/24'::inet AS ip, '1 year 2 mons 3 days 04:05:06.7'::interval AS iv2, '-00:00:02.5'::interval AS iv3, '2001:db8::1'::inet AS ip6" . ($citext ? ", 'A'::citext AS ci" : ''));
must_true($ct->execute(), 'typed select: ' . var_export($ct->getErrorInfo(), true));
$row = $ct->fetchRow();
$expect = ['MOOD' => 'ok', 'POS' => 5, 'IV' => '1 day 02:00:00', 'TZ' => '12:00:00+03', 'IP' => '10.0.0.1/24', 'IV2' => '1 year 2 mons 3 days 04:05:06.7', 'IV3' => '-00:00:02.5', 'IP6' => '2001:db8::1'] + ($citext ? ['CI' => 'A'] : []);
must_true($row === $expect, 'binary decoding of enum/domain/interval/timetz/inet/citext: ' . var_export($row, true));
$serverText = q1($t, "SELECT '3 mons -2 days 25:00:00.123456'::interval::text");
$it = $t->prepare("SELECT '3 mons -2 days 25:00:00.123456'::interval AS i");
$it->execute();
must_true($it->fetchRow()['I'] === $serverText && $serverText === '3 mons -2 days +25:00:00.123456', 'interval text matches the server: ' . var_export([$it->getErrorInfo(), $serverText], true));
foreach (['-1 year 2 mons', '-1 days +02:00:00', '1 day -02:00:00', '-3 mons +2 days 25:00:00', '2 years -365 days'] as $lit) {
    $ix = $t->prepare("SELECT interval '$lit' AS i");
    $ix->execute();
    must_true($ix->fetchRow()['I'] === q1($t, "SELECT interval '$lit'::text"), "interval '$lit' text matches the server: " . var_export($ix->getErrorInfo(), true));
}
$t->close();

// ---- audit round 14 ----
// arrays with NULL elements: the binary wire format has no null bitmap, NULL is the element length -1
$an = $db->prepare("SELECT ARRAY[1,NULL,3]::int4[] AS a, ARRAY['a',NULL]::text[] AS b, ARRAY[NULL,NULL]::int4[] AS c, '{}'::int[] AS d");
must_true($an->execute(), 'arrays with NULL execute: ' . var_export($an->getErrorInfo(), true));
must_true($an->fetchRow() === ['A' => [1, null, 3], 'B' => ['a', null], 'C' => [null, null], 'D' => []], 'arrays with NULL decode: ' . var_export($an->getErrorInfo(), true));
$md = $db->prepare("SELECT '{{1,2},{3,4}}'::int[][] AS m");
must_true(!$md->execute() && str_contains((string) $md->getErrorMessage(), 'multi-dimensional'), 'multi-dimensional array refused: ' . var_export($md->getErrorInfo(), true));

// OUT REF CURSOR: the portal is closed after FETCH ALL (a loop of cursor calls inside one transaction does not accumulate portals)
$db->beginTransaction();
$cur = null;
$blk = $db->prepare('BEGIN OPEN :rc FOR SELECT i FROM generate_series(1, 3) AS g(i); END;');
$blk->bind('rc', $cur, -1, RsDataBasePrepare::CURSOR);
$cursors = 'SELECT count(*) FROM pg_cursors WHERE statement NOT LIKE ' . "'%pg_cursors%'";
// the OUT cursor is materialised (FETCH ALL) by execute(); its portal must be closed then, not left until COMMIT
must_true($blk->execute() && (int) q1($db, $cursors) === 0, 'cursor portal closed after FETCH ALL: ' . var_export([q1($db, $cursors), $blk->getErrorInfo()], true));
$n = 0;
while ($cur->fetchRow() !== null) { $n++; }
must_true($n === 3 && (int) q1($db, $cursors) === 0, "cursor rows read, portal still closed: rows=$n open=" . q1($db, $cursors));
$db->rollBack();

// bare RETURN with a comment (any letter case) is an EXIT of the wrapped block: the OUT variables are still saved
foreach (['RETURN /* done */;', "return -- done\n;", 'Return;'] as $form) {
    $db->beginTransaction();
    $out = 'untouched';
    $b = $db->prepare("BEGIN :o := 123; $form END;");
    $b->bind('o', $out, 4000, RsDataBasePrepare::STRING);
    $b->execute();
    $db->commit();
    must_true($out === '123', "bare RETURN '$form' keeps the OUT value: " . var_export([$out, $b->getErrorInfo()], true));
}

// COMMIT / ROLLBACK / RELEASE inside a block: refused at prepare() in any letter case, not confused with column names
$db->prepare('DROP TABLE IF EXISTS rsdb_commits14')->execute();
$db->prepare('CREATE TABLE rsdb_commits14 (commit int, release text)')->execute();
foreach (["BEGIN INSERT INTO rsdb_commits14 (commit) VALUES (1); commit; END;", "BEGIN Commit; END;", "begin rollback; end;"] as $sql) {
    $refused = false;
    try {
        $db->prepare($sql);
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'inside an anonymous block is not allowed');
    }
    must_true($refused, "refused: $sql");
}
$ci = 0;
foreach (["BEGIN INSERT INTO rsdb_commits14 (commit, release) VALUES (2, 'r'); END;", "BEGIN INSERT INTO rsdb_commits14 (COMMIT, RELEASE) VALUES (3, 'R'); END;", "DO \$b\$ BEGIN INSERT INTO rsdb_commits14 (commit, release) VALUES (4, 'r2'); END \$b\$"] as $sql) {
    $ci++;
    $st = $db->prepare($sql);
    $ok = $st->execute();
    $cnt = (int) q1($db, 'SELECT count(*) FROM rsdb_commits14');
    must_true($ok && $cnt === $ci, "columns named commit / release are ordinary identifiers: $sql " . var_export([$st->getErrorInfo(), $cnt, $db->getTransactionLevel()], true));
}
$db->prepare('DROP TABLE rsdb_commits14')->execute();

// a LOB ended by commit() reports "no longer active" (not a driver-level "no open LOB")
$db->beginTransaction();
$lob = $db->prepare('SELECT doc FROM smoke_lob WHERE id = 1 FOR UPDATE')->fetchLobStream('doc');
$db->commit();
$msg = '';
try {
    $lob->read(1);
} catch (RsDataBaseException $e) {
    $msg = $e->getMessage();
}
must_true(str_contains($msg, 'no longer active'), 'LOB after commit: ' . var_export($msg, true));

// bind names are ASCII identifiers like the lexer's: an invisible name is refused at bind(), not as "not used in the SQL"
foreach (['a#1', 'имя'] as $name) {
    $refused = false;
    try {
        $db->prepare("SELECT :a AS v")->bind($name, $v);
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'invalid bind name');
    }
    must_true($refused, "bind name '$name' refused");
}

// a stream that reached its end before another operation is plain end-of-data (the error is exact)
$se = $db->prepare('SELECT i FROM generate_series(1, 2) AS i');
$se->executeStreaming(10);
while ($se->fetchRow() !== null) { }
$db->prepare('SELECT 1 AS x')->execute();
must_true($se->fetchRow() === null, 'a finished stream is end-of-data after another statement');

// ---- audit round 15 ----
// streams belong to the statement that opened them: an old statement never reads a newer stream, nor closes it
$q1 = $db->prepare('SELECT i AS n FROM generate_series(1, 50) AS i');
$q2 = $db->prepare("SELECT 'q2-' || i AS n FROM generate_series(1, 50) AS i");
$q1->executeStreaming(1);
$q2->executeStreaming(1);
$q1r = null;
try {
    $q1r = $q1->fetchRow();
} catch (RsDataBaseException $e) {
    $q1r = $e->getMessage();
}
must_true(is_string($q1r) && str_contains($q1r, 'replaced by another statement'), 'an old statement does not read the newer stream: ' . var_export($q1r, true));
$q1->free();
$q2r = $q2->fetchRow();
$q2r2 = null;
try {
    $q2r2 = $q2->fetchRow();
} catch (RsDataBaseException $e) {
    $q2r2 = $e->getMessage();
}
must_true(($q2r['N'] ?? '') === 'q2-1' && ($q2r2['N'] ?? '') === 'q2-2', 'free() of the old statement leaves the newer stream open: ' . var_export([$q2r, $q2r2], true));
$q2->free();

// OUT CURSOR that comes back NULL is written as null, not left as the previous value
$db->beginTransaction();
$cur = 'OLD';
$nc = $db->prepare('BEGIN :rc := NULL; END;');
$nc->bind('rc', $cur, -1, RsDataBasePrepare::CURSOR);
$nc->execute();
$db->rollBack();
must_true($cur === null, 'NULL OUT cursor writes null: ' . var_export($cur, true));

// the internal savepoint prefix is reserved
$refused = false;
$db->beginTransaction();
try {
    $db->savepoint('rsdb_1_2');
} catch (RsDataBaseException $e) {
    $refused = str_contains($e->getMessage(), "internal prefix 'RSDB_'");
}
$db->rollBack();
must_true($refused, "savepoint name with the internal prefix is refused");

// ---- audit round 16 ----
// |i64::MIN| microseconds is a valid interval; `abs()` overflowed on it
$iv = q1($db, "SELECT INTERVAL '-9223372036854775808 microseconds'");
must_true($iv === '-2562047788:00:54.775808', 'interval i64::MIN: ' . var_export($iv, true));

// every OUT cursor is fetched before any reference changes: a failing second FETCH leaves the first untouched
$c1 = 'OLD';
$c2 = 'OLD';
$oc = $db->prepare('BEGIN OPEN :c1 FOR SELECT 1; OPEN :c2 FOR SELECT 1 / (g - 2) FROM generate_series(1, 3) AS g; END;');
$oc->bind('c1', $c1, -1, RsDataBasePrepare::CURSOR);
$oc->bind('c2', $c2, -1, RsDataBasePrepare::CURSOR);
$ocOk = $oc->execute();
must_true(!$ocOk && $c1 === 'OLD' && $c2 === 'OLD', 'a failing OUT cursor FETCH leaves every reference untouched: ' . var_export([$ocOk, $c1, $c2, $oc->getErrorInfo()['code'] ?? null], true));

// a stream that errors while another statement closes it is an error for its reader, not a quiet EOF
$e1 = $db->prepare('SELECT 1 / (i - 3) AS v FROM generate_series(1, 10) AS i');
$e2 = $db->prepare('SELECT 1 AS v');
$e1->executeStreaming(2);
$e1->fetchRow();
$e1->fetchRow();
$e2->execute();
$e1r = null;
try {
    $e1r = $e1->fetchRow();
} catch (RsDataBaseException $ex) {
    $e1r = 'EX ' . $ex->getMessage();
}
must_true(is_string($e1r) && str_contains($e1r, 'closed by another operation'), 'error during auto-close is not EOF: ' . var_export($e1r, true));
$e1->free();

// after a reconnect the old statement's free() must not touch the new connection's stream (ids start again at 1)
$pid = (int) q1($db, 'SELECT pg_backend_pid()');
$r1 = $db->prepare('SELECT i FROM generate_series(1, 50) AS i');
$r1->executeStreaming(1);
$db2 = RsDataBaseConnect::getNewInstance($dsn, false);
$term = $db2->prepare("SELECT pg_terminate_backend($pid) AS t");
$term->execute();
must_true((bool) ($term->fetchRow()['T'] ?? false), 'terminate the pooled backend');
try {
    $db->prepare('SELECT 1')->execute(); // discovers the dead connection
} catch (RsDataBaseException $ignored) {
}
$db->rollBack(); // broken → a fresh connection on the next operation
$r2 = $db->prepare("SELECT 'new-' || i AS v FROM generate_series(1, 50) AS i");
$r2->executeStreaming(1);
$r1->free();
$r2r = null;
try {
    $r2r = $r2->fetchRow();
} catch (RsDataBaseException $ex) {
    $r2r = 'EX ' . $ex->getMessage();
}
must_true(($r2r['V'] ?? '') === 'new-1', "an old statement's free() after a reconnect leaves the new stream alone: " . var_export($r2r, true));
$r2->free();
$db2->close();

// a bind error on re-execute ends the previous stream before its id is lost (not observable from PHP: the
// old build kept the portal until the next operation on the connection) — the path is at least exercised
$L = $db->prepare('SELECT i FROM generate_series(1, 50) AS i WHERE i < :n');
$L->bindValue('n', 10);
$L->executeStreaming(1);
$L->removeBind('n');
$Lr = false;
try {
    $L->execute();
} catch (RsDataBaseException $ignored) {
    // "placeholder ':n' has no bind": the path below must still work
}
$L->free();
$L2 = $db->prepare('SELECT 1 AS v');
$L2->execute();
$L2r = $L2->fetchRow();
must_true(!$Lr && ($L2r['V'] ?? 0) == 1, 're-execute with a bind error, then the connection is fine: ' . var_export([$Lr, $L2r], true));

// ---- audit round 17: one lexer, every spelling ----
foreach (['ALTER SYSTEM SET rsdb_x = 1', '/* c */ ALTER SYSTEM CHECKPOINT', 'BEGIN'] as $sql) {
    $refused = false;
    try {
        $db->prepare($sql);
    } catch (RsDataBaseException $e) {
        $refused = true;
    }
    must_true($refused, "refused: $sql");
}
// a session-level advisory lock survives every reset, DISCARD drops the cached statements: not reused
$before = RsDataBaseConnect::getPoolStats()['dirty_sessions_closed'];
$p = RsDataBaseConnect::getNewInstance($dsn, true);
$p->prepare('SELECT pg_advisory_lock(1234567) AS l')->execute();
$p->close();
$p = RsDataBaseConnect::getNewInstance($dsn, true);
$p->prepare('DISCARD ALL')->execute();
$p->close();
$after = RsDataBaseConnect::getPoolStats()['dirty_sessions_closed'];
$locks = q1($db, "SELECT COUNT(*) FROM pg_locks WHERE locktype = 'advisory' AND objid = 1234567");
must_true($after === $before + 2 && $locks == 0, 'advisory lock and DISCARD close the connection, the lock is gone: ' . var_export([$before, $after, $locks], true));

// ---- metrics (bug.md §4 P1 / §11.3 / §11.4) ----
$stats = RsDataBaseConnect::getPoolStats();
must_true($stats['queries'] >= 200, 'queries=' . $stats['queries']);
must_true($stats['rows_returned'] >= 750, 'rows_returned=' . $stats['rows_returned']);
must_true($stats['connects'] >= 1, 'connects=' . $stats['connects']);
must_true($stats['open'] >= 1 && $stats['query_ms_total'] >= 0 && $stats['pool_exhausted'] === 1, 'pool stats (one refused third connection above)');

$db->close();

$stats = RsDataBaseConnect::getParseCacheStats();
must_true(($stats['hits'] + $stats['misses']) > 0, 'parse cache unused');

fwrite(STDOUT, "smoke_pg OK\n");
exit(0);
