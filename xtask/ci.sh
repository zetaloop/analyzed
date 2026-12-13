#!/bin/sh
set -eu

target=$1
training_dir=${2:-}
case "$target" in
    *-linux-musl)
        apk add --no-cache build-base clang git lld
        ;;
    *-linux-gnu*)
        if [ "$target" = arm-unknown-linux-gnueabihf ]; then
            sed -i -e 's/deb.debian.org/archive.debian.org/g' -e 's/security.debian.org/archive.debian.org/g' -e '/buster-updates/d' /etc/apt/sources.list
            apt-get update
            apt-get install -y curl gcc gcc-8-arm-linux-gnueabihf make
            export CC=arm-linux-gnueabihf-gcc-8
        fi
        CARGO_HOME=$(mktemp -d)
        export CARGO_HOME
        curl -fsSL https://sh.rustup.rs -o "$CARGO_HOME/rustup-init.sh"
        sh "$CARGO_HOME/rustup-init.sh" -y --profile minimal --no-modify-path
        export PATH="$CARGO_HOME/bin:$PATH"
        ;;
    *)
        rustup update --no-self-update stable
        ;;
esac

rustup target add "$target"
set -- --target "$target"
if [ -n "$training_dir" ]; then
    rustup component add rust-src llvm-tools
    cargo install --locked cargo-pgo@0.3.0
    set -- "$@" --training-dir "$training_dir"
fi
cargo --config patches/local.toml xtask dist "$@"

if [ "$target" = x86_64-unknown-linux-gnu ]; then
    exe="target/$target/release/analyzed"
    printf 'include = ["%s/patches/local.toml"]\n' "$PWD" > "$CARGO_HOME/config.toml"
    "$exe" analysis-stats . -q
    RUSTC_BOOTSTRAP=1 "$exe" analysis-stats --with-deps --no-sysroot --no-test "$(rustc --print sysroot)/lib/rustlib/src/rust/library/std" -q
fi
