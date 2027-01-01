#!/usr/bin/env bash
# Recreate the content used by quack.toml: random files of 1 KiB, 64 KiB, and 1 MiB.
set -euo pipefail
cd "$(dirname "$0")" && mkdir -p site
head -c 1024 /dev/urandom > site/1k.bin
head -c 65536 /dev/urandom > site/64k.bin
head -c 1048576 /dev/urandom > site/1m.bin
echo ok > site/index.html
