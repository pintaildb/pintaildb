import { highlight, latestVersion } from '$lib/server/content.js';
import { benchmarkChart } from '$lib/server/benchmark.js';

const QUERY = `CALL dbgen(sf = 0.1);   -- generate the TPC-H tables

SELECT l_returnflag AS flag,
       count(*) AS line_items,
       round(avg(l_extendedprice), 2) AS avg_price
FROM lineitem
GROUP BY ALL
ORDER BY flag;`;

const RESULT = `┌─────────┬────────────┬───────────┐
│  flag   │ line_items │ avg_price │
│ varchar │   int64    │  double   │
├─────────┼────────────┼───────────┤
│ A       │     147790 │  36002.12 │
│ N       │     304481 │  35986.56 │
│ R       │     148301 │  35994.03 │
└─────────┴────────────┴───────────┘`;

const INSTALL = {
	python: { label: 'Python', code: 'pip install pintaildb', lang: 'bash' },
	shell: {
		label: 'Shell',
		code: 'wget -qO- https://pintaildb.github.io/pintaildb/install.sh | bash\npintaildb',
		lang: 'bash'
	},
	homebrew: { label: 'Homebrew', code: 'brew install pintaildb/tap/pintaildb\npintaildb', lang: 'bash' },
	rust: { label: 'Rust', code: '[dependencies]\npintaildb = { git = "https://github.com/pintaildb/pintaildb" }', lang: 'toml' }
};

export function load() {
	return {
		version: latestVersion(),
		query: highlight(QUERY, 'sql'),
		result: RESULT,
		chart: benchmarkChart(),
		install: Object.entries(INSTALL).map(([id, i]) => ({ id, label: i.label, html: highlight(i.code, i.lang), code: i.code }))
	};
}
