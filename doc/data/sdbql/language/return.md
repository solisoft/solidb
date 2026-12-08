title: RETURN
summary: Ends a query and says what each row of its result is.
group: Reading
order: 25
syntax: RETURN [DISTINCT] expression

`RETURN` computes `expression` once for each row that reached it. The result
of the query is the list of those values, one per row, in the order of the
rows.

```sdbql
FOR b IN books
  SORT b.year
  LIMIT 3
  RETURN b.title
```

```result
["The Hobbit", "Foundation", "Dune"]
```

A row can be any value: a text or a number as here, an object, an array, a
whole document, `null`.

## An object per row

Most queries return an object that holds the fields the caller needs, under
the names it wants. A value can be a field, a calculation or a function call.

```sdbql
FOR b IN books
  SORT b.year
  LIMIT 3
  RETURN { title: b.title, year: b.year, in_stock: b.stock > 0 }
```

```result
[
  {"in_stock": true, "title": "The Hobbit", "year": 1937},
  {"in_stock": false, "title": "Foundation", "year": 1951},
  {"in_stock": true, "title": "Dune", "year": 1965}
]
```

The keys of an object come back in alphabetical order, not in the order they
were written. A program that reads the result by key does not see the
difference; one that prints it does.

A variable can be written alone, `{ title }` for `{ title: title }`, and a
key can be computed by writing it in square brackets:

```sdbql
FOR b IN books
  SORT b.year
  LIMIT 2
  LET title = b.title
  RETURN { title, [b._key]: b.stock }
```

```result
[
  {"hobbit": 21, "title": "The Hobbit"},
  {"foundation": 0, "title": "Foundation"}
]
```

[[values]] describes objects and arrays in full.

## An array per row

An array per row is the lighter form when the positions are known, for a
chart or an export:

```sdbql
FOR b IN books
  SORT b.year
  LIMIT 2
  RETURN [b.title, b.year]
```

```result
[
  ["The Hobbit", 1937],
  ["Foundation", 1951]
]
```

## The whole document

`RETURN` followed by the loop variable returns each document as it is stored,
with the fields the server keeps for it: `_key`, `_id`, `_rev`,
`_created_at` and `_updated_at`. The document of an edge collection has
`_from` and `_to` as well. `_rev` and the two dates change at every write.

```sdbql
FOR s IN stores
  FILTER s._key == "lyon"
  RETURN s
```

```volatile
[
  {
    "_created_at": "2026-12-05T21:06:49.369640432+00:00",
    "_id": "bookshop:stores/lyon",
    "_key": "lyon",
    "_rev": "e19ee182-790e-473d-9c78-d2bf2de7d139",
    "_updated_at": "2026-12-05T21:06:49.369640432+00:00",
    "city": "Lyon",
    "country": "FR",
    "location": {"lat": 45.7578, "lon": 4.832},
    "name": "Lyon Bellecour",
    "opened": "2019-04-01"
  }
]
```

Return the fields you need instead whenever you can. The answer is smaller,
and when a query reads a document only through its fields, `s.name`,
`s.city`, the server decodes those fields and leaves the rest of the stored
document alone. [[KEEP]] and [[UNSET]] build a copy with fewer fields, but
they are given the whole document first.

## Without FOR

A query does not need a loop. `RETURN` alone computes one value and the
result has one row. It is the way to try an expression, call a function, or
gather several figures in one request:

```sdbql
RETURN {
  customers: LENGTH(FOR c IN customers RETURN 1),
  out_of_stock: (FOR b IN books FILTER b.stock == 0 SORT b.title RETURN b.title)
}
```

```result
{"customers": 6, "out_of_stock": ["Foundation", "The Selfish Gene"]}
```

A [[subqueries|subquery]] in a `RETURN` gives an array inside the row. With
a `FOR` around it, the result is an array of arrays.

## DISTINCT

`RETURN DISTINCT` drops the rows that are equal to a row already returned.
The first one is kept, and the order of the rows does not change.

```sdbql
FOR b IN books
  SORT b.genre
  RETURN DISTINCT b.genre
```

```result
["fantasy", "history", "science", "science fiction"]
```

Rows are compared as whole values. Two objects are equal when all their
fields are, so `DISTINCT` on an object gives the distinct combinations:

```sdbql
FOR c IN customers
  SORT c.country, c.tier
  RETURN DISTINCT { country: c.country, tier: c.tier }
```

```result
[
  {"country": "DE", "tier": "silver"},
  {"country": "ES", "tier": "bronze"},
  {"country": "FR", "tier": "bronze"},
  {"country": "FR", "tier": "gold"}
]
```

`1` and `1.0` are the same value; `1` and `"1"` are not.

`DISTINCT` works on the rows that are returned, after [[limit]] has cut the
list: `LIMIT 4` followed by `RETURN DISTINCT` can return fewer than four
rows. It removes rows and nothing else: to count how many times each value
occurs, or to limit the number of distinct values, group with [[collect]].

## A field that does not exist is null

Reading a field a document does not have is not an error. The row is `null`.
No store has a `manager`:

```sdbql
FOR s IN stores
  RETURN s.manager
```

```result
[null, null, null, null]
```

A misspelt field name therefore gives a column of `null`, never a message.

## An error in RETURN fails the query

A [[filter]] drops a row it cannot evaluate. `RETURN` does not: one row that
fails stops the query, and no row is returned. [[UPPER]] takes text and
`c.age` is a number:

```sdbql
FOR c IN customers
  RETURN UPPER(c.age)
```

```error
Query execution error: UPPER: argument 1 must be a string
```

## One expression, and nothing after it

`RETURN` takes one expression. Two values separated by a comma are a parse
error: put them in an object or an array.

```sdbql
FOR c IN customers
  RETURN c.name, c.age
```

```error
Unexpected token after query: Comma
```

`RETURN` is the last clause of its query. A `SORT` or a `LIMIT` written after
it is a parse error; write them before. Only `UNION`, `INTERSECT` and
`EXCEPT` can follow, to combine the rows with those of another query: see
[[set-operations]].

## When RETURN can be left out

A query that reads must end with `RETURN`. A query that writes does not have
to: without one, its result is an empty list. With one, it can return the
documents it wrote, through `OLD` and `NEW`. See [[writes]].

`RETURN` also ends a [[subqueries|subquery]], where its rows become the
array the subquery stands for. A [[window-functions|window function]] can be
called in a `RETURN`: it is computed over the sorted rows, before a `LIMIT`
cuts them.
