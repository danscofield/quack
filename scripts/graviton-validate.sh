#!/usr/bin/env bash
# Validate a QUACK AMI on a real Graviton instance.
#
# Steps:
#   1. Launch an instance from the registered AMI.
#   2. Fetch the serial console output and check the boot line (Req 1.1, 1.4)
#      and ENA bring-up (Req 4.5).
#   3. From a test client host in the same VPC, send HTTP/3 requests over many
#      source ports and check the responses (Req 1.1).
#   3b. When TCP_CHECKS=1, send HTTP/2 and HTTP/1.1 requests over TCP and check
#      the protocol version, status, and Alt-Svc header (tcp-alt-svc Req 9.4).
#   4. Check that received flows were spread across queues (Req 5.8).
#   5. Terminate the instance (unless KEEP_INSTANCE=1).
#
# Required environment variables:
#   AMI_ID          AMI produced by `cargo xtask ami`.
#   SUBNET_ID       Subnet in the same VPC as the test client.
#   SECURITY_GROUP  Security group allowing inbound UDP on QUACK_PORT from the client,
#                   and inbound TCP on TCP_PORT when TCP_CHECKS=1 (see below).
#   CLIENT_HOST     SSH destination (user@host) of a client in the same VPC.
#                   It needs an HTTP/3 client (default: `curl --http3-only`).
#
# Optional environment variables:
#   INSTANCE_TYPE     Default c7g.xlarge (4 vCPU, so multiple queue pairs).
#   QUACK_PORT        UDP port the image listens on. Default 443.
#   REQUEST_PATH      Path to request. Default /.
#   EXPECTED_STATUS   Expected HTTP status. Default 200.
#   REQUEST_COUNT     Number of client requests (one connection each). Default 64.
#   MIN_ACTIVE_QUEUES Minimum queues that must show received frames. Default 2.
#   CONSOLE_TIMEOUT   Seconds to wait for the boot line. Default 300.
#   BOOT_REGEX        ERE for the boot line. Default 'quack.*(v|version )?[0-9]+\.[0-9]+.*[0-9]+(\.[0-9]+)? ?(ms|s)'
#   ENA_REGEX         ERE for the ENA queue-created line. Default 'ena.*queue'
#   QUEUE_STAT_REGEX  ERE matching per-queue rx counter lines on the console;
#                     the first capture group must be the queue index and the
#                     second the rx frame count. Matched against lowercased
#                     console text. Default matches the per-core heartbeat that
#                     each core logs every 10 s ("core N: polls ... qN rx M ...").
#   CLIENT_CMD        Command run on the client per request, with the URL
#                     appended. Default 'curl -sS --http3-only -k -o /dev/null -w %{http_code}'
#   AWS_REGION / AWS_PROFILE  Passed through to the aws CLI as usual.
#   KEEP_INSTANCE     Set to 1 to leave the instance running.
#   EXPECT_IRQ_MODE   interrupt|poll|any. Default any (no check). Checks the console line
#                     `irq: mode <mode> ...` (ena-interrupts Req 16.1, 16.2) and the first
#                     per-core attach line `irq: core N <mode> ...` of every core. With
#                     `interrupt`, the mode line must say interrupt, and every queue that
#                     received frames must report a nonzero wake count in its heartbeat
#                     line (suffix `; irq <mode> wakes W spurious S rearms R/RACE spin H/M
#                     sleeps Z wd D`; W is the interrupt count) (Req 16.4). With `poll`,
#                     the mode line must say poll.
#   TCP_CHECKS        Default 1. Set to 0 to skip the TCP checks. When 1, the client sends
#                     one HTTP/2 and one HTTP/1.1 request over TLS/TCP and checks the
#                     protocol version, the status (EXPECTED_STATUS), and the Alt-Svc
#                     header. The image must be built with `[tcp] enabled = true`.
#                     The client needs curl with --http2 and --http1.1 (any curl).
#   TCP_PORT          TCP port of the image. Default QUACK_PORT (the `[tcp] port` default).
#   ALT_SVC_REGEX     ERE the Alt-Svc header value must match. Default
#                     'h3=":<QUACK_PORT>"; ?ma=[0-9]+'.
#
# Security group: the SECURITY_GROUP needs two inbound rules from the client:
#   - UDP on QUACK_PORT (QUIC, HTTP/3)
#   - TCP on TCP_PORT (HTTP/1.1 and HTTP/2 over TLS), when TCP_CHECKS=1
# For example: aws ec2 authorize-security-group-ingress --group-id sg-... \
#   --protocol tcp --port 443 --source-group <client security group>
#
# Usage:
#   AMI_ID=ami-... SUBNET_ID=subnet-... SECURITY_GROUP=sg-... \
#   CLIENT_HOST=ec2-user@10.0.1.20 scripts/graviton-validate.sh
#
# Exit status: 0 when all checks pass, 1 on a failed check, 2 on bad usage.
# The console only shows what the image prints; adjust the *_REGEX variables
# if the log format changes.

set -euo pipefail

INSTANCE_TYPE="${INSTANCE_TYPE:-c7g.xlarge}"
QUACK_PORT="${QUACK_PORT:-443}"
REQUEST_PATH="${REQUEST_PATH:-/}"
EXPECTED_STATUS="${EXPECTED_STATUS:-200}"
REQUEST_COUNT="${REQUEST_COUNT:-64}"
MIN_ACTIVE_QUEUES="${MIN_ACTIVE_QUEUES:-2}"
CONSOLE_TIMEOUT="${CONSOLE_TIMEOUT:-300}"
BOOT_REGEX="${BOOT_REGEX:-quack.*[0-9]+\.[0-9]+.*[0-9]+ ?(ms|s)}"
ENA_REGEX="${ENA_REGEX:-ena.*queue}"
# Defaults that contain `}` are kept in their own variables: inside `${VAR:-default}` the
# first `}` ends the expansion, so a literal `}` would be appended to the value.
DEFAULT_QUEUE_STAT_REGEX='core [0-9]+: polls .* q([0-9]+) rx ([0-9]+)'
DEFAULT_CLIENT_CMD='curl -sS --http3-only -k -o /dev/null -w %{http_code}'
QUEUE_STAT_REGEX="${QUEUE_STAT_REGEX:-$DEFAULT_QUEUE_STAT_REGEX}"
CLIENT_CMD="${CLIENT_CMD:-$DEFAULT_CLIENT_CMD}"
KEEP_INSTANCE="${KEEP_INSTANCE:-0}"
EXPECT_IRQ_MODE="${EXPECT_IRQ_MODE:-any}"
TCP_CHECKS="${TCP_CHECKS:-1}"
TCP_PORT="${TCP_PORT:-$QUACK_PORT}"
ALT_SVC_REGEX="${ALT_SVC_REGEX:-h3=\":${QUACK_PORT}\"; ?ma=[0-9]+}"

INSTANCE_ID=""
FAILURES=0

log() { printf '[graviton-validate] %s\n' "$*" >&2; }
fail() { log "FAIL: $*"; FAILURES=$((FAILURES + 1)); }
pass() { log "PASS: $*"; }

usage_error() {
  log "$*"
  log "see the header of $0 for required environment variables"
  exit 2
}

cleanup() {
  if [[ -n "$INSTANCE_ID" && "$KEEP_INSTANCE" != "1" ]]; then
    log "terminating $INSTANCE_ID"
    aws ec2 terminate-instances --instance-ids "$INSTANCE_ID" >/dev/null || true
  fi
}
trap cleanup EXIT

case "$EXPECT_IRQ_MODE" in
  interrupt | poll | any) ;;
  *) usage_error "EXPECT_IRQ_MODE must be interrupt, poll or any (got '$EXPECT_IRQ_MODE')" ;;
esac
for var in AMI_ID SUBNET_ID SECURITY_GROUP CLIENT_HOST; do
  [[ -n "${!var:-}" ]] || usage_error "missing required variable $var"
done
for cmd in aws ssh; do
  command -v "$cmd" >/dev/null || usage_error "$cmd not found in PATH"
done

console_output() {
  aws ec2 get-console-output --instance-id "$INSTANCE_ID" --latest \
    --query Output --output text 2>/dev/null || true
}

# --- 1. Launch -------------------------------------------------------------
log "launching $INSTANCE_TYPE from $AMI_ID"
INSTANCE_ID="$(aws ec2 run-instances \
  --image-id "$AMI_ID" \
  --instance-type "$INSTANCE_TYPE" \
  --subnet-id "$SUBNET_ID" \
  --security-group-ids "$SECURITY_GROUP" \
  --count 1 \
  --tag-specifications 'ResourceType=instance,Tags=[{Key=Name,Value=quack-validate}]' \
  --query 'Instances[0].InstanceId' --output text)"
log "instance $INSTANCE_ID"
aws ec2 wait instance-running --instance-ids "$INSTANCE_ID"

PRIVATE_IP="$(aws ec2 describe-instances --instance-ids "$INSTANCE_ID" \
  --query 'Reservations[0].Instances[0].PrivateIpAddress' --output text)"
log "private IP $PRIVATE_IP"

# --- 2. Console: boot line and ENA bring-up ------------------------------------
log "waiting up to ${CONSOLE_TIMEOUT}s for the boot line"
CONSOLE=""
deadline=$((SECONDS + CONSOLE_TIMEOUT))
while ((SECONDS < deadline)); do
  CONSOLE="$(console_output)"
  if grep -Eiq -- "$BOOT_REGEX" <<<"$CONSOLE"; then
    break
  fi
  sleep 10
done

if grep -Eiq -- "$BOOT_REGEX" <<<"$CONSOLE"; then
  pass "boot line with image version and elapsed time (Req 1.1, 1.4)"
else
  fail "boot line not found on console (Req 1.1, 1.4)"
fi

if grep -Eiq -- "$ENA_REGEX" <<<"$CONSOLE"; then
  pass "ENA IO queues created (Req 4.5)"
else
  fail "no ENA queue line on console (Req 4.5)"
fi

# --- 3. HTTP/3 from a client in the same VPC ---------------------------------
log "sending $REQUEST_COUNT HTTP/3 requests from $CLIENT_HOST"
ok=0
shown=0
for ((i = 0; i < REQUEST_COUNT; i++)); do
  # The status is the last line of output; anything before it is the client's (or ssh's)
  # error text, which is logged for the first few unexpected results.
  # shellcheck disable=SC2029  # expansion on the client side is intended
  out="$(ssh -o BatchMode=yes -o ConnectTimeout=10 "$CLIENT_HOST" \
    "$CLIENT_CMD" "'https://${PRIVATE_IP}:${QUACK_PORT}${REQUEST_PATH}'" 2>&1 || true)"
  status="${out##*$'\n'}"
  if [[ "$status" == "$EXPECTED_STATUS" ]]; then
    ok=$((ok + 1))
  elif ((shown < 5)); then
    log "request $i: expected $EXPECTED_STATUS, got: ${out//$'\n'/ | }"
    shown=$((shown + 1))
  fi
done
if ((ok == REQUEST_COUNT)); then
  pass "$ok/$REQUEST_COUNT HTTP/3 responses had status $EXPECTED_STATUS"
else
  fail "only $ok/$REQUEST_COUNT HTTP/3 responses had status $EXPECTED_STATUS"
fi

# --- 3b. HTTP/2 and HTTP/1.1 over TCP (tcp-alt-svc Req 9.4) ---------------------
# Each request checks the negotiated protocol version, the status, and the Alt-Svc header.
# The client's curl prints the response headers (-D -) and then a final line
# "<http_version> <http_code>" from -w.
tcp_check() {
  local flag="$1" want_version="$2" label="$3"
  local out last version status
  # shellcheck disable=SC2029  # expansion on the client side is intended
  out="$(ssh -o BatchMode=yes -o ConnectTimeout=10 "$CLIENT_HOST" \
    "curl -sS -k $flag -o /dev/null -D - -w '\n%{http_version} %{http_code}\n'" \
    "'https://${PRIVATE_IP}:${TCP_PORT}${REQUEST_PATH}'" 2>&1 || true)"
  out="${out//$'\r'/}"
  last="$(grep -v '^$' <<<"$out" | tail -n 1 || true)"
  version="${last%% *}"
  status="${last##* }"
  if [[ "$version" != "$want_version" ]]; then
    fail "$label: expected protocol version $want_version, got: ${out//$'\n'/ | }"
  elif [[ "$status" != "$EXPECTED_STATUS" ]]; then
    fail "$label: expected status $EXPECTED_STATUS, got: ${out//$'\n'/ | }"
  elif ! grep -Eiq -- "^alt-svc:.*${ALT_SVC_REGEX}" <<<"$out"; then
    fail "$label: no Alt-Svc header matching '$ALT_SVC_REGEX': ${out//$'\n'/ | }"
  else
    pass "$label: HTTP/$version status $status with Alt-Svc (Req 9.4)"
  fi
}

if [[ "$TCP_CHECKS" == "1" ]]; then
  log "sending HTTP/2 and HTTP/1.1 requests over TCP port $TCP_PORT from $CLIENT_HOST"
  tcp_check --http2 2 "HTTP/2 over TCP"
  tcp_check --http1.1 1.1 "HTTP/1.1 over TCP"
fi

# --- 4. RSS distribution (Req 5.8) ---------------------------------------------
# The console is refreshed with a delay, so poll briefly for per-queue counters.
active=0
for _ in 1 2 3 4 5 6; do
  CONSOLE="$(console_output)"
  active="$(tr '[:upper:]' '[:lower:]' <<<"$CONSOLE" \
    | sed -nE "s/.*$QUEUE_STAT_REGEX.*/\1 \2/p" \
    | awk '$2 > 0 { q[$1] = 1 } END { n = 0; for (k in q) n++; print n }')"
  ((active >= MIN_ACTIVE_QUEUES)) && break
  sleep 20
done
if ((active >= MIN_ACTIVE_QUEUES)); then
  pass "$active queues received frames (Req 5.8)"
else
  fail "$active queues received frames, expected at least $MIN_ACTIVE_QUEUES (Req 5.8)"
fi

# --- 5. Interrupt mode (ena-interrupts Req 16.1, 16.2, 16.4) --------------------
if [[ "$EXPECT_IRQ_MODE" != "any" ]]; then
  LOWER="$(tr '[:upper:]' '[:lower:]' <<<"$CONSOLE")"
  # The kernel logs "irq: mode interrupt" or "irq: mode poll (<reason>)".
  mode_line="$(grep -E 'irq: mode ' <<<"$LOWER" | head -n 1 || true)"
  mode="$(sed -nE 's/.*irq: mode ([a-z]+).*/\1/p' <<<"$mode_line")"
  if [[ -z "$mode" ]]; then
    fail "no 'irq: mode' line on console (Req 16.1)"
  elif [[ "$mode" != "$EXPECT_IRQ_MODE" ]]; then
    fail "irq mode is '$mode', expected '$EXPECT_IRQ_MODE': $mode_line (Req 16.1)"
  else
    pass "irq mode is $mode (Req 16.1)"
  fi
  # The global mode line is printed before the per-core attach, which can still put a core
  # in poll mode (for example "irq: core 2 poll (self-test failed)"). Check the first attach
  # line of every core; later lines for the same core are run-time demotions.
  core_modes="$(grep -oE 'irq: core [0-9]+ (interrupt|poll)( \([^)]*\))?' <<<"$LOWER" \
    | awk '{ c = $3; if (!(c in seen)) { seen[c] = 1; m = $4; r = $0; sub(/^irq: core [0-9]+ [a-z]+ ?/, "", r); print c, m, r } }' || true)"
  if [[ -z "$core_modes" ]]; then
    fail "no per-core 'irq: core N interrupt|poll' lines on console (Req 12.2)"
  else
    wrong="$(awk -v want="$EXPECT_IRQ_MODE" '$2 != want { printf "core%s(%s %s) ", $1, $2, substr($0, index($0, $3)) }' <<<"$core_modes")"
    ncores="$(wc -l <<<"$core_modes" | tr -d ' ')"
    if [[ -n "$wrong" ]]; then
      fail "cores not in $EXPECT_IRQ_MODE mode after attach: ${wrong% } (Req 1.10, 12.2)"
    else
      pass "all $ncores core(s) attached in $EXPECT_IRQ_MODE mode (Req 1.10, 12.2)"
    fi
  fi
  if [[ "$EXPECT_IRQ_MODE" == "interrupt" ]]; then
    # Per heartbeat line: "<queue> <rx> <wakes or ->". Counters only grow, so keep the
    # largest value seen per queue.
    stats="$(sed -nE \
      -e "s/.*$QUEUE_STAT_REGEX.*; irq [a-z]+ wakes ([0-9]+).*/\1 \2 \3/p;t" \
      -e "s/.*$QUEUE_STAT_REGEX.*/\1 \2 -/p" <<<"$LOWER" \
      | awk '{
          if ($2 + 0 > rx[$1] + 0) rx[$1] = $2
          if ($3 != "-") { seen[$1] = 1; if ($3 + 0 > w[$1] + 0) w[$1] = $3 }
          q[$1] = 1
        }
        END { for (k in q) if (rx[k] + 0 > 0) print k, rx[k], (k in seen ? w[k] + 0 : "none") }')"
    if [[ -z "$stats" ]]; then
      fail "no queue with received frames in the heartbeat lines (Req 16.4)"
    else
      bad="$(awk '$3 == "none" || $3 == 0 { printf "q%s(rx %s, wakes %s) ", $1, $2, $3 }' <<<"$stats")"
      if [[ -z "$bad" ]]; then
        pass "every queue with received frames has a nonzero interrupt count (Req 16.4)"
      else
        fail "queues with frames but no interrupts: $bad(Req 16.4)"
      fi
    fi
  fi
fi
# --- Result ----------------------------------------------------------------------
if ((FAILURES > 0)); then
  log "$FAILURES check(s) failed; last console output follows"
  printf '%s\n' "$CONSOLE" | tail -n 50 >&2
  exit 1
fi
log "all checks passed"
