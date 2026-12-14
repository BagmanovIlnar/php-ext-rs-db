--TEST--
PostgreSQL: session_reset=2 (Soft) restores the session role — a committed SET ROLE does not leak into the next lease of the slot
--SKIPIF--
<?php
if (!extension_loaded('rs_database_connect')) {
    die('skip rs_database_connect not loaded');
}
if (getenv('RSDB_DSN') === false || getenv('RSDB_DSN') === '') {
    die('skip RSDB_DSN not set');
}
if (!str_starts_with(getenv('RSDB_DSN'), 'pg')) {
    die('skip PostgreSQL only');
}
?>
--INI--
rs_database_connect.session_reset=2
--FILE--
<?php
$dsn = getenv('RSDB_DSN');
function fail(string $m): never {
    fwrite(STDERR, "FAIL: $m\n");
    exit(1);
}
function q1(RsDataBaseConnect $db, string $sql): mixed {
    $q = $db->prepare($sql);
    if (!$q->execute()) {
        fail($sql . ': ' . $q->getErrorMessage());
    }
    $r = $q->fetchRow();
    return $r === null ? null : reset($r);
}

$a = RsDataBaseConnect::getInstance($dsn, true);
q1($a, 'DROP ROLE IF EXISTS rsdb_role_013');
q1($a, 'CREATE ROLE rsdb_role_013');
$a->beginTransaction();
q1($a, 'SET ROLE rsdb_role_013');
if (q1($a, 'SELECT current_user') !== 'rsdb_role_013') {
    fail('SET ROLE was not applied');
}
$a->commit();
$a->close(); // back to the persistent pool, Soft reset

$b = RsDataBaseConnect::getInstance($dsn, true);
$cu = q1($b, 'SELECT current_user');
$mode = ini_get('rs_database_connect.session_reset');
echo "session_reset=$mode current_user=$cu\n";
q1($b, 'RESET ROLE');
q1($b, 'DROP ROLE rsdb_role_013');
if ($cu !== 'rsdb') {
    fail('the role leaked into the next lease');
}
?>
--EXPECT--
session_reset=2 current_user=rsdb
