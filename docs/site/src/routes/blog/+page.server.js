import { posts } from '$lib/server/blog.js';

export function load() {
	return {
		posts: posts.map(({ slug, title, date, summary }) => ({ slug, title, date, summary }))
	};
}
