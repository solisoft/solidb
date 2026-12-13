title: What makes a query fast
summary: A query costs the documents it reads. Which filters an index serves, when LIMIT stops reading, and the few functions that cost more than a read.
group: Performance
order: 70

Most of the time a query takes is spent reading documents. A function call
costs nanoseconds or microseconds; decoding a stored document costs more, and a
collection read in full costs that once per document. To make a query faster,
make it read fewer documents. The rest of this page says how.

The figures below were measured on a collection of 100,000 small documents
(`{n, owner, name, tag}`), with a persistent index on `n` and one on `owner`,
on a development build after 3.4.0 running on a workstation. Each is the
median of five runs with the query cache off. Your figures will differ; the
ratios between them are what to keep.

| Query | Documents read | Time |
|---|---|---|
| `FILTER d.n == 500`, `n` indexed | 1 | 0.1 ms |
| `FILTER d.n + 0 == 500`, the same field inside an expression | 100,000 | 58 ms |
| `FILTER d.tag == "seven"`, no index | 100,000 | 17 ms |
| `FILTER LOWER(d.owner) == "o7"`, no index can serve it | 100,000 | 61 ms |
| `LIMIT 10`, nothing else | 10 | 0.1 ms |
| `SORT d.n LIMIT 10`, `n` indexed | 10 | 0.1 ms |
| `SORT d.name LIMIT 10`, no index | 100,000 | 85 ms |
| `SORT d.n LIMIT 50000, 10`, an offset | 50,010 | 97 ms |
| `FILTER d.n > 50000 SORT d.n LIMIT 10`, the page after a value | 10 | 0.1 ms |
| `RETURN COLLECTION_COUNT("items")` | 0 | 0.02 ms |
| `COLLECT WITH COUNT INTO n` | 100,000 | 3.4 ms |
| `RETURN COUNT(FOR d IN items RETURN 1)` | 100,000 | 22 ms |

## A FILTER an index can serve {#indexes}

A `FILTER` reads an index, and only the documents it matches, when it compares
an indexed field, as it is stored, with a value:

- `==`, `<`, `<=`, `>`, `>=`, and two of them on one field for a range:
  `d.n >= 500 AND d.n < 510`.
- `IN` a list, and `OR` between conditions that each have an index:
  `d.n == 5 OR d.owner == "o7"` reads both indexes and joins what they find.
- A prefix: [[STARTS_WITH]]`(d.owner, "o99")` and `d.owner LIKE "o99%"`.
- The value may be a literal, a [[bind-variables|bind variable]] or a
  variable set before the loop.

`_key` has an index in every collection. [Indexes](/docs/indexes) says how to
create the others.

The index is not used when the field is inside an expression. Each of these
reads every document, even with an index on the field:

```sdbql
FILTER d.n + 0 == 500
FILTER TO_STRING(d.n) == "500"
FILTER LOWER(d.owner) == "o7"
FILTER LIKE(d.owner, "o99%")
FILTER d.name =~ "^Item 9"
FILTER d.n != 5
```

Store the value in the form you search by, and index that: a `name_lower`
field written with the document, rather than `LOWER(d.name)` at every read.
In an `AND`, one condition an index serves is enough: `d.n == 5 AND
LOWER(d.name) == "item 5"` reads the index for `n`, then checks the rest on the
one document it found.

## Without an index, compare the field as it is {#no-index}

A `FILTER` that no index serves reads the whole collection. How it is written
still counts. A field compared with a value, `d.tag == "seven"`, is checked on
the stored bytes, and only the documents it keeps are decoded: 17 ms above. A
field passed to a function first, `LOWER(d.owner) == "o7"`, needs every
document decoded: 61 ms, for the same 100,000 documents.

## When LIMIT stops reading {#limit}

`LIMIT` always shortens the answer. It shortens the reading only when the
server can tell where the rows it keeps are:

- With no `FILTER` and no `SORT`, reading stops after `offset + count`
  documents.
- With a `SORT` on `_key` or on an indexed field, the documents are read in
  the order of the index, and reading stops after `offset + count`.
- A `FILTER` that no index serves reads the whole collection, whatever the
  limit: `FILTER d.tag == "seven" LIMIT 10` takes as long as the same query
  without `LIMIT`.
- A `SORT` that no index serves reads every row, and keeps the first
  `offset + count` of them in order.

An offset costs what it skips. The server reads the skipped rows, and sorts
them when there is a `SORT`, before it drops them: the page at offset 50,000
takes 97 ms where the first page takes 0.1 ms. For a list that is read far
down, ask for the rows after the last one seen. With an index on the sort key,
every page then costs the same:

```sdbql
FOR d IN items
  FILTER d.n > @last_seen
  SORT d.n
  LIMIT 10
  RETURN d
```

[[limit]] has the details, and how to make the sort key unique so that no row
is shown on two pages.

## Counting {#counting}

Three ways to count, from the cheapest:

- [[COLLECTION_COUNT]]`("items")` reads a counter the collection keeps. It
  costs the same for ten documents as for ten million, but it counts them all.
- `COLLECT WITH COUNT INTO n` after a `FOR` and its `FILTER` counts as the
  documents are read, without keeping them. When an index serves the filter,
  the count is read from the index entries and no document is loaded.
- `COUNT(FOR d IN items … RETURN 1)` or `LENGTH(…)` builds the array of rows
  first and then counts it: six times the time of the `COLLECT` above.

## Work done for each row {#per-row}

A subquery in a [[let]] runs once for each row of the outer loop. Give the
field it filters on an index, or it reads its whole collection once per row:

```sdbql
FOR o IN owners
  LIMIT 20
  LET n = LENGTH(FOR d IN items FILTER d.owner == o._key RETURN 1)
  RETURN n
```

With the index on `owner`, these 20 rows took 0.4 ms. Filtering on a field
without an index (`d.name == o.name`) took 101 ms: 20 reads of the collection.

To read one document by its key, [[DOCUMENT]] goes straight to it: 1,000 rows
with `DOCUMENT("owners", d.owner)` took 2.1 ms, against 4.5 ms with
`FIRST(FOR x IN owners FILTER x._key == d.owner RETURN x)`.

A `LET` written after `LIMIT` runs only for the rows the limit kept. Move a
costly `LET`, a subquery above all, below the `LIMIT` whenever the `SORT` does
not need it ([[limit]] shows how).

## Return what you need {#return}

A document returned whole is decoded whole and sent whole. Over the 100,000
documents, `RETURN d` took 81 ms and `RETURN d.n` 57 ms, before counting the
larger answer on the network. Return the fields the program reads.

## The functions that cost more than a read {#functions}

Most functions take time in step with their input and cost little next to
reading the document they are given. A few do not:

- **A regular expression built for each row.** A pattern is compiled once and
  kept in a cache of 1,024 patterns shared by all queries. A pattern built from
  each row's values (`REGEX_TEST(d.name, CONCAT("^Item ", d.n))`) is compiled
  for every new value: 3.2 s over the 100,000 documents, against 54 ms for one
  fixed pattern. Use a fixed pattern, or [[STARTS_WITH]] and [[LIKE]] when they
  say the same thing. See [[REGEX_TEST]].
- **Password hashing.** [[ARGON2_HASH]], [[ARGON2_VERIFY]] and
  [[BCRYPT_VERIFY]] are slow on purpose: about 18 ms each for Argon2, 40 ms to
  0.7 s for bcrypt, depending on the cost written in the hash. Call them for
  one user, never over a collection.
- **Calls to another service.** [[EMBED]] and the other functions that call a
  model provider wait for its answer, once per call. Store the vector with the
  document rather than computing it in each query.
- **Sorting an array.** [[SORTED]] and [[SORTED_UNIQUE]] take
  `n log n`; the set functions ([[UNION]], [[INTERSECTION]], [[MINUS]]) and
  [[UNIQUE]] hash the values and take time in step with their total length.

## Measuring {#measuring}

- [[explain|EXPLAIN]] shows how each collection is read without running the
  query: `index_lookup` when a `FILTER` uses an index, `full_scan` when every
  document is read. `EXPLAIN ANALYZE` runs it and counts the documents read
  and returned.
- `documents_scanned` counts the reads of the outer loop. The reads a
  subquery makes for each row are not in it.
- `EXPLAIN ANALYZE` of a `SORT` read from an index, followed by a `LIMIT`,
  reads and reports every document of the collection, where the query run on
  its own stops after the limit. Time such a query without `EXPLAIN`.
- Over the HTTP API, a query sent twice is answered from the query cache the
  second time, with `"cached": true`. To time a query, send `"cache": false`
  and read `executionTimeMs` in the answer.
- Time the query on data the size of production. On a hundred documents a full
  scan and an index read take the same time.

## Index-only counts and simple subqueries {#count-and-filter}

A single `COLLECT AGGREGATE n = COUNT()` can count matching index entries
for an equality filter, just like `COLLECT WITH COUNT INTO n`.
`COUNT(d.field)` still checks for nulls. Other aggregates in the same
COLLECT share the input pass.

An unmodified collection returned through an identity subquery can expose
the outer filter to the index planner. For example,
`FOR d IN (FOR x IN orders RETURN x) FILTER d.customer == @c RETURN d`
can read the same index as a direct loop. A LIMIT, DISTINCT or a
projection inside the subquery prevents this rewrite.

## Consistent index reads {#index-snapshots}

An index can identify a document before the engine loads its contents.
If a writer changes the sort field in between, reading the newest document
could show a value in the wrong position. The following plans use the same
SoliStore snapshot for the index entries and the documents they select.

- A plain page ordered by a secondary index, including eligible FULL_COUNT() pages.
- A compound index scan, including several ranges for the same IN lookup.
- A multikey union or intersection on one index.
- LATEST BY when a compound index supplies the winning keys.

The snapshot covers the individual index read. Separate queries, subqueries,
or two pages requested at different times can see different commits.

## Repeated counts by string value {#string-counts}

For frequent equality counts on a low-cardinality string field, start the
server with `SOLIDB_COUNT_FIELDS=events.tenant`. Use `db:events.tenant` to
limit this to one database. Separate collections with commas. The first
matching entry selects one top-level field per collection. Use letters,
digits and underscores, with no leading underscore.

A query such as `FOR d IN events FILTER d.tenant == @t COLLECT WITH COUNT INTO n RETURN n`
with a string parameter can read the total from memory. The counter is
disabled by default. It costs extra reads on writes. It is local to the
process and adds no on-disk index. A populated collection needs a complete
snapshot scan on first use after startup. Allow time for this scan. A
cancelled scan leaves the counter cold.

Overlapping writes, range deletions or batches above 65,536 keys can force
another scan. Above 4,096 distinct strings or 256 bytes per string the
optimization falls back to regular execution. Avoid enabling it on such
fields. Queries requiring row filtering, staged changes or shard routing
keep their existing execution paths.
