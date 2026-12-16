# Quantified array membership

`RETURN @a ALL IN @b` checks each left element using SDBQL equality.
An empty left array satisfies ALL and NONE and fails ANY. Either operand
being a non-array makes quantified IN and NOT IN false. Duplicates on the
left each count towards AT LEAST.

For repeated probes of a shared array with at least 16 elements, the fifth
probe normally builds a lookup index. Set operations and large subset checks
can build it earlier. The executor can reuse an index across rows for a
bind parameter, a path into a bind or shared LET value, or a flat array
literal on the right of a quantified comparison.

[Array searches](array-search.md) can share this lookup with `IN`.
`INDEX_OF` and the index form of `POSITION` visit candidates in source
order so that duplicate values return the first matching position.

In `d.scopes ANY IN @policy[d.group]`, each distinct array selected from
the bound object gets its own lookup. This also applies to array indexing
such as `@policy.groups[d.number]`. The path must resolve by reference.
A key computed by a function may require a temporary value and lose reuse.
A new LET value under the same name starts fresh. A field of a row-local
document normally gets only a local index.

For two arrays, ANY IN, NONE IN, ALL NOT IN and AT LEAST with IN and a
threshold greater than zero and at most one depend only on whether the
arrays overlap. A short right array can probe the shared left array.
For example, both `@allowed ANY IN d.scopes` and `d.scopes ANY IN @allowed`
can read the document array directly from stored bytes. Higher thresholds
still count duplicate occurrences on the left.

For large subset checks such as ALL IN, CONTAINS_ALL and two-array
`LENGTH(MINUS(a,b)) == 0`, the first search can locate the start of a run.
If the next string ID matches the previous position or a neighbor in either
direction, that match needs no index. At a gap, lookup resumes against
the full array. The arrays need no sorting.

For fixed-size values, expected time is O(a+b) for one comparison. Long
collision chains can still cost O(a×b). The index checks equality recursively
and retains every candidate. It allocates a link per position only when a
fingerprint repeats, saving 338,080 bytes for 42,260 distinct fingerprints
on a 64-bit build. Memory grows with the sum of the lengths of the indexed
lists in one execution. Indexes have no write cost and expire at query reset.

## Indexed lookup and equality

Scalar IN, quantified IN, CONTAINS_ANY and CONTAINS_ALL check each
candidate using the same equality as a linear scan. For example, with
`x = 9007199254740993` and an array containing both the integer
`9007199254740992` and the float `9007199254740992.0`, SDBQL matches
the float. Discarding it as a duplicate of the first integer loses that
match. The index retains both candidates, in either order. The same
rule applies inside objects, arrays and memoized subquery results.

For two arrays, `CONTAINS_ANY(d.scopes, @policy.allowed)` can reuse
the same lookup as `CONTAINS_ANY(@policy.allowed, d.scopes)`.
`CONTAINS_ALL(@policy.allowed, d.scopes)` checks that every document
scope is allowed. Reversing those arguments changes the question.

Eligible typed scans borrow the constant array and read each stored
element from MessagePack until the answer is known. This covers ANY,
ALL, NONE and AT LEAST with IN or NOT IN, both orders of CONTAINS_ANY
and a constant first argument for CONTAINS_ALL. Nested element values
are decoded as needed. Non-array inputs to the functions go through
ordinary evaluation to preserve text, null and error handling. Dynamic
expressions and unsupported query shapes can still use the ordinary
evaluator. No index is persisted or shared between queries.

## Reusing a bound array in set operations

`MINUS(d.scopes, @policy.ids)`, its alias DIFFERENCE, INTERSECTION and
REMOVE_VALUES can reuse the index for a large second argument. MINUS
and INTERSECTION can also reuse later arguments. With two arrays,
INTERSECTION_COUNT can reuse either side when the result agrees with
counting distinct matches from the first array. The first array always
determines output order. REMOVE_VALUES preserves duplicate survivors.

The executor hashes each candidate once with a seed local to the index.
It checks full equality on a hash match. A set operation that visits
every item can build the index immediately when both arrays have at least
16 elements. Additional arrays that might never be probed still get
validated. Their indexes are built lazily. Each reused index holds positions
for its array until the query ends, with no additional work on writes.

## Counting or testing a set

For array inputs, these queries check whether all scopes are allowed or
whether any scope is allowed, respectively.

```sdbql
FOR d IN actions FILTER LENGTH(MINUS(d.scopes, @allowed)) == 0 RETURN d._key
```

```sdbql
FOR d IN actions FILTER LENGTH(INTERSECTION(d.scopes, @allowed)) > 0 RETURN d._key
```

Scalar LENGTH and COUNT applied directly to MINUS, DIFFERENCE, INTERSECTION,
UNION, UNION_DISTINCT or REMOVE_VALUES can count without copying the
result array. Distinct counts can still require memory for distinct keys.
REMOVE_VALUES counts every surviving occurrence. The aggregate forms
inside COLLECT are unchanged.

Comparisons that only need emptiness can stop at the first qualifying
value. These include `== 0`, `!= 0`, `> 0`, `<= 0`, `< 1`, `>= 1` and their
reversed forms with literal bounds. This also applies to INTERSECTION_COUNT
and UNION_COUNT. All input expressions still run in order, and the original
arity, type and null rules apply. In particular, `LENGTH(REMOVE_VALUES(null, []))`
is zero. A missing scope list in MINUS can produce an error.

Typed scans support two-array emptiness checks for MINUS, DIFFERENCE
and REMOVE_VALUES with the stored field first and the constant second.
INTERSECTION and INTERSECTION_COUNT accept the stored field on either
side. The ordinary evaluator handles non-array fields.

## Short arrays per stored document

```sdbql
FOR d IN actions
  FILTER d.scopes ANY IN @allowed
  COLLECT WITH COUNT INTO n
  RETURN n
```

The `per_document_timings` test uses 42,260 distinct bound strings. Each
document has two IDs. The first is absent and the second is absent or
matches the final allowed ID, alternating by document. Half the documents
match. The times include the scan and building the index on each execution.
The direct executor bypasses the result cache. One warm-up, then 21 runs
on a Ryzen 7 255 using the CI profile. Each cell gives median / p95 in ms.

| Documents | v3.8.1 | v3.8.2 shared index |
|---:|---:|---:|
| 256 | 392.02 / 399.64 | 3.24 / 3.94 |
| 10,000 | unmeasured | 8.85 / 9.51 |
| 408,000 | unmeasured | 217.52 / 227.19 |

The tests check lazy construction, reuse across cloned contexts, cache
reset, changed bindings and missing parameters. For a computed list that
is constant across a scan, bind it with LET before FOR.

## Unreleased measurements

Ryzen 7 255, one warm-up and 21 measured executions, median / p95 in
milliseconds (11th and 20th sorted values). All direct executor runs
use the CI profile with the result cache bypassed.

### Permission lists on either side

The `permission_lookup_timings` test uses 256 documents with the two
scopes described above. The bind `@p` contains two separate copies of
the 42,260 IDs. The last query alternates between them. The LET case
includes binding `LET policy = @p`. A separate correctness test alternates
between lists with different permissions.

| Filter | 9c2eaf59 | Optimized |
|---|---:|---:|
| `@p.a ANY IN d.scopes` | 138.45 / 141.28 | .525 / .734 |
| `@p.a NONE IN d.scopes` | 138.38 / 141.38 | .521 / .541 |
| `@p.a ALL NOT IN d.scopes` | 139.43 / 144.45 | .522 / .563 |
| `d.scopes ANY IN policy.a` | 23.27 / 24.94 | 3.35 / 3.54 |
| `d.scopes ANY IN @p[d.group]` | 22.60 / 23.97 | 1.49 / 2.06 |

On 408,000 documents the typed scan took 11.35 / 12.41 ms for
`d.scopes ANY IN @allowed` and 11.48 / 12.35 ms with the operands reversed.
These synthetic counts exclude transport and application work.

### Ordered and shuffled subset checks

For 42,260 reversed IDs, the same-profile baseline at 9c2eaf59 measured
1.407 / 1.453 ms for ALL IN and 1.036 / 1.065 ms for the MINUS emptiness
check. The optimized build gave the results below. The shuffled cases use
the same seeded permutation, with one replacement for each miss case.
The middle slice contains 20,000 consecutive IDs starting at position
10,001. No other input array is shortened.

| Input | `@a ALL IN @b` | `LENGTH(MINUS(@a, @b)) == 0` |
|---|---:|---:|
| Same order | .109 / .151 | .105 / .114 |
| Reversed | .274 / .278 | .276 / .301 |
| Middle slice | .073 / .081 | .069 / .077 |
| Shuffled | 1.255 / 1.713 | 1.268 / 1.613 |
| First item missing | .020 / .040 | .020 / .026 |
| Last item missing | 1.222 / 1.306 | 1.200 / 1.436 |

### Set lengths and empty-set checks at 9c2eaf59

The same `per_document_timings` test ran before and after the change,
with typed scans enabled. Each expression filters 408,000 stored documents
against 42,260 IDs and returns a count of 204,000. For the MINUS case,
the allowed list replaces its first ID with the common first scope so
that the second ID decides whether the document passes.

| Filter | 6b1d0e76 | With direct checks |
|---|---:|---:|
| `LENGTH(MINUS(d.scopes, @allowed)) == 0` | 285.76 / 293.06 | 13.61 / 19.06 |
| `LENGTH(INTERSECTION(d.scopes, @allowed)) > 0` | 282.59 / 326.52 | 13.90 / 16.38 |
| `d.scopes ANY IN @allowed` | 13.07 / 15.12 | 12.99 / 15.00 |

For `set_length_timings`, each array contains 42,260 strings. Arrays
`@a` and `@b` are disjoint. Array `@c` has the same IDs in the same order
as `@a`. This makes the first item decisive for each emptiness test below.

| Expression | 6b1d0e76 | With direct checks |
|---|---:|---:|
| `LENGTH(MINUS(@a, @b))` | 6.34 / 7.13 | 1.95 / 2.15 |
| `LENGTH(MINUS(@a, @b)) == 0` | 6.14 / 7.56 | .021 / .025 |
| `LENGTH(INTERSECTION(@a, @c))` | 6.92 / 7.61 | 2.41 / 2.63 |
| `LENGTH(INTERSECTION(@a, @c)) > 0` | 6.76 / 8.04 | .00098 / .00102 |
| `INTERSECTION_COUNT(@a, @c) != 0` | 5.46 / 6.62 | .00093 / .00102 |
| `COUNT(REMOVE_VALUES(@a, @b))` | 2.52 / 2.91 | .666 / .709 |
| `LENGTH(UNION(@a, @b))` | 10.30 / 11.86 | 1.71 / 3.59 |

When all the IDs match in reverse order, proving that MINUS is empty
requires checking the whole first array. That case took 1.08 / 1.12 ms
after the change, compared with 1.01 / 1.04 ms in the previous run below.
The first probe can now exit before building an index. A successful
subset check still pays for that initial linear search.

### Earlier measurements at 6b1d0e76

The direct executor benchmark ran with typed collection disabled and
enabled on the same data and CI build. Both paths reuse the permission index within each query.
The typed plan can also use parallel partitions. For comparison, the same
typed scan over 408,000 rows took 18.64 / 22.33 ms on fa9cf7c8.

| Documents | Ordinary evaluation | Typed scan |
|---:|---:|---:|
| 256 | .593 / .886 | .546 / .569 |
| 10,000 | 4.61 / 5.10 | 1.79 / 1.93 |
| 408,000 | 174.03 / 181.62 | 11.62 / 11.96 |

#### Set operations

The direct executor ran the same benchmark on fa9cf7c8 and the optimized
code with the CI profile. Each `per_row_set_timings` query processes
64 rows with three IDs each. Two identical misses surround a match at
the end of the 42,260-element `@policy.ids` array. The test checks the
full result of every row. The timings are for the entire query.

| Operation | fa9cf7c8 | Optimized |
|---|---:|---:|
| MINUS | 163.25 / 175.12 | .532 / .762 |
| INTERSECTION | 171.89 / 192.70 | .530 / .536 |
| INTERSECTION_COUNT | 40.50 / 43.58 | .532 / .547 |
| REMOVE_VALUES | 163.25 / 218.48 | .539 / .561 |

For one reversed array against a second bound array, the same-profile
baseline at 42,260 IDs was 5.86 / 5.90 ms for ALL IN and 5.21 / 5.28 ms
for `LENGTH(MINUS(@a, @b)) == 0`. The table shows the optimized build.

| N | ALL IN | MINUS | ANY IN | NONE IN |
|---:|---:|---:|---:|---:|
| 8 | .00091 / .00108 | .00123 / .00144 | .00077 / .00082 | .00077 / .00079 |
| 2,000 | .057 / .065 | .039 / .039 | .0051 / .0054 | .0051 / .0051 |
| 10,000 | .295 / .304 | .206 / .217 | .022 / .023 | .023 / .027 |
| 20,000 | .612 / .622 | .446 / .449 | .044 / .044 | .044 / .044 |
| 42,260 | 1.36 / 1.42 | 1.01 / 1.04 | .090 / .093 | .090 / .094 |

#### Server measurements

For the server comparison run
`python3 benchmarks/sdbql_38.py --membership BINARY` for each binary.
This measures server-reported execution time on 256 documents with the
same two scopes and 42,260 allowed strings. The harness disables the result
cache, rotates query order and checks for 128 matches on every execution.
The 3.8.2 figures are historical measurements of the installed binary
(35709c01). The last two columns compare binaries built locally with the
same CI profile.

| Filter | 3.8.2 | fa9cf7c8 | Optimized |
|---|---:|---:|---:|
| `d.scopes ANY IN @allowed` | 4.83 / 6.35 | 4.06 / 4.45 | 1.24 / 1.27 |
| `d.scopes ANY IN @policy.allowed` | 61.48 / 68.91 | 4.15 / 4.91 | 1.21 / 1.37 |
| `CONTAINS_ANY(d.scopes, @allowed)` | 170.84 / 242.93 | 4.17 / 4.57 | 1.24 / 1.38 |
| `CONTAINS_ANY(@allowed, d.scopes)` | 7.81 / 10.09 | 4.19 / 4.54 | 1.18 / 1.35 |
| `d.scopes ANY IN ids` with `LET ids = @allowed` | 5.54 / 6.69 | 5.27 / 5.73 | 2.35 / 2.86 |

These synthetic checks exclude transport and the application's revision
checks, row policies and aggregate publication. They cannot establish an end-to-end latency bound for Tenacy.

## Original single-comparison benchmark (v3.8.1)

Run `cargo test --profile ci -p solidb-sdbql --test quantified_in -- --include-ignored --nocapture --test-threads=1`.
The correctness test uses linear membership as the reference for IN and
NOT IN, all four quantifiers, missing first/last keys, duplicates, empty,
small and mixed arrays, null, signed zero, nested objects and large numbers.

Ryzen 7 255, direct executor, parsed query and two bound arrays reused,
no result cache or transport. One warm-up and 21 measured executions per
cell, median / p95 (11th / 20th sorted sample), milliseconds. The baseline
used the same harness on fc21f814. Other builds ran during part of the
baseline. These are local observations, independent of the ser9 figures.

| N | ALL IN before | ALL IN after | MINUS after | ANY IN after | NONE IN after |
|---:|---:|---:|---:|---:|---:|
| 8 | .00172 / .00202 | .00124 / .00169 | .00155 / .00189 | .00106 / .00124 | .00108 / .00110 |
| 2,000 | 8.91 / 9.54 | .401 / .426 | .083 / .088 | .130 / .140 | .132 / .142 |
| 10,000 | 222.93 / 229.05 | 2.35 / 2.59 | .453 / .470 | .686 / .716 | .716 / 1.05 |
| 20,000 | 909.08 / 944.75 | 5.46 / 6.72 | 1.16 / 1.63 | 1.45 / 1.59 | 1.41 / 1.59 |
| 42,260 | 4085 / 5606 | 12.01 / 13.51 | 2.37 / 3.00 | 3.04 / 3.21 | 3.20 / 4.22 |

b contains distinct strings starting at xl20-P000001, a reverses b.
ALL IN and `LENGTH(MINUS(@a, @b)) == 0` return true. ANY returns true
and NONE false on their first probe. MINUS is timed only as a reference.
