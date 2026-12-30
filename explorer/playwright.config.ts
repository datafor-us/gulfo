import { defineConfig, devices } from '@playwright/test';

// `npm run demo`, `npm run build`, then `cargo build --release -p gulfo-server` come first
const PORT = Number(process.env.PORT ?? 8099);
// the example viewer's own server
const EXAMPLE = PORT + 10;
const bin = process.env.GULFO_SERVER ?? '../target/release/gulfo-server';
const soft = { args: ['--use-gl=angle', '--use-angle=swiftshader', '--enable-unsafe-swiftshader'] };

export default defineConfig<{ example: string }>({
  testDir: 'e2e',
  fullyParallel: true,
  forbidOnly: !!process.env.CI,
  retries: process.env.CI ? 1 : 0,
  workers: process.env.CI ? 2 : 4,
  reporter: process.env.CI ? [['github'], ['html', { open: 'never' }]] : 'list',
  use: { example: `http://127.0.0.1:${EXAMPLE}/explorer/`, baseURL: `http://127.0.0.1:${PORT}/explorer/`, viewport: { width: 1280, height: 800 }, trace: 'retain-on-failure' },
  projects: [
    { name: 'chromium', use: { ...devices['Desktop Chrome'], viewport: { width: 1280, height: 800 }, launchOptions: soft } },
    // without a window Firefox has no WebGL on machines with no graphics: use `xvfb-run` there
    {
      name: 'firefox',
      use: {
        ...devices['Desktop Firefox'],
        viewport: { width: 1280, height: 800 },
        headless: false,
        launchOptions: { firefoxUserPrefs: { 'webgl.force-enabled': true } },
      },
    },
  ],
  webServer: [
    { port: PORT, options: '' },
    { port: EXAMPLE, options: '--explorer example/dist' },
  ].map(({ port, options }) => ({
    command: `${bin} serve demo --addr 127.0.0.1:${port} --cors-origin http://localhost:${port} ${options}`,
    url: `http://127.0.0.1:${port}/explorer/`,
    reuseExistingServer: false,
  })),
});
