title: FILTER
summary: Keeps the rows for which a condition is true and drops the others.
group: Reading
order: 21
syntax: FILTER condition

`FILTER` evaluates `condition` for each row and keeps the row when the
result is truthy. It can follow a `FOR`, a `LET` or a `COLLECT`, and a query
can hold as many as it needs.

```sdbql
FOR c IN customers
  FILTER c.tier == "gold"
  SORT c.name
  RETURN c.name
```

```result
["Ada Morel", "Chloé Lefèvre"]
```

## Combining conditions

Join conditions with `AND`, `OR` and `NOT`, or write several `FILTER` lines:
they are joined with `AND`. Two lines read better than one long condition,
and return the same rows.

```sdbql
FOR c IN customers
  FILTER c.age >= 30
  FILTER c.country == "FR"
  SORT c.name
  RETURN { name: c.name, age: c.age }
```

```result
[
  {"age": 34, "name": "Ada Morel"},
  {"age": 38, "name": "Farid Haddad"}
]
```

`NOT` binds tighter than a comparison: `NOT c.tier == "gold"` is read as
`(NOT c.tier) == "gold"`, which is never true. Write `c.tier != "gold"`, or
put the comparison in parentheses. [[operators]] lists every operator and
its precedence.

## Values from outside the query

A value that comes from a user or from your program belongs in a
[[bind-variables|bind variable]], never in the query text. `@min` and
`@countries` are replaced by the server, as values:

```sdbql
FOR c IN customers
  FILTER c.age > @min AND c.country IN @countries
  SORT c.name
  RETURN c.name
```

```bind
{"min": 30, "countries": ["FR", "DE"]}
```

```result
["Ada Morel", "Ben Okafor", "Farid Haddad"]
```

### A condition the caller can switch off

`(@all OR condition)` keeps every row when `@all` is true and applies the
condition when it is false: one query for a filter the user may leave
unset. `LENGTH(@ids) == 0 OR c._key IN @ids` does the same with a list.

```sdbql
FOR c IN customers
  FILTER (@all OR c.country == "FR")
  SORT c.name
  RETURN c.name
```

```bind
{"all": false}
```

```result
["Ada Morel", "Chloé Lefèvre", "Farid Haddad"]
```

The bind variables are known before the query is planned: the switched-off
part is removed first, so the query is read as if it had been written
without it, with the same indexes and the same plan.

## Truthy and falsy

The condition does not have to be a comparison. `null`, `false`, `0` and
`""` drop the row; anything else keeps it. Dmitri has no phone number
(`phone` is `null`), so a bare `FILTER c.phone` leaves him out:

```sdbql
FOR c IN customers
  FILTER c.phone
  SORT c.name
  RETURN c.name
```

```result
["Ada Morel", "Ben Okafor", "Chloé Lefèvre", "Emma Schmidt", "Farid Haddad"]
```

## null and missing fields

A field that a document does not have reads as `null`. So `== null` matches
both the documents where the field is `null` and those that have no such
field at all. No customer has a `fax` field, and all six come back:

```sdbql
FOR c IN customers
  FILTER c.fax == null
  RETURN c.name
```

```result
[
  "Ada Morel",
  "Ben Okafor",
  "Chloé Lefèvre",
  "Dmitri Petrov",
  "Emma Schmidt",
  "Farid Haddad"
]
```

To tell the two apart, ask the document: `HAS(c, "fax")` is true only when
the field is there. See [[HAS]].

## Membership

`IN` tests a value against an array, in either direction: a field against a
list of accepted values, or a wanted value against an array field.

```sdbql
FOR c IN customers
  FILTER "vip" IN c.tags
  SORT c.name
  RETURN c.name
```

```result
["Ada Morel", "Chloé Lefèvre"]
```

Farid's `tags` is `null`. `"vip" IN null` is false, not an error: the row is
dropped.

## Filtering on a computed value

Compute the value with [[let]] first, then filter on its name. Here the
value is a [[subqueries|subquery]]: the number of orders of each customer.

```sdbql
FOR c IN customers
  LET orders = LENGTH(FOR o IN orders FILTER o.customer == c._key RETURN 1)
  FILTER orders >= 2
  SORT orders DESC, c.name
  RETURN { name: c.name, orders }
```

```result
[
  {"name": "Ada Morel", "orders": 3},
  {"name": "Ben Okafor", "orders": 2},
  {"name": "Chloé Lefèvre", "orders": 2},
  {"name": "Emma Schmidt", "orders": 2}
]
```

## After COLLECT

A `FILTER` written after [[collect]] sees the groups, not the rows: it is
what SQL calls `HAVING`. Put the conditions on rows before the `COLLECT` and
the conditions on totals after it.

```sdbql
FOR o IN orders
  FILTER o.status != "cancelled"
  COLLECT customer = o.customer AGGREGATE spent = SUM(o.total)
  FILTER spent > 40
  SORT spent DESC
  RETURN { customer, spent }
```

```result
[
  {"customer": "chloe", "spent": 47.6},
  {"customer": "ada", "spent": 46.4}
]
```

## A row that fails is dropped, not reported

When evaluating the condition raises an error for one row, a function given
a value of the wrong type for example, `FILTER` treats the row as not
matching and carries on. The query succeeds with fewer rows. `UPPER` takes
text; `c.age` is a number:

```sdbql
FOR c IN customers
  FILTER UPPER(c.age) == "34"
  RETURN c.name
```

```result
[]
```

The same expression in a `RETURN` fails the query, which is the quickest way
to find out why a filter matches nothing. Mistakes that do not depend on the
row still fail at once: an unknown function, a bind variable that was not
given.

```sdbql
FOR c IN customers
  FILTER UPER(c.name) == "ADA MOREL"
  RETURN c.name
```

```error
Query execution error: Unknown function: UPER
```

## Where FILTER can be written

- After [[for]] and [[let]], any number of times, in any order with `LET`.
- After [[collect]], on the group variables and the aggregates.
- Not after [[sort]] or [[limit]]: there the query is a parse error. To
  filter the first rows of a sorted list, sort and limit in a subquery and
  filter its result.
- A condition on a [[window-functions|window function]] goes in `QUALIFY`,
  not in `FILTER`.

## Indexes

A `FILTER` that compares an indexed field with a value (`==`, `<`, `<=`,
`>`, `>=`, `IN`) reads the index instead of every document. A condition
wrapped in a function, `LOWER(c.email) == @e`, cannot: store the value in
the form you search by, or index that form. [[explain]] shows how each
collection is read: `access_type` is `index_lookup` when a filter is served
by an index (`index_used` names it), `full_scan` when every document is read.
[Indexes](/docs/indexes) describes the index types.
