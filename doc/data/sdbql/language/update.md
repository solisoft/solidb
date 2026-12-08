title: UPDATE
summary: Changes some fields of a stored document and leaves the others as they are.
group: Writing
order: 52
syntax: UPDATE key [WITH patch] IN collection [OPTIONS { … }] [RETURN OLD | NEW]

`UPDATE` merges `patch`, an object, into the document that `key` names. The
fields of the patch are written. Every other field of the document stays.

```sdbql
UPDATE "ada" WITH { tier: "platinum", points: 120 } IN customers
  RETURN { name: NEW.name, tier: NEW.tier, points: NEW.points }
```

```result
{"name": "Ada Morel", "points": 120, "tier": "platinum"}
```

What `UPDATE` shares with the other write statements (`OLD` and `NEW`,
`OPTIONS`, the counters, atomicity) is on [[writes]].

## Naming the document: a key or a document

`key` is the document's `_key`, as a string, or an object that has a `_key`
field. The second form is how a loop variable, or a document held by the
program, is passed. Both the key and the patch can be
[[bind-variables|bind variables]]:

```sdbql
UPDATE @key WITH @patch IN customers
  RETURN { name: NEW.name, tier: NEW.tier }
```

```bind
{"key": "ben", "patch": {"tier": "gold"}}
```

```result
{"name": "Ben Okafor", "tier": "gold"}
```

The key is the `_key`, not the `_id`: `UPDATE "customers/ada" …` looks for a
document whose key is `customers/ada` and finds none.

`UPDATE` does not search. An object without `_key` is not a condition, it is
an error:

```sdbql
UPDATE { name: "Ada Morel" } WITH { tier: "platinum" } IN customers
```

```error
UPDATE: selector object must have a _key field
```

To update the documents that match a condition, find them with a `FOR` and
a `FILTER`, as shown below.

## Without WITH: the document is its own patch

`UPDATE document IN collection` reads the key from the document's `_key`
and merges the rest of the document. It is the short form when the program
holds the key and the changed fields together:

```sdbql
UPDATE { _key: "ben", tier: "gold" } IN customers
  RETURN { name: NEW.name, tier: NEW.tier, was: OLD.tier }
```

```result
{"name": "Ben Okafor", "tier": "gold", "was": "silver"}
```

With a bind variable it reads `UPDATE @doc IN customers`. A bare key has no
patch to give: `UPDATE "ben" IN customers` fails with "changes must be an
object".

## Many documents: FOR and FILTER

After a [[for]], `UPDATE` runs once for each row that passes the
[[filter]]s. Pass the loop variable as the key:

```sdbql
FOR c IN customers
  FILTER c.country == "DE"
  UPDATE c WITH { newsletter: true } IN customers
  SORT NEW.name
  RETURN { name: NEW.name, newsletter: NEW.newsletter }
```

```result
[
  {"name": "Ben Okafor", "newsletter": true},
  {"name": "Emma Schmidt", "newsletter": true}
]
```

When no document matches, nothing is written and the query answers an empty
list. Without a `FILTER`, every document of the collection is updated.

`UPDATE c._key WITH …` does the same as `UPDATE c WITH …`. The loop and the
statement may name different collections: loop over `orders`, update
`customers` with `UPDATE o.customer WITH … IN customers`.

## Computed updates

The patch is an expression, evaluated for each row. It can read the loop
variable, so a new value can depend on the stored one:

```sdbql
FOR b IN books
  FILTER b.genre == "fantasy"
  UPDATE b WITH { stock: b.stock - 1, price: ROUND(b.price * 1.1, 2) } IN books
  SORT NEW.title
  RETURN { title: NEW.title, stock: NEW.stock, price: NEW.price }
```

```result
[
  {"price": 9.79, "stock": 6, "title": "A Wizard of Earthsea"},
  {"price": 11.55, "stock": 20, "title": "The Hobbit"}
]
```

An array in the patch replaces the stored array. To add an element, compute
the new array from the stored one, with [[PUSH]] or [[APPEND]]:

```sdbql
FOR c IN customers
  FILTER c._key == "chloe"
  UPDATE c WITH { tags: PUSH(c.tags, "newsletter") } IN customers
  RETURN { was: OLD.tags, now: NEW.tags }
```

```result
[
  {"now": ["vip", "newsletter"], "was": ["vip"]}
]
```

With a literal key there is no variable that holds the stored document, and
`OLD` is not bound inside the patch:

```sdbql
UPDATE "dune" WITH { stock: OLD.stock + 1 } IN books
```

```error
Query execution error: Variable 'OLD' not found
```

Read the document in a loop, even for a single key:

```sdbql
FOR b IN books
  FILTER b._key == "dune"
  UPDATE b WITH { stock: b.stock + 1 } IN books
  RETURN { was: OLD.stock, now: NEW.stock }
```

```result
[
  {"now": 15, "was": 14}
]
```

That form is also the one that is safe when several queries update the same
document (see below).

## A nested object is replaced, unless mergeObjects

The merge is one level deep. A field of the patch that holds an object
replaces the stored object. Lyon's `location` loses its `lon`:

```sdbql
UPDATE "lyon" WITH { location: { lat: 45.76 } } IN stores
  RETURN NEW.location
```

```result
{"lat": 45.76}
```

`OPTIONS { mergeObjects: true }` merges nested objects, at every depth:

```sdbql
UPDATE "lyon" WITH { location: { lat: 45.76 } } IN stores OPTIONS { mergeObjects: true }
  RETURN NEW.location
```

```result
{"lat": 45.76, "lon": 4.832}
```

AQL merges nested objects by default. SoliDB does not: a query brought over
from ArangoDB needs the option to behave the same. Arrays are never merged.
A dotted name is not a path either: `{ "location.lat": 45.76 }` writes a
field called `location.lat` at the top of the document.

## null is stored, unless keepNull is false

A field set to `null` in the patch is stored as `null`. The field is still
there:

```sdbql
UPDATE "emma" WITH { phone: null } IN customers
  RETURN { has_phone: HAS(NEW, "phone"), phone: NEW.phone }
```

```result
{"has_phone": true, "phone": null}
```

`OPTIONS { keepNull: false }` removes the field instead:

```sdbql
UPDATE "emma" WITH { phone: null } IN customers OPTIONS { keepNull: false }
  RETURN { has_phone: HAS(NEW, "phone"), name: NEW.name }
```

```result
{"has_phone": false, "name": "Emma Schmidt"}
```

Together with `mergeObjects`, a `null` inside a nested object removes that
nested field and keeps its siblings:

```sdbql
UPDATE "berlin" WITH { location: { lon: null } } IN stores OPTIONS { keepNull: false, mergeObjects: true }
  RETURN NEW.location
```

```result
{"lat": 52.5245}
```

Without `mergeObjects`, the nested object of the patch replaces the stored
one, and with `keepNull: false` it is stored without its `null` fields.

A reader does not see the difference between a field that is `null` and a
field that is missing, unless it asks with [[HAS]]: both read as `null`. See
[[filter]].

## What UPDATE does not change

The `_key` of a document never changes. `_key`, `_id`, `_rev`, `_created_at`
and `_updated_at` in a patch are skipped without an error:

```sdbql
UPDATE "ada" WITH { _key: "ada-morel", name: "Ada M." } IN customers
  RETURN { key: NEW._key, name: NEW.name }
```

```result
{"key": "ada", "name": "Ada M."}
```

To give a document another key, remove it and insert what it held under the
new key: see [[remove]].

Every update gives the document a new `_rev` and a new `_updated_at`, even
when the patch is empty or changes no value.

The ends of an edge are data: a patch that holds `_to` moves the edge.

```sdbql
UPDATE "f1" WITH { _to: "customers/emma" } IN follows
  RETURN { from: NEW._from, to: NEW._to, was: OLD._to }
```

```result
{"from": "customers/ada", "to": "customers/emma", "was": "customers/ben"}
```

An edge is checked after the merge: a patch that would leave it without a
`_from` or a `_to` is refused.

## A key that does not exist

`UPDATE` never inserts. A key that names no document fails the statement.
The message is the key, with the error type `DocumentNotFound` (HTTP 404):

```sdbql
UPDATE "nobody" WITH { tier: "gold" } IN customers
```

```error
nobody
```

`OPTIONS { ignoreErrors: true }` skips such a row and carries on. The
skipped row returns nothing:

```sdbql
FOR key IN ["ada", "nobody", "ben"]
  UPDATE key WITH { checked: true } IN customers OPTIONS { ignoreErrors: true }
  RETURN NEW._key
```

```result
["ada", "ben"]
```

To insert the document when it is missing, use [[upsert]]. Without the
option, whether the rows before the failing one stay written depends on the
shape of the statement: see [What is atomic](/docs/sdbql/writes#atomic).

## RETURN OLD and NEW

`OLD` is the document before the update, `NEW` the document after it. The
loop variable still holds what the loop read, which is the same as `OLD`
unless another query wrote in between.

```sdbql
FOR b IN books
  FILTER b.stock == 0
  UPDATE b WITH { stock: 10 } IN books
  SORT NEW.title
  RETURN { title: NEW.title, was: OLD.stock, now: NEW.stock }
```

```result
[
  {"now": 10, "title": "Foundation", "was": 0},
  {"now": 10, "title": "The Selfish Gene", "was": 0}
]
```

## When two queries update the same document

`FOR b IN books … UPDATE b WITH { stock: b.stock - 1 }` computes the patch
from the document as the loop read it. If another query writes that document
before this one does, the value is out of date.

When `UPDATE` names the document the loop read (`UPDATE b` or
`UPDATE b._key`), the server notices: the row is evaluated again on the current
version, under the document's lock. Its `FILTER`s and `LET`s run again,
then the patch. Two consequences:

- Concurrent increments are not lost. Eight clients each adding 1 to the
  same `stock` 25 times leave it 200 higher.
- A row that no longer passes its filters is skipped. Two workers that
  claim the same pending order cannot both get it: the second one finds the
  order no longer `pending` and returns an empty list.

```sdbql
FOR o IN orders
  FILTER o.status == "pending"
  UPDATE o WITH { status: "processing", worker: @worker } IN orders
  RETURN NEW._key
```

```bind
{"worker": "w1"}
```

```result
["o6"]
```

This protection has limits:

- When the row cannot be evaluated again on its own, because a second
  `FOR`, a `COLLECT`, a join, a `SORT` or a `LIMIT` sits between the read
  and the `UPDATE`, the statement fails with a conflict instead (HTTP 409,
  "changed while this query ran"). Nothing is lost. Run the query again.
- `UPDATE "dune" WITH { stock: DOCUMENT("books/dune").stock + 1 } IN books`
  names no document that the query read, so nothing is compared: in a
  test with eight clients, about a fifth of 200 such increments were lost.
  Use the loop form.

Inside a transaction the rules are those of the transaction's isolation
level: see [Transactions](/docs/transactions).

## How it performs

The `FOR` and its `FILTER`s find the documents as they do in a read, index
included: see [[filter]].

A plain `UPDATE` in a loop is sent to storage as one batch. `RETURN NEW`,
`RETURN OLD` and any `OPTIONS` make it write one row at a time, and `OLD`
costs one more read per row. On many rows, ask for them only when the
result is used.
