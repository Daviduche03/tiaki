#!/usr/bin/env bash
# Build a minimal standalone offline signed Tiaki rescue image.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
exec "$REPO_ROOT/image/build/build-image.sh" \
    --kind rescue \
    --label "tiaki-rescue" \
    --cmdline "console=ttyS0 tiaki.rescue=1 quiet" \
    "$@"
