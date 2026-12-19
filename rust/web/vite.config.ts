import { defineConfig } from 'vite'
import vue from '@vitejs/plugin-vue'

export default defineConfig({
  plugins: [vue()],
  build: { assetsDir: 'assets', sourcemap: false },
  server: { proxy: { '/v8': 'http://127.0.0.1:8317' } },
})
