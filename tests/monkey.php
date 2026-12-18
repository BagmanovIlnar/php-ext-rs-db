<?php
// Random call sequences over the public API (a "monkey" test): any outcome is
// acceptable — a value, false, an RsDataBase* exception, a TypeError — except a
// crash or a Rust panic ("Internal error (panic)…"). Every seed is reproducible.
//
//   php -d extension=rs_database_connect.so tests/monkey.php [seed] [ops] [pg|oci8]
//
// The DSN comes from RSDB_DSN (PostgreSQL) or RSDB_ORA_DSN (Oracle).
declare(strict_types=1);

$seed = (int) ($argv[1] ?? 1);
$ops = (int) ($argv[2] ?? 3000);
$driver = $argv[3] ?? 'pg';
$dsn = ($driver === 'oci8' ? getenv('RSDB_ORA_DSN') : getenv('RSDB_DSN')) ?: 'pg://rsdb:rsdb@postgres:5432/rsdb_test';
mt_srand($seed);

function op_log(string $line): void
{
    global $trace;
    $trace[] = $line;
    // MONKEY_TRACE=1: every operation as it happens (a hang shows its last step)
    if (getenv('MONKEY_TRACE')) {
        file_put_contents(getenv('MONKEY_TRACE'), sprintf("%.3f %s\n", microtime(true), $line), FILE_APPEND);
    }
}
$trace = [];
$trace[] = 'start';

function panic(Throwable $e): bool
{
    return str_contains($e->getMessage(), 'Internal error (panic)');
}

// a typed target for by-reference binds
class MonkeyTyped
{
    public int $v = 1;
    public ?string $s = null;
}

// the Oracle listener may briefly refuse a burst of dedicated connections (ORA-12516)
function connect_retry(string $dsn): RsDataBaseConnect
{
    for ($i = 0; ; $i++) {
        try {
            return RsDataBaseConnect::getNewInstance($dsn, true);
        } catch (RsDataBaseException $e) {
            if ($i >= 4 || $e instanceof RsDataBasePoolExhaustedException) {
                throw $e;
            }
            sleep(2);
        }
    }
}
$db = connect_retry($dsn);
$isOra = $db->getDriver() === 'oci8';
$idle = connect_retry($dsn); // a second lease: stream / LOB interactions between sessions

// the fixture: idempotent
if ($isOra) {
    $db->prepare("BEGIN EXECUTE IMMEDIATE 'CREATE TABLE rsdb_monkey (id NUMBER PRIMARY KEY, doc CLOB, data BLOB)'; EXCEPTION WHEN OTHERS THEN IF SQLCODE != -955 THEN RAISE; END IF; END;")->execute();
} else {
    $db->prepare('CREATE TABLE IF NOT EXISTS rsdb_monkey (id int PRIMARY KEY, doc text, data bytea)')->execute();
}
$db->prepare('DELETE FROM rsdb_monkey')->execute();
for ($i = 1; $i <= 3; $i++) {
    $db->prepare($isOra ? 'INSERT INTO rsdb_monkey (id, doc) VALUES (:id, :doc)' : 'INSERT INTO rsdb_monkey (id, doc) VALUES (:id, :doc)')
        ->bindValue('id', $i, -1, 'integer')->bindValue('doc', "row $i")->execute();
}
if (!$db->inTransaction() || $db->getTransactionLevel() === 0) {
    // Oracle: DML opens an implicit transaction; end it so the fixture is committed
    $db->commit();
}
$db->rollBack();

$sqls = [
    'SELECT id, doc FROM rsdb_monkey WHERE id >= :id ORDER BY id',
    'SELECT id, doc FROM rsdb_monkey ORDER BY id',
    'SELECT id, doc FROM rsdb_monkey WHERE id = :id FOR UPDATE',
    'INSERT INTO rsdb_monkey (id, doc) VALUES (:id, :doc)',
    'UPDATE rsdb_monkey SET doc = :doc WHERE id = :id',
    'DELETE FROM rsdb_monkey WHERE id = :id AND id > 1000',
    'SELECT * FROM rsdb_monkey_missing_table',
    'SELECT 1 FROM',
    'SELECT count(*) AS n FROM rsdb_monkey',
    "SELECT 'x' AS s, NULL AS nu, 1.5 AS f, true AS b" . ($isOra ? ' FROM dual' : ''),
    'SELECT * FROM rsdb_monkey WHERE id = :missing',
    $isOra ? 'BEGIN :o := 7; END;' : "DO \$\$ BEGIN RAISE EXCEPTION 'boom'; END \$\$",
    $isOra ? 'DECLARE x NUMBER; BEGIN SELECT count(*) INTO x FROM rsdb_monkey; :o := x; END;' : 'SELECT 1',
    $isOra ? 'SELECT doc FROM rsdb_monkey WHERE id = :id FOR UPDATE' : 'SELECT doc FROM rsdb_monkey WHERE id = :id',
    $isOra ? 'SELECT data FROM rsdb_monkey WHERE id = :id FOR UPDATE' : 'SELECT data FROM rsdb_monkey WHERE id = :id',
    'SELECT id FROM rsdb_monkey WHERE id >= :id ORDER BY id',
    'CREATE TABLE rsdb_monkey_ddl (x int)',
    $isOra ? 'BEGIN COMMIT; END;' : 'PREPARE TRANSACTION \'x\'',
    'SELECT id FROM rsdb_monkey ORDER BY id LIMIT 2',
];
$lobSqlIdx = [];
foreach ($sqls as $i => $sql) {
    if (str_contains($sql, 'SELECT doc FROM') || str_contains($sql, 'SELECT data FROM')) {
        $lobSqlIdx[] = $i;
    }
}

$conns = [$db, $idle];
$stmts = [];
$lobs = [];
$vars = [null, 1, 'text', [1, 2], 2.5, true, 'bad utf8', 3];
$typed = new MonkeyTyped();
$trace = [];
$panics = 0;

function pick(array $a)
{
    return $a[array_rand($a)];
}

function var_ref(int $k)
{
    global $vars;
    return $vars[$k];
}

for ($n = 0; $n < $ops; $n++) {
    op_log("op $n");
    $what = mt_rand(0, 11);
    try {
        switch ($what) {
            case 0:
            case 1:
                $sql = pick($sqls);
                op_log("prepare: $sql");
                $stmts[] = pick($conns)->prepare($sql);
                break;
            case 2:
                if (!$stmts) {
                    break;
                }
                $k = array_rand($stmts);
                $st = $stmts[$k];
                $r = mt_rand(0, 9);
                if ($r < 3) {
                    $vk = array_rand($vars);
                    op_log("bind id -> var $vk");
                    $st->bind('id', $vars[$vk], mt_rand(-1, 4000), pick([null, 'integer', 'string', 'blob']));
                } elseif ($r < 5) {
                    $vk = array_rand($vars);
                    op_log("bind doc -> var $vk");
                    $st->bind('doc', $vars[$vk], -1, pick([null, 'string', 'clob']));
                } elseif ($r < 7) {
                    op_log('bind o -> typed var');
                    $st->bind('o', mt_rand(0, 1) ? $typed->v : $typed->s, -1, pick([null, 'integer', 'string']));
                } elseif ($r < 8) {
                    $vk = array_rand($vars);
                    op_log("bindValue doc var $vk");
                    $st->bindValue('doc', $vars[$vk], -1, pick([null, 'string', 'blob']));
                } else {
                    op_log('createBind chain');
                    $b = $st->createBind();
                    $vk = array_rand($vars);
                    $b->setName(pick(['id', 'doc', 'o', ':id', 'missing']))->setValue($vars[$vk])->setSize(mt_rand(-1, 4000))->setType(pick([null, 'integer', 'string']));
                    if (mt_rand(0, 3) === 0) {
                        $st->removeBind($b);
                    }
                }
                break;
            case 3:
                if (!$stmts) {
                    break;
                }
                $k = array_rand($stmts);
                $st = $stmts[$k];
                $r = mt_rand(0, 4);
                op_log("stmt $k execute($r)");
                if ($r === 0) {
                    $st->execute(true);
                } elseif ($r === 1) {
                    $st->executeStreaming(mt_rand(1, 2));
                } elseif ($r === 2) {
                    $st->execute();
                    $st->fetchRows(2);
                } elseif ($r === 3) {
                    $st->execute();
                    $st->fetchAllRows();
                } else {
                    $st->execute();
                    $st->fetchRow();
                }
                break;
            case 4:
                if (!$stmts) {
                    break;
                }
                $k = array_rand($stmts);
                op_log("stmt $k lob");
                $st = $stmts[$k];
                $lobs[] = $st->fetchLobStream(mt_rand(0, 1) ? 'doc' : null);
                $lobs[] = $st->fetchLobStream();
                break;
            case 5:
                if (!$lobs) {
                    break;
                }
                $k = array_rand($lobs);
                $l = $lobs[$k];
                $r = mt_rand(0, 9);
                op_log("lob $k op $r");
                switch ($r) {
                    case 0: $l->read(mt_rand(0, 10)); break;
                    case 1: $l->readAll(); break;
                    case 2: $l->write('x' . mt_rand(0, 99)); break;
                    case 3: $l->seek(mt_rand(-2, 20)); break;
                    case 4: $l->eof(); break;
                    case 5: $l->getSize(); break;
                    case 6: $l->isWritable(); $l->isBinary(); break;
                    case 7: $l->close(); break;
                    case 8: $l->read(1); $l->read(2); $l->close(); $l->read(1); break;
                    default: unset($lobs[$k]); $GLOBALS['trace'][] = "lob $k dropped"; break;
                }
                $lobs = array_values($lobs);
                break;
            case 6:
                $c = pick($conns);
                $r = mt_rand(0, 11);
                op_log("conn op $r");
                switch ($r) {
                    case 0: $c->beginTransaction(); break;
                    case 1: $c->commit(); break;
                    case 2: $c->rollBack(); break;
                    case 3: $c->savepoint('S' . mt_rand(0, 2)); break;
                    case 4: $c->rollBackTo('S' . mt_rand(0, 3)); break;
                    case 5: $c->releaseSavepoint('S' . mt_rand(0, 3)); break;
                    case 6: $c->getTransactionLevel(); $c->inTransaction(); break;
                    case 7: $c->ping(); $c->isConnection(); $c->getAddress(); $c->getErrorInfo(); break;
                    case 8:
                        $c->transaction(function () use ($c, $isOra) {
                            $c->prepare('SELECT 1' . ($isOra ? ' FROM dual' : ''))->execute();
                            if (mt_rand(0, 1)) {
                                throw new RuntimeException('inside');
                            }
                            return 1;
                        });
                        break;
                    case 9: $c->close(); break;
                    case 10: RsDataBaseConnect::getPoolStats(); RsDataBaseConnect::getParseCacheStats(); RsDataBaseConnect::getConnections(); break;
                    default: $c->prepare('SELECT 1' . ($isOra ? ' FROM dual' : ''))->execute(); break;
                }
                break;
            case 7:
                // variables change between bind and execute; typed targets get wrong types
                $vars[array_rand($vars)] = pick([null, 5, 'changed', [3], 1.25, false, str_repeat('y', mt_rand(0, 7000))]);
                if (mt_rand(0, 2) === 0) {
                    $typed->v = mt_rand(-5, 5);
                }
                if (mt_rand(0, 2) === 0) {
                    $typed->s = mt_rand(0, 1) ? 'str' : null;
                }
                op_log('vars changed');
                break;
            case 8:
                // drop objects in random order (statements before their binds, connections before statements)
                if ($stmts && mt_rand(0, 1)) {
                    $k = array_rand($stmts);
                    op_log("stmt $k dropped");
                    unset($stmts[$k]);
                    $stmts = array_values($stmts);
                }
                if (mt_rand(0, 5) === 0) {
                    op_log('gc_collect_cycles');
                    gc_collect_cycles();
                }
                break;
            case 9:
                if ($stmts) {
                    $k = array_rand($stmts);
                    op_log("stmt $k free");
                    $stmts[$k]->free();
                    if (mt_rand(0, 1)) {
                        $stmts[$k]->fetchRow();
                    }
                    unset($stmts[$k]);
                    $stmts = array_values($stmts);
                }
                break;
            case 10:
                // a second connection object for the same DSN, and a new lease, dropped at once
                if (mt_rand(0, 2)) {
                    // the pool holds two leases already (max_connections_per_process = 2):
                    // a third one is refused, which is fine
                    try {
                        $conns[] = RsDataBaseConnect::getInstance($dsn, true);
                    } catch (RsDataBasePoolExhaustedException $e) {
                    }
                } else {
                    // a short-lived non-persistent connection (not pooled, not counted;
                    // kept rare: the Oracle listener blocks a burst of dedicated connections)
                    $x = RsDataBaseConnect::getNewInstance($dsn, false);
                    $x->prepare('SELECT 1' . ($isOra ? ' FROM dual' : ''))->execute();
                    $x->close();
                }
                $conns = array_values(array_unique($conns, SORT_REGULAR));
                op_log('conns now ' . count($conns));
                break;
            default:
                if ($stmts) {
                    $k = array_rand($stmts);
                    $st = $stmts[$k];
                    op_log("stmt $k meta");
                    $st->getSql();
                    $st->isPLSQL();
                    $st->getBinds();
                    $st->getColumnCount();
                    $st->getAffectedRows();
                    $st->getErrorCode();
                    $st->getErrorMessage();
                    $st->getErrorInfo();
                    $st->getConnection();
                    $st->enableLog();
                    $st->getLog();
                    $st->disableLog();
                }
        }
    } catch (Throwable $e) {
        if (panic($e)) {
            $panics++;
            echo "PANIC at seed $seed:\n", implode("\n", array_slice($trace, -25)), "\n", get_class($e), ': ', $e->getMessage(), "\n";
            exit(1);
        }
    }
}

// everything dropped in a random order at the end: connections before statements, LOBs before statements
shuffle($stmts);
shuffle($lobs);
$shuffled = array_merge($stmts, $lobs, $conns);
shuffle($shuffled);
$shuffled = null;
$stmts = $lobs = $conns = null;
gc_collect_cycles();
RsDataBaseConnect::getPoolStats();
echo "monkey OK (seed $seed, $ops ops)\n";
