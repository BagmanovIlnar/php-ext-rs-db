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

// ---- BINARY_FLOAT / BINARY_DOUBLE columns are a real float, INF / NAN included ----
$f = $db->prepare("SELECT CAST(1.5 AS BINARY_DOUBLE) AS d, CAST(0.1 AS BINARY_DOUBLE) AS d01, CAST('Infinity' AS BINARY_DOUBLE) AS inf, CAST(3 AS BINARY_FLOAT) AS f FROM dual");
must_true($f->execute() && ($r = $f->fetchRow()) && $r['D'] === 1.5 && $r['D01'] === 0.1 && $r['INF'] === INF && $r['F'] === 3.0, 'BINARY_DOUBLE / BINARY_FLOAT columns are floats: ' . var_export($r ?? null, true));
// a float NUMBER cannot hold is bound as BINARY_DOUBLE (no Infinity / NaN, overflow at 1e125, underflow below 1e-130)
foreach ([INF, -INF, NAN, 1.0E+300, 1.0E-200] as $i => $v) {
    $f = $db->prepare('SELECT :v AS v FROM dual')->bindValue('v', $v, -1, RsDataBasePrepare::FLOAT);
    $back = $f->execute() ? $f->fetchRow()['V'] : $f->getErrorMessage();
    $same = is_nan($v) ? is_float($back) && is_nan($back) : $back === $v;
    must_true($same, "float out of NUMBER's range #$i round-trips as BINARY_DOUBLE: " . var_export($back, true));
}
// BOOLEAN columns (Oracle 23ai) are a PHP bool, NULL included
$b = $db->prepare('SELECT TRUE AS t, FALSE AS f, CAST(NULL AS BOOLEAN) AS n FROM dual');
must_true($b->execute() && $b->fetchRow() === ['T' => true, 'F' => false, 'N' => null], 'BOOLEAN columns as bool: ' . var_export($b->getErrorInfo(), true));
$f = $db->prepare('SELECT :v AS v FROM dual')->bindValue('v', 1.5, -1, RsDataBasePrepare::FLOAT);
must_true($f->execute() && $f->fetchRow()['V'] === '1.5', 'a float NUMBER can hold still travels as NUMBER (exact text back) after the BINARY_DOUBLE ones on the same SQL text: ' . var_export($f->getErrorInfo(), true));
// ...and the other way round: a NUMBER first, then INF on the same SQL text (the statement cache is keyed by the text)
$f = $db->prepare('SELECT :v AS w FROM dual')->bindValue('v', 1.5, -1, RsDataBasePrepare::FLOAT);
must_true($f->execute() && $f->fetchRow()['W'] === '1.5', 'NUMBER bind first: ' . ($f->getErrorMessage() ?? 'ok'));
$f = $db->prepare('SELECT :v AS w FROM dual')->bindValue('v', INF, -1, RsDataBasePrepare::FLOAT);
must_true($f->execute() && $f->fetchRow()['W'] === INF, 'then INF on the same SQL text: ' . ($f->getErrorMessage() ?? 'ok'));
$f = $db->prepare('SELECT :v AS w FROM dual')->bindValue('v', 1.5, -1, RsDataBasePrepare::FLOAT);
must_true($f->execute() && $f->fetchRow()['W'] === '1.5', 'then NUMBER again: ' . ($f->getErrorMessage() ?? 'ok'));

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
// DDL runs outside the transaction: Oracle commits before and after DDL, so the extension refuses it inside one
$db->prepare("BEGIN EXECUTE IMMEDIATE 'ALTER TABLE rsdb_smoke_lob ADD (ndoc NCLOB)'; EXCEPTION WHEN OTHERS THEN NULL; END;")->execute();
$db->beginTransaction();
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
// small reads on multibyte text: $length is a byte budget answered in whole UTF-8 characters
// (positions are characters, UTF-16 units); a $length shorter than the next character returns that
// one character, and only the characters returned advance the position (read(1) used to swallow
// the whole LOB and the next read() hit the end)
$nclob->seek(0);
$r1 = $nclob->read(1);
$r3 = $nclob->read(3);
$r10 = $nclob->read(10);
$rest = $nclob->read(10);
$nclob->close();
must_true($nclob instanceof RsDataBaseLob && $ncTail === '🙂' && $ncAll === 'Привет🙂', 'NCLOB read at a character offset returns UTF-8: tail=' . bin2hex((string) $ncTail));
must_true($r1 === 'П' && $r3 === 'р' && $r10 === 'ивет' && $rest === '🙂', 'read(1)/read(3)/read(10) on 2- and 4-byte characters: whole characters only, the position follows what was returned: ' . bin2hex($r1 . $r3 . $r10) . ' ' . bin2hex((string) $rest));
// a big budget from the third character reads through the 4-byte one, then the end
$nclob = $db->prepare('SELECT ndoc FROM rsdb_smoke_lob WHERE id = :id FOR UPDATE')->bindValue('id', 7)->fetchLobStream('ndoc');
$nclob->seek(2);
$tail = $nclob->read(100);
must_true($tail === 'ивет🙂' && $nclob->read(100) === null, 'read(100) from the third character reads through the 4-byte one: ' . bin2hex((string) $tail));
$nclob->close();
$nclob = $db->prepare('SELECT ndoc FROM rsdb_smoke_lob WHERE id = :id FOR UPDATE')->bindValue('id', 7)->fetchLobStream('ndoc');
$nclob->seek(6);
$emoji = $nclob->read(1);
must_true($emoji === '🙂', 'read(1) on a 4-byte character (2 units) returns the whole character: ' . bin2hex((string) $emoji));
$nclob->close();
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

// ---- transaction control belongs to the extension: every raw form is refused at prepare() ----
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

// ---- connect_timeout_ms / keepalive_s travel as Easy Connect Plus parameters (Oracle Client 19c+):
// the client must accept the connect string, and a 1 s connect timeout to a black hole
// (TEST-NET-1, never routed) must return in seconds instead of the OS default
$ecp = RsDataBaseConnect::getNewInstance($dsn . '?connect_timeout_ms=5000&keepalive_s=30', true);
$ecpQ = $ecp->prepare('SELECT 1 AS x FROM dual');
must_true($ecpQ->execute() && (int) $ecpQ->fetchRow()['X'] === 1, 'connect_timeout_ms / keepalive_s connect: ' . ($ecpQ->getErrorMessage() ?? ''));
$ecp->close();
$t0 = microtime(true);
try {
    RsDataBaseConnect::getNewInstance(preg_replace('/@[^\/]+\//', '@192.0.2.1:1521/', $dsn) . '?connect_timeout_ms=1000', false);
    $blackHole = 'connected?!';
} catch (RsDataBaseConnectionException $e) {
    $blackHole = $e->getMessage();
}
$elapsed = microtime(true) - $t0;
must_true($elapsed < 15 && str_contains(strtolower($blackHole), 'timeout'), sprintf('connect_timeout_ms=1000 to a black hole: %.1f s, %s', $elapsed, $blackHole));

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
// savepoint management inside a block is refused for every name, the internal prefix included
foreach (['BEGIN SAVEPOINT RSDB_1_2; END;', 'BEGIN ROLLBACK TO SAVEPOINT rsdb_1_2; END;', 'BEGIN SAVEPOINT "RSDB_1_2"; END;'] as $sql) {
    $refused = false;
    try {
        $tx->prepare($sql);
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'savepoint management');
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

// ---- DDL inside a transaction is refused: Oracle commits before and after every DDL ----
$tx = RsDataBaseConnect::getNewInstance($dsn, true);
$tx->beginTransaction();
foreach ([
    'CREATE TABLE rsdb_ddl_probe(id NUMBER)',
    'TRUNCATE TABLE rsdb_ddl_probe',
    'ALTER TABLE rsdb_ddl_probe ADD (x NUMBER)',
    "BEGIN EXECUTE IMMEDIATE 'TRUNCATE TABLE rsdb_ddl_probe'; END;",
    "BEGIN DBMS_UTILITY.EXECUTE_DDL_STATEMENT('CREATE TABLE rsdb_ddl_probe(id NUMBER)'); END;",
    'BEGIN EXECUTE IMMEDIATE v_sql; END;',
    'DECLARE c INTEGER; BEGIN c := DBMS_SQL.OPEN_CURSOR; END;',
] as $sql) {
    // a block is judged at prepare() (exception), a plain statement at execute() (false + message)
    $refused = 'not refused';
    try {
        $st = $tx->prepare($sql);
        $refused = $st->execute() === false && str_contains((string) $st->getErrorMessage(), 'commit the transaction') ? 'ok' : 'executed: ' . (string) $st->getErrorMessage();
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'commit the transaction') ? 'ok' : $e->getMessage();
    }
    must_true($refused === 'ok', 'refused inside the transaction: ' . str_replace("\n", ' ', $sql) . ' -> ' . $refused);
}
must_true($tx->getTransactionLevel() === 1, 'the level stays 1 after the refusals');
$tx->rollBack();
// outside a transaction DDL runs as usual
must_true($tx->prepare('CREATE TABLE rsdb_ddl_probe(id NUMBER)')->execute(), 'DDL outside a transaction');
must_true($tx->prepare('DROP TABLE rsdb_ddl_probe')->execute(), 'DROP outside a transaction');
must_true($tx->getTransactionLevel() === 0, 'level 0 after DDL');
// savepoint management inside a block: refused for user names too (the stack would diverge)
foreach (['BEGIN ROLLBACK TO SAVEPOINT before; END;', 'BEGIN SAVEPOINT inside_blk; END;'] as $sql) {
    $refused = false;
    try {
        $tx->prepare($sql);
    } catch (RsDataBaseException $e) {
        $refused = str_contains($e->getMessage(), 'savepoint management');
    }
    must_true($refused, 'refused: ' . $sql);
}
// Oracle folds savepoint names: foo and FOO are one savepoint on the server and in the bookkeeping
$tx->beginTransaction();
$tx->savepoint('foo');
$tx->beginTransaction();
$tx->rollBackTo('FOO');
must_true($tx->getTransactionLevel() === 1, 'rollBackTo(FOO) rolled back to savepoint(foo) and dropped level 2');
$tx->rollBack();
$tx->close();
// an unknown savepoint name is refused by the bookkeeping before the server (ORA-01086 there)
$tx = RsDataBaseConnect::getNewInstance($dsn, true);
$tx->beginTransaction();
$tx->savepoint('known');
foreach (['releaseSavepoint', 'rollBackTo'] as $m) {
    $failed = false;
    try {
        $tx->$m('nope');
    } catch (RsDataBaseException $e) {
        $failed = str_contains($e->getMessage(), 'does not exist');
    }
    must_true($failed, "$m of an unknown savepoint is refused by name");
}
$tx->rollBack();
$tx->close();
// DBMS_LOCK.ALLOCATE_UNIQUE commits: refused at prepare()
$alloc = false;
$p = RsDataBaseConnect::getNewInstance($dsn, true);
try {
    $p->prepare("BEGIN DBMS_LOCK.ALLOCATE_UNIQUE('rsdb_probe', 'rsdb probe lock'); END;");
} catch (RsDataBaseException $e) {
    $alloc = str_contains($e->getMessage(), 'ALLOCATE_UNIQUE');
}
must_true($alloc, 'DBMS_LOCK.ALLOCATE_UNIQUE is refused');
$p->close();

// ---- round 18: labels, N'…' and DBMS_STANDARD are COMMIT spellings too ----
$p = RsDataBaseConnect::getNewInstance($dsn, true);
foreach (['BEGIN <<lbl>> COMMIT; END;', "BEGIN EXECUTE IMMEDIATE N'COMMIT'; END;", 'BEGIN DBMS_STANDARD.COMMIT; END;', 'BEGIN <<x>> ROLLBACK WORK TO SAVEPOINT s; END;'] as $sql) {
    $refused = false;
    try {
        $p->prepare($sql);
    } catch (RsDataBaseException $e) {
        $refused = true;
    }
    must_true($refused, "refused at prepare(): $sql");
}
// OUT without a type from a NULL start: a full-sized buffer
$out = null;
$o = $p->prepare('BEGIN :o := 12345; END;')->bind('o', $out);
must_true($o->execute() && $out === '12345', 'OUT without a type writes more than one character: ' . var_export($out, true));

// ---- a stored procedure commits behind the bookkeeping: the server-side watch reports it and discards the transaction ----
$p->rollBack(); // the block above left an implicit transaction open: DDL is refused inside one
$ddl = $p->prepare('CREATE OR REPLACE PROCEDURE rsdb_commit_probe IS BEGIN COMMIT; END;');
must_true($ddl->execute(), 'the probe procedure is created: ' . ($ddl->getErrorMessage() ?? 'ok'));
$p->beginTransaction();
$p->prepare("INSERT INTO rsdb_smoke_lob (id, doc) VALUES (77, 'committed behind the bookkeeping')")->execute();
$probe = $p->prepare('BEGIN rsdb_commit_probe; END;');
$detected = !$probe->execute() && str_contains($probe->getErrorMessage(), 'behind the extension');
must_true($detected, 'a block that commits through a procedure is reported: ' . ($probe->getErrorMessage() ?? 'no error'));
must_true($p->getTransactionLevel() === 0, 'the transaction bookkeeping was discarded (level 0)');
must_true($p->beginTransaction() && $p->getTransactionLevel() === 1, 'a new transaction starts cleanly');
// ---- the application's own ORA-02099 is not the watch's report: its transaction stays ----
$p->prepare("INSERT INTO rsdb_smoke_lob (id, doc) VALUES (78, 'business error')")->execute();
$own = $p->prepare("BEGIN RAISE_APPLICATION_ERROR(-20099, 'business rule violated'); END;");
$own_ok = $own->execute();
must_true($own_ok === false && str_contains($own->getErrorMessage(), 'business rule violated') && !str_contains($own->getErrorMessage(), 'discarded'), "the application's ORA-02099 is reported as it is: " . ($own->getErrorMessage() ?? 'no error'));
must_true($p->getTransactionLevel() === 1, "the application's ORA-02099 does not discard the transaction: level " . $p->getTransactionLevel());
must_true($p->commit() && $p->getTransactionLevel() === 0, 'commit after the application error');
$q = $p->prepare('SELECT count(*) AS n FROM rsdb_smoke_lob WHERE id IN (77, 78)');
$q->execute();
must_true((int) $q->fetchRow()['N'] === 2, 'the work before the application error is committed (77: the probe, 78: this transaction)');
$p->prepare('DELETE FROM rsdb_smoke_lob WHERE id IN (77, 78)')->execute();
$p->commit(); // the probe committed row 77 earlier: both rows are removed for good
$p->prepare('DROP PROCEDURE rsdb_commit_probe')->execute();
$p->close();

// ---- a savepoint made before beginTransaction() (in the implicit transaction) stays known and usable ----
$imp = RsDataBaseConnect::getNewInstance($dsn, false);
$imp->prepare("INSERT INTO rsdb_smoke_lob (id, doc) VALUES (81, 'before begin')")->execute(); // opens the transaction implicitly
$imp->savepoint('pre_begin');
$imp->prepare("INSERT INTO rsdb_smoke_lob (id, doc) VALUES (82, 'after pre_begin')")->execute();
must_true($imp->beginTransaction() && $imp->getTransactionLevel() === 1, 'beginTransaction() inside the implicit transaction');
try {
    $imp->rollBackTo('pre_begin');
    $msg = 'ok';
} catch (RsDataBaseException $e) {
    $msg = $e->getMessage();
}
$q = $imp->prepare('SELECT count(*) AS n FROM rsdb_smoke_lob WHERE id = 82');
$q->execute();
must_true((int) $q->fetchRow()['N'] === 0, "rollBackTo() reaches a savepoint created before beginTransaction(): $msg");
$q = $imp->prepare('SELECT count(*) AS n FROM rsdb_smoke_lob WHERE id = 81');
$q->execute();
must_true((int) $q->fetchRow()['N'] === 1, 'the work before the savepoint survives');
$imp->rollBack();
$imp->close();

// ---- session-scoped global temporary table: rows do not leak into the next lease ----
$gdsn = preg_replace('/\?.*/', '', $dsn) . '?call_timeout_ms=30000';
$ga = RsDataBaseConnect::getNewInstance($gdsn, true);
$ga->prepare('DROP TABLE rsdb_gtt_leak')->execute();
$ga->prepare('CREATE GLOBAL TEMPORARY TABLE rsdb_gtt_leak (v VARCHAR2(20)) ON COMMIT PRESERVE ROWS')->execute();
$ga->beginTransaction();
$ga->prepare("INSERT INTO rsdb_gtt_leak VALUES ('lease one')")->execute();
$ga->commit();
$ga->close(); // persistent: the reset deletes the session's temporary-table rows
$gb = RsDataBaseConnect::getNewInstance($gdsn, true);
$cnt = $gb->prepare('SELECT COUNT(*) AS n FROM rsdb_gtt_leak');
must_true($cnt->execute() && (int) $cnt->fetchRow()['N'] === 0, 'rows of a session temporary table are gone at the next lease');
$gb->prepare('DROP TABLE rsdb_gtt_leak')->execute();
$gb->close();

fwrite(STDOUT, "smoke_oracle OK\n");
exit(0);
