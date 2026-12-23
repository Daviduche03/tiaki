#!/usr/bin/env bash
# Stage, verify, and apply a Tiaki OS generation update (A/B + optional real kexec).
set -euo pipefail

if [[ $# -lt 1 ]]; then
    echo "Usage: $0 <image-dir> [--home <tiaki-home>] [--key <public.pub>] [--label <text>] [--kexec] [--fail]" >&2
    exit 1
fi

IMAGE_DIR="$1"
shift

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
TIAKI_HOME="${TIAKI_HOME:-/var/lib/tiaki}"
PUB_KEY=""
LABEL="update"
EXTRA_FLAGS=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        --home) TIAKI_HOME="$2"; shift 2 ;;
        --key) PUB_KEY="$2"; shift 2 ;;
        --label) LABEL="$2"; shift 2 ;;
        --kexec) EXTRA_FLAGS+=("--kexec"); shift ;;
        --fail) EXTRA_FLAGS+=("--fail"); shift ;;
        *) echo "Unknown flag: $1" >&2; exit 1 ;;
    esac
done

# Preflight disk space check (require at least 64 MiB free in TIAKI_HOME parent).
mkdir -p "$TIAKI_HOME"
AVAIL_KB=$(df -Pk "$TIAKI_HOME" | awk 'NR==2 { print $4 }')
if [[ "$AVAIL_KB" -lt 65536 ]]; then
    echo "Insufficient free disk space in $TIAKI_HOME (${AVAIL_KB} KiB available, need 65536 KiB)" >&2
    exit 1
fi

AGENTD="${AGENTD_BIN:-$REPO_ROOT/target/release/agentd}"
if [[ ! -x "$AGENTD" ]]; then
    AGENTD="$REPO_ROOT/target/debug/agentd"
fi
if [[ ! -x "$AGENTD" ]]; then
    cargo build --manifest-path "$REPO_ROOT/Cargo.toml" -p agentd
    AGENTD="$REPO_ROOT/target/debug/agentd"
fi

if [[ -n "$PUB_KEY" ]]; then
    TIAKI_HOME="$TIAKI_HOME" "$AGENTD" --principal system generation verify "$IMAGE_DIR" --key "$PUB_KEY"
    EXTRA_FLAGS+=("--key" "$PUB_KEY")
fi

TIAKI_HOME="$TIAKI_HOME" "$AGENTD" --principal system generation update "$IMAGE_DIR" --label "$LABEL" "${EXTRA_FLAGS[@]}"
