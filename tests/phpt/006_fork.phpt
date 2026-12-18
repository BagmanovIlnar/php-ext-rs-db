--TEST--
pcntl_fork(): the child reconnects transparently, the parent keeps its backend; rollBack() is a valid first call in a child forked inside a transaction (NTS)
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

// A transaction opened before the fork cannot continue in the child — the error says
// "call rollBack()", so the *first* rollBack() must perform the recovery.
$db->beginTransaction();
$pid = pcntl_fork();
if ($pid === -1) { fail('second fork failed'); }
if ($pid === 0) {
    $child = RsDataBaseConnect::getInstance($dsn, true);
    try {
        $child->rollBack();
        $q = $child->prepare('SELECT 1 AS x');
        $q->execute();
        $ok = $q->fetchRow()['X'] == 1 && $child->getTransactionLevel() === 0;
    } catch (Throwable $e) {
        fail('first rollBack() in the child failed: ' . $e->getMessage());
    }
    echo 'child rollBack ' . ($ok ? 'ok' : 'NO DATA') . "\n";
    exit($ok ? 0 : 1);
}
pcntl_waitpid($pid, $status);
echo "child exit " . pcntl_wexitstatus($status) . "\n";
$db->rollBack();
if ($db->ping() !== true) { fail('parent ping after second fork'); }

// A statement prepared before the fork is the first thing the child uses: it
// reconnects itself and keeps working (execute() true, fetchRow() returns the row).
$pre = $db->prepare('SELECT 7 AS x');
$pid = pcntl_fork();
if ($pid === -1) { fail('third fork failed'); }
if ($pid === 0) {
    try {
        $ok = $pre->execute() && (int) $pre->fetchRow()['X'] === 7;
    } catch (Throwable $e) {
        fail('statement prepared before the fork, executed first in the child: ' . $e->getMessage());
    }
    echo 'child pre-fork statement ' . ($ok ? 'ok' : 'NO DATA') . "\n";
    exit($ok ? 0 : 1);
}
pcntl_waitpid($pid, $status);
echo "child exit " . pcntl_wexitstatus($status) . "\n";
if (!$pre->execute() || (int) $pre->fetchRow()['X'] !== 7) { fail('parent: the pre-fork statement'); }
echo "parent pre-fork statement ok\n";
?>
--EXPECT--
child backend own
child exit 0
parent backend same
connections 1
child rollBack ok
child exit 0
child pre-fork statement ok
child exit 0
parent pre-fork statement ok
