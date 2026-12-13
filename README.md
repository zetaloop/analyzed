# <img height="80" alt="analyzed logo" src="https://raw.githubusercontent.com/zetaloop/analyzed/HEAD/analyzed.svg" />

`analyzed` is a drop-in replacement for [rust-analyzer](https://github.com/rust-lang/rust-analyzer) that runs analysis through a shared daemon.

Standalone rust-analyzer loads the standard library and dependencies separately for each editor window. `analyzed` shares a single analysis database across windows, even when projects use different toolchains, targets, or Cargo features.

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

Each editor session starts its tools with the environment it inherited from the editor. For workspace loading, checks, and tests, `analyzed` applies `cargo.extraEnv`, then looks for Cargo in `CARGO`, `PATH`, and `$CARGO_HOME/bin`, in that order. `check.extraEnv` applies only to checks.

The daemon stays running after editors close, and new sessions attach to an existing daemon if one is already listening. Run `analyzed stop` before upgrading `analyzed` so the running daemon exits and the next session launches the new binary.

```sh
analyzed status              # print daemon and session state as JSON
analyzed stop                # stop the background daemon
analyzed daemon --foreground # run the daemon in the current terminal
```

Upstream rust-analyzer options and subcommands (such as `--log-file`, `--print-config-schema`, `diagnostics`, `analysis-stats`, `scip`, `lsif`, `ssr`, and `prime-caches`) are forwarded to the bundled CLI.

The daemon listens on an OS-managed per-user endpoint (`analyzed.<UID>` on Unix, `analyzed.<SID>` on Windows, reported by `analyzed status`) and creates no socket, lock, or state files on disk.

## Sharing

You can open the same project with different features in two windows. Each window sees its own configuration, and dependencies with identical inputs share analysis. A different build environment can cause Cargo to run again.

If two configurations overwrite each other's generated source files, give them separate build directories. For example, set `cargo.targetDir` per window when Cargo uses its default build directory layout.

## License

MIT OR Apache-2.0, same as rust-analyzer.
