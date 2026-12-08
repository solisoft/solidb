title: MATCH
summary: Writes a traversal as a Cypher-style pattern: a start vertex, an edge collection, a depth and a direction.
group: Graphs
order: 62
syntax: MATCH (alias:collection {_key: key})-[:edges*min..max]->(vertex)

`MATCH` is another way to write a [[traversals|traversal]]. The pattern
names a start vertex by its collection and key, an edge collection to
follow, and a variable for the vertices reached.

```sdbql
MATCH (a:customers {_key: "ada"})-[:follows]->(b)
  SORT b.name
  RETURN b.name
```

```result
["Ben Okafor", "Chloé Lefèvre"]
```

These are the customers Ada follows, as
`FOR b IN OUTBOUND "customers/ada" follows` returns them. The pattern is a
small subset of Cypher: one start vertex, one edge, one direction. The rest
of this page says exactly what is read.

## What the pattern is made of {#pattern}

| Part | Read as | Rules |
|---|---|---|
| `(a:customers {_key: "ada"})` | the start vertex, `customers/ada` | The collection and `_key` are required. The alias `a` may be left out. |
| `-[:follows]->` | the edge collection, followed outbound | A colon, then the name of an edge collection or of a named graph. No alias before the colon. |
| `*2`, `*1..3` | the depth, after the edge collection | Whole numbers. Without it, or with `*` alone, the depth is 1. |
| `<-[:follows]-` | the same edges, followed inbound | The arrow head is written on the left, before the dash. |
| `(b)` | the variable bound to each vertex reached | A bare name: no collection, no properties. |

The key is an expression: a text, a [[bind-variables|bind variable]], or a
field of a variable bound earlier in the query.

```sdbql
MATCH (a:customers {_key: @key})-[:follows*1..2]->(b)
  RETURN b.name
```

```bind
{"key": "ada"}
```

```result
["Ben Okafor", "Chloé Lefèvre", "Emma Schmidt", "Farid Haddad"]
```

## Depth {#depth}

`*1..2` above walks one and two edges; `*2` walks exactly two. As in a
traversal, depth 0 is the start vertex itself:

```sdbql
MATCH (a:customers {_key: "ada"})-[:follows*0..1]->(b)
  RETURN b.name
```

```result
["Ada Morel", "Ben Okafor", "Chloé Lefèvre"]
```

## Direction {#direction}

The arrow on the right is outbound. The arrow on the left is inbound, and
gives Ada's followers:

```sdbql
MATCH (a:customers {_key: "ada"})<-[:follows]-(b)
  SORT b.name
  RETURN b.name
```

```result
["Chloé Lefèvre", "Emma Schmidt"]
```

There is no pattern for `ANY`. A pattern without an arrow is not read as
"either way": it is outbound.

```sdbql
MATCH (a:customers {_key: "ada"})-[:follows]-(b)
  SORT b.name
  RETURN b.name
```

```result
["Ben Okafor", "Chloé Lefèvre"]
```

## What it compiles to {#traversal}

The parser turns the pattern into the traversal
`FOR b, _e, _p IN min..max OUTBOUND "collection/key" edges`, with the
default options: breadth-first, each vertex once. The edge and the path are
bound too, under the fixed names `_e` and `_p`:

```sdbql
MATCH (a:customers {_key: "ada"})-[:follows*1..2]->(b)
  RETURN { name: b.name, since: _e.since, path: _p.vertices[*]._key }
```

```result
[
  {"name": "Ben Okafor", "path": ["ada", "ben"], "since": 2023},
  {"name": "Chloé Lefèvre", "path": ["ada", "chloe"], "since": 2023},
  {"name": "Emma Schmidt", "path": ["ada", "ben", "emma"], "since": 2024},
  {"name": "Farid Haddad", "path": ["ada", "chloe", "farid"], "since": 2024}
]
```

Everything [[traversals]] says about depth, cycles and cost holds for
`MATCH`.

## After the pattern {#clauses}

`MATCH` takes the place of a `FOR`. The clauses that follow are SDBQL's,
not Cypher's: [[filter]], [[sort]], [[limit]], [[collect]], [[return]].

```sdbql
MATCH (a:customers {_key: "ada"})-[:follows*1..3]->(b)
  FILTER b.tier != "gold"
  SORT b.name
  LIMIT 2
  RETURN b.name
```

```result
["Ben Okafor", "Dmitri Petrov"]
```

There is no `WHERE`:

```sdbql
MATCH (a:customers {_key: "ada"})-[:follows]->(b)
  WHERE b.tier == "gold"
  RETURN b.name
```

```error
Unexpected token: Identifier("WHERE"). Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE
```

## One pattern per MATCH {#several}

A pattern has one edge. A chain `(a)-[…]->(b)-[…]->(c)` and a list of
patterns separated by commas are parse errors. For a longer way, raise the
depth, or write a second `MATCH` that starts from what the first one found:

```sdbql
MATCH (a:customers {_key: "ada"})-[:follows]->(b)
MATCH (:customers {_key: b._key})-[:follows]->(c)
  RETURN { via: b.name, reached: c.name }
```

```result
[
  {"reached": "Emma Schmidt", "via": "Ben Okafor"},
  {"reached": "Ada Morel", "via": "Chloé Lefèvre"},
  {"reached": "Farid Haddad", "via": "Chloé Lefèvre"}
]
```

The same way, a `MATCH` after a `FOR` runs once per row:

```sdbql
FOR c IN customers
  FILTER c.tier == "gold"
  MATCH (:customers {_key: c._key})-[:follows]->(b)
  SORT c.name, b.name
  RETURN { customer: c.name, follows: b.name }
```

```result
[
  {"customer": "Ada Morel", "follows": "Ben Okafor"},
  {"customer": "Ada Morel", "follows": "Chloé Lefèvre"},
  {"customer": "Chloé Lefèvre", "follows": "Ada Morel"},
  {"customer": "Chloé Lefèvre", "follows": "Farid Haddad"}
]
```

## The start alias is not a variable {#alias}

The alias of the start vertex is read and dropped. Using it fails the
query:

```sdbql
MATCH (a:customers {_key: "ada"})-[:follows]->(b)
  RETURN { from: a.name, to: b.name }
```

```error
Query execution error: Variable 'a' not found
```

Bind the start document yourself, before the pattern:

```sdbql
LET a = DOCUMENT("customers/ada")
MATCH (:customers {_key: a._key})-[:follows]->(b)
  SORT b.name
  RETURN { from: a.name, to: b.name }
```

```result
[
  {"from": "Ada Morel", "to": "Ben Okafor"},
  {"from": "Ada Morel", "to": "Chloé Lefèvre"}
]
```

## Only `_key` is read from the start vertex {#key-only}

The braces look like a Cypher property map, but the pattern does not search
the collection: it takes `_key` and builds the id of the start vertex. Any
other property is ignored. Ada is not a silver customer, and this still
starts from her:

```sdbql
MATCH (a:customers {_key: "ada", tier: "silver"})-[:follows]->(b)
  SORT b.name
  RETURN b.name
```

```result
["Ben Okafor", "Chloé Lefèvre"]
```

Without `_key` there is nothing to start from:

```sdbql
MATCH (a:customers {name: "Ada Morel"})-[:follows]->(b)
  RETURN b.name
```

```error
MATCH start node requires {_key: ...}
```

To start from the customers that match a condition, find them with a `FOR`
and a `FILTER`, then write the `MATCH`, as in the gold customers example
above.

## When to write FOR … OUTBOUND instead {#or-for}

`MATCH` reads well for the plain case: from one known document, along one
edge collection. Write the [[traversals|traversal]] itself when you need:

- `ANY`, or a start vertex given as a document or as an id rather than as a
  collection and a key;
- `PRUNE` or `OPTIONS`: `MATCH` accepts neither;
- your own names for the edge and the path;
- a traversal inside a [[subqueries|subquery]]: `(MATCH … RETURN …)` in
  parentheses is a parse error;
- the fastest walk: `MATCH` always builds the path `_p`, which a `FOR` that
  names no path variable does not.

For the way between two given vertices, see [[shortest-path]].
