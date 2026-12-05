import react from '@vitejs/plugin-react';
import tailwindcss from '@tailwindcss/vite';
import { defineConfig } from 'vite';
import developmentConfig from './src-tauri/tauri.dev.conf.json' with { type: 'json' };

const devCsp = process.platform === 'win32'
  ? developmentConfig.app.security.devCsp.replace(
    "connect-src 'self' ipc: ws://127.0.0.1:1420;",
    "connect-src 'self' ipc: http://ipc.localhost ws://127.0.0.1:1420;",
  )
  : developmentConfig.app.security.devCsp;

export default defineConfig({
  plugins: [react(), tailwindcss()],
  build: {
    rolldownOptions: {
      output: {
        codeSplitting: {
          groups: [{ name: 'vendor', test: /node_modules/ }],
        },
      },
    },
  },
  server: {
    host: '127.0.0.1',
    port: 1420,
    strictPort: true,
    headers: { 'Content-Security-Policy': devCsp },
    watch: { ignored: ['**/src-tauri/**'] },
  },
});
