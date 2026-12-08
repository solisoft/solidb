title: Recipes
summary: Problems solved in one query: spikes in a series, a conversion funnel, text ready for a RAG, nearby points, delivery dates, input checks, a correlation, a series fit for a chart.
group: Recipes
order: 80

Each recipe starts from a question, answers it with one query on the
[sample data](/docs/sdbql/sample-data), and links to the pages of the
functions it uses. Copy a query, change the collection and the field names,
and it works on your data.

## Spot a spike in a time series {#spikes}

Which hours were far from the hours just before them? [[ZSCORE]] with a
window scores each reading against the readings of the window that precede
it: a score of 3 means three standard deviations away. Group the readings by
store with [[collect]] first, so that each store is compared with itself.

```sdbql
FOR f IN footfall
  COLLECT store = f.store INTO readings = { t: f.ts, v: f.visitors }
  FOR p IN ZSCORE(readings, "3h")
    FILTER p.v != null AND ABS(p.v) >= 3
    LET visitors = FIRST(FOR r IN readings FILTER r.t == p.t RETURN r.v)
    SORT store, p.t
    RETURN { store, at: p.t, visitors, score: ROUND(p.v, 2) }
```

```result
[
  {
    "at": "2024-12-06T12:00:00Z",
    "score": 5.33,
    "store": "lyon",
    "visitors": 31
  },
  {
    "at": "2024-12-06T14:00:00Z",
    "score": -3.5,
    "store": "lyon",
    "visitors": 22
  },
  {
    "at": "2024-12-06T14:00:00Z",
    "score": -4.12,
    "store": "paris",
    "visitors": 35
  }
]
```

`ZSCORE` keeps the shape of the series and puts the score in `v`, so the
visitors are looked up again by time. The first two readings of a store have
no score, and neither has Lyon's missing reading at 11:00: test for `null`
before comparing. A window of three hours holds three readings at most; on a
real series, give it enough points for a deviation to mean something, such
as `"7d"` of hourly readings.

## Measure a conversion funnel {#funnel}

How many users went from a view to a cart, then to a checkout, within an
hour? [[FUNNEL]] follows each user's events in time order and counts who
reaches each step. [[FORMAT]] writes the report lines.

```sdbql
LET evs = (FOR e IN events RETURN e)
FOR s IN FUNNEL(evs, ["view", "add_to_cart", "checkout"], "1h", { by: "user" })
  RETURN FORMAT("%d. %-12s users: %d (%.1f%% of the start)", s.index, s.step, s.count, s.rate * 100)
```

```result
[
  "1. view         users: 3 (100.0% of the start)",
  "2. add_to_cart  users: 2 (66.7% of the start)",
  "3. checkout     users: 1 (33.3% of the start)"
]
```

Ben added a book to his cart more than an hour after his first view, so he
stops at the first step, and Emma's checkout, two hours after her first
view, does not count. Without the window, three users reach the cart and two
the checkout. Each
step also has `step_rate`, the share of the step before it. For the share of
a cohort that comes back week after week, see [[RETENTION]].

## Prepare a page for retrieval (RAG) {#rag}

Before a page can be searched by meaning, it is cut into pieces small enough
to embed. [[STRIP_HTML]] keeps the text a browser would show, and
[[TEXT_CHUNK]] cuts it at paragraphs, sentences or words, here into pieces of
80 characters at most, each starting with about the last 20 characters of
the piece before, in whole words, so that a sentence cut in two keeps its
context.

```sdbql
LET page = "<h1>Returns</h1><p>You can return a book within 30 days.</p><p>Bring the receipt &amp; the book to any of our stores. Refunds go back to the card used to pay.</p><ul><li>Lyon</li><li>Paris</li></ul>"
FOR chunk IN TEXT_CHUNK(STRIP_HTML(page), 80, 20)
  RETURN { length: LENGTH(chunk), chunk }
```

```result
[
  {
    "chunk": "Returns\n\nYou can return a book within 30 days.",
    "length": 46
  },
  {
    "chunk": "within 30 days.\n\nBring the receipt & the book to any of our stores.",
    "length": 67
  },
  {
    "chunk": "any of our stores. Refunds go back to the card used to pay.\n\nLyon\nParis",
    "length": 71
  }
]
```

Store each piece with its embedding ([[EMBED]], or the
[embedding pipeline](/docs/vector-search)) in a collection of its own.

When the pieces come back from a search, the closest ones are often near
copies of each other. [[MMR]] picks results that are close to the question
and unlike each other. Below, the three closest books include two of
science fiction; `MMR` keeps the first and adds a fantasy book and a
history book.

```sdbql
LET query = [0.6, 0.5, 0.2, 0.3]
LET candidates = (FOR b IN books RETURN { title: b.title, embedding: b.embedding })
RETURN {
  closest: (FOR c IN candidates SORT VECTOR_SIMILARITY(c.embedding, query) DESC LIMIT 3 RETURN c.title),
  diverse: MMR(candidates, query, 3)[*].title
}
```

```result
{
  "closest": ["Dune", "Foundation", "Cosmos"],
  "diverse": ["Dune", "The Hobbit", "SPQR"]
}
```

`MMR` reads the vector in `embedding`; a fourth argument, from 0 to 1, says
how much closeness counts against variety.

## Group nearby points {#nearby}

Which stores are in the same area, and where is the middle of each area?
[[GEOHASH_ENCODE]] gives a point a short text, and points in one cell share
its first characters: group by a prefix. [[GEO_CENTROID]] and [[GEO_BBOX]]
then describe each group.

```sdbql
FOR s IN stores
  COLLECT cell = GEOHASH_ENCODE(s.location, 1) INTO group = s
  LET zone = GEO_MULTIPOINT(FOR g IN group RETURN [g.location.lon, g.location.lat])
  SORT cell
  RETURN {
    cell,
    stores: SORTED(group[*].city),
    centre: GEO_CENTROID(zone).coordinates,
    bbox: GEO_BBOX(zone),
    farthest_km: ROUND(MAX(FOR g IN group RETURN GEO_DISTANCE(g.location, GEO_CENTROID(zone))) / 1000)
  }
```

```result
[
  {
    "bbox": [-3.7038, 40.4168, -3.7038, 40.4168],
    "cell": "e",
    "centre": [-3.7038, 40.4168],
    "farthest_km": 0.0,
    "stores": ["Madrid"]
  },
  {
    "bbox": [2.3622, 45.7578, 13.405, 52.5245],
    "cell": "u",
    "centre": [6.8664, 49.04716666666667],
    "farthest_km": 600.0,
    "stores": ["Berlin", "Lyon", "Paris"]
  }
]
```

One character makes cells of thousands of kilometres, which suits four
stores across Europe. For shops in a city, take 5 characters (about 5 km) or
6 (about 1 km). Two points close to the edge of a cell can fall into two
cells: to find the neighbours of one point, use [[GEO_DISTANCE]] or
[[NEAR]] instead.

## Promise a delivery date {#delivery}

Five working days after the order, not counting weekends and public
holidays. [[HOLIDAYS]] lists the public holidays of a country in a year, in
the form [[DATE_ADD_BUSINESS_DAYS]] takes.

```sdbql
FOR o IN orders
  FILTER o.store IN ["lyon", "paris"] AND o.status != "cancelled"
  SORT o.placed_at
  LIMIT 3
  LET holidays = HOLIDAYS("FR", DATE_YEAR(o.placed_at))
  RETURN {
    order: o._key,
    placed: DATE_FORMAT(o.placed_at, "%a %-d %b"),
    without_holidays: DATE_FORMAT(DATE_ADD_BUSINESS_DAYS(o.placed_at, 5), "%a %-d %b"),
    with_holidays: DATE_FORMAT(DATE_ADD_BUSINESS_DAYS(o.placed_at, 5, holidays), "%a %-d %b")
  }
```

```result
[
  {
    "order": "o1",
    "placed": "Mon 4 Nov",
    "with_holidays": "Tue 12 Nov",
    "without_holidays": "Mon 11 Nov"
  },
  {
    "order": "o2",
    "placed": "Mon 18 Nov",
    "with_holidays": "Mon 25 Nov",
    "without_holidays": "Mon 25 Nov"
  },
  {
    "order": "o5",
    "placed": "Thu 21 Nov",
    "with_holidays": "Thu 28 Nov",
    "without_holidays": "Thu 28 Nov"
  }
]
```

The first order meets the 11th of November, a public holiday in France,
and arrives a day later. An order placed near the end of December can reach
into January: pass the holidays of both years,
`APPEND(HOLIDAYS("FR", 2024), HOLIDAYS("FR", 2025))`.

The same goes for a job that runs on working days. [[CRON_NEXT]] gives the
next run of a cron expression in a time zone, and [[CRON_MATCHES]] tells
whether a date is one of its runs:

```sdbql
LET job = "0 9 * * MON-FRI"
LET holidays = HOLIDAYS("FR", 2026)
RETURN {
  next_run: CRON_NEXT(job, "2026-12-22T12:00:00Z", "Europe/Paris"),
  runs_on_christmas: CRON_MATCHES(job, "2026-12-25T08:00:00Z", "Europe/Paris"),
  christmas_is_a_holiday: "2026-12-25" IN holidays
}
```

```result
{
  "christmas_is_a_holiday": true,
  "next_run": "2026-12-23T08:00:00.000Z",
  "runs_on_christmas": true
}
```

09:00 in Paris is 08:00 UTC in winter. Christmas is a Friday, so the cron
expression fires: test the date against the holidays before running the
job.

## Check what a form sent {#validation}

Which fields of a sign-up are wrong, with a message for each? The `IS_*`
functions check the format and the check digits of an identifier, and
[[FORMAT]] writes the message.

```sdbql
LET signups = [
  { name: "Ada", nir: "255201416802536", vat: "FR40303265045", iban: "FR7630006000011234567890189" },
  { name: "Ben", nir: "255131416802521", vat: "DE123456789", iban: "DE89370400440532013000" },
  { name: "Chloé", nir: null, vat: "FR00303265045", iban: "FR7630006000011234567890188" }
]
FOR s IN signups
  LET problems = [
    s.nir != null AND NOT IS_NIR(s.nir) ? FORMAT("NIR %s has a wrong key or date", s.nir) : null,
    NOT IS_VAT(s.vat) ? FORMAT("VAT number %s is not valid", s.vat) : null,
    NOT IS_IBAN(s.iban) ? FORMAT("IBAN %.4s… does not check out", s.iban) : null
  ]
  RETURN { name: s.name, problems: problems[* FILTER CURRENT != null] }
```

```result
[
  {"name": "Ada", "problems": []},
  {
    "name": "Ben",
    "problems": [
      "NIR 255131416802521 has a wrong key or date",
      "VAT number DE123456789 is not valid"
    ]
  },
  {
    "name": "Chloé",
    "problems": [
      "VAT number FR00303265045 is not valid",
      "IBAN FR76… does not check out"
    ]
  }
]
```

[[IS_NIR]] checks the French social security number, [[IS_VAT]] a VAT
number of the European Union or the United Kingdom, [[IS_IBAN]] a bank
account. `%.4s` keeps the first four characters of a value that should not
be shown in full. Run the same checks in a [[filter]] to find the stored
documents that need fixing.

## Find what goes with what {#correlation}

Does an order cost more because it holds more books? [[CORR]] gives the
correlation, from -1 to 1, [[REGR_R2]] the share of the variation the
number of books explains, and [[REGR_SLOPE]] what one more book adds. All
three are aggregates of [[collect]].

```sdbql
FOR o IN orders
  FILTER o.status != "cancelled"
  LET books = SUM(o.items[*].qty)
  COLLECT AGGREGATE r = CORR(o.total, books), r2 = REGR_R2(o.total, books), slope = REGR_SLOPE(o.total, books), n = COUNT(1)
  RETURN { orders: n, r: ROUND(r, 3), r2: ROUND(r2, 3), euros_per_book: ROUND(slope, 2) }
```

```result
[
  {"euros_per_book": 10.61, "orders": 9, "r": 0.83, "r2": 0.689}
]
```

The first argument is the value to explain, the second the one that
explains it, as in SQL. Nine orders are too few to conclude anything; the
query reads the same on a million.

## Average a gauge and draw it {#gauge}

A gauge is a value read now and then: visitors in a store, a temperature, a
stock level. [[AVG]] gives every reading the same weight; [[TIME_WEIGHTED_AVG]]
weighs each one by how long it lasted. [[LTTB]] keeps the points a chart
needs to show the same shape with fewer of them.

```sdbql
LET lyon = (FOR f IN footfall FILTER f.store == "lyon" SORT f.ts RETURN { t: f.ts, v: f.visitors })
RETURN {
  avg: ROUND(AVG(lyon[*].v), 2),
  time_weighted: ROUND(TIME_WEIGHTED_AVG(lyon), 2),
  for_a_chart: LTTB(lyon, 4)[*].t
}
```

```result
{
  "avg": 22.0,
  "for_a_chart": [
    "2024-12-06T09:00:00Z",
    "2024-12-06T10:00:00Z",
    "2024-12-06T12:00:00Z",
    "2024-12-06T14:00:00Z"
  ],
  "time_weighted": 21.2
}
```

The reading of 11:00 is missing, so the 18 visitors of 10:00 hold for two
hours, and the last reading, at 14:00, closes the series without weighing
anything: `(12 + 2 × 18 + 31 + 27) / 5` is 21.2. `LTTB` keeps the first and
the last points and, between them, those that change the line the most;
give it a few hundred points for a chart a few hundred pixels wide.
