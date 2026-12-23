# Image Pipeline

Build, sign, verify, update, and boot Tiaki OS and offline rescue images.

## Layout

- `build/`
  - `build-image.sh` — reproducible OS image builder (`kernel`, `initrd` with `tiaki-init` PID 1 + `agentd`, immutable `rootfs.squashfs`, optional Ed25519 signing)
  - `qemu-boot.sh` — boots a built image directly in `qemu-system-x86_64`, plus `--smoke-test` for end-to-end verification (signed OS boot, automatic watchdog rollback, offline rescue boot)
  - `grub.cfg.in` — GRUB bootloader template for active generation and offline rescue
- `sign/`
  - `keygen.sh` — generates an Ed25519 release keypair (`tiaki-release.key`, `tiaki-release.pub`)
  - `sign-image.sh` — computes canonical `payload_digest`, writes `manifest.json`, and signs with Ed25519 (`manifest.sig`)
  - `verify-image.sh` — verifies `manifest.json` + Ed25519 signature using `tiaki-init`'s pure-Rust RFC 8032 verifier
- `update/`
  - `stage-and-update.sh` — A/B update orchestrator (preflight disk-space check, Ed25519 verification, `agentd generation update`, optional `--kexec`)
- `rescue/`
  - `build-rescue.sh` — builds a standalone, offline signed rescue image (`kind: "rescue"`, `tiaki.rescue=1`)
  - `rescue-shell.sh` — offline recovery console shipped inside the rescue initramfs (zero network, zero AI model)

## Quick Start

```sh
# 1. Generate a signing keypair
./image/sign/keygen.sh .tiaki-keys

# 2. Build and sign an OS image + offline rescue image
./image/build/build-image.sh --out target/os-image --key .tiaki-keys/tiaki-release.key --pub .tiaki-keys/tiaki-release.pub --label tiaki-1.0
./image/rescue/build-rescue.sh --out target/rescue-image --key .tiaki-keys/tiaki-release.key --pub .tiaki-keys/tiaki-release.pub

# 3. Verify with pure-Rust Ed25519 verifier
./image/sign/verify-image.sh target/os-image .tiaki-keys/tiaki-release.pub

# 4. Run full 3-scenario QEMU boot test (signed boot, auto-rollback, offline rescue)
make qemu-smoke
```

Design: [TIAKI.md §15](../TIAKI.md#15-update-model) and [§19](../TIAKI.md#19-boot-recovery--failure-modes).
