import adapter from '@sveltejs/adapter-static';

/** The site is served under BASE_PATH (`/pintaildb` on GitHub Pages); empty for a local preview. */
const base = process.env.BASE_PATH ?? '';

export default {
	kit: {
		adapter: adapter({ pages: 'build', assets: 'build', fallback: '404.html', strict: true }),
		paths: { base, relative: false },
		prerender: { handleHttpError: 'fail', handleMissingId: 'fail', entries: ['*'] }
	}
};
