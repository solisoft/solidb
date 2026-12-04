# Client conformance cases (card #1233)

`cases.json` holds cases every client SDK replays against a running
server, so that the SDKs behave the same way: errors, transactions, query
results, numbers. Each SDK has a small runner, started by its
`run_tests.sh` after its own suite, so by the nightly `clients` job:

| SDK | Runner |
|---|---|
| JS | `js-client/tests/conformance.ts` (`npm run conformance`) |
| Go | `go-client/tests/conformance_test.go` |
| PHP | `PHP-client/tests/conformance.php` |
| Python | `PYTHON-client/tests/conformance.py` |
| Ruby | `Ruby-client/spec/conformance.rb` |

## What a runner does

- Reads the cases, keeping integers past 2^53 exact (they are compared
  by value).
- For each case: a new connection, authenticated on `_system` with
  `SOLIDB_USER` / `SOLIDB_PASSWORD` (default `admin` / `admin`), a fresh
  database `conformance_<sdk>_<case name>` (dropped first if it is there,
  and after the case), then each step in order.
- Prints `ok <name>` or `FAIL <name>: <why>` per case, then a summary
  line, and exits 1 when any case failed. `SOLIDB_HOST` / `SOLIDB_PORT`
  name the server, `SOLIDB_CASES` another case file.

## Steps

| `op` | Fields | Does |
|---|---|---|
| `create_collection` | `collection` | creates it in the case's database |
| `insert` | `collection`, `doc` | inserts `doc`; the answer is the stored document |
| `get` | `collection`, `key` | reads one document |
| `update` | `collection`, `key`, `doc` | merges `doc` into the document |
| `delete` | `collection`, `key` | deletes it |
| `query` | `sdbql`, `bind_vars` (optional) | runs the query; the answer is **every** row, in order |
| `create_index` | `collection`, `name`, `fields`, `unique` | driver command `create_index` (the SDK's method, or its raw command call) |
| `begin` / `commit` / `rollback` | | a transaction on the case's database; the writes between `begin` and `commit`/`rollback` go through it |
| `auth` | `user`, `password` | authenticates on `_system` on a **second** connection |

What a step checks:

- `expect`: the answer is an object holding at least these fields, with
  these values.
- `expect_rows`: the rows are exactly these.
- `expect_count`, `expect_first`, `expect_last`: the number of rows, the
  first and the last.
- `error`: the step must fail, and the error's message (kind included
  when the SDK keeps it) contains this text, ignoring case.
- Numbers compare by value: `1` and `1.0`, a 64-bit integer and the
  same value as a big integer type, are the same.

A case that passes in one SDK and fails in another is a difference
between SDKs: fix the SDK, or, if the server is wrong, the server.
