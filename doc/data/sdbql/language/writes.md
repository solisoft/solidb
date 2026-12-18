title: How writes work
summary: What the five write statements share: the target collection, `OLD` and `NEW`, `OPTIONS`, writes in a loop, and what is atomic.
group: Writing
order: 50
syntax: INSERT | UPDATE | REPLACE | UPSERT | REMOVE … IN collection [OPTIONS { … }] [RETURN …]
keep: true

Five statements change stored documents. Each one names a collection, writes
one document for every row that reaches it, and can hand back the document
as it was (`OLD`) and as it is now (`NEW`).

| Statement | What it writes |
|---|---|
| [[insert]] | A new document. |
| [[update]] | Some fields of a stored document. The other fields stay. |
| [[replace]] | A stored document, whole. The fields not given are gone. |
| [[upsert]] | An update when the document exists, an insert when it does not. |
| [[remove]] | Nothing: the document is deleted. |

```sdbql
UPDATE "foundation" WITH { stock: 5 } IN books
  RETURN { title: NEW.title, was: OLD.stock, now: NEW.stock }
```

```result
{"now": 5, "title": "Foundation", "was": 0}
```

This page covers what the five have in common. Each statement's own page
covers the rest.

> The examples of this page run one after the other on the same copy of the
> sample data: an example sees what the ones before it wrote.

## INTO and IN

The collection is named after `INTO` or `IN`. The two words mean the same in
all five statements: `INSERT … IN customers` and `REMOVE … INTO customers`
are both accepted. By habit, `INTO` goes with `INSERT` and `IN` with the
others.

```sdbql
INSERT { _key: "e11", user: "ben", type: "checkout", ts: 1733486520000 } IN events
  RETURN NEW.type
```

```result
"checkout"
```

The name is part of the query text. A [[bind-variables|bind variable]] or a
string in its place is a parse error; a name that needs quoting takes
backticks. The collection must exist: a write statement does not create it
(see [[insert]]).

```sdbql
INSERT { user: "ben", type: "view" } INTO @collection
```

```bind
{"collection": "events"}
```

```error
Expected collection name after INTO
```

## A write inside FOR: one statement for many documents {#bulk-writes}

Alone, a write statement runs once. After a [[for]], it runs once for every
row the loop hands it, after the loop's [[filter]]s and [[let]]s. That is
how many documents are written at once: one query and one round trip,
instead of one request per document. The loop can read a collection, an
array, a bind variable or a subquery.

```sdbql
FOR c IN customers
  FILTER c.tier == "gold"
  INSERT {
    _key: CONCAT("gift-", c._key),
    customer: c._key,
    store: "paris",
    status: "gift",
    total: 0
  } INTO orders
  SORT NEW._key
  RETURN NEW._key
```

```result
["gift-ada", "gift-chloe"]
```

A loop that produces no row writes nothing and is not an error.

The loop is read to its end before the statement writes its first document.
A query can therefore loop over the collection it writes to, and never meets
its own new documents. Here the cancelled order is copied into `orders`
while `orders` is being read:

```sdbql
FOR o IN orders
  FILTER o.status == "cancelled"
  INSERT {
    _key: CONCAT(o._key, "-again"),
    customer: o.customer,
    store: o.store,
    status: "reopened",
    total: o.total
  } INTO orders
  RETURN NEW._key
```

```result
["o4-again"]
```

## RETURN OLD and RETURN NEW {#old-new}

A write statement binds two names for the clauses that follow it. `OLD` is
the document before the write, `NEW` the document after it, system fields
included.

| Statement | `OLD` | `NEW` |
|---|---|---|
| `INSERT` | `null`; the document that was there, with an `overwriteMode` | The stored document; `null` when `overwriteMode: "ignore"` kept the old one |
| `UPDATE`, `REPLACE` | The document before the write | The document after it |
| `UPSERT` | The document found, or `null` when it was inserted | The stored document |
| `REMOVE` | The removed document | Not bound |

```sdbql
UPDATE "dune" WITH { price: 13.9 } IN books
  RETURN { title: NEW.title, was: OLD.price, now: NEW.price }
```

```result
{"now": 13.9, "title": "Dune", "was": 12.9}
```

`RETURN` is optional. Without it the query answers an empty list, and the
[counters](#counters) say what was written:

```sdbql
UPDATE "hobbit" WITH { price: 11.5 } IN books
```

```result
[]
```

`RETURN` takes any expression, not only `OLD` and `NEW`. The loop variable is
still there, and still holds the document as the loop read it, before the
write.

`OLD` is read from storage only when the query names it. A statement whose
`RETURN` names `OLD`, or `NEW` after an `UPDATE`, writes its rows one at a
time instead of in one batch, which changes [what is atomic](#atomic).

Both names are set by the statement, whatever was there before: a variable
that a `LET` called `OLD` or `NEW` is overwritten. A statement's own
expressions cannot read its `OLD` or its `NEW`:
`UPDATE "dune" WITH { stock: OLD.stock + 1 } IN books` fails with "Variable
'OLD' not found". The one exception is `OLD` in the `UPDATE` part of an
[[upsert]].

## After the write: FILTER, SORT, COLLECT

The clauses written after a write statement work on the rows it wrote, and
can read `OLD` and `NEW`. A [[collect]] there counts or groups what was
changed:

```sdbql
FOR o IN orders
  FILTER o.status == "paid"
  UPDATE o WITH { status: "archived" } IN orders
  COLLECT store = NEW.store WITH COUNT INTO archived
  SORT store
  RETURN { store, archived }
```

```result
[
  {"archived": 3, "store": "berlin"},
  {"archived": 1, "store": "lyon"},
  {"archived": 2, "store": "paris"}
]
```

A `FILTER` or a `LIMIT` after the statement trims the rows that are
returned, not the documents that are written: those are already stored.

## OPTIONS {#options}

Every write statement takes an `OPTIONS { … }` object after the collection
name, before `RETURN`.

| Option | Statements | Effect |
|---|---|---|
| `ignoreErrors: true` | All five | A row whose write fails (a missing document, a key or a unique value that is taken, an invalid document or selector) is skipped and returns no row. Without it, the statement fails. |
| `keepNull: false` | `UPDATE`, `UPSERT`, `INSERT` with `overwriteMode: "update"` | A field set to `null` in the patch is removed instead of stored as `null`. Default `true`. |
| `mergeObjects: true` | `UPDATE`, `UPSERT`, `INSERT` with `overwriteMode: "update"` | A nested object in the patch is merged into the stored one instead of replacing it. Default `false`. |
| `overwriteMode` | `INSERT` | What to do when the `_key` exists: `"conflict"` (the default, fail), `"ignore"`, `"replace"` or `"update"`. `overwrite: true` is read as `"replace"`. |

[[update]] shows `keepNull` and `mergeObjects`, [[insert]] shows
`overwriteMode`. `keepNull` and `mergeObjects` are accepted by `REPLACE` and
`REMOVE` too, where they change nothing.

A key the statement does not know is a parse error, so a misspelt option
cannot be ignored silently:

```sdbql
UPDATE "ada" WITH { phone: null } IN customers OPTIONS { keepNulls: false }
```

```error
Unknown UPDATE option 'keepNulls'. Supported: ignoreErrors, keepNull, mergeObjects
```

The values are literals, written in the query. A bind variable is refused:

```sdbql
REMOVE @key IN customers OPTIONS { ignoreErrors: @quiet }
```

```bind
{"key": "ada", "quiet": true}
```

```error
REMOVE OPTIONS value for 'ignoreErrors' must be a literal
```

Seven options of AQL that have no meaning in SoliDB are accepted and ignored,
so that a query written for ArangoDB runs unchanged: `waitForSync`,
`ignoreRevs`, `exclusive`, `refillIndexCaches`, `readOwnWrites`, `indexHint`
and `forceIndexHint`.

`ignoreErrors` skips errors about one document. An error in an expression,
such as a function given the wrong type, still fails the query.

## The first or last N rows {#after-sort-limit}

A write statement can follow [[sort]] and [[limit]]. It then acts on the
rows that are left, in sorted order, and its `RETURN` follows that order.
This removes the three oldest events:

```sdbql
FOR e IN events
  SORT e.ts
  LIMIT 3
  REMOVE e IN events
  RETURN OLD._key
```

```result
["e1", "e7", "e8"]
```

And this flags the two books with the largest stock:

```sdbql
FOR b IN books
  SORT b.stock DESC
  LIMIT 2
  UPDATE b WITH { featured: true } IN books
  RETURN { title: NEW.title, stock: NEW.stock }
```

```result
[
  {"stock": 21, "title": "The Hobbit"},
  {"stock": 14, "title": "Dune"}
]
```

The loop before the `SORT` may hold `FOR`, `FILTER` and `LET`, and `LET`s
may follow the `LIMIT`. With a [[collect]], a [[joins|join]], a
[[traversals|graph traversal]] or another write statement before the
`SORT`, the query is refused:

```sdbql
FOR o IN orders
  COLLECT customer = o.customer AGGREGATE spent = SUM(o.total)
  SORT spent DESC
  LIMIT 1
  UPDATE customer WITH { top_spender: true } IN customers
  RETURN NEW.name
```

```error
a mutation after SORT/LIMIT is accepted when the loop before it holds only FOR, FILTER and LET, not COLLECT: put the sorted rows in a subquery, FOR d IN (FOR x IN … SORT … LIMIT … RETURN x) UPDATE d … IN …
```

Do what the message says: sort and limit in a [[subqueries|subquery]], and
loop over its result.

```sdbql
FOR top IN (
    FOR o IN orders
      COLLECT customer = o.customer AGGREGATE spent = SUM(o.total)
      SORT spent DESC
      LIMIT 1
      RETURN { customer, spent }
  )
  UPDATE top.customer WITH { top_spender: true } IN customers
  RETURN { name: NEW.name, top_spender: NEW.top_spender }
```

```result
[
  {"name": "Chloé Lefèvre", "top_spender": true}
]
```

Through 3.3.0 only the subquery form parsed.

One difference under load. An `UPDATE` that names the variable of a plain
`FOR` copes with a document that another query changed in the meantime (see
[[update]]). After `SORT` or `LIMIT`, and in the subquery form, it cannot:
the statement fails with a conflict (HTTP 409, "changed while this query
ran"), nothing is lost, and the query is to be run again.

## Several write statements in one query

A query can hold any number of write statements, on the same collection or
on different ones. They run in the order written, each one for all the rows
before the next one starts. Here every pending order is marked as paid, and
an event is recorded for each:

```sdbql
FOR o IN orders
  FILTER o.status == "pending"
  UPDATE o WITH { status: "paid" } IN orders
  INSERT { user: o.customer, type: "payment", order: o._key } INTO events
  RETURN { order: o._key, event: NEW.type }
```

```result
[
  {"event": "payment", "order": "o6"}
]
```

`OLD` and `NEW` are those of the last statement: here `NEW` is the event,
not the order.

Two `UPDATE`s of the same loop variable do not work. The second one finds
that the document changed since the loop read it (the first one changed it)
and the query fails with a conflict that no retry gets past. Give the second
statement `NEW`, the document as the first one left it:

```sdbql
FOR b IN books
  FILTER b._key == "cosmos"
  UPDATE b WITH { stock: b.stock - 1 } IN books
  UPDATE NEW WITH { last_sale: "2024-12-06" } IN books
  RETURN { stock: NEW.stock, last_sale: NEW.last_sale }
```

```result
[
  {"last_sale": "2024-12-06", "stock": 4}
]
```

A write statement cannot open a subquery (`(INSERT …)` is a parse error),
but a subquery that starts with `FOR` can hold one. It then runs once for
each row of the outer query:

```sdbql
FOR c IN customers
  FILTER c.tier == "gold"
  LET logged = (
    FOR kind IN ["audit"]
      INSERT { user: c._key, type: kind } INTO events
      RETURN NEW.type
  )
  SORT c._key
  RETURN { customer: c._key, logged }
```

```result
[
  {"customer": "ada", "logged": ["audit"]},
  {"customer": "chloe", "logged": ["audit"]}
]
```

## Reading what the query wrote

Each clause sees what the clauses before it wrote. A subquery or a
[[DOCUMENT]] call placed after a write statement reads the new state:

```sdbql
LET before = LENGTH(FOR e IN events FILTER e.sku == "spqr" RETURN 1)
INSERT { user: "ada", type: "view", sku: "spqr" } INTO events
LET after = LENGTH(FOR e IN events FILTER e.sku == "spqr" RETURN 1)
RETURN { before, after }
```

```result
{"after": 2, "before": 1}
```

A variable bound before the write does not change. After an `UPDATE`, the
loop variable still holds the document as it was read; the new version is
`NEW`, or a fresh read:

```sdbql
FOR c IN customers
  FILTER c.tier == "silver"
  UPDATE c WITH { tier: "gold" } IN customers
  SORT c.name
  RETURN {
    name: c.name,
    read: c.tier,
    written: NEW.tier,
    stored: DOCUMENT("customers", c._key).tier
  }
```

```result
[
  {
    "name": "Ben Okafor",
    "read": "silver",
    "stored": "gold",
    "written": "gold"
  },
  {
    "name": "Emma Schmidt",
    "read": "silver",
    "stored": "gold",
    "written": "gold"
  }
]
```

## What is atomic {#atomic}

One statement, at most. A plain `INSERT`, `UPDATE` or `REMOVE` that follows
a `FOR` writes its documents as one batch: when one row cannot be written,
the statement fails and none of its rows is stored. `ada` exists, so `kai`
and `lea` are not inserted either:

```sdbql
FOR key IN ["kai", "ada", "lea"]
  INSERT { _key: key, name: UPPER(key) } INTO customers
```

```error
Document with _key 'ada' already exists
```

```sdbql
FOR c IN customers
  FILTER c._key IN ["kai", "lea"]
  RETURN c._key
```

```result
[]
```

These are written row by row instead, so an error leaves the rows before it
stored:

- a statement with `OPTIONS` (`ignoreErrors` decides row by row, on
  purpose);
- `REPLACE` and `UPSERT`;
- `UPDATE` with `NEW` or `OLD` in the rest of the query, `REMOVE` with
  `OLD`;
- up to 100 rows, a statement whose written value reads stored data (a
  subquery, `DOCUMENT()`), so that each row sees what the rows before it
  wrote. Above 100 rows such a statement is one batch again, and every row
  reads the collection as it was before the statement.

The same update as a batch would leave no customer checked. With
`RETURN NEW`, `ben` is written before `nobody` fails (the message of a
missing document is its key):

```sdbql
FOR key IN ["ben", "nobody", "emma"]
  UPDATE key WITH { checked: true } IN customers
  RETURN NEW._key
```

```error
nobody
```

```sdbql
FOR c IN customers
  FILTER c.checked == true
  RETURN c._key
```

```result
["ben"]
```

A query is not atomic as a whole. Each statement is applied when it runs:
if a later statement fails, or the `RETURN`, the earlier writes stay. This
`RETURN` fails because `REMOVE` binds no `NEW`, and the event is removed all
the same:

```sdbql
REMOVE "e10" IN events
  RETURN NEW.type
```

```error
Query execution error: Variable 'NEW' not found
```

```sdbql
FOR e IN events
  FILTER e._key == "e10"
  RETURN e._key
```

```result
[]
```

For all or nothing across statements, queries or collections, run them in a
transaction: see [Transactions](/docs/transactions). Inside a transaction,
`REPLACE` and any statement with `OPTIONS` are refused ("not supported
inside a transaction").

`EXPLAIN` in front of a write statement plans it and writes nothing; see
[[explain]].

## Counters in the response {#counters}

The answer to a query carries three numbers beside `result`: `inserted`,
`updated` and `deleted`. They count the documents the query wrote, whether
or not it has a `RETURN`.

| Counter | Counts |
|---|---|
| `inserted` | Documents stored by `INSERT`, and by `UPSERT` when nothing was found. |
| `updated` | Documents changed by `UPDATE` and `REPLACE`, by `UPSERT` when the document was found, and by `INSERT` when an `overwriteMode` wrote over a stored document. |
| `deleted` | Documents removed by `REMOVE`. |

A row skipped by `ignoreErrors`, or by `overwriteMode: "ignore"`, counts
nowhere. An `UPDATE` that changes no value still counts: the document gets a
new revision. A write made inside a subquery is not counted.

## System fields

The server owns five fields of every document.

| Field | Holds | Set |
|---|---|---|
| `_key` | The document's key, unique in its collection. | By the insert: yours, or generated. Never changes. |
| `_id` | The database, the collection and the key: `bookshop:customers/ada`. | By the server. |
| `_rev` | The revision, a new random identifier at every write. | By the server. |
| `_created_at` | When the document was inserted. | By the server, once. |
| `_updated_at` | When it was last written. | By the server, at every write. |

```sdbql
INSERT { name: "Hana Sato", city: "Kyoto" } INTO customers
  RETURN NEW
```

```volatile
{
  "_created_at": "2026-12-05T21:13:19.018106743+00:00",
  "_id": "bookshop:customers/01a2480d-e1aa-7254-96f9-1b2b96580a60",
  "_key": "01a2480d-e1aa-7254-96f9-1b2b96580a60",
  "_rev": "f9d85001-b638-47c5-847b-88e03eb800d1",
  "_updated_at": "2026-12-05T21:13:19.018106743+00:00",
  "city": "Kyoto",
  "name": "Hana Sato"
}
```

Only `_key` can be chosen, and only when inserting. The other four are
dropped from whatever a statement is given and written by the server:

```sdbql
INSERT {
  _key: "ivo",
  _id: "elsewhere/ivo",
  _rev: "mine",
  _created_at: "2020-01-01T00:00:00Z",
  name: "Ivo Marek"
} INTO customers
  RETURN {
    id: NEW._id,
    rev_kept: NEW._rev == "mine",
    created_kept: NEW._created_at == "2020-01-01T00:00:00Z"
  }
```

```result
{"created_kept": false, "id": "bookshop:customers/ivo", "rev_kept": false}
```

An update keeps `_key`, `_id` and `_created_at`, and renews the other two:

```sdbql
UPDATE "farid" WITH { city: "Lyon" } IN customers
  RETURN {
    key: NEW._key,
    created_kept: NEW._created_at == OLD._created_at,
    updated_later: NEW._updated_at > OLD._updated_at,
    rev_renewed: NEW._rev != OLD._rev
  }
```

```result
{
  "created_kept": true,
  "key": "farid",
  "rev_renewed": true,
  "updated_later": true
}
```

An edge has two more required fields, `_from` and `_to`. They are data: a
statement sets and changes them like any other field. See [[insert]].

## Where a write statement can be written

- Alone, or after [[for]], [[filter]], [[let]], [[collect]], a
  [[joins|join]] or a [[traversals|graph traversal]].
- After [[sort]] and [[limit]], when the loop before them holds only `FOR`,
  `FILTER` and `LET`.
- After another write statement.
- In a subquery that starts with `FOR`, not at the start of one.
- Before `FILTER`, `COLLECT`, `SORT`, `LIMIT` and `RETURN`, which then work
  on the rows written. After a statement that itself follows `SORT` or
  `LIMIT`, only `LET`, more write statements and `RETURN` are accepted.

## Returning changed documents

After INSERT, UPDATE, REPLACE, UPSERT or REMOVE, `RETURNING` is an alias for `RETURN`. It uses the same OLD and NEW bindings. For example, `INSERT {_key:"demo"} INTO events RETURNING NEW._key` returns the stored key. Use `RETURNING OLD` to read the removed document in the same statement.
