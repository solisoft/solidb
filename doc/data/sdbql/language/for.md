title: FOR
summary: Runs the clauses that follow once for each element of a collection, an array, a range or a subquery.
group: Reading
order: 20
syntax: FOR variable IN source [SAMPLE count [PERCENT]] [OPTIONS { … }]

`FOR` takes the elements of `source` one at a time, binds each one to
`variable`, and runs the clauses that follow for it. Each element is a row
of the query until a [[filter]] drops it or a [[limit]] cuts the list.

```sdbql
FOR c IN customers
  SORT c.name
  RETURN c.name
```

```result
[
  "Ada Morel",
  "Ben Okafor",
  "Chloé Lefèvre",
  "Dmitri Petrov",
  "Emma Schmidt",
  "Farid Haddad"
]
```

The source is most often a collection, and the variable is then each of its
documents in turn. A collection name is written as it was created: the case
counts. A collection that does not exist fails the query, and the message is
the name alone:

```sdbql
FOR c IN Customers
  RETURN c.name
```

```error
Customers
```

## An array

Any expression that gives an array can be the source: a literal, a field, the
result of a function. The elements come in the array's order.

```sdbql
FOR key IN SPLIT("dune,foundation", ",")
  RETURN DOCUMENT("books", key).title
```

```result
["Dune", "Foundation"]
```

## A range

`1..5` is the array of the whole numbers from 1 to 5, both included. Either
bound can be an expression. A range that counts down, `5..1`, is empty.
[[values]] describes ranges.

```sdbql
FOR i IN 1..3
  RETURN i * i
```

```result
[1, 4, 9]
```

## A subquery

A query in parentheses is an array too: the rows it returns. Looping over one
is how a `FILTER` gets to run after a `SORT` and a `LIMIT`, which the clause
order does not allow inside a single query. The three oldest customers, then
those of them who live in France:

```sdbql
FOR c IN (FOR c IN customers SORT c.age DESC LIMIT 3 RETURN c)
  FILTER c.country == "FR"
  RETURN c.name
```

```result
["Farid Haddad"]
```

[[subqueries]] covers what a subquery may read and when it runs.

## A bind variable

A [[bind-variables|bind variable]] that holds an array is looped over like
any other array:

```sdbql
FOR key IN @keys
  RETURN DOCUMENT("customers", key).name
```

```bind
{"keys": ["chloe", "ada"]}
```

```result
["Chloé Lefèvre", "Ada Morel"]
```

A bind variable cannot stand for the collection. `FOR d IN @name` with
`"customers"` does not read the collection: it loops over the text, which is
one row.

```sdbql
FOR d IN @name
  RETURN d
```

```bind
{"name": "customers"}
```

```result
["customers"]
```

The collection name is part of the query text. To choose a collection at run
time, build the query in your program from a list of names you accept.

## Nested loops

A second `FOR` runs once for each row of the first, so two loops give every
pair: 6 customers and 10 orders make 60 rows. A `FILTER` then keeps the pairs
that belong together. The inner loop can read the outer variable.

```sdbql
FOR c IN customers
  FILTER c.tier == "gold"
  FOR o IN orders
    FILTER o.customer == c._key
    SORT c.name, o._key
    RETURN { name: c.name, order: o._key, total: o.total }
```

```result
[
  {"name": "Ada Morel", "order": "o1", "total": 32.3},
  {"name": "Ada Morel", "order": "o2", "total": 14.0},
  {"name": "Ada Morel", "order": "o9", "total": 0.1},
  {"name": "Chloé Lefèvre", "order": "o4", "total": 16.5},
  {"name": "Chloé Lefèvre", "order": "o5", "total": 47.6}
]
```

This is the plainest way to write a join. [[joins]] shows the others, among
them the ones that keep the customers who have no order.

The inner source can be a field of the outer row. That is how an array inside
a document becomes rows: one row per order line here.

```sdbql
FOR o IN orders
  FOR item IN o.items
    FILTER item.qty > 1
    SORT o._key
    RETURN { order: o._key, sku: item.sku, qty: item.qty }
```

```result
[
  {"order": "o10", "qty": 2, "sku": "bookmark"},
  {"order": "o5", "qty": 4, "sku": "cosmos"},
  {"order": "o7", "qty": 2, "sku": "dune"}
]
```

An outer row whose inner loop has nothing to go through gives no row at all:
an order with an empty `items` would not appear above.

Rows multiply fast. A query that holds more than 5,000,000 rows at one time
fails with `Query exceeded the intermediate row limit`. Filter early, or
raise `SOLIDB_MAX_INTERMEDIATE_ROWS` on the server.

## A source that is not an array is one row

`FOR` does not fail on a source that is a number, a text, an object or
`null`. It runs once, with that value. Farid's `tags` is `null` and Dmitri's
is an empty array: Dmitri gives no row, Farid gives one, with a `null` tag.

```sdbql
FOR c IN customers
  FILTER c.tier == "bronze"
  FOR tag IN c.tags
    RETURN { name: c.name, tag }
```

```result
[
  {"name": "Farid Haddad", "tag": null}
]
```

Give a field that may be `null` or missing an empty array to fall back on,
`FOR tag IN c.tags ?? []`, and the row is gone.

An object is one row as well: `FOR` does not go through its keys. Loop over
[[ENTRIES]] for the pairs, or over [[ATTRIBUTES]] for the keys.

```sdbql
FOR pair IN ENTRIES({ lyon: 2, paris: 5 })
  RETURN { store: pair[0], staff: pair[1] }
```

```result
[
  {"staff": 2, "store": "lyon"},
  {"staff": 5, "store": "paris"}
]
```

## The order of the rows without SORT

Without a [[sort]], the rows come in the order the source is read. For a
collection that is read in full, that is the order of `_key` compared as
text, which is why `o10` comes before `o2`:

```sdbql
FOR o IN orders
  RETURN o._key
```

```result
["o1", "o10", "o2", "o3", "o4", "o5", "o6", "o7", "o8", "o9"]
```

That order is not a promise. The same collection read another way comes back
another way: a lookup by key follows the list it is given, a read through an
index follows the index.

```sdbql
FOR o IN orders
  FILTER o._key IN ["o2", "o10", "o1"]
  RETURN o._key
```

```result
["o2", "o10", "o1"]
```

Write a `SORT` whenever the order matters, and always before a `LIMIT`.

## A variable hides a collection of the same name

When the name after `IN` is a variable of the query, a `LET`, an outer loop
variable or a [[with|WITH]] name, the loop reads the variable and not the
collection.

```sdbql
LET customers = ["x", "y"]
FOR c IN customers
  RETURN c
```

```result
["x", "y"]
```

The loop variable follows the same rule. A second `FOR c` hides the first
`c` for the rest of the query, without an error. A reserved word is refused
as a variable name:

```sdbql
FOR sort IN [3, 1, 2]
  RETURN sort
```

```error
Expected variable name after FOR
```

A collection name is a collection only right after `IN`. Elsewhere it is an
unknown variable: `LENGTH(customers)` fails with
`Variable 'customers' not found`.

## OPTIONS: telling the planner which index to use

`OPTIONS { … }` closes the `FOR`. Its values are literals: a bind variable
there is a parse error.

| Option | Value | Effect |
|---|---|---|
| `indexHint` | An index name, or an array of names in order of preference | The first named index that can serve the `FILTER` is used, in place of the one the planner would pick. A compound index serves as soon as the `FILTER` fixes its first field with `==` or `IN`. |
| `forceIndexHint` | `true` or `false` | With `true`, the query fails when none of the hinted indexes can serve the `FILTER`. Without it, the hint is dropped and the planner chooses. |
| `tag` | A tag name | Reads a columnar collection as that tag holds it. See [Columnar](/docs/columnar). |

The sample data has no index on a plain field, so the example hints at the
only index of `books`, a full-text one. It cannot answer `==`, and the forced
hint fails the query:

```sdbql
FOR b IN books OPTIONS { indexHint: "books_description", forceIndexHint: true }
  FILTER b.genre == "fantasy"
  RETURN b.title
```

```error
Query execution error: could not use index hint to serve query: none of [books_description] on 'books' can serve the FILTER (forceIndexHint is set)
```

Without `forceIndexHint` the same query runs as a scan, and [[explain]] says
in its `warnings` that the hint could not be used. A hint counts only for the
`FILTER` lines written directly after the `FOR`, and only on a collection: on
an array it is ignored.

An option that is not known is a parse error:

```sdbql
FOR b IN books OPTIONS { index: "books_description" }
  RETURN b.title
```

```error
Unknown FOR option 'index'. Supported: indexHint, forceIndexHint, tag
```

`useCache`, `lookahead`, `maxProjections`, `disableIndex` and
`useIndexForSort` are accepted and do nothing, so that a query written for
AQL runs unchanged. [Indexes](/docs/indexes) describes the index types.

## What else a FOR can carry

- `SAMPLE 100` or `SAMPLE 5 PERCENT` after the source keeps a random part of
  it. See [[sample]].
- `SYSTEM_TIME AS OF` and `VALID_TIME` after a collection name read it as it
  was at another time. See [[time-travel]].
- `FOR v, e, p IN 1..2 OUTBOUND start edges` walks a graph: see
  [[traversals]]. `FOR v IN SHORTEST_PATH a TO b OUTBOUND edges` finds a
  path: see [[shortest-path]].

They are written in that order: the time clause, `SAMPLE`, then `OPTIONS`.

## Where FOR can be written

- At the start of the query, or after the `LET` and [[with|WITH]] lines that
  open it.
- After another `FOR`, a [[filter]], a [[let]] or a [[collect]], any number
  of times.
- Not after [[sort]] or [[limit]]: there the query is a parse error. Put the
  sorted part in a subquery and loop over it.
- A `FOR` does not end a query. Something has to use the rows, a [[return]]
  or a [[writes|write]]:

```sdbql
FOR c IN customers
  FILTER c.tier == "gold"
```

```error
Invalid query: missing RETURN clause or mutation (INSERT/UPDATE/REMOVE)
```

## How the collection is read

A `FOR` over a collection reads every document unless a clause right behind
it lets the server read less:

- a `FILTER` written directly after the `FOR` that compares `_key` or an
  indexed field with a value reads the index;
- a `SORT` on `_key` or on an indexed field reads the documents in that
  order, and stops early when a `LIMIT` follows;
- a `LIMIT` with no `FILTER` and no `SORT` stops the scan once it has enough
  rows.

A `LET` between the `FOR` and its `FILTER` hides the `FILTER` from the index
planner. [[explain]] shows which read a query gets.
