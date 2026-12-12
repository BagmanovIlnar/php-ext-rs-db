--TEST--
IDE stub (stubs/rs_database_connect.stub.php) matches the registered classes: methods, signatures, constants
--SKIPIF--
<?php
if (!extension_loaded('rs_database_connect')) {
    die('skip rs_database_connect not loaded');
}
$stub = getenv('RSDB_STUB') ?: __DIR__ . '/../../stubs/rs_database_connect.stub.php';
if (!is_file($stub)) {
    die('skip stub file not found (set RSDB_STUB)');
}
?>
--FILE--
<?php
// The stub declares the same class names as the extension: evaluate it in its own namespace.
$stub = getenv('RSDB_STUB') ?: __DIR__ . '/../../stubs/rs_database_connect.stub.php';
$code = preg_replace('/^<\?php/', '', file_get_contents($stub), 1);
eval('namespace RsDbStub; use Exception; use Throwable;' . $code);

function api(string $class): array
{
    $r = new ReflectionClass($class);
    $api = ['final' => $r->isFinal(), 'parent' => $r->getParentClass() ? $r->getParentClass()->getShortName() : '', 'const' => [], 'methods' => []];
    foreach ($r->getReflectionConstants() as $c) {
        if ($c->isPublic()) {
            $api['const'][$c->getName()] = ($c->isFinal() ? 'final ' : '') . var_export($c->getValue(), true);
        }
    }
    foreach ($r->getMethods(ReflectionMethod::IS_PUBLIC) as $m) {
        $params = [];
        foreach ($m->getParameters() as $p) {
            $params[] = ($p->isPassedByReference() ? '&' : '') . $p->getName()
                . ($p->isDefaultValueAvailable() ? ' = ' . var_export($p->getDefaultValue(), true) : '');
        }
        $api['methods'][$m->getName()] = ($m->isStatic() ? 'static ' : '') . '(' . implode(', ', $params) . ')';
    }
    ksort($api['const']);
    ksort($api['methods']);
    return $api;
}

$live = array_filter(get_declared_classes(), fn(string $c) => str_starts_with($c, 'RsDataBase'));
$stub = array_map(fn(string $c) => 'RsDbStub\\' . $c, array_filter(get_declared_classes(), fn(string $c) => str_starts_with($c, 'RsDbStub\\')));
$short = fn(array $classes) => array_map(fn(string $c) => substr(strrchr('\\' . $c, '\\'), 1), $classes);   // class name without the namespace

$problems = [];
foreach (array_diff($short($live), $short($stub)) as $c) {
    $problems[] = "class $c is missing in the stub";
}
foreach (array_diff($short($stub), $short($live)) as $c) {
    $problems[] = "class $c is declared in the stub but not by the extension";
}
$methods = $consts = 0;
foreach ($live as $lc) {
    $sc = 'RsDbStub\\' . basename($lc);
    if (!class_exists($sc, false)) {
        continue;
    }
    $a = api($lc);
    $b = api($sc);
    // summary counts only the declared members (inherited Exception::… vary between PHP versions)
    $methods += count(array_filter((new ReflectionClass($lc))->getMethods(), fn($m) => $m->getDeclaringClass()->getName() === $lc));
    $consts += count(array_filter((new ReflectionClass($lc))->getReflectionConstants(), fn($c) => $c->getDeclaringClass()->getName() === $lc && $c->isPublic()));
    foreach (['final', 'parent'] as $k) {
        if ($a[$k] !== $b[$k]) {
            $problems[] = "$lc: $k differs: extension=" . var_export($a[$k], true) . " stub=" . var_export($b[$k], true);
        }
    }
    foreach ($a['methods'] + $b['methods'] as $name => $_) {
        if (($a['methods'][$name] ?? null) !== ($b['methods'][$name] ?? null)) {
            $problems[] = "$lc::$name() extension=" . ($a['methods'][$name] ?? 'absent') . ' stub=' . ($b['methods'][$name] ?? 'absent');
        }
    }
    foreach ($a['const'] + $b['const'] as $name => $_) {
        if (($a['const'][$name] ?? null) !== ($b['const'][$name] ?? null)) {
            $problems[] = "$lc::$name extension=" . ($a['const'][$name] ?? 'absent') . ' stub=' . ($b['const'][$name] ?? 'absent');
        }
    }
}
if ($problems) {
    echo "STUB OUT OF SYNC:\n", implode("\n", $problems), "\n";
    exit(1);
}
printf("stub in sync: %d classes, %d methods, %d constants\n", count($live), $methods, $consts);
?>
--EXPECT--
stub in sync: 9 classes, 75 methods, 10 constants
