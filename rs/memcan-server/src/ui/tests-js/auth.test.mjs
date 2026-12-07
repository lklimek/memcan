import { test } from 'node:test';
import assert from 'node:assert/strict';
import { createAuth, githubSignInUrl, sessionAuth } from '../static/auth.js';
import { McpError } from '../static/mcp.js';

function json(body, status = 200, headers = {}) {
  return new Response(JSON.stringify(body), { status, headers: { 'content-type': 'application/json', ...headers } });
}

function recorder(reply, options = {}) {
  const calls = [];
  const delays = [];
  const fetch = async (url, init) => {
    calls.push({ url, init, headers: new Headers(init.headers) });
    return reply(url, init, calls.length);
  };
  const sleep = async (ms) => {
    delays.push(ms);
  };
  return { calls, delays, auth: createAuth({ fetch, sleep, ...options }) };
}

test('session bootstrap is a same-origin GET that never sends credentials of its own', async () => {
  const { calls, auth } = recorder(() => json({ authenticated: false, insecureHttpAllowed: true }));
  assert.deepEqual(await auth.session(), { authenticated: false, insecureHttpAllowed: true });
  const [call] = calls;
  assert.equal(call.url, '/ui/auth/session');
  assert.equal(call.init.method, 'GET');
  assert.equal(call.init.credentials, 'same-origin');
  assert.equal(call.init.redirect, 'error');
  assert.equal(call.init.cache, 'no-store');
  assert.equal(call.headers.get('authorization'), null);
  assert.equal(call.headers.get('x-csrf-token'), null);
});

test('an authenticated bootstrap must carry a CSRF token', async () => {
  const ok = recorder(() => json({ authenticated: true, username: 'u', role: 'viewer', csrfToken: 't' }));
  assert.equal((await ok.auth.session()).username, 'u');
  const bad = recorder(() => json({ authenticated: true }));
  await assert.rejects(bad.auth.session(), (e) => e instanceof McpError && e.category === 'protocol');
  const garbage = recorder(() => new Response('<html>', { headers: { 'content-type': 'text/html' } }));
  await assert.rejects(garbage.auth.session(), (e) => e.category === 'protocol');
});

test('GitHub sign-in is a browser navigation that carries the task route', () => {
  const target = '/ui/tasks/abc?project=memcan';
  assert.equal(githubSignInUrl(null), '/ui/auth/github/login');
  const login = new URL(githubSignInUrl(target), 'https://memcan.example');
  assert.equal(login.pathname, '/ui/auth/github/login');
  assert.equal(login.searchParams.get('returnTo'), target);
  assert.equal(githubSignInUrl('//example.com'), '/ui/auth/github/login');
});

test('logout and activity send the CSRF token; an expired session reads as sign-in required', async () => {
  const { calls, auth } = recorder((url) => (url.endsWith('logout') ? new Response(null, { status: 204 }) : json({ error: 'unauthenticated' }, 401)));
  assert.equal(await auth.logout('tok'), null);
  await assert.rejects(auth.activity('tok'), (e) => e.category === 'auth' && e.message === 'Session expired. Sign in to continue.');
  assert.deepEqual(calls.map((c) => [c.url, c.init.method, c.headers.get('x-csrf-token')]), [
    ['/ui/auth/logout', 'POST', 'tok'],
    ['/ui/auth/activity', 'POST', 'tok'],
  ]);
});

test('session transport auth sends only the CSRF header with same-origin cookies', () => {
  const auth = sessionAuth('tok');
  assert.deepEqual(auth.headers(), { 'X-CSRF-Token': 'tok' });
  assert.equal(auth.credentials, 'same-origin');
});

test('a throttled or unreachable session bootstrap is retried, honouring Retry-After', async () => {
  const limited = recorder((url, init, n) =>
    n === 1 ? new Response('Too Many Requests', { status: 429, headers: { 'retry-after': '2' } }) : json({ authenticated: false }),
  );
  assert.deepEqual(await limited.auth.session(), { authenticated: false });
  assert.deepEqual(limited.delays, [2000]);

  const bursty = recorder((url, init, n) => (n < 3 ? new Response('No bursty traffic allowed', { status: 429 }) : json({ authenticated: false })));
  await bursty.auth.session();
  assert.deepEqual(bursty.delays, [1000, 3000]);

  const down = recorder(() => new Response('', { status: 503 }));
  await assert.rejects(down.auth.session(), (e) => e.category === 'unavailable');
  assert.equal(down.calls.length, 3);

  const long = recorder(() => new Response('', { status: 429, headers: { 'retry-after': '600' } }));
  await assert.rejects(long.auth.session(), (e) => e.category === 'throttled' && e.retryAfter === 600);
  assert.deepEqual(long.delays, [], 'never waits beyond 30 s');
});

test('logout requires the backend revocation acknowledgement', async () => {
  const unexpected = recorder(() => new Response('OK'));
  await assert.rejects(unexpected.auth.logout('tok'), (e) => e.category === 'protocol');
});

test('logout recovers a rotated CSRF token and can confirm an already signed-out browser', async () => {
  const rotated = recorder((url, init, n) => [
    json({ error: 'csrf' }, 403), json({ authenticated: true, csrfToken: 'current' }), new Response(null, { status: 204 }),
  ][n - 1]);
  await rotated.auth.logout('previous');
  assert.equal(rotated.calls[2].headers.get('x-csrf-token'), 'current');
  const absent = recorder(() => json({ authenticated: false }));
  await absent.auth.logout();
  assert.deepEqual(absent.calls.map((call) => call.url), ['/ui/auth/session']);
});
