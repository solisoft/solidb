title: Reading the past
summary: Reads a versioned collection as it was stored at an instant, or the documents valid at a date of their own.
group: Reading
order: 28
syntax: FOR variable IN collection [SYSTEM_TIME AS OF instant] [VALID_TIME AS OF time | VALID_TIME FROM start TO end]
keep: true

Two clauses, written on a `FOR` right after the collection, read it at
another time:

- `SYSTEM_TIME AS OF` reads the documents as the database held them at an
  instant. It needs a collection that keeps its versions.
- `VALID_TIME` keeps the documents whose own `valid_from` and `valid_to`
  fields cover a time. It works on any collection.

In the sample data `prices` is versioned. Change a price:

```sdbql
UPDATE "dune" WITH { price: 11.5 } IN prices
  RETURN { was: OLD.price, now: NEW.price }
```

```result
{"now": 11.5, "was": 9.99}
```

The collection still knows what it held before. [[DOC_HISTORY]] lists the
versions of a document, newest first, each with the instant it was
written: one microsecond before the newest version of `dune`, the price
list was this.

```sdbql
LET change = FIRST(DOC_HISTORY("prices", "dune"))
FOR p IN prices SYSTEM_TIME AS OF { micros: change.ts_micros - 1 }
  SORT p._key
  RETURN { key: p._key, price: p.price }
```

```result
[
  {"key": "dune", "price": 9.99},
  {"key": "hobbit", "price": 8.5},
  {"key": "sapiens", "price": 14.0}
]
```

## The instant {#instant}

The instant is an expression: a value written in the query, a
[[bind-variables|bind variable]], a function call, a field of an outer row.
It is read in one of three forms.

| Form | Example | Read as |
|---|---|---|
| a number | `DATE_NOW()`, `1796500000000` | milliseconds since the epoch |
| a text | `"2026-12-01T09:00:00Z"` | an RFC 3339 date and time, with its zone |
| `{ micros: n }` | a `ts_micros` of [[DOC_HISTORY]], what [[VERSION_TAG]] returns | microseconds since the epoch, exactly |

Each version carries both precisions:

```sdbql
FOR version IN DOC_HISTORY("prices", "dune")
  RETURN { price: version.value.price, ts: version.ts, ts_micros: version.ts_micros }
```

```volatile
[
  {"price": 11.5, "ts": 1796504825750, "ts_micros": 1796504825750332},
  {"price": 9.99, "ts": 1796504825749, "ts_micros": 1796504825749926}
]
```

A millisecond stands for the whole millisecond, to its end. Reading as of
the `ts` of a change therefore includes the change, even though the first
query, one microsecond earlier, did not:

```sdbql
LET change = FIRST(DOC_HISTORY("prices", "dune"))
FOR p IN prices SYSTEM_TIME AS OF change.ts
  SORT p._key
  RETURN { key: p._key, price: p.price }
```

```result
[
  {"key": "dune", "price": 11.5},
  {"key": "hobbit", "price": 8.5},
  {"key": "sapiens", "price": 14.0}
]
```

An instant in the future reads the present:

```sdbql
FOR p IN prices SYSTEM_TIME AS OF @when
  SORT p._key
  RETURN { key: p._key, price: p.price }
```

```bind
{"when": "2099-01-01T00:00:00Z"}
```

```result
[
  {"key": "dune", "price": 11.5},
  {"key": "hobbit", "price": 8.5},
  {"key": "sapiens", "price": 14.0}
]
```

A text that is not a full RFC 3339 date and time is refused, a date alone
included. The message names `DOC_AS_OF`, which reads its instant the same
way:

```sdbql
FOR p IN prices SYSTEM_TIME AS OF "2026-12-01"
  RETURN p._key
```

```error
Query execution error: DOC_AS_OF: string timestamp must be RFC3339 (e.g. 2026-07-13T12:00:00Z)
```

## Before the history starts {#before}

History starts when versioning is turned on for the collection. As of an
earlier instant the collection is empty:

```sdbql
FOR p IN prices SYSTEM_TIME AS OF "2020-01-01T00:00:00Z"
  RETURN p._key
```

```result
[]
```

## A removed document is still in the past {#removed}

Removing a document writes one more version, which says it is gone.

```sdbql
REMOVE "hobbit" IN prices
  RETURN OLD.price
```

```result
8.5
```

The present no longer has it:

```sdbql
FOR p IN prices
  SORT p._key
  RETURN p._key
```

```result
["dune", "sapiens"]
```

The instant before the removal does:

```sdbql
LET removal = FIRST(DOC_HISTORY("prices", "hobbit"))
FOR p IN prices SYSTEM_TIME AS OF { micros: removal.ts_micros - 1 }
  SORT p._key
  RETURN p._key
```

```result
["dune", "hobbit", "sapiens"]
```

## A collection that is not versioned has no past {#not-versioned}

`customers` keeps no versions. Reading it as of any instant, now included,
returns nothing, and it is not an error:

```sdbql
FOR c IN customers SYSTEM_TIME AS OF DATE_NOW()
  RETURN c.name
```

```result
[]
```

An empty result from `SYSTEM_TIME AS OF` first means: check that the
collection is versioned. [Documents: time travel](/docs/documents) shows
how to turn versioning on. A columnar collection cannot keep versions, and
there the clause fails the query instead.

## A filter on `_key` reads the present {#key-filter}

> In 3.4.0, `SYSTEM_TIME AS OF` is not applied when the `FOR` is answered
> from an index: a `FILTER` on `_key`, or on a field that has an index,
> returns the documents as they are now.

The price of `dune` right before its change was 9.99. With a filter on the
key, the same `FOR` returns today's price:

```sdbql
LET change = FIRST(DOC_HISTORY("prices", "dune"))
FOR p IN prices SYSTEM_TIME AS OF { micros: change.ts_micros - 1 }
  FILTER p._key == "dune"
  RETURN p.price
```

```result
[11.5]
```

For one document, ask [[DOC_AS_OF]], which reads the history of that key:

```sdbql
LET change = FIRST(DOC_HISTORY("prices", "dune"))
RETURN DOC_AS_OF("prices", "dune", { micros: change.ts_micros - 1 }).price
```

```result
9.99
```

A filter on a field without an index is applied to the past documents, as
is everything in the first queries of this page. `VALID_TIME` is skipped in
the same cases.

## VALID_TIME {#valid-time}

`SYSTEM_TIME` is about when the database stored something. `VALID_TIME` is
about dates you store yourself: the period a price, a contract or a rate
applies to. It reads two fields of each document, `valid_from` and
`valid_to`, as milliseconds since the epoch, and needs no versioning.

Add two dated prices for the same book:

```sdbql
FOR p IN [
  { _key: "dune-2024", book: "books/dune", price: 8.99,
    valid_from: DATE_TIMESTAMP("2024-01-01T00:00:00Z"),
    valid_to: DATE_TIMESTAMP("2024-12-31T23:59:59Z") },
  { _key: "dune-2025", book: "books/dune", price: 10.99,
    valid_from: DATE_TIMESTAMP("2025-01-01T00:00:00Z") }
]
  INSERT p INTO prices
  RETURN { key: NEW._key, valid_from: NEW.valid_from, valid_to: NEW.valid_to }
```

```result
[
  {
    "key": "dune-2024",
    "valid_from": 1704067200000,
    "valid_to": 1735689599000
  },
  {"key": "dune-2025", "valid_from": 1735689600000, "valid_to": null}
]
```

`VALID_TIME AS OF time` keeps the documents for which
`valid_from <= time <= valid_to`:

```sdbql
FOR p IN prices VALID_TIME AS OF DATE_TIMESTAMP("2024-06-01T00:00:00Z")
  FILTER p.book == "books/dune"
  SORT p._key
  RETURN { key: p._key, price: p.price }
```

```result
[
  {"key": "dune", "price": 11.5},
  {"key": "dune-2024", "price": 8.99}
]
```

A missing bound is open. `dune-2025` has no `valid_to` and is valid from
2025 on; the first `dune` document has neither field and is valid at any
time, which is why it is in the answer above.

`VALID_TIME FROM start TO end` keeps the documents whose period overlaps
the range, bounds included:

```sdbql
FOR p IN prices
  VALID_TIME FROM DATE_TIMESTAMP("2024-12-01T00:00:00Z") TO DATE_TIMESTAMP("2025-01-31T00:00:00Z")
  FILTER p.book == "books/dune"
  SORT p._key
  RETURN p._key
```

```result
["dune", "dune-2024", "dune-2025"]
```

## VALID_TIME reads numbers only {#valid-time-numbers}

Unlike `SYSTEM_TIME`, `VALID_TIME` does not parse dates. A time given as
text is read as 0, the first of January 1970, and nothing says so: the
query below returns the one document that has no `valid_from`, not the
price of June 2024.

```sdbql
FOR p IN prices VALID_TIME AS OF "2024-06-01T00:00:00Z"
  FILTER p.book == "books/dune"
  SORT p._key
  RETURN p._key
```

```result
["dune"]
```

The same goes for the fields: a `valid_from` or `valid_to` stored as text
counts as a missing bound. Store both as milliseconds, and convert the
time you ask for with [[DATE_TIMESTAMP]].

## Where the two clauses are written {#where}

Directly after the collection name, `SYSTEM_TIME` first when both are
given, then [[sample]] and `OPTIONS` if the `FOR` has them. The other
order is a parse error:

```sdbql
FOR p IN prices VALID_TIME AS OF DATE_NOW() SYSTEM_TIME AS OF DATE_NOW()
  RETURN p._key
```

```error
Unexpected token: Identifier("SYSTEM_TIME"). Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE
```

They apply to a collection named in the `FOR`: not to an array, a
[[subqueries|subquery]] or a [[traversals|traversal]]. What follows is an
ordinary query: [[filter]], [[sort]], [[collect]] and the rest work on the
documents read. A `FOR` nested in another can read as of a time taken from
the outer row.

## The functions {#functions}

Four functions read the same history, each on its own page:

- [[DOC_AS_OF]] returns one document as it was at an instant;
- [[DOC_HISTORY]] returns every version of one document;
- [[SNAPSHOT_DIFF]] returns what was inserted, updated and deleted between
  two instants;
- [[VERSION_TAG]] returns a named instant, to read as of a release or a
  closing date instead of a timestamp.

`ASOF JOIN` is something else: it matches each row with the nearest row of
another collection by time. It is described in [[joins]].

## Cost {#cost}

- `SYSTEM_TIME AS OF` reads every stored version of every document of the
  collection and keeps, for each key, the newest one at the instant. Its
  cost follows the size of the history, not of the result, and a
  [[limit]] is applied after that pass.
- A document keeps its 100 newest versions (`SOLIDB_MAX_VERSIONS`). An
  instant older than the oldest version still kept of a document does not
  find that document, even though it existed then.
- `VALID_TIME` is a filter applied to a scan of the whole collection: it
  reads no index, and a [[limit]] is applied after it.
