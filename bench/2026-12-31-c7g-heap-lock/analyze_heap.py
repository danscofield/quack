"""Per step and core: requests, awake time per request, and heap lock behaviour:
acquisitions per request, share contended, and time waiting for and holding the lock
as a share of the core's awake time."""
import json, os
R = os.path.join(os.path.dirname(os.path.abspath(__file__)), "results")
for flows in (16, 128, 512, 768):
    a = json.load(open(f"{R}/f{flows}-stats-before.json")); b = json.load(open(f"{R}/f{flows}-stats-after.json"))
    wall = b["t_us"] - a["t_us"]
    d = lambda k: b["stats"].get(k, 0) - a["stats"].get(k, 0)
    reqs = [d(f"core{c}_quic_requests") for c in range(4)]
    print(f"{flows} flows: {sum(reqs)/wall*1e6:,.0f} requests/s over a {wall/1e6:.1f} s window")
    print("  core | req/s   | awake us/req | heap acq/req | contended | wait % of awake | hold % of awake | wait ns/acq")
    tw = th = ta = 0
    for c in range(4):
        awake_us = wall - d(f"core{c}_sleep_us"); r = max(reqs[c], 1)
        acq = d(f"core{c}_heap_acquires"); con = d(f"core{c}_heap_contended")
        wait = d(f"core{c}_heap_wait_ns") / 1e3; hold = d(f"core{c}_heap_hold_ns") / 1e3
        tw += wait; th += hold; ta += awake_us
        print(f"  {c:4} | {reqs[c]/wall*1e6:7,.0f} | {awake_us/r:12.1f} | {acq/r:12.1f} | {con/max(acq,1)*100:8.1f}% | {wait/awake_us*100:14.1f}% | {hold/awake_us*100:14.1f}% | {d(f'core{c}_heap_wait_ns')/max(acq,1):10.0f}")
    print(f"  all  | heap lock waiting {tw/ta*100:.1f}% and holding {th/ta*100:.1f}% of all awake core time\n")
