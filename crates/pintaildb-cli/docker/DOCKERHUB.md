# PintailDB CLI

**[Website](https://pintaildb.github.io/pintaildb/)** |
**[GitHub](https://github.com/pintaildb/pintaildb)** |
**[crates.io](https://crates.io/crates/pintaildb)** |
**[PyPI](https://pypi.org/project/pintaildb/)** |
**[Server image](https://hub.docker.com/r/pintaildb/pintaildb-server)** |
**[Release notes](https://pintaildb.github.io/pintaildb/more/release-notes.html)**

PintailDB is a fast analytical SQL database written in Rust. This image has its shell, `pintaildb`: query CSV, Parquet
and JSON files or a database file, from a prompt, a command or a script. No server is needed. For a server that others
connect to, use [pintaildb/pintaildb-server](https://hub.docker.com/r/pintaildb/pintaildb-server).

## Tags

- `latest`: the newest release
- A version number, such as `0.4.1`: that release. Use one of these in scripts.

Every tag is for `linux/amd64` and `linux/arm64`.

## Quick start

A prompt, with a database in memory:

```bash
docker run --rm -it pintaildb/pintaildb-cli
```

End a statement with a semicolon. `.help` lists the dot commands, and `.quit` leaves.

## Your files

The shell starts in `/data`. Mount a folder of your own there, here the current one:

```bash
docker run --rm -it --user "$(id -u):$(id -g)" -v "$PWD:/data" pintaildb/pintaildb-cli shop.db
```

`shop.db` is made if it does not exist. `--user` runs the shell as you, so that it can write to your folder; without it
the image's own user, uid 10001, runs it.

## Run SQL and exit

```bash
docker run --rm -v "$PWD:/data" pintaildb/pintaildb-cli -c "SELECT * FROM 'sales.csv' LIMIT 10"
```

From a pipe, with `-i`:

```bash
echo "SELECT 42 AS answer;" | docker run --rm -i pintaildb/pintaildb-cli
```

Convert a CSV file to Parquet:

```bash
docker run --rm --user "$(id -u):$(id -g)" -v "$PWD:/data" pintaildb/pintaildb-cli \
  -c "COPY (SELECT * FROM 'sales.csv') TO 'sales.parquet'"
```

The exit code is 1 when a statement failed, and 0 otherwise.

## The notebook

SQL in cells in your browser, with each result as a table or a chart:

```bash
docker run --rm -it --user "$(id -u):$(id -g)" -v "$PWD:/data" -p 127.0.0.1:8765:8765 \
  pintaildb/pintaildb-cli notebook --listen 0.0.0.0 --no-browser shop.db
```

It prints links with the container's own address. Take one and write `localhost` in place of that address, keeping the
`?token=...` part. The link lets its holder run any SQL, so publish the port only to your own machine (`127.0.0.1:`).

## Good to know

- What is not in a mounted folder is gone with the container, the shell's history and saved secrets too.
- **Memory**: in a container with a memory limit, run `SET memory_limit = '1GB';` with a value below that limit.

## Links

- [The shell in the manual](https://pintaildb.github.io/pintaildb/interfaces/shell.html)
- [Source code](https://github.com/pintaildb/pintaildb) and [issues](https://github.com/pintaildb/pintaildb/issues)

PintailDB is under the [MIT license](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
