title: Shortest paths
summary: Finds a way between two vertices: the shortest one, all the shortest ones, the cheapest few, or every one within a length.
group: Graphs
order: 61
syntax: FOR vertex[, edge[, path]] IN SHORTEST_PATH | ALL_SHORTEST_PATHS | K_SHORTEST_PATHS | K_PATHS start TO target OUTBOUND | INBOUND | ANY edges [OPTIONS { … }]
keep: true

A path search is a `FOR` that looks for a way from one vertex to another
along the edges of an edge collection. Where a [[traversals|traversal]]
returns the vertices around a start vertex, a path search is given both
ends and returns the paths between them, one row per path.

```sdbql
FOR v, e, p IN SHORTEST_PATH "customers/ada" TO "customers/dmitri" OUTBOUND follows
  RETURN p.vertices
```

```result
[
  [
    "customers/ada",
    "customers/chloe",
    "customers/farid",
    "customers/dmitri"
  ]
]
```

Ada follows Chloé, who follows Farid, who follows Dmitri.

Four keywords share this shape:

| Keyword | Returns | `OPTIONS` it reads |
|---|---|---|
| `SHORTEST_PATH` | one path, the shortest | `weight` |
| `ALL_SHORTEST_PATHS` | every path with the fewest edges | none |
| `K_SHORTEST_PATHS` | up to `k` paths, the cheapest first | `k` (default 3), `weight` |
| `K_PATHS` | every path of `min` to `max` edges, up to `limit` of them | `min` (1), `max` (5), `limit` (100) |

## One row per path {#rows}

Each row is a whole path, and the three variables describe it:

- the first is the target vertex, a document;
- the second is the last edge of the path, a document, or `null` when the
  path has no edge;
- the third is the path, `{ vertices, edges, weight }`: the ids of the
  vertices from start to target, the edge documents in the same order, and
  the number of edges, or the sum of their weights when `weight` is given.

```sdbql
FOR v, e, p IN SHORTEST_PATH "customers/ada" TO "customers/dmitri" OUTBOUND follows
  RETURN {
    target: v.name,
    last_edge: e._key,
    vertices: p.vertices,
    edges: p.edges[*]._key,
    weight: p.weight
  }
```

```result
[
  {
    "edges": ["f2", "f5", "f7"],
    "last_edge": "f7",
    "target": "Dmitri Petrov",
    "vertices": [
      "customers/ada",
      "customers/chloe",
      "customers/farid",
      "customers/dmitri"
    ],
    "weight": 3.0
  }
]
```

Two things differ from what the same words do elsewhere. In AQL a shortest
path gives one row per vertex; here the steps are read from the path
variable. And `p.vertices` holds ids, where the path of a
[[traversals|traversal]] holds documents. `DOCUMENT` turns the ids into
documents:

```sdbql
FOR v, e, p IN SHORTEST_PATH "customers/ada" TO "customers/dmitri" OUTBOUND follows
  RETURN DOCUMENT(p.vertices)[*].name
```

```result
[
  ["Ada Morel", "Chloé Lefèvre", "Farid Haddad", "Dmitri Petrov"]
]
```

The start and the target are written like the start vertex of a traversal:
an id such as `"customers/ada"`, a document, a
[[bind-variables|bind variable]] or any expression that gives one of them.

## Direction {#direction}

`OUTBOUND` follows the edges from `_from` to `_to`, `INBOUND` from `_to` to
`_from`, and `ANY` takes them either way. Nobody Dmitri follows leads to
Ada, so the outbound search finds nothing; walking the edges backwards
does:

```sdbql
FOR v, e, p IN SHORTEST_PATH "customers/dmitri" TO "customers/ada" INBOUND follows
  RETURN p.vertices
```

```result
[
  [
    "customers/dmitri",
    "customers/farid",
    "customers/chloe",
    "customers/ada"
  ]
]
```

The direction is written after the target, as above, or before the keyword
as AQL does (from 3.4.0):

```sdbql
FOR v, e, p IN OUTBOUND SHORTEST_PATH "customers/ada" TO "customers/dmitri" follows
  RETURN LENGTH(p.edges)
```

```result
[3]
```

Once, not twice:

```sdbql
FOR v, e, p IN OUTBOUND SHORTEST_PATH "customers/ada" TO "customers/dmitri" OUTBOUND follows
  RETURN p.vertices
```

```error
The direction is written once: before SHORTEST_PATH or after the target vertex
```

The edge collection is named as in a traversal: one collection, or
`GRAPH name` for a named graph, which stands for its first edge collection.

## When there is no path {#no-path}

The search returns no row. It is not an error, and neither is an id that
names no document.

```sdbql
FOR v, e, p IN SHORTEST_PATH "customers/dmitri" TO "customers/ada" OUTBOUND follows
  RETURN p.vertices
```

```result
[]
```

In a [[subqueries|subquery]], `FIRST` turns "no row" into `null`. Here is
how far each customer is from Farid, along the edges Farid can follow:

```sdbql
FOR c IN customers
  LET path = FIRST(
    FOR v, e, p IN SHORTEST_PATH "customers/farid" TO c OUTBOUND follows
      RETURN p
  )
  SORT c.name
  RETURN { name: c.name, edges: path ? LENGTH(path.edges) : null }
```

```result
[
  {"edges": null, "name": "Ada Morel"},
  {"edges": null, "name": "Ben Okafor"},
  {"edges": null, "name": "Chloé Lefèvre"},
  {"edges": 1, "name": "Dmitri Petrov"},
  {"edges": null, "name": "Emma Schmidt"},
  {"edges": 0, "name": "Farid Haddad"}
]
```

From a vertex to itself there is one path, with no edge and a weight of 0.

## ALL_SHORTEST_PATHS {#all-shortest-paths}

When several paths tie for the fewest edges, `SHORTEST_PATH` returns one of
them, and not a particular one. `ALL_SHORTEST_PATHS` returns them all. Ada
follows Chloé and Chloé follows Ada: with `ANY`, either edge starts a way
to Farid.

```sdbql
FOR v, e, p IN ALL_SHORTEST_PATHS "customers/ada" TO "customers/farid" ANY follows
  RETURN { vertices: p.vertices, edges: p.edges[*]._key }
```

```result
[
  {
    "edges": ["f2", "f5"],
    "vertices": ["customers/ada", "customers/chloe", "customers/farid"]
  },
  {
    "edges": ["f4", "f5"],
    "vertices": ["customers/ada", "customers/chloe", "customers/farid"]
  }
]
```

Two paths that go through the same vertices by different edges are two
paths. `ALL_SHORTEST_PATHS` counts edges: it does not read `weight`.

## K_SHORTEST_PATHS {#k-shortest-paths}

`K_SHORTEST_PATHS` returns the best path, then the next best, up to
`OPTIONS { k: n }` of them, 3 when `k` is not given. Its paths differ by
their vertices: the same vertices through another edge is not a new path
here.

```sdbql
FOR v, e, p IN K_SHORTEST_PATHS "customers/ben" TO "customers/emma" ANY follows
  OPTIONS { k: 2 }
  RETURN { vertices: p.vertices, weight: p.weight }
```

```result
[
  {"vertices": ["customers/ben", "customers/emma"], "weight": 1.0},
  {
    "vertices": ["customers/ben", "customers/ada", "customers/emma"],
    "weight": 2.0
  }
]
```

## K_PATHS {#k-paths}

`K_PATHS` returns every path from start to target that has between `min`
and `max` edges and passes through no vertex twice. The defaults are 1 and
5, and `limit` (100) caps the number of paths.

```sdbql
FOR v, e, p IN K_PATHS "customers/ada" TO "customers/emma" ANY follows
  RETURN { vertices: p.vertices, edges: LENGTH(p.edges) }
```

```result
[
  {
    "edges": 2,
    "vertices": ["customers/ada", "customers/ben", "customers/emma"]
  },
  {"edges": 1, "vertices": ["customers/ada", "customers/emma"]}
]
```

The paths come in the order the search finds them, which is not shortest
first: sort on `p.weight` when the order matters. `min` leaves the short
ones out:

```sdbql
FOR v, e, p IN K_PATHS "customers/ada" TO "customers/emma" ANY follows
  OPTIONS { min: 2, max: 4 }
  RETURN p.vertices
```

```result
[
  ["customers/ada", "customers/ben", "customers/emma"]
]
```

## Weights {#weights}

Without options every edge counts 1 and the shortest path is the one with
the fewest edges. `OPTIONS { weight: "field" }` reads the cost of each edge
from that field instead, and the search minimises the sum. An edge that
does not have the field counts 1.

Give one edge of the sample graph a cost, the one from Emma to Ada:

```sdbql
UPDATE "f6" WITH { distance: 5 } IN follows
  RETURN { from: NEW._from, to: NEW._to, distance: NEW.distance }
```

```result
{"distance": 5, "from": "customers/emma", "to": "customers/ada"}
```

By number of edges, the shortest way from Ada to Emma, edges taken either
way, is still that edge:

```sdbql
FOR v, e, p IN SHORTEST_PATH "customers/ada" TO "customers/emma" ANY follows
  RETURN { vertices: p.vertices, weight: p.weight }
```

```result
[
  {"vertices": ["customers/ada", "customers/emma"], "weight": 1.0}
]
```

By `distance` it costs 5, and going through Ben costs 2:

```sdbql
FOR v, e, p IN SHORTEST_PATH "customers/ada" TO "customers/emma" ANY follows
  OPTIONS { weight: "distance" }
  RETURN { vertices: p.vertices, weight: p.weight }
```

```result
[
  {
    "vertices": ["customers/ada", "customers/ben", "customers/emma"],
    "weight": 2.0
  }
]
```

`K_SHORTEST_PATHS` reads `weight` too, and orders its paths by it:

```sdbql
FOR v, e, p IN K_SHORTEST_PATHS "customers/ben" TO "customers/emma" ANY follows
  OPTIONS { k: 2, weight: "distance" }
  RETURN { vertices: p.vertices, weight: p.weight }
```

```result
[
  {"vertices": ["customers/ben", "customers/emma"], "weight": 1.0},
  {
    "vertices": ["customers/ben", "customers/ada", "customers/emma"],
    "weight": 6.0
  }
]
```

A weight must be a number, zero or more. Anything else stops the search:

```sdbql
FOR v, e, p IN SHORTEST_PATH "customers/ada" TO "customers/emma" ANY follows
  OPTIONS { weight: "_key" }
  RETURN p.weight
```

```error
Query execution error: SHORTEST_PATH: weight field '_key' must be a non-negative number
```

## OPTIONS that are not read are not reported {#options}

The options of a path search are not checked. A misspelt key is ignored,
and so is a value that is not written in the query: the name of the weight
field cannot come from a bind variable. The query below asks for
`distance` and gets the path with the fewest edges, with no warning:

```sdbql
FOR v, e, p IN SHORTEST_PATH "customers/ada" TO "customers/emma" ANY follows
  OPTIONS { weight: @field }
  RETURN { vertices: p.vertices, weight: p.weight }
```

```bind
{"field": "distance"}
```

```result
[
  {"vertices": ["customers/ada", "customers/emma"], "weight": 1.0}
]
```

When a weighted search returns a weight that looks like a count of edges,
check the spelling of the options first. `PRUNE` and the options of a
traversal (`uniqueVertices`, `order`) do not apply to a path search: `PRUNE`
is a parse error.

## K_SHORTEST_PATHS with ANY can miss paths {#k-shortest-any}

`K_SHORTEST_PATHS` looks for the next path by setting aside an edge of the
last one found. When that edge was walked against its direction, which
only `ANY` allows, it is not set aside: the search finds the same path
again and stops. From Ada to Emma the first path walks the edge from Emma
to Ada backwards, and the way through Ben is not returned:

```sdbql
FOR v, e, p IN K_SHORTEST_PATHS "customers/ada" TO "customers/emma" ANY follows
  RETURN p.vertices
```

```result
[
  ["customers/ada", "customers/emma"]
]
```

`K_PATHS` finds both. With `ANY`, prefer it, sorted on `p.weight`:

```sdbql
FOR v, e, p IN K_PATHS "customers/ada" TO "customers/emma" ANY follows
  SORT p.weight
  RETURN p.vertices
```

```result
[
  ["customers/ada", "customers/emma"],
  ["customers/ada", "customers/ben", "customers/emma"]
]
```

## Cost and limits {#cost}

- A search reads the edges of the vertices it visits from the indexes on
  `_from` and `_to`, as a traversal does: it does not load the edge
  collection.
- `SHORTEST_PATH` without `weight` searches from both ends at once and
  reads only where the edges lead, then fetches the edges of the path it
  found. The three others, and a weighted `SHORTEST_PATH`, read the edge
  documents as they go.
- `k` and `limit` are capped at 256 (`SOLIDB_MAX_PATHS`), and
  `ALL_SHORTEST_PATHS` returns at most that many paths. `max` is capped at
  64 edges.
- `K_PATHS` enumerates paths: on a dense graph their number grows very fast
  with `max`. Keep `max` low and let `limit` stop the search.
