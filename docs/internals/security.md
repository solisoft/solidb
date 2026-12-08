# Security Configuration, Resource Bounds & Protected Collections

## Security-relevant configuration

These all fail closed. Each exists because the permissive behaviour was a
finding in the September 2026 audit; flipping one back is an explicit
decision, not a default.

| Variable | Default | Effect when set |
|---|---|---|
| `ADMIN_UI_PASSWORD` | unset | Requires a login on the `admin/` console. Without it (and without the override below) the console refuses to serve. |
| `ADMIN_UI_ALLOW_NO_AUTH` | off | Declares that something in front of `admin/` authenticates requests. The console holds a SoliDB admin credential and acts under it for every visitor, so one of these two must be set. |
| `SOLIDB_ALLOW_GLOBAL_WEBHOOK_SECRET` | off | Lets a job with no `webhook_secret` be signed with `SOLI_WEBHOOK_SECRET`. Off by default because the target URL is tenant-chosen, which makes it a signing oracle for the instance secret. Prefer a per-trigger secret. |
| `SOLIDB_ALLOW_PRIVATE_LLM_URL` | off | Lets a tenant-supplied `OLLAMA_URL` point at a loopback, link-local or RFC1918 address. Off by default: the URL lives in the database's own `_env`, so any principal with Write on that database chooses where the server dials — that is read-SSRF from the server's network position. Turn it on only when the instance is genuinely meant to reach a private LLM endpoint. |
| `SOLIDB_MAX_INTERMEDIATE_ROWS` | 5,000,000 | Ceiling on rows a single query may materialise, checked cooperatively inside the executor. Bounds nested-`FOR` cartesian products, which no `LIMIT` applies to. The rows all subqueries of a query return, summed (`hold_subquery_rows`), are bounded at `SUBQUERY_ROWS_FACTOR` (10) times it, and each subquery run checks the deadline (card #1198). |

Two existing switches worth knowing in the same breath: `SOLIDB_ALLOW_WEBHOOK_LOOPBACK`
and `SOLIDB_ALLOW_INSECURE_WEBHOOK_TLS` are dev-only escape hatches on the
webhook path, and `SOLIDB_DB_AUTHZ_MODE=warn` (plus `SOLIDB_DB_AUTHZ_ALLOW_WARN=1`)
turns per-database authorization into a dry run.

## Resource bounds added by the September 2026 audit fixes

Each bounds something a single client could grow without limit. Invalid or `0`
falls back to the default.

| Variable | Default | Bounds |
|---|---|---|
| `SOLIDB_QUEUE_MAX_CONCURRENCY` | 4 × cores | Jobs executing at once |
| `SOLIDB_JOBS_RETENTION_SECS` | 604800 | Age at which `completed`/`failed` `_jobs` rows are deleted (Soli rows, which use `state`, are never touched) |
| `SOLIDB_JOBS_LEASE_SECS` | max(600, 2 × Lua timeout) | How long a `running` job may go unfinished before it is requeued |
| `SOLIDB_STREAM_MAX_BUFFER_EVENTS` / `_BYTES` | 100000 / 64 MiB | Per-stream window buffer |
| `SOLIDB_LUA_FETCH_MAX_BYTES` | 10 MB | Lua `fetch` response body |
| `SOLIDB_LUA_RATE_LIMIT_MAX_KEYS` | 100000 | Keys held by `solidb.rate_limit` |
| `SOLIDB_REPL_MAX_SESSIONS_PER_USER` / `SOLIDB_REPL_MAX_SESSIONS` | 8 / 1000 | REPL sessions |
| `SOLIDB_CLUSTER_HTTP_TIMEOUT_SECS` / `_READ_TIMEOUT_SECS` | 60 / 60 | Inter-node HTTP requests |
| `SOLIDB_CLUSTER_STREAM_TIMEOUT_SECS` | 21600 | Shard copy / export streams |

## Three tiers of protected collections

`src/storage/protected.rs` holds the lists, and the boundary is *a
caller-supplied collection name* — server-side code uses
`Database::system_collection` and is unaffected.

- **Not readable or writable by name**: `_env`, `_admins`, `_api_keys`,
  `_roles`, `_user_roles`. Credentials, plus the authorization state the
  server reads back to decide permissions.
- **Readable, never written by name**: `_scripts`, `_services`, `_triggers`,
  `_views`, `_graphs`, `_config`, `_rag_pipelines`. Everything the server
  later executes or schedules. Writes go through the dedicated Admin-gated
  endpoints, which validate their input.
- **Readable, written by name with Admin only**: `_jobs`. The trigger
  dispatcher executes its `pending` rows as `_system`, so plain Write must
  not reach it — but it is also the Soli framework's job store, written by
  name from `perform_later` and the worker with an admin credential.

Every by-name write goes through `check_write_access(name, WriteActor)`; the
storage getters `get_collection_for_write` take the actor so a handler cannot
forget to say who is writing. `WriteActor::Server` is for the server's own
work, never for a name that came in over the wire. The check covers the
document API, SDBQL, the driver, import, truncate, blob uploads, and the Lua
bindings: a script writes as its **caller** (`ScriptContext::write_actor`,
kept in mlua app data as `LuaCaller`; whoever builds the `ScriptUser` says
whether the caller is the admin of the script's database,
`script_handlers::script_user`), never as the server, so a public
"insert into `request.body.collection`" script cannot be steered at
`_scripts`. The queue worker runs job and trigger scripts as `_system` with
the admin role, which is what lets them write `_jobs`. Since the script of a
trigger runs as admin, whoever picks it holds that role for the run: creating,
changing, deleting and toggling a trigger is Admin on the database, over HTTP
(`authz_middleware::is_script_or_service_mutation`) and over the driver
(`Command::required_action`). At Write, an editor could point a trigger at an
installed script and have it run as admin on a document of their choosing
(card #1286).

Adding a collection that the server interprets after storing it means adding
it to one of these lists.
