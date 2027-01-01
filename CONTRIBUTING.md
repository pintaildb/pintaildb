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
`server`, `cli`, `capi`, `wasm`, `extensions`, `distributed`. Add an `!` after the area, as in `feat(sql)!: ...`, and the label
`breaking change` when users have to change something.

## Release branches

New features and everything else go to `main`, which becomes the next version. Each release line has a branch of its own
for bug fixes, named after its first two numbers: 0.3.0 to 0.3.3 are tags on `release/0.3`.

| Branch | Takes | Becomes |
|---|---|---|
| `main` | features, speedups, fixes, documentation | the next version, such as 0.5.0 |
| `release/0.4` | only fixes | 0.4.1 and later |
| `release/0.3` | only fixes | 0.3.1 and later |
| `release/0.2` | only fixes, until 0.2.10 | 0.2.1 to 0.2.10, the last version of this line |

- The branch starts at the line's first tag: `git push origin 'v0.3.0^{commit}:refs/heads/release/0.3'`.
- A fix goes to `main` first. Then copy its commit to each line that needs it, in a pull request whose base is that release
  branch: `git switch -c fix/short-name-0.3 origin/release/0.3`, then `git cherry-pick -x <commit on main>`.
- A bug that `main` doesn't have is fixed on the release branch directly; the pull request says why `main` doesn't need it.
- `main` is never merged into a release branch, nor a release branch into `main`. After a fix release, its changelog
  section is copied to `main`.
- The lines `release/0.3` and `release/0.2` keep the crate name `pintaildb-main`, which `main` renamed to `pintaildb-database`.
  When you cherry-pick a fix to them, check that its changes landed under `crates/pintaildb-main`.
- A release branch stays when its line ends, and takes no more fixes. The 0.2 line ends with 0.2.10: after that version, fixes
  go to `main`, `release/0.4` and `release/0.3`.

## The changelog

A change that users notice adds an entry to `## Unreleased` in [`CHANGELOG.md`](CHANGELOG.md), in the same pull request:

- Put it under **Breaking changes**, **New features**, **Fixes**, **Performance** or **Documentation**.
- Say in one or two sentences what users notice. Leave causes, measurements and tests to the pull request.
- End it with the pull request's link, once it has a number: `([#12](https://github.com/pintaildb/pintaildb/pull/12))`.

A release renames the section to its version and starts it with three to five highlights.

## The benchmark in the README

Every release, also one of an older line, measures the TPC-H table in the [`README.md`](README.md) again, at scale factors
1 and 10. Do it before the tag, with a release build of the version's own commit, and put the table into the version's
pull request:

- Use the machine, the database files and the settings that the text above the table names, on mains power and with
  nothing else running. Repeat what was disturbed.
- Check first that all 22 queries give the same answers as the other program.
- Look for queries that are slower than in the last release, and name them in the pull request.

## Version numbers

All crates, the Python package and the Docker image share one version, `first.second.third`. The entries under
`## Unreleased` decide which number the next release raises; the numbers after it start again at 0.

| Raise | When the release has | Example |
|---|---|---|
| first | from 1.0.0 on: a change that breaks users' SQL, code, configuration or database files | 1.4.2 to 2.0.0 |
| second | new features; before 1.0.0 also breaking changes | 0.1.5 to 0.2.0 |
| third | only fixes, speedups and documentation | 0.2.0 to 0.2.1 |

1.0.0 is the release from which on we promise not to break these without raising the first number. Before it, a breaking
change needs an entry under **Breaking changes** that says what users have to do.

## Before you open a pull request

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test -p <the crates you changed>
```

CI then runs all tests, the SQL test files and the notebook in a browser. A bug fix needs a test that fails without it.
New `unsafe` code needs a `// SAFETY:` comment and is allowed only in the crates that already have it.
