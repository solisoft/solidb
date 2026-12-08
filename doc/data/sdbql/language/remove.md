title: REMOVE
summary: Deletes a document from a collection, or every document a loop hands it.
group: Writing
order: 55
syntax: REMOVE key IN collection [OPTIONS { … }] [RETURN OLD]
keep: true

`REMOVE` deletes the document that `key` names. `RETURN OLD` hands back the
document as it was.

```sdbql
REMOVE "o4" IN orders
  RETURN { key: OLD._key, status: OLD.status }
```

```result
{"key": "o4", "status": "cancelled"}
```

What `REMOVE` shares with the other write statements (`INTO` and `IN`,
`OPTIONS`, the counters, atomicity) is on [[writes]].

> The examples of this page run one after the other on the same copy of the
> sample data: an example sees what the ones before it removed.

## By key or by document

`key` is the document's `_key`, as a string, or an object that has a `_key`
field: a loop variable, a document held in a
[[bind-variables|bind variable]], or `{ _key: "o4" }`. It is the `_key`, not
the `_id`: `REMOVE "orders/o4" …` looks for a document whose key is
`orders/o4`.

`REMOVE` does not search. An object without `_key` is not a condition, it is
an error:

```sdbql
REMOVE { status: "pending" } IN orders
```

```error
REMOVE: selector object must have a _key field
```

## Many documents: FOR and FILTER

To remove the documents that match a condition, find them with a [[for]]
and a [[filter]] and pass the loop variable. This removes the orders under
one euro:

```sdbql
FOR o IN orders
  FILTER o.total < 1
  REMOVE o IN orders
  SORT OLD.total
  RETURN { key: OLD._key, total: OLD.total }
```

```result
[
  {"key": "o9", "total": 0.1},
  {"key": "o10", "total": 0.2}
]
```

When no document matches, nothing is removed and the query answers an empty
list. Without a `FILTER`, the statement removes every document of the
collection: `FOR o IN orders REMOVE o IN orders` empties `orders`.

## RETURN OLD

`OLD` is the removed document, whole, system fields included. It is the last
moment to read it. `REMOVE` binds no `NEW`, and a `RETURN` that names it
fails:

```sdbql
REMOVE "e1" IN events
  RETURN NEW
```

```error
Query execution error: Variable 'NEW' not found
```

The error comes from the `RETURN`, after the statement ran: the event is
removed all the same. See [What is atomic](/docs/sdbql/writes#atomic).

`RETURN` is optional. The response's `deleted` counter says how many
documents went.

## Moving a document: REMOVE, then INSERT

A second write statement can read the `OLD` of the first. Removing a
document and inserting what it held is how a document is moved to another
collection, or given another key, which [[update]] cannot do:

```sdbql
FOR o IN orders
  FILTER o._key == "o7"
  REMOVE o IN orders
  INSERT MERGE(OLD, { _key: "2024-0007" }) INTO orders
  RETURN { key: NEW._key, customer: NEW.customer, total: NEW.total }
```

```result
[
  {"customer": "emma", "key": "2024-0007", "total": 25.8}
]
```

The two statements are not one atomic step, and nothing rewrites the
documents that referred to the old key. See [[writes]].

## A key that does not exist

Removing a document that is not there is an error. The message is the key,
with the error type `DocumentNotFound` (HTTP 404):

```sdbql
REMOVE "nobody" IN customers
```

```error
nobody
```

`OPTIONS { ignoreErrors: true }` skips such a row, which makes a removal
safe to send twice. The skipped row returns nothing:

```sdbql
FOR key IN ["o1", "nobody", "o2"]
  REMOVE key IN orders OPTIONS { ignoreErrors: true }
  RETURN OLD._key
```

```result
["o1", "o2"]
```

Without the option, a plain `REMOVE` in a loop removes all its rows or
none; with `RETURN OLD` it removes the rows before the missing one. See
[What is atomic](/docs/sdbql/writes#atomic).

## There is no DELETE

The statement is `REMOVE`. `DELETE` is not a keyword, and the query does not
parse:

```sdbql
FOR o IN orders
  FILTER o.status == "cancelled"
  DELETE o IN orders
```

```error
Unexpected token: Identifier("DELETE"). Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE
```

## The newest or the oldest N

`REMOVE` can follow [[sort]] and [[limit]]: it removes the rows that are
left, in sorted order. This drops the two latest readings of the Paris
store:

```sdbql
FOR f IN footfall
  FILTER f.store == "paris"
  SORT f.ts DESC
  LIMIT 2
  REMOVE f IN footfall
  RETURN OLD._key
```

```result
["paris-14", "paris-13"]
```

What the loop may hold before the `SORT` is described in
[The first or last N rows](/docs/sdbql/writes#after-sort-limit).

## Removing a vertex leaves its edges

Nothing cascades by default. Removing a customer does not remove the
`follows` edges that start or end at that customer, nor the orders that name
them in a field. Dmitri is followed by Farid:

```sdbql
REMOVE "dmitri" IN customers
  RETURN OLD.name
```

```result
"Dmitri Petrov"
```

The edge is still stored, and points at a vertex that no longer exists:

```sdbql
FOR f IN follows
  FILTER f._from == "customers/dmitri" OR f._to == "customers/dmitri"
  RETURN { key: f._key, from: f._from, to: f._to }
```

```result
[
  {"from": "customers/farid", "key": "f7", "to": "customers/dmitri"}
]
```

A [[traversals|traversal]] does not fail on it. It returns no row for the
missing vertex, so Farid now follows nobody:

```sdbql
FOR v IN 1..1 OUTBOUND "customers/farid" follows
  RETURN v.name
```

```result
[]
```

To remove a vertex with its edges, remove the edges first, in a
[[subqueries|subquery]], then the vertex:

```sdbql
LET edges = (
  FOR f IN follows
    FILTER f._from == @id OR f._to == @id
    REMOVE f IN follows
    SORT OLD._key
    RETURN OLD._key
)
REMOVE @key IN customers
RETURN { removed: OLD.name, edges }
```

```bind
{"key": "emma", "id": "customers/emma"}
```

```result
{"edges": ["f3", "f6"], "removed": "Emma Schmidt"}
```

The edges go in a subquery because a statement written after a `FOR` runs
once for each of its rows: `REMOVE @key` after the loop over the edges would
run twice, and fail the second time.

To have the server do it, declare a foreign key on the ends of the edge
collection. With `on_delete: "cascade"` the edges are removed with the
vertex, in the same write; with `restrict` the removal is refused while an
edge refers to the vertex. The same works for a field such as
`orders.customer`. See [Foreign keys](/docs/foreign-keys).

## How it performs

`FOR x IN c FILTER … REMOVE x IN c` with nothing after it, no `RETURN` and
no `OPTIONS`, is the fast form. The filters are checked on the stored
documents without building a row for each, only the keys are kept, and the
documents are deleted in one batch.

`RETURN OLD` and `OPTIONS` make the statement read and delete one document
at a time. On many rows, ask for `OLD` only when the result is used.
