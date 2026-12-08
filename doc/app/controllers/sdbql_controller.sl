# SDBQL reference controller.
#
# The reference is written as data, not as views: data/sdbql/functions/ holds
# one TOML file per function and data/sdbql/language/ one Markdown file per
# language page. tools/sdbql_docs.py checks them, runs their examples against
# a server and compiles them into data/sdbql/build/*.json. This controller
# reads only those compiled files, and the views in app/views/sdbql/ lay them
# out. To document a function, see data/sdbql/README.md.
#
# A :name or :page parameter never reaches a path as typed: it is looked up in
# the compiled index first, and only a slug the index holds is read.

class SdbqlController < Controller
    # GET /docs/sdbql
    def index
        reference = this._reference_index()
        render("sdbql/index", {
            "title": "SDBQL Reference — SoliDB Docs",
            "current_page": "sdbql",
            "layout": "docs",
            "reference": reference,
            "groups": this._page_groups(reference),
            "meta_description": "The SoliDB query language: every clause, operator and expression, and " +
                str(reference["functions"]) + " functions, each with examples run against a server.",
            "pager": {"prev": nil, "next": nil}
        })
    end

    # GET /docs/sdbql/functions
    def functions
        reference = this._reference_index()
        render("sdbql/functions", {
            "title": "SDBQL Functions — SoliDB Docs",
            "current_page": "sdbql/functions",
            "layout": "docs",
            "reference": reference,
            "old_anchors": this._old_anchors("/docs/sdbql/functions"),
            "meta_description": "Every SDBQL function, by category: " + str(reference["functions"]) +
                " functions for text, dates, numbers, arrays, objects, search, vectors, graphs and more.",
            "pager": {"prev": nil, "next": nil}
        })
    end

    # GET /docs/sdbql/functions/:name — a function's page, or a category's.
    def function
        asked = params["name"].to_s
        slug = asked.downcase()
        reference = this._reference_index()

        group = this._find_category(reference, slug)
        return this._category_page(reference, group) unless group.nil?

        target = reference["lookup"][slug]
        return this._not_found("There is no SDBQL function of that name.") if target.nil?

        # An alias (LPAD), or the name in upper case, moves to the page's own address.
        return this._moved("/docs/sdbql/functions/" + target) if target != asked

        fn_doc = this._read_json("data/sdbql/build/functions/" + target + ".json")
        return this._not_found("There is no SDBQL function of that name.") if fn_doc.nil?

        render("sdbql/function", {
            "title": fn_doc["name"] + " — SDBQL — SoliDB Docs",
            "current_page": "sdbql/functions",
            "layout": "docs",
            "fn_doc": fn_doc,
            "meta_title": fn_doc["name"] + " — SDBQL function — SoliDB Docs",
            "meta_description": fn_doc["signatures"][0]["text"] + ": " + fn_doc["summary"],
            "pager": this._function_pager(fn_doc)
        })
    end

    # GET /docs/sdbql/sample-data
    def sample_data
        render("sdbql/sample_data", {
            "title": "Sample data — SDBQL — SoliDB Docs",
            "current_page": "sdbql/sample-data",
            "layout": "docs",
            "fixtures": this._read_json("data/sdbql/build/fixtures.json"),
            "meta_description": "The small bookshop the SDBQL reference's examples run on: its collections, " +
                "their documents and indexes, and how to load them into a database of your own.",
            "pager": {"prev": nil, "next": nil}
        })
    end

    # GET /docs/sdbql/:page — a language page (FOR, COLLECT, operators…).
    def page
        slug = params["page"].to_s
        reference = this._reference_index()
        entry = nil
        reference["pages"].each do |candidate|
            entry = candidate if candidate["slug"] == slug
        end
        return this._not_found("There is no SDBQL page at this address.") if entry.nil?

        page_doc = this._read_json("data/sdbql/build/language/" + entry["slug"] + ".json")
        return this._not_found("There is no SDBQL page at this address.") if page_doc.nil?

        render("sdbql/page", {
            "title": page_doc["title"] + " — SDBQL — SoliDB Docs",
            "current_page": "sdbql/" + page_doc["slug"],
            "layout": "docs",
            "page_doc": page_doc,
            "old_anchors": this._old_anchors("/docs/sdbql/" + page_doc["slug"]),
            "meta_title": page_doc["title"] + " — SDBQL — SoliDB Docs",
            "meta_description": page_doc["summary"],
            "pager": this._page_pager(reference, slug)
        })
    end

    # --- helpers -------------------------------------------------------------

    def _category_page(reference, group)
        render("sdbql/category", {
            "title": group["title"] + " — SDBQL functions — SoliDB Docs",
            "current_page": "sdbql/functions",
            "layout": "docs",
            "reference": reference,
            "group": group,
            "old_anchors": this._old_anchors(group["href"]),
            "meta_title": group["title"] + " — SDBQL functions — SoliDB Docs",
            "meta_description": group["summary"],
            "pager": this._category_pager(reference, group)
        })
    end

    # The compiled index: categories with their functions, the name → page
    # lookup (aliases included) and the language pages.
    def _reference_index
        reference = this._read_json("data/sdbql/build/index.json")
        return reference unless reference.nil?

        return {"functions": 0, "names": 0, "categories": [], "lookup": {}, "pages": []}
    end

    # The anchors of the old pages that redirect to `path`, each with the
    # page and heading its content moved to, as JSON for the page's script.
    def _old_anchors(path)
        redirects = this._read_json("data/sdbql/build/redirects.json")
        return "{}" if redirects.nil?

        anchors = redirects["anchors"][path]
        return anchors.nil? ? "{}" : json_stringify(anchors)
    end

    def _read_json(path)
        return nil unless File.exists(path)

        return json_parse(File.read(path))
    end

    def _find_category(reference, slug)
        found = nil
        reference["categories"].each do |group|
            found = group if group["slug"] == slug
        end
        return found
    end

    # Language pages in reading order, gathered under their group's title.
    def _page_groups(reference)
        groups = []
        reference["pages"].each do |entry|
            last = groups.length > 0 ? groups[groups.length - 1] : nil
            if last.nil? or last["title"] != entry["group"]
                groups.push({"title": entry["group"], "pages": [entry]})
            else
                last["pages"].push(entry)
            end
        end
        return groups
    end

    # Previous and next function of the same category, by name.
    def _function_pager(fn_doc)
        return {"prev": this._pager_link(fn_doc["prev"]), "next": this._pager_link(fn_doc["next"])}
    end

    def _pager_link(neighbour)
        return nil if neighbour.nil?

        return {"path": neighbour["href"], "label": neighbour["name"]}
    end

    def _category_pager(reference, group)
        groups = reference["categories"]
        position = -1
        i = 0
        while i < groups.length
            position = i if groups[i]["slug"] == group["slug"]
            i = i + 1
        end
        before = position > 0 ? groups[position - 1] : nil
        after = (position >= 0 and position + 1 < groups.length) ? groups[position + 1] : nil
        return {
            "prev": before.nil? ? nil : {"path": before["href"], "label": before["title"]},
            "next": after.nil? ? nil : {"path": after["href"], "label": after["title"]}
        }
    end

    def _page_pager(reference, slug)
        entries = reference["pages"]
        position = -1
        i = 0
        while i < entries.length
            position = i if entries[i]["slug"] == slug
            i = i + 1
        end
        before = position > 0 ? entries[position - 1] : nil
        after = (position >= 0 and position + 1 < entries.length) ? entries[position + 1] : nil
        return {
            "prev": before.nil? ? nil : {"path": "/docs/sdbql/" + before["slug"], "label": before["title"]},
            "next": after.nil? ? nil : {"path": "/docs/sdbql/" + after["slug"], "label": after["title"]}
        }
    end

    # A permanent redirect: aliases and upper-case names have one address.
    def _moved(path)
        return {"status": 301, "headers": {"Location": path}, "body": ""}
    end

    def _not_found(message)
        return render("errors/404", {
            "layout": false,
            "status": 404,
            "message": message,
            "back_href": "/docs/sdbql/functions",
            "back_label": "All SDBQL functions"
        }, {"status": 404})
    end
end
