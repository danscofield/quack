#!/usr/bin/env bash
# Usage: build.sh [label ...]      (default: baseline cache cache-small cache-stats)
# Builds one AMI per label and prints "label ami-id" lines (also appended to amis.txt here).
#   baseline     main (no heap-pcp), from the git worktree /tmp/quack-baseline
#   cache        this branch, no debug features
#   cache-small  this branch, QUACK_KERNEL_FEATURES=small-classes
#   cache-stats  this branch, QUACK_KERNEL_FEATURES=heap-stats,small-classes
# Run from anywhere; needs zig/cross toolchain as in scripts/cross-env.sh, and AWS credentials.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd); repo=$(cd "$here/../.." && pwd)
cfg=$repo/bench/2026-12-31-c7g-zero-copy/quack.toml
[[ -f "$repo/bench/2026-12-31-c7g-zero-copy/site/1k.bin" ]] || bash "$repo/bench/2026-12-31-c7g-zero-copy/make-site.sh"
labels=("$@"); [[ ${#labels[@]} -gt 0 ]] || labels=(baseline cache cache-small cache-stats)
build() { # <source dir> <features> <label>
  local dir=$1 feat=$2 label=$3 log
  log=$(mktemp)
  (
    set -euo pipefail
    cd "$dir"
    . scripts/cross-env.sh
    find target/aarch64-unknown-linux-musl/release -name '* [0-9]*' -delete 2>/dev/null || true
    QUACK_KERNEL_FEATURES=$feat cargo xtask build --config "$cfg"
    cargo xtask package
    cargo xtask ami --name "quack-perf-heapcache-$label-$(date +%s)" --region us-west-2
  ) 2>&1 | tee "$log" >&2
  local ami; ami=$(grep -o 'ami-[0-9a-f]\{8,\}' "$log" | tail -1)
  rm -f "$log"
  [[ -n "$ami" ]] || { echo "no AMI id for $label" >&2; exit 1; }
  echo "$label $ami" | tee -a "$here/amis.txt"
}
for label in "${labels[@]}"; do
  case $label in
    baseline)
      [[ -d /tmp/quack-baseline ]] || git -C "$repo" worktree add /tmp/quack-baseline main >&2
      build /tmp/quack-baseline "" baseline ;;
    cache) build "$repo" "" cache ;;
    cache-small) build "$repo" small-classes cache-small ;;
    cache-stats) build "$repo" heap-stats,small-classes cache-stats ;;
    *) echo "unknown label $label" >&2; exit 1 ;;
  esac
done
