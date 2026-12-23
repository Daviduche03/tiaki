#!/usr/bin/env bash
# Verify a signed Tiaki OS or rescue image using tiaki-init's pure-Rust Ed25519 verifier.
set -euo pipefail

if [[ $# -lt 2 ]]; then
    echo "Usage: $0 <image-dir> <public.pub>" >&2
    exit 1
fi

IMAGE_DIR="$1"
PUB_KEY="$2"
REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"

if [[ -x "$REPO_ROOT/target/release/tiaki-init" ]]; then
    BIN="$REPO_ROOT/target/release/tiaki-init"
elif [[ -x "$REPO_ROOT/target/debug/tiaki-init" ]]; then
    BIN="$REPO_ROOT/target/debug/tiaki-init"
else
    cargo build --manifest-path "$REPO_ROOT/Cargo.toml" -p agentic-core-init --bin tiaki-init
    BIN="$REPO_ROOT/target/debug/tiaki-init"
fi

"$BIN" --verify "$IMAGE_DIR" --key "$PUB_KEY"
