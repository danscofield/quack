#!/usr/bin/env bash
# Builds one AMI per label and prints "label ami-id".
#   cache        branch, per-core caches, no debug features
#   cache-small  branch, per-core caches and the 16/32 B classes (small-classes)
set -euo pipefail
root=$(cd "$(dirname "$0")/../.." && pwd); cd "$root"
cfg=$root/bench/2026-12-31-c7g-zero-copy/quack.toml
[ -f bench/2026-12-31-c7g-zero-copy/site/1m.bin ] || bench/2026-12-31-c7g-zero-copy/make-site.sh
. scripts/cross-env.sh
labels=("$@"); [ ${#labels[@]} -gt 0 ] || labels=(cache cache-small)
for label in "${labels[@]}"; do
  case $label in cache) feats="" ;; cache-small) feats="small-classes" ;; *) echo "unknown label $label" >&2; exit 2 ;; esac
  find target/aarch64-unknown-linux-musl/release -name '* [0-9]*' -delete
  QUACK_KERNEL_FEATURES=$feats cargo xtask build --config "$cfg" > "/tmp/build-mem-$label.log" 2>&1 || { grep -E '^error' -A5 "/tmp/build-mem-$label.log"; exit 1; }
  cargo xtask package > /dev/null 2>&1
  ami=$(cargo xtask ami --name "quack-perf-heapmem-$label-$(date +%s)" --region us-west-2 2>&1 | grep -oE 'ami-[0-9a-f]+' | tail -1)
  echo "$label $ami" | tee -a "$(dirname "$0")/amis.txt"
done
