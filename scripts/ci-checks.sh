#!/usr/bin/env bash
# CI checks for QUACK. Usage: scripts/ci-checks.sh [tree|elf|clippy|deny|all]
# Covers requirements 1.2 (aarch64), 2.1-2.4 (no filesystem or block device), 13.4.
set -euo pipefail
cd "$(dirname "$0")/.."

KERNEL_TARGET=aarch64-unknown-linux-musl
KERNEL_ELF="target/$KERNEL_TARGET/release/quack-kernel"
EFI_PE="target/aarch64-unknown-uefi/release/quack-boot.efi"

# Crates that implement filesystems, partition tables, or block devices.
# Matched against exact crate names from `cargo tree`.
FORBIDDEN=(
  fatfs fscommon ext4 ext4-view ext4_rs ext2 ntfs ntfs3 exfat vfat littlefs2 littlefs2-sys
  spiffs squashfs squashfs-ng fuser fuse fuse3 embedded-sdmmc sdio-host block-device
  block_device_driver virtio-blk virtio-drivers-blk gpt gptman mbrman bootsector
  rafs ramdisk
)

fail() { echo "FAIL: $*" >&2; exit 1; }

# Reads `cargo tree -e features -i tokio` output on stdin; succeeds if `net` is enabled.
tokio_net_enabled() { grep -q -E '^tokio feature "net"'; }
check_tree() {
  local pkg feat out
  for spec in "quack-kernel:" "quack-app:" "quack-app:--features qemu"; do
    pkg=${spec%%:*}; feat=${spec#*:}
    # shellcheck disable=SC2086
    out=$(cargo tree -p "$pkg" --target "$KERNEL_TARGET" -e normal,build --prefix none $feat \
          | awk '{print $1}' | sort -u)
    for bad in "${FORBIDDEN[@]}"; do
      if grep -qx -- "$bad" <<<"$out"; then
        fail "forbidden crate '$bad' in dependency graph of $pkg ${feat}"
      fi
    done
    # Catch name patterns not in the list.
    if grep -E -x -- '.*(fatfs|ext[234]|-fs|filesystem|blkdev|block-?dev|virtio-?blk).*' <<<"$out"; then
      fail "filesystem/block-like crate in dependency graph of $pkg ${feat}"
    fi
    echo "ok: $pkg ${feat} has no filesystem or block-device crates"
  done
  # The image has no OS sockets: tokio's `net` feature (mio, libc sockets) must stay off.
  for feat in "" "--features qemu"; do
    # shellcheck disable=SC2086
    features=$(cargo tree -p quack-app --target "$KERNEL_TARGET" -e normal,build,features \
               -i tokio --prefix none $feat 2>&1) || fail "cargo tree failed for tokio features: $features"
    if tokio_net_enabled <<<"$features"; then
      fail "tokio 'net' feature is enabled in the dependency graph of quack-app ${feat}"
    fi
    echo "ok: quack-app ${feat} does not enable tokio 'net'"
  done
  # The UEFI stub is part of the image too; it must not use filesystem protocols
  # through extra crates (the uefi crate is allowed, uefi's fs feature is not).
  if cargo tree -p quack-boot --target aarch64-unknown-uefi -e features --prefix none \
       | grep -q 'uefi feature "fs"'; then
    fail "quack-boot enables the uefi 'fs' feature"
  fi
  echo "ok: quack-boot does not enable uefi 'fs'"
}

check_elf() {
  [ -f "$KERNEL_ELF" ] || fail "missing $KERNEL_ELF (run: cargo xtask build --config xtask/smoke/quack.toml)"
  python3 - "$KERNEL_ELF" "$EFI_PE" <<'PY'
import struct, sys, os
elf, pe = sys.argv[1], sys.argv[2]
with open(elf, "rb") as f:
    h = f.read(20)
if h[:4] != b"\x7fELF" or h[4] != 2 or h[5] != 1:
    sys.exit(f"FAIL: {elf} is not a little-endian ELF64")
machine = struct.unpack("<H", h[18:20])[0]
if machine != 0xB7:  # EM_AARCH64
    sys.exit(f"FAIL: {elf} e_machine={machine:#x}, expected 0xb7 (EM_AARCH64)")
print(f"ok: {elf} is ELF64 EM_AARCH64")
if os.path.exists(pe):
    with open(pe, "rb") as f:
        d = f.read(4096)
    off = struct.unpack("<I", d[0x3C:0x40])[0]
    if d[:2] != b"MZ" or d[off:off+4] != b"PE\0\0":
        sys.exit(f"FAIL: {pe} is not a PE image")
    m = struct.unpack("<H", d[off+4:off+6])[0]
    if m != 0xAA64:
        sys.exit(f"FAIL: {pe} machine={m:#x}, expected 0xaa64 (ARM64)")
    print(f"ok: {pe} is PE ARM64")
else:
    print(f"note: {pe} not built, PE check skipped")
PY
}

check_clippy() {
  # quack-boot is a no_std UEFI binary; it is checked for its own target below.
  cargo clippy --workspace --exclude quack-boot --all-targets -- -D warnings
  cargo clippy --target "$KERNEL_TARGET" -p quack-kernel -p quack-shim -p quack-app -- -D warnings
  cargo clippy --target aarch64-unknown-uefi -p quack-boot -- -D warnings
}

check_deny() { cargo deny --workspace check; }

case "${1:-all}" in
  tree) check_tree ;;
  elf) check_elf ;;
  clippy) check_clippy ;;
  deny) check_deny ;;
  all) check_tree; check_elf; check_clippy; check_deny ;;
  *) echo "usage: $0 [tree|elf|clippy|deny|all]" >&2; exit 2 ;;
esac
