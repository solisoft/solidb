title: Anatomy of a query
summary: A query is a pipeline of clauses over rows, sent as one statement and answered as a list of rows.
group: Basics
order: 10
syntax: [WITH …] [LET …] FOR … [FILTER …] [COLLECT …] [SORT …] [LIMIT …] RETURN …

A query is a pipeline. `FOR` makes rows, each clause after it takes the rows
of the clause before and hands on its own, and `RETURN` says what each
remaining row becomes in the answer.

```sdbql
FOR c IN customers
  FILTER c.country == "FR"
  SORT c.age DESC
  LIMIT 2
  RETURN { name: c.name, age: c.age }
```

```result
[
  {"age": 38, "name": "Farid Haddad"},
  {"age": 34, "name": "Ada Morel"}
]
```

Read it from top to bottom. `FOR c IN customers` makes one row per customer
and names the document `c`. `FILTER` drops the rows that are not French.
`SORT` puts the oldest first. `LIMIT` keeps two rows. `RETURN` builds one
object from each of them. Nothing is read from a clause further down: a
clause sees the variables bound above it, and no others.

The examples of this reference run on a small bookshop:
[the sample data](/docs/sdbql/sample-data) shows every document.

## What each clause does to the rows

| Clause | What it does |
|---|---|
| [[for]] | Makes one row per document of a collection, element of an array, number of a range or row of a subquery. A `FOR` inside a `FOR` makes one row per pair. |
| [[filter]] | Drops the rows for which a condition is not true. |
| [[let]] | Adds a named value to each row. Written before the first `FOR`, it is computed once. |
| [[collect]] | Replaces the rows by one row per group, with counts and aggregates. |
| [[window-functions]] | Compute a value from the neighbours of each row (`OVER`), and filter on it (`QUALIFY`). |
| [[sort]] | Orders the rows. |
| [[limit]] | Keeps a slice of the rows. |
| [[return]] | Says what each row becomes in the answer. `RETURN DISTINCT` removes duplicates. |
| [[joins]] | `JOIN … ON` gives each row the array of its matches in another collection. |
| [[subqueries]] | A query in parentheses is a value: an array of its rows. |
| [[with]] | Names a subquery before the query that reads it. |
| [[set-operations]] | `UNION`, `INTERSECT` and `EXCEPT` combine the answers of two queries. |
| [[sample]] | Keeps a random part of what a `FOR` reads. |
| [[search]] | Keeps the rows a search expression matches, with their score. |
| [[time-travel]] | Reads a versioned collection as it was at an earlier time. |
| [[traversals]], [[shortest-path]], [[match]] | Follow the edges of a graph. |
| [[writes]] | [[insert]], [[update]], [[replace]], [[upsert]] and [[remove]] write one document per row. |
| [[explain]] | `EXPLAIN` in front of a query answers its plan instead of its rows. |

What a clause computes with is an expression: [[values]] describes the
values and their types, [[operators]] what combines them,
[[bind-variables]] how a value comes in from your program, [[lambdas]] the
inline functions some functions take. Every function has a page in the
[function reference](/docs/sdbql/functions).

## The order of the clauses

A query has two parts. The first is the body: `FOR`, `FILTER`, `LET`,
`COLLECT`, `JOIN`, the graph clauses and the write clauses, as many as
needed and in the order the data has to flow. A `FILTER` after a `LET` can
test the value it bound, a `FILTER` after a `COLLECT` tests the groups.

```sdbql
FOR c IN customers
  FILTER c.country != "ES"
  LET spent = SUM(
    FOR o IN orders
      FILTER o.customer == c._key AND o.status != "cancelled"
      RETURN o.total
  )
  FILTER spent > 30
  SORT spent DESC
  LIMIT 3
  RETURN { name: c.name, spent }
```

```result
[
  {"name": "Chloé Lefèvre", "spent": 47.6},
  {"name": "Ada Morel", "spent": 46.4},
  {"name": "Emma Schmidt", "spent": 35.3}
]
```

The second part comes once, in this order: `QUALIFY`, `SORT`, `LIMIT`,
`RETURN`. A body clause written after `SORT` or `LIMIT` does not parse:

```sdbql
FOR c IN customers
  SORT c.age DESC
  FILTER c.country == "FR"
  RETURN c.name
```

```error
Unexpected token: Filter. Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE
```

The message names the token the parser did not expect, as the lexer calls
it, then some of the clauses that could have stood there. Put the `FILTER`
before the `SORT`. To filter what a sort and a limit kept, sort and limit in
a [[subqueries|subquery]] and loop over its rows.

Two things may still follow `LIMIT`: a `LET`, computed for the rows that are
left only, and a write clause, which then acts on those rows in sorted
order ([[writes]]).

```sdbql
FOR c IN customers
  SORT c.age DESC
  LIMIT 2
  LET label = CONCAT(c.name, " (", c.age, ")")
  RETURN label
```

```result
["Dmitri Petrov (52)", "Ben Okafor (41)"]
```

Around this, `EXPLAIN` comes first, then `WITH`, and a set operation follows
the `RETURN` of the query it extends.

## A query ends with RETURN or with a write

A `FOR` with nothing to return and nothing to write is refused:

```sdbql
FOR c IN customers
  FILTER c.tier == "gold"
```

```error
Invalid query: missing RETURN clause or mutation (INSERT/UPDATE/REMOVE)
```

`FOR` itself is optional. A query that is one `RETURN` computes one value,
which is the way to try an expression or a function:

```sdbql
RETURN 1 + 1
```

```result
2
```

## Keywords, names and case

Keywords and function names can be written in any case. Names of
collections, variables and fields cannot: `customers` and `Customers` are
two collections, `c` and `C` two variables.

```sdbql
for c in customers
  filter c.tier == "gold"
  sort c.name
  return upper(c.name)
```

```result
["ADA MOREL", "CHLOÉ LEFÈVRE"]
```

```sdbql
FOR c IN Customers
  RETURN c.name
```

```error
Customers
```

The error for a collection that does not exist is its name, with the type
`CollectionNotFound`. A variable that is not bound says so:

```sdbql
FOR c IN customers
  RETURN C.name
```

```error
Query execution error: Variable 'C' not found
```

A name is made of letters, digits and `_`, and does not start with a digit.
Line breaks and indentation mean nothing: a query can be written on one
line.

These words are reserved. None of them can name a variable:

`AGGREGATE` `AND` `ANY` `AS` `ASC` `CASE` `COLLECT` `CREATE` `DESC` `ELSE`
`END` `FALSE` `FILTER` `FOR` `FULL` `GRAPH` `IN` `INBOUND` `INSERT` `INTO`
`JOIN` `LEFT` `LET` `LIKE` `LIMIT` `MATERIALIZED` `NOT` `NULL` `ON` `OR`
`ORDER` `OUTBOUND` `OUTER` `OVER` `PARTITION` `RECURSIVE` `REFRESH` `REMOVE`
`REPLACE` `RETURN` `RIGHT` `SATISFIES` `SHORTEST_PATH` `SIZE` `SLIDING`
`SORT` `STREAM` `THEN` `TO` `TRUE` `TUMBLING` `UPDATE` `UPSERT` `VIEW`
`WHEN` `WINDOW` `WITH`

```sdbql
LET size = 3
RETURN size
```

```error
Expected variable name after LET
```

Between backticks, any text is a name: a reserved word, or the name of a
collection that holds a dash.

```sdbql
LET `size` = 3
RETURN `size` * 2
```

```result
6
```

A reserved word is an ordinary field name, after a dot and as the key of an
object: `d.order`, `{ to: 1, end: 2 }`. The other words of the language
(`OFFSET`, `QUALIFY`, `ALL`, `SEARCH`, `OPTIONS`…) are read as keywords
only where a clause expects them and are free elsewhere.

## Comments

A comment starts with `--` and runs to the end of the line.

```sdbql
-- gold customers, by name
FOR c IN customers
  FILTER c.tier == "gold" -- the tier is stored in lower case
  SORT c.name
  RETURN c.name
```

```result
["Ada Morel", "Chloé Lefèvre"]
```

There is no other form. `//`, `/* */` and `#` are errors:

```sdbql
RETURN 1 // one
```

```error
Unexpected token in expression: Slash
```

`--` starts a comment wherever it stands outside a string, between two
numbers too. Subtracting a negative number needs a space:

```sdbql
RETURN [
  5 - -1,
  5--1
]
```

```result
[6, 5]
```

The second element is `5`: `--1` is a comment.

## Sending a query

A query is sent to the cursor endpoint of its database, as the `query` field
of a JSON body. Values that come from your program go in `bindVars`, not in
the text ([[bind-variables]]).

```sh
curl -s -u admin:$PASSWORD http://localhost:6745/_api/database/bookshop/cursor \
  -H 'Content-Type: application/json' \
  -d '{"query": "FOR c IN customers FILTER c.age > @min SORT c.name RETURN c.name",
       "bindVars": {"min": 40}}'
```

```json
{"result":["Ben Okafor","Dmitri Petrov"],"count":2,"has_more":false,"cached":false,
 "executionTimeMs":0.066814,"inserted":0,"updated":0,"deleted":0}
```

[API: queries](/docs/api-queries) describes the endpoint: authentication,
batches and cursors, the query cache, the plan of a query. Whatever sends
the query, a client library or your own code, sends the same two things: a
text and its bind variables.

## What comes back

`result` is always a list, one element per row that reached `RETURN`. An
element is whatever the `RETURN` expression made: a string, a number, an
object, an array, `null`. A query that is one `RETURN` answers a list of one
element: `RETURN 1 + 1` answers `[2]`. The pages of this reference show the
value alone in that case, and the list for every query that has a `FOR`.

A query that matches nothing answers an empty list, not an error:

```sdbql
FOR c IN customers
  FILTER c.country == "IT"
  RETURN c.name
```

```result
[]
```

A write without `RETURN` answers an empty list too. What it did is in the
counters `inserted`, `updated` and `deleted`, beside `result`:

```sdbql
FOR c IN customers
  FILTER c.tier == "bronze"
  UPDATE c WITH { reviewed: true } IN customers
```

```result
[]
```

The answer to that statement carries `"inserted":0,"updated":2,"deleted":0`.
To get the documents themselves, end the write with `RETURN NEW` or
`RETURN OLD` ([[writes]]).

A query that fails answers no rows at all. A text that does not parse is a
`400` of type `ParseError`. An error met while running is a `400` of type
`ExecutionError`, and it stops the query, with one exception: an error
raised by one row in a `FILTER` drops that row ([[filter]]).

## One statement per request

A request holds one statement. There is no separator: `;` is not a
character of the language.

```sdbql
RETURN 1; RETURN 2
```

```error
Unexpected character: ;
```

What looks like two statements is often one. A second value is a
[[let]] or a [[subqueries|subquery]], two lists are a
[[set-operations|UNION]], and one statement can hold several write clauses
([[writes]]). Statements that must succeed or fail together go in a
[transaction](/docs/transactions).

Parentheses, subqueries and other nested constructs go 64 levels deep. Past
that the query is refused with `Query nesting too deep (max 64)`.
