// Dev-only browser scenario: a second tab after the first tab signs in again.
// Usage: PLAYWRIGHT_CORE=/path/to/playwright-core node multitab-check.mjs http://127.0.0.1:8199
// Expected (design §12: "Other tabs clear on next 401"): the stale tab either adopts the new
// session silently or shows the session-expired notice, never the network-policy denial.

import assert from 'node:assert/strict';

const { chromium } = await import(`${process.env.PLAYWRIGHT_CORE}/index.mjs`);
const BASE = process.argv[2] ?? 'http://127.0.0.1:8199';
const browser = await chromium.launch({ executablePath: process.env.CHROMIUM || undefined });
const context = await browser.newContext();
const tabA = await context.newPage();
const tabB = await context.newPage();

const signIn = async (page) => {
  await page.getByRole('link', { name: 'Sign in with GitHub' }).click();
  await page.waitForURL(/\/ui\/tasks/);
};

try {
  await tabA.goto(`${BASE}/ui/login`);
  await signIn(tabA);
  await tabB.goto(`${BASE}/ui/tasks`);
  await tabB.getByRole('button', { name: 'Sign out' }).waitFor();

  // Tab A signs out and back in: the shared cookie now names a new session with a new CSRF token.
  await tabA.getByRole('button', { name: 'Sign out' }).click();
  await tabA.waitForURL(/\/ui\/login/);
  await signIn(tabA);

  // Tab B still holds the old CSRF token in memory.
  const currentToken = await tabA.evaluate(async () => (await (await fetch('/ui/auth/session')).json()).csrfToken);
  assert.ok(currentToken);
  const outcome = Promise.race([
    tabB.waitForResponse(async (response) => {
      const request = response.request();
      if (!response.url().endsWith('/ui/api/mcp') || !response.ok() || request.headers()['x-csrf-token'] !== currentToken) return false;
      if (request.postDataJSON()?.method !== 'tools/call') return false;
      return Boolean((await response.json()).result);
    }).then(() => 'restored'),
    tabB.waitForURL(/\/ui\/login\?returnTo=/).then(() => 'expired'),
  ]);
  await tabB.getByRole('button', { name: 'Refresh' }).click();
  if (await outcome === 'restored') {
    await tabB.getByText('scan complete').waitFor();
    assert.equal(new URL(tabB.url()).pathname, '/ui/tasks');
  } else {
    await tabB.getByText(/^(Session expired|Your session changed in another tab)\. Sign in to continue\.$/).waitFor();
    assert.equal(new URL(tabB.url()).searchParams.get('returnTo'), '/ui/tasks');
  }
  console.log('PASS');
} finally {
  await browser.close();
}
