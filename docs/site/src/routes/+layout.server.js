import { summary } from '$lib/server/content.js';

export const prerender = true;
export const trailingSlash = 'always';

export function load() {
	return { nav: summary.parts };
}
