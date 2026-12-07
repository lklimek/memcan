// Dev-only browser scenario: plain-HTTP warning and GitHub sign-in on a non-loopback host name.
// Usage: PLAYWRIGHT_CORE=/path/to/playwright-core node insecure-http-check.mjs http://127.0.0.1:8199
// The mock must allow plain-HTTP sign-in (no MOCK_SECURE). memcan.test resolves to 127.0.0.1.

import assert from 'node:assert/strict';

const { chromium } = await import(`${process.env.PLAYWRIGHT_CORE}/index.mjs`);
const port = new URL(process.argv[2] ?? 'http://127.0.0.1:8199').port;
const BASE = `http://memcan.test:${port}`;
const browser = await chromium.launch({
  executablePath: process.env.CHROMIUM || undefined,
  args: ['--host-resolver-rules=MAP memcan.test 127.0.0.1'],
});
const step = (name) => process.stdout.write(`• ${name}\n`);
const warning = (page) => page.locator('.banner.warning', { hasText: 'Unencrypted connection' });
const loginLink = (page) => page.getByRole('link', { name: 'Sign in with GitHub' });

try {
  step('allowed plain HTTP: one warning before and after sign-in');
  {
    const page = await browser.newPage();
    await page.goto(`${BASE}/ui/login`);
    await loginLink(page).waitFor();
    assert.equal(await warning(page).count(), 1);
    await loginLink(page).click();
    await page.waitForURL(/\/ui\/tasks/);
    await page.getByRole('button', { name: 'Sign out' }).waitFor();
    assert.equal(await warning(page).count(), 1, 'warning stays while signed in');
    await page.close();
  }

  step('unchecked sign-in status: warning shown, no sign-in link, real cause only');
  {
    const page = await browser.newPage();
    await page.route('**/ui/auth/session', (route) => route.fulfill({ status: 503, body: 'down' }));
    await page.goto(`${BASE}/ui/login`);
    await page.getByRole('heading', { name: 'Sign-in unavailable' }).waitFor({ timeout: 15000 });
    assert.equal(await loginLink(page).count(), 0, 'no sign-in over HTTP before the server confirmed it allows that');
    assert.equal(await warning(page).count(), 1);
    const text = await page.locator('main').innerText();
    assert.match(text, /could not be reached|unavailable/);
    assert.doesNotMatch(text, /HTTPS required/);
    await page.close();
  }

  step('an HTTP task bookmark continues to the configured HTTPS sign-in page');
  {
    const page = await browser.newPage();
    await page.route('**/ui/auth/session', (route) =>
      route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ authenticated: false, insecureHttpAllowed: false, publicOrigin: 'https://memcan.example' }) }),
    );
    const target = '/ui/tasks/abc?project=memcan';
    await page.route('https://memcan.example/ui/login?*', (route) => route.fulfill({ contentType: 'text/html', body: 'Canonical login' }));
    await page.goto(`${BASE}${target}`);
    await page.getByRole('link', { name: 'Continue to MemCan sign-in' }).click();
    const canonical = new URL(page.url());
    assert.equal(canonical.origin, 'https://memcan.example');
    assert.equal(canonical.pathname, '/ui/login');
    assert.equal(canonical.searchParams.get('returnTo'), target);
    assert.equal(await loginLink(page).count(), 0);
    await page.close();
  }
  console.log('PASS');
} finally {
  await browser.close();
}
