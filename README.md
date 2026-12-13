# <img height="80" alt="analyzed logo" src="https://raw.githubusercontent.com/zetaloop/analyzed/HEAD/analyzed.svg" />

`analyzed` is a drop-in replacement for [rust-analyzer](https://github.com/rust-lang/rust-analyzer) that runs analysis through a shared daemon.

Standalone rust-analyzer loads the standard library, dependency crates, and inferred types separately for every editor window. `analyzed` keeps that state in one background daemon so compatible sessions reuse the same loaded crates and analysis database.

## Installation

```sh
cargo binstall analyzed
```

> We plan to add official packages for [scoop](https://github.com/ScoopInstaller/Scoop/wiki/Criteria-for-including-apps-in-the-main-bucket), [homebrew](https://docs.brew.sh/Acceptable-Formulae), and [nixpkgs](https://github.com/NixOS/nixpkgs/blob/master/pkgs/README.md).

To build from a local checkout:

```sh
cargo patches
cargo install --path crates/analyzed --config patches/local.toml --locked
```

Each release pins a single rust-analyzer release; `cargo patches` generates the patched backend crates used by a local build.

## Usage

Point your editor's rust-analyzer binary setting at `analyzed`. The first session starts the daemon in the background automatically.

When loading a workspace, checking code, or running tests, `analyzed` checks `CARGO` first, then searches `PATH` and finally `$CARGO_HOME/bin`. It applies `cargo.extraEnv` before lookup. `check.extraEnv` applies only to checks.

The daemon stays running after editors close, and new sessions attach to an existing daemon if one is already listening. Run `analyzed stop` before upgrading `analyzed` so the running daemon exits and the next session launches the new binary.

```sh
analyzed status              # print daemon and session state as JSON
analyzed stop                # stop the background daemon
analyzed daemon --foreground # run the daemon in the current terminal
```

Upstream rust-analyzer options and subcommands (such as `--log-file`, `--print-config-schema`, `diagnostics`, `analysis-stats`, `scip`, `lsif`, `ssr`, and `prime-caches`) are forwarded to the bundled CLI.

The daemon listens on an OS-managed per-user endpoint (`analyzed.<UID>` on Unix, `analyzed.<SID>` on Windows, reported by `analyzed status`) and creates no socket, lock, or state files on disk.

## Sharing

Sessions share an analysis database when their toolchain, Cargo configuration, build-script mode, and proc-macro settings match:

- **Shared within one database**: different workspace roots, nested crates, `linkedProjects`, `detachedFiles`, `files.exclude`, `procMacro.processes`, thread counts, and editor display or diagnostic settings.
- **Isolated into separate databases**: a different toolchain or sysroot, `--target`, Cargo feature set, `.cargo/config.toml` (`cargo.configPath`), `cargo.extraEnv` or `cargo.extraArgs`, build-script configuration, `procMacro.server`, `procMacro.ignored`, or `procMacro.attributes.enable`.

Run `analyzed status` to inspect active databases, loaded workspaces, and attached client counts.

## License

MIT OR Apache-2.0, same as rust-analyzer.
