# Транзакции: вложенность, savepoint'ы, guard, read-only

## Autocommit нет

Расширение не делает autocommit: первый же оператор открывает транзакцию на сервере, и она живёт, пока
вы не вызовете `commit()` или `rollBack()`. Всё незакоммиченное **откатывается** при `close()` и в конце
запроса (слот возвращается в пул только «чистым»). Поэтому любое DML — внутри явной транзакции:

```php
$db = RsDataBaseConnect::getInstance('pg://u:p@127.0.0.1:5432/shop', true);
$db->beginTransaction();
$db->prepare('UPDATE counter SET value = value + 1 WHERE id = :id')->bindValue('id', 1)->execute();
$db->commit();
```

DDL — тоже: `CREATE TABLE …` без `commit()` исчезнет при `close()`.

`beginTransaction()` поверх уже открытой неявной транзакции ничего не отправляет и не теряет сделанное —
в том числе `savepoint()`, вызванный до него: `rollBackTo('sp')` достаёт до этой точки, её работа сохраняется.

**`idle in transaction`.** Транзакцию открывает и `SELECT`: пока соединение живёт (между запросами оно
в пуле — см. `persistent_timeout_s`), оно висит в `pg_stat_activity` как `idle in transaction` и держит
снапшот, блокировки и репликационную слоту. Заканчивайте чтение `commit()` / `rollBack()` так же, как DML,
и не держите соединение открытым дольше запроса.

## Вложенность

`beginTransaction()` можно вызывать повторно: уровень ≥ 2 превращается в `SAVEPOINT`, `commit()` на
вложенном уровне — в `RELEASE SAVEPOINT`, `rollBack()` — в `ROLLBACK TO SAVEPOINT`.

```php
$db->beginTransaction();                       // BEGIN (уровень 1)
$db->prepare('INSERT INTO rsdb_web_demo (id, name) VALUES (:id, :name)')->bindValue('id', 777)->bindValue('name', 'outer')->execute();
$db->beginTransaction();                       // SAVEPOINT (уровень 2)
$db->prepare('INSERT INTO rsdb_web_demo (id, name) VALUES (:id, :name)')->bindValue('id', 778)->bindValue('name', 'inner')->execute();
$db->rollBack();                               // ROLLBACK TO SAVEPOINT: 778 исчез, 777 на месте
var_dump($db->getTransactionLevel());          // 1
$db->commit();                                 // COMMIT: 777 сохранён
var_dump($db->inTransaction());                // false
```

Это позволяет писать функции, которые сами управляют транзакцией и вызывают друг друга.

## Именованные savepoint'ы

Имя — 1–63 байта на PostgreSQL (идентификатор обрезается до NAMEDATALEN − 1), 1–128 на Oracle (Oracle приводит имя к верхнему регистру: `foo` и `FOO` — один savepoint); `[A-Za-z0-9_]`; префикс `RSDB_` зарезервирован за внутренними savepoint'ами расширения
и отклоняется (иначе `commit()` освободил бы пользовательскую точку вместо внутренней). Управление savepoint'ами в SQL внутри блока
(`SAVEPOINT x`, `ROLLBACK TO [SAVEPOINT] x`, `RELEASE [SAVEPOINT] x`, включая `DO` в PostgreSQL) отклоняется на `prepare()` — используйте методы API.

Не зависят от уровня вложенности; имя — ваше.

```php
$db->beginTransaction();
$db->prepare('INSERT INTO rsdb_web_demo (id, name) VALUES (:id, :name)')->bindValue('id', 777)->bindValue('name', 'a')->execute();
$db->savepoint('sp1');
$db->prepare('INSERT INTO rsdb_web_demo (id, name) VALUES (:id, :name)')->bindValue('id', 778)->bindValue('name', 'b')->execute();
$db->savepoint('sp2');
$db->prepare('INSERT INTO rsdb_web_demo (id, name) VALUES (:id, :name)')->bindValue('id', 779)->bindValue('name', 'c')->execute();
$db->rollBackTo('sp2');                        // 779 отменён, 777 и 778 живы
$db->releaseSavepoint('sp2');                  // освободить имя (данные остаются)
$db->rollBack();                               // всё отменено
```

Правила:

- Транзакцией управляет расширение: любой оператор управления транзакцией отдельным оператором отклоняется
  на `prepare()` в любой форме — `COMMIT [WORK]`, `ROLLBACK [WORK | TO SAVEPOINT …]`, `SAVEPOINT …`,
  `RELEASE [SAVEPOINT] …`, `BEGIN [WORK | TRANSACTION | …]`, `START TRANSACTION`, `END`, `ABORT`, с комментариями
  или без. Внутри блока отклоняются `COMMIT`, `ROLLBACK` (кроме `ROLLBACK TO <savepoint>`) и `RELEASE [SAVEPOINT]`
  в любой форме и в любом регистре (`commit;`, `Commit WORK IMMEDIATE`, комментарий между словами); колонки,
  переменные и поля с именами `commit` / `release` — обычные идентификаторы — иначе `rollBack()` не смог бы отменить
  уже зафиксированное, а `rollBackTo()` ссылался бы на исчезнувший savepoint. `SAVEPOINT` и `ROLLBACK TO <savepoint>`
  внутри блока — допустимы. Невидимо и потому запрещено соглашением: управление транзакцией в динамическом SQL
  (`EXECUTE IMMEDIATE 'COMMIT'`, `DBMS_SQL`) — `getTransactionLevel()` разойдётся с сервером.
- `savepoint($name)` не меняет уровень вложенности; `rollBackTo($name)` откатывает и оставляет сам savepoint
  (его можно использовать снова), `releaseSavepoint($name)` — освобождает.
- PostgreSQL: `RELEASE SAVEPOINT` удаляет и **все savepoint, созданные после него** — в том числе savepoint
  вложенных `beginTransaction()`, их уровень закрывается (`getTransactionLevel()` падает). Oracle не имеет
  команды `RELEASE SAVEPOINT`: имя просто забывается, позднейшие savepoint остаются действующими.

## transaction(): guard с автоматическим commit / rollback

`transaction(callable $callback)` делает `beginTransaction()`, вызывает `$callback` и: при нормальном
выходе — `commit()`, при исключении — `rollBack()` и пробрасывает исключение, при возврате `false` —
`rollBack()` и возвращает `false`. Возвращает то, что вернул `$callback`. Вложенные вызовы работают через savepoint'ы.

Guard владеет своим уровнем: уровни, которые `$callback` оставил открытыми (`beginTransaction()` без
`commit()`), закрываются вместе с ним — commit при нормальном выходе, rollback при `false` / исключении.
Транзакция в сбойном состоянии (`25P02`) не коммитится, а откатывается, даже если `$callback` вернул не `false`.
Если `$callback` сам закрыл уровень guard-а (`commit()` / `rollBack()`), guard больше ничего не делает.
Ошибка rollback при исключении не подменяет исключение пользователя — пишется `E_WARNING`.

```php
try {
    $db->transaction(function () use ($db) {
        $db->prepare('UPDATE accounts SET amount = amount - :sum WHERE id = :id')->bindValue('sum', 100)->bindValue('id', 1)->execute();
        $db->prepare('UPDATE accounts SET amount = amount + :sum WHERE id = :id')->bindValue('sum', 100)->bindValue('id', 2)->execute();
        return 'переведено';
    });
} catch (RsDataBaseException $e) {
    // всё откатано; классификация — $db->getErrorInfo()
}

// внутри уже открытой транзакции: callback бросил исключение → откат только до savepoint, уровень не меняется
$db->beginTransaction();
try {
    $db->transaction(function () { throw new RuntimeException('не удалось'); });
} catch (RuntimeException $e) { /* проброшено, внешняя транзакция продолжается */ }
var_dump($db->getTransactionLevel());          // 1
$db->rollBack();
```

## Ошибка оператора внутри транзакции

| | PostgreSQL | Oracle |
| --- | --- | --- |
| упавший оператор без `statement_rollback` | транзакция переходит в состояние *aborted*: следующие операторы — `25P02`, пока не сделать `rollBack()` / `rollBackTo()` | только оператор откатан, транзакция продолжает работать |
| DSN-опция `statement_rollback` | расширение оборачивает каждый оператор в savepoint — поведение как в Oracle | — |

```php
$db->beginTransaction();
$q = $db->prepare('INSERT INTO rsdb_web_demo (id, name) VALUES (:id, :name)');   // id = 1 уже существует
$q->bindValue('id', 1)->bindValue('name', 'x');
if (!$q->execute()) {                                  // false, не исключение
    $info = $q->getErrorInfo();
    var_dump($info['kind'], $info['code'], $info['transaction_aborted']);
    // PostgreSQL: 'constraint', '23505', true  → нужен rollBack()/rollBackTo()
    // Oracle:     'constraint', 'ORA-00001', false → можно продолжать
}
$db->rollBack();
```

## Read-only соединения: access_mode=ro

DSN-опция `access_mode=ro` делает **каждую** транзакцию соединения read-only (PostgreSQL
`default_transaction_read_only=on`, Oracle `SET TRANSACTION READ ONLY` в начале каждой транзакции). Основa
для маршрутизации: код один, DSN выбирается по типу запроса.

```php
$ro = RsDataBaseConnect::getInstance('oci8://ro:p@replica:1521/ORCLPDB1?access_mode=ro', true);
$ro->beginTransaction();
$st = $ro->prepare('UPDATE rsdb_web_demo SET price = 1 WHERE id = :id');
$st->bindValue('id', 1);
var_dump($st->execute());                    // false
var_dump($st->getErrorInfo()['kind'], $st->getErrorInfo()['code']);
// PostgreSQL: 'transaction', '25006'      Oracle: 'transaction', 'ORA-01456'
$ro->rollBack();
```

## Переподключение внутри транзакции

Если соединение умерло (сервер перезапустили, сеть), расширение переподключается прозрачно при следующей
операции — но **только вне транзакции**: внутри открытой транзакции любое действие бросает
`RsDataBaseConnectionException` (данные транзакции потеряны, повторите её целиком). `execute(true)`
позволяет реконнект лишь когда транзакции нет — в том числе для соединения, уже помеченного как потерянное
после предыдущей ошибки (внутри транзакции — `rollBack()`: он сбрасывает состояние и переподключается).
`getErrorInfo()['connection_lost']` подскажет, что произошло. Оператор, подготовленный до переподключения,
простым `execute()` отказывает («no longer valid»), а `execute(true)` выполняет его на новом соединении.

## LOB и транзакции

Запись в LOB (`RsDataBaseLob::write()`) требует `SELECT … FOR UPDATE` внутри транзакции; чтение — нет.
Все операции с LOB делайте до `commit()` / `rollBack()` и закрывайте его (`close()`) до следующего оператора
на этом соединении — любой другой оператор соединения завершает открытый LOB-поток. Подробнее — в [Выборка](04-fetch-streaming).
