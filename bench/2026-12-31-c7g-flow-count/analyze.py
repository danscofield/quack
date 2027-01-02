"""Per step: predicted share of flows per queue (Toeplitz over addresses and ports, the
measured device key, table entry i -> queue i % 4), measured share of RX frames per core
from console heartbeats, and oha's requests/s and p99."""
import ipaddress, json, os, re, statistics, sys
sys.path.insert(0, os.path.join(os.path.dirname(__file__), "..", "2026-12-31-c7g-rss-key"))
KEY = bytes.fromhex("6d5a56da255b0ec24167253d43a38fb0d0ca2bcbae7b30b477cb2da38030f20c6a42b73bbeac01fa")

def toeplitz(data):
    k = int.from_bytes(KEY, "big"); h = 0
    for i, byte in enumerate(data):
        for b in range(8):
            if byte & (0x80 >> b):
                h ^= (k >> (len(KEY) * 8 - 32 - (i * 8 + b))) & 0xFFFFFFFF
    return h

R = os.path.join(os.path.dirname(os.path.abspath(__file__)), "results")
server = ipaddress.ip_address(open(f"{R}/server-ip").read().strip()).packed
clients = [ipaddress.ip_address(l.strip()).packed for l in open(f"{R}/client-private-ips") if l.strip()]

def heartbeats(path):
    out = {}
    for l in open(path):
        m = re.search(r"\[\s*([0-9.]+)\].*core (\d): polls (\d+), net rx (\d+)", l)
        if m:
            out[int(m[2])] = int(m[4])
    return out

def spread(xs):
    t = sum(xs); s = [x / t * 100 for x in xs]
    return s, max(s) / min(s) if min(s) else float("inf"), statistics.pstdev(s)

print(f"{'flows':>5} | {'predicted flows per queue':^34} | {'measured RX frames per core':^34} | req/s    p99 ms | refused")
for flows in (128, 256, 512, 768):
    pred = [0] * 4; rps = 0; p99 = 0; bad = 0
    for side, cip in zip("ab", clients):
        pf = f"{R}/f{flows}-{side}-ports.txt"
        if not os.path.exists(pf):
            continue
        for p in (int(l) for l in open(pf) if l.strip()):
            pred[(toeplitz(cip + server + p.to_bytes(2, "big") + (8443).to_bytes(2, "big")) & 127) % 4] += 1
        o = json.load(open(f"{R}/f{flows}-{side}-oha.json"))
        rps += o["summary"]["requestsPerSec"]; p99 = max(p99, o["latencyPercentiles"]["p99"] * 1e3)
        bad += sum(v for k, v in o.get("errorDistribution", {}).items() if "deadline" not in k)
    a, b = heartbeats(f"{R}/f{flows}-console-before.txt"), heartbeats(f"{R}/f{flows}-console-after.txt")
    meas = [b[c] - a[c] for c in range(4)]
    ps, pr, pd = spread(pred); ms, mr, md = spread(meas)
    fmt = lambda s: " ".join(f"{x:5.1f}" for x in s)
    print(f"{sum(pred):5} | {fmt(ps)} max/min {pr:4.2f} | {fmt(ms)} max/min {mr:4.2f} | {rps:6.0f} {p99:7.2f} | {bad}")
