--TEST--
Bind values: assoc and sparse arrays bind their values in order; nested arrays, objects and resources are refused, never a crash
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
--FILE--
<?php
$dsn = getenv('RSDB_DSN');
function fail(string $m): never {
    fwrite(STDERR, "FAIL: $m\n");
    exit(1);
}
$db = RsDataBaseConnect::getNewInstance($dsn, false);
$sql = 'SELECT unnest(:items ::text[]) AS v';

$st = $db->prepare($sql)->bindValue('items', ['a' => 'x', 7 => 'y']);
if (!$st->execute() || array_column($st->fetchAllRows(), 'V') !== ['x', 'y']) {
    fail('assoc/sparse array must bind its values in order');
}
$st = $db->prepare($sql)->bind('items', $arr);
$arr = [2 => 'z', 'k' => 'w'];
if (!$st->execute() || array_column($st->fetchAllRows(), 'V') !== ['z', 'w']) {
    fail('bind() by reference: assoc/sparse array must bind its values in order');
}
foreach ([[[['a']], 'nested arrays'], [new stdClass(), 'unsupported'], [tmpfile(), 'unsupported']] as [$value, $needle]) {
    $msg = 'no exception';
    try {
        $db->prepare($sql)->bindValue('items', $value)->execute();
    } catch (RsDataBaseException $e) {
        $msg = $e->getMessage();
    }
    if (!str_contains($msg, $needle)) {
        fail("expected '$needle', got: $msg");
    }
}
// the connection is intact after the refusals
if (!$db->prepare('SELECT 1 AS x')->execute()) {
    fail('connection unusable after refused binds');
}
echo "ok\n";
?>
--EXPECT--
ok
