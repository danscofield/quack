"""Per step and core: requests served, RX frames, share of all requests, awake fraction
(1 - wfi time / wall time), and microseconds of awake time per request."""
import json, os
R = os.path.join(os.path.dirname(os.path.abspath(__file__)), "results")
for flows in (16, 128, 512, 768):
    a = json.load(open(f"{R}/f{flows}-stats-before.json")); b = json.load(open(f"{R}/f{flows}-stats-after.json"))
    wall = b["t_us"] - a["t_us"]
    d = lambda k: b["stats"].get(k, 0) - a["stats"].get(k, 0)
    reqs = [d(f"core{c}_quic_requests") for c in range(4)]
    total = sum(reqs)
    print(f"{flows} flows, {wall/1e6:.1f} s window, {total/wall*1e6:,.0f} requests/s overall")
    print("  core | requests/s  share | rx frames/s | awake  | awake us/request | irq wakes/s")
    for c in range(4):
        awake = 1 - d(f"core{c}_sleep_us") / wall
        r = reqs[c]
        print(f"  {c:4} | {r/wall*1e6:10,.0f} {r/total*100:5.1f}% | {d(f'core{c}_rx_frames')/wall*1e6:11,.0f} | {awake*100:5.1f}% | {awake*wall/max(r,1):16.1f} | {d(f'core{c}_irq_wakes')/wall*1e6:10,.0f}")
    print()
