import { defineConfig } from 'vite';
import { svelte } from '@sveltejs/vite-plugin-svelte';

// `npm run dev` serves the app on :5173 and passes /api to the notebook server. Start that one with
// `cargo run -p pintail-notebook -- --no-browser`, then open :5173 with the token it prints.
export default defineConfig({
  plugins: [svelte()],
  server: {
    proxy: {
      '/api': { target: `http://127.0.0.1:${process.env.PINTAIL_NOTEBOOK_PORT ?? 8765}`, changeOrigin: true },
    },
  },
  // CodeMirror and Arrow make one chunk of about 650 kB (about 200 kB gzipped), loaded once from this machine
  build: { outDir: 'dist', emptyOutDir: true, sourcemap: false, chunkSizeWarningLimit: 1000 },
});
