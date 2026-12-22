# Contributing to PintailDB

Every change reaches `main` through a pull request, so that each line of the [changelog](CHANGELOG.md) leads to the reason,
the code and the tests behind it.

## Branches and titles

Name the branch `type/short-name`, such as `fix/attach-detach-race`, and give the pull request a title of the form
`type(area): what changes`. It becomes the commit on `main`, as pull requests are squashed.

| Type | For | Label |
|---|---|---|
| `feat` | something users can do that they couldn't before | `enhancement` |
| `fix` | wrong results, errors, crashes | `bug` |
| `perf` | less time or memory | `performance` |
| `docs` | documentation only | `documentation` |
| `test`, `ci`, `refactor`, `chore` | what users don't notice | |

Areas are the parts of PintailDB: `storage`, `sql`, `optimizer`, `execution`, `parquet`, `csv`, `python`, `notebook`,
`server`, `cli`, `capi`, `extensions`, `distributed`. Add an `!` after the area, as in `feat(sql)!: ...`, and the label
`breaking change` when users have to change something.

## The changelog

A change that users notice adds an entry to `## Unreleased` in [`CHANGELOG.md`](CHANGELOG.md), in the same pull request:

- Put it under **Breaking changes**, **New features**, **Fixes**, **Performance** or **Documentation**.
- Say in one or two sentences what users notice. Leave causes, measurements and tests to the pull request.
- End it with the pull request's link, once it has a number: `([#12](https://github.com/pintaildb/pintaildb/pull/12))`.

A release renames the section to its version and starts it with three to five highlights.

## Before you open a pull request

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p <the crates you changed>
```

CI then runs all tests, the SQL test files and the notebook in a browser. A bug fix needs a test that fails without it.
New `unsafe` code needs a `// SAFETY:` comment and is allowed only in the crates that already have it.
