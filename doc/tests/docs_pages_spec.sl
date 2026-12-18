# Renders the documentation pages that describe behaviour the server actually
# has. A page that fails to render, or loses the paragraph that documents a
# feature, fails here instead of shipping silently.

describe("Docs pages") do
  test("views document the admin-only drop route") do
    response = get("/docs/views")
    expect(res_status(response)).to_equal(200)
    expect(res_body(response).include?("DELETE /_api/database/{db}/materialized-view/{name}")).to_equal(true)
  end

  test("monitoring describes the index advisor") do
    response = get("/docs/api-monitoring")
    expect(res_status(response)).to_equal(200)
    expect(res_body(response).include?("/query/advisor")).to_equal(true)
  end

  test("the home page carries the version Cargo.toml declares") do
    # Read from the manifest, not written here: a literal went stale at the
    # next release and failed unnoticed from 2.4.2 to 2.7.1.
    manifest = File.read("../Cargo.toml")
    version = manifest.split("\nversion = \"")[1].split("\"")[0]
    expect(version.split(".").length()).to_equal(3)

    response = get("/")
    expect(res_status(response)).to_equal(200)
    expect(res_body(response).include?("ver-pill\">v" + version + "<")).to_equal(true)
  end

  test("a docs page shows the same version as the landing page") do
    marker = "ver-pill\">"
    home_body = res_body(get("/"))
    docs_body = res_body(get("/docs/offline-sync"))
    expect(home_body.include?(marker)).to_equal(true)
    expect(docs_body.include?(marker)).to_equal(true)

    # split, not index arithmetic: length() counts bytes and index_of() characters,
    # and these pages contain multibyte text before the pill.
    home_version = home_body.split(marker)[1].split("<")[0]
    docs_version = docs_body.split(marker)[1].split("<")[0]

    expect(home_version.starts_with("v")).to_equal(true)
    expect(docs_version).to_equal(home_version)
  end

  test("the changelog has a section for the release") do
    response = get("/docs/changelog")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    version = File.read("../Cargo.toml").split("\nversion = \"")[1].split("\"")[0]
    expect(body.include?(">v" + version + "</h2>")).to_equal(true)
    release = body.split("id=\"v3-7-0\"")[1].split("</section>")[0]
    expect(release.include?("query/advisor")).to_equal(true)
    expect(release.include?("composite index")).to_equal(true)
    expect(body.include?("virtualIndex")).to_equal(true)
    expect(body.include?("X-Transaction-ID")).to_equal(true)
    expect(body.include?("v2.2.0")).to_equal(true)
    expect(body.include?("RocksDB 11.8.1")).to_equal(true)
    expect(body.include?("Minimum Rust 1.91")).to_equal(true)
  end

  test("changelog links reach the documented sections") do
    body = res_body(get("/docs/changelog"))
    links = [
      "sharding#logical-ids-in-sdbql-mutations",
      "tooling#sharded-document-restore",
      "api-monitoring#index-advisor",
      "changefeeds#limitations",
      "sdbql/limit#counting-facets-before-pagination",
      "sdbql/sort#placement-of-null-and-missing-fields",
      "sdbql/explain#reading-operator-profiles",
      "sql#overview"
    ]
    for link in links
      expect(body.include?("href=\"/docs/" + link + "\"")).to_equal(true)
      parts = link.split("#")
      page = get("/docs/" + parts[0])
      expect(res_status(page)).to_equal(200)
      expect(res_body(page).include?("id=\"" + parts[1] + "\"")).to_equal(true)
    end
  end

  test("dashboard release notes link to the functions and examples") do
    body = res_body(get("/docs/changelog"))
    functions = [
      "aggregate_by",
      "aggregate_each",
      "collection_changes",
      "document_fields",
      "facet_if",
      "slice",
      "spread_sum",
      "top_sum_by"
    ]
    for name in functions
      path = "/docs/sdbql/functions/" + name
      expect(body.include?("href=\"" + path + "\"")).to_equal(true)
      expect(res_status(get(path))).to_equal(200)
    end
  end

  test("array release notes link aliases to their canonical pages") do
    body = res_body(get("/docs/changelog"))
    release = body.split("id=\"v3-8-3\"")[1].split("</section>")[0]
    for name in ["find_first", "minus", "count_distinct_by", "index_of"]
      path = "/docs/sdbql/functions/" + name
      expect(release.include?("href=\"" + path + "\"")).to_equal(true)
      expect(res_status(get(path))).to_equal(200)
    end
    expect(release.include?("href=\"/docs/sdbql/operators#array-comparison\"")).to_equal(true)
    expect(res_body(get("/docs/sdbql/operators")).include?("id=\"array-comparison\"")).to_equal(true)
  end

  test("the storage engine page documents choosing, migrating and rolling back") do
    response = get("/docs/storage-engine")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("SOLIDB_ENGINE")).to_equal(true)
    expect(body.include?("SOLIDB_DURABILITY")).to_equal(true)
    expect(body.include?("solidb-migrate-engine")).to_equal(true)
    expect(body.include?("rocksdb-backup-")).to_equal(true)
    expect(body.include?("engine-solistore")).to_equal(true)
  end

  test("the changelog is one click from the docs and the blog, as from the home page") do
    docs = res_body(get("/docs"))
    expect(docs.include?("href=\"/docs/changelog\"")).to_equal(true)
    expect(docs.include?("What changed in each release")).to_equal(true)

    # The blog carries the home page's menu.
    home = res_body(get("/"))
    blog = res_body(get("/blog"))
    post = res_body(get("/blog/foreign-keys-in-a-document-database"))
    for label in ["Performance", "Clustering", "Limits", "Docs", "Blog", "Changelog"]
      expect(home.include?(">" + label + "</a>")).to_equal(true)
      expect(blog.include?(">" + label + "</a>")).to_equal(true)
      expect(post.include?(">" + label + "</a>")).to_equal(true)
    end
    expect(blog.include?("href=\"/#perf\"")).to_equal(true)
  end

  test("counters has a page, linked from the sidebar") do
    response = get("/docs/counters")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("/counters/number/next")).to_equal(true)
    expect(res_body(get("/docs/indexes")).include?("/docs/counters")).to_equal(true)
  end

  test("foreign keys has a page, linked from the sidebar") do
    response = get("/docs/foreign-keys")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("on_delete")).to_equal(true)
    expect(body.include?("/foreign-keys/check")).to_equal(true)
    expect(res_body(get("/docs/indexes")).include?("/docs/foreign-keys")).to_equal(true)
  end

  test("transactions documents what a writing query can and cannot do") do
    response = get("/docs/transactions")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("mutationCount")).to_equal(true)
    expect(body.include?("OPTIONS and REPLACE")).to_equal(true)
    expect(body.include?("Read-your-writes")).to_equal(true)
  end

  test("the driver page lists the commands that used to be refused") do
    response = get("/docs/driver")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("prune_collection")).to_equal(true)
    expect(body.include?("repair_collection")).to_equal(true)
    expect(body.include?("transaction_command")).to_equal(true)
    expect(body.include?("geo_within")).to_equal(true)
    expect(body.include?("aggregate_columnar")).to_equal(true)
  end

  test("triggers document the filter field") do
    response = get("/docs/triggers")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("A filter that raises an error does not fire")).to_equal(true)
  end

  test("sharding documents writes and the replace acknowledgement") do
    response = get("/docs/sharding")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("x-replace-applied")).to_equal(true)
    expect(body.include?("not atomic against a concurrent writer")).to_equal(true)
  end

  test("zones document the key, the placement and what stays where") do
    response = get("/docs/zones")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("The key carries the zone")).to_equal(true)
    expect(body.include?("cannot move the document")).to_equal(true)
    expect(body.include?("What is stored where")).to_equal(true)
    expect(body.include?("faults zones")).to_equal(true)
  end

  test("writes across nodes document which version wins") do
    response = get("/docs/consistency")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("the higher <code class=\"text-indigo-300\">_rev</code>")).to_equal(true)
    expect(body.include?("The writer node")).to_equal(true)
    expect(body.include?("Deletes")).to_equal(true)
  end

  test("the sidebar carries closed groups' sub-pages for the search palette") do
    body = res_body(get("/docs/counters"))
    expect(body.include?("href=\"/docs/zones\"")).to_equal(true)
    expect(body.include?("href=\"/docs/sdbql/functions\"")).to_equal(true)
    expect(body.include?("class=\"sb-sub\" hidden")).to_equal(true)
  end

  test("clustering lists its two sub-pages") do
    body = res_body(get("/docs/zones"))
    expect(body.include?("href=\"/docs/consistency\"")).to_equal(true)
  end

  test("offline sync documents conflict detection and resolution") do
    response = get("/docs/offline-sync")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("What the server does on push")).to_equal(true)
    expect(body.include?("/_api/sync/conflicts")).to_equal(true)
    expect(body.include?("/_api/sync/resolve")).to_equal(true)
    expect(body.include?("delta_patch")).to_equal(true)
  end

  test("tooling documents SQL restore") do
    response = get("/docs/tooling")
    expect(res_status(response)).to_equal(200)
    expect(res_body(response).include?("SQL dumps.")).to_equal(true)
  end

  test("columnar documents the driver filter") do
    response = get("/docs/columnar")
    expect(res_status(response)).to_equal(200)
    expect(res_body(response).include?("aggregate_columnar")).to_equal(true)
  end

  test("the auth API documents database-limited role assignment") do
    response = get("/docs/api-auth")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("role@database")).to_equal(true)
    expect(body.include?("cannot contain")).to_equal(true)
  end

  test("the COLLECT page says what a COLLECT holds") do
    response = get("/docs/sdbql/collect")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("the documents are grouped as they are read")).to_equal(true)
    expect(body.include?("COLLECT folded into the scan")).to_equal(true)
    expect(body.include?("from the stored bytes")).to_equal(true)
    expect(body.include?("SOLIDB_SCAN_THREADS")).to_equal(true)
  end

  test("the configuration lists the scan threads setting") do
    response = get("/docs/getting-started")
    expect(res_status(response)).to_equal(200)
    expect(res_body(response).include?("SOLIDB_SCAN_THREADS")).to_equal(true)
  end

  test("an unknown docs page is a 404, not a template lookup") do
    response = get("/docs/not-a-real-page")
    expect(res_status(response)).to_equal(404)
  end

  test("docs pages include prev/next pagination and the on-this-page TOC") do
    first = res_body(get("/docs/getting-started"))
    expect(first.include?("id=\"docs-toc\"")).to_equal(true)
    expect(first.include?("class=\"docs-pager\"")).to_equal(true)
    expect(first.include?("Next →")).to_equal(true)
    expect(first.include?("← Previous")).to_equal(false)

    mid = res_body(get("/docs/changelog"))
    expect(mid.include?("← Previous")).to_equal(true)
    expect(mid.include?("Next →")).to_equal(true)

    hub = res_body(get("/docs"))
    expect(hub.include?("class=\"docs-pager\"")).to_equal(false)
  end
end
