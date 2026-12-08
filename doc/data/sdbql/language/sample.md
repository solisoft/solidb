title: SAMPLE
summary: Keeps a random part of what a FOR reads, as a number of rows or as a percentage.
group: Reading
order: 26
syntax: FOR variable IN source SAMPLE count [PERCENT]

`SAMPLE` is written on a [[for]], right after its source. It draws rows at
random from that source, and the rest of the query sees only the rows that
were drawn. Two customers, not the same ones at every run:

```sdbql
FOR c IN customers
  SAMPLE 2
  RETURN c.name
```

```volatile
["Chloé Lefèvre", "Emma Schmidt"]
```

It works on any source: a collection, an array, a range, a subquery. The
examples below count rows or sort them, so that their answers stay the same
from one run to the next.

## A number of rows

`SAMPLE n` keeps at most `n` rows, all different, each row of the source as
likely to be drawn as any other.

```sdbql
FOR c IN customers
  SAMPLE 4
  COLLECT WITH COUNT INTO drawn
  RETURN drawn
```

```result
[4]
```

The rows that are drawn do not come in the order of the source. When `n` is
at least the size of the source, nothing is drawn: every row is returned, in
the order it was read. `SAMPLE 0` returns nothing.

`n` is a whole number, zero or more. `1.0` counts as 1. A fraction, a
negative number or a text fails the query:

```sdbql
FOR c IN customers
  SAMPLE 1.5
  RETURN c.name
```

```error
Query execution error: SAMPLE count must be a non-negative whole number, got 1.5
```

## A percentage

`SAMPLE p PERCENT` goes through the source and keeps each row with a
probability of `p` in 100, each row decided on its own. The rows that are
kept stay in the order of the source. Their number is not fixed: 50 percent
of six customers is often three, sometimes one, sometimes all six.

```sdbql
FOR c IN customers
  SAMPLE 50 PERCENT
  COLLECT WITH COUNT INTO drawn
  RETURN drawn
```

```volatile
[4]
```

On a small source a low percentage often keeps nothing at all. `0 PERCENT`
keeps nothing, `100 PERCENT` keeps every row. `p` is a number from 0 to 100,
and fractions are allowed (`SAMPLE 0.5 PERCENT`). Outside that range the
query fails:

```sdbql
FOR c IN customers
  SAMPLE 150 PERCENT
  RETURN c.name
```

```error
Query execution error: SAMPLE percent must be a number from 0 to 100, got 150
```

## A size given by the caller

The count and the percentage are expressions. They take a
[[bind-variables|bind variable]], a calculation, or a variable set by a `LET`
written before the loop. They cannot read the loop's own variable, which
does not exist yet.

```sdbql
FOR c IN customers
  SAMPLE @size
  COLLECT WITH COUNT INTO drawn
  RETURN drawn
```

```bind
{"size": 3}
```

```result
[3]
```

## The sample is drawn before FILTER

`SAMPLE` belongs to the `FOR`, and the `FOR` comes first. The rows are drawn
from the whole source, and a [[filter]], a [[sort]] or a [[limit]] written
below sees only those. After `SAMPLE 0` they have nothing to look at. Two
customers are drawn here, and then those of the two who live in France are
kept: none, one or two rows.

```sdbql
FOR c IN customers
  SAMPLE 2
  FILTER c.country == "FR"
  COLLECT WITH COUNT INTO french
  RETURN french
```

```volatile
[2]
```

To draw among the rows that match, the matching rows have to be the source:
filter in a [[subqueries|subquery]] and sample its result. Three customers
live in France, and two of them are always drawn:

```sdbql
FOR c IN (FOR c IN customers FILTER c.country == "FR" RETURN c)
  SAMPLE 2
  COLLECT WITH COUNT INTO french
  RETURN french
```

```result
[2]
```

Writing `SAMPLE` after the `FILTER` is not a way around it. It is a parse
error:

```sdbql
FOR c IN customers
  FILTER c.country == "FR"
  SAMPLE 2
  RETURN c.name
```

```error
Unexpected token: Identifier("SAMPLE"). Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE
```

## In a nested FOR, once per outer row

A `SAMPLE` on an inner loop draws again for every row of the outer loop, and
each time from the whole inner source. Two orders are drawn for each of the
six customers, out of all ten orders, not out of the customer's own:

```sdbql
FOR c IN customers
  FOR o IN orders
    SAMPLE 2
    COLLECT customer = c._key WITH COUNT INTO drawn
    RETURN { customer, drawn }
```

```result
[
  {"customer": "ada", "drawn": 2},
  {"customer": "ben", "drawn": 2},
  {"customer": "chloe", "drawn": 2},
  {"customer": "dmitri", "drawn": 2},
  {"customer": "emma", "drawn": 2},
  {"customer": "farid", "drawn": 2}
]
```

To draw one of each customer's own orders, make those orders the source of
the inner loop:
`FOR o IN (FOR x IN orders FILTER x.customer == c._key RETURN x) SAMPLE 1`.

## Where SAMPLE is written

Directly after the source of the `FOR`. When the loop also carries a
[[time-travel|SYSTEM_TIME or VALID_TIME]] clause, `SAMPLE` comes after it,
and `OPTIONS { … }` comes last:

```sdbql
FOR p IN prices SYSTEM_TIME AS OF NOW() SAMPLE 2
  COLLECT WITH COUNT INTO drawn
  RETURN drawn
```

```result
[2]
```

The loop of a [[writes|write]] can be sampled too:
`FOR d IN logs SAMPLE 100 REMOVE d IN logs` removes a hundred documents
picked at random.

## The whole source is read

A sample is not a shortcut. The server reads every row of the source, then
draws: `SAMPLE 10` on a million documents reads the million. What gets
smaller is the work of the clauses that follow, since they see ten rows.

A sampled loop is read as a plain scan, without an index, and the query's
answer is never kept in the query cache. [[explain]] repeats these rules in
its `warnings` when the query has a `SAMPLE`.

## The draw cannot be repeated

The draw uses the server's random generator. There is no seed: the same
query run twice gives two samples, and a query cannot ask for the one it had
before. Do not write a test that expects given rows, or a given order, from
a `SAMPLE`. Count the rows, or use the two cases that are fixed: a count at
least as large as the source returns everything, and `SAMPLE 0` nothing.

## Other ways to pick rows at random

- `SORT RAND() LIMIT n` gives `n` random rows as well, and can come after a
  `FILTER`. It draws a number for every row and sorts on it. See [[sort]].
- The function [[SAMPLE]] is another thing with the same name:
  `SAMPLE("customers", 2)` returns an array of two documents drawn from a
  collection, to be used inside an expression.
