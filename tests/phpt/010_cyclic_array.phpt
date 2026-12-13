--TEST--
A self-referencing array bind is refused without recursion; the process survives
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

$a = [];
$a[] = &$a;
$msg = 'no exception';
try {
    $db->prepare($sql)->bindValue('items', $a)->execute();
} catch (RsDataBaseException $e) {
    $msg = $e->getMessage();
}
if (!str_contains($msg, 'nested arrays')) {
    fail("bindValue(): expected a bind error, got: $msg");
}
$b = [];
$b['self'] = &$b;
$msg = 'no exception';
try {
    $db->prepare($sql)->bind('items', $b)->execute();
} catch (RsDataBaseException $e) {
    $msg = $e->getMessage();
}
if (!str_contains($msg, 'nested arrays')) {
    fail("bind(): expected a bind error, got: $msg");
}
if (!$db->prepare('SELECT 1 AS x')->execute()) {
    fail('connection unusable after the refused binds');
}
unset($a[0], $a, $b['self'], $b);
echo "ok\n";
?>
--EXPECT--
ok
