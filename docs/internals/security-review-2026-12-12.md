# SoliDB security controls review, 2026-12-12

Reviewed commit `fe3925c8`. Priorities below describe work on controls and
release assurance. They do not rate exploitability. The review covers tracked
CI policy, the local Rust dependency snapshot and selected existing test suites.
It excludes live deployments, external branch rules, hosted dependency alerts,
manual penetration testing and a line-by-line code review.

## Follow-up

The changes after this snapshot are described in the [release checks](../../doc/app/views/docs/security.html.slv).
The CI workflow now restricts write grants and pins actions. Release creation
requires both the workspace policy and the two binary dependency reports.
The [exception register](../../.cargo/advisory-review.toml) assigns scope and a
review deadline. The [client audit](../../.github/workflows/client-audit.yml)
reports separately on ten inventories. A local scan after dependency updates
covered eight inventories. The two Composer resolutions and hosted workflow
execution still require CI. The original findings below describe the snapshot.

## Decisions for maintainers

1. **High priority — isolate publishing permissions.** The top-level
   [CI permissions](../../.github/workflows/ci.yml#L25) request repository
   contents write access by default, including for verification jobs that
   inherit the setting. Effective grants also depend on GitHub event and
   repository policy. Default to read access and scope write access to jobs
   that create or update releases. Several actions use version tags, including
   the [container publication steps](../../.github/workflows/ci.yml#L595).
   Pin reviewed revisions and automate updates. Verify both a read-only
   pull request run and a draft release in a test repository.
   See [GitHub's guidance on secure use](https://docs.github.com/en/actions/reference/security/secure-use).

2. **High priority — distinguish release blockers from accepted warnings.**
   [Release prerequisites](../../.github/workflows/ci.yml#L397) deliberately
   omit the audit job. The separate [daily audit](../../.github/workflows/audit.yml#L20)
   runs on a schedule, manually and for selected changes on main. These
   workflows provide no required successful dependency check for the tagged
   revision. Require an audit of the actual release lockfile before publishing.
   Keep explicitly reviewed exceptions separate from new findings and failures
   to load the advisory database. Test the decision with synthetic pass,
   failure and unavailable-report results.

3. **Medium priority — extend dependency reporting.** The tracked audit
   workflow enumerates Cargo lockfiles. The nightly client job tests behavior.
   No equivalent advisory check was found in the tracked workflows for the
   Node applications, VS Code extension or non-Rust SDKs. Check organization
   settings for existing coverage. Record a report for each ecosystem and
   identify the owner of every exception, starting with shipped artifacts.

4. **Medium priority — review exceptions together.** The
   [cargo-audit policy](../../.cargo/audit.toml) has 23 IDs and
   [cargo-deny](../../deny.toml) has eight, with six shared. They run with
   different scopes. Document the reason for each difference, an owner and
   a review date. Retain the existing removal conditions. Review the
   soundness warnings first for the server build and its enabled features.
   A lockfile alone cannot establish that a dependency executes in production.

## Verification

The local RustSec snapshot at `9af89d8dc` dated 2026-12-11 contained 1,641
advisories. All five tracked Rust lockfiles passed cargo-audit 0.23.0 with
the repository policy and warnings denied. Repeating from a clean directory
without the 23 exceptions produced the following counts. Warnings can recur
across versions and lockfiles. There were 23 distinct advisory IDs.

| Lockfile | Vulnerability entries | Unsound | Unmaintained |
| --- | ---: | ---: | ---: |
| Cargo.lock | 0 | 12 | 6 |
| benchmarks/compare/Cargo.lock | 0 | 27 | 10 |
| faults/Cargo.lock | 0 | 0 | 2 |
| fuzz/Cargo.lock | 0 | 12 | 5 |
| tray/Cargo.lock | 0 | 0 | 0 |

The filtered regression run passed 103 tests across HTTP (80), cluster (16),
Lua (5), metrics (1) and storage (1). Four child-process cases are marked
ignored by the harness. Their parent tests passed. The selection includes
route access rules, database roles, protected collections, synchronization,
WebSocket rights, CORS, rate limits and metrics. Counts include supporting
tests selected by name. No production service was contacted.

```sh
cargo test --locked --offline --profile ci --features lua -j4 \
  --test http_api --test cluster --test metrics_auth_tests --test lua --test storage \
  -- auth protected_collections rbac websocket_rights security sandbox rate_limit metrics cors
```
