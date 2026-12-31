#!/usr/bin/env bash
# Compare poll mode and interrupt mode on real Graviton instances.
#
# For each instance type (default c7g.xlarge and t4g.xlarge) the script launches two
# images, one built with `[net] interrupts = "off"` (poll) and one with
# `[net] interrupts = "auto"` (interrupt), one instance at a time, and measures:
#   1. Idle wake-ups per second, summed over all cores, from two consecutive per-core
#      heartbeat lines on the console, with no connections and with one idle HTTP/3
#      connection held open from the client (ena-interrupts Req 16.3).
#   2. ICMP round-trip time p50 and p99 after an idle gap.
#   3. HTTP/3 time_connect and time_total p50 and p99 on fresh connections after an idle
#      gap (sequential requests spaced PROBE_INTERVAL apart).
#   4. HTTP/3 time_connect and time_total p50 and p99 under LOAD_CLIENTS concurrent clients.
# It then prints a poll-against-interrupt comparison table per instance type and checks
# the pass criteria from the design (Req 16.3, 16.4).
#
# The two images must differ only in `[net] interrupts` (build both from the same
# commit and quack.toml, then `cargo xtask ami` for each).
#
# Required environment variables:
#   AMI_POLL        AMI built with `[net] interrupts = "off"`.
#   AMI_INTERRUPT   AMI built with `[net] interrupts = "auto"`.
#   SUBNET_ID       Subnet in the same VPC as the test client.
#   SECURITY_GROUP  Security group allowing inbound UDP on QUACK_PORT and inbound ICMP
#                   echo request from the client.
#   CLIENT_HOST     SSH destination (user@host) of a Linux client in the same VPC. It needs
#                   an HTTP/3 curl (default `curl --http3-only`), ping, xargs, and timeout.
#
# Optional environment variables:
#   INSTANCE_TYPES    Space-separated list. Default "c7g.xlarge t4g.xlarge".
#   QUACK_PORT        UDP port the image listens on. Default 443.
#   REQUEST_PATH      Path to request. Default /.
#   EXPECTED_STATUS   Expected HTTP status. Default 200.
#   PROBE_COUNT       ICMP echoes and sequential HTTP/3 requests per set. Default 200.
#   PROBE_INTERVAL    Seconds between probes (the idle gap). Default 0.2.
#   LOAD_CLIENTS      Concurrent HTTP/3 clients for the loaded set. Default 16.
#   LOAD_REQUESTS     Requests in the loaded set. Default 200.
#   HEARTBEAT_SECS    Heartbeat period of the image. Default 10.
#   SKIP_LINES        Heartbeat lines per core skipped after a phase starts, because the
#                     console lags and may still show earlier lines. Default 2.
#   CONSOLE_TIMEOUT   Seconds to wait for the boot line and for each phase. Default 300.
#   HOLD_SECONDS      How long the idle connection is held. Default 180; it must cover
#                     (SKIP_LINES + 2) * HEARTBEAT_SECS plus the console lag.
#   BOOT_REGEX        ERE for the boot line. Same default as graviton-validate.sh.
#   WAKE_STAT_REGEX   ERE matching a heartbeat line; the first capture group is the core
#                     and the second the cumulative count of sleeps (each is one
#                     `wfi` and so one wake-up). Default matches
#                     "core N: polls ... sleeps M ..." in the appended irq suffix.
#   HTTP3_CURL        curl command for HTTP/3 requests, URL appended. Default
#                     'curl -sS --http3-only -k -o /dev/null'.
#   HOLD_CMD          Command that holds one idle HTTP/3 connection for HOLD_SECONDS, URL
#                     appended. Default: curl re-using one connection at 1 request per 30 s.
#   AWS_REGION / AWS_PROFILE  Passed through to the aws CLI as usual.
#
# Pass criteria (from the design; reported per instance type, they set the exit status):
#   - p50 ICMP round-trip time is lower in interrupt mode.
#   - loaded HTTP/3 time_total p99 in interrupt mode is at most 5% above poll mode.
#   - idle wake-ups per second with no connections drop by at least a factor of 10.
#
# Usage:
#   AMI_POLL=ami-... AMI_INTERRUPT=ami-... SUBNET_ID=subnet-... SECURITY_GROUP=sg-... \
#   CLIENT_HOST=ec2-user@10.0.1.20 scripts/irq-compare.sh
#
# Exit status: 0 when all measurements ran and the criteria hold, 1 otherwise, 2 on bad usage.
# The console only shows what the image prints; adjust WAKE_STAT_REGEX if the log format
# changes.
set -euo pipefail
INSTANCE_TYPES="${INSTANCE_TYPES:-c7g.xlarge t4g.xlarge}"
QUACK_PORT="${QUACK_PORT:-443}"
REQUEST_PATH="${REQUEST_PATH:-/}"
EXPECTED_STATUS="${EXPECTED_STATUS:-200}"
PROBE_COUNT="${PROBE_COUNT:-200}"
PROBE_INTERVAL="${PROBE_INTERVAL:-0.2}"
LOAD_CLIENTS="${LOAD_CLIENTS:-16}"
LOAD_REQUESTS="${LOAD_REQUESTS:-200}"
HEARTBEAT_SECS="${HEARTBEAT_SECS:-10}"
SKIP_LINES="${SKIP_LINES:-2}"
CONSOLE_TIMEOUT="${CONSOLE_TIMEOUT:-300}"
HOLD_SECONDS="${HOLD_SECONDS:-180}"
BOOT_REGEX="${BOOT_REGEX:-quack.*[0-9]+\.[0-9]+.*[0-9]+ ?(ms|s)}"
# Defaults that contain `}` or are long are kept in their own variables: inside
# `${VAR:-default}` the first `}` ends the expansion.
DEFAULT_WAKE_STAT_REGEX='core ([0-9]+): polls .* sleeps ([0-9]+)'
DEFAULT_HTTP3_CURL='curl -sS --http3-only -k -o /dev/null'
WAKE_STAT_REGEX="${WAKE_STAT_REGEX:-$DEFAULT_WAKE_STAT_REGEX}"
HTTP3_CURL="${HTTP3_CURL:-$DEFAULT_HTTP3_CURL}"
HOLD_CMD="${HOLD_CMD:-}"
WORK_DIR=""
INSTANCE_ID=""
FAILURES=0
log() { printf '[irq-compare] %s\n' "$*" >&2; }
fail() { log "FAIL: $*"; FAILURES=$((FAILURES + 1)); }
pass() { log "PASS: $*"; }
usage_error() {
  log "$*"
  log "see the header of $0 for required environment variables"
  exit 2
}
terminate() {
  if [[ -n "$INSTANCE_ID" ]]; then
    log "terminating $INSTANCE_ID"
    aws ec2 terminate-instances --instance-ids "$INSTANCE_ID" >/dev/null || true
    INSTANCE_ID=""
  fi
}
cleanup() {
  terminate
  [[ -n "$WORK_DIR" ]] && rm -rf "$WORK_DIR"
  return 0
}
trap cleanup EXIT
for var in AMI_POLL AMI_INTERRUPT SUBNET_ID SECURITY_GROUP CLIENT_HOST; do
  [[ -n "${!var:-}" ]] || usage_error "missing required variable $var"
done
for cmd in aws ssh awk sort; do
  command -v "$cmd" >/dev/null || usage_error "$cmd not found in PATH"
done
WORK_DIR="$(mktemp -d)"
# Results are files WORK_DIR/<instance type>.<mode>.<metric> holding one number.
put() { printf '%s\n' "$4" >"$WORK_DIR/$1.$2.$3"; }
get() { cat "$WORK_DIR/$1.$2.$3" 2>/dev/null || echo "n/a"; }
console_output() {
  aws ec2 get-console-output --instance-id "$INSTANCE_ID" --latest \
    --query Output --output text 2>/dev/null || true
}
# Print "<core> <count>" for every heartbeat line on the console, in order.
heartbeats() {
  console_output | sed -nE "s/.*${WAKE_STAT_REGEX}.*/\1 \2/p"
}
# Number of heartbeat lines seen so far for every core, as "core n" lines.
heartbeat_counts() {
  heartbeats | awk '{ n[$1]++ } END { for (c in n) print c, n[c] }' | sort -n
}
# nearest-rank percentile of the numbers on stdin: percentile <p>
percentile() {
  sort -g | awk -v p="$1" '{ v[NR] = $1 } END {
    if (NR == 0) { print "n/a"; exit }
    i = int((p * NR + 99) / 100); if (i < 1) i = 1; if (i > NR) i = NR
    printf "%.3f\n", v[i] }'
}
# --- Idle wake-ups per second ---------------------------------------------------
# idle_rate <type> <mode> <metric>: baseline the heartbeat count per core, wait until each
# core has SKIP_LINES + 2 new lines, then sum over cores of (count_b - count_a) / period,
# using the two lines after the skipped ones.
idle_rate() {
  local type="$1" mode="$2" metric="$3"
  local base lines cores rate=""
  base="$(heartbeat_counts)"
  cores="$(awk 'END { print NR }' <<<"$base")"
  if ((cores == 0)); then
    fail "$type $mode: no heartbeat lines on the console for $metric"
    put "$type" "$mode" "$metric" "n/a"
    return
  fi
  local deadline=$((SECONDS + CONSOLE_TIMEOUT))
  while ((SECONDS < deadline)); do
    lines="$(heartbeats)"
    rate="$(BASE="$base" awk -v skip="$SKIP_LINES" -v period="$HEARTBEAT_SECS" '
      BEGIN { n = split(ENVIRON["BASE"], b, "\n"); for (i = 1; i <= n; i++) { split(b[i], f, " "); n0[f[1]] = f[2] } }
      { seen[$1]++; if (seen[$1] == n0[$1] + skip + 1) first[$1] = $2
        if (seen[$1] == n0[$1] + skip + 2) { last[$1] = $2; done++ } }
      END { nc = 0; for (c in n0) nc++
            if (done < nc) exit 1
            s = 0; for (c in last) s += (last[c] - first[c]) / period
            printf "%.1f\n", s }' <<<"$lines")" && break
    rate=""
    sleep 10
  done
  if [[ -z "$rate" ]]; then
    fail "$type $mode: timed out waiting for heartbeat lines for $metric"
    rate="n/a"
  fi
  put "$type" "$mode" "$metric" "$rate"
}
# --- Client-side probes ---------------------------------------------------------
# Run a script on the client over ssh. The script is passed on stdin, so quoting stays
# simple; variables in the here-documents below expand locally.
client() {
  ssh -o BatchMode=yes -o ConnectTimeout=10 "$CLIENT_HOST" bash -s
}
# icmp_set <type> <mode>
icmp_set() {
  local type="$1" mode="$2" times
  times="$(client <<<"ping -c $PROBE_COUNT -i $PROBE_INTERVAL $PRIVATE_IP" 2>&1 \
    | sed -nE 's/.*time[=<]([0-9.]+) ?ms.*/\1/p' || true)"
  if [[ -z "$times" ]]; then
    fail "$type $mode: no ICMP replies (does the security group allow ICMP echo?)"
  fi
  put "$type" "$mode" icmp_p50 "$(percentile 50 <<<"$times")"
  put "$type" "$mode" icmp_p99 "$(percentile 99 <<<"$times")"
}
# record_http3 <type> <mode> <prefix>: read "connect total code" lines (seconds) on stdin.
record_http3() {
  local type="$1" mode="$2" prefix="$3" rows ok total
  rows="$(cat)"
  total="$(awk 'NF == 3' <<<"$rows" | awk 'END { print NR }')"
  ok="$(awk -v s="$EXPECTED_STATUS" 'NF == 3 && $3 == s' <<<"$rows" | awk 'END { print NR }')"
  if ((ok == 0)); then
    fail "$type $mode: no HTTP/3 response with status $EXPECTED_STATUS ($prefix)"
  elif ((ok < total)); then
    log "WARN: $type $mode $prefix: only $ok/$total responses had status $EXPECTED_STATUS"
  fi
  local col name
  for col in 1:connect 2:total; do
    name="${col#*:}"
    put "$type" "$mode" "${prefix}_${name}_p50" "$(awk -v s="$EXPECTED_STATUS" -v c="${col%%:*}" \
      'NF == 3 && $3 == s { printf "%.3f\n", $c * 1000 }' <<<"$rows" | percentile 50)"
    put "$type" "$mode" "${prefix}_${name}_p99" "$(awk -v s="$EXPECTED_STATUS" -v c="${col%%:*}" \
      'NF == 3 && $3 == s { printf "%.3f\n", $c * 1000 }' <<<"$rows" | percentile 99)"
  done
}
URL_FMT='%{time_connect} %{time_total} %{http_code}\n'
# http3_idle_set <type> <mode>: sequential fresh connections spaced PROBE_INTERVAL apart.
http3_idle_set() {
  local type="$1" mode="$2"
  client <<EOF 2>&1 | record_http3 "$type" "$mode" h3idle
for i in \$(seq $PROBE_COUNT); do
  $HTTP3_CURL -w '$URL_FMT' 'https://${PRIVATE_IP}:${QUACK_PORT}${REQUEST_PATH}' || true
  sleep $PROBE_INTERVAL
done
EOF
}
# http3_loaded_set <type> <mode>: LOAD_CLIENTS concurrent clients, no spacing.
http3_loaded_set() {
  local type="$1" mode="$2"
  client <<EOF 2>&1 | record_http3 "$type" "$mode" h3load
seq $LOAD_REQUESTS | xargs -P $LOAD_CLIENTS -I{} \
  $HTTP3_CURL -w '$URL_FMT' 'https://${PRIVATE_IP}:${QUACK_PORT}${REQUEST_PATH}' || true
EOF
}
# --- One instance ---------------------------------------------------------------
# measure <type> <mode> <ami>
measure() {
  local type="$1" mode="$2" ami="$3"
  log "=== $type, $mode mode ($ami) ==="
  INSTANCE_ID="$(aws ec2 run-instances \
    --image-id "$ami" \
    --instance-type "$type" \
    --subnet-id "$SUBNET_ID" \
    --security-group-ids "$SECURITY_GROUP" \
    --count 1 \
    --tag-specifications 'ResourceType=instance,Tags=[{Key=Name,Value=quack-irq-compare}]' \
    --query 'Instances[0].InstanceId' --output text)"
  log "instance $INSTANCE_ID"
  aws ec2 wait instance-running --instance-ids "$INSTANCE_ID"
  PRIVATE_IP="$(aws ec2 describe-instances --instance-ids "$INSTANCE_ID" \
    --query 'Reservations[0].Instances[0].PrivateIpAddress' --output text)"
  log "private IP $PRIVATE_IP; waiting up to ${CONSOLE_TIMEOUT}s for the boot line"
  local deadline=$((SECONDS + CONSOLE_TIMEOUT)) console=""
  while ((SECONDS < deadline)); do
    console="$(console_output)"
    grep -Eiq -- "$BOOT_REGEX" <<<"$console" && break
    sleep 10
  done
  if ! grep -Eiq -- "$BOOT_REGEX" <<<"$console"; then
    fail "$type $mode: boot line not found on console"
    terminate
    return
  fi
  # Phase 1: no connections. Nothing has talked to the instance yet.
  idle_rate "$type" "$mode" idle_wakes_none
  # Phase 2: one idle HTTP/3 connection held open from the client.
  local hold="$HOLD_CMD" url="https://${PRIVATE_IP}:${QUACK_PORT}${REQUEST_PATH}" hold_pid
  if [[ -z "$hold" ]]; then
    # One connection, re-used for a request every 30 s (curl --rate with a URL range).
    hold="timeout $HOLD_SECONDS $HTTP3_CURL --rate 1/30s '${url}?[1-$((HOLD_SECONDS / 30 + 1))]'"
  else
    hold="timeout $HOLD_SECONDS $hold '$url'"
  fi
  client <<<"$hold" >/dev/null 2>&1 &
  hold_pid=$!
  sleep 5
  idle_rate "$type" "$mode" idle_wakes_conn
  kill "$hold_pid" 2>/dev/null || true
  wait "$hold_pid" 2>/dev/null || true
  # Phase 3: latency after an idle gap, then under load.
  log "ICMP, $PROBE_COUNT echoes at ${PROBE_INTERVAL}s"
  icmp_set "$type" "$mode"
  log "HTTP/3, $PROBE_COUNT fresh connections at ${PROBE_INTERVAL}s"
  http3_idle_set "$type" "$mode"
  log "HTTP/3, $LOAD_REQUESTS requests with $LOAD_CLIENTS concurrent clients"
  http3_loaded_set "$type" "$mode"
  terminate
}
# --- Report ---------------------------------------------------------------------
# row <type> <label> <metric>: poll value, interrupt value, and the interrupt/poll ratio.
row() {
  local type="$1" label="$2" metric="$3" a b
  a="$(get "$type" poll "$metric")"
  b="$(get "$type" interrupt "$metric")"
  awk -v l="$label" -v a="$a" -v b="$b" 'BEGIN {
    r = (a ~ /^[0-9.]+$/ && b ~ /^[0-9.]+$/ && a > 0) ? sprintf("%.2fx", b / a) : "n/a"
    printf "%-34s %12s %12s %9s\n", l, a, b, r }'
}
report() {
  local type="$1"
  printf '\n%s\n' "Instance type: $type"
  printf '%-34s %12s %12s %9s\n' "metric" "poll" "interrupt" "int/poll"
  row "$type" "idle wake-ups/s, no connections" idle_wakes_none
  row "$type" "idle wake-ups/s, 1 idle conn" idle_wakes_conn
  row "$type" "ICMP RTT p50 (ms)" icmp_p50
  row "$type" "ICMP RTT p99 (ms)" icmp_p99
  row "$type" "H3 idle time_connect p50 (ms)" h3idle_connect_p50
  row "$type" "H3 idle time_connect p99 (ms)" h3idle_connect_p99
  row "$type" "H3 idle time_total p50 (ms)" h3idle_total_p50
  row "$type" "H3 idle time_total p99 (ms)" h3idle_total_p99
  row "$type" "H3 x${LOAD_CLIENTS} time_connect p50 (ms)" h3load_connect_p50
  row "$type" "H3 x${LOAD_CLIENTS} time_connect p99 (ms)" h3load_connect_p99
  row "$type" "H3 x${LOAD_CLIENTS} time_total p50 (ms)" h3load_total_p50
  row "$type" "H3 x${LOAD_CLIENTS} time_total p99 (ms)" h3load_total_p99
}
# criteria <type>: the design's pass criteria. Missing data counts as a failure.
criteria() {
  local type="$1" pa pb la lb wa wb
  pa="$(get "$type" poll icmp_p50)"
  pb="$(get "$type" interrupt icmp_p50)"
  if awk -v a="$pa" -v b="$pb" 'BEGIN { exit !(a ~ /^[0-9.]+$/ && b ~ /^[0-9.]+$/ && b < a) }'; then
    pass "$type: p50 ICMP RTT improves in interrupt mode ($pa -> $pb ms)"
  else
    fail "$type: p50 ICMP RTT did not improve in interrupt mode ($pa -> $pb ms)"
  fi
  la="$(get "$type" poll h3load_total_p99)"
  lb="$(get "$type" interrupt h3load_total_p99)"
  if awk -v a="$la" -v b="$lb" 'BEGIN { exit !(a ~ /^[0-9.]+$/ && b ~ /^[0-9.]+$/ && b <= a * 1.05) }'; then
    pass "$type: loaded p99 within 5% of poll mode ($la -> $lb ms)"
  else
    fail "$type: loaded p99 regressed by more than 5% or is missing ($la -> $lb ms)"
  fi
  wa="$(get "$type" poll idle_wakes_none)"
  wb="$(get "$type" interrupt idle_wakes_none)"
  if awk -v a="$wa" -v b="$wb" 'BEGIN { exit !(a ~ /^[0-9.]+$/ && b ~ /^[0-9.]+$/ && b * 10 <= a) }'; then
    pass "$type: idle wake-ups drop at least 10x ($wa -> $wb per second)"
  else
    fail "$type: idle wake-ups did not drop 10x ($wa -> $wb per second)"
  fi
}
for type in $INSTANCE_TYPES; do
  measure "$type" poll "$AMI_POLL"
  measure "$type" interrupt "$AMI_INTERRUPT"
done
for type in $INSTANCE_TYPES; do
  report "$type"
done
printf '\n'
for type in $INSTANCE_TYPES; do
  criteria "$type"
done
if ((FAILURES > 0)); then
  log "$FAILURES check(s) failed"
  exit 1
fi
log "all checks passed"
