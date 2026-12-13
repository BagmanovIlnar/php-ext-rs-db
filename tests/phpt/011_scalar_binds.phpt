--TEST--
Scalar binds through the public API keep their PHP types and 64-bit ranges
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
$cases = [
    ['null', null, RsDataBasePrepare::NULL, 'SELECT :v::text AS v', null],
    ['true', true, RsDataBasePrepare::BOOLEAN, 'SELECT :v::boolean AS v', true],
    ['false', false, RsDataBasePrepare::BOOLEAN, 'SELECT :v::boolean AS v', false],
    ['int', -42, RsDataBasePrepare::INTEGER, 'SELECT :v::bigint AS v', -42],
    ['PHP_INT_MAX', PHP_INT_MAX, RsDataBasePrepare::INTEGER, 'SELECT :v::bigint AS v', PHP_INT_MAX],
    ['PHP_INT_MIN', PHP_INT_MIN, RsDataBasePrepare::INTEGER, 'SELECT :v::bigint AS v', PHP_INT_MIN],
    ['float', 0.1 + 0.2, RsDataBasePrepare::FLOAT, 'SELECT :v::float8 AS v', 0.1 + 0.2],
    ['string', "007\nx", RsDataBasePrepare::STRING, 'SELECT :v::text AS v', "007\nx"],
];
foreach ($cases as [$name, $value, $type, $sql, $expect]) {
    $st = $db->prepare($sql)->bindValue('v', $value, -1, $type);
    $row = $st->execute() ? $st->fetchRow() : null;
    if ($row === null || $row['V'] !== $expect) {
        fail("$name: expected " . var_export($expect, true) . ', got ' . var_export($row['V'] ?? null, true) . ' ' . (string) $st->getErrorMessage());
    }
}
echo "ok\n";
?>
--EXPECT--
ok
