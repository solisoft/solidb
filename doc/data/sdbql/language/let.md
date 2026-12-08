title: LET
summary: Gives a name to a value, once for the whole query or once for each row.
group: Reading
order: 24
syntax: LET name = expression [, name = expression …]

`LET` computes `expression` and binds the result to `name`. The clauses
written after it use the name like any other value. After a `FOR`, the
expression is computed for each row and can read the loop variable:

```sdbql
FOR o IN orders
  LET lines = LENGTH(o.items)
  FILTER lines > 1
  SORT o._key
  RETURN { order: o._key, lines }
```

```result
[
  {"lines": 4, "order": "o1"},
  {"lines": 2, "order": "o3"}
]
```

A value that is filtered on, sorted on and returned is written once and
computed once per row.

## Once for the whole query

A `LET` written before the first `FOR` is computed one time, and every row
sees the same value. A constant used in several places, or a
[[subqueries|subquery]] whose answer does not depend on the row, belongs
there. The orders above the average order:

```sdbql
LET average = AVG(FOR o IN orders RETURN o.total)
FOR o IN orders
  FILTER o.total > average
  SORT o.total DESC
  RETURN { order: o._key, total: o.total }
```

```result
[
  {"order": "o5", "total": 47.6},
  {"order": "o1", "total": 32.3},
  {"order": "o7", "total": 25.8},
  {"order": "o3", "total": 21.4}
]
```

A query can be nothing more than `LET` lines and a [[return]].

## Several names in one LET

Commas separate several names in one `LET`. They are computed from left to
right, and each can use the ones before it.

```sdbql
FOR b IN books
  LET net = b.price, gross = ROUND(net * 1.2, 2)
  SORT b.title
  LIMIT 2
  RETURN { title: b.title, net, gross }
```

```result
[
  {"gross": 10.68, "net": 8.9, "title": "A Wizard of Earthsea"},
  {"gross": 14.28, "net": 11.9, "title": "Cosmos"}
]
```

## The result of a subquery

A subquery in parentheses gives the array of its rows. Inside a `FOR` it can
read the outer row, which makes a `LET` the usual way to attach to each
document the documents that go with it:

```sdbql
FOR c IN customers
  LET orders = (
    FOR o IN orders
      FILTER o.customer == c._key
      SORT o._key
      RETURN o._key
  )
  SORT c.name
  LIMIT 3
  RETURN { name: c.name, orders }
```

```result
[
  {"name": "Ada Morel", "orders": ["o1", "o2", "o9"]},
  {"name": "Ben Okafor", "orders": ["o10", "o3"]},
  {"name": "Chloé Lefèvre", "orders": ["o4", "o5"]}
]
```

Wrap the subquery in a function to get one value in place of an array:
[[SUM]], [[LENGTH]], [[FIRST]]. The name can then be filtered on, which is
how a condition on a total is written.

```sdbql
FOR c IN customers
  LET spent = SUM(FOR o IN orders FILTER o.customer == c._key RETURN o.total)
  FILTER spent > 40
  SORT spent DESC
  RETURN { name: c.name, spent }
```

```result
[
  {"name": "Chloé Lefèvre", "spent": 64.1},
  {"name": "Ada Morel", "spent": 46.4}
]
```

[[subqueries]] says what a subquery may read and how often it runs.

## After SORT and LIMIT

A `LET` can also be written after [[sort]] and [[limit]], or after an
`OFFSET`. It is then computed for the rows the limit kept, and not for the
rows it dropped: the subquery below runs twice, not six times.

```sdbql
FOR c IN customers
  SORT c.age DESC
  LIMIT 2
  LET orders = LENGTH(FOR o IN orders FILTER o.customer == c._key RETURN 1)
  RETURN { name: c.name, age: c.age, orders }
```

```result
[
  {"age": 52, "name": "Dmitri Petrov", "orders": 1},
  {"age": 41, "name": "Ben Okafor", "orders": 2}
]
```

Both places return the same rows. The place decides how much work is done,
and [[limit]] shows the difference on a query that fails in one place and
answers in the other. Two restrictions come with it:

- The `SORT`, the `LIMIT` and the `FILTER` lines above cannot use the name:
  they have already run.
- Once a `LET` follows the `SORT`, no `LIMIT` can follow. `SORT`, `LET`,
  `LIMIT` is a parse error: write the `LET` after the `LIMIT`.

## A name must be defined before it is used

A `LET` that reads a name defined further down fails the query:

```sdbql
FOR c IN customers
  LET doubled = age * 2
  LET age = c.age
  RETURN doubled
```

```error
Query execution error: Variable 'age' not found
```

A `FILTER` in the same position does not fail. It treats the row as not
matching, as it does for any row it cannot evaluate, and the query returns
nothing:

```sdbql
FOR c IN customers
  FILTER age > 30
  LET age = c.age
  RETURN c.name
```

```result
[]
```

## Defining a name twice

A second `LET` with the same name replaces the first from that line on. It
can read the value it replaces, so a value can be built in steps:

```sdbql
FOR c IN customers
  LET label = UPPER(c.name)
  LET label = CONCAT(label, " (", c.country, ")")
  SORT label
  LIMIT 2
  RETURN label
```

```result
["ADA MOREL (FR)", "BEN OKAFOR (DE)"]
```

Nothing warns about it. A `LET` can take the name of the loop variable, or of
a collection, and hide it for the rest of the query: after
`LET customers = [1, 2]`, `FOR c IN customers` loops over the two numbers.

A name defined twice is not a running total. Each row starts again from the
value the query-level `LET` gave:

```sdbql
LET total = 0
FOR o IN orders
  LET total = total + o.total
  SORT o._key
  LIMIT 3
  RETURN { order: o._key, total }
```

```result
[
  {"order": "o1", "total": 32.3},
  {"order": "o10", "total": 0.2},
  {"order": "o2", "total": 14.0}
]
```

A value that builds up from row to row is a
[[window-functions|window function]], and a total over all rows is an
aggregate of [[collect]].

## With a window function

A [[window-functions|window function]] in a `LET` gives each row a value
computed over the other rows: a rank, a running total. A `FILTER` can then
keep rows by it. The oldest customer of each country:

```sdbql
FOR c IN customers
  LET rank = ROW_NUMBER() OVER (PARTITION BY c.country ORDER BY c.age DESC)
  FILTER rank == 1
  SORT c.country
  RETURN { country: c.country, oldest: c.name }
```

```result
[
  {"country": "DE", "oldest": "Ben Okafor"},
  {"country": "ES", "oldest": "Dmitri Petrov"},
  {"country": "FR", "oldest": "Farid Haddad"}
]
```

`QUALIFY` does the same without the name. Written after a `LIMIT`, a window
`LET` is the exception to the rule above: it is computed on all the sorted
rows, before the limit cuts, so that a rank is the rank among all of them.
The first three names, each with its rank by age among the six customers:

```sdbql
FOR c IN customers
  SORT c.name
  LIMIT 3
  LET rank = ROW_NUMBER() OVER (ORDER BY c.age DESC)
  RETURN { name: c.name, rank }
```

```result
[
  {"name": "Ada Morel", "rank": 4},
  {"name": "Ben Okafor", "rank": 2},
  {"name": "Chloé Lefèvre", "rank": 5}
]
```

## Where LET can be written

- Before the first [[for]], any number of times: once for the query.
- After a `FOR`, between the [[filter]] lines, after a [[collect]]: once per
  row, or per group.
- After [[sort]] and [[limit]], before [[return]].
- Not after `RETURN`, and not alone: a query that only defines names fails
  with `Invalid query: missing RETURN clause or mutation`.

A reserved word cannot be a name:

```sdbql
LET limit = 3
RETURN limit
```

```error
Expected variable name after LET
```

## A LET between FOR and FILTER hides the index

A `FILTER` reads an index when it is written directly after its `FOR`. A
`LET` in between is enough to turn the read into a scan of the whole
collection, even when the `LET` has nothing to do with the condition.
[[explain]] shows `full_scan` here, on a lookup by `_key`:

```sdbql
EXPLAIN
FOR c IN customers
  LET wanted = "ada"
  FILTER c._key == wanted
  RETURN c.name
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
        "expression": "c._key == wanted",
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

Written before the `FOR`, the same `LET` leaves the `FILTER` next to its loop
and the plan reads `index_lookup`. Inside the loop, put the `FILTER` lines on
stored fields first and the `LET` lines after them.
