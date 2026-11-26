# analyzed

`analyzed` is a drop-in replacement for rust-analyzer that runs the analysis in a shared daemon. The daemon runs the upstream rust-analyzer main loop for every connected session; sessions with a compatible toolchain and Cargo configuration attach to the same analysis backend, sharing work instead of duplicating it.

Each release pins one upstream version (the `ra_ap_*` crates) and must pass the upstream test suites. To an editor, `analyzed` must behave like a correct `rust-analyzer` instance, with the same configuration, features, and diagnostics. External behavior stays identical to upstream; only the internal sharing differs.

## Architecture

A SharedWorld is the analysis database sharing boundary. It holds one AnalysisHost, one RootDatabase, and the loaded workspaces for that world.

- The registry groups sessions by `SharedAnalyzerWorldKey`. Incompatible toolchains or Cargo/load settings get their own world.
- Proc-macro server pools are process-global; pools are shared only when their process configuration matches, while workspace and view configuration remain world-local.
- Workspace roots, linked projects, excluded paths, and client analysis settings belong to the view. A session is a view over a world, not another database, and may see only part of the merged crate graph.
- When a workspace loads into a world, its source roots and crate graph merge into the shared database. `CrateGraphBuilder::set_in_db` uses `CratesMap` to reuse an existing Salsa `Crate` input for the same `UniqueCrateData` key and updates only the fields that changed.
- SharedWorld is the only path to the database. New write paths must go through its input application code instead of touching the host directly, otherwise other sessions see inconsistent state or miss coordination.
- A thread must not hold a live `Analysis` while acquiring another world or GC permit.
- Open files stay on the shared base while their contents match disk. Unsaved changes use session-local overlay file IDs and overlay crate cones. When the buffer converges back to the on-disk text, the overlay is removed and the session returns to the shared path.

Do not add per-test or per-session world separation. The project only proves its value when real sharing works. Type interner GC is process-global: it runs only when no session in any world is busy.

## Patching

`patches/` is the independent Cargo workspace that generates the `analyzed-ra*` crates. Its `src/` modules apply structural edits to the published upstream sources; `patches/analyzed-ra*/` contains the Rust modules and test helpers added to those packages. `cargo patches` writes the complete crates to `patches/target/out/`. The application depends on their registry versions; `--config patches/local.toml` selects the local build during development.

We keep our modifications to the upstream code minimal. Copying large blocks of upstream logic into our own files is the wrong approach. Instead:

- Patches are declared through `override` selectors and editing methods. Anchor on symbols and structure only: no ordinal positions, no statement text, no textual search.
- Work at the symbol level where possible: adjust visibility, rename a function, add a field or parameter.
- When a function body must change: rename the upstream function to `_original_name`, inject a replacement with the original name that delegates to `_original_name` where possible. When delegation isn't feasible, mark `_original_name` as `#[allow(dead_code)]`.
- For logic that's inlined inside a large function and can't be reached otherwise: extract the relevant region into a method, then follow the same rename-and-replace approach. Do this only when necessary.
- Logic duplicated from upstream (excluding variable renames and type adjustments) should not exceed roughly 30% of the function. A few-line helper is fine. The threshold is about real duplication, not counting lines.
- Don't alter upstream execution flow or response timing to avoid duplication. The external behavior must stay identical to upstream.
- Injected names carry no ownership markers. A replacement keeps the upstream name; a new item takes a name in upstream style, checked for collisions; an owned module whose name clashes with an upstream file takes a `shared_` prefix. The patch declarations in `patches/src/` are the authoritative list of injection points.

Patches apply in order; an earlier rename changes what later anchors resolve. Don't edit generated files. Fix the patch source and regenerate. When bumping the upstream pin, update `patches/Cargo.toml`, including its `[package.metadata.upstream]` release and tag, and the application's direct `ra_ap_*` dependencies together. The generator derives each manifest from its upstream package and verifies the release identity. The release facts (target matrix, runners, build flags, PGO setup, packaging) live in `xtask`'s target table, and the release workflow derives its job matrix from `cargo xtask matrix`. They mirror the upstream release configuration; nothing syncs them to upstream automatically, so reconcile them in the same bump.

## Platform & IPC

Endpoints:

- Linux: `$XDG_RUNTIME_DIR/analyzed/daemon.sock`
- macOS: `$TMPDIR/analyzed/daemon.sock`
- Windows: `\\.\pipe\analyzed.<USERNAME>`, overlapped I/O

The daemon leaves nothing in the user's home directory. On Unix, the runtime directory holds only the socket.

## Verification

Upstream parity tests must pass under default parallel execution with shared state. This is the core guarantee: running under sharing and concurrency must not produce any inconsistencies compared to standalone rust-analyzer.

- The generated workspace runs the upstream library tests in `analyzed-ra`, `analyzed-ra-ide` and `analyzed-ra-ide-db`, and the `lsp_parity` integration suite. Local LSP runs require `RUN_SLOW_TESTS=1`; a 0-second finish means they were skipped. `lsp_parity` must finish within 60 seconds.
- Don't serialize test suites or isolate shared state to make tests pass. If a test only passes with `--test-threads=1`, there's a real sharing bug.
- Static checks (`fmt`, `check`, `clippy`) at zero warnings. No lint bypass comments.
- Don't add new tests for shared behavior unless asked.

The complete local verification flow is:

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

The workspace has several crates under `crates/`. The ones relevant for most changes:

- `analyzed`: CLI binary: `analyzed status`, `stop`, `daemon`, and the stdio-to-daemon bridge.
- `analyzed-daemon`: service: socket/named-pipe listener, session management, backend lifecycle.
- `analyzed-ipc`: protocol types and transport for the daemon <> client channel.

`xtask` at the workspace root is the release tooling: `cargo xtask dist` builds and packages the release artifact for one target, taking `--training-dir` for PGO targets; `cargo xtask matrix` prints the CI job matrix from the same target table.

## Release

Ship a version by bumping the product workspace and its internal `=x.y.z` cross-dependency pins, then pushing the `vX.Y.Z` tag. Generated crates take their version from the product workspace. CI prepares them once for all release targets and creates a draft release. Publishing the draft triggers `publish.yml`, which publishes the generated crates before their consumers through Trusted Publishing. The publish job is idempotent — it skips versions that are already live — so re-running it (or dispatching it with the tag as input) resumes an interrupted upload.

## Workflow

- Don't push, create tags, publish releases, revert, switch branches, or clean the working tree without asking first.
- Finish one coherent change, verify it, commit it. Then start the next. Don't batch unrelated work.
- Prefer minimal fixes. Avoid adding polling, caches, or compatibility branches unless the code proves they're needed.
