title: Bind variables
summary: A bind variable, written @name, stands for a value that is sent beside the query instead of being written in its text.
group: Basics
order: 13
syntax: @name

A bind variable is a placeholder for a value. The query says `@min`; the
request carries the value in `bindVars`, a JSON object with one entry per
variable. The server puts the value where the placeholder stands, as a
value, after the query has been parsed.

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

[API: queries](/docs/api-queries) shows the request body. Every value that
comes from a user, a form, a URL or another program belongs in a bind
variable.

## Why not write the value in the text

Because a value written in the text is read as text of the query. Here is a
name a visitor could type in a search box, sent as a bind variable. It is
compared with the names, and matches none:

```sdbql
FOR c IN customers
  FILTER c.name == @name
  SORT c.name
  RETURN c.name
```

```bind
{"name": "x\" OR 1 == 1 OR \""}
```

```result
[]
```

Pasted between the quotes of the query, the same characters close the
string and add two conditions of their own. The filter now lets every
customer through:

```sdbql
FOR c IN customers
  FILTER c.name == "x" OR 1 == 1 OR ""
  SORT c.name
  LIMIT 3
  RETURN c.name
```

```result
["Ada Morel", "Ben Okafor", "Chloé Lefèvre"]
```

That is an injection, and with a write clause in reach it changes data. A
bind variable cannot do this: its value never passes through the parser.

There are two more reasons. A bound value needs no quoting or escaping,
which matters for text with quotes, for backslashes in a regular
expression, and for arrays and objects. And the server keeps the parsed
form of each query text it has seen: a query whose text stays the same is
parsed once, whatever values it is sent with, while a value pasted into the
text makes a new text at every call.

## What a value can be

Any JSON value: a number, a string, a boolean, `null`, an array, an object.
It arrives with the type it was sent with, an integer as an integer and a
float as a float. The fields of a bound object and the elements of a bound
array are read as those of any value:

```sdbql
RETURN { n: @n, f: @f, s: @s, b: @b, z: @z, first: @list[0], city: @address.city, n_plus_1: @n + 1 }
```

```bind
{"n": 6, "f": 6.0, "s": "six", "b": true, "z": null, "list": [1, 2, 3], "address": {"city": "Lyon"}}
```

```result
{
  "b": true,
  "city": "Lyon",
  "f": 6.0,
  "first": 1,
  "n": 6,
  "n_plus_1": 7,
  "s": "six",
  "z": null
}
```

An array is what `IN` and `FOR` take. An object can be a whole document: a
query that inserts or updates is usually one fixed text and two or three
bind variables.

```sdbql
FOR key IN @keys
  UPDATE key WITH @patch IN customers
  RETURN { name: NEW.name, tier: NEW.tier }
```

```bind
{"keys": ["dmitri", "farid"], "patch": {"tier": "silver"}}
```

```result
[
  {"name": "Dmitri Petrov", "tier": "silver"},
  {"name": "Farid Haddad", "tier": "silver"}
]
```

## Where a bind variable can stand

Wherever a value can: in a [[filter]], a [[let]], a [[return]], the
expressions of a [[sort]], the numbers of a [[limit]] and of a [[sample]],
the source of a [[for]], the documents of a [[writes|write]], the start of
a [[traversals|traversal]], the arguments of a function, an
[[lambdas|inline function]], a [[subqueries|subquery]], a template string.

Between brackets it names a field, which makes the filtered or sorted
field a parameter of the query:

```sdbql
FOR c IN customers
  FILTER c[@field] == @value
  SORT c[@by] DESC
  LIMIT @offset, @count
  RETURN c.name
```

```bind
{"field": "country", "value": "FR", "by": "age", "offset": 0, "count": 2}
```

```result
["Farid Haddad", "Ada Morel"]
```

The brackets are what makes it a field. A bare `SORT @by` sorts by the
string `"age"`, the same for every row, and so does not sort at all:

```sdbql
FOR c IN customers
  SORT @by DESC
  LIMIT 2
  RETURN c.name
```

```bind
{"by": "age"}
```

```result
["Ada Morel", "Ben Okafor"]
```

After a `SORT` key, a bind variable is the direction, `"ASC"` or `"DESC"`
in any case ([[sort]]):

```sdbql
FOR c IN customers
  SORT c.age @direction
  LIMIT 2
  RETURN c.name
```

```bind
{"direction": "DESC"}
```

```result
["Dmitri Petrov", "Ben Okafor"]
```

A bind variable can also be the key of an object, between brackets, and it
is visible inside inline functions and template strings:

```sdbql
RETURN { [@key]: MAP(@items, i -> CONCAT(@prefix, i)), note: $"${LENGTH(@items)} items" }
```

```bind
{"key": "skus", "items": ["dune", "sapiens"], "prefix": "book-"}
```

```result
{"note": "2 items", "skus": ["book-dune", "book-sapiens"]}
```

## What cannot be bound

A bind variable is a value, never a piece of the query's syntax. It cannot
be a collection name, a keyword, an operator, or a field name written after
a dot.

Where `FOR` expects a collection, a bound string is a string: the loop runs
once, over the name itself.

```sdbql
FOR c IN @collection
  RETURN c
```

```bind
{"collection": "customers"}
```

```result
["customers"]
```

There is no `@@collection` form, and a write does not take a bound
collection either:

```sdbql
FOR c IN @@collection
  RETURN c.name
```

```error
Expected bind variable name after '@'
```

```sdbql
INSERT { name: "Gus" } INTO @collection
```

```bind
{"collection": "customers"}
```

```error
Expected collection name after INTO
```

When the collection depends on the request, choose between fixed query
texts in your program, each with its collection written in it. If the name
must be built into the text, check it first against a list of names you
wrote yourself. The functions that take a collection name as an argument
do accept a bind variable, since there it is a value:

```sdbql
RETURN [DOCUMENT(@collection, @key).name, COLLECTION_COUNT(@collection)]
```

```bind
{"collection": "customers", "key": "ada"}
```

```result
["Ada Morel", 6]
```

A field name after a dot is a name, not a value. Use the brackets
shown above:

```sdbql
FOR c IN customers
  FILTER c.@field == "Lyon"
  RETURN c.name
```

```bind
{"field": "city"}
```

```error
Expected field name after '.', found BindVar("field"). If the field name conflicts with a reserved word, use bracket notation: doc["field"].
```

Two more places want a literal: the depth of a graph traversal
(`1..@depth OUTBOUND` does not parse, [[traversals]]) and the values of an
`OPTIONS { … }` object.

## A variable that is not sent

A bind variable with no value in `bindVars` fails the query when it is
read, in a `FILTER` as anywhere else:

```sdbql
FOR c IN customers
  FILTER c.age > @min
  RETURN c.name
```

```error
Query execution error: Bind variable '@min' not found. Did you forget to pass it in bindVars?
```

The check is made when the variable is evaluated, not when the query is
parsed. A variable in a branch that is never taken, or in a loop over no
rows, is not missed:

```sdbql
RETURN [true ? "kept" : @never_read, 1]
```

```result
["kept", 1]
```

The other way round is accepted without a word: an entry of `bindVars`
that the query does not use is ignored.

## Names

A name is made of letters, digits and `_`, and may start with a digit. It
is case-sensitive: `@Min` is not `@min`.

```sdbql
RETURN @Min
```

```bind
{"min": 30}
```

```error
Query execution error: Bind variable '@Min' not found. Did you forget to pass it in bindVars?
```

The name ends at the first other character, so `@page-count` is `@page`
minus `count`. Inside a quoted string `@` is an ordinary character, and
nothing is replaced:

```sdbql
RETURN [@1, @page_2, "@min stays text"]
```

```bind
{"1": "one", "page_2": "two"}
```

```result
["one", "two", "@min stays text"]
```

## The value keeps its type

Nothing is converted on the way in. A number that reaches the server as a
string, as values read from a form or a URL do, is compared as a string:
every string is greater than every number ([[values]]), so no age is above
`"30"`.

```sdbql
FOR c IN customers
  FILTER c.age > @min
  SORT c.name
  RETURN c.name
```

```bind
{"min": "30"}
```

```result
[]
```

A `LIMIT` given a string fails the query:

```sdbql
FOR c IN customers
  SORT c.name
  LIMIT @count
  RETURN c.name
```

```bind
{"count": "2"}
```

```error
Query execution error: LIMIT count must be a whole number of at least 0, not "2"
```

Convert the value in your program before sending it, or in the query with
[[TO_NUMBER]]:

```sdbql
FOR c IN customers
  FILTER c.age > TO_NUMBER(@min)
  SORT c.name
  RETURN c.name
```

```bind
{"min": "30"}
```

```result
["Ada Morel", "Ben Okafor", "Dmitri Petrov", "Farid Haddad"]
```

## With EXPLAIN

[[explain]] plans the query for the values it is given. Send the same
`bindVars` as for the query itself. Without them `EXPLAIN` raises no error
and still answers a plan, but not the plan of your query: a filter that
reads an index when its value is known is planned as a full scan.
