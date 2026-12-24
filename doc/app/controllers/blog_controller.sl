# Blog controller — release notes and deep dives, written as static views.
# Each post is app/views/blog/<slug>.html.slv, listed in posts() newest first.
# `show` only renders slugs from that list, so a bad :slug can't reach an
# arbitrary template. Adding a post = one view (with at least one
# <figure class="post-figure"><svg>) + one entry in posts() + its share card,
# rendered from that first figure by `tools/og/posts.py <slug>` and committed
# as public/images/blog/<slug>.png. tests/share_meta_spec.sl checks all three.

class BlogController < Controller
  # GET /blog
  def index
    posts = this.posts()
    render(
      "blog/index",
      {
        "title": "Blog — SoliDB",
        # Names the newest post, so a shared link to /blog shows what is new.
        "description": "Release notes and engineering deep dives from the SoliDB team. "
        + "Latest: #{posts[0]["title"]}",
        "posts": posts,
        "layout": "blog"
      }
    )
  end

  # GET /blog/:slug
  def show
    slug = params["slug"].to_s
    post = this.find_post(slug)
    return this.not_found() if post.nil?

    render(
      "blog/#{slug}",
      {
        "title": "#{post["title"]} — SoliDB Blog",
        "description": post["summary"],
        "post": post,
        # The layout's share tags read the post as `article`: in a view, an
        # unset `post` is not nil but the router's post() function.
        "article": post,
        "layout": "blog"
      }
    )
  end

  # GET /blog/feed.xml — Atom feed of every post.
  def feed
    base = this._site_origin() + "/blog"
    entries = this.posts().map do |post|
      url = "#{base}/#{post["slug"]}"
      "<entry><title>#{this.xml_escape(post["title"])}</title>" + "<link href=\"#{url}\"/><id>#{url}</id>"
      + "<updated>#{post["date"]}T00:00:00Z</updated>"
      + "<summary>#{this.xml_escape(post["summary"])}</summary></entry>"
    end
    latest = this.posts()[0]["date"]
    body = "<?xml version=\"1.0\" encoding=\"utf-8\"?>" + "<feed xmlns=\"http://www.w3.org/2005/Atom\">"
    + "<title>SoliDB Blog</title><link href=\"#{base}\"/>"
    + "<link rel=\"self\" href=\"#{base}/feed.xml\"/><id>#{base}</id>"
    + "<updated>#{latest}T00:00:00Z</updated>"
    + entries.join("")
    + "</feed>"
    return {
      "status": 200,
      "headers": {"Content-Type": "application/atom+xml; charset=utf-8"},
      "body": body
    }
  end

  # --- helpers -------------------------------------------------------------

  # Newest first. `date` is ISO (YYYY-MM-DD); `display_date` is what readers see.
  def posts
    return [
      {
        "slug": "chaos-testing-solidb-with-faults",
        "title": "How we chaos-test SoliDB's replication, sharding, and durability",
        "date": "2026-12-23",
        "display_date": "December 23, 2026",
        "summary": "Inside faults/, SoliDB's standalone black-box chaos harness: crash and LazyFS "
        + "power-loss tests, torn WAL corruption, Elle isolation checks, TCP relay partitions, "
        + "shard migrations, and zero-fallback chaos verification for documents, blobs, and columnar "
        + "collections — plus how it cut writer-cut failover from 11.5 s to 7.5 s.",
        "tags": ["Reliability", "Chaos testing", "Clustering"],
        "read_minutes": 10
      },
      {
        "slug": "splitting-solidb-into-eight-crates",
        "title": "Splitting a 220,000-line Rust database into eight crates",
        "date": "2026-11-29",
        "display_date": "November 29, 2026",
        "summary": "SoliDB grew into one ~220,000-line crate with 17 cross-module dependency cycles, ~159 "
        + "integration test binaries, and fast-path guards duplicated across six execution shortcuts. "
        + "Over eight commits we split it into an eight-crate acyclic workspace, consolidated the tests "
        + "into 21 binaries, centralized fast-path guards and CollectionCaps, and kept hot-path performance flat.",
        "tags": ["Architecture", "Internals", "Rust"],
        "read_minutes": 10
      },
      {
        "slug": "sdbql-collect-aggregates-without-into",
        "title": "Fourteen new COLLECT aggregates, so you can drop INTO g",
        "date": "2026-11-29",
        "display_date": "November 29, 2026",
        "summary": "COLLECT … AGGREGATE adds ARG_MIN / ARG_MAX, six conditional *_IF aggregates, "
        + "ANY_VALUE, FIRST / LAST, BOOL_AND / BOOL_OR, and STRING_AGG — replacing the patterns that "
        + "used to require COLLECT … INTO g and hold every row in memory. Every aggregate merges "
        + "cleanly across parallel scans and ROLLUP / CUBE subtotals.",
        "tags": ["SDBQL", "Query language", "Aggregations"],
        "read_minutes": 8
      },
      {
        "slug": "solidb-against-arcadedb",
        "title": "SoliDB against ArcadeDB, across five benchmarks",
        "date": "2026-11-25",
        "display_date": "November 25, 2026",
        "summary": "ArcadeDB makes the same bet as SoliDB: documents, a graph, time series and vectors in "
        + "one server. Both ran the five harnesses on 4 cores each. Five first passes of ArcadeDB were "
        + "wrong in ways that were ours and were set aside. Corrected, SoliDB answers faster on nearly "
        + "every row, and ArcadeDB loads time series faster and takes less disk for two models of four.",
        "tags": ["Multi-model", "Performance", "Benchmarks"],
        "read_minutes": 13
      },
      {
        "slug": "solidb-against-pgvector-lancedb-on-vector-search",
        "title": "SoliDB against pgvector and LanceDB on vector search",
        "date": "2026-11-18",
        "display_date": "November 18, 2026",
        "summary": "A million embeddings, the ten nearest of each query, recall and speed read together. "
        + "The first run found SoliDB's recall stuck near 0.6 whatever the search width: its graph "
        + "fell apart on clustered data. It now answers three to four times as fast as pgvector at "
        + "the same recall; what changed, and where pgvector and LanceDB are still ahead.",
        "tags": ["Vector search", "Performance", "Benchmarks"],
        "read_minutes": 12
      },
      {
        "slug": "solidb-against-clickhouse-on-a-columnar-table",
        "title": "SoliDB against ClickHouse on a columnar table",
        "date": "2026-11-15",
        "display_date": "November 15, 2026",
        "summary": "Ten million rows, four analytical questions, 4 cores each. SoliDB 2.10.4 took 2.4 "
        + "seconds a question on a tenth of that: its columnar collections stored one key per cell. "
        + "They now store blocks of typed arrays, queries are computed on the arrays, and the build "
        + "leads the eight rows: what changed, and what four questions do not say about ClickHouse.",
        "tags": ["Columnar", "Performance", "Benchmarks"],
        "read_minutes": 9
      },
      {
        "slug": "solidb-against-questdb-timescaledb-on-time-series",
        "title": "SoliDB against QuestDB and TimescaleDB on time series",
        "date": "2026-11-15",
        "display_date": "November 15, 2026",
        "summary": "8.6 million points, five questions, three databases on 4 cores each. SoliDB 2.10.4 "
        + "summed ten minutes of every series in a tenth of a second, QuestDB in 27 microseconds. "
        + "The build that came out of it keeps column blocks beside its documents and leads eight "
        + "rows of ten: how they work, why their sums stay exact, and where QuestDB is still ahead.",
        "tags": ["Time series", "Performance", "Benchmarks"],
        "read_minutes": 10
      },
      {
        "slug": "solidb-against-neo4j-memgraph-arangodb-on-a-graph",
        "title": "SoliDB against Neo4j, Memgraph and ArangoDB on a graph",
        "date": "2026-11-14",
        "display_date": "November 14, 2026",
        "summary": "A million people, ten million edges, six questions, four databases on 4 cores each. "
        + "SoliDB 2.10.3 lost most of them and could not finish a shortest path. The build that came "
        + "out of it leads ten series of twelve: what changed, why a read-only benchmark is its best case, "
        + "and, since November 24, the two queries we had written badly for Memgraph, the same "
        + "questions on a graph five times larger, and a fifth column for ArcadeDB.",
        "tags": ["Graph", "Performance", "Benchmarks"],
        "read_minutes": 15
      },
      {
        "slug": "foreign-keys-in-a-document-database",
        "title": "Foreign keys in a document database",
        "date": "2026-11-13",
        "display_date": "November 13, 2026",
        "summary": "SoliDB had no foreign keys. A collection can now declare one: a reference to a missing "
        + "document is refused on every write path, and deleting a parent is refused, cascades or clears "
        + "the field, in one atomic write, edges included. How it holds when writes race, what an insert "
        + "pays for it (5 to 7%, where PostgreSQL pays 12 to 26% on the same benchmark), and where it stops.",
        "tags": ["Correctness", "Storage", "Benchmarks"],
        "read_minutes": 9
      },
      {
        "slug": "sdbql-and-sql-side-by-side",
        "title": "SDBQL and SQL, side by side",
        "date": "2026-11-11",
        "display_date": "November 11, 2026",
        "summary": "Can SDBQL do things SQL cannot? No. Six questions asked of the same small shop in both "
        + "languages, on SoliDB 2.9.4 and PostgreSQL 18, with the answers each gave: nested results, "
        + "arrays, groups, a graph, a write that returns what it changed. Then what SQL does that "
        + "SDBQL does not.",
        "tags": ["SDBQL", "Query language"],
        "read_minutes": 8
      },
      {
        "slug": "durability-and-transactions",
        "title": "Durability and transactions: what a SoliDB commit promises, and how we checked",
        "date": "2026-11-10",
        "display_date": "November 10, 2026",
        "summary": "Is SoliDB ACID? A commit is one write batch, fsynced before it is acknowledged; 100 kill -9 "
        + "lost no acknowledged transfer. Since 2.9.1 concurrent transfers conserve money. Its isolation "
        + "is weaker than its level names, with a write skew that commits, and PostgreSQL is still faster "
        + "per transaction except among hot accounts. Every claim comes with the test behind it. "
        + "Updated for 2.9.4, which closed most of that gap.",
        "tags": ["Correctness", "Transactions", "Benchmarks"],
        "read_minutes": 13
      },
      {
        "slug": "solidb-against-postgresql-mongodb-arangodb-surrealdb",
        "title": "SoliDB against PostgreSQL, MongoDB, ArangoDB and SurrealDB",
        "date": "2026-11-09",
        "display_date": "November 9, 2026",
        "summary": "One machine, a million documents, the same queries, five databases measured one at a time "
        + "on 4 cores each. SoliDB led 21 of 23 series, and lost two to PostgreSQL. Then durable "
        + "transactions and kill -9 against PostgreSQL, about twice as fast per transaction except "
        + "among hot accounts, and a bug the test caught, fixed in 2.9.1. The harness, every setting "
        + "and the raw results are in the repository.",
        "tags": ["Performance", "Benchmarks"],
        "read_minutes": 16
      },
      {
        "slug": "solidb-2-7-the-queries-that-scanned-anyway",
        "title": "SoliDB 2.6 to 2.7.1: the queries that scanned with an index right there",
        "date": "2026-11-05",
        "display_date": "November 5, 2026",
        "summary": "A job queue read 122,050 rows to find 50 next to an index built for it. Auditing every "
        + "query of a CRM turned that into five releases: compound prefixes, != and OR from an index, "
        + "a sparse-index bug that dropped null rows, non-sparse indexes, and trigram search.",
        "tags": ["Performance", "Correctness", "Release 2.7.1"],
        "read_minutes": 10
      },
      {
        "slug": "solistore-a-storage-engine-of-our-own",
        "title": "solistore: a storage engine of our own",
        "date": "2026-10-15",
        "display_date": "October 15, 2026",
        "summary": "SoliDB can now run on solistore, a pure-Rust LSM written for it. In the whole server, "
        + "against RocksDB with SoliDB's production settings, it is ahead on every phase we measured, "
        + "SDBQL queries included.",
        "tags": ["Storage", "Performance"],
        "read_minutes": 8
      },
      {
        "slug": "solidb-2-3-1-the-index-in-the-second-filter",
        "title": "SoliDB 2.3.1: the index in the second FILTER",
        "date": "2026-10-12",
        "display_date": "October 12, 2026",
        "summary": "A query read all 200,000 events although the field that selects one in seven had an index: "
        + "it sat in the second FILTER, and the planner only looked at the first. Now it reads 27,294.",
        "tags": ["Performance", "Release 2.3.1"],
        "read_minutes": 4
      },
      {
        "slug": "solidb-2-3-answers-that-outlived-their-data",
        "title": "SoliDB 2.3: answers that outlived their data, and an edge that would not move",
        "date": "2026-10-12",
        "display_date": "October 12, 2026",
        "summary": "A dropped database whose rows a query still returned, an UPDATE of _from that "
        + "changed everything but _from, a metrics token the documented header could not deliver, "
        + "and a two-phase commit that never wrote: what 2.3.0 fixes, plus query latency on /metrics.",
        "tags": ["Correctness", "Release 2.3.0"],
        "read_minutes": 7
      },
      {
        "slug": "solidb-2-1-transactions-conflicts-roles",
        "title": "SoliDB 2.1: transactions that mean it, sync conflicts you can see, roles that stop at a database",
        "date": "2026-09-29",
        "display_date": "September 29, 2026",
        "summary": "A driver transaction that committed on the spot, two writes of one unique value "
        + "that both passed, and a custom role that granted nothing: what 2.1.0 fixes, plus "
        + "database-limited roles, sync conflict resolution and OPTIONS on sharded collections.",
        "tags": ["Correctness", "Release 2.1.0"],
        "read_minutes": 8
      },
      {
        "slug": "solidb-2-0-shared-keyspace",
        "title": "SoliDB 2.0: creating a collection no longer depends on how many you have",
        "date": "2026-09-28",
        "display_date": "September 28, 2026",
        "summary": "Every collection used to be a RocksDB column family, and every create rewrote "
        + "a file sized by the whole instance. 2.0 moves them into one shared keyspace: "
        + "10 creates went from 1,952 ms to 53 ms.",
        "tags": ["Storage", "Release 2.0.0"],
        "read_minutes": 7
      },
      {
        "slug": "sdbql-1-3-new-functions",
        "title": "33 new SDBQL functions, and FOR x IN anything",
        "date": "2026-09-27",
        "display_date": "September 27, 2026",
        "summary": "SoliDB 1.2.2 and 1.3.0 add date series, lookup maps, object diffs, "
        + "accent folding, IBAN and SIRET checks, banker's rounding — and FOR now "
        + "accepts any expression after IN.",
        "tags": ["SDBQL", "Release 1.3.0"],
        "read_minutes": 9
      },
      {
        "slug": "a-request-must-never-take-the-server-down",
        "title": "A 3 MB bind variable, 20,200 rows, and a server killed at 61 GB",
        "date": "2026-09-26",
        "display_date": "September 26, 2026",
        "summary": "SoliDB's rule is that a request may fail but never take the server down. A bulk "
        + "UPSERT over @rows broke it: bind variables were copied once per row. How 1.2.3 "
        + "fixed it.",
        "tags": ["Reliability", "Release 1.2.3"],
        "read_minutes": 6
      },
      {
        "slug": "faster-startup-many-collections",
        "title": "What hundreds of collections cost, and what 1.2.0 took off the bill",
        "date": "2026-09-24",
        "display_date": "September 24, 2026",
        "summary": "One collection is one RocksDB column family, and each create or drop rewrites "
        + "the whole OPTIONS file. 1.2.0 stops paying for that at startup, on delete-and-"
        + "recreate, on listing, and on every WAL flush.",
        "tags": ["Performance", "Release 1.2.0"],
        "read_minutes": 7
      },
      {
        "slug": "where-the-memory-goes",
        "title": "jemalloc now serves RocksDB, and /metrics says where memory goes",
        "date": "2026-09-03",
        "display_date": "September 3, 2026",
        "summary": "Until 1.1.0, RocksDB's block cache, table readers and memtables lived in glibc "
        + "arenas that jemalloc's tuning never reached. What changed, the new per-component"
        + " gauges in /metrics, and the knobs that bound memory.",
        "tags": ["Internals", "Release 1.1.0"],
        "read_minutes": 7
      },
      {
        "slug": "secure-by-default",
        "title": "SoliDB 1.1.0: the collections you can no longer write by name",
        "date": "2026-09-03",
        "display_date": "September 3, 2026",
        "summary": "1.1.0 puts SoliDB's own collections in three tiers behind one check, makes Lua "
        + "scripts write as their caller, and gates the admin console. Each one closes a "
        + "real finding; here is what a Write user now sees.",
        "tags": ["Security", "Release 1.1.0"],
        "read_minutes": 7
      },
      {
        "slug": "solidb-1-0",
        "title": "SoliDB 1.0: closed by default, set operations, and no more job queue",
        "date": "2026-08-31",
        "display_date": "August 31, 2026",
        "summary": "1.0.0 starts a fresh node closed (loopback, keyfile-only replication, "
        + "authenticated /metrics), adds UNION/INTERSECT/EXCEPT, recursive CTEs and RETURN "
        + "DISTINCT, and moves background jobs to Soli.",
        "tags": ["SDBQL", "Release 1.0.0"],
        "read_minutes": 8
      },
      {
        "slug": "clustering-across-machines",
        "title": "SoliDB 0.34.0: a cluster that actually spans machines",
        "date": "2026-08-05",
        "display_date": "August 5, 2026",
        "summary": "Before 0.34.0 a multi-machine cluster came up and replicated nothing. What was "
        + "broken, --host vs --advertise, the now-mandatory keyfile, and a three-node setup"
        + " on three machines.",
        "tags": ["Cluster", "Release 0.34.0"],
        "read_minutes": 9
      },
      {
        "slug": "columnar-collections-in-sdbql",
        "title": "Columnar collections now take FILTER, SORT and joins in SDBQL",
        "date": "2026-07-27",
        "display_date": "July 27, 2026",
        "summary": "In 0.33.0, FOR reads columnar collections like any other source, so FILTER, "
        + "SORT, joins and subqueries work on them. Four aggregate bugs that returned wrong"
        + " numbers instead of errors are also fixed.",
        "tags": ["SDBQL", "Release 0.33.0"],
        "read_minutes": 7
      },
      {
        "slug": "backups-checkpoints-vs-dumps",
        "title": "Backing up SoliDB: checkpoints, dumps, and when to use each",
        "date": "2026-07-27",
        "display_date": "July 27, 2026",
        "summary": "0.33.0 adds POST /_api/backup, an instant RocksDB checkpoint of the whole "
        + "instance, next to solidb-dump's portable JSONL. What each does, what it can't "
        + "do, a decision table, and a runbook.",
        "tags": ["Operations", "Release 0.33.0"],
        "read_minutes": 7
      }
    ]
  end

  # Same origin as the site_url() view helper (app/helpers/application_helper.sl),
  # which controllers can't call: feed readers need absolute links.
  def _site_origin
    origin = getenv("SITE_URL").to_s
    origin = "https://solidb.solisoft.net" if origin.blank?
    return origin.ends_with("/") ? origin.substring(0, len(origin) - 1) : origin
  end

  def find_post(slug)
    return this.posts().find do |post|
      post["slug"] == slug
    end
  end

  def xml_escape(text)
    return text.gsub("&", "&amp;").gsub("<", "&lt;").gsub(">", "&gt;").gsub("\"", "&quot;")
  end

  # The site's 404 page (app/views/errors/404.html.slv), which is also what
  # an unmatched route gets.
  def not_found
    return render("errors/404", {
      "layout": false,
      "status": 404,
      "message": "There is no post at this address.",
      "back_href": "/blog",
      "back_label": "Back to the blog",
      "extra_candidates": this.posts().map do |post|
        {"path": "/blog/" + post["slug"], "label": post["title"]}
      end
    }, {"status": 404})
  end
end
