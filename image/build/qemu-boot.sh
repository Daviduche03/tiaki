#!/usr/bin/env bash
# Boot a Tiaki OS or rescue image in QEMU (with optional automated end-to-end smoke test).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
IMAGE_DIR=""
STATE_IMG=""
KERNEL_PATH=""
APPEND="console=ttyS0 quiet"
MEMORY="512M"
TIMEOUT_SEC=60
SMOKE_TEST=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --image) IMAGE_DIR="$2"; shift 2 ;;
        --state-img) STATE_IMG="$2"; shift 2 ;;
        --kernel) KERNEL_PATH="$2"; shift 2 ;;
        --append) APPEND="$2"; shift 2 ;;
        --memory) MEMORY="$2"; shift 2 ;;
        --timeout) TIMEOUT_SEC="$2"; shift 2 ;;
        --smoke-test) SMOKE_TEST=1; shift ;;
        *) echo "Unknown flag: $1" >&2; exit 1 ;;
    esac
done

if ! command -v qemu-system-x86_64 >/dev/null 2>&1; then
    echo "qemu-system-x86_64 is required (install qemu-system-x86)" >&2
    exit 1
fi

QEMU_ACCEL="-cpu max"
if [[ -w /dev/kvm ]]; then
    QEMU_ACCEL="-enable-kvm -cpu host"
fi

run_qemu_once() {
    local img_dir="$1"
    local state_img="$2"
    local cmdline="$3"
    local log_file="$4"

    local drive_args=()
    if [[ -n "$state_img" ]]; then
        drive_args=(-drive "file=$state_img,format=raw,if=virtio")
    fi

    timeout "${TIMEOUT_SEC}" qemu-system-x86_64 \
        $QEMU_ACCEL \
        -m "$MEMORY" \
        -nographic \
        -no-reboot \
        -kernel "$img_dir/kernel" \
        -initrd "$img_dir/initrd" \
        -append "$cmdline" \
        "${drive_args[@]}" \
        > "$log_file" 2>&1 || true
}

if [[ "$SMOKE_TEST" -eq 0 ]]; then
    if [[ -z "$IMAGE_DIR" ]]; then
        echo "Pass --image <dir> or --smoke-test" >&2
        exit 1
    fi
    drive_args=()
    if [[ -n "$STATE_IMG" ]]; then
        drive_args=(-drive "file=$STATE_IMG,format=raw,if=virtio")
    fi
    exec qemu-system-x86_64 \
        $QEMU_ACCEL \
        -m "$MEMORY" \
        -nographic \
        -no-reboot \
        -kernel "$IMAGE_DIR/kernel" \
        -initrd "$IMAGE_DIR/initrd" \
        -append "$APPEND" \
        "${drive_args[@]}"
fi

# ---------------------------------------------------------------------------
# End-to-end QEMU smoke test:
#   1. Generate Ed25519 signing keypair
#   2. Build signed OS image + signed offline rescue image
#   3. Create ext4 persistent state disk with staged signed generation
#   4. Boot 1: verify signed generation boots, verifies Ed25519 + agentd, commits
#   5. Stage candidate gen_2, Boot 2 with tiaki.fail_health=1: verify auto-rollback
#   6. Boot 3: boot signed rescue image, verify offline rescue console
# ---------------------------------------------------------------------------
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

echo "=== [1/6] Generating Ed25519 signing keypair ==="
"$REPO_ROOT/image/sign/keygen.sh" "$WORK/keys"

echo "=== [2/6] Building signed OS image & signed rescue image ==="
KERNEL_ARG=()
if [[ -n "$KERNEL_PATH" ]]; then
    KERNEL_ARG=(--kernel "$KERNEL_PATH")
fi

"$REPO_ROOT/image/build/build-image.sh" \
    --release \
    --out "$WORK/os-image" \
    --key "$WORK/keys/tiaki-release.key" \
    --pub "$WORK/keys/tiaki-release.pub" \
    --label "tiaki-1.0.0" \
    "${KERNEL_ARG[@]}"

"$REPO_ROOT/image/rescue/build-rescue.sh" \
    --release \
    --out "$WORK/rescue-image" \
    --key "$WORK/keys/tiaki-release.key" \
    --pub "$WORK/keys/tiaki-release.pub" \
    "${KERNEL_ARG[@]}"

echo "=== [3/6] Verifying signatures with pure-Rust Ed25519 verifier ==="
"$REPO_ROOT/image/sign/verify-image.sh" "$WORK/os-image" "$WORK/keys/tiaki-release.pub"
"$REPO_ROOT/image/sign/verify-image.sh" "$WORK/rescue-image" "$WORK/keys/tiaki-release.pub"

echo "=== [4/6] Preparing persistent ext4 state disk with staged generation ==="
AGENTD="$REPO_ROOT/target/release/agentd"
mkdir -p "$WORK/state-tree"
TIAKI_HOME="$WORK/state-tree" "$AGENTD" --principal system generation stage "$WORK/os-image" --label "base" --key "$WORK/keys/tiaki-release.pub"

# Mark staged generation as candidate
python3 - "$WORK/state-tree/generations/table.json" <<'PY'
import json, sys
p = sys.argv[1]
t = json.load(open(p))
gid = next(iter(t["generations"].keys()))
t["candidate"] = gid
t["generations"][gid]["status"] = "candidate"
json.dump(t, open(p, "w"), indent=2)
PY

truncate -s 96M "$WORK/state.img"
mkfs.ext4 -q -d "$WORK/state-tree" "$WORK/state.img"

echo "=== [5/6] QEMU Boot 1: Signed OS image + PID 1 + Ed25519 + agentd health ==="
run_qemu_once "$WORK/os-image" "$WORK/state.img" \
    "console=ttyS0 tiaki.state=/dev/vda tiaki.smoke=1 panic=-1" \
    "$WORK/boot1.log"

grep -E "\[tiaki-init\]" "$WORK/boot1.log" || true
grep -q "verified Ed25519 signature" "$WORK/boot1.log" || { echo "FAIL: Boot 1 did not verify Ed25519 signature"; tail -n 40 "$WORK/boot1.log"; exit 1; }
grep -q "BOOT HEALTHY" "$WORK/boot1.log" || { echo "FAIL: Boot 1 did not reach BOOT HEALTHY"; tail -n 40 "$WORK/boot1.log"; exit 1; }
grep -q "SMOKE TEST PASSED" "$WORK/boot1.log" || { echo "FAIL: Boot 1 did not pass smoke check"; tail -n 40 "$WORK/boot1.log"; exit 1; }
echo "  -> Boot 1 PASSED!"

echo "=== [6/6] QEMU Boot 2 (Auto-Rollback) & Boot 3 (Offline Rescue Image) ==="
# Prepare state disk with active base + candidate bad_gen
TIAKI_HOME="$WORK/state-tree" "$AGENTD" --principal system generation boot --downtime-ms 0 --key "$WORK/keys/tiaki-release.pub" >/dev/null
TIAKI_HOME="$WORK/state-tree" "$AGENTD" --principal system generation stage "$WORK/os-image" --label "bad-candidate" --key "$WORK/keys/tiaki-release.pub"
python3 - "$WORK/state-tree/generations/table.json" <<'PY'
import json, sys
p = sys.argv[1]
t = json.load(open(p))
for gid, g in t["generations"].items():
    if g["label"] == "bad-candidate":
        t["candidate"] = gid
        g["status"] = "candidate"
json.dump(t, open(p, "w"), indent=2)
PY

rm -f "$WORK/state-rollback.img"
truncate -s 160M "$WORK/state-rollback.img"
mkfs.ext4 -q -d "$WORK/state-tree" "$WORK/state-rollback.img"

run_qemu_once "$WORK/os-image" "$WORK/state-rollback.img" \
    "console=ttyS0 tiaki.state=/dev/vda tiaki.fail_health=1 tiaki.smoke=1 panic=-1" \
    "$WORK/boot2.log"

grep -E "\[tiaki-init\]" "$WORK/boot2.log" || true
grep -q "AUTO ROLLBACK" "$WORK/boot2.log" || { echo "FAIL: Boot 2 did not trigger AUTO ROLLBACK"; tail -n 40 "$WORK/boot2.log"; exit 1; }
grep -q "SMOKE ROLLBACK VERIFIED" "$WORK/boot2.log" || { echo "FAIL: Boot 2 did not complete rollback smoke check"; tail -n 40 "$WORK/boot2.log"; exit 1; }
echo "  -> Boot 2 (Auto-Rollback) PASSED!"

run_qemu_once "$WORK/rescue-image" "" \
    "console=ttyS0 tiaki.rescue=1 tiaki.smoke=1 panic=-1" \
    "$WORK/boot3.log"

grep -E "\[tiaki-init\]" "$WORK/boot3.log" || true
grep -q "RESCUE MODE" "$WORK/boot3.log" || { echo "FAIL: Boot 3 did not enter RESCUE MODE"; tail -n 40 "$WORK/boot3.log"; exit 1; }
grep -q "SMOKE RESCUE VERIFIED" "$WORK/boot3.log" || { echo "FAIL: Boot 3 did not complete rescue smoke check"; tail -n 40 "$WORK/boot3.log"; exit 1; }
echo "  -> Boot 3 (Offline Rescue Image) PASSED!"

echo ""
echo "ALL 3 REAL QEMU BOOT TESTS PASSED (Signed OS Boot, Auto-Rollback, Offline Rescue)!"
