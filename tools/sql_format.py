#!/usr/bin/env python3
"""Breaks the long SQL statements of the manual over lines, so readers don't have to scroll sideways.

    python3 tools/sql_format.py [FILE.md ...]      (default: every page of docs/manual/src)

In the ```sql blocks of the pages, a statement with a line of more than WIDTH characters is written again
with a line per clause; a clause that is still too long is broken at its commas, then inside its brackets.
Only white space between tokens changes. Other statements stay as they are, and so do statements with
comments or `...` and syntax summaries (no `;`): the long lines left are listed, to be broken by hand. tools/function_pages.py formats the examples of the function reference with `format_statement`.
"""
import re
import sys
from pathlib import Path

WIDTH = 80
OPEN, CLOSE = '([{', ')]}'
# a string, a quoted name, a comment, a run of white space, or one word or character
TOKEN = re.compile(r"""'(?:[^']|'')*'|"(?:[^"]|"")*"|--[^\n]*|\s+|\w+|.""", re.S)
# what starts a line of its own; keywords are upper case in the manual, so a column `day` or `to` is safe
CLAUSE = re.compile(
    r'(?:SELECT|(?<!DISTINCT )FROM|WHERE|GROUP BY|HAVING|QUALIFY|WINDOW|ORDER BY|LIMIT|UNION ALL|UNION|'
    r'(?:ASOF |SEMI |ANTI |LEFT |RIGHT |FULL |CROSS )?JOIN|RETURNING|ON CONFLICT|TO(?= \')|'
    r'INTO NAME|PIVOT|UNPIVOT|MATCH_RECOGNIZE|PARTITION BY|ROWS BETWEEN|RANGE BETWEEN|GROUPS BETWEEN|'
    r'MEASURES|ONE ROW PER MATCH|PATTERN|DEFINE|TABLESAMPLE|FOR|EXCLUDE (?:CURRENT ROW|GROUP|TIES))\b')
PIVOT_CLAUSE = re.compile(r'(?:ON|USING)\b')


def tokens(sql):
    return TOKEN.findall(sql)


def one_line(sql):
    """The statement with each run of white space as one space, and none just inside brackets."""
    out = ''
    for t in tokens(sql.strip()):
        if t.isspace():
            t = '' if out[-1] in '([' else ' '
        elif t in (')', ']') and out.endswith(' '):
            out = out[:-1]
        out += t
    return out


def top_level(sql):
    """(position, token) of the tokens that are not inside brackets; brackets themselves are included."""
    pos, depth = 0, 0
    for t in tokens(sql):
        if t in CLOSE:
            depth -= 1
        if depth == 0:
            yield pos, t
        if t in OPEN:
            depth += 1
        pos += len(t)


def cut(sql, positions):
    edges = [0] + [p for p in positions if p] + [len(sql)]
    return [sql[a:b].strip() for a, b in zip(edges, edges[1:])]


def clauses(sql):
    pivot = sql.startswith(('PIVOT ', 'UNPIVOT '))
    starts, end = [], 0
    for pos, t in top_level(sql):
        if pos < end or not t[0].isalpha() or (pos and sql[pos - 1] != ' '):
            continue
        m = CLAUSE.match(sql, pos) or (pivot and PIVOT_CLAUSE.match(sql, pos))
        if m:
            starts.append(pos)
            end = m.end()
    return cut(sql, starts)


def items(sql):
    return cut(sql, [pos + 1 for pos, t in top_level(sql) if t == ','])


def layout(sql, indent, tail=0):
    """The lines of `sql` at `indent`, with `tail` characters to follow the last one."""
    if indent + len(sql) + tail <= WIDTH:
        return [' ' * indent + sql]
    parts = clauses(sql)
    if len(parts) > 1:
        return [line for i, p in enumerate(parts)
                for line in layout(p, indent, tail if i == len(parts) - 1 else 0)]
    parts = items(sql)
    if len(parts) > 1:
        return fill(parts, indent, tail)
    compared = [pos for pos, t in top_level(sql) if t in '<>' and sql[pos - 1:pos + 2] == f' {t} ']
    if compared:
        left, right = cut(sql, compared[:1])
        return layout(left, indent) + layout(right, indent + 4, tail)
    return explode(sql, indent, tail)


def fill(parts, indent, tail):
    """Comma-separated items, as many to a line as fit, under the first one."""
    insert = re.match(r'(INSERT INTO .*?\bVALUES) (.*)', parts[0])
    keyword = re.match(r'(?:SELECT|VALUES|MEASURES|DEFINE) ', parts[0])
    lines = []
    if insert:
        lines.append(' ' * indent + insert.group(1))
        parts = [insert.group(2)] + parts[1:]
        indent += 4
        hang = indent
    else:
        hang = indent + (len(keyword.group(0)) if keyword else 0)
    current = ' ' * indent + parts[0]
    for i, p in enumerate(parts[1:], 1):
        after = tail if i == len(parts) - 1 else 0
        if len(current) + 1 + len(p) + after <= WIDTH:
            current += ' ' + p
        else:
            lines.append(current)
            current = ' ' * hang + p
    lines.append(current)
    out = []
    for i, line in enumerate(lines):
        after = tail if i == len(lines) - 1 else 0
        if len(line) + after > WIDTH:
            at = len(line) - len(line.lstrip())
            # more than one item here means the first is too long with nothing after it
            out.extend(explode(line.strip(), at, after))
        else:
            out.append(line)
    return out


def explode(sql, indent, tail):
    """Puts what is in the longest brackets of `sql` on lines of its own."""
    best, start = None, None
    for pos, t in top_level(sql):
        if t in OPEN:
            start = pos
        elif t in CLOSE and (best is None or pos - start > best[1] - best[0]):
            best = (start, pos)
    if best is None or best[1] - best[0] < 12:
        return [' ' * indent + sql]
    head, inner, rest = sql[:best[0] + 1], sql[best[0] + 1:best[1]], sql[best[1]:]
    if sql.startswith('CREATE ') and not inner.startswith('SELECT'):
        body = [' ' * (indent + 4) + p for p in items(inner)]
    else:
        body = layout(inner, indent + 4)
    return [' ' * indent + head] + body + trailing(rest, indent, tail)


def trailing(rest, indent, tail):
    """What follows closed brackets: on the line of the closing one, or broken where it can be."""
    if indent + len(rest) + tail <= WIDTH:
        return [' ' * indent + rest]
    opened = [pos for pos, t in top_level(rest[1:]) if t in OPEN]
    return explode(rest[1:], indent, tail + 1) if opened else [' ' * indent + rest]


def format_statement(sql):
    """`sql`, one statement, with no line over WIDTH where its clauses, commas and brackets allow that."""
    if all(len(line) <= WIDTH for line in sql.split('\n')) or '--' in sql or '...' in sql:
        return sql
    out = '\n'.join(layout(one_line(sql), 0))
    if [t for t in tokens(out) if not t.isspace()] != [t for t in tokens(sql) if not t.isspace()]:
        raise ValueError(f'formatting changed the statement:\n{sql}\n{out}')
    return out


def format_block(lines):
    """The lines of a block, whose statements each end with a `;` at the end of a line."""
    out, statement = [], []
    for line in lines:
        if not statement and (not line.strip() or line.startswith(('.', '--'))):
            out.append(line)
            continue
        statement.append(line)
        if line.rstrip().endswith(';'):
            out.extend(format_statement('\n'.join(statement)).split('\n'))
            statement = []
    return out + statement


def format_page(path):
    lines, out, i = path.read_text(encoding='utf-8').split('\n'), [], 0
    while i < len(lines):
        out.append(lines[i])
        i += 1
        if not out[-1].startswith('```'):
            continue
        info, j = out[-1][3:].strip(), i
        while j < len(lines) and not lines[j].startswith('```'):
            j += 1
        body = format_block(lines[i:j]) if info.split(',')[0] == 'sql' else lines[i:j]
        if info.split(',')[0] == 'sql':
            for k, line in enumerate(body, len(out) + 1):
                if len(line) > WIDTH:
                    print(f'{path}:{k}: {len(line)} characters: {line}')
        out.extend(body)
        if j < len(lines):
            out.append(lines[j])
        i = j + 1
    if out != lines:
        path.write_text('\n'.join(out), encoding='utf-8')


def main():
    root = Path(__file__).resolve().parent.parent / 'docs/manual/src'
    for path in [Path(a) for a in sys.argv[1:]] or sorted(root.rglob('*.md')):
        format_page(path)


if __name__ == '__main__':
    main()
