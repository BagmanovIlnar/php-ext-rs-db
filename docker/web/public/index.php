<?php
declare(strict_types=1);

/**
 * Test page served by every php-fpm container of `docker compose --profile web`
 * (routes: docker/web/nginx.conf): /php8_2/ ... /php8_5_zts/. It shows the
 * environment, the extension's INI / pool / parse-cache state and runs the same
 * PostgreSQL and Oracle checks on every PHP version and thread-safety mode.
 * Nothing is left behind on the servers: the LOB checks run inside a
 * transaction that is rolled back at the end.
 */

const VARIANTS = [
    'php8_2' => '8.2', 'php8_2_zts' => '8.2 ZTS',
    'php8_3' => '8.3', 'php8_3_zts' => '8.3 ZTS',
    'php8_4' => '8.4', 'php8_4_zts' => '8.4 ZTS',
    'php8_5' => '8.5', 'php8_5_zts' => '8.5 ZTS',
];

$base = rtrim(str_replace('\\', '/', dirname($_SERVER['SCRIPT_NAME'] ?? '/')), '/') . '/';
$me = trim($base, '/');
$pgDsn = getenv('RSDB_PG_DSN') ?: 'pg://rsdb:rsdb@postgres:5432/rsdb_test';
$oraDsn = getenv('RSDB_ORA_DSN') ?: 'oci8://rsdb:rsdb@oracle:1521/FREEPDB1:dedicated';
$masked = fn (string $dsn): string => preg_replace('#://([^:/@]+):[^@]*@#', '://$1:***@', $dsn) ?? $dsn;
$first = fn (array $row) => array_values($row)[0] ?? null; // first column (PG lower-case, Oracle upper-case)

// ---- rendering helpers ------------------------------------------------------------
function h(mixed $v): string
{
    return htmlspecialchars((string) $v, ENT_QUOTES | ENT_SUBSTITUTE, 'UTF-8');
}

function fmt(mixed $v): string
{
    if (is_bool($v)) {
        return $v ? 'true' : 'false';
    }
    if (is_array($v)) {
        return json_encode($v, JSON_UNESCAPED_UNICODE) ?: '[]';
    }
    if ($v === null) {
        return 'null';
    }
    $s = (string) $v;
    return strlen($s) > 200 ? h(substr($s, 0, 200)) . '…' : h($s);
}

function table(iterable $rows, string $keyTitle = 'Параметр', string $valueTitle = 'Значение'): void
{
    echo '<table><tr><th>', h($keyTitle), '</th><th>', h($valueTitle), '</th></tr>';
    foreach ($rows as $k => $v) {
        echo '<tr><td>', h((string) $k), '</td><td>', fmt($v), '</td></tr>';
    }
    echo '</table>';
}

function rows(array $list): void
{
    echo '<table>';
    foreach ($list as $i => $row) {
        if ($i === 0) {
            echo '<tr>';
            foreach (array_keys($row) as $col) {
                echo '<th>', h((string) $col), '</th>';
            }
            echo '</tr>';
        }
        echo '<tr>';
        foreach ($row as $v) {
            echo '<td>', fmt($v), '</td>';
        }
        echo '</tr>';
    }
    echo '</table>';
}

function check(string $title, callable $fn): void
{
    echo '<section><h2>', h($title), '</h2>';
    try {
        $fn();
    } catch (Throwable $e) {
        echo '<p class="err"><b>', h(get_class($e)), '</b>: ', h($e->getMessage()), '</p>';
    }
    echo '</section>';
}

/** Prepares + executes; throws with the classified error info when execute() fails. */
function q(RsDataBaseConnect $db, string $sql, array $binds = []): RsDataBasePrepare
{
    $st = $db->prepare($sql);
    foreach ($binds as $name => $value) {
        $st->bindValue((string) $name, $value);
    }
    if (!$st->execute()) {
        throw new RuntimeException($sql . ' → ' . ($st->getErrorMessage() ?? '?') . ' ' . json_encode($st->getErrorInfo()));
    }
    return $st;
}

function col(array $row, string $name): mixed
{
    foreach ($row as $k => $v) {
        if (strcasecmp((string) $k, $name) === 0) {
            return $v;
        }
    }
    return null;
}

// ---- page ------------------------------------------------------------------------
header('Content-Type: text/html; charset=utf-8');
$loaded = extension_loaded('rs_database_connect');
?>
<!doctype html>
<html lang="ru">
<head>
<meta charset="utf-8">
<title>rs_database_connect · PHP <?= h(PHP_VERSION) ?></title>
<style>
body{font:14px/1.45 system-ui,sans-serif;margin:0;padding:0 24px 40px;background:#0f1419;color:#d8dee9}
header{display:flex;flex-wrap:wrap;gap:16px;align-items:baseline;margin:16px 0 4px}
h1{font-size:20px;margin:0}h2{font-size:16px;margin:0 0 8px;color:#88c0d0}
nav a{display:inline-block;margin:0 6px 6px 0;padding:3px 9px;border:1px solid #3b4252;border-radius:4px;color:#88c0d0;text-decoration:none}
nav a.on{background:#3b4252;color:#eceff4;font-weight:600}
section{background:#1b222b;border:1px solid #2e3440;border-radius:6px;padding:12px 16px;margin:14px 0}
table{border-collapse:collapse;margin:6px 0}
td,th{border:1px solid #2e3440;padding:3px 10px;text-align:left;vertical-align:top;font-family:ui-monospace,Menlo,monospace;font-size:13px}
th{color:#88c0d0;font-weight:600}
code{color:#a3be8c}.err{color:#bf616a}.ok{color:#a3be8c}
</style>
</head>
<body>
<header>
<h1>rs_database_connect</h1>
<span>PHP <b><?= h(PHP_VERSION) ?></b> · <?= PHP_ZTS ? '<b>ZTS</b>' : 'NTS' ?> · <?= h(PHP_SAPI) ?> · <?= h(PHP_OS) . ' ' . h(php_uname('m')) ?> · pid <?= getmypid() ?></span>
<span><?= $loaded ? '<span class="ok">расширение загружено</span>' : '<span class="err">расширение НЕ загружено</span>' ?></span>
</header>
<nav>
<?php foreach (VARIANTS as $path => $label): ?>
<a href="/<?= h($path) ?>/"<?= $path === $me ? ' class="on"' : '' ?>><?= h($label) ?></a>
<?php endforeach; ?>
<a href="/<?= h($me) ?>/phpinfo">phpinfo →</a>
</nav>

<?php if (!$loaded): ?>
<section><p class="err">extension=rs_database_connect не загружен в этом контейнере (см. <code>php -m</code>, <code>/usr/local/etc/php/conf.d/20-rs_database_connect.ini</code>).</p></section>
</body></html>
<?php exit; endif; ?>

<?php check('Расширение и INI', function () {
    table([
        'phpversion' => phpversion('rs_database_connect') ?: '(не задана)',
        'PostgreSQL драйвер' => RsDataBaseConnect::isSupported('pg') ? 'да' : 'нет',
        'Oracle драйвер' => RsDataBaseConnect::isSupported('oci8') ? 'да' : 'нет',
        'класс исключения' => RsDataBaseException::class,
    ]);
    $ini = [];
    foreach (ini_get_all('rs_database_connect') as $k => $v) {
        $ini[substr((string) $k, strlen('rs_database_connect.'))] = $v['local_value'];
    }
    table($ini, 'INI', 'Значение');
}); ?>

<?php check('Пул соединений и кэш парса (процесс FPM)', function () {
    table(RsDataBaseConnect::getPoolStats(), 'Метрика', 'Значение');
    table(RsDataBaseConnect::getParseCacheStats(), 'Кэш парса', 'Значение');
    $list = RsDataBaseConnect::getConnections();
    echo '<p>Слотов в пуле: ', count($list), '</p>';
    if ($list) {
        rows($list);
    }
}); ?>

<?php check('PostgreSQL · ' . $masked($pgDsn), function () use ($pgDsn, $first) {
    $db = RsDataBaseConnect::getInstance($pgDsn, true);
    table([
        'ping' => $db->ping(),
        'драйвер' => $db->getDriver(),
        'SELECT version()' => col(q($db, 'SELECT version()')->fetchRow(), 'version'),
        'pg_backend_pid' => col(q($db, 'SELECT pg_backend_pid() AS pid')->fetchRow(), 'pid'),
    ]);
    $sum = col(q($db, 'SELECT CAST(:a AS int) + CAST(:b AS int) AS sum', [':a' => 3, ':b' => 4])->fetchRow(), 'sum'); // PostgreSQL does not infer parameter types
    table(['bind :a + :b' => $sum]);

    $st = q($db, "SELECT i, 'строка ' || i AS name FROM generate_series(1, 5) AS i ORDER BY i");
    table(['fetchAllRows' => count($st->fetchAllRows()) . ' строк']);

    $st = $db->prepare('SELECT i FROM generate_series(1, 6) AS i ORDER BY i');
    if (!$st->executeStreaming(2)) {
        throw new RuntimeException($st->getErrorMessage() ?? 'executeStreaming');
    }
    $batches = [];
    while (($chunk = $st->fetchRows(2)) !== []) {
        $batches[] = implode(',', array_map(fn ($r) => (int) $first($r), $chunk));
    }
    table(['executeStreaming(2), пачки fetchRows(2)' => implode(' | ', $batches)]);

    // transaction guard + named savepoints: the guard's exception is rethrown, the
    // outer transaction stays usable
    $db->beginTransaction();
    $db->savepoint('sp1');
    $caught = null;
    try {
        $db->transaction(function () {
            throw new RuntimeException('исключение внутри transaction()');
        });
    } catch (RuntimeException $e) {
        $caught = get_class($e) . ': ' . $e->getMessage();
    }
    table([
        'transaction() пробросил исключение' => $caught,
        'уровень после guard' => $db->getTransactionLevel(),
        'SELECT 1 после исключения' => col(q($db, 'SELECT 1 AS x')->fetchRow(), 'x'),
    ]);
    $db->rollBack();
    table(['после rollBack(): inTransaction' => $db->inTransaction()]);

    // classified errors
    q($db, 'CREATE TEMP TABLE IF NOT EXISTS rsdb_web_unique (id int PRIMARY KEY)');
    q($db, 'TRUNCATE rsdb_web_unique'); // the pooled session may keep the temp table
    q($db, 'INSERT INTO rsdb_web_unique VALUES (1)');
    $dup = $db->prepare('INSERT INTO rsdb_web_unique VALUES (1)');
    $dup->execute();
    $missing = $db->prepare('SELECT * FROM rsdb_web_no_such_table');
    $missing->execute();
    table([
        'duplicate key' => $dup->getErrorInfo(),
        'undefined table' => $missing->getErrorInfo(),
        'соединение' => $db->getErrorInfo(),
    ], 'Ошибка', 'getErrorInfo()');

    // LOB: a large object created inside the transaction, discarded by rollBack()
    $db->beginTransaction();
    $loid = (int) col(q($db, 'SELECT lo_create(0) AS loid')->fetchRow(), 'loid');
    $lob = q($db, 'SELECT CAST(:loid AS oid) AS doc', [':loid' => $loid])->fetchLobStream('doc');
    $text = str_repeat('Lorem ipsum dolor sit amet ', 16000); // ~430 KB
    $written = $lob->write($text);
    $lob->seek(strlen($text) - 5);
    table([
        'write' => $written . ' байт',
        'getSize' => $lob->getSize(),
        'seek(-5) + read' => $lob->read(100),
        'eof' => $lob->eof(),
    ]);
    $lob->close();
    $db->rollBack();
}); ?>

<?php check('Oracle · ' . $masked($oraDsn), function () use ($oraDsn, $first) {
    $db = RsDataBaseConnect::getInstance($oraDsn, true);
    table([
        'ping' => $db->ping(),
        'драйвер' => $db->getDriver(),
        'v$version' => col(q($db, 'SELECT banner FROM v$version')->fetchRow(), 'BANNER'),
        'SELECT 1 FROM dual' => col(q($db, 'SELECT 1 AS x FROM dual')->fetchRow(), 'X'),
    ]);
    $sum = col(q($db, 'SELECT :a + :b AS sum FROM dual', ['a' => 3, 'b' => 4])->fetchRow(), 'SUM');
    table(['bind :a + :b' => $sum]);

    $st = $db->prepare('SELECT LEVEL AS i FROM dual CONNECT BY LEVEL <= 6');
    if (!$st->executeStreaming(2)) {
        throw new RuntimeException($st->getErrorMessage() ?? 'executeStreaming');
    }
    $batches = [];
    while (($chunk = $st->fetchRows(2)) !== []) {
        $batches[] = implode(',', array_map(fn ($r) => (int) $first($r), $chunk));
    }
    table(['executeStreaming(2), пачки fetchRows(2)' => implode(' | ', $batches)]);

    $db->beginTransaction();
    $db->savepoint('sp1');
    $caught = null;
    try {
        $db->transaction(function () {
            throw new RuntimeException('исключение внутри transaction()');
        });
    } catch (RuntimeException $e) {
        $caught = get_class($e) . ': ' . $e->getMessage();
    }
    table([
        'transaction() пробросил исключение' => $caught,
        'уровень после guard' => $db->getTransactionLevel(),
        'SELECT 1 после исключения' => col(q($db, 'SELECT 1 AS x FROM dual')->fetchRow(), 'X'),
    ]);
    $db->rollBack();
    table(['после rollBack(): inTransaction' => $db->inTransaction()]);

    $missing = $db->prepare('SELECT * FROM rsdb_web_no_such_table');
    $missing->execute();
    table([
        'ORA-00942' => $missing->getErrorInfo(),
        'соединение' => $db->getErrorInfo(),
    ], 'Ошибка', 'getErrorInfo()');

    // LOB: CLOB locator with FOR UPDATE inside a transaction that is rolled back
    q($db, "BEGIN EXECUTE IMMEDIATE 'CREATE TABLE rsdb_web_lob (id NUMBER PRIMARY KEY, doc CLOB)'; "
        . 'EXCEPTION WHEN OTHERS THEN IF SQLCODE != -955 THEN RAISE; END IF; END;');
    $db->beginTransaction();
    $id = random_int(1, 999999);
    q($db, 'INSERT INTO rsdb_web_lob (id, doc) VALUES (:id, EMPTY_CLOB())', ['id' => $id]);
    $lob = q($db, 'SELECT doc FROM rsdb_web_lob WHERE id = :id FOR UPDATE', ['id' => $id])->fetchLobStream('doc');
    $text = str_repeat('Съешь ещё этих мягких французских булок ', 3000); // ~180 KB, UTF-8
    $written = $lob->write($text);
    $lob->seek(0);
    table([
        'write' => $written . ' байт',
        'getSize' => $lob->getSize(),
        'readAll' => strlen($lob->readAll() ?? '') . ' байт',
        'eof' => $lob->eof(),
        'isBinary' => $lob->isBinary(),
    ]);
    $lob->close();
    $db->rollBack();
}); ?>

<section><h2>Соединения после тестов</h2>
<?php $list = RsDataBaseConnect::getConnections();
echo '<p>Слотов: ', count($list), ' (lease освобождается в RSHUTDOWN, соединение остаётся в пуле процесса)</p>';
if ($list) {
    rows($list);
} ?>
</section>
</body>
</html>
