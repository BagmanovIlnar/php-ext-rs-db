--TEST--
getConnections / getAddress mask password
--SKIPIF--
<?php
if (!extension_loaded('rs_database_connect')) {
    die('skip rs_database_connect not loaded');
}
if (getenv('RSDB_DSN') === false || getenv('RSDB_DSN') === '') {
    die('skip RSDB_DSN not set');
}
?>
--FILE--
<?php
$dsn = getenv('RSDB_DSN');
$db = RsDataBaseConnect::getInstance($dsn, false);
$addr = $db->getAddress();
// The password as the extension sees it (percent-decoded) and as written.
$password = rawurldecode(parse_url($dsn, PHP_URL_PASS) ?? '');
$encoded = parse_url($dsn, PHP_URL_PASS) ?: '';
$user = preg_quote(parse_url($dsn, PHP_URL_USER) ?: '', '#');
// Exactly `user:***@` in the address: whatever the password was, nothing of it is there.
var_dump((bool) preg_match('#://' . $user . ':\*\*\*@#', $addr));
// A password equal to the user name matches the user name in the address: nothing to check there.
$meaningful = $password !== '' && $password !== $user;
var_dump(!$meaningful || (!str_contains($addr, $password) && !str_contains($addr, $encoded)));
foreach (RsDataBaseConnect::getConnections() as $c) {
    var_dump((bool) preg_match('#://' . $user . ':\*\*\*@#', $c['address']));
}
$db->close();
echo "done\n";
?>
--EXPECT--
bool(true)
bool(true)
bool(true)
done
