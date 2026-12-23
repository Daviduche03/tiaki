#!/usr/bin/env bash
# Generate an Ed25519 signing keypair for Tiaki OS and rescue images.
set -euo pipefail

OUT_DIR="${1:-.tiaki-keys}"
mkdir -p "$OUT_DIR"

PRIV="$OUT_DIR/tiaki-release.key"
PUB="$OUT_DIR/tiaki-release.pub"

if [[ -f "$PRIV" || -f "$PUB" ]]; then
    echo "Refusing to overwrite existing keys in $OUT_DIR" >&2
    exit 1
fi

umask 077
openssl genpkey -algorithm ED25519 -out "$PRIV"
chmod 600 "$PRIV"
openssl pkey -in "$PRIV" -pubout -out "$PUB"
chmod 644 "$PUB"

# Key ID = first 16 hex chars of SHA-256 over the raw 32-byte Ed25519 public key
# (matches agentic_core_boot::PublicKey::key_id()).
KEY_ID=$(openssl pkey -pubin -in "$PUB" -outform DER | tail -c 32 | sha256sum | cut -c1-16)

echo "Generated Ed25519 release keypair:"
echo "  private: $PRIV"
echo "  public:  $PUB"
echo "  key_id:  $KEY_ID"
