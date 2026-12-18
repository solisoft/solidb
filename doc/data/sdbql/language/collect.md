title: COLLECT
summary: Groups the rows of a loop and computes counts, sums and other aggregates for each group.
group: Grouping
order: 40
syntax: COLLECT [key = expr, …] [ROLLUP | CUBE] [AGGREGATE name = FUNC(expr), …] [WITH COUNT INTO name] [INTO name [= expr] [KEEP var, …]] [OPTIONS { method: "hash" }]

`COLLECT` replaces the rows of a loop by one row per group. The rows that
give the same value to the key form a group, and `AGGREGATE` computes one
value per group from them. The orders of each store, counted and summed:

```sdbql
FOR o IN orders
  COLLECT store = o.store
  AGGREGATE orders = COUNT(), revenue = SUM(o.total)
  RETURN { store, orders, revenue }
```

```result
[
  {"orders": 4, "revenue": 56.9, "store": "berlin"},
  {"orders": 2, "revenue": 46.3, "store": "lyon"},
  {"orders": 1, "revenue": 8.9, "store": "madrid"},
  {"orders": 3, "revenue": 64.2, "store": "paris"}
]
```

## Grouping keys {#keys}

A key is a name and an expression: `store = o.store`. After the `COLLECT`,
the name holds the value shared by the rows of the group. With a key and
nothing else, `COLLECT` returns each distinct value once, in ascending
order:

```sdbql
FOR c IN customers
  COLLECT country = c.country
  RETURN country
```

```result
["DE", "ES", "FR"]
```

The expression can be anything computed from the row, and there can be
several keys, separated by commas. A group is then one combination of
values. Orders per month and per status:

```sdbql
FOR o IN orders
  COLLECT month = SUBSTRING(o.placed_at, 0, 7), status = o.status
  WITH COUNT INTO n
  RETURN { month, status, n }
```

```result
[
  {"month": "2024-11", "n": 1, "status": "cancelled"},
  {"month": "2024-11", "n": 3, "status": "paid"},
  {"month": "2024-11", "n": 1, "status": "shipped"},
  {"month": "2024-12", "n": 3, "status": "paid"},
  {"month": "2024-12", "n": 1, "status": "pending"},
  {"month": "2024-12", "n": 1, "status": "shipped"}
]
```

A field that a document does not have reads as `null`, and all the rows
whose key is `null` or missing form one group. Farid's `email` is `null`,
and no customer has a `fax`:

```sdbql
FOR c IN customers
  COLLECT has_email = c.email != null, fax = c.fax
  WITH COUNT INTO n
  RETURN { has_email, fax, n }
```

```result
[
  {"fax": null, "has_email": false, "n": 1},
  {"fax": null, "has_email": true, "n": 5}
]
```

Keys are compared by value: `1` and `1.0` are the same group, `1` and `"1"`
are not.

## AGGREGATE {#aggregate}

`AGGREGATE` takes one or more `name = FUNCTION(expression)`, separated by
commas. The expression is evaluated on each row of the group, and the
function folds the values into one.

```sdbql
FOR b IN books
  COLLECT genre = b.genre
  AGGREGATE titles = COUNT(), dearest = MAX(b.price), in_stock = COUNT_IF(b.stock > 0)
  RETURN { genre, titles, dearest, in_stock }
```

```result
[
  {"dearest": 10.5, "genre": "fantasy", "in_stock": 2, "titles": 2},
  {"dearest": 16.5, "genre": "history", "in_stock": 2, "titles": 2},
  {"dearest": 11.9, "genre": "science", "in_stock": 1, "titles": 2},
  {"dearest": 12.9, "genre": "science fiction", "in_stock": 1, "titles": 2}
]
```

### The aggregate functions {#aggregate-functions}

Each has its own page, which says what it does with `null`, with values of
the wrong type, and with an empty group.

| To compute | Functions |
|---|---|
| A count | [[COUNT]], [[COUNT_IF]], [[COUNT_DISTINCT]], [[COUNT_DISTINCT_IF]], [[APPROX_COUNT_DISTINCT]], [[APPROX_COUNT_DISTINCT_IF]] |
| A total, a mean | [[SUM]], [[SUM_IF]], [[SUM_BY_KEY]], [[AVG]], [[AVG_IF]] |
| An extreme | [[MIN]], [[MAX]], [[MIN_IF]], [[MAX_IF]] |
| The value of the row that holds an extreme | [[ARG_MIN]], [[ARG_MAX]] |
| One value of the group | [[FIRST]], [[LAST]], [[ANY_VALUE]] |
| The values, as an array | [[ARRAY_AGG]], [[UNIQUE]], [[SORTED_UNIQUE]], [[TOP_K_BY]], [[HISTOGRAM]] |
| The values, as text or as an object | [[STRING_AGG]], [[OBJECT_AGG]] |
| A median, a percentile | [[MEDIAN]], [[PERCENTILE]], [[PERCENTILES]], [[APPROX_PERCENTILE]], [[APPROX_PERCENTILES]], [[PERCENTILE_IF]], [[PERCENTILES_IF]], [[APPROX_PERCENTILES_IF]] |
| A spread | [[VARIANCE]], [[VARIANCE_SAMPLE]], [[STDDEV]], [[STDDEV_SAMPLE]] |
| A truth | [[BOOL_AND]], [[BOOL_OR]] |
| A bitwise fold | [[BIT_AND]], [[BIT_OR]], [[BIT_XOR]] |
| Exact decimals written as text | [[DEC_SUM]], [[DEC_SUM_IF]], [[DEC_MIN]], [[DEC_MAX]], [[DEC_AVG]] |

Other spellings are accepted: `AVERAGE`, `MINIMUM`, `MAXIMUM`,
`COUNT_UNIQUE`, `COLLECT_LIST` and `PUSH` (for `ARRAY_AGG`), `GROUP_CONCAT`
(for `STRING_AGG`), `QUANTILE` (for `PERCENTILE`), `MIN_BY` and `MAX_BY`
(for `ARG_MIN` and `ARG_MAX`), `EVERY` (for `BOOL_AND`), `AVERAGE_IF`,
`VARIANCE_POPULATION` and `VAR_POP`, `VAR_SAMP`, `STDDEV_POPULATION` and
`STDDEV_POP`, `STDDEV_SAMP`. `LENGTH(expr)` counts the rows of the group,
as `COUNT()` does. Any other name fails with `Unknown aggregate function`.

Three shapes of call:

- `COUNT()` takes nothing and counts rows. `COUNT(expr)` counts the rows
  where `expr` is not `null`. `COUNT(*)` and `COUNT(DISTINCT x)` are parse
  errors: write `COUNT()` and `COUNT_DISTINCT(x)`.
- Some functions read two values on every row: `ARG_MAX(value, by)`,
  `SUM_IF(expr, condition)` and the other `_IF` functions,
  `SUM_BY_KEY(key, amount)`, `OBJECT_AGG(key, value)`.
- Some take settings after the expression: `PERCENTILE(expr, 95)`,
  `STRING_AGG(expr, ", ")`, `DEC_AVG(expr, 2)`. A setting is a constant or a
  [[bind-variables|bind variable]], the same for every row.

### One function per name

What follows `name =` is one aggregate call, not an expression. A function
wrapped around the aggregate is read as the aggregate itself:

```sdbql
FOR o IN orders
  COLLECT store = o.store
  AGGREGATE revenue = ROUND(SUM(o.total), 1)
  RETURN { store, revenue }
```

```error
The aggregate ROUND takes one argument
```

Compute with the aggregates afterwards, in a [[let]] or in the [[return]]:

```sdbql
FOR b IN books
  COLLECT genre = b.genre
  AGGREGATE pages = SUM(b.pages), titles = COUNT()
  RETURN { genre, pages_per_title: ROUND(pages / titles) }
```

```result
[
  {"genre": "fantasy", "pages_per_title": 258.0},
  {"genre": "history", "pages_per_title": 553.0},
  {"genre": "science", "pages_per_title": 363.0},
  {"genre": "science fiction", "pages_per_title": 434.0}
]
```

## WITH COUNT INTO {#with-count}

`WITH COUNT INTO n` binds the number of rows of each group to `n`. It is
`AGGREGATE n = COUNT()` in fewer words, and it can be written next to an
`AGGREGATE`.

```sdbql
FOR o IN orders
  COLLECT status = o.status WITH COUNT INTO n
  RETURN { status, n }
```

```result
[
  {"n": 1, "status": "cancelled"},
  {"n": 6, "status": "paid"},
  {"n": 1, "status": "pending"},
  {"n": 2, "status": "shipped"}
]
```

## INTO: keeping the rows of a group {#into}

`INTO name` keeps the members of each group in an array. Each member is an
object with one field per variable that was in scope at the `COLLECT`: the
loop variable, and any `LET` before it. `g[*].c.age` reads the age of every
member's `c`:

```sdbql
FOR c IN customers
  LET initial = LEFT(c.name, 1)
  COLLECT tier = c.tier INTO g
  RETURN { tier, fields: ATTRIBUTES(g[0]), ages: g[*].c.age }
```

```result
[
  {"ages": [52, 38], "fields": ["c", "initial"], "tier": "bronze"},
  {"ages": [34, 29], "fields": ["c", "initial"], "tier": "gold"},
  {"ages": [41, 23], "fields": ["c", "initial"], "tier": "silver"}
]
```

### INTO name = expression {#collect-into-expression}

Most of the time one value per member is wanted, not every variable.
`INTO name = expression` evaluates the expression on each row and keeps
only that:

```sdbql
FOR b IN books
  COLLECT genre = b.genre INTO titles = b.title
  RETURN { genre, titles }
```

```result
[
  {"genre": "fantasy", "titles": ["A Wizard of Earthsea", "The Hobbit"]},
  {"genre": "history", "titles": ["Sapiens", "SPQR"]},
  {"genre": "science", "titles": ["Cosmos", "The Selfish Gene"]},
  {"genre": "science fiction", "titles": ["Dune", "Foundation"]}
]
```

### KEEP {#keep}

`KEEP` restricts what `INTO name` stores to the variables listed. The
members are smaller, and the whole documents do not travel with the group.

```sdbql
FOR c IN customers
  LET initial = LEFT(c.name, 1)
  COLLECT tier = c.tier INTO g KEEP initial
  RETURN { tier, g }
```

```result
[
  {"g": [{"initial": "D"}, {"initial": "F"}], "tier": "bronze"},
  {"g": [{"initial": "A"}, {"initial": "C"}], "tier": "gold"},
  {"g": [{"initial": "B"}, {"initial": "E"}], "tier": "silver"}
]
```

Every name after `KEEP` must be a variable in scope at the `COLLECT`. An
unknown one is an error, not an empty member (`KEEP variable 'nope' is not
in scope at COLLECT`). `KEEP` and `INTO name = expression` exclude each
other: `COLLECT ... INTO var = expr cannot be combined with KEEP`.

`INTO` holds every row of every group in memory. To keep a few values per
group, the [ordered aggregates](#ordered-aggregates) below do it without
the rows.

## One row for everything {#no-key}

A `COLLECT` with no key makes a single group of all the rows:

```sdbql
FOR o IN orders
  COLLECT AGGREGATE orders = COUNT(), customers = COUNT_DISTINCT(o.customer), largest = MAX(o.total)
  RETURN { orders, customers, largest }
```

```result
[
  {"customers": 5, "largest": 47.6, "orders": 10}
]
```

It returns exactly one row, even when the loop produced none. The
aggregates then have their empty value: `0` for `COUNT` and `SUM`, `null`
for `MAX`.

```sdbql
FOR o IN orders
  FILTER o.total > 1000
  COLLECT AGGREGATE orders = COUNT(), revenue = SUM(o.total), largest = MAX(o.total)
  RETURN { orders, revenue, largest }
```

```result
[
  {"largest": null, "orders": 0, "revenue": 0}
]
```

With a key it is the opposite: no row in, no group out, and the result is
empty.

## Only the groups remain {#scope}

After a `COLLECT`, the variables that existed before it are gone. What can
be read is what the clause declared: the keys, the aggregates, the count
and the `INTO` array. Asking for a field of the loop variable fails:

```sdbql
FOR b IN books
  COLLECT genre = b.genre
  AGGREGATE dearest = MAX(b.price)
  RETURN { genre, dearest, title: b.title }
```

```error
Query execution error: Variable 'b' not found
```

The value has to come through the `COLLECT`. Here the title wanted is that
of the dearest book, which is what [[ARG_MAX]] returns. For a field that is
the same on every row of the group, use [[ANY_VALUE]], or add it to the
keys.

This holds for a `LET` written before the first `FOR` too, which AQL would
keep: in 3.4.0 it is gone after the `COLLECT` as well. Compute such a value
again after the `COLLECT`, or pass it as a [[bind-variables|bind variable]].

```sdbql
LET currency = "EUR"
FOR b IN books
  COLLECT genre = b.genre
  RETURN { genre, currency }
```

```error
Query execution error: Variable 'currency' not found
```

```sdbql
FOR b IN books
  COLLECT genre = b.genre
  AGGREGATE dearest = MAX(b.price), title = ARG_MAX(b.title, b.price)
  RETURN { genre, dearest, title }
```

```result
[
  {"dearest": 10.5, "genre": "fantasy", "title": "The Hobbit"},
  {"dearest": 16.5, "genre": "history", "title": "SPQR"},
  {"dearest": 11.9, "genre": "science", "title": "Cosmos"},
  {"dearest": 12.9, "genre": "science fiction", "title": "Dune"}
]
```

## Filtering groups {#having}

A [[filter]] before the `COLLECT` chooses the rows that are grouped. A
`FILTER` after it chooses the groups, on their keys and aggregates: it is
the `HAVING` of SQL.

```sdbql
FOR b IN books
  FILTER b.stock > 0
  COLLECT genre = b.genre
  AGGREGATE titles = COUNT(), pages = SUM(b.pages)
  FILTER pages > 400
  RETURN { genre, titles, pages }
```

```result
[
  {"genre": "fantasy", "pages": 515, "titles": 2},
  {"genre": "history", "pages": 1106, "titles": 2},
  {"genre": "science fiction", "pages": 612, "titles": 1}
]
```

## Sorting and limiting groups {#sorting}

Groups come out in ascending order of their keys, the first key first:
`null`, then booleans, numbers, text, arrays and objects. A [[sort]] after
the `COLLECT` orders them by anything the clause declared, and a [[limit]]
then counts groups, not rows. The two genres with the most books in stock:

```sdbql
FOR b IN books
  COLLECT genre = b.genre
  AGGREGATE stock = SUM(b.stock)
  SORT stock DESC
  LIMIT 2
  RETURN { genre, stock }
```

```result
[
  {"genre": "fantasy", "stock": 28},
  {"genre": "science fiction", "stock": 14}
]
```

`OPTIONS { method: "hash" }`, written last in the clause, says the order of
the groups does not matter: they may then come out in any order. `"sorted"`
is the default.

## Grouping the groups

A second `COLLECT` works on the rows the first one produced. The first
gives one row per customer, the second folds those rows into one:

```sdbql
FOR o IN orders
  COLLECT customer = o.customer
  AGGREGATE orders = COUNT()
  COLLECT AGGREGATE customers = COUNT(), most = MAX(orders)
  RETURN { customers, most }
```

```result
[
  {"customers": 5, "most": 3}
]
```

## Ordered aggregates {#ordered-aggregates}

`ARRAY_AGG`, its other spellings and `STRING_AGG` accept an `ORDER BY`
inside the call, and after it a `LIMIT`. The values are then taken in the
order of the keys, and only the first ones are kept: "the two largest
orders of each store" needs no `INTO` and no
[[window-functions|window function]].

```sdbql
FOR o IN orders
  COLLECT store = o.store
  AGGREGATE top2 = ARRAY_AGG(o.total ORDER BY o.total DESC LIMIT 2),
            who = STRING_AGG(o.customer, ", ", true ORDER BY o.customer)
  RETURN { store, top2, who }
```

```result
[
  {"store": "berlin", "top2": [25.8, 21.4], "who": "ben, emma"},
  {"store": "lyon", "top2": [32.3, 14.0], "who": "ada"},
  {"store": "madrid", "top2": [8.9], "who": "dmitri"},
  {"store": "paris", "top2": [47.6, 16.5], "who": "ada, chloe"}
]
```

- Each key is ascending unless followed by `DESC`, and several keys are
  separated by commas. Rows with equal keys keep the order they arrived in.
- `null` sorts first in ascending order, as in [[sort]]. Lyon's missing
  reading comes before its smallest one:

```sdbql
FOR f IN footfall
  COLLECT store = f.store
  AGGREGATE lowest = ARRAY_AGG(f.visitors ORDER BY f.visitors LIMIT 3)
  RETURN { store, lowest }
```

```result
[
  {"lowest": [null, 12, 18], "store": "lyon"},
  {"lowest": [35, 40, 49], "store": "paris"}
]
```

- `LIMIT` is a whole number from 1, written in the query. A bind variable
  is refused (`The LIMIT of the aggregate ARRAY_AGG is a whole number from
  1`), and so is a `LIMIT` without an `ORDER BY`.
- With a `LIMIT n`, a group never holds more than about `2n` values,
  however many rows it has. `INTO` holds them all.
- No other aggregate takes an order: `The aggregate SUM takes no ORDER BY
  (ARRAY_AGG, COLLECT_LIST and STRING_AGG do)`.

## The order rows arrive in {#row-order}

[[FIRST]], [[LAST]], [[ANY_VALUE]], and `ARRAY_AGG` or `STRING_AGG` without
an `ORDER BY` depend on the order in which rows reach the `COLLECT`. Over a
collection that is the order of the keys, in which `o10` comes before `o3`:

```sdbql
FOR o IN orders
  COLLECT customer = o.customer
  AGGREGATE first = FIRST(o._key), last = LAST(o._key)
  FILTER customer == "ben"
  RETURN { first, last }
```

```result
[
  {"first": "o10", "last": "o3"}
]
```

A `SORT` cannot be written before a `COLLECT`: it is a parse error. To
choose the order, group the rows of a sorted [[subqueries|subquery]]:

```sdbql
FOR o IN (FOR x IN orders SORT x.placed_at RETURN x)
  COLLECT customer = o.customer
  AGGREGATE first = FIRST(o._key), last = LAST(o._key)
  FILTER customer == "ben"
  RETURN { first, last }
```

```result
[
  {"first": "o3", "last": "o10"}
]
```

## ROLLUP and CUBE: subtotals {#rollup-cube}

`ROLLUP`, written right after the keys, adds subtotal rows to the groups:
one per value of the first key with the second rolled up, and a grand total
with all of them rolled up. A key that was rolled up is `null` on that row.

```sdbql
FOR c IN customers
  COLLECT country = c.country, tier = c.tier ROLLUP
  AGGREGATE n = COUNT()
  RETURN { country, tier, n }
```

```result
[
  {"country": "DE", "n": 2, "tier": "silver"},
  {"country": "ES", "n": 1, "tier": "bronze"},
  {"country": "FR", "n": 1, "tier": "bronze"},
  {"country": "FR", "n": 2, "tier": "gold"},
  {"country": "DE", "n": 2, "tier": null},
  {"country": "ES", "n": 1, "tier": null},
  {"country": "FR", "n": 3, "tier": null},
  {"country": null, "n": 6, "tier": null}
]
```

The detail groups come first, then the subtotals, and the grand total last.
Within each level the rows are in key order.

Over no row, `ROLLUP` and `CUBE` return the grand total alone, as SQL does:
every key rolled up, a count of `0` and each aggregate's empty value.

```sdbql
FOR c IN customers
  FILTER c.country == "XX"
  COLLECT country = c.country ROLLUP
  AGGREGATE n = COUNT(), oldest = MAX(c.age)
  RETURN { country, n, oldest }
```

```result
[
  {"country": null, "n": 0, "oldest": null}
]
```

With `n` keys, `ROLLUP` adds the `n` shorter prefixes: for `(a, b, c)`, the
rows of `(a, b)`, of `(a)` and the grand total. `CUBE` adds every
combination instead, so also the totals per `tier` across all countries,
which `ROLLUP` does not compute:

```sdbql
FOR c IN customers
  COLLECT country = c.country, tier = c.tier CUBE
  AGGREGATE n = COUNT()
  FILTER GROUPING(country) == 1 AND GROUPING(tier) == 0
  RETURN { tier, n }
```

```result
[
  {"n": 2, "tier": "bronze"},
  {"n": 2, "tier": "gold"},
  {"n": 2, "tier": "silver"}
]
```

### GROUPING() {#grouping}

A `null` key on a row can mean two things: a subtotal, or a group of
documents whose value really is `null`. `GROUPING(key)` tells them apart: it
is `1` when the key was rolled up on this row, `0` when the value is a real
one. Farid has no email, so grouping by `email` gives two rows with a
`null` key:

```sdbql
FOR c IN customers
  COLLECT email = c.email ROLLUP
  WITH COUNT INTO n
  FILTER email == null
  RETURN { email, n, subtotal: GROUPING(email) }
```

```result
[
  {"email": null, "n": 1, "subtotal": 0},
  {"email": null, "n": 6, "subtotal": 1}
]
```

`GROUPING` can be read by anything after the `COLLECT`: `FILTER`, `LET`,
`SORT`, `RETURN`. To list each subtotal under its own groups instead of at
the end, sort on it: `SORT GROUPING(country), country, GROUPING(tier),
tier`.

It takes the name of a key, not an expression, and exists only on the rows
of a `COLLECT`:

```sdbql
FOR c IN customers
  COLLECT country = c.country ROLLUP
  AGGREGATE n = COUNT()
  RETURN GROUPING(c.country)
```

```error
Query execution error: GROUPING() takes a group variable name, not an expression. Write GROUPING(country), naming a variable of the COLLECT.
```

A name the `COLLECT` did not declare fails with `GROUPING(city) is not a
group variable of this COLLECT`, and a call outside any `COLLECT` with
`GROUPING() is only valid on the rows of a COLLECT`. Without `ROLLUP` or
`CUBE`, `GROUPING` of a key is always `0`.

### What a subtotal holds {#subtotals}

A subtotal is computed from the detail groups it covers, not from the rows
again. For counts, sums, extremes and the other single-value aggregates the
result is what a `COLLECT` on the shorter key would give. For the ones that
keep values, the order is that of the groups:

- `ARRAY_AGG` and `INTO` on a subtotal are the arrays of its detail groups,
  one after the other, in the order those groups were first met. The grand
  total below lists France first because Ada, the first customer read, is
  French.
- `UNIQUE` adds the values not seen yet, in that same order.
  `SORTED_UNIQUE` sorts at the end.
- `WITH COUNT INTO` adds the counts.

```sdbql
FOR c IN customers
  COLLECT country = c.country ROLLUP
  INTO initials = LEFT(c.name, 1)
  RETURN { country, initials }
```

```result
[
  {"country": "DE", "initials": ["B", "E"]},
  {"country": "ES", "initials": ["D"]},
  {"country": "FR", "initials": ["A", "C", "F"]},
  {"country": null, "initials": ["A", "C", "F", "B", "E", "D"]}
]
```

With `INTO`, every row is stored once more for each level that covers it:
the grand total holds all of them again.

### Limits of ROLLUP and CUBE

- One of the two, once, right after the keys and before `AGGREGATE`,
  `WITH COUNT INTO`, `INTO` and `OPTIONS`. Both, or one twice, is a parse
  error: `ROLLUP and CUBE each appear once, after the group variables, and
  not together`.
- With no key there is one group already, and the keyword adds nothing.
- A loop that produces no row gives no row at all: there is no grand total
  of nothing.
- At most 31 keys (`ROLLUP and CUBE accept at most 31 group variables`).
  `CUBE` doubles the number of levels with each key.

## Approximate aggregates {#approximate}

An exact distinct count or percentile has to keep the values it has seen. On
many large groups that is memory, and three aggregates trade a little
precision for a fixed size per group:

- [[APPROX_COUNT_DISTINCT]] estimates the number of distinct values with a
  HyperLogLog sketch, at most 16 KB per group.
- [[APPROX_PERCENTILE]] and [[APPROX_PERCENTILES]] read one or several
  percentiles from a sketch, within 1 % of the exact value.

Their results merge exactly: the answer is the same on one thread or
several, in subtotals and across shards. For the most frequent values of a
group, collect them with `INTO name = expression` and call
[[APPROX_TOP_K]] on the array.

## The same names on an array {#on-arrays}

`SUM`, `AVG`, `MIN`, `MAX`, `COUNT`, `MEDIAN` and most of the names above
are also functions that take an array: `SUM([1, 2, 3])`, or `SUM(g)` on an
`INTO` array. That is how a [[subqueries|subquery]] is reduced to a number
without a `COLLECT`: `SUM(FOR o IN orders FILTER … RETURN o.total)`.
Inside `AGGREGATE` the argument is a value of the row; anywhere else it is
an array.

## Where COLLECT can be written {#where}

- After the loops and their [[filter]], [[let]] and [[joins|JOIN]] clauses.
  It needs no `FOR`: on its own it groups the single row a query starts
  with.
- Before [[sort]] and [[limit]]. `SORT … COLLECT` and `LIMIT … COLLECT` do
  not parse; group the rows of a subquery that sorts or limits.
- Followed by `FILTER`, `LET`, another `COLLECT`, `QUALIFY`, `SORT`,
  `LIMIT` and `RETURN`, all of which see the groups.
- Inside the clause, `ROLLUP` or `CUBE` comes first and `OPTIONS` last.
  `AGGREGATE`, `WITH COUNT INTO` and `INTO` may be written in any order,
  each once.

## Memory and speed {#performance}

A `COLLECT` holds one entry per group, plus what the aggregates keep: one
number for a `SUM`, one sum per contributing key for [[SUM_BY_KEY]], every
value for `ARRAY_AGG` or `MEDIAN`, each distinct value for `UNIQUE` or
`COUNT_DISTINCT`, and every row for `INTO`.

When the `COLLECT` follows a loop over a collection with only `FILTER` and
`LET` between them, the documents are grouped as they are read and never
held as rows. The size of the collection then costs no memory and does not
count against the query's row ceiling (`SOLIDB_MAX_INTERMEDIATE_ROWS`, five
million rows by default); only what the groups keep does. [[explain]] says
so in `warnings`: `COLLECT folded into the scan of 'orders': documents are
grouped as they are read, never held as rows`.

When, in addition, the keys and the aggregate arguments are plain fields
(`o.store`, `o.address.city`) and each `FILTER` compares a field with a
constant or a bind variable, those fields are read straight from the stored
bytes without decoding the document. The warning then ends with `(reading
only store, total from the stored bytes)`. A function call, a `LET`, an
`INTO` or a system field such as `_key` decodes what it needs, with the
same result.

On a large collection the engine can read key ranges in parallel and
merge the partial groups. `SOLIDB_SCAN_THREADS` caps the number of threads.
For eligible grouped scans, `EXPLAIN` gives an upper bound. At execution
time a sample of the stored fields can reduce the number of ranges when
many rows start new groups. Aggregates such as `ARRAY_AGG` keep the scan
on one thread. A global `SUM_BY_KEY` can merge ranges in scan order.

When a final `COLLECT` groups by one key and computes sums or counts,
`SORT total DESC, key ASC LIMIT 10` can select the winning groups before
building rows. All groups still contribute to the memory limit. A computed
tie breaker or a subtotal can require the full result.

Put the conditions on rows before the `COLLECT`. There they shrink what is
grouped and can be served by an index; a `FILTER` after it only hides
groups that were computed anyway.

## Grouping sets

Choose specific subtotals with `GROUPING SETS` after the group variables. Each tuple lists the variables to keep. Include the full tuple for detail rows and `()` for a grand total, even on empty input. `GROUPING(a)` returns 1 for an omitted variable and 0 for a retained one, including a real null. Use up to 31 variables. Repeating a variable in a tuple or repeating a set is an error.

```sdbql
FOR d IN [1,2]
  COLLECT a=d,b=1 GROUPING SETS ((b),())
  AGGREGATE n=SUM(d)
  SORT GROUPING(b)
  RETURN [a,b,n]
```

```result
[[null,1,3],[null,null,3]]
```

For a sparse matrix, use [[PIVOT]] on an array. The statement form accepts simple field names and returns one array. Project only the fields needed if the input is a subquery.

```sdbql
PIVOT [{city:"Lyon",sku:"A",qty:2}] BY city,sku SUM qty
```

```result
[{"key":"Lyon","values":{"A":2}}]
```
