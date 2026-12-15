#!/usr/bin/env bash
# Builds against a glibc 2.34 sysroot (the RHEL 9 baseline): a newer build
# host's glibc produces binaries that refuse to start on RHEL 9.
set -euo pipefail
cd "$(dirname "$0")/.."

RUNTIME="${RELEASE_BUILD_RUNTIME:-docker}"
IMAGE="${RELEASE_BUILD_IMAGE:-rockylinux:9}"
OUT_DIR="$(realpath -m "${1:-dist}")"

mkdir -p "$OUT_DIR"

"$RUNTIME" run --rm --security-opt label=disable \
  -v "$PWD:/src:ro" \
  -v "$OUT_DIR:/out" \
  "$IMAGE" \
  bash -euo pipefail -c '
    mkdir -p /work
    tar -C /src --exclude=./target --exclude=./.git -cf - . | tar -C /work -xf -
    dnf install -y gcc gcc-c++ cmake make pkgconf-pkg-config
    curl --proto "=https" --tlsv1.2 -sSf https://sh.rustup.rs -o /tmp/rustup.sh
    sh /tmp/rustup.sh -y --default-toolchain none
    export PATH="$HOME/.cargo/bin:$PATH"
    export CARGO_TARGET_DIR=/tmp/target
    cd /work
    cargo build --release --features native-ssh --bin vcli --bin vtui
    cp /tmp/target/release/vcli /tmp/target/release/vtui /out/
  '

for name in vcli vtui; do
  test -x "$OUT_DIR/$name"
done
