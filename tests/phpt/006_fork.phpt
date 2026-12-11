--TEST--
pcntl_fork(): the child reconnects transparently, the parent keeps its backend (NTS)
--SKIPIF--
<?php
if (!extension_loaded('rs_database_connect')) {
    die('skip rs_database_connect not loaded');
}
if (PHP_ZTS) {
    die('skip fork() is not supported on ZTS builds');
}
if (PHP_OS_FAMILY === 'Windows' || !extension_loaded('pcntl')) {
    die('skip pcntl not available');
}
if (getenv('RSDB_DSN') === false || getenv('RSDB_DSN') === '') {
    die('skip RSDB_DSN not set');
}
?>
--FILE--
<?php
$dsn = getenv('RSDB_DSN');
function fail(string $m): never {
    fwrite(STDERR, "FAIL: $m\n");
    exit(1);
}
function backend_pid(RsDataBaseConnect $db): int {
    if ($db->getDriver() === 'pg') {
        $q = $db->prepare('SELECT pg_backend_pid() AS pid');
    } else {
        $q = $db->prepare('SELECT CAST(s.sid AS NUMBER) AS pid FROM v$mystat WHERE rownum = 1');
    }
    $q->execute();
    $row = $q->fetchRow();
    return (int)($row['PID'] ?? $row['pid']);
}

$db = RsDataBaseConnect::getInstance($dsn, true);
if ($db->ping() !== true) { fail('ping on fresh connection'); }
$parentPid = backend_pid($db);

$pid = pcntl_fork();
if ($pid === -1) { fail('fork failed'); }
if ($pid === 0) {
    // Child: the inherited lease belongs to the parent; the first use reconnects.
    $child = RsDataBaseConnect::getInstance($dsn, true);
    try {
        if ($child->ping() !== true) { fail('child ping'); }
        $childPid = backend_pid($child);
    } catch (Throwable $e) {
        fail('child could not reconnect after fork: ' . $e->getMessage());
    }
    echo "child backend " . ($childPid === $parentPid ? 'SAME' : 'own') . "\n";
    exit($childPid === $parentPid ? 1 : 0);
}

pcntl_waitpid($pid, $status);
$exitCode = pcntl_wexitstatus($status);
echo "child exit $exitCode\n";
// Parent: its own connection is untouched.
if ($db->ping() !== true) { fail('parent ping after fork'); }
echo 'parent backend ' . (backend_pid($db) === $parentPid ? 'same' : 'CHANGED') . "\n";
if (backend_pid($db) !== $parentPid) { fail('parent backend changed'); }
echo "connections " . count(RsDataBaseConnect::getConnections()) . "\n";
?>
--EXPECT--
child backend own
child exit 0
parent backend same
connections 1
