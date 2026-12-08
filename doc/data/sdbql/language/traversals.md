title: Graph traversals
summary: Walks the edges of an edge collection from a start vertex and returns the vertices it reaches.
group: Graphs
order: 60
syntax: FOR vertex[, edge[, path]] IN [min[..max]] OUTBOUND | INBOUND | ANY start [GRAPH] edges [PRUNE condition] [OPTIONS { … }]
keep: true

A traversal is a `FOR` that reads edges instead of a collection. From one
start vertex it follows the edges of an edge collection and returns one row
per vertex it reaches. In the sample data `follows` is an edge collection
between `customers`: the edge `{ _from: "customers/ada", _to: "customers/ben" }`
says that Ada follows Ben.

```sdbql
FOR v IN OUTBOUND "customers/ada" follows
  SORT v.name
  RETURN v.name
```

```result
["Ben Okafor", "Chloé Lefèvre"]
```

`v` is the whole document of each customer Ada follows. Everything that can
follow a `FOR` can follow a traversal: [[filter]], [[sort]], [[limit]],
[[collect]], [[return]].

## Directions {#directions}

The direction says which end of an edge the walk leaves from.

| Direction | From the current vertex, follows | On `follows` |
|---|---|---|
| `OUTBOUND` | the edges whose `_from` it is, to their `_to` | who a customer follows |
| `INBOUND` | the edges whose `_to` it is, to their `_from` | who follows a customer |
| `ANY` | both | either |

Ada's followers are one step `INBOUND`:

```sdbql
FOR v IN INBOUND "customers/ada" follows
  SORT v.name
  RETURN v.name
```

```result
["Chloé Lefèvre", "Emma Schmidt"]
```

## Depth {#depth}

A range before the direction says how far to walk: `1..2` returns the
vertices one and two edges away. Without a range the depth is 1, and a
single number `2` means `2..2`.

```sdbql
FOR v IN 1..2 OUTBOUND "customers/ada" follows
  RETURN v.name
```

```result
["Ben Okafor", "Chloé Lefèvre", "Emma Schmidt", "Farid Haddad"]
```

Rows come out nearest first: the two customers Ada follows, then the ones
they follow.

Depth 0 is the start vertex itself. `0..1` returns Ada, then the customers
she follows:

```sdbql
FOR v IN 0..1 OUTBOUND "customers/ada" follows
  RETURN v.name
```

```result
["Ada Morel", "Ben Okafor", "Chloé Lefèvre"]
```

The bounds are whole numbers written in the query. A
[[bind-variables|bind variable]] or an expression is not read as a depth,
and the message does not say so:

```sdbql
FOR v IN 1..@max OUTBOUND "customers/ada" follows
  RETURN v.name
```

```bind
{"max": 2}
```

```error
Unexpected token: Outbound. Expected FOR, LET, FILTER, QUALIFY, RETURN, INSERT, UPDATE, or REMOVE
```

## The vertex, the edge and the path {#variables}

Up to three variables can be named after `FOR`:

- the first is the vertex reached, a document;
- the second is the edge that led to it, a document of the edge collection
  with its `_from`, its `_to` and its own fields. It is `null` for the start
  vertex of a walk from depth 0;
- the third is the path from the start vertex: an object
  `{ vertices, edges }` holding the documents of every vertex on the way,
  the start vertex first, and of every edge.

```sdbql
FOR v, e, p IN 1..2 OUTBOUND "customers/ada" follows
  RETURN { name: v.name, since: e.since, path: p.vertices[*]._key }
```

```result
[
  {"name": "Ben Okafor", "path": ["ada", "ben"], "since": 2023},
  {"name": "Chloé Lefèvre", "path": ["ada", "chloe"], "since": 2023},
  {"name": "Emma Schmidt", "path": ["ada", "ben", "emma"], "since": 2024},
  {"name": "Farid Haddad", "path": ["ada", "chloe", "farid"], "since": 2024}
]
```

`LENGTH(p.edges)` is the depth of the row.

## The start vertex {#start}

The start vertex is an expression. It may give:

- an id, `"customers/ada"`: the collection, a slash, the key;
- a document: the walk starts from its `_id`;
- anything that evaluates to one of the two, a
  [[bind-variables|bind variable]] or `DOCUMENT("customers", @key)`.

When the start vertex comes from an outer `FOR`, there is one walk per row.
In a [[subqueries|subquery]], that gives each customer the list of the
customers they follow:

```sdbql
FOR c IN customers
  LET following = (
    FOR v IN OUTBOUND c follows
      SORT v.name
      RETURN v.name
  )
  SORT c.name
  RETURN { name: c.name, following }
```

```result
[
  {"following": ["Ben Okafor", "Chloé Lefèvre"], "name": "Ada Morel"},
  {"following": ["Emma Schmidt"], "name": "Ben Okafor"},
  {"following": ["Ada Morel", "Farid Haddad"], "name": "Chloé Lefèvre"},
  {"following": [], "name": "Dmitri Petrov"},
  {"following": ["Ada Morel"], "name": "Emma Schmidt"},
  {"following": ["Dmitri Petrov"], "name": "Farid Haddad"}
]
```

An id that names no document is not an error: the walk finds no edge and
returns nothing. A key without its collection is such an id:

```sdbql
FOR v IN OUTBOUND "ada" follows
  RETURN v.name
```

```result
[]
```

A value that is neither text nor a document fails the query:

```sdbql
FOR v IN OUTBOUND 42 follows
  RETURN v.name
```

```error
Query execution error: Start vertex must be a string (e.g., 'users/alice') or a document
```

## The edge collection and named graphs {#graph}

The edges come from one edge collection, named in the query: a name, not a
bind variable, and not a list. To walk two kinds of edges, write two
traversals and join their results with `UNION` (see [[set-operations]]).

The name can also be that of a named graph, created with [[CREATE_GRAPH]]:

```sdbql
RETURN CREATE_GRAPH("social", { vertices: ["customers"], edges: ["follows"] })
```

```result
{"edges": ["follows"], "name": "social", "vertices": ["customers"]}
```

```sdbql
FOR v IN OUTBOUND "customers/ada" GRAPH social
  SORT v.name
  RETURN v.name
```

```result
["Ben Okafor", "Chloé Lefèvre"]
```

The word `GRAPH` is optional. With or without it, the name is looked up
among the named graphs first, then among the collections. A named graph
stands for the first edge collection of its `edges` list: the others are
not walked. [Graphs and edges](/docs/graphs) describes edge collections and
named graphs.

The vertices can be in any collection: each one is read from the collection
its id names. A vertex whose document does not exist is not returned, and
the walk continues through it.

## Filtering on the vertex, the edge and the path {#filter}

A [[filter]] after the traversal sees the three variables. On the vertex,
it keeps the customers who match; on the edge, the vertices reached by an
edge that matches. Among everyone within three steps of Chloé, these were
reached by an edge created in 2024 or later:

```sdbql
FOR v, e IN 1..3 OUTBOUND "customers/chloe" follows
  FILTER e.since >= 2024
  RETURN { name: v.name, since: e.since }
```

```result
[
  {"name": "Farid Haddad", "since": 2024},
  {"name": "Dmitri Petrov", "since": 2024},
  {"name": "Emma Schmidt", "since": 2024}
]
```

`e` is only the last edge of the way. Emma is three steps from Chloé,
through Ada and Ben, and only the last of those three edges dates from
2024. A condition on the whole way is written on the path:

```sdbql
FOR v, e, p IN 1..3 OUTBOUND "customers/chloe" follows
  FILTER p.edges[*].since ALL >= 2024
  RETURN { name: v.name, path: p.vertices[*]._key }
```

```result
[
  {"name": "Farid Haddad", "path": ["chloe", "farid"]},
  {"name": "Dmitri Petrov", "path": ["chloe", "farid", "dmitri"]}
]
```

A `FILTER` drops rows; it does not stop the walk. The filtered vertices are
still walked through, which is why Emma was reached at all in the first
query. Stopping the walk is what `PRUNE` does.

## PRUNE {#prune}

`PRUNE condition`, written right after the edge collection, is tested on
each vertex the walk reaches. When it is true the vertex is still returned,
but the walk does not go further from it. This walk stops at the first
customer outside France on each branch:

```sdbql
FOR v IN 1..3 OUTBOUND "customers/ada" follows
  PRUNE v.country != "FR"
  SORT v.name
  RETURN { name: v.name, country: v.country }
```

```result
[
  {"country": "DE", "name": "Ben Okafor"},
  {"country": "FR", "name": "Chloé Lefèvre"},
  {"country": "ES", "name": "Dmitri Petrov"},
  {"country": "FR", "name": "Farid Haddad"}
]
```

Ben is returned, and the walk ends there: Emma, whom only Ben leads to, is
missing. Add a `FILTER` with the opposite condition to drop the vertices
the walk stopped at.

The condition sees the vertex variable only. Naming the edge or the path in
it fails the query:

```sdbql
FOR v, e IN 1..3 OUTBOUND "customers/ada" follows
  PRUNE e.since < 2024
  RETURN v.name
```

```error
Query execution error: Variable 'e' not found
```

`PRUNE` is tested on the start vertex too. Ada is a gold customer, so this
walk ends before its first step:

```sdbql
FOR v IN 1..3 OUTBOUND "customers/ada" follows
  PRUNE v.tier == "gold"
  RETURN v.name
```

```result
[]
```

## OPTIONS {#options}

`OPTIONS { … }` follows the edge collection, before or after `PRUNE`.

| Key | Values | Default |
|---|---|---|
| `order` | `"bfs"`: breadth-first, nearest vertices first. `"dfs"`: depth-first, one branch to its end, then the next. | `"bfs"` |
| `uniqueVertices` | `"global"`: each vertex once in the whole walk. `"path"`: a vertex at most once on any one path. `"none"`: no check. | `"global"` with `bfs`, `"none"` with `dfs` |
| `uniqueEdges` | `"path"`: an edge at most once on any one path. `"none"`: no check. It has no effect under `uniqueVertices: "global"`. | `"path"` |
| `bfs` | `true` or `false`: the AQL spelling of `order`. | `true` |

Depth-first with `uniqueVertices: "path"` returns every route, branch by
branch:

```sdbql
FOR v, e, p IN 1..3 OUTBOUND "customers/ada" follows
  OPTIONS { order: "dfs", uniqueVertices: "path" }
  RETURN CONCAT_SEPARATOR(" > ", p.vertices[*]._key)
```

```result
[
  "ada > ben",
  "ada > ben > emma",
  "ada > chloe",
  "ada > chloe > farid",
  "ada > chloe > farid > dmitri"
]
```

The values are literals: a bind variable is refused. So are an unknown key,
since it is nearly always a typo, and `uniqueVertices: "global"` with
`order: "dfs"`, whose result would depend on the order of the visit.

```sdbql
FOR v IN 1..3 OUTBOUND "customers/ada" follows
  OPTIONS { order: "dfs", uniqueVertices: "global" }
  RETURN v.name
```

```error
Traversal OPTIONS uniqueVertices: "global" requires order: "bfs"
```

These defaults differ from AQL's, which walks depth-first with
`uniqueVertices: "none"`.

## Cycles, and how vertices are deduplicated {#cycles}

The sample graph has cycles: Ada follows Chloé, who follows her back, and
Ada, Ben and Emma follow one another in a ring. With the default options
they do no harm. Each vertex is returned once, at its shortest distance
from the start, and the start vertex is never returned again.

One row per vertex means one edge per vertex, too. Two edges link Ada and
Chloé, one each way, and `ANY` returns Chloé once, with one of the two:

```sdbql
FOR v, e IN ANY "customers/ada" follows
  RETURN { name: v.name, edge: e._key }
```

```result
[
  {"edge": "f1", "name": "Ben Okafor"},
  {"edge": "f2", "name": "Chloé Lefèvre"},
  {"edge": "f6", "name": "Emma Schmidt"}
]
```

So a traversal with the default options counts vertices, not edges and not
routes. `uniqueVertices: "path"` returns a row for each route instead:

```sdbql
FOR v, e IN ANY "customers/ada" follows
  OPTIONS { uniqueVertices: "path" }
  RETURN { name: v.name, edge: e._key }
```

```result
[
  {"edge": "f1", "name": "Ben Okafor"},
  {"edge": "f2", "name": "Chloé Lefèvre"},
  {"edge": "f4", "name": "Chloé Lefèvre"},
  {"edge": "f6", "name": "Emma Schmidt"}
]
```

With `uniqueVertices: "none"` the walk goes round the cycles, and the start
vertex comes back as a row. `uniqueEdges: "path"` still ends it, since a
path cannot use the same edge twice. Without that last check only the
maximum depth does, and the rows multiply. Here are the three settings on
the same walk:

```sdbql
RETURN {
  each_vertex_once: LENGTH(
    FOR v IN 1..20 OUTBOUND "customers/ada" follows RETURN 1
  ),
  each_edge_once_per_path: LENGTH(
    FOR v IN 1..20 OUTBOUND "customers/ada" follows
      OPTIONS { uniqueVertices: "none" }
      RETURN 1
  ),
  no_check: LENGTH(
    FOR v IN 1..20 OUTBOUND "customers/ada" follows
      OPTIONS { uniqueVertices: "none", uniqueEdges: "none" }
      RETURN 1
  )
}
```

```result
{"each_edge_once_per_path": 14, "each_vertex_once": 5, "no_check": 1890}
```

## Cost and limits {#cost}

- A step reads the edges of one vertex from the indexes on `_from` and
  `_to` that every edge collection is created with. The cost follows the
  part of the graph the walk visits, not the size of the collection.
- With the default options, a walk that names no path variable and has no
  `PRUNE` goes level by level and reads each level's vertices in one batch.
  Naming the path, `PRUNE` or `order: "dfs"` makes it read one vertex at a
  time, and a named path is copied at every step. Name `p` only in the
  queries that read it.
- A [[limit]] does not stop the walk: the traversal builds all its rows,
  then `SORT` and `LIMIT` apply. The maximum depth is what bounds it.
- The maximum depth itself has no ceiling. With the default options a deep
  walk ends as soon as no new vertex is found. With `uniqueVertices: "path"`
  or `"none"` the rows grow with the number of routes: a query that builds
  more than 5,000,000 rows (`SOLIDB_MAX_INTERMEDIATE_ROWS`) fails, as does
  one that runs past its time limit.
- [[explain]] does not describe a traversal: its plan lists no collection
  for it.

## Where a traversal can be written {#where}

Wherever a `FOR` can: first in the query, after another `FOR`, a `LET` or a
`FILTER`, and in a [[subqueries|subquery]]. Not after `SORT` or `LIMIT`.
`PRUNE` and `OPTIONS` belong to the traversal and come before any other
clause.

## Practical examples {#examples}

Who to suggest to Ada: the customers followed by the customers she
follows. Depth `2..2` leaves out the ones she follows already, since each
vertex is returned at its shortest distance only.

```sdbql
FOR v IN 2..2 OUTBOUND "customers/ada" follows
  SORT v.name
  RETURN v.name
```

```result
["Emma Schmidt", "Farid Haddad"]
```

Mutual follows: the customers Ada follows who follow her back. One
traversal each way, and what the two lists share:

```sdbql
LET following = (FOR v IN OUTBOUND "customers/ada" follows RETURN v.name)
LET followers = (FOR v IN INBOUND "customers/ada" follows RETURN v.name)
RETURN INTERSECTION(following, followers)
```

```result
["Chloé Lefèvre"]
```

The number of followers of each customer, most followed first:

```sdbql
FOR c IN customers
  LET followers = LENGTH(FOR v IN INBOUND c follows RETURN 1)
  SORT followers DESC, c.name
  LIMIT 3
  RETURN { name: c.name, followers }
```

```result
[
  {"followers": 2, "name": "Ada Morel"},
  {"followers": 1, "name": "Ben Okafor"},
  {"followers": 1, "name": "Chloé Lefèvre"}
]
```

## Paths, patterns and graph analytics {#graph-analytics}

[[shortest-path]] finds the way between two given vertices, and [[match]]
writes a simple traversal as a pattern. Measures over a whole graph are
functions with their own pages: [[PAGERANK]] and [[DEGREE_CENTRALITY]]
rank the vertices of an edge collection, and [[NEIGHBORS]] returns the
vertices around a set of start vertices as one array.
[Graphs and edges](/docs/graphs) explains how to create edge collections
and named graphs.
