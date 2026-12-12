<?php
declare(strict_types=1);

/**
 * Query examples of the test page (index.php, «Примеры запросов»). A card is
 * fully editable: the SQL and the bind inputs are sent to the runner
 * (index.php?run=1) as typed. A bind value is a JSON scalar (1, 1.5, true,
 * null, "text") or, for everything else, the string as typed; the types
 * `array` / `collection` take a JSON array or a comma list.
 * Cards with `fn` run their own PHP code (the card shows it) and return
 * rows for the result table.
 *
 * Every example runs in a transaction that is rolled back at the end unless
 * `tx` is false, so the demo tables (`demo_pg()` / `demo_oracle()` in
 * index.php) stay the same however often the buttons are pressed.
 */

$guard = static function (RsDataBaseConnect $db): array {
    $count = static fn () => (int) col(q($db, 'SELECT count(*) AS n FROM rsdb_web_demo WHERE id >= 777')->fetchRow(), 'n');
    $insert = static fn (int $id) => q($db, 'INSERT INTO rsdb_web_demo (id, name) VALUES (:id, :name)', ['id' => $id, 'name' => "name $id"])->getAffectedRows();
    $db->beginTransaction();
    $db->savepoint('sp1');
    $insert(777);
    $afterSp1 = $count();
    $db->savepoint('sp2');
    $insert(778);
    $afterSp2 = $count();
    $db->rollBackTo('sp2');
    $afterRollbackTo = $count();
    $caught = null;
    try {
        $db->transaction(static function () {
            throw new RuntimeException('исключение внутри transaction()');
        });
    } catch (RuntimeException $e) {
        $caught = get_class($e) . ': ' . $e->getMessage();
    }
    $level = $db->getTransactionLevel();
    $db->rollBack();
    return [
        'savepoint("sp1") + INSERT 777 → строк' => $afterSp1,
        'savepoint("sp2") + INSERT 778 → строк' => $afterSp2,
        'rollBackTo("sp2") → строк (778 отменён)' => $afterRollbackTo,
        'transaction() с исключением' => $caught,
        'уровень после guard (внешняя транзакция цела)' => $level,
        'после rollBack(): строк' => $count(),
    ];
};

$instances = static function (RsDataBaseConnect $db, string $dsn): array {
    $b = RsDataBaseConnect::getInstance($dsn, true);
    $c = RsDataBaseConnect::getNewInstance($dsn, true);
    $r = [
        '$a = getInstance($dsn)' => 'объект #' . spl_object_id($db),
        '$b = getInstance($dsn)' => 'объект #' . spl_object_id($b) . ($b === $db ? ' — тот же объект' : ' — ДРУГОЙ объект'),
        '$c = getNewInstance($dsn)' => 'объект #' . spl_object_id($c) . ' — отдельный lease и транзакция',
        'getAddress()' => $c->getAddress(),
        'isPersistent()' => $c->isPersistent(),
        'ping()' => $c->ping(),
        'getConnectionCount()' => RsDataBaseConnect::getConnectionCount(),
    ];
    $c->close();
    $r['после $c->close(): getConnectionCount()'] = RsDataBaseConnect::getConnectionCount();
    return $r;
};

return [
    // ---- PostgreSQL --------------------------------------------------------------------
    'pg-binds' => [
        'driver' => 'pg', 'title' => 'Скалярные бинды: int, float, string, bool, null',
        'note' => 'Тип параметров PostgreSQL не выводит из арифметики — нужен CAST. `price` приходит строкой: numeric без потери точности.',
        'sql' => 'SELECT CAST(:a AS int) + CAST(:b AS int) AS sum, :f AS price, :t AS name, :active AS active, :nothing AS nothing',
        'binds' => ['a' => '3', 'b' => '4', 'f' => '1.5', 't' => '"Acme"', 'active' => 'true', 'nothing' => 'null'],
    ],
    'pg-select' => [
        'driver' => 'pg', 'title' => 'SELECT с биндами в WHERE и LIMIT, массив text[] в результате',
        'sql' => 'SELECT id, name, price, active, tags, created FROM rsdb_web_demo WHERE id >= :from_id AND active = :active ORDER BY id LIMIT :lim',
        'binds' => ['from_id' => '1', 'active' => 'true', 'lim' => '10'],
    ],
    'pg-insert-returning' => [
        'driver' => 'pg', 'title' => 'INSERT … RETURNING id INTO :new_id (OUT-бинд), массив → text[]',
        'note' => '`new_id` — выходной параметр (тип integer), значение появится в таблице «Бинды после execute». Откатывается.',
        'sql' => 'INSERT INTO rsdb_web_demo (id, name, price, active, tags) VALUES (:id, :name, :price, :active, :tags) RETURNING id INTO :new_id',
        'binds' => ['id' => '100', 'name' => '"new"', 'price' => '9.99', 'active' => 'false', 'tags' => ['v' => '["a","b"]', 'type' => 'array'], 'new_id' => ['v' => '0', 'type' => 'integer']],
    ],
    'pg-update-returning' => [
        'driver' => 'pg', 'title' => 'UPDATE … RETURNING строки',
        'sql' => 'UPDATE rsdb_web_demo SET price = price * :mul WHERE id <= :max_id RETURNING id, name, price',
        'binds' => ['mul' => '1.1', 'max_id' => '2'],
    ],
    'pg-delete' => [
        'driver' => 'pg', 'title' => 'DELETE: getAffectedRows()',
        'sql' => 'DELETE FROM rsdb_web_demo WHERE id = :id',
        'binds' => ['id' => '100'],
    ],
    'pg-array' => [
        'driver' => 'pg', 'title' => 'Массивы: id = ANY(:ids), name LIKE ANY(:patterns)',
        'note' => 'PHP-массив → postgres массив любого базового типа.',
        'sql' => 'SELECT id, name FROM rsdb_web_demo WHERE id = ANY(:ids) AND name LIKE ANY(:patterns) ORDER BY id',
        'binds' => ['ids' => ['v' => '[1,2,3]', 'type' => 'array'], 'patterns' => ['v' => '["%a%", "%1%"]', 'type' => 'array']],
    ],
    'pg-collection' => [
        'driver' => 'pg', 'title' => 'COLLECTION (легаси-код Oracle): на PostgreSQL это просто массив, TDO игнорируется',
        'note' => '`D_CL_ID` — объектный тип Oracle; в PostgreSQL TDO нет. `COLLECTION` работает как `ARRAY`, тип элементов задаёт SQL (`::bigint[]` или колонка). Новый код на PostgreSQL: `ARRAY` без TDO.',
        'sql' => 'SELECT :ids::bigint[] AS ids, cardinality(:ids::bigint[]) AS n',
        'binds' => ['ids' => ['v' => '[10,20,30]', 'type' => 'collection', 'tdo' => 'D_CL_ID']],
    ],
    'pg-block' => [
        'driver' => 'pg', 'title' => 'PL/pgSQL блок с IN и OUT параметрами',
        'note' => 'Блок оборачивается в DO; OUT-значения возвращаются через set_config().',
        'sql' => "BEGIN\n    :result_message := upper(:source_message);\n    :result_length := length(:result_message);\nEND;",
        'binds' => ['source_message' => ['v' => 'документ', 'type' => 'string'], 'result_message' => ['v' => '', 'type' => 'string'], 'result_length' => ['v' => '0', 'type' => 'integer']],
    ],
    'pg-block-array' => [
        'driver' => 'pg', 'title' => 'PL/pgSQL блок с массивами: int → bigint[], строки → text[]',
        'note' => 'Тип массива в блоке берётся из значений PHP, а не из содержимого строк: все элементы int → `bigint[]` (приведение не нужно), иначе `text[]`. Для остальных типов пишите в блоке `:ids::date[]`.',
        'sql' => "BEGIN\n    :n := (SELECT count(*) FROM rsdb_web_demo WHERE id = ANY(:ids) AND name = ANY(:names));\n    :s := array_to_string(:names, ' + ');\nEND;",
        'binds' => ['ids' => ['v' => '[1,2,3]', 'type' => 'array'], 'names' => ['v' => '["name 1", "name 2"]', 'type' => 'array'], 'n' => ['v' => '0', 'type' => 'integer'], 's' => ['v' => '', 'type' => 'string']],
    ],
    'pg-jsonb' => [
        'driver' => 'pg', 'title' => 'jsonb: параметр → ::jsonb',
        'sql' => 'SELECT (:doc::jsonb ->> \'name\') AS name, jsonb_array_length(:doc::jsonb -> \'tags\') AS tags, (:doc::jsonb -> \'price\')::numeric * 2 AS double_price',
        'binds' => ['doc' => '{"name":"Acme","tags":["a","b"],"price":9.99}'],
    ],
    'pg-bytea' => [
        'driver' => 'pg', 'title' => 'bytea: сырые байты',
        'sql' => 'SELECT length(:b::bytea) AS len, encode(:b::bytea, \'hex\') AS hex, md5(:b::bytea) AS md5',
        'binds' => ['b' => '\\xDEADBEEF'],
    ],
    'pg-stream' => [
        'driver' => 'pg', 'title' => 'executeStreaming(3): строки пачками',
        'note' => 'Результат читается с сервера пачками по мере fetchRows(); вся выборка никогда не лежит в памяти целиком.',
        'sql' => 'SELECT i, \'строка \' || i AS name FROM generate_series(1, :n) AS i',
        'binds' => ['n' => '10'], 'stream' => 3,
    ],
    'pg-error-dup' => [
        'driver' => 'pg', 'title' => 'Ошибка-ограничение: дубликат ключа → 23505',
        'note' => 'execute() возвращает false; kind=constraint, retryable=false. Транзакция остаётся рабочей (statement_rollback=on).',
        'sql' => 'INSERT INTO rsdb_web_demo (id, name) VALUES (:id, :name)',
        'binds' => ['id' => '1', 'name' => '"x"'],
    ],
    'pg-error-syntax' => [
        'driver' => 'pg', 'title' => 'Ошибка синтаксиса/объекта: 42P01',
        'sql' => 'SELECT * FROM rsdb_web_no_such_table WHERE id = :id',
        'binds' => ['id' => '1'],
    ],
    'pg-readonly' => [
        'driver' => 'pg', 'title' => 'access_mode=ro: запись в read-only соединение → 25006',
        'note' => 'DSN-опция access_mode=ro задаёт режим каждой транзакции соединения (маршрутизация primary/replica).',
        'sql' => 'UPDATE rsdb_web_demo SET price = 1 WHERE id = :id', 'opts' => 'access_mode=ro',
        'binds' => ['id' => '1'],
    ],
    'pg-kill' => [
        'driver' => 'pg', 'title' => 'Соединение убито на сервере → классификация и восстановление',
        'note' => 'pg_terminate_backend() обрывает собственную сессию: 57P01, connection_lost=true. Следующий пример reconnect-ится прозрачно.',
        'sql' => 'SELECT pg_terminate_backend(pg_backend_pid()) AS killed', 'tx' => false,
    ],
    'pg-lob' => [
        'driver' => 'pg', 'title' => 'LOB потоками: write / seek / read большим объектом',
        'code' => <<<'PHP'
            $db->beginTransaction();
            $st = $db->prepare('SELECT lo_create(0) AS loid');
            $st->execute();
            $loid = (int) $st->fetchRow()['LOID'];
            $lob = $db->prepare('SELECT CAST(:loid AS oid) AS doc')->bindValue('loid', $loid)->fetchLobStream('doc');
            $lob->write(str_repeat('Lorem ipsum ', 30000));   // ~360 KB, кусками по 64 KB
            $lob->seek(100); $lob->read(16); $lob->getSize(); $lob->eof();
            $lob->close();
            $db->rollBack();                                   // объект удалён вместе с транзакцией
            PHP,
        'fn' => static function (RsDataBaseConnect $db): array {
            $db->beginTransaction();
            $loid = (int) col(q($db, 'SELECT lo_create(0) AS loid')->fetchRow(), 'loid');
            $lob = q($db, 'SELECT CAST(:loid AS oid) AS doc', ['loid' => $loid])->fetchLobStream('doc');
            $text = str_repeat('Lorem ipsum ', 30000);
            $written = $lob->write($text);
            $lob->seek(100);
            $r = [
                'write(): байт' => $written,
                'getSize()' => $lob->getSize(),
                'seek(100) + read(16)' => $lob->read(16),
                'eof()' => $lob->eof(),
                'isBinary()' => $lob->isBinary(),
            ];
            $lob->close();
            $db->rollBack();
            $r['после rollBack(): lo_exists'] = (int) col(q($db, 'SELECT count(*) AS n FROM pg_largeobject WHERE loid = :loid', ['loid' => $loid])->fetchRow(), 'n');
            return $r;
        },
    ],
    'pg-guard' => [
        'driver' => 'pg', 'title' => 'Транзакции: savepoint / rollBackTo / transaction()-guard',
        'code' => <<<'PHP'
            $db->beginTransaction();
            $db->savepoint('sp1');  /* INSERT 777 */
            $db->savepoint('sp2');  /* INSERT 778 */
            $db->rollBackTo('sp2');                       // 778 исчез, 777 на месте
            try {
                $db->transaction(function () { throw new RuntimeException('…'); });
            } catch (RuntimeException $e) { /* проброшено, уровень не изменился */ }
            $db->rollBack();
            PHP,
        'fn' => $guard,
    ],
    'pg-instances' => [
        'driver' => 'pg', 'title' => 'getInstance() / getNewInstance(): lease и пул',
        'code' => <<<'PHP'
            $a = RsDataBaseConnect::getInstance($dsn, true);     // один объект на DSN в рамках запроса
            $b = RsDataBaseConnect::getInstance($dsn, true);     // === $a
            $c = RsDataBaseConnect::getNewInstance($dsn, true);  // отдельный слот пула
            $c->ping(); $c->getAddress();                        // пароль скрыт
            $c->close();                                         // слот свободен
            PHP,
        'fn' => $instances,
    ],

    // ---- Oracle ------------------------------------------------------------------------
    'ora-binds' => [
        'driver' => 'oci8', 'title' => 'Скалярные бинды: NUMBER, FLOAT, VARCHAR2, DATE',
        'note' => 'Имена биндов не должны совпадать с зарезервированными словами Oracle (FROM, LEVEL, …) — иначе ORA-01745.',
        'sql' => 'SELECT :a + :b AS sum, :f AS price, :t AS name, TO_DATE(:d, \'YYYY-MM-DD HH24:MI:SS\') AS created FROM dual',
        'binds' => ['a' => '3', 'b' => '4', 'f' => '1.5', 't' => '"Acme"', 'd' => '"2024-01-15 10:30:00"'],
    ],
    'ora-select' => [
        'driver' => 'oci8', 'title' => 'SELECT с биндами и rownum <= :lim',
        'sql' => 'SELECT * FROM (SELECT id, name, price, active, created FROM rsdb_web_demo WHERE id >= :from_id AND active = :is_active ORDER BY id) WHERE rownum <= :lim',
        'binds' => ['from_id' => '1', 'is_active' => '1', 'lim' => '10'],
    ],
    'ora-insert-returning' => [
        'driver' => 'oci8', 'title' => 'INSERT … RETURNING … INTO :out_id, :out_name',
        'note' => 'OUT-бинды по ссылке; значения появятся в таблице «Бинды после execute». Откатывается.',
        'sql' => 'INSERT INTO rsdb_web_demo (id, name, price, active, created) VALUES (:id, :name, :price, :active, SYSDATE) RETURNING id, name INTO :out_id, :out_name',
        'binds' => ['id' => '100', 'name' => '"new"', 'price' => '"9.99"', 'active' => '0', 'out_id' => ['v' => '0', 'type' => 'integer'], 'out_name' => ['v' => '', 'type' => 'string']],
    ],
    'ora-merge' => [
        'driver' => 'oci8', 'title' => 'MERGE (upsert)',
        'sql' => 'MERGE INTO rsdb_web_demo t USING (SELECT :id AS id, :name AS name FROM dual) s ON (t.id = s.id)
WHEN MATCHED THEN UPDATE SET t.name = s.name
WHEN NOT MATCHED THEN INSERT (id, name) VALUES (s.id, s.name)',
        'binds' => ['id' => '100', 'name' => '"merged"'],
    ],
    'ora-update' => [
        'driver' => 'oci8', 'title' => 'UPDATE: getAffectedRows()',
        'sql' => 'UPDATE rsdb_web_demo SET price = price * :mul WHERE id <= :max_id',
        'binds' => ['mul' => '1.1', 'max_id' => '2'],
    ],
    'ora-delete' => [
        'driver' => 'oci8', 'title' => 'DELETE: getAffectedRows()',
        'sql' => 'DELETE FROM rsdb_web_demo WHERE id = :id',
        'binds' => ['id' => '100'],
    ],
    'ora-collection' => [
        'driver' => 'oci8', 'title' => 'COLLECTION: вложенная таблица TABLE(:ids)',
        'note' => 'tdo = имя типа Oracle (RSDB_NUM_TAB_T AS TABLE OF NUMBER), связывается нативно.',
        'sql' => 'SELECT count(*) AS n, sum(column_value) AS s FROM TABLE(:ids)',
        'binds' => ['ids' => ['v' => '[1,2,3,4]', 'type' => 'collection', 'tdo' => 'RSDB_NUM_TAB_T']],
    ],
    'ora-refcursor' => [
        'driver' => 'oci8', 'title' => 'REF CURSOR OUT: OPEN :rc FOR SELECT …',
        'note' => 'Переменная бинда становится объектом RsDataBaseCursor; его строки показаны в результате.',
        'sql' => 'BEGIN OPEN :rc FOR SELECT id, name, price FROM rsdb_web_demo WHERE id <= :max_id ORDER BY id; END;',
        'binds' => ['rc' => ['v' => 'null', 'type' => 'cursor'], 'max_id' => '3'],
    ],
    'ora-plsql' => [
        'driver' => 'oci8', 'title' => 'PL/SQL блок с IN и OUT параметрами',
        'sql' => 'BEGIN :result_message := upper(:source_message); :result_length := length(:result_message); END;',
        'binds' => ['source_message' => ['v' => 'документ', 'type' => 'string'], 'result_message' => ['v' => '', 'type' => 'string'], 'result_length' => ['v' => '0', 'type' => 'integer']],
    ],
    'ora-clob' => [
        'driver' => 'oci8', 'title' => 'CLOB-бинд: длинный текст параметром',
        'sql' => 'SELECT length(:c) AS chars, substr(:c, 1, 11) AS head, dbms_lob.getlength(:c) AS bytes FROM dual',
        'binds' => ['c' => ['v' => str_repeat('Съешь ещё этих мягких французских булок, да выпей чаю. ', 40), 'type' => 'clob']],
    ],
    'ora-blob' => [
        'driver' => 'oci8', 'title' => 'BLOB-бинд: сырые байты',
        'sql' => 'SELECT dbms_lob.getlength(:b) AS len, rawtohex(dbms_lob.substr(:b, 5, 1)) AS head FROM dual',
        'binds' => ['b' => ['v' => 'hello', 'type' => 'blob']],
    ],
    'ora-stream' => [
        'driver' => 'oci8', 'title' => 'executeStreaming(3): строки пачками',
        'sql' => 'SELECT LEVEL AS i, \'строка \' || LEVEL AS name FROM dual CONNECT BY LEVEL <= :n',
        'binds' => ['n' => '10'], 'stream' => 3,
    ],
    'ora-error-dup' => [
        'driver' => 'oci8', 'title' => 'Ошибка-ограничение: ORA-00001 (дубликат ключа)',
        'note' => 'execute() возвращает false; kind=constraint. Ошибка оператора не ломает транзакцию.',
        'sql' => 'INSERT INTO rsdb_web_demo (id, name) VALUES (:id, :name)',
        'binds' => ['id' => '1', 'name' => '"x"'],
    ],
    'ora-error-syntax' => [
        'driver' => 'oci8', 'title' => 'Ошибка объекта: ORA-00942',
        'sql' => 'SELECT * FROM rsdb_web_no_such_table WHERE id = :id',
        'binds' => ['id' => '1'],
    ],
    'ora-readonly' => [
        'driver' => 'oci8', 'title' => 'access_mode=ro: DML в READ ONLY транзакции → ORA-01456',
        'sql' => 'UPDATE rsdb_web_demo SET price = 1 WHERE id = :id', 'opts' => 'access_mode=ro',
        'binds' => ['id' => '1'],
    ],
    'ora-lob' => [
        'driver' => 'oci8', 'title' => 'CLOB потоками: write / seek / read (SELECT … FOR UPDATE)',
        'code' => <<<'PHP'
            $db->beginTransaction();
            $st = $db->prepare('INSERT INTO rsdb_web_lob (id, doc) VALUES (:id, EMPTY_CLOB())');
            $st->bindValue('id', $id);
            $st->execute();
            $lob = $db->prepare('SELECT doc FROM rsdb_web_lob WHERE id = :id FOR UPDATE')->bindValue('id', $id)->fetchLobStream('doc');
            $lob->write($text);        // кусками, UTF-8
            $lob->seek(0); $lob->readAll(); $lob->getSize(); $lob->isWritable();
            $lob->close();
            $db->rollBack();
            PHP,
        'fn' => static function (RsDataBaseConnect $db): array {
            q($db, "BEGIN EXECUTE IMMEDIATE 'CREATE TABLE rsdb_web_lob (id NUMBER PRIMARY KEY, doc CLOB)'; EXCEPTION WHEN OTHERS THEN IF SQLCODE != -955 THEN RAISE; END IF; END;");
            $db->commit();
            $id = random_int(1, 999999);
            $db->beginTransaction();
            q($db, 'INSERT INTO rsdb_web_lob (id, doc) VALUES (:id, EMPTY_CLOB())', ['id' => $id]);
            $lob = q($db, 'SELECT doc FROM rsdb_web_lob WHERE id = :id FOR UPDATE', ['id' => $id])->fetchLobStream('doc');
            $text = str_repeat('Съешь ещё этих мягких французских булок, да выпей чаю. ', 3000);
            $written = $lob->write($text);
            $lob->seek(0);
            $r = [
                'write(): байт (символов в CLOB)' => $written,
                'getSize(): символов' => $lob->getSize(),
                'seek(0) + readAll(): байт' => strlen($lob->readAll() ?? ''),
                'eof()' => $lob->eof(),
                'isBinary()' => $lob->isBinary(),
                'isWritable()' => $lob->isWritable(),
            ];
            $lob->close();
            $db->rollBack();
            $r['после rollBack(): строк с этим id'] = (int) col(q($db, 'SELECT count(*) AS n FROM rsdb_web_lob WHERE id = :id', ['id' => $id])->fetchRow(), 'n');
            return $r;
        },
    ],
    'ora-guard' => ['driver' => 'oci8', 'title' => 'Транзакции: savepoint / rollBackTo / transaction()-guard', 'code' => <<<'PHP'
        $db->beginTransaction();
        $db->savepoint('sp1');  /* INSERT 777 */
        $db->savepoint('sp2');  /* INSERT 778 */
        $db->rollBackTo('sp2');                       // 778 исчез, 777 на месте
        try {
            $db->transaction(function () { throw new RuntimeException('…'); });
        } catch (RuntimeException $e) { /* проброшено, уровень не изменился */ }
        $db->rollBack();
        PHP, 'fn' => $guard],
    'ora-instances' => ['driver' => 'oci8', 'title' => 'getInstance() / getNewInstance(): lease и пул', 'code' => <<<'PHP'
        $a = RsDataBaseConnect::getInstance($dsn, true);     // один объект на DSN в рамках запроса
        $b = RsDataBaseConnect::getInstance($dsn, true);     // === $a
        $c = RsDataBaseConnect::getNewInstance($dsn, true);  // отдельный слот пула
        $c->ping(); $c->getAddress();                        // пароль скрыт
        $c->close();                                         // слот свободен
        PHP, 'fn' => $instances],
];
