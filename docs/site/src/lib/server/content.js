// The manual's pages, read from docs/manual/src at build time: the navigation from SUMMARY.md, and each page
// rendered from Markdown to HTML with highlighted code, heading ids and links between pages turned into the
// site's routes.

import fs from 'node:fs';
import path from 'node:path';
import MarkdownIt from 'markdown-it';
import { createHighlighter } from 'shiki';
import { base } from '$app/paths';
import { benchmarkChart } from './benchmark.js';

const SOURCE = path.resolve(process.cwd(), '../manual/src');
const ROOT = path.resolve(process.cwd(), '../..');
const REPOSITORY = 'https://github.com/pintaildb/pintaildb';
const LANGUAGES = ['sql', 'bash', 'rust', 'toml', 'python', 'c', 'json', 'yaml'];

const highlighter = await createHighlighter({ themes: ['github-light', 'github-dark'], langs: LANGUAGES });

/** The route of a page of the manual: `data/csv.md` is `/data/csv/`, `sql/README.md` is `/sql/`, and the
 * manual's own README is `/manual/`. Every page is a folder with an index.html, which any static host serves. */
export function routeOf(file) {
	if (file === 'README.md') return '/manual/';
	return '/' + file.replace(/README\.md$/, '').replace(/\.md$/, '/');
}

/** SUMMARY.md as parts, each with its chapters (one level of children), and the pages in reading order. */
function readSummary() {
	const lines = fs.readFileSync(path.join(SOURCE, 'SUMMARY.md'), 'utf8').split('\n');
	const parts = [];
	const order = [];
	let part = { title: null, items: [] };
	parts.push(part);
	for (const line of lines) {
		const heading = line.match(/^#\s+(.+)/);
		if (heading) {
			if (heading[1].trim() === 'Summary') continue;
			part = { title: heading[1].trim(), items: [] };
			parts.push(part);
			continue;
		}
		const link = line.match(/^(\s*)(?:-\s+)?\[([^\]]+)\]\(([^)]+)\)/);
		if (!link) continue;
		const item = { title: link[2], route: routeOf(link[3]), file: link[3], children: [] };
		order.push(item);
		if (link[1].length > 0 && part.items.length > 0) part.items.at(-1).children.push(item);
		else part.items.push(item);
	}
	return { parts: parts.filter((p) => p.items.length > 0), order };
}

export const summary = readSummary();

/** The file of each route. */
const files = new Map(summary.order.map((p) => [p.route, p.file]));

/** The id mdBook gives a heading, so links to `page.md#some-heading` keep working. */
function slug(text) {
	return text
		.toLowerCase()
		.replace(/<[^>]*>/g, '')
		.replace(/[^\p{L}\p{N}\s_-]/gu, '')
		.trim()
		.replace(/\s/g, '-');
}

function escape(text) {
	return text.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;').replace(/"/g, '&quot;');
}

/** A relative link of the manual (`../data/csv.md#options`, `types/index.html`) as a route of the site. */
function rewriteLink(href, fromFile) {
	if (/^[a-z]+:/i.test(href) || href.startsWith('#')) return href;
	if (href.startsWith('/')) return base + href;
	const [target, fragment] = href.split('#');
	if (!/\.(md|html)$/.test(target)) return href;
	let file = path.posix.normalize(path.posix.join(path.posix.dirname(fromFile), target));
	file = file.replace(/(^|\/)index\.html$/, '$1README.md').replace(/\.html$/, '.md');
	return base + routeOf(file) + (fragment ? '#' + fragment : '');
}

function markdown(fromFile, toc) {
	const md = new MarkdownIt({ html: true, linkify: false, typographer: false });

	md.renderer.rules.fence = (tokens, i) => {
		const token = tokens[i];
		const lang = token.info.trim().split(/[\s,]/)[0] || 'text';
		const code = token.content.replace(/\n$/, '');
		const label = { sql: 'SQL', bash: 'Shell', rust: 'Rust', toml: 'TOML', python: 'Python', c: 'C', json: 'JSON', yaml: 'YAML' }[lang];
		if (!LANGUAGES.includes(lang)) {
			// output of the example above it, or plain text
			return `<div class="code result" data-pagefind-ignore><pre><code>${escape(code)}</code></pre></div>\n`;
		}
		const html = highlighter.codeToHtml(code, {
			lang,
			themes: { light: 'github-light', dark: 'github-dark' },
			defaultColor: false
		});
		return `<div class="code" data-lang="${lang}"><div class="code-bar" data-pagefind-ignore><span>${label}</span><button class="copy" type="button" aria-label="Copy code">Copy</button></div>${html}</div>\n`;
	};

	const seen = new Map();
	md.core.ruler.push('heading_ids', (state) => {
		const tokens = state.tokens;
		for (let i = 0; i < tokens.length; i++) {
			if (tokens[i].type !== 'heading_open') continue;
			const inline = tokens[i + 1];
			const text = inline.children.map((t) => t.content).join('');
			let id = slug(text);
			const count = seen.get(id) ?? 0;
			seen.set(id, count + 1);
			if (count > 0) id = `${id}-${count}`;
			tokens[i].attrSet('id', id);
			const level = Number(tokens[i].tag.slice(1));
			if (level === 2 || level === 3) toc.push({ id, text, level });
		}
	});

	md.renderer.rules.heading_close = (tokens, i, options, env, self) => {
		const open = tokens.findLast((t, j) => j < i && t.type === 'heading_open');
		const level = Number(tokens[i].tag.slice(1));
		const anchor = level > 1 ? `<a class="anchor" href="#${open.attrGet('id')}" aria-hidden="true" data-pagefind-ignore>#</a>` : '';
		return anchor + self.renderToken(tokens, i, options);
	};

	const linkOpen = md.renderer.rules.link_open ?? ((tokens, i, options, env, self) => self.renderToken(tokens, i, options));
	md.renderer.rules.link_open = (tokens, i, options, env, self) => {
		const href = tokens[i].attrGet('href');
		if (href) {
			tokens[i].attrSet('href', rewriteLink(href, fromFile));
			if (/^https?:/.test(href)) tokens[i].attrSet('rel', 'noopener');
		}
		return linkOpen(tokens, i, options, env, self);
	};

	// An image of the repository goes into the page itself. Of `name-light.svg` with a `name-dark.svg` next to it, the
	// page has both and the theme shows one (app.css).
	md.renderer.rules.image = (tokens, i) => {
		const src = tokens[i].attrGet('src');
		const alt = escape(tokens[i].content);
		if (/^[a-z]+:/i.test(src)) return `<img src="${escape(src)}" alt="${alt}">`;
		const file = path.join(SOURCE, path.dirname(fromFile), src);
		const tag = (name, theme) => {
			const type = { '.svg': 'image/svg+xml', '.png': 'image/png' }[path.extname(name)];
			if (!type) throw new Error(`${fromFile}: ${src} is not an SVG or PNG image`);
			return `<img${theme} src="data:${type};base64,${fs.readFileSync(name).toString('base64')}" alt="${alt}">`;
		};
		const dark = file.replace(/-light(\.\w+)$/, '-dark$1');
		const images =
			dark !== file && fs.existsSync(dark)
				? tag(file, ' class="for-light"') + tag(dark, ' class="for-dark"')
				: tag(file, '');
		return `<span class="picture">${images}</span>`;
	};

	md.renderer.rules.table_open = () => '<div class="table-wrap"><table>\n';
	md.renderer.rules.table_close = () => '</table></div>\n';
	return md;
}

const INCLUDE = /^<!-- include: (\S+) -->$/m;

/** The text of a file at the top of the repository, for a page with an `<!-- include: FILE -->` line: without its
 * title, as the page has its own, and with its links to other files of the repository going to GitHub. */
function included(file) {
	return fs
		.readFileSync(path.join(ROOT, file), 'utf8')
		.replace(/^# .*\n/, '')
		.replace(/\]\((?![a-z]+:|#)([^)]+)\)/gi, `](${REPOSITORY}/blob/main/$1)`);
}

/** The line of a page where the chart of the benchmark results goes. */
const CHART = '<!-- benchmark chart -->';

/** The newest released version: the first section of the changelog that has a number. */
export function latestVersion() {
	const version = fs.readFileSync(path.join(ROOT, 'CHANGELOG.md'), 'utf8').match(/^## (\d+\.\d+\.\d+)$/m)?.[1];
	if (!version) throw new Error('CHANGELOG.md has no section of a version');
	return version;
}

/** A page of the manual, rendered, with what the layout around it needs. */
export function page(route) {
	const file = files.get(route);
	const text = fs.readFileSync(path.join(SOURCE, file), 'utf8');
	const include = text.match(INCLUDE)?.[1];
	const source = text.replace(INCLUDE, (_, name) => included(name));
	const toc = [];
	const html = markdown(file, toc).render(source).replace(CHART, () => benchmarkChart());
	const title = source.match(/^#\s+(.+)$/m)?.[1] ?? summary.order.find((p) => p.route === route)?.title ?? 'PintailDB';
	const index = summary.order.findIndex((p) => p.route === route);
	const neighbour = (p) => (p ? { title: p.title, route: p.route } : null);
	const part = summary.parts.find((p) => p.items.some((i) => i.route === route || i.children.some((c) => c.route === route)));
	return {
		route,
		title,
		part: part?.title ?? null,
		html,
		toc,
		prev: neighbour(summary.order[index - 1]),
		next: neighbour(summary.order[index + 1]),
		editUrl: `${REPOSITORY}/edit/main/${include ?? `docs/manual/src/${file}`}`
	};
}

/** Every route of the manual, for prerendering. */
export function routes() {
	return [...files.keys()];
}

/** A Markdown text rendered as the manual's pages are, with its table of contents. `fromFile` is where the text lives in
 * the repository, so its relative links resolve as they do on the manual's pages. */
export function renderMarkdown(text, fromFile) {
	const toc = [];
	const html = markdown(fromFile, toc).render(text);
	return { html, toc };
}

/** Highlighted HTML of a piece of code, as on the pages. */
export function highlight(code, lang) {
	return highlighter.codeToHtml(code, { lang, themes: { light: 'github-light', dark: 'github-dark' }, defaultColor: false });
}
