import { defineConfig } from 'vite'
import react from '@vitejs/plugin-react'
export default defineConfig({
  plugins: [react()],
  // single binary embed: output to web/dist served by rust-embed
  build: { outDir: 'dist', emptyOutDir: true, sourcemap: false, target: 'es2020' },
  server: { proxy: { '/api': 'http://localhost:3000', '/auth': 'http://localhost:3000', '/mcp': 'http://localhost:3000', '/.well-known': 'http://localhost:3000', '/oauth': 'http://localhost:3000' } }
})
