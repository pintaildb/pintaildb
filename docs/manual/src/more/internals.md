# Internals for contributors

This manual is for people who use PintailDB. [How it works](../introduction/how-it-works.md) explains the engine in
outline. The details, and how to work on it, are in the repository:

| Document | What it covers |
|---|---|
| [Architecture](https://github.com/pintaildb/pintaildb/blob/main/docs/ARCHITECTURE.md) | how a query flows through the crates |
| [Query optimizer](https://github.com/pintaildb/pintaildb/blob/main/docs/QUERY_OPTIMIZER.md) | the optimizer's rules and passes |
| [Remaining work](https://github.com/pintaildb/pintaildb/blob/main/docs/REMAINING_WORK.md) | what is left to do |
| [Test status](https://github.com/pintaildb/pintaildb/blob/main/docs/STATUS.md) | the SQL test suite, per directory |
| [Crates](https://github.com/pintaildb/pintaildb/tree/main/crates) | each crate has a README of its own |

To build and test:

```bash
cargo clippy --workspace --all-targets -- -D warnings    # the CI gate
cargo test --workspace
```
