"""Heap memory per phase and build, from results/<label>/samples.jsonl.

Columns per phase: buddy in use at the end of the phase and its maximum during the phase,
the peak since boot at the end, bytes held in core caches and small-class pools at the end,
and the request rate (server count) during the phase."""
import json, os, sys
R = os.path.join(os.path.dirname(os.path.abspath(__file__)), "results")
MiB = 1024 * 1024
labels = sys.argv[1:] or sorted(d for d in os.listdir(R) if os.path.isfile(f"{R}/{d}/samples.jsonl"))
phases = ["idle0", "small", "idle1", "large", "idle2"]
def g(s, k): return s["stats"].get(k, 0)
def reqs(s): return sum(g(s, f"core{c}_quic_requests") for c in range(4))
data = {l: [json.loads(x) for x in open(f"{R}/{l}/samples.jsonl") if x.strip()] for l in labels}
print(f"{'label':12} {'phase':6} | {'used end':>9} {'used max':>9} {'peak':>9} | {'cached':>8} {'pooled':>8} | {'req/s':>8}   (MiB except req/s)")
for l in labels:
    rows = data[l]
    for p in phases:
        s = [r for r in rows if r["phase"] == p]
        if not s: continue
        a, b = s[0], s[-1]; dt = (b["t_us"] - a["t_us"]) / 1e6 or 1
        used = [g(r, "heap_buddy_used_bytes") for r in s]
        print(f"{l:12} {p:6} | {used[-1]/MiB:9.1f} {max(used)/MiB:9.1f} {g(b,'heap_peak_used_bytes')/MiB:9.1f} | "
              f"{g(b,'heap_cached_bytes')/MiB:8.2f} {g(b,'heap_pooled_bytes')/MiB:8.2f} | {(reqs(b)-reqs(a))/dt:8.0f}")
    print(f"{'':12} managed {g(rows[-1],'heap_managed_bytes')/MiB:.0f} MiB\n")
# pooled bytes over the small phase (stranding trend)
for l in labels:
    s = [r for r in data[l] if r["phase"] == "small"]
    if any(g(r, "heap_pooled_bytes") for r in s):
        print(f"{l}: pooled MiB during the small phase: " + " ".join(f"{g(r,'heap_pooled_bytes')/MiB:.2f}" for r in s))
