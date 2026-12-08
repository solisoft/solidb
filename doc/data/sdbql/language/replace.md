title: REPLACE
summary: Replaces a stored document with a new one: the fields not given are gone.
group: Writing
order: 53
syntax: REPLACE key [WITH document] IN collection [OPTIONS { … }] [RETURN OLD | NEW]

`REPLACE` stores `document` in place of the document that `key` names.
Nothing of the old document is kept, apart from its key and the fields the
server manages. Dmitri moves to Lisbon and, because the new document has no
`tier`, loses his:

```sdbql
REPLACE "dmitri" WITH { name: "Dmitri Petrov", city: "Lisbon", country: "PT" } IN customers
  RETURN { city: NEW.city, was: OLD.city, tier: NEW.tier, tier_was: OLD.tier }
```

```result
{"city": "Lisbon", "tier": null, "tier_was": "bronze", "was": "Madrid"}
```

What `REPLACE` shares with the other write statements (`OLD` and `NEW`,
`OPTIONS`, the counters, atomicity) is on [[writes]].

## Next to UPDATE: what disappears

[[update]] merges: the fields given are written, the others stay.

```sdbql
UPDATE "dmitri" WITH { city: "Lisbon" } IN customers
  RETURN UNSET(NEW, "_id", "_rev", "_created_at", "_updated_at")
```

```result
{
  "_key": "dmitri",
  "age": 52,
  "city": "Lisbon",
  "country": "ES",
  "email": "dmitri@example.net",
  "joined_at": "2024-01-09T08:00:00Z",
  "name": "Dmitri Petrov",
  "phone": null,
  "tags": [],
  "tier": "bronze"
}
```

`REPLACE` with the same object leaves a document that holds that object and
nothing else:

```sdbql
REPLACE "dmitri" WITH { city: "Lisbon" } IN customers
  RETURN UNSET(NEW, "_id", "_rev", "_created_at", "_updated_at")
```

```result
{"_key": "dmitri", "city": "Lisbon"}
```

Use `UPDATE` to change a few fields. Use `REPLACE` when the program holds
the whole document and what is stored must be exactly that, with no field
left over from an earlier version.

## What survives

The `_key`, the `_id` and `_created_at` are kept. `_rev` and `_updated_at`
are renewed, as by any write. Values given for these five fields in the new
document are dropped, a different `_key` included: a replacement cannot
rename a document.

```sdbql
REPLACE "ada" WITH { _key: "someone-else", name: "Ada Morel" } IN customers
  RETURN {
    key: NEW._key,
    id: NEW._id,
    created_kept: NEW._created_at == OLD._created_at,
    updated_later: NEW._updated_at > OLD._updated_at,
    rev_renewed: NEW._rev != OLD._rev
  }
```

```result
{
  "created_kept": true,
  "id": "bookshop:customers/ada",
  "key": "ada",
  "rev_renewed": true,
  "updated_later": true
}
```

## Without WITH: the document names its key

`REPLACE document IN collection` reads the key from the document's `_key`.
It is the form to use with a whole document held in a
[[bind-variables|bind variable]]: `REPLACE @doc IN customers`.

```sdbql
REPLACE { _key: "ben", name: "Ben Okafor", tier: "gold" } IN customers
  RETURN UNSET(NEW, "_id", "_rev", "_created_at", "_updated_at")
```

```result
{"_key": "ben", "name": "Ben Okafor", "tier": "gold"}
```

As for `UPDATE`, `key` is a `_key` string or an object with a `_key` field.
An object without one is an error, not a search.

## In a FOR: rebuilding documents

After a [[for]], `REPLACE` runs once for each row. The new document is an
expression: build it from the loop variable to keep only what is wanted.

```sdbql
FOR c IN customers
  FILTER c.country == "FR"
  REPLACE c WITH { name: c.name, city: c.city } IN customers
  SORT NEW.name
  RETURN UNSET(NEW, "_id", "_rev", "_created_at", "_updated_at")
```

```result
[
  {"_key": "ada", "city": "Lyon", "name": "Ada Morel"},
  {"_key": "chloe", "city": "Paris", "name": "Chloé Lefèvre"},
  {"_key": "farid", "city": "Paris", "name": "Farid Haddad"}
]
```

To drop one field and keep the rest, replace the document with itself minus
that field. [[UNSET]] returns a document without the fields named:

```sdbql
FOR c IN customers
  FILTER c.phone == null
  REPLACE c WITH UNSET(c, "phone") IN customers
  RETURN { name: NEW.name, has_phone: HAS(NEW, "phone") }
```

```result
[
  {"has_phone": false, "name": "Dmitri Petrov"}
]
```

`UPDATE … OPTIONS { keepNull: false }` removes a field as well; see
[[update]].

## A key that does not exist

`REPLACE` never inserts. A key that names no document fails the statement.
The message is the key, with the error type `DocumentNotFound` (HTTP 404):

```sdbql
REPLACE "nobody" WITH { name: "Nobody" } IN customers
```

```error
nobody
```

`OPTIONS { ignoreErrors: true }` skips such a row:

```sdbql
FOR key IN ["ben", "nobody"]
  REPLACE key WITH { name: UPPER(key) } IN customers OPTIONS { ignoreErrors: true }
  RETURN { key: NEW._key, name: NEW.name }
```

```result
[
  {"key": "ben", "name": "BEN"}
]
```

To store the document whether or not its key exists, use [[insert]] with
`OPTIONS { overwriteMode: "replace" }`, or the `REPLACE` form of
[[upsert]].

## Replacing an edge

`_from` and `_to` are fields like the others, so they go too. The new
document must give them again:

```sdbql
REPLACE "f1" WITH { since: 2020 } IN follows
```

```error
Edge document must have a _from field
```

## null and the merge options

The new document is stored as given. `keepNull` and `mergeObjects` are
accepted and change nothing, since nothing is merged: a `null` stays.

```sdbql
REPLACE "emma" WITH { name: "Emma Schmidt", phone: null } IN customers OPTIONS { keepNull: false }
  RETURN { has_phone: HAS(NEW, "phone") }
```

```result
{"has_phone": true}
```

## How it is written

`REPLACE` writes one row at a time. In a loop, an error on one row leaves
the rows before it replaced: see
[What is atomic](/docs/sdbql/writes#atomic).

When `REPLACE` names the document the loop read (`REPLACE c WITH …`) and
another query writes that document first, the row is evaluated again on the
current version, as for [[update]]: a replacement computed from the stored
values, `REPLACE b WITH MERGE(b, { stock: b.stock + 1 })`, loses no
concurrent change.

`REPLACE` is refused inside a transaction ("not supported inside a
transaction"); a plain `UPDATE` is accepted there. See
[Transactions](/docs/transactions).
