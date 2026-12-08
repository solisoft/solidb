# The SDBQL reference under /docs/sdbql: rendered by SdbqlController from the
# files tools/sdbql_docs.py compiled into data/sdbql/build/. These tests read
# the same compiled files, so they hold whatever the reference documents.

describe("SDBQL reference") do
  test("the front page lists the language pages and the function categories") do
    reference = json_parse(File.read("data/sdbql/build/index.json"))
    response = get("/docs/sdbql")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("<h1>SDBQL</h1>")).to_equal(true)
    expect(body.include?(str(reference["functions"]) + " functions")).to_equal(true)
    expect(body.include?("href=\"/docs/sdbql/functions\"")).to_equal(true)
    expect(body.include?("href=\"/docs/sdbql/filter\"")).to_equal(true)
    expect(body.include?("href=\"/docs/sdbql/functions/string\"")).to_equal(true)
    expect(body.include?("href=\"/docs/sdbql/sample-data\"")).to_equal(true)
  end

  test("the function index has a row for every function, and a filter") do
    reference = json_parse(File.read("data/sdbql/build/index.json"))
    expect(reference["functions"] > 400).to_equal(true)

    response = get("/docs/sdbql/functions")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("id=\"ref-filter-input\"")).to_equal(true)
    rows = 0
    reference["categories"].each do |group|
      group["functions"].each do |entry|
        rows = rows + 1
        expect(body.include?("id=\"fn-" + entry["name"] + "\"")).to_equal(true)
        expect(body.include?("href=\"" + entry["href"] + "\"")).to_equal(true)
      end
    end
    expect(rows).to_equal(reference["functions"])
  end

  test("a function has a page of its own: signature, parameters, recorded examples") do
    response = get("/docs/sdbql/functions/pad_left")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("<h1 class=\"ref-name\">PAD_LEFT</h1>")).to_equal(true)
    expect(body.include?("<title>PAD_LEFT — SDBQL function — SoliDB Docs</title>")).to_equal(true)
    expect(body.include?("class=\"sg-fn\">PAD_LEFT</span>")).to_equal(true)
    expect(body.include?("id=\"parameters\"")).to_equal(true)
    expect(body.include?("id=\"returns\"")).to_equal(true)
    expect(body.include?("id=\"examples\"")).to_equal(true)
    expect(body.include?("<code>LPAD</code>")).to_equal(true)
    # The answer the server gave when the example was recorded.
    expect(body.include?("&quot;00042&quot;")).to_equal(true)
    expect(body.include?("href=\"/docs/sdbql/functions/string\"")).to_equal(true)
    expect(body.include?("class=\"docs-pager\"")).to_equal(true)
  end

  test("every function page renders") do
    reference = json_parse(File.read("data/sdbql/build/index.json"))
    reference["categories"].each do |group|
      group["functions"].each do |entry|
        response = get(entry["href"])
        expect(res_status(response)).to_equal(200)
        expect(res_body(response).include?("<h1 class=\"ref-name\">" + entry["name"] + "</h1>")).to_equal(true)
      end
    end
  end

  test("an alias and a name in upper case move to the function's address") do
    response = get("/docs/sdbql/functions/lpad")
    expect(res_status(response)).to_equal(301)
    expect(res_header(response, "Location")).to_equal("/docs/sdbql/functions/pad_left")

    response = get("/docs/sdbql/functions/PAD_LEFT")
    expect(res_status(response)).to_equal(301)
    expect(res_header(response, "Location")).to_equal("/docs/sdbql/functions/pad_left")
  end

  test("every name the reference knows leads to a page") do
    reference = json_parse(File.read("data/sdbql/build/index.json"))
    reference["lookup"].each do |name, target|
      expect(File.exists("data/sdbql/build/functions/" + target + ".json")).to_equal(true)
    end
  end

  test("a category lists its functions with their signatures") do
    reference = json_parse(File.read("data/sdbql/build/index.json"))
    reference["categories"].each do |group|
      next if group["count"] == 0

      response = get(group["href"])
      expect(res_status(response)).to_equal(200)
      body = res_body(response)
      expect(body.include?("<h1>" + html_escape(group["title"]) + "</h1>")).to_equal(true)
      expect(body.include?("id=\"fn-" + group["functions"][0]["name"] + "\"")).to_equal(true)
    end
  end

  test("an unknown function is a 404 that leads back to the index") do
    response = get("/docs/sdbql/functions/pad_sideways")
    expect(res_status(response)).to_equal(404)
    body = res_body(response)
    expect(body.include?("There is no SDBQL function of that name.")).to_equal(true)
    expect(body.include?("href=\"/docs/sdbql/functions\">All SDBQL functions</a>")).to_equal(true)
  end

  test("a function name cannot reach a file outside the compiled reference") do
    expect(res_status(get("/docs/sdbql/functions/..%2Findex"))).to_equal(404)
    expect(res_status(get("/docs/sdbql/..%2F..%2Fconfig%2Froutes"))).to_equal(404)
  end

  test("a language page shows queries with the answers recorded for them") do
    response = get("/docs/sdbql/filter")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    expect(body.include?("<h1>FILTER</h1>")).to_equal(true)
    expect(body.include?("<title>FILTER — SDBQL — SoliDB Docs</title>")).to_equal(true)
    expect(body.include?("class=\"ex-q\"")).to_equal(true)
    expect(body.include?("class=\"ex-r\"")).to_equal(true)
    expect(body.include?("class=\"ex-r is-error\"")).to_equal(true)
    expect(body.include?("Unknown function: UPER")).to_equal(true)
    expect(body.include?("class=\"ex-bind\"")).to_equal(true)
  end

  test("every language page renders, and the sidebar lists it") do
    reference = json_parse(File.read("data/sdbql/build/index.json"))
    expect(reference["pages"].length > 20).to_equal(true)

    sidebar = res_body(get("/docs/sdbql"))
    reference["pages"].each do |entry|
      response = get("/docs/sdbql/" + entry["slug"])
      expect(res_status(response)).to_equal(200)
      expect(res_body(response).include?("<h1>" + html_escape(entry["title"]) + "</h1>")).to_equal(true)
      expect(sidebar.include?("href=\"/docs/sdbql/" + entry["slug"] + "\"")).to_equal(true)
    end
  end

  test("an unknown language page is a 404") do
    response = get("/docs/sdbql/no-such-clause")
    expect(res_status(response)).to_equal(404)
    expect(res_body(response).include?("There is no SDBQL page at this address.")).to_equal(true)
  end

  test("the sample data page shows every collection and the loader") do
    response = get("/docs/sdbql/sample-data")
    expect(res_status(response)).to_equal(200)
    body = res_body(response)
    json_parse(File.read("data/sdbql/fixtures.json"))["collections"].each do |collection|
      expect(body.include?("id=\"" + collection["name"] + "\"")).to_equal(true)
    end
    expect(body.include?("sdbql-sample.sh")).to_equal(true)
    expect(File.exists("public/data/sdbql-sample.sh")).to_equal(true)
  end

  test("the old pages redirect to the new ones") do
    redirects = json_parse(File.read("data/sdbql/build/redirects.json"))
    expect(redirects["pages"].length >= 15).to_equal(true)

    redirects["pages"].each do |old_slug, new_path|
      response = get("/docs/" + old_slug)
      expect(res_status(response)).to_equal(301)
      expect(res_header(response, "Location")).to_equal(new_path)
      expect(res_status(get(new_path.split("#")[0]))).to_equal(200)
    end
  end

  test("a page that replaced part of an old one forwards the old anchors") do
    redirects = json_parse(File.read("data/sdbql/build/redirects.json"))
    expect(redirects["anchors"].length > 0).to_equal(true)

    redirects["anchors"].each do |landing, anchors|
      body = res_body(get(landing))
      anchors.each do |anchor, target|
        expect(body.include?("\"" + anchor + "\":\"" + target + "\"")).to_equal(true)
      end
    end
  end

  test("the search palette is given the generated index, not a list of its own") do
    body = res_body(get("/docs/getting-started"))
    expect(body.include?("data-index=\"")).to_equal(true)
    expect(body.include?("sdbql-index.json")).to_equal(true)

    palette = json_parse(File.read("public/data/sdbql-index.json"))
    reference = json_parse(File.read("data/sdbql/build/index.json"))
    expect(palette["functions"].length).to_equal(reference["names"])
    expect(palette["pages"].length).to_equal(reference["pages"].length)
    expect(File.read("public/js/docs-search.js").include?("PAD_LEFT")).to_equal(false)
  end

  test("the docs home counts the functions from the reference") do
    reference = json_parse(File.read("data/sdbql/build/index.json"))
    body = res_body(get("/docs"))
    expect(body.include?(str(reference["functions"]) + " SDBQL functions")).to_equal(true)
    expect(body.include?("href=\"/docs/sdbql/functions/date\"")).to_equal(true)
    expect(body.include?("sdbql-functions-")).to_equal(false)
  end

  test("a function page is found from the sidebar group and keeps it open") do
    body = res_body(get("/docs/sdbql/functions/date_add"))
    expect(body.include?("class=\"sb-sublink active\">All functions</a>")).to_equal(true)
    expect(body.include?("class=\"sb-subhead\">")).to_equal(true)
  end
end
