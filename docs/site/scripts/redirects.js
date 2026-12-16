// Writes a small page at each address the mdBook site had (`data/csv.html`, `sql/index.html` for a section,
// `index.html` of the manual, `print.html`) that sends the reader to the page's new address, so links into
// the old site keep working. Runs after `vite build`, before Pagefind, which skips these pages.

import fs from 'node:fs';
import path from 'node:path';

const BUILD = path.resolve('build');
const SOURCE = path.resolve('../manual/src');
const base = process.env.BASE_PATH ?? '';

function route(file) {
	if (file === 'README.md') return '/manual/';
	return '/' + file.replace(/README\.md$/, '').replace(/\.md$/, '/');
}

function write(oldPath, target) {
	const out = path.join(BUILD, oldPath);
	if (fs.existsSync(out)) return; // a page of the new site is there
	fs.mkdirSync(path.dirname(out), { recursive: true });
	const url = base + target;
	fs.writeFileSync(
		out,
		`<!doctype html><meta charset="utf-8"><title>Moved</title><link rel="canonical" href="${url}">` +
			`<meta http-equiv="refresh" content="0; url=${url}">` +
			`<script>location.replace(${JSON.stringify(url)} + location.hash)</script>` +
			`<p>This page is now at <a href="${url}">${url}</a>.</p>\n`
	);
}

const summary = fs.readFileSync(path.join(SOURCE, 'SUMMARY.md'), 'utf8');
let count = 0;
for (const [, file] of summary.matchAll(/\]\(([^)]+\.md)\)/g)) {
	const old = file === 'README.md' ? null : file.replace(/README\.md$/, 'index.html').replace(/\.md$/, '.html');
	if (old) {
		write(old, route(file));
		count++;
	}
}
write('print.html', '/manual/');
console.log(`redirects: ${count + 1} old addresses`);
