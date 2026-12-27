// Runs queries that need more than constants, each in a database of its own, and compares their last row with what it
// should be: node smoke.mjs MODULE.wasm [only those whose name contains this]
import { closeSync, mkdtempSync, openSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { WASI } from 'node:wasi';

const rows = 'CREATE TABLE t AS SELECT i, i % 7 AS g, (i * 7919) % 100003 AS k, \'text number \' || (i % 1000) AS s FROM range(100000) r(i)';
const cases = [
    ['constant', ['SELECT 42'], '42'],
    ['numbers', ["SELECT 1.5::DECIMAL(10,2) * 3, 2::HUGEINT ** 70, 0.1::DOUBLE + 0.2"], null],
    ['long text', ["SELECT upper(s) FROM (VALUES ('a much longer string value')) v(s)"], 'A MUCH LONGER STRING VALUE'],
    ['filter', [rows, 'SELECT count(*) FROM t WHERE k < 50000 AND g = 3'], null],
    ['sums', [rows, 'SELECT count(*), sum(i), min(k), max(k) FROM t'], '100000 | 4999950000 | 0 | 100002'],
    ['group', [rows, 'SELECT count(*), sum(c) FROM (SELECT g, count(*) AS c FROM t GROUP BY g)'], '7 | 100000'],
    ['many groups', [rows, 'SELECT count(*), sum(c) FROM (SELECT k, count(*) AS c FROM t GROUP BY k)'], '100000 | 100000'],
    ['text groups', [rows, 'SELECT count(*), max(c), max(s) FROM (SELECT s, count(*) AS c FROM t GROUP BY s)'], '1000 | 100 | text number 999'],
    ['sort', [rows, 'SELECT i, s FROM t ORDER BY s DESC, i LIMIT 1'], '999 | text number 999'],
    ['full sort', [rows, 'SELECT count(*), sum((r = 1)::INT * i) FROM (SELECT i, row_number() OVER (ORDER BY i DESC) AS r FROM t)'], '100000 | 99999'],
    ['join', [rows, 'SELECT count(*), sum(b.i) FROM t a JOIN t b ON a.i = b.i WHERE a.g = 0'], null],
    ['text join', [rows, 'SELECT count(*) FROM t JOIN (SELECT DISTINCT s FROM t WHERE i < 10) USING (s)'], '1000'],
    ['window', [rows, 'SELECT max(x) FROM (SELECT sum(i) OVER (PARTITION BY g ORDER BY i) AS x FROM t)'], null],
    ['union', ['SELECT sum(x) FROM (SELECT 1 AS x UNION ALL SELECT 2 UNION ALL SELECT 3)'], '6'],
    ['lists', ['SELECT list_sum(list_transform(range(10), lambda x: x * 2)), [1, 2, 3][2]'], '90 | 2'],
    ['json', [`SELECT '{"a": {"b": [1, 2, 3]}}'::JSON -> '$.a.b[1]'`], '2'],
    ['subquery', [rows, 'SELECT count(*) FROM t a WHERE i = (SELECT max(i) FROM t b WHERE b.g = a.g)'], '7'],
    ['recursion', ['WITH RECURSIVE r(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM r WHERE n < 100) SELECT sum(n) FROM r'], '5050'],
    ['dates', ["SELECT DATE '2024-02-29' + INTERVAL 1 YEAR, date_diff('day', DATE '2024-01-01', DATE '2025-01-01')"], null],
    ['random', ['SELECT length(uuid()::VARCHAR), random() < 1'], '36 | true'],
    ['transaction', ['CREATE TABLE a(x INT)', 'BEGIN', 'INSERT INTO a VALUES (1)', 'ROLLBACK', 'SELECT count(*) FROM a'], '0'],
    ['threads', ['SET threads = 4', rows, 'SELECT count(DISTINCT k) FROM t'], '100000'],
    ['deep', [`SELECT ${'('.repeat(200)}1${')'.repeat(200)}`], '1'],
    ['csv', ["COPY (SELECT range AS a, 'x' || range AS b FROM range(1000)) TO '/data/a.csv'", "SELECT count(*), sum(a), max(b) FROM '/data/a.csv'"], '1000 | 499500 | x999'],
    ['parquet', ["COPY (SELECT range AS a, 'x' || range AS b FROM range(100000)) TO '/data/a.parquet'", "SELECT count(*), sum(a), max(b) FROM '/data/a.parquet'"], '100000 | 4999950000 | x99999'],
    ['parquet zstd', ["COPY (SELECT range AS a FROM range(100000)) TO '/data/z.parquet' (COMPRESSION zstd)", "SELECT sum(a) FROM '/data/z.parquet'"], '4999950000'],
    ['database file', ["ATTACH '/data/x.db' AS x", 'CREATE TABLE x.t AS SELECT range AS a FROM range(100000)', 'DETACH x', "ATTACH '/data/x.db' AS y", 'SELECT sum(a) FROM y.t'], '4999950000'],
];

const [file, only = ''] = process.argv.slice(2);
const module = await WebAssembly.compile(readFileSync(file));
const folder = mkdtempSync(join(tmpdir(), 'pintaildb-wasm-'));
let failed = 0;
for (const [name, statements, wanted] of cases.filter(([name]) => name.includes(only))) {
    const log = join(folder, 'out.txt');
    const out = openSync(log, 'w');
    const wasi = new WASI({
        version: 'preview1', args: ['pintaildb', ...statements], env: {}, preopens: { '/data': folder },
        stdout: out, stderr: out, returnOnExit: true,
    });
    const started = performance.now();
    let error = '';
    let code = 1;
    try {
        code = wasi.start(await WebAssembly.instantiate(module, wasi.getImportObject()));
    } catch (e) {
        error = `${e}`;
    }
    const time = (performance.now() - started).toFixed(0);
    closeSync(out);
    const lines = readFileSync(log, 'utf8').trimEnd().split('\n');
    const last = lines.at(-1).trim();
    const ok = code === 0 && !error && (wanted === null || last === wanted);
    failed += ok ? 0 : 1;
    // no expected answer is written here for some: their row is shown, to compare with a native build
    console.log(`${ok ? (wanted === null ? 'ran   ' : 'ok    ') : 'FAILED'} ${name} (${time} ms)${ok && wanted !== null ? '' : `: ${last}`}`);
    if (!ok) console.log(`    ${error}\n    ${lines.slice(-6).join('\n    ')}`);
}
rmSync(folder, { recursive: true });
console.log(failed ? `${failed} failed` : 'all passed');
process.exitCode = failed ? 1 : 0;
