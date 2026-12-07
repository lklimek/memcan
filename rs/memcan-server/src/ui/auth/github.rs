//! GitHub OAuth web flow with a short-lived, browser-bound PKCE challenge.

use std::collections::HashSet;

use axum::extract::{Query, rejection::QueryRejection};
use reqwest::{Client, Url, redirect::Policy};
use serde::Deserialize;

use super::*;

const AUTHORIZATION_URL: &str = "https://github.com/login/oauth/authorize";
const TOKEN_URL: &str = "https://github.com/login/oauth/access_token";
const USER_URL: &str = "https://api.github.com/user";
const CALLBACK_PATH: &str = "/ui/auth/github/callback";
const LOGIN_PATH: &str = "/ui/login";
const DEFAULT_TARGET: &str = "/ui/tasks";
const OAUTH_TTL: Duration = Duration::from_secs(5 * 60);
const MAX_PENDING: usize = 256;

pub(in crate::ui) struct Github {
    client: Client,
    client_id: String,
    client_secret: String,
    callback: Url,
    allowed_logins: HashSet<String>,
    pending: Mutex<HashMap<[u8; 32], PendingLogin>>,
    token_url: Url,
    user_url: Url,
}

struct PendingLogin {
    verifier: String,
    return_to: Option<String>,
    previous_session: Option<[u8; 32]>,
    expires: Instant,
}

#[derive(Debug, thiserror::Error)]
pub(in crate::ui) enum ConfigError {
    #[error(
        "set MEMCAN_WEBUI_GITHUB_CLIENT_ID, MEMCAN_WEBUI_GITHUB_CLIENT_SECRET, MEMCAN_WEBUI_PUBLIC_URL and MEMCAN_WEBUI_GITHUB_ALLOWED_LOGINS"
    )]
    Required,
    #[error(
        "MEMCAN_WEBUI_PUBLIC_URL must be an HTTPS origin (HTTP requires MEMCAN_WEBUI_ALLOW_INSECURE_HTTP=true)"
    )]
    PublicUrl,
    #[error(
        "MEMCAN_WEBUI_GITHUB_ALLOWED_LOGINS must list distinct GitHub usernames separated by commas"
    )]
    AllowedLogins,
    #[error("could not initialize the GitHub OAuth HTTP client")]
    Client(#[from] reqwest::Error),
    #[error("could not parse a built-in GitHub endpoint")]
    Endpoint,
}

fn valid_login(login: &str) -> bool {
    // Managed users on github.com have an enterprise shortcode after an underscore.
    let (name, shortcode) = login
        .split_once('_')
        .map_or((login, None), |(name, code)| (name, Some(code)));
    login.len() <= 39
        && name
            .split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric()))
        && shortcode.is_none_or(|code| {
            (3..=8).contains(&code.len()) && code.bytes().all(|b| b.is_ascii_alphanumeric())
        })
}

impl Github {
    pub(in crate::ui) fn new(
        client_id: Option<&str>,
        client_secret: Option<&str>,
        public_url: Option<&str>,
        allowed_logins: Option<&str>,
        allow_http: bool,
    ) -> Result<Self, ConfigError> {
        let non_empty = |s: &str| !s.trim().is_empty();
        let client_id = client_id
            .filter(|s| non_empty(s))
            .ok_or(ConfigError::Required)?;
        let client_secret = client_secret
            .filter(|s| non_empty(s))
            .ok_or(ConfigError::Required)?;
        let raw_url = public_url.ok_or(ConfigError::Required)?;
        let mut callback = Url::parse(raw_url).map_err(|_| ConfigError::PublicUrl)?;
        if !(callback.scheme() == "https" || (allow_http && callback.scheme() == "http"))
            || !callback.has_host()
            || !callback.username().is_empty()
            || callback.password().is_some()
            || callback.path() != "/"
            || callback.query().is_some()
            || callback.fragment().is_some()
            || raw_url.contains(['@', '\\'])
        {
            return Err(ConfigError::PublicUrl);
        }
        callback.set_path(CALLBACK_PATH);
        let mut logins = HashSet::new();
        for login in allowed_logins
            .ok_or(ConfigError::Required)?
            .split(',')
            .map(str::trim)
        {
            if !valid_login(login) || !logins.insert(login.to_ascii_lowercase()) {
                return Err(ConfigError::AllowedLogins);
            }
        }
        Ok(Self {
            client: Client::builder()
                .user_agent("memcan")
                .timeout(Duration::from_secs(15))
                .redirect(Policy::none())
                .build()?,
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            callback,
            allowed_logins: logins,
            pending: Mutex::default(),
            token_url: Url::parse(TOKEN_URL).map_err(|_| ConfigError::Endpoint)?,
            user_url: Url::parse(USER_URL).map_err(|_| ConfigError::Endpoint)?,
        })
    }

    #[cfg(test)]
    pub(in crate::ui) fn set_test_endpoints(&mut self, base: &str) {
        let base = Url::parse(base).unwrap();
        self.token_url = base.join("/login/oauth/access_token").unwrap();
        self.user_url = base.join("/user").unwrap();
    }

    pub(in crate::ui) fn insecure_http(&self) -> bool {
        self.callback.scheme() == "http"
    }

    pub(super) fn public_origin(&self) -> String {
        self.callback.origin().ascii_serialization()
    }

    pub(super) fn matches_host(&self, host: &str) -> bool {
        same_authority(host, self.callback.authority(), self.callback.scheme())
    }

    fn cookie_name(&self) -> &'static str {
        if self.insecure_http() {
            "memcan_ui_oauth"
        } else {
            "__Host-memcan_ui_oauth"
        }
    }

    fn cookie(&self, binding: &str, max_age: u64) -> Result<HeaderValue, UiError> {
        let path = if self.insecure_http() {
            "Path=/ui/auth/github"
        } else {
            "Path=/; Secure"
        };
        Ok(HeaderValue::try_from(format!(
            "{}={binding}; {path}; HttpOnly; SameSite=Lax; Max-Age={max_age}",
            self.cookie_name()
        ))?)
    }

    fn return_to(&self, value: &str) -> Option<String> {
        if !value.starts_with("/ui/")
            || value.len() > 2048
            || value.contains('\\')
            || value.bytes().any(|c| c.is_ascii_control() || c == b' ')
        {
            return None;
        }
        let url = self.callback.join(value).ok()?;
        let path = value.split_once('?').map_or(value, |(path, _)| path);
        (url.path() == path
            && url.fragment().is_none()
            && !matches!(path.trim_end_matches('/'), "/ui" | LOGIN_PATH)
            && super::super::is_app_route(path))
        .then(|| value.to_owned())
    }

    fn begin(
        &self,
        auth: &Auth,
        headers: &HeaderMap,
        return_to: Option<&str>,
    ) -> Result<Response, UiError> {
        let binding = random_token()?;
        // Only the browser has the preimage of the public OAuth state.
        let key = digest(binding.as_bytes());
        let state = URL_SAFE_NO_PAD.encode(key);
        let verifier = random_token()?;
        let challenge = URL_SAFE_NO_PAD.encode(digest(verifier.as_bytes()));
        let mut authorize = Url::parse(AUTHORIZATION_URL).map_err(|_| UiError::Upstream)?;
        authorize
            .query_pairs_mut()
            .append_pair("client_id", &self.client_id)
            .append_pair("redirect_uri", self.callback.as_str())
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("allow_signup", "false");

        let now = Instant::now();
        let cookie = self.cookie(&binding, OAUTH_TTL.as_secs())?;
        let mut pending = self.pending.lock().unwrap_or_else(PoisonError::into_inner);
        pending.retain(|_, flow| flow.expires > now);
        if let Some(old) = read_cookie(headers, self.cookie_name()) {
            pending.remove(&digest(old.as_bytes()));
        }
        if pending.len() >= MAX_PENDING {
            return Err(UiError::Busy);
        }
        pending.insert(
            key,
            PendingLogin {
                verifier,
                return_to: return_to.map(str::to_owned),
                previous_session: auth.session_id(headers).map(|id| digest(id.as_bytes())),
                expires: now + OAUTH_TTL,
            },
        );
        Ok(redirect(authorize.as_str(), [cookie]))
    }

    fn take(&self, key: &[u8; 32]) -> Option<PendingLogin> {
        self.pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(key)
            .filter(|flow| flow.expires > Instant::now())
    }

    async fn identity(&self, code: &str, verifier: &str) -> Result<GithubUser, SignInError> {
        let token: Token = self
            .client
            .post(self.token_url.clone())
            .header(header::ACCEPT, "application/json")
            .form(&[
                ("client_id", self.client_id.as_str()),
                ("client_secret", self.client_secret.as_str()),
                ("code", code),
                ("redirect_uri", self.callback.as_str()),
                ("code_verifier", verifier),
            ])
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if let Some(error) = token.error.as_deref() {
            return Err(SignInError::Token(provider_error(Some(error))));
        }
        let access_token = token
            .access_token
            .filter(|s| !s.is_empty())
            .ok_or(SignInError::Token("missing_access_token"))?;
        let user: GithubUser = self
            .client
            .get(self.user_url.clone())
            .header(header::ACCEPT, "application/vnd.github+json")
            .header("X-GitHub-Api-Version", "2022-11-28")
            .bearer_auth(access_token)
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        if !self
            .allowed_logins
            .contains(&user.login.to_ascii_lowercase())
        {
            return Err(SignInError::NotAllowed { github_id: user.id });
        }
        Ok(user)
    }

    fn failure(&self, auth: &Auth, error: SignInError, return_to: Option<&str>) -> String {
        let code = match error {
            SignInError::State => {
                if let Some(suppressed) = auth.rejections.note(Rejection::OAuthState) {
                    warn!(
                        suppressed_since_last_warning = suppressed,
                        "web UI GitHub callback rejected: missing, expired or unbound OAuth state"
                    );
                }
                "state_mismatch"
            }
            SignInError::NotAllowed { github_id } => {
                warn!(
                    github_id,
                    "web UI rejected a GitHub account outside the allowlist"
                );
                "login_not_allowed"
            }
            SignInError::Cancelled => "login_cancelled",
            SignInError::Http(source) => {
                let reason = if source.is_timeout() {
                    "timeout"
                } else if source.is_connect() {
                    "connection"
                } else if source.is_decode() {
                    "decode"
                } else if source.is_status() {
                    "http_status"
                } else {
                    "request"
                };
                warn!(
                    reason,
                    status = source.status().map(|s| s.as_u16()),
                    "web UI GitHub identity request failed"
                );
                "oauth_failed"
            }
            SignInError::Token(reason) | SignInError::Callback(reason) => {
                warn!(reason, error = %error, "web UI could not verify the GitHub sign-in");
                "oauth_failed"
            }
        };
        let url = self.login_page(Some(code), return_to);
        format!("{LOGIN_PATH}?{}", url.query().unwrap_or_default())
    }

    fn login_page(&self, error: Option<&str>, return_to: Option<&str>) -> Url {
        let mut url = self.callback.clone();
        url.set_path(LOGIN_PATH);
        if error.is_some() || return_to.is_some() {
            let mut query = url.query_pairs_mut();
            if let Some(code) = error {
                query.append_pair("login_error", code);
            }
            if let Some(target) = return_to {
                query.append_pair("returnTo", target);
            }
        }
        url
    }
}

#[derive(Debug, thiserror::Error)]
enum SignInError {
    #[error("the OAuth state is missing, unbound, expired or already used")]
    State,
    #[error("GitHub sign-in was cancelled")]
    Cancelled,
    #[error("GitHub sent an incomplete or unsuccessful callback")]
    Callback(&'static str),
    #[error("the GitHub account is outside the configured allowlist")]
    NotAllowed { github_id: u64 },
    #[error("the request to GitHub failed")]
    Http(#[from] reqwest::Error),
    #[error("GitHub did not issue an access token")]
    Token(&'static str),
}

// Only fixed categories may reach logs; callback and token response strings are untrusted.
fn provider_error(error: Option<&str>) -> &'static str {
    match error {
        Some("incorrect_client_credentials") => "incorrect_client_credentials",
        Some("redirect_uri_mismatch") => "redirect_uri_mismatch",
        Some("bad_verification_code") => "bad_verification_code",
        Some("application_suspended") => "application_suspended",
        Some(_) => "provider_error",
        None => "incomplete_callback",
    }
}

#[derive(Deserialize)]
struct Token {
    access_token: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct GithubUser {
    id: u64,
    login: String,
}

#[derive(Deserialize)]
pub(in crate::ui) struct LoginQuery {
    #[serde(rename = "returnTo")]
    return_to: Option<String>,
}

#[derive(Deserialize)]
pub(in crate::ui) struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

fn redirect(location: &str, cookies: impl IntoIterator<Item = HeaderValue>) -> Response {
    let mut response = (StatusCode::FOUND, [(header::LOCATION, location)]).into_response();
    for cookie in cookies {
        response.headers_mut().append(header::SET_COOKIE, cookie);
    }
    response
}

pub(in crate::ui) async fn login(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    Query(query): Query<LoginQuery>,
) -> Result<Response, UiError> {
    let auth = &state.auth;
    let github = &auth.github;
    auth.check_host(&headers)?;
    if headers
        .get("sec-fetch-site")
        .is_none_or(|value| value != "none")
    {
        auth.check_fetch_site(&headers)?;
    }
    let return_to = query.return_to.and_then(|target| github.return_to(&target));
    if !github.matches_host(request_host(&headers)) {
        return Ok(redirect(
            github.login_page(None, return_to.as_deref()).as_str(),
            [],
        ));
    }
    match github.begin(auth, &headers, return_to.as_deref()) {
        Err(UiError::Busy) => {
            if let Some(suppressed) = auth.rejections.note(Rejection::PendingFull) {
                warn!(
                    pending = MAX_PENDING,
                    suppressed_since_last_warning = suppressed,
                    "web UI GitHub pending sign-in limit reached"
                );
            }
            Ok(redirect(
                github
                    .login_page(Some("login_busy"), return_to.as_deref())
                    .as_str(),
                [],
            ))
        }
        result => result,
    }
}

pub(in crate::ui) async fn callback(
    State(state): State<Arc<UiState>>,
    headers: HeaderMap,
    query: Result<Query<CallbackQuery>, QueryRejection>,
) -> Result<Response, UiError> {
    let auth = &state.auth;
    let github = &auth.github;
    let host = request_host(&headers);
    if !github.matches_host(host) {
        return Err(auth.reject_host(host));
    }

    let bound = query.ok().and_then(|Query(query)| {
        let sent = query.state.as_deref()?;
        let cookie = read_cookie(&headers, github.cookie_name())?;
        let key = digest(cookie.as_bytes());
        let expected = URL_SAFE_NO_PAD.encode(key);
        bool::from(expected.as_bytes().ct_eq(sent.as_bytes())).then_some((key, query))
    });
    let Some((key, CallbackQuery { code, error, .. })) = bound else {
        return Ok(redirect(
            &github.failure(auth, SignInError::State, None),
            [],
        ));
    };
    let clear = github.cookie("", 0)?;
    let Some(PendingLogin {
        verifier,
        return_to,
        previous_session,
        ..
    }) = github.take(&key)
    else {
        return Ok(redirect(
            &github.failure(auth, SignInError::State, None),
            [clear],
        ));
    };
    let identity = match (error, code) {
        (None, Some(code)) if !code.is_empty() => github.identity(&code, &verifier).await,
        (Some(error), _) if error == "access_denied" => Err(SignInError::Cancelled),
        (error, _) => Err(SignInError::Callback(provider_error(error.as_deref()))),
    };
    match identity {
        Ok(user) => {
            let cookie = auth.session_cookie(&user.login, previous_session)?;
            info!(github_id = user.id, login = %user.login, "web UI GitHub session started");
            Ok(redirect(
                return_to.as_deref().unwrap_or(DEFAULT_TARGET),
                [clear, cookie],
            ))
        }
        Err(error) => Ok(redirect(
            &github.failure(auth, error, return_to.as_deref()),
            [clear],
        )),
    }
}
