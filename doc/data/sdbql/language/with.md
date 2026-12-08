title: WITH
summary: Names the result of a query so that the query after it can read it, and repeats a query on its own rows with RECURSIVE.
group: Combining
order: 33
syntax: WITH [RECURSIVE] name AS ( query ) [, name AS ( query ) …] query

`WITH` runs a query first and gives its rows a name. The query that follows
reads the name as it would read an array. This is a common table
expression, a CTE.

```sdbql
WITH gold AS (
  FOR c IN customers
    FILTER c.tier == "gold"
    RETURN c
)
FOR g IN gold
  SORT g.name
  RETURN g.name
```

```result
["Ada Morel", "Chloé Lefèvre"]
```

## Several names {#multiple}

Separate the definitions with commas. They are evaluated in the order
written, and each one can read those before it: `big` is computed from
`paid`, not from `orders`.

```sdbql
WITH
  paid AS (FOR o IN orders FILTER o.status == "paid" RETURN o),
  big AS (FOR o IN paid FILTER o.total > 20 RETURN o)
FOR o IN big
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

## A name is an array

The name holds the rows of its query, as an array. It can be read any
number of times, in any place an array fits: after `FOR … IN`, on the right
of `IN`, as the argument of [[LENGTH]] or [[SUM]]. The query behind it ran
once, before the main query started.

```sdbql
WITH paid AS (FOR o IN orders FILTER o.status == "paid" RETURN o)
FOR c IN customers
  LET mine = (FOR o IN paid FILTER o.customer == c._key RETURN o)
  FILTER LENGTH(mine) > 0
  SORT c.name
  RETURN { name: c.name, orders: LENGTH(mine), of: LENGTH(paid) }
```

```result
[
  {"name": "Ada Morel", "of": 6, "orders": 2},
  {"name": "Ben Okafor", "of": 6, "orders": 2},
  {"name": "Chloé Lefèvre", "of": 6, "orders": 1},
  {"name": "Emma Schmidt", "of": 6, "orders": 1}
]
```

Returned as it is, the name gives the whole array:

```sdbql
WITH gold AS (FOR c IN customers FILTER c.tier == "gold" RETURN c._key)
RETURN gold
```

```result
["ada", "chloe"]
```

## A column list is accepted and ignored {#column-names}

SQL lets a CTE rename its columns: `WITH t (name, age) AS (…)`. The list is
parsed here and then does nothing. The rows keep the shape their `RETURN`
gave them, so a name from the list reads as a missing field:

```sdbql
WITH t (name, age) AS (
  FOR c IN customers
    SORT c.age
    LIMIT 2
    RETURN [c.name, c.age]
)
FOR x IN t
  RETURN { by_name: x.name, by_position: x[0] }
```

```result
[
  {"by_name": null, "by_position": "Emma Schmidt"},
  {"by_name": null, "by_position": "Chloé Lefèvre"}
]
```

Name the fields in the `RETURN` of the definition instead: `RETURN { name:
c.name, age: c.age }`.

## WITH or LET {#with-or-let}

`WITH name AS (query)` and `LET name = (query)` written before the first
`FOR` do the same thing: run the query once and bind its rows to a name. A
[[let]] with a [[subqueries|subquery]] can be read several times too, and a
later `LET` can read an earlier one. They differ here:

| | `WITH` | `LET` |
|---|---|---|
| Where it is written | Only at the start of a query. | Anywhere among the clauses, also inside a loop. |
| What it holds | The rows of a query. | Any value: a number, an object, a subquery. |
| Seen by the blocks of a [[set-operations\|UNION]] | By all of them. | By the first block only. |
| What the query in parentheses starts with | `FOR`, `LET`, `RETURN`, or another `WITH`. | `FOR` or `LET`. |
| Recursion | `WITH RECURSIVE`. | No. |

Use `WITH` when several parts of a statement share one intermediate
result, or when the result is recursive. Use `LET` for a value, and for
anything computed per row.

## WITH RECURSIVE {#recursive}

A recursive definition has two parts joined by `UNION ALL`: an anchor that
runs once, and a step that runs again and again. Inside the step, the name
holds the rows of the round before, not everything found so far. The
recursion ends when a round returns no row.

```sdbql
WITH RECURSIVE numbers AS (
  RETURN 1
  UNION ALL
  FOR n IN numbers
    FILTER n < 5
    RETURN n + 1
)
FOR n IN numbers
  RETURN n
```

```result
[1, 2, 3, 4, 5]
```

The anchor returns `1`. The first round sees `[1]` and returns `2`, the
second sees `[2]`, and so on until the round that sees `[5]` returns
nothing. In the main query the name holds every round in order: the
anchor's rows, then each round's.

### Walking a hierarchy

This is what recursion is for: a manager and everyone below, a category and
its subcategories, a part and its components. Each round finds the next
level from the level before. In the sample data, `follows` says who follows
whom; starting from Ada, who can be reached, and in how many steps?

```sdbql
WITH RECURSIVE reach AS (
  RETURN { who: "customers/ada", path: ["customers/ada"] }
  UNION ALL
  FOR r IN reach
    FOR f IN follows
      FILTER f._from == r.who AND f._to NOT IN r.path
      RETURN { who: f._to, path: APPEND(r.path, f._to) }
)
FOR r IN reach
  RETURN { who: DOCUMENT(r.who).name, steps: LENGTH(r.path) - 1 }
```

```result
[
  {"steps": 0, "who": "Ada Morel"},
  {"steps": 1, "who": "Ben Okafor"},
  {"steps": 1, "who": "Chloé Lefèvre"},
  {"steps": 2, "who": "Emma Schmidt"},
  {"steps": 2, "who": "Farid Haddad"},
  {"steps": 3, "who": "Dmitri Petrov"}
]
```

Each row carries the path that led to it, and the step refuses an edge that
leads back onto that path. Without that, the walk would never end: Chloé
follows Ada, who follows Chloé.

`follows` is an edge collection, so a graph [[traversals|traversal]]
answers the same question with less text. Recursion earns its place when
the hierarchy is a plain field (`parent`, `manager`) or when each level
needs a computation.

### A recursion that does not end

The step keeps running while it returns rows. On data with a cycle, a step
that does not remember where it has been returns rows forever. The server
stops it after 1,000 rounds:

```sdbql
WITH RECURSIVE reach AS (
  RETURN "customers/ada"
  UNION ALL
  FOR f IN follows
    FILTER f._from IN reach
    RETURN f._to
)
FOR r IN reach
  RETURN r
```

```error
Query execution error: Recursive CTE 'reach' exceeded 1000 iterations (possible infinite recursion)
```

A definition is also stopped when it has produced more than 1,000,000 rows
(`Recursive CTE 'reach' produced more than 1000000 rows`). Two ways to make
a walk end by itself: carry the path and refuse what is already on it, as
above, or carry a depth and stop at a maximum (`FILTER r.depth < 3`).

A `LIMIT` in the main query does not help. The definition is evaluated
completely before the main query reads its first row.

### What a recursive definition must look like

- The parts are joined by `UNION ALL`. With `UNION`, the query fails:
  `Recursive CTE 'numbers' only supports UNION ALL between anchor and
  recursive steps`. Duplicates are therefore kept: a document reached by
  two routes is there twice. `RETURN DISTINCT` in the main query removes
  them.
- There can be several steps, each after its own `UNION ALL`. Every round
  runs them all on the same previous rows.
- The anchor and each step are full queries, with their own `LET`, `SORT`,
  `LIMIT` or nested `WITH`.
- `RECURSIVE` applies to every definition of the list. A plain one written
  beside a recursive one is refused:

```sdbql
WITH RECURSIVE
  gold AS (FOR c IN customers FILTER c.tier == "gold" RETURN c._key),
  numbers AS (RETURN 1 UNION ALL FOR n IN numbers FILTER n < 3 RETURN n + 1)
FOR n IN numbers
  RETURN n
```

```error
Query execution error: Recursive CTE 'gold' requires a body of the form `<anchor query> UNION ALL <recursive step>`
```

To use both kinds in one statement, give the recursive one a `WITH` of its
own, inside a definition of a plain list:

```sdbql
WITH
  numbers AS (
    WITH RECURSIVE n AS (RETURN 1 UNION ALL FOR x IN n FILTER x < 3 RETURN x + 1)
    FOR x IN n
      RETURN x
  ),
  gold AS (FOR c IN customers FILTER c.tier == "gold" SORT c.name RETURN c.name)
FOR n IN numbers
  FOR g IN gold
    RETURN CONCAT(n, " ", g)
```

```result
[
  "1 Ada Morel",
  "1 Chloé Lefèvre",
  "2 Ada Morel",
  "2 Chloé Lefèvre",
  "3 Ada Morel",
  "3 Chloé Lefèvre"
]
```

## Where WITH can be written {#syntax}

```sdbql
WITH [RECURSIVE]
  name [(column, …)] AS ( query ),
  name [(column, …)] AS ( query )
query
```

- At the very start of a statement, before any `LET` or `FOR`. A `WITH`
  after a `LET` is a parse error.
- At the start of the query of another definition, as in the example above.
- At the start of a block of a [[set-operations|set operation]]. Written
  before the first block, it is evaluated once and every block can read it.
- Not at the start of a [[subqueries|subquery]] in parentheses, which begins
  with `FOR` or `LET`:

```sdbql
RETURN (WITH t AS (FOR i IN 1..3 RETURN i) FOR x IN t RETURN x)
```

```error
Unexpected token in expression: With
```

The query of a definition can read [[bind-variables|bind variables]] and
the definitions before it. It cannot read a `LET` of the main query, which
comes later.

## What to watch for

- **A name hides a collection.** After `WITH customers AS (…)`, `FOR c IN
  customers` loops over the definition, not over the collection. Choose a
  name no collection has.
- **A second definition of a name replaces the first**, without a message.
- **Every definition runs**, whether or not the main query reads it, and an
  error in one fails the statement. A definition can write (`FOR … INSERT …
  RETURN NEW._key`), and it then writes once, however many times its name
  is read.
- **The rows are held in memory** until the statement ends. A definition
  that returns whole documents of a large collection costs what a subquery
  in a `LET` costs; return only the fields the main query reads.
- **A name cannot follow `JOIN`.** [[joins|JOIN … ON]] takes a stored
  collection. Loop over the name with a nested `FOR` instead.
