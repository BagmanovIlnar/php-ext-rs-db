# Плейграунд и тесты

## Плейграунд: nginx + php-fpm 8.1–8.6 (NTS и ZTS)

```bash
docker/web/up.sh          # собирает 10 образов (первый раз ~1 час) и поднимает nginx + php-fpm
```

Откройте http://localhost:8085/php8_3/ (порт занят — поменяйте publish-порт в `docker/test/docker-compose.yml`).
Страница одна и та же для `/php8_2/` … `/php8_6/` (NTS) и `/php8_2_zts/` … `/php8_6_zts/` (ZTS), с таблицей INI,
параметрами DSN, тестами соединения и **каталогом запускаемых примеров**.

Вкладки:

| Вкладка | Содержание |
| --- | --- |
| **Примеры · PostgreSQL** | 18 карточек: скаляры и массивы, `RETURNING … INTO`, `jsonb`, `bytea`, блок PL/pgSQL с OUT, `executeStreaming`, LOB, ошибки 23505 / 42P01 / 25006, обрыв сессии, savepoint'ы, lease и пул |
| **Примеры · Oracle** | 18 карточек: скаляры, `RETURNING … INTO`, `MERGE`, `TABLE(:ids)`, REF CURSOR, блок PL/SQL с OUT, CLOB / BLOB-бинды, `executeStreaming`, LOB, ошибки ORA-00001 / 00942 / 01456, savepoint'ы, lease и пул |
| **Проверка PostgreSQL**, **Проверка Oracle** | бинды, стриминг, guard, savepoint'ы, классифицированные ошибки, LOB-стриминг, `access_mode=ro` |
| **Состояние (INI, пул)** | `phpinfo()`-стиль таблицы настроек и пула (`getConnections()`, `getPoolStats()`); `/php8_3/phpinfo` — полный `phpinfo()` |

Карточка примера:

- SQL и значения биндов можно править на месте (тип и TDO тоже), кнопка **«Выполнить»** отправляет запрос в
  контейнер этой версии PHP и показывает под карточкой результат (строки, `getAffectedRows()`, OUT-значения,
  классифицированную ошибку `getErrorInfo()`, время, `reconnected`).
- Под биндами — **PHP-код того же запроса**: `getInstance → beginTransaction → prepare → bind / bindValue →
  execute → getErrorInfo → fetch → rollBack`. Код перерисовывается при каждой правке — его можно копировать
  в проект.
- Все записи выполняются в транзакции и откатываются; карточки с ожидаемой ошибкой — не «поломка», а демонстрация
  классификации.
- «Свой запрос» — произвольный SQL с биндами.

Каждая карточка — это пример из этой вики: SQL и PHP-код совпадают дословно. `phpinfo()` — `/php8_3/phpinfo`.

### Как это устроено

`POST /php8_3/?run=1` с JSON `{driver, sql, tx, stream, opts, binds: {name: {v, type, tdo}}}` (или
`{driver, fixed: <id>}` для функциональных примеров) возвращает `{ok, ms, affected, rows, batches, binds, cursor,
error: {class, message, info}, reconnected, stats}`. Исходники: `docker/web/public/index.php` (страница и
раннер), `docker/web/public/examples.php` (каталог).

## Тесты

```bash
cd docker/test
./run.sh                 # PostgreSQL 16 + Oracle 23ai Free + test-образ: unit, smoke (pg, oci8), PHPT
./run.sh --down          # остановить и удалить volumes (--profile web включён)
```

Что входит:

- `cargo test --workspace` — unit-тесты ядра и «fuzz-подобные» тесты DSN/токенизатора;
- `tests/smoke_pg.php`, `tests/smoke_oracle.php` — сквозные сценарии (бины, OUT, курсоры, коллекции, LOB, стриминг,
  `access_mode=ro`, реконнект, метрики);
- `tests/phpt/*.phpt` — 7 тестов, включая `007_stub_sync.phpt` (стаб для IDE не разошёлся с расширением);
- `docker compose run --rm --no-deps -T test bash docker/test/leak-check.sh` — valgrind: падает на
  definitely-lost блоках расширения;
- ZTS: `docker compose run --rm --no-deps -T test-zts bash docker/zts/stress.sh` — PHP `--enable-zts` из
  исходников + `parallel`: 30 потоков на пул из 4 слотов (FIFO-ожидание без исчерпания), несколько DSN,
  смерть потока в транзакции, реконнект после kill сервера, таймауты ожидания, PHPT.

## CI (`.github/workflows`)

| Workflow | Что проверяет |
| --- | --- |
| `ci.yml` → `quality` | `cargo fmt`, `clippy -D warnings`, `cargo test --workspace --all-features`, комбинации features (postgres / oracle / оба / без) |
| `ci.yml` → `php-matrix` | сборка под PHP 8.1 и 8.6 × NTS/ZTS × Linux/macOS/Windows (nightly Rust на Windows) |
| `ci.yml` → `integration-pg` | `postgres:16` service: сборка + `smoke_pg.php` |
| `ci.yml` → `integration-oracle` | полный docker-стек (как `run.sh`) |
| `nightly.yml` | полный стек, ZTS-стресс, valgrind — по расписанию |
| `release.yml` | матрица 8.1–8.6 × NTS/ZTS через `scripts/build.sh` → архивы в GitHub Releases |
