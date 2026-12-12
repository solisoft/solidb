title: Joins
summary: Combines the documents of two collections, with a nested FOR, a subquery or a JOIN clause.
group: Combining
order: 31
syntax: [LEFT | RIGHT | FULL [OUTER] | ASOF] JOIN collection ON condition

A join is two loops and a condition. The second [[for]] runs for every row
of the first, and the [[filter]] keeps the pairs that belong together. Each
order with the name of its customer:

```sdbql
FOR o IN orders
  FOR c IN customers
    FILTER c._key == o.customer
    SORT o.placed_at
    LIMIT 4
    RETURN { order: o._key, customer: c.name, total: o.total }
```

```result
[
  {"customer": "Ada Morel", "order": "o1", "total": 32.3},
  {"customer": "Ben Okafor", "order": "o3", "total": 21.4},
  {"customer": "Chloé Lefèvre", "order": "o4", "total": 16.5},
  {"customer": "Ada Morel", "order": "o2", "total": 14.0}
]
```

The result has one row per pair. A customer with three orders appears three
times, and the rows come in the order of the outer loop unless a [[sort]]
says otherwise.

## Rows without a match disappear

A nested `FOR` is what SQL calls an inner join: a row of the outer loop
that finds no partner produces nothing. Order `o1` has four lines, and one
of them, a bookmark, is not in `books`. Joining the lines to the books
loses it:

```sdbql
FOR o IN orders
  FILTER o._key == "o1"
  FOR i IN o.items
    FOR b IN books
      FILTER b._key == i.sku
      RETURN { sku: i.sku, title: b.title }
```

```result
[
  {"sku": "dune", "title": "Dune"},
  {"sku": "foundation", "title": "Foundation"},
  {"sku": "earthsea", "title": "A Wizard of Earthsea"}
]
```

The same is true the other way round: without the `FILTER`, every row meets
every row. Six customers and four stores make twenty-four pairs.

```sdbql
RETURN LENGTH(FOR c IN customers FOR s IN stores RETURN 1)
```

```result
24
```

## Keeping the rows without a match {#left-join}

To keep every row of the left side, the left join of SQL, look the partner
up in a [[subqueries|subquery]] instead of a second loop. The outer row is
returned whatever the subquery finds. [[FIRST]] gives the one partner, or
`null`:

```sdbql
FOR o IN orders
  FILTER o._key == "o1"
  FOR i IN o.items
    LET b = FIRST(FOR x IN books FILTER x._key == i.sku RETURN x)
    RETURN { sku: i.sku, title: b.title }
```

```result
[
  {"sku": "dune", "title": "Dune"},
  {"sku": "foundation", "title": "Foundation"},
  {"sku": "earthsea", "title": "A Wizard of Earthsea"},
  {"sku": "bookmark", "title": null}
]
```

When a row can have several partners, keep the array and reduce it. Every
customer, with or without orders:

```sdbql
FOR c IN customers
  LET mine = (FOR o IN orders FILTER o.customer == c._key RETURN o)
  SORT c.name
  RETURN { name: c.name, orders: LENGTH(mine), biggest: MAX(mine[*].total) }
```

```result
[
  {"biggest": 32.3, "name": "Ada Morel", "orders": 3},
  {"biggest": 21.4, "name": "Ben Okafor", "orders": 2},
  {"biggest": 47.6, "name": "Chloé Lefèvre", "orders": 2},
  {"biggest": 8.9, "name": "Dmitri Petrov", "orders": 1},
  {"biggest": 25.8, "name": "Emma Schmidt", "orders": 2},
  {"biggest": null, "name": "Farid Haddad", "orders": 0}
]
```

When the partner is found by its key, [[DOCUMENT]] is the shortest way to
write the lookup: `LET b = DOCUMENT("books", i.sku)` is `null` for the
bookmark and the book for the other lines.

## More than two collections

Each further collection is one more `FOR` with its `FILTER`. An order names
its customer and its store:

```sdbql
FOR o IN orders
  FOR c IN customers
    FILTER c._key == o.customer
    FOR s IN stores
      FILTER s._key == o.store
      SORT o.placed_at
      LIMIT 4
      RETURN { order: o._key, customer: c.name, store: s.name }
```

```result
[
  {"customer": "Ada Morel", "order": "o1", "store": "Lyon Bellecour"},
  {"customer": "Ben Okafor", "order": "o3", "store": "Berlin Mitte"},
  {"customer": "Chloé Lefèvre", "order": "o4", "store": "Paris Marais"},
  {"customer": "Ada Morel", "order": "o2", "store": "Lyon Bellecour"}
]
```

## Many-to-many through a link collection

When each document of one collection can go with many of another, and the
reverse, the pairs live in a third collection. `follows` holds one document
per "this customer follows that one", with the two sides in `_from` and
`_to`, written `collection/key`. Join through it: one loop over the link
documents, one lookup for each side.

```sdbql
FOR a IN customers
  FOR f IN follows
    FILTER f._from == CONCAT("customers/", a._key)
    LET b = DOCUMENT(f._to)
    SORT a.name, b.name
    LIMIT 4
    RETURN { who: a.name, follows: b.name, since: f.since }
```

```result
[
  {"follows": "Ben Okafor", "since": 2023, "who": "Ada Morel"},
  {"follows": "Chloé Lefèvre", "since": 2023, "who": "Ada Morel"},
  {"follows": "Emma Schmidt", "since": 2024, "who": "Ben Okafor"},
  {"follows": "Ada Morel", "since": 2022, "who": "Chloé Lefèvre"}
]
```

`follows` is an edge collection, so the same question can be asked as a
graph [[traversals|traversal]], which also follows the links further than
one step.

## JOIN … ON {#join-on}

`JOIN collection ON condition` is a clause of its own, written after a
`FOR`. It does not produce one row per pair. It keeps one row per left row
and binds the matching documents, as an array, to a variable that has the
name of the collection:

```sdbql
FOR c IN customers
  JOIN orders ON c._key == orders.customer
  SORT c.name
  RETURN { name: c.name, orders: orders[*]._key }
```

```result
[
  {"name": "Ada Morel", "orders": ["o1", "o2", "o9"]},
  {"name": "Ben Okafor", "orders": ["o10", "o3"]},
  {"name": "Chloé Lefèvre", "orders": ["o4", "o5"]},
  {"name": "Dmitri Petrov", "orders": ["o6"]},
  {"name": "Emma Schmidt", "orders": ["o7", "o8"]}
]
```

Inside the condition and after the clause, `orders` is the variable, not the
collection. There is no `AS`: the joined collection cannot be given another
name, and a collection can be joined to itself only because the loop
variable (`c`) and the joined variable (`customers`) differ.

A plain `JOIN` drops the left rows that match nothing: Farid is missing
above. `LEFT JOIN` keeps them, with an empty array:

```sdbql
FOR c IN customers
  LEFT JOIN orders ON c._key == orders.customer AND orders.status == "paid"
  SORT c.name
  RETURN { name: c.name, paid: orders[*]._key }
```

```result
[
  {"name": "Ada Morel", "paid": ["o1", "o9"]},
  {"name": "Ben Okafor", "paid": ["o10", "o3"]},
  {"name": "Chloé Lefèvre", "paid": ["o5"]},
  {"name": "Dmitri Petrov", "paid": []},
  {"name": "Emma Schmidt", "paid": ["o7"]},
  {"name": "Farid Haddad", "paid": []}
]
```

The condition is any expression. It must be `true`, the boolean, for a pair
to match: a value that is only truthy, a non-empty string for instance,
matches nothing.

Several joins can follow one another, each adding its array to the row:

```sdbql
FOR c IN customers
  LEFT JOIN orders ON c._key == orders.customer
  LEFT JOIN follows ON follows._to == CONCAT("customers/", c._key)
  SORT c.name
  RETURN { name: c.name, orders: LENGTH(orders), followers: LENGTH(follows) }
```

```result
[
  {"followers": 2, "name": "Ada Morel", "orders": 3},
  {"followers": 1, "name": "Ben Okafor", "orders": 2},
  {"followers": 1, "name": "Chloé Lefèvre", "orders": 2},
  {"followers": 1, "name": "Dmitri Petrov", "orders": 1},
  {"followers": 1, "name": "Emma Schmidt", "orders": 2},
  {"followers": 1, "name": "Farid Haddad", "orders": 0}
]
```

### One row per pair again

A `FOR` over the joined variable flattens the array: after the `JOIN`,
`orders` names the matches of the current row, and `FOR o IN orders` loops
over them, not over the collection.

```sdbql
FOR c IN customers
  JOIN orders ON c._key == orders.customer
  FOR o IN orders
    FILTER o.total > 20
    SORT o.total DESC
    RETURN { name: c.name, order: o._key, total: o.total }
```

```result
[
  {"name": "Chloé Lefèvre", "order": "o5", "total": 47.6},
  {"name": "Ada Morel", "order": "o1", "total": 32.3},
  {"name": "Emma Schmidt", "order": "o7", "total": 25.8},
  {"name": "Ben Okafor", "order": "o3", "total": 21.4}
]
```

### RIGHT JOIN and FULL JOIN

`RIGHT JOIN` turns the rows around: one row per document of the joined
collection. The joined variable is then that one document, not an array, and
the variables of the left side are those of the first left row that matches.

```sdbql
FOR s IN stores
  RIGHT JOIN orders ON orders.store == s._key
  SORT orders._key
  LIMIT 3
  RETURN { order: orders._key, store: s.name }
```

```result
[
  {"order": "o1", "store": "Lyon Bellecour"},
  {"order": "o10", "store": "Berlin Mitte"},
  {"order": "o2", "store": "Lyon Bellecour"}
]
```

A right document that no left row matches is kept, but on its row the left
variables do not exist at all. Reading one fails the query. Farid has no
order:

```sdbql
FOR o IN orders
  RIGHT JOIN customers ON o.customer == customers._key
  RETURN { customer: customers._key, order: o._key }
```

```error
Query execution error: Variable 'o' not found
```

`FULL JOIN` (or `FULL OUTER JOIN`) is a `LEFT JOIN` followed by one row for
each document of the joined collection that nothing matched. On those rows
the joined variable is an array of that one document, and the variable of
the first `FOR` is `null`:

```sdbql
FOR o IN orders
  FILTER o.total > 30
  FULL JOIN customers ON o.customer == customers._key
  RETURN { order: o._key, customers: customers[*]._key }
```

```result
[
  {"customers": ["ada"], "order": "o1"},
  {"customers": ["chloe"], "order": "o5"},
  {"customers": ["ben"], "order": null},
  {"customers": ["dmitri"], "order": null},
  {"customers": ["emma"], "order": null},
  {"customers": ["farid"], "order": null}
]
```

Any other variable of the left side, a `LET` for instance, is unset on
those rows, and reading it fails as it does for `RIGHT JOIN`. For both
clauses, the nested `FOR` and the subquery forms above say the same thing
with fewer surprises.

### What the clause does not accept

The keywords are `JOIN`, `LEFT JOIN`, `RIGHT JOIN`, `FULL JOIN`,
`FULL OUTER JOIN` and `ASOF JOIN`. `INNER JOIN`, `LEFT OUTER JOIN` and
`CROSS JOIN` are parse errors:

```sdbql
FOR c IN customers
  INNER JOIN orders ON c._key == orders.customer
  RETURN c.name
```

```error
Unexpected token: Identifier("INNER"). Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE
```

What follows `JOIN` is the name of a stored collection. A [[with|CTE]], a
variable or a subquery cannot be joined this way: the server looks for a
collection of that name and answers that there is none (`404`,
`CollectionNotFound`). Use a nested `FOR` over it. And a `JOIN` belongs with
the loops: it is written before [[sort]] and [[limit]], never after.

## ASOF JOIN {#asof-join}

An as-of join pairs each row with the one document that is closest in time,
not with every document that matches. After the `ON` condition come the two
times to compare, the row's first, then the joined document's:

```sdbql
ASOF JOIN collection ON condition
  [ASOF] left_time, right_time [BACKWARD | FORWARD | NEAREST] [TOLERANCE span]
```

`footfall` holds one reading per store and per hour. For each order placed
on 6 December, the reading of its store that was current when it was placed:

```sdbql
FOR o IN orders
  FILTER o.placed_at >= "2024-12-06"
  ASOF JOIN footfall ON o.store == footfall.store
    ASOF o.placed_at, footfall.ts
  SORT o.placed_at
  RETURN { order: o._key, reading: footfall._key, visitors: footfall.visitors }
```

```result
[
  {"order": "o9", "reading": "paris-11", "visitors": 61},
  {"order": "o10", "reading": null, "visitors": null}
]
```

Order `o9` was placed in Paris at 11:45 and gets the 11:00 reading. The
joined variable is one document, or `null` when nothing qualifies: there is
no reading for the Berlin store, and `o10` keeps its row. An as-of join
never drops a row.

The direction says on which side of the row's time to look:

| Direction | The document chosen |
|---|---|
| `BACKWARD` (default) | The latest one at or before the row's time. |
| `FORWARD` | The earliest one at or after it. |
| `NEAREST` | The closest one, before or after. |

`TOLERANCE` refuses a document that is too far away. It takes a number of
milliseconds or an interval written as text (`"30s"`, `"10m"`, `"1h"`). In
`events`, each checkout is paired with the same user's latest
`add_to_cart`, when it happened in the ten minutes before:

```sdbql
FOR e IN events
  FILTER e.type == "checkout"
  ASOF JOIN events ON events.user == e.user AND events.type == "add_to_cart"
    ASOF e.ts, events.ts TOLERANCE "10m"
  SORT e.ts
  RETURN { user: e.user, checkout: e._key, cart: events._key }
```

```result
[
  {"cart": "e2", "checkout": "e3", "user": "ada"},
  {"cart": null, "checkout": "e10", "user": "emma"}
]
```

Emma's last `add_to_cart` is two hours older than her checkout, so it is
refused.

What to know about the times:

- A time is a number of milliseconds since the epoch, or an RFC 3339
  date-time as text (`"2024-12-06T11:45:00Z"`). The two sides may differ:
  `events.ts` is a number, `footfall.ts` is text.
- A value that is neither, a date without a time (`"2024-12-06"`) for
  instance, is not an error. The row finds nothing and gets `null`.
- A tolerance that cannot be read as an interval is ignored, and the join
  answers as if none was written.
- The spec is only read after `ASOF JOIN`. Written after a plain `JOIN`, it
  is parsed and then not applied: the result is that of the plain join.

## Joining on _key, or on another field {#performance}

For a nested `FOR`, what matters is how the inner loop finds its rows:

- `FILTER c._key == o.customer` is a lookup by primary key: one read per
  outer row, whatever the size of `customers`. Put the collection that is
  joined by its key in the inner loop.
- A field with an index is an index read per outer row.
  [Indexes](/docs/indexes) describes them.
- A field without an index, compared with `==`, is scanned once: from the
  second outer row the server keeps the inner collection in memory, hashed
  by that field. This holds as long as the collection fits under the
  query's row ceiling; past it, each outer row is a scan.
- Any other condition (`<`, a function of the field) compares every pair.

A `JOIN … ON` reads the joined collection once, whole, and builds a hash
table on it when the condition holds an equality on one of its fields
(`orders.customer == …`, alone or with `AND`). Without such an equality it
compares every pair. It never uses an index, and it reads the whole
collection even when the left side has one row: for a few left rows against
a large collection, the nested `FOR` on an indexed field reads far less.

## What EXPLAIN shows

[[explain]] lists one entry per loop under `collections`. For the join by
key, the inner loop is an `index_lookup` on the `primary key`:

```sdbql
EXPLAIN
FOR o IN orders
  FOR c IN customers
    FILTER c._key == o.customer
    RETURN { order: o._key, customer: c.name }
```

```result
[
  {
    "collections": [
      {
        "access_type": "full_scan",
        "documents_count": 0,
        "estimated": true,
        "index_type": null,
        "index_used": null,
        "name": "orders",
        "variable": "o"
      },
      {
        "access_type": "index_lookup",
        "documents_count": 0,
        "estimated": true,
        "index_type": null,
        "index_used": "primary key",
        "name": "customers",
        "variable": "c"
      }
    ],
    "documents_returned": 0,
    "documents_scanned": 0,
    "filters": [
      {
        "can_use_index": false,
        "documents_after": 0,
        "documents_before": 0,
        "expression": "c._key == o.customer",
        "index_candidate": null,
        "time_us": 0
      }
    ],
    "let_bindings": [],
    "limit": null,
    "plan_only": true,
    "sort": null,
    "timing": {
      "collection_scan_us": 0,
      "filter_us": 0,
      "let_clauses_us": 0,
      "limit_us": 0,
      "return_projection_us": 0,
      "sort_us": 0,
      "total_us": 0
    },
    "warnings": [
      "plan only (analyze: false): nothing was run and no document was read; every access is estimated from the shape of the query"
    ]
  }
]
```

The entry under `filters` still says `can_use_index: false`: for a join,
the access to read is the one under `collections`.

Joined on another field, the inner loop reads `full_scan`: the plan does not
show the hash the server builds while running. A `JOIN … ON` clause does not
appear in the plan at all. Only the loops written with `FOR` are listed, and
the counts of `EXPLAIN ANALYZE` are those of these loops, not of the join.

## SEMI JOIN and ANTI JOIN {#existence}

`SEMI JOIN` keeps a left row once when at least one right document matches.
`ANTI JOIN` keeps it only when none match. An optional alias after the
collection is available inside ON. Both preserve left duplicates and stop
testing candidates at the first match. The engine reads the policy-visible
right collection once and can hash an equality term.

```sdbql
FOR c IN customers
  SEMI JOIN orders o ON o.customer == c._key
  SORT c._key
  RETURN c.name
```

```result
[
  "Ada Morel",
  "Ben Okafor",
  "Chloé Lefèvre",
  "Dmitri Petrov",
  "Emma Schmidt"
]
```

```sdbql
FOR c IN customers
  ANTI JOIN orders o ON o.customer == c._key
  SORT c._key
  RETURN c.name
```

```result
["Farid Haddad"]
```

For several equality conditions between simple fields in SEMI JOIN and
ANTI JOIN, the engine can hash the fields together. This keeps probes
within one combination of keys, such as a tenant, campaign and site.
The full ON condition is checked on matching candidates.
