title: SEARCH
summary: Keeps the rows whose expression is true or scores above zero, and remembers the score of each.
group: Reading
order: 27
syntax: SEARCH expression
keep: true

`SEARCH` is a [[filter]] that keeps a score. It evaluates `expression` for
each row: a row is kept when the result is `true` or a number above zero,
and that number is remembered as the row's score. `SEARCH_SCORE()` reads it
back in the clauses that follow, to sort the best matches first.

```sdbql
FOR b IN books
  SEARCH BM25(b.description, "empire history")
  SORT SEARCH_SCORE() DESC
  RETURN { title: b.title, score: ROUND(SEARCH_SCORE(), 3) }
```

```result
[
  {"score": 2.583, "title": "SPQR"},
  {"score": 1.263, "title": "Sapiens"},
  {"score": 1.237, "title": "Foundation"}
]
```

[[BM25]] gives each description a relevance score for the words `empire`
and `history`. The five books that mention neither score 0 and are
dropped; the one that mentions both comes first.

## What keeps a row, and what its score is {#score}

| The expression gives | The row is | Its score |
|---|---|---|
| `true` | kept | 1 |
| a number above zero | kept | the number |
| `0`, a negative number, `false`, `null`, `""` | dropped | |
| any other text, an array, an object | kept | 1 |

A condition is a valid search expression. Every match then scores 1:

```sdbql
FOR b IN books
  SEARCH PHRASE(b.description, "galactic empire")
  RETURN { title: b.title, score: SEARCH_SCORE() }
```

```result
[
  {"score": 1.0, "title": "Foundation"}
]
```

So is any arithmetic. Here the score is the number of copies in stock above
ten, and the books with ten or fewer drop out:

```sdbql
FOR b IN books
  SEARCH b.stock - 10
  SORT SEARCH_SCORE() DESC
  RETURN { title: b.title, stock: b.stock, score: SEARCH_SCORE() }
```

```result
[
  {"score": 11.0, "stock": 21, "title": "The Hobbit"},
  {"score": 4.0, "stock": 14, "title": "Dune"}
]
```

## Building a score {#building}

Three functions are made for search expressions. Each has its own page:

- [[BM25]] scores a text field against the words of a query;
- [[PHRASE]] is true when the words appear in the field side by side, in
  that order;
- [[BOOST]] multiplies a score, or gives a condition a score of its own:
  `BOOST(condition, 3)` is 3 when the condition is true and 0 when it is
  not.

Scores are numbers: add them to reward a row for each thing it matches.

```sdbql
FOR b IN books
  SEARCH BOOST(PHRASE(b.description, "empire"), 2) + BOOST(b.genre == "history", 3)
  SORT SEARCH_SCORE() DESC, b.title
  RETURN { title: b.title, genre: b.genre, score: SEARCH_SCORE() }
```

```result
[
  {"genre": "history", "score": 5.0, "title": "SPQR"},
  {"genre": "history", "score": 3.0, "title": "Sapiens"},
  {"genre": "science fiction", "score": 2.0, "title": "Foundation"}
]
```

## AND and OR turn the score into true or false {#and-or}

`AND` and `OR` return `true` or `false`, whatever they are given. Joining a
score to a condition with one of them keeps the right rows and loses the
ranking: every row scores 1.

```sdbql
FOR b IN books
  SEARCH BM25(b.description, "empire history") AND b.year > 1960
  SORT SEARCH_SCORE() DESC, b.title
  RETURN { title: b.title, score: SEARCH_SCORE() }
```

```result
[
  {"score": 1.0, "title": "SPQR"},
  {"score": 1.0, "title": "Sapiens"}
]
```

Write the condition as a `FILTER` and leave the score alone:

```sdbql
FOR b IN books
  FILTER b.year > 1960
  SEARCH BM25(b.description, "empire history")
  SORT SEARCH_SCORE() DESC
  RETURN { title: b.title, score: ROUND(SEARCH_SCORE(), 3) }
```

```result
[
  {"score": 2.583, "title": "SPQR"},
  {"score": 1.263, "title": "Sapiens"}
]
```

## Reading the score {#search-score}

[[SEARCH_SCORE]] takes no argument and returns the score of the current
row. It can be read anywhere after the `SEARCH`: in [[sort]], [[return]],
[[let]], and in the aggregates of a [[collect]].

```sdbql
FOR b IN books
  SEARCH BM25(b.description, "empire history")
  COLLECT genre = b.genre AGGREGATE best = MAX(SEARCH_SCORE())
  SORT best DESC
  RETURN { genre, best: ROUND(best, 3) }
```

```result
[
  {"best": 2.583, "genre": "history"},
  {"best": 1.237, "genre": "science fiction"}
]
```

In a query that has no `SEARCH`, the score is 0:

```sdbql
FOR b IN books
  SORT b.title
  LIMIT 2
  RETURN { title: b.title, score: SEARCH_SCORE() }
```

```result
[
  {"score": 0.0, "title": "A Wizard of Earthsea"},
  {"score": 0.0, "title": "Cosmos"}
]
```

A second `SEARCH` filters again and replaces the score. The rows below
pass both tests, and carry the score of the last one:

```sdbql
FOR b IN books
  SEARCH BM25(b.description, "empire")
  SEARCH PHRASE(b.description, "ancient Rome")
  RETURN { title: b.title, score: SEARCH_SCORE() }
```

```result
[
  {"score": 1.0, "title": "SPQR"}
]
```

## An error fails the query {#errors}

A `FILTER` whose condition fails on a row drops the row and carries on.
`SEARCH` does not: the first row that raises an error stops the query.
`UPPER` takes text, and `b.year` is a number:

```sdbql
FOR b IN books
  SEARCH UPPER(b.year) == "1965"
  RETURN b.title
```

```error
Query execution error: UPPER: argument 1 must be a string
```

## Where SEARCH can be written {#where}

After a `FOR`, a `LET`, a `FILTER` or a `COLLECT`, as many times as needed.
Not after `SORT` or `LIMIT`:

```sdbql
FOR b IN books
  SORT b.year
  SEARCH PHRASE(b.description, "empire")
  RETURN b.title
```

```error
Unexpected token: Identifier("SEARCH"). Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE
```

The source does not have to be a collection: `SEARCH` scores the rows of
any `FOR`, an array or a [[subqueries|subquery]] included.

## Search views {#views}

[[CREATE_VIEW]] gives a collection a second name to search under:

```sdbql
RETURN CREATE_VIEW("catalog", { collection: "books", fields: ["title", "description"] })
```

```result
{
  "analyzer": "identity",
  "collection": "books",
  "fields": ["title", "description"],
  "name": "catalog",
  "type": "search"
}
```

A `FOR` reads the view like a collection:

```sdbql
FOR d IN catalog
  SEARCH PHRASE(d.description, "desert planet")
  RETURN { title: d.title, score: SEARCH_SCORE() }
```

```result
[
  {"score": 1.0, "title": "Dune"}
]
```

A search view is an alias, not a copy and not an index. `fields` and
`analyzer` are recorded with the view and change nothing in what a query
reads: the rows are the whole documents of the collection. This view lists
two fields, and `year` is there all the same:

```sdbql
FOR d IN catalog
  FILTER d.year < 1960
  SORT d.year
  RETURN { title: d.title, year: d.year }
```

```result
[
  {"title": "The Hobbit", "year": 1937},
  {"title": "Foundation", "year": 1951}
]
```

A view cannot be written to, and when a collection has the same name as a
view, `FOR` reads the collection.

## SEARCH does not read the full-text index {#index}

`books` has a full-text index on `description`. `SEARCH` does not use it:
the expression is evaluated on every row the `FOR` yields, and [[explain]]
reports a full scan. That is fine on a small collection, or on rows
narrowed first: a `FILTER` on an indexed field written before the `SEARCH`
reads its index, while the same `FILTER` written after it does not.

The functions [[FULLTEXT]] and [[SEARCH_INDEX]] are the ones that read the
index. They are not clauses: each returns an array of hits, best first,
that a `FOR` iterates. A hit holds the document in `doc` and its `score`.

```sdbql
FOR hit IN FULLTEXT("books", "description", "empire")
  RETURN { title: hit.doc.title, score: ROUND(hit.score, 3) }
```

```result
[
  {"score": 1.292, "title": "SPQR"},
  {"score": 1.237, "title": "Foundation"}
]
```

The scores are the ones [[BM25]] gives in a `SEARCH` over the same field:

```sdbql
FOR b IN books
  SEARCH BM25(b.description, "empire")
  SORT SEARCH_SCORE() DESC
  RETURN { title: b.title, score: ROUND(SEARCH_SCORE(), 3) }
```

```result
[
  {"score": 1.292, "title": "SPQR"},
  {"score": 1.237, "title": "Foundation"}
]
```

Use the functions to find documents in a large collection, and `SEARCH` to
score rows with an expression of your own: several fields, a boost for a
genre, a condition mixed in. [Indexes](/docs/indexes) describes the
full-text index, and [Hybrid search](/docs/hybrid-search) combines it with
vector search.
