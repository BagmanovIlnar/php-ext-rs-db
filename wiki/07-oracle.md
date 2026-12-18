# Oracle: типы и особенности

## Типы результата → PHP

| Тип Oracle | Значение в PHP |
| --- | --- |
| `NUMBER` | `int`, если значение целое, иначе `string` (точно, без потери) |
| `BINARY_FLOAT` / `BINARY_DOUBLE` | `float` |
| `BOOLEAN` (23ai) | `bool` |
| `VARCHAR2` / `NVARCHAR2` / `CHAR` | `string` |
| `DATE` / `TIMESTAMP` | `string` в формате NLS сессии (по умолчанию `DD-MON-YY`, `DD-MON-RR HH.MI.SSXFF AM`) — форматируйте в SQL: `TO_CHAR(d, 'YYYY-MM-DD')` |
| `CLOB` / `NCLOB` / `BLOB` | `string` целиком, но не больше `lob_max_bytes` (16 МиБ): локатор, размер проверен до чтения; длиннее — ошибка `bind` «exceeds lob_max_bytes», читайте `fetchLobStream()` |
| `REF CURSOR` OUT | объект `RsDataBaseCursor` |
| collections | IN — нативно при TDO; OUT / IN OUT не поддерживаются |

```php
$q = $db->prepare("SELECT id, name, price, active, TO_CHAR(created, 'YYYY-MM-DD HH24:MI:SS') AS created
                   FROM rsdb_web_demo WHERE id = :id");
$q->bindValue('id', 1);
$q->execute();
$row = $q->fetchRow();        // ['ID' => 1, 'NAME' => 'name 1', 'PRICE' => '1.5', 'ACTIVE' => 1, 'CREATED' => '2026-11-10 17:08:40']
```

## Параметры → Oracle

- Автоопределение: `int` → NUMBER, `float` → FLOAT, `string` → VARCHAR2 (буфер по длине значения),
  `bool` → NUMBER 0/1, `null` → типизированный NULL.
- **Имена биндов не должны совпадать с зарезервированными словами Oracle** (`FROM`, `LEVEL`, `SIZE`,
  `COMMENT`, `UID`…) — иначе `ORA-01745` (`kind = bind`). Пишите `from_id`, `is_active`, `row_count`.
- `DATE` передавайте строкой + `TO_DATE(:d, 'YYYY-MM-DD HH24:MI:SS')`.
- `CLOB` / `BLOB` — длинный текст или сырые байты с типом `CLOB` / `BLOB` (по значению и по ссылке).

```php
$q = $db->prepare("SELECT :a + :b AS sum, :f AS price, :t AS name, TO_DATE(:d, 'YYYY-MM-DD HH24:MI:SS') AS created FROM dual");
$q->bindValue('a', 3); $q->bindValue('b', 4); $q->bindValue('f', 1.5); $q->bindValue('t', 'Acme');
$q->bindValue('d', '2024-01-15 10:30:00');

$text = str_repeat('Съешь ещё этих мягких французских булок, да выпей чаю. ', 40);     // 2360 символов, ~4 КБ в UTF-8
$q = $db->prepare('SELECT length(:c) AS chars, substr(:c, 1, 11) AS head, dbms_lob.getlength(:c) AS bytes FROM dual');
$q->bindValue('c', $text, -1, RsDataBasePrepare::CLOB);

$q = $db->prepare('SELECT dbms_lob.getlength(:b) AS len, rawtohex(dbms_lob.substr(:b, 5, 1)) AS head FROM dual');
$q->bindValue('b', 'hello', -1, RsDataBasePrepare::BLOB);           // LEN 5, HEAD 68656C6C6F
```

## PL/SQL-блоки с OUT-параметрами

Блок (`BEGIN … END;`, `DECLARE …`) распознаётся автоматически (`isPLSQL()`). OUT-параметры — только через
`bind()` по ссылке с явным типом. Для строк — буфер OUT: третий аргумент `bind()` или `setSize()`;
по умолчанию 4000 байт (максимум 32767).

```php
$src = 'документ'; $msg = ''; $len = 0;
$q = $db->prepare('BEGIN :result_message := upper(:source_message); :result_length := length(:result_message); END;');
$q->bind('source_message', $src, -1, RsDataBasePrepare::STRING);      // IN
$q->bind('result_message', $msg, 200, RsDataBasePrepare::STRING);     // OUT, буфер 200 байт
$q->bind('result_length', $len, -1, RsDataBasePrepare::INTEGER);      // OUT, число
$q->execute();
var_dump($msg, $len);                                                  // 'ДОКУМЕНТ', 8
```

- Начальное значение OUT-строки может быть пустым (`''`) или `null` — буфер всё равно будет 4000 байт
  или `setSize()`.
- Если блок записывает в OUT-строку больше, чем буфер, — `ORA-06502` (`kind = sql`, текст «character string buffer too small»).
- OUT-числу с `null` расширение ставит заглушку `0`, блок перезапишет её.
- OUT без типа (`bind('o', $out)`) с начальным `null` — тот же буфер, 4000 байт или `setSize()`: результат приходит строкой.
- OUT-значение присваивается ссылке как обычное `=`: ссылка на типизированное свойство или параметр
  (`public int $v`, `function f(int &$x)`) приводится к типу или бросает `TypeError`, а не получает
  строку в `int`.
- Пока транзакция открыта, блок выполняется внутри обёртки, сравнивающей `DBMS_TRANSACTION.LOCAL_TRANSACTION_ID`
  до и после: `COMMIT` / `ROLLBACK` в теле хранимой процедуры, в динамическом SQL из переменной, после метки
  `<<l>>` — то, чего лексер в тексте не видит — даёт `ORA-20099 … committed or rolled back the transaction behind
  the extension`; открытая транзакция отбрасывается (`getTransactionLevel() === 0`), далее `beginTransaction()`.
  Зафиксированное сервером остаётся зафиксированным, но `commit()` / `rollBack()` / `rollBackTo()` больше не
  претендуют на стек savepoint, которого нет. Без лишнего round-trip. Отчёт наблюдателя узнаётся по коду **и**
  тексту: собственный `RAISE_APPLICATION_ERROR(-20099, '…')` приложения (код из «его» диапазона −20000…−20999)
  возвращается как есть, транзакция остаётся на месте.
- float из PHP, который `NUMBER` не вместит (`INF` / `NAN`, |x| ≥ 1e126, |x| < 1e-130), биндится как `BINARY_DOUBLE`:
  crate `oracle` отдаёт `f64` как `NUMBER` (было `DPI-1043: invalid number` / `ORA-01426`, а 1e-200 тихо превращалось в 0).
  Столбцы `BINARY_FLOAT` / `BINARY_DOUBLE` возвращаются как `float`, `INF` / `NAN` тоже (раньше — текстом `'inf'`).
- `CREATE TRIGGER … :NEW.x` и любой DDL: `:name` в DDL — не бинд (OCI отдаёт текст компилятору PL/SQL).
- `N'…'` — национальный литерал, строка (в `EXECUTE IMMEDIATE N'COMMIT'` — тот же отказ, что и с `'COMMIT'`);
  `DBMS_STANDARD.COMMIT` / `ROLLBACK_NR` / `ROLLBACK_SV` / `SAVEPOINT` / `COMMIT_CM` отклоняются как
  `DBMS_TRANSACTION.*`.

## RETURNING INTO

```php
$outId = 0; $outName = '';
$q = $db->prepare('INSERT INTO rsdb_web_demo (id, name, price, active, created)
                   VALUES (:id, :name, :price, :active, SYSDATE) RETURNING id, name INTO :out_id, :out_name');
$q->bindValue('id', 100)->bindValue('name', 'new')->bindValue('price', '9.99')->bindValue('active', 0);
$q->bind('out_id', $outId, -1, RsDataBasePrepare::INTEGER);
$q->bind('out_name', $outName, 200, RsDataBasePrepare::STRING);
$q->execute();
var_dump($outId, $outName);                                            // 100, 'new'
```

## Коллекции

```sql
CREATE OR REPLACE TYPE RSDB_NUM_TAB_T AS TABLE OF NUMBER;   -- один раз в схеме
```

```php
$ids = [1, 2, 3, 4];
$q = $db->prepare('SELECT count(*) AS n, sum(column_value) AS s FROM TABLE(:ids)');
$q->bindValue('ids', $ids, -1, RsDataBasePrepare::COLLECTION, 'RSDB_NUM_TAB_T');   // tdo = имя типа
$q->execute();                                                         // N 4, S 10

// в DML: DELETE FROM t WHERE id IN (SELECT column_value FROM TABLE(:ids))
```

Коллекции записей (object types) и OUT / IN OUT коллекции не поддерживаются crate `oracle`.

IN/OUT `CLOB` / `BLOB` с не-NULL входом идут как `VARCHAR2` / `RAW` с запасом `setSize()` (по умолчанию 4000,
максимум 32767) и возвращаются как текст / байты; вход `NULL` — локатор, читаемый целиком. Для настоящей
записи LOB внутри блока биндите `NULL` и пишите через `DBMS_LOB`.

`setTdo()` должен называть существующий тип-коллекцию; опечатка, несуществующий тип или тип без прав —
**ошибка бинда** (`RsDataBaseException` на `execute()`), а не список через запятую. Исключение — две легаси-метки
старого расширения, `D_CL_ID` и `D_CL_STR`: они и раньше означали «список VARCHAR2 через запятую» (`'1,2,3'`) и
принимают только целые, строки и NULL (float / bool — ошибка бинда). Для настоящей коллекции заводите
`TYPE … AS TABLE OF …` и передавайте его имя.

## REF CURSOR

```php
$cur = null;
$q = $db->prepare('BEGIN OPEN :rc FOR SELECT id, name FROM rsdb_web_demo WHERE id <= :max_id ORDER BY id; END;');
$q->bind('rc', $cur, -1, RsDataBasePrepare::CURSOR);
$q->bindValue('max_id', 3);
$q->execute();                                                         // $cur — RsDataBaseCursor
foreach ($cur->fetchAllRows() as $row) { echo $row['NAME'], PHP_EOL; }
$cur->free();
```

## MERGE (upsert)

```php
$q = $db->prepare('MERGE INTO rsdb_web_demo t USING (SELECT :id AS id, :name AS name FROM dual) s ON (t.id = s.id)
                   WHEN MATCHED THEN UPDATE SET t.name = s.name
                   WHEN NOT MATCHED THEN INSERT (id, name) VALUES (s.id, s.name)');
$q->bindValue('id', 100)->bindValue('name', 'merged')->execute();
echo $q->getAffectedRows();                                            // 1
```

## Пейджинг: LIMIT нет

```php
$q = $db->prepare('SELECT * FROM (SELECT id, name, price, active, created FROM rsdb_web_demo
                   WHERE id >= :from_id AND active = :is_active ORDER BY id) WHERE rownum <= :lim');
$q->bindValue('from_id', 1)->bindValue('is_active', 1)->bindValue('lim', 10);
```

## Соединение и сессия

- без суффикса или `:dedicated` — выделенный серверный процесс; `:pooled` — DRCP (пул серверных процессов Oracle,
  класс соединения `RS_DATABASE_CONNECT`). Для DRCP проверьте на своём стенде и держите `session_reset=1` (RESET_PACKAGE).
- Нужен Oracle Instant Client на сервере (`libclntsh` в `LD_LIBRARY_PATH` / `DYLD_LIBRARY_PATH` / `PATH`);
  `protocol=tcps` — TLS.
- `call_timeout_ms` → OCI call timeout (мс), `keepalive_s` → `expire_time` (минуты, округляется вверх).
- `connect_timeout_ms` для Oracle **не действует** (у драйвера нет таймаута подключения). Ограничьте время
  установления соединения средствами Oracle Net: `SQLNET.OUTBOUND_CONNECT_TIMEOUT` (секунды) в `sqlnet.ora`
  (`TNS_ADMIN`) или дескриптор в DSN с `(CONNECT_TIMEOUT=5)`.
- Запись в LOB (`RsDataBaseLob::write()`) требует блокировки строки: `SELECT … FOR UPDATE` внутри транзакции.
  `isWritable()` возвращает `true` только для такого запроса; иначе `write()` даёт `ORA-22920`.
- `SET TRANSACTION READ ONLY` в начале каждой транзакции при `access_mode=ro`; DML в такой транзакции —
  `ORA-01456`, `kind = transaction`.
- Ошибка оператора откатывает только этот оператор — транзакцию можно продолжать (как `statement_rollback`
  в PostgreSQL).
- Обычный `SELECT` не открывает транзакцию Oracle: после него `execute(true)` допустим на уровне 0 (нет ничего,
  что нельзя потерять). DDL **внутри транзакции** (вложенной `beginTransaction()` или неявной после DML) отклоняется при выполнении: Oracle делает COMMIT до и после каждого DDL, и `rollBack()` не отменил бы DML до DDL. Вне транзакции DDL выполняется, после него соединение знает, что транзакции нет.
- `session_reset=1` (RESET_PACKAGE) сбрасывает состояние PL/SQL-пакетов и очищает `DBMS_APPLICATION_INFO` (MODULE / ACTION / CLIENT_INFO), но не `ALTER SESSION`, NLS,
  `CURRENT_SCHEMA`, роли. Поэтому соединение, на котором приложение выполнило `ALTER SESSION …`, `SET ROLE …`
  (в том числе внутри блока — `EXECUTE IMMEDIATE 'ALTER SESSION …'`, `DBMS_SESSION.SET_*`),
  не переиспользуется. `SET CONSTRAINT …` действует только до конца транзакции и ничего не помечает;
  в PostgreSQL `SET ROLE` отменяется сбросом — соединение остаётся в пуле:
  1. внутри запроса оператор работает как обычно, соединение помечается и доживает до конца запроса;
  2. при `close()` / конце запроса — `ROLLBACK`, затем соединение **физически закрывается** вместо возврата в пул.
  Команды распознаются по словам вне комментариев, строковых литералов и quoted identifiers — блок
  `v := 'ALTER SESSION'` просто присваивает значение и соединение переиспользуется. Динамический SQL:
  `EXECUTE IMMEDIATE` анализируется по словам, только если оператор — **один строковый литерал**; переменная, То же внутри транзакции с `EXECUTE IMMEDIATE <переменная>` и `DBMS_SQL`: они могут выполнить `COMMIT` или DDL, поэтому отклоняются (`DBMS_UTILITY.EXECUTE_DDL_STATEMENT` анализируется и отклоняется так же, как `DBMS_SESSION.EXECUTE_DDL_STATEMENT`; `DBMS_LOCK.ALLOCATE_UNIQUE` отклоняется всегда — фиксирует транзакцию).
  bind, скобки, конкатенация (`'ALTER ' || 'SESSION …'`) и любой `DBMS_SQL` закрывают соединение без анализа.
  Невидимо и запрещено контрактом: вложенный `EXECUTE IMMEDIATE`, выполняющий переменную внутри «чистого» литерала.
     (`getPoolStats()['dirty_sessions_closed']`);
  3. следующий `getInstance(…, true)` подключается заново — чистая сессия; дальше это соединение живёт в пуле как обычное.

  Один такой оператор = один reconnect, платит его следующий запрос; соединения без них не переподключаются никогда.
  Контекст приложения и `DBMS_APPLICATION_INFO` не отслеживаются: задаёте их — устанавливайте в начале каждого запроса.
- Перебой соединения (3113, 3135, …) → `connection_lost = true`, следующая операция вне транзакции
  выполняется на переподключённом соединении.

Имена биндов регистронезависимы как в OCI (`:Foo`, `:FOO` и `bind('foo')` — один бинд) и не длиннее 30 символов
(длиннее — `prepare()` отклоняет). `DBMS_MONITOR` (трассировка / статистика уровня инстанса) отклоняется на
`prepare()`: закрытие соединения такие настройки не отменяют. `EXECUTE IMMEDIATE` анализируется по одному
строковому литералу в любой форме квотинга (`'…'`, `q'[…]'`, `nq'…'`).

Идентификаторы разбираются по правилам Oracle: `"DBMS_TRANSACTION".COMMIT` — тот же пакет, что и
`DBMS_TRANSACTION.COMMIT` (в кавычках — только в верхнем регистре; `"dbms_transaction"` — другое имя), а
`rec.commit`, `:commit`, `'COMMIT'` — не операторы. Комментарии `/* */` в Oracle не вкладываются —
`/* a /* b */ COMMIT; -- */` выполняет COMMIT и отклоняется. `EXECUTE IMMEDIATE` и
`DBMS_SESSION.EXECUTE_DDL_STATEMENT` анализируются, когда текст — строковый литерал или цепочка литералов
через `||` (рекурсивно, до 3 уровней); текст из переменной не читается — как и тело любой хранимой
процедуры: `COMMIT` внутри процедуры выполняется за спиной `getTransactionLevel()`. Это ограничение
контракта, а не проверка. `ALTER SYSTEM` и `DBMS_MONITOR` отклоняются: их настройки переживают соединение.
