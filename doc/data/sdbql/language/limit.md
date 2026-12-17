title: LIMIT
summary: Keeps a given number of rows, after skipping some when asked to, and drops the rest.
group: Reading
order: 23
syntax: LIMIT [offset,] count | LIMIT count OFFSET offset | OFFSET offset

`LIMIT count` keeps the first `count` rows and drops the others. It comes
after [[sort]], so "first" means first in the sorted order.

```sdbql
FOR c IN customers
  SORT c.name
  LIMIT 3
  RETURN c.name
```

```result
["Ada Morel", "Ben Okafor", "Chloé Lefèvre"]
```

A `count` larger than the number of rows returns them all. `LIMIT 0` returns
none.

## Skipping rows

With two numbers, the first is the number of rows to skip and the second the
number to keep. Skip two, keep three:

```sdbql
FOR c IN customers
  SORT c.name
  LIMIT 2, 3
  RETURN c.name
```

```result
["Chloé Lefèvre", "Dmitri Petrov", "Emma Schmidt"]
```

The offset is written first. In SQL's `LIMIT 3 OFFSET 2` it is written last:
mind the order when porting a query.

## OFFSET

The SQL spelling works too, in either order: `LIMIT 3 OFFSET 2` and
`OFFSET 2 LIMIT 3` are the query above. `OFFSET` alone skips rows and keeps
all the others:

```sdbql
FOR c IN customers
  SORT c.name
  OFFSET 4
  RETURN c.name
```

```result
["Emma Schmidt", "Farid Haddad"]
```

A query has one `OFFSET`. Two of them fail with `Duplicate OFFSET clause`.
Do not mix the two spellings: in `LIMIT 1, 2 OFFSET 3` the `OFFSET` replaces
the `1` without a word.

## Values from outside the query

The count and the offset are expressions. They take
[[bind-variables|bind variables]], arithmetic, and the variables set by a
`LET` written before the first `FOR`. A page number turned into an offset:

```sdbql
FOR c IN customers
  SORT c.name
  LIMIT (@page - 1) * @size, @size
  RETURN c.name
```

```bind
{"page": 2, "size": 2}
```

```result
["Chloé Lefèvre", "Dmitri Petrov"]
```

They are computed once, before the rows exist. A `LIMIT` cannot read the loop
variable: `LIMIT c.age` fails.

## The count and the offset are whole numbers

The count and the offset must be whole numbers, zero or more. A decimal with
nothing after the point counts as the whole number, which matters because
`/`, `CEIL` and `FLOOR` return decimals: the offset of the last page of 45
rows by 20, computed in the query, is `40.0`.

```sdbql
LET skip = (CEIL(45 / 20) - 1) * 20
FOR i IN 1..100
  LIMIT skip, 3
  RETURN i
```

```result
[41, 42, 43]
```

Anything else fails the query: a fraction, a negative number, the text
`"2"`, `null`, a bind variable that was not given.

```sdbql
FOR c IN customers
  SORT c.name
  LIMIT 2.5, 2
  RETURN c.name
```

```error
Query execution error: LIMIT offset must be a whole number of at least 0, not 2.5
```

A number read from a URL is often still a text: convert it with
[[TO_NUMBER]] before sending it.

## Without SORT

`LIMIT` without a `SORT` keeps the first rows the query read. For a
collection read in full that is the order of `_key`, but nothing guarantees
it ([[for]] says what can change it). Use it to look at a few documents, or
when any `count` rows will do.

```sdbql
FOR b IN books
  LIMIT 2
  RETURN b.title
```

```result
["Cosmos", "Dune"]
```

## Paging

A page is a `SORT`, an offset and a count. The sort must put every row in one
place only: end its keys with a unique one such as `_key`, or two rows with
the same key can trade places between two requests and one of them shows up
on both pages.

An offset costs what it skips: the server reads the skipped rows, and sorts
them when there is a `SORT`, before it drops them. The further the page, the
slower. For a list that is read far down, ask for the rows after the last one
seen instead of counting them. With an index on the sort key, every page
then costs the same.

```sdbql
FOR c IN customers
  FILTER c.name > @after
  SORT c.name
  LIMIT 2
  RETURN c.name
```

```bind
{"after": "Ben Okafor"}
```

```result
["Chloé Lefèvre", "Dmitri Petrov"]
```

## LIMIT counts rows before DISTINCT

`RETURN DISTINCT` removes duplicates after the `LIMIT` has cut the list. The
limit keeps four customers here, and they live in three countries:

```sdbql
FOR c IN customers
  SORT c.country
  LIMIT 4
  RETURN DISTINCT c.country
```

```result
["DE", "ES", "FR"]
```

To limit the distinct values, make them rows first, with [[collect]] or in a
subquery, and limit those. After a `COLLECT`, `LIMIT` counts groups:

```sdbql
FOR o IN orders
  COLLECT status = o.status WITH COUNT INTO n
  SORT n DESC
  LIMIT 2
  RETURN { status, orders: n }
```

```result
[
  {"orders": 6, "status": "paid"},
  {"orders": 2, "status": "shipped"}
]
```

## Each query has its own LIMIT

A `LIMIT` belongs to the query it is written in. Inside a
[[subqueries|subquery]] it limits the subquery, once per outer row: the
largest order of each customer.

```sdbql
FOR c IN customers
  LET largest = FIRST(
    FOR o IN orders
      FILTER o.customer == c._key
      SORT o.total DESC
      LIMIT 1
      RETURN o.total
  )
  SORT c.name
  LIMIT 3
  RETURN { name: c.name, largest }
```

```result
[
  {"largest": 32.3, "name": "Ada Morel"},
  {"largest": 21.4, "name": "Ben Okafor"},
  {"largest": 47.6, "name": "Chloé Lefèvre"}
]
```

## LET after LIMIT runs only for the rows that are left

A [[let]] written before `SORT` is computed for every row the query reads,
and most of that work is thrown away by the limit. Written after `LIMIT`, it
is computed for the rows that remain. [[SORTED]] fails on Farid's `tags`, which
is `null`. Before the limit, the `LET` meets his row and the query fails:

```sdbql
FOR c IN customers
  LET tags = SORTED(c.tags)
  SORT c.name
  LIMIT 2
  RETURN { name: c.name, tags }
```

```error
Query execution error: SORTED: argument must be an array
```

After the limit, only Ada's and Ben's rows reach it:

```sdbql
FOR c IN customers
  SORT c.name
  LIMIT 2
  LET tags = SORTED(c.tags)
  RETURN { name: c.name, tags }
```

```result
[
  {"name": "Ada Morel", "tags": ["newsletter", "vip"]},
  {"name": "Ben Okafor", "tags": ["newsletter"]}
]
```

Move a costly `LET`, a subquery most of all, below the `LIMIT` whenever the
`SORT` does not need it.

## Where LIMIT can be written

- Once per query, after the [[for]], [[filter]], [[let]] and [[collect]]
  lines and after [[sort]].
- Only `LET`, [[return]] or a [[writes|write]] can follow it. A write after
  `LIMIT` acts on the rows that are left.
- A `FILTER` or a `SORT` after `LIMIT` is a parse error. To filter or sort
  the rows a limit kept, limit in a subquery and loop over its result.

```sdbql
FOR c IN customers
  LIMIT 3
  FILTER c.age > 30
  RETURN c.name
```

```error
Unexpected token: Filter. Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE
```

## When LIMIT saves work

`LIMIT` always shortens the answer. It shortens the work in these cases:

- **One `FOR` over a collection, no `SORT`.** Without a `FILTER`, the scan
  stops after `offset + count` documents, and [[explain]] reports the read
  as `limited_scan`. With a `FILTER` (and nothing else between `FOR` and
  `LIMIT`), it stops at the `offset + count`-th document the `FILTER`
  keeps, through an index or not.
- **`SORT` on `_key` or on an indexed field.** The documents are read in the
  order of the index and reading stops after `offset + count`.
- **Any other `SORT`.** Every row is still read, but only the first
  `offset + count` are kept and put in order.

A `FILTER` that no index serves still reads every document up to the last
row kept: when the matching rows are rare, or at the end of the collection,
that can be most of it. An index on the filtered field avoids that.

`EXPLAIN ANALYZE` runs the query and counts. Two rows are returned, six
documents were read: the four that were skipped, and the two that were kept.

```sdbql
EXPLAIN ANALYZE
FOR c IN customers
  LIMIT 4, 2
  RETURN c.name
```

```volatile
[
  {
    "collections": [
      {
        "access_type": "limited_scan",
        "documents_count": 0,
        "index_type": null,
        "index_used": null,
        "name": "customers",
        "variable": "c"
      }
    ],
    "documents_returned": 2,
    "documents_scanned": 6,
    "filters": [],
    "let_bindings": [],
    "limit": {"count": 2, "offset": 4},
    "sort": null,
    "timing": {
      "collection_scan_us": 35,
      "filter_us": 0,
      "let_clauses_us": 0,
      "limit_us": 2,
      "return_projection_us": 0,
      "sort_us": 0,
      "total_us": 56
    },
    "warnings": []
  }
]
```

## Composite cursors {#composite-cursors}

Pass the final sort values of a page as an array to resume an ascending
scan. Include a unique tie breaker and compare fields in the sort order.
For a descending scan reverse both the comparison and the sort direction.
An index on the leading field can narrow the range with the additional
lower bound shown here. Use EXPLAIN to check the chosen plan.

```sdbql
LET after = [2, "b"]
FOR d IN [{v:2,k:"a"},{v:2,k:"c"},{v:3,k:"d"}]
  FILTER d.v >= after[0] AND [d.v,d.k] > after
  SORT d.v, d.k
  LIMIT 2
  RETURN d
```

```result
[
  {"k": "c", "v": 2},
  {"k": "d", "v": 3}
]
```

Use [[FULL_COUNT]] on the first page for the total. After adding a cursor
filter it counts only the remaining rows. Changes between requests can move
rows across the boundary.

For an ordered index read with LIMIT, the second sort expression can
be the document key ascending. With an index on `["tenant", "at"]`,
use `FILTER d.tenant == @t AND d.at >= @lastTime AND [d.at,d._key] > [@lastTime,@lastKey] SORT d.at, d._key LIMIT 50`.
The leading lower bound starts the walk at the last timestamp and the pair
comparison removes previously seen rows at that timestamp.

## Reading only the page {#index-pages}

For a single collection with an ascending SORT on a complete single-field
persistent or hash index, a simple LIMIT with an offset can skip index
entries before loading the page. An unpartitioned [FULL_COUNT()](/docs/sdbql/functions/full_count)
in RETURN uses the same walk and reads to the end of the index to count
the rows. Only the page needs document lookups. A deep offset still
visits the preceding entries. A cursor can skip that work.

Filters, row policies, grouped windows and sparse indexes missing rows
require other plans. Use EXPLAIN to check which index supplies the order.

## Pages with a total {#paginate}

Use `PAGINATE page, size` in place of LIMIT or OFFSET. Both values are
positive whole numbers supplied as literals or bind variables. Page 1
starts at the first row. Include a unique tie breaker in SORT to keep
the order stable between requests.

```sdbql
FOR n IN [5, 1, 3, 4, 2]
  SORT n
  PAGINATE 2, 2
  RETURN n
```

```result
[
  {"has_more": true, "items": [3, 4], "page": 2, "pages": 3, "total": 5}
]
```

One result row contains the projected items and the total row count
before pagination. After COLLECT this counts groups. An out-of-range
page keeps the requested number and returns empty items. Empty input
has zero pages. Use a read query with a non-distinct RETURN.

Computing the total requires counting all matches. On a complete
ascending single-field index, an eligible query can count index entries
and fetch only the documents on the page. Since 3.9.1 a two-field index
can do the same when one equality fixes the first field to a non-null
scalar literal or bind value and the query sorts by the second field in
ascending order. Numbers of magnitude 2^53 or more use the general plan.
Other plans can require a full scan. Separate requests can observe
different writes.

## Counting facets before pagination

Add FACETS after the page size to count values across all matching rows.
A trailing FILTER selects the page population after those counts. Put
access checks and any filters shared by the counts and items in the
main query, before PAGINATE. A trailing filter cannot hide facet counts.

```sdbql
FOR v IN ["open", "closed", "open"]
  PAGINATE 1, 1 FACETS {states: v} FILTER v == "open"
  RETURN v
```

```result
[{"facets":{"states":{"closed":1,"open":2}},"has_more":true,"items":["open"],"page":1,"pages":2,"total":2}]
```

Each named expression follows [[FACET]] rules. Arrays count each distinct
value once per row. Nulls are skipped. Use field reads, variables, literals,
arrays, unary or binary expressions. Bind more complex expressions with LET
before PAGINATE. The engine visits the matches even for an empty page and
cannot use the shortcut that fetches only the requested index entries.
Distinct buckets across all facets count towards the intermediate row limit.
