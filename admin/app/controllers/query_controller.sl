# Query console - run SDBQL queries and explain plans against a database.
# Also exposes the slow query log: SoliDB records every query slower than
# 100ms into the per-db _slow_queries system collection.

class QueryController < Controller
  static {
    this.layout = "application"
  }

  # GET /databases/:db/query
  def show
    this._ctx()
    @title = "Query · " + @db
    @flash_error = ""
    @flash_notice = ""
    @solidb_down = false
    collections_result = SolidbClient.get_api(SolidbEndpoints.collections(@db))
    raw_collections = (collections_result["data"] ?? {})["collections"] ?? []
    @collection_names = raw_collections.map do |coll| coll["name"].to_s end
  end

  # POST /databases/:db/query/run - returns the results fragment (HTMX)
  def run
    this._ctx(false)
    payload = this._build_payload()
    if payload.nil?
      return this._render_results({ "ok": false, "error": "bind vars must be a JSON object" })
    end
    result = SolidbClient.post_api(SolidbEndpoints.cursor(@db), payload)
    return this._render_results(result)
  end

  # POST /databases/:db/query/explain - returns the explain fragment (HTMX)
  def explain
    this._ctx(false)
    payload = this._build_payload()
    if payload.nil?
      return this._render_explain({ "ok": false, "error": "bind vars must be a JSON object" })
    end
    if !params["virtual_fields"].to_s.blank?
      payload["analyze"] = false
      payload["virtualIndex"] = {
        "collection": params["collection"].to_s,
        "fields": params["virtual_fields"].to_s.split(",")
      }
    end
    result = SolidbClient.post_api(SolidbEndpoints.explain(@db), payload)
    return this._render_explain(result)
  end

  # GET /databases/:db/query/slow
  def slow
    this._ctx()
    @title = "Slow queries · " + @db
    @flash_error = ""
    @flash_notice = ""
    @solidb_down = false
    this._load_slow()
  end

  # Only accept a suggestion still present in the current database.
  def apply_index
    this._ctx()
    @title = "Slow queries · " + @db
    @solidb_down = false
    @flash_notice = ""
    @flash_error = "Suggestion unavailable. Review the current list."
    this._load_advisor()
    for suggestion in @suggestions
      fields = suggestion["fields"]
      collection = suggestion["collection"]
      if collection == params["collection"] && fields.join(",") == params["fields"]
        result = SolidbClient.post_api(
          SolidbEndpoints.collection_indexes(@db, collection),
          { "name": "advisor_" + fields.join("_").replace(".", "_"), "type": "persistent",
            "fields": fields, "unique": false, "sparse": false }
        )
        @flash_error = result["ok"] ? "" : (result["error"] ?? "Index creation failed")
        @flash_notice = result["ok"] ? "Index created on " + collection : ""
        break
      end
    end
    this._load_slow()
    return render("query/slow", { "layout": false })
  end

  # GET /databases/:db/query/slow/count - sidebar badge fragment (HTMX)
  def slow_count
    this._ctx(false)
    @slow_count = this._count_slow()
    return render("query/_slow_badge", { "layout": false })
  end

  # PUT /databases/:db/query/slow/clear
  def clear_slow
    this._ctx()
    @title = "Slow queries · " + @db
    result = SolidbClient.put_api(SolidbEndpoints.collection_truncate(@db, "_slow_queries"))
    @flash_error = result["ok"] ? "" : (result["error"] ?? "request failed")
    @flash_notice = result["ok"] ? "slow query log cleared" : ""
    @solidb_down = (result["status"] ?? -1) == 0
    this._load_slow()
    return render("query/slow", { "layout": false }) if req["headers"]["hx-request"] == "true"
    return render("query/slow")
  end

  # Route context: set explicitly per action (before_action hooks are wired
  # by a startup-time scan and are unreliable under dev hot-reload).
  #
  # @databases is consumed only by the layout topbar db-picker. HTMX fragment
  # actions render with layout:false, so they never show the topbar -- passing
  # load_databases:false skips a wasted GET /databases round-trip to SoliDB on
  # every query run/explain.
  def _ctx(load_databases = true)
    @db = params["db"].to_s
    @databases = load_databases ? AdminContext.database_names() : []
  end

  # nil when the bind-vars textarea holds invalid JSON.
  def _build_payload
    bind_text = (params["bind_vars"].to_s).trim()
    bind_vars = {}
    if !bind_text.blank?
      bind_vars = JSON.parse(bind_text) rescue nil
      return nil if bind_vars.nil? || !bind_text.starts_with("{")
    end
    # cache: false -- the console is for inspecting live data and measuring
    # real execution time; a cached result would silently lie about both.
    return { "query": params["query"].to_s, "bindVars": bind_vars, "batchSize": 200, "cache": false }
  end

  def _render_results(result)
    @query_error = result["ok"] ? "" : (result["error"] ?? "request failed")
    data = result["data"] ?? {}
    @rows = data["result"] ?? []
    if data["has_more"] && !data["id"].to_s.blank?
      SolidbClient.delete_api("/_api/cursor/" + data["id"].to_s)
    end
    @meta = data
    return render("query/_results", { "layout": false })
  end

  def _render_explain(result)
    @explain_error = result["ok"] ? "" : (result["error"] ?? "request failed")
    @plan = result["data"] ?? {}
    return render("query/_explain", { "layout": false })
  end

  def _load_advisor(include_history = false)
    endpoint = SolidbEndpoints.index_advisor(@db)
    if include_history
      endpoint = endpoint + "?include_history=true"
    end
    advice = SolidbClient.get_api(endpoint)
    @slow_queries = (advice["data"] ?? {})["history"]
    @advisor_available = advice["ok"]
    @sample_size = (advice["data"] ?? {})["sample_size"]
    @suggestions = (advice["data"] ?? {})["result"] ?? []
    @regressions = (advice["data"] ?? {})["regressions"] ?? []
    @unused_indexes = (advice["data"] ?? {})["unused_indexes"] ?? []
    @autopilot = (advice["data"] ?? {})["autopilot"] ?? {}
  end

  def _load_slow
    this._load_advisor(true)
    if @advisor_available && !@slow_queries.nil?
      return
    end
    if @advisor_available && @sample_size == 0
      @slow_queries = []
      return
    end
    statement = "FOR q IN _slow_queries SORT q.timestamp DESC LIMIT 200 RETURN q"
    result = SolidbClient.post_api(SolidbEndpoints.cursor(@db), { "query": statement })
    @slow_queries = (result["data"] ?? {})["result"] ?? []
    if !result["ok"]
      @flash_error = result["error"] ?? "request failed"
      @solidb_down = (result["status"] ?? -1) == 0
    end
  end

  # 0 when the _slow_queries collection is missing or the query fails --
  # the badge just stays hidden. (COLLECT WITH COUNT INTO parses in the AST
  # but the SDBQL parser rejects it at runtime; counting rows client-side
  # with a cap is the portable form.)
  def _count_slow
    statement = "FOR q IN _slow_queries LIMIT 999 RETURN 1"
    result = SolidbClient.post_api(SolidbEndpoints.cursor(@db), { "query": statement })
    return 0 if !result["ok"]
    rows = (result["data"] ?? {})["result"] ?? []
    return rows.length()
  end
end
