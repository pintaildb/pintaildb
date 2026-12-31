# Install

## Python

```bash
pip install pintaildb
```

Then `import pintaildb`. Wheels are published for Linux, macOS and Windows, for every CPython from 3.9 on.
pyarrow, pandas and Polars are optional; install the ones you use.

## The shell

On Linux and macOS, one command downloads the latest release and installs the `pintaildb` shell:

```bash
wget -qO- https://pintaildb.github.io/pintaildb/install.sh | bash
```

or with curl, which macOS has already:

```bash
curl -fsSL https://pintaildb.github.io/pintaildb/install.sh | bash
```

It goes to `~/.local/bin`, or to `/usr/local/bin` when run as root (`| sudo bash`). If that directory is not on your
`PATH`, the script prints the line to add to your shell's startup file. Run the command again to update. To install
to another directory, or another release, set these for `bash`:

```bash
wget -qO- https://pintaildb.github.io/pintaildb/install.sh | PINTAILDB_INSTALL_DIR=~/bin PINTAILDB_VERSION=0.4.0 bash
```

On Linux x86_64 the script installs the build for x86-64-v3 processors where the processor has all of it (AVX2, BMI2,
FMA and the rest: Intel since 2013 and AMD since 2015, though not every Pentium and Celeron); it is faster there. Set
`PINTAILDB_X86_64_V3=0` for the plain build, which runs on any x86-64.

To uninstall, delete the `pintaildb` file. On Linux the shell needs glibc 2.35 or later (Ubuntu 22.04, Debian 12);
on older systems and on Alpine, build it [from source](#from-source). On Windows, use the archive below.

### With Homebrew

On macOS and Linux, [Homebrew](https://brew.sh) installs the shell, the shared C library and its header:

```bash
brew install pintaildb/tap/pintaildb
```

To update, run `brew update` and then `brew upgrade pintaildb`; to uninstall, `brew uninstall pintaildb`. If you used the
install script before, delete `~/.local/bin/pintaildb`, or your shell may keep running that one.

## Archives, with the C library

Each [release](https://github.com/pintaildb/pintaildb/releases) has archives for Linux (x86_64 and
aarch64), macOS (Apple silicon and Intel) and Windows (x64), with the `pintaildb` shell in `bin/` and the shared C
library in `lib/`. With `VERSION` for the release's version:

```bash
tar xf pintaildb-vVERSION-aarch64-apple-darwin.tar.xz
./pintaildb-vVERSION-aarch64-apple-darwin/bin/pintaildb
```

The static C library is in an archive of its own, whose name ends in `-static`. The archives are `.tar.xz` files, and
`.zip` files for Windows; on Linux, `tar` needs the `xz` command to unpack them (the package `xz-utils` on Debian and
Ubuntu), and so does the install script. Linux x86_64 has two archives in the releases after 0.1.3: `x86_64-v3-unknown-linux-gnu`,
built for x86-64-v3 processors, which stops at once on an older one, and `x86_64-unknown-linux-gnu`, which runs on
any x86-64. Up to release 0.1.1 they are `.tar.gz` files with both libraries in one.

## From source

You need Rust 1.95 or later; the repository's `rust-toolchain.toml` selects it if you use `rustup`.

```bash
git clone https://github.com/pintaildb/pintaildb.git
cd pintaildb
cargo build --release -p pintaildb-cli       # the shell: target/release/pintaildb
cargo build --release -p pintaildb-capi      # the C library: target/release/libpintaildb_capi.*
cargo build --release -p pintaildb-server    # the server: target/release/pintaildb-server
```

A release build takes several minutes, and some gigabytes of disk for `target/`.

## Rust

Add the [`pintaildb`](https://crates.io/crates/pintaildb) crate from crates.io:

```bash
cargo add pintaildb
```

## Server with Docker

Each release publishes an image of `pintaildb-server`, with the notebook, to Docker Hub:

```bash
docker pull pintaildb/pintaildb-server
```

Or build it from the repository root with its `Dockerfile`:

```bash
docker build -t pintaildb-server .
```

## Shell with Docker

Each release after 0.3 also publishes an image of the shell, `pintaildb`:

```bash
docker run --rm -it pintaildb/pintaildb-cli
```

To work on files of your own, mount their folder at `/data`, where the shell starts:

```bash
docker run --rm -it --user "$(id -u):$(id -g)" -v "$PWD:/data" pintaildb/pintaildb-cli shop.db
```

Its [page on Docker Hub](https://hub.docker.com/r/pintaildb/pintaildb-cli) shows how to run a script, use a pipe and open
the notebook. To build it from the repository root:

```bash
docker build -f Dockerfile.cli -t pintaildb-cli .
```

## Check that it works

```bash
pintaildb -c "SELECT 42 AS answer"
```
