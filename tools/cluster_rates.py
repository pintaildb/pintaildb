#!/usr/bin/env python3
"""Fits the cost model's rates (optimizer/distribute_cost.rs) to what the `cluster_rates` example measured.

Usage: tools/cluster_rates.py THREADS FILE...
  THREADS  the threads of each node that was timed
  FILE     output of `cluster_rates`; of a query in several files, the fastest time of each number of nodes counts

time(N) = scanned / scan + rows / cpu + sent / (N * exchange) + overhead, where what runs split counts for
serial + (1 - serial) / N of it, as in the cost model. Runs where the
coordinator kept a part of the query (`kept`) are left out: they are not what the model describes. Then it says how
far the fitted times are off, and what choosing the number of nodes by them costs against the best choice.

First it says the same of the times that the model itself expected (`expected`), with its rule: the fewest nodes that meet a
target, or, where none does, more while each speeds the query up by a tenth. Values that a Parquet scan groups and groups made of sent rows
are not in the fit.
"""
import csv
import itertools
import sys

import numpy as np

def read(files):
    best = {}
    for name in files:
        for row in csv.DictReader(open(name), delimiter="\t"):
            key = (row["folder"].rsplit("/", 1)[-1], int(row["query"]), int(row["nodes"]))
            row = {k: float(v) for k, v in row.items() if k not in ("folder", "query", "nodes")}
            if key not in best or row["seconds"] < best[key]["seconds"]:
                best[key] = row
    return best


def seconds(row, nodes, rates):
    """The time of a run by `rates`: seconds a byte scanned, a row, a byte sent, a run on workers; and the serial share."""
    scan, rows, sent, overhead, serial = rates
    share = serial + (1 - serial) / nodes
    time = row["serial_scan"] * scan + row["serial_rows"] * rows
    time += share * (row["split_scan"] * scan + row["split_rows"] * rows)
    return time + (row["exchanged"] / nodes * sent + overhead if nodes > 1 else 0)


def fit(runs):
    """The rates with the least errors, found by steps along one rate at a time, from several starts. An error is how
    far log(fitted / measured) is from 0, so that twice and half as long are as wrong: of a query's time on one node,
    and of how that changes on more, which is what the choice of N is made from. Not squared, as the estimates of a
    few queries are far off."""

    def error(logs):
        rates = np.exp(logs)
        off = {k: np.log(seconds(r, k[2], rates) / r["seconds"]) for k, r in runs.items()}
        # query 0 has no work to scale: its runs say what the overhead is
        return np.mean([abs(o - (off[(*k[:2], 1)] if k[2] > 1 and k[1] else 0)) for k, o in off.items()])

    best = None
    for start in itertools.product((1e-10, 1e-9), (1e-9, 1e-8), (1e-10, 1e-9), (1e-3,), (0.05, 0.3)):
        at, step = np.log(np.array(start)), 1.0
        now = error(at)
        while step > 1e-3:
            before = now
            for which in range(len(at)):
                for move in (step, -step):
                    tried = at.copy()
                    tried[which] = np.clip(tried[which] + move, np.log(1e-13), 0)
                    if (then := error(tried)) < now:
                        at, now = tried, then
                        break
            if now > before - 1e-9:
                step /= 2
        if best is None or now < best[0]:
            best = (now, np.exp(at))
    return best[1]


def choose(times, target):
    """The number of nodes that the cost model's `choose` takes for `times` (by nodes) with `target` seconds."""
    numbers = sorted(times)
    if meet := [n for n in numbers if times[n] <= target]:
        return meet[0]
    at = numbers[0]
    while more := [n for n in numbers if n > at and times[at] / times[n] - 1 >= 0.1 * (n - at)]:
        at = more[0]
    return at


def report_model(rows, queries):
    print("query      measured ms by nodes; expected by the model in brackets")
    for query in queries:
        runs = {k[2]: r for k, r in rows.items() if k[:2] == query}
        measured = {n: r["seconds"] for n, r in runs.items()}
        times = "  ".join(f"{n}: {measured[n] * 1e3:.0f} ({runs[n]['expected'] * 1e3:.0f})" for n in sorted(runs))
        print(f"{query[0]:>5} {query[1]:2}  {times}")
    for target in (0.25, 0.5, 1.0):
        right, missed, node_seconds = 0, 0, []
        for query in queries:
            runs = {k[2]: r for k, r in rows.items() if k[:2] == query}
            measured = {n: r["seconds"] for n, r in runs.items()}
            chosen, best = choose({n: r["expected"] for n, r in runs.items()}, target), choose(measured, target)
            right += chosen == best
            missed += measured[chosen] > target >= measured[best]
            node_seconds.append(chosen * measured[chosen] / (best * measured[best]))
        print(f"target {target} s: takes the nodes that the measured times give for {right} of {len(queries)} queries, ", end="")
        print(f"{np.mean(node_seconds):.2f}x their node-seconds; {missed} miss a target they could meet")
    print()


def main():
    threads, rows = int(sys.argv[1]), read(sys.argv[2:])
    whole = {k: r for k, r in rows.items() if k[2] == 1 or (r["fragments"] > 0 and r["kept"] == 0)}
    queries = sorted({k[:2] for k in whole if k[2] > 1})
    whole = {k: r for k, r in whole.items() if k[:2] in queries}
    if all("expected" in r for r in whole.values()):
        report_model(whole, [q for q in queries if q[1]])
    rates = fit(whole)
    print(f"{len(queries)} queries, {len(whole)} runs; a node has {threads} threads")
    for name, rate, unit in zip(("scan", "rows", "exchange"), rates, ("MB/s", "M/s", "MB/s")):
        print(f"{name:9} {1 / rate / 1e6:10.1f} {unit:4} a node {1 / rate / 1e6 / threads:10.1f} a thread")
    print(f"overhead  {rates[3] * 1e3:10.1f} ms\nserial    {rates[4] * 100:10.1f} % of what runs split")
    for nodes in sorted({k[2] for k in whole}):
        ratio = [seconds(r, nodes, rates) / r["seconds"] for k, r in whole.items() if k[2] == nodes]
        low, middle, high = np.percentile(ratio, [10, 50, 90])
        print(f"on {nodes}: fitted / measured time: 10% {low:.2f}, median {middle:.2f}, 90% {high:.2f}")
    print("\nquery      measured ms by nodes; fitted in brackets")
    lost = []
    for query in queries:
        runs = {k[2]: (r["seconds"], seconds(r, k[2], rates)) for k, r in whole.items() if k[:2] == query}
        print(f"{query[0]:>5} {query[1]:2}  " + "  ".join(f"{n}: {m * 1e3:.0f} ({f * 1e3:.0f})" for n, (m, f) in sorted(runs.items())))
        chosen = min(runs, key=lambda n: runs[n][1])
        lost.append(runs[chosen][0] / min(m for m, _ in runs.values()))
    print(f"\ntaking the fastest N by the fitted times: {np.mean(lost):.2f}x the fastest measured on average, {max(lost):.2f}x at worst")


if __name__ == "__main__":
    main()
