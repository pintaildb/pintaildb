import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';
import { readFileSync } from 'node:fs';

// the page's own version, apart from PintailDB's: the status bar shows both
const { version } = JSON.parse(readFileSync(new URL('./package.json', import.meta.url), 'utf8'));

// `npm run dev` serves the app on :5173 and passes /api to the notebook server. Start that one with
// `cargo run -p pintaildb-notebook -- --no-browser`, then open :5173 with the token it prints.
export default defineConfig({
  plugins: [svelte()],
  define: { __NOTEBOOK_VERSION__: JSON.stringify(version) },
  server: {
    proxy: {
      '/api': { target: `http://127.0.0.1:${process.env.PINTAILDB_NOTEBOOK_PORT ?? 8765}`, changeOrigin: true, configure: (proxy) => proxy.on('proxyReq', (request) => request.removeHeader('origin')) }, // the server refuses other origins
    },
  },
  // Svelte, CodeMirror and Arrow make the page's chunk of about 830 kB (265 kB gzipped), loaded once from this machine;
  // Markdown editing (180 kB) and the charts (240 kB) are chunks of their own, loaded when first used
  build: {
    outDir: 'dist',
    emptyOutDir: true,
    sourcemap: false,
    chunkSizeWarningLimit: 1000,
    // browsers with light-dark(): the colours stay light-dark() pairs, which follow the page's color-scheme (the
    // theme switch); for older targets the CSS minifier rewrites them to follow only the system's setting
    cssTarget: ['chrome123', 'edge123', 'firefox120', 'safari17.5'],
  },
});
