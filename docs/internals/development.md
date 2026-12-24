# Development, Building, Testing & Packaging

Detailed workflow notes split from the root `CLAUDE.md`.

## Remote Compilation (`rbuild`)

If `rbuild` is on `PATH`, prefer it for anything that compiles. It rsyncs the
working tree — uncommitted changes included — to the dedicated build server,
runs cargo there on twelve cores, and pulls only the executables back.
Everywhere else (CI runners, a fresh clone, another machine) `rbuild` is absent
and the plain cargo commands are the right ones.

```bash
rbuild db                                   # replaces cargo build --release
rbuild db --features fuse                   # solidb-fuse; fuse3-devel is installed there
rbuild check db                             # replaces the fmt + clippy gate
rbuild test db --profile ci --test <name>   # replaces cargo test
```

This is the direct answer to the two disk problems described below. The ~96 test
binaries and the second `target/ci/` tree are built on a machine with 486 GB
free rather than on the box that is also running the server and a fleet of app
dev servers — so the swap death spiral stops being a reason not to run tests.
The local `target/` was deleted when compilation moved off this machine; only
`target/remote/` survives, so a local `cargo build` now starts from nothing,
RocksDB's vendored C++ included.

Binaries land in `target/remote/release/` (`solidb`, `solidb-dump`,
`solidb-restore`, `solidb-repl`) and are linked into `Work/soli/bin/`, first on
`PATH`. Two caveats:

- **The remote release binary is not the manifest's.** The server overrides
  `lto` to `thin` and `codegen-units` to 16, and a `[profile.*]` table in a
  cargo config outranks `Cargo.toml` key by key. Benchmark with
  `rbuild --faithful db`.
- **`cargo clean` here also deletes `target/remote/`.** Prefer
  `rbuild clean db -p solidb`, which is package-scoped and so spares the
  vendored C/C++ in `target/release/build/` — measured after a run:
  `tikv-jemalloc-sys` 286 MB, `rust-librocksdb-sys` 95 MB across two units,
  plus `aws-lc-sys` and `zstd-sys`. A bare `cargo clean` throws all of that
  away and the next build pays for it in g++. `rbuild pull db` re-fetches the
  binaries without recompiling.

## Testing Strategy

### Test with `--profile ci`, not `--release`

`[profile.ci]` (in `Cargo.toml`) is what CI runs and what you should run. It
inherits `release`, so dependencies — RocksDB above all — stay at `opt-level 3`
and the suite still executes in seconds. What it drops is thin-LTO and
release-level codegen for the workspace crates, which is what the ~96 separate
test binaries were each paying for.

That mattered more than it sounds: CI measured **95m 07s of compilation against
18.4s of test execution**. Do not "fix" this by relaxing `[profile.release]` —
the `build-binaries` and `docker` jobs ship what it produces.

Consequence to know about: `--profile ci` writes to `target/ci/`, *alongside*
`target/release/`. Building both doubles that part of your disk.

### Do not run the full suite locally

`cargo test --profile ci` with no filter builds and runs ~96 test binaries.
Compiling them takes tens of minutes even on a warm cache, and each integration
test opens its own RocksDB instance, so a dev box that is also running the
server and a fleet of app dev servers goes to swap. Runs get killed part-way and
tell you nothing.

Run the targeted forms — the specific `--test <name>`, or a pattern — and
let the `test` job in CI run the whole thing. The other CI jobs (`fmt`,
`clippy`, `docs-sync`, `audit`, `msrv`, `windows-check`) are all cheap enough to
reproduce locally and are the ones worth checking before a push.

The `faults` job runs the short pass of the fault harness
(`faults/ci.sh <solidb binary>`: kill -9 cycles on each engine and
durability mode, then the isolation workload on each path, 45 seconds once
built). It does not gate a release. Run it by hand after a change to the
commit path, the WAL, locks or transaction isolation: it needs the harness
(`cargo build --release --manifest-path faults/Cargo.toml`, a workspace of
its own, small enough to build locally) and a server binary.

### Known local-only failures

There are none right now.

- **`queue::jobs::tests::validate_target_accepts_webhook_only`** used to fail on
  any machine whose resolver wildcards `.test` to `127.0.0.1` (a common local
  dev setup): the SSRF guard resolved `example.test`, saw loopback, and
  rejected it. **Fixed** — the fixture is a literal public IP, so the test does
  no DNS at all. This became load-bearing when the guard stopped treating an
  unresolvable host as allowed: `example.test` would now fail in CI too, where
  the name does not resolve.

The entry that used to live here — **`rbac_admin_endpoints_tests`
aborting at process *exit*** with `SIGSEGV` or `std::bad_alloc`/`SIGABRT` after
all its tests reported ok — is **fixed**. `PendingCfDrops::spawn_dropper`
(`src/storage/pending_drops.rs`) detached its thread and nothing joined it, so a
column-family drop could still be inside RocksDB's `PersistRocksDBOptions` while
the main thread's static destructors freed the global option-type registry. The
handles are now kept and joined from `StorageEngine`'s `Drop`, by whichever
clone is the last one alive. Measured before and after on the same binaries,
60 runs each: `db_authorization_tests` 5/60 → 0/60, `rbac_admin_endpoints_tests`
→ 0/60. The server's shutdown path went through the same `Drop`, so it is fixed
there too.

## Releasing

When bumping the version, update all three of these in the same commit:

1. `version` in `Cargo.toml` (and `Cargo.lock` — `cargo update -p solidb --offline`).
2. The version pill, written once in
   `doc/app/views/shared/_version_pill.html.slv` (`<span class="ver-pill">vX.Y.Z</span>`);
   the landing page and the docs layout render it. `check_docs_sync.sh` fails if it
   is stale or if a literal pill is added to another view.
3. **A section for the new version in `doc/app/views/docs/changelog.html.slv`**,
   and move anything under *Unreleased* into it.

Steps 2 and 3 are enforced by `scripts/check_docs_sync.sh`, which fails when
the docs site does not describe the version in `Cargo.toml`. It runs as the
`docs-sync` CI job (which gates `release`) and at the top of
`scripts/release.sh`, so a stale docs site stops the release before a tag
exists.

Step 3 is the one that used to get forgotten: the docs changelog is
hand-written and duplicates `CHANGELOG.md` (which release-please generates from
conventional commits). Between v0.31.0 and v0.32.2 the page was never touched,
so the docs site advertised a release three versions behind the shipped binary.
Copy the `CHANGELOG.md` entry across, or write the section directly if the
release was tagged by hand.

Nothing is published to crates.io since 3.2.0 (every crate is `publish =
false`): a release ships the GitHub release, the binaries and the Docker
image. Bump the version of the root crate, of the seven `crates/*` and of
the root's path dependencies on them together.

A release also needs the latest full nightly on `main` to be green:
`.github/scripts/check_nightly.py` runs as the `nightly-green` CI job (which gates
`release`) and in `scripts/release.sh`. After fixing a red one, run
`gh workflow run nightly.yml --ref main`, and tag once it has passed; if the
tag is already pushed, re-run the failed job of its CI run. The Saturday
mutation pass and runs of a single job do not count, and neither does a run
more than seven days old.

Tag releases as annotated tags on the release commit (`git tag -a vX.Y.Z`),
matching the existing `v0.32.1` style — CI's `release` job triggers on
`refs/tags/v*`.

## WebAssembly Playground (`crates/solidb-wasm/`)

A workspace of its own, so the root `cargo` commands never compile it.
`scripts/build_wasm.sh` builds it into `doc/public/wasm` and runs a smoke test
under Node; run it once to use `/playground` locally. The bundle is gitignored:
the `wasm` job of `ci.yml` checks that it builds, and `deploy-www.yml` builds
the one the live site serves, so the playground gets engine changes at the next
push that touches `doc/`.

## System Dependencies

Ubuntu/Debian:
```bash
apt-get install build-essential clang libclang-dev pkg-config libssl-dev libzstd-dev
```

macOS: Xcode Command Line Tools (macFUSE for FUSE support)

## Windows Tray, Service & Installer (`tray/`)

`tray/` contains `solidb-tray.exe` (the Windows notification-area icon) and
`solidb-service.exe` (the Windows service): a crate of its own, outside
the workspace, that depends on `windows-sys` alone and never links the
server. Both start `solidb.exe` without a window (`server::spawn`) and
stop it by sending Ctrl-C to its console (`server::ask_to_stop`), which
is what `shutdown_signal` in `main.rs` waits for on Windows: a change to
how the server takes a shutdown has to keep that. The icon drives the
service when one is installed (`scm.rs`), else a server of its own.

"Open admin console" runs `admin/` (shipped beside the executables by
the installer and the zip: `app`, `config`, `public`, `soli.toml`, the
list is `PARTS` in `console.rs`) on a `soli.exe` the icon downloads at
the first use: one Soli release, named in `console.rs` with the SHA-256
of its archive, to move when the admin needs a newer Soli. The console
is started with no `SOLIDB_USERNAME` (the browser signs in on
`/connection`) and `SOLI_HOST=127.0.0.1`; handing it a credential, or
another bind address, would open the database to whoever reaches the
port. Its environment is built apart (`console::environment`), never
set on the icon's own: `SOLIDB_HOST` means the bind host to
`solidb.exe`.

`config.rs`, `console.rs`, `state.rs` and `probe.rs` are tested on any system
(`cargo test --manifest-path tray/Cargo.toml`); the rest is only
compiled for Windows (`--target x86_64-pc-windows-gnu` from Linux, with
mingw-w64). `tray/installer/solidb.iss` is the Inno Setup script of the
Windows installer, built by the release job: it finds the icon by its
window class (`SoliDBTrayWindow`) and drives the service through
`solidb-service`, so a rename of either has to be made there too, and
its `AppId` must never change.

## Client SDKs

`clients/` holds ten libraries and four example applications; the count of
"8 SDKs" that used to sit here counted `js-client` twice (as "NodeJS" and as
"JavaScript") and missed two.

- **Libraries**: `rust-client`, `go-client`, `PYTHON-client`, `js-client`
  (Node and browser both), `PHP-client`, `Ruby-client`, `elixir_client`,
  `solidb-laravel-eloquent`, `mobile-sdk`, `iyi-client`.
- **`iyi-client`** is only a pointer: the driver for [iyi](https://iyi.dev)
  is its own repository, `github.com/solisoft/solidb_iyi` (a clone sits in
  `Work/soli/solidb_iyi`), because `iyi get` wants `iyi.mod` at a
  repository's root and its tags as versions. Written in iyi alone, with
  its own MessagePack codec. `./run_tests.sh <solidb>` there starts a
  throwaway server and runs `iyi test`; a driver protocol change that the
  other clients follow has to be made there too, and released as a tag.
- **Example apps, not SDKs**: `android-example`, `ios-example`,
  `flutter-example`, `react-native-example`. The docs site has a page for each,
  so they are shipped surfaces even though nothing depends on them.

Benchmark all clients: `./bench_all.sh`

`clients/Ruby-client/.bundle/config` sets `BUNDLE_PATH: vendor/bundle`, so
`bundle install` writes into the working tree. That directory is ignored — do
not commit it.

## Web Applications

Two **Soli** framework apps live alongside the database engine, each with its own `CLAUDE.md`:

- **`admin/`** — the database management / admin UI: browse collections and documents, run SDBQL, manage indexes, cluster, users, and more. Soli app with `.sl` controllers and `.html.slv` views.
- **`doc/`** — the SoliDB documentation website and landing page. Also a Soli app.

```bash
cd admin        # or cd doc

soli serve . --dev     # dev server, hot reload
soli test              # run specs
soli lint              # static analysis
```

See `admin/CLAUDE.md` and `doc/CLAUDE.md` for the Soli language and framework conventions.

> The former LuaOnBeans `www/` app (old dashboard + docs website) has been removed; `admin/` and `doc/` supersede it.
