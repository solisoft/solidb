title: Operators
summary: Every operator of the language, group by group, and the order in which they are applied.
group: Basics
order: 12

An operator combines one or two values into a new one. They can be written
wherever a value is expected: in a `FILTER`, a `LET`, a `SORT`, a `RETURN`,
the argument of a function.

| Group | Operators |
|---|---|
| [Equality](#equality) | `==` `!=` |
| [Ordering](#ordering) | `<` `<=` `>` `>=` |
| [Membership](#in) | `IN` `NOT IN` |
| [Patterns](#like) | `LIKE` `NOT LIKE` |
| [Regular expressions](#regex) | `=~` `!~` |
| [Approximate text](#fuzzy) | `~=` (edit distance), `~` (trigrams) |
| [Three-way comparison](#spaceship) | `<=>` |
| [Logic](#logic) | `AND` `OR` `NOT`, also written `&&` and `!` |
| [Defaults](#logical-or) | `\|\|` (first truthy value), `??` (first value that is not null) |
| [Field access](#optional-chaining) | `.` `?.` `[ ]` |
| [Arithmetic](#arithmetic) | `+` `-` `*` `/` `%` |
| [Bits](#bitwise) | `&` `\|` `^` `~` `<<` `>>` |
| [Conditions](#ternary) | `? :`, `CASE WHEN` |
| [Pipeline](#pipeline) | `\|>` |
| [Arrays](#array-comparison) | `ANY` `ALL` `NONE` `AT LEAST (n)` before a comparison; `ANY … SATISFIES`, `NONE … SATISFIES` |
| [Ranges](/docs/sdbql/values#ranges) | `..` |

[Precedence](#precedence), at the end of the page, says which operator is
applied first when two of them meet without parentheses.

## Equality: `==` and `!=` {#equality}

`==` is true when the two sides are the same value. Nothing is converted: a
number never equals a string. Numbers are compared by value, so an integer
equals the float of the same value. Arrays and objects are compared in
depth, and the order of an object's keys does not count.

```sdbql
RETURN [1 == 1.0, 1 == "1", "a" == "A", null == false, [1, 2] == [1, 2], { a: 1, b: 2 } == { b: 2, a: 1 }]
```

```result
[true, false, false, false, true, true]
```

A field that a document does not have reads as `null`, so `c.fax == null`
is true both for a `null` and for no field at all ([[values]]). There is no
`IS NULL`: compare with `null`.

A single `=` is not a comparison. It belongs to [[let]] and to the group
variables of [[collect]], and is an error in an expression. `<>` and `===`
do not exist.

## Ordering: `<` `<=` `>` `>=` {#ordering}

```sdbql
FOR b IN books
  FILTER b.year >= 1960 AND b.year < 1980
  SORT b.year
  RETURN { title: b.title, year: b.year }
```

```result
[
  {"title": "Dune", "year": 1965},
  {"title": "A Wizard of Earthsea", "year": 1968},
  {"title": "The Selfish Gene", "year": 1976}
]
```

Numbers are compared by value and strings as text, character by character:
`"10" < "9"` is true. Two values of different types are compared by their
types, in the order `null`, booleans, numbers, strings, arrays, objects:
every string is greater than every number. [[values]] shows the whole
order.

There is no `BETWEEN`: write the two comparisons. They cannot be chained
either. `3 > 2 > 1` is read from the left, as `(3 > 2) > 1`, which compares
`true` with `1`:

```sdbql
RETURN [3 > 2 > 1, 3 > 2 AND 2 > 1]
```

```result
[false, true]
```

## Membership: `IN` and `NOT IN` {#in}

`value IN array` is true when the array holds an element equal to the
value, by the rules of `==`.

```sdbql
FOR c IN customers
  FILTER c.tier IN ["gold", "silver"] AND c.country NOT IN ["DE"]
  SORT c.name
  RETURN c.name
```

```result
["Ada Morel", "Chloé Lefèvre"]
```

The array can be on either side of the data: a field tested against a list,
or a wanted value tested against an array field (`"vip" IN c.tags`). It can
be a [[bind-variables|bind variable]], a range, or a
[[subqueries|subquery]]:

```sdbql
FOR c IN customers
  FILTER c._key IN (FOR o IN orders FILTER o.total > 30 RETURN o.customer)
  SORT c.name
  RETURN c.name
```

```result
["Ada Morel", "Chloé Lefèvre"]
```

What is on the right decides the test. An object is asked for a key of
that name. Anything else, a string included, holds nothing: `IN` is false
and `NOT IN` is true.

```sdbql
RETURN ["name" IN { name: "Ada" }, "a" IN "abc", 2 IN [2.0], 2 IN null, 2 NOT IN null, 35 IN 30..40]
```

```result
[true, false, true, false, true, true]
```

`"a" IN "abc"` is false: `IN` is not a substring test. [[CONTAINS]] is.
And since `NOT IN null` is true, `FILTER "vip" NOT IN c.tags` keeps the
customers whose `tags` is `null` or missing.

## Patterns: `LIKE` {#like}

`text LIKE pattern` matches the whole text against a pattern in which `%`
stands for any run of characters, none included, and `_` for exactly one.

```sdbql
FOR c IN customers
  FILTER c.email LIKE "%@example.org"
  SORT c.name
  RETURN c.name
```

```result
["Ben Okafor", "Emma Schmidt"]
```

```sdbql
RETURN ["Ada Morel" LIKE "Ada%", "Ada Morel" LIKE "ada%", "Ada" LIKE "A_a", "Ada" LIKE "A_", "50%" LIKE "50\\%", null LIKE "%", null NOT LIKE "%"]
```

```result
[true, false, true, false, true, false, true]
```

- The match is case-sensitive. The function form takes a third argument
  that makes it case-insensitive: `LIKE(c.name, "ada%", true)`
  ([[LIKE]]).
- `\%` and `\_` are the two characters themselves. In a quoted string the
  backslash is written twice, as in `"50\\%"`.
- A value that is not a string matches no pattern. `NOT LIKE` is the exact
  opposite, so it is true for `null`: `c.email NOT LIKE "%@example.org"`
  keeps Farid, who has no email.

## Regular expressions: `=~` and `!~` {#regex}

`text =~ pattern` is true when the regular expression finds a match
somewhere in the text. Anchor it with `^` and `$` to match from the start
or to the end. `!~` is the opposite.

```sdbql
FOR c IN customers
  FILTER c.email =~ "@example\\.(com|net)$"
  SORT c.name
  RETURN c.email
```

```result
["ada@example.com", "chloe@example.com", "dmitri@example.net"]
```

```sdbql
RETURN ["Ada" =~ "d", "Ada" =~ "^d", "Ada" =~ "ada", "Ada" =~ "(?i)ada", "Ada" !~ "x", null =~ ".*", 5 =~ "5"]
```

```result
[true, false, false, true, true, false, false]
```

The match is case-sensitive unless the pattern starts with `(?i)`. A value
that is not a string never matches.

Two things go wrong silently. The first is the backslash: a quoted string
keeps a backslash only when it is doubled, so `"^\+49"` reaches the regex
engine as `^+49` and matches nothing. Write `"^\\+49"`, or send the pattern
as a bind variable, which is not a quoted string:

```sdbql
FOR c IN customers
  FILTER c.phone =~ @pattern
  SORT c.name
  RETURN c.name
```

```bind
{"pattern": "^\\+49"}
```

```result
["Ben Okafor", "Emma Schmidt"]
```

The second is a pattern that is not a valid regular expression. It is an
error:

```sdbql
RETURN "Ada" =~ "("
```

```error
Query execution error: Invalid regex pattern: regex parse error:
    (
    ^
error: unclosed group
```

In a `FILTER` that error belongs to each row, and a `FILTER` drops the rows
that raise one ([[filter]]): the query answers an empty list. Try the
pattern in a `RETURN` first. [[REGEX_TEST]], [[REGEX_REPLACE]] and
[[REGEX_MATCHES]] are the functions.

## Fuzzy match: `~=` {#fuzzy}

`a ~= b` is true when the two strings are at most two edits apart: two
characters added, removed or replaced (the Levenshtein distance). It is
meant for typing mistakes.

```sdbql
FOR c IN customers
  FILTER c.city ~= "Berlni"
  SORT c.name
  RETURN c.name
```

```result
["Ben Okafor", "Emma Schmidt"]
```

```sdbql
RETURN ["Berlin" ~= "Berlni", "Berlin" ~= "berlin", "Berlin" ~= "Bern", "Berlin" ~= "Bremen", "ab" ~= "xy", null ~= "jo"]
```

```result
[true, true, true, false, true, false]
```

A difference of case is an edit. The limit of two is fixed and does not
depend on the length, so any two strings of one or two characters match:
`"ab" ~= "xy"` is true. For another limit, compare [[LEVENSHTEIN]] with a
number. A side that is not a string gives false. No index serves `~=`:
every row is compared.

## Trigram match: `~` {#trigram}

Between two values, `a ~ b` is true when the two texts share enough of
their three-character sequences: a similarity of 0.45 or more, where 1 is
the same text. It tolerates a typing mistake and a change in word order,
not a change of case.

```sdbql
FOR b IN books
  FILTER b.title ~ "The Hobit"
  RETURN b.title
```

```result
["The Hobbit"]
```

```sdbql
RETURN ["The Hobbit" ~ "The Hobit", "The Hobbit" ~ "the hobit", "The Hobbit" ~ "Hobbit, The", "The Hobbit" ~ "Dune"]
```

```result
[true, false, true, false]
```

The comparison is on characters. It knows nothing of meaning: for a search
by meaning, see [vector search](/docs/vector-search). A value that is not a
string is compared as its JSON text.

In front of a value, `~` is a different operator, the [bitwise
NOT](#bitwise).

## Three-way comparison: `<=>` {#spaceship}

`a <=> b` answers `-1`, `0` or `1`: `a` is before, equal to or after `b`,
in the order [[sort]] uses.

```sdbql
RETURN [3 <=> 5, 5 <=> 5, 7 <=> 5, "a" <=> "b", null <=> 0]
```

```result
[-1, 0, 1, -1, -1]
```

Between two arrays of numbers it answers something else: their cosine
distance, `0` for the same direction, `1` for a right angle, `2` for
opposite directions. An object with a `vector` field counts as that array.

```sdbql
RETURN [[1, 0] <=> [1, 0], [1, 0] <=> [0, 1], [1, 0] <=> [-1, 0], [1, 0] <=> [1, 0, 0]]
```

```result
[0.0, 1.0, 2.0, 1.0]
```

Two arrays of different lengths are at distance `1`. That makes `<=>` a
way to sort by similarity to a vector:

```sdbql
FOR b IN books
  SORT b.embedding <=> @q
  LIMIT 3
  RETURN { title: b.title, distance: ROUND(b.embedding <=> @q, 3) }
```

```bind
{"q": [0.9, 0.2, 0.1, 0.3]}
```

```result
[
  {"distance": 0.0, "title": "Dune"},
  {"distance": 0.031, "title": "Foundation"},
  {"distance": 0.298, "title": "Cosmos"}
]
```

This compares every document. A search served by a vector index is
described in [vector search](/docs/vector-search).

## Logic: `AND`, `OR`, `NOT` {#logic}

`AND` is true when both sides are, `OR` when one is, `NOT` when its operand
is not. `&&` is another spelling of `AND` and `!` of `NOT`.

```sdbql
FOR b IN books
  FILTER b.genre == "fantasy" AND (b.pages < 300 OR b.year > 2010)
  SORT b.title
  RETURN b.title
```

```result
["A Wizard of Earthsea"]
```

The operands do not have to be booleans: each is read by its truthiness
(`null`, `false`, `0` and `""` are false, [[values]]). The result always
is a boolean, `true` or `false`, never one of the operands:

```sdbql
RETURN [1 AND 2, 0 OR "x", null OR "x", NOT 0, !"text", 1 && 2]
```

```result
[true, true, true, true, false, true]
```

The right side is evaluated only when the left side has not settled the
answer. Here [[UPPER]] would fail on a number, and is never called:

```sdbql
RETURN [true OR UPPER(1), false AND UPPER(1)]
```

```result
[true, false]
```

`AND` is applied before `OR`, and `NOT` before any comparison, which is the
most common mistake with it: see [Precedence](#precedence).

## Defaults: `||` returns a value {#logical-or}

`a || b` answers `a` when `a` is truthy, and `b` otherwise. Unlike `OR`, it
answers one of its operands, not a boolean. It is the operator for a
fallback that should also replace `0`, `""` and `false`.

```sdbql
FOR b IN books
  FILTER b.genre == "science fiction"
  SORT b.title
  RETURN { title: b.title, with_or: b.stock || "sold out", with_coalesce: b.stock ?? "sold out" }
```

```result
[
  {"title": "Dune", "with_coalesce": 14, "with_or": 14},
  {"title": "Foundation", "with_coalesce": 0, "with_or": "sold out"}
]
```

The stock of Foundation is `0`. `||` replaces it, `??` keeps it. The three
operators side by side:

```sdbql
RETURN {
  "OR": [null OR "x", 0 OR "x", "a" OR "x"],
  "||": [null || "x", 0 || "x", "a" || "x"],
  "??": [null ?? "x", 0 ?? "x", "a" ?? "x"]
}
```

```result
{"??": ["x", 0, "a"], "OR": [true, true, true], "||": ["x", "x", "a"]}
```

`&&` is not the counterpart of `||`: it is `AND`, and answers a boolean.
`b` is not evaluated when `a` is truthy.

## Null coalescing: `??` {#null-coalescing}

`a ?? b` answers `a` unless it is `null`, and `b` then. Only `null`, which
includes a missing field, calls for the fallback: `0`, `""` and `false`
pass through. Several can be chained, and the first value that is not
`null` wins.

```sdbql
FOR c IN customers
  FILTER c.country IN ["FR", "ES"]
  SORT c.name
  RETURN { name: c.name, contact: c.email ?? c.phone ?? "none", tags: LENGTH(c.tags ?? []) }
```

```result
[
  {"contact": "ada@example.com", "name": "Ada Morel", "tags": 2},
  {"contact": "chloe@example.com", "name": "Chloé Lefèvre", "tags": 1},
  {"contact": "dmitri@example.net", "name": "Dmitri Petrov", "tags": 0},
  {"contact": "+33 1 44 55 66 77", "name": "Farid Haddad", "tags": 0}
]
```

`c.tags ?? []` is the usual guard in front of a function that wants an
array: Farid's `tags` is `null`. The right side is evaluated only when it
is needed.

[[COALESCE]] is the same thing as a function, and stops at the first value
that is not `null` in the same way. [[COALESCE_EMPTY]] also passes over
empty strings and empty arrays, but evaluates all of its arguments.
[[NULLIF]] goes the other way and turns a chosen value into `null`, and
[[TRY]] answers a fallback when an expression raises an error.

`??` and `||` are applied after almost every other operator, comparisons
included, so a fallback written without parentheses swallows what follows
it: `c.nickname ?? c.name == "Ada"` is `c.nickname ?? (c.name == "Ada")`.

```sdbql
RETURN [5 ?? 0 > 3, (5 ?? 0) > 3]
```

```result
[5, true]
```

## Field access: `.`, `?.` and `[ ]` {#optional-chaining}

`a.b` reads the field `b` of `a`, and `a["b"]` does the same with the name
as a value ([[values]]). `a?.b` is optional chaining: `null` when `a` is
`null` or is not an object.

In SDBQL the plain dot already behaves that way. A path that leads nowhere
is `null` at any depth and never an error, so the two forms read the same
value:

```sdbql
FOR s IN stores
  FILTER s._key == "lyon"
  RETURN [s.location?.lat, s.manager?.name, s.manager.name, s.manager?.name ?? "nobody"]
```

```result
[
  [45.7578, null, null, "nobody"]
]
```

Use `?.` to say that a field may be missing; it changes nothing in the
answer. It takes a name only: `a?.["b"]` is a parse error. Pair either form
with `??` to give the missing value a default.

## Arithmetic: `+` `-` `*` `/` `%` {#arithmetic}

```sdbql
FOR b IN books
  FILTER b.genre == "history"
  SORT b.title
  RETURN { title: b.title, stock_value: b.price * b.stock, decade: b.year - b.year % 10 }
```

```result
[
  {"decade": 2010, "stock_value": 49.5, "title": "SPQR"},
  {"decade": 2010, "stock_value": 126.0, "title": "Sapiens"}
]
```

Two integers give an integer when the result is whole and a float when it
is not; a float on either side gives a float ([[values]]). `%` is the
remainder of the division. It takes the sign of its left side and works on
floats too. A division or a remainder by zero is `null`, not an error:

```sdbql
RETURN [7 / 2, 6 / 2, 7 % 3, -7 % 3, 7.5 % 2, 1 / 0, 7 % 0]
```

```result
[3.5, 3, 1, -1, 1.5, null, null]
```

An operand that is not a number is turned into one, and that never fails:
`null` and `false` are `0`, `true` is `1`, a string that reads as a number
is that number, any other string is `0`, an array of one element is that
element, any other array and any object are `0`. One exception: `+` between
two strings joins them.

```sdbql
RETURN ["a" + "b", "a" + 1, "3" * "4", "1.5" + 1, null + 1, true + 1, [5] + 1, [1, 2] + [3]]
```

```result
["ab", 1, 12, 2.5, 1, 2, 6, 3]
```

So `+` does not build text from a string and a number (`"a" + 1` is `1`),
and does not join arrays (`[1, 2] + [3]` is `3`). [[CONCAT]] joins values
as text and [[APPEND]] joins arrays. Where a wrong type should be an error
and not a silent `0`, check it first with [[TYPENAME]].

`-` in front of a value negates it. There is no `+` in front of a value and
no power operator: use [[POW]]. Two minus signs in a row start a comment:
`5--1` is `5` ([[queries]]).

## Bits: `&` `|` `^` `~` `<<` `>>` {#bitwise}

`&` is the bitwise AND of two integers, `|` the OR, `^` the exclusive OR,
and `~` in front of an integer inverts its bits. They are what reads and
writes flags packed in one number:

```sdbql
LET flags = 5
RETURN {
  read: (flags & 1) != 0,
  write: (flags & 2) != 0,
  with_write: flags | 2,
  without_read: flags & ~1,
  toggled: flags ^ 1
}
```

```result
{
  "read": true,
  "toggled": 4,
  "with_write": 7,
  "without_read": 4,
  "write": false
}
```

`<<` and `>>` shift the bits left and right. `>>` keeps the sign.

```sdbql
RETURN [1 << 3, 16 >> 2, -16 >> 2, 1 << 64, 1 << -1, 6.5 & 3]
```

```result
[8, 4, -4, null, null, null]
```

The operands are 64-bit integers. A float is accepted when it is whole. A
number with a fraction, a shift by a negative amount and a shift by 64 bits
or more give `null`. A value that is not a number is an error:

```sdbql
RETURN "a" & 1
```

```error
Query execution error: Cannot bitwise AND non-numbers
```

The parentheses in `(flags & 1) != 0` are needed: the bitwise operators are
applied after the comparisons ([Precedence](#precedence)).

## The conditional operator: `? :` {#ternary}

`condition ? a : b` answers `a` when the condition is truthy and `b`
otherwise. Only the chosen side is evaluated.

```sdbql
FOR b IN books
  SORT b.title
  LIMIT 4
  RETURN { title: b.title, availability: b.stock > 0 ? "in stock" : "sold out" }
```

```result
[
  {"availability": "in stock", "title": "A Wizard of Earthsea"},
  {"availability": "in stock", "title": "Cosmos"},
  {"availability": "in stock", "title": "Dune"},
  {"availability": "sold out", "title": "Foundation"}
]
```

A second condition can stand in the last position, and reads as a chain of
tests:

```sdbql
FOR c IN customers
  SORT c.name
  LIMIT 3
  RETURN { name: c.name, band: c.age < 30 ? "under 30" : c.age < 40 ? "thirties" : "40 and over" }
```

```result
[
  {"band": "thirties", "name": "Ada Morel"},
  {"band": "40 and over", "name": "Ben Okafor"},
  {"band": "under 30", "name": "Chloé Lefèvre"}
]
```

Both branches are required: there is no `a ?: b`. For "the value or a
default", use `||` or `??`. [[IF]] is the same test as a function.

## CASE WHEN {#case-when}

`CASE` picks one result among several. The searched form tests conditions
in order and answers the result of the first one that is truthy:

```sdbql
FOR b IN books
  SORT b.price DESC
  LIMIT 4
  RETURN {
    title: b.title,
    band: CASE
      WHEN b.price >= 14 THEN "premium"
      WHEN b.price >= 10 THEN "standard"
      ELSE "budget"
    END
  }
```

```result
[
  {"band": "premium", "title": "SPQR"},
  {"band": "premium", "title": "Sapiens"},
  {"band": "standard", "title": "Dune"},
  {"band": "standard", "title": "Cosmos"}
]
```

The simple form names a value once and compares it with each `WHEN`:

```sdbql
FOR o IN orders
  SORT o.placed_at
  LIMIT 4
  RETURN {
    order: o._key,
    label: CASE o.status
      WHEN "paid" THEN "Paid"
      WHEN "shipped" THEN "On its way"
      ELSE "Not yet"
    END
  }
```

```result
[
  {"label": "Paid", "order": "o1"},
  {"label": "Paid", "order": "o3"},
  {"label": "Not yet", "order": "o4"},
  {"label": "On its way", "order": "o2"}
]
```

- The first `WHEN` that matches wins; the ones after it are not evaluated.
- Without `ELSE`, a `CASE` in which nothing matches is `null`.
- The simple form compares as `==` does: `3.0` matches `3`, `null` matches
  `null`, `"3"` does not match `3`.
- `END` is required, and at least one `WHEN`.

```sdbql
RETURN [CASE 4 WHEN 1 THEN "one" END, CASE 3.0 WHEN 3 THEN "three" END, CASE null WHEN null THEN "null" END]
```

```result
[null, "three", "null"]
```

A `CASE` is an expression like any other. In a [[let]] it gives a name to
the result, which a `FILTER` or a `SORT` can then use. Here it sorts the
orders by an order of statuses that is not the alphabet's:

```sdbql
FOR o IN orders
  LET rank = CASE o.status WHEN "pending" THEN 1 WHEN "paid" THEN 2 WHEN "shipped" THEN 3 ELSE 4 END
  SORT rank, o._key
  LIMIT 3
  RETURN { order: o._key, status: o.status }
```

```result
[
  {"order": "o6", "status": "pending"},
  {"order": "o1", "status": "paid"},
  {"order": "o10", "status": "paid"}
]
```

## The pipeline: `|>` {#pipeline}

`value |> F(args)` calls `F` with the value as its first argument: it is
`F(value, args)`, written in the order the steps happen.

```sdbql
RETURN "  the hobbit  " |> TRIM() |> UPPER() |> SPLIT(" ")
```

```result
["THE", "HOBBIT"]
```

The function on the right can be any function that takes values, the ones
that take an [[lambdas|inline function]] included:

```sdbql
FOR o IN orders
  FILTER o._key == "o1"
  RETURN o.items
    |> FILTER(i -> i.sku != "bookmark")
    |> MAP(i -> i.qty * i.price)
    |> SUM()
```

```result
[31.3]
```

The right side is a function call with its parentheses, even when it takes
no other argument: `|> UPPER` does not parse. Its arguments are all
evaluated before the call. [[TRY]], which has to evaluate its argument
itself to catch the error, cannot be piped into: `x |> TRY()` answers
`Unknown function: TRY`.

`|>` is applied after arithmetic, comparisons, `AND` and `OR`. The whole
expression on its left is what gets piped, and nothing but `||`, `??` and
`? :` can follow the call:

```sdbql
RETURN [1, 2] |> LENGTH() + 1
```

```error
Unexpected token after query: Plus
```

Put the pipeline in parentheses to go on computing with its result. A
default can follow directly:

```sdbql
RETURN [([1, 2] |> LENGTH()) + 1, [] |> FIRST() ?? "none"]
```

```result
[3, "none"]
```

## Array comparison: `ANY`, `ALL`, `NONE`, `AT LEAST` {#array-comparison}

A quantifier between an array and a comparison applies the comparison to
every element. `ANY` wants one element to pass, `ALL` every element, `NONE`
no element, and `AT LEAST (n)` at least `n` of them.

For two arrays, `c.tags ANY IN @wanted` and `@wanted ANY IN c.tags` both
test for overlap. The engine can reuse the bound list on either side.
The same applies to `NONE IN` and `ALL NOT IN`, which both check that
the arrays have no common value. With `c.tags ANY IN @policy[c.group]`,
the lookup follows the group's list on each row.

Order matters for `ALL IN`. To require every tag on a customer to be
allowed, use `c.tags ALL IN @allowed`. To require the customer to have
every requested tag, use `@wanted ALL IN c.tags`. The left array also
determines which duplicates count towards `AT LEAST (n)`.

```sdbql
FOR c IN customers
  FILTER c.tags ANY IN @wanted
  SORT c.name
  RETURN c.name
```

```bind
{"wanted": ["vip", "student"]}
```

```result
["Ada Morel", "Chloé Lefèvre", "Emma Schmidt"]
```

```sdbql
RETURN [[1, 2, 3] ANY == 2, [1, 2, 3] ALL > 0, [1, 2, 3] NONE > 5, [1, 2, 3] ALL IN [1, 2, 3, 4], [1, 2, 3] AT LEAST (2) >= 2]
```

```result
[true, true, true, true, true]
```

The comparison is one of `==`, `!=`, `<`, `<=`, `>`, `>=`, `IN` and
`NOT IN`. The count of `AT LEAST` goes in parentheses. To test a field of
the elements, [[values|expand]] the array first:

```sdbql
FOR o IN orders
  FILTER o.items[*].qty ANY > 1
  SORT o._key
  RETURN o._key
```

```result
["o10", "o5", "o7"]
```

An empty array passes `ALL` and `NONE` and fails `ANY`. A left side that is
not an array fails all of them, `NONE` included, and so does a right side
of `IN` that is not an array:

```sdbql
RETURN [[] ALL > 0, [] ANY > 0, [] NONE > 0, null ALL > 0, null NONE > 0, "vip" ANY == "vip", [1, 2] ANY IN 5]
```

```result
[true, false, true, false, false, false, false]
```

That matters for a field that may be `null`. "No tag is vip" leaves out
Farid, whose `tags` is `null`, until the field is given a default:

```sdbql
FOR c IN customers
  FILTER (c.tags ?? []) NONE == "vip"
  SORT c.name
  RETURN c.name
```

```result
["Ben Okafor", "Dmitri Petrov", "Emma Schmidt", "Farid Haddad"]
```

## Quantifiers: `ANY … SATISFIES` {#quantifiers}

When the test on each element is more than one comparison, name the
element and write the condition: `ANY x IN array SATISFIES condition` is
true when one element passes, `NONE x IN array SATISFIES condition` when no
element does.

```sdbql
FOR o IN orders
  FILTER ANY i IN o.items SATISFIES i.qty > 1 AND i.price > 5
  SORT o._key
  RETURN o._key
```

```result
["o5", "o7"]
```

```sdbql
FOR o IN orders
  FILTER NONE i IN o.items SATISFIES i.sku == "bookmark"
  SORT o._key
  RETURN o._key
```

```result
["o2", "o3", "o4", "o5", "o6", "o7", "o8"]
```

There is no `ALL … SATISFIES`:

```sdbql
FOR o IN orders
  FILTER ALL i IN o.items SATISFIES i.price > 5
  RETURN o._key
```

```error
Unexpected token: Identifier("i"). Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE
```

"Every element" is the function [[EVERY]], with an
[[lambdas|inline function]]:

```sdbql
FOR o IN orders
  FILTER EVERY(o.items, i -> i.price > 5)
  SORT o._key
  RETURN o._key
```

```result
["o2", "o3", "o4", "o5", "o6", "o7", "o8"]
```

The same tests exist as functions: [[SOME]], [[EVERY]] (also named `ALL`)
and [[NONE]]. `ANY(array, x -> …)` is not one of them. `ANY` followed by a
parenthesis is read as the start of a quantifier and does not parse: write
`SOME`, or `array |> ANY(x -> …)`.

Two things to know. The condition runs to the end of the expression, so
what follows a quantifier belongs to its condition unless the quantifier
is in parentheses:

```sdbql
RETURN [
  ANY x IN [1, 2] SATISFIES x > 1 ? "yes" : "no",
  (ANY x IN [1, 2] SATISFIES x > 1) ? "yes" : "no"
]
```

```result
[true, "yes"]
```

And the array must be an array. A `null` is an error, which a `FILTER`
turns into a dropped row and a `RETURN` into a failed query:

```sdbql
FOR c IN customers
  SORT c.name
  RETURN { name: c.name, vip: ANY t IN c.tags SATISFIES t == "vip" }
```

```error
Query execution error: ANY expects an array as first argument, got Null
```

`ANY t IN c.tags ?? [] SATISFIES …` answers `false` for Farid.

## Precedence

When two operators meet without parentheses, the one higher in this table
is applied first. Operators of one row are applied from left to right,
except `? :`, which groups from the right.

| | Operators |
|---|---|
| 1 | `.` `?.` `[ ]`, a function call |
| 2 | `NOT` `!` `-` `~` in front of a value |
| 3 | `*` `/` `%` |
| 4 | `+` `-` |
| 5 | `<<` `>>` |
| 6 | `..` |
| 7 | `==` `!=` `<` `<=` `>` `>=` `<=>` `IN` `NOT IN` `LIKE` `NOT LIKE` `=~` `!~` `~=` `~`, and the array comparisons |
| 8 | `&` |
| 9 | `^` |
| 10 | `\|` |
| 11 | `AND` `&&` |
| 12 | `OR` |
| 13 | `\|>` |
| 14 | `\|\|` |
| 15 | `??` |
| 16 | `? :` |

Parentheses override all of it, and cost nothing. Four rows of the table
are worth knowing by heart, because they differ from what the eye expects.

### NOT is applied before a comparison

`NOT c.tier == "gold"` is `(NOT c.tier) == "gold"`: a boolean compared with
a string, false on every row. The query runs and answers nothing:

```sdbql
FOR c IN customers
  FILTER NOT c.tier == "gold"
  RETURN c.name
```

```result
[]
```

Write `c.tier != "gold"`, or `NOT (c.tier == "gold")`. The same goes for
`NOT x IN list`, which is `(NOT x) IN list`: the operator is `NOT IN`.

```sdbql
RETURN [NOT 1 == 2, NOT (1 == 2), NOT 3 IN [1, 2], 3 NOT IN [1, 2]]
```

```result
[false, true, false, true]
```

### AND is applied before OR

`a AND b OR c` is `(a AND b) OR c`. Without its parentheses, the first
example of [Logic](#logic) also returns every book published after 2010:

```sdbql
FOR b IN books
  FILTER b.genre == "fantasy" AND b.pages < 300 OR b.year > 2010
  SORT b.title
  RETURN b.title
```

```result
["A Wizard of Earthsea", "SPQR", "Sapiens"]
```

### Bitwise operators are applied after comparisons

`6 & 3 == 2` is `6 & (3 == 2)`, a number and a boolean:

```sdbql
RETURN 6 & 3 == 2
```

```error
Query execution error: Cannot bitwise AND non-numbers
```

### The pipeline and the defaults come last

`|>`, `||` and `??` each take the whole expression on their left, and `||`
and `??` the whole comparison on their right. [The pipeline](#pipeline) and
[null coalescing](#null-coalescing) show what that does.
