"""Allocation profile per step, per core and for all cores together.
Per order: allocations and frees per request, share of all allocations, cumulative share
(orders ascending), and block size (64 << k bytes; o11 is orders 11 and above).
Then the sub-64-byte buckets (sz8, sz16, sz32, sz64) and the share of allocations of 32 bytes or less.
Missing keys count as 0. Usage: analyze_profile.py [results-dir]  (default: ./results)"""
import json, os, sys
R = sys.argv[1] if len(sys.argv) > 1 else os.path.join(os.path.dirname(os.path.abspath(__file__)), "results")
ORDERS, BUCKETS, CORES = range(12), (8, 16, 32, 64), 4

def table(title, d, cores):
    g = lambda pat, keys: {k: sum(d(f"core{c}_{pat.format(k)}") for c in cores) for k in keys}
    alloc, free = g("heap_alloc_o{}", ORDERS), g("heap_free_o{}", ORDERS)
    sz = g("heap_alloc_sz{}", BUCKETS)
    reqs = sum(d(f"core{c}_quic_requests") for c in cores)
    total = sum(alloc.values())
    r = max(reqs, 1); t = max(total, 1)
    print(f"  {title}: {reqs:,} requests, {total / r:.1f} allocs/request, {sum(free.values()) / r:.1f} frees/request")
    print("    order |  bytes | allocs/req | frees/req | share  | cumulative")
    cum = 0
    for k in ORDERS:
        cum += alloc[k]
        name = f"{k}" if k < 11 else "11+"
        print(f"    {name:>5} | {64 << k:6} | {alloc[k] / r:10.2f} | {free[k] / r:9.2f} | {alloc[k] / t * 100:5.1f}% | {cum / t * 100:6.1f}%")
    print("    sub-64-byte buckets (sizes up to N bytes) | allocs/req | share of all | share of order 0")
    for b in BUCKETS:
        print(f"      <= {b:2} B | {sz[b] / r:10.2f} | {sz[b] / t * 100:11.1f}% | {sz[b] / max(alloc[0], 1) * 100:6.1f}%")
    small = sz[8] + sz[16] + sz[32]
    print(f"    allocations of 32 bytes or less: {small / t * 100:.1f}% of all (threshold 25%)")

for flows in (16, 128, 512, 768):
    pa, pb = f"{R}/f{flows}-stats-before.json", f"{R}/f{flows}-stats-after.json"
    if not (os.path.exists(pa) and os.path.exists(pb)):
        continue
    a, b = json.load(open(pa)), json.load(open(pb))
    wall = b["t_us"] - a["t_us"]
    d = lambda k: b["stats"].get(k, 0) - a["stats"].get(k, 0)
    print(f"{flows} flows, {wall / 1e6:.1f} s window")
    for c in range(CORES):
        table(f"core {c}", d, [c])
    table("all cores", d, range(CORES))
    print()
