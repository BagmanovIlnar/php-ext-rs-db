**rs_database_connect** — синхронное расширение PHP 8.2–8.6 (Rust) для Oracle и PostgreSQL: пул постоянных соединений в процессе, именованные bind-параметры (включая OUT), вложенные транзакции со savepoint'ами, потоковое чтение больших выборок и LOB, классифицированные ошибки.

- [Установка, настройка, API — README (рус.)](https://github.com/BagmanovIlnar/php-ext-rs-db/blob/main/README.ru.md) · [README (en)](https://github.com/BagmanovIlnar/php-ext-rs-db/blob/main/README.md)
- [Стаб для IDE (автодополнение)](https://github.com/BagmanovIlnar/php-ext-rs-db/blob/main/stubs/rs_database_connect.stub.php)
- [Плейграунд: все примеры запускаются в один клик](08-playground-tests)

| Класс | Роль |
| --- | --- |
| `RsDataBaseConnect` | аренда соединения из пула (`getInstance()`), транзакции и savepoint'ы, статистика, ошибки |
| `RsDataBasePrepare` | SQL, bind-параметры, `execute()` / `executeStreaming()`, выборка, `fetchLobStream()` |
| `RsDataBaseBind` | один bind-параметр (`createBind()` — fluent-альтернатива `bind()` / `bindValue()`) |
| `RsDataBaseCursor` | результат OUT-параметра `REF CURSOR` / `refcursor` |
| `RsDataBaseLob` | чтение / запись кусками LOB Oracle и больших объектов PostgreSQL |
| `RsDataBaseException` ← `RsDataBaseConnectionException`, `RsDataBasePoolExhaustedException`, `RsDataBasePoolTimeoutException` | ошибки; `getErrorInfo()` — `kind`, `code`, `retryable`, `connection_lost`, `transaction_aborted` |

## Содержание

1. [Подключение, DSN, пул, INI](01-connection-dsn)
2. [Bind-параметры: IN, OUT, массивы, коллекции, LOB, курсоры](02-binds)
3. [Транзакции: вложенность, savepoint'ы, guard, read-only](03-transactions)
4. [Выборка: fetch, стриминг, курсоры, LOB](04-fetch-streaming)
5. [Ошибки и диагностика](05-errors-diagnostics)
6. [PostgreSQL: типы и особенности](06-postgresql)
7. [Oracle: типы и особенности](07-oracle)
8. [Плейграунд и тесты](08-playground-tests)

## Демонстрационные данные

Примеры используют таблицу `rsdb_web_demo`, которую плейграунд создаёт сам:

| PostgreSQL | Oracle |
| --- | --- |
| `id int PRIMARY KEY, name text NOT NULL, price numeric(10,2), active boolean NOT NULL DEFAULT true, tags text[], created timestamptz DEFAULT now()` | `id NUMBER PRIMARY KEY, name VARCHAR2(100) NOT NULL, price NUMBER(10,2), active NUMBER(1) DEFAULT 1, created DATE DEFAULT SYSDATE` |
| 5 строк: `(i, 'name ' \|\| i, i * 1.5, i % 2 = 1, ['t' \|\| i, 'common'])` | 5 строк: `(i, 'name ' \|\| i, i * 1.5, MOD(i, 2))` |
| — | тип `RSDB_NUM_TAB_T AS TABLE OF NUMBER` (для COLLECTION) |

DSN из примеров: `pg://rsdb:rsdb@postgres:5432/rsdb_test`, `oci8://rsdb:rsdb@oracle:1521/FREEPDB1:dedicated`.

Любой пример можно повторить локально: [плейграунд](08-playground-tests) показывает тот же запрос в виде PHP-кода и даёт выполнить его, не пиша ничего.
