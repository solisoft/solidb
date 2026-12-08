#!/usr/bin/env python3
"""The SDBQL reference's toolkit.

The reference is written as data: one TOML file per function in
doc/data/sdbql/functions/, one Markdown file per language page in
doc/data/sdbql/language/. This tool reads those sources and

  lint       checks their shape and cross-references, without a server;
  record     runs every example on a SoliDB server and writes what it
             answered into the source files;
  check      runs every example and fails where the answer differs from the
             one written;
  build      compiles the sources to doc/data/sdbql/build/ (what the site
             renders) and to the search palette's index;
  inventory  lists the function names the server accepts that have no page;
  run        runs one query on the sample data and prints the answer as a
             page would show it: `run 'RETURN PAD_LEFT("7", 3, "0")' ['{"x": 1}']`.

record, check and inventory need a server to talk to:

  SOLIDB_URL   default http://127.0.0.1:6745
  SOLIDB_USER  default admin
  SOLIDB_PASS  no default

They work in a database of their own (sdbqldocs_<pid>), created with the
sample collections of fixtures.json and dropped at the end. Point them at a
throwaway server all the same: an example may create a graph or a view.

Standard library only (tomllib: Python 3.11 or later).
"""

from __future__ import annotations

import argparse
import base64
import html
import json
import math
import os
import re
import sys
import tomllib
import urllib.error
import urllib.request
from pathlib import Path

DOC = Path(__file__).resolve().parent.parent
REPO = DOC.parent
DATA = DOC / "data" / "sdbql"
FUNCTIONS = DATA / "functions"
LANGUAGE = DATA / "language"
BUILD = DATA / "build"
PALETTE = DOC / "public" / "data" / "sdbql-index.json"
SAMPLE_SCRIPT = DOC / "public" / "data" / "sdbql-sample.sh"
REDIRECTS = DATA / "redirects.toml"
SDBQL_SRC = REPO / "crates" / "solidb-sdbql" / "src" / "sdbql"

FN_URL = "/docs/sdbql/functions/"
PAGE_URL = "/docs/sdbql/"

# What the pages call the database the sample collections live in.
SAMPLE_DATABASE = "bookshop"

FORMS = ("function", "aggregate", "window")
FUNCTION_KEYS = {
    "name", "category", "signature", "signatures", "summary", "aliases", "forms",
    "since", "description", "params", "returns", "examples", "notes", "see_also",
}
PARAM_KEYS = {"name", "type", "desc", "optional", "default"}
RETURN_KEYS = {"type", "desc"}
EXAMPLE_KEYS = {"title", "text", "query", "bind", "result", "error", "volatile", "keep", "not_run"}
# Names the executor's tables list that a query cannot call: SORT( is read as
# the SORT clause, and COLLECT, though the aggregate table maps it to
# ARRAY_AGG, is refused after AGGREGATE (`Expected aggregate function name`).
UNCALLABLE = {"SORT", "COLLECT"}
WRITE_WORDS = re.compile(
    r"\b(INSERT|UPDATE|REPLACE|REMOVE|UPSERT|CREATE_GRAPH|DROP_GRAPH|CREATE_VIEW|DROP_VIEW"
    r"|VERSION_TAG|SEARCH_INDEX|ROW_POLICY)\b"
)


class Problem(Exception):
    """A source file that cannot be used as it is."""


# --------------------------------------------------------------------------
# Markdown, the subset the reference is written in
# --------------------------------------------------------------------------

class Markup:
    """Renders the reference's Markdown subset to HTML.

    Inline: `code`, **strong**, *emphasis*, [text](/path or https://…) and
    [[NAME]], a link to the page of a function or of a language page.
    Blocks: paragraphs, - and 1. lists, | tables, > notes, ``` code, and
    ## / ### / #### headings.
    """

    def __init__(self, resolve, title=None):
        # resolve(name) -> href, or None when nothing has that name.
        # title(name) -> the text a link to name shows when it gives none.
        self.resolve = resolve
        self.title = title or (lambda name: name)
        self.unresolved: list[str] = []

    def inline(self, text: str) -> str:
        # Code spans are set aside as \x00N\x00 while the prose is rendered,
        # and put back after: their text must not be read as links or
        # emphasis, but **`[lon, lat]`** must still find both of its **.
        spans: list[str] = []

        def keep(match):
            spans.append("<code>" + html.escape(match.group(1), quote=False) + "</code>")
            return f"\x00{len(spans) - 1}\x00"

        prose = self._prose(re.sub(r"`([^`\n]+)`", keep, text.replace("\x00", "")))
        return re.sub(r"\x00(\d+)\x00", lambda m: spans[int(m.group(1))], prose)

    def _prose(self, text: str) -> str:
        text = html.escape(text, quote=False)

        def ref(match):
            name = match.group(1)
            href = self.resolve(name)
            if name == name.lower():
                # A language page: its title, as prose.
                label = match.group(2) or html.escape(self.title(name), quote=False)
                if href is None:
                    self.unresolved.append(name)
                    return label
                return f'<a href="{href}">{label}</a>'
            label = match.group(2) or name
            if href is None:
                self.unresolved.append(name)
                return "<code>" + label + "</code>"
            return f'<a class="ref" href="{href}"><code>{label}</code></a>'

        text = re.sub(r"\[\[([A-Za-z0-9_ -]+?)(?:\|([^\]]+))?\]\]", ref, text)

        def link(match):
            label, href = match.group(1), match.group(2)
            if not re.match(r"^(/|#|https://)", href):
                raise Problem(f"link target must start with /, # or https://: {href}")
            return f'<a href="{html.escape(href)}">{label}</a>'

        text = re.sub(r"\[([^\]]+)\]\(([^)\s]+)\)", link, text)
        text = re.sub(r"\*\*(?=\S)(.+?)(?<=\S)\*\*", r"<strong>\1</strong>", text)
        text = re.sub(r"(?<![\w*])\*(?=[^\s*])(.+?)(?<=[^\s*])\*(?![\w*])", r"<em>\1</em>", text)
        return text

    def text(self, source: str) -> str:
        """Plain text of an inline source, for meta tags and search."""
        text = re.sub(r"`([^`\n]+)`", r"\1", source)
        text = re.sub(r"\[\[([A-Za-z0-9_ -]+?)(?:\|([^\]]+))?\]\]", lambda m: m.group(2) or m.group(1), text)
        text = re.sub(r"\[([^\]]+)\]\(([^)\s]+)\)", r"\1", text)
        text = re.sub(r"\*\*(.+?)\*\*", r"\1", text)
        return re.sub(r"\s+", " ", text).strip()

    def blocks(self, source: str, on_code=None) -> str:
        """HTML of a block source. on_code(lang, body, following) may take
        over a fenced block: it returns HTML, or None to leave it alone."""
        lines = source.strip("\n").split("\n")
        out: list[str] = []
        i = 0
        while i < len(lines):
            line = lines[i]
            if not line.strip():
                i += 1
                continue
            fence = re.match(r"^```([a-z0-9_-]*)\s*$", line)
            if fence:
                body, i = self._fenced(lines, i)
                lang = fence.group(1)
                handled = None
                if on_code is not None:
                    following = None
                    bind = None
                    j = i
                    while j < len(lines) and not lines[j].strip():
                        j += 1
                    nxt = re.match(r"^```([a-z0-9_-]+)\s*$", lines[j]) if j < len(lines) else None
                    if nxt and nxt.group(1) == "bind":
                        bind, j = self._fenced(lines, j)
                        while j < len(lines) and not lines[j].strip():
                            j += 1
                        nxt = re.match(r"^```([a-z0-9_-]+)\s*$", lines[j]) if j < len(lines) else None
                    if nxt and nxt.group(1) in ("result", "error", "volatile"):
                        follow_body, after = self._fenced(lines, j)
                        following = (nxt.group(1), follow_body, bind)
                    handled = on_code(lang, body, following)
                    if handled is not None and following is not None:
                        i = after
                if handled is not None:
                    out.append(handled)
                else:
                    cls = f' class="language-{lang}"' if lang else ""
                    out.append(f"<pre><code{cls}>" + html.escape(body, quote=False) + "</code></pre>")
                continue
            heading = re.match(r"^(#{2,4}) +(.+?)\s*(?:\{#([a-z0-9-]+)\})?$", line)
            if heading:
                level = len(heading.group(1))
                anchor = heading.group(3) or slugify(self.text(heading.group(2)))
                out.append(f'<h{level} id="{anchor}">{self.inline(heading.group(2))}</h{level}>')
                i += 1
                continue
            if line.lstrip().startswith("|"):
                rows = []
                while i < len(lines) and lines[i].lstrip().startswith("|"):
                    rows.append(lines[i].strip())
                    i += 1
                out.append(self._table(rows))
                continue
            if re.match(r"^(- |\d+\. )", line):
                ordered = not line.startswith("- ")
                items: list[str] = []
                while i < len(lines) and (re.match(r"^(- |\d+\. )", lines[i]) or re.match(r"^\s{2,}\S", lines[i])):
                    if re.match(r"^(- |\d+\. )", lines[i]):
                        items.append(re.sub(r"^(- |\d+\. )", "", lines[i]))
                    else:
                        items[-1] += " " + lines[i].strip()
                    i += 1
                tag = "ol" if ordered else "ul"
                out.append(f"<{tag}>" + "".join(f"<li>{self.inline(item)}</li>" for item in items) + f"</{tag}>")
                continue
            if line.startswith(">"):
                quote = []
                while i < len(lines) and lines[i].startswith(">"):
                    quote.append(lines[i][1:].strip())
                    i += 1
                out.append('<div class="ref-note">' + self.blocks("\n".join(quote)) + "</div>")
                continue
            para = []
            while i < len(lines) and lines[i].strip() and not re.match(r"^(```|#{2,4} |- |\d+\. |>|\s*\|)", lines[i]):
                para.append(lines[i].strip())
                i += 1
            out.append("<p>" + self.inline(" ".join(para)) + "</p>")
        return "\n".join(out)

    @staticmethod
    def _fenced(lines, start):
        body = []
        i = start + 1
        while i < len(lines) and not re.match(r"^```\s*$", lines[i]):
            body.append(lines[i])
            i += 1
        if i >= len(lines):
            raise Problem("a ``` block is not closed")
        return "\n".join(body), i + 1

    def _table(self, rows):
        def cells(row):
            row = row.strip().strip("|")
            return [cell.strip() for cell in re.split(r"(?<!\\)\|", row)]

        if len(rows) < 2 or not re.match(r"^\|?\s*:?-{2,}", rows[1].strip().strip("|").strip()):
            raise Problem("a table needs a header row and a |---| row")
        head = "".join(f"<th>{self.inline(c)}</th>" for c in cells(rows[0]))
        body = ""
        for row in rows[2:]:
            body += "<tr>" + "".join(
                f"<td>{self.inline(c.replace(chr(92) + '|', '|'))}</td>" for c in cells(row)
            ) + "</tr>"
        return f"<table><thead><tr>{head}</tr></thead><tbody>{body}</tbody></table>"


def slugify(text: str) -> str:
    return re.sub(r"[^a-z0-9]+", "-", text.lower()).strip("-") or "section"


# --------------------------------------------------------------------------
# JSON as the server wrote it
# --------------------------------------------------------------------------

class Float(float):
    """A float that remembers how the server spelled it (6.0, 1e-7)."""

    def __new__(cls, text):
        obj = super().__new__(cls, text)
        obj.text = text
        return obj


def parse_json(text: str):
    return json.loads(text, parse_float=Float)


def show_scalar(value) -> str:
    if isinstance(value, Float):
        return value.text
    return json.dumps(value, ensure_ascii=False)


def show(value, indent: int = 0, width: int = 76) -> str:
    """JSON on one line when it fits, one member per line otherwise."""
    flat = show_flat(value)
    if not isinstance(value, (list, dict)) or not value or indent + len(flat) <= width:
        return flat
    pad = " " * (indent + 2)
    if isinstance(value, list):
        inner = [pad + show(item, indent + 2, width) for item in value]
        return "[\n" + ",\n".join(inner) + "\n" + " " * indent + "]"
    inner = []
    for key, item in value.items():
        lead = pad + json.dumps(key, ensure_ascii=False) + ": "
        inner.append(lead + show(item, indent + 2, width - (len(lead) - len(pad))).lstrip())
    return "{\n" + ",\n".join(inner) + "\n" + " " * indent + "}"


def show_flat(value) -> str:
    if isinstance(value, list):
        return "[" + ", ".join(show_flat(item) for item in value) + "]"
    if isinstance(value, dict):
        return "{" + ", ".join(
            json.dumps(key, ensure_ascii=False) + ": " + show_flat(item) for key, item in value.items()
        ) + "}"
    return show_scalar(value)


def same(a, b) -> bool:
    """Equal as JSON, an integer never equal to a float (6 is not 6.0)."""
    if isinstance(a, bool) or isinstance(b, bool) or a is None or b is None:
        return type(a) is type(b) and a == b
    if isinstance(a, (int, float)) and isinstance(b, (int, float)):
        if isinstance(a, float) != isinstance(b, float):
            return False
        if isinstance(a, float):
            return a == b or math.isclose(a, b, rel_tol=1e-12, abs_tol=1e-15) or (math.isnan(a) and math.isnan(b))
        return a == b
    if isinstance(a, str) and isinstance(b, str):
        return a == b
    if isinstance(a, list) and isinstance(b, list):
        return len(a) == len(b) and all(same(x, y) for x, y in zip(a, b))
    if isinstance(a, dict) and isinstance(b, dict):
        return a.keys() == b.keys() and all(same(a[k], b[k]) for k in a)
    return False


def kind(value) -> str:
    if value is None:
        return "null"
    if isinstance(value, bool):
        return "boolean"
    if isinstance(value, (int, float)):
        return "number"
    if isinstance(value, str):
        return "string"
    return "array" if isinstance(value, list) else "object"


def returns_rows(query: str) -> bool:
    """Whether the query's own top level iterates (FOR, a traversal, MATCH):
    its result is then shown as the list of rows it returns. A query that is
    one RETURN shows the value it returns."""
    depth = 0
    i = 0
    n = len(query)
    while i < n:
        ch = query[i]
        if ch in "\"'`":
            i += 1
            while i < n and query[i] != ch:
                i += 2 if query[i] == "\\" else 1
        elif query.startswith("--", i):
            while i < n and query[i] != "\n":
                i += 1
        elif ch in "([{":
            depth += 1
        elif ch in ")]}":
            depth -= 1
        elif depth == 0 and (ch.isalpha() or ch == "_"):
            j = i
            while j < n and (query[j].isalnum() or query[j] == "_"):
                j += 1
            if query[i:j].upper() in ("FOR", "MATCH") and (i == 0 or query[i - 1] not in ".@"):
                return True
            i = j
            continue
        i += 1
    return False


def displayed(query: str, rows):
    """What the page shows for a query that answered `rows`."""
    if not returns_rows(query) and isinstance(rows, list) and len(rows) == 1:
        return rows[0]
    return rows


def show_result(query: str, rows) -> str:
    value = displayed(query, rows)
    if returns_rows(query) and isinstance(value, list) and value:
        scalars = not any(isinstance(row, (list, dict)) for row in value)
        if not (scalars and len(show_flat(value)) <= 76):
            return "[\n" + ",\n".join("  " + show(row, 2) for row in value) + "\n]"
    return show(value)


# --------------------------------------------------------------------------
# Sources
# --------------------------------------------------------------------------

def load_categories():
    path = DATA / "categories.toml"
    data = tomllib.loads(path.read_text())
    categories = data.get("categories", [])
    seen = set()
    for category in categories:
        for key in ("slug", "title", "summary"):
            if not category.get(key):
                raise Problem(f"{path.name}: a category lacks '{key}'")
        if category["slug"] in seen:
            raise Problem(f"{path.name}: category '{category['slug']}' is defined twice")
        seen.add(category["slug"])
    return categories


def load_fixtures():
    return json.loads((DATA / "fixtures.json").read_text())


def function_files(only=None):
    files = sorted(FUNCTIONS.glob("*.toml"))
    if only:
        wanted = set()
        for item in only:
            path = Path(item)
            wanted.add(path.stem.lower() if path.suffix == ".toml" else item.lower())
        missing = wanted - {f.stem for f in files}
        if missing:
            raise Problem("no such function file: " + ", ".join(sorted(missing)))
        files = [f for f in files if f.stem in wanted]
    return files


def load_function(path: Path, categories=None):
    """One function's source, validated. Raises Problem with every fault."""
    faults: list[str] = []
    try:
        fn = tomllib.loads(path.read_text())
    except tomllib.TOMLDecodeError as err:
        raise Problem(f"{path.name}: not valid TOML: {err}")

    def fault(message):
        faults.append(message)

    for key in fn:
        if key not in FUNCTION_KEYS:
            fault(f"unknown key '{key}'")
    name = fn.get("name", "")
    if not re.fullmatch(r"[A-Z][A-Z0-9_]*", name):
        fault("name must be the function's upper-case name")
    elif path.stem != name.lower():
        fault(f"the file of {name} must be named {name.lower()}.toml")
    if categories is not None and fn.get("category") not in {c["slug"] for c in categories}:
        fault(f"category '{fn.get('category')}' is not in categories.toml")

    if ("signature" in fn) == ("signatures" in fn):
        fault("give either signature or signatures")
    signatures = fn.get("signatures") or ([fn["signature"]] if fn.get("signature") else [])
    if not all(isinstance(s, str) and s.strip() for s in signatures):
        fault("a signature must be text")
    fn["signatures"] = signatures

    summary = fn.get("summary", "")
    if not isinstance(summary, str) or not summary.strip():
        fault("summary is required: one sentence saying what the function returns or does")
    else:
        if not summary.rstrip().endswith("."):
            fault("summary must be a sentence ending with a period")
        if len(summary) > 200:
            fault(f"summary is {len(summary)} characters; keep it under 200")
        if "\n" in summary.strip():
            fault("summary must be one line")

    for key in ("aliases", "see_also", "forms"):
        value = fn.get(key, [])
        if not isinstance(value, list) or not all(isinstance(v, str) for v in value):
            fault(f"{key} must be a list of names")
    for alias in fn.get("aliases", []):
        if not re.fullmatch(r"[A-Z][A-Z0-9_]*", alias):
            fault(f"alias '{alias}' must be an upper-case function name")
    forms = fn.get("forms", ["function"])
    if not forms or any(form not in FORMS for form in forms):
        fault("forms holds one or more of: " + ", ".join(FORMS))
    fn["forms"] = forms

    for key in ("description", "notes"):
        if key in fn and not isinstance(fn[key], str):
            fault(f"{key} must be text")
    if not fn.get("description", "").strip():
        fault("description is required")

    params = fn.get("params", [])
    if not isinstance(params, list):
        fault("params must be a list of tables")
        params = []
    signature_text = " ".join(signatures)
    for param in params:
        if not isinstance(param, dict):
            fault("each param is a table")
            continue
        for key in param:
            if key not in PARAM_KEYS:
                fault(f"param: unknown key '{key}'")
        for key in ("name", "type", "desc"):
            if not isinstance(param.get(key), str) or not param.get(key).strip():
                fault(f"param '{param.get('name', '?')}': '{key}' is required")
        if isinstance(param.get("name"), str) and not re.search(
            r"(?<![A-Za-z0-9_])" + re.escape(param["name"]) + r"(?![A-Za-z0-9_])", signature_text
        ):
            fault(f"param '{param['name']}' is not in the signature")
        if "optional" in param and not isinstance(param["optional"], bool):
            fault(f"param '{param.get('name')}': optional is true or false")
        if "default" in param and not isinstance(param["default"], str):
            fault(f"param '{param.get('name')}': default is text, as it would be typed in a query")

    returns = fn.get("returns")
    if not isinstance(returns, dict) or not isinstance(returns.get("type"), str):
        fault("[returns] with a type is required")
    else:
        for key in returns:
            if key not in RETURN_KEYS:
                fault(f"returns: unknown key '{key}'")

    examples = fn.get("examples", [])
    if not isinstance(examples, list) or not examples:
        fault("at least one [[examples]] is required")
        examples = []
    for number, example in enumerate(examples, 1):
        where = f"example {number}"
        for key in example:
            if key in FUNCTION_KEYS and key not in EXAMPLE_KEYS:
                fault(f"'{key}' is written after an [[examples]] header, so TOML reads it as part of that "
                      "example; move it above the first [[params]] / [returns] / [[examples]]")
            elif key not in EXAMPLE_KEYS:
                fault(f"{where}: unknown key '{key}'")
        if not isinstance(example.get("title"), str) or not example["title"].strip():
            fault(f"{where}: title is required")
        if not isinstance(example.get("query"), str) or not example["query"].strip():
            fault(f"{where}: query is required")
        if "result" in example and "error" in example:
            fault(f"{where}: give result or error, not both")
        if "bind" in example:
            try:
                if not isinstance(json.loads(example["bind"]), dict):
                    raise ValueError
            except (TypeError, ValueError):
                fault(f"{where}: bind must be a JSON object, as text")
        for flag in ("volatile", "keep"):
            if flag in example and not isinstance(example[flag], bool):
                fault(f"{where}: {flag} is true or false")
        if "not_run" in example:
            if not isinstance(example["not_run"], str) or not example["not_run"].strip():
                fault(f"{where}: not_run says, in a few words, what the example needs that the docs server lacks")
            elif not example.get("result", "").strip():
                fault(f"{where}: an example that is not run needs its result written by hand")
        if isinstance(example.get("result"), str) and example["result"].strip():
            try:
                parse_json(example["result"])
            except ValueError:
                fault(f"{where}: result is not JSON; run `record` to write it")

    if faults:
        raise Problem("\n".join(f"{path.name}: {message}" for message in faults))
    return fn


class Catalog:
    """Every function source, with the names they answer to."""

    def __init__(self, only=None, strict=True):
        self.categories = load_categories()
        self.functions: dict[str, dict] = {}
        self.paths: dict[str, Path] = {}
        self.lookup: dict[str, str] = {}
        problems = []
        for path in function_files():
            try:
                fn = load_function(path, self.categories)
            except Problem as err:
                if strict or (only and path.stem in only):
                    problems.append(str(err))
                continue
            self.functions[fn["name"]] = fn
            self.paths[fn["name"]] = path
        for name, fn in self.functions.items():
            for answer in [name] + fn.get("aliases", []):
                other = self.lookup.get(answer)
                if other and other != name:
                    problems.append(f"{answer} is claimed by both {other} and {name}")
                self.lookup[answer] = name
        category_slugs = {c["slug"] for c in self.categories}
        for answer in self.lookup:
            if answer.lower() in category_slugs:
                problems.append(f"{answer} has the name of a category; rename the category")
        if problems:
            raise Problem("\n".join(problems))
        self.pages = language_slugs()

    def href(self, name: str):
        """Where [[name]] leads. Written in upper case it is a function, by
        name or alias; in lower case, a language page by its slug. FILTER is
        the function, filter the clause."""
        if name != name.lower():
            target = self.lookup.get(name.upper().replace(" ", "_"))
            return FN_URL + target.lower() if target else None
        return PAGE_URL + name if name in self.pages else None

    def title(self, name: str) -> str:
        return self.pages.get(name, name)

    def in_category(self, slug):
        return sorted((fn for fn in self.functions.values() if fn["category"] == slug), key=lambda fn: fn["name"])


# --------------------------------------------------------------------------
# The server
# --------------------------------------------------------------------------

class Server:
    def __init__(self):
        self.url = os.environ.get("SOLIDB_URL", "http://127.0.0.1:6745").rstrip("/")
        user = os.environ.get("SOLIDB_USER", "admin")
        password = os.environ.get("SOLIDB_PASS", "")
        self.auth = "Basic " + base64.b64encode(f"{user}:{password}".encode()).decode()
        self.database = f"sdbqldocs_{os.getpid()}"
        self.dirty = True
        self.stale = False
        self.created = False

    def call(self, method, path, body=None):
        request = urllib.request.Request(
            self.url + path,
            method=method,
            data=json.dumps(body).encode() if body is not None else None,
            headers={"Authorization": self.auth, "Content-Type": "application/json"},
        )
        try:
            with urllib.request.urlopen(request, timeout=60) as response:
                raw = response.read().decode()
                return response.status, (parse_json(raw) if raw.strip() else None)
        except urllib.error.HTTPError as err:
            raw = err.read().decode(errors="replace")
            try:
                return err.code, parse_json(raw)
            except ValueError:
                return err.code, {"error": raw}
        except urllib.error.URLError as err:
            raise Problem(f"cannot reach {self.url}: {err.reason}. Set SOLIDB_URL, SOLIDB_USER, SOLIDB_PASS.")

    def version(self):
        status, body = self.call("GET", "/_api/health")
        return (body or {}).get("version") if status == 200 and isinstance(body, dict) else None

    def reset(self):
        """A fresh database holding the sample collections."""
        if self.created:
            self.call("DELETE", f"/_api/database/{self.database}")
        status, body = self.call("POST", "/_api/database", {"name": self.database})
        if status not in (200, 201):
            raise Problem(f"cannot create database {self.database}: {status} {body}")
        self.created = True
        base = f"/_api/database/{self.database}"
        for collection in load_fixtures()["collections"]:
            name = collection["name"]
            spec = {"name": name}
            if collection.get("type", "document") != "document":
                spec["type"] = collection["type"]
            spec.update(collection.get("options", {}))
            status, body = self.call("POST", f"{base}/collection", spec)
            if status not in (200, 201):
                raise Problem(f"cannot create collection {name}: {status} {body}")
            status, body = self.call(
                "POST", f"{base}/cursor",
                {"query": f"FOR d IN @docs INSERT d INTO {name}", "bindVars": {"docs": collection["docs"]}, "cache": False},
            )
            if status != 200:
                raise Problem(f"cannot load collection {name}: {status} {body}")
            for index in collection.get("indexes", []):
                status, body = self.call("POST", f"{base}/{index['api']}/{name}", index["body"])
                if status not in (200, 201):
                    raise Problem(f"cannot create index on {name}: {status} {body}")
            for tag in collection.get("version_tags", []):
                status, body = self.call("POST", f"{base}/collection/{name}/version-tags", {"name": tag})
                if status not in (200, 201):
                    raise Problem(f"cannot name the instant {tag} of {name}: {status} {body}")
        self.dirty = False
        self.stale = False

    def drop(self):
        if self.created:
            self.call("DELETE", f"/_api/database/{self.database}")
            self.created = False

    def run(self, query, bind=None):
        """(rows, None) or (None, error message)."""
        if self.dirty:
            self.reset()
        body = {"query": query, "cache": False}
        if bind:
            body["bindVars"] = bind
        status, answer = self.call("POST", f"/_api/database/{self.database}/cursor", body)
        if WRITE_WORDS.search(query.upper()):
            self.dirty = True
        if status == 200 and isinstance(answer, dict) and "result" in answer:
            return self.renamed(answer["result"]), None
        message = answer.get("error") if isinstance(answer, dict) else str(answer)
        return None, self.renamed(str(message))

    def renamed(self, value):
        """The answer with this run's database name written as the sample
        database's, so that an _id reads bookshop:customers/ada on every run."""
        if isinstance(value, str):
            return value.replace(self.database, SAMPLE_DATABASE)
        if isinstance(value, list):
            return [self.renamed(item) for item in value]
        if isinstance(value, dict):
            return {self.renamed(key): self.renamed(item) for key, item in value.items()}
        return value


# --------------------------------------------------------------------------
# Examples: record and check
# --------------------------------------------------------------------------

def example_spans(lines):
    """Where each [[examples]] table of a source file keeps its values:
    a list of {"start", "end", "blocks"}, blocks mapping a key to the first
    and last line of its value (a ''' block, or one line)."""
    spans = []
    current = None
    inside = None
    for number, line in enumerate(lines):
        if inside is not None:
            if line.strip() == "'''":
                if current is not None:
                    current["blocks"][inside[0]] = (inside[1], number)
                inside = None
            continue
        opening = re.match(r"^([a-z_]+) = '''\s*$", line)
        if opening:
            inside = (opening.group(1), number)
            continue
        if re.match(r"^\[\[?[a-z_]+\]?\]\s*$", line):
            if current is not None:
                current["end"] = number
                spans.append(current)
                current = None
            if line.startswith("[[examples]]"):
                current = {"start": number, "end": None, "blocks": {}}
            continue
        single = re.match(r"^([a-z_]+) = ", line)
        if current is not None and single:
            current["blocks"][single.group(1)] = (number, number)
    if current is not None:
        current["end"] = len(lines)
        spans.append(current)
    return spans


def write_examples(path: Path, outcomes):
    """Write each example's recorded result or error into its source."""
    lines = path.read_text().split("\n")
    spans = example_spans(lines)
    if len(spans) != len(outcomes):
        raise Problem(
            f"{path.name}: found {len(spans)} [[examples]] blocks for {len(outcomes)} examples; write multi-line "
            "values as key = ''' on its own line, closed by ''' alone on a line"
        )
    for span, outcome in sorted(zip(spans, outcomes), key=lambda pair: -pair[0]["start"]):
        if outcome is None:
            continue
        key, text = outcome
        if "'''" in text:
            raise Problem(f"{path.name}: a result holds ''' and cannot be written")
        new = [f"{key} = '''"] + text.split("\n") + ["'''"] if key == "result" else [f"{key} = {json.dumps(text, ensure_ascii=False)}"]
        blocks = span["blocks"]
        for stale in ("result", "error"):
            if stale in blocks and stale != key:
                first, last = blocks[stale]
                del lines[first:last + 1]
                blocks = {k: (a - (last - first + 1), b - (last - first + 1)) if a > last else (a, b) for k, (a, b) in blocks.items() if k != stale}
        if key in blocks:
            first, last = blocks[key]
            lines[first:last + 1] = new
        else:
            after = max(last for _, last in (blocks[k] for k in blocks if k in ("query", "bind", "volatile", "keep", "text", "title")))
            lines[after + 1:after + 1] = new
    path.write_text("\n".join(lines))


def run_examples(catalog: Catalog, names, server: Server, record: bool):
    failures = 0
    ran = 0
    for name in names:
        fn = catalog.functions[name]
        path = catalog.paths[name]
        outcomes = []
        for number, example in enumerate(fn["examples"], 1):
            ran += 1
            where = f"{path.name} example {number} ({example['title']})"
            if "not_run" in example:
                ran -= 1
                outcomes.append(None)
                continue
            bind = json.loads(example["bind"]) if "bind" in example else None
            rows, error = server.run(example["query"].strip("\n"), bind)
            if example.get("keep") and server.dirty:
                # The next example reads what this one wrote.
                server.dirty = False
                server.stale = True
            expects_error = "error" in example
            if error is not None:
                if not expects_error:
                    failures += 1
                    outcomes.append(None)
                    print(f"FAIL {where}\n     the query failed: {error}")
                    continue
                if record:
                    outcomes.append(("error", error))
                else:
                    outcomes.append(None)
                    if example["error"] not in error:
                        failures += 1
                        print(f"FAIL {where}\n     expected the error: {example['error']}\n     got:                {error}")
                continue
            if expects_error:
                failures += 1
                outcomes.append(None)
                print(f"FAIL {where}\n     expected an error, the query answered: {show_flat(rows)[:200]}")
                continue
            text = show_result(example["query"], rows)
            if record:
                outcomes.append(("result", text))
                continue
            outcomes.append(None)
            written = example.get("result", "").strip("\n")
            if not written.strip():
                failures += 1
                print(f"FAIL {where}\n     no result written; run `record`")
                continue
            expected = parse_json(written)
            actual = displayed(example["query"], rows)
            if example.get("volatile"):
                if kind(expected) != kind(actual):
                    failures += 1
                    print(f"FAIL {where}\n     volatile, but the kind changed: {kind(expected)} written, {kind(actual)} answered")
                continue
            if not same(expected, actual):
                failures += 1
                print(f"FAIL {where}\n     written:  {show_flat(expected)[:300]}\n     answered: {show_flat(actual)[:300]}")
            elif written != text:
                failures += 1
                print(f"FAIL {where}\n     the result is right but not laid out as `record` writes it; run `record`")
        if record and any(outcome is not None for outcome in outcomes):
            write_examples(path, outcomes)
        if server.dirty or server.stale:
            server.reset()
    return ran, failures


# --------------------------------------------------------------------------
# Build
# --------------------------------------------------------------------------

def signature_html(signature: str, params) -> str:
    names = {param["name"]: param for param in params}
    out = []
    first = True
    tokens = re.findall(r"[A-Za-z_][A-Za-z0-9_]*|\.\.\.|\s+|.", signature)
    for index, token in enumerate(tokens):
        if re.fullmatch(r"[A-Za-z_][A-Za-z0-9_]*", token):
            following = "".join(tokens[index + 1:index + 2])
            if first and token.isupper():
                out.append(f'<span class="sg-fn">{token}</span>')
                first = False
            elif token in names:
                optional = names[token].get("optional") or following == "?"
                cls = "sg-p is-opt" if optional else "sg-p"
                out.append(f'<span class="{cls}" data-p="{token}">{token}</span>')
            elif token.isupper():
                out.append(f'<span class="sg-kw">{token}</span>')
            else:
                out.append(f'<span class="sg-p">{token}</span>')
        elif token == "?":
            out.append('<span class="sg-opt">?</span>')
        elif token.isspace():
            out.append(" ")
        else:
            out.append(f'<span class="sg-pt">{html.escape(token, quote=False)}</span>')
    return "".join(out)


def fixture_names():
    return [collection["name"] for collection in load_fixtures()["collections"]]


def uses_collections(query: str, names) -> list[str]:
    found = []
    for name in names:
        pattern = r"(\b(IN|INTO|GRAPH|OUTBOUND|INBOUND|ANY)\s+" + re.escape(name) + r"\b)|([\"']" + re.escape(name) + r"[\"'/])"
        if re.search(pattern, query):
            found.append(name)
    return found


def compile_function(fn, catalog: Catalog, markup: Markup, fixtures):
    name = fn["name"]
    category = next(c for c in catalog.categories if c["slug"] == fn["category"])
    siblings = catalog.in_category(fn["category"])
    position = [s["name"] for s in siblings].index(name)

    def neighbour(offset):
        index = position + offset
        if index < 0 or index >= len(siblings):
            return None
        return {"name": siblings[index]["name"], "href": FN_URL + siblings[index]["name"].lower()}

    params = []
    for param in fn.get("params", []):
        optional = bool(param.get("optional")) or bool(
            re.search(r"(?<![A-Za-z0-9_])" + re.escape(param["name"]) + r"\?", " ".join(fn["signatures"]))
        )
        params.append({
            "name": param["name"],
            "type": param["type"],
            "optional": optional,
            "default": param.get("default"),
            "desc_html": markup.inline(param["desc"]),
        })

    examples = []
    for example in fn["examples"]:
        bind = json.loads(example["bind"]) if "bind" in example else {}
        examples.append({
            "title": example["title"],
            "text_html": markup.blocks(example["text"]) if example.get("text") else "",
            "query": example["query"].strip("\n"),
            "bind": [{"name": key, "value": show_flat(value)} for key, value in bind.items()],
            "result": example.get("result", "").strip("\n") if "error" not in example else "",
            "error": example.get("error", ""),
            "volatile": bool(example.get("volatile")),
            "not_run": example.get("not_run", ""),
            "uses": uses_collections(example["query"], fixtures),
        })

    see_also = []
    for other in fn.get("see_also", []):
        target = catalog.lookup.get(other)
        if target is None:
            markup.unresolved.append(other)
            continue
        if target == name:
            continue
        see_also.append({
            "name": target,
            "href": FN_URL + target.lower(),
            "summary": markup.text(catalog.functions[target]["summary"]),
            "summary_html": markup.inline(catalog.functions[target]["summary"]),
        })

    return {
        "name": name,
        "slug": name.lower(),
        "category": fn["category"],
        "category_title": category["title"],
        "forms": fn["forms"],
        "since": fn.get("since"),
        "summary": markup.text(fn["summary"]),
        "summary_html": markup.inline(fn["summary"]),
        "signatures": [{"text": s, "html": signature_html(s, fn.get("params", []))} for s in fn["signatures"]],
        "aliases": fn.get("aliases", []),
        "params": params,
        "returns": {"type": fn["returns"]["type"], "desc_html": markup.inline(fn["returns"].get("desc", ""))},
        "description_html": markup.blocks(fn["description"]),
        "notes_html": markup.blocks(fn["notes"]) if fn.get("notes", "").strip() else "",
        "examples": examples,
        "see_also": see_also,
        "prev": neighbour(-1),
        "next": neighbour(1),
    }


def language_slugs():
    """Each language page's title, by slug."""
    titles = {}
    for path in sorted(LANGUAGE.glob("*.md")) if LANGUAGE.exists() else []:
        found = re.search(r"^title:\s*(.+)$", path.read_text().partition("\n\n")[0], re.M)
        titles[path.stem] = found.group(1).strip() if found else path.stem
    return titles


def load_page(path: Path):
    """A language page: `key: value` lines, a blank line, then Markdown."""
    head, _, body = path.read_text().partition("\n\n")
    meta = {}
    for line in head.split("\n"):
        key, sep, value = line.partition(":")
        if not sep or not re.fullmatch(r"[a-z_]+", key.strip()):
            raise Problem(f"{path.name}: the file opens with `key: value` lines, then a blank line; got: {line}")
        meta[key.strip()] = value.strip()
    for key in ("title", "summary", "group"):
        if not meta.get(key):
            raise Problem(f"{path.name}: '{key}' is required in the header")
    return meta, body


def page_order(path: Path, meta) -> int:
    try:
        return int(meta.get("order", "100"))
    except ValueError:
        raise Problem(f"{path.name}: order is a whole number")


def page_examples(body: str):
    """The (query, kind, expected, bind) of each ```sdbql block followed by
    a ```result or ```error block, in order. bind is the text of a ```bind
    block written between the two, or None."""
    found = []

    def on_code(lang, code, following):
        if lang == "sdbql" and following is not None:
            found.append((code, following[0], following[1], following[2]))
        return None

    Markup(lambda name: "#").blocks(body, on_code)
    return found


def compile_page(path: Path, catalog: Catalog, markup: Markup, fixtures):
    meta, body = load_page(path)
    uses: list[str] = []

    def on_code(lang, code, following):
        if lang != "sdbql" or following is None:
            return None
        for name in uses_collections(code, fixtures):
            if name not in uses:
                uses.append(name)
        kind_, text, bind = following
        out = '<div class="ex-io"><pre class="ex-q"><code class="language-sdbql">' + html.escape(code, quote=False) + "</code></pre>"
        if bind is not None:
            try:
                bound = json.loads(bind)
                if not isinstance(bound, dict):
                    raise ValueError
            except ValueError:
                raise Problem(f"{path.name}: a ```bind block holds a JSON object")
            out += '<div class="ex-bind"><span class="ex-bind-label">Bind variables</span>' + "".join(
                "<code>@" + html.escape(key) + " = " + html.escape(json.dumps(value, ensure_ascii=False), quote=False) + "</code>"
                for key, value in bound.items()
            ) + "</div>"
        cls = {"error": "ex-r is-error", "volatile": "ex-r is-sample"}.get(kind_, "ex-r")
        out += f'<pre class="{cls}"><code class="language-json">' + html.escape(text, quote=False) + "</code></pre></div>"
        return out

    content = markup.blocks(body, on_code)
    headings = [
        {"id": match.group(2), "title": re.sub(r"<[^>]+>", "", match.group(3)), "level": int(match.group(1))}
        for match in re.finditer(r'<h([23]) id="([^"]+)">(.*?)</h\1>', content)
    ]
    return {
        "slug": path.stem,
        "title": meta["title"],
        "summary": markup.text(meta["summary"]),
        "summary_html": markup.inline(meta["summary"]),
        "group": meta["group"],
        "order": page_order(path, meta),
        "syntax": meta.get("syntax", ""),
        "html": content,
        "headings": headings,
        "uses": uses,
    }


def dump(value) -> str:
    return json.dumps(value, ensure_ascii=False, indent=1, sort_keys=False) + "\n"


def compile_fixtures(markup: Markup):
    """The sample collections as the sample-data page shows them."""
    fixtures = load_fixtures()
    collections = []
    for collection in fixtures["collections"]:
        indexes = []
        for index in collection.get("indexes", []):
            body = index["body"]
            what = {"index": body.get("type", "persistent"), "geo": "geo", "vector": "vector"}[index["api"]]
            on = body.get("field") or ", ".join(body.get("fields", []))
            indexes.append({
                "name": body["name"],
                "kind": what,
                "on": on,
                "request": f"POST /_api/database/{{db}}/{index['api']}/{collection['name']}",
                "body": json.dumps(body, ensure_ascii=False),
            })
        collections.append({
            "name": collection["name"],
            "type": collection.get("type", "document"),
            "about_html": markup.inline(collection["about"]),
            "count": len(collection["docs"]),
            "docs": "\n".join(show_flat(doc) for doc in collection["docs"]),
            "indexes": indexes,
        })
    return {"about": fixtures["about"], "collections": collections}


def compile_redirects(catalog: Catalog, page_headings):
    """Where the addresses of the reference's old pages lead.

    redirects.toml maps an old page (sdbql-syntax) to a new path, and each of
    its old anchors to a new path and anchor. The server redirects the page;
    the anchor never reaches it, so the landing page moves on by itself, with
    the map of the anchors that can arrive there."""
    if not REDIRECTS.exists():
        return {"pages": {}, "anchors": {}}
    try:
        source = tomllib.loads(REDIRECTS.read_text())
    except tomllib.TOMLDecodeError as err:
        raise Problem(f"redirects.toml: not valid TOML: {err}")

    def known(target: str, where: str):
        path, _, anchor = target.partition("#")
        if path in ("/docs/sdbql", FN_URL.rstrip("/"), PAGE_URL + "sample-data"):
            return
        if path.startswith(FN_URL):
            name = path[len(FN_URL):]
            if name.upper() not in catalog.lookup and name not in {c["slug"] for c in catalog.categories}:
                raise Problem(f"redirects.toml: {where} leads to {target}, which is no function or category")
            return
        if path.startswith(PAGE_URL):
            slug = path[len(PAGE_URL):]
            if slug not in page_headings:
                raise Problem(f"redirects.toml: {where} leads to {target}, which is no language page")
            if anchor and anchor not in {heading["id"] for heading in page_headings[slug]}:
                raise Problem(f"redirects.toml: {where} leads to {target}, but the page has no such heading")
            return
        if not path.startswith("/docs/"):
            raise Problem(f"redirects.toml: {where} leads to {target}, outside the docs")

    pages = source.get("pages", {})
    for old, target in pages.items():
        known(target, old)
    anchors: dict[str, dict[str, str]] = {}
    for old, mapping in source.get("anchors", {}).items():
        if old not in pages:
            raise Problem(f"redirects.toml: anchors are given for {old}, which [pages] does not redirect")
        landing = pages[old].partition("#")[0]
        for anchor, target in mapping.items():
            known(target, f"{old}#{anchor}")
            anchors.setdefault(landing, {})[anchor] = target
    return {"pages": pages, "anchors": anchors}


def compile_keywords(page_headings):
    """keywords.toml: words of the language that are neither a page's title
    nor a section's (OFFSET, ROLLUP, OUTBOUND…), each with where it is
    documented, for the search palette."""
    path = DATA / "keywords.toml"
    if not path.exists():
        return []
    try:
        entries = tomllib.loads(path.read_text()).get("keywords", [])
    except tomllib.TOMLDecodeError as err:
        raise Problem(f"keywords.toml: not valid TOML: {err}")
    out = []
    for entry in entries:
        for key in ("name", "syntax", "summary", "target"):
            if not isinstance(entry.get(key), str) or not entry[key].strip():
                raise Problem(f"keywords.toml: {entry.get('name', '?')}: '{key}' is required")
        slug, _, anchor = entry["target"].partition("#")
        if slug not in page_headings:
            raise Problem(f"keywords.toml: {entry['name']} leads to {entry['target']}, which is no language page")
        if anchor and anchor not in {heading["id"] for heading in page_headings[slug]}:
            raise Problem(f"keywords.toml: {entry['name']} leads to {entry['target']}, but the page has no such heading")
        out.append([entry["name"], entry["syntax"], entry["summary"], PAGE_URL + entry["target"]])
    return out


def sample_script() -> str:
    """A shell script that loads the sample collections into a database."""
    fixtures = load_fixtures()
    out = [
        "#!/bin/sh",
        "# Loads the sample data of the SDBQL reference (https://solidb.solisoft.net/docs/sdbql/sample-data)",
        "# into a database of a SoliDB server. Generated by doc/tools/sdbql_docs.py from",
        "# doc/data/sdbql/fixtures.json; do not edit.",
        "#",
        "#   SOLIDB_URL=http://localhost:6745 SOLIDB_USER=admin SOLIDB_PASS=secret sh sdbql-sample.sh bookshop",
        "#",
        "# The database is created when it does not exist. A collection that already",
        "# exists stops the script before anything is written to it.",
        "set -eu",
        "",
        f'DB="${{1:-{SAMPLE_DATABASE}}}"',
        'URL="${SOLIDB_URL:-http://localhost:6745}"',
        'USER_NAME="${SOLIDB_USER:-admin}"',
        ': "${SOLIDB_PASS:?set SOLIDB_PASS to the password of $USER_NAME}"',
        "",
        "call() {",
        "    # call METHOD PATH [BODY]: prints the response, fails on an HTTP error.",
        '    if [ $# -ge 3 ]; then',
        '        curl -fsS -u "$USER_NAME:$SOLIDB_PASS" -X "$1" -H "Content-Type: application/json" --data-binary "$3" "$URL$2"',
        "    else",
        '        curl -fsS -u "$USER_NAME:$SOLIDB_PASS" -X "$1" "$URL$2"',
        "    fi",
        "}",
        "",
        'curl -sS -o /dev/null -u "$USER_NAME:$SOLIDB_PASS" -X POST -H "Content-Type: application/json" \\',
        '    --data-binary "{\\"name\\": \\"$DB\\"}" "$URL/_api/database" || true',
        "",
    ]
    for collection in fixtures["collections"]:
        name = collection["name"]
        spec = {"name": name}
        if collection.get("type", "document") != "document":
            spec["type"] = collection["type"]
        spec.update(collection.get("options", {}))
        body = {"query": f"FOR d IN @docs INSERT d INTO {name}", "bindVars": {"docs": collection["docs"]}}
        out.append(f'echo "{name}: {len(collection["docs"])} documents"')
        out.append(f"call POST \"/_api/database/$DB/collection\" '{json.dumps(spec)}' > /dev/null")
        out.append(f"call POST \"/_api/database/$DB/cursor\" \"$(cat <<'JSON'")
        out.append(json.dumps(body, ensure_ascii=False))
        out.append("JSON")
        out.append(')" > /dev/null')
        for index in collection.get("indexes", []):
            out.append(f"call POST \"/_api/database/$DB/{index['api']}/{name}\" '{json.dumps(index['body'])}' > /dev/null")
        for tag in collection.get("version_tags", []):
            out.append(f"call POST \"/_api/database/$DB/collection/{name}/version-tags\" '{json.dumps({'name': tag})}' > /dev/null")
        out.append("")
    out.append('echo "Loaded into $DB. Try: FOR c IN customers SORT c.name RETURN c.name"')
    return "\n".join(out) + "\n"


def build(check: bool, draft: bool = False) -> int:
    catalog = Catalog()
    markup = Markup(catalog.href, catalog.title)
    fixtures = fixture_names()
    outputs: dict[Path, str] = {}

    index_categories = []
    palette = []
    for category in catalog.categories:
        members = catalog.in_category(category["slug"])
        entries = []
        for fn in members:
            entries.append({
                "name": fn["name"],
                "href": FN_URL + fn["name"].lower(),
                "signature": fn["signatures"][0],
                "summary": markup.text(fn["summary"]),
                "summary_html": markup.inline(fn["summary"]),
                "aliases": fn.get("aliases", []),
                "forms": fn["forms"],
            })
            palette.append([fn["name"], fn["signatures"][0], markup.text(fn["summary"]), category["title"],
                            FN_URL + fn["name"].lower()])
            for alias in fn.get("aliases", []):
                palette.append([alias, fn["signatures"][0].replace(fn["name"], alias, 1),
                                f"Alias of {fn['name']}. " + markup.text(fn["summary"]), category["title"],
                                FN_URL + fn["name"].lower()])
            outputs[BUILD / "functions" / (fn["name"].lower() + ".json")] = dump(
                compile_function(fn, catalog, markup, fixtures)
            )
        index_categories.append({
            "slug": category["slug"],
            "title": category["title"],
            "summary": markup.text(category["summary"]),
            "summary_html": markup.inline(category["summary"]),
            "icon": category.get("icon", ""),
            "href": FN_URL + category["slug"],
            "count": len(entries),
            "functions": entries,
        })

    pages = []
    page_headings: dict[str, list] = {}
    if LANGUAGE.exists():
        for path in sorted(LANGUAGE.glob("*.md")):
            page = compile_page(path, catalog, markup, fixtures)
            outputs[BUILD / "language" / (page["slug"] + ".json")] = dump(page)
            pages.append({key: page[key] for key in ("slug", "title", "summary", "summary_html", "group", "order", "syntax")})
            # A clause (FOR, UNION, INTERSECT…) is set as code; a topic ("Joins") as prose.
            pages[-1]["keyword"] = page["title"] == page["title"].upper()
            page_headings[page["slug"]] = page["headings"]
    pages.sort(key=lambda page: (page["order"], page["title"]))

    home = load_home()
    showcase = None
    if home is not None:
        showcase = {
            "lines": [
                {
                    "code": line["code"],
                    "code_html": anatomy_html(line["code"], line.get("title", "")),
                    "note": markup.text(line["note"]),
                    "title": line.get("title", ""),
                    "href": (markup.resolve(line["page"]) or "") if line.get("page") else "",
                }
                for line in home["lines"]
            ],
            "result": home.get("result", "").strip("\n"),
        }
        for line in home["lines"]:
            if line.get("page") and markup.resolve(line["page"]) is None:
                markup.unresolved.append(line["page"])

    if markup.unresolved:
        missing = "these names are linked but have no page: " + ", ".join(sorted(set(markup.unresolved)))
        if not draft:
            raise Problem(missing + "\n(build --draft writes them as plain code, to preview a page before the others exist)")
        print("draft: " + missing)

    lookup = {answer.lower(): target.lower() for answer, target in sorted(catalog.lookup.items())}
    outputs[BUILD / "index.json"] = dump({
        "functions": len(catalog.functions),
        "names": len(catalog.lookup),
        "categories": index_categories,
        "lookup": lookup,
        "pages": pages,
        "showcase": showcase,
    })
    # What the sidebar needs, apart from the index: it is read on every docs page.
    outputs[BUILD / "nav.json"] = dump({
        "functions": len(catalog.functions),
        "categories": [
            {key: category[key] for key in ("slug", "title", "icon", "count", "href")}
            for category in index_categories if category["count"]
        ],
        "pages": [{key: page[key] for key in ("slug", "title", "group")} for page in pages],
    })
    outputs[BUILD / "redirects.json"] = dump(compile_redirects(catalog, page_headings))
    outputs[SAMPLE_SCRIPT] = sample_script()
    outputs[BUILD / "fixtures.json"] = dump(compile_fixtures(markup))
    # The search palette's index (public/js/docs-search.js): functions and
    # their aliases, language pages, and the sections of language pages.
    outputs[PALETTE] = json.dumps({
        "functions": palette,
        "pages": [[page["title"], page["syntax"], page["summary"], page["group"], PAGE_URL + page["slug"]] for page in pages],
        "sections": [
            [heading["title"], page["title"], PAGE_URL + page["slug"] + "#" + heading["id"]]
            for page in pages for heading in page_headings[page["slug"]] if heading["level"] == 2
        ],
        "keywords": compile_keywords(page_headings),
    }, ensure_ascii=False, separators=(",", ":")) + "\n"

    existing = set()
    for folder in (BUILD, BUILD / "functions", BUILD / "language"):
        if folder.exists():
            existing |= {path for path in folder.glob("*.json")}
    stale = existing - set(outputs)
    changed = [path for path, text in outputs.items() if not path.exists() or path.read_text() != text]
    if draft:
        print("draft: do not commit this build")

    if check:
        for path in sorted(changed):
            print(f"out of date: {path.relative_to(REPO)}")
        for path in sorted(stale):
            print(f"left over:   {path.relative_to(REPO)}")
        if changed or stale:
            print("\nThe compiled reference is not in step with its sources. Run:\n  python3 doc/tools/sdbql_docs.py build")
            return 1
        print(f"compiled reference in step: {len(catalog.functions)} functions, {len(pages)} language pages")
        return 0

    for path, text in outputs.items():
        if path in changed:
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
    for path in stale:
        path.unlink()
    print(f"built {len(catalog.functions)} functions ({len(catalog.lookup)} names), {len(pages)} language pages; "
          f"{len(changed)} files written, {len(stale)} removed")
    return 0


# --------------------------------------------------------------------------
# Inventory
# --------------------------------------------------------------------------

def table_names():
    """The function names the executor's tables list: the routing table of
    builtins/mod.rs, the COLLECT aggregates, the window functions and the
    functions that take a lambda."""
    names: dict[str, str] = {}
    source = (SDBQL_SRC / "executor" / "builtins" / "mod.rs").read_text()
    for match in re.finditer(r"const [A-Z_]+: &\[&str\] = &\[(.*?)\];", source, re.S):
        for name in re.findall(r'"([A-Z][A-Z0-9_]*)"', match.group(1)):
            names.setdefault(name, "function")
    for extra in re.finditer(r'\(&\["([A-Z_]+)"\], Route::', source):
        names.setdefault(extra.group(1), "function")
    for module in ("decimal.rs", "everyday.rs"):
        text = (SDBQL_SRC / "executor" / "builtins" / module).read_text()
        block = re.search(r"pub const NAMES: &\[&str\] = &\[(.*?)\];", text, re.S)
        if block:
            for name in re.findall(r'"([A-Z][A-Z0-9_]*)"', block.group(1)):
                names.setdefault(name, "function")
    aggregation = (SDBQL_SRC / "executor" / "aggregation.rs").read_text()
    resolve = re.search(r"pub\(super\) fn resolve\(.*?\n    \}\n", aggregation, re.S)
    if resolve:
        for name in re.findall(r'"([A-Z][A-Z0-9_]*)"', resolve.group(0)):
            names.setdefault(name, "aggregate")
    window = (SDBQL_SRC / "executor" / "window.rs").read_text()
    for name in ("ROW_NUMBER", "RANK", "DENSE_RANK", "PERCENT_RANK", "CUME_DIST", "NTILE", "LAG", "LEAD",
                 "FIRST_VALUE", "LAST_VALUE", "NTH_VALUE"):
        if f'"{name}"' in window:
            names.setdefault(name, "window")
    expression = (SDBQL_SRC / "executor" / "expression.rs").read_text()
    for group in re.findall(r'matches!\(name, ((?:"[A-Z_]+"(?: \| )?)+)\)', expression):
        for name in re.findall(r'"([A-Z][A-Z0-9_]*)"', group):
            names.setdefault(name, "lambda")
    hof = re.search(r"fn evaluate_hof_with_lambda\(.*?\n    \}\n", expression, re.S)
    if hof:
        for arm in re.findall(r'^            ((?:"[A-Z_]+"(?: \| )?)+) =>', hof.group(0), re.M):
            for name in re.findall(r'"([A-Z][A-Z0-9_]*)"', arm):
                names.setdefault(name, "lambda")
    return names


def source_candidates():
    names = set()
    for path in SDBQL_SRC.rglob("*.rs"):
        names |= set(re.findall(r'"([A-Z][A-Z0-9_]{1,40})"', path.read_text()))
    return names


def inventory(live: bool) -> int:
    catalog = Catalog(strict=False)
    documented = set(catalog.lookup)
    listed = table_names()
    listed = {name: form for name, form in listed.items() if name not in UNCALLABLE}
    missing = sorted(name for name in listed if name not in documented)
    accepted = None
    if live:
        server = Server()
        server.reset()
        accepted = set()
        try:
            for name in sorted(source_candidates() | set(listed)):
                _, error = server.run(f"RETURN {name}()")
                if error is None or not re.search(r"Unknown function|Unexpected token|Expected ", error):
                    accepted.add(name)
        finally:
            server.drop()
        missing = sorted(set(missing) | (accepted - documented))
    for name in missing:
        print(f"no page: {name}  ({listed.get(name, 'function')})")
    if accepted is not None:
        for name in sorted(documented - accepted - set(listed)):
            print(f"documented, but the server does not know it: {name}")
    total = len(set(listed) | (accepted or set()))
    print(f"\n{total - len(missing)} of {total} function names have a page" + ("" if live else " (names of the executor's tables)"))
    return 1 if missing else 0


# --------------------------------------------------------------------------
# Commands
# --------------------------------------------------------------------------

def lint(only) -> int:
    problems = 0
    try:
        categories = load_categories()
        load_fixtures()
    except Problem as err:
        print(err)
        return 1
    functions, pages = split_names(only)
    files = [] if functions == [] else function_files(functions)
    loaded = {}
    for path in files:
        try:
            loaded[path] = load_function(path, categories)
        except Problem as err:
            problems += 1
            print(err)
    try:
        catalog = Catalog(only={Path(o).stem.lower() for o in functions} if functions else None, strict=not only)
    except Problem as err:
        print(err)
        return 1
    markup = Markup(catalog.href, catalog.title)
    fixtures = fixture_names()
    for path, fn in loaded.items():
        try:
            compile_function(fn, catalog, markup, fixtures)
        except Problem as err:
            problems += 1
            print(f"{path.name}: {err}")
        if markup.unresolved:
            print(f"{path.name}: linked but not documented (yet?): " + ", ".join(sorted(set(markup.unresolved))))
            markup.unresolved = []
        for number, example in enumerate(fn["examples"], 1):
            if "result" not in example and "error" not in example:
                print(f"{path.name}: example {number} has no result yet; run `record`")
        lines = path.read_text().split("\n")
        if len(example_spans(lines)) != len(fn["examples"]):
            problems += 1
            print(f"{path.name}: write multi-line values as key = ''' on its own line, closed by ''' alone on a line")
    page_paths = [] if pages == [] else page_files(pages)
    for path in page_paths:
        try:
            compile_page(path, catalog, markup, fixtures)
            _, body = load_page(path)
            for query, kind_, expected, _ in page_examples(body):
                if kind_ in ("result", "volatile") and not expected.strip():
                    print(f"{path.name}: an example has no result yet; run `record`")
                    break
        except Problem as err:
            problems += 1
            print(f"{path.name}: {err}")
        if markup.unresolved:
            print(f"{path.name}: linked but not documented (yet?): " + ", ".join(sorted(set(markup.unresolved))))
            markup.unresolved = []
    if not only:
        try:
            load_home()
        except Problem as err:
            problems += 1
            print(err)
    print(f"{len(files)} function files, {len(page_paths)} language pages, {problems} with problems")
    return 1 if problems else 0


def split_names(only):
    """The names given on the command line, as (functions, pages): a name
    ending in .md is a language page, any other a function. (None, None)
    when no name was given, which means everything."""
    if not only:
        return None, None
    pages = [item for item in only if item.endswith(".md")]
    return [item for item in only if not item.endswith(".md")], pages


def examples(only, record: bool) -> int:
    functions, pages = split_names(only)
    catalog = Catalog(only={Path(o).stem.lower() for o in functions} if functions else None, strict=not only)
    wanted = function_files(functions) if functions else None
    names = [] if functions == [] else [
        fn_name for fn_name, path in sorted(catalog.paths.items()) if wanted is None or path in wanted
    ]
    server = Server()
    version = server.version()
    failures = 0
    ran = 0
    try:
        ran, failures = run_examples(catalog, names, server, record)
        if pages != []:
            page_ran, page_failures = run_pages(server, record, pages)
            ran += page_ran
            failures += page_failures
        if not only:
            ran += 1
            failures += run_home(server, record)
    finally:
        server.drop()
    verb = "recorded" if record else "checked"
    print(f"{verb} {ran} examples of {len(names)} functions"
          + (f" and {len(page_files(pages))} language pages" if pages != [] else "")
          + f" on {server.url}" + (f" (solidb {version})" if version else "") + f": {failures} failed")
    return 1 if failures else 0


# The query the reference's front page reads clause by clause.

def anatomy_html(code: str, keyword: str) -> str:
    """A line of the front page's query, its leading keyword marked."""
    body = code.lstrip(" ")
    indent = code[: len(code) - len(body)]
    if keyword and body.startswith(keyword):
        return indent + '<span class="an-kw">' + html.escape(keyword) + "</span>" + html.escape(body[len(keyword):], quote=False)
    return html.escape(code, quote=False)


def load_home():
    path = DATA / "home.toml"
    if not path.exists():
        return None
    try:
        home = tomllib.loads(path.read_text())
    except tomllib.TOMLDecodeError as err:
        raise Problem(f"home.toml: not valid TOML: {err}")
    lines = home.get("lines")
    if not isinstance(lines, list) or not lines:
        raise Problem("home.toml: [[lines]] is required")
    for line in lines:
        if not isinstance(line.get("code"), str) or not isinstance(line.get("note"), str):
            raise Problem("home.toml: each line has code and note")
    home["query"] = "\n".join(line["code"] for line in lines)
    return home


def run_home(server: Server, record: bool) -> int:
    home = load_home()
    if home is None:
        return 0
    rows, error = server.run(home["query"])
    if error is not None:
        print(f"FAIL home.toml\n     the query failed: {error}")
        return 1
    text = show_result(home["query"], rows)
    if record:
        path = DATA / "home.toml"
        source = re.sub(r"\nresult = \'\'\'\n.*?\n\'\'\'\n", "\n", path.read_text(), flags=re.S).rstrip("\n")
        marker = "\n[[lines]]"
        head, sep, tail = source.partition(marker)
        path.write_text(head.rstrip("\n") + f"\nresult = \'\'\'\n{text}\n\'\'\'\n" + sep + tail + "\n")
        return 0
    if home.get("result", "").strip("\n") != text:
        print("FAIL home.toml\n     the result written is not what the server answers; run `record`")
        return 1
    return 0


def page_files(only=None):
    files = sorted(LANGUAGE.glob("*.md")) if LANGUAGE.exists() else []
    if only is not None:
        wanted = {Path(item).stem for item in only}
        missing = wanted - {f.stem for f in files}
        if missing:
            raise Problem("no such language page: " + ", ".join(sorted(missing)))
        files = [f for f in files if f.stem in wanted]
    return files


def run_pages(server: Server, record: bool, only=None):
    ran = 0
    failures = 0
    for path in page_files(only):
        meta, body = load_page(path)
        keep = meta.get("keep", "") == "true"
        replacements = []
        for query, kind_, expected, bind in page_examples(body):
            ran += 1
            rows, error = server.run(query, json.loads(bind) if bind else None)
            if keep and server.dirty:
                # The page's examples build on each other.
                server.dirty = False
                server.stale = True
            where = f"{path.name}: {query.strip().splitlines()[0][:60]}"
            if kind_ == "error":
                if error is None:
                    failures += 1
                    print(f"FAIL {where}\n     expected an error, the query answered")
                elif record:
                    replacements.append((kind_, expected, error))
                elif expected.strip() not in error:
                    failures += 1
                    print(f"FAIL {where}\n     expected the error: {expected.strip()}\n     got: {error}")
                continue
            if error is not None:
                failures += 1
                print(f"FAIL {where}\n     the query failed: {error}")
                continue
            text = show_result(query, rows)
            if record:
                replacements.append((kind_, expected, text))
                continue
            if not expected.strip():
                failures += 1
                print(f"FAIL {where}\n     no result written; run `record`")
                continue
            try:
                written = parse_json(expected)
            except ValueError:
                failures += 1
                print(f"FAIL {where}\n     the written result is not JSON; run `record`")
                continue
            if kind_ == "volatile":
                # An answer that changes from run to run: only its kind is compared.
                if kind(written) != kind(displayed(query, rows)):
                    failures += 1
                    print(f"FAIL {where}\n     volatile, but the kind changed")
                continue
            if not same(written, displayed(query, rows)):
                failures += 1
                print(f"FAIL {where}\n     written:  {show_flat(written)[:300]}\n     answered: {show_flat(displayed(query, rows))[:300]}")
        if record and replacements:
            rewrite_page(path, replacements)
        if server.dirty or server.stale:
            server.reset()
    return ran, failures


def rewrite_page(path: Path, replacements):
    """Replace, in order, the body of each ```result / ```error block that
    follows a ```sdbql block."""
    lines = path.read_text().split("\n")
    out = []
    i = 0
    pending = list(replacements)
    previous_was_query = False
    while i < len(lines):
        fence = re.match(r"^```([a-z0-9_-]*)\s*$", lines[i])
        if not fence:
            out.append(lines[i])
            if lines[i].strip():
                previous_was_query = False
            i += 1
            continue
        end = i + 1
        while end < len(lines) and not re.match(r"^```\s*$", lines[end]):
            end += 1
        lang = fence.group(1)
        if lang in ("result", "error", "volatile") and previous_was_query and pending:
            _, _, text = pending.pop(0)
            out.append(lines[i])
            out.extend(text.split("\n"))
            out.append("```")
        else:
            out.extend(lines[i:end + 1])
        previous_was_query = lang == "sdbql" or (lang == "bind" and previous_was_query)
        i = end + 1
    path.write_text("\n".join(out))


def run_query(query: str, bind) -> int:
    """One query on a fresh copy of the sample data, answered as a page shows it."""
    server = Server()
    try:
        rows, error = server.run(query, json.loads(bind) if bind else None)
    finally:
        server.drop()
    if error is not None:
        print("error: " + error)
        return 1
    print(show_result(query, rows))
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    commands = parser.add_subparsers(dest="command", required=True)
    for name, text in (
        ("lint", "check the sources' shape, without a server"),
        ("record", "run the examples and write their results into the sources"),
        ("check", "run the examples and compare with the results written"),
    ):
        sub = commands.add_parser(name, help=text)
        sub.add_argument("functions", nargs="*",
                         help="function names (pad_left) and language pages (collect.md); all when omitted")
    sub = commands.add_parser("build", help="compile the sources to what the site renders")
    sub.add_argument("--check", action="store_true", help="write nothing; fail if the compiled files are out of date")
    sub.add_argument("--draft", action="store_true", help="accept links to functions that have no page yet")
    sub = commands.add_parser("inventory", help="function names that have no page")
    sub.add_argument("--live", action="store_true", help="also ask a server which names it accepts")
    sub = commands.add_parser("run", help="run one query on the sample data and print the answer")
    sub.add_argument("query")
    sub.add_argument("bind", nargs="?", help="bind variables, a JSON object")
    args = parser.parse_args()
    try:
        if args.command == "lint":
            return lint(args.functions)
        if args.command in ("record", "check"):
            return examples(args.functions, args.command == "record")
        if args.command == "build":
            return build(args.check, args.draft)
        if args.command == "run":
            return run_query(args.query, args.bind)
        return inventory(args.live)
    except Problem as err:
        print(err, file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
