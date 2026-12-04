<?php

// The shared conformance cases (../../conformance/cases.json, card #1233),
// replayed through this SDK. One line per case; exit status 1 when one fails.
//
//   SOLIDB_PORT=6745 php tests/conformance.php

require_once __DIR__ . '/../vendor/autoload.php';

use SoliDB\Client;
use SoliDB\Exception\DriverException;

$HOST = getenv('SOLIDB_HOST') ?: '127.0.0.1';
$PORT = getenv('SOLIDB_PORT') ? (int) getenv('SOLIDB_PORT') : 6745;
$USER = getenv('SOLIDB_USER') ?: 'admin';
$PASSWORD = getenv('SOLIDB_PASSWORD') ?: 'admin';
$CASES = getenv('SOLIDB_CASES') ?: __DIR__ . '/../../conformance/cases.json';

// The cases hold the int64 limits: they are PHP ints only on 64-bit PHP.
if (PHP_INT_SIZE < 8) {
    fwrite(STDERR, "conformance: a 64-bit PHP is needed (PHP_INT_SIZE is " . PHP_INT_SIZE . ")\n");
    exit(1);
}

// Whether $a is a list (keys 0..n-1 in order), as array_is_list (PHP 8.1+).
function is_list_array(array $a): bool
{
    $i = 0;
    foreach ($a as $k => $_) {
        if ($k !== $i++) {
            return false;
        }
    }
    return true;
}

// An int and a float are the same number when the float is that integer
// exactly. `==` would turn the int into a float and round it past 2^53.
function same_int_float(int $i, float $f): bool
{
    return is_finite($f)
        && $f === floor($f)
        && $f >= -9.2233720368547758E18
        && $f < 9.2233720368547758E18
        && (int) $f === $i;
}

// Numbers compare by value (1 and 1.0 are the same); a bool is never a
// number; lists compare in order, maps whatever the order of their keys.
function same($a, $b): bool
{
    if (is_bool($a) || is_bool($b) || $a === null || $b === null) {
        return $a === $b;
    }
    $num = function ($x) {
        return is_int($x) || is_float($x);
    };
    if ($num($a) && $num($b)) {
        if (is_int($a) && is_int($b)) {
            return $a === $b;
        }
        if (is_float($a) && is_float($b)) {
            return $a == $b;
        }
        return is_int($a) ? same_int_float($a, $b) : same_int_float($b, $a);
    }
    if (is_array($a) && is_array($b)) {
        if (count($a) !== count($b) || is_list_array($a) !== is_list_array($b)) {
            return false;
        }
        foreach ($b as $k => $v) {
            if (!array_key_exists($k, $a) || !same($a[$k], $v)) {
                return false;
            }
        }
        return true;
    }
    return is_string($a) && is_string($b) && $a === $b;
}

// Every field of $expected is in $got, with the same value.
function contains($got, array $expected): bool
{
    if (!is_array($got)) {
        return false;
    }
    foreach ($expected as $k => $v) {
        if (!array_key_exists($k, $got) || !same($got[$k], $v)) {
            return false;
        }
    }
    return true;
}

function show($v): string
{
    $json = json_encode(
        $v,
        JSON_UNESCAPED_SLASHES | JSON_UNESCAPED_UNICODE | JSON_PRESERVE_ZERO_FRACTION | JSON_PARTIAL_OUTPUT_ON_ERROR
    );
    return $json === false ? var_export($v, true) : $json;
}

function error_text(\Throwable $e): string
{
    $kind = $e instanceof DriverException ? $e->getErrorType() : get_class($e);
    return "[$kind] " . $e->getMessage();
}

// Runs one step and returns its answer; the transaction id lives in $tx.
function run_step(Client $client, string $db, array $step, ?string &$tx)
{
    global $HOST, $PORT;
    switch ($step['op']) {
        case 'create_collection':
            return $client->createCollection($db, $step['collection']);
        case 'insert':
            return $client->insert($db, $step['collection'], $step['doc']);
        case 'get':
            return $client->get($db, $step['collection'], $step['key']);
        case 'update':
            return $client->update($db, $step['collection'], $step['key'], $step['doc'], true);
        case 'delete':
            return $client->delete($db, $step['collection'], $step['key']);
        case 'query':
            return $client->query($db, $step['sdbql'], $step['bind_vars'] ?? []);
        case 'create_index':
            return $client->createIndex(
                $db,
                $step['collection'],
                $step['name'],
                $step['fields'],
                !empty($step['unique'])
            );
        case 'begin':
            $tx = $client->beginTransaction($db);
            return null;
        case 'commit':
            $client->commitTransaction($tx);
            $tx = null;
            return null;
        case 'rollback':
            $client->rollbackTransaction($tx);
            $tx = null;
            return null;
        case 'auth':
            $other = new Client($HOST, $PORT);
            try {
                $other->connect();
                $other->auth('_system', $step['user'], $step['password']);
            } finally {
                $other->close();
            }
            return null;
        default:
            throw new \RuntimeException("unknown op " . $step['op']);
    }
}

// Why $got does not answer $step, or null.
function judge(array $step, $got): ?string
{
    if (array_key_exists('expect', $step) && !contains($got, $step['expect'])) {
        return 'got ' . show($got) . ', expected at least ' . show($step['expect']);
    }
    if (array_key_exists('expect_rows', $step) && !same($got, $step['expect_rows'])) {
        return 'got rows ' . show($got) . ', expected ' . show($step['expect_rows']);
    }
    if (array_key_exists('expect_count', $step)) {
        if (!is_array($got) || count($got) !== $step['expect_count']) {
            return 'got ' . (is_array($got) ? count($got) : show($got)) . ' row(s), expected ' . $step['expect_count'];
        }
        $rows = array_values($got);
        if (array_key_exists('expect_first', $step) && !same($rows[0] ?? null, $step['expect_first'])) {
            return 'first row ' . show($rows[0] ?? null) . ', expected ' . show($step['expect_first']);
        }
        $last = $rows ? $rows[count($rows) - 1] : null;
        if (array_key_exists('expect_last', $step) && !same($last, $step['expect_last'])) {
            return 'last row ' . show($last) . ', expected ' . show($step['expect_last']);
        }
    }
    return null;
}

function run_case(array $c): ?string
{
    global $HOST, $PORT, $USER, $PASSWORD;
    $client = new Client($HOST, $PORT);
    $db = 'conformance_php_' . $c['name'];
    try {
        $client->connect();
        $client->auth('_system', $USER, $PASSWORD);
        try {
            $client->deleteDatabase($db);
        } catch (DriverException $e) {
            // not there yet
        }
        $client->createDatabase($db);
        $tx = null;
        foreach ($c['steps'] as $i => $step) {
            $n = $i + 1;
            $expectsError = array_key_exists('error', $step);
            try {
                $got = run_step($client, $db, $step, $tx);
            } catch (\Throwable $e) {
                $message = error_text($e);
                if ($expectsError && stripos($message, (string) $step['error']) !== false) {
                    continue;
                }
                return "step $n ({$step['op']}): " . ($expectsError
                    ? "error \"$message\" does not say \"{$step['error']}\""
                    : "failed: $message");
            }
            if ($expectsError) {
                return "step $n ({$step['op']}): answered " . show($got) . ", expected an error saying \"{$step['error']}\"";
            }
            $why = judge($step, $got);
            if ($why !== null) {
                return "step $n ({$step['op']}): $why";
            }
        }
        return null;
    } finally {
        try {
            $client->deleteDatabase($db);
        } catch (\Throwable $e) {
            // left for the next run to drop
        }
        $client->close();
    }
}

// JSON_BIGINT_AS_STRING: an integer past the int64 range would stay text
// rather than become a rounded float. The int64 limits and 2^53 + 1 are PHP
// ints on 64-bit PHP, kept exact.
$text = @file_get_contents($CASES);
if ($text === false) {
    fwrite(STDERR, "conformance: cannot read $CASES\n");
    exit(1);
}
$doc = json_decode($text, true, 512, JSON_BIGINT_AS_STRING);
if (!is_array($doc) || !isset($doc['cases']) || !is_array($doc['cases'])) {
    fwrite(STDERR, "conformance: $CASES holds no cases (" . json_last_error_msg() . ")\n");
    exit(1);
}

fwrite(STDERR, 'conformance: MessagePack through ' . (function_exists('msgpack_pack') ? 'ext-msgpack' : 'rybakit/msgpack') . "\n");

$cases = $doc['cases'];
$failed = 0;
foreach ($cases as $c) {
    try {
        $why = run_case($c);
    } catch (\Throwable $e) {
        $why = 'crashed: ' . error_text($e);
    }
    if ($why !== null) {
        $failed++;
        echo "FAIL {$c['name']}: $why\n";
    } else {
        echo "ok {$c['name']}\n";
    }
}
echo (count($cases) - $failed) . ' of ' . count($cases) . " conformance case(s) pass\n";
exit($failed ? 1 : 0);
