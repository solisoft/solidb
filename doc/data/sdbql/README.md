# The SDBQL reference, as data

Everything under `/docs/sdbql` on the docs site is rendered from this
directory:

| Path | Holds |
|---|---|
| `functions/<name>.toml` | One function: what it takes, what it returns, examples. One file, one page. |
| `language/<slug>.md` | One page of the language reference (`FOR`, `COLLECT`, operators…). |
| `categories.toml` | The function categories, in the order the index lists them. |
| `fixtures.json` | The sample bookshop that examples read. |
| `build/` | What the site reads. Generated, committed. Never edited by hand. |

`doc/tools/sdbql_docs.py` (Python 3.11+, standard library only) checks the
sources, runs their examples against a SoliDB server, writes the answers into
the sources, and compiles `build/`. No result on a page was typed by hand.

```sh
cd doc
export SOLIDB_URL=http://127.0.0.1:6745 SOLIDB_USER=admin SOLIDB_PASS=…   # a throwaway server

python3 tools/sdbql_docs.py run 'RETURN PAD_LEFT("7", 3, "0")'   # try a query on the sample data
python3 tools/sdbql_docs.py lint pad_left                        # shape and links, no server
python3 tools/sdbql_docs.py record pad_left                      # run its examples, write the results in
python3 tools/sdbql_docs.py check                                # every example still answers what is written
python3 tools/sdbql_docs.py build                                # compile build/ and the search index
python3 tools/sdbql_docs.py inventory --live                     # names the server accepts that have no page
```

`record`, `check`, `run` and `inventory --live` work in a database of their
own, loaded from `fixtures.json` and dropped at the end; results show its name
as `bookshop`. Use a throwaway server all the same.

## Documenting a function

Create `functions/<name in lower case>.toml`, run `lint`, then `record`, read
what the server answered, then `build`. `functions/pad_left.toml` and
`functions/date_add.toml` are the models to copy.

```toml
name = "PAD_LEFT"                 # upper case; the file is pad_left.toml
category = "string"               # a slug of categories.toml
signature = "PAD_LEFT(text, length, pad?)"
# or, when the function has several shapes:
# signatures = ["DATE_ADD(date, amount, unit, timezone?)", "DATE_ADD(date, duration, timezone?)"]
summary = "Pads text on the left until it is `length` characters long."
aliases = ["LPAD"]                # other names for the very same function
forms = ["function"]              # any of: function, aggregate, window. Default: ["function"]
since = "3.2.0"                   # only when you know it
see_also = ["PAD_RIGHT", "REPEAT"]

description = '''
What it does, in two or three short paragraphs. Markdown subset, see below.
'''

notes = '''
- What it does with `null`, with the wrong type, with an empty input.
- Limits, costs, surprises.
'''

# Every key above must come BEFORE the first table header below: TOML reads a
# key written after [[examples]] as part of that example.

[[params]]
name = "text"
type = "string"
desc = "The text to pad."

[[params]]
name = "pad"
type = "string"
optional = true
default = '" "'
desc = "What to pad with. More than one character repeats as a pattern."

[returns]
type = "string | null"
desc = "The padded text. `null` when `text` is `null`."

[[examples]]
title = "Zero-pad an invoice number"
text = "Optional sentence before the query."
query = '''
RETURN PAD_LEFT("42", 5, "0")
'''
# `record` writes the answer here:
# result = '''
# "00042"
# '''
```

### Rules the tool enforces

- `summary`: one sentence, one line, ends with a period, under 200 characters.
- Every `[[params]]` name appears in a signature. `?` after a name in the
  signature marks it optional; `…` marks a repeated one.
- A multi-line value is `key = '''` alone on a line, closed by `'''` alone on
  a line. Single-line values use `"…"`, or `'…'` when they hold a `"`.
- A category slug may not be a function's name.
- A name or alias belongs to one page only.

### Examples

An example is a query and what the server answered.

| Key | Meaning |
|---|---|
| `title` | A few words saying what the example shows. Required. |
| `text` | A sentence or two before the query. Optional. |
| `query` | The query. Required. |
| `bind` | Bind variables, a JSON object written as text: `bind = '{"min": 18}'`. |
| `result` | Written by `record`. |
| `error = ""` | The example is expected to fail. `record` writes the server's message; `check` asks that the message still contains it. |
| `volatile = true` | The answer changes from run to run (`NOW()`, `UUID()`, `RAND()`, a `_rev`). `check` compares only its kind. |
| `keep = true` | The next example of the file reads what this one wrote. Without it, the sample data is reloaded after any write. |
| `not_run = "why"` | The docs server cannot run it (it needs an LLM provider, say). Write `result` by hand; the page says so. Last resort. |

How a result is shown: a query that is one `RETURN` with no `FOR` shows its
value; any other query shows the list of its rows.

What makes an example good:

- **It answers a question someone has.** "Zero-pad an invoice number", not
  "Basic usage". The first example is the plain call; the next ones are the
  cases that make people open the page: the optional argument, the edge that
  surprises, the use in a real query.
- **At least one runs on the sample data** when the function works on stored
  values: `FOR c IN customers RETURN …`. A reader can load the same data
  (`/docs/sdbql/sample-data`) and get the same rows.
- **It shows the unhappy path** where there is one: what `null` gives, what a
  wrong type gives, with `error = ""` when the query fails.
- **It returns little.** Project the fields the example is about; never a
  whole document (its `_rev` and timestamps change on every load). Add `SORT`
  wherever the order would otherwise be the storage's, and `LIMIT` past six or
  seven rows.
- Three to five examples for most functions; two for a trivial one (`PI()`).
- Never write a result yourself. Run `record` and read what came back: if it
  surprises you, the surprise belongs in the description or the notes.

### Writing

The reader is a developer in the middle of writing a query.

- Say what the function returns, then what changes that. No "This function
  allows you to".
- Present tense, active voice, short sentences. "Returns", not "will return".
- Name things as the query does: `text`, `length`, the parameter names, in
  backticks.
- State facts you have observed on the server, not what the name suggests.
  Read the function's source in `crates/solidb-sdbql/src/sdbql/executor/`
  and try the edges with `run`.
- `notes` is a list of facts that did not fit the description: `null`
  handling, type errors, limits, cost on large inputs, differences from the
  function of the same name in SQL or AQL. No heading-like bullets, no
  repetition of the description.
- Plain typography: no arrows, no exclamation marks, no "simply", no "just".

### Markdown subset

Used by `summary` (inline only), `description`, `notes`, `desc`, `text` and
by language pages.

| Write | For |
|---|---|
| `` `code` `` | Code, names, values. |
| `**strong**`, `*emphasis*` | Sparingly. |
| `[text](/docs/indexes)`, `[text](https://…)` | A link. |
| `[[DATE_DIFF]]`, `[[DATE_DIFF\|the difference]]` | A link to a function's page, by name or alias. Upper case. |
| `[[collect]]`, `[[collect\|grouping]]` | A link to a language page, by its slug. Lower case: `[[FILTER]]` is the function, `[[filter]]` the clause. |
| `- item`, `1. item` | Lists. |
| `\| a \| b \|` rows under a `\|---\|---\|` line | A table. |
| `> text` | A note set apart. |
| ```` ```sdbql ```` … ```` ``` ```` | A code block. |
| `##`, `###` | Headings. Language pages only. |

## The sample data

`fixtures.json` is a small bookshop: `customers`, `books` (full-text and
vector indexes), `orders`, `stores` (geo index), `follows` (edges between
customers), `footfall` and `events` (time series), `prices` (versioned).
`/docs/sdbql/sample-data` shows every document.

Changing a document changes the recorded result of every example that reads
it: after any edit, run `record` on everything and read the diff. Adding a
collection is safe.

## Language pages

`language/<slug>.md` starts with a header, then Markdown:

````markdown
title: FOR
summary: Iterates over a collection, an array, a range or a subquery.
group: Reading
order: 10
syntax: FOR variable IN source

The body. A query and its recorded answer are two blocks in a row:

```sdbql
FOR c IN customers FILTER c.tier == "gold" SORT c.name RETURN c.name
```

```result
```
````

`record` fills the `result` block. The other blocks that can follow a query:

| Block | Meaning |
|---|---|
| ```` ```result ```` | The answer, written by `record`, compared by `check`. |
| ```` ```error ```` | The query is expected to fail; `record` writes the message. |
| ```` ```volatile ```` | An answer that changes from run to run (a timestamp, a random value): `check` compares only its kind. |
| ```` ```bind ```` | Between the query and its result: the bind variables, a JSON object. |

An `sdbql` block that is followed by none of them is shown, not run: use
that for syntax sketches. On a page, pass its file name to the tool:
`lint filter.md`, `record filter.md`, `check filter.md`.

Header keys: `title`, `summary`, `group` are required. `order` places the
page (pages are listed in `order`; a group appears where its first page
does). `syntax` is the one-line shape shown under the title. `keep: true`
makes the page's examples build on each other: what one writes, the next
reads; without it the sample data is reloaded after every write.

`language/filter.md` is the model to copy.

## Before committing

```sh
python3 tools/sdbql_docs.py lint && python3 tools/sdbql_docs.py check && python3 tools/sdbql_docs.py build
```

`build/` and `public/data/sdbql-index.json` are committed with the sources;
`scripts/check_docs_sync.sh` fails when they are stale, or when a function
the executor lists has no page.
