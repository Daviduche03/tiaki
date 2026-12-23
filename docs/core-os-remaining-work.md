# Core OS Work Remaining

Status snapshot of what separates Tiaki — a control-plane prototype that
currently runs as a dev container on Sway — from a real bootable OS.

Most of the **control-plane contracts, state machines, and tests** are already
built: `agentd`, the hash-chained ledger, capability policy, plugin lifecycle,
the declarative UI tree, the inference scheduler, and the generation table.
What remains is turning those contracts into **real kernel-, hardware-, and
process-level OS enforcement**.

The six items below are ordered roughly by how critical they are to making
Tiaki a real bootable OS. Items 1 and 2 are the ones that turn Tiaki from a
control-plane prototype inside Docker into an operating system.

---

## 1. Bootable Image, PID 1 & Verified Recovery Core *(implemented — bare-metal UEFI/Secure Boot polish remains)*

The reproducible image pipeline, Ed25519 verified boot chain, real Linux PID 1
(`tiaki-init`), offline signed rescue image, and QEMU end-to-end boot
verification are now implemented:

- **Reproducible image pipeline (`image/build/`):**
  - [`image/build/build-image.sh`](../image/build/build-image.sh) builds a
    reproducible OS generation (`kernel`, gzip-compressed `initrd` with
    `tiaki-init` as `/init` + `agentd` + `busybox`, and immutable
    `rootfs.squashfs` pinned to `SOURCE_DATE_EPOCH`).
  - [`image/build/grub.cfg.in`](../image/build/grub.cfg.in) provides the GRUB
    template for active generation and offline rescue entries.
  - [`image/build/qemu-boot.sh`](../image/build/qemu-boot.sh) boots images in
    QEMU and includes `--smoke-test` verifying signed OS boot, automatic
    watchdog rollback, and offline rescue boot.
- **Actual PID 1 & initramfs (`core/init`):**
  - [`core/init/src/pid1.rs`](../core/init/src/pid1.rs) and the
    [`tiaki-init`](../core/init/src/bin/tiaki-init.rs) binary implement the
    real Linux PID 1 boot sequence: mounting `/proc`, `/sys`, `/dev`, `/run`,
    `/tmp`; mounting the persistent state partition (`tiaki.state=`);
    persisting watchdog boot attempts before candidate execution; verifying
    generation digests and Ed25519 signatures; mounting immutable
    `rootfs.squashfs` read-only + writable `overlayfs`; running `agentd verify`
    and session health probes; committing healthy candidates or rolling back
    automatically on failure; and reaping zombies.
- **Signing, measured boot & offline rescue (`image/sign/`, `image/rescue/`, `core/boot`):**
  - [`core/boot/src/ed25519.rs`](../core/boot/src/ed25519.rs) implements
    zero-dependency RFC 8032 Ed25519 verification + SHA-512 + OpenSSL SPKI PEM
    parsing.
  - [`core/boot/src/manifest.rs`](../core/boot/src/manifest.rs) implements
    signed `ImageManifest` (`manifest.json` / `manifest.sig`) and
    `SignedBootChain`.
  - [`core/boot/src/tpm.rs`](../core/boot/src/tpm.rs) implements measured boot
    PCR extension (`MeasuredBootLog`) with hardware TPM detection.
  - [`image/sign/keygen.sh`](../image/sign/keygen.sh),
    [`image/sign/sign-image.sh`](../image/sign/sign-image.sh), and
    [`image/sign/verify-image.sh`](../image/sign/verify-image.sh) generate keys,
    sign manifests with Ed25519, and verify them with `tiaki-init`.
  - [`image/rescue/build-rescue.sh`](../image/rescue/build-rescue.sh) and
    [`image/rescue/rescue-shell.sh`](../image/rescue/rescue-shell.sh) produce a
    standalone signed offline rescue image (zero network, zero model).
- **Real `kexec` invisible reboot (`image/update/`, `core/boot`, `agentd`):**
  - [`LinuxKexec`](../core/boot/src/lib.rs) supports `kexec_file_load` (`-s`)
    and preflight checks (`/proc/sys/kernel/kexec_load_disabled`), wired into
    `agentd generation boot/update --kexec --key <pub>` and
    [`image/update/stage-and-update.sh`](../image/update/stage-and-update.sh).
  - **Still remaining for bare metal:** UEFI Secure Boot enrollment (MOK/shim),
    direct hardware TPM2 `TPM2_PCR_Extend` ioctls, live desktop compositor
    startup inside the full rootfs image, and bare-metal `kexec` hardware
    validation. See [generations spec](specs/generations.md) and
    [ADR 0009](adr/0009-invisible-reboot.md).

## 2. Real Kernel Sandboxing & Filesystem Transactions *(implemented — PAM/login & btrfs-root polish remains)*

Kernel-enforced sandboxing, directory-level filesystem snapshot transactions,
and multi-user principal boundaries are now implemented:

- **Linux isolation provisioner (`control/sandbox`):**
  - [`control/sandbox/src/seccomp.rs`](../control/sandbox/src/seccomp.rs) —
    zero-dependency Linux x86_64/aarch64 seccomp-BPF filter blocking host-escape
    syscalls (`ptrace`, `mount`, `kexec_load`, `reboot`, `bpf`, kernel modules)
    in all profiles and blocking all write/create/rename/unlink filesystem
    syscalls with `EACCES` in the `inspect` profile.
  - [`control/sandbox/src/landlock.rs`](../control/sandbox/src/landlock.rs) —
    pure-Rust Landlock LSM probe and path restriction when supported by the
    host kernel.
  - [`control/sandbox/src/linux.rs`](../control/sandbox/src/linux.rs) —
    `LinuxIsolationProvisioner` and `exec_isolated`, running commands inside
    unprivileged user + network namespaces (`CLONE_NEWUSER | CLONE_NEWNET`),
    `PR_SET_NO_NEW_PRIVS`, Landlock, seccomp-BPF, and POSIX `setrlimit` CPU/AS
    limits.
- **Real filesystem CoW snapshots (`control/transaction`):**
  - [`control/transaction/src/fs_snapshot.rs`](../control/transaction/src/fs_snapshot.rs) —
    auto-detects `btrfs-cow`, `reflink-cow` (`cp --reflink=auto`), or portable
    `directory-copy` snapshots; computes exact SHA-256 `FsDiff` (`added`,
    `modified`, `deleted`); and rolls back the entire directory on failure.
  - Wired into `agentd sandbox run [--profile <p>] [--workdir <dir>]` with
    automatic rollback on non-zero exit and full ledger attribution.
- **Multi-user OS boundaries (`control/sandbox/src/multiuser.rs`, `agentd`):**
  - `PrincipalBoundary` maps each principal to its real `/etc/passwd` UID/GID
    or a deterministic non-root isolated UID/GID (`20000..=59999`) and a
    private `0700` ledger directory under `$TIAKI_HOME/principals/<owner>/`,
    exposed via `agentd --isolated-ledger` and `agentd sandbox probe`.
  - **Still remaining for bare metal:** PAM/display-manager multi-user login
    integration and full root-filesystem mount-namespace chroot/pivot_root
    inside the booted OS image. See [sandbox profiles spec](specs/sandbox-profiles.md)
    and [transaction spec](specs/transaction.md).

## 3. Compositor-Level Trusted Input & Approval UI

[`runtime/abi/src/approval.rs`](../runtime/abi/src/approval.rs) models
physical vs. synthetic input, and guarded mode produces `pending-approval`,
but the OS boundary isn't closed yet.

- **Hardware input trust marking:** Distinguish real kernel (`libinput`)
  physical input from synthetic/injected events at the compositor layer, so
  an agent can't approve its own elevated actions. See
  [ADR 0008](adr/0008-trusted-input-approval.md).
- **Trusted approval UI & device keys:** A live system prompt wired to
  `pending-approval` transactions, plus key provisioning for signed
  trusted-device approvals.

**Done when:** a synthetic `wtype`/`ydotool`-style event can never satisfy a
guarded-mode elevation, and only a physical key/trackpad press on the
compositor-owned prompt can.

## 4. Real Plugin Execution & Supervision

[`control/plugin-host/`](../control/plugin-host/src/host.rs) stages versions,
validates manifests/schemas/migrations, and tracks lifecycle states — but
never actually runs plugin code.

- **Sandboxed execution & supervision:** Spawn plugin processes through the
  sandbox provisioner (item 2) with crash containment, restart backoff, and
  quarantine.
- **Ed25519 signature verification:** Production design signs with Ed25519;
  currently only `sha256:` content digests are implemented
  ([`control/plugin-host/src/signature.rs`](../control/plugin-host/src/signature.rs)).
- **Plugin-supplied validators:** Loading custom config/UI validators through
  the plugin ABI.

**Done when:** an installed plugin runs isolated, crashes don't take down the
desktop, and a plugin with a bad signature or a crashing loop is quarantined
automatically. See [plugin manifest spec](specs/plugin-manifest.md).

## 5. Real Local Inference Backend

[`control/inference/`](../control/inference/src/simulated.rs) implements
batching, preemption, quotas, and KV-cache tracking against a deterministic
`SimulatedBackend`.

- **Real runtime adapter:** Wire the `InferenceBackend` ABI
  ([`control/inference/src/backend.rs`](../control/inference/src/backend.rs))
  to an actual engine (e.g. `llama.cpp` / `vLLM`), with real weight
  `mmap`/`mlock` and byte-level SHA-256 verification.
- **Hardware scheduling & isolation:** GPU/NPU placement, thermal profiles,
  and real cross-principal KV-cache zeroing on hardware. See
  [ADR 0007](adr/0007-step-driven-inference-abi.md) and the
  [inference spec](specs/inference.md).

**Done when:** a local model serves real tokens through the broker under the
existing quotas/preemption, and one principal's KV cache leaves no residue
for the next.

## 6. Compositor Continuity & Third-Party App Control

- **Session continuity across restarts:** Preserve open windows, focus, and
  workspaces when the compositor or shell restarts (currently open in Sway —
  or a reason to eventually move to a Smithay-based compositor in
  `ui/compositor`).
- **Non-native app fallbacks:** AT-SPI accessibility tree integration and
  vision/OCR fallbacks, so agents can operate browsers and regular Linux apps
  that don't speak `AppTree`.

**Done when:** restarting the shell/compositor loses no window state, and an
agent can read and drive a non-Tiaki-native app (e.g. a browser) through the
fallback path with the same ledger attribution as native apps.

---

## Priority

1. **Item 1 (bootable image + real PID 1 rollback)** and **Item 2 (real
   Linux namespace/Landlock/CoW sandboxing)** first — they are what make
   Tiaki an operating system rather than a control plane on someone else's.
2. Item 3 next, because guarded mode's "no ambient root" invariant is only
   real once the compositor can tell physical input from synthetic input.
3. Items 4–6 build on 1–3: plugins need the sandbox provisioner, inference
   needs a bootable substrate to schedule hardware, and compositor continuity
   needs a compositor Tiaki actually owns.
