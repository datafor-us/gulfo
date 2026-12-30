import { defineConfig } from 'vitest/config';

export default defineConfig({
  resolve: { conditions: ['gulfo-source'] },
  ssr: { resolve: { conditions: ['gulfo-source'] } },
  test: { include: ['packages/*/test/**/*.test.ts', 'app/test/**/*.test.ts'], testTimeout: 20_000 },
});
