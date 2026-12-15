<?php
/**
 * Oracle smoke (requires Instant Client + RSDB_ORA_DSN).
 *
 * Example: oci8://user:pass@host:1521/service:dedicated
 *
 * Do not put side effects inside assert(): on CI zend.assertions=-1 skips them.
 */
declare(strict_types=1);

function fail(string $msg): never
{
    fwrite(STDERR, $msg . "\n");
    exit(1);
}

$dsn = getenv('RSDB_ORA_DSN');
if ($dsn === false || $dsn === '') {
    fwrite(STDERR, "skip: RSDB_ORA_DSN not set\n");
    exit(0);
}

function must_true(bool $ok, string $msg): void
{
    if (!$ok) {
        fail($msg);
    }
}

if (!extension_loaded('rs_database_connect')) {
    fail('extension not loaded');
}

if (!RsDataBaseConnect::isSupported('oci8')) {
    fail('Oracle driver not compiled (build with --features oracle)');
}

$db = RsDataBaseConnect::getInstance($dsn, true);
if (!$db->isConnection() || $db->getDriver() !== 'oci8') {
    fail('oracle connect failed');
}
if (!str_contains($db->getAddress(), '***')) {
    fail('password not masked');
}

// ---- native collection type (bug.md §5.2) + LOB table (bug.md §5.3) ----
$db->prepare("BEGIN EXECUTE IMMEDIATE 'CREATE OR REPLACE TYPE RSDB_NUM_TAB_T AS TABLE OF NUMBER'; END;")->execute();
$db->prepare("BEGIN EXECUTE IMMEDIATE 'CREATE TABLE rsdb_smoke_lob (id NUMBER PRIMARY KEY, doc CLOB, data BLOB)'; EXCEPTION WHEN OTHERS THEN IF SQLCODE != -955 THEN RAISE; END IF; END;")->execute();
$db->prepare("DELETE FROM rsdb_smoke_lob")->execute();
$db->commit();

// ---- executeStreaming (bug.md §9 P3): 100 rows in batches of 7 ----
$st = $db->prepare('SELECT LEVEL AS lv FROM dual CONNECT BY LEVEL <= :cnt');
$st->bindValue('cnt', 100, -1, RsDataBasePrepare::INTEGER);
must_true($st->executeStreaming(7), $st->getErrorMessage() ?? 'executeStreaming');
$n = 0;
$last = 0;
while (($r = $st->fetchRow()) !== null) {
    $n++;
    $lv = (int) $r['LV'];
    must_true($lv === $last + 1, 'stream order');
    $last = $lv;
}
must_true($n === 100, "streamed rows: $n");
$st->free();

// ---- transaction guard (bug.md §11.2) and savepoints (§11.6) ----
$r = $db->transaction(function () use ($db) {
    return $db->prepare('SELECT 1 AS one FROM dual')->execute() ? 'ok' : 'no';
});
must_true($r === 'ok' && !$db->inTransaction(), 'transaction guard');
$db->beginTransaction();
$db->savepoint('sp1');
$q = $db->prepare("INSERT INTO rsdb_smoke_lob (id, doc) VALUES (1, 'dropped')");
must_true($q->execute(), $q->getErrorMessage() ?? 'insert');
$db->rollBackTo('sp1');
$q = $db->prepare('SELECT count(*) AS n FROM rsdb_smoke_lob');
$q->execute();
must_true((int) $q->fetchRow()['N'] === 0, 'rollBackTo(sp1)');
must_true($db->getTransactionLevel() === 1, 'level unchanged by named savepoint');
$db->rollBack();

// ---- LOB streaming (bug.md §5.3): CLOB write with FOR UPDATE, chunked read ----
$db->beginTransaction();
$q = $db->prepare("BEGIN EXECUTE IMMEDIATE 'ALTER TABLE rsdb_smoke_lob ADD (ndoc NCLOB)'; EXCEPTION WHEN OTHERS THEN NULL; END;")->execute();
$q = $db->prepare('INSERT INTO rsdb_smoke_lob (id, doc, data, ndoc) VALUES (:id, EMPTY_CLOB(), EMPTY_BLOB(), EMPTY_CLOB())');
$q->bindValue('id', 7);
must_true($q->execute(), $q->getErrorMessage() ?? 'insert empty lob');
$lob = $db->prepare('SELECT doc FROM rsdb_smoke_lob WHERE id = :id FOR UPDATE')->bindValue('id', 7)->fetchLobStream('doc');
must_true($lob instanceof RsDataBaseLob && !$lob->isBinary(), 'clob stream');
must_true($lob->write(str_repeat('x', 70000)) === 70000, 'clob write');
must_true($lob->write('ü') === 2, 'clob write utf8');
must_true($lob->write('Привет🙂') === 16, 'clob write cyrillic+emoji'); // 8 characters, 16 bytes
must_true($lob->getSize() === 70009, 'clob size in characters, not bytes: ' . $lob->getSize());
must_true($lob->eof(), 'eof at the end after writing');
$lob->seek(70000); // 'ü' is character 70001
must_true(!$lob->eof() && $lob->read(2) === 'ü', 'read at a character offset');
must_true(!$lob->eof(), 'UTF-8 bytes read must not count as characters for eof()');
$lob->seek(0);
$all = '';
while (($chunk = $lob->read(65536)) !== null) {
    $all .= $chunk;
}
must_true($all === str_repeat('x', 70000) . 'üПривет🙂' && $lob->eof(), 'clob read back in bytes: ' . strlen($all));
must_true($lob->getSize() === 70009, 'size unchanged by reads: ' . $lob->getSize());
$far = [];
try { $lob->seek(2 ** 31 + 5); $far['read'] = var_export($lob->read(1), true); $far['eof'] = $lob->eof(); $far['size'] = $lob->getSize(); $lob->seek(0); $far['back'] = var_export($lob->read(1), true); } catch (RsDataBaseException $e) { $far['error'] = $e->getMessage(); }
must_true($far === ['read' => 'NULL', 'eof' => true, 'size' => 70009, 'back' => "'x'"], 'seek past 2 GiB: 64-bit offset, size unchanged, back to the start: ' . var_export($far, true));
$lob->close();
$blob = $db->prepare('SELECT data FROM rsdb_smoke_lob WHERE id = :id FOR UPDATE')->bindValue('id', 7)->fetchLobStream('data');
must_true($blob instanceof RsDataBaseLob && $blob->isBinary(), 'blob stream');
$blob->write(hex2bin('00ff10'));
$blob->seek(0);
must_true($blob->readAll() === hex2bin('00ff10') && $blob->getSize() === 3, 'blob roundtrip');
$blob->close();
// NCLOB: size and offsets are the server's character units, the bytes on the wire are UTF-8
$nclob = $db->prepare('SELECT ndoc FROM rsdb_smoke_lob WHERE id = :id FOR UPDATE')->bindValue('id', 7)->fetchLobStream('ndoc');
$nclob->write('Привет');
$nclob->write('🙂');
$ncSize = $nclob->getSize();
$nclob->seek(6);
$ncTail = $nclob->read(10);
$nclob->seek(0);
$ncAll = $nclob->readAll();
$nclob->close();
must_true($nclob instanceof RsDataBaseLob && $ncTail === '🙂' && $ncAll === 'Привет🙂', 'NCLOB read at a character offset returns UTF-8: tail=' . bin2hex((string) $ncTail));
$db->commit();
$q = $db->prepare('SELECT length(doc) AS n, DBMS_LOB.getlength(data) AS m FROM rsdb_smoke_lob WHERE id = :id');
$q->bindValue('id', 7);
must_true($q->execute() && (int) $q->fetchRow()['N'] === 70009, 'clob persisted (length() counts characters)');
$q = $db->prepare('SELECT LENGTH(ndoc) AS n FROM rsdb_smoke_lob WHERE id = :id');
$q->bindValue('id', 7);
$q->execute();
$ncRow = $q->fetchRow();
must_true((int) $ncRow['N'] === $ncSize, "NCLOB size equals the server character count: {$ncSize} vs " . var_export($ncRow, true));
// regression: a regular execute of the LOB SELECT (CLOB fetched as a string, cached
// by SQL text) used to make the next fetchLobStream() of the same text fail with ORA-03106
$lobSql = 'SELECT doc FROM rsdb_smoke_lob WHERE id = :id FOR UPDATE';
$db->beginTransaction();
for ($i = 0; $i < 2; $i++) {
    $q = $db->prepare($lobSql);
    $q->bindValue('id', 7);
    must_true($q->execute(), $q->getErrorMessage() ?? 'regular execute of the LOB select');
    $q->fetchRow();
    $lob = $db->prepare($lobSql)->bindValue('id', 7)->fetchLobStream('doc');
    must_true($lob instanceof RsDataBaseLob && $lob->getSize() >= 70001, 'LOB after a regular execute of the same SELECT: ' . (string) $db->getErrorMessage());
    $lob->close();
}
$db->rollBack();

// ---- isWritable() reflects the row lock: only SELECT ... FOR UPDATE makes the LOB writable ----
$lob = $db->prepare('SELECT doc FROM rsdb_smoke_lob WHERE id = :id')->bindValue('id', 7)->fetchLobStream('doc');
must_true($lob instanceof RsDataBaseLob && !$lob->isWritable(), 'isWritable() is false without FOR UPDATE');
$roErr = false;
try {
    $lob->write('x');
} catch (RsDataBaseException $e) {
    $roErr = str_contains($e->getMessage(), 'read-only');
}
must_true($roErr, 'write() without FOR UPDATE is refused before the driver is called');
$lob->close();
$lob = $db->prepare($lobSql)->bindValue('id', 7)->fetchLobStream('doc');
must_true($lob instanceof RsDataBaseLob && $lob->isWritable(), 'isWritable() is true with FOR UPDATE');
$lob->close();
// an older LOB object must not address the newer LOB of the same connection
$lobA = $db->prepare($lobSql)->bindValue('id', 7)->fetchLobStream('doc');
$lobB = $db->prepare($lobSql)->bindValue('id', 7)->fetchLobStream('doc');
$staleErr = false;
try {
    $lobA->read(10);
} catch (RsDataBaseException $e) {
    $staleErr = str_contains($e->getMessage(), 'no longer active');
}
must_true($staleErr && $lobB->getSize() > 0, 'older LOB object is inactive after a newer fetchLobStream()');
$lobB->close();
$lobA->close();

// ---- commit()/rollBack() end the open LOB and stream too (the row lock and the cursor need the transaction) ----
$db->beginTransaction();
$lob = $db->prepare($lobSql)->bindValue('id', 7)->fetchLobStream('doc');
$db->commit();
$afterCommit = '';
try {
    $lob->read(10);
} catch (RsDataBaseException $e) {
    $afterCommit = $e->getMessage();
}
must_true(str_contains($afterCommit, 'no longer active') && $db->getTransactionLevel() === 0, 'LOB is inactive after commit(): ' . var_export($afterCommit, true));
// a stream is one operation too: the open LOB ends when it starts
$lob = $db->prepare($lobSql)->bindValue('id', 7)->fetchLobStream('doc');
$st = $db->prepare('SELECT level AS n FROM dual CONNECT BY level <= 3');
$st->executeStreaming(10);
$afterStream = false;
try {
    $lob->read(10);
} catch (RsDataBaseException $e) {
    $afterStream = true;
}
must_true($afterStream && $st->fetchRow() !== null, 'LOB is inactive once a stream is open');

// ---- COMMIT in a block cannot hide behind a comment or WORK: the block is refused before it runs ----
$db->prepare('DELETE FROM rsdb_smoke_lob WHERE id = 9')->execute();
foreach (["BEGIN INSERT INTO rsdb_smoke_lob (id, doc) VALUES (9, 'x'); COMMIT /* bypass */; END;", "BEGIN ROLLBACK -- undo
; END;", 'BEGIN COMMIT WORK; END;'] as $block) {
    $refused = false;
    try {
        $db->prepare($block)->execute();
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'not allowed');
    }
    must_true($refused, 'block refused: ' . substr($block, 0, 40) . ' => ' . ($e->getMessage() ?? 'no exception'));
}
$db->prepare('DELETE FROM rsdb_smoke_lob WHERE id = 9')->execute();

// ---- transaction control belongs to the extension: every raw form is refused at prepare(); in blocks only ROLLBACK TO survives ----
$level0 = $db->getTransactionLevel();
$db->beginTransaction();
$db->savePoint('sp_a');
$prepared = [];
foreach (['COMMIT WORK', '/* done */ COMMIT', 'COMMIT WRITE IMMEDIATE', 'ROLLBACK TO SAVEPOINT sp_a', 'ROLLBACK WORK', 'SAVEPOINT sp_b', 'RELEASE sp_a', 'END', 'BEGIN WORK', 'BEGIN READ ONLY'] as $sql) {
    try {
        $db->prepare($sql);
        $prepared[] = $sql;
    } catch (RsDataBaseException $e) {
        // expected
    }
}
must_true($prepared === [] && $db->getTransactionLevel() === $level0 + 1 && $db->rollBackTo('sp_a') !== null && $db->getTransactionLevel() === $level0 + 1, 'raw transaction control is refused, the level and the savepoint survive: ' . json_encode($prepared) . ' level=' . $db->getTransactionLevel());
must_true($db->releaseSavePoint('sp_a') !== null && $db->rollBack() !== null && $db->getTransactionLevel() === $level0, 'the transaction API still works after the refusals');
foreach (["BEGIN INSERT INTO rsdb_smoke_lob (id, doc) VALUES (9, 'x'); COMMIT WRITE IMMEDIATE; END;", 'BEGIN RELEASE SAVEPOINT sp_a; END;', 'BEGIN ROLLBACK WORK; END;'] as $block) {
    $refused = false;
    try {
        $db->prepare($block)->execute();
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'not allowed');
    }
    must_true($refused, 'block refused: ' . substr($block, 0, 50) . ' => ' . ($e->getMessage() ?? 'no exception'));
}
$db->prepare('DELETE FROM rsdb_smoke_lob WHERE id = 9')->execute();

// ---- a plain SELECT opens no Oracle transaction: execute(true) stays allowed at level 0 ----
$db->rollBack(); // the DELETE above is an open transaction until ended
$db->prepare('SELECT 1 AS one FROM dual')->execute();
must_true($db->prepare('SELECT 2 AS two FROM dual')->execute(true) === true, 'after a SELECT at level 0 execute(true) is allowed: ' . ($db->getErrorMessage() ?? 'ok'));

// ---- session state behind a comment or split by layout: the connection is not reused ----
$p = RsDataBaseConnect::getNewInstance($dsn, true);
$before = RsDataBaseConnect::getPoolStats()['dirty_sessions_closed'];
foreach (['/* initialize application schema */ ALTER SESSION SET CURRENT_SCHEMA = SYSTEM', "ALTER\nSESSION SET CURRENT_SCHEMA = SYSTEM", "-- switch\nSET   ROLE DBA"] as $i => $sql) {
    try {
        $p->prepare($sql)->execute();
    } catch (RsDataBaseException $e) {
        // ORA-01919 / role missing: the attempt alone is enough
    }
    $p->close();
    $p = RsDataBaseConnect::getNewInstance($dsn, true);
}
$st = $p->prepare("SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') AS s FROM dual");
$st->execute();
$schema = $st->fetchRow()['S'];
$p->close();
$after = RsDataBaseConnect::getPoolStats()['dirty_sessions_closed'];
must_true($after === $before + 3 && $schema !== 'SYSTEM', 'session state behind comments closes the connection instead of reusing it: ' . var_export([$before, $after, $schema], true));

// ---- FOR UPDATE split by a newline or a comment: the LOB is writable ----
foreach (["FOR\n UPDATE", 'FOR /* lock */ UPDATE'] as $form) {
    $db->beginTransaction();
    $lob = $db->prepare("SELECT doc FROM rsdb_smoke_lob WHERE id = 7 $form")->fetchLobStream('doc');
    $w = $lob->isWritable();
    $lob->seek(0);
    $n = $lob->write('Z');
    $lob->close();
    $db->rollBack();
    must_true($w === true && $n === 1, "Oracle LOB writable with '" . str_replace("\n", '
', $form) . "': " . var_export([$w, $n], true));
}

// ---- a literal mentioning FOR UPDATE locks nothing: read-only LOB, no transaction opened ----
// (it used to report isWritable() === true and refuse execute(true) afterwards)
$lob = $db->prepare("SELECT doc, CASE WHEN 1 = 1 THEN 'FOR UPDATE' END AS note FROM rsdb_smoke_lob WHERE id = 7")->fetchLobStream('doc');
$w = $lob->isWritable();
$lob->close();
must_true($w === false, 'a literal mentioning FOR UPDATE does not make the LOB writable');
// ...and neither does a plain SELECT LOB: the locator itself opens no transaction
$lob = $db->prepare('SELECT doc FROM rsdb_smoke_lob WHERE id = 7')->fetchLobStream('doc');
$lob->close();
must_true($db->prepare('SELECT 2 AS two FROM dual')->execute(true) === true, 'after a LOB from a plain SELECT execute(true) is allowed: ' . (string) $db->getErrorMessage());
// control: the locked form does open one (level 0, nothing to roll back for the API)
$lob = $db->prepare('SELECT doc FROM rsdb_smoke_lob WHERE id = 7 FOR UPDATE')->fetchLobStream('doc');
$lob->close();
$refused = false;
try {
    $db->prepare('SELECT 2 AS two FROM dual')->execute(true);
} catch (RsDataBaseException $e) {
    $refused = str_contains($e->getMessage(), 'transaction is active');
}
must_true($refused, 'after a FOR UPDATE LOB execute(true) is refused: ' . var_export($refused, true));
$db->rollBack(); // releases the row lock taken by the control

// ---- a typed NULL keeps its type: PL/SQL picks the NUMBER overload for :n INTEGER ----
$st = $db->prepare("DECLARE PROCEDURE p(x NUMBER) IS BEGIN :o := 'NUMBER'; END; PROCEDURE p(x VARCHAR2) IS BEGIN :o := 'VARCHAR2'; END; BEGIN p(:n); END;")->bindValue('n', null, -1, RsDataBasePrepare::INTEGER);
$o = '';
$st->bind('o', $o, 20, RsDataBasePrepare::STRING);
$ok = $st->execute();
must_true($ok === true && $o === 'NUMBER', 'INTEGER NULL is bound as a typed NULL: ' . var_export([$ok, $o, $st->getErrorMessage()], true));

// ---- large CLOB/BLOB IN binds (1 MiB each) reach the server and round-trip ----
$db->beginTransaction();
$st = $db->prepare('UPDATE rsdb_smoke_lob SET doc = :c, data = :b WHERE id = 7')->bindValue('c', str_repeat('c', 1 << 20), -1, RsDataBasePrepare::CLOB);
$st->bindValue('b', str_repeat('b', 1 << 20), -1, RsDataBasePrepare::BLOB);
$ok = $st->execute();
$st = $db->prepare('SELECT LENGTH(doc) AS lc, DBMS_LOB.GETLENGTH(data) AS lb FROM rsdb_smoke_lob WHERE id = 7');
$st->execute();
$row = $st->fetchRow();
$db->rollBack();
must_true($ok === true && (int) $row['LC'] === (1 << 20) && (int) $row['LB'] === (1 << 20), '1 MiB CLOB and BLOB IN binds: ' . var_export([$ok, $row], true));

// ---- NUMBER with a fraction is exact text (38 digits), like PostgreSQL numeric: never rounded to a float ----
$st = $db->prepare('SELECT 0.1 + 0.2 AS x, CAST(12345678901234567890.123456789 AS NUMBER) AS y FROM dual');
$st->execute();
$row = $st->fetchRow();
must_true($row['X'] === '0.3' && $row['Y'] === '12345678901234567890.123456789', 'fractional NUMBER is exact text: ' . var_export($row, true));
$db->beginTransaction();
$st = $db->prepare('SELECT level AS n FROM dual CONNECT BY level <= 5');
$st->executeStreaming(2);
$st->fetchRow();
$db->rollBack();
$rest = 0; $cut = null;
try {
    while ($st->fetchRow() !== null) {
        $rest++;
    }
} catch (RsDataBaseException $e) {
    $cut = $e->getMessage();
}
must_true($rest === 1 && $cut !== null && str_contains($cut, 'closed by another operation') && $st->fetchRow() === null && $db->getTransactionLevel() === 0, "stream closed by rollBack(): the buffered row remains, then an error instead of a silent end (rest=$rest, " . var_export($cut, true) . ')');

// ---- lob_max_bytes: a CLOB fetched as a whole (regular SELECT, OUT bind) is refused beyond the limit; it still streams ----
$db->prepare('DELETE FROM rsdb_smoke_lob WHERE id = 8')->execute();
must_true($db->prepare("DECLARE c CLOB; BEGIN DBMS_LOB.CREATETEMPORARY(c, TRUE); FOR i IN 1 .. 540 LOOP DBMS_LOB.WRITEAPPEND(c, 32000, RPAD('x', 32000, 'x')); END LOOP; INSERT INTO rsdb_smoke_lob (id, doc) VALUES (8, c); DBMS_LOB.FREETEMPORARY(c); END;")->execute(), $db->getErrorMessage() ?? 'big clob');
$big = 540 * 32000;
$q = $db->prepare('SELECT doc FROM rsdb_smoke_lob WHERE id = :id')->bindValue('id', 8);
must_true(!$q->execute() && str_contains((string) $q->getErrorMessage(), 'exceeds lob_max_bytes'), 'regular SELECT of a CLOB over lob_max_bytes is refused: ' . (string) $q->getErrorMessage());
$out = null;
$q = $db->prepare('BEGIN SELECT doc INTO :o FROM rsdb_smoke_lob WHERE id = 8; END;')->bind('o', $out, -1, RsDataBasePrepare::CLOB);
must_true(!$q->execute() && str_contains((string) $q->getErrorMessage(), 'exceeds lob_max_bytes'), 'OUT CLOB over lob_max_bytes is refused: ' . (string) $q->getErrorMessage());
must_true($out === null, 'OUT CLOB untouched');
$lob = $db->prepare('SELECT doc FROM rsdb_smoke_lob WHERE id = :id')->bindValue('id', 8)->fetchLobStream('doc');
must_true($lob instanceof RsDataBaseLob && $lob->getSize() === $big, 'the big CLOB streams: ' . (string) $db->getErrorMessage());
must_true(strlen((string) $lob->read(100000)) > 0 && !$lob->eof(), 'read in chunks');
$lob->close();
$db->prepare('DELETE FROM rsdb_smoke_lob WHERE id = 8')->execute();

// ---- native COLLECTION bind (bug.md §5.2): TABLE(:ids) over a nested table ----
$q = $db->prepare('SELECT count(*) AS n, sum(column_value) AS s FROM TABLE(:ids)');
$q->bindValue('ids', [1, 2, 3, 4], -1, RsDataBasePrepare::COLLECTION, 'RSDB_NUM_TAB_T');
must_true($q->execute(), $q->getErrorMessage() ?? 'collection bind');
$row = $q->fetchRow();
must_true((int) $row['N'] === 4 && (int) $row['S'] === 10, 'collection result ' . var_export($row, true));

// ---- LOB-typed IN binds: by value and by reference (a by-reference bind used to send an empty locator) ----
$blob = 'hello';
$q = $db->prepare('SELECT dbms_lob.getlength(:b) AS n, rawtohex(:b) AS hex FROM dual');
$q->bind('b', $blob, -1, RsDataBasePrepare::BLOB);
must_true($q->execute(), $q->getErrorMessage() ?? 'BLOB bind by reference');
$row = $q->fetchRow();
must_true((int) $row['N'] === 5 && $row['HEX'] === '68656C6C6F', 'BLOB by reference sent the value: ' . var_export($row, true));
$q = $db->prepare('SELECT length(:c) AS n FROM dual');
$q->bindValue('c', str_repeat('я', 100), -1, RsDataBasePrepare::CLOB);
must_true($q->execute() && (int) $q->fetchRow()['N'] === 100, 'CLOB bind by value'); // LENGTH(CLOB) counts characters

// ---- PL/SQL OUT string: the buffer is setSize() / 4000, not the initial value's length ----
$plsqlOut = function (RsDataBaseConnect $db, int $size, string &$out) use (&$src): RsDataBasePrepare {
    $q = $db->prepare('BEGIN :result_message := rpad(upper(:source_message), 4000, :source_message); END;');
    $q->bind('source_message', $src, -1, RsDataBasePrepare::STRING);
    $q->bind('result_message', $out, $size, RsDataBasePrepare::STRING);
    return $q;
};
$src = 'document';
$out = 'x';
$q = $plsqlOut($db, -1, $out);
must_true($q->execute(), $q->getErrorMessage() ?? 'OUT string longer than its initial value');
must_true(strlen($out) === 4000 && str_starts_with($out, 'DOCUMENT'), 'OUT string buffer: got ' . strlen($out) . ' bytes');
$out = 'x';
$q = $plsqlOut($db, 16, $out); // setSize(16) bounds the buffer: a longer OUT value is ORA-06502, not a truncation
must_true(!$q->execute() && ($q->getErrorInfo()['code'] ?? '') === 'ORA-06502', 'setSize() bounds the OUT buffer: ' . var_export($q->getErrorInfo(), true));

// ---- access_mode=ro: every transaction of such a connection is READ ONLY ----
$ro = RsDataBaseConnect::getNewInstance($dsn . '?access_mode=ro', true);
$ro->beginTransaction();
$st = $ro->prepare('UPDATE rsdb_smoke_lob SET id = id WHERE id = :id');
$st->bindValue('id', 1);
must_true(!$st->execute() && $st->getErrorInfo()['kind'] === 'transaction' && $st->getErrorInfo()['code'] === 'ORA-01456', 'access_mode=ro: ' . var_export($st->getErrorInfo(), true));
$ro->rollBack();
$ro->close();

// ---- classified errors (bug.md §12C) ----
$bad = $db->prepare('SELECT * FROM rsdb_no_such_table_xyz');
must_true($bad->execute() === false, 'missing table must fail');
$info = $bad->getErrorInfo();
must_true(is_array($info) && $info['kind'] === 'syntax' && $info['code'] === 'ORA-00942', var_export($info, true));

// ---- metrics ----
$stats = RsDataBaseConnect::getPoolStats();
must_true($stats['queries'] >= 10 && $stats['connects'] >= 1 && $stats['panics'] === 0, var_export($stats, true));

// ---- session_reset=1 (bug.md §5.1): a connection that ran ALTER SESSION is closed at release,
// never reused; a literal mentioning it is not a statement
$schemaSql = "SELECT SYS_CONTEXT('USERENV', 'CURRENT_SCHEMA') AS s FROM dual";
$scalar = function (RsDataBaseConnect $c, string $sql): string {
    $q = $c->prepare($sql);
    must_true($q->execute(), $q->getErrorMessage() ?? $sql);
    return strtolower((string) (array_change_key_case($q->fetchRow() ?? [], CASE_LOWER)['s'] ?? ''));
};
$one = RsDataBaseConnect::getNewInstance($dsn, true);
$clean = $scalar($one, $schemaSql);
$one->close();
RsDataBaseConnect::resetPoolStats();
$one = RsDataBaseConnect::getNewInstance($dsn, true);
$scalar($one, "SELECT 'ALTER SESSION SET CURRENT_SCHEMA = SYSTEM' AS s FROM dual");
$one->close();
$dirty = RsDataBaseConnect::getPoolStats()['dirty_sessions_closed'] ?? -1;
$one = RsDataBaseConnect::getNewInstance($dsn, true);
$one->prepare('ALTER SESSION SET CURRENT_SCHEMA = SYSTEM')->execute();
must_true($scalar($one, $schemaSql) === 'system', 'ALTER SESSION must take effect');
$one->close();
$dirty2 = RsDataBaseConnect::getPoolStats()['dirty_sessions_closed'] ?? -1;
$one = RsDataBaseConnect::getNewInstance($dsn, true);
$one->prepare("BEGIN EXECUTE IMMEDIATE 'ALTER SESSION SET NLS_DATE_FORMAT = ''YYYY-MM-DD'''; END;")->execute();
$one->close();
$dirty3 = RsDataBaseConnect::getPoolStats()['dirty_sessions_closed'] ?? -1;
$fresh = RsDataBaseConnect::getNewInstance($dsn, true);
$freshSchema = $scalar($fresh, $schemaSql);
$fresh->close();
must_true(
    $dirty === 0 && $dirty2 === 1 && $dirty3 === 2 && $freshSchema === $clean,
    "dirty sessions: literal=$dirty alter=$dirty2 block=$dirty3, schema '$freshSchema' vs clean '$clean'"
);
// a literal that merely mentions the command is a value: the session is reused
// (it used to cost one reconnect per execution); assembled dynamic SQL is still dirty
$one = RsDataBaseConnect::getNewInstance($dsn, true);
$one->prepare("DECLARE v VARCHAR2(30); BEGIN v := 'ALTER SESSION'; END;")->execute();
$one->close();
$dirty4 = RsDataBaseConnect::getPoolStats()['dirty_sessions_closed'] ?? -1;
$one = RsDataBaseConnect::getNewInstance($dsn, true);
$one->prepare("BEGIN EXECUTE IMMEDIATE 'ALTER ' || 'SESSION SET CURRENT_SCHEMA = SYSTEM'; END;")->execute();
$one->close();
$dirty5 = RsDataBaseConnect::getPoolStats()['dirty_sessions_closed'] ?? -1;
$fresh = RsDataBaseConnect::getNewInstance($dsn, true);
$freshSchema2 = $scalar($fresh, $schemaSql);
$fresh->close();
must_true($dirty4 === 2 && $dirty5 === 3 && $freshSchema2 === $clean, "dirty sessions: value literal=$dirty4 assembled=$dirty5, schema '$freshSchema2' vs clean '$clean'");

$db->beginTransaction();
$q = $db->prepare('SELECT :n + 1 AS n FROM dual');
$q->bindValue('n', 41, -1, RsDataBasePrepare::INTEGER);
if (!$q->execute()) {
    fail($q->getErrorMessage() ?? 'select failed');
}
$row = $q->fetchRow();
if (!is_array($row) || ($row['N'] ?? null) != 42) {
    fail('unexpected dual result');
}

$q = $db->prepare('SELECT :s AS s FROM dual');
$q->bindValue('s', "Привет🙂\0x");
must_true($q->execute() && $q->fetchRow()['S'] === "Привет🙂\0x", 'string bind with NUL and Unicode roundtrips byte-exact');
$db->commit();
$db->close();

// ---- audit round 13 ----
// access_mode=ro + session_reset: the reset must not leave a read-only transaction open on the
// server (ORA-01453 on the next lease otherwise)
$dual = function (RsDataBaseConnect $c): int {
    $s = $c->prepare('SELECT 1 AS n FROM dual');
    $s->execute();
    return (int) ($s->fetchRow()['N'] ?? 0);
};
$ro1 = RsDataBaseConnect::getNewInstance($dsn . '?access_mode=ro', true);
$ok1 = $dual($ro1);
$ro1->close();
$ro2 = RsDataBaseConnect::getNewInstance($dsn . '?access_mode=ro', true);
$ok2 = $dual($ro2);
must_true($ok1 === 1 && $ok2 === 1, 'access_mode=ro: second lease of a reset session: ' . ($ro2->getErrorMessage() ?? 'ok'));
$ro2->close();

// call timeout: ODPI-C closes the connection (DPI-1080) — reported as a lost connection, not an SQL error
$ct = RsDataBaseConnect::getNewInstance($dsn . '?call_timeout_ms=500', false);
$cts = $ct->prepare('BEGIN DBMS_SESSION.SLEEP(2); END;');
$lost = false;
try {
    $cts->execute();
} catch (RsDataBaseConnectionException $e) {
    $lost = true;
}
must_true($lost && !empty($cts->getErrorInfo()['connection_lost']), 'call timeout classified as connection lost: ' . var_export($cts->getErrorInfo(), true));
try {
    $ct->close();
} catch (Throwable $e) {
    // the session is gone; close() may report it
}

// ---- audit round 14 ----
// DBMS_APPLICATION_INFO (MODULE / ACTION / CLIENT_INFO) is session state the reset clears: nothing leaks into the next lease
$readAppInfo = function (RsDataBaseConnect $c): string {
    $m = str_repeat(' ', 64);
    $a = str_repeat(' ', 64);
    $ci = str_repeat(' ', 64);
    $s = $c->prepare('BEGIN DBMS_APPLICATION_INFO.READ_MODULE(:m, :a); END;');
    $s->bind('m', $m, 64, RsDataBasePrepare::STRING)->bind('a', $a, 64, RsDataBasePrepare::STRING);
    $ok1 = $s->execute();
    $s = $c->prepare('BEGIN DBMS_APPLICATION_INFO.READ_CLIENT_INFO(:c); END;');
    $s->bind('c', $ci, 64, RsDataBasePrepare::STRING);
    $ok2 = $s->execute();
    if (!$ok1 || !$ok2) {
        return 'READ failed: ' . json_encode([$ok1, $ok2, $s->getErrorInfo()]);
    }
    return trim((string) $m) . '/' . trim((string) $a) . '/' . trim((string) $ci);
};
$ai1 = RsDataBaseConnect::getNewInstance($dsn, true);
$set = $ai1->prepare("BEGIN DBMS_APPLICATION_INFO.SET_MODULE('m14', 'a14'); DBMS_APPLICATION_INFO.SET_CLIENT_INFO('c14'); END;");
must_true($set->execute(), 'SET_MODULE executes: ' . var_export($set->getErrorInfo(), true));
must_true($readAppInfo($ai1) === 'm14/a14/c14', 'application info set: ' . var_export($readAppInfo($ai1), true));
$ai1->close();
$ai2 = RsDataBaseConnect::getNewInstance($dsn, true);
must_true($readAppInfo($ai2) === '//', 'application info cleared by the session reset: ' . var_export($readAppInfo($ai2), true));
$ai2->close();

$tx = RsDataBaseConnect::getNewInstance($dsn, false);

// COMMIT inside a block is refused at prepare() in any letter case: a lowercase `commit;` used to pass the lexer and
// commit the transaction behind the extension's bookkeeping (level stays 1, rollBack() undoes nothing)
foreach (['begin commit; end;', 'BEGIN Commit; END;', 'begin rollback; end;', 'DECLARE n NUMBER; begin release savepoint s; end;'] as $sql) {
    $refused = false;
    try {
        $tx->prepare($sql);
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'inside an anonymous block is not allowed');
    }
    must_true($refused, "refused: $sql");
}

// COLLECTION: a TDO that is not an Oracle type is a bind error, never a comma list; the legacy D_CL_* labels bind integers, strings and NULL only
// (a bind error is reported like a driver error: execute() returns false, getErrorInfo() has the details)
$q = $tx->prepare('SELECT :c AS v FROM dual');
$q->bindValue('c', [1, 2], -1, RsDataBasePrepare::COLLECTION, 'RSDB_NO_SUCH_TAB_T');
$ok = $q->execute();
must_true($ok === false && str_contains((string) $q->getErrorInfo()['message'], 'RSDB_NO_SUCH_TAB_T'), 'unknown TDO is a bind error: ' . var_export($q->getErrorInfo(), true));
$q = $tx->prepare('SELECT :c AS v FROM dual');
$q->bindValue('c', [1.5, true], -1, RsDataBasePrepare::COLLECTION, 'D_CL_ID');
$ok = $q->execute();
must_true($ok === false && str_contains((string) $q->getErrorInfo()['message'], 'integers, strings and NULL only'), 'legacy comma list refuses floats and booleans: ' . var_export($q->getErrorInfo(), true));
$q = $tx->prepare('SELECT :c AS v FROM dual');
$q->bindValue('c', [10, '20', null], -1, RsDataBasePrepare::COLLECTION, 'D_CL_STR');
must_true($q->execute() && $q->fetchRow()['V'] === '10,20,', 'legacy comma list of integers, strings and NULL: ' . var_export([$q->getErrorInfo(), $q->fetchRow()], true));

// ---- audit round 15 ----
// transaction control by package or by a literal dynamic SQL call is refused at prepare(): both committed behind the
// bookkeeping (level stayed 1, rollBack() undid nothing)
foreach (['BEGIN DBMS_TRANSACTION.COMMIT; END;', 'begin dbms_transaction.rollback; end;', "BEGIN EXECUTE IMMEDIATE 'COMMIT'; END;", "begin execute immediate 'BEGIN NULL; COMMIT; END'; end;"] as $sql) {
    $refused = false;
    try {
        $tx->prepare($sql);
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'not allowed');
    }
    must_true($refused, "refused: $sql");
}
// Oracle alternative quoting: nq'…' and a multi-byte q'…' delimiter keep the placeholders right
foreach (["SELECT nq'!it's :not_a_bind!' AS s, :id AS i FROM dual", "SELECT q'я it's я' AS s, :id AS i FROM dual"] as $sql) {
    $lq = $tx->prepare($sql);
    $lq->bindValue('id', 5);
    $lq->execute();
    $row = $lq->fetchRow();
    must_true(($row['I'] ?? 0) === 5 && str_contains((string) ($row['S'] ?? ''), "it's"), "alternative quoting keeps :id: $sql " . var_export([$row, $lq->getErrorInfo()], true));
}

// IN/OUT CLOB / BLOB with a value: travels as VARCHAR2 / RAW with the setSize() headroom, read back as text / bytes
// (the OUT read used to fail with "invalid type conversion from NVARCHAR2 to Clob")
$v = 'abc';
$io = $tx->prepare("DECLARE l CLOB; BEGIN :c := :c || '_tail'; END;");
$io->bind('c', $v, 4000, RsDataBasePrepare::CLOB);
must_true($io->execute() && $v === 'abc_tail', 'IN/OUT CLOB with a value: ' . var_export([$v, $io->getErrorInfo()], true));
$bv = hex2bin('00ff');
$io = $tx->prepare('BEGIN :b := :b || :b; END;');
$io->bind('b', $bv, 4000, RsDataBasePrepare::BLOB);
must_true($io->execute() && $bv === hex2bin('00ff00ff'), 'IN/OUT BLOB with a value: ' . var_export([$bv, $io->getErrorInfo()], true));

// streams belong to the statement that opened them (same contract as PostgreSQL)
$s1 = $tx->prepare('SELECT level AS n FROM dual CONNECT BY level <= 50');
$s2 = $tx->prepare("SELECT 'q2-' || level AS n FROM dual CONNECT BY level <= 50");
$s1->executeStreaming(1);
$s2->executeStreaming(1);
$s1r = null;
try {
    $s1r = $s1->fetchRow();
} catch (RsDataBaseException $e) {
    $s1r = $e->getMessage();
}
must_true(is_string($s1r) && str_contains($s1r, 'replaced by another statement'), 'an old statement does not read the newer stream: ' . var_export($s1r, true));
$s1->free();
$s2r = $s2->fetchRow();
must_true(($s2r['N'] ?? '') === 'q2-1', 'free() of the old statement leaves the newer stream open: ' . var_export($s2r, true));
$s2->free();

// ---- audit round 16 ----
// dynamic SQL in every Oracle quoting form is judged; DBMS_MONITOR is refused outright
foreach (["BEGIN EXECUTE IMMEDIATE q'[COMMIT]'; END;", "begin execute immediate NQ'!ROLLBACK!'; end;"] as $sql) {
    $refused = false;
    try {
        $tx->prepare($sql);
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'not allowed');
    }
    must_true($refused, "refused: $sql");
}
foreach (["BEGIN DBMS_MONITOR.CLIENT_ID_TRACE_ENABLE(client_id => 'shared-app', waits => TRUE, binds => TRUE); END;"] as $sql) {
    $refused = false;
    try {
        $tx->prepare($sql);
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'DBMS_MONITOR');
    }
    must_true($refused, "refused: $sql");
}
// the internal savepoint prefix is reserved in SQL too (a same-named SAVEPOINT moves the point)
foreach (['BEGIN SAVEPOINT RSDB_1_2; END;', 'BEGIN ROLLBACK TO SAVEPOINT rsdb_1_2; END;', 'BEGIN SAVEPOINT "RSDB_1_2"; END;'] as $sql) {
    $refused = false;
    try {
        $tx->prepare($sql);
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), "internal prefix 'RSDB_'");
    }
    must_true($refused, "refused: $sql");
}

// OCI bind names are case-insensitive on the server: one bind covers :Foo and :FOO
$ci = $tx->prepare('SELECT :Foo AS a, :FOO AS b FROM dual');
$fortyTwo = 42;
$ci->bind('fOO', $fortyTwo);
$ci->execute();
$ciRow = $ci->fetchRow();
must_true((int) ($ciRow['A'] ?? 0) === 42 && (int) ($ciRow['B'] ?? 0) === 42, 'case-insensitive Oracle bind names: ' . var_export([$ciRow, $ci->getErrorInfo()], true));
$tooLong = false;
try {
    $tx->prepare('SELECT :abcdefghijklmnopqrstuvwxyz01234 FROM dual');
} catch (RsDataBaseException $e) {
    $tooLong = str_contains($e->getMessage(), '30 characters');
}
must_true($tooLong, 'a bind name over 30 characters is refused at prepare()');

// a stream that errors while another statement closes it is an error for its reader, not a quiet EOF
// (ODPI-C prefetches 100 rows per server fetch: the failing row sits past the prefetched window)
$e1 = $tx->prepare('SELECT CASE WHEN level = 205 THEN 1 / 0 ELSE 0 END AS v, level AS n FROM dual CONNECT BY level <= 300');
$e2 = $tx->prepare('SELECT 1 AS v FROM dual');
$e1->executeStreaming(10);
$n = 0;
while (($r = $e1->fetchRow()) !== null) {
    $n = (int) $r['N'];
    if ($n >= 200) {
        break;
    }
}
must_true($n === 200, 'stream read up to the prefetched window');
$e2->execute();
$e1r = null;
try {
    $e1r = $e1->fetchRow();
} catch (RsDataBaseException $ex) {
    $e1r = 'EX ' . $ex->getMessage();
}
must_true(is_string($e1r) && str_contains($e1r, 'closed by another operation'), 'error during auto-close is not EOF: ' . var_export($e1r, true));
$e1->free();

// ---- audit round 17: one lexer, every spelling of the same statement ----
foreach ([
    'BEGIN "DBMS_TRANSACTION".COMMIT; END;',
    'BEGIN dbms_transaction /* c */ . COMMIT; END;',
    "BEGIN /* a /* b */ COMMIT; -- */\n END;",
    "BEGIN EXECUTE IMMEDIATE 'COM' || 'MIT'; END;",
    "BEGIN EXECUTE IMMEDIATE ('COMMIT'); END;",
    "BEGIN DBMS_SESSION.EXECUTE_DDL_STATEMENT('COMMIT'); END;",
    'BEGIN "DBMS_MONITOR".SESSION_TRACE_ENABLE(TRUE); END;',
    'ALTER SYSTEM SET open_cursors = 200',
] as $sql) {
    $refused = false;
    try {
        $tx->prepare($sql);
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'not allowed');
    }
    must_true($refused, 'refused: ' . str_replace("\n", ' ', $sql));
}
// `"dbms_transaction"` in lower case is a user identifier, not the package: not refused
$notPkg = true;
try {
    $tx->prepare('BEGIN "dbms_transaction".commit_now; END;');
} catch (RsDataBaseException $e) {
    $notPkg = false;
}
must_true($notPkg, 'a lower-case quoted identifier is not the package');
// session state through a quoted package: the connection is closed at release
$p = RsDataBaseConnect::getNewInstance($dsn, true);
$before = RsDataBaseConnect::getPoolStats()['dirty_sessions_closed'];
try {
    $p->prepare('BEGIN "DBMS_SESSION".SET_SQL_TRACE(TRUE); END;')->execute(); // ORA-01031 without the privilege
} catch (RsDataBaseException $e) {
    // the attempt alone is enough
}
$p->close();
$after = RsDataBaseConnect::getPoolStats()['dirty_sessions_closed'];
must_true($after === $before + 1, 'session state through a quoted package closes the connection: ' . var_export([$before, $after], true));

fwrite(STDOUT, "smoke_oracle OK\n");
exit(0);
