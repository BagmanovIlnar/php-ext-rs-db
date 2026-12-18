# Подключение, DSN, пул, INI

## DSN

```text
oci8://user:password@host:port/service:pooled        ; DRCP (пул серверных процессов Oracle)
oci8://user:password@host:port/service:dedicated      ; выделенный серверный процесс
pg://user:password@host:port/database
```

| Параметр query | Драйвер | Значение |
| --- | --- | --- |
| `connect_timeout_ms` | pg | таймаут подключения (перекрывает INI). Oracle: драйвер `oracle` не поддерживает таймаут подключения — настройте Oracle Net (`SQLNET.OUTBOUND_CONNECT_TIMEOUT` в `sqlnet.ora` или `(CONNECT_TIMEOUT=…)` в дескрипторе) |
| `call_timeout_ms` | оба | Oracle call timeout / PostgreSQL `statement_timeout` |
| `keepalive_s` | оба | интервал TCP keepalive (Oracle `expire_time` в минутах: округляется вверх, минимум 1) |
| `protocol=tcp\|tcps` | oci8 | TLS для Oracle |
| `sslmode=disable\|prefer\|require\|verify-ca\|verify-full`, `sslrootcert` | pg | TLS для PostgreSQL |
| `application_name` | pg | `application_name` |
| `statement_rollback` | pg | savepoint на оператор: упавший оператор не отменяет транзакцию (как в Oracle) |
| `column_case` | оба | регистр ключей строк результата: `upper` (по умолчанию) / `lower` / `native` |
| `access_mode=ro` | оба | каждая транзакция соединения — read-only (маршрутизация master/replica) |

Неизвестный или повторённый параметр — ошибка `RsDataBaseException` при `getInstance()`.
Спецсимволы в логине/пароле кодируются percent-encoding (`@` → `%40`, `:` → `%3A`), не-ASCII — UTF-8
(`пароль` → `%D0%BF%D0%B0%D1%80%D0%BE%D0%BB%D1%8C`). IPv6-хост — в скобках: `pg://u:p@[::1]:5432/db`.
Значения query-параметров тоже декодируются percent-encoding (`application_name=My%20App`, `sslrootcert=/path/my%20ca.pem`).
`sslmode=require` / `verify-ca` / `verify-full` не переходят на открытый текст, если сервер без TLS, — только `prefer`.

## getInstance() и getNewInstance()

```php
// один объект на DSN в рамках запроса: повторные вызовы возвращают тот же объект
$main = RsDataBaseConnect::getInstance('pg://u:p@127.0.0.1:5432/shop', true);
$same = RsDataBaseConnect::getInstance('pg://u:p@127.0.0.1:5432/shop', true);
var_dump($main === $same);                       // true

// независимая аренда к тому же DSN — своя транзакция (например, аудит в отдельной транзакции)
$audit = RsDataBaseConnect::getNewInstance('pg://u:p@127.0.0.1:5432/shop', true);

// реплика только для чтения: тот же код, другой DSN
$ro = RsDataBaseConnect::getInstance('pg://ro:p@replica:5432/shop?access_mode=ro', true);
$rows = $ro->prepare('SELECT id, name FROM organisation WHERE id = :id')->bindValue('id', 7)->fetchAllRows();

$audit->close();   // вернуть слот в пул (сделает rollback, если транзакция открыта)
```

- `true` = постоянное соединение (слот пула), `false` = новое физическое соединение на запрос. Повторный
  `getInstance()` с другим флагом для того же DSN даёт `E_WARNING`, остаётся первый флаг.
- `close()` идемпотентен; после него `isConnection()` — `false`, а `prepare()` на этом объекте бросает исключение.
- Все `getInstance()` без `beginTransaction()` и `commit()` **откатываются** при `close()` и в конце запроса —
  см. [Транзакции](03-transactions): autocommit в расширении нет.

## Модель пула

Соединения живут **внутри процесса PHP** (модель `oci_pconnect` / `pg_pconnect`), общей памяти между worker'ами нет.

- `max_connections_per_process` (INI, по умолчанию 2) — потолок одновременных соединений к одному DSN в одном
  процессе; слоты открываются лениво. Итог на сервер = `pm.max_children × значение × число разных DSN`.
- Слот, простаивавший дольше `idle_validate_ms` (60 с), проверяется перед выдачей (`ping`); мёртвый —
  переподключается прозрачно.
- Слот, простаивающий дольше `persistent_timeout_s` (0 = никогда), закрывается.
- NTS: все слоты заняты → сразу `RsDataBasePoolExhaustedException` (worker выполняет один запрос, ждать некому).
  ZTS: потоки ждут в FIFO до `pool_wait_timeout_ms` (30 с), затем `RsDataBasePoolTimeoutException`.
- При возврате в пул слот проходит `session_reset` (PostgreSQL — сброс сессии без `DEALLOCATE ALL`, Oracle
  `DBMS_SESSION.RESET_PACKAGE`). Само переиспользование выбирает код — `getInstance($dsn, true)`;
  `session_reset` отвечает только за чистку сессии (`0` — не чистить, `1` — чистить, `2` — чистить, сохраняя планы).
- Oracle не отменяет `ALTER SESSION` / NLS / `CURRENT_SCHEMA`, поэтому соединение после такого оператора
  закрывается, а не переиспользуется ([Oracle](07-oracle)).

## Диагностика соединений

```php
foreach (RsDataBaseConnect::getConnections() as $c) {
    // address (пароль ***), status, persistent, driver, idle_ms
    echo $c['address'], ' ', $c['status'], PHP_EOL;
}
var_dump(RsDataBaseConnect::getConnectionCount());          // busy + free + detached
var_dump($main->getAddress(), $main->getDriver(), $main->isPersistent(), $main->isConnection());
var_dump($main->ping());                                    // false = соединение умерло, следующая операция переподключится
print_r(RsDataBaseConnect::getParseCacheStats());           // entries, bytes, hits, misses, evictions
print_r(RsDataBaseConnect::getPoolStats());                 // счётчики пула и запросов — см. «Ошибки и диагностика»
```

## INI

Все ключи имеют префикс `rs_database_connect.`, меняются только в `php.ini` / `conf.d` (`PHP_INI_SYSTEM`).
Полная таблица с дефолтами — в [README, раздел «Настройка»](https://github.com/BagmanovIlnar/php-ext-rs-db/blob/main/README.ru.md#настройка).

```ini
extension=rs_database_connect
rs_database_connect.max_connections_per_process=2   ; на один процесс, на DSN
rs_database_connect.pool_wait_timeout_ms=30000      ; ZTS
rs_database_connect.idle_validate_ms=60000
rs_database_connect.session_reset=1                 ; 0..2, см. выше
rs_database_connect.call_timeout_ms=0               ; statement_timeout / call timeout по умолчанию
rs_database_connect.lob_max_bytes=16777216          ; LOB целиком в строку — до 16 MiБ
rs_database_connect.stmt_cache_size=20              ; серверный кеш операторов
```

Неверное значение (отрицательное, `max_connections_per_process=0`, неизвестный `session_reset`) — расширение
не загрузится, причина пишется в stderr (`php-fpm.log`).

## fork()

На NTS дочерний процесс после `pcntl_fork()` при первом обращении переподключается сам; транзакция, начатая
до fork, в дочернем процессе продолжаться не может — `RsDataBaseConnectionException`. ZTS + fork не
поддерживается (как и в самом PHP).
