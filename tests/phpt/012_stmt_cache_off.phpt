--TEST--
stmt_cache_size=0: no statement reuse and no server-side prepared statements left behind
--SKIPIF--
<?php
if (!extension_loaded('rs_database_connect')) {
    die('skip rs_database_connect not loaded');
}
if (getenv('RSDB_DSN') === false || getenv('RSDB_DSN') === '' || !str_starts_with(getenv('RSDB_DSN'), 'pg://')) {
    die('skip RSDB_DSN (pg://) not set');
}
--INI--
rs_database_connect.stmt_cache_size=0
--FILE--
<?php
$dsn = getenv('RSDB_DSN');
function fail(string $m): never {
    fwrite(STDERR, "FAIL: $m\n");
    exit(1);
}
if (ini_get('rs_database_connect.stmt_cache_size') !== '0') {
    fail('stmt_cache_size=0 was not applied');
}
$db = RsDataBaseConnect::getNewInstance($dsn, false);
// 70 distinct statements: each one is prepared on the server and deallocated again when
// its Statement handle is dropped (tokio-postgres sends Close + Sync) — nothing accumulates
for ($i = 0; $i < 70; $i++) {
    $st = $db->prepare("SELECT $i AS n");
    if (!$st->execute()) {
        fail('execute: ' . $st->getErrorMessage());
    }
}
$st = $db->prepare('SELECT count(*) AS n FROM pg_prepared_statements');
$st->execute();
$n = (int) $st->fetchRow()['N'];
if ($n >= 64) {
    fail("server-side prepared statements accumulate with stmt_cache_size=0: $n");
}
echo "ok $n\n";
?>
--EXPECTF--
ok %d
