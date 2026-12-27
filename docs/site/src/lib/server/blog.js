// The blog's posts, read from docs/blog at build time: one Markdown file per post, named `slug.md`, with a front
// matter block at its top that gives the title, the date (YYYY-MM-DD) and a summary for the list of posts.

import fs from 'node:fs';
import path from 'node:path';
import { renderMarkdown } from '$lib/server/content.js';

const SOURCE = path.resolve(process.cwd(), '../blog');
const REPOSITORY = 'https://github.com/pintaildb/pintaildb';

/** The front matter of a post: `key: value` lines between two `---` lines at the top of the file. */
function frontMatter(text, file) {
	const match = text.match(/^---\n([\s\S]*?)\n---\n/);
	if (!match) throw new Error(`${file} has no front matter`);
	const fields = {};
	for (const line of match[1].split('\n')) {
		const field = line.match(/^(\w+):\s*(.*)$/);
		if (field) fields[field[1]] = field[2].trim().replace(/^"(.*)"$/, '$1');
	}
	for (const key of ['title', 'date', 'summary']) {
		if (!fields[key]) throw new Error(`${file} has no ${key}`);
	}
	if (!/^\d{4}-\d{2}-\d{2}$/.test(fields.date)) throw new Error(`${file}: date must be YYYY-MM-DD`);
	return { fields, body: text.slice(match[0].length) };
}

/** Every post, newest first. */
export const posts = fs
	.readdirSync(SOURCE)
	.filter((file) => file.endsWith('.md'))
	.map((file) => {
		const { fields, body } = frontMatter(fs.readFileSync(path.join(SOURCE, file), 'utf8'), file);
		return { slug: file.replace(/\.md$/, ''), file, title: fields.title, date: fields.date, summary: fields.summary, body };
	})
	.sort((a, b) => (a.date < b.date ? 1 : a.date > b.date ? -1 : a.slug.localeCompare(b.slug)));

/** A post, rendered, with what its page needs. */
export function post(slug) {
	const found = posts.findIndex((p) => p.slug === slug);
	if (found < 0) return null;
	const p = posts[found];
	const { html, toc } = renderMarkdown(p.body, `blog/${p.file}`);
	return {
		slug: p.slug,
		title: p.title,
		date: p.date,
		summary: p.summary,
		html,
		toc,
		// posts are listed newest first; "previous" is the older one
		prev: posts[found + 1] ? { title: posts[found + 1].title, slug: posts[found + 1].slug } : null,
		next: posts[found - 1] ? { title: posts[found - 1].title, slug: posts[found - 1].slug } : null,
		editUrl: `${REPOSITORY}/edit/main/docs/blog/${p.file}`
	};
}

/** Every post's slug, for prerendering. */
export function slugs() {
	return posts.map((p) => p.slug);
}
