//! Web UI sessions, CSRF, and request guards for `/ui/auth/*` and `/ui/api/*`.

mod github;

pub(super) use github::{Github, callback, login};

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Json,
    body::{Body, to_bytes},
    extract::State,
    http::{
        HeaderMap, HeaderValue, StatusCode,
        header::{self, InvalidHeaderValue},
    },
    response::{IntoResponse, Response},
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use bytes::Bytes;
use http_body_util::BodyExt;
use serde_json::json;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::time::Instant;
use tower_http::{
    BoxError,
    timeout::{TimeoutBody, TimeoutError},
};
use tracing::{error, info, warn};

use super::UiState;

const MAX_COOKIE_HEADER_LEN: usize = 4 * 1024;
/// Sessions kept at once; the least recently active one is evicted beyond this.
const MAX_SESSIONS: usize = 256;
const CSRF_HEADER: &str = "x-csrf-token";
const SECURE_COOKIE: &str = "__Host-memcan_ui";
const INSECURE_COOKIE: &str = "memcan_ui";

#[derive(Debug, thiserror::Error)]
pub(super) enum UiError {
    #[error("Sign in to continue.")]
    Unauthenticated,
    #[error("This host name is not allowed. Open MemCan at its configured public URL.")]
    HostNotAllowed,
    #[error("Cross-origin requests are not allowed.")]
    CrossOrigin,
    #[error("The security token is missing or invalid. Reload the page.")]
    Csrf,
    #[error("Requests must be sent as application/json.")]
    UnsupportedMediaType,
    #[error("The request is too large.")]
    PayloadTooLarge,
    #[error("The request body was not received in time.")]
    BodyTimeout,
    #[error("Not found.")]
    NotFound,
    #[error("The server is busy. Retry shortly.")]
    Busy,
    #[error("The MCP service returned an unreadable reply.")]
    Upstream,
    #[error("The server could not create a session.")]
    Random(#[source] getrandom::Error),
    #[error("The server could not build a response header.")]
    Header(#[from] InvalidHeaderValue),
    #[error("The server could not forward the request.")]
    Forward(#[from] axum::http::Error),
}

impl UiError {
    fn status_and_code(&self) -> (StatusCode, &'static str) {
        match self {
            Self::Unauthenticated => (StatusCode::UNAUTHORIZED, "unauthenticated"),
            Self::HostNotAllowed => (StatusCode::FORBIDDEN, "host_not_allowed"),
            Self::CrossOrigin => (StatusCode::FORBIDDEN, "cross_origin"),
            Self::Csrf => (StatusCode::FORBIDDEN, "csrf"),
            Self::UnsupportedMediaType => {
                (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type")
            }
            Self::PayloadTooLarge => (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            Self::BodyTimeout => (StatusCode::REQUEST_TIMEOUT, "request_timeout"),
            Self::NotFound => (StatusCode::NOT_FOUND, "not_found"),
            Self::Busy => (StatusCode::TOO_MANY_REQUESTS, "busy"),
            Self::Upstream => (StatusCode::BAD_GATEWAY, "upstream"),
            Self::Random(_) | Self::Header(_) | Self::Forward(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "internal")
            }
        }
    }
}

impl IntoResponse for UiError {
    fn into_response(self) -> Response {
        let (status, code) = self.status_and_code();
        if status.is_server_error() {
            error!(error = ?self, "web UI request failed inside the server");
        }
        let retry_after = match &self {
            Self::Busy => Some(1),
            _ => None,
        };
        let body = json!({ "error": code, "message": self.to_string(), "retryAfter": retry_after });
        let mut response = (status, Json(body)).into_response();
        if let Some(seconds) = retry_after {
            response
                .headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(seconds));
        }
        response
    }
}

/// Role of an admitted GitHub user. Every role gets the viewer tool allowlist until write
/// features ship (a role never enables tools whose UI phase is not enabled).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Role {
    Viewer,
    Editor,
    Admin,
}

impl Role {
    pub(super) fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "viewer" => Some(Self::Viewer),
            "editor" => Some(Self::Editor),
            "admin" => Some(Self::Admin),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Viewer => "viewer",
            Self::Editor => "editor",
            Self::Admin => "admin",
        }
    }
}

fn digest(value: &[u8]) -> [u8; 32] {
    let mut out = [0; 32];
    out.copy_from_slice(&Sha256::digest(value));
    out
}

fn random_token() -> Result<String, UiError> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(UiError::Random)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// Kinds of refused request whose warnings are rate-limited, since unauthenticated clients can
/// trigger them at will.
#[derive(Debug, Clone, Copy)]
enum Rejection {
    Host,
    FetchSite,
    Origin,
    Csrf,
    OAuthState,
    PendingFull,
}

/// Minimum spacing of warnings per [`Rejection`] kind; refusals in between are only counted.
const REJECTION_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Per-kind warning budget: the first refusal of a kind is logged, then at most one per
/// [`REJECTION_LOG_INTERVAL`] carrying the count suppressed since the previous warning.
#[derive(Default)]
struct RejectionLog {
    kinds: Mutex<[(Option<Instant>, u64); 6]>,
}

impl RejectionLog {
    /// `Some(suppressed)` when this refusal should be logged now.
    fn note(&self, kind: Rejection) -> Option<u64> {
        let now = Instant::now();
        let mut kinds = self.kinds.lock().unwrap_or_else(PoisonError::into_inner);
        let (last, suppressed) = &mut kinds[kind as usize];
        if last.is_some_and(|last| now.duration_since(last) < REJECTION_LOG_INTERVAL) {
            *suppressed += 1;
            return None;
        }
        *last = Some(now);
        Some(std::mem::take(suppressed))
    }
}

struct Session {
    username: Arc<str>,
    role: Role,
    csrf: String,
    created: Instant,
    last_activity: Instant,
}

/// What a request learns about its session.
pub(super) struct SessionView {
    username: Arc<str>,
    pub(super) role: Role,
    csrf: String,
    idle_expires_in: Duration,
    absolute_expires_in: Duration,
}

/// In-memory sessions keyed by the SHA-256 of their opaque cookie value; a restart signs
/// everyone out.
struct SessionStore {
    sessions: Mutex<HashMap<[u8; 32], Session>>,
    idle: Duration,
    absolute: Duration,
}

impl SessionStore {
    fn view(&self, session: &Session, now: Instant) -> Option<SessionView> {
        let idle_left = self
            .idle
            .checked_sub(now.duration_since(session.last_activity))?;
        let absolute_left = self
            .absolute
            .checked_sub(now.duration_since(session.created))?;
        if idle_left.is_zero() || absolute_left.is_zero() {
            return None;
        }
        Some(SessionView {
            username: Arc::clone(&session.username),
            role: session.role,
            csrf: session.csrf.clone(),
            idle_expires_in: idle_left.min(absolute_left),
            absolute_expires_in: absolute_left,
        })
    }

    fn create(
        &self,
        username: &str,
        role: Role,
        previous: Option<[u8; 32]>,
        now: Instant,
    ) -> Result<String, UiError> {
        let id = random_token()?;
        let session = Session {
            username: username.into(),
            role,
            csrf: random_token()?,
            created: now,
            last_activity: now,
        };
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(previous) = previous {
            sessions.remove(&previous);
        }
        if sessions.len() >= MAX_SESSIONS {
            sessions.retain(|_, session| self.view(session, now).is_some());
        }
        if sessions.len() >= MAX_SESSIONS
            && let Some(oldest) = sessions
                .iter()
                .min_by_key(|(_, session)| session.last_activity)
                .map(|(key, _)| *key)
        {
            sessions.remove(&oldest);
        }
        sessions.insert(digest(id.as_bytes()), session);
        Ok(id)
    }

    /// Look a session up, dropping it when expired; `touch` records foreground activity.
    fn get(&self, id: &str, now: Instant, touch: bool) -> Option<SessionView> {
        let key = digest(id.as_bytes());
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        let session = sessions.get_mut(&key)?;
        if self.view(session, now).is_none() {
            sessions.remove(&key);
            return None;
        }
        if touch {
            session.last_activity = now;
        }
        self.view(session, now)
    }

    fn revoke(&self, id: &str) {
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.remove(&digest(id.as_bytes()));
    }
}

pub(super) struct Auth {
    github: Github,
    role: Role,
    allowed_hosts: Vec<String>,
    sessions: SessionStore,
    rejections: RejectionLog,
}

impl Auth {
    pub(super) fn new(
        github: Github,
        role: Role,
        allowed_hosts: &[String],
        idle: Duration,
        absolute: Duration,
    ) -> Self {
        Self {
            github,
            role,
            allowed_hosts: allowed_hosts.to_vec(),
            sessions: SessionStore {
                sessions: Mutex::default(),
                idle,
                absolute,
            },
            rejections: RejectionLog::default(),
        }
    }

    #[cfg(test)]
    pub(super) fn mock_github(&mut self, base: &str) {
        self.github.set_test_endpoints(base);
    }

    fn cookie_name(&self) -> &'static str {
        if self.github.insecure_http() {
            INSECURE_COOKIE
        } else {
            SECURE_COOKIE
        }
    }

    fn cookie(&self, value: &str, clear: bool) -> Result<HeaderValue, UiError> {
        // `__Host-` requires `Secure` and `Path=/`; the plain-HTTP cookie can stay under /ui.
        let attributes = if self.github.insecure_http() {
            "Path=/ui; HttpOnly; SameSite=Strict"
        } else {
            "Path=/; HttpOnly; Secure; SameSite=Strict"
        };
        let expiry = if clear { "; Max-Age=0" } else { "" };
        Ok(HeaderValue::try_from(format!(
            "{}={value}; {attributes}{expiry}",
            self.cookie_name()
        ))?)
    }

    fn session_id<'a>(&self, headers: &'a HeaderMap) -> Option<&'a str> {
        read_cookie(headers, self.cookie_name())
    }

    /// The request's live session and its cookie value.
    pub(super) fn current<'a>(
        &self,
        headers: &'a HeaderMap,
        now: Instant,
    ) -> Option<(&'a str, SessionView)> {
        let id = self.session_id(headers)?;
        Some((id, self.sessions.get(id, now, false)?))
    }

    /// Accept the configured OAuth host, loopback and hosts listed in `MEMCAN_ALLOWED_HOSTS`.
    /// An entry without a port matches any port.
    pub(super) fn check_host(&self, headers: &HeaderMap) -> Result<(), UiError> {
        let host = request_host(headers);
        let Some((name, port)) = split_host(host) else {
            return Err(self.reject_host(host));
        };
        let loopback = ["localhost", "127.0.0.1", "::1"]
            .iter()
            .any(|allowed| name.eq_ignore_ascii_case(allowed));
        let listed = self.allowed_hosts.iter().any(|entry| {
            split_host(entry).is_some_and(|(allowed, allowed_port)| {
                allowed.eq_ignore_ascii_case(name)
                    && (allowed_port.is_none() || allowed_port == port)
            })
        });
        if self.github.matches_host(host) || loopback || listed {
            Ok(())
        } else {
            Err(self.reject_host(host))
        }
    }

    /// Guards for every UI POST: allowed Host, same-origin Fetch Metadata, and an `Origin` equal
    /// to `<scheme>://<Host>`. The scheme must be `https` (TLS terminated by the proxy) unless
    /// plain HTTP was opted into; forwarding headers are never trusted.
    pub(super) fn check_post(&self, headers: &HeaderMap) -> Result<(), UiError> {
        self.check_host(headers)?;
        self.check_fetch_site(headers)?;
        let host = request_host(headers);
        let origin = headers
            .get(header::ORIGIN)
            .and_then(|value| value.to_str().ok())
            .unwrap_or_default();
        let same_origin = |scheme: &str| {
            origin
                .strip_prefix(scheme)
                .and_then(|rest| rest.strip_prefix("://"))
                .is_some_and(|authority| same_authority(authority, host, scheme))
        };
        if same_origin("https") || (self.github.insecure_http() && same_origin("http")) {
            Ok(())
        } else {
            if let Some(suppressed) = self.rejections.note(Rejection::Origin) {
                warn!(
                    origin = ?clip(origin),
                    host = ?clip(host),
                    insecure_http_allowed = self.github.insecure_http(),
                    suppressed_since_last_warning = suppressed,
                    "web UI request rejected: Origin is missing or not this Host (http:// origins need MEMCAN_WEBUI_ALLOW_INSECURE_HTTP=true)"
                );
            }
            Err(UiError::CrossOrigin)
        }
    }

    fn signed_in(&self, view: &SessionView) -> Response {
        Json(json!({
            "authenticated": true,
            "username": &*view.username,
            "role": view.role.as_str(),
            "csrfToken": view.csrf,
            "idleExpiresIn": view.idle_expires_in.as_secs(),
            "absoluteExpiresIn": view.absolute_expires_in.as_secs(),
            "insecureHttpAllowed": self.github.insecure_http(),
            "publicOrigin": self.github.public_origin(),
        }))
        .into_response()
    }

    pub(super) fn session_cookie(
        &self,
        login: &str,
        previous: Option<[u8; 32]>,
    ) -> Result<HeaderValue, UiError> {
        let id = self
            .sessions
            .create(login, self.role, previous, Instant::now())?;
        self.cookie(&id, false)
    }
}

fn read_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter(|value| value.len() <= MAX_COOKIE_HEADER_LEN)
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(key, value)| *key == name && !value.is_empty())
        .map(|(_, value)| value)
}

fn request_host(headers: &HeaderMap) -> &str {
    headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
}

/// Split `host[:port]` or `[v6][:port]` (bare IPv6 has no port).
fn split_host(value: &str) -> Option<(&str, Option<&str>)> {
    if let Some(rest) = value.strip_prefix('[') {
        let (name, after) = rest.split_once(']')?;
        return match after {
            "" => Some((name, None)),
            _ => Some((name, Some(after.strip_prefix(':')?))),
        };
    }
    if value.matches(':').count() > 1 {
        return Some((value, None));
    }
    Some(match value.split_once(':') {
        Some((name, port)) => (name, Some(port)),
        None => (value, None),
    })
}

/// Compare HTTP authorities without changing the spelling or bracket rules of the host.
fn same_authority(left: &str, right: &str, scheme: &str) -> bool {
    let (Some((a, a_port)), Some((b, b_port))) = (split_host(left), split_host(right)) else {
        return false;
    };
    let default = if scheme == "https" { "443" } else { "80" };
    left.starts_with('[') == right.starts_with('[')
        && a.eq_ignore_ascii_case(b)
        && a_port.unwrap_or(default) == b_port.unwrap_or(default)
}

impl Auth {
    /// Browsers label cross-site requests; requests without Fetch Metadata are left to the other guards.
    fn check_fetch_site(&self, headers: &HeaderMap) -> Result<(), UiError> {
        match headers.get("sec-fetch-site") {
            None => Ok(()),
            Some(value) if value == "same-origin" => Ok(()),
            Some(value) => {
                if let Some(suppressed) = self.rejections.note(Rejection::FetchSite) {
                    warn!(
                        sec_fetch_site = ?clip(value.to_str().unwrap_or_default()),
                        suppressed_since_last_warning = suppressed,
                        "web UI request rejected: the browser marked it as not same-origin"
                    );
                }
                Err(UiError::CrossOrigin)
            }
        }
    }

    fn reject_host(&self, host: &str) -> UiError {
        if let Some(suppressed) = self.rejections.note(Rejection::Host) {
            warn!(
                host = ?clip(host),
                suppressed_since_last_warning = suppressed,
                "web UI request rejected: Host is not accepted for this route (check MEMCAN_WEBUI_PUBLIC_URL and MEMCAN_ALLOWED_HOSTS)"
            );
        }
        UiError::HostNotAllowed
    }

    pub(super) fn check_csrf(
        &self,
        view: &SessionView,
        headers: &HeaderMap,
    ) -> Result<(), UiError> {
        let valid = headers
            .get(CSRF_HEADER)
            .is_some_and(|sent| bool::from(sent.as_bytes().ct_eq(view.csrf.as_bytes())));
        if valid {
            return Ok(());
        }
        if let Some(suppressed) = self.rejections.note(Rejection::Csrf) {
            warn!(
                suppressed_since_last_warning = suppressed,
                "web UI request rejected: missing or stale CSRF token (another tab may have signed in again)"
            );
        }
        Err(UiError::Csrf)
    }
}

/// Bound attacker-controlled text before it reaches a log line.
pub(super) fn clip(value: &str) -> String {
    value.chars().take(80).collect()
}

/// Read a request body within `limit`, failing with `408` when it stalls for `timeout`
/// (`MEMCAN_BODY_READ_TIMEOUT` semantics: an idle bound that resets per chunk; zero disables it).
pub(super) async fn read_body(
    body: Body,
    limit: usize,
    timeout: Duration,
) -> Result<Bytes, UiError> {
    if timeout.is_zero() {
        return to_bytes(body, limit)
            .await
            .map_err(|_| UiError::PayloadTooLarge);
    }
    let stalled = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stalled);
    let body = Body::new(
        TimeoutBody::new(timeout, body).map_err(move |error: BoxError| {
            if error.is::<TimeoutError>() {
                flag.store(true, Ordering::Release);
            }
            error
        }),
    );
    match to_bytes(body, limit).await {
        Ok(bytes) => Ok(bytes),
        Err(_) if stalled.load(Ordering::Acquire) => {
            warn!(
                timeout_secs = timeout.as_secs(),
                "web UI request body stalled before it was fully received; raise MEMCAN_BODY_READ_TIMEOUT if the client is legitimate"
            );
            Err(UiError::BodyTimeout)
        }
        Err(_) => Err(UiError::PayloadTooLarge),
    }
}

pub(super) fn require_json(headers: &HeaderMap) -> Result<(), UiError> {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("application/json"));
    if json {
        Ok(())
    } else {
        Err(UiError::UnsupportedMediaType)
    }
}

/// `GET /ui/auth/session`: returns the current session or reports that sign-in is required.
pub(super) async fn session(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
) -> Result<Response, UiError> {
    let auth = &state.auth;
    auth.check_host(&headers)?;
    auth.check_fetch_site(&headers)?;
    if let Some((_, view)) = auth.current(&headers, Instant::now()) {
        return Ok(auth.signed_in(&view));
    }
    Ok(Json(json!({
        "authenticated": false,
        "insecureHttpAllowed": auth.github.insecure_http(),
        "publicOrigin": auth.github.public_origin(),
    }))
    .into_response())
}

/// `POST /ui/auth/logout`: revoke the session and clear its cookie.
pub(super) async fn logout(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
) -> Result<Response, UiError> {
    let auth = &state.auth;
    auth.check_post(&headers)?;
    if let Some((id, view)) = auth.current(&headers, Instant::now()) {
        auth.check_csrf(&view, &headers)?;
        auth.sessions.revoke(id);
        info!(login = %view.username, "web UI session signed out");
    }
    Ok((
        StatusCode::NO_CONTENT,
        [(header::SET_COOKIE, auth.cookie("", true)?)],
    )
        .into_response())
}

/// `POST /ui/auth/activity`: foreground user activity extends the idle timeout; background polls
/// do not. The absolute lifetime never moves.
pub(super) async fn activity(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
) -> Result<Response, UiError> {
    let auth = &state.auth;
    auth.check_post(&headers)?;
    let now = Instant::now();
    let (id, view) = auth
        .current(&headers, now)
        .ok_or(UiError::Unauthenticated)?;
    auth.check_csrf(&view, &headers)?;
    let view = auth
        .sessions
        .get(id, now, true)
        .ok_or(UiError::Unauthenticated)?;
    Ok(Json(json!({
        "idleExpiresIn": view.idle_expires_in.as_secs(),
        "absoluteExpiresIn": view.absolute_expires_in.as_secs(),
    }))
    .into_response())
}

pub(super) async fn not_found() -> UiError {
    UiError::NotFound
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> SessionStore {
        SessionStore {
            sessions: Mutex::default(),
            idle: Duration::from_secs(60),
            absolute: Duration::from_secs(600),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn session_store_is_bounded_and_evicts_the_least_recently_active() {
        let store = store();
        let first = store
            .create("u", Role::Viewer, None, Instant::now())
            .unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        let second = store
            .create("u", Role::Viewer, None, Instant::now())
            .unwrap();
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(store.get(&first, Instant::now(), true).is_some());
        for _ in 0..MAX_SESSIONS - 1 {
            store
                .create("u", Role::Viewer, None, Instant::now())
                .unwrap();
        }
        let now = Instant::now();
        assert_eq!(store.sessions.lock().unwrap().len(), MAX_SESSIONS);
        assert!(
            store.get(&first, now, false).is_some(),
            "recently active kept"
        );
        assert!(
            store.get(&second, now, false).is_none(),
            "least active evicted"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn rejection_warnings_are_rate_limited_per_kind_and_count_the_rest() {
        let log = RejectionLog::default();
        assert_eq!(log.note(Rejection::Origin), Some(0));
        for _ in 0..50 {
            assert_eq!(log.note(Rejection::Origin), None);
        }
        assert_eq!(log.note(Rejection::Host), Some(0), "kinds are independent");
        tokio::time::advance(REJECTION_LOG_INTERVAL).await;
        assert_eq!(log.note(Rejection::Origin), Some(50));
        assert_eq!(log.note(Rejection::Origin), None);
    }
}
