#!/usr/bin/env python3
"""Runs the examples in the user manual (docs/manual/src) and checks their output.

Usage:
    python3 tools/doccheck.py --pintail target/release/pintaildb [--page PART] [--bless] [docs/manual/src]

What runs, page by page, in order, in a fresh empty folder for each page:

- A ```sql block runs in the page's pintail session: one shell process that reads the page's SQL blocks
  one after another, so tables, settings and `.mode` carry from one block to the next as they do for a
  reader typing them in. The session opens `:memory:` unless a `<!-- doccheck: db FILE -->` line above
  the block names a database file (a new `db` line starts a new session). `<!-- doccheck: sql LINE -->` runs
  LINE (a statement or a dot command, such as `.mode list`) in the session without showing its output.
- A ```bash,run block runs with bash, with `pintaildb` on the PATH. The page's session is closed first, so
  the commands can open its database file; the next SQL block opens it again.
- A ```text block right after a block that ran (only blank lines between) is that block's expected
  output, compared line by line with trailing spaces ignored.

A block that runs with no ```text block after it must not print an error.

Flags in the info string: `sql,no-run` (not run), `text,no-check` (shown but not compared, for output
that changes from run to run). A page with `<!-- doccheck: skip -->` is not run at all. Other blocks
(```bash without `run`, ```python, ```rust, ```c, ...) are not run.

Each page gets its own HOME, so no ~/.pintaildbrc or history of the machine's affects the results.

--bless writes the actual output into the ```text blocks instead of failing, for when the output
changed on purpose; review the diff before committing it.
"""
import argparse
import difflib
import os
import re
import select
import shutil
import subprocess
import sys
import tempfile
import time

TIMEOUT = 600  # seconds for one block
FENCE = re.compile(r'^(```+)\s*([^`\s]*)\s*$')
DIRECTIVE = re.compile(r'^<!--\s*doccheck:\s*(.*?)\s*-->\s*$')
# How the shell starts an error message: "Catalog Error: ...", "Parser Error: ..."
ERROR = re.compile(r'^[A-Z][A-Za-z ]*Error: ', re.M)


class Block:
    def __init__(self, lang, flags, start, end, body):
        self.lang, self.flags = lang, flags
        self.start, self.end = start, end  # line indexes of the opening and closing fences
        self.body = body


def parse(lines):
    """The page's fenced blocks and directives, in order: ('block', Block) or ('directive', words, line)."""
    items, i = [], 0
    while i < len(lines):
        line = lines[i]
        d = DIRECTIVE.match(line)
        if d:
            items.append(('directive', d.group(1).split(), i, d.group(1)[len('sql'):].strip()))
            i += 1
            continue
        m = FENCE.match(line)
        if not m:
            i += 1
            continue
        fence, info = m.group(1), m.group(2)
        j = i + 1
        while j < len(lines) and not lines[j].startswith(fence):
            j += 1
        tokens = [t for t in info.split(',') if t]
        lang = tokens[0] if tokens else ''
        items.append(('block', Block(lang, set(tokens[1:]), i, j, lines[i + 1:j])))
        i = j + 1
    return items


def normalize(text):
    lines = [l.rstrip() for l in text.replace('\r\n', '\n').split('\n')]
    while lines and not lines[0]:
        lines.pop(0)
    while lines and not lines[-1]:
        lines.pop()
    return lines


class Session:
    """A pintaildb shell reading SQL from a pipe; each block ends with a marker printed by `.print`."""

    def __init__(self, pintail, db, cwd, env):
        self.proc = subprocess.Popen([pintail, db], cwd=cwd, env=env, stdin=subprocess.PIPE,
                                     stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
        self.count = 0

    def run(self, sql):
        self.count += 1
        marker = f'@@doccheck-{self.count}@@'
        self.proc.stdin.write((sql.rstrip('\n') + f'\n.print {marker}\n').encode())
        self.proc.stdin.flush()
        out, fd, deadline = b'', self.proc.stdout.fileno(), time.monotonic() + TIMEOUT
        while True:
            text = out.decode(errors='replace')
            if marker in text:
                return text[:text.index(marker)], None
            left = deadline - time.monotonic()
            if left <= 0:
                self.close()
                return text, f'no result after {TIMEOUT} s (an unfinished statement?)'
            ready, _, _ = select.select([fd], [], [], left)
            if ready:
                chunk = os.read(fd, 65536)
                if not chunk:
                    return text, f'the shell exited (code {self.proc.wait()})'
                out += chunk

    def close(self):
        if self.proc.poll() is None:
            try:
                self.proc.stdin.close()
                self.proc.wait(timeout=30)
            except (OSError, subprocess.TimeoutExpired):
                self.proc.kill()
                self.proc.wait()


def check_page(path, pintail, bless):
    """Returns the failures on the page as (line number, message) and, with bless, rewrites the page."""
    with open(path, encoding='utf-8') as f:
        lines = f.read().split('\n')
    items = parse(lines)
    if any(it[0] == 'directive' and it[1][:1] == ['skip'] for it in items):
        return [], 0
    failures, replacements, ran = [], [], 0
    folder = tempfile.mkdtemp(prefix='doccheck-')
    # Cloud credentials and settings from the machine would change what the remote examples print.
    clean = {k: v for k, v in os.environ.items() if not k.startswith(('AWS_', 'AZURE_', 'GOOGLE_', 'GCS_'))}
    env = dict(clean, HOME=folder, NO_COLOR='1',
               PATH=os.path.dirname(os.path.abspath(pintail)) + os.pathsep + os.environ.get('PATH', ''))
    env.pop('PINTAILDB_HISTORY', None)
    session, db = None, ':memory:'
    last = None  # (block, output) of the last block that ran, until a text block or another block follows

    def unchecked(pending):
        # a block that ran with no output to compare with must at least not fail
        if pending and 'no-check' not in pending[0].flags and ERROR.search(pending[1]):
            failures.append((pending[0].start + 1, 'the example fails:\n' + pending[1].strip()))
    try:
        for item in items:
            if item[0] == 'directive':
                words, line = item[1], item[2]
                if words[:1] == ["db"] and len(words) == 2:
                    if session:
                        session.close()
                        session = None
                    db = words[1]
                elif words[:1] == ['sql'] and len(words) > 1:
                    # a line of setup the reader doesn't see, run in the page's session
                    if session is None:
                        session = Session(pintail, db, folder, env)
                    output, error = session.run(item[3])
                    if error or ERROR.search(output):
                        failures.append((line + 1, error or 'the setup fails:\n' + output.strip()))
                else:
                    failures.append((line + 1, f'unknown doccheck directive: {" ".join(words)}'))
                unchecked(last)
                last = None
                continue
            block = item[1]
            if block.lang == 'text' and last is not None:
                prev, output = last
                last = None
                between = lines[prev.end + 1:block.start]
                if any(l.strip() for l in between):
                    unchecked((prev, output))
                    continue
                if 'no-check' in block.flags:
                    continue
                actual, expected = normalize(output), normalize('\n'.join(block.body))
                if actual != expected:
                    if bless:
                        replacements.append((block.start + 1, block.end, actual))
                    else:
                        diff = '\n'.join(difflib.unified_diff(expected, actual, 'expected', 'actual', lineterm=''))
                        failures.append((block.start + 1, f'the output differs from the example at line '
                                                          f'{prev.start + 1}:\n{diff}'))
                continue
            unchecked(last)
            last = None
            if block.lang == 'sql' and 'no-run' not in block.flags:
                if session is None:
                    session = Session(pintail, db, folder, env)
                output, error = session.run('\n'.join(block.body))
                ran += 1
                if error:
                    failures.append((block.start + 1, error))
                    session = None
                    continue
                last = (block, output)
            elif block.lang == 'bash' and 'run' in block.flags:
                if session:
                    session.close()
                    session = None
                ran += 1
                try:
                    r = subprocess.run(['bash', '-c', '\n'.join(block.body)], cwd=folder, env=env,
                                       stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                       stderr=subprocess.STDOUT, timeout=TIMEOUT)
                except subprocess.TimeoutExpired:
                    failures.append((block.start + 1, f'no result after {TIMEOUT} s'))
                    continue
                last = (block, r.stdout.decode(errors='replace'))
        unchecked(last)
    finally:
        if session:
            session.close()
        shutil.rmtree(folder, ignore_errors=True)
    if replacements:
        for start, end, actual in reversed(replacements):
            lines[start:end] = actual
        with open(path, 'w', encoding='utf-8') as f:
            f.write('\n'.join(lines))
    return failures, ran


def main():
    ap = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    ap.add_argument('src', nargs='?', default='docs/manual/src')
    ap.add_argument('--pintail', required=True, help='the pintaildb shell to run the examples with')
    ap.add_argument('--page', help='only pages whose path contains this')
    ap.add_argument('--bless', action='store_true', help='write the actual output into the pages')
    args = ap.parse_args()
    args.pintail = os.path.abspath(args.pintail)
    pages = sorted(os.path.join(d, f) for d, _, fs in os.walk(args.src) for f in fs
                   if f.endswith('.md') and f != 'SUMMARY.md')
    if args.page:
        pages = [p for p in pages if args.page in p]
    total_failures, total_ran = 0, 0
    for page in pages:
        started = time.monotonic()
        failures, ran = check_page(page, args.pintail, args.bless)
        total_failures += len(failures)
        total_ran += ran
        if ran or failures:
            status = 'ok' if not failures else f'{len(failures)} failed'
            print(f'{page}: {ran} examples, {status} ({time.monotonic() - started:.1f} s)')
        for line, message in failures:
            print(f'  {page}:{line}: {message}')
    print(f'{total_ran} examples run, {total_failures} failed')
    sys.exit(1 if total_failures else 0)


if __name__ == '__main__':
    main()
