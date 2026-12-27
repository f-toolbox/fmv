#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
BASE="$(mktemp -d "${TMPDIR:-/tmp}/f-toolbox-fs-matrix.XXXXXX")"
SRC="$BASE/src"
DEST="$ROOT/target/fmv-cross-test"
IMG_EXT4="$BASE/ext4.img"
IMG_BTRFS="$BASE/btrfs.img"
MOUNTS=()
REQUIRE="${FS_MATRIX_REQUIRE:-0}"

log() { printf '\n== %s ==\n' "$*" >&2; }

cleanup() {
  for ((i = ${#MOUNTS[@]} - 1; i >= 0; i--)); do
    mp="${MOUNTS[$i]}"
    if mountpoint -q "$mp" 2>/dev/null; then
      sudo umount "$mp" 2>/dev/null || sudo umount -l "$mp" 2>/dev/null || true
    fi
  done
  rm -rf "$BASE"
}
trap cleanup EXIT

need_sudo() {
  if ! sudo -n true 2>/dev/null; then
    if [[ "$REQUIRE" == "1" ]]; then
      echo "error: passwordless sudo is required for the filesystem matrix" >&2
      exit 1
    fi
    echo "skipping filesystem matrix: passwordless sudo is unavailable" >&2
    exit 0
  fi
}

prepare_images() {
  truncate -s 512M "$IMG_EXT4"
  mkfs.ext4 -q -F "$IMG_EXT4"
  truncate -s 512M "$IMG_BTRFS"
  mkfs.btrfs -q -f "$IMG_BTRFS" >/dev/null
}

mount_loop() {
  local image=$1 dir=$2 attempt
  for ((attempt = 1; attempt < 5; attempt++)); do
    if sudo mount -o loop "$image" "$dir" 2>/dev/null; then
      return 0
    fi
    sleep 1
  done
  sudo mount -o loop "$image" "$dir"
}

mount_fs() {
  local fs=$1 dir=$2
  mkdir -p "$dir"
  case "$fs" in
    tmpfs) sudo mount -t tmpfs -o size=512m tmpfs "$dir" ;;
    ext4) mount_loop "$IMG_EXT4" "$dir" ;;
    btrfs) mount_loop "$IMG_BTRFS" "$dir" ;;
    *) echo "unknown fs: $fs" >&2; exit 1 ;;
  esac
  MOUNTS+=("$dir")
  sudo chown "$(id -u):$(id -g)" "$dir"
}

umount_fs() {
  local dir=$1
  if mountpoint -q "$dir" 2>/dev/null; then
    sudo umount "$dir"
  fi
}

run_cross_tests() {
  TMPDIR="$SRC" FMV_REQUIRE_CROSS_DEVICE=1 cargo test --workspace --locked --offline --quiet
}

run_local_tests() {
  TMPDIR="$SRC" cargo test --workspace --locked --offline --quiet
}

need_sudo
log "building test binaries"
cargo build --workspace --locked --quiet
cargo test --no-run --workspace --locked --quiet
prepare_images

log "matrix: ext4 -> tmpfs (cross-device suite)"
mount_fs ext4 "$SRC"
mount_fs tmpfs "$DEST"
run_cross_tests
umount_fs "$DEST"
umount_fs "$SRC"

log "matrix: tmpfs -> btrfs (cross-device suite)"
mount_fs tmpfs "$SRC"
mount_fs btrfs "$DEST"
run_cross_tests
umount_fs "$DEST"
umount_fs "$SRC"

log "matrix: btrfs -> host filesystem (local + available cross tests)"
mount_fs btrfs "$SRC"
run_local_tests
umount_fs "$SRC"

log "matrix: root user move (ext4 -> tmpfs)"
mount_fs ext4 "$SRC"
mount_fs tmpfs "$DEST"
ROOT_TREE="$SRC/root-tree"
sudo mkdir -p "$ROOT_TREE/sub"
printf 'root payload\n' | sudo tee "$ROOT_TREE/file" >/dev/null
printf 'nested\n' | sudo tee "$ROOT_TREE/sub/nested" >/dev/null
sudo chmod 640 "$ROOT_TREE/file"
sudo "$ROOT/target/debug/fmv" --json "$ROOT_TREE" "$DEST/" >/dev/null
test -f "$DEST/root-tree/file"
test -f "$DEST/root-tree/sub/nested"
test ! -e "$ROOT_TREE"
test "$(stat -c %u "$DEST/root-tree/file")" = "0"
test "$(stat -c %a "$DEST/root-tree/file")" = "640"
echo "root move ok" >&2
umount_fs "$DEST"
umount_fs "$SRC"

rm -rf "$ROOT/target/fmv-cross-test"
echo "filesystem matrix passed: ext4/tmpfs/btrfs, normal user + root" >&2
