title: Values and types
summary: The JSON values a query works with (null, booleans, numbers, strings, arrays, objects), how to write and read them, and how they compare.
group: Basics
order: 11

Every value in a query is a JSON value, of one of six types. `null`, `true`
and `false` are keywords and can be written in any case. [[TYPENAME]] names
the type of a value:

```sdbql
RETURN [TYPENAME(null), TYPENAME(true), TYPENAME(6), TYPENAME("six"), TYPENAME([6]), TYPENAME({ six: 6 })]
```

```result
["null", "bool", "number", "string", "array", "object"]
```

There is no date type and no binary type. A date is a string in ISO 8601
form or a number of milliseconds since 1970; ISO strings of one time zone
compare and sort in time order as plain text, and the date functions
([[DATE_ADD]] and its neighbours) take both.

## null and missing fields

A field a document does not have reads as `null`, with no error. Dmitri's
`phone` is stored as `null`; no customer has a `fax`. The two read the same,
and [[HAS]] tells them apart:

```sdbql
FOR c IN customers
  FILTER c._key == "dmitri"
  RETURN { phone: c.phone, fax: c.fax, has_phone: HAS(c, "phone"), has_fax: HAS(c, "fax") }
```

```result
[
  {"fax": null, "has_fax": false, "has_phone": true, "phone": null}
]
```

So `FILTER c.fax == null` matches every customer, and a misspelled field
name is never an error: it is `null` on every row. [[operators]] describes
`??`, which replaces a `null` by another value.

## Integers and floats

A number is an integer or a float, and it stays what it was written or
stored as. `6` and `6.0` are equal, but each comes back in its own form:

```sdbql
RETURN [6, 6.0, 6 == 6.0, 1e3, 7 / 2, 6 / 2, 6.0 / 2, 3 + 3.0]
```

```result
[6, 6.0, true, 1000.0, 3.5, 3, 3.0, 6.0]
```

- Arithmetic on two integers answers an integer when the result is whole
  (`6 / 2`), a float when it is not (`7 / 2`).
- A float among the operands makes the result a float (`6.0 / 2`,
  `3 + 3.0`), and so does an exponent in a literal (`1e3`).
- A stored number keeps the form it was sent in: a price sent as `14.0` is
  returned as `14.0`.

Inside a query nothing tells the two forms apart. They are one value for
`==`, for sorting and for [[UNIQUE]], `TYPENAME` answers `number` for both,
and a whole float turned into text loses its `.0`:

```sdbql
RETURN [UNIQUE([6, 6.0]), TO_STRING(6.0), IS_INTEGER(6.0), TYPENAME(6.0)]
```

```result
[[6], "6", true, "number"]
```

The difference is in the JSON of the answer, where it matters to a client
that reads `6.0` into a float and `6` into an integer.

Integers are 64-bit and signed. Arithmetic that leaves that range answers a
float, and a literal outside it does not parse:

```sdbql
RETURN [9223372036854775807, 9223372036854775807 + 1]
```

```result
[9223372036854775807, 9.223372036854776e+18]
```

```sdbql
RETURN 9223372036854775808
```

```error
Invalid integer number: 9223372036854775808
```

Floats are binary: `0.1 + 0.2` is `0.30000000000000004`. Sums of money are
safer stored as decimal text (`"32.30"`) and added with the decimal
functions ([[DEC_ADD]], [[DEC_SUM]]).

A number literal is digits, an optional fraction and an optional exponent.
`0.5` cannot be written `.5`, and there is no hexadecimal form and no digit
separator. A negative number is the `-` operator in front of a literal.

## Strings

A string is written between double or single quotes. The two are the same
string; choose the one the text does not contain.

```sdbql
RETURN ["it's", 'say "hi"', "say \"hi\"", LENGTH("a\tb"), LENGTH("a\\b"), "\q"]
```

```result
["it's", "say \"hi\"", "say \"hi\"", 3, 3, "q"]
```

| Escape | Stands for |
|---|---|
| `\n` | A line break. |
| `\t` | A tab. |
| `\r` | A carriage return. |
| `\\` | A backslash. |
| `\"`, `\'` | The quote. |

A backslash before any other character is dropped and the character kept,
which is why `"\q"` is `q`. There is no `\u` escape: write the character
itself.

```sdbql
RETURN ["\u00e9", "é", LENGTH("é")]
```

```result
["u00e9", "é", 1]
```

A string can run over several lines; the line breaks are part of it.
[[LENGTH]] counts characters, not bytes.

Strings compare character by character, by code point. Upper case comes
before lower case, and digits are compared as text:

```sdbql
RETURN ["B" < "a", "10" < "9", "Zoe" < "adam", "é" > "z"]
```

```result
[true, true, true, true]
```

`+` joins two strings and nothing else: with a number on one side it is an
addition ([[operators]]). [[CONCAT]] joins values of any type.

## String interpolation

A string that starts with `$` is a template: each `${expression}` in it is
replaced by the value of the expression. Any expression fits: a field, a
calculation, a function call, a bind variable.

```sdbql
FOR c IN customers
  FILTER c.tier == "gold"
  SORT c.name
  RETURN $"${c.name}, ${c.age}, lives in ${UPPER(c.city)}"
```

```result
["Ada Morel, 34, lives in LYON", "Chloé Lefèvre, 29, lives in PARIS"]
```

A string is inserted as it is. A number is written without a trailing
`.0`, `null` as `null`, a boolean as `true` or `false`, an array or an
object as compact JSON:

```sdbql
RETURN $"n=${6.0} f=${1.5} b=${true} z=${null} a=${[1, "x"]} o=${{ k: 1 }}"
```

```result
"n=6 f=1.5 b=true z=null a=[1,\"x\"] o={\"k\":1}"
```

`$$` is a dollar sign, and so is `\$`, which also keeps a `${` from being
read as an expression. The template can use either quote, `$"…"` or `$'…'`,
and the expressions can use the other one:

```sdbql
RETURN $"Total: $$${2 * 4.5} for ${'two'} items"
```

```result
"Total: $9 for two items"
```

The expressions are parsed with the query, not at run time: a value
inserted in a template is never read as query text.

An expression ends at the `}` that closes it, counted without looking at
strings. A `}` inside a string of the expression cuts it short:

```sdbql
RETURN $"${CONCAT("a", "}")}"
```

```error
Unterminated string
```

Compute such a value in a [[let]] first and insert the variable.

## Arrays

An array is a list of values of any types between brackets. A comma may
follow the last element. An element is read by its position, from `0`; a
negative position counts from the end.

```sdbql
LET stock = [14, 0, 7, 21]
RETURN [stock[0], stock[-1], stock[9], stock[-9], LENGTH(stock)]
```

```result
[14, 21, null, null, 4]
```

A position outside the array reads as `null`, and so does a position asked
of a value that is not an array. A fractional position is cut to its whole
part.

A range between the brackets is not a slice:

```sdbql
RETURN [14, 0, 7, 21][1..2]
```

```error
Query execution error: Dynamic field access requires a string or number, got: Array [Number(1), Number(2)]
```

[[SLICE]] takes a part of an array. `+` does not join arrays either:
[[APPEND]] does.

## Array expansion

`[*]` after an array reads something from every element. With a path after
the bracket it answers the array of that field:

```sdbql
FOR o IN orders
  FILTER o._key == "o1"
  RETURN o.items[*].sku
```

```result
[
  ["dune", "foundation", "earthsea", "bookmark"]
]
```

Between the star and the closing bracket, up to three operations may
follow, in this order: `FILTER condition`, `LIMIT [offset,] count`,
`RETURN expression`. `CURRENT`, in upper case, is the element being looked
at.

```sdbql
FOR o IN orders
  FILTER o._key == "o1"
  RETURN {
    books: o.items[* FILTER CURRENT.price > 5].sku,
    first_two: o.items[* LIMIT 2 RETURN UPPER(CURRENT.sku)],
    after_the_first: o.items[* LIMIT 1, 2].sku,
    line_totals: o.items[* RETURN CURRENT.qty * CURRENT.price]
  }
```

```result
[
  {
    "after_the_first": ["foundation", "earthsea"],
    "books": ["dune", "foundation", "earthsea"],
    "first_two": ["DUNE", "FOUNDATION"],
    "line_totals": [12.9, 9.5, 8.9, 1.0]
  }
]
```

The order is fixed. A `FILTER` written after the `LIMIT` is refused:

```sdbql
FOR o IN orders
  FILTER o._key == "o1"
  RETURN o.items[* LIMIT 2 FILTER CURRENT.price > 5]
```

```error
Expected ']' to close the array expansion (after [*, only FILTER, LIMIT and RETURN may follow, in that order), found Filter
```

What follows the closing bracket is read in each element when it is a path
(`.sku`, or `["sku"]` for a key that is not a plain name), and in the array
of results when it is a position:

```sdbql
FOR o IN orders
  FILTER o._key == "o1"
  RETURN [o.items[*].sku[0], o.items[*].sku[-1]]
```

```result
[
  ["dune", "bookmark"]
]
```

A value that is not an array expands to an empty array. Farid's `tags` is
`null`:

```sdbql
FOR c IN customers
  FILTER c._key == "farid"
  RETURN c.tags[*]
```

```result
[
  []
]
```

### Flattening

`[**]` flattens the array by one level before expanding it, and each star
more flattens one level more. The orders of a customer each hold an array
of lines; two stars make one list of them:

```sdbql
RETURN (
  FOR o IN orders
    FILTER o.customer == "ada"
    SORT o._key
    RETURN o.items[*].sku
)[**]
```

```result
["dune", "foundation", "earthsea", "bookmark", "sapiens", "bookmark"]
```

A bare `[*]`, with no path and no operation, flattens one level too: it
answers what `[**]` answers. With an operation in the brackets a single
star does not flatten.

```sdbql
RETURN {
  star: [[1, 2], [3, [4]], 5][*],
  two_stars: [[1, 2], [3, [4]], 5][**],
  three_stars: [[1, 2], [3, [4]], 5][***],
  with_return: [[1, 2], [3, [4]], 5][* RETURN CURRENT]
}
```

```result
{
  "star": [1, 2, 3, [4], 5],
  "three_stars": [1, 2, 3, 4, 5],
  "two_stars": [1, 2, 3, [4], 5],
  "with_return": [[1, 2], [3, [4]], 5]
}
```

For anything longer than a filter and a projection, the array functions
read better: [[FILTER]] and [[MAP]] take an [[lambdas|inline function]], and
[[FLATTEN]] takes a depth.

## Objects

An object is a list of `key: value` pairs between braces. A key is a plain
name, a reserved word, or any text between quotes.

```sdbql
LET name = "Ada"
LET field = "tier"
RETURN { name, age: 34, "postal code": "69002", [field]: "gold", [CONCAT(field, "_since")]: 2023 }
```

```result
{
  "age": 34,
  "name": "Ada",
  "postal code": "69002",
  "tier": "gold",
  "tier_since": 2023
}
```

- `{ name }` is short for `{ name: name }`: the variable gives both the key
  and the value.
- A key between brackets is computed: `[field]` is the value of `field`. A
  computed key that is not a string is turned into text as [[TO_STRING]]
  does.
- A key that is not a plain name needs quotes: `"postal code"`, `"1"`.
  A number without quotes is refused (`Expected field name in object`).
- A comma may follow the last pair.

The keys of an object come back in alphabetical order, upper case first,
whatever the order they were written in. A key written twice keeps its last
value:

```sdbql
RETURN { b: 1, a: 2, a: 3, B: 4 }
```

```result
{"B": 4, "a": 3, "b": 1}
```

## Reading fields

A field is read with a dot, or with brackets around an expression that
gives its name. The brackets take a string, a variable, a
[[bind-variables|bind variable]]:

```sdbql
FOR s IN stores
  FILTER s._key == "lyon"
  LET field = "city"
  RETURN [s.location.lat, s["location"]["lat"], s[field], s.location.zip, s.manager.name]
```

```result
[
  [45.7578, 45.7578, "Lyon", null, null]
]
```

A path that leads nowhere reads as `null` at any depth: `s.location.zip`,
where the last step is missing, and `s.manager.name`, where the first is.
Reading a field of a string, a number or an array is `null` as well. No
form of field access raises an error.

A quoted key that holds a dot reads the field of that exact name when there
is one, and otherwise follows the dots as a path. A key that comes from a
variable or a bind variable is always one name:

```sdbql
LET d = { a: { b: 1 } }
LET k = "a.b"
RETURN [d["a.b"], d[k]]
```

```result
[1, null]
```

## Ranges

`a..b` is the array of the integers from `a` to `b`, both included.

```sdbql
RETURN [1..5, -2..2, 3..3, 5..1, 1.9..4.2]
```

```result
[[1, 2, 3, 4, 5], [-2, -1, 0, 1, 2], [3], [], [1, 2, 3, 4]]
```

A range whose end is below its start is empty: ranges do not count down.
Bounds that are not whole are cut to their whole part. The bounds are
expressions, and `..` binds more loosely than arithmetic, so `1..n + 1`
ends at `n + 1`:

```sdbql
LET n = 3
RETURN [1..n, 1..n + 1, [1..n]]
```

```result
[[1, 2, 3], [1, 2, 3, 4], [[1, 2, 3]]]
```

The last element shows the usual slip: a range is already an array, and
brackets around it make an array of one array.

A range is what `FOR` loops over to repeat something a number of times, or
to insert numbered documents ([[for]]):

```sdbql
FOR i IN 1..3
  RETURN i * i
```

```result
[1, 4, 9]
```

A range holds at most 10,000,000 numbers, in a `FOR` too:

```sdbql
RETURN LENGTH(1..20000000)
```

```error
Query execution error: Range size 19999999 exceeds maximum allowed size of 10000000
```

Both bounds are numbers. Anything else is an error
(`Range start must be a number`). [[RANGE]] builds the same arrays with a
step, counting down included.

## System fields

Every stored document carries five fields the server maintains:

| Field | Holds |
|---|---|
| `_key` | The document's key, unique in its collection. Yours to choose at insert; a UUID is generated when you give none. |
| `_id` | `database:collection/key`. |
| `_rev` | The revision, a new one at every write. |
| `_created_at` | When the document was inserted, as an RFC 3339 string. |
| `_updated_at` | When it was last written. |

```sdbql
FOR c IN customers
  FILTER c._key == "ada"
  RETURN { _key: c._key, _id: c._id, _rev: c._rev, _created_at: c._created_at, _updated_at: c._updated_at }
```

```volatile
[
  {
    "_created_at": "2026-12-05T21:15:46.265956080+00:00",
    "_id": "bookshop:customers/ada",
    "_key": "ada",
    "_rev": "4ed68202-5449-48c8-8f76-bcd448aa60a5",
    "_updated_at": "2026-12-05T21:15:46.265956080+00:00"
  }
]
```

`_id`, `_rev` and the two times are written by the server: values given for
them at insert are replaced. A document of an edge collection also has
`_from` and `_to`, which name two documents as `collection/key`.

`_id` starts with the name of the database, and the references of an edge
do not:

```sdbql
FOR f IN follows
  FILTER f._key == "f1"
  RETURN { _id: f._id, _from: f._from, _to: f._to }
```

```result
[
  {
    "_from": "customers/ada",
    "_id": "bookshop:follows/f1",
    "_to": "customers/ben"
  }
]
```

So an `_id` compared with a `collection/key` text matches nothing. Filter
on `_key`, or read the document with [[DOCUMENT]], which takes
`collection/key`:

```sdbql
FOR c IN customers
  FILTER c._id == "customers/ada"
  RETURN c.name
```

```result
[]
```

## How values compare and sort

Any two values can be compared. Values of different types are ordered by
their type: `null`, then booleans, numbers, strings, arrays, objects. This
is the order [[sort]] uses, and the order of `<` and `>`:

```sdbql
RETURN SORTED([{ a: 1 }, [1, 2], "b", "B", "10", "9", 10, 2.5, -1, true, false, null])
```

```result
[null, false, true, -1, 2.5, 10, "10", "9", "B", "b", [1, 2], {"a": 1}]
```

Within a type:

- `false` is before `true`.
- Numbers are compared by value, integers and floats together.
- Strings are compared by code point (see above).
- Arrays are compared element by element; a shorter array that starts the
  same way comes first.
- Objects are compared by their sorted lists of keys first, then by their
  values.

```sdbql
RETURN [[1, 2] < [1, 3], [1, 2] < [1, 2, 0], [2] > [1, 9, 9], { a: 1 } < { a: 2 }, { a: 9 } < { b: 0 }]
```

```result
[true, true, true, true, true]
```

The consequence to remember: a comparison between a number and a string is
decided by the types, never by the digits. Every string is greater than
every number, so `c.age > "30"` is false on every row and `"5" > 300` is
true. Equality does not convert either: `1 == "1"` is false. [[operators]]
has the detail of `==` and of each comparison.

## Truthiness

Where a condition is expected, any value will do. Four values count as
false: `null`, `false`, `0` and the empty string. Everything else counts as
true, an empty array, an empty object and the string `"0"` included. Here
[[FILTER]] keeps the elements that count as true:

```sdbql
RETURN FILTER([null, false, 0, 0.0, "", "0", " ", [], {}, -1, "false"], v -> v)
```

```result
["0", " ", [], {}, -1, "false"]
```

The same rule decides a [[filter]], `AND`, `OR` and `NOT`, the `? :`
operator, `||`, and the `WHEN` of a `CASE`. To test that an array has
elements, compare its length: `LENGTH(c.tags) > 0`.
