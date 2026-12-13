# Ошибки и диагностика

## Исключения

| Класс | Когда бросается |
| --- | --- |
| `RsDataBaseException` (extends `Exception`) | базовый: неправильное использование API (`bind()` после `execute()`, `fetchRows(-1)`, неизвестный параметр DSN), SQL/драйверные ошибки, не связанные с соединением, паники внутри расширения |
| `RsDataBaseConnectionException` | соединение не открылось / закрыто / умерло; операция внутри транзакции после обрыва; транзакция, начатая до `fork()`, в дочернем процессе |
| `RsDataBasePoolExhaustedException` | NTS: все слоты DSN заняты (`max_connections_per_process`) |
| `RsDataBasePoolTimeoutException` | ZTS: ожидание свободного слота дольше `pool_wait_timeout_ms` |

Ошибки **сервера** (SQL, ограничение, таймаут) исключениями не бросаются: `execute()` возвращает `false`,
детали — `getErrorInfo()` / `getErrorMessage()` / `getErrorCode()` у оператора или соединения.

```php
$q = $db->prepare('INSERT INTO rsdb_web_demo (id, name) VALUES (:id, :name)');
$q->bindValue('id', 1)->bindValue('name', 'x');          // id = 1 уже есть
if (!$q->execute()) {
    print_r($q->getErrorInfo());
    // PostgreSQL:
    // ['kind' => 'constraint', 'code' => '23505', 'message' => 'ERROR: duplicate key value violates unique constraint "rsdb_web_demo_pkey" ...',
    //  'retryable' => false, 'connection_lost' => false, 'transaction_aborted' => true]
    // Oracle:
    // ['kind' => 'constraint', 'code' => 'ORA-00001', 'message' => 'ORA-00001: unique constraint (...) violated', 'retryable' => false,
    //  'connection_lost' => false, 'transaction_aborted' => false]
}
echo $q->getErrorCode(), ': ', $q->getErrorMessage(), PHP_EOL;
```

## Классификация `kind`

Код ошибки берётся из классификации по коду сервера (SQLSTATE / `ORA-xxxxx`), текст не парсится.

| `kind` | PostgreSQL (класс SQLSTATE) | Oracle (ORA-) | Типичная реакция |
| --- | --- | --- | --- |
| `connection` | `08xxx` (кроме `08P01`), `25P03`, `57P01`, `57P02`, `57P04`, `57P05` (сервер ушёл, сессия убита: `idle_in_transaction_session_timeout` / `idle_session_timeout` и т. п.) | 3113, 3135, 27101, 27102, 12541, 1089, 1090, 1034, DPI-1080/1014 | `connection_lost = true` → повторить вне транзакции |
| `authentication` | `28xxx` | 1017, 28000–28099 | конфигурация, не повторять |
| `timeout` | `57014` (`statement_timeout`) | 1013 (call timeout), 54 (NOWAIT), 3006 | можно повторить |
| `transaction` | `25xxx`, `3Bxxx`, `40xxx` (serialization/deadlock), `55P03` (lock) | 60 (deadlock), 1456 (DML в READ ONLY), 1555 (snapshot too old), 8176/8177 (serialize) | `rollBack()` и повторить |
| `constraint` | `23xxx`, `20xxx`, `44xxx` | 1 (unique), 2290–2292 (check), 1400 (NOT NULL) | показать пользователю |
| `syntax` | `42xxx`, `34xxx`, `0A`, `0L`, `0P`, `3D`, `3F` | 900–999, 1700–1799, 6550, 4063 | исправить SQL |
| `bind` | `08P01` (число биндов не совпало) | 1008, 1745 (имя бинда — зарезервированное слово) | исправить код |
| `type_conversion` | `22xxx` | 1722, 932, 1438, 1439, 1401, 1489, 1822, 1858 | исправить тип/значение |
| `sql` | `21xxx`, `38xxx`, `39xxx`, `P0`, `HV`, `01`, `02` | остальные ORA | по тексту |
| `internal` | `55`, `53`, `54`, `58`, `XX`, `F0`, `0Z`, `26` и всё прочее | — | смотрите лог сервера |

Дополнительные флаги:

- `retryable` — операцию стоит повторить: PostgreSQL `40001`, `40P01`, `55P03`, `53000`, `53100`, `53200`, `57P03`
  (serialization failure, deadlock, lock not available, нехватка ресурсов); Oracle `60`, `1555`, `8176`, `8177`, `3006`, `54`.
- `connection_lost` — соединение было потеряно; расширение уже переподключилось (вне транзакции) или
  переподключится при следующей операции; открытую транзакцию нужно начать заново.
- `transaction_aborted` — транзакция в состоянии *aborted* (PostgreSQL `25P02`): дальше только `rollBack()` / `rollBackTo()`.

## Соединение убили на сервере

```php
// PostgreSQL: обрываем собственную сессию — получаем 57P01 и connection_lost
$q = $db->prepare('SELECT pg_terminate_backend(pg_backend_pid()) AS killed');
var_dump($q->execute());                                  // false
$info = $q->getErrorInfo();
var_dump($info['kind'], $info['code'], $info['connection_lost']);   // 'connection', '57P01', true

// следующий пример выполняется на переподключённом соединении — прозрачно
var_dump($db->prepare('SELECT 1 AS one')->execute());     // true
var_dump(RsDataBaseConnect::getPoolStats()['reconnects']); // 1
```

```php
// повтор с ожиданием для retryable-ошибок
function withRetry(RsDataBaseConnect $db, callable $fn, int $attempts = 3): mixed
{
    for ($i = 1; ; $i++) {
        $db->beginTransaction();
        try {
            $r = $fn($db);
            $db->commit();
            return $r;
        } catch (RsDataBaseException $e) {
            $db->rollBack();
            $info = $db->getErrorInfo();
            if ($i >= $attempts || !($info['retryable'] ?? false)) {
                throw $e;
            }
            usleep(50_000 * $i);
        }
    }
}
```

## Счётчики процесса: getPoolStats()

```php
print_r(RsDataBaseConnect::getPoolStats());
```

| Ключ | Что |
| --- | --- |
| `connects`, `connect_errors`, `reconnects`, `validation_failures` | подключения к серверу, неудачные подключения, прозрачные переподключения, провалы проверки простаивающих |
| `rollbacks_failed`, `resets_failed` | не удалось откатить / сбросить сессию при возврате слота |
| `dirty_sessions_closed` | Oracle: соединения, закрытые при возврате, потому что приложение выполняло на них `ALTER SESSION` / `SET ROLE` (см. [Oracle](07-oracle)) |
| `removed_broken`, `removed_expired`, `last_broken_reason` | слоты, выброшенные из пула (сломанные / по `persistent_timeout_s`), причина последней поломки |
| `pool_exhausted`, `pool_timeouts`, `waits`, `wait_ms_total` | исчерпание пула (NTS), таймауты ожидания (ZTS), сколько ждали |
| `queries`, `query_errors`, `rows_returned`, `query_ms_total`, `query_ms_max` | запросы, ошибки, строки, время |
| `panics` | паники внутри расширения (в норме 0) |
| `open`, `busy`, `free` | текущие слоты: всего / занято / свободно |

`RsDataBaseConnect::resetPoolStats()` обнуляет счётчики; те же данные — в `phpinfo()`. Для SQL-кеша —
`getParseCacheStats()` (`entries`, `bytes`, `hits`, `misses`, `evictions`) и `clearParseCache()`.

## Паники и пароли

- Паника в Rust-коде не роняет процесс: запрос получает `RsDataBaseException` с текстом
  `Internal error (panic)`, место паники (файл:строка) — в stderr (лог php-fpm); такое соединение закрывается
  и не возвращается в пул, `panics` растёт. Текст паники может содержать SQL, бинды и DSN, поэтому пишется
  в лог только при `RSDB_PANIC_VERBOSE=1`.
- Пароль никогда не попадает в сообщения об ошибках, `getAddress()`, `getConnections()`, трассировки:
  он заменяется на `***`. Дополнительно включите `zend.exception_ignore_args=On`, чтобы DSN не попадал в
  аргументы исключений PHP.
