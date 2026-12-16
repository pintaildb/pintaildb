import { error } from '@sveltejs/kit';
import { page, routes } from '$lib/server/content.js';

export function entries() {
	return routes().map((route) => ({ path: route.slice(1, -1) }));
}

export function load({ params }) {
	const route = '/' + params.path.replace(/\/$/, '') + '/';
	if (!routes().includes(route)) error(404, 'Not found');
	return { page: page(route) };
}
