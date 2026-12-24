# Security Policy

## Supported Versions

Security fixes target the latest minor release line (`3.11.x`). Older versions are not backported.

| Version | Supported |
| --- | --- |
| 3.11.x | Yes |
| < 3.11 | No — upgrade to the latest release |

## Reporting a Vulnerability

Do **not** open a public GitHub issue for security vulnerabilities.

Please report suspected vulnerabilities privately via GitHub Security Advisories on the repository:
`https://github.com/solisoft/solidb/security/advisories/new`

Include:
- The SoliDB version (and build flags/platform).
- A minimal reproduction (query, HTTP request, config, or script).
- The impact and affected subsystem (auth, SDBQL, storage, clustering, Lua, client SDK).

## Automated Security & Supply-Chain Checks

SoliDB runs continuous checks on the repository and dependencies:

- **Dependency policy**: [`deny.toml`](deny.toml) and [`.github/workflows/audit.yml`](.github/workflows/audit.yml) (`cargo-deny` / advisory audits).
- **Client SDK audits**: [`.github/workflows/client-audit.yml`](.github/workflows/client-audit.yml).
- **Fuzzing**: 9 targets under [`fuzz/fuzz_targets/`](fuzz/fuzz_targets/) covering the SDBQL lexer/parser/executor, JSON functions, SQL translation, index codecs, stored bytes, JSONL restore, and driver command decoding.
- **Internal security reviews**: documented under [`docs/internals/security.md`](docs/internals/security.md) and dated audit logs in [`docs/`](docs/).

## Hardening Baseline

Before exposing SoliDB outside localhost:

1. **Set explicit admin credentials** (`SOLIDB_ADMIN_PASSWORD`) rather than relying on the generated `<data-dir>/.admin_password` file (note that on Windows this file inherits default directory ACLs).
2. **Terminate TLS** in front of the HTTP API and WebSocket endpoints (reverse proxy / ingress) and restrict cluster/replication ports to a private network.
3. **Use least-privilege API keys or scoped JWTs** for application clients — avoid running app traffic as `admin`.
4. **Disable Lua scripting** (`--no-lua` / `SOLIDB_NO_LUA=1`) if server-side scripting is not needed.
5. **Restrict `/metrics`** to your monitoring network or authenticated scrape config.

See [`docs/internals/security.md`](docs/internals/security.md) for fail-closed environment variables, resource bounds, and protected collection tiers.
