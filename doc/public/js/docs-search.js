/* SoliDB docs — command palette.
   Opens with Cmd/Ctrl-K or "/", ESC closes. Indexes every doc page (from the
   sidebar) plus every SDBQL function, language page and keyword (fetched
   from the generated index), so they are findable from any page, including
   the docs home. Matched text is highlighted in each result. */
(function () {
  "use strict";

  // The SDBQL reference's index: every function and alias, the language
  // pages, their sections and the keywords that lead to them. It is generated
  // by doc/tools/sdbql_docs.py from the reference's sources (doc/data/sdbql/)
  // into public/data/sdbql-index.json; the layout gives that file's address in
  // this script's data-index attribute. Nothing about SDBQL is written here.
  var INDEX_URL = (document.currentScript && document.currentScript.getAttribute("data-index")) ||
    window.__soliDocsIndexUrl || "/data/sdbql-index.json";
  window.__soliDocsIndexUrl = INDEX_URL;

  var pageIndex = null, funcs = null, keywords = null, active = -1;
  // Kept on window: a soft navigation re-evaluates this script, not the fetch.
  var reference = window.__soliDocsIndex || null;
  var loading = false;

  function loadReference() {
    if (reference || loading || !window.fetch) return;
    loading = true;
    fetch(INDEX_URL)
      .then(function (response) { return response.ok ? response.json() : Promise.reject(response.status); })
      .then(function (data) {
        reference = window.__soliDocsIndex = data;
        funcs = null; keywords = null;
        if (isOpen() && inputEl()) search(inputEl().value);
      })
      .catch(function () { loading = false; });
  }

  // Look the modal parts up live on every use. Soli's soft navigation
  // (soli:load) swaps the page <body>, so any node captured once at load
  // becomes a detached, dead element after the first in-app navigation — which
  // is exactly why Cmd-K stopped working. Fresh lookups always hit the live DOM.
  function modalEl()   { return document.getElementById("docs-search-modal"); }
  function inputEl()   { return document.getElementById("docs-search-input"); }
  function resultsEl() { return document.getElementById("docs-search-results"); }

  function esc(s) {
    return String(s).replace(/[&<>"]/g, function (c) {
      return { "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" }[c];
    });
  }

  // Wrap the matched query span in each result label/signature.
  function mark(text, q) {
    var safe = esc(text);
    if (!q) return safe;
    var i = text.toLowerCase().indexOf(q);
    if (i < 0) return safe;
    return esc(text.slice(0, i)) + '<span class="ds-hl">' +
      esc(text.slice(i, i + q.length)) + "</span>" + esc(text.slice(i + q.length));
  }

  function buildPageIndex() {
    if (pageIndex) return pageIndex;
    pageIndex = [];
    var seen = {};
    document.querySelectorAll(".docs-side a[href^='/docs']").forEach(function (a) {
      var href = a.getAttribute("href");
      if (!href || seen[href]) return;
      seen[href] = true;
      var section = "";
      var secEl = a.closest(".sb-sec");
      if (secEl) { var t = secEl.querySelector(".sb-sec-title"); if (t) section = t.textContent.trim(); }
      var label = a.textContent.trim().replace(/\s+/g, " ");
      pageIndex.push({ kind: "page", href: href, label: label, sig: "", meta: section,
                       terms: (label + " " + section).toLowerCase() });
    });
    return pageIndex;
  }

  // [name, signature, summary, category, href] for each function and alias.
  function buildFuncs() {
    if (funcs) return funcs;
    if (!reference) return [];
    funcs = reference.functions.map(function (f) {
      return { kind: "fn", href: f[4], label: f[0], sig: f[1], meta: f[3], desc: f[2],
               terms: (f[0] + " " + f[1] + " " + f[2]).toLowerCase() };
    });
    return funcs;
  }

  // Language pages [title, syntax, summary, group, href], their sections
  // [heading, page, href] and keywords [name, syntax, summary, href].
  function buildKeywords() {
    if (keywords) return keywords;
    if (!reference) return [];
    keywords = reference.pages.map(function (p) {
      return { kind: "kw", href: p[4], label: p[0], sig: p[1], meta: p[3], desc: p[2],
               terms: (p[0] + " " + p[1] + " " + p[2]).toLowerCase() };
    }).concat((reference.keywords || []).map(function (k) {
      return { kind: "kw", href: k[3], label: k[0], sig: k[1], meta: "syntax", desc: k[2],
               terms: (k[0] + " " + k[1] + " " + k[2]).toLowerCase() };
    }));
    // A section a keyword already leads to (OFFSET -> limit#offset) would be
    // the same result twice, with less said about it.
    var taken = {};
    keywords.forEach(function (k) { taken[k.href] = true; });
    keywords = keywords.concat(reference.sections.filter(function (h) {
      return !taken[h[2]];
    }).map(function (h) {
      return { kind: "kw", href: h[2], label: h[0], sig: "", meta: h[1], desc: "",
               terms: (h[0] + " " + h[1]).toLowerCase() };
    }));
    return keywords;
  }

  // Edit distance (Levenshtein) — used to rank near-misses/typos by closeness.
  function editDistance(a, b) {
    var m = a.length, n = b.length;
    if (m === 0) return n;
    if (n === 0) return m;
    var prev = [], cur = [], j, i;
    for (j = 0; j <= n; j++) prev[j] = j;
    for (i = 1; i <= m; i++) {
      cur[0] = i;
      var ca = a.charCodeAt(i - 1);
      for (j = 1; j <= n; j++) {
        var cost = ca === b.charCodeAt(j - 1) ? 0 : 1;
        var del = prev[j] + 1, ins = cur[j - 1] + 1, sub = prev[j - 1] + cost;
        cur[j] = del < ins ? (del < sub ? del : sub) : (ins < sub ? ins : sub);
      }
      var swap = prev; prev = cur; cur = swap;
    }
    return prev[n];
  }

  // Distance to the query: lower = closer, and results are sorted ascending.
  // Tiers keep exact/prefix/word matches ahead of loose fuzzy hits, with the
  // edit distance and length gap breaking ties within each tier.
  function scoreOf(item, q) {
    var name = item.label.toLowerCase();
    if (name === q) return 0;                                    // exact name
    if (name.indexOf(q) === 0) return 2 + (name.length - q.length) * 0.1;   // name prefix
    // query starts a word inside the name ("search" → COMMUNITY_SEARCH)
    var tokens = name.split(/[_\-\s]+/);
    for (var t = 0; t < tokens.length; t++) {
      if (tokens[t].indexOf(q) === 0) return 8 + (name.length - q.length) * 0.05;
    }
    var pos = name.indexOf(q);
    if (pos > 0) return 20 + pos * 0.5 + (name.length - q.length) * 0.05;   // name contains
    // typo tolerance: fuzzy-match the query against the whole name or any single
    // token (so "comunity" still finds COMMUNITY_SEARCH), ranked by edit distance.
    var tol = Math.max(1, Math.floor(q.length / 3));
    var best = Infinity;
    if (Math.abs(name.length - q.length) <= 2) best = editDistance(name, q);
    for (var k = 0; k < tokens.length; k++) {
      if (Math.abs(tokens[k].length - q.length) <= 2) {
        var dk = editDistance(tokens[k], q);
        if (dk < best) best = dk;
      }
    }
    if (best <= tol) return 50 + best;
    var ti = item.terms.indexOf(q);
    if (ti >= 0) return 120 + ti * 0.01;                         // signature / description
    return Infinity;
  }

  function search(q) {
    loadReference();
    // A language page is in the sidebar too; its richer entry wins.
    var richer = {};
    buildKeywords().forEach(function (k) { richer[k.href] = true; });
    var all = buildPageIndex().filter(function (p) { return !richer[p.href]; })
      .concat(buildKeywords()).concat(buildFuncs());
    q = q.trim().toLowerCase();
    active = 0;
    if (!q) {
      // default: pages first, then a taste of functions
      var pages = buildPageIndex().slice(0, 30);
      render(pages, "");
      return;
    }
    var scored = all.map(function (it) { return { it: it, s: scoreOf(it, q) }; })
      .filter(function (r) { return r.s !== Infinity; })
      .sort(function (a, b) { return a.s - b.s; })
      .slice(0, 50)
      .map(function (r) { return r.it; });
    render(scored, q);
  }

  function render(list, q) {
    var results = resultsEl();
    if (!results) return;
    if (!list.length) {
      results.innerHTML = '<div class="ds-empty">No matches for “' + esc(q) + '”.</div>';
      return;
    }
    results.innerHTML = list.map(function (item, i) {
      var kind = item.kind === "fn"
        ? '<span class="ds-kind ds-kind-fn">fn</span>'
        : item.kind === "kw"
          ? '<span class="ds-kind ds-kind-kw">kw</span>'
          : '<span class="ds-kind ds-kind-page"><i class="fas fa-file-lines"></i></span>';
      var main = '<span class="ds-label">' + mark(item.label, q) + "</span>";
      if (item.kind === "fn" || item.kind === "kw") {
        main += '<span class="ds-sig">' + mark(item.sig, q) + "</span>";
      }
      var meta = item.kind === "fn"
        ? '<span class="ds-meta ds-meta-fn">' + esc(item.meta) + "</span>"
        : item.kind === "kw"
          ? '<span class="ds-meta ds-meta-kw">' + esc(item.meta) + "</span>"
          : '<span class="ds-meta">' + esc(item.meta) + "</span>";
      return '<a href="' + esc(item.href) + '" class="ds-item' + (i === active ? " active" : "") +
        '" data-i="' + i + '">' + kind + '<span class="ds-body">' + main + "</span>" + meta + "</a>";
    }).join("");
  }

  function open() {
    var modal = modalEl(), input = inputEl();
    if (!modal || !input) return;
    modal.style.display = "flex";
    document.documentElement.style.overflow = "hidden";
    input.value = "";
    search("");
    setTimeout(function () { input.focus(); }, 0);
  }
  function close() {
    var modal = modalEl();
    if (modal) modal.style.display = "none";
    // Always release the scroll lock. <html> survives soli:load body swaps, so
    // a lock left set here would freeze the next page until a hard reload.
    document.documentElement.style.overflow = "";
  }
  function isOpen() {
    var modal = modalEl();
    return !!modal && modal.style.display === "flex";
  }

  function items() {
    var results = resultsEl();
    return results ? Array.prototype.slice.call(results.querySelectorAll(".ds-item")) : [];
  }
  function highlight() {
    items().forEach(function (el, i) { el.classList.toggle("active", i === active); });
    var el = items()[active];
    if (el) el.scrollIntoView({ block: "nearest" });
  }

  // Wire the modal's own listeners. Runs on first load and again after every
  // soli:load navigation, because the <body> (and this modal) is replaced each
  // time. The dataset flag prevents double-binding when the same node happens
  // to survive a navigation.
  function init() {
    var modal = modalEl(), input = inputEl();
    if (!modal || !input) return;
    // Land every navigation in a clean state: the palette is closed and, above
    // all, the scroll lock is released. Selecting a result that resolves to a
    // same-page anchor fires no nav event, and a soli:load swap keeps <html>
    // alive — either way an un-released lock would leave the page frozen.
    close();
    // The sidebar was re-rendered, so its links (and the active page) changed —
    // drop the cached indexes so they rebuild from the current DOM.
    pageIndex = null; funcs = null; keywords = null; active = -1;
    // Fetch the reference's index when the browser has a moment, so the
    // first search already knows the functions.
    if (window.requestIdleCallback) window.requestIdleCallback(loadReference);
    else setTimeout(loadReference, 800);
    if (modal.dataset.dsBound === "1") return;
    modal.dataset.dsBound = "1";

    input.addEventListener("input", function () { search(inputEl().value); });
    input.addEventListener("keydown", function (e) {
      var list = items();
      if (e.key === "ArrowDown") { e.preventDefault(); active = Math.min(active + 1, list.length - 1); highlight(); }
      else if (e.key === "ArrowUp") { e.preventDefault(); active = Math.max(active - 1, 0); highlight(); }
      else if (e.key === "Enter") {
        e.preventDefault();
        var target = list[active];
        if (target) { close(); window.location.href = target.getAttribute("href"); }
      }
    });
    // Close (releasing the scroll lock) whenever a result is chosen by click —
    // the link's own href still performs the navigation.
    modal.addEventListener("click", function (e) {
      if (e.target === modalEl()) { close(); return; }
      if (e.target.closest && e.target.closest(".ds-item")) close();
    });
  }

  window.SoliDocsSearch = { open: open, close: close, isOpen: isOpen, init: init };

  // Document-lifetime bindings: attach exactly once, even if this script is
  // re-evaluated when soli:load swaps in a new <body>. They dispatch through
  // window.SoliDocsSearch, which always points at the current handlers.
  if (!window.__soliDocsSearchGlobal) {
    window.__soliDocsSearchGlobal = true;

    document.addEventListener("keydown", function (e) {
      var api = window.SoliDocsSearch;
      if (!api) return;
      var openKey = (e.key === "k" || e.key === "K") && (e.metaKey || e.ctrlKey);
      var slashKey = e.key === "/" && !e.metaKey && !e.ctrlKey &&
        !/^(input|textarea|select)$/i.test((e.target.tagName || "")) && !e.target.isContentEditable;
      if (openKey || slashKey) {
        e.preventDefault();
        api.isOpen() ? api.close() : api.open();
      } else if (e.key === "Escape") { api.close(); }
    });

    // soli:load fires on every in-app navigation; DOMContentLoaded covers the
    // initial hard load. Listen on both document and window so we catch the
    // event no matter where the framework dispatches it.
    var reinit = function () { var api = window.SoliDocsSearch; if (api) api.init(); };
    document.addEventListener("DOMContentLoaded", reinit);
    document.addEventListener("soli:load", reinit);
    window.addEventListener("soli:load", reinit);
  }

  // Run immediately — this script sits at the end of <body>, so the DOM (and the
  // modal) already exist, on the first load and on any soft-nav script re-eval.
  init();
})();
