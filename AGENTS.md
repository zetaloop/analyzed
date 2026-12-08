# analyzed

`analyzed` is a drop-in replacement for rust-analyzer that runs analysis in a shared background daemon. Each connected client runs an upstream rust-analyzer session loop inside the daemon, while sessions with compatible Cargo, build-script, and proc-macro settings share one underlying analysis database.

Each release pins one upstream `ra_ap_*` version and passes the upstream test suites. External editor behavior, configuration, CLI subcommands, and diagnostics match standalone `rust-analyzer`.

## Architecture

`SharedWorld` is the database sharing boundary. It owns one `AnalysisHost`, one `RootDatabase`, and the workspaces loaded under a `SharedAnalyzerWorldKey`.

- Sessions with different toolchains, Cargo configuration, build-script mode, `procMacro.server`, `procMacro.ignored`, or `procMacro.attributes.enable` get separate worlds.
- A session is a view over a `SharedWorld` rather than a separate database. Workspace roots, `linkedProjects`, `detachedFiles`, `files.exclude`, worker thread counts, and client IDE preferences belong to the view.
- Loaded workspaces merge their source roots and crate graphs into the shared database. Each on-disk path maps to one shared base `FileId`; crate targets with distinct compilation inputs (features, `cfg`, environment, `OUT_DIR`, dependencies) remain distinct `Crate` entries, and semantic queries scope visibility through the session's `CrateView`.
- Open files read from the shared base inputs while their text and line endings match disk. Unsaved buffers allocate session-local overlay file IDs and dependent crate targets for that session's view, dropping back to the base inputs once the buffer matches disk again.
- All database writes go through `SharedWorld` so reader cancellation, view generations, disk watcher updates, and overlay rebuilds stay coordinated.
- Proc-macro server pools are shared across the daemon process by server binary, toolchain, and spawn environment, and resize dynamically to the highest `procMacro.processes` count among active sessions using each pool.
- Type interner GC is process-wide and runs only while every world is idle. Never hold a live `Analysis` snapshot while acquiring another world lock or GC permit.

## Patching

`patches/` is the standalone Cargo workspace that generates the 18 `analyzed-ra*` backend crates into `patches/target/out/`. Modules under `patches/src/` apply structural edits to the published `ra_ap_*` sources through `override`, and `patches/analyzed-ra*/` holds additional Rust modules mounted into those packages. The product workspace depends on their registry versions and switches to the local build with `--config patches/local.toml`.

Keep modifications to upstream code minimal and structural:

- Declare edits with `override` symbol and syntax selectors rather than line numbers or textual search.
- Prefer visibility changes, symbol renames, and parameter or field additions over replacing whole items.
- When a function body must change, rename the upstream item to `_original_name` and delegate from a replacement with the original name where practical; add `#[allow(dead_code)]` on `_original_name` only when delegation is not possible. Extract an inner region into a helper method first only when inlined logic cannot be reached directly.
- Keep logic duplicated from upstream below roughly 30% of a function without changing upstream execution order or response timing.
- Follow upstream naming without ownership markers; use a `shared_` prefix only when an added module filename would collide with an upstream file. `patches/src/` is the authoritative list of injection points.

Patches run in declaration order, so an earlier rename changes what later selectors resolve. Edit `patches/src/` or `patches/analyzed-ra*/` and rerun `cargo patches` rather than editing files under `patches/target/out/`.

When bumping the upstream pin, update `patches/Cargo.toml` (including `[package.metadata.upstream]` `release` and `tag`), direct `ra_ap_*` version pins in `crates/`, and `xtask`'s release target table together.

## Platform & IPC

IPC uses `daemn` with the endpoint name `analyzed.<UID>` on Unix and `analyzed.<SID>` on Windows. Accepted connections must belong to the daemon's OS account.

- Linux: abstract Unix stream
- macOS: Unix socket pair exchanged through the Mach bootstrap namespace
- Windows: overlapped named pipe

`daemn` owns transport handles and single-instance startup coordination, creating no socket, lock, or state files on disk.

## Verification

Upstream parity suites run with default parallel execution against shared daemon state:

- The generated workspace runs upstream library tests in `analyzed-ra`, `analyzed-ra-ide`, and `analyzed-ra-ide-db`, plus the `lsp_parity` integration suite. Local `lsp_parity` runs require `RUN_SLOW_TESTS=1` (a 0-second finish means they were skipped) and must complete within 60 seconds.
- Never serialize test threads (`--test-threads=1`) or isolate `SharedWorld` per test or per session to make a suite pass.
- Keep `fmt`, `check`, and `clippy` at zero warnings without lint-suppression comments, and do not add custom unit or regression tests unless asked.

Full local verification flow:

```sh
cargo patches
cargo fmt --all --check
cargo fmt --manifest-path patches/Cargo.toml --check
cargo clippy --manifest-path patches/Cargo.toml --all-targets --locked -- -D warnings
cargo check --config patches/local.toml --workspace --locked
cargo clippy --config patches/local.toml --workspace --all-targets --locked -- -D warnings
cargo test --config patches/local.toml --workspace --locked
(cd patches/target/out && cargo clippy --workspace --all-targets --locked -- -D warnings && RUN_SLOW_TESTS=1 cargo test --workspace --locked)
```

After an upstream bump or release workflow change, also run:

```sh
cargo --config patches/local.toml xtask matrix
actionlint -verbose
```

## Crate Layout

- `crates/analyzed`: CLI binary (`status`, `stop`, `daemon`, stdio-to-daemon LSP proxy, and upstream CLI forwarding).
- `crates/analyzed-daemon`: background listener, client session management, and daemon lifecycle.
- `crates/analyzed-ipc`: wire protocol and status structures.
- `patches`: generator workspace that produces the 18 patched `analyzed-ra*` crates.
- `xtask`: release packaging (`cargo xtask dist`, taking `--training-dir` on PGO targets) and CI job matrix generation (`cargo xtask matrix`).

## Release

Bump the product workspace version and its internal `=x.y.z` dependency pins together, then push the `vX.Y.Z` tag. Generated crates inherit their version from the root `Cargo.toml`. CI runs `cargo patches` once for all targets and creates a draft GitHub release; publishing that draft triggers `publish.yml`, which uploads the generated crates before the product crates via Trusted Publishing. The publish workflow skips crate versions already live on crates.io, so re-running or manually dispatching it with the tag resumes an interrupted publish.

## Workflow

- Ask before pushing, tagging, publishing releases, reverting commits, switching branches, or cleaning untracked files.
- Complete, verify, and commit one coherent change at a time.
- Prefer direct structural fixes over polling, extra caches, or compatibility branches.
