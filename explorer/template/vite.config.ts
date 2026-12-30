import react from '@vitejs/plugin-react';
import { defineConfig } from 'vite';

export default defineConfig({
  // the build works at any path
  base: './',
  plugins: [react()],
  build: { chunkSizeWarningLimit: 2000 },
});
