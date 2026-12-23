import { defineConfig } from '@playwright/test';

// E2E against a running instance. Default target is the local DISABLE_AUTH
// smoke instance (dev user):  docker run ... -p 3001:3000 -e DISABLE_AUTH=true homepage:local
// Override with BASE_URL. Real Zitadel login test runs only with E2E_REAL_LOGIN=1.
export default defineConfig({
  testDir: './e2e',
  timeout: 35_000,
  expect: { timeout: 10_000 },
  workers: 1,
  reporter: [['list']],
  use: {
    baseURL: process.env.BASE_URL || 'http://localhost:3001',
    trace: 'retain-on-failure',
  },
  projects: [
    { name: 'desktop', use: { viewport: { width: 1280, height: 800 } } },
    { name: 'mobile', use: { viewport: { width: 390, height: 844 }, isMobile: true, hasTouch: true } },
  ],
});
