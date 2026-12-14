# Bind-параметры: IN, OUT, массивы, коллекции, LOB, курсоры

## Три способа связать параметр

```php
$q = $db->prepare('SELECT id, name FROM organisation WHERE active = :active AND id > :from_id');

$q->bindValue('active', true, -1, RsDataBasePrepare::BOOLEAN);   // 1) IN: копия значения
$q->bind('from_id', $minId);                                     // 2) по ссылке — нужно для OUT (и допустимо для IN)
$q->createBind()->setName('limit')->setValue(10)->setType(RsDataBasePrepare::INTEGER);   // 3) fluent

$ids = [10, 20, 30];
$q->bindValue('ids', $ids, -1, RsDataBasePrepare::ARRAY);        // PostgreSQL: любой массив базового типа

$q->execute();
var_dump($q->getBinds());          // связанные параметры в порядке создания
$q->removeBind('limit');           // по имени ('limit' / ':limit') или по объекту RsDataBaseBind
```

Имена биндов — ASCII-идентификаторы (`[A-Za-z0-9_$]`, как в SQL): `#`, кириллица и прочее отклоняются сразу с «invalid bind name».

Сигнатуры: `bindValue(string $variable_name, mixed $value, int $size = -1, ?string $type = null, ?string $tdo = null)`,
`bind(string $variable_name, mixed &$value, int $size = -1, ?string $type = null, ?string $tdo = null)`.

- Имена `id` и `:id` эквивалентны. Один параметр можно использовать в SQL несколько раз.
- `$type = null` — автоопределение по значению PHP: `null` → NULL, `bool` → BOOLEAN, `int` → INTEGER,
  `float` → FLOAT, `string` → STRING, одномерный `array` → ARRAY / COLLECTION (вложенные массивы — ошибка `bind`
  до преобразования элементов, в том числе самоссылающийся массив `$a[] = &$a`).
- Типы: `INTEGER`, `FLOAT`, `STRING`, `BOOLEAN`, `NULL`, `CLOB`, `BLOB`, `ARRAY`, `COLLECTION`, `CURSOR`.
  Явный `INTEGER` для строки принимает только целое число (`"42"`, `" 42 "`); `"abc"` — ошибка `bind`, а не молчаливый 0
  (как было бы при приведении PHP).
  Имена общие для обеих СУБД, но смысл разный: `COLLECTION` и `CURSOR` — понятия Oracle (TDO, REF CURSOR);
  на PostgreSQL `COLLECTION` — то же, что `ARRAY` (TDO там нет и игнорируется), `CURSOR` — `refcursor`;
  `CLOB`/`BLOB` на PostgreSQL — просто `text`/`bytea`.
- После `execute()` переменные, связанные через `bind()`, обновлены OUT-значениями. После `execute()`
  набор биндов менять нельзя — готовьте новый `prepare()`.
- На Oracle **имена биндов не должны совпадать с зарезервированными словами** (`from`, `level`, `comment`,
  `size`…) — иначе `ORA-01745` (`kind = bind`). Используйте `from_id`, `is_active`, `row_count`.

## Скаляры

```php
// PostgreSQL сам не выводит тип параметра из арифметики — нужен CAST
$q = $db->prepare('SELECT CAST(:a AS int) + CAST(:b AS int) AS sum, :f AS price, :t AS name, :active AS active, :nothing AS nothing');
$q->bindValue('a', 3);        $q->bindValue('b', 4);
$q->bindValue('f', 1.5);      // numeric придёт строкой: без потери точности
$q->bindValue('t', 'Acme');   $q->bindValue('active', true);
$q->bindValue('nothing', null, -1, RsDataBasePrepare::NULL);
$q->execute();
$row = $q->fetchRow();        // ['SUM' => 7, 'PRICE' => '1.5', 'NAME' => 'Acme', 'ACTIVE' => true, 'NOTHING' => null]
```

```php
// Oracle: NUMBER → int, FLOAT, VARCHAR2, DATE как строка в формате NLS
$q = $db->prepare("SELECT :a + :b AS sum, :f AS price, :t AS name, TO_DATE(:d, 'YYYY-MM-DD HH24:MI:SS') AS created FROM dual");
$q->bindValue('a', 3); $q->bindValue('b', 4); $q->bindValue('f', 1.5); $q->bindValue('t', 'Acme');
$q->bindValue('d', '2024-01-15 10:30:00');
$q->execute();
// BOOLEAN на Oracle связывается как NUMBER 0/1 — используйте :flag = 1, а не :flag = true
```

## SELECT с биндами в WHERE и LIMIT

```php
// PostgreSQL
$q = $db->prepare('SELECT id, name, price, active, tags, created FROM rsdb_web_demo
                   WHERE id >= :from_id AND active = :active ORDER BY id LIMIT :lim');
$q->bindValue('from_id', 1); $q->bindValue('active', true); $q->bindValue('lim', 10);
$q->execute();
foreach ($q->fetchAllRows() as $row) {
    echo $row['ID'], ' ', $row['NAME'], ' ', $row['PRICE'], ' tags=', count($row['TAGS']), PHP_EOL;
}

// Oracle: LIMIT нет — rownum во внешнем запросе
$q = $db->prepare('SELECT * FROM (SELECT id, name, price, active, created FROM rsdb_web_demo
                   WHERE id >= :from_id AND active = :is_active ORDER BY id) WHERE rownum <= :lim');
$q->bindValue('from_id', 1); $q->bindValue('is_active', 1); $q->bindValue('lim', 10);
```

## DML и RETURNING

```php
$db->beginTransaction();

// PostgreSQL: INSERT … RETURNING id INTO :new_id — OUT по ссылке
$newId = 0;
$q = $db->prepare('INSERT INTO rsdb_web_demo (id, name, price, active, tags) VALUES (:id, :name, :price, :active, :tags)
                   RETURNING id INTO :new_id');
$q->bindValue('id', 100); $q->bindValue('name', 'new'); $q->bindValue('price', 9.99); $q->bindValue('active', false);
$q->bindValue('tags', ['a', 'b'], -1, RsDataBasePrepare::ARRAY);           // массив → text[]
$q->bind('new_id', $newId, -1, RsDataBasePrepare::INTEGER);
$q->execute();
var_dump($newId);                                                          // 100

// Oracle: INSERT … RETURNING id, name INTO :out_id, :out_name
$outId = 0; $outName = '';
$q = $db->prepare('INSERT INTO rsdb_web_demo (id, name, price, active, created)
                   VALUES (:id, :name, :price, :active, SYSDATE) RETURNING id, name INTO :out_id, :out_name');
$q->bindValue('id', 100); $q->bindValue('name', 'new'); $q->bindValue('price', '9.99'); $q->bindValue('active', 0);
$q->bind('out_id', $outId, -1, RsDataBasePrepare::INTEGER);
$q->bind('out_name', $outName, 200, RsDataBasePrepare::STRING);            // 200 = размер буфера OUT
$q->execute();
var_dump($outId, $outName);                                                // 100, 'new'

// UPDATE / DELETE: число затронутых строк — getAffectedRows() (обе СУБД)
$u = $db->prepare('UPDATE rsdb_web_demo SET price = price * :mul WHERE id <= :max_id');
$u->bindValue('mul', 1.1)->bindValue('max_id', 2)->execute();      // bind*() возвращают $this
echo $u->getAffectedRows(), " строк обновлено\n";

$d = $db->prepare('DELETE FROM rsdb_web_demo WHERE id = :id');
$d->bindValue('id', 100)->execute();
echo $d->getAffectedRows(), " строк удалено\n";
$db->rollBack();
```

```php
// PostgreSQL: UPDATE … RETURNING возвращает строки
$q = $db->prepare('UPDATE rsdb_web_demo SET price = price * :mul WHERE id <= :max_id RETURNING id, name, price');
$q->bindValue('mul', 1.1)->bindValue('max_id', 2);
$q->execute();
foreach ($q->fetchAllRows() as $row) { echo $row['ID'], ' ', $row['PRICE'], PHP_EOL; }
```

## Массивы (PostgreSQL)

```php
$q = $db->prepare('SELECT id, name FROM rsdb_web_demo WHERE id = ANY(:ids) AND name LIKE ANY(:patterns) ORDER BY id');
$q->bindValue('ids', [1, 2, 3], -1, RsDataBasePrepare::ARRAY);
$q->bindValue('patterns', ['%a%', '%1%'], -1, RsDataBasePrepare::ARRAY);
$q->execute();

// JSON и сырые байты — приведением в SQL
$q = $db->prepare("SELECT (:doc::jsonb ->> 'name') AS name, jsonb_array_length(:doc::jsonb -> 'tags') AS tags");
$q->bindValue('doc', '{"name":"Acme","tags":["a","b"],"price":9.99}');    // обычная строка
$q = $db->prepare("SELECT length(:b::bytea) AS len, encode(:b::bytea, 'hex') AS hex");
$q->bindValue('b', "\xDE\xAD\xBE\xEF");                                   // сырые байты, не hex-строка
```

## Массивы (PostgreSQL) и коллекции (Oracle)

```php
// Oracle: тип RSDB_NUM_TAB_T AS TABLE OF NUMBER, связывается нативно как nested table
$q = $db->prepare('SELECT count(*) AS n, sum(column_value) AS s FROM TABLE(:ids)');
$q->bindValue('ids', [1, 2, 3, 4], -1, RsDataBasePrepare::COLLECTION, 'RSDB_NUM_TAB_T');
$q->execute();                                  // N = 4, S = 10

// PostgreSQL: массив — тип элементов выводит сервер из контекста (колонка или приведение)
$q = $db->prepare('SELECT :ids::bigint[] AS ids, cardinality(:ids) AS n');
$q->bindValue('ids', [10, 20, 30], -1, RsDataBasePrepare::ARRAY);
$q->execute();                                  // IDS = [1 => 10, 2 => 20, 3 => 30], N = 3

// Легаси-код Oracle с COLLECTION + TDO на PostgreSQL работает без изменений:
// TDO (например 'D_CL_ID' — объектный тип Oracle) не читается, массив уходит как есть.
$legacy = $db->prepare('SELECT id FROM rsdb_web_demo WHERE id = ANY(:ids::int[]) ORDER BY id');
$legacy->bindValue('ids', [10, 20, 30], -1, RsDataBasePrepare::COLLECTION, 'D_CL_ID');   // то же самое, что ARRAY
```

- `D_CL_ID` / `D_CL_STR` — имена типов Oracle, а не форматы PostgreSQL: никакого «преобразования объекта в
  `bigint[]` нет. На PostgreSQL пишите `ARRAY`, а тип элементов задавайте в SQL (`:ids::bigint[]`, `= ANY(:ids)`).
- Тип элементов массива расширение не угадывает по строкам. В обычном SQL его выводит сервер из контекста
  (колонка, приведение). В блоке `DO` — по значениям PHP: все элементы `int` → `bigint[]`, иначе `text[]`
  (`['007','8']` — строки, не числа); для остальных типов приводите в блоке (`:ids::date[]`). Подробности —
  в [PostgreSQL](06-postgresql).
- OUT / IN OUT коллекции Oracle не поддерживаются (ограничение crate `oracle`). На Oracle имя TDO должно быть
  реально существующим типом-коллекцией (`TABLE OF` / `VARRAY`); если типа с таким именем нет или это не
  коллекция — расширение молча связывает элементы списком VARCHAR2 через запятую (`'1,2,3'`) — так делало
  старое расширение. Для объектных типов с полями это значит, что поля теряются.

## Блоки с OUT-параметрами

Анонимный блок распознаётся по `BEGIN` / `DECLARE` (`isPLSQL()`). OUT-параметры связываются **по ссылке**,
тип обязателен для строк и чисел; `$size` (или `setSize()`) задаёт буфер OUT-строки (по умолчанию 4000 байт).

```php
// Oracle PL/SQL
$src = 'документ'; $msg = ''; $len = 0;
$q = $db->prepare('BEGIN :result_message := upper(:source_message); :result_length := length(:result_message); END;');
$q->bind('source_message', $src, -1, RsDataBasePrepare::STRING);
$q->bind('result_message', $msg, 200, RsDataBasePrepare::STRING);     // буфер 200 байт; меньше значения → ORA-06502
$q->bind('result_length', $len, -1, RsDataBasePrepare::INTEGER);      // числу с NULL-значением ставится заглушка 0
$q->execute();
var_dump($msg, $len);                                                  // 'ДОКУМЕНТ', 8

// PostgreSQL: тот же блок (PL/pgSQL). Расширение оборачивает его в DO и возвращает OUT через set_config()
$src = 'документ'; $msg = ''; $len = 0;
$q = $db->prepare("BEGIN\n    :result_message := upper(:source_message);\n    :result_length := length(:result_message);\nEND;");
// те же bind() и execute()
```

## CLOB / BLOB как IN-параметр

```php
$text = str_repeat('Съешь ещё этих мягких французских булок, да выпей чаю. ', 40);   // 2360 символов, ~4 КБ в UTF-8
$q = $db->prepare('SELECT length(:c) AS chars, substr(:c, 1, 11) AS head, dbms_lob.getlength(:c) AS bytes FROM dual');
$q->bindValue('c', $text, -1, RsDataBasePrepare::CLOB);           // и bind() по ссылке тоже работает
$q->execute();

$q = $db->prepare('SELECT dbms_lob.getlength(:b) AS len, rawtohex(dbms_lob.substr(:b, 5, 1)) AS head FROM dual');
$q->bindValue('b', 'hello', -1, RsDataBasePrepare::BLOB);
```

Чтение больших LOB кусками — [Выборка: fetch, стриминг, LOB](04-fetch-streaming).

## REF CURSOR (Oracle)

```php
$cur = null;
$q = $db->prepare('BEGIN OPEN :rc FOR SELECT id, name, price FROM rsdb_web_demo WHERE id <= :max_id ORDER BY id; END;');
$q->bind('rc', $cur, -1, RsDataBasePrepare::CURSOR);
$q->bindValue('max_id', 3);
$q->execute();
var_dump($cur instanceof RsDataBaseCursor);                      // true: переменная стала курсором
foreach ($cur->fetchAllRows() as $row) { /* ... */ }
$cur->free();
```
