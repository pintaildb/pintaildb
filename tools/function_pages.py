"""The manual's function reference (docs/manual/src/functions/), written from pintaildb_functions().

Run through `python3 tools/function_docs.py pages --pintail target/release/pintaildb`. Every function the
engine has gets a section: its signatures, description, aliases and examples. Each example is run, and its
result is written under it, so tools/doccheck.py checks it on every CI run; an example that does not run on
its own (an aggregate over a column, say) is shown without a result. The page a function goes on is the
`group` of descriptions.json; functions it does not describe yet are listed on "Functions not yet
described".
"""
import argparse
import json
import os
import subprocess
import tempfile
from collections import OrderedDict

from doccheck import ERROR, Session
from function_docs import DATA, PAGES, ROOT
from sql_format import format_statement

# group -> (file, title, opening sentence); in the order of the manual
GROUPS = [
    ('text', 'Text', 'Functions on strings (VARCHAR): searching, slicing, formatting and comparing text.'),
    ('numeric', 'Numeric', 'Arithmetic and mathematical functions on numbers.'),
    ('date', 'Date and time', 'Functions on DATE, TIME, TIMESTAMP and INTERVAL values.'),
    ('list', 'List and array', 'Functions on LIST and ARRAY values, including lambda functions.'),
    ('struct', 'Struct', 'Functions on STRUCT values.'),
    ('map', 'Map', 'Functions on MAP values.'),
    ('union', 'Union', 'Functions on UNION values.'),
    ('variant', 'Variant', 'Functions on VARIANT values.'),
    ('json', 'JSON', 'Functions that read, build and change JSON values.'),
    ('blob', 'Blob', 'Functions on binary data (BLOB).'),
    ('bit', 'Bit string', 'Functions on bit strings (BIT).'),
    ('enum', 'Enum', 'Functions on ENUM types and values.'),
    ('geometry', 'Geometry', 'Functions on GEOMETRY values.'),
    ('aggregate', 'Aggregate', 'Aggregate functions: they combine the values of many rows into one, '
                               'with GROUP BY or as window functions.'),
    ('window', 'Window', 'Functions that only run in a window (`OVER (...)`).'),
    ('postgres', 'PostgreSQL compatibility', 'Functions that PostgreSQL has, so that PostgreSQL tools and '
                                              'drivers work with PintailDB. Many return a fixed value, as '
                                              'PintailDB has no such object.'),
    ('utility', 'Utility', 'Functions about the system, random values, sequences and types, and other utilities.'),
]
UNDESCRIBED = ('undescribed', 'Functions not yet described')
KINDS = ('scalar', 'aggregate', 'window', 'macro')


def query(pintail, sql):
    r = subprocess.run([pintail, '-jsonlines', '-c', sql], capture_output=True, text=True, check=True)
    return [json.loads(line) for line in r.stdout.splitlines() if line.strip()]


def first_sentence(text):
    text = ' '.join(text.split())
    for end in ('. ', '.\n'):
        if end in text:
            return text[:text.index(end) + 1]
    return text


def signature(name, row):
    params = []
    for pname, ptype in zip(row['parameters'] or [], row['parameter_types'] or []):
        if ptype is None:  # a macro's parameters have no type
            params.append(pname)
        else:
            params.append(ptype if pname == f'col{len(params)}' else f'{pname} {ptype}')
    if row.get('varargs'):
        params.append(f'{row["varargs"]}...')
    ret = f' → {row["return_type"]}' if row.get('return_type') else ''
    return f'{name}({", ".join(params)}){ret}'


class Example:
    def __init__(self, sql, result, volatile):
        self.sql, self.result, self.volatile = sql, result, volatile


def statement(example):
    s = example.strip().rstrip(';')
    return s if s.split(None, 1)[0].upper() in ('SELECT', 'FROM', 'WITH', 'CALL') else f'SELECT {s}'


def run_examples(pintail, functions):
    """Runs every example in one shell, as doccheck will, and keeps its result when it runs."""
    folder = tempfile.mkdtemp(prefix='function-pages-')
    env = dict(os.environ, HOME=folder, NO_COLOR='1')
    session = Session(pintail, ':memory:', folder, env)
    session.run('.mode list')
    session.run('.headers off')
    for f in functions.values():
        for e in f['examples']:
            sql = format_statement(statement(e) + ';')
            output, error = session.run(sql)
            if error:
                session = Session(pintail, ':memory:', folder, env)
                session.run('.mode list')
                session.run('.headers off')
                output = None
            elif ERROR.search(output):
                output = None
            f['ran'].append(Example(sql, output, f['volatile']))
    session.close()


def render_function(name, f, out):
    out.append(f'## {name}\n')
    out.append('```text')
    out.extend(f['signatures'])
    out.append('```\n')
    descriptions = list(OrderedDict.fromkeys(d for d in f['descriptions'] if d))
    if len(descriptions) == 1:
        out.append(descriptions[0] + '\n')
    else:
        for sig, d in f['by_signature']:
            if d:
                out.append(f'- `{sig}`: {d}')
        out.append('')
    if f['aliases']:
        out.append('Also: ' + ', '.join(f'`{a}`' for a in f['aliases']) + '.\n')
    for e in f['ran']:
        if e.result is None:
            out.append(f'```sql,no-run\n{e.sql}\n```\n')
        else:
            out.append(f'```sql\n{e.sql}\n```\n')
            out.append(f'```text{",no-check" if e.volatile else ""}\n{e.result.rstrip()}\n```\n')


def anchor(name):
    return name.lower()


def main(argv):
    ap = argparse.ArgumentParser(prog='function_docs.py pages')
    ap.add_argument('--pintail', required=True)
    args = ap.parse_args(argv)
    pintail = os.path.abspath(args.pintail)
    groups, aliases_of = {}, {}
    for e in json.loads(DATA.read_text(encoding='utf-8')):
        groups[e['name']] = e['group']
        for a in e['aliases']:
            groups.setdefault(a, e['group'])
            aliases_of[a] = e['name']
    rows = query(pintail, f"""
        SELECT function_name, function_type, parameters, parameter_types, return_type, varargs, stability,
               description, examples
        FROM pintaildb_functions()
        WHERE internal AND database_name = 'system' AND function_type IN {KINDS}
          AND regexp_matches(function_name, '^[a-z][a-z0-9_]*$')
        ORDER BY function_name, function_oid""")
    functions = {}
    for row in rows:
        name = row['function_name']
        group = groups.get(name, UNDESCRIBED[0])
        if group == 'internal':
            continue
        f = functions.setdefault(name, {'group': group, 'signatures': [], 'descriptions': [], 'by_signature': [],
                                        'examples': [], 'aliases': [], 'ran': [], 'volatile': False,
                                        'kind': row['function_type']})
        sig = signature(name, row)
        if sig not in f['signatures']:
            f['signatures'].append(sig)
            f['by_signature'].append((sig, row['description']))
        f['descriptions'].append(row['description'])
        f['volatile'] |= row['stability'] != 'CONSISTENT'
        for ex in row['examples'] or []:
            if ex not in f['examples']:
                f['examples'].append(ex)
    # an alias the engine has goes with its function rather than in a section of its own
    for alias, canonical in aliases_of.items():
        if alias in functions and canonical in functions:
            functions[canonical]['aliases'].append(alias)
            del functions[alias]
    run_examples(pintail, functions)

    PAGES.mkdir(parents=True, exist_ok=True)
    for old in PAGES.glob('*.md'):
        old.unlink()
    index = ['# Functions\n',
             'Every built-in function, by kind. The examples on these pages are run on every change to '
             'PintailDB, and the result shown under each is the one it gives.\n',
             '`SELECT * FROM pintaildb_functions()` lists the functions from SQL, with their descriptions.\n',
             '| Page | Functions |', '|---|---:|']
    everything = []
    for key, title, intro in GROUPS + [UNDESCRIBED + ('',)]:
        members = sorted(n for n, f in functions.items() if f['group'] == key)
        if not members:
            if key == UNDESCRIBED[0]:  # SUMMARY.md links it, so it is always there
                (PAGES / f'{key}.md').write_text(f'# {UNDESCRIBED[1]}\n\nEvery function has a description.\n',
                                                encoding='utf-8')
            continue
        page = f'{key}.md'
        index.append(f'| [{title}]({page}) | {len(members)} |')
        heading = title if key == UNDESCRIBED[0] else f'{title} functions'
        out = [f'# {heading}\n']
        if key == UNDESCRIBED[0]:
            out.append('These functions work, but have no description in the manual yet. Their signatures are '
                       'below.\n')
            out.append('| Function | Signatures |')
            out.append('|---|---|')
            for name in members:
                sigs = '<br>'.join(f'`{s}`' for s in functions[name]['signatures'])
                out.append(f'| {name} | {sigs} |')
                everything.append((name, page, False))
            out.append('')
        else:
            out.append('<!-- doccheck: sql .mode list -->')
            out.append('<!-- doccheck: sql .headers off -->\n')
            out.append(intro + ' The result of each example is shown under it.\n')
            out.append('| Function | Description |')
            out.append('|---|---|')
            for name in members:
                d = next((x for x in functions[name]['descriptions'] if x), '')
                out.append(f'| [`{name}`](#{anchor(name)}) | {first_sentence(d).replace("|", "&#124;")} |')
            out.append('')
            for name in members:
                render_function(name, functions[name], out)
                everything.append((name, page, True))
                for a in functions[name]['aliases']:
                    everything.append((a, page + f'#{anchor(name)}', None))
        (PAGES / page).write_text('\n'.join(out).rstrip() + '\n', encoding='utf-8')
    index.append('\n## All functions\n')
    for name, page, kind in sorted(everything):
        target = page if '#' in page or kind is False else f'{page}#{anchor(name)}'
        index.append(f'- [`{name}`]({target})')
    (PAGES / 'README.md').write_text('\n'.join(index) + '\n', encoding='utf-8')
    described = sum(1 for f in functions.values() if f['group'] != UNDESCRIBED[0])
    examples = sum(len(f['ran']) for f in functions.values())
    ran = sum(1 for f in functions.values() for e in f['ran'] if e.result is not None)
    print(f'{PAGES.relative_to(ROOT)}: {len(functions)} functions ({described} described), '
          f'{examples} examples ({ran} with results)')
