#!/usr/bin/env python3
"""The descriptions and examples of the built-in functions, and the manual's function reference.

    python3 tools/function_docs.py import [../cpp-baseline]
        Reads the C++ baseline's functions.json files into
        crates/pintaildb-core/src/function/descriptions.json, the file to edit from then on. Names are
        renamed as tools/sqllogictest/names.tsv says. Entries already in descriptions.json are kept as
        they are (edits win); only functions it lacks are added.

    python3 tools/function_docs.py rust
        Writes crates/pintaildb-core/src/function/descriptions.rs from descriptions.json: the table that
        pintaildb_functions() takes description, examples, categories and parameter names from.

    python3 tools/function_docs.py pages --pintail target/release/pintaildb
        Writes the function reference of the manual (docs/manual/src/functions/) from pintaildb_functions()
        of that shell, so it lists the functions the engine has, with their signatures.

descriptions.json holds one entry per function, in the order the functions are registered (add new ones at
the end): name, kind (scalar, aggregate, window), group (the page of
the reference it goes on), aliases, and variants, each with parameters ({name, type}; a parameter
without a type matches any), description, examples and categories. A function described once for all
its overloads has one variant.
"""
import csv
import json
import re
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DATA = ROOT / 'crates/pintaildb-core/src/function/descriptions.json'
RUST = ROOT / 'crates/pintaildb-core/src/function/descriptions.rs'
PAGES = ROOT / 'docs/manual/src/functions'
NAMES = ROOT / 'tools/sqllogictest/names.tsv'

# the folder of a functions.json -> the group (page) of the reference
GROUPS = {
    'scalar/string': 'text', 'scalar/math': 'numeric', 'scalar/date': 'date', 'scalar/list': 'list',
    'scalar/array': 'list', 'scalar/map': 'map', 'scalar/struct': 'struct', 'scalar/union': 'union',
    'scalar/blob': 'blob', 'scalar/bit': 'bit', 'scalar/enum': 'enum', 'scalar/geometry': 'geometry',
    'scalar/variant': 'variant', 'scalar/random': 'utility', 'scalar/generic': 'utility',
    'scalar/system': 'utility', 'scalar/sequence': 'utility', 'scalar/comparison': 'utility',
    'scalar/operator': 'numeric', 'scalar/operators': 'numeric', 'scalar/debug': 'internal',
    'scalar/compressed_materialization': 'internal', 'scalar/tablefilter': 'internal',
    'window/ranking': 'window', 'window/value': 'window', 'window/rows': 'window',
    'window/match_recognize': 'window',
}


def renamer():
    """A function that renames the baseline's names in a text, from names.tsv, and its project name."""
    pairs = []
    with open(NAMES, encoding='utf-8') as f:
        rows = csv.reader(f, delimiter='\t')
        next(rows)  # the header: the baseline's name, ours, occurrences
        for row in rows:
            if len(row) >= 2 and row[0] != row[1]:
                pairs.append((row[0], row[1]))
    pairs.sort(key=lambda p: -len(p[0]))
    words = re.compile('|'.join(r'\b' + re.escape(a) + r'\b' for a, _ in pairs)) if pairs else None
    table = dict(pairs)
    project = 'Duck' + 'DB'

    def rename(text):
        if words:
            text = words.sub(lambda m: table[m.group(0)], text)
        return text.replace(project, 'PintailDB').replace(project.lower(), 'pintaildb')
    return rename


def getline_split(text, delimiter):
    """`StringUtil::Split(str, char)`: getline's pieces; "" gives none and a trailing delimiter adds none."""
    if not text:
        return []
    parts = text.split(delimiter)
    return parts[:-1] if parts[-1] == '' else parts


def split_parentheses(text):
    """`StringUtil::SplitWithParentheses(str, ',')`: commas inside parentheses don't split; no empty last."""
    out, depth, cur = [], 0, ''
    for ch in text:
        depth += ch == '('
        depth -= ch == ')'
        if depth == 0 and ch == ',':
            out.append(cur)
            cur = ''
        else:
            cur += ch
    if cur:
        out.append(cur)
    return out


def example_line(record):
    if 'example' in record:
        return record['example']
    return '\2'.join(record.get('examples', [])) if 'examples' in record else ''


def lines_of(record):
    """The four strings scripts/generate_functions.py writes for an entry, variants joined by \\1."""
    if 'variants' in record:
        vs = record['variants']
        params = '\1'.join(','.join(p['name'] + ('::' + p['type'] if 'type' in p else '') for p in v['parameters'])
                            for v in vs)
        return (params, '\1'.join(v.get('description', '') for v in vs), '\1'.join(example_line(v) for v in vs),
                '\1'.join(','.join(c.strip() for c in v.get('categories', [])) for v in vs))
    return (record.get('parameters', '').replace(' ', ''), record.get('description', ''), example_line(record),
            ','.join(c.strip() for c in record.get('categories', [])))


def descriptions_of(record, rename):
    """`FillFunctionDescriptions`: the descriptions the C++ baseline attaches to the function (the alias
    filter of the examples is applied per name, by `rust`)."""
    parameter_line, description_line, examples_line, category_line = lines_of(record)
    variants = getline_split(parameter_line, '\1') or ['']
    descriptions = getline_split(description_line, '\1')
    examples = getline_split(examples_line, '\1')
    categories = getline_split(category_line, '\1')
    out = []
    for i, variant in enumerate(variants):
        params = []
        for p in split_parentheses(variant):
            name, _, ty = p.partition('::')
            params.append({'name': rename(name), 'type': ty} if ty else {'name': rename(name)})
        description = descriptions[i] if len(descriptions) == len(variants) else \
            descriptions[0] if len(descriptions) == 1 else ''
        example = examples[i] if len(examples) == len(variants) else examples[0] if len(examples) == 1 else ''
        category = categories[i] if i < len(categories) else categories[0] if len(categories) == 1 else ''
        out.append({'parameters': params, 'description': rename(description),
                    'examples': [rename(e) for e in getline_split(example, '\2')],
                    'categories': getline_split(category, ',')})
    return out


def do_import(baseline):
    rename = renamer()
    entries, imported = {}, {}
    if DATA.exists():
        entries = {e['name']: e for e in json.loads(DATA.read_text(encoding='utf-8'))}
    # in the order the baseline registers them: its core functions, then the core_functions extension
    files = sorted(baseline.glob('src/function/**/functions.json')) + \
        sorted(baseline.glob('extension/core_functions/**/functions.json'))
    for path in files:
        folder = '/'.join(path.parent.parts[-2:])
        group = GROUPS.get(folder, 'aggregate' if folder.startswith('aggregate/') else 'utility')
        for record in json.loads(path.read_text(encoding='utf-8')):
            name = rename(record['name'])
            kind = record['type'].replace('_function_set', '').replace('_function', '')
            entry = imported.setdefault(name, {'name': name, 'kind': kind, 'group': group, 'aliases': [],
                                               'variants': []})
            # a name in two files (`&&` on lists and on geometries) is one function with both descriptions
            entry['variants'].extend(descriptions_of(record, rename))
            entry['aliases'] += [a for a in map(rename, record.get('aliases', [])) if a not in entry['aliases']]
    added = [n for n in imported if n not in entries]
    for n in added:
        entries[n] = imported[n]
    # in registration order, not by name: when two functions' descriptions match an overload equally well
    # (`&&` is an alias of list_has_any and of st_intersects_extent), the first one registered wins
    DATA.write_text(json.dumps(list(entries.values()), indent=1, ensure_ascii=False)
                    + '\n', encoding='utf-8')
    print(f'{DATA.relative_to(ROOT)}: {len(entries)} functions ({len(added)} added)')


def is_operator(name):
    return bool(name) and not name[0].isalpha()


def alias_examples(name, alias_of, examples):
    """`GetExamplesForFunctionAlias`: the examples that call the function by this name."""
    picked = [e for e in examples if e.startswith(name) or (is_operator(name) and name in e)]
    if not picked and alias_of and not is_operator(alias_of) and not is_operator(name):
        picked = [name + e[len(alias_of):] for e in examples if e.startswith(alias_of)]
    return picked or list(examples)


def rust_str(s):
    return json.dumps(s, ensure_ascii=False)


def rust_strs(items):
    return '&[' + ', '.join(rust_str(i) for i in items) + ']'


def do_rust():
    entries = json.loads(DATA.read_text(encoding='utf-8'))
    named = {}  # name -> [(variants, alias_of)]: a name can be a function and an alias of another
    for e in entries:
        for name, alias_of in [(e['name'], '')] + [(a, e['name']) for a in e['aliases']]:
            named.setdefault(name, []).append((e['variants'], alias_of))
    out = [
        '// Generated by tools/function_docs.py from descriptions.json. Do not edit: edit descriptions.json and run',
        '// `python3 tools/function_docs.py rust`.',
        '',
        'use super::FunctionDescription;',
        '',
        '/// The described functions, sorted by name; an alias has its own entry.',
        'pub(super) static DESCRIPTIONS: &[(&str, &[FunctionDescription])] = &[',
    ]
    for name in sorted(named):
        out.append(f'    ({rust_str(name)}, &[')
        for v, alias_of in [(v, alias_of) for variants, alias_of in named[name] for v in variants]:
            out.append('        FunctionDescription {')
            out.append(f'            parameter_names: {rust_strs(p["name"] for p in v["parameters"])},')
            out.append(f'            parameter_types: {rust_strs(p.get("type", "ANY") for p in v["parameters"])},')
            out.append(f'            description: {rust_str(v["description"])},')
            out.append(f'            examples: {rust_strs(alias_examples(name, alias_of, v["examples"]))},')
            out.append(f'            categories: {rust_strs(v["categories"])},')
            out.append('        },')
        out.append('    ]),')
    out.append('];')
    RUST.write_text('\n'.join(out) + '\n', encoding='utf-8')
    subprocess.run(['rustfmt', '--edition', '2024', '--config-path', str(ROOT / 'rustfmt.toml'), str(RUST)], check=True)
    print(f'{RUST.relative_to(ROOT)}: {len(named)} names')


def main():
    if len(sys.argv) < 2 or sys.argv[1] not in ('import', 'rust', 'pages'):
        sys.exit(__doc__)
    if sys.argv[1] == 'import':
        do_import(Path(sys.argv[2]) if len(sys.argv) > 2 else ROOT.parent / 'cpp-baseline')
    elif sys.argv[1] == 'rust':
        do_rust()
    else:
        import function_pages  # noqa: E402  (tools/function_pages.py)
        function_pages.main(sys.argv[2:])


if __name__ == '__main__':
    main()
