#!/usr/bin/env bash
# Usage: bench.sh <ami> <client-ip>... Two (or more) oha clients load one server with the
# 1 KiB file at the same time. Records, per cell: each client's oha report and mpstat, and
# /_quack/stats before and after.
set -euo pipefail
ami=$1; shift; clients=("$@")
here=$(cd "$(dirname "$0")" && pwd); out=$here/results; mkdir -p "$out"
SSH="ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new -i $HOME/.ssh/aws-newmbp.pem"
id=$(aws ec2 run-instances --image-id "$ami" --instance-type c7g.xlarge --subnet-id subnet-aed872f3 \
  --security-group-ids sg-0e74c649d050f3cf9 --tag-specifications 'ResourceType=instance,Tags=[{Key=Name,Value=quack-perf-scale}]' \
  --query 'Instances[0].InstanceId' --output text)
echo "$id" > "$out/instance"; trap 'aws ec2 terminate-instances --instance-ids "$id" >/dev/null' EXIT
ip=$(aws ec2 describe-instances --instance-ids "$id" --query 'Reservations[0].Instances[0].PrivateIpAddress' --output text)
echo "server $id $ip"
url=https://$ip:8443/site/1k.bin
for i in $(seq 1 60); do
  s=$($SSH "ubuntu@${clients[0]}" "~/.cargo/bin/oha --http-version 3 --insecure -n 1 --no-tui --output-format json $url | jq -r '.statusCodeDistribution[\"200\"] // 0'" 2>/dev/null || true)
  [[ "$s" == 1 ]] && break; sleep 10
done
[[ "$s" == 1 ]] || { echo "server never answered"; exit 1; }
# Stats come from a third host so they don't count against either client.
stats() { ssh -o BatchMode=yes xdev "/snap/bin/curl -s --http3-only -k https://$ip:8443/_quack/stats" > "$out/stats-$1.json"; }
# Warm up from every client.
for c in "${clients[@]}"; do $SSH "ubuntu@$c" "~/.cargo/bin/oha --http-version 3 --insecure -z 5s -c 16 --no-tui --output-format quiet $url" & done; wait
for conns in 16 64 128; do
  for n in 1 2; do
    cell="c$conns-x$n"
    stats "before-$cell"
    pids=()
    for k in $(seq 0 $((n - 1))); do
      c=${clients[$k]}
      $SSH "ubuntu@$c" "mpstat -P ALL 1 20 > /tmp/mpstat.txt & ~/.cargo/bin/oha --http-version 3 --insecure -z 20s -c $conns --no-tui --output-format json $url; wait" > "$out/oha-$cell-client$k.json" &
      pids+=($!)
    done
    wait "${pids[@]}"
    for k in $(seq 0 $((n - 1))); do $SSH "ubuntu@${clients[$k]}" "cat /tmp/mpstat.txt" > "$out/mpstat-$cell-client$k.txt"; done
    stats "after-$cell"
    echo "$cell done"
  done
done
aws ec2 get-console-output --instance-id "$id" --latest --output text --query Output > "$out/console.txt" || true
