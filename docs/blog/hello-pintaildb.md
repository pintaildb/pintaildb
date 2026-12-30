---
title: "Hello, PintailDB"
date: 2026-12-26
summary: "What PintailDB is, how to install it and where the blog will cover its work."
---

PintailDB is a database that runs inside your program, the way SQLite does. There is no server to start and no
configuration: a database is one file, and you open it from Python, from the shell or from Rust.

```bash
pip install pintaildb
```

Its tables are stored by column and processed in batches on every core, so scans, joins and aggregates are fast on
large data. The [SQL reference](../sql/README.md) and the [functions](../functions/README.md) list what it can run, and the
[manual](../README.md) covers the rest.

This blog is where the project's news and longer articles go: releases, performance work and how the engine is built.
Each post is published when its change reaches `main`.
