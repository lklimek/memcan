import { githubSignInUrl } from '../auth.js';
import { append, el, shortId } from '../components.js';
import { parseRoute, safeReturnTo } from '../router.js';

const LOGIN_ERRORS = new Map([
  ['state_mismatch', 'The sign-in request expired or belongs to another tab. Try again.'],
  ['login_not_allowed', 'This GitHub account is not allowed to sign in.'],
  ['login_cancelled', 'GitHub sign-in was cancelled.'],
  ['oauth_failed', 'GitHub sign-in failed. Try again.'],
  ['login_busy', 'The server is handling too many sign-in requests. Try again shortly.'],
]);

function describeTarget(returnTo) {
  if (!returnTo) return null;
  const route = parseRoute(new URL(returnTo, location.origin).pathname);
  if (route.name === 'task') return `You will return to: task ${shortId(route.id)}`;
  if (route.name === 'dashboard') return 'You will return to: the dashboard';
  return 'You will return to: the task list';
}

export function render(main, ctx) {
  ctx.setTitle('Sign in');
  const returnTo = safeReturnTo(ctx.params.get('returnTo'));
  if (ctx.signedIn) {
    ctx.navigate(returnTo ?? '/ui/tasks', { replace: true });
    return {};
  }
  const notice = ctx.takeNotice();
  append(main, el('h1', { tabindex: '-1' }, 'Sign in to MemCan'));
  if (notice) append(main, el('p', { class: notice.kind === 'error' ? 'banner warning' : 'banner', role: 'status' }, notice.text));

  if (ctx.logoutStatus) {
    if (ctx.logoutStatus === 'pending') {
      append(main, el('p', { role: 'status' }, 'Signing out…'));
    } else {
      append(main,
        el('p', { role: 'alert' }, 'Sign-out could not be confirmed. Your session may still be active.'),
        el('button', { type: 'button', class: 'button primary', onclick: ctx.retryLogout }, 'Retry sign-out'),
      );
    }
    ctx.focusHeading();
    return {};
  }

  if (!ctx.publicOrigin) {
    append(
      main,
      el(
        'div',
        { class: 'panel' },
        el('h2', {}, 'Sign-in unavailable'),
        el('p', {}, 'The server’s sign-in settings could not be checked. Reload the page to try again.'),
        el('p', {}, el('button', { type: 'button', class: 'button primary', onclick: () => location.reload() }, 'Reload')),
      ),
    );
    ctx.focusHeading();
    return {};
  }

  if (ctx.publicOrigin !== location.origin) {
    const url = new URL('/ui/login', ctx.publicOrigin);
    if (returnTo) url.searchParams.set('returnTo', returnTo);
    append(main, el('a', { class: 'button primary', href: url.href }, 'Continue to MemCan sign-in'));
    ctx.focusHeading();
    return {};
  }

  const error = LOGIN_ERRORS.get(ctx.params.get('login_error'));
  const target = describeTarget(returnTo);
  append(
    main,
    el(
      'div',
      { class: 'panel login-panel' },
      error ? el('p', { class: 'banner warning', role: 'alert' }, error) : null,
      el('a', { class: 'button primary', href: githubSignInUrl(returnTo) }, 'Sign in with GitHub'),
      target ? el('p', { class: 'muted' }, target) : null,
    ),
  );
  ctx.focusHeading();
  return {};
}
