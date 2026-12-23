#!/usr/bin/env bash
# Sign a Tiaki OS or rescue image directory with Ed25519 and write manifest.json + manifest.sig.
set -euo pipefail

if [[ $# -lt 1 ]]; then
    echo "Usage: $0 <image-dir> --key <private.key> --pub <public.pub> [--kind os|rescue] [--label <text>] [--cmdline <text>]" >&2
    exit 1
fi

IMAGE_DIR="$1"
shift

PRIV_KEY=""
PUB_KEY=""
KIND="os"
LABEL="dev"
CMDLINE="console=ttyS0 quiet"
ARCH="$(uname -m)"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --key) PRIV_KEY="$2"; shift 2 ;;
        --pub) PUB_KEY="$2"; shift 2 ;;
        --kind) KIND="$2"; shift 2 ;;
        --label) LABEL="$2"; shift 2 ;;
        --cmdline) CMDLINE="$2"; shift 2 ;;
        --arch) ARCH="$2"; shift 2 ;;
        *) echo "Unknown flag: $1" >&2; exit 1 ;;
    esac
done

if [[ -z "$PRIV_KEY" || -z "$PUB_KEY" ]]; then
    echo "Both --key and --pub are required" >&2
    exit 1
fi

if [[ ! -d "$IMAGE_DIR" ]]; then
    echo "Image directory not found: $IMAGE_DIR" >&2
    exit 1
fi

CREATED_AT="${SOURCE_DATE_EPOCH:-$(date +%s)}"
GIT_COMMIT="$(git rev-parse --short=12 HEAD 2>/dev/null || echo unknown)"
KEY_ID=$(openssl pkey -pubin -in "$PUB_KEY" -outform DER | tail -c 32 | sha256sum | cut -c1-16)

INITRD_FIELD=""
[[ -f "$IMAGE_DIR/initrd" ]] && INITRD_FIELD="initrd"
ROOTFS_FIELD=""
[[ -f "$IMAGE_DIR/rootfs.squashfs" ]] && ROOTFS_FIELD="rootfs.squashfs"

# Compute canonical payload_digest matching agentic_core_boot::manifest::payload_digest()
PAYLOAD_DIGEST=$(python3 - "$IMAGE_DIR" <<'PY'
import hashlib, os, sys

root = sys.argv[1]
files = []
for dirpath, _, filenames in os.walk(root):
    for fn in filenames:
        full = os.path.join(dirpath, fn)
        if os.path.islink(full):
            sys.exit(f"refusing symlink in image: {full}")
        rel = os.path.relpath(full, root).replace("\\", "/")
        if rel in ("manifest.json", "manifest.sig"):
            continue
        files.append((rel, full))

files.sort(key=lambda x: x[0])
mat = bytearray()
for rel, full in files:
    with open(full, "rb") as f:
        h = hashlib.sha256(f.read()).hexdigest()
    mat.extend(rel.encode("utf-8"))
    mat.append(0)
    mat.extend(h.encode("ascii"))
    mat.append(ord("\n"))

print("sha256:" + hashlib.sha256(mat).hexdigest())
PY
)

TMP_PAYLOAD=$(mktemp)
TMP_SIG=$(mktemp)
trap 'rm -f "$TMP_PAYLOAD" "$TMP_SIG"' EXIT

# Canonical signing payload matching ImageManifest::signing_payload()
cat > "$TMP_PAYLOAD" <<EOF
tiaki-image-v1
kind=${KIND}
label=${LABEL}
arch=${ARCH}
created_at=${CREATED_AT}
git_commit=${GIT_COMMIT}
kernel=kernel
initrd=${INITRD_FIELD}
rootfs=${ROOTFS_FIELD}
cmdline=${CMDLINE}
payload_digest=${PAYLOAD_DIGEST}
EOF

openssl pkeyutl -sign -inkey "$PRIV_KEY" -rawin -in "$TMP_PAYLOAD" -out "$TMP_SIG"
SIG_HEX=$(od -An -tx1 -v "$TMP_SIG" | tr -d ' \n')
cp "$TMP_SIG" "$IMAGE_DIR/manifest.sig"

python3 - "$IMAGE_DIR/manifest.json" "$KIND" "$LABEL" "$ARCH" "$CREATED_AT" "$GIT_COMMIT" "$INITRD_FIELD" "$ROOTFS_FIELD" "$CMDLINE" "$PAYLOAD_DIGEST" "$KEY_ID" "ed25519:$SIG_HEX" <<'PY'
import json, sys

out_path, kind, label, arch, created_at, git_commit, initrd, rootfs, cmdline, digest, key_id, sig = sys.argv[1:]
obj = {
    "version": 1,
    "kind": kind,
    "label": label,
    "arch": arch,
    "created_at": int(created_at),
    "git_commit": git_commit,
    "kernel": "kernel",
    "cmdline": cmdline,
    "payload_digest": digest,
    "key_id": key_id,
    "signature": sig,
}
if initrd:
    obj["initrd"] = initrd
if rootfs:
    obj["rootfs"] = rootfs
with open(out_path, "w") as f:
    json.dump(obj, f, indent=2, sort_keys=True)
    f.write("\n")
PY

echo "Signed $KIND image '$LABEL' at $IMAGE_DIR"
echo "  payload_digest: $PAYLOAD_DIGEST"
echo "  key_id:         $KEY_ID"
