title: Inline functions
summary: An inline function, written x -> expression, is handed to a function that applies it to each element of an array.
group: Basics
order: 14
syntax: x -> expression | (a, b) -> expression

An inline function (a lambda) is a small expression with a name for its
input: `i -> i.qty * i.price`. It can be given
as an argument to a function, which calls it once per element of an array
and does something with the answers: [[MAP]] collects them, [[FILTER]]
keeps the elements for which the answer is true, [[SORT_BY]] sorts by them.

```sdbql
FOR o IN orders
  SORT o._key
  LIMIT 3
  RETURN { order: o._key, lines: MAP(o.items, i -> CONCAT(i.qty, " x ", i.sku)) }
```

```result
[
  {
    "lines": ["1 x dune", "1 x foundation", "1 x earthsea", "1 x bookmark"],
    "order": "o1"
  },
  {"lines": ["2 x bookmark"], "order": "o10"},
  {"lines": ["1 x sapiens"], "order": "o2"}
]
```

On the left of the arrow is the parameter, a name of your choice for the
element. On the right is the body, one expression that may use it.

## One parameter, or several

A single parameter is written bare or between parentheses: `x -> x * 2`
and `(x) -> x * 2` are the same. Several parameters need the parentheses.
[[REDUCE]] calls its function with two values, the result so far and the
element:

```sdbql
FOR o IN orders
  SORT o._key
  LIMIT 3
  RETURN { order: o._key, total: REDUCE(o.items, (sum, i) -> sum + i.qty * i.price, 0) }
```

```result
[
  {"order": "o1", "total": 32.3},
  {"order": "o10", "total": 0.2},
  {"order": "o2", "total": 14.0}
]
```

The parameters are filled by position, and how many are filled is decided
by the function, not by the lambda. There is no parameter for the position
of the element. A parameter the function does not fill is not bound at
all:

```sdbql
RETURN MAP([10, 20], (x, i) -> i)
```

```error
Query execution error: Variable 'i' not found
```

A parameter is a plain name, and names are case-sensitive. A reserved word
such as `to` or `end` cannot be one, unless it is written between
backticks ([[queries]]).

## The functions that take one

| Function | Calls it with | And answers |
|---|---|---|
| [[MAP]] | each element | the array of results |
| [[FLAT_MAP]] | each element | the results, with arrays spliced in |
| [[FILTER]] | each element | the elements for which it is true |
| [[FIND]] | each element | the first element for which it is true, or `null` |
| [[FIND_INDEX]] | each element | the position of the first element for which it is true, or `-1` |
| [[TAKE_WHILE]], [[DROP_WHILE]] | each element | the leading elements for which it is true, or the array without them |
| [[PARTITION]] | each element | the elements split in two, `pass` and `fail` |
| [[SOME]], [[EVERY]], [[NONE]] | each element | whether one, all or none are true |
| [[REDUCE]] | `(result, element)` | the last result |
| [[SCAN]] | `(result, element)` | every intermediate result |
| [[SORT_BY]] | each element, for a sort key | the elements sorted by their keys |
| [[MIN_BY]], [[MAX_BY]] | each element, for a key | the element with the lowest or highest key |
| [[TOP_K]] | each element, for a key | the `k` elements with the highest keys |
| [[SUM_BY]] | each element, for a number | the sum |
| [[GROUP_BY]] | each element, for a key | the elements grouped by key |
| [[KEY_BY]], [[COUNT_BY]] | each element, for a key | an object of elements, or of counts, by key |
| [[DISTINCT_BY]] | each element, for a key | the first element of each key |
| [[WINDOW_BY]] | each element, for a partition key and a sort key | the elements numbered within their partition |
| [[MAP_VALUES]] | `(value, key)` of an object | the object with new values |
| [[MAP_KEYS]], [[FILTER_KEYS]] | `(key, value)` of an object | the object with new keys, or with fewer |

[[ALL]] does what `EVERY` does, and [[ANY]] what `SOME` does. Each
function's page has the detail: what it answers for an empty array, what
it takes besides the lambda.

```sdbql
LET lines = DOCUMENT("orders/o1").items
RETURN {
  books: FILTER(lines, i -> i.sku != "bookmark")[*].sku,
  dearest: MAX_BY(lines, i -> i.price).sku,
  by_price: SORT_BY(lines, i -> i.price)[*].sku,
  all_single: EVERY(lines, i -> i.qty == 1)
}
```

```result
{
  "all_single": true,
  "books": ["dune", "foundation", "earthsea"],
  "by_price": ["bookmark", "earthsea", "foundation", "dune"],
  "dearest": "dune"
}
```

The functions that work on an object hand over its entries:

```sdbql
RETURN {
  values: MAP_VALUES({ dune: 14, hobbit: 21 }, (stock, sku) -> CONCAT(sku, ": ", stock)),
  keys: MAP_KEYS({ dune: 14, hobbit: 21 }, sku -> UPPER(sku)),
  kept: FILTER_KEYS({ dune: 14, hobbit: 21 }, (sku, stock) -> stock > 20)
}
```

```result
{
  "kept": {"hobbit": 21},
  "keys": {"DUNE": 14, "HOBBIT": 21},
  "values": {"dune": "dune: 14", "hobbit": "hobbit: 21"}
}
```

Any other function refuses a lambda:

```sdbql
RETURN LENGTH([1, 2], x -> x)
```

```error
Query execution error: Function LENGTH does not support lambda arguments
```

## In a pipeline

The [[operators|pipeline operator]] hands the value on its left to the
function on its right as the first argument, which leaves the lambda alone
between the parentheses. Steps read in the order they happen:

```sdbql
FOR o IN orders
  FILTER o._key == "o1"
  RETURN o.items
    |> FILTER(i -> i.price > 5)
    |> MAP(i -> UPPER(i.sku))
    |> SORTED()
```

```result
[
  ["DUNE", "EARTHSEA", "FOUNDATION"]
]
```

## What the body can see

The body sees its parameters, and everything the expression around it
sees: the loop variables, the `LET` variables, the
[[bind-variables|bind variables]].

```sdbql
FOR c IN customers
  FILTER c.tier == "gold"
  SORT c.name
  RETURN MAP(c.tags, t -> CONCAT(c.name, " / ", t, " / ", @suffix))
```

```bind
{"suffix": "2024"}
```

```result
[
  ["Ada Morel / vip / 2024", "Ada Morel / newsletter / 2024"],
  ["Chloé Lefèvre / vip / 2024"]
]
```

A parameter hides an outer variable of the same name, inside the body
only. The variable is untouched afterwards:

```sdbql
LET x = 100
RETURN [MAP([1, 2], x -> x + 1), x]
```

```result
[[2, 3], 100]
```

A lambda inside a lambda sees the parameters of the outer one:

```sdbql
RETURN MAP([1, 2], x -> MAP([10, 20], y -> x + y))
```

```result
[[11, 21], [12, 22]]
```

## What the body can be

One expression, of any size: operators, function calls, `? :`, `CASE`, an
object or an array. The body runs to the comma or the parenthesis that
ends the argument, so a conditional needs no parentheses of its own:

```sdbql
RETURN MAP([1, 2, 3], x -> x > 2 ? "big" : x > 1 ? "medium" : "small")
```

```result
["small", "medium", "big"]
```

A body cannot hold clauses, but it can hold a [[subqueries|subquery]], and
a subquery can. Its value is an array, as everywhere:

```sdbql
RETURN MAP(["ada", "ben"], k -> FIRST(FOR c IN customers FILTER c._key == k RETURN c.name))
```

```result
["Ada Morel", "Ben Okafor"]
```

A subquery run once per element costs what it costs once, times the number
of elements. Over a whole collection, a [[joins|join]] or a `FOR` over the
array does the same work with one query.

## Named expressions

Give a lambda a name in a leading [[let]] before the first loop. Call it in later expressions, including another lambda. Use one declaration per LET.

```sdbql
LET double = x -> x * 2
RETURN [double(3), MAP([1, 2], x -> double(x))]
```

```result
[6, [2, 4]]
```

Arguments are evaluated once per call. Other names resolve where the call appears. Use a distinct name for each parameter. Local functions cannot be returned as data or passed as bare names. Recursive definitions are unsupported. The parser expands calls, including nested uses, up to 64 expansions and a cumulative budget of 4 MiB measured in copies of the query text.

## When the array is null

The first argument must be an array (an object, for the three object
functions). `null` is refused, which is what a missing field gives. Farid
has no `tags`:

```sdbql
FOR c IN customers
  SORT c.name
  RETURN SOME(c.tags, t -> t == "vip")
```

```error
Query execution error: SOME expects an array as first argument, got Null
```

Give the field a default with `??`:

```sdbql
FOR c IN customers
  SORT c.name
  RETURN SOME(c.tags ?? [], t -> t == "vip")
```

```result
[true, false, true, false, false, false]
```

An error raised by the body is an error of the query in the same way:
`MAP([1, 2], x -> UPPER(x))` fails, since [[UPPER]] takes text. Inside a
`FILTER` clause both errors drop the row instead, as any error does there
([[filter]]): `FILTER SOME(c.tags, t -> t == "vip")` leaves Farid out
without a word.

## Without a lambda, most of these names do not exist

`MAP`, `FILTER`, `REDUCE`, `FLAT_MAP`, `SORT_BY`, `GROUP_BY`, `SOME`,
`EVERY`, `NONE` and `MAP_VALUES` are functions only when they are given a
lambda. Called with plain values, the name is not found:

```sdbql
RETURN MAP([1, 2, 3])
```

```error
Query execution error: Unknown function: MAP
```

Three more things the parser and the functions accept, which are better
known than discovered:

- The lambda is recognised wherever it stands among the arguments.
  `MAP(x -> x * 2, [1, 2, 3])` works; the array first is the convention.
- A second lambda is ignored without an error by every function except
  `WINDOW_BY`, which takes two.
- `ANY(array, x -> …)` does not parse, because `ANY` followed by a
  parenthesis starts a quantifier. Write `SOME(array, x -> …)`,
  `array |> ANY(x -> …)`, or the quantifier itself:

```sdbql
RETURN [SOME([1, 2], x -> x > 1), [1, 2] |> ANY(x -> x > 1), ANY x IN [1, 2] SATISFIES x > 1]
```

```result
[true, true, true]
```

`ANY x IN array SATISFIES condition` is the same test written as an
operator ([[operators]]), and `array[* FILTER … RETURN …]` filters and
projects an array without a lambda, with `CURRENT` as the element
([[values]]).
