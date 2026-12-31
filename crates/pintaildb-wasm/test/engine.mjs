// The module of the JavaScript API in node, without a worker: node test/engine.mjs MODULE.wasm
import { deepStrictEqual, throws } from 'node:assert';
import { readFile } from 'node:fs/promises';
import { Engine } from '../js/engine.js';
import { decodeRows, encodeParameters } from '../js/values.js';

const engine = await Engine.create(await WebAssembly.compile(await readFile(process.argv[2])));
console.log(engine.json({ op: 'open' }));
const { connection } = engine.json({ op: 'connect' });
const rows = (sql, given) =>
  decodeRows(engine.json({ op: 'query', connection, sql, parameters: encodeParameters(given), format: 'rows' })).rows;

deepStrictEqual(rows('SELECT 42 AS a, [1::BIGINT] AS b, ?::VARCHAR AS c', ['x']), [{ a: 42, b: [1n], c: 'x' }]);
engine.files.put('a.csv', 'n\n1\n2\n');
deepStrictEqual(rows("SELECT sum(n)::INTEGER AS s FROM 'a.csv'"), [{ s: 3 }]);
rows("ATTACH 'x.db' AS x; CREATE TABLE x.t AS SELECT range AS a FROM range(1000); DETACH x; ATTACH 'x.db' AS y");
deepStrictEqual(rows('SELECT sum(a) AS s FROM y.t'), [{ s: 499500n }]);
throws(() => rows('SELECT nothing'), /Binder Error/);
for (const sql of ['CALL dsdgen(sf = 0.01)', 'PRAGMA tpch(1)', 'SELECT * FROM tpcds_queries()', 'SELECT * FROM dbgen(sf = 0.01)'])
  throws(() => rows(sql), /does not have the data and queries of TPC-H and TPC-DS/, sql);
throws(() => rows(`SELECT ${'('.repeat(200)}1${')'.repeat(200)}`), /nests too deep/);
deepStrictEqual(rows('SELECT count(*) AS n FROM range(1000000)'), [{ n: 1000000n }]);
console.log('all passed');
