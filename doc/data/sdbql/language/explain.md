title: EXPLAIN
summary: Returns the plan of a query in place of its rows: how each collection is read and, with ANALYZE, what each step cost.
group: Reading
order: 29
syntax: EXPLAIN [ANALYZE] query
keep: true

`EXPLAIN` in front of a query returns its plan. The query is not run, no
document is read, and the result is one row: an object that says how the
server would go about it.

```sdbql
EXPLAIN
FOR c IN customers
  FILTER c.country == "FR"
  SORT c.name
  LIMIT 2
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
        "expression": "c.country == \"FR\"",
        "index_candidate": null,
        "time_us": 0
      }
    ],
    "let_bindings": [],
    "limit": {"count": 2, "offset": 0},
    "plan_only": true,
    "sort": {"direction": "ASC", "field": "c.name", "time_us": 0},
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

The line to read first is `access_type`. `full_scan` means that every
document of `customers` is read to find the French ones. The sample data has
no index on a plain field, so most plans on it look like this one.

Nothing was measured: the counts and the times are zero, the access is
marked `estimated`, and `plan_only` is `true`. The plan comes from the shape
of the query and from the indexes that exist, not from the documents.

## What the plan holds

| Field | Holds |
|---|---|
| `collections` | One entry for each `FOR` over a collection: the query's own loops, then those of its subqueries. |
| `filters` | One entry for each `FILTER`, with its `expression` as the server reads it. |
| `sort` | The sort keys in `field`, the `direction` of the first key, and `index` when the rows are read in order from an index. `null` without a `SORT`. |
| `limit` | The `offset` and the `count`. `count` is `null` for an `OFFSET` alone. `null` without a `LIMIT`. |
| `let_bindings` | The `LET` lines written before the first `FOR`, and whether each is a subquery. |
| `timing` | The time of each step, in microseconds. All zero in a plan that was not run. |
| `documents_scanned` | The number of documents read. Zero in a plan that was not run. |
| `documents_returned` | The number of rows the query returns. Zero in a plan that was not run. |
| `warnings` | Notes from the planner: what it folded, which shortcut it took, what a clause does. |
| `plan_only` | `true` when the query was not run. Absent otherwise. |

An entry of `collections` has the `name` of the collection, the loop
`variable`, and:

| Field | Holds |
|---|---|
| `access_type` | How the collection is read. The values are listed below. |
| `index_used` | The name of the index that is read, `primary key` for `_key`, or `null`. |
| `index_type` | The kind of that index, when the query was run. |
| `estimated` | `true` when the entry was worked out from the shape of the query, not observed on a run. |
| `estimated_rows` | The number of index entries the read goes through. When several indexes could answer the `FILTER`, the planner counts what each would read and takes the smallest: this is that count. Also present when an index is read in sort order. Absent when there was nothing to compare. |
| `subquery` | For a loop inside a subquery, the clause that holds it: `LET orders`, `FILTER`, `RETURN`. |

Three fields are always the same and say nothing: `documents_count` is `0`,
and in each filter `can_use_index` is `false` and `index_candidate` is
`null`, index or not. To know whether a `FILTER` uses an index, read the
`access_type` of its loop.

## How a collection is read

| `access_type` | Meaning |
|---|---|
| `full_scan` | Every document is read. |
| `limited_scan` | The scan stops once the `LIMIT` is reached. |
| `index_lookup` | The `FILTER` is answered from the index in `index_used`, and only the matching documents are read. |
| `index_sort` | The documents are read in the order of the `SORT` from the index in `index_used`. Nothing is sorted. |
| `index_count` | A count is read from the entries of an index. No document is loaded. |
| `geo_index_sort` | `SORT DISTANCE(…) LIMIT n` is answered by a geo index. |
| `geo_near` | The loop is over `NEAR(…)`, which reads a geo index. |

A loop over a [columnar](/docs/columnar) collection reports `columnar_scan`
or `columnar_count`.

## A lookup that uses an index

The primary key is an index every collection has. A `FILTER` on `_key`
reads it, and the plan shows `index_lookup` where it showed `full_scan`:

```sdbql
EXPLAIN
FOR c IN customers
  FILTER c._key == "ada"
  RETURN c.name
```

```result
[
  {
    "collections": [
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
        "expression": "c._key == \"ada\"",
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

A `FILTER` on a field that has an [index](/docs/indexes) gives the same
plan, with the name of that index in `index_used`. When a query is slow and
its plan says `full_scan` on a large collection, the field of its `FILTER`
is the one to index.

## ANALYZE runs the query and measures it

`EXPLAIN ANALYZE` runs the query, then returns the plan with what happened:
the documents read, the rows each `FILTER` saw and kept, the time of each
step. It still returns the plan and not the rows, and the answer's
`inserted`, `updated` and `deleted` counters stay at 0 for a query that only
reads. The times change at every run.

```sdbql
EXPLAIN ANALYZE
FOR c IN customers
  LET orders = LENGTH(FOR o IN orders FILTER o.customer == c._key RETURN 1)
  FILTER orders >= 2
  SORT c.name
  RETURN c.name
```

```volatile
[
  {
    "collections": [
      {
        "access_type": "full_scan",
        "documents_count": 6,
        "index_type": null,
        "index_used": null,
        "name": "customers",
        "variable": "c"
      },
      {
        "access_type": "full_scan",
        "documents_count": 10,
        "index_type": null,
        "index_used": null,
        "name": "orders",
        "subquery": "LET orders",
        "variable": "o"
      }
    ],
    "documents_returned": 4,
    "documents_scanned": 6,
    "filters": [
      {
        "can_use_index": false,
        "documents_after": 4,
        "documents_before": 6,
        "expression": "orders >= 2",
        "index_candidate": null,
        "time_us": 1
      }
    ],
    "let_bindings": [],
    "limit": null,
    "sort": {"direction": "ASC", "field": "c.name", "time_us": 11},
    "steps": [
      {
        "detail": "full_scan: no leading FILTER for an index lookup",
        "estimated_binding_bytes": 432,
        "input_rows": 1,
        "operator": "FOR",
        "output_rows": 6,
        "time_us": 82
      },
      {
        "estimated_binding_bytes": 624,
        "input_rows": 6,
        "operator": "LET",
        "output_rows": 6,
        "time_us": 347
      },
      {
        "estimated_binding_bytes": 416,
        "input_rows": 6,
        "operator": "FILTER",
        "output_rows": 4,
        "time_us": 3
      },
      {
        "estimated_binding_bytes": 416,
        "input_rows": 4,
        "operator": "SORT",
        "output_rows": 4,
        "time_us": 11
      },
      {
        "input_rows": 4,
        "operator": "RETURN",
        "output_rows": 4,
        "time_us": 0
      }
    ],
    "timing": {
      "collection_scan_us": 82,
      "filter_us": 1,
      "let_clauses_us": 197,
      "limit_us": 0,
      "return_projection_us": 0,
      "sort_us": 11,
      "total_us": 467
    },
    "warnings": []
  }
]
```

How to read it:

- `documents_scanned` against `documents_returned` is the first thing to
  compare. Six documents read for four rows is fine. A million read for ten
  is a missing index.
- In `filters`, `documents_before` and `documents_after` are the rows the
  filter was given and the rows it kept. After an index read, the `FILTER`
  is checked again on the rows the index returned, and the two numbers are
  equal.
- `collections` has a second entry, for the loop of the subquery, marked
  `"subquery": "LET orders"`. It is planned on the first row that reaches
  it. A subquery inside a subquery is labelled with both, `LET a > FILTER`.
- `timing` splits the total between the steps. The largest share here is
  `let_clauses_us`: the subquery, run for each customer.

A plan that was run costs what the query costs. On a slow query, read the
plan without `ANALYZE` first.

## An index that only ANALYZE shows

`stores` has a geo index on `location`. A `SORT` on a distance followed by a
`LIMIT` reads it, and the run says so: `geo_index_sort`, with the name of
the index.

```sdbql
EXPLAIN ANALYZE
FOR s IN stores
  SORT DISTANCE(s.location.lat, s.location.lon, 48.85, 2.35)
  LIMIT 2
  RETURN s.name
```

```volatile
[
  {
    "collections": [
      {
        "access_type": "geo_index_sort",
        "documents_count": 4,
        "index_type": "Geo",
        "index_used": "stores_location",
        "name": "stores",
        "variable": "s"
      }
    ],
    "documents_returned": 2,
    "documents_scanned": 4,
    "filters": [],
    "let_bindings": [],
    "limit": {"count": 2, "offset": 0},
    "sort": {
      "direction": "ASC",
      "field": "DISTANCE(s.location.lat, s.location.lon, 48.85, 2.35)",
      "time_us": 7
    },
    "steps": [
      {
        "detail": "geo_index_sort using stores_location",
        "estimated_binding_bytes": 288,
        "input_rows": 1,
        "operator": "FOR",
        "output_rows": 4,
        "time_us": 22
      },
      {
        "estimated_binding_bytes": 288,
        "input_rows": 4,
        "operator": "SORT",
        "output_rows": 4,
        "time_us": 7
      },
      {
        "estimated_binding_bytes": 144,
        "input_rows": 4,
        "operator": "LIMIT",
        "output_rows": 2,
        "time_us": 2
      },
      {
        "input_rows": 2,
        "operator": "RETURN",
        "output_rows": 2,
        "time_us": 0
      }
    ],
    "timing": {
      "collection_scan_us": 22,
      "filter_us": 0,
      "let_clauses_us": 0,
      "limit_us": 2,
      "return_projection_us": 0,
      "sort_us": 7,
      "total_us": 87
    },
    "warnings": [
      "optimizer: SORT DISTANCE(...) LIMIT served by geo index 'stores_location'"
    ]
  }
]
```

The same query under `EXPLAIN` alone is planned as a `full_scan`: the plan
that is not run knows the indexes a `FILTER` or a `SORT` on a field can use,
and not this shortcut. `limited_scan` is in the same case. When the two
disagree, `ANALYZE` describes what the server does.

## What a plan does not list

`collections` lists the loops over collections, and only those. A loop over
an array, a range or the result of a function is not in a plan that was not
run. In one that was, it is an entry with an empty `name` and `full_scan`,
whatever the function did. The search below reads the full-text index of
`books`, and the plan does not say so:

```sdbql
EXPLAIN ANALYZE
FOR hit IN FULLTEXT("books", "description", "empire")
  RETURN hit.doc.title
```

```volatile
[
  {
    "collections": [
      {
        "access_type": "full_scan",
        "documents_count": 2,
        "index_type": null,
        "index_used": null,
        "name": "",
        "variable": "hit"
      }
    ],
    "documents_returned": 2,
    "documents_scanned": 2,
    "filters": [],
    "let_bindings": [],
    "limit": null,
    "sort": null,
    "steps": [
      {
        "detail": "full_scan: no leading FILTER for an index lookup",
        "estimated_binding_bytes": 144,
        "input_rows": 1,
        "operator": "FOR",
        "output_rows": 2,
        "time_us": 153
      },
      {
        "input_rows": 2,
        "operator": "RETURN",
        "output_rows": 2,
        "time_us": 0
      }
    ],
    "timing": {
      "collection_scan_us": 153,
      "filter_us": 0,
      "let_clauses_us": 0,
      "limit_us": 0,
      "return_projection_us": 0,
      "sort_us": 0,
      "total_us": 179
    },
    "warnings": []
  }
]
```

The second query of a [[set-operations|UNION]] is not listed either:
`EXPLAIN` describes the first block.

## Bind variables

Give `EXPLAIN` the [[bind-variables|bind variables]] the query runs
with. A plan that is not run accepts a query without them and plans it
anyway, but it can then say `full_scan` where the real query does an
`index_lookup`: the planner needs the value to choose. `EXPLAIN ANALYZE`
runs the query, and fails as the query would:

```sdbql
EXPLAIN ANALYZE
FOR c IN customers
  FILTER c.age > @min
  RETURN c.name
```

```error
Query execution error: Bind variable '@min' not found. Did you forget to pass it in bindVars?
```

## A plan does not write

`EXPLAIN` in front of an `INSERT`, an `UPDATE`, a `REPLACE`, a `REMOVE` or
an `UPSERT` plans the write and changes nothing.

```sdbql
EXPLAIN
INSERT { _key: "nantes", name: "Nantes Graslin", city: "Nantes" } INTO stores
```

```result
{
  "collections": [],
  "documents_returned": 0,
  "documents_scanned": 0,
  "filters": [],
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
```

The store is not there:

```sdbql
FOR s IN stores
  FILTER s._key == "nantes"
  RETURN s.name
```

```result
[]
```

## ANALYZE of a write does write

`ANALYZE` runs the query, and a query that writes is no exception. The write
happens, once.

```sdbql
EXPLAIN ANALYZE
INSERT { _key: "nantes", name: "Nantes Graslin", city: "Nantes" } INTO stores
```

```result
{
  "collections": [],
  "documents_returned": 0,
  "documents_scanned": 0,
  "filters": [],
  "let_bindings": [],
  "limit": null,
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
    "ANALYZE ran this writing query. Timings are not measured, because measuring them would run the writes a second time. This result is the plan, not the rows.",
    "plan only (analyze: false): nothing was run and no document was read; every access is estimated from the shape of the query"
  ]
}
```

```sdbql
FOR s IN stores
  FILTER s._key == "nantes"
  RETURN s.name
```

```result
["Nantes Graslin"]
```

What comes back is still the plan, not what a `RETURN NEW` would give. Its
times are zero on purpose: measuring each step would run the write a second
time, and the first warning says so. The second warning, the "plan only"
line, is left over from the way this plan is built and does not apply: the
write ran. The counters of the answer, `inserted`, `updated` and `deleted`,
are those of that one run.

## What the warnings say

`warnings` is where the planner writes what the other fields have no place
for. None of them is an error.

| A warning that starts with | Says |
|---|---|
| `plan only (analyze: false)` | The query was not run. |
| `optimizer: folded` | Expressions without a variable, `1 + 1`, were computed once before the run. `filters` shows the result. |
| `optimizer: FILTER on … checked on the stored documents` | The scan tested the `FILTER` while reading and built only the documents that pass. `documents_before` then counts those rows only, and equals `documents_after`. |
| `optimizer: COLLECT folded into the scan` | The documents were grouped as they were read and never held as rows. |
| `optimizer: rows read in SORT order from index` | The `SORT` was answered by an index. |
| `optimizer: SORT DISTANCE(...) LIMIT served by geo index` | The geo shortcut above. |
| `optimizer: OR scanned, no index serves the branch` | One side of an `OR` has no index, so the whole `FILTER` is a scan. The note names the field an index would need. |
| `indexHint […] cannot serve the FILTER` | An `OPTIONS { indexHint }` named an index the `FILTER` cannot use, and the planner chose by itself. With `forceIndexHint`, `EXPLAIN` fails as the query does. See [[for]]. |
| `no row reached the subquery` | A subquery was planned from its shape, because no row got to it on this run. Its entry is marked `estimated`. |
| `ANALYZE ran this query, which has SAMPLE or QUALIFY` | Only `documents_returned` and the total time were measured. The accesses are estimates and the steps are not timed. |

A query with a [[sample]], a `QUALIFY`, a `ROLLUP` or a `CUBE` also gets a
note that states how that clause behaves.

## Where EXPLAIN can be written

At the very start of a statement, in upper or lower case, and nowhere else.
Inside a subquery, a [[with|WITH]] block or one side of a `UNION` it is a
parse error:

```sdbql
WITH gold AS (EXPLAIN FOR c IN customers FILTER c.tier == "gold" RETURN c)
FOR g IN gold
  RETURN g.name
```

```error
EXPLAIN is only valid at the start of a statement
```

`EXPLAIN` applies to the whole statement that follows it. A block in
parentheses and the `UNION` after it are accepted,
`EXPLAIN (FOR …) UNION (FOR …)`, though the plan describes the first block
only.

A second `EXPLAIN` around a first fails with `EXPLAIN cannot be nested`, and
`EXPLAIN` does not apply to `CREATE STREAM` or to a materialized-view
statement. `explain` and `analyze` are not reserved words: a field or a
variable can carry those names.

## The HTTP endpoint

`POST /_api/database/:db/explain` returns the same object for the query in
its body, without a cursor around it. Its `analyze` field chooses between
the two forms and is `true` when left out: the query is run and timed.
`"analyze": false` is the plan that is not run.

The endpoint never writes. An `INSERT` sent to it is described and not
stored, with `analyze` or without, and even when the text is
`EXPLAIN ANALYZE INSERT …`. To run a write and see its plan, send
`EXPLAIN ANALYZE` as a query, as on this page. [Queries](/docs/api-queries)
describes the endpoint.

## Reading operator profiles

On profiled reads, `steps` lists the operators measured by ANALYZE. Each
entry gives input and output row counts and elapsed microseconds. A FOR
takes outer bindings as input. Use the collection's `documents_count`
for documents scanned. A fused FOR and COLLECT has one duration. Its
FILTER counts are available in `filters`. The detail names the chosen
index or explains the scan when available.

Adjacent scalar aggregate subqueries can appear as one SHARED COLLECT.
Its input counts documents and its output is one context containing the
aggregate bindings. The first LET carries the combined duration in
`let_bindings`. Separate LET steps can explain why sharing was skipped.

`estimated_binding_bytes` estimates shallow storage for the output
contexts and binding slots, sampling at most 32 contexts. It excludes
allocated strings, document contents, accumulator state and spare
capacity. It cannot predict peak memory. A missing estimate is unknown.

The profiler models the query pipeline. Its execution may differ from
optimized execution, especially for subqueries. Some reads, including
PAGINATE with FACETS, report a single QUERY step measuring the whole
execution with estimated accesses. Plans without execution and writes
omit steps.

## Advisor

Run `EXPLAIN ADVISOR FOR o IN orders FILTER o.total > 20 SORT o.total LIMIT 2000,10 RETURN o` for a plan with an `advice` array. Each suggestion has a `kind` and a `suggestion`. A `full_scan` entry also identifies the collection and its size. A `sort` entry flags a sort without an ordering index. An `offset` entry suggests resuming from a key when skipping at least 1000 rows.

These are planning heuristics. The advisor does not execute writes, measure elapsed time or create indexes. Verify suggestions on representative read queries with `EXPLAIN ANALYZE`.
