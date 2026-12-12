title: Window functions
summary: Compute a value for each row from the rows around it, without grouping them: a rank, a running total, a moving average.
group: Grouping
order: 41
syntax: FUNCTION(args) OVER ([PARTITION BY expr, …] [ORDER BY expr [ASC | DESC], …] [ROWS | RANGE frame])

A function followed by `OVER (…)` is computed for each row from a set of
rows, its window, and the row stays in the result. Where [[collect]] returns
one row per group, a window function returns every row with one more value.
The orders of each customer, numbered by date:

```sdbql
FOR o IN orders
  SORT o.customer, o.placed_at
  LIMIT 6
  RETURN {
    customer: o.customer,
    order: o._key,
    nth: ROW_NUMBER() OVER (PARTITION BY o.customer ORDER BY o.placed_at)
  }
```

```result
[
  {"customer": "ada", "nth": 1, "order": "o1"},
  {"customer": "ada", "nth": 2, "order": "o2"},
  {"customer": "ada", "nth": 3, "order": "o9"},
  {"customer": "ben", "nth": 1, "order": "o3"},
  {"customer": "ben", "nth": 2, "order": "o10"},
  {"customer": "chloe", "nth": 1, "order": "o4"}
]
```

This page is about `OVER`. The `WINDOW TUMBLING` and `WINDOW SLIDING`
clauses are a different thing: they cut a stream into intervals of time, see
[Stream processing](/docs/streams).

## The window: PARTITION BY and ORDER BY {#over}

The parentheses after `OVER` say which rows a row is computed with:

- `PARTITION BY` splits the rows into partitions, one per value of its
  expressions. A row only sees its own partition. Without it, all the rows
  are one partition.
- `ORDER BY` orders the rows inside each partition, ascending unless `DESC`
  is written. Ranks and neighbours are read in that order. It is the window's
  own order, independent of the query's [[sort]].

Both take several expressions separated by commas, and both can be left
out. `OVER ()` is every row:

```sdbql
FOR c IN customers
  SORT c.name
  RETURN {
    name: c.name,
    tier: c.tier,
    in_tier: COUNT(1) OVER (PARTITION BY c.tier),
    of: COUNT(1) OVER ()
  }
```

```result
[
  {"in_tier": 2, "name": "Ada Morel", "of": 6, "tier": "gold"},
  {"in_tier": 2, "name": "Ben Okafor", "of": 6, "tier": "silver"},
  {"in_tier": 2, "name": "Chloé Lefèvre", "of": 6, "tier": "gold"},
  {"in_tier": 2, "name": "Dmitri Petrov", "of": 6, "tier": "bronze"},
  {"in_tier": 2, "name": "Emma Schmidt", "of": 6, "tier": "silver"},
  {"in_tier": 2, "name": "Farid Haddad", "of": 6, "tier": "bronze"}
]
```

## The functions {#functions}

| Purpose | Functions |
|---|---|
| The position of the row | [[ROW_NUMBER]], [[RANK]], [[DENSE_RANK]], [[PERCENT_RANK]], [[CUME_DIST]], [[NTILE]] |
| The value of another row | [[LAG]], [[LEAD]], [[FIRST_VALUE]], [[LAST_VALUE]], [[NTH_VALUE]] |
| An aggregate of the window | [[SUM]], [[AVG]], [[COUNT]], [[MIN]], [[MAX]] |

These sixteen are the whole list. The other aggregates of [[collect]] are
not window functions:

```sdbql
FOR c IN customers
  RETURN MEDIAN(c.age) OVER ()
```

```error
Query execution error: Unknown window function: MEDIAN
```

And the first two rows of the table exist only with `OVER`. Called as a
plain function, `ROW_NUMBER()` is `Unknown function: ROW_NUMBER`.

## Ranking {#ranking}

The three numbering functions differ on rows that tie. [[ROW_NUMBER]]
counts 1, 2, 3 whatever the values. [[RANK]] gives equal rows the same rank
and then skips. [[DENSE_RANK]] does not skip. Three customers have two
orders each:

```sdbql
FOR o IN orders
  COLLECT customer = o.customer WITH COUNT INTO n
  SORT n DESC, customer
  RETURN {
    customer,
    n,
    row: ROW_NUMBER() OVER (ORDER BY n DESC),
    rank: RANK() OVER (ORDER BY n DESC),
    dense: DENSE_RANK() OVER (ORDER BY n DESC)
  }
```

```result
[
  {"customer": "ada", "dense": 1, "n": 3, "rank": 1, "row": 1},
  {"customer": "ben", "dense": 2, "n": 2, "rank": 2, "row": 2},
  {"customer": "chloe", "dense": 2, "n": 2, "rank": 2, "row": 3},
  {"customer": "emma", "dense": 2, "n": 2, "rank": 2, "row": 4},
  {"customer": "dmitri", "dense": 3, "n": 1, "rank": 5, "row": 5}
]
```

Among rows that tie, `ROW_NUMBER` follows the order in which the rows
reached the window. Add a second key to the `ORDER BY` to decide it.

## The row before, the row after {#lag-lead}

[[LAG]] reads a value on the previous row of the window, [[LEAD]] on the
next one. The first row has no previous row and gets `null`, or the default
given as third argument (`LAG(x, 1, 0)`). The change in visitors from one
hour to the next:

```sdbql
FOR f IN footfall
  FILTER f.store == "paris"
  LET prev = LAG(f.visitors) OVER (ORDER BY f.ts)
  SORT f.ts
  RETURN {
    hour: SUBSTRING(f.ts, 11, 5),
    visitors: f.visitors,
    change: prev == null ? null : f.visitors - prev
  }
```

```result
[
  {"change": null, "hour": "09:00", "visitors": 40},
  {"change": 12, "hour": "10:00", "visitors": 52},
  {"change": 9, "hour": "11:00", "visitors": 61},
  {"change": -3, "hour": "12:00", "visitors": 58},
  {"change": -9, "hour": "13:00", "visitors": 49},
  {"change": -14, "hour": "14:00", "visitors": 35}
]
```

Test the `null` before computing with it: in arithmetic `null` counts as
`0`, and `f.visitors - prev` would report a rise of 40 for the first hour.

[[FIRST_VALUE]], [[LAST_VALUE]] and [[NTH_VALUE]] read the first, last or
n-th row of the whole partition. `LAST_VALUE` is the last row of the
partition, not the current row as in SQL, unless a [frame](#frames) says
otherwise.

## Running totals and totals {#running}

An aggregate over a window with an `ORDER BY` runs from the start of the
partition to the current row. Over a window without one, it covers the
whole partition, and every row gets the same value. One gives a running
total, the other a share of the total:

```sdbql
FOR f IN footfall
  FILTER f.store == "paris"
  SORT f.ts
  RETURN {
    hour: SUBSTRING(f.ts, 11, 5),
    visitors: f.visitors,
    so_far: SUM(f.visitors) OVER (ORDER BY f.ts),
    share: ROUND(100 * f.visitors / SUM(f.visitors) OVER ())
  }
```

```result
[
  {"hour": "09:00", "share": 14.0, "so_far": 40, "visitors": 40},
  {"hour": "10:00", "share": 18.0, "so_far": 92, "visitors": 52},
  {"hour": "11:00", "share": 21.0, "so_far": 153, "visitors": 61},
  {"hour": "12:00", "share": 20.0, "so_far": 211, "visitors": 58},
  {"hour": "13:00", "share": 17.0, "so_far": 260, "visitors": 49},
  {"hour": "14:00", "share": 12.0, "so_far": 295, "visitors": 35}
]
```

Two things differ from SQL here.

Rows with the same `ORDER BY` value are added one at a time, in the order
they arrived. SQL would give the two fantasy books the same running total;
here the first has its own:

```sdbql
FOR b IN books
  SORT b.genre, b.title
  LIMIT 4
  RETURN {
    genre: b.genre,
    pages: b.pages,
    running: SUM(b.pages) OVER (ORDER BY b.genre)
  }
```

```result
[
  {"genre": "fantasy", "pages": 205, "running": 205},
  {"genre": "fantasy", "pages": 310, "running": 515},
  {"genre": "history", "pages": 608, "running": 1123},
  {"genre": "history", "pages": 498, "running": 1621}
]
```

And `COUNT` over a window counts the values that are not `null`, so it needs
an argument. `COUNT()` with none counts nothing and returns `0`; write
`COUNT(1)` to count rows.

```sdbql
FOR c IN customers
  SORT c.name
  LIMIT 1
  RETURN {
    no_argument: COUNT() OVER (),
    rows: COUNT(1) OVER (),
    with_email: COUNT(c.email) OVER ()
  }
```

```result
[
  {"no_argument": 0, "rows": 6, "with_email": 5}
]
```

## Frames: ROWS and RANGE {#frames}

A frame, written after the `ORDER BY`, says which rows of the partition an
aggregate reads for each row. `ROWS` counts rows. The average of each hour
and the two before it:

```sdbql
FOR f IN footfall
  FILTER f.store == "paris"
  SORT f.ts
  RETURN {
    hour: SUBSTRING(f.ts, 11, 5),
    visitors: f.visitors,
    avg3: ROUND(AVG(f.visitors) OVER (ORDER BY f.ts ROWS BETWEEN 2 PRECEDING AND CURRENT ROW), 1)
  }
```

```result
[
  {"avg3": 40.0, "hour": "09:00", "visitors": 40},
  {"avg3": 46.0, "hour": "10:00", "visitors": 52},
  {"avg3": 51.0, "hour": "11:00", "visitors": 61},
  {"avg3": 57.0, "hour": "12:00", "visitors": 58},
  {"avg3": 56.0, "hour": "13:00", "visitors": 49},
  {"avg3": 47.3, "hour": "14:00", "visitors": 35}
]
```

A frame is `ROWS BETWEEN start AND end` or `RANGE BETWEEN start AND end`.
Each bound is one of:

| Bound | Meaning |
|---|---|
| `UNBOUNDED PRECEDING` | The first row of the partition. |
| `n PRECEDING` | `n` rows, or a distance of `n`, before the current row. |
| `CURRENT ROW` | The current row. |
| `n FOLLOWING` | `n` rows, or a distance of `n`, after it. |
| `UNBOUNDED FOLLOWING` | The last row of the partition. |

`n` is a literal or a [[bind-variables|bind variable]]. `ROWS 2 PRECEDING`,
with no `BETWEEN`, is short for `ROWS BETWEEN 2 PRECEDING AND CURRENT ROW`.

### RANGE measures a distance

`RANGE` does not count rows: it takes the rows whose `ORDER BY` value lies
within a distance of the current row's. On a date, the distance is an
interval written as text (`"1h"`, `"7d"`) or a number of milliseconds. On a
number, it is a number. Visitors of the current hour and of the hour
before, whether or not a reading exists for every hour:

```sdbql
FOR f IN footfall
  FILTER f.store == "paris"
  SORT f.ts
  RETURN {
    hour: SUBSTRING(f.ts, 11, 5),
    visitors: f.visitors,
    two_hours: SUM(f.visitors) OVER (ORDER BY f.ts RANGE BETWEEN "1h" PRECEDING AND CURRENT ROW)
  }
```

```result
[
  {"hour": "09:00", "two_hours": 40, "visitors": 40},
  {"hour": "10:00", "two_hours": 92, "visitors": 52},
  {"hour": "11:00", "two_hours": 113, "visitors": 61},
  {"hour": "12:00", "two_hours": 119, "visitors": 58},
  {"hour": "13:00", "two_hours": 107, "visitors": 49},
  {"hour": "14:00", "two_hours": 84, "visitors": 35}
]
```

`RANGE` with a distance needs exactly one `ORDER BY` key, and that key must
be a number or a date:

```sdbql
FOR f IN footfall
  RETURN SUM(f.visitors) OVER (ORDER BY f.store RANGE BETWEEN 1 PRECEDING AND CURRENT ROW)
```

```error
Query execution error: RANGE frame: the ORDER BY key must be a number or a date, not "lyon"
```

### What a frame holds

- A `null` in the frame is skipped, not counted as `0`. Lyon's 11:00 reading
  is missing, and the average at 11:00 is that of the two readings before
  it:

```sdbql
FOR f IN footfall
  FILTER f.store == "lyon"
  SORT f.ts
  LIMIT 4
  RETURN {
    hour: SUBSTRING(f.ts, 11, 5),
    visitors: f.visitors,
    avg3: AVG(f.visitors) OVER (ORDER BY f.ts ROWS 2 PRECEDING)
  }
```

```result
[
  {"avg3": 12.0, "hour": "09:00", "visitors": 12},
  {"avg3": 15.0, "hour": "10:00", "visitors": 18},
  {"avg3": 15.0, "hour": "11:00", "visitors": null},
  {"avg3": 24.5, "hour": "12:00", "visitors": 31}
]
```

- A frame that holds no row gives `0` for `SUM` and `COUNT`, and `null` for
  `AVG`, `MIN`, `MAX` and the `_VALUE` functions. The last hour has no hour
  after it:

```sdbql
FOR f IN footfall
  FILTER f.store == "paris"
  SORT f.ts DESC
  LIMIT 2
  RETURN {
    hour: SUBSTRING(f.ts, 11, 5),
    next_sum: SUM(f.visitors) OVER (ORDER BY f.ts ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING),
    next_avg: AVG(f.visitors) OVER (ORDER BY f.ts ROWS BETWEEN 1 FOLLOWING AND 2 FOLLOWING)
  }
```

```result
[
  {"hour": "14:00", "next_avg": null, "next_sum": 0},
  {"hour": "13:00", "next_avg": 35.0, "next_sum": 35}
]
```

- Frames apply to `SUM`, `AVG`, `COUNT`, `MIN`, `MAX`, `FIRST_VALUE`,
  `LAST_VALUE` and `NTH_VALUE`. The ranking functions, `LAG` and `LEAD`
  accept one and ignore it.
- With `ORDER BY … DESC`, `PRECEDING` and `FOLLOWING` follow the window's
  order: the preceding row is the one with the larger value.
- In a `RANGE` frame, the rows whose key is `null` are only in each other's
  frames.
- A frame cannot start after it ends. `ROWS BETWEEN CURRENT ROW AND 1
  PRECEDING` is a parse error: `A window frame must not start after it
  ends`.

## Where a window function can be written {#where}

In a [[return]], in a [[let]], and in `QUALIFY`. Anywhere else the call
cannot be computed, and the two clauses where that matters most do not say
so.

In a [[filter]], the row is dropped, as for any condition that fails. Every
row fails, so the query returns nothing:

```sdbql
FOR b IN books
  FILTER RANK() OVER (ORDER BY b.price DESC) <= 3
  RETURN b.title
```

```result
[]
```

In a [[sort]], the call is computed as in a `LET` written after the loops,
and the rows are sorted by its value. Up to 3.4.0 it was ignored without an
error, and the rows kept the order they had.

```sdbql
FOR b IN books
  SORT RANK() OVER (ORDER BY b.price DESC)
  LIMIT 3
  RETURN b.title
```

```result
["SPQR", "Sapiens", "Dune"]
```

To filter on the value as well, put the call in a `LET` and use the
variable, which works in both clauses:

```sdbql
FOR b IN books
  LET rank = RANK() OVER (ORDER BY b.price DESC)
  FILTER rank <= 3
  SORT rank
  RETURN { title: b.title, rank }
```

```result
[
  {"rank": 1, "title": "SPQR"},
  {"rank": 2, "title": "Sapiens"},
  {"rank": 3, "title": "Dune"}
]
```

In a [[collect]] key or aggregate, the query fails with a message that
names the three places: `Window function ROW_NUMBER must be used in RETURN,
QUALIFY, or a LET`.

After a `COLLECT`, the rows are the groups, and a window ranges over them.
Stores ranked by revenue, with their share of the total:

```sdbql
FOR o IN orders
  COLLECT store = o.store
  AGGREGATE revenue = SUM(o.total)
  SORT revenue DESC
  RETURN {
    store,
    revenue,
    rank: RANK() OVER (ORDER BY revenue DESC),
    share: ROUND(100 * revenue / SUM(revenue) OVER ())
  }
```

```result
[
  {"rank": 1, "revenue": 64.2, "share": 36.0, "store": "paris"},
  {"rank": 2, "revenue": 56.9, "share": 32.0, "store": "berlin"},
  {"rank": 3, "revenue": 46.3, "share": 26.0, "store": "lyon"},
  {"rank": 4, "revenue": 8.9, "share": 5.0, "store": "madrid"}
]
```

## QUALIFY: filtering on a window {#qualify}

Since 3.8, a standalone `QUALIFY ROW_NUMBER() OVER (…) == 1` with simple field or variable keys can keep the best row of each partition without sorting its members. Ties keep the first input row. A window in RETURN still uses full numbering.

`QUALIFY condition` keeps the rows for which the condition is true, and the
condition may hold window functions. It is to windows what a `FILTER` after
`COLLECT` is to aggregates. The cheapest book in stock of each genre:

```sdbql
FOR b IN books
  FILTER b.stock > 0
  QUALIFY ROW_NUMBER() OVER (PARTITION BY b.genre ORDER BY b.price) == 1
  SORT b.genre
  RETURN { genre: b.genre, title: b.title, price: b.price }
```

```result
[
  {"genre": "fantasy", "price": 8.9, "title": "A Wizard of Earthsea"},
  {"genre": "history", "price": 14.0, "title": "Sapiens"},
  {"genre": "science", "price": 11.9, "title": "Cosmos"},
  {"genre": "science fiction", "price": 12.9, "title": "Dune"}
]
```

Change `== 1` to `<= n` for the top `n` of each group. The two largest
orders of each customer:

```sdbql
FOR o IN orders
  QUALIFY ROW_NUMBER() OVER (PARTITION BY o.customer ORDER BY o.total DESC) <= 2
  SORT o.customer, o.total DESC
  LIMIT 6
  RETURN { customer: o.customer, order: o._key, total: o.total }
```

```result
[
  {"customer": "ada", "order": "o1", "total": 32.3},
  {"customer": "ada", "order": "o2", "total": 14.0},
  {"customer": "ben", "order": "o3", "total": 21.4},
  {"customer": "ben", "order": "o10", "total": 0.2},
  {"customer": "chloe", "order": "o5", "total": 47.6},
  {"customer": "chloe", "order": "o4", "total": 16.5}
]
```

What to know about the clause:

- It is written once, after the loops, their `FILTER`, `LET` and `COLLECT`,
  and before `SORT` and `LIMIT`. A second one is a parse error (`A query has
  one QUALIFY clause`), and so is a `QUALIFY` after a `SORT`.
- After a `COLLECT` it reads the keys and the aggregates.
- Without any window function it is a plain filter, applied before `SORT`.
- An error in the condition fails the query. A `FILTER` would drop the row
  and go on:

```sdbql
FOR b IN books
  QUALIFY UPPER(b.pages) == "X"
  RETURN b.title
```

```error
Query execution error: UPPER: argument 1 must be a string
```

- Neither a `COLLECT` nor a write can follow it. To group, insert or update
  the rows a window selects, use `LET rank = … OVER (…)` and `FILTER rank
  == 1`, as in the example of the section above.

## Which rows a window sees {#evaluation}

A window function is computed over all the rows present at one point of
the query, and that point depends on where the call is written.

**In a RETURN, without QUALIFY:** after `SORT`, before `LIMIT`. The window
sees every row, including those the limit is about to cut. Three rows come
back, numbered among eight:

```sdbql
FOR b IN books
  SORT b.price DESC
  LIMIT 3
  RETURN {
    title: b.title,
    n: ROW_NUMBER() OVER (ORDER BY b.price DESC),
    of: COUNT(1) OVER ()
  }
```

```result
[
  {"n": 1, "of": 8, "title": "SPQR"},
  {"n": 2, "of": 8, "title": "Sapiens"},
  {"n": 3, "of": 8, "title": "Dune"}
]
```

**In a LET among the loops:** on the rows present at that line. A `FILTER`
written above it reduces what the window sees; a `FILTER` below it does not
renumber.

**In a SORT:** like a LET written after the loops, on every row of the
body, before `SORT` and `LIMIT`.

**In a LET after SORT and LIMIT:** on the sorted rows, before the limit
cuts.

**With a QUALIFY:** the windows of the `QUALIFY` and of the `RETURN` are
all computed first, on the rows the loops produced. Then the condition
drops rows, then `SORT`, `LIMIT` and `RETURN` run. The numbers in the
`RETURN` are therefore those from before the filter: the same call returns
6, 7 and 8, not 1, 2 and 3.

```sdbql
FOR b IN books
  QUALIFY ROW_NUMBER() OVER (ORDER BY b.price DESC) > 5
  SORT b.price DESC
  RETURN { title: b.title, n: ROW_NUMBER() OVER (ORDER BY b.price DESC) }
```

```result
[
  {"n": 6, "title": "The Hobbit"},
  {"n": 7, "title": "Foundation"},
  {"n": 8, "title": "A Wizard of Earthsea"}
]
```

A window with its own `ORDER BY` gives the same numbers whether or not the
query has a `QUALIFY`. One without, `ROW_NUMBER() OVER ()`, numbers the rows
in the order they arrive: the sorted order in a plain query, the order of
the loops when a `QUALIFY` is present. Give every window that numbers rows
an `ORDER BY`.

## What it costs {#cost}

A window needs every row of its partition, so the query reads and holds all
the rows that reach it. A `LIMIT 3` on a query with a window in its `RETURN`
does not stop the scan after three documents, and the rows count against the
query's row ceiling.

Each partition is sorted once and read once, whatever the width of the
frame: sums slide along the rows, and `MIN` and `MAX` keep a queue. The same
call written twice in a query is computed once.

When the question is "one row per group" and the row is known by an
aggregate, a [[collect]] with [[ARG_MAX]] or an ordered `ARRAY_AGG(… LIMIT
n)` answers it without holding the rows.

## LATEST BY {#latest}

`LATEST BY` keeps the first row in each partition in the specified order.
Use DESC for the latest date and add a unique second key to break ties.
It has the same semantics as `QUALIFY ROW_NUMBER() OVER (...) == 1`.
An outer SORT controls the order of the winners.

```sdbql
FOR o IN orders
  LATEST BY o.customer ORDER BY o.placed_at DESC, o._key ASC
  SORT o.customer
  RETURN o._key
```

```result
["o9", "o10", "o5", "o6", "o8"]
```

A plain collection scan with simple partition and order keys can retain
one candidate per group as documents arrive. An indexed first FILTER can
still supply candidates. Index reads may materialize their candidates.
Queries with additional windows or joins use the ordinary pipeline.

## Skipping nulls {#ignore-nulls}

Put `IGNORE NULLS` before OVER for FIRST_VALUE, LAST_VALUE, NTH_VALUE,
LAG or LEAD. Value functions search within the current frame. Offsets
count non-null values in the requested direction. Offset zero reads the
current value even when it is null.

```sdbql
FOR v IN [null,2,null,4]
  RETURN LAST_VALUE(v) IGNORE NULLS OVER (ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW)
```

```result
[null, 2, 2, 4]
```

For a single string or boolean equality filter followed by LATEST BY,
a persistent or hash index on the equality field, partition fields and
one order field can select the winning document keys before reading the
documents. For example, use `["tenant", "device", "at"]` for
`FILTER d.tenant == @tenant LATEST BY d.device ORDER BY d.at DESC`.
The engine walks the tenant's index entries and retrieves only the
winners. An active row policy, a further filter or a computed order key
requires evaluating candidate documents.
