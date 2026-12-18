# rs_database_connect

**[English](README.md) · [Русский](README.ru.md)**

Синхронное расширение PHP 8.1–8.6 (Rust, `ext-php-rs`) для **Oracle** и **PostgreSQL**:
пул постоянных соединений внутри процесса PHP, именованные bind-параметры, вложенные транзакции
с savepoint'ами, потоковое чтение больших выборок и LOB, классифицированные ошибки — без фоновых
потоков и без зависимости от какого-либо фреймворка.

| Класс | Назначение |
| --- | --- |
| `RsDataBaseConnect` | Аренда соединения из пула процесса (`getInstance()`), транзакции и savepoint'ы, статистика пула, информация об ошибках |
| `RsDataBasePrepare` | SQL, bind-параметры, `execute()` / `executeStreaming()`, выборка, потоковое чтение LOB (`fetchLobStream()`) |
| `RsDataBaseBind` | Один bind-параметр, создаётся через `createBind()` (fluent-альтернатива `bind()` / `bindValue()`) |
| `RsDataBaseCursor` | Результат OUT-параметра типа `REF CURSOR` / `refcursor` |
| `RsDataBaseLob` | Чтение / запись кусками больших объектов PostgreSQL и `CLOB` / `NCLOB` / `BLOB` Oracle |
| `RsDataBaseException` ← `RsDataBaseConnectionException`, `RsDataBasePoolExhaustedException`, `RsDataBasePoolTimeoutException` | Ошибки; `getErrorInfo()` возвращает классификацию (`kind`, `code`, `retryable`, `connection_lost`, `transaction_aborted`) |

API повторяет возможности слоя `DataBase/Query` из Kernel, не завися от классов Kernel.
Стабы для IDE: [`stubs/rs_database_connect.stub.php`](stubs/rs_database_connect.stub.php).
План проектирования: [`RS_DATABASE_CONNECT_PLAN_RUST_HEARTBEAT.md`](RS_DATABASE_CONNECT_PLAN_RUST_HEARTBEAT.md).
Подробные запускаемые примеры (подключение, бинды, транзакции, стриминг, ошибки, особенности каждой СУБД) —
в [вики репозитория](https://github.com/BagmanovIlnar/php-ext-rs-db/wiki) (исходники: [`wiki/`](wiki/)).

## Возможности

- Именованные bind-параметры (`:id` / `id`): IN по значению, IN/OUT по ссылке, `REF CURSOR`, массивы (PostgreSQL) и коллекции (Oracle)
- Лексический разбор SQL (не регулярные выражения) с кешем разбора; блоки PL/SQL и анонимные блоки PostgreSQL с OUT-параметрами
- Пул постоянных соединений **в каждом процессе PHP** (модель `oci_pconnect` / `pg_pconnect`): ленивый рост, проверка простаивающих, прозрачный реконнект, FIFO-ожидание на ZTS
- Вложенные транзакции через savepoint'ы; по-операторные savepoint'ы PostgreSQL для изоляции ошибок «как в Oracle»; обёртка `transaction()` с автоматическим commit / rollback
- `executeStreaming()`: большие выборки читаются с сервера пачками; LOB читаются и пишутся кусками
- Соединения `access_mode=ro` (только чтение) — основа для маршрутизации мастер/реплика
- Классифицированные ошибки и счётчики на процесс (`getPoolStats()`, `phpinfo()`)
- Пароль никогда не попадает в диагностику (`***` в адресах и сообщениях)
- Безопасен при `fork()` на NTS (дочерний процесс переподключается); паники внутри расширения не роняют запрос

## Требования

| Компонент | Комментарий |
| --- | --- |
| PHP | 8.1–8.6, **NTS** и **ZTS** (разные бинарники; сверяйте с `php -i` → *Thread Safety*) |
| Rust | **1.95+** (CI и релизы собираются на stable) — только для сборки из исходников |
| OpenSSL | Рантайм-зависимость для TLS к PostgreSQL (`libssl` / `libcrypto`) |
| Oracle Instant Client | Рантайм-зависимость для DSN `oci8://` (`libclntsh` подгружается через ODPI-C); для *загрузки* расширения не нужен |
| clang / libclang | Только на этапе сборки (`bindgen` читает заголовки PHP) |

PHP 7.3–8.0 не поддерживается: слой привязки — `ext-php-rs`, ему нужен PHP 8.1 или новее (`src/php` написан на его API).

## Установка

### 1. Готовые бинарники (рекомендуется)

GitHub Releases (`v*`) содержат архивы для каждого минорного PHP, NTS и ZTS, оба драйвера в одном бинарнике:

- Linux / macOS: `rs_database_connect-<ver>-<os>-<arch>-php<x.y>-{nts|zts}.tar.gz` (`os` = `linux` | `macos`, `arch` = `x86_64` | `aarch64`)
- Windows: `rs_database_connect-<ver>-windows-x86_64-php<x.y>-{nts|zts}.zip`

В архиве: `rs_database_connect.so` / `.dylib` / `.dll` (Windows: дополнительно `php_rs_database_connect.dll`), `rs_database_connect.ini`
(Windows: `php.ini.snippet`), стаб для IDE, `DEPS.txt` (динамические зависимости), `INSTALL.txt`; рядом лежит `<архив>.sha256`.

```bash
# 1. Выберите архив под свой PHP: версия и thread safety должны совпадать точно
php -i | grep -E "^PHP Version|Thread Safety|extension_dir"
# PHP Version => 8.3.14   Thread Safety => disabled   →  php8.3-nts   (enabled → php8.3-zts)

# 2. Linux: скопируйте бинарник в extension_dir (PHP на всех Unix ищет <имя>.so)
tar -xzf rs_database_connect-v*-linux-x86_64-php8.3-nts.tar.gz
sudo install rs_database_connect/rs_database_connect.so "$(php-config --extension-dir)/rs_database_connect.so"

# 2. macOS: в архиве .dylib, кладём его под именем .so
sudo install rs_database_connect/rs_database_connect.dylib "$(php-config --extension-dir)/rs_database_connect.so"

# 2. Windows: распакуйте php_rs_database_connect.dll в extension_dir (C:\php\ext)
#    и подключите как extension=rs_database_connect (PHP сам добавит php_ и .dll)

# 3. Включите: положите INI-сниппет в каталог сканирования (или в php.ini), например /etc/php/8.3/fpm/conf.d/rs_database_connect.ini
cat rs_database_connect/rs_database_connect.ini

# 4. Только для Oracle: установите Instant Client и сделайте libclntsh доступным
#    Linux: LD_LIBRARY_PATH или ldconfig; macOS: DYLD_LIBRARY_PATH или ~/lib; Windows: PATH

# 5. Перезапустите SAPI (php-fpm) и проверьте
php -m | grep rs_database_connect
php -r 'var_dump(extension_loaded("rs_database_connect"), class_exists("RsDataBaseConnect"));'
```

Несовпадающая пара (например, NTS-сборка в ZTS-PHP) отклоняется PHP с сообщением
`Module compiled with build ID=API20230829,NTS` против `...ZTS` либо с `undefined symbol` — возьмите другой архив.

### 2. Сборка из исходников

Нужны заголовки PHP (`php-config`), Rust ≥ 1.95, `libclang`, `pkg-config` и dev-файлы OpenSSL
(`apt install php-dev clang libclang-dev pkg-config libssl-dev`, на macOS `brew install php rustup openssl`).

```bash
git clone https://github.com/BagmanovIlnar/php-ext-rs-db && cd php-ext-rs-db
export PHP_CONFIG="$(which php-config)"        # именно php-config целевого PHP
cargo build --release                          # features по умолчанию = postgres + oracle
# явно: cargo build --release --features postgres,oracle   (можно и каждый драйвер отдельно)
# несколько LLVM? держите libclang и `clang` одной версии:
#   eval "$(scripts/pin-clang.sh)"
```

Результат: Linux `target/release/librs_database_connect.so`, macOS `librs_database_connect.dylib`,
Windows `rs_database_connect.dll` — устанавливается как в шаге 2 выше.

`scripts/build.sh` делает весь конвейер релизов (сборка → проверка загрузки → список зависимостей → архив + SHA-256):
`PHP_VERSION=8.3 PHP_TS=nts TARGET_OS=linux TARGET_ARCH=x86_64 DATABASE_FEATURES=postgres,oracle scripts/build.sh`.

### 3. Docker (ничего не нужно устанавливать)

```bash
docker/web/up.sh        # nginx + php-fpm 8.1–8.6, NTS и ZTS, тестовая страница с запускаемыми примерами:
                        #   http://localhost:8085/php8_3/   (… /php8_2/ … /php8_6/, ZTS: /php8_3_zts/)
cd docker/test && ./run.sh   # PostgreSQL 16 + Oracle 23ai Free + весь набор тестов
```

## Настройка

Все настройки — `PHP_INI_SYSTEM`: `php.ini` или файл в каталоге сканирования, через `ini_set()` не меняются.
Недопустимые значения (отрицательные, неизвестный режим, `max_connections_per_process=0`) прерывают старт PHP с `PHP Startup: rs_database_connect: …` (`E_CORE_ERROR`): PHP и php-fpm не запускаются, вместо «наполовину загруженного» расширения, которое есть в `php -m`, но без классов.

| INI (`rs_database_connect.`) | По умолчанию | Значение |
| --- | --- | --- |
| `max_connections_per_process` | `2` | Максимум одновременных **persistent**-соединений к одному DSN **в одном процессе PHP** (≥ 1; непостоянные соединения не пулируются и здесь не учитываются). Это потолок, а не заранее открытые соединения: они открываются лениво. Итог на сервер = `pm.max_children × это значение × число разных DSN`. |
| `pool_wait_timeout_ms` | `30000` | Только ZTS: когда все слоты DSN заняты, потоки ждут в FIFO не дольше этого, затем `RsDataBasePoolTimeoutException`. NTS падает сразу с `RsDataBasePoolExhaustedException` (один запрос за раз — ожидание привело бы к deadlock). `0` = падать сразу. |
| `idle_validate_ms` | `60000` | Слот, простаивавший дольше, перед выдачей проверяется (`ping`); мёртвое соединение переподключается прозрачно. `0` — без проверки. |
| `persistent_timeout_s` | `0` | Слот, простаивавший дольше, закрывается (проверяется при обращении к пулу и при завершении запроса). `0` = никогда (как `oci8.persistent_timeout=-1`). |
| `connect_timeout_ms` | `10000` | Таймаут подключения; параметр DSN `connect_timeout_ms` перекрывает его для конкретного DSN. |
| `call_timeout_ms` | `0` | Таймаут выполнения: Oracle *call timeout*, PostgreSQL `statement_timeout`. `0` = без ограничения; перекрывается параметром DSN. |
| `session_reset` | `1` | Чистить ли сессию перед повторной выдачей соединения из пула (см. ниже). |
| `parse_cache_entries` | `512` | Кеш разбора: максимум закешированных SQL; `0` выключает кеш (каждый оператор разбирается заново). |
| `parse_cache_max_bytes` | `4194304` | Мягкий лимит памяти кеша разбора (4 МиБ); `0` = без лимита. |
| `parse_cache_max_sql_bytes` | `65536` | SQL длиннее этого разбирается, но не кешируется. |
| `lob_max_bytes` | `16777216` | Максимум байт при чтении `CLOB` / `BLOB` / большого объекта **целиком** в строку (16 МиБ). Для больших значений — `fetchLobStream()` и `read()` кусками. Oracle CLOB / NCLOB / BLOB (колонки и OUT-биныды) проверяются по локатору **до** чтения данных — лимит ограничивает и память; устаревшие `LONG` / `LONG RAW` и PostgreSQL `bytea` передаются вместе со строкой независимо от лимита. |
| `stmt_cache_size` | `20` | Записи серверного кеша операторов на соединение (ODPI-C для Oracle, prepared statements для PostgreSQL). `0` выключает повторное использование (на сервере ничего не копится: statement, покинувший кеш, освобождается сразу). |

Рекомендуемый INI для продакшена:

```ini
extension=rs_database_connect
zend.exception_ignore_args=On            ; аргументы (DSN с паролем) не попадают в stack trace
rs_database_connect.max_connections_per_process=2
rs_database_connect.pool_wait_timeout_ms=30000
rs_database_connect.idle_validate_ms=60000
rs_database_connect.session_reset=1
rs_database_connect.lob_max_bytes=16777216
rs_database_connect.stmt_cache_size=20
```

Расчёт нагрузки: пул php-fpm с `pm.max_children=20` и `max_connections_per_process=2` может открыть
до 40 соединений на DSN; на практике около 20, потому что worker обрабатывает один запрос за раз.
Подгоняйте `max_connections` PostgreSQL и `PROCESSES`/`SESSIONS` Oracle под эту цифру.

Судьбу соединения решают два независимых переключателя:

| Переключатель | Что решает | Значения |
| --- | --- | --- |
| Код: `getInstance($dsn, $persistent)` | переиспользовать или закрыть | `true` — соединение возвращается в пул и берётся следующим запросом; `false` — физически закрывается при `close()` / конце запроса |
| INI: `session_reset` | чистить ли сессию перед повторной выдачей соединения из пула | `0`, `1`, `2` ниже; при `persistent=false` не действует — соединение всё равно закрывается, чистить нечего |

Режимы `session_reset` (незакрытая транзакция откатывается всегда, до сброса):

| Значение | Чистит сессию на сервере? | PostgreSQL | Oracle |
| --- | --- | --- | --- |
| `0` | нет | ничего — для PgBouncer в transaction-режиме или когда каждый запрос сам задаёт своё состояние | ничего |
| `1` (по умолчанию) | да | операторы режима `2` плюс `DISCARD PLANS`; собственные prepared statements расширения удаляются | `DBMS_SESSION.RESET_PACKAGE` (состояние PL/SQL-пакетов) + очистка MODULE / ACTION / CLIENT_INFO (`DBMS_APPLICATION_INFO`) + удаление строк сессионных глобальных временных таблиц схемы (`ON COMMIT PRESERVE ROWS`) — они переживают `ROLLBACK` и иначе читались бы следующим lease; про `ALTER SESSION` — ниже |
| `2` | да, но prepared statements остаются | `SET SESSION AUTHORIZATION DEFAULT; RESET ALL; CLOSE ALL; UNLISTEN *; pg_advisory_unlock_all(); DISCARD TEMP; DISCARD SEQUENCES` | как `1` |

Никогда `DEALLOCATE ALL` (PostgreSQL): он удалил бы и prepared statements, которые клиентская библиотека
сделала для своих запросов о типах (enum / composite / range), — следующая такая колонка падала бы с
`prepared statement "__sN" does not exist`. По той же причине пользовательский `PREPARE` помечает соединение
«грязным»: при возврате оно закрывается, а не переиспользуется.

Если сам сброс не удался, соединение закрывается, а не возвращается в пул (`resets_failed`).

**Oracle: `ALTER SESSION` в режимах `1` и `2`.** `RESET_PACKAGE` не отменяет `ALTER SESSION` / `SET ROLE`,
поэтому соединение, которое их выполняло, не переиспользуется:

| Шаг | Что происходит |
| --- | --- |
| внутри запроса | `ALTER SESSION …`, `SET ROLE …` — отдельным оператором или внутри блока (`EXECUTE IMMEDIATE 'ALTER SESSION …'`, `DBMS_SESSION.SET_*`) — выполняется как обычно; соединение помечается и работает до конца запроса |
| `close()` / конец запроса | `ROLLBACK`, затем это соединение **физически закрывается** вместо возврата в пул (`getPoolStats()['dirty_sessions_closed']`) |

`SET CONSTRAINT …` действует только до конца транзакции на обоих драйверах и ничего не помечает; в PostgreSQL
`SET ROLE` отменяется сбросом — соединение тоже остаётся в пуле.
| следующий `getInstance(…, true)` | слот пуст → новое подключение с чистой сессией; дальше оно живёт в пуле как обычное |

Один `ALTER SESSION` = один reconnect, платит его следующий запрос; соединения без таких операторов
переиспользуются и никогда не переподключаются. Не отслеживается: `DBMS_APPLICATION_INFO`, оператор, текст
которого целиком берётся из переменной или таблицы, — такое состояние устанавливайте в начале каждого запроса.

**SAPI:** NTS (php-fpm, CLI) и ZTS (Apache `worker`/`event` с `mod_php`, CLI с `parallel`) требуют
свой бинарник; архивы NTS / ZTS не взаимозаменяемы. Один бинарник на минорный релиз PHP: Zend module API
меняется с каждым минорным (`ZEND_MODULE_API_NO`: 8.1 → 20210902, 8.2 → 20220829, 8.3 → 20230831, 8.4 → 20240924,
8.5 → 20250925, 8.6 → 20261112), а `ext-php-rs` генерирует привязки по установленным заголовкам PHP.

**Рантайм:** OpenSSL для TLS к PostgreSQL; Oracle Instant Client в `LD_LIBRARY_PATH` / `DYLD_LIBRARY_PATH` / `PATH` для OCI.

## DSN

```text
oci8://user:password@host:port/service:pooled        ; DRCP
oci8://user:password@host:port/service:dedicated      ; выделенный серверный процесс
pg://user:password@host:port/database
```

| Параметр query | Драйвер | Значение |
| --- | --- | --- |
| `connect_timeout_ms` | оба | Таймаут подключения (перекрывает INI). `0` — без таймаута (правило libpq). При `sslmode=prefer` TLS-попытка и повтор без TLS делят один дедлайн. Oracle: передаётся как Easy Connect Plus `?connect_timeout=` в секундах (Oracle Client 19c+; старый клиент отклоняет строку подключения — альтернатива `SQLNET.OUTBOUND_CONNECT_TIMEOUT` в Oracle Net) |
| `call_timeout_ms` | оба | Oracle call timeout / PostgreSQL `statement_timeout` |
| `keepalive_s` | оба | Интервал TCP keepalive (Oracle `expire_time` в минутах: округляется вверх, минимум 1). PostgreSQL: `0` выключает keepalive |
| `protocol=tcp\|tcps` | oci8 | TLS для Oracle |
| `sslmode=disable\|prefer\|require\|verify-ca\|verify-full`, `sslrootcert` | pg | TLS для PostgreSQL |
| `application_name` | pg | `application_name` |
| `statement_rollback` | pg | Savepoint на оператор: упавший оператор (включая потоковый SELECT и операции LOB) не отменяет транзакцию (поведение как в Oracle) |
| `column_case` | оба | Регистр имён колонок в строках результата: `upper` (по умолчанию, как в Oracle) / `lower` (как в PostgreSQL) / `native` (как возвращает сервер). Строка — ассоциативный массив: две колонки с одним именем (`SELECT a, a`, join без алиасов) оставляют последнюю — давайте алиасы |
| `access_mode=ro` | оба | Все транзакции на соединении — только чтение: PostgreSQL `default_transaction_read_only=on`, Oracle `SET TRANSACTION READ ONLY`; LOB открываются только на чтение (`isWritable() === false`, `write()` отклоняется); выбирая DSN per request, можно маршрутизировать мастер/реплику. Это не защита: в Oracle приложение снимает её DML вне транзакции (в PostgreSQL каждая транзакция соединения открывается как `BEGIN READ ONLY`, поэтому ни `SET default_transaction_read_only = off`, ни что-либо ещё в сессии не открывает запись); для защиты нужна роль БД без прав записи |

Неизвестные или повторяющиеся параметры — ошибка. Значения параметров декодируются percent-encoding, как пользователь / пароль
(`@` → `%40`, `:` → `%3A`, пробел → `%20`: `application_name=My%20App`, `sslrootcert=/path/my%20ca.pem`); не-ASCII — UTF-8 в percent-encoding
(`пароль` → `%D0%BF...`). IPv6-хост — в скобках: `pg://u:p@[::1]:5432/db`, `oci8://u:p@[::1]:1521/service`.
`sslmode=require` / `verify-ca` / `verify-full` никогда не переходят на открытый текст: сервер без TLS — ошибка соединения
(откатывается на открытый текст только `prefer`).
IPv6-хост — в скобках: `pg://u:p@[::1]:5432/db`.

## Быстрый пример

```php
$db = RsDataBaseConnect::getInstance('pg://DEV:secret@127.0.0.1:5432/DEV', true);   // true = постоянное (из пула)

$q = $db->prepare('SELECT id, name FROM organisation WHERE active = :active');
$q->bindValue('active', true, -1, RsDataBasePrepare::BOOLEAN);

if (!$q->execute()) {
    throw new RsDataBaseException($q->getErrorMessage());
}

foreach ($q->fetchAllRows() as $row) { /* ... */ }
$db->close();   // вернуть соединение в пул
```

```php
// Блок PL/SQL с OUT-параметрами (анонимные блоки PostgreSQL работают так же)
$db->beginTransaction();
$msg = '';                                           // OUT: значение появится после execute()
$q = $db->prepare('BEGIN :msg := upper(:src); END;');
$q->bind('src', $src = 'hello');                     // IN/OUT-параметры связываются по ссылке через bind()
$q->bind('msg', $msg, 200, RsDataBasePrepare::STRING);   // 200 = размер буфера OUT (setSize())
$q->execute();
echo $msg;                                           // HELLO
$db->rollBack();
```

## Автодополнение в IDE (PhpStorm, VS Code, Zed, phpactor, …)

Ни одна IDE не знает это расширение «из коробки». API описано обычным PHP-стабом с полными docblock'ами —
[`stubs/rs_database_connect.stub.php`](stubs/rs_database_connect.stub.php) (он же есть в каждом архиве релиза):
объявления классов, методов и констант с пустыми телами. IDE, которой ничего не известно о расширении, берёт из него
классы, сигнатуры, имена параметров, `@return` / `@throws` — без каких-либо настроек самой IDE:

1. **Composer — ничего не нужно делать в каждом проекте.** Репозиторий — это Composer-пакет, единственное содержимое
   которого стаб (без `autoload`, в рантайме ничего не подгружается); папку `vendor/` индексирует любая IDE:
   ```bash
   composer require --dev bagmanovilnar/php-ext-rs-db
   # пока пакета нет на Packagist:
   # composer config repositories.php-ext-rs-db vcs https://github.com/BagmanovIlnar/php-ext-rs-db
   ```
2. **Скопировать файл** в проект (например, в папку `ide/`): `*.stub.php` подпадает под тип файла `*.php`,
   поэтому PhpStorm, VS Code + Intelephense, Zed и phpactor индексируют его как PHP.
3. **Никогда не `require`/не автозагружайте стаб в рантайме** — классы объявляет расширение; стаб нужен только
   редактору (поэтому у пакета пустой `autoload`).

PHPStan / Psalm: `stubFiles: - vendor/bagmanovilnar/php-ext-rs-db/stubs/rs_database_connect.stub.php` в
`phpstan.neon` / `psalm.xml`.

Стаб не может «разъехаться» с расширением: `tests/phpt/007_stub_sync.phpt` сравнивает его с живыми классами
(методы, имена и значения по умолчанию параметров, передачу по ссылке, статичность, константы, `final`, родителей)
и валит набор тестов при любом расхождении.

## Диагностика, ошибки, транзакции

```php
$db = RsDataBaseConnect::getInstance('pg://u:p@127.0.0.1:5432/db');

// guard-транзакция: commit при нормальном выходе, rollBack() при исключении (оно пробрасывается дальше) или при `false`;
// все уровни, оставленные открытыми внутри callback (beginTransaction() без commit()), закрываются вместе с ним
$db->transaction(function () use ($db) { $db->prepare('UPDATE t SET a = 1')->execute(); });

// именованные savepoint'ы (не зависят от уровня вложенности beginTransaction())
$db->beginTransaction(); $db->savepoint('sp1'); $db->rollBackTo('sp1'); $db->releaseSavepoint('sp1'); $db->commit();

// классифицированные ошибки: kind (connection|authentication|timeout|transaction|constraint|syntax|bind|type_conversion|sql|internal),
// code (SQLSTATE / ORA-xxxxx), retryable, connection_lost, transaction_aborted — не нужно парсить текст
try { $db->prepare('INSERT INTO t VALUES (1)')->execute(); }
catch (RsDataBaseException $e) { var_dump($db->getErrorInfo()); }

// счётчики на процесс (подключения, реконнекты, неудачные rollback/reset, удалённые слоты, ожидания, таймауты, запросы, строки, время)
print_r(RsDataBaseConnect::getPoolStats());   // также в phpinfo(); RsDataBaseConnect::resetPoolStats() обнуляет
```

Паники внутри расширения сообщаются как `Internal error (panic)`; в stderr (лог php-fpm) попадает только **место** паники, не текст исключения. Само сообщение паники может содержать SQL, значения биндов или DSN, поэтому пишется в лог лишь при переменной окружения `RSDB_PANIC_VERBOSE=1`. Паника внутри операции драйвера закрывает это соединение вместо возврата в пул.

## Большие выборки и LOB

```php
// Потоковый SELECT: строки забираются с сервера пачками по мере выборки,
// миллион строк никогда не лежит в памяти целиком.
$q = $db->prepare('SELECT id, body FROM big_table WHERE id > :from');
$q->bindValue(':from', 0);
$q->executeStreaming(1000);                  // размер пачки
while (($row = $q->fetchRow()) !== null) { process($row); }
// fetchRows($n) и fetchAllRows() продолжают чтение через границы пачек;
// free(), повторный execute или закрытие соединения завершают поток.
// PostgreSQL: если поток не дочитан, остаток строк сначала читается с сервера
// (~3,5 с на миллион строк); Oracle останавливается сразу. Для «первой подходящей
// строки» используйте LIMIT / курсор.

// LOB кусками: большие объекты PostgreSQL (колонки oid), Oracle CLOB / NCLOB / BLOB.
// Запись — в транзакции через SELECT ... FOR UPDATE.
$lob = $db->prepare('SELECT document FROM docs WHERE id = :id')->bindValue(':id', 7)->fetchLobStream('document');
while (($chunk = $lob->read(65536)) !== null) { echo $chunk; }   // null в конце
$lob->getSize(); $lob->eof(); $lob->seek(0); $lob->readAll(); $lob->write($data); $lob->close();
```

Коллекции Oracle связываются нативно как nested table / VARRAY, когда `setTdo()` / аргумент `tdo` называет объектный тип Oracle
(например `'RSDB.NUMBER_TAB_T'`); только устаревшие метки `D_CL_ID` / `D_CL_STR` остаются списком VARCHAR2 через запятую (целые, строки и NULL — остальное ошибка бинда). Любое другое `tdo` должно называть существующий тип-коллекцию: опечатка или тип без прав — ошибка бинда, а не список через запятую.
`TABLE(:ids)` работает в SQL; OUT / IN OUT коллекции не поддерживаются crate `oracle`.
В PostgreSQL нет TDO: там `COLLECTION` — синоним `ARRAY` (`$tdo` игнорируется), тип элементов задаёт контекст SQL — `id = ANY(:ids)`, `:ids::bigint[]`. В блоке `DO` тип массива берётся из значений PHP: все элементы `int` → `bigint[]`, иначе `text[]` (для остальных типов приводите в блоке); содержимое строк не анализируется — `'007'` остаётся строкой.

## Тесты

Самодостаточные (нужен только Docker; поднимают PostgreSQL 16 + Oracle 23ai Free + весь набор):

```bash
cd docker/test
./run.sh          # unit + smoke (pg, oci8) + monkey (случайные последовательности вызовов) + PHPT против обеих СУБД
# утечки памяти (valgrind, Zend allocator выключен): падает на definitely-lost блоках расширения
docker compose run --rm --no-deps -T test bash docker/test/leak-check.sh
# ZTS: PHP --enable-zts из исходников + потоки `parallel` — 30 потоков на пул из 4 слотов (FIFO-
# ожидание, без исчерпания), несколько DSN, смерть потока в транзакции, реконнект после kill сервера,
# таймауты ожидания, набор PHPT (образ собирается из исходников, первый раз ~10 мин):
docker compose up -d postgres
docker compose run --rm --no-deps -T test-zts bash docker/zts/stress.sh
```

Без Docker (нужны локальные PHP + Rust):

```bash
cargo test --workspace --all-features        # unit + устойчивость (fuzz-подобные тесты DSN/токенизатора)
# PHPT (нужен собранный extension + DSN в env):
# RSDB_DSN='pg://…' php run-tests.php -n -d extension=/path/to/librs_database_connect.so tests/phpt
```

Подробности: [`docker/test/README.md`](docker/test/README.md).

### Правила для каждого изменения

1. Каждое изменение — фикс, доработка, рефакторинг — проходит весь набор, а не только тесты
   изменённых файлов: `fmt`, `clippy -D warnings`, unit-тесты, `smoke_pg`, `smoke_oracle`, PHPT;
   плюс ZTS-стресс и valgrind, если затронуты pool, время жизни LOB/потоков или завершение запроса
   (минимум — `cd docker/test && ./run.sh`).
2. Каждый исправленный дефект получает регрессионный тест, который падает на старом коде и проходит
   на новом; тело коммита называет этот тест.
3. Каждое новое поведение, метод, INI-ключ или опция DSN приходит с тестами в том же коммите:
   нормальный путь, путь отказа и границу диапазона (0, максимум, за пределом).
4. Тесты детерминированы: без случайных sleep, без опоры на строки или настройки, оставшиеся от
   прошлого прогона — они должны проходить на только что созданной базе (`RSDB_DSN=…/rsdb_fresh`).
5. Тест не удаляется и не ослабляется потому, что он мешает изменению. Изменение публичного
   контракта обновляет тест, stub (его синхронность проверяет `007_stub_sync.phpt`) и документацию
   вместе — и говорит об этом в коммите.

## Docker / CI

- `docker/test/` — тестовое окружение одной командой: контейнеры PostgreSQL + Oracle и тестовый образ
- `docker/web/` — playground на nginx + php-fpm: PHP 8.1–8.6, NTS **и** ZTS, одна тестовая страница везде,
  с запускаемыми примерами запросов (правьте SQL и bind-параметры, жмите кнопку; карточка показывает тот же
  запрос в виде PHP-кода; `docker/web/public/examples.php`)
  (`docker/web/up.sh` → http://localhost:8085/php8_3/, ZTS: `/php8_3_zts/`)
- `docker/zts/` — тестовый образ ZTS (`Dockerfile` + `stress.sh`)
- `scripts/build.sh` — единый скрипт сборки/упаковки для CI и релизов (`PHP_VERSION`, `PHP_TS`, `TARGET_OS`, `TARGET_ARCH`, `DATABASE_FEATURES`): сборка → проверка загрузки в PHP → список зависимостей через `ldd`/`otool -L` (`DEPS.txt`) → архив + SHA-256
- `.github/workflows/ci.yml` — `fmt`, `clippy -D warnings`, `cargo test --workspace`, комбинации features (postgres / oracle / оба / без); сборка под PHP 8.1+8.6 × NTS/ZTS × Linux/macOS/Windows; smoke PostgreSQL; **docker-стек Oracle + PostgreSQL** (как `run.sh`) с проверкой утечек под valgrind; **ZTS-стресс** (PHP ZTS из исходников, 30 потоков, PHPT под ZTS)
- `.github/workflows/nightly.yml` — полный docker-стек, ZTS-стресс и проверка утечек под valgrind (`docker/test/leak-check.sh`) по расписанию
- `.github/workflows/release.yml` — полная матрица 8.1–8.6 через `scripts/build.sh`

## Поддерживаемые типы PostgreSQL

| Тип PostgreSQL | Значение в PHP |
| --- | --- |
| `bool` | `bool` |
| `smallint`/`int`/`bigint`/`oid` | `int` |
| `real`/`double precision` | `float` |
| `numeric` | `string` (точный текст, без потери точности) |
| `text`/`varchar`/`bpchar`/`name`/`"char"`/`json`/`jsonb` | `string` |
| `bytea` | `string` (сырые байты) |
| `uuid` | `string` |
| `date` | `string` `YYYY-MM-DD`; `infinity` / `-infinity` как есть; даты до н. э. — астрономическая нумерация ISO 8601 без суффикса (`0044-03-15 BC` → `-043-03-15`) |
| `timestamp` | `string` `YYYY-MM-DD HH:MM:SS[.ffffff]` (часовой пояс сервера, без зоны); `infinity` / `-infinity` как есть |
| `timestamptz` | `string` `YYYY-MM-DDTHH:MM:SS[.ffffff]+00:00` (всегда UTC: бинарный формат — UTC) |
| `time` | `string` `HH:MM:SS[.ffffff]` |
| `timetz` | `string` `HH:MM:SS[.ffffff]+HH[:MM]` |
| `interval` | `string` в текстовом виде сервера (`1 year 2 mons 3 days 04:05:06.7`, ноль — `00:00:00`) |
| `inet` / `cidr` | `string` (`10.0.0.1/24`; `inet` без маски полной длины) |
| enum-типы, домены | как метки / базовые типы |
| `citext` | `string` |
| одномерные массивы перечисленного (включая элементы NULL) | `array` (список с 0, `NULL` для SQL NULL) |
| всё остальное (многомерные массивы, composite, range, `xml`, `bit`, hstore) | только с явным приведением `::text`, иначе ошибка `TypeConversion` |

Oracle: `NUMBER` → `int`, если целое, иначе `string` (точно); `BINARY_FLOAT/DOUBLE` → `float` (включая `INF` / `NAN`); `BOOLEAN` (23ai) → `bool`; float из PHP, который `NUMBER` не вместит (`INF` / `NAN`, |x| ≥ 1e126, |x| < 1e-130), биндится как `BINARY_DOUBLE`; `DATE`/timestamps → `string`; `CLOB`/`BLOB` → `string` (до `lob_max_bytes`); OUT `REF CURSOR` → материализованный результат; коллекции — см. Ограничения.

## Ограничения

- Oracle: OUT / IN OUT коллекции не поддерживаются (crate `oracle` не умеет связывать объектные типы OUT); IN-коллекции нативные, если TDO называет тип Oracle.
- Oracle: столбец нативного типа `JSON` (23ai) не читается (у crate `oracle` нет типа JSON; запрос падает с «unsupported Oracle type JSON») — выбирайте его текстом: `JSON_SERIALIZE(j)` / `j.stringify()` или `JSON_VALUE(j, '$.key')`.
- `RsDataBaseLob` — объект с `read()` / `write()` / `seek()` / `eof()`, а не stream-ресурс PHP. `read()` возвращает UTF-8-байты; для Oracle `CLOB`/`NCLOB` `seek()` / `getSize()` / `eof()` считают символы (UTF-16-единицы), для `BLOB` и больших объектов PostgreSQL — байты.
- `sslmode=verify-ca` / `verify-full` требуют CA (`sslrootcert` или системное хранилище).
- `fork()`: только NTS (ZTS + fork небезопасен в самом PHP). Дочерний процесс переподключается прозрачно при первом обращении; транзакция, начатая до fork, в дочернем процессе не продолжается — там `rollBack()` (даже первым вызовом) сбрасывает состояние и переподключается.
- Соединение, которое сервер закрыл, пока ничего не было открыто (перезапуск, `idle_in_transaction_session_timeout`, разорванный TCP), лечится следующим `prepare()` и первым простым `SELECT`: оператор выполняется ещё раз на новом соединении. DML не повторяется никогда — нелокальная функция внутри SELECT (`nextval()`, `pg_notify()`) может выполниться дважды, это цена восстановления. Оператор, подготовленный до разрыва, отказывает простому `execute()` («no longer valid») — `execute(true)` выполняет его на новом соединении; каждое восстановление учитывается в `getPoolStats()['reconnects']`. Внутри транзакции ничего не повторяется: `RsDataBaseConnectionException`, затем `rollBack()` (PostgreSQL и Oracle одинаково).
- `parse_cache_max_bytes` — мягкий лимит (размер записи оценивается: строки SQL + плоская цена на элемент).
- Oracle `ALTER SESSION` / `SET ROLE` (в том числе внутри блока): соединение закрывается при возврате, следующий запрос подключается заново — см. раздел про `session_reset` выше.
- Oracle IN/OUT-бинды `CLOB` / `BLOB`: вход `NULL` связывается локатором (блок присваивает LOB, читается целиком с лимитом `lob_max_bytes`); не-NULL вход идёт как `VARCHAR2` / `RAW` с запасом `setSize()` (по умолчанию 4000, максимум 32767) и возвращается как текст / байты — для настоящей записи LOB внутри блока биндите `NULL` и используйте `DBMS_LOB` либо `fetchLobStream()`.
- Имена биндов Oracle регистронезависимы как в OCI (`:Foo`, `:FOO`, `bind('foo')` — один бинд) и не длиннее 30 символов (иначе `prepare()` отклоняет); в PostgreSQL регистр сохраняется.
- Префикс savepoint `RSDB_` зарезервирован и в SQL: `SAVEPOINT RSDB_…` / `ROLLBACK TO SAVEPOINT RSDB_…` внутри блока отклоняется на `prepare()` (повторный `SAVEPOINT` с тем же именем сдвигает точку).
- Имена биндов — ASCII-идентификаторы, как их читает лексер (`[A-Za-z0-9_$]`); остальное отклоняется на `bind()` / `bindValue()` как «invalid bind name». OUT-параметр с литералом вложенного массива (`{{1,2},{3}}`) отклоняется, а не возвращается строками.
- Управление транзакцией внутри анонимного блока отклоняется на `prepare()` в **любом регистре** — операторы `COMMIT`, `ROLLBACK`, `RELEASE [SAVEPOINT]`, процедуры `DBMS_TRANSACTION.*` в любом написании (`DBMS_TRANSACTION.COMMIT`, `"DBMS_TRANSACTION".COMMIT`, `SYS.DBMS_TRANSACTION.COMMIT`; проходят только две read-only функции) и `EXECUTE IMMEDIATE` / `DBMS_SESSION.EXECUTE_DDL_STATEMENT` / `DBMS_UTILITY.EXECUTE_DDL_STATEMENT` со **строковыми литералами** в любой форме квотинга Oracle, соединёнными `||` или нет (`'COMMIT'`, `q'[COMMIT]'`, `nq'!COMMIT!'`, `'COM' || 'MIT'`), вложенность до 3 уровней; колонки, переменные и поля с именами `commit` / `release` — обычные идентификаторы, они не отклоняются.
- Пока открыт поток или LOB, любой другой оператор или транзакционная операция на том же соединении (`beginTransaction()`, `savepoint()`, `rollBackTo()`, `releaseSavepoint()`, `commit()`, `rollBack()`) завершает его: уже выбранные строки остаются доступными, а следующий `fetchRow()` **бросает** `RsDataBaseException` («the stream was closed by another operation … before all rows were fetched») — цикл `while (fetchRow())`, выполняющий операторы на том же соединении, никогда не обрезается молча; поток, дошедший до конца, возвращает обычный `null`. Поток принадлежит оператору, который его открыл: после нового `executeStreaming()` на том же соединении `fetchRow()` старого оператора бросает исключение («replaced by another statement»), а его `free()` не трогает новый поток. Старый объект `RsDataBaseLob` отвечает «no longer active» (в том числе после `commit()` / `rollBack()`) вместо доступа к новому LOB.
- `RsDataBaseLob::write()` в LOB, открытый без права записи (`isWritable() === false`), отклоняется до вызова драйвера.
- `fetchLobStream()` требует ровно одну строку: 0 или несколько строк — ошибка `bind` (неоднозначный запрос не должен писать в первый LOB).
- Транзакцией управляет расширение: оператор управления транзакцией отдельным оператором отклоняется на `prepare()` в любой форме — `COMMIT [WORK]`, `ROLLBACK [WORK | TO SAVEPOINT …]`, `SAVEPOINT …`, `RELEASE [SAVEPOINT] …`, `BEGIN [WORK | TRANSACTION | …]`, `START TRANSACTION`, `END`, `ABORT`, с комментариями или без. Используйте `beginTransaction()`, `commit()`, `rollBack()`, `savePoint()`, `rollBackTo()`, `releaseSavePoint()`. Внутри анонимного блока (включая тело `DO` в PostgreSQL) отклоняется любой оператор управления транзакцией в любой форме — `COMMIT`, `ROLLBACK`, `ROLLBACK TO [SAVEPOINT] x`, `SAVEPOINT x`, `RELEASE [SAVEPOINT] x` (`COMMIT WRITE IMMEDIATE`, комментарий между словами, …): `ROLLBACK TO` мимо вложенного `beginTransaction()` удаляет savepoint этого уровня на сервере, а учёт расширения его всё ещё считает.
- `beginTransaction()` поверх уже открытой неявной транзакции (до неё выполнялся оператор) ничего не отправляет и не теряет сделанное, включая `savepoint()`: `rollBackTo('sp')` достаёт до точки, созданной до `beginTransaction()`.
- Oracle: DDL фиксирует транзакцию неявно (Oracle делает COMMIT до и после каждого DDL-оператора), поэтому **внутри транзакции** — вложенной `beginTransaction()` или неявной, открытой после DML, — **DDL отклоняется при выполнении** по первому ключевому слову (`CREATE`, `ALTER`, `DROP`, `TRUNCATE`, `RENAME`, `COMMENT`, `GRANT`, `REVOKE`, `ANALYZE`, `AUDIT`, `NOAUDIT`, `PURGE`, `FLASHBACK`), отдельным оператором или внутри проверяемого литерала (`EXECUTE IMMEDIATE 'TRUNCATE …'`, `DBMS_UTILITY.EXECUTE_DDL_STATEMENT('…')`, `DBMS_SESSION.EXECUTE_DDL_STATEMENT('…')`). Так же отклоняется динамический SQL, который расширение не может прочитать — `EXECUTE IMMEDIATE <переменная>`, любой вызов `DBMS_SQL`, `DBMS_UTILITY.EXECUTE_DDL_STATEMENT(<переменная>)`: это может быть DDL или `COMMIT`. Вне транзакции они выполняются как обычно; после DDL соединение знает, что транзакции нет.
- Oracle `DBMS_LOCK.ALLOCATE_UNIQUE` отклоняется (фиксирует транзакцию); `DBMS_LOCK.REQUEST` и остальные процедуры `DBMS_LOCK` закрывают соединение при возврате в пул (блокировка переживает транзакцию). `:NEW` / `:OLD` / `:PARENT` в `CREATE [OR REPLACE] TRIGGER` — псевдозаписи, а не бинды.
- **Гарантия транзакции заканчивается там, где текст перестаёт читаться.** Проверяется: любое написание оператора — идентификаторы по правилам диалекта (`"DBMS_TRANSACTION"` — это пакет, `"dbms_transaction"` — другое, пользовательское имя), `rec.commit` / `:commit` — идентификаторы, `'COM' || 'MIT'` — один литерал, комментарии `/* */` в Oracle не вкладываются (`/* a /* b */ COMMIT; -- */` — это COMMIT). По тексту не проверяется: `EXECUTE IMMEDIATE` переменной или бинда, `DBMS_SQL` и **тело любой хранимой процедуры, пакета, `CALL` или триггера**. Для них спрашивается **сервер**: пока транзакция открыта, анонимный блок выполняется внутри обёртки, сравнивающей `DBMS_TRANSACTION.LOCAL_TRANSACTION_ID` до и после — блок, зафиксировавший или отменивший транзакцию за спиной учёта (`my_pkg.process_data()` с `COMMIT`, метка `<<l>> COMMIT`, динамический SQL из переменной), завершается ошибкой `ORA-20099 … the block committed or rolled back the transaction behind the extension`, открытая транзакция отбрасывается, `getTransactionLevel()` — `0`: снова `beginTransaction()`. Зафиксированное зафиксировано — лексер этого не отменит, — но последующие `commit()` / `rollBack()` / `rollBackTo()` не действуют на стек, которого на сервере уже нет. Отчёт наблюдателя узнаётся по тексту: собственный `RAISE_APPLICATION_ERROR(-20099, …)` приложения возвращается как его ошибка и транзакцию не трогает. Отдельный `CALL my_proc()` не оборачивается. Нечитаемый динамический SQL по-прежнему закрывает соединение (а внутри транзакции отклоняется — см. выше). `ALTER SYSTEM` отклоняется как `DBMS_MONITOR`. Блоки с `PRAGMA AUTONOMOUS_TRANSACTION` отклоняются как любой блок с `COMMIT`: лексер не отличит автономный от фиксирующего.
- PostgreSQL: `COPY … FROM STDIN` / `TO STDOUT` отклоняется уже в `prepare()` (wire-протокол COPY драйвером не поддерживается); файл на сервере (`COPY … FROM '/path'`) идёт обычным путём.
- PostgreSQL: `standard_conforming_strings` закреплён в `on` на каждом соединении расширения (startup-параметр, поэтому `RESET ALL` / `DISCARD ALL` его не сбрасывают) — лексер читает `'…'` по стандартному правилу; `SET standard_conforming_strings …` и `set_config('standard_conforming_strings', …)` отклоняются на `prepare()`. Теги dollar-quoting подчиняются правилам идентификаторов PostgreSQL (`$тег$ … $тег$` — строка).
- Имена savepoint — `[A-Za-z][A-Za-z0-9_]*` (на сервере без кавычек, поэтому первая буква) и не начинаются с `RSDB_`: PostgreSQL хранит 63 байта идентификатора (NAMEDATALEN − 1) и молча отбрасывает остальное, поэтому `savePoint()` / `rollBackTo()` / `releaseSavePoint()` отклоняют более длинные имена; Oracle допускает 128 и приводит имя к верхнему регистру (`foo` и `FOO` — один savepoint на сервере и один в учёте). Неизвестное имя отклоняется до сервера (`savepoint "x" does not exist`): там оно абортировало бы транзакцию PostgreSQL или дало бы ORA-01086.
- `CALL`, `EXPLAIN`, `VALUES`, DDL и другие операторы, не являющиеся `SELECT`/`WITH` или DML по первому ключевому слову, для классификатора *неизвестны*: они выполняются, но `executeStreaming()` и `fetchLobStream()` требуют подтверждённого `SELECT`.
- PostgreSQL `session_reset=0` не отправляет вообще ничего: пользовательский `SET statement_timeout`, сделанный в запросе, остаётся на соединении в пуле.
- SQL trace Oracle (`DBMS_SESSION.SESSION_TRACE_ENABLE`) — состояние сессии, которое сброс не отменяет: как и после `ALTER SESSION`, такое соединение закрывается при возврате, а не переиспользуется. `DBMS_MONITOR` (настройки трассировки / статистики уровня инстанса, переживающие соединение) отклоняется на `prepare()`.
- Лексер следует диалекту: в Oracle комментарии `/* */` не вкладываются, в PostgreSQL — вкладываются; незакрытый комментарий, строка или идентификатор в кавычках идут до конца текста (сервер всё равно отклонит оператор). Advisory-блокировки (`pg_advisory_lock*`) снимаются каждым сбросом (`pg_advisory_unlock_all()`), поэтому соединение остаётся в пуле; `DISCARD` / `DEALLOCATE` и пользовательский `PREPARE` / `EXECUTE` удаляют prepared statements самой клиентской библиотеки: такое соединение закрывается при возврате, а не переиспользуется.
- Состояние сессии Oracle через динамический SQL: `EXECUTE IMMEDIATE` / `DBMS_SESSION.EXECUTE_DDL_STATEMENT` со строковым литералом или цепочкой литералов через `||` (в скобках или нет) анализируется по словам рекурсивно; переменная, bind, конкатенация с переменной и любой вызов `DBMS_SQL` закрывают соединение без анализа. Невидимо и запрещено: вложенный `EXECUTE IMMEDIATE`, выполняющий переменную внутри «чистого» литерала.
- Массивы в биндах плоские: элемент-массив отклоняется до какого-либо преобразования (самоссылающийся массив — ошибка `bind`, не аварийное завершение).

## Лицензия

MIT — см. [LICENSE](LICENSE).
