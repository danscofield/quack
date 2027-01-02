"""Heap cache measurement. Reads results/<label>/f<flows>-{stats-before,stats-after,*-oha}.json.
Usage: analyze.py [label ...]   (default: every directory under results/ with stats files)
Per label and step: oha totals, then per core and total: requests/s, awake us per request,
buddy acquisitions per request, cache hit rate, refills and drains per request, heap lock
wait share of awake time, remote frees. Counters that a build does not publish print "-".
Then a comparison table per step across labels, and against ../2026-12-31-c7g-heap-lock/results."""
import glob, json, os, sys

HERE = os.path.dirname(os.path.abspath(__file__))
RES = os.path.join(HERE, "results")
PREV = os.path.join(HERE, "..", "2026-12-31-c7g-heap-lock", "results")
STEPS = (16, 128, 512, 768)
MAX_CORES = 64


def load(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def oha(d, flows):
    """Sum of requests/s over clients and worst p50/p99 in ms, from f<flows>-*-oha.json."""
    rps, p50, p99, n = 0.0, None, None, 0
    for p in sorted(glob.glob(os.path.join(d, f"f{flows}-*-oha.json"))):
        j = load(p)
        if not j:
            continue
        s = j.get("summary", {})
        rps += s.get("requestsPerSec", j.get("metrics", {}).get("requests_per_sec", 0)) or 0
        lp = j.get("latencyPercentiles", {})
        if lp.get("p50") is not None:
            p50 = max(p50 or 0, lp["p50"] * 1e3)
        if lp.get("p99") is not None:
            p99 = max(p99 or 0, lp["p99"] * 1e3)
        n += 1
    return (rps, p50, p99) if n else None


def ratio(num, den):
    return None if num is None or not den else num / den


def step_data(d, flows):
    a = load(os.path.join(d, f"f{flows}-stats-before.json"))
    b = load(os.path.join(d, f"f{flows}-stats-after.json"))
    if not a or not b:
        return None
    wall = b["t_us"] - a["t_us"]
    sa, sb = a["stats"], b["stats"]
    present = lambda k: k in sb

    def delta(core, name):
        k = f"core{core}_{name}"
        return sb[k] - sa.get(k, 0) if present(k) else None

    cores = sorted({int(k[4:].split("_")[0]) for k in sb if k.startswith("core") and k[4:].split("_")[0].isdigit()})
    rows = []
    for c in cores[:MAX_CORES]:
        g = lambda n: delta(c, n)
        sleep = g("sleep_us")
        awake = wall - sleep if sleep is not None else None
        rows.append(dict(core=c, reqs=g("quic_requests"), awake=awake, acq=g("heap_acquires"),
                         hits=g("heap_hits"), misses=g("heap_misses"), refills=g("heap_refills"),
                         drains=g("heap_drains"), wait_ns=g("heap_wait_ns"), remote=g("heap_remote_frees")))
    return dict(wall=wall, rows=rows)


def add(vals):
    vals = [v for v in vals if v is not None]
    return sum(vals) if vals else None


def metrics(rows, wall):
    """Derived metrics for a set of core rows (one core or all)."""
    s = lambda k: add(r[k] for r in rows)
    reqs, awake, hits, misses = s("reqs"), s("awake"), s("hits"), s("misses")
    hm = None if hits is None or misses is None else hits + misses
    wait = s("wait_ns")
    return dict(
        rps=None if reqs is None else reqs / wall * 1e6,
        awake_us=ratio(awake, reqs),
        acq=ratio(s("acq"), reqs),
        hit=None if hm is None else (ratio(hits, hm) if hm else None),
        refills=ratio(s("refills"), reqs),
        drains=ratio(s("drains"), reqs),
        wait=None if wait is None or not awake else wait / 1e3 / awake,
        remote=s("remote"),
    )


def f(v, spec):
    return "-" if v is None else format(v, spec)


HEAD = "  core | req/s   | awake us/req | acq/req | hit rate | refill/req | drain/req | wait % awake | remote frees"


def line(name, m):
    return (f"  {name:4} | {f(m['rps'], '7,.0f')} | {f(m['awake_us'], '12.2f')} | {f(m['acq'], '7.2f')} | "
            f"{f(None if m['hit'] is None else m['hit'] * 100, '7.2f')}% | {f(m['refills'], '10.4f')} | "
            f"{f(m['drains'], '9.4f')} | {f(None if m['wait'] is None else m['wait'] * 100, '11.2f')}% | {f(m['remote'], ',')}").replace("-%", "-")


def detail(label, d):
    tot = {}
    for flows in STEPS:
        sd = step_data(d, flows)
        o = oha(d, flows)
        if not sd:
            continue
        print(f"[{label}] {flows} flows, {sd['wall'] / 1e6:.1f} s window")
        if o:
            print(f"  oha: {o[0]:,.0f} requests/s, p50 {f(o[1], '.3f')} ms, p99 {f(o[2], '.3f')} ms")
        print(HEAD)
        for r in sd["rows"]:
            print(line(str(r["core"]), metrics([r], sd["wall"])))
        m = metrics(sd["rows"], sd["wall"])
        print(line("all", m) + "\n")
        tot[flows] = (o, m)
    return tot


def compare(results):
    cols = "| ".join(f"{l:>14}" for l in results)
    for title, key, spec, scale in (
            ("oha requests/s", "oha", ",.0f", 1), ("server requests/s", "rps", ",.0f", 1),
            ("awake us/request", "awake_us", ".2f", 1), ("buddy acquisitions/request", "acq", ".2f", 1),
            ("hit rate %", "hit", ".2f", 100), ("refills/request", "refills", ".4f", 1),
            ("drains/request", "drains", ".4f", 1), ("lock wait % of awake", "wait", ".2f", 100),
            ("remote frees", "remote", ",", 1), ("oha p99 ms", "p99", ".3f", 1)):
        print(f"Comparison: {title}\n  flows | {cols}")
        for flows in STEPS:
            cells = []
            for l, t in results.items():
                o, m = t.get(flows, (None, None))
                if key == "oha":
                    v = o[0] if o else None
                elif key == "p99":
                    v = o[2] if o else None
                else:
                    v = m[key] if m else None
                cells.append(f"{f(None if v is None else v * scale, spec):>14}")
            print(f"  {flows:5} | " + "| ".join(cells))
        print()


def main():
    labels = sys.argv[1:] or sorted(
        os.path.basename(p) for p in glob.glob(os.path.join(RES, "*")) if glob.glob(os.path.join(p, "f*-stats-*.json")))
    results = {}
    for l in labels:
        results[l] = detail(l, os.path.join(RES, l))
    prev = os.path.normpath(PREV)
    if os.path.isdir(prev):
        print("[heap-lock (previous run: no caches, heap-stats)]")
        results["prev-lock"] = detail("prev-lock", prev)
    compare({l: t for l, t in results.items() if t})


if __name__ == "__main__":
    main()
