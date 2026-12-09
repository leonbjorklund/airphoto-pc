import { svelte } from '@sveltejs/vite-plugin-svelte';
import { defineConfig } from 'vite';

export default defineConfig({
  plugins: [svelte()],
  // devUrl in app/tauri.conf.json expects this port.
  server: { strictPort: true },
  // build.ps1 adds dist/.vite/license.md to the installer's third-party notices.
  build: { license: true },
});
