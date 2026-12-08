title: UNION, INTERSECT, EXCEPT
summary: Combine the rows of two queries: all of them, those in both, or those in the first only.
group: Combining
order: 32
syntax: query UNION [ALL] | INTERSECT | EXCEPT query

A set operator stands between two complete queries, each with its own
`RETURN`, and makes one result of their rows. `UNION` returns the rows of
both, each row once. The customers who have a paid order, or a shipped one:

```sdbql
FOR o IN orders
  FILTER o.status == "paid"
  RETURN o.customer
UNION
FOR o IN orders
  FILTER o.status == "shipped"
  RETURN o.customer
```

```result
["ada", "ben", "chloe", "emma"]
```

## UNION ALL keeps the duplicates

`UNION ALL` appends the rows of the second query to those of the first and
removes nothing. Ada has two paid orders and one shipped: she is there three
times.

```sdbql
FOR o IN orders
  FILTER o.status == "paid"
  RETURN o.customer
UNION ALL
FOR o IN orders
  FILTER o.status == "shipped"
  RETURN o.customer
```

```result
["ada", "ben", "ben", "chloe", "emma", "ada", "ada", "emma"]
```

## INTERSECT: the rows in both

```sdbql
FOR o IN orders
  FILTER o.status == "paid"
  RETURN o.customer
INTERSECT
FOR o IN orders
  FILTER o.status == "shipped"
  RETURN o.customer
```

```result
["ada", "emma"]
```

## EXCEPT: the rows of the first that are not in the second

The side matters. The customers who never ordered are the keys of
`customers` less the keys that `orders` names; the other way round, the
result would be empty.

```sdbql
FOR c IN customers
  RETURN c._key
EXCEPT
FOR o IN orders
  RETURN o.customer
```

```result
["farid"]
```

## How rows are compared {#comparison}

A row is what a `RETURN` produced: a number, a text, an array, an object.
Two rows are the same when their values are equal, as `==` understands it:

- `1` and `1.0` are one row; `2` and `"2"` are two.
- Two objects are the same row when they have the same fields with the same
  values, in whatever order the fields were written.
- Two arrays are the same row when they hold the same values in the same
  order.

```sdbql
FOR x IN [1, 2]
  RETURN x
UNION
FOR y IN [2.0, "2", 3]
  RETURN y
```

```result
[1, 2, "2", 3]
```

So return the same shape on both sides. Here the two sides write the fields
in a different order and the rows still meet:

```sdbql
FOR c IN customers
  FILTER c.country == "FR"
  RETURN { name: c.name, tier: c.tier }
INTERSECT
FOR c IN customers
  FILTER c.tier == "gold"
  RETURN { tier: c.tier, name: c.name }
```

```result
[
  {"name": "Ada Morel", "tier": "gold"},
  {"name": "Chloé Lefèvre", "tier": "gold"}
]
```

Nothing checks that the two sides look alike. A `UNION` of names and of
objects is accepted and returns a list that holds both.

`UNION`, `INTERSECT` and `EXCEPT` return each row once, and that includes
the rows of the first query among themselves. `[1, 1, 2]` less a value it
does not hold comes back as two rows:

```sdbql
FOR x IN [1, 1, 2]
  RETURN x
EXCEPT
FOR y IN [5]
  RETURN y
```

```result
[1, 2]
```

## The order of the result

The rows of the first query come first, in its order, then the rows of the
second that were not seen yet. `INTERSECT` and `EXCEPT` keep the order of
the first query.

A [[sort]] or a [[limit]] written in a block belongs to that block. The two
oldest customers, then the two youngest:

```sdbql
FOR c IN customers
  SORT c.age DESC
  LIMIT 2
  RETURN c.name
UNION ALL
FOR c IN customers
  SORT c.age
  LIMIT 2
  RETURN c.name
```

```result
["Dmitri Petrov", "Ben Okafor", "Emma Schmidt", "Chloé Lefèvre"]
```

## Sorting and limiting the combined result {#sort-limit}

A block ends with its `RETURN`, so nothing can be written after the last
one:

```sdbql
FOR o IN orders
  FILTER o.status == "paid"
  RETURN o.customer
UNION
FOR o IN orders
  FILTER o.status == "shipped"
  RETURN o.customer
SORT 1
```

```error
Unexpected token after query: Sort
```

Put the combination in parentheses and loop over it. It is then a
[[subqueries|subquery]], and the outer query sorts, limits, filters or
groups its rows:

```sdbql
FOR customer IN (
    FOR o IN orders FILTER o.status == "paid" RETURN o.customer
    UNION
    FOR o IN orders FILTER o.status == "shipped" RETURN o.customer
  )
  SORT customer DESC
  LIMIT 2
  RETURN customer
```

```result
["emma", "chloe"]
```

The same parentheses make it a function argument: `LENGTH(… UNION …)`
counts the combined rows.

## Several operators {#precedence}

`INTERSECT` binds tighter than `UNION` and `EXCEPT`, as in SQL. `a UNION b
INTERSECT c` is `a UNION (b INTERSECT c)`: here, the customers with a paid
order, plus those who have a shipped order and live in Germany.

```sdbql
FOR o IN orders FILTER o.status == "paid" RETURN o.customer
UNION
FOR o IN orders FILTER o.status == "shipped" RETURN o.customer
INTERSECT
FOR c IN customers FILTER c.country == "DE" RETURN c._key
```

```result
["ada", "ben", "chloe", "emma"]
```

Parentheses around a block, or around several, group them differently.
With the union in parentheses, the intersection applies to all of it:

```sdbql
(
  FOR o IN orders FILTER o.status == "paid" RETURN o.customer
  UNION
  FOR o IN orders FILTER o.status == "shipped" RETURN o.customer
)
INTERSECT
FOR c IN customers FILTER c.country == "DE" RETURN c._key
```

```result
["ben", "emma"]
```

`UNION` and `EXCEPT` have the same precedence and are applied from left to
right: `a EXCEPT b EXCEPT c` is `(a EXCEPT b) EXCEPT c`.

## What each block can see

Each block is a query of its own, with its own variables. A [[let]] written
before the first block belongs to the first block, and the second cannot
read it:

```sdbql
LET wanted = "paid"
FOR o IN orders
  FILTER o.status == wanted
  RETURN o.customer
UNION
FOR c IN customers
  RETURN CONCAT(c._key, " ", wanted)
```

```error
Query execution error: Variable 'wanted' not found
```

In a `FILTER`, the same mistake does not even fail. A [[filter]] drops the
rows whose condition cannot be evaluated, so the second block returns
nothing and the result is quietly that of the first.

Two things are shared by every block: [[bind-variables|bind variables]],
and the names defined by a [[with]] written before the first block, which
is evaluated once for the whole statement.

```sdbql
WITH paid AS (FOR o IN orders FILTER o.status == "paid" RETURN o)
FOR o IN paid
  FILTER o.total > 30
  RETURN o._key
UNION
FOR o IN paid
  FILTER o.store == "berlin"
  RETURN o._key
```

```result
["o1", "o5", "o10", "o3", "o7"]
```

## Where a set operator can be written

- Between two blocks of a statement, as above.
- Inside a subquery, between its blocks: `(FOR … RETURN … UNION FOR …
  RETURN …)`.
- In the body of a [[with|CTE]]. `WITH RECURSIVE` requires `UNION ALL`
  between its two parts.

A block starts with `FOR`, `LET`, `RETURN` or `WITH`, and may be wrapped in
parentheses. An operator with nothing after it is a parse error (`Expected
a query after UNION/INTERSECT/EXCEPT`). There is no `UNION DISTINCT` and no
`MINUS`: `UNION` alone is the distinct one, and `EXCEPT` is the difference.

## What it costs

Every block runs in full, one after the other, and its rows are held until
the combination is done; together they count against the query's row
ceiling. `UNION ALL` only appends. The other three hash every row to find
the duplicates.

Two blocks over the same collection read it twice. When the two sides
differ only by their condition, one loop with `FILTER a OR b` reads it once
and returns each document once, which is what the `UNION` was for.

## Not the array functions {#array-functions}

The operators combine queries. To combine two arrays inside one expression,
two `tags` fields for example, use the functions:

| Between queries | Between arrays |
|---|---|
| `UNION` | [[UNION]], [[UNION_DISTINCT]] |
| `UNION ALL` | [[APPEND]] |
| `INTERSECT` | [[INTERSECTION]] |
| `EXCEPT` | [[MINUS]] |
| | [[OUTERSECTION]]: the values that are in one array only |

```sdbql
LET dune = DOCUMENT("books/dune").tags
LET foundation = DOCUMENT("books/foundation").tags
RETURN {
  both: INTERSECTION(dune, foundation),
  either: UNION(dune, foundation),
  dune_only: MINUS(dune, foundation)
}
```

```result
{
  "both": ["classic"],
  "dune_only": ["desert", "politics"],
  "either": ["classic", "desert", "politics", "empire"]
}
```

The functions compare values the way the operators compare rows, and the
function `UNION` removes duplicates too.
