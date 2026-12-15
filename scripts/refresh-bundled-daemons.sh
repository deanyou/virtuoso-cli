#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
for arch in x86_64 aarch64; do
    target="$arch-unknown-linux-musl"
    rustup target add "$target"
    linker="CARGO_TARGET_${target//-/_}_LINKER"
    env "${linker^^}=rust-lld" cargo build --release --features daemon --bin virtuoso-daemon --target "$target"
done
for arch in x86_64 aarch64; do
    install -m 755 "${CARGO_TARGET_DIR:-target}/$arch-unknown-linux-musl/release/virtuoso-daemon" "resources/daemons/virtuoso-daemon-$arch"
done
