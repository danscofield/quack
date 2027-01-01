#!/usr/bin/env bash
# Usage: bench.sh <label> <ami>. Writes /tmp/quack-perf/results/<label>/.
set -euo pipefail
label=$1 ami=$2
out=$(dirname "$0")/results/$label; mkdir -p "$out"
LG="ubuntu@44.251.217.57"; SSH="ssh -o BatchMode=yes -i $HOME/.ssh/aws-newmbp.pem"
id=$(aws ec2 run-instances --image-id "$ami" --instance-type c7g.xlarge --subnet-id subnet-aed872f3 \
  --security-group-ids sg-0e74c649d050f3cf9 --tag-specifications "ResourceType=instance,Tags=[{Key=Name,Value=quack-perf-$label}]" \
  --query 'Instances[0].InstanceId' --output text)
echo "$id" > "$out/instance"; trap 'aws ec2 terminate-instances --instance-ids "$id" >/dev/null' EXIT
ip=$(aws ec2 describe-instances --instance-ids "$id" --query 'Reservations[0].Instances[0].PrivateIpAddress' --output text)
echo "[$label] $id $ip"
# Wait until the server answers HTTP/3.
for i in $(seq 1 60); do
  s=$(ssh -o BatchMode=yes xdev "/snap/bin/curl -s --http3-only -k -o /dev/null -w %{http_code} --max-time 3 https://$ip:8443/site/index.html" 2>/dev/null || true)
  [[ "$s" == 200 ]] && break; sleep 10
done
[[ "$s" == 200 ]] || { echo "[$label] server never answered"; exit 1; }
stats() { ssh -o BatchMode=yes xdev "/snap/bin/curl -s --http3-only -k https://$ip:8443/_quack/stats" > "$out/stats-$1.json"; }
# Warm up (first requests pay for handshakes and cold caches).
$SSH $LG "~/.cargo/bin/oha --http-version 3 --insecure -z 5s -c 16 --no-tui --output-format quiet https://$ip:8443/site/64k.bin" || true
for size in 1k 64k 1m; do
  stats "before-$size"
  for c in 1 16 64; do
    $SSH $LG "~/.cargo/bin/oha --http-version 3 --insecure -z 20s -c $c --no-tui --output-format json https://$ip:8443/site/$size.bin" > "$out/oha-$size-c$c.json"
    echo "[$label] $size c=$c done"
  done
  stats "after-$size"
done
aws ec2 get-console-output --instance-id "$id" --latest --output text --query Output > "$out/console.txt" || true
