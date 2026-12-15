# Quantified array membership

`RETURN @a ALL IN @b` checks each left element using SDBQL equality.
An empty left array satisfies ALL and NONE and fails ANY. Either operand
being a non-array makes quantified IN and NOT IN false. Duplicates on the
left each count towards AT LEAST.

For a right array of at least 64 elements, the fifth probe builds an
index. Probes accumulate across rows for a bound parameter, a shared LET
binding or a flat array literal, even for one-element left arrays. The
executor borrows these arrays and discards the index at the next execution.
A different binding under the same name starts fresh. For computed
right operands such as a field of the current document, the index is
local to the comparison and requires at least 16 left elements. Hash matches are
checked recursively, including numeric equality in objects. Keeping all
positions avoids losing a match when two different integers round to the
same float. Expected time is O(a+b) for fixed-size values, additional
space O(b). Long collision chains can still cost O(a×b). No write cost.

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
