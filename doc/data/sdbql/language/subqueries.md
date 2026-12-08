title: Subqueries
summary: A query written in parentheses inside another query, whose rows come back as an array.
group: Combining
order: 30
syntax: ( FOR … RETURN … )

A query in parentheses is an expression. Its value is the array of the rows
it returns, and it can be written wherever an array can: in a `LET`, in a
`FILTER`, in a `RETURN`, after `FOR … IN`, as the argument of a function.

```sdbql
LET gold = (FOR c IN customers FILTER c.tier == "gold" RETURN c._key)
FOR o IN orders
  FILTER o.customer IN gold
  SORT o._key
  RETURN o._key
```

```result
["o1", "o2", "o4", "o5", "o9"]
```

## In a LET

[[let]] gives the array a name. Written before the first `FOR`, the
subquery runs once and every row reads the same array. Written inside a
loop, it can read the loop's variable, and each row gets its own array:

```sdbql
FOR c IN customers
  LET totals = (FOR o IN orders FILTER o.customer == c._key RETURN o.total)
  SORT c.name
  RETURN { name: c.name, totals }
```

```result
[
  {"name": "Ada Morel", "totals": [32.3, 14.0, 0.1]},
  {"name": "Ben Okafor", "totals": [0.2, 21.4]},
  {"name": "Chloé Lefèvre", "totals": [16.5, 47.6]},
  {"name": "Dmitri Petrov", "totals": [8.9]},
  {"name": "Emma Schmidt", "totals": [25.8, 9.5]},
  {"name": "Farid Haddad", "totals": []}
]
```

Farid has no order: his array is empty, and he is still in the result.

## In a FILTER

`IN` and `NOT IN` test a value against the rows of a subquery. The
customers who never ordered:

```sdbql
FOR c IN customers
  FILTER c._key NOT IN (FOR o IN orders RETURN o.customer)
  RETURN c.name
```

```result
["Farid Haddad"]
```

A subquery reduced to one value by a function compares like any value. The
books that cost more than the average book:

```sdbql
FOR b IN books
  FILTER b.price > AVG(FOR x IN books RETURN x.price)
  SORT b.price DESC
  RETURN { title: b.title, price: b.price }
```

```result
[
  {"price": 16.5, "title": "SPQR"},
  {"price": 14.0, "title": "Sapiens"},
  {"price": 12.9, "title": "Dune"},
  {"price": 11.9, "title": "Cosmos"}
]
```

## In a RETURN

A subquery in the [[return]] nests its rows in each result: one document
per customer, with the keys of that customer's orders inside.

```sdbql
FOR c IN customers
  SORT c.name
  LIMIT 3
  RETURN {
    name: c.name,
    orders: (FOR o IN orders FILTER o.customer == c._key SORT o.placed_at RETURN o._key)
  }
```

```result
[
  {"name": "Ada Morel", "orders": ["o1", "o2", "o9"]},
  {"name": "Ben Okafor", "orders": ["o3", "o10"]},
  {"name": "Chloé Lefèvre", "orders": ["o4", "o5"]}
]
```

## As the source of a FOR

[[for]] iterates over a subquery as it does over any array. That is how a
query filters, sorts or groups what another query produced. A [[filter]]
cannot follow a [[limit]], but it can follow a subquery that has one: of the
three largest orders, those that were paid.

```sdbql
FOR o IN (FOR x IN orders SORT x.total DESC LIMIT 3 RETURN x)
  FILTER o.status == "paid"
  RETURN { order: o._key, total: o.total }
```

```result
[
  {"order": "o5", "total": 47.6},
  {"order": "o1", "total": 32.3},
  {"order": "o7", "total": 25.8}
]
```

The inner query can end with a [[collect]], and the outer one then works on
the groups:

```sdbql
FOR g IN (
    FOR b IN books
      COLLECT genre = b.genre AGGREGATE pages = SUM(b.pages)
      RETURN { genre, pages }
  )
  FILTER g.pages > 800
  RETURN g
```

```result
[
  {"genre": "history", "pages": 1106},
  {"genre": "science fiction", "pages": 867}
]
```

## As a function argument

When a subquery is the whole argument of a function, the function's own
parentheses are enough: `LENGTH(FOR … RETURN 1)` and
`LENGTH((FOR … RETURN 1))` are the same call. [[LENGTH]] counts the rows,
[[SUM]], [[AVG]], [[MIN]] and [[MAX]] reduce them to a number.

```sdbql
RETURN {
  customers: LENGTH(FOR c IN customers RETURN 1),
  paid_orders: LENGTH(FOR o IN orders FILTER o.status == "paid" RETURN 1),
  pages_of_fantasy: SUM(FOR b IN books FILTER b.genre == "fantasy" RETURN b.pages)
}
```

```result
{"customers": 6, "pages_of_fantasy": 515, "paid_orders": 6}
```

## Reading the outer row {#correlated}

A subquery sees every variable that is in scope where it is written. One
that reads the variable of an outer loop is a correlated subquery: it
answers a question about the current row. Here the question is "what is the
highest price in this book's genre?", and the filter keeps the book that
matches it.

```sdbql
FOR b IN books
  FILTER b.price == MAX(FOR x IN books FILTER x.genre == b.genre RETURN x.price)
  SORT b.genre
  RETURN { genre: b.genre, title: b.title, price: b.price }
```

```result
[
  {"genre": "fantasy", "price": 10.5, "title": "The Hobbit"},
  {"genre": "history", "price": 16.5, "title": "SPQR"},
  {"genre": "science", "price": 11.9, "title": "Cosmos"},
  {"genre": "science fiction", "price": 12.9, "title": "Dune"}
]
```

A count per row is the most common case: [[filter]] shows it with
`LET orders = LENGTH(FOR o IN orders FILTER o.customer == c._key RETURN 1)`.

## Several figures from one subquery {#aggregation}

A subquery that ends with a `COLLECT AGGREGATE` and no grouping key returns
exactly one row. [[FIRST]] takes it out of its array, and the outer query
reads its fields. One pass over a customer's orders gives the count and the
date of the latest one:

```sdbql
FOR c IN customers
  LET stats = FIRST(
    FOR o IN orders
      FILTER o.customer == c._key
      COLLECT AGGREGATE n = COUNT(), last = MAX(o.placed_at)
      RETURN { n, last }
  )
  SORT c.name
  RETURN { name: c.name, orders: stats.n, last: stats.last }
```

```result
[
  {"last": "2024-12-06T11:45:00Z", "name": "Ada Morel", "orders": 3},
  {"last": "2024-12-06T13:20:00Z", "name": "Ben Okafor", "orders": 2},
  {"last": "2024-11-21T12:00:00Z", "name": "Chloé Lefèvre", "orders": 2},
  {"last": "2024-12-01T08:30:00Z", "name": "Dmitri Petrov", "orders": 1},
  {"last": "2024-12-03T17:10:00Z", "name": "Emma Schmidt", "orders": 2},
  {"last": null, "name": "Farid Haddad", "orders": 0}
]
```

The same figures can be had by collecting the values and calling the array
functions on them: `LET totals = (FOR o IN … RETURN o.total)`, then
`SUM(totals)`, `AVG(totals)`, `MEDIAN(totals)`. The subquery then runs once
per row, and each function reads the array it left.

## A subquery is always an array

Even when it returns one row, and even when it returns none. A field read
on the array is `null`, which looks like a missing document:

```sdbql
LET oldest = (FOR c IN customers SORT c.age DESC LIMIT 1 RETURN c)
RETURN oldest.name
```

```result
null
```

Take the row out with [[FIRST]], or with `[0]` after the closing
parenthesis:

```sdbql
LET oldest = FIRST(FOR c IN customers SORT c.age DESC LIMIT 1 RETURN c)
RETURN oldest.name
```

```result
"Dmitri Petrov"
```

A subquery that matches nothing is `[]`, never `null`, and `FIRST` of it is
`null`:

```sdbql
RETURN {
  rows: (FOR o IN orders FILTER o.total > 1000 RETURN o._key),
  first: FIRST(FOR o IN orders FILTER o.total > 1000 RETURN o._key)
}
```

```result
{"first": null, "rows": []}
```

## Names stay inside

The variables a subquery declares end with it. The outer query can read the
array, not the loop variable that built it:

```sdbql
FOR c IN customers
  FILTER c.tier == "gold"
  LET n = LENGTH(FOR o IN orders FILTER o.customer == c._key RETURN 1)
  RETURN o._key
```

```error
Query execution error: Variable 'o' not found
```

A subquery may reuse a name of the outer query. Inside it, the name is the
subquery's own, and the outer value cannot be reached: rename one of the
two when the subquery has to read both.

## What a subquery can be

A subquery starts with `FOR` or `LET`. A bare `RETURN` in parentheses is not
one, and neither is a [[with]]:

```sdbql
RETURN (RETURN 1)
```

```error
Unexpected token in expression: Return
```

After that first word it is a full query: [[sort]], [[limit]], [[collect]],
[[joins|joins]], [[set-operations|UNION, INTERSECT and EXCEPT]], and other
subqueries. Nesting stops at 64 levels (`Query nesting too deep (max
64)`). A subquery can also write: `(FOR … INSERT … RETURN NEW._key)` returns
what it inserted, see [[writes]].

## When a subquery fails

An error raised inside a subquery is the error of the clause that holds it.
In a `LET` or a `RETURN`, the query fails. In a `FILTER`, the row is
dropped and the query goes on, as [[filter]] does for any expression that
fails on a row. `UPPER` takes text and `o.total` is a number, so this
returns nothing, without a message:

```sdbql
FOR c IN customers
  FILTER LENGTH(FOR o IN orders FILTER o.customer == c._key RETURN UPPER(o.total)) > 0
  RETURN c.name
```

```result
[]
```

## How often it runs {#cost}

A subquery that reads nothing from the rows around it runs once for the
whole query, wherever it is written. `FILTER o.customer IN (FOR c IN
customers … RETURN c._key)` does not read `customers` again for each order.

A correlated subquery runs once for each distinct set of outer values it
reads. What one run costs depends on the `FILTER` inside it:

- `==` or `IN` on `_key`, or on a field with an index: a run is a lookup.
- `==` or `IN` on a field without an index: the first run scans the
  collection. From the second run the server keeps its documents in memory,
  hashed by that field, and each row reads only its own entries. A
  collection too large for the query's row ceiling is scanned on every run
  instead.
- Anything else (`<`, a function of the field): a scan on every run.

Two things turn this off, and the subquery is then evaluated again for
every row: a query that writes, and a subquery that calls a function whose
answer changes from call to call ([[RAND]], [[NOW]], [[UUID]]).

When the question is the same for every row, a single pass often replaces
the subquery. Counting orders per customer reads `orders` once:

```sdbql
FOR o IN orders
  COLLECT customer = o.customer WITH COUNT INTO n
  RETURN { customer, n }
```

```result
[
  {"customer": "ada", "n": 3},
  {"customer": "ben", "n": 2},
  {"customer": "chloe", "n": 2},
  {"customer": "dmitri", "n": 1},
  {"customer": "emma", "n": 2}
]
```

It is not the same answer: the customers without an order are missing,
where the subquery gave them `0`. Start from `customers` and use a
[[joins|left join]] to keep them, or keep the subquery.

A subquery written in a `LET` after [[limit]] runs only for the rows that
are returned, not for every row that was sorted:

```sdbql
FOR c IN customers
  SORT c.name
  LIMIT 2
  LET n = LENGTH(FOR o IN orders FILTER o.customer == c._key RETURN 1)
  RETURN { name: c.name, orders: n }
```

```result
[
  {"name": "Ada Morel", "orders": 3},
  {"name": "Ben Okafor", "orders": 2}
]
```

[[explain]] lists the loops of a subquery among `collections`, with a
`subquery` field that names the clause holding it (`LET n`, `FILTER`,
`RETURN`) and the access it uses (`full_scan`, `index_lookup`).
