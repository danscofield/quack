#!/usr/bin/env bash
# Usage: bench.sh <label> <ami> <client-a-public-ip> <client-b-public-ip>
# Phases (stats sampled every 10 s from a third host, stamped with the local clock):
#   idle0  60 s after boot
#   small  768 flows (384 per client) of /site/1k.bin for 300 s
#   idle1  60 s
#   large  64 flows (32 per client) of /site/1m.bin for 60 s
#   idle2  60 s
set -euo pipefail
label=$1 ami=$2 ca=$3 cb=$4
here=$(cd "$(dirname "$0")" && pwd); out=$here/results/$label; mkdir -p "$out"
SSH="ssh -o BatchMode=yes -o StrictHostKeyChecking=accept-new -i $HOME/.ssh/aws-newmbp.pem"
id=$(aws ec2 run-instances --image-id "$ami" --instance-type c7g.xlarge --subnet-id subnet-aed872f3 \
  --security-group-ids sg-0e74c649d050f3cf9 --tag-specifications "ResourceType=instance,Tags=[{Key=Name,Value=quack-heapmem-$label}]" \
  --query 'Instances[0].InstanceId' --output text)
echo "$id" > "$out/instance"; trap 'aws ec2 terminate-instances --instance-ids "$id" >/dev/null' EXIT
ip=$(aws ec2 describe-instances --instance-ids "$id" --query 'Reservations[0].Instances[0].PrivateIpAddress' --output text)
echo "[$label] server $id $ip"
for i in $(seq 1 60); do
  s=$(ssh -o BatchMode=yes xdev "/snap/bin/curl -s --http3-only -k -o /dev/null -w %{http_code} --max-time 3 https://$ip:8443/site/index.html" 2>/dev/null < /dev/null || true)
  [[ "$s" == 200 ]] && break; sleep 10
done
[[ "$s" == 200 ]] || { echo "server never answered"; exit 1; }
aws ec2 get-console-output --instance-id "$id" --latest --output text --query Output > "$out/console-boot.txt"
: > "$out/samples.jsonl"
sample() { # <phase>
  python3 -c "import time,sys,json,subprocess; t=time.time_ns()//1000; b=subprocess.run(['ssh','-o','BatchMode=yes','xdev','/snap/bin/curl -s --http3-only -k https://$ip:8443/_quack/stats'],capture_output=True,stdin=subprocess.DEVNULL).stdout; print(json.dumps({'t_us':t,'phase':sys.argv[1],'stats':json.loads(b or b'{}')}))" "$1" >> "$out/samples.jsonl"
}
sample_for() { # <phase> <seconds>
  local end=$(( $(date +%s) + $2 ))
  while [ "$(date +%s)" -lt "$end" ]; do sample "$1"; sleep 10; done
}
load() { # <phase> <file> <conns per client> <seconds>
  for c in "$ca" "$cb"; do
    $SSH "ubuntu@$c" "~/.cargo/bin/oha --http-version 3 --insecure -z ${4}s -c $3 --no-tui --output-format json https://$ip:8443/site/$2" > "$out/$1-oha-$c.json" < /dev/null &
  done
  sleep 5; sample_for "$1" $(( $4 - 5 )); wait
}
sample_for idle0 60
load small 1k.bin 384 300
sample_for idle1 60
load large 1m.bin 32 60
sample_for idle2 60
aws ec2 get-console-output --instance-id "$id" --latest --output text --query Output > "$out/console-after.txt"
echo "[$label] done, $(wc -l < "$out/samples.jsonl") samples"
