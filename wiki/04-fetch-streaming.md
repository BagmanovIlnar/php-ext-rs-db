# Выборка: fetch, стриминг, курсоры, LOB

## Обычная выборка

```php
$q = $db->prepare('SELECT id, name, price, active, tags, created FROM rsdb_web_demo WHERE id >= :from_id ORDER BY id');
$q->bindValue('from_id', 1);
if (!$q->execute()) {
    throw new RsDataBaseException($q->getErrorMessage(), 0);     // детали — $q->getErrorInfo()
}
echo $q->getColumnCount(), " колонок\n";

while (($row = $q->fetchRow()) !== null) {                      // по одной строке, null в конце
    echo $row['ID'], "\t", $row['NAME'], "\t", $row['PRICE'], "\t", var_export($row['ACTIVE'], true), "\n";
}
$q->execute();                                                  // можно выполнять повторно (бинды те же)
$chunk = $q->fetchRows(100);                                    // до 100 строк; меньше — конец выборки
$all   = $q->fetchAllRows();                                    // всё в память (список ассоциативных массивов)
$q->free();                                                     // освободить ресурсы оператора (не соединение)
```

- Ключи строк — имена колонок; регистр задаёт DSN-параметр `column_case` (`upper` по умолчанию, как в Oracle;
  `lower` — как в `pg_fetch_assoc`; `native` — как возвращает сервер).
- `fetchRow()` / `fetchRows()` после `executeStreaming()` читают поток — см. ниже.
- `getAffectedRows()` — строки последнего DML (0 для SELECT).
- `$q->getConnection()` — объект соединения; `$q->getSql()`, `$q->isPLSQL()`.
- `enableLog()` / `getLog()` на операторе — журнал выполнений (`sql`, `binds`, `duration_ms`, `success`,
  `rows`, `error_code`, `error_message`), значения биндов не пишутся.

## Стриминг: executeStreaming()

Обычный `execute()` материализует весь результат на клиенте. `executeStreaming($batch_size)` тянет строки
с сервера пачками по мере чтения — миллион строк не лежит в памяти целиком:

```php
$q = $db->prepare('SELECT i, \'строка \' || i AS name FROM generate_series(1, :n) AS i');   // PostgreSQL
$q->bindValue('n', 1000000);
$q->executeStreaming(1000);                         // размер пачки
while (($row = $q->fetchRow()) !== null) {          // каждые 1000 строк — новая пачка с сервера
    process($row);
}
// fetchRows($n) и fetchAllRows() тоже читают через границы пачек (fetchAllRows() снова соберёт всё в память).

// Oracle: SELECT LEVEL AS i, 'строка ' || LEVEL AS name FROM dual CONNECT BY LEVEL <= :n
```

Ограничения: один `SELECT` с именованными биндами; повторный `execute()` / `executeStreaming()`, `free()`
или `close()` соединения завершают поток. Один поток на соединение.

## REF CURSOR → RsDataBaseCursor

```php
$cur = null;
$q = $db->prepare('BEGIN OPEN :rc FOR SELECT id, name, price FROM rsdb_web_demo WHERE id <= :max_id ORDER BY id; END;');
$q->bind('rc', $cur, -1, RsDataBasePrepare::CURSOR);
$q->bindValue('max_id', 3);
$q->execute();
// $cur — объект RsDataBaseCursor: fetchRow(), fetchRows($count), fetchAllRows(), getColumnCount(), free()
foreach ($cur->fetchRows(2) as $row) { echo $row['NAME'], PHP_EOL; }
$cur->free();
```

PostgreSQL: OUT-параметр `refcursor` из PL/pgSQL-блока (`OPEN :rc FOR …` внутри `DO`) работает так же:
имя портала возвращается через текстовый OUT-канал, расширение делает `FETCH ALL FROM "<portal>"` — в той же транзакции.

## LOB кусками: fetchLobStream()

`fetchLobStream($column)` выполняет однострочный `SELECT` и возвращает `RsDataBaseLob` — ровно одна строка:
0 или несколько строк дают ошибку `bind` (иначе запись могла бы попасть не в тот LOB). PostgreSQL — колонка
`oid` большого объекта; Oracle — `CLOB` / `NCLOB` / `BLOB`. `$column` по умолчанию — первая колонка.

```php
// чтение
$lob = $db->prepare('SELECT document FROM docs WHERE id = :id')->bindValue(':id', 7)->fetchLobStream('document');
echo $lob->getSize(), " байт\n";                     // null, только если соединение потеряно
$lob->isBinary();                                    // true для BLOB / bytea
while (($chunk = $lob->read(65536)) !== null) {      // null — конец
    echo $chunk;
}
$lob->seek(0); $lob->readAll(); $lob->eof();
$lob->close();
```

```php
// запись: SELECT … FOR UPDATE внутри транзакции (Oracle CLOB)
$db->beginTransaction();
$lob = $db->prepare('SELECT document FROM docs WHERE id = :id FOR UPDATE')->bindValue(':id', 7)->fetchLobStream('document');
var_dump($lob->isWritable());                        // true — Oracle только для SELECT … FOR UPDATE (иначе false, запись дала бы ORA-22920)
$lob->write('новое содержимое');                     // возвращает число записанных байт
$lob->seek(0); echo $lob->readAll();
$lob->close();
$db->commit();
```

```php
// PostgreSQL: создать большой объект и писать в него
$db->beginTransaction();
$loid = (int) $db->prepare('SELECT lo_create(0) AS loid')->fetchRow()['LOID'];
$lob = $db->prepare('SELECT CAST(:loid AS oid) AS doc')->bindValue('loid', $loid)->fetchLobStream('doc');
$lob->write(str_repeat('Lorem ipsum ', 30000));      // ~360 КБ, кусками по 64 КБ
$lob->seek(100); $lob->read(16); $lob->getSize(); $lob->eof();
$lob->close();
// привязать к строке: UPDATE docs SET document = :loid WHERE id = :id  (document oid)
$db->rollBack();                                     // объект удалён вместе с транзакцией
```

Правила:

- Открыть можно один LOB на соединение; любой другой оператор на этом соединении (и новый `fetchLobStream()`,
  и `beginTransaction()` / `savepoint()` / `rollBackTo()` / `releaseSavepoint()` / `commit()` / `rollBack()`)
  завершает предыдущий. Сначала дочитайте/допишите LOB, потом делайте остальное.
- Поток `executeStreaming()` закрывается теми же операциями; уже выбранные строки остаются доступными, а следующий
  `fetchRow()` бросает `RsDataBaseException` «the stream was closed by another operation on this connection before all
  rows were fetched» — обрыв выборки никогда не происходит молча. Поток, дошедший до конца, возвращает `null`.
- Поток принадлежит оператору, который его открыл: после нового `executeStreaming()` на том же соединении
  `fetchRow()` старого оператора бросает «this statement's stream was replaced by another statement on this
  connection» (он никогда не читает строки чужого запроса), а `free()` старого оператора новый поток не закрывает.
- Один LOB на соединение — это ещё и **один действующий объект**: после нового `fetchLobStream()` старый объект
  `RsDataBaseLob` на любой операции отвечает «the LOB is no longer active», а не читает/пишет новый LOB.
- `write()` в LOB с `isWritable() === false` отклоняется расширением (Oracle: только `SELECT … FOR UPDATE`,
  PostgreSQL: только внутри транзакции).
- `SELECT clob_col …` без `fetchLobStream()` возвращает LOB **строкой** целиком, но не больше `lob_max_bytes`
  (16 МиБ по умолчанию); длиннее — ошибка `bind` с текстом «exceeds lob_max_bytes». Oracle CLOB / NCLOB / BLOB
  (колонки и OUT-бинды) приходят как локаторы: размер проверяется **до** чтения данных, поэтому пик памяти
  ограничен лимитом (98 МБ CLOB в обычном SELECT → отказ, +1.7 МБ RSS). Устаревшие `LONG` / `LONG RAW`
  передаются вместе со строкой. Для больших значений —
  `fetchLobStream()`.
- Единицы: `read()`/`readAll()` всегда возвращают UTF-8-байты (для BLOB — сырые байты); `seek()`, `getSize()`
  и `eof()` для Oracle `CLOB`/`NCLOB` считают **символы** (UTF-16-единицы: «Привет» — 6, «🙂» — 2), для `BLOB` и
  больших объектов PostgreSQL — байты. `read($n)` по границе символа не режет: вернёт столько целых символов,
  сколько влезает в `$n` байт.
- `readAll()` при превышении `lob_max_bytes` бросает ошибку и **возвращает позицию** туда, где она была, —
  данные не теряются, читайте дальше через `read()`. Для большого объекта PostgreSQL `seek()` за конец
  допустим: при записи промежуток заполняется нулями.
- Объект `RsDataBaseLob` — не PHP-stream: `fread()`/`stream_copy_to_stream()` к нему неприменимы; есть
  `read()`, `readAll()`, `write()`, `seek()`, `eof()`, `getSize()`, `close()`.
- В конце запроса открытые LOB и потоки закрываются автоматически.
