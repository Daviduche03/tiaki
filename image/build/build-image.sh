#!/usr/bin/env bash
# Reproducible Tiaki OS image builder: kernel + initramfs (tiaki-init PID 1) + immutable squashfs rootfs.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT_DIR=""
KERNEL_PATH=""
PRIV_KEY=""
PUB_KEY=""
LABEL="tiaki-dev"
KIND="os"
PROFILE="debug"
OVERLAY_MODULE="${TIAKI_OVERLAY_MODULE:-}"
CMDLINE="console=ttyS0 quiet"

while [[ $# -gt 0 ]]; do
    case "$1" in
        --out) OUT_DIR="$2"; shift 2 ;;
        --kernel) KERNEL_PATH="$2"; shift 2 ;;
        --overlay-module) OVERLAY_MODULE="$2"; shift 2 ;;
        --key) PRIV_KEY="$2"; shift 2 ;;
        --pub) PUB_KEY="$2"; shift 2 ;;
        --label) LABEL="$2"; shift 2 ;;
        --kind) KIND="$2"; shift 2 ;;
        --release) PROFILE="release"; shift ;;
        --cmdline) CMDLINE="$2"; shift 2 ;;
        *) echo "Unknown flag: $1" >&2; exit 1 ;;
    esac
done

if [[ -z "$OUT_DIR" ]]; then
    OUT_DIR="$REPO_ROOT/target/tiaki-image-${KIND}"
fi

# Auto-detect Linux kernel image if not specified.
if [[ -z "$KERNEL_PATH" ]]; then
    KERNEL_PATH=$(ls -1 /boot/vmlinuz-* 2>/dev/null | sort -V | tail -n1 || true)
fi
if [[ -z "$KERNEL_PATH" || ! -r "$KERNEL_PATH" ]]; then
    echo "No readable Linux kernel found. Pass --kernel /path/to/vmlinuz (or install linux-image-kvm)." >&2
    exit 1
fi

for tool in cpio gzip; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        echo "Missing required tool: $tool" >&2
        exit 1
    fi
done

echo "[build-image] Building tiaki-init and agentd ($PROFILE)..."
if [[ "$PROFILE" == "release" ]]; then
    cargo build --release --manifest-path "$REPO_ROOT/Cargo.toml" --bin tiaki-init --bin agentd
    BIN_DIR="$REPO_ROOT/target/release"
else
    cargo build --manifest-path "$REPO_ROOT/Cargo.toml" --bin tiaki-init --bin agentd
    BIN_DIR="$REPO_ROOT/target/debug"
fi

rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"

WORK_DIR=$(mktemp -d)
trap 'rm -rf "$WORK_DIR"' EXIT

# Helper: copy ELF binary + its shared library dependencies into a staging root.
install_elf_with_libs() {
    local src="$1"
    local root="$2"
    local dest="$3"
    mkdir -p "$root/$(dirname "$dest")"
    cp "$src" "$root/$dest"
    chmod 755 "$root/$dest"

    (ldd "$src" 2>/dev/null || true) | awk '
        /=> \// { print $3 }
        /^\t\// { print $1 }
    ' | while read -r lib; do
        if [[ -e "$lib" ]]; then
            local target="$root/$lib"
            mkdir -p "$(dirname "$target")"
            cp -L "$lib" "$target"
        fi
    done
}

# 1. Assemble initramfs root
INITRD_ROOT="$WORK_DIR/initrd"
mkdir -p "$INITRD_ROOT"/{bin,sbin,dev,proc,sys,run,tmp,state,mnt/ro,mnt/sysroot,etc/tiaki/keys,usr/local/bin}

install_elf_with_libs "$BIN_DIR/tiaki-init" "$INITRD_ROOT" "init"
install_elf_with_libs "$BIN_DIR/agentd" "$INITRD_ROOT" "usr/local/bin/agentd"

if command -v busybox >/dev/null 2>&1; then
    install_elf_with_libs "$(command -v busybox)" "$INITRD_ROOT" "bin/busybox"
    for applet in sh ls cat echo mount umount mkdir ps grep poweroff reboot sleep insmod; do
        ln -sf busybox "$INITRD_ROOT/bin/$applet"
    done
fi

# Distro kernels often build overlayfs as a module. Ship it so PID 1 can load it
# (writable overlay on top of the read-only squashfs). Optional: without it the
# boot still works and just reports overlay=false.
if [[ -z "$OVERLAY_MODULE" ]]; then
    KVER=$(basename "$KERNEL_PATH" | sed -n 's/^vmlinuz-//p')
    for dir in /usr/lib/modules /lib/modules; do
        for cand in "$dir/$KVER"/kernel/fs/overlayfs/overlay.ko*; do
            [[ -n "$KVER" && -f "$cand" ]] && OVERLAY_MODULE="$cand" && break 2
        done
    done
fi
if [[ -n "$OVERLAY_MODULE" && -f "$OVERLAY_MODULE" ]]; then
    mkdir -p "$INITRD_ROOT/lib/modules"
    case "$OVERLAY_MODULE" in
        *.zst) zstd -d -q -c "$OVERLAY_MODULE" > "$INITRD_ROOT/lib/modules/overlay.ko" ;;
        *.xz)  xz -d -c "$OVERLAY_MODULE" > "$INITRD_ROOT/lib/modules/overlay.ko" ;;
        *)     cp "$OVERLAY_MODULE" "$INITRD_ROOT/lib/modules/overlay.ko" ;;
    esac
    echo "[build-image] Bundled overlay module from $OVERLAY_MODULE"
fi

cp "$REPO_ROOT/image/rescue/rescue-shell.sh" "$INITRD_ROOT/usr/local/bin/tiaki-rescue-shell"
chmod 755 "$INITRD_ROOT/usr/local/bin/tiaki-rescue-shell"

if [[ -n "$PUB_KEY" && -f "$PUB_KEY" ]]; then
    cp "$PUB_KEY" "$INITRD_ROOT/etc/tiaki/keys/release.pub"
fi

# Reproducible mtimes if SOURCE_DATE_EPOCH is set
EPOCH="${SOURCE_DATE_EPOCH:-1700000000}"
find "$INITRD_ROOT" -exec touch -h -d "@$EPOCH" {} +

echo "[build-image] Packing initramfs..."
(
    cd "$INITRD_ROOT"
    find . -print0 | LC_ALL=C sort -z | cpio --null -o -H newc --owner=0:0 --quiet | gzip -9 -n > "$OUT_DIR/initrd"
)

# 2. Assemble immutable squashfs rootfs (for OS images when mksquashfs is available)
if [[ "$KIND" == "os" ]] && command -v mksquashfs >/dev/null 2>&1; then
    ROOTFS_STAGE="$WORK_DIR/rootfs"
    mkdir -p "$ROOTFS_STAGE"/{etc,usr/local/bin,usr/share/tiaki}
    cp "$BIN_DIR/agentd" "$ROOTFS_STAGE/usr/local/bin/agentd"
    cp "$BIN_DIR/tiaki-init" "$ROOTFS_STAGE/usr/local/bin/tiaki-init"
    if [[ -f "$REPO_ROOT/desktop/desktop.json" ]]; then
        cp "$REPO_ROOT/desktop/desktop.json" "$ROOTFS_STAGE/usr/share/tiaki/desktop.json"
    fi
    cat > "$ROOTFS_STAGE/etc/os-release" <<EOF
NAME="Tiaki OS"
ID=tiaki
VERSION="$LABEL"
PRETTY_NAME="Tiaki OS ($LABEL)"
EOF
    echo "[build-image] Building immutable rootfs.squashfs..."
    mksquashfs "$ROOTFS_STAGE" "$OUT_DIR/rootfs.squashfs" \
        -all-root -noappend -mkfs-time "$EPOCH" -quiet
fi

# 3. Copy kernel
cp "$KERNEL_PATH" "$OUT_DIR/kernel"

# 4. Sign image if keys provided
if [[ -n "$PRIV_KEY" && -n "$PUB_KEY" ]]; then
    "$REPO_ROOT/image/sign/sign-image.sh" "$OUT_DIR" \
        --key "$PRIV_KEY" \
        --pub "$PUB_KEY" \
        --kind "$KIND" \
        --label "$LABEL" \
        --cmdline "$CMDLINE"
fi

echo "[build-image] Done: $OUT_DIR"
ls -lh "$OUT_DIR"
