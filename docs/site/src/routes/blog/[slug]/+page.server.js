import { error } from '@sveltejs/kit';
import { post, slugs } from '$lib/server/blog.js';

export function entries() {
	return slugs().map((slug) => ({ slug }));
}

export function load({ params }) {
	const found = post(params.slug);
	if (!found) error(404, 'Not found');
	return { post: found };
}
