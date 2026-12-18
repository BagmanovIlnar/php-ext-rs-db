<?php
declare(strict_types=1);

/**
 * Test page served by every php-fpm container of `docker compose --profile web`
 * (routes: docker/web/nginx/default.conf): /php8_2/ ... /php8_6_zts/. It shows the
 * environment, the extension's INI / pool / parse-cache state and runs the same
 * PostgreSQL and Oracle checks on every PHP version and thread-safety mode,
 * and the catalogue of query examples (examples.php): every card is a runnable
 * query with binds, executed by `POST ?run=1` (JSON in, JSON out).
 * Nothing is left behind on the servers: every example runs inside a
 * transaction that is rolled back at the end.
 */

const VARIANTS = [
    'php8_1' => '8.1', 'php8_1_zts' => '8.1 ZTS',
    'php8_2' => '8.2', 'php8_2_zts' => '8.2 ZTS',
    'php8_3' => '8.3', 'php8_3_zts' => '8.3 ZTS',
    'php8_4' => '8.4', 'php8_4_zts' => '8.4 ZTS',
    'php8_5' => '8.5', 'php8_5_zts' => '8.5 ZTS',
    'php8_6' => '8.6', 'php8_6_zts' => '8.6 ZTS',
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

/** Demo tables for the examples (committed: autocommit is off by design). */
function demo_pg(RsDataBaseConnect $db): void
{
    $db->prepare('CREATE TABLE IF NOT EXISTS rsdb_web_demo (id int PRIMARY KEY, name text NOT NULL, price numeric(10,2), active boolean NOT NULL DEFAULT true, tags text[], created timestamptz DEFAULT now())')->execute();
    $db->prepare("INSERT INTO rsdb_web_demo (id, name, price, active, tags) SELECT i, 'name ' || i, i * 1.5, i % 2 = 1, ARRAY['t' || i, 'common'] FROM generate_series(1, 5) AS i ON CONFLICT (id) DO NOTHING")->execute();
    $db->commit();
}

function demo_oracle(RsDataBaseConnect $db): void
{
    q($db, "BEGIN EXECUTE IMMEDIATE 'CREATE TABLE rsdb_web_demo (id NUMBER PRIMARY KEY, name VARCHAR2(100) NOT NULL, price NUMBER(10,2), active NUMBER(1) DEFAULT 1, created DATE DEFAULT SYSDATE)'; EXCEPTION WHEN OTHERS THEN IF SQLCODE != -955 THEN RAISE; END IF; END;");
    q($db, "INSERT INTO rsdb_web_demo (id, name, price, active) SELECT i, 'name ' || i, i * 1.5, MOD(i, 2) FROM (SELECT LEVEL AS i FROM dual CONNECT BY LEVEL <= 5) WHERE NOT EXISTS (SELECT 1 FROM rsdb_web_demo d WHERE d.id = i)");
    q($db, "BEGIN EXECUTE IMMEDIATE 'CREATE OR REPLACE TYPE RSDB_NUM_TAB_T AS TABLE OF NUMBER'; END;");
    $db->commit();
}

// ---- examples runner: POST ?run=1 -----------------------------------------------------
const BIND_TYPES = ['auto', 'integer', 'float', 'string', 'boolean', 'null', 'clob', 'blob', 'array', 'collection', 'cursor'];

/**
 * Text from the card → PHP value. `auto`: a JSON scalar (1, 1.5, true, null, "text") becomes
 * that value, everything else (including JSON arrays/objects) stays the string as typed;
 * `array` / `collection` take a JSON array or a comma list.
 */
function bind_value(array $b): mixed
{
    $raw = (string) ($b['v'] ?? '');
    $json = json_decode($raw, true);
    $isJson = json_last_error() === JSON_ERROR_NONE;
    return match ($b['type'] ?? 'auto') {
        'integer' => (int) $raw,
        'float' => (float) $raw,
        'boolean' => is_bool($json) ? $json : in_array(strtolower($raw), ['true', '1', 'yes', 'on'], true),
        'null', 'cursor' => null,
        'array', 'collection' => is_array($json) ? $json : array_map('trim', explode(',', $raw)),
        'auto' => $isJson && !is_array($json) ? $json : $raw,
        default => $raw, // string, clob, blob (the text as bytes)
    };
}

/** Run one example: a fixed `fn`, or the SQL + binds from the card. Never throws. */
function run_example(array $ex, array $in, string $pgDsn, string $oraDsn): array
{
    $dsn = ($in['driver'] ?? 'pg') === 'pg' ? $pgDsn : $oraDsn;
    if (trim((string) ($in['opts'] ?? '')) !== '') {
        $dsn .= (str_contains($dsn, '?') ? '&' : '?') . trim($in['opts']);
    }
    $before = RsDataBaseConnect::getPoolStats();
    $db = RsDataBaseConnect::getInstance($dsn, true);
    $t0 = hrtime(true);
    $r = ['ok' => false, 'ms' => 0, 'affected' => null, 'rows' => null, 'batches' => null, 'binds' => null, 'cursor' => null, 'error' => null, 'reconnected' => false];
    try {
        if (isset($ex['fn'])) {
            $r['ok'] = true;
            $r['rows'] = $ex['fn']($db, $dsn);
        } else {
            $inTx = (bool) ($in['tx'] ?? true);
            if ($inTx) {
                $db->beginTransaction();
            }
            $sql = (string) ($in['sql'] ?? '');
            $st = $db->prepare($sql);
            // By reference only where OUT values are possible (blocks, RETURNING … INTO,
            // cursors): a by-reference bind counts as OUT and streaming rejects it.
            $out = $st->isPLSQL() || (bool) preg_match('/\sINTO\s*:/i', $sql);
            $vars = [];
            foreach ((array) ($in['binds'] ?? []) as $name => $b) {
                $b = (array) $b;
                $type = ($b['type'] ?? 'auto') === 'auto' ? null : (string) $b['type'];
                $vars[(string) $name] = bind_value($b);
                if ($out || $type === 'cursor') {
                    $st->bind((string) $name, $vars[(string) $name], -1, $type, $b['tdo'] ?? null);
                } else {
                    $st->bindValue((string) $name, $vars[(string) $name], -1, $type, $b['tdo'] ?? null);
                }
            }
            $batch = max(0, (int) ($in['stream'] ?? 0));
            $ok = $batch > 0 ? $st->executeStreaming($batch) : $st->execute();
            if ($ok) {
                $r['ok'] = true;
                $r['affected'] = $st->getAffectedRows();
                $rows = [];
                if ($batch > 0) {
                    $r['batches'] = [];
                    while (($chunk = $st->fetchRows($batch)) !== []) {
                        $r['batches'][] = count($chunk);
                        array_push($rows, ...array_slice($chunk, 0, 200 - count($rows)));
                    }
                } elseif ($st->getColumnCount() > 0) {
                    $rows = $st->fetchRows(200);
                }
                $r['rows'] = $rows;
                foreach ($vars as $n => $v) {
                    if ($v instanceof RsDataBaseCursor) {
                        $r['cursor'][$n] = $v->fetchAllRows();
                        $vars[$n] = sprintf('RsDataBaseCursor: %d строк', count($r['cursor'][$n]));
                    }
                }
                $r['binds'] = $vars ?: null;
            } else {
                $r['error'] = ['class' => 'execute() === false', 'message' => $st->getErrorMessage(), 'info' => $st->getErrorInfo()];
            }
        }
    } catch (Throwable $e) {
        $info = $db->getErrorInfo();
        $r['error'] = ['class' => get_class($e), 'message' => $e->getMessage(), 'info' => $info];
        if (($info['connection_lost'] ?? false) || $e instanceof RsDataBaseConnectionException) {
            // The documented recovery after a lost connection: rollBack() discards the dead lease.
            try {
                $db->rollBack();
                $r['reconnected'] = true;
            } catch (Throwable) {
            }
        }
    }
    // Whatever happened, leave no transaction open (the next card starts clean).
    if ($db->inTransaction()) {
        try {
            $db->rollBack();
        } catch (Throwable) {
        }
    }
    $r['ms'] = round((hrtime(true) - $t0) / 1e6, 2);
    $after = RsDataBaseConnect::getPoolStats();
    foreach (['queries', 'reconnects', 'removed_broken'] as $k) {
        if ($after[$k] !== $before[$k]) {
            $r['stats'][$k] = $after[$k] - $before[$k];
        }
    }
    return $r;
}

// ---- page ------------------------------------------------------------------------
header('Content-Type: text/html; charset=utf-8');
$loaded = extension_loaded('rs_database_connect');
$examples = $loaded ? (require __DIR__ . '/examples.php') : [];
if (($_GET['run'] ?? '') === '1') {
    header('Content-Type: application/json; charset=utf-8');
    $in = json_decode((string) file_get_contents('php://input'), true) ?: [];
    $ex = isset($in['fixed']) ? ($examples[$in['fixed']] ?? []) : [];
    ob_start(); // warnings must not end up in the JSON
    $out = $loaded ? run_example($ex, $in, $pgDsn, $oraDsn)
        : ['error' => ['class' => 'Error', 'message' => 'extension rs_database_connect is not loaded']];
    ob_end_clean();
    echo json_encode($out, JSON_UNESCAPED_UNICODE | JSON_UNESCAPED_SLASHES | JSON_PARTIAL_OUTPUT_ON_ERROR);
    exit;
}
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
/* tabs: radio + label + panel are siblings; the panel is shown by `input:checked ~ #panel` */
.tabs>input{position:absolute;opacity:0;pointer-events:none}
.tabs>label{display:inline-block;margin:14px 4px -1px 0;padding:7px 16px;border:1px solid #2e3440;border-bottom:none;border-radius:6px 6px 0 0;background:#161c24;color:#88c0d0;cursor:pointer;user-select:none}
.tabs>input:checked+label{background:#1b222b;color:#eceff4;font-weight:600}
.tabs>input:focus-visible+label{outline:2px solid #88c0d0;outline-offset:-2px}
.tabs>.panel{display:none;background:#1b222b;border:1px solid #2e3440;border-radius:6px;padding:4px 16px 12px;min-height:200px}
.tabs>#tab-pg:checked~#panel-pg,.tabs>#tab-ora:checked~#panel-ora,.tabs>#tab-check-pg:checked~#panel-check-pg,
.tabs>#tab-check-ora:checked~#panel-check-ora,.tabs>#tab-state:checked~#panel-state{display:block}
section{margin:14px 0}
table{border-collapse:collapse;margin:6px 0}
td,th{border:1px solid #2e3440;padding:3px 10px;text-align:left;vertical-align:top;font-family:ui-monospace,Menlo,monospace;font-size:13px}
th{color:#88c0d0;font-weight:600}
code{color:#a3be8c}.err{color:#bf616a}.ok{color:#a3be8c}
h3{font-size:14px;margin:18px 0 8px;color:#eceff4}
.cards{display:grid;grid-template-columns:repeat(auto-fill,minmax(620px,1fr));gap:12px}
details.ex{background:#161c24;border:1px solid #2e3440;border-radius:6px;padding:0}
details.ex>summary{cursor:pointer;padding:9px 14px;font-weight:600}
details.ex .body{padding:0 14px 12px}
.note{color:#9aa3b2;margin:6px 0;font-size:13px}
.chip{display:inline-block;font-size:11px;font-weight:600;letter-spacing:.03em;text-transform:uppercase;border:1px solid #4c566a;border-radius:3px;padding:0 6px;margin-right:8px;vertical-align:1px;color:#88c0d0}
.ex label{display:block;color:#9aa3b2;font-size:12px;margin:8px 0 2px}
.ex textarea,.ex input,.ex select{width:100%;box-sizing:border-box;background:#0f1419;color:#d8dee9;border:1px solid #3b4252;border-radius:4px;padding:5px 7px;font:13px ui-monospace,Menlo,monospace}
.ex textarea{resize:vertical}
.bind{display:grid;grid-template-columns:1.1fr 2.4fr .9fr 1fr 28px;gap:6px;margin-top:6px;align-items:center}
.bind.head{margin-top:10px;color:#7b88a1;font-size:11px;text-transform:uppercase;letter-spacing:.04em}
.bind[hidden]{display:none}
.bind input[name=btdo][hidden]{visibility:hidden}
.ex button{background:#2e3440;color:#eceff4;border:1px solid #4c566a;border-radius:4px;padding:5px 12px;font:600 13px system-ui,sans-serif;cursor:pointer}
.ex button.run{background:#2a5f3f;border-color:#3f8f5f;margin-top:10px}
.ex button:disabled{opacity:.5;cursor:wait}
.ex button.add,.ex button.del{background:transparent;font-weight:400;padding:2px 8px}
.opts{display:flex;flex-wrap:wrap;gap:14px;align-items:center}
.opts label{display:flex;align-items:center;gap:4px;margin:0;white-space:nowrap}
.opts input[type=number]{width:64px}.opts input[name=opts]{width:170px}
.out{margin-top:10px}
.out .hd{color:#a3be8c;margin-bottom:6px}
.out .hd.warn{color:#ebcb8b}
.ex pre.code{background:#0f1419;border:1px solid #2e3440;border-radius:4px;padding:8px 10px;margin:8px 0;overflow:auto;font:12.5px ui-monospace,Menlo,monospace;color:#d8dee9;line-height:1.4}
.out table{margin:4px 0 8px}
details.php>summary{cursor:pointer;color:#88c0d0;font-size:13px;margin-top:12px;user-select:none}
details.php>summary::before{content:'▸'}
details.php[open]>summary::before{content:'▾'}
details.php pre.code{white-space:pre-wrap;overflow-wrap:anywhere}
</style>
<script>
// Examples runner: POST ?run=1 with the card's SQL and binds, render the JSON answer.
const esc = s => String(s).replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
const cell = v => v === null || v === undefined ? '<i style="color:#7b88a1">NULL</i>'
    : typeof v === 'object' ? esc(Array.isArray(v) ? JSON.stringify(v) : JSON.stringify(v)) + (Array.isArray(v) && v.length ? ` (${v.length})` : '')
    : typeof v === 'boolean' ? (v ? 'true' : 'false') : esc(typeof v === 'string' && v.length > 120 ? v.slice(0, 120) + '…' : v);
const cellPlain = v => v === null || v === undefined ? 'NULL' : typeof v === 'object' ? JSON.stringify(v) : typeof v === 'boolean' ? (v ? 'true' : 'false') : String(v);
function table(rows, head) {
    if (!rows.length) return '<p style="color:#7b88a1;margin:4px 0">(нет строк)</p>';
    const cols = head || [...new Set(rows.flatMap(r => Object.keys(r)))];
    return '<table><tr>' + cols.map(c => '<th>' + esc(c) + '</th>').join('') + '</tr>' + rows.map(r => '<tr>' + cols.map(c => '<td>' + cell(r[c]) + '</td>').join('') + '</tr>').join('') + '</table>';
}
function render(r) {
    let h = '';
    if (r.error) {
        h += `<p class="err"><b>${esc(r.error.class)}</b>: ${esc(r.error.message)}</p>`;
        if (r.error.info) {
            h += '<table><tr><th>kind</th><th>code</th><th>retryable</th><th>connection_lost</th><th>transaction_aborted</th></tr><tr>'
                + ['kind', 'code', 'retryable', 'connection_lost', 'transaction_aborted'].map(k => '<td>' + cellPlain(r.error.info[k]) + '</td>').join('') + '</tr></table>';
        }
    }
    const parts = [r.ms + ' мс'];
    if (r.affected !== null) parts.push('affected ' + r.affected);
    if (r.rows) parts.push(Array.isArray(r.rows) && r.rows.some(x => typeof x === 'object') ? r.rows.length + ' строк' : '');
    if (r.batches) parts.push('пачки ' + r.batches.join(' + '));
    if (r.reconnected) parts.push('соединение потеряно → rollBack() взял новый lease');
    for (const [k, v] of Object.entries(r.stats || {})) parts.push(k + ' +' + v);
    h += `<p class="hd${r.error ? ' warn' : ''}">${r.error ? '✗ ' : '✓ '}${esc(parts.filter(Boolean).join(' · '))}</p>`;
    if (r.rows) h += table(Array.isArray(r.rows) ? r.rows : Object.entries(r.rows).map(([k, v]) => ({[' ']: k, value: v})));
    for (const [name, rows] of Object.entries(r.cursor || {})) h += `<p class="note">cursor :${esc(name)}</p>` + table(rows);
    if (r.binds) h += '<p class="note">Бинды после execute (OUT):</p>' + table(Object.entries(r.binds).map(([k, v]) => ({bind: k, value: v})));
    return h;
}
function card2body(card) {
    const v = n => card.querySelector(`[name=${n}]`).value;
    const body = {driver: card.dataset.driver, sql: v('sql'), opts: v('opts'), stream: +v('stream'), tx: card.querySelector('[name=tx]').checked, binds: {}};
    card.querySelectorAll('.bind:not(.head):not(.tpl)').forEach(r => {
        const [n, val, type, tdo] = r.querySelectorAll('input,select');
        if (n.value.trim()) body.binds[n.value.trim()] = {v: val.value, type: type.value, tdo: tdo.value};
    });
    return body;
}
// The PHP for a card: the same calls the runner makes (run_example() in index.php).
const phpStr = s => "'" + s.replace(/\\/g, '\\\\').replace(/'/g, "\\'") + "'";
const phpArr = a => '[' + a.map(v => Array.isArray(v) ? phpArr(v) : typeof v === 'string' ? phpStr(v) : String(v)).join(', ') + ']';
const phpVal = (type, raw) => {            // mirrors bind_value() in index.php
    let j; try { j = JSON.parse(raw); } catch { j = undefined; }
    switch (type) {
        case 'integer': return String(Math.trunc(+raw) || 0);
        case 'float': return String(+raw).includes('.') ? String(+raw) : (+raw).toFixed(1);
        case 'boolean': return typeof j === 'boolean' ? String(j) : /^(true|1|yes|on)$/i.test(raw.trim()) ? 'true' : 'false';
        case 'null': case 'cursor': return 'null';
        case 'array': case 'collection': return Array.isArray(j) ? phpArr(j) : phpArr(raw.split(',').map(s => s.trim()));
        case 'auto': return j === null ? 'null' : j !== undefined && typeof j !== 'object' ? (typeof j === 'string' ? phpStr(j) : String(j)) : phpStr(raw);
        default: return phpStr(raw);      // string, clob, blob
    }
};
function phpSnippet(card) {
    const b = card2body(card);
    const opts = b.opts.trim();
    const dsn = card.dataset.dsn + (opts ? (card.dataset.dsn.includes('?') ? '&' : '?') + opts : '');
    const first = b.sql.replace(/^(?:\s|--[^\n]*\n|\/\*[\s\S]*?\*\/)+/, '');
    const plsql = /^(DECLARE|BEGIN)\b/i.test(first), into = /\sINTO\s*:/i.test(b.sql), returning = /\bRETURNING\b/i.test(b.sql);
    const out = plsql || into;             // by reference where OUT values are possible
    const outNames = new Set([...b.sql.matchAll(/:(\w+)\s*:=/g)].map(m => m[1]));
    for (const m of b.sql.matchAll(/\bINTO\s+(:\w+\s*,?\s*)+/gi)) for (const n of m[1].matchAll(/:(\w+)/g)) outNames.add(n[1]);   // RETURNING … INTO :a, :b
    const writes = /^(INSERT|UPDATE|DELETE|MERGE)\b/i.test(first), select = /^(SELECT|WITH)\b/i.test(first);
    const L = [dsn.length > 40 ? `$db = RsDataBaseConnect::getInstance(\n    ${phpStr(dsn)}, true);` : `$db = RsDataBaseConnect::getInstance(${phpStr(dsn)}, true);`];
    if (b.tx) L.push('$db->beginTransaction();');
    L.push(b.sql.includes('\n') || b.sql.length > 64 ? `$st = $db->prepare(<<<'SQL'\n${b.sql.replace(/\s+$/, '')}\nSQL);` : `$st = $db->prepare(${phpStr(b.sql)});`);
    // [code, comment] pairs; the comments of the block are aligned to one column
    const B = [];
    for (const [name, x] of Object.entries(b.binds)) {
        const type = x.type === 'auto' ? '' : x.type;
        if (type === 'cursor') B.push([`$${name} = null;`, ''], [`$st->bind('${name}', $${name}, -1, 'cursor');`, 'OUT: объект RsDataBaseCursor']);
        else if (out) B.push([`$${name} = ${phpVal(x.type, x.v)};`, ''], [`$st->bind('${name}', $${name}${type ? `, -1, '${type}'` : ''});`, outNames.has(name) ? 'OUT: значение после execute()' : 'по ссылке (есть OUT)']);
        else B.push([`$st->bindValue('${name}', ${phpVal(x.type, x.v)}${type ? `, -1, '${type}'` : ''}${type === 'collection' && x.tdo.trim() ? `, ${phpStr(x.tdo.trim())}` : ''});`, '']);
    }
    // a comment after the code, aligned; a long line gets the comment above it
    const w = Math.max(0, ...B.filter(([c, cm]) => cm && c.length <= 50).map(([c]) => c.length));
    L.push(...B.flatMap(([c, cm]) => !cm ? [c] : c.length > 50 ? ['// ' + cm, c] : [c.padEnd(w + 4) + '// ' + cm]));
    const binds = Object.entries(b.binds);
    const ex = b.stream > 0 ? `executeStreaming(${b.stream})` : 'execute()';
    L.push(`if (!$st->${ex}) {                  // false + классификация, не исключение`,
        `    $info = $st->getErrorInfo();  // kind, code, retryable, connection_lost…`,
        `    throw new RuntimeException($st->getErrorMessage() ?? '${ex}');`,
        `}`);
    if (b.stream > 0) L.push(`while (($chunk = $st->fetchRows(${b.stream})) !== []) {    // пачки, не вся выборка`, '    // …', '}');
    else if (writes && !returning) L.push(`$affected = $st->getAffectedRows();`);
    else if (select) L.push('foreach ($st->fetchAllRows() as $row) {', '    // …', '}');
    const outVars = binds.filter(([name, x]) => x.type !== 'cursor' && outNames.has(name)).map(([name]) => '$' + name);
    if (out && outVars.length) L.push(`// OUT-значения после execute(): ${outVars.join(', ')}`);
    for (const [name, x] of binds) if (x.type === 'cursor') L.push('// строки REF CURSOR', `foreach ($${name}->fetchAllRows() as $row) {`, '    // …', '}');
    if (b.tx) L.push(`$db->rollBack();`);
    else if (writes) L.push('// autocommit выключен: запись не подтверждена');
    return L.join('\n');
}
const refreshPhp = card => { const pre = card.querySelector('details.php pre'); if (pre) pre.textContent = phpSnippet(card); };
document.addEventListener('input', e => { const c = e.target.closest('.ex'); if (c) refreshPhp(c); });
document.addEventListener('click', e => {
    const btn = e.target.closest('.ex button');
    if (!btn) return;
    const card = btn.closest('.ex');
    if (btn.classList.contains('del')) { btn.closest('.bind').remove(); refreshPhp(card); return; }
    if (btn.classList.contains('add')) {
        const row = card.querySelector('.bind.tpl').cloneNode(true);
        row.hidden = false;
        card.querySelector('button.add').before(row);
        row.querySelector('input').focus();
        refreshPhp(card);
        return;
    }
    if (!btn.classList.contains('run')) return;
    const body = btn.dataset.fixed ? {driver: card.dataset.driver, fixed: btn.dataset.fixed} : card2body(card);
    const out = card.querySelector('.out');
    out.hidden = false; out.textContent = '…'; btn.disabled = true;
    fetch(location.pathname + '?run=1', {method: 'POST', headers: {'Content-Type': 'application/json'}, body: JSON.stringify(body)})
        .then(r => r.json()).then(r => { out.innerHTML = render(r); })
        .catch(e => { out.innerHTML = `<p class="err">${esc(String(e))}</p>`; })
        .finally(() => { btn.disabled = false; });
});
document.addEventListener('change', e => {
    const card = e.target.closest('.ex');
    if (e.target.matches('.ex select[name=btype]')) e.target.closest('.bind').querySelector('[name=btdo]').hidden = e.target.value !== 'collection';
    if (card) refreshPhp(card);
    if (e.target.matches('.tabs>input')) history.replaceState(null, '', '#' + e.target.id);
});
addEventListener('DOMContentLoaded', () => {
    if (location.hash) { const t = document.getElementById(location.hash.slice(1)); if (t && t.matches('.tabs>input')) t.checked = true; }
    document.querySelectorAll('details.ex').forEach(refreshPhp);
});
</script>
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

<?php ob_start(); // rendered before the tests run, shown in the «Состояние» tab (the last panel) ?>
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
<?php $stateBefore = ob_get_clean(); ?>

<?php $custom = ['sql' => '', 'binds' => [], 'title' => 'Свой запрос с биндами'];
$catalogue = array_merge($examples, ['pg-custom' => ['driver' => 'pg'] + $custom, 'ora-custom' => ['driver' => 'oci8'] + $custom]);
$tabs = ['tab-pg' => 'Примеры · PostgreSQL', 'tab-ora' => 'Примеры · Oracle', 'tab-check-pg' => 'Проверка PostgreSQL', 'tab-check-ora' => 'Проверка Oracle', 'tab-state' => 'Состояние (INI, пул)']; ?>
<div class="tabs">
<?php $i = 0; foreach ($tabs as $tab => $label): ?>
<input type="radio" name="tab" id="<?= h($tab) ?>"<?= $i++ === 0 ? ' checked' : '' ?>><label for="<?= h($tab) ?>"><?= h($label) ?></label>
<?php endforeach; ?>
<?php $note = '<p class="note">Каждая карточка — запрос с биндами: SQL и значения можно править, кнопка «Выполнить» отправляет его в контейнер этой версии PHP (<code>POST ?run=1</code>) и показывает результат, классифицированную ошибку (<code>getErrorInfo()</code>) и OUT-значения биндов. Значение — JSON-скаляр (<code>1</code>, <code>1.5</code>, <code>true</code>, <code>null</code>, <code>"текст"</code>); всё остальное, включая JSON-текст, — строка как есть; тип <code>array</code> / <code>collection</code> принимает <code>[1,2,3]</code> или список через запятую. Запросы с записью выполняются в транзакции и откатываются. Демо-таблица <code>rsdb_web_demo</code> (5 строк) создаётся при загрузке страницы.</p>'; ?>
<?php foreach (['pg' => 'PostgreSQL', 'oci8' => 'Oracle'] as $drv => $label): ?>
<div class="panel" id="panel-<?= $drv === 'pg' ? 'pg' : 'ora' ?>">
<?= $note ?>
<div class="cards">
<?php foreach ($catalogue as $id => $ex): if ($ex['driver'] !== $drv) {
    continue;
} ?>
<details class="ex" id="ex-<?= h($id) ?>" data-driver="<?= h($drv) ?>" data-dsn="<?= h($drv === 'pg' ? $pgDsn : $oraDsn) ?>">
<summary><span class="chip"><?= h($label) ?></span><?= h($ex['title']) ?></summary>
<div class="body">
<?php if (!empty($ex['note'])): ?><p class="note"><?= h($ex['note']) ?></p><?php endif; ?>
<?php if (isset($ex['fn'])): ?>
<pre class="code"><?= h(trim($ex['code'])) ?></pre>
<button class="run" data-fixed="<?= h($id) ?>">▶ Выполнить</button>
<?php else: ?>
<label>SQL<textarea name="sql" rows="<?= max(3, substr_count($ex['sql'], "\n") + 2) ?>" spellcheck="false"><?= h($ex['sql']) ?></textarea></label>
<div class="bind head"><span>бинд</span><span>значение (JSON)</span><span>тип</span><span>tdo</span><span></span></div>
<div class="bind tpl" hidden>
<input name="bname" placeholder=":name" spellcheck="false"><input name="bval" spellcheck="false">
<select name="btype"><?php foreach (BIND_TYPES as $t): ?><option value="<?= h($t) ?>"><?= h($t) ?></option><?php endforeach; ?></select>
<input name="btdo" placeholder="tdo" spellcheck="false" hidden><button class="del" title="убрать бинд">×</button>
</div>
<?php foreach ($ex['binds'] ?? [] as $name => $b): $b = is_array($b) ? $b : ['v' => (string) $b]; ?>
<div class="bind">
<input name="bname" value="<?= h($name) ?>" placeholder=":name" spellcheck="false">
<input name="bval" value="<?= h($b['v'] ?? '') ?>" spellcheck="false">
<select name="btype"><?php foreach (BIND_TYPES as $t): ?><option value="<?= h($t) ?>"<?= ($b['type'] ?? 'auto') === $t ? ' selected' : '' ?>><?= h($t) ?></option><?php endforeach; ?></select>
<input name="btdo" value="<?= h($b['tdo'] ?? '') ?>" placeholder="tdo" spellcheck="false"<?= ($b['type'] ?? '') === 'collection' ? '' : ' hidden' ?>>
<button class="del" title="убрать бинд">×</button>
</div>
<?php endforeach; ?>
<button class="add">+ бинд</button>
<div class="opts">
<label><input name="tx" type="checkbox"<?= ($ex['tx'] ?? true) ? ' checked' : '' ?>> в транзакции с откатом</label>
<label>executeStreaming(<input name="stream" type="number" min="0" value="<?= (int) ($ex['stream'] ?? 0) ?>">) — 0 = execute()</label>
<label>DSN-опции <input name="opts" value="<?= h($ex['opts'] ?? '') ?>" placeholder="access_mode=ro" spellcheck="false"></label>
<button class="run">▶ Выполнить</button>
</div>
<details class="php" open><summary>PHP-код — то же самое на PHP</summary><pre class="code"></pre></details>
<?php endif; ?>
<div class="out" hidden></div>
</div>
</details>
<?php endforeach; ?>
</div>
</div>
<?php endforeach; ?>

<div class="panel" id="panel-check-pg">
<?php check('PostgreSQL · ' . $masked($pgDsn), function () use ($pgDsn, $first) {
    $db = RsDataBaseConnect::getInstance($pgDsn, true);
    demo_pg($db);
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
</div>

<div class="panel" id="panel-check-ora">
<?php check('Oracle · ' . $masked($oraDsn), function () use ($oraDsn, $first) {
    $db = RsDataBaseConnect::getInstance($oraDsn, true);
    demo_oracle($db);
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
</div>

<div class="panel" id="panel-state">
<?= $stateBefore ?>
<section><h2>Соединения после тестов</h2>
<?php $list = RsDataBaseConnect::getConnections();
echo '<p>Слотов: ', count($list), ' (lease освобождается в RSHUTDOWN, соединение остаётся в пуле процесса)</p>';
if ($list) {
    rows($list);
} ?>
</section>
</div>
</div>
</body>
</html>
