"""Usage: python3 tools/listed_functions.py <baseline pintaildb> <pintail> crates/pintaildb-core/src/planner/binder/listed_functions.tsv

Writes listed_functions.tsv: the baseline's rows of pintaildb_functions() for the functions pintail binds but
whose rows its typed registry doesn't make (scalar functions bound by name, table functions, pragmas)."""
import csv, io, subprocess, sys
pintaildb, pintail, out = sys.argv[1:4]
OWN = [('table', 'pintaildb_remote_block_cache'), ('table', 'pintaildb_damaged_rows')]

def rows(binary, sql, extra=()):
    r = subprocess.run([binary, *extra, '-csv', '-c', sql], capture_output=True, text=True, check=True)
    return list(csv.DictReader(io.StringIO(r.stdout)))

base = rows(pintaildb, """SELECT function_type AS t, function_name AS n, coalesce(return_type, '') AS r,
    array_to_string(parameters, ';') AS p, array_to_string(parameter_types, ';') AS pt,
    coalesce(has_side_effects::VARCHAR, '') AS s, coalesce(stability, '') AS st
    FROM pintaildb_functions() WHERE function_type IN ('scalar', 'aggregate', 'macro', 'table', 'table_macro', 'pragma')
    AND schema_name = 'main' AND database_name = 'system' ORDER BY function_oid""", ['-no-agent'])
mine = {(r['function_type'], r['function_name']) for r in rows(pintail, 'SELECT DISTINCT function_type, function_name FROM pintaildb_functions()')}
scalar_like = {n for t, n in mine if t in ('scalar', 'aggregate', 'macro', 'window')}
table_like = {n for t, n in mine if t in ('table_macro',)}

def listed(t, n):
    return n in (scalar_like if t in ('scalar', 'aggregate', 'macro') else table_like if t in ('table', 'table_macro') else set())

def probe(t, n):
    """Whether pintail binds the name: a call with none, one or two arguments that fails with no
    "Function with name ... does not exist" and nothing "not yet ported"."""
    q = '"' + n.replace('"', '""') + '"'
    for arity in range(3):
        args = ', '.join(["'a'", "'b'"][:arity]) if n not in ('range', 'generate_series') else ', '.join(['1', '2'][:arity])
        if t == 'pragma':
            sql = f'PRAGMA {q};' if arity == 0 else f'PRAGMA {q}({args});'
        elif t in ('table', 'table_macro'):
            sql = f'SELECT * FROM {q}({args}) LIMIT 0;'
        else:
            sql = f'SELECT {q}({args});'
        r = subprocess.run([pintail, '-csv', '-c', sql], capture_output=True, text=True, timeout=30)
        text = (r.stdout + r.stderr).lower()
        # the name itself isn't ported: whatever the arguments
        if f'{n.lower()} is not yet ported' in text:
            return False
        if f'function with name {n.lower()} does not exist' in text:
            continue
        if any(m in text for m in ('not yet ported', 'not implemented', 'not supported')):
            continue
        return True
    return False

candidates = sorted({(r['t'], r['n']) for r in base if r['n'][0].isalpha() and not r['n'].startswith('__') and not listed(r['t'], r['n'])})
known = {c for c in candidates if probe(*c)}
for r in base:
    for v in r.values():
        assert '\t' not in v and '\n' not in v, r
with open(out, 'w') as f:
    f.write('# kind\tname\treturn type\tparameters\tparameter types\thas side effects\tstability\n')
    for r in base:
        if (r['t'], r['n']) in known:
            f.write('\t'.join([r['t'], r['n'], r['r'], r['p'], r['pt'], r['s'], r['st']]) + '\n')
    # PintailDB's own, which the baseline doesn't have
    for t, n in OWN:
        f.write('\t'.join([t, n, '', '', '', '', '']) + '\n')
from collections import Counter
print('candidates', len(candidates), 'known', len(known), Counter(t for t, _ in known))
