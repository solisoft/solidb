# Docs controller — serves the SoliDB documentation migrated from the old www
# site. Each page is a static view at app/views/docs/<slug>.html.slv, rendered
# inside the "docs" layout (top nav + sidebar). `show` only renders slugs on the
# allowlist, so a bad :page param can't reach an arbitrary template.

class DocsController < Controller
    # GET /docs
    def index
        render("docs/index", { "title": "SoliDB Documentation", "current_page": "index", "layout": "docs" })
    end

    # GET /docs/:page
    def show
        page = params["page"].to_s

        # Support nested paths like getting-started/changelog by normalizing
        if page.include?("/") then
            page = page.gsub("/", "-")
        end

        # The SDBQL reference's old pages moved under /docs/sdbql.
        moved_to = this.moved_pages()[page]
        return {"status": 301, "headers": {"Location": moved_to}, "body": ""} unless moved_to.nil?

        return this.not_found() unless this.valid_pages().includes?(page)

        title = this.titles()[page] ?? this.titleize(page)

        # Map getting-started-changelog to the changelog view file
        view_name = page == "getting-started-changelog" ? "changelog" : page
        current = page

        render("docs/#{view_name}", { "title": "#{title} — SoliDB Docs", "current_page": current, "layout": "docs" })
    end

    # --- helpers -------------------------------------------------------------

    # Turn "vector-search" into "Vector Search" for pages without a curated title.
    def titleize(slug)
        words = slug.split("-").map do |word|
            if word.length() == 0
                word
            else
                word.substring(0, 1).upcase() + word.substring(1, word.length())
            end
        end
        return words.join(" ")
    end

    # The site's 404 page (app/views/errors/404.html.slv), which is also what
    # an unmatched route gets.
    def not_found
        return render("errors/404", {
            "layout": false,
            "status": 404,
            "message": "There is no documentation page at this address.",
            "back_href": "/docs",
            "back_label": "Back to the docs"
        }, {"status": 404})
    end

    # Old page slug -> new path, for the pages the SDBQL reference replaced
    # (data/sdbql/redirects.toml, compiled by tools/sdbql_docs.py). An anchor
    # never reaches the server: the page it lands on maps it (sdbql/page view).
    def moved_pages
        source = File.read("data/sdbql/build/redirects.json") rescue nil
        return {} if source.nil?

        return json_parse(source)["pages"]
    end

    # Curated titles (everything else falls back to titleize()).
    def titles
        return {
            "getting-started": "Getting Started",
            "sdbql": "SDBQL Reference",
            "sql": "SQL Compatibility",
            "api": "API Reference",
            "driver": "Native Driver",
            "nl-queries": "Natural Language Queries",
            "consistency": "Writes Across Nodes",
            "zones": "Zones",
            "transactions": "ACID & Distributed Transactions",
            "foreign-keys": "Foreign Keys",
            "counters": "Counters",
            "vector-search": "Vector Search",
            "hybrid-search": "Hybrid Search",
            "graphs": "Graphs & Edges",
            "graph-rag": "Graph RAG",
            "views": "Materialized Views",
            "streams": "Stream Processing",
            "scripting": "Lua Scripting",
            "live-queries": "Live Queries",
            "documents": "Documents Storage",
            "timeseries": "Time Series",
            "columnar": "Columnar Storage",
            "storage-engine": "Storage engine",
            "clients": "Official Clients",
            "clients-nodejs": "Node.js / Bun Client",
            "comparison": "Database Comparison",
            "tooling": "Command-Line Tools",
            "offline-sync": "Offline Sync",
            "reliability": "Reliability & Guarantees",
            "runbook": "Production Runbook",
            "changelog": "Changelog",
            "getting-started-changelog": "Changelog"
        }
    end

    def valid_pages
        return ["index", "api", "api-auth", "api-blobs", "api-cluster", "api-collections", "api-databases",
            "api-documents", "api-indexes", "api-monitoring", "api-queries",
            "api-scripting", "api-transactions", "api-triggers", "api-vector", "architecture",
            "blobs", "changefeeds", "clients", "clients-android", "clients-elixir",
            "clients-flutter", "clients-go", "clients-ios", "clients-iyi", "clients-laravel",
            "clients-nodejs", "clients-php", "clients-python", "clients-react-native",
            "clients-ruby", "clients-rust", "cluster", "columnar", "comparison", "consistency", "counters", "documents",
            "driver", "foreign-keys", "getting-started", "graph-rag", "graphs", "hybrid-search", "indexes",
            "live-queries", "nl-queries", "observability", "reliability", "runbook", "offline-sync",
            "scripting", "scripting-core", "scripting-database", "scripting-development",
            "scripting-files", "scripting-management", "scripting-services", "scripting-streams",
            "scripting-tutorial-crud", "scripting-tutorial-testing", "scripting-utils",
            "scripting-validation", "scripting-ws",
            "security", "sharding", "sql", "storage-engine", "streams", "timeseries", "tooling",
            "zones",
            "transactions", "triggers", "vector-search", "views", "changelog", "getting-started-changelog"]
    end
end
