# Upstream sync log

The port tracks one pinned C++ baseline commit, marked by the `rust-port-baseline` branch in the
`../cpp-baseline` checkout and on its fork `jmishra01/duckdb`. Moving the marker is a deliberate step: port the
diff for the affected modules, then record the move here.

```bash
cd ../cpp-baseline
git fetch origin
git log --oneline rust-port-baseline..origin/main -- src/<module>
git diff rust-port-baseline..origin/main -- src/<module> test/sql/<area>
git branch -f rust-port-baseline <new-commit>
git push -f origin rust-port-baseline
```

Also update `CPP_BASELINE` in `.github/workflows/ci.yml` and `benchmarks.yml`, so CI and the benchmarks run the
matching test corpus.

| Date | From | To | Modules re-synced | Notes |
|---|---|---|---|---|
| 2026-11-03 | (none) | `4d77d9c103b` | n/a | Initial baseline. Storage version 69, vector size 2048. |
| 2026-11-28 | `4d77d9c103b` | `d4eea3f208d` | (recorded late) | The port and `known_passing.txt` had followed `d4eea3f208d` (the `pintaildb/` checkout) for a while; CI and the benchmarks still checked out `4d77d9c103b`, which gave 30 false regressions. `rust-port-baseline` itself was left at `4d77d9c103b` until 2026-12-11. |
| 2026-12-11 | `4d77d9c103b` | `d4eea3f208d` | none (marker only) | `rust-port-baseline` moved to the commit the port already follows, and pushed to the fork. |
