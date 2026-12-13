--TEST--
readAll() over lob_max_bytes restores the LOB position; read() continues without loss
--SKIPIF--
<?php
if (!extension_loaded('rs_database_connect')) {
    die('skip rs_database_connect not loaded');
}
if (getenv('RSDB_DSN') === false || getenv('RSDB_DSN') === '') {
    die('skip RSDB_DSN not set');
}
if (!str_starts_with(getenv('RSDB_DSN'), 'pg://')) {
    die('skip PostgreSQL DSN required');
}
?>
--INI--
rs_database_connect.lob_max_bytes=1000
--FILE--
<?php
$dsn = getenv('RSDB_DSN');
function fail(string $m): never {
    fwrite(STDERR, "FAIL: $m\n");
    exit(1);
}

$db = RsDataBaseConnect::getNewInstance($dsn, false);
$db->beginTransaction();
$q = $db->prepare('SELECT lo_create(0) AS loid');
$q->execute();
$loid = (int) $q->fetchRow()['LOID'];
$lob = $db->prepare('SELECT CAST(:loid AS oid) AS doc')->bindValue('loid', $loid)->fetchLobStream('doc');
$data = str_repeat('A', 1000) . str_repeat('B', 1000) . str_repeat('C', 500);
if ($lob->write($data) !== 2500 || $lob->getSize() !== 2500) { fail('write'); }

// 1) over the limit from position 0: error, position back at 0, nothing lost
$lob->seek(0);
$threw = false;
try {
    $lob->readAll();
} catch (RsDataBaseException $e) {
    $threw = str_contains($e->getMessage(), 'lob_max_bytes');
}
if (!$threw) { fail('readAll() over the limit must throw'); }
$all = '';
while (($chunk = $lob->read(400)) !== null) {
    $all .= $chunk;
}
if ($all !== $data || !$lob->eof()) { fail('data lost after readAll() over the limit: ' . strlen($all)); }

// 2) over the limit from the middle: the position goes back to 1000, not 0
$lob->seek(1000);
try {
    $lob->readAll();
    fail('readAll() must throw again');
} catch (RsDataBaseException $e) {
}
if ($lob->read(3) !== 'BBB') { fail('position not restored to 1000'); }

// 3) under the limit from position 2000: works
$lob->seek(2000);
if ($lob->readAll() !== str_repeat('C', 500)) { fail('readAll() under the limit'); }

$lob->close();
$db->rollBack();
echo "ok\n";
?>
--EXPECT--
ok
