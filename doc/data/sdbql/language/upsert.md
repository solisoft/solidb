title: UPSERT
summary: Updates the document a search finds, or inserts a new one when it finds none.
group: Writing
order: 54
syntax: UPSERT search INSERT document UPDATE | REPLACE patch IN collection [OPTIONS { … }] [RETURN OLD | NEW]
keep: true

`UPSERT` looks for one document. When it finds it, `patch` is merged into
it, as [[update]] does. When it does not, `document` is stored, as
[[insert]] does. All three parts are required.

`footfall` holds one document per store and per hour. This counts a visitor
in Lyon at 15:00, an hour that has no document yet:

```sdbql
UPSERT { _key: "lyon-15" }
  INSERT { _key: "lyon-15", store: "lyon", ts: "2024-12-06T15:00:00Z", visitors: 1 }
  UPDATE { visitors: OLD.visitors + 1 }
  IN footfall
  RETURN { visitors: NEW.visitors, created: OLD == null }
```

```result
{"created": true, "visitors": 1}
```

The same query a second time finds the document and takes the other branch:

```sdbql
UPSERT { _key: "lyon-15" }
  INSERT { _key: "lyon-15", store: "lyon", ts: "2024-12-06T15:00:00Z", visitors: 1 }
  UPDATE { visitors: OLD.visitors + 1 }
  IN footfall
  RETURN { visitors: NEW.visitors, created: OLD == null }
```

```result
{"created": false, "visitors": 2}
```

What `UPSERT` shares with the other write statements (`INTO` and `IN`,
`OPTIONS`, the counters, atomicity) is on [[writes]].

> The examples of this page run one after the other on the same copy of the
> sample data: an example sees what the ones before it wrote.

## How the search finds the document

`search` is not a filter. It finds its document in one of two ways, and
never scans the collection.

**By key.** The search is `{ _key: … }`, `{ _id: … }` or the key as a
string. These two statements find the document of the examples above:

```sdbql
UPSERT "lyon-15"
  INSERT { _key: "lyon-15", visitors: 1 }
  UPDATE { visitors: OLD.visitors + 1 }
  IN footfall
  RETURN NEW.visitors
```

```result
3
```

```sdbql
UPSERT { _id: "footfall/lyon-15" }
  INSERT { _key: "lyon-15", visitors: 1 }
  UPDATE { visitors: OLD.visitors + 1 }
  IN footfall
  RETURN NEW.visitors
```

```result
4
```

**By a unique index.** When the search names exactly the fields of a unique
index, the document is looked up in that index: `{ email: @email }` for an
index on `email`, `{ tenant: @t, login: @l }` for an index on both fields.
See [Indexes](/docs/indexes). The sample collections have no unique index.

When the search holds a `_key`, the key decides alone and the other fields
are not compared. Ada is `gold`; a search for a `bronze` Ada finds her all
the same:

```sdbql
UPSERT { _key: "ada", tier: "bronze" }
  INSERT { _key: "ada", name: "Ada Morel" }
  UPDATE { matched: true }
  IN customers
  RETURN { matched: NEW.matched, tier: NEW.tier }
```

```result
{"matched": true, "tier": "gold"}
```

## A search on any other field inserts every time

A search that is neither a key nor the fields of a unique index finds
nothing, whatever the collection holds. The `INSERT` branch runs, on every
run. Ada has this email address, and `email` has no unique index:

```sdbql
UPSERT { email: "ada@example.com" }
  INSERT { email: "ada@example.com", visits: 1 }
  UPDATE { visits: OLD.visits + 1 }
  IN customers
  RETURN { found: OLD != null, is_ada: NEW._key == "ada" }
```

```result
{"found": false, "is_ada": false}
```

Two customers now have the address, and a third appears at each run:

```sdbql
FOR c IN customers
  FILTER c.email == "ada@example.com"
  SORT c.name
  RETURN { name: c.name, visits: c.visits }
```

```result
[
  {"name": null, "visits": 1},
  {"name": "Ada Morel", "visits": null}
]
```

There are two ways out. A unique index on the field makes the search above
find Ada, and makes a duplicate impossible whoever writes. The search must
then name the fields of the index and no other: with one field more, nothing
is found, the `INSERT` runs, and the index refuses it ("Unique constraint
violated"). The other way needs no index: a key that says what the document
is.

## The safe pattern: a deterministic key

Build the `_key` from what identifies the document, and search by it. One
footfall document per store and hour gets the key `store-hour`. The same
reading then lands on the same document however many times it is sent, and
two readings of the same hour cannot make two documents.

After a [[for]], `UPSERT` runs once for each row. Lyon at 11:00 exists, with
no count; Madrid at 09:00 does not:

```sdbql
FOR reading IN @readings
  LET key = CONCAT(reading.store, "-", reading.hour)
  UPSERT { _key: key }
    INSERT {
      _key: key,
      store: reading.store,
      ts: CONCAT("2024-12-06T", reading.hour, ":00:00Z"),
      visitors: reading.visitors
    }
    UPDATE { visitors: reading.visitors }
    IN footfall
  RETURN { key, visitors: NEW.visitors, created: OLD == null }
```

```bind
{"readings": [{"store": "lyon", "hour": "11", "visitors": 24}, {"store": "madrid", "hour": "09", "visitors": 7}]}
```

```result
[
  {"created": false, "key": "lyon-11", "visitors": 24},
  {"created": true, "key": "madrid-09", "visitors": 7}
]
```

The response's counters tell the two branches apart: here `inserted` is 1
and `updated` is 1.

## The INSERT document needs the key too

The document of the `INSERT` part is stored as it is written. Nothing of the
search is copied into it, `_key` included. Without a `_key` of its own, the
new document gets a generated key, the next run does not find it, and
another one is inserted:

```sdbql
UPSERT { _key: "lyon-16" }
  INSERT { store: "lyon", visitors: 1 }
  UPDATE { visitors: OLD.visitors + 1 }
  IN footfall
  RETURN { key_is_lyon_16: NEW._key == "lyon-16", created: OLD == null }
```

```result
{"created": true, "key_is_lyon_16": false}
```

Repeat in the `INSERT` document every field the search relies on.

## OLD and NEW

| Branch taken | `OLD` | `NEW` |
|---|---|---|
| `UPDATE` or `REPLACE` | The document found | The document after the write |
| `INSERT` | `null` | The stored document |

`OLD == null` after the statement tells that the document was created.

`OLD` is also bound inside the `UPDATE` expression, where it is the document
found: `UPDATE { visitors: OLD.visitors + 1 }` adds to the stored value.
It is the only write statement whose own expression can read `OLD`. It is
not bound inside the `INSERT` document, and `NEW` is bound in neither.

## REPLACE instead of UPDATE

With `REPLACE` in place of `UPDATE`, the document found is replaced by the
third expression instead of merged with it, as [[replace]] does. Ben keeps
his key and loses every field not given:

```sdbql
UPSERT { _key: "ben" }
  INSERT { _key: "ben", name: "Ben Okafor" }
  REPLACE { name: "Ben Okafor", tier: "gold" }
  IN customers
  RETURN UNSET(NEW, "_id", "_rev", "_created_at", "_updated_at")
```

```result
{"_key": "ben", "name": "Ben Okafor", "tier": "gold"}
```

## Options

`keepNull: false` and `mergeObjects: true` apply to the `UPDATE` branch,
with the meaning they have for [[update]]:

```sdbql
UPSERT { _key: "paris" }
  INSERT { _key: "paris", name: "Paris Marais" }
  UPDATE { location: { lat: 48.86 } }
  IN stores OPTIONS { mergeObjects: true }
  RETURN NEW.location
```

```result
{"lat": 48.86, "lon": 2.3622}
```

`ignoreErrors: true` skips a row whose write fails. `overwriteMode` belongs
to `INSERT` alone and is a parse error here.

## All three parts are required

There is no short form. An `UPSERT` without its `INSERT` part, or without
its `UPDATE` or `REPLACE` part, does not parse:

```sdbql
UPSERT { _key: "ada" }
  UPDATE { visits: 1 }
  IN customers
```

```error
Expected Insert, got Update
```

When one document serves for both branches, [[insert]] with
`OPTIONS { overwriteMode: "update" }` says the same in one part. `UPSERT` is
for the cases where the two differ (start a counter at 1, otherwise add 1),
or where the update needs `OLD`.

## Two UPSERTs at the same time

Outside a transaction, an `UPSERT` by key or by a unique index lands on one
document whatever runs beside it. When another query creates the document
first, or changes it between this statement's read and its write, the row
is evaluated again on the current document, under its lock. Eight clients
each running `UPDATE { n: OLD.n + 1 }` 25 times on a key that does not exist
yet leave one document with `n` at 200.

A search that finds nothing by design (see above) has no such guard: two
runs insert two documents.

`UPSERT` writes one row at a time. In a loop, an error on one row leaves the
rows before it written: see [What is atomic](/docs/sdbql/writes#atomic).
For transactions, see [Transactions](/docs/transactions).
