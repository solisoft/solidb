# Quantified array membership

`RETURN @a ALL IN @b` checks each left element using SDBQL equality.
An empty left array satisfies ALL and NONE and fails ANY. Either operand
being a non-array makes quantified IN and NOT IN false. Duplicates on the
left each count towards AT LEAST.

For a right array of at least 16 elements, the fifth probe builds an
index. Probes accumulate across rows for a bound parameter, a static path
such as `@policy.allowed`, a shared LET binding or a flat array literal,
even for one-element left arrays. The
executor borrows these arrays and discards the index at the next execution.
A different binding under the same name starts fresh. For computed
right operands such as a field of the current document, the index is
local to the comparison and requires at least 16 left elements. Hash matches are
checked recursively, including numeric equality in objects. Keeping all
positions avoids losing a match when two different integers round to the
same float. Expected time is O(a+b) for fixed-size values, additional
space O(b). Long collision chains can still cost O(a×b). No write cost.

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

| Documents | v3.8.1 | Shared index |
|---:|---:|---:|
| 256 | 392.02 / 399.64 | 3.24 / 3.94 |
| 10,000 | unmeasured | 8.85 / 9.51 |
| 408,000 | unmeasured | 217.52 / 227.19 |

The tests check lazy construction, reuse across cloned contexts, cache
reset, changed bindings and missing parameters. For a computed list that
is constant across a scan, bind it with LET before FOR.

## Unreleased measurements

Ryzen 7 255, one warm-up and 21 measured executions, median / p95 in
milliseconds (11th and 20th sorted values). The direct executor benchmark
above now runs with typed collection disabled and enabled on the same
data and CI build. Both paths reuse the permission index within each query.
The typed plan can also use parallel partitions.

| Documents | Ordinary evaluation | Typed scan |
|---:|---:|---:|
| 256 | 3.06 / 3.84 | 3.14 / 3.98 |
| 10,000 | 8.66 / 9.04 | 4.91 / 5.14 |
| 408,000 | 223.66 / 240.58 | 17.91 / 20.71 |

For the server comparison run
`python3 benchmarks/sdbql_38.py --membership BINARY` for each binary.
This measures server-reported execution time on 256 documents with the
same two scopes and 42,260 allowed strings. The harness disables the result
cache, rotates query order and checks for 128 matches on every execution.
The baseline is the installed 3.8.2 binary (35709c01), the new binary uses
the CI profile. Build settings can affect the comparison.

| Filter | 3.8.2 | Unreleased |
|---|---:|---:|
| `d.scopes ANY IN @allowed` | 4.83 / 6.35 | 4.12 / 4.32 |
| `d.scopes ANY IN @policy.allowed` | 61.48 / 68.91 | 4.09 / 4.58 |
| `CONTAINS_ANY(d.scopes, @allowed)` | 170.84 / 242.93 | 4.08 / 4.80 |
| `CONTAINS_ANY(@allowed, d.scopes)` | 7.81 / 10.09 | 4.05 / 4.40 |
| `d.scopes ANY IN ids` with `LET ids = @allowed` | 5.54 / 6.69 | 5.31 / 5.68 |

For one reversed array against a second bound array, the direct executor
on the new build gave the following results.

| N | ALL IN | MINUS | ANY IN | NONE IN |
|---:|---:|---:|---:|---:|
| 8 | .00093 / .00103 | .00201 / .00219 | .00077 / .00079 | .00076 / .00078 |
| 2,000 | .246 / .366 | .215 / .222 | .0077 / .0105 | .0076 / .0146 |
| 10,000 | 1.30 / 1.55 | 1.14 / 1.18 | .035 / .036 | .035 / .042 |
| 20,000 | 2.67 / 2.72 | 2.37 / 2.39 | .070 / .076 | .071 / .081 |
| 42,260 | 5.85 / 5.91 | 5.20 / 5.37 | .145 / .154 | .149 / .157 |

MINUS takes longer here than in the historical measurements below.
The lookup now retains every candidate. These synthetic checks exclude
transport and the application's revision checks, row policies and aggregate
publication. They cannot establish an end-to-end latency bound for Tenacy.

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
