title: INSERT
summary: Stores a new document in a collection, or many documents when it follows a `FOR`.
group: Writing
order: 51
syntax: INSERT document INTO collection [OPTIONS { … }] [RETURN NEW]

`INSERT` stores `document`, an object, as a new document of `collection`.
`RETURN NEW` hands back what was stored.

```sdbql
INSERT { _key: "gus", name: "Gus Lind", city: "Oslo", country: "NO", tier: "bronze" } INTO customers
  RETURN { key: NEW._key, name: NEW.name }
```

```result
{"key": "gus", "name": "Gus Lind"}
```

What `INSERT` shares with the other write statements (`INTO` and `IN`,
`OPTIONS`, the counters, atomicity, the system fields) is on [[writes]].

## The key: given or generated

A document with a `_key` is stored under that key. The key is a string, and
no other document of the collection may have it.

A document without `_key` gets one from the server: a UUID of version 7, 36
characters that start with the time of the insert, to the millisecond, so
generated keys sort by time of creation. Ask for it with `RETURN NEW._key`:

```sdbql
INSERT { name: "Hana Sato", city: "Kyoto" } INTO customers
  RETURN NEW._key
```

```volatile
"01a24809-0921-795c-b185-72ed9f29f740"
```

A key that is not a string is refused. A number is not converted:

```sdbql
INSERT { _key: 42, name: "Hana Sato" } INTO customers
```

```error
_key must be a string
```

When a document has a natural identifier, build the key from it
(`_key: CONCAT(o.store, "-", o.day)`): the same data then always lands on
the same document, which is what [[upsert]] and `overwriteMode` need.

## Many documents: INSERT in a FOR

After a [[for]], `INSERT` stores one document for each row. The loop can
run over a range or an array, and the document is computed for each row:

```sdbql
FOR hour IN 15..17
  INSERT {
    _key: CONCAT("lyon-", hour),
    store: "lyon",
    ts: CONCAT("2024-12-06T", hour, ":00:00Z"),
    visitors: null
  } INTO footfall
  RETURN { key: NEW._key, ts: NEW.ts }
```

```result
[
  {"key": "lyon-15", "ts": "2024-12-06T15:00:00Z"},
  {"key": "lyon-16", "ts": "2024-12-06T16:00:00Z"},
  {"key": "lyon-17", "ts": "2024-12-06T17:00:00Z"}
]
```

To load documents that a program holds, pass them all in one
[[bind-variables|bind variable]] and loop over it. One query stores them
all:

```sdbql
FOR row IN @rows
  INSERT row INTO customers
  RETURN { key: NEW._key, name: NEW.name }
```

```bind
{"rows": [{"_key": "gus", "name": "Gus Lind", "tier": "bronze"}, {"_key": "hana", "name": "Hana Sato", "tier": "silver"}]}
```

```result
[
  {"key": "gus", "name": "Gus Lind"},
  {"key": "hana", "name": "Hana Sato"}
]
```

A single document is passed the same way: `INSERT @doc INTO customers`.

The loop can also read a collection, which copies or derives documents
inside the server. This records an event for each book that is out of
stock:

```sdbql
FOR b IN books
  FILTER b.stock == 0
  INSERT { _key: CONCAT("restock-", b._key), type: "restock", sku: b._key } INTO events
  SORT NEW._key
  RETURN NEW._key
```

```result
["restock-foundation", "restock-gene"]
```

The documents of one statement are written as one batch. It is the fast way
to load data, and it is all or nothing: see
[What is atomic](/docs/sdbql/writes#atomic).

## A key that already exists

`INSERT` never overwrites by itself. A `_key` that is taken fails the
statement with a conflict (HTTP 409):

```sdbql
INSERT { _key: "ada", name: "Ada Lovelace" } INTO customers
```

```error
Document with _key 'ada' already exists
```

In a loop, the whole statement fails and none of its documents is stored.
The same holds for two rows of the loop that carry the same `_key`.

A unique index is checked in the same way, against the stored documents and
between the documents of the statement: the second document with a value
already used is refused ("Unique constraint violated"). See
[Indexes](/docs/indexes).

To write over the stored document instead, choose an `overwriteMode`. To
skip the rows that fail, use `ignoreErrors`. Both are below.

## overwriteMode: when the key exists

`OPTIONS { overwriteMode: … }` says what to do with a document whose `_key`
is already stored. The default, `"conflict"`, fails the statement. The three
other modes write:

| `overwriteMode` | The stored document | `NEW` | `OLD` |
|---|---|---|---|
| `"ignore"` | Stays as it is. | `null` | The stored document |
| `"update"` | Is merged with the new one, as [[update]] does. | The merged document | The document before |
| `"replace"` | Is replaced by the new one, as [[replace]] does. | The new document | The document before |

A key that is not stored is inserted in every mode, with `OLD` `null`. A
document without `_key` is always a plain insert.

With `"ignore"` the first writer wins, and `NEW` tells whether this
statement was the first:

```sdbql
INSERT { _key: "ada", name: "Ada Lovelace" } INTO customers OPTIONS { overwriteMode: "ignore" }
  RETURN { stored: NEW, kept: OLD.name }
```

```result
{"kept": "Ada Morel", "stored": null}
```

With `"update"` the fields given are written and the others stay:

```sdbql
INSERT { _key: "ada", tier: "platinum" } INTO customers OPTIONS { overwriteMode: "update" }
  RETURN { name: NEW.name, tier: NEW.tier, was: OLD.tier }
```

```result
{"name": "Ada Morel", "tier": "platinum", "was": "gold"}
```

With `"replace"` the stored document is gone, apart from its `_key`. Ada
has no city any more:

```sdbql
INSERT { _key: "ada", name: "Ada Lovelace" } INTO customers OPTIONS { overwriteMode: "replace" }
  RETURN { name: NEW.name, city: NEW.city, was: OLD.name }
```

```result
{"city": null, "name": "Ada Lovelace", "was": "Ada Morel"}
```

`"update"` in a loop is an import that can be run twice. `OLD` tells the
rows that were already there:

```sdbql
FOR row IN @rows
  INSERT row INTO customers OPTIONS { overwriteMode: "update" }
  RETURN { key: NEW._key, existed: OLD != null, city: NEW.city }
```

```bind
{"rows": [{"_key": "ada", "city": "Nice"}, {"_key": "gus", "name": "Gus Lind", "city": "Oslo"}]}
```

```result
[
  {"city": "Nice", "existed": true, "key": "ada"},
  {"city": "Oslo", "existed": false, "key": "gus"}
]
```

`keepNull: false` and `mergeObjects: true` apply to the merge of `"update"`,
with the meaning they have for [[update]]. They change nothing when the
document is new: a `null` given to a plain insert is stored.
`overwrite: true` is an older spelling of `overwriteMode: "replace"`.

When the document to insert and the change to make differ (insert a counter
at 1, otherwise add 1), use [[upsert]].

## Skipping the rows that fail

`OPTIONS { ignoreErrors: true }` skips a row that cannot be inserted and
carries on with the next one. The skipped row returns nothing:

```sdbql
FOR key IN ["kai", "ada", "lea"]
  INSERT { _key: key, name: UPPER(key) } INTO customers OPTIONS { ignoreErrors: true }
  RETURN NEW._key
```

```result
["kai", "lea"]
```

It covers more than `overwriteMode: "ignore"` does: a `_key` that is taken,
a unique value that is taken, a value that is not an object, an edge without
its ends. `overwriteMode: "ignore"` only looks at the `_key`, and a unique
index still fails the statement.

## Inserting an edge

An edge is a document of an edge collection with two more fields: `_from`
and `_to`, each the `collection/key` of a vertex. `follows` is an edge
collection between customers. Once the edge is stored, a
[[traversals|traversal]] follows it:

```sdbql
INSERT { _from: "customers/ben", _to: "customers/dmitri", since: 2025 } INTO follows
LET ben_follows = (
  FOR v IN 1..1 OUTBOUND "customers/ben" follows
    SORT v.name
    RETURN v.name
)
RETURN ben_follows
```

```result
["Dmitri Petrov", "Emma Schmidt"]
```

Both ends are required, and each must be a string:

```sdbql
INSERT { _from: "customers/ben", since: 2025 } INTO follows
```

```error
Edge document must have a _to field
```

The ends are not looked up. An edge to `customers/nobody` is stored, and a
traversal skips it because there is no such vertex. To have the server
refuse it, declare a foreign key on the ends: see
[Foreign keys](/docs/foreign-keys). In a collection that is not an edge
collection, `_from` and `_to` are ordinary fields.

## What can be inserted

An object. Any other value is refused, also in a loop, where the mistake is
usually to insert the loop variable instead of an object built from it:

```sdbql
FOR sku IN ["dune", "hobbit"]
  INSERT sku INTO events
```

```error
the document must be an object, got a string
```

The fields `_id`, `_rev`, `_created_at` and `_updated_at` are the server's:
values given for them are dropped. See [[writes]].

## A collection that does not exist

`INSERT` does not create its collection. The query fails, and the message
is the name of the missing collection (error type `CollectionNotFound`, HTTP
404):

```sdbql
INSERT { name: "first" } INTO wishlists
```

```error
wishlists
```

Create the collection first. The document API is different:
`POST /_api/database/{db}/document/{collection}` creates the collection on
its first document. See [Documents](/docs/documents).

## RETURN NEW

`NEW` is the stored document, with the fields the server added:

```sdbql
INSERT { _key: "gus", name: "Gus Lind" } INTO customers
  RETURN NEW
```

```volatile
{
  "_created_at": "2026-12-05T21:08:01.574475805+00:00",
  "_id": "bookshop:customers/gus",
  "_key": "gus",
  "_rev": "76cce0a5-a941-4485-a494-3ae272027e22",
  "_updated_at": "2026-12-05T21:08:01.574475805+00:00",
  "name": "Gus Lind"
}
```

In a loop, `RETURN` gives one row for each document, in the order of the
loop. `OLD` exists too: it is `null`, except with an `overwriteMode`.
