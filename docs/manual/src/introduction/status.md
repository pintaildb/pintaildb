# Status and compatibility

PintailDB is at version **0.1.5**.

## How it is tested

PintailDB runs a SQL test suite of more than 6,000 files, each a script of statements with their expected
results. In the latest run, **95.8%** of the files that ran passed in full (6,019 of 6,286), and 138,054 of
138,323 statements gave the expected result.

The results for each part of the suite are in
[`docs/STATUS.md`](https://github.com/pintaildb/pintaildb/blob/main/docs/STATUS.md), which is regenerated with
every run.

## What is not there yet

The known gaps, and what is being worked on, are listed in
[`docs/REMAINING_WORK.md`](https://github.com/pintaildb/pintaildb/blob/main/docs/REMAINING_WORK.md). If a query
fails that you think should work, please [open an issue](https://github.com/pintaildb/pintaildb/issues) with the
statement and the error.

## Platforms

| Platform | Shell and C library | Python wheels |
|---|---|---|
| Linux x86_64 | release archives | yes |
| Linux aarch64 | release archives | yes |
| macOS Apple silicon | release archives | yes |
| macOS Intel | release archives | yes |
| Windows x64 | release archives | yes |

Building from source needs Rust 1.95 or later; see [Install](../getting-started/install.md).
