"""Evaluate the frozen A4/A5 synthetic acceptance protocol using the fts_topk logs."""
import argparse
import json
import re
import sys
from pathlib import Path
from statistics import median

CASES = ["70%", "1%", "0.1%", "0%", "rank rejection"]
PHASES = {"cold statistics", "term scan", "exhaustive term scan", "exhaustive ordering",
          "first merge", "second merge", "heap build", "list extraction", "heap extraction", "read"}


def records(path):
    return [json.loads(line) for line in path.read_text().splitlines() if line.startswith("{")]


def evaluate_timing(directory):
    samples = records(directory / "timing.log")
    cells = {(r["round"], r["query"], r["arm"]): r for r in samples}
    expected = {(r, q, a) for r in range(4) for q in range(6) for a in range(11)}
    if cells.keys() != expected or len(samples) != len(expected):
        raise ValueError(f"{directory}: expected 264 unique warm-up and timed observations")
    peaks = {}
    for arm in range(11):
        path = directory / f"memory-{arm}.log"
        raw = path.read_text()
        probes = records(path)
        if len(probes) != 6 or {(r["query"], r["arm"]) for r in probes} != {(q, arm) for q in range(6)}:
            raise ValueError(f"{path}: incomplete memory probe")
        for r in probes:
            if r["hash"] != cells[0, r["query"], arm]["hash"]:
                raise ValueError(f"{path}: unexpected result")
        peaks[arm] = int(re.search(r'end_rss_kib \("\d+", "(\d+)"\)', raw).group(1))

    for (r, q, arm), s in cells.items():
        exhaustive = arm > 0 and arm % 2 == 0
        if s["top"] != int(not exhaustive) or s["hash"] != cells[0, q, arm]["hash"]:
            raise ValueError(f"unexpected path or result at {r}/{q}/{arm}")
        if exhaustive and s["hash"] != cells[r, q, arm - 1]["hash"]:
            raise ValueError(f"mismatched filtered result at {r}/{q}/{arm}")
        if arm in (7, 9) and s["widen"] != 1:
            raise ValueError(f"missing widening at {r}/{q}/{arm}")
    def per_query(arm, metric):
        return [median(cells[r, q, arm][metric] for r in (1, 2, 3)) for q in range(6)]
    def ratios(a, b):
        return [x / y for x, y in zip(per_query(a, "us"), per_query(b, "us"))]
    passed = True
    for i, case in enumerate(CASES):
        fast, full = 2*i+1, 2*i+2
        vs_full = ratios(fast, full)
        vs_control = ratios(fast, 0)
        passed &= median(vs_full) <= 1.1 and (i != 0 or median(vs_control) <= 1.5)
        print(json.dumps(dict(size=directory.name, case=case, fast_ms=median(per_query(fast,"us"))/1000,
            full_ms=median(per_query(full,"us"))/1000, control_ms=median(per_query(0,"us"))/1000,
            fast_over_full=median(vs_full), paired_ratios=vs_full, fast_over_control=median(vs_control),
            reads=median(per_query(fast,"reads")), predicates=median(per_query(fast,"predicates")),
            peak_kib={"fast":peaks[fast],"full":peaks[full],"control":peaks[0]})))
    return passed


def evaluate_interruption(directory):
    samples = records(directory / "interrupt.log")
    if len(samples) != 2 * len(PHASES) or {(s["phase"],s["timeout"]) for s in samples} != {(p,t) for p in PHASES for t in (False,True)}:
        raise ValueError("incomplete interruption probes")
    for s in samples:
        if not s["detected"] or not s["store_max_ns"] or s["code"] != ("eval::timeout" if s["timeout"] else "eval::killed"):
            raise ValueError(f"invalid probe: {s}")
    max_delay = max(s["overshoot_ns"] for s in samples if s["timeout"])
    print(json.dumps(dict(size=directory.name, deadline_max_ms=max_delay/1e6,
                          storage_max_ms=max(s["store_max_ns"] for s in samples)/1e6)))
    return max_delay <= 50_000_000


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("directory", type=Path, help="directory containing timing.log and memory-{0..10}.log")
    parser.add_argument("--interrupt", action="store_true", help="also check interrupt.log on the 1.5M corpus")
    args = parser.parse_args()
    passed = evaluate_timing(args.directory)
    if args.interrupt:
        passed &= evaluate_interruption(args.directory)
    sys.exit(0 if passed else 1)

