import { defineConfig } from '@playwright/test';
import { resolveSiteEnv } from './scripts/lib/site-defaults.mjs';

const { base: basePath } = resolveSiteEnv();
const normalizedBase = basePath === '/' ? '' : `/${basePath.replace(/^\/+|\/+$/g, '')}`;
const chromeExecutable = process.env.PLAYWRIGHT_CHROME_PATH;

export default defineConfig({
  testDir: './tests',
  testMatch: '*.spec.ts',
  timeout: 30_000,
  use: {
    baseURL: `http://127.0.0.1:4321${normalizedBase}`,
    ...(chromeExecutable ? { launchOptions: { executablePath: chromeExecutable } } : {}),
  },
  webServer: {
    command: 'node scripts/run-astro.mjs preview --host 127.0.0.1 --port 4321',
    url: `http://127.0.0.1:4321${normalizedBase}/`,
    reuseExistingServer: !process.env.CI,
    timeout: 60_000,
  },
});
