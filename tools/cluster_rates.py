#!/usr/bin/env python3
"""Fits the cost model's rates (optimizer/distribute_cost.rs) to what the `cluster_rates` example measured.

Usage: tools/cluster_rates.py THREADS FILE...
  THREADS  the threads of each node that was timed
  FILE     output of `cluster_rates`; of a query in several files, the fastest time of each number of nodes counts

time(N) = scanned / scan + rows / cpu + sent / (N * exchange) + overhead, where what runs split counts 1/N (rows
1/(0.95 N)), as in the cost model. The fit makes the relative errors small, with no rate below zero. Runs where the
coordinator kept a part of the query (`kept`) are left out: they are not what the model describes. Then it says how
far the fitted times are off, and what choosing the number of nodes by them costs against the best choice.
"""
import csv
import itertools
import sys

import numpy as np

EFFICIENCY = 0.95


def read(files):
    best = {}
    for name in files:
        for row in csv.DictReader(open(name), delimiter="\t"):
            key = (row["folder"].rsplit("/", 1)[-1], int(row["query"]), int(row["nodes"]))
            row = {k: float(v) for k, v in row.items() if k not in ("folder", "query", "nodes")}
            if key not in best or row["seconds"] < best[key]["seconds"]:
                best[key] = row
    return best


def features(row, nodes):
    split = nodes if nodes > 1 else 1
    efficiency = EFFICIENCY if nodes > 1 else 1
    return [
        row["serial_scan"] + row["split_scan"] / split,
        row["serial_rows"] + row["split_rows"] / (split * efficiency),
        row["exchanged"] / split if nodes > 1 else 0,
        1 if nodes > 1 else 0,
    ]


def fit(x, y):
    """Least squares with no negative coefficient: the best of every subset of the columns."""
    best = None
    for count in range(1, x.shape[1] + 1):
        for columns in itertools.combinations(range(x.shape[1]), count):
            some, *_ = np.linalg.lstsq(x[:, columns], y, rcond=None)
            if (some < 0).any():
                continue
            found = np.zeros(x.shape[1])
            found[list(columns)] = some
            error = ((x @ found - y) ** 2).sum()
            if best is None or error < best[0]:
                best = (error, found)
    return best[1]


def main():
    threads, rows = int(sys.argv[1]), read(sys.argv[2:])
    whole = {k: r for k, r in rows.items() if k[2] == 1 or (r["fragments"] > 0 and r["kept"] == 0)}
    queries = sorted({k[:2] for k in whole if k[2] > 1})
    whole = {k: r for k, r in whole.items() if k[:2] in queries}
    x = np.array([features(r, k[2]) for k, r in whole.items()])
    y = np.array([r["seconds"] for r in whole.values()])
    rates = fit(x / y[:, None], np.ones(len(y)))
    inverse = lambda c: 1 / c if c else float("inf")
    print(f"{len(queries)} queries, {len(y)} runs; a node has {threads} threads")
    print(f"scan      {inverse(rates[0]) / 1e6:10.0f} MB/s a node {inverse(rates[0]) / 1e6 / threads:10.0f} a thread")
    print(f"rows      {inverse(rates[1]) / 1e6:10.1f} M/s a node  {inverse(rates[1]) / 1e6 / threads:10.1f} a thread")
    print(f"exchange  {inverse(rates[2]) / 1e6:10.0f} MB/s a node {inverse(rates[2]) / 1e6 / threads:10.0f} a thread")
    print(f"overhead  {rates[3] * 1e3:10.1f} ms")
    for nodes in sorted({k[2] for k in whole}):
        at = [i for i, k in enumerate(whole) if k[2] == nodes]
        ratio = (x[at] @ rates) / y[at]
        low, middle, high = np.percentile(ratio, [10, 50, 90])
        print(f"on {nodes}: fitted / measured time: 10% {low:.2f}, median {middle:.2f}, 90% {high:.2f}")
    print("\nquery      measured ms by nodes; fitted in brackets")
    lost = []
    for query in queries:
        runs = {k[2]: (r["seconds"], float(np.dot(features(r, k[2]), rates))) for k, r in whole.items() if k[:2] == query}
        print(f"{query[0]:>5} {query[1]:2}  " + "  ".join(f"{n}: {m * 1e3:.0f} ({f * 1e3:.0f})" for n, (m, f) in sorted(runs.items())))
        chosen = min(runs, key=lambda n: runs[n][1])
        lost.append(runs[chosen][0] / min(m for m, _ in runs.values()))
    print(f"\ntaking the fastest N by the fitted times: {np.mean(lost):.2f}x the fastest measured on average, {max(lost):.2f}x at worst")


if __name__ == "__main__":
    main()
