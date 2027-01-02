#!/usr/bin/env bash
# Usage: bench.sh <ami> <client-a-public-ip> <client-b-public-ip>
# Allocation profile: same instance type, load steps and flow counts as c7g-per-core, but the
# kernel is built with the heap-stats feature so /_quack/stats carries the per-core
# core<N>_heap_alloc_o<k>, core<N>_heap_free_o<k> and core<N>_heap_alloc_sz<bucket> counters.
# Build the AMI first (separate step, not run by this script):
#   . scripts/cross-env.sh && QUACK_KERNEL_FEATURES=heap-stats cargo xtask build --config bench/2026-12-31-c7g-zero-copy/quack.toml && cargo xtask package && cargo xtask ami --name <name>
# Analyze with: python3 analyze_profile.py
# For each step, load the server with 1 KiB requests from one or both clients for 30 s,
# record each client's UDP source ports (ss), and /_quack/stats (with per-core counters)
# before and after, stamped with the local wall clock in microseconds.
set -euo pipefail
ami=$1 ca=$2 cb=$3
here=$(cd "$(dirname "$0")" && pwd); out=$here/results; mkdir -p "$out"
SSH="ssh -o BatchMode=yes -i $HOME/.ssh/aws-newmbp.pem"
id=$(aws ec2 run-instances --image-id "$ami" --instance-type c7g.xlarge --subnet-id subnet-aed872f3 \
  --security-group-ids sg-0e74c649d050f3cf9 --tag-specifications 'ResourceType=instance,Tags=[{Key=Name,Value=quack-heap-profile}]' \
  --query 'Instances[0].InstanceId' --output text)
echo "$id" > "$out/instance"; trap 'aws ec2 terminate-instances --instance-ids "$id" >/dev/null' EXIT
ip=$(aws ec2 describe-instances --instance-ids "$id" --query 'Reservations[0].Instances[0].PrivateIpAddress' --output text)
for c in "$ca" "$cb"; do aws ec2 describe-instances --filters Name=ip-address,Values=$c --query 'Reservations[0].Instances[0].PrivateIpAddress' --output text; done > "$out/client-private-ips"
echo "server $id $ip"; echo "$ip" > "$out/server-ip"
url=https://$ip:8443/site/1k.bin
for i in $(seq 1 60); do
  s=$(ssh -o BatchMode=yes xdev "/snap/bin/curl -s --http3-only -k -o /dev/null -w %{http_code} --max-time 3 https://$ip:8443/site/index.html" 2>/dev/null || true)
  [[ "$s" == 200 ]] && break; sleep 10
done
[[ "$s" == 200 ]] || { echo "server never answered"; exit 1; }
aws ec2 get-console-output --instance-id "$id" --latest --output text --query Output > "$out/console-boot.txt"
$SSH "ubuntu@$ca" "~/.cargo/bin/oha --http-version 3 --insecure -z 5s -c 16 --no-tui --output-format quiet $url"
# Stats from a third host, wrapped with the local time so deltas have an exact wall time.
snap() { python3 -c "import time,sys,json,subprocess; t=time.time_ns()//1000; b=subprocess.run(['ssh','-o','BatchMode=yes','xdev','/snap/bin/curl -s --http3-only -k https://$ip:8443/_quack/stats'],capture_output=True).stdout; a=time.time_ns()//1000; json.dump({'t_us':(t+a)//2,'stats':json.loads(b)},open(sys.argv[1],'w'))" "$1"; }
run() { # <client> <conns> <file prefix>
  $SSH "ubuntu@$1" "(~/.cargo/bin/oha --http-version 3 --insecure -z 30s -c $2 --no-tui --output-format json $url > /tmp/oha.json &); sleep 8; ss -u -a -n -p | grep oha | awk '{print \$4}' | sed 's/.*://' | sort -n > /tmp/ports.txt; sleep 26; cat /tmp/ports.txt" > "$3-ports.txt"
  $SSH "ubuntu@$1" "cat /tmp/oha.json" > "$3-oha.json"
}
for step in "16 1 16" "128 1 128" "512 2 256" "768 2 384"; do
  set -- $step; flows=$1 nclients=$2 per=$3
  # Let the previous step's connections close before the baseline heartbeat.
  sleep 35
  snap "$out/f$flows-stats-before.json"
  run "$ca" "$per" "$out/f$flows-a" &
  if [[ $nclients == 2 ]]; then run "$cb" "$per" "$out/f$flows-b" & fi
  wait
  snap "$out/f$flows-stats-after.json"
  echo "flows $flows done"
done
