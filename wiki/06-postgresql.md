# PostgreSQL: типы и особенности

## Типы результата → PHP

| Тип PostgreSQL | Значение в PHP |
| --- | --- |
| `bool` | `bool` |
| `smallint` / `int` / `bigint` / `oid` | `int` |
| `real` / `double precision` | `float` |
| `numeric` | `string` — точный текст, без потери точности (`9.99` останется `9.99`) |
| `text` / `varchar` / `bpchar` / `name` / `"char"` / `json` / `jsonb` | `string` |
| `bytea` | `string` — сырые байты |
| `uuid` | `string` |
| `date` | `string` `YYYY-MM-DD`; `infinity` / `-infinity` как есть; даты до н. э. — астрономическая нумерация ISO 8601 без суффикса (`0044-03-15 BC` → `-043-03-15`, `0001-01-01 BC` → `0000-01-01`) |
| `timestamp` | `string` `YYYY-MM-DD HH:MM:SS[.ffffff]` — в часовом поясе сервера, без зоны; `infinity` как есть |
| `timestamptz` | `string` `YYYY-MM-DDTHH:MM:SS[.ffffff]+00:00` — всегда UTC (бинарный формат UTC) |
| `time` | `string` `HH:MM:SS[.ffffff]` |
| одномерный массив любого из перечисленных (включая элементы `NULL`) | `array` — список **с 0** (как в PHP), `NULL` для SQL `NULL` |
| `timetz` | `string` `HH:MM:SS[.ffffff]+HH[:MM]` |
| `interval` | `string` в текстовом виде сервера (`1 year 2 mons 3 days 04:05:06.7`, ноль — `00:00:00`) |
| `inet` / `cidr` | `string` (`10.0.0.1/24`; `inet` без маски полной длины) |
| enum-типы, домены, `citext` | как метки / базовые типы / `string` |
| всё остальное (многомерные массивы, composite, range, `xml`, `bit`, hstore) | только с явным `::text` в SQL, иначе ошибка `kind = type_conversion` |

```php
$q = $db->prepare('SELECT id, name, price, active, tags, created FROM rsdb_web_demo WHERE id = :id');
$q->bindValue('id', 1);
$q->execute();
$row = $q->fetchRow();
// ['ID' => 1, 'NAME' => 'name 1', 'PRICE' => '1.5', 'ACTIVE' => true, 'TAGS' => [1 => 't1', 2 => 'common'],
//  'CREATED' => '2026-11-10T17:08:40.123456+00:00']
$row['PRICE'] + 0;                                   // numeric строкой: для математики приводите сами
$q = $db->prepare('SELECT inet_client_addr()::text AS ip, now()::date + interval \'1 day\' AS tomorrow');
```

## Параметры → PostgreSQL

- Автоопределение по значению PHP; тип параметра сервер выводит из контекста SQL. Там, где контекст
  неоднозначен (арифметика, конкатенация, `LIMIT`, `generate_series`), приводите в SQL: `CAST(:a AS int)`,
  `:doc::jsonb`, `:b::bytea`, `:loid::oid`, `:ids::bigint[]`.
- Массивы: PHP-массив → массив любого базового типа (`= ANY(:ids)`, `LIKE ANY(:patterns)`, вставка в `text[]`,
  `int[]`). Вложенные массивы не поддерживаются. Тип `COLLECTION` (и его TDO) — Oracle-термины: на PostgreSQL
  это тот же `ARRAY`, TDO игнорируется, «преобразования» `D_CL_ID → bigint[]` не существует.
- Тип элементов массива расширение не угадывает — его задаёт сервер по контексту (колонка, приведение `::int[]`,
  `::date[]`), а затем парсит литерал: `['1','2']` для `int`-колонки — это `1, 2`; `[1,'a']` — ошибка `22P02`.
  Без контекста (`SELECT :ids`) параметр остаётся `text` — получите литерал `'{1,2}'` строкой.
- В блоке `DO` тип переменной известен заранее, поэтому: массив целиком из PHP-`int` → `bigint[]`, любой другой
  (`string`, `float`, пустой) → `text[]`. Содержимое строк не анализируется: `['007','8']` — это `text[]`.
  Для остальных типов приводите в блоке: `:ids::date[]`, `:ids::numeric[]`.
- OUT-массив из блока приходит как `text[]`/`bigint[]` по тому же правилу: элементы `string`, кроме массива
  из `int`-заглушки (например `$out = [0]`) — тогда `int`.
- `json` / `jsonb` — обычной строкой с приведением `::jsonb`; `bytea` — сырыми байтами (не hex-строкой).
- `boolean` — настоящим `bool` PHP.

```php
$q = $db->prepare('SELECT (:doc::jsonb ->> \'name\') AS name, jsonb_array_length(:doc::jsonb -> \'tags\') AS tags,
                          (:doc::jsonb -> \'price\')::numeric AS price');
$q->bindValue('doc', '{"name":"Acme","tags":["a","b"],"price":9.99}');
$q->execute();
$row = $q->fetchRow();                                // NAME 'Acme', TAGS 2, PRICE 9.99

$q = $db->prepare('SELECT length(:b::bytea) AS len, encode(:b::bytea, \'hex\') AS hex');
$q->bindValue('b', "\xDE\xAD\xBE\xEF");
```

## Анонимные блоки с OUT

Блок `BEGIN … END;` оборачивается в `DO`: IN-параметры уходят через `set_config()`, OUT-значения
возвращаются через `set_config()` с префиксом и читаются после `execute()`. Для работы блока нужна
транзакция (расширение начинает её само).

```php
$src = 'документ'; $msg = ''; $len = 0;
$q = $db->prepare("BEGIN\n    :result_message := upper(:source_message);\n    :result_length := length(:result_message);\nEND;");
$q->bind('source_message', $src, -1, RsDataBasePrepare::STRING);
$q->bind('result_message', $msg, 4000, RsDataBasePrepare::STRING);   // буфер OUT
$q->bind('result_length', $len, -1, RsDataBasePrepare::INTEGER);
$q->execute();
var_dump($msg, $len);                                  // 'ДОКУМЕНТ', 8
```

Строковый IN-параметр без типа объявляется в блоке как `text` (в отличие от обычного SQL, где тип выводит
сервер): `IF :n > 5` с `bindValue('n', '10')` даст «operator does not exist: text > integer» — укажите тип
`RsDataBasePrepare::INTEGER` или приведите в блоке (`:n::int > 5`).

```php
// массивы в блоке: int → bigint[] (без приведения), строки → text[]
$ids = [1, 2, 3]; $names = ['name 1', 'name 2']; $n = 0; $s = '';
$q = $db->prepare("BEGIN :n := (SELECT count(*) FROM rsdb_web_demo WHERE id = ANY(:ids) AND name = ANY(:names));
                          :s := array_to_string(:names, ' + '); END;");
$q->bindValue('ids', $ids, -1, RsDataBasePrepare::ARRAY)->bindValue('names', $names, -1, RsDataBasePrepare::ARRAY)
    ->bind('n', $n, -1, RsDataBasePrepare::INTEGER)->bind('s', $s, 4000, RsDataBasePrepare::STRING);
$q->execute();
var_dump($n, $s);                                   // 2, 'name 1 + name 2'
```

## Изоляция ошибок как в Oracle: statement_rollback

По умолчанию упавший оператор в PostgreSQL переводит всю транзакцию в *aborted* (`25P02` на каждом
следующем операторе, пока не сделать `rollBack()`). DSN-опция `statement_rollback=on` оборачивает каждый
оператор в savepoint: ошибка откатывает только оператор — можно поймать `execute() === false` и продолжать.
То же для `executeStreaming()` и `fetchLobStream()`: ошибка при открытии потока, в середине потокового
чтения (например, деление на ноль в очередной строке) или в операциях LOB (`read()`/`write()`/`seek()`)
откатывает только этот оператор; сам поток / LOB при этом закрывается.

```php
$db = RsDataBaseConnect::getInstance('pg://u:p@127.0.0.1:5432/shop?statement_rollback=on', true);
$db->beginTransaction();
$q = $db->prepare('INSERT INTO rsdb_web_demo (id, name) VALUES (:id, :name)')->bindValue('id', 1)->bindValue('name', 'x');
var_dump($q->execute(), $q->getErrorInfo()['transaction_aborted']);   // false, false — транзакция жива
$db->prepare('UPDATE rsdb_web_demo SET price = 1 WHERE id = :id')->bindValue('id', 1)->execute();
$db->commit();
```

## Большие объекты (oid)

`fetchLobStream()` читает и пишет большой объект PostgreSQL (`loid`) кусками; `SELECT oid_col` без потока
вернёт число-oid, не содержимое. Создание — `lo_create(0)`, удаление — `lo_unlink()`, привязка к строке —
`UPDATE … SET doc = :loid`. Всё — внутри транзакции.

```php
$db->beginTransaction();
$loid = (int) $db->prepare('SELECT lo_create(0) AS loid')->fetchRow()['LOID'];
$lob = $db->prepare('SELECT CAST(:loid AS oid) AS doc')->bindValue('loid', $loid)->fetchLobStream('doc');
$lob->write(str_repeat('Lorem ipsum ', 30000));
$lob->seek(0); echo strlen($lob->readAll()), " байт\n";
$lob->close();
$db->prepare('UPDATE docs SET document = :loid WHERE id = :id')->bindValue('loid', $loid)->bindValue('id', 7)->execute();
$db->commit();
```

## Сессия и пул

- При возврате слота в пул (`session_reset=1`) выполняются операторы `DISCARD ALL`, кроме `DEALLOCATE ALL`,
  плюс `DISCARD PLANS`: сбрасываются `SET`, `LISTEN`, временные схемы, планы; prepared statements клиентской
  библиотеки не трогаются — `DEALLOCATE ALL` удалил бы и её служебные statements для типов (enum / composite),
  и следующая такая колонка падала бы с `prepared statement "__sN" does not exist`. Нужны свои prepared
  statements между запросами — `session_reset=2` (то же без `DISCARD PLANS`). Пользовательский `PREPARE`
  помечает соединение «грязным»: оно закрывается при возврате, а не переиспользуется. Advisory-блокировки
  (`pg_advisory_lock*`) снимаются сбросом (`pg_advisory_unlock_all()`) — соединение остаётся в пуле.
  PgBouncer в transaction-режиме — `session_reset=0`. С `0` на сервер не отправляется ничего — пользовательский `SET statement_timeout` остаётся.
- `access_mode=ro`: каждая транзакция соединения открывается как `BEGIN READ ONLY` — `SET default_transaction_read_only = off`
  в сессии не открывает запись (`cannot execute INSERT in a read-only transaction`). Временные таблицы писать можно.
- `connect_timeout_ms=0` — без таймаута (правило libpq), `keepalive_s=0` — keepalive выключен. При `sslmode=prefer`
  TLS-попытка и повтор без TLS укладываются в один `connect_timeout_ms`. Ошибка подключения содержит текст и
  SQLSTATE сервера (`password authentication failed for user "…" (28P01)`).
- `ARRAY[:a, :b]`, `ANY(ARRAY[:id])` — бинды (`[` после `ARRAY` — конструктор, не срез); `a[1:n]`, `a[:n]` — срез
  массива, имя колонки, не бинд.
- Строка не в UTF-8 без типа — ошибка (`use the BLOB type`), а не байты: cp1251-текст иначе уходил в text-колонку как `\x…`.
- `SET` внутри запроса не утечёт в следующий — но и не переживёт возврат в пул; задавайте параметры
  (`SET LOCAL`, `set_config(..., true)`) в каждом запросе.
- `call_timeout_ms` → `statement_timeout`; `keepalive_s` → `keepalives_idle`; `application_name` видно
  в `pg_stat_activity`. `statement_timeout` задаётся в стартовом пакете и переживает `DISCARD ALL` /
  `RESET`: `RESET` возвращает значение стартового пакета, а не `postgresql.conf`. Так же закреплён
  `standard_conforming_strings=on` (лексер читает `'…'` по стандартному правилу): `SET standard_conforming_strings …`
  и `set_config('standard_conforming_strings', …)` отклоняются на `prepare()`.
- Реплика только для чтения: DSN `?access_mode=ro` → `default_transaction_read_only=on`; LOB открывается
  только на чтение (`INV_READ`): `isWritable() === false`, `write()` отклоняется до сервера.
- Кеш операторов: вытесненный из кеша statement освобождается на сервере сразу (tokio-postgres шлёт `Close`+`Sync`
  при уничтожении последнего handle); при `stmt_cache_size=0` — каждый после выполнения (`012_stmt_cache_off.phpt`).

## Переподключение

```php
$q = $db->prepare('SELECT pg_terminate_backend(pg_backend_pid()) AS killed');
try { $q->execute(); }                                // первый SELECT повторяется на новом соединении —
catch (RsDataBaseConnectionException $e) { /* 57P01 */ } // и убивает его тоже: connection_lost = true
var_dump($db->prepare('SELECT 1 AS one')->execute()); // true — уже новое соединение
```

Оператор, подготовленный до переподключения, простым `execute()` отказывает («no longer valid») — так
приложение замечает разрыв; `execute(true)` выполняет его на новом соединении (на уровне 0). Каждое
восстановление считается в `getPoolStats()['reconnects']`.

Если сессию убили внутри транзакции — `RsDataBaseConnectionException`, транзакцию нужно повторить целиком.

Persistent-соединение, умершее в простое (перезапуск сервера, файервол), больше не стоит одним ошибочным запросом
на каждый воркер: `prepare()` на известном сломанном соединении без транзакции переподключается сам, а первый
`SELECT` на lease (ничего не было открыто, без by-ref биндов) после потери соединения выполняется один раз
повторно на новом. DML не повторяется никогда — сервер мог его выполнить.

Управление транзакцией внутри `DO`-блока (`COMMIT`, `EXECUTE 'COMMIT'`) запрещает сам сервер
(`invalid transaction termination`), несколько операторов в одном `prepare()` — протокол. Advisory-блокировки
(`pg_advisory_lock*`) снимаются сбросом и соединение остаётся в пуле; `DISCARD` / `DEALLOCATE` и пользовательский
`PREPARE` удаляют prepared statements клиентской библиотеки — после такого оператора соединение закрывается при
возврате. `PREPARE TRANSACTION` / `COMMIT PREPARED` отклоняются. `ALTER SYSTEM` отклоняется. Вызов `CALL proc()`
с `COMMIT` внутри процедуры — вне гарантии (тело процедуры не читается).
