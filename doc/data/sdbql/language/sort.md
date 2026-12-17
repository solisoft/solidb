title: SORT
summary: Puts the rows in order, by one value or by several.
group: Reading
order: 22
syntax: SORT expression [ASC | DESC] [NULLS FIRST | NULLS LAST] [, …]

`SORT` evaluates `expression` for each row and returns the rows in the order
of the results, smallest first.

```sdbql
FOR c IN customers
  SORT c.age
  RETURN { name: c.name, age: c.age }
```

```result
[
  {"age": 23, "name": "Emma Schmidt"},
  {"age": 29, "name": "Chloé Lefèvre"},
  {"age": 34, "name": "Ada Morel"},
  {"age": 38, "name": "Farid Haddad"},
  {"age": 41, "name": "Ben Okafor"},
  {"age": 52, "name": "Dmitri Petrov"}
]
```

Without a `SORT`, a query returns its rows in the order they were read, which
[[for]] describes and which nothing guarantees.

## Largest first

`DESC` after a key reverses it. `ASC` is the default and can be written for
clarity.

```sdbql
FOR o IN orders
  SORT o.total DESC
  LIMIT 3
  RETURN { order: o._key, total: o.total }
```

```result
[
  {"order": "o5", "total": 47.6},
  {"order": "o1", "total": 32.3},
  {"order": "o7", "total": 25.8}
]
```

## Several keys

Keys are separated by commas. The second key orders the rows that the first
one leaves equal, and so on. Each key has its own direction: countries from A
to Z here, and in each country the oldest customer first.

```sdbql
FOR c IN customers
  SORT c.country, c.age DESC
  RETURN { country: c.country, name: c.name, age: c.age }
```

```result
[
  {"age": 41, "country": "DE", "name": "Ben Okafor"},
  {"age": 23, "country": "DE", "name": "Emma Schmidt"},
  {"age": 52, "country": "ES", "name": "Dmitri Petrov"},
  {"age": 38, "country": "FR", "name": "Farid Haddad"},
  {"age": 34, "country": "FR", "name": "Ada Morel"},
  {"age": 29, "country": "FR", "name": "Chloé Lefèvre"}
]
```

## A direction chosen by the caller

The direction can be a [[bind-variables|bind variable]] holding `"ASC"` or
`"DESC"`, in any case. A list that the user sorts both ways is then one
query:

```sdbql
FOR o IN orders
  SORT o.total @dir
  LIMIT 3
  RETURN { order: o._key, total: o.total }
```

```bind
{"dir": "desc"}
```

```result
[
  {"order": "o5", "total": 47.6},
  {"order": "o1", "total": 32.3},
  {"order": "o7", "total": 25.8}
]
```

The value is read before the query is planned, so an index serves the sort
in both directions as it does with `ASC` or `DESC` written out. Any other
value fails the query:

```sdbql
FOR o IN orders
  SORT o.total @dir
  RETURN o._key
```

```bind
{"dir": "down"}
```

```error
Query execution error: SORT direction @dir must be "ASC" or "DESC", not "down"
```

## Sorting by a computed value

A key is any expression: a calculation, a function call, a variable set by
[[let]]. Customers by the number of tags they carry:

```sdbql
FOR c IN customers
  SORT LENGTH(c.tags) DESC, c.name
  LIMIT 3
  RETURN { name: c.name, tags: LENGTH(c.tags) }
```

```result
[
  {"name": "Ada Morel", "tags": 2},
  {"name": "Emma Schmidt", "tags": 2},
  {"name": "Ben Okafor", "tags": 1}
]
```

When the same value is sorted on and returned, name it once with `LET` and
use the name in both places. A [[bind-variables|bind variable]] can be part
of a key, which is how the caller chooses the field to sort by:

```sdbql
FOR c IN customers
  SORT c[@field] DESC
  LIMIT 2
  RETURN c.name
```

```bind
{"field": "age"}
```

```result
["Dmitri Petrov", "Ben Okafor"]
```

`ASC` and `DESC` are keywords, not values: `SORT c.age @direction` is a parse
error. Write the two queries, or sort on `-c.age` for a number.

## How values of different types compare

A field can hold a number in one document and a text in another. `SORT`
never fails on that: every value has a place. From first to last: `null`,
`false`, `true`, numbers, texts, arrays, objects.

```sdbql
FOR x IN [3, "b", null, true, [1], { a: 1 }, 1.5, "a", false, []]
  SORT x
  RETURN x
```

```result
[
  null,
  false,
  true,
  1.5,
  3,
  "a",
  "b",
  [],
  [1],
  {"a": 1}
]
```

Two arrays are compared element by element, and a shorter array comes before
a longer one that starts the same way.

## Placement of null and missing fields

A field that a document does not have sorts as `null`, and `null` comes
before every other value. Farid has no email:

```sdbql
FOR c IN customers
  SORT c.email
  LIMIT 3
  RETURN c.email
```

```result
[null, "ada@example.com", "ben@example.org"]
```

With `DESC` the same rows come last by default. Write `NULLS FIRST` or
`NULLS LAST` after each sort expression and its optional direction to
choose placement explicitly. This also works with a bound direction.
Non-default placement can require sorting instead of walking an index.
The expression is evaluated once per row.

```sdbql
FOR c IN customers
  SORT c.email ASC NULLS LAST
  RETURN c.email
```

```result
[
  "ada@example.com",
  "ben@example.org",
  "chloe@example.com",
  "dmitri@example.net",
  "emma@example.org",
  null
]
```

## Text is compared character by character

Texts are ordered by the code of their characters, not by the rules of a
language. Digits come before capital letters, capitals before small letters,
and accented letters after `z`. A number stored as text sorts as text.

```sdbql
FOR x IN ["b", "a", "B", "é", "e", "10", "9", "Z"]
  SORT x
  RETURN x
```

```result
["10", "9", "B", "Z", "a", "b", "e", "é"]
```

`orders` keeps the same sum twice, as the number `total` and as the text
`amount`. Sorting on the text puts `"9.50"` above `"47.60"`:

```sdbql
FOR o IN orders
  SORT o.amount DESC
  LIMIT 3
  RETURN o.amount
```

```result
["9.50", "8.90", "47.60"]
```

Convert in the key to get the order you mean: [[TO_NUMBER]] for numbers kept
as text, [[LOWER]] to ignore case.

```sdbql
FOR o IN orders
  SORT TO_NUMBER(o.amount) DESC
  LIMIT 3
  RETURN o.amount
```

```result
["47.60", "32.30", "25.80"]
```

Dates written in ISO 8601 with the same time zone, `2024-11-04T10:12:00Z`,
sort correctly as text.

## Rows with equal keys keep their order

The sort is stable: two rows with the same key stay in the order they had
before the `SORT`. Here that is the order the collection was read in, by
`_key`:

```sdbql
FOR c IN customers
  SORT c.tier
  RETURN { tier: c.tier, key: c._key }
```

```result
[
  {"key": "dmitri", "tier": "bronze"},
  {"key": "farid", "tier": "bronze"},
  {"key": "ada", "tier": "gold"},
  {"key": "chloe", "tier": "gold"},
  {"key": "ben", "tier": "silver"},
  {"key": "emma", "tier": "silver"}
]
```

The order before the `SORT` is not guaranteed, so the order among equal rows
is not either. When a list is paged with [[limit]], end the keys with one
that is unique, `SORT c.tier, c._key`, or a row can show up on two pages.

## After COLLECT

A `SORT` written after [[collect]] orders the groups, and can use the totals:

```sdbql
FOR o IN orders
  COLLECT customer = o.customer AGGREGATE spent = SUM(o.total)
  SORT spent DESC
  LIMIT 3
  RETURN { customer, spent }
```

```result
[
  {"customer": "chloe", "spent": 64.1},
  {"customer": "ada", "spent": 46.4},
  {"customer": "emma", "spent": 35.3}
]
```

## A random order

Sorting on [[RAND]] shuffles the rows: each row draws its own number. The
answer changes at every run.

```sdbql
FOR c IN customers
  SORT RAND()
  LIMIT 2
  RETURN c.name
```

```volatile
["Ada Morel", "Ben Okafor"]
```

To draw a few rows from a large collection, [[sample]] does it without
sorting everything.

## A key that fails sorts as null

When the key cannot be computed for a row, the row is not dropped and the
query does not fail: the row sorts as `null`, first. [[SORTED]] takes an
array, and Farid's `tags` is `null`:

```sdbql
FOR c IN customers
  SORT SORTED(c.tags)
  LIMIT 3
  RETURN { name: c.name, tags: c.tags }
```

```result
[
  {"name": "Farid Haddad", "tags": null},
  {"name": "Dmitri Petrov", "tags": []},
  {"name": "Ben Okafor", "tags": ["newsletter"]}
]
```

A key that reads a variable defined further down, by a `LET` written after
the `SORT`, fails for every row in the same way: all rows are equal and the
query answers in the order it read them. Mistakes that do not depend on the
row fail the query: a function that does not exist, a bind variable that was
not given.

```sdbql
FOR c IN customers
  SORT LOWERCASE(c.name)
  RETURN c.name
```

```error
Query execution error: Unknown function: LOWERCASE
```

## Where SORT can be written

- Once per query, after the [[for]], [[filter]], [[let]] and [[collect]]
  lines, and after `QUALIFY` when there is one.
- Before [[limit]]. `LIMIT` then `SORT` is a parse error: to sort the rows a
  limit kept, limit in a subquery and sort its result.
- Only `LIMIT`, `LET`, [[return]] or a [[writes|write]] can follow. A
  `FILTER`, a `FOR` or a `COLLECT` after `SORT` is a parse error:

```sdbql
FOR c IN customers
  SORT c.age DESC
  FILTER c.country == "FR"
  RETURN c.name
```

```error
Unexpected token: Filter. Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE
```

Filter first: the order of the rows that remain is the same.

## What a sort costs

A sort holds every row of the query in memory and compares them. Two cases
avoid that work:

- A single key that is `_key` or a field with an [index](/docs/indexes), on
  a query that is one `FOR` over a collection: the documents are read in the
  order of the index and never sorted. With a `LIMIT`, reading stops after
  the rows asked for. The field can be nested: an index on `facts.code`
  serves `SORT d.facts.code`. A `FILTER` on equality with the fields before
  it in the index, or a range on `_key` itself, keeps the read in order:
  `FILTER d._key > @last SORT d._key LIMIT 1000`, the next batch of a walk
  through a collection, reads the 1,000 documents after `@last` whatever
  the size of the collection.
- Any `SORT` followed by a `LIMIT`: only the first `offset + count` rows are
  kept while sorting, the rest are never put in order.

For a plain collection scan ordered by `_key` or `_id`, the engine can
decode just the requested fields in either direction. For example,
`FOR d IN orders SORT d._key DESC LIMIT 20 RETURN GET(d.details, "status")`
can skip the other fields of `details`. Returning the entire document or
computing the key from the row requires the corresponding full value.

Several keys, an expression such as `LOWER(c.name)`, or a `FILTER` on a field
the index does not hold bring the full sort back. [[explain]] names the index in `sort.index`
when the rows are read in order. The sample data has no index on a plain
field, so the example sorts on `_key`:

```sdbql
EXPLAIN
FOR c IN customers
  SORT c._key DESC
  LIMIT 2
  RETURN c.name
```

```result
[
  {
    "collections": [
      {
        "access_type": "index_sort",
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
    "filters": [],
    "let_bindings": [],
    "limit": {"count": 2, "offset": 0},
    "plan_only": true,
    "sort": {
      "direction": "DESC",
      "field": "c._key",
      "index": "primary key",
      "time_us": 0
    },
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
