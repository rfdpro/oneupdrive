//! Sign-in and token management for Microsoft accounts.
//!
//! Interactive sign-in uses the authorization-code flow with PKCE and a
//! loopback redirect (RFC 8252). The refresh token is persisted through a
//! [`TokenStore`]. The default store encrypts it with DPAPI for the current
//! Windows user. Access tokens live only in memory.

use std::path::PathBuf;
use std::str::FromStr;
use std::time::{Duration, Instant};

use base64::Engine as _;
use serde::Deserialize;
use sha2::Digest as _;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

use crate::{Error, Result};

mod organizational_user;
pub use organizational_user::OrganizationalUserId;

const ENTRA_HOST: &str = "https://login.microsoftonline.com";
const CONSUMER_TENANT: &str = "9188040d-6c67-4c5b-b112-36a304b66dad";

fn is_nonzero_guid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, byte)| match i {
            8 | 13 | 18 | 23 => byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
        && value != "00000000-0000-0000-0000-000000000000"
}

/// An organizational Entra tenant's immutable GUID in hyphenated form.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TenantId(String);

impl FromStr for TenantId {
    type Err = Error;

    fn from_str(value: &str) -> Result<Self> {
        if !is_nonzero_guid(value) || value.eq_ignore_ascii_case(CONSUMER_TENANT) {
            return Err(Error::Invalid("Enter the organizational tenant ID as a GUID."));
        }
        Ok(Self(value.to_ascii_lowercase()))
    }
}

impl std::fmt::Display for TenantId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Which Microsoft account authority issues and refreshes a public-client token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthAuthority {
    Personal,
    Organizations,
    Tenant(TenantId),
}

impl AuthAuthority {
    fn oauth_endpoint(&self) -> String {
        let tenant = match self {
            Self::Personal => "consumers",
            Self::Organizations => "organizations",
            Self::Tenant(tenant) => tenant.0.as_str(),
        };
        format!("{ENTRA_HOST}/{tenant}/oauth2/v2.0")
    }
}

/// Read-only by construction: this scope cannot modify OneDrive.
pub const READ_ONLY_SCOPE: &str = "Files.Read offline_access";

/// Write access, which every sign-in asks for (a pre-release build asks for
/// it only for a dedicated **test account**, see the CLI's `test_account`
/// module).
pub const READ_WRITE_SCOPE: &str = "Files.ReadWrite offline_access";
/// [`READ_WRITE_SCOPE`] plus the files others share with the account
/// (folder pairs of shared folders). Asked for only when the user wants
/// that, since it's a broader permission.
pub const READ_WRITE_ALL_SCOPE: &str = "Files.ReadWrite.All offline_access";

/// Where the refresh token lives between runs.
pub trait TokenStore: Send + Sync {
    fn load(&self) -> Result<Option<String>>;
    fn save(&self, refresh_token: &str) -> Result<()>;
    fn clear(&self) -> Result<()>;
    /// Remembers whether the sign-in service refused the stored token, for
    /// what shows the sign-in state without asking the service.
    fn note_refused(&self, _refused: bool) -> Result<()> {
        Ok(())
    }
}

/// Keeps the refresh token for this process only.
#[derive(Default)]
pub struct EphemeralTokenStore(std::sync::Mutex<Option<String>>);

impl TokenStore for EphemeralTokenStore {
    fn load(&self) -> Result<Option<String>> {
        Ok(self.0.lock().map_err(|_| Error::Auth("temporary token store unavailable".into()))?.clone())
    }

    fn save(&self, refresh_token: &str) -> Result<()> {
        *self.0.lock().map_err(|_| Error::Auth("temporary token store unavailable".into()))? =
            Some(refresh_token.to_owned());
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        *self.0.lock().map_err(|_| Error::Auth("temporary token store unavailable".into()))? = None;
        Ok(())
    }
}

/// Whether the token file at `path` holds a sign-in that hasn't been refused.
/// A refused token stays in its file: another build, with another client ID,
/// gets the same refusal for a token that's still good for the build it came
/// from.
pub fn usable_sign_in(path: &std::path::Path) -> bool {
    path.is_file() && !refused_note(path).exists()
}

fn refused_note(path: &std::path::Path) -> PathBuf {
    path.with_extension("refused")
}

/// Refresh token in a file, encrypted with DPAPI for the current Windows user.
#[derive(Debug, Clone)]
pub struct DpapiFileStore {
    path: PathBuf,
}

impl DpapiFileStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }
}

impl TokenStore for DpapiFileStore {
    fn load(&self) -> Result<Option<String>> {
        match std::fs::read(&self.path) {
            Ok(sealed) => {
                let mut plain = oneup_sys::dpapi::unprotect(&sealed)?;
                // The buffer moves into the returned token; on a decoding
                // error the wiped copy in `plain` is dropped.
                let token = String::from_utf8(std::mem::take(&mut *plain)).map_err(|e| {
                    *plain = e.into_bytes();
                    Error::Auth("stored token is not UTF-8".into())
                })?;
                Ok(Some(token))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn save(&self, refresh_token: &str) -> Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let sealed = oneup_sys::dpapi::protect(refresh_token.as_bytes())?;
        // Write-then-rename so a crash never leaves a truncated token file.
        let tmp = self.path.with_extension("tmp");
        std::fs::write(&tmp, sealed)?;
        std::fs::rename(&tmp, &self.path)?;
        // The token is what counts: the note only affects what's shown.
        let _ = self.note_refused(false);
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        match std::fs::remove_file(&self.path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
            _ => {}
        }
        let _ = self.note_refused(false);
        Ok(())
    }

    fn note_refused(&self, refused: bool) -> Result<()> {
        let note = refused_note(&self.path);
        if refused {
            std::fs::write(note, b"")?;
        } else if let Err(e) = std::fs::remove_file(note)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            return Err(e.into());
        }
        Ok(())
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    expires_in: u64,
}

#[derive(Deserialize)]
struct OAuthError {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

struct Access {
    token: String,
    refresh_at: Instant,
}

enum Grant<'a> {
    Refresh(&'a str),
    Code { code: &'a str, redirect: &'a str, verifier: &'a str },
}

pub struct Auth {
    http: reqwest::Client,
    client_id: String,
    scope: String,
    store: Box<dyn TokenStore>,
    authority: AuthAuthority,
    oauth_endpoint: String,
    organizational_user: Option<OrganizationalUserId>,
    #[cfg(test)]
    graph_me_for_tests: Option<String>,
    /// Serialises refreshes so concurrent requests don't stampede the token endpoint.
    access: Mutex<Option<Access>>,
    /// Until when OAuth or Graph asked us to wait ([`Auth::retry_after`]).
    retry_at: std::sync::Mutex<Option<Instant>>,
}

/// The error for a refused token request. Only a real OAuth refusal means
/// signing in again; the endpoint being busy or failing (429, 5xx), or
/// answering with something that isn't an OAuth error at all (a proxy's
/// page), is a [`Error::Status`] that the caller retries like any request.
fn refusal(status: u16, body: &[u8]) -> Error {
    let busy = status == 429 || (500..600).contains(&status);
    match serde_json::from_slice::<OAuthError>(body) {
        Ok(e) if !busy => {
            if e.error == "invalid_grant" {
                // Refresh token revoked or expired: the user must sign in again.
                Error::NotSignedIn
            } else {
                Error::Auth(format!("{} {}", e.error, e.error_description.unwrap_or_default()))
            }
        }
        _ => Error::refused(status, "the sign-in service", String::from_utf8_lossy(body).into_owned()),
    }
}

/// Organizational errors can contain usernames, redirect URLs or policy claims.
/// Keep only known OAuth codes and discard the rest of the service response.
fn organizational_refusal(status: u16, body: &[u8], refreshing: bool) -> Error {
    if (400..500).contains(&status)
        && status != 429
        && let Ok(error) = serde_json::from_slice::<OAuthError>(body)
    {
        if refreshing && error.error == "invalid_grant" {
            return Error::NotSignedIn;
        }
        return oauth_error(&error.error);
    }
    Error::refused(status, "the sign-in service", "request refused".into())
}

fn oauth_error(code: &str) -> Error {
    let message = match code {
        "access_denied" => "access denied",
        "consent_required" => "consent required",
        "interaction_required" | "login_required" => "interactive sign-in required",
        "invalid_client" | "unauthorized_client" => "app registration refused",
        "invalid_scope" => "permissions refused",
        "invalid_grant" => "authorization expired or was refused",
        _ => "the sign-in service refused the request",
    };
    Error::Auth(message.into())
}

fn oauth_http_builder() -> reqwest::ClientBuilder {
    // A 307/308 could otherwise replay a code, verifier or refresh token to
    // a different endpoint. The OAuth flow never needs an HTTP redirect here.
    crate::client::http_builder().https_only(true).redirect(reqwest::redirect::Policy::none())
}

impl std::fmt::Debug for Auth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Auth").field("scope", &self.scope).finish_non_exhaustive()
    }
}

impl Auth {
    pub fn new(http: reqwest::Client, client_id: String, scope: &str, store: Box<dyn TokenStore>) -> Self {
        Self::with_client(http, client_id, scope, store, AuthAuthority::Personal)
    }

    /// Creates an auth session using one explicit authorization and token authority.
    /// Callers must bind any persistent store to the authority and account.
    pub fn new_with_authority(
        client_id: String,
        scope: &str,
        store: Box<dyn TokenStore>,
        authority: AuthAuthority,
    ) -> Result<Self> {
        let http = oauth_http_builder().build()?;
        Ok(Self::with_client(http, client_id, scope, store, authority))
    }

    /// Uses an explicit Entra tenant and verifies the signed-in Graph user
    /// before accepting access or refresh tokens. Adds delegated `User.Read`.
    /// A persistent store must be dedicated to this client, tenant and user.
    pub fn new_for_organizational_user(
        client_id: String,
        scope: &str,
        store: Box<dyn TokenStore>,
        tenant: TenantId,
        user: OrganizationalUserId,
    ) -> Result<Self> {
        let mut auth = Self::new_with_authority(client_id, scope, store, AuthAuthority::Tenant(tenant))?;
        if !scope.split_ascii_whitespace().any(|s| s == "User.Read") {
            if !scope.is_empty() {
                auth.scope.push(' ');
            }
            auth.scope.push_str("User.Read");
        }
        auth.organizational_user = Some(user);
        Ok(auth)
    }

    pub fn authority(&self) -> &AuthAuthority {
        &self.authority
    }

    fn with_client(
        http: reqwest::Client,
        client_id: String,
        scope: &str,
        store: Box<dyn TokenStore>,
        authority: AuthAuthority,
    ) -> Self {
        let oauth_endpoint = authority.oauth_endpoint();
        Self {
            http,
            client_id,
            scope: scope.to_string(),
            store,
            authority,
            oauth_endpoint,
            organizational_user: None,
            #[cfg(test)]
            graph_me_for_tests: None,
            access: Mutex::new(None),
            retry_at: std::sync::Mutex::new(None),
        }
    }

    /// Test support: signed in with access token `token` for an hour.
    #[cfg(test)]
    pub(crate) fn with_token(token: &str) -> Self {
        struct Nothing;
        impl TokenStore for Nothing {
            fn load(&self) -> Result<Option<String>> {
                Ok(Some("rt".into()))
            }
            fn save(&self, _: &str) -> Result<()> {
                Ok(())
            }
            fn clear(&self) -> Result<()> {
                Ok(())
            }
        }
        let a = Self::new(reqwest::Client::new(), "x".into(), "s", Box::new(Nothing));
        let refresh_at = Instant::now() + std::time::Duration::from_secs(3600);
        Self { access: Mutex::new(Some(Access { token: token.into(), refresh_at })), ..a }
    }

    pub fn is_signed_in(&self) -> Result<bool> {
        Ok(self.store.load()?.is_some())
    }

    pub async fn sign_out(&self) -> Result<()> {
        *self.access.lock().await = None;
        self.store.clear()
    }

    /// Returns a valid access token, refreshing it if needed.
    pub async fn access_token(&self) -> Result<String> {
        let mut guard = self.access.lock().await;
        if let Some(a) = guard.as_ref()
            && Instant::now() < a.refresh_at
        {
            return Ok(a.token.clone());
        }
        let rt = self.store.load()?.ok_or(Error::NotSignedIn)?;
        // The requests queued on this lock behind one the endpoint asked to
        // wait would each ask it again at once; they get the same answer
        // without a request, and the caller backs off for `retry_after`.
        let wait = self.retry_after();
        if !wait.is_zero() {
            return Err(Error::refused(
                429,
                "the sign-in service",
                format!("asked to wait {} s before the next request", wait.as_secs()),
            ));
        }
        let answer = self.token_request(Grant::Refresh(&rt)).await;
        // Not if another process signed in meanwhile: that's a new token, and
        // the refusal was for the old one. Only a note: the error says it all.
        match &answer {
            Err(Error::NotSignedIn) if self.store.load().is_ok_and(|now| now.as_deref() == Some(rt.as_str())) => {
                let _ = self.store.note_refused(true);
                // Signed in between the look and the note: it isn't refused.
                if !self.store.load().is_ok_and(|now| now.as_deref() == Some(rt.as_str())) {
                    let _ = self.store.note_refused(false);
                }
            }
            Ok(_) => {
                let _ = self.store.note_refused(false);
            }
            _ => {}
        }
        let t = answer?;
        let token = t.access_token.clone();
        *guard = Some(self.accept(t)?);
        Ok(token)
    }

    /// Uses `token` as the access token for the next hour, without signing
    /// in (tests against a loopback server). Bound auth requires verification.
    #[doc(hidden)]
    pub async fn set_access_for_tests(&self, token: &str) {
        assert!(self.organizational_user.is_none(), "bound organizational auth requires a verified token");
        *self.access.lock().await =
            Some(Access { token: token.to_string(), refresh_at: Instant::now() + Duration::from_secs(3600) });
    }

    /// Forces the next request to refresh, after `stale` got a 401. Only
    /// if it's still the cached token: when a burst of requests all get a
    /// 401, the first one's refresh mustn't be thrown away by the rest.
    pub async fn invalidate(&self, stale: &str) {
        let mut guard = self.access.lock().await;
        if guard.as_ref().is_some_and(|a| a.token == stale) {
            *guard = None;
        }
    }

    fn accept(&self, t: TokenResponse) -> Result<Access> {
        let refresh_at = Instant::now()
            .checked_add(Duration::from_secs(t.expires_in.saturating_sub(300)))
            .ok_or_else(|| Error::Auth("invalid access-token expiry".into()))?;
        if let Some(rt) = &t.refresh_token {
            self.store.save(rt)?;
        }
        Ok(Access { token: t.access_token, refresh_at })
    }

    /// How long the sign-in or verification endpoint asked to wait,
    /// or zero when there is no outstanding `Retry-After`.
    pub fn retry_after(&self) -> Duration {
        let until = *self.retry_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        until.map_or(Duration::ZERO, |t| t.saturating_duration_since(Instant::now()))
    }

    fn record_retry_after(&self, response: &reqwest::Response) {
        let after = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|v| v.to_str().ok()?.trim().parse::<u64>().ok())
            .and_then(|s| Instant::now().checked_add(Duration::from_secs(s)));
        *self.retry_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = after;
    }

    async fn token_request(&self, grant: Grant<'_>) -> Result<TokenResponse> {
        let personal = self.authority == AuthAuthority::Personal;
        let refreshing = matches!(grant, Grant::Refresh(_));
        let mut form = vec![("client_id", self.client_id.as_str()), ("scope", self.scope.as_str())];
        match grant {
            Grant::Refresh(token) => form.extend([("grant_type", "refresh_token"), ("refresh_token", token)]),
            Grant::Code { code, redirect, verifier } => form.extend([
                ("grant_type", "authorization_code"),
                ("code", code),
                ("redirect_uri", redirect),
                ("code_verifier", verifier),
            ]),
        }
        // A transport failure stays `Error::Http`: offline, not signed out.
        let resp = self
            .http
            .post(format!("{}/token", self.oauth_endpoint))
            .header(reqwest::header::CACHE_CONTROL, "no-store")
            .form(&form)
            .send()
            .await
            .map_err(reqwest::Error::without_url)?;
        if resp.status().is_success() {
            *self.retry_at.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
            if personal {
                return Ok(resp.json().await?);
            }
            let tokens = organizational_tokens(resp).await?;
            if let Some(user) = &self.organizational_user {
                self.verify_organizational_user(user, &tokens.access_token).await?;
            }
            return Ok(tokens);
        }
        let status = resp.status().as_u16();
        self.record_retry_after(&resp);
        let body = crate::error_body(resp).await.map_err(reqwest::Error::without_url)?;
        Err(if personal { refusal(status, &body) } else { organizational_refusal(status, &body, refreshing) })
    }

    /// Interactive sign-in in the default browser. `open_browser` receives
    /// the sign-in URL (the caller decides how to open or print it). With
    /// `choose_account`, Microsoft shows its account picker even if the
    /// browser is already signed in, so a different account can be used
    /// without signing the browser out of the usual one.
    pub async fn sign_in_with_browser(&self, choose_account: bool, open_browser: impl FnOnce(&str)) -> Result<()> {
        let b64 = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let random = |n: usize| -> Result<String> {
            let mut b = vec![0u8; n];
            getrandom::fill(&mut b).map_err(|e| Error::Auth(format!("random: {e}")))?;
            Ok(b64.encode(b))
        };
        let verifier = random(32)?;
        let challenge = b64.encode(sha2::Sha256::digest(verifier.as_bytes()));
        let state = random(16)?;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let redirect = format!("http://localhost:{}", listener.local_addr()?.port());
        let mut params = vec![
            ("client_id", self.client_id.as_str()),
            ("response_type", "code"),
            ("redirect_uri", redirect.as_str()),
            ("response_mode", "query"),
            ("scope", self.scope.as_str()),
            ("code_challenge", challenge.as_str()),
            ("code_challenge_method", "S256"),
            ("state", state.as_str()),
        ];
        if choose_account {
            params.push(("prompt", "select_account"));
        }
        let url = url::Url::parse_with_params(&format!("{}/authorize", self.oauth_endpoint), &params)
            .map_err(|_| Error::Auth("invalid sign-in URL".into()))?;
        open_browser(url.as_str());

        let personal = self.authority == AuthAuthority::Personal;
        let code = tokio::time::timeout(Duration::from_secs(600), accept_redirect(&listener, &state, personal))
            .await
            .map_err(|_| Error::Auth("timed out waiting for the browser".into()))??;

        let t = self.token_request(Grant::Code { code: &code, redirect: &redirect, verifier: &verifier }).await?;
        if t.refresh_token.is_none() {
            return Err(Error::Auth("no refresh token returned (is offline_access granted?)".into()));
        }
        let mut access = self.access.lock().await;
        *access = Some(self.accept(t)?);
        Ok(())
    }
}

async fn organizational_tokens(mut response: reqwest::Response) -> Result<TokenResponse> {
    const MAX_TOKEN_RESPONSE: usize = 128 * 1024;

    let invalid = || Error::Auth("invalid token response".into());
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(reqwest::Error::without_url)? {
        if chunk.len() > MAX_TOKEN_RESPONSE - body.len() {
            return Err(invalid());
        }
        body.extend_from_slice(&chunk);
    }
    let tokens: TokenResponse = serde_json::from_slice(&body).map_err(|_| invalid())?;
    if tokens.access_token.is_empty() || tokens.refresh_token.as_ref().is_some_and(String::is_empty) {
        return Err(invalid());
    }
    Ok(tokens)
}

/// Waits for the browser's redirect and returns the authorization code.
async fn accept_redirect(listener: &tokio::net::TcpListener, state: &str, personal: bool) -> Result<String> {
    loop {
        let (mut sock, _) = listener.accept().await?;
        let Ok(Ok(request)) = tokio::time::timeout(Duration::from_secs(5), read_request(&mut sock)).await else {
            continue;
        };
        let Some(result) = parse_redirect(&request, state, personal) else {
            let _ =
                sock.write_all(b"HTTP/1.1 404 Not Found\r\nCache-Control: no-store\r\nContent-Length: 0\r\n\r\n").await;
            continue;
        };
        let body = if result.is_ok() {
            "Return to OneUpDrive to finish signing in. You can close this tab."
        } else {
            "OneUpDrive sign-in failed. See the terminal for details."
        };
        let _ = sock
            .write_all(
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ).as_bytes(),
            )
            .await;
        return result;
    }
}

async fn read_request(sock: &mut tokio::net::TcpStream) -> std::io::Result<Vec<u8>> {
    let mut request = vec![0; 16 * 1024];
    let mut used = 0;
    while used < request.len() {
        let n = sock.read(&mut request[used..]).await?;
        if n == 0 {
            break;
        }
        if request[used.saturating_sub(3)..used + n].windows(4).any(|bytes| bytes == b"\r\n\r\n") {
            let line_end = request[..used + n].iter().position(|&b| b == b'\n').unwrap_or(0);
            request.truncate(line_end);
            return Ok(request);
        }
        used += n;
    }
    Ok(Vec::new())
}

fn parse_redirect(request: &[u8], state: &str, personal: bool) -> Option<Result<String>> {
    let mut parts = std::str::from_utf8(request).ok()?.split_ascii_whitespace();
    if parts.next()? != "GET" {
        return None;
    }
    let query = parts.next()?.strip_prefix("/?")?;
    let mut params = std::collections::HashMap::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        if params.insert(key, value).is_some() {
            return None;
        }
    }
    // Browser preflights and other local processes may reach this port. Only
    // the current sign-in knows the state and may complete it (or cancel it).
    if params.get("state")?.as_ref() != state {
        return None;
    }
    Some(match (params.get("code"), params.get("error")) {
        (Some(code), None) if !code.is_empty() => Ok(code.to_string()),
        (None, Some(error)) if personal => {
            let description = params.get("error_description").map_or("", |value| value.as_ref());
            Err(Error::Auth(format!("{error} {description}")))
        }
        (None, Some(error)) => Err(oauth_error(error)),
        _ => Err(Error::Auth("invalid sign-in redirect".into())),
    })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    const TENANT: &str = "11112222-3333-4444-aaaa-abcdef123456";

    #[test]
    fn authorities_use_only_the_fixed_microsoft_host_and_selected_tenant() {
        let tenant: TenantId = TENANT.to_ascii_uppercase().parse().unwrap();
        assert_eq!(tenant.to_string(), TENANT);
        for (authority, segment) in [
            (AuthAuthority::Personal, "consumers"),
            (AuthAuthority::Organizations, "organizations"),
            (AuthAuthority::Tenant(tenant), TENANT),
        ] {
            assert_eq!(authority.oauth_endpoint(), format!("https://login.microsoftonline.com/{segment}/oauth2/v2.0"));
        }
        for invalid in [
            "common",
            "consumers",
            "organizations",
            CONSUMER_TENANT,
            "00000000-0000-0000-0000-000000000000",
            "11112222-3333-4444-aaaa-abcdef123456/token",
            "11112222/3333-4444-aaaa-abcdef123456",
        ] {
            assert!(invalid.parse::<TenantId>().is_err(), "{invalid}");
        }
    }

    #[test]
    fn organizational_errors_redact_response_and_require_state() {
        let body = br#"{"error":"interaction_required","error_description":"SECRET","claims":"SECRET"}"#;
        assert_eq!(organizational_refusal(400, body, true).to_string(), "sign-in failed: interactive sign-in required");
        for status in [302, 429, 503] {
            let err = organizational_refusal(status, body, true);
            assert_eq!(err.status(), Some(status));
            assert!(!err.to_string().contains("SECRET"));
        }
        assert!(matches!(organizational_refusal(400, br#"{"error":"invalid_grant"}"#, true), Error::NotSignedIn));
        assert!(matches!(organizational_refusal(400, br#"{"error":"invalid_grant"}"#, false), Error::Auth(_)));
        let error =
            parse_redirect(b"GET /?state=good&error=access_denied&error_description=SECRET HTTP/1.1", "good", false)
                .unwrap()
                .unwrap_err();
        assert_eq!(error.to_string(), "sign-in failed: access denied");
        for request in [
            &b"GET /?state=wrong&error=access_denied HTTP/1.1"[..],
            b"GET /?state=wrong&state=good&code=SECRET HTTP/1.1",
            b"GET /other?state=good&code=SECRET HTTP/1.1",
            b"POST /?state=good&code=SECRET HTTP/1.1",
        ] {
            assert!(parse_redirect(request, "good", false).is_none());
        }
    }

    async fn fixture_headers(listener: &TcpListener) -> (BufReader<TcpStream>, String) {
        let (stream, _) = listener.accept().await.unwrap();
        let mut stream = BufReader::new(stream);
        let mut headers = String::new();
        loop {
            assert_ne!(stream.read_line(&mut headers).await.unwrap(), 0);
            if headers.ends_with("\r\n\r\n") {
                break;
            }
        }
        assert!(headers.contains("cache-control: no-store\r\n"));
        (stream, headers)
    }

    async fn read_token_request(listener: &TcpListener) -> (TcpStream, std::collections::HashMap<String, String>) {
        let (mut stream, headers) = fixture_headers(listener).await;
        assert!(headers.starts_with(&format!("POST /{TENANT}/oauth2/v2.0/token HTTP/1.1\r\n")));
        let length = headers.lines().find_map(|line| line.strip_prefix("content-length: ")).unwrap().parse().unwrap();
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await.unwrap();
        (stream.into_inner(), url::form_urlencoded::parse(&bytes).into_owned().collect())
    }

    fn auth_for_fixture(listener: &TcpListener, http: reqwest::Client) -> Auth {
        let authority = AuthAuthority::Tenant(TENANT.parse().unwrap());
        let mut auth =
            Auth::with_client(http, "app-id".into(), READ_ONLY_SCOPE, Box::<EphemeralTokenStore>::default(), authority);
        auth.oauth_endpoint = format!("http://{}/{TENANT}/oauth2/v2.0", listener.local_addr().unwrap());
        auth
    }

    async fn token_fixture_response(stream: &mut TcpStream, access: &str, refresh: &str) {
        let body = format!(r#"{{"access_token":"{access}", "refresh_token":"{refresh}", "expires_in":3600}}"#);
        fixture_response(stream, "200 OK", "", &body).await;
    }

    async fn fixture_response(stream: &mut TcpStream, status: &str, headers: &str, body: &str) {
        stream
            .write_all(
                format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .await
            .unwrap();
    }

    const EXPECTED_USER: &str = "44445555-6666-7777-bbbb-bcdefa123456";
    const DIFFERENT_USER: &str = "44445555-6666-7777-bbbb-bcdefa123457";

    fn bound_auth_for_fixture(listener: &TcpListener) -> Auth {
        let mut auth = Auth::new_for_organizational_user(
            "app-id".into(),
            READ_ONLY_SCOPE,
            Box::<EphemeralTokenStore>::default(),
            TENANT.parse().unwrap(),
            EXPECTED_USER.parse().unwrap(),
        )
        .unwrap();
        auth.http = oauth_http_builder().https_only(false).no_proxy().build().unwrap();
        let address = listener.local_addr().unwrap();
        auth.oauth_endpoint = format!("http://{address}/{TENANT}/oauth2/v2.0");
        auth.graph_me_for_tests = Some(format!("http://{address}/v1.0/me?$select=id"));
        auth
    }

    async fn me_fixture_request(listener: &TcpListener, access: &str) -> TcpStream {
        let (stream, headers) = fixture_headers(listener).await;
        assert!(headers.starts_with("GET /v1.0/me?$select=id HTTP/1.1\r\n"));
        assert!(headers.contains(&format!("authorization: Bearer {access}\r\n")));
        stream.into_inner()
    }

    #[test]
    fn organizational_user_ids_require_a_nonzero_guid() {
        let user: OrganizationalUserId = EXPECTED_USER.to_ascii_uppercase().parse().unwrap();
        assert_eq!(user.to_string(), EXPECTED_USER);
        assert!(!format!("{user:?}").contains(EXPECTED_USER));
        for invalid in
            ["person@example.com", "00000000-0000-0000-0000-000000000000", " 44445555-6666-7777-bbbb-bcdefa123456"]
        {
            assert!(invalid.parse::<OrganizationalUserId>().is_err());
        }
    }

    #[tokio::test]
    #[should_panic(expected = "bound organizational auth requires a verified token")]
    async fn bound_auth_rejects_loopback_token_injection() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth = bound_auth_for_fixture(&listener);
        auth.set_access_for_tests("unverified-access").await;
    }

    #[tokio::test]
    async fn bound_sign_in_preserves_the_verified_tokens_if_another_user_signs_in() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth = bound_auth_for_fixture(&listener);
        let (opened, mut authorization_url) = tokio::sync::mpsc::channel::<url::Url>(1);
        let fixture = tokio::spawn(async move {
            for (access, refresh, user) in
                [("right-access", "right-refresh", EXPECTED_USER), ("wrong-access", "wrong-refresh", DIFFERENT_USER)]
            {
                let url = authorization_url.recv().await.unwrap();
                assert_eq!(url.path(), format!("/{TENANT}/oauth2/v2.0/authorize"));
                let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
                assert_eq!(params["scope"], format!("{READ_ONLY_SCOPE} User.Read"));
                let redirect = url::Url::parse(&params["redirect_uri"]).unwrap();
                let mut browser = TcpStream::connect(("127.0.0.1", redirect.port().unwrap())).await.unwrap();
                browser
                    .write_all(format!("GET /?code=fixture-code&state={} HTTP/1.1\r\n\r\n", params["state"]).as_bytes())
                    .await
                    .unwrap();
                let (mut stream, form) = read_token_request(&listener).await;
                assert_eq!(form["grant_type"], "authorization_code");
                assert_eq!(form["scope"], params["scope"]);
                token_fixture_response(&mut stream, access, refresh).await;
                let mut stream = me_fixture_request(&listener, access).await;
                fixture_response(&mut stream, "200 OK", "", &format!(r#"{{"id":"{user}"}}"#)).await;
            }
        });
        let open = |url: &str| opened.try_send(url::Url::parse(url).unwrap()).unwrap();
        auth.sign_in_with_browser(true, open).await.unwrap();
        assert_eq!(auth.access_token().await.unwrap(), "right-access");
        assert_eq!(auth.store.load().unwrap().as_deref(), Some("right-refresh"));
        let error = auth.sign_in_with_browser(true, open).await.unwrap_err();
        assert!(matches!(&error, Error::Invalid(message) if message.contains("does not match")));
        assert!(!error.to_string().contains(DIFFERENT_USER));
        assert_eq!(auth.access_token().await.unwrap(), "right-access");
        assert_eq!(auth.store.load().unwrap().as_deref(), Some("right-refresh"));
        fixture.await.unwrap();
    }

    #[tokio::test]
    async fn bound_refresh_does_not_cache_or_save_tokens_for_a_different_user() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth = bound_auth_for_fixture(&listener);
        auth.store.save("original-refresh").unwrap();
        let fixture = tokio::spawn(async move {
            for (access, rotated, user) in [
                ("wrong-access", "wrong-refresh", DIFFERENT_USER.to_owned()),
                ("right-access", "right-refresh", EXPECTED_USER.to_ascii_uppercase()),
            ] {
                let (mut stream, form) = read_token_request(&listener).await;
                assert_eq!(form["grant_type"], "refresh_token");
                assert_eq!(form["refresh_token"], "original-refresh");
                token_fixture_response(&mut stream, access, rotated).await;
                let mut stream = me_fixture_request(&listener, access).await;
                fixture_response(&mut stream, "200 OK", "", &format!(r#"{{"id":"{user}"}}"#)).await;
            }
        });
        assert!(
            matches!(auth.access_token().await, Err(Error::Invalid(message)) if message.contains("does not match"))
        );
        assert!(auth.access.lock().await.is_none());
        assert_eq!(auth.store.load().unwrap().as_deref(), Some("original-refresh"));
        assert_eq!(auth.access_token().await.unwrap(), "right-access");
        assert_eq!(auth.access_token().await.unwrap(), "right-access");
        assert_eq!(auth.store.load().unwrap().as_deref(), Some("right-refresh"));
        fixture.await.unwrap();
    }

    #[tokio::test]
    async fn bound_refresh_rejects_invalid_verification_responses_and_honors_retry_after() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let auth = bound_auth_for_fixture(&listener);
        auth.store.save("original-refresh").unwrap();
        let fixture = tokio::spawn(async move {
            let oversized = format!(r#"{{"id":"{EXPECTED_USER}","extra":"{}"}}"#, "PRIVATE-DETAIL".repeat(400));
            for (status, headers, body) in [
                ("200 OK", "", r#"{"id":"PRIVATE-DETAIL"}"#),
                ("200 OK", "", &oversized),
                ("307 Temporary Redirect", "Location: /leaked\r\n", "PRIVATE-DETAIL"),
                (
                    "401 Unauthorized",
                    "WWW-Authenticate: Bearer error=\"insufficient_claims\", claims=\"PRIVATE-DETAIL\"\r\n",
                    "PRIVATE-DETAIL",
                ),
                ("429 Too Many Requests", "Retry-After: 60\r\n", "PRIVATE-DETAIL"),
            ] {
                let (mut stream, form) = read_token_request(&listener).await;
                assert_eq!(form["refresh_token"], "original-refresh");
                token_fixture_response(&mut stream, "fixture-access", "replacement-refresh").await;
                let mut stream = me_fixture_request(&listener, "fixture-access").await;
                fixture_response(&mut stream, status, headers, body).await;
            }
            assert!(tokio::time::timeout(Duration::from_millis(100), listener.accept()).await.is_err());
        });
        for status in [None, None, Some(307), Some(401), Some(429), Some(429)] {
            let error = auth.access_token().await.unwrap_err();
            assert_eq!(error.status(), status, "{error}");
            if status == Some(401) {
                assert!(matches!(error, Error::ClaimsChallenge));
            }
            assert!(!error.to_string().contains("PRIVATE-DETAIL"));
            assert!(auth.access.lock().await.is_none());
            assert_eq!(auth.store.load().unwrap().as_deref(), Some("original-refresh"));
        }
        assert!(auth.retry_after() > Duration::from_secs(50));
        fixture.await.unwrap();
    }

    #[tokio::test]
    async fn tenant_sign_in_and_refresh_use_one_authority_and_ephemeral_store() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = oauth_http_builder().https_only(false).no_proxy().build().unwrap();
        let auth = auth_for_fixture(&listener, http);
        let (opened, authorization_url) = tokio::sync::oneshot::channel();
        let fixture = tokio::spawn(async move {
            let url: url::Url = authorization_url.await.unwrap();
            assert_eq!(url.path(), format!("/{TENANT}/oauth2/v2.0/authorize"));
            let params: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
            assert_eq!(params["code_challenge_method"], "S256");
            assert_eq!(params["prompt"], "select_account");
            assert!(!params.contains_key("claims"), "claims handling is gated");
            let redirect = url::Url::parse(&params["redirect_uri"]).unwrap();
            let state = params["state"].clone();
            let browser = tokio::spawn(async move {
                let mut browser = TcpStream::connect(("127.0.0.1", redirect.port().unwrap())).await.unwrap();
                browser.write_all(b"GET /?code=fixture-").await.unwrap();
                browser.write_all(format!("code&state={state} HTTP/1.1\r\n\r\n").as_bytes()).await.unwrap();
                let mut reply = String::new();
                browser.read_to_string(&mut reply).await.unwrap();
                assert!(reply.contains("Cache-Control: no-store"));
                assert!(!reply.contains("fixture-code"));
            });
            let (mut stream, form) = read_token_request(&listener).await;
            assert_eq!(form["grant_type"], "authorization_code");
            assert_eq!(form["code"], "fixture-code");
            assert_eq!(form["client_id"], "app-id");
            assert_eq!(form["scope"], READ_ONLY_SCOPE);
            assert!(!form.contains_key("client_secret"));
            let derived = base64::engine::general_purpose::URL_SAFE_NO_PAD
                .encode(sha2::Sha256::digest(form["code_verifier"].as_bytes()));
            assert_eq!(params["code_challenge"], derived);
            browser.await.unwrap();
            token_fixture_response(&mut stream, "first-access", "fixture-refresh").await;
            let (mut stream, form) = read_token_request(&listener).await;
            assert_eq!(form["grant_type"], "refresh_token");
            assert_eq!(form["refresh_token"], "fixture-refresh");
            token_fixture_response(&mut stream, "next-access", "new-refresh").await;
        });
        auth.sign_in_with_browser(true, |url| opened.send(url::Url::parse(url).unwrap()).unwrap()).await.unwrap();
        assert_eq!(auth.access_token().await.unwrap(), "first-access");
        auth.invalidate("first-access").await;
        assert_eq!(auth.access_token().await.unwrap(), "next-access");
        auth.sign_out().await.unwrap();
        assert!(matches!(auth.access_token().await, Err(Error::NotSignedIn)));
        fixture.await.unwrap();
    }

    #[tokio::test]
    async fn organizational_refresh_does_not_follow_a_redirect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let http = oauth_http_builder().https_only(false).no_proxy().build().unwrap();
        let auth = auth_for_fixture(&listener, http);
        auth.store.save("fixture-refresh").unwrap();
        let fixture = tokio::spawn(async move {
            let (mut stream, _) = read_token_request(&listener).await;
            stream
                .write_all(b"HTTP/1.1 307 Temporary Redirect\r\nLocation: /leaked\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            assert!(tokio::time::timeout(Duration::from_millis(100), listener.accept()).await.is_err());
        });
        assert_eq!(auth.access_token().await.unwrap_err().status(), Some(307));
        fixture.await.unwrap();
    }

    #[test]
    fn only_a_real_oauth_refusal_asks_to_sign_in_again() {
        let oauth = |error: &str| format!(r#"{{"error":"{error}","error_description":"AADSTS70000: ..."}}"#);
        assert!(matches!(refusal(400, oauth("invalid_grant").as_bytes()), Error::NotSignedIn));
        assert!(matches!(refusal(400, oauth("interaction_required").as_bytes()), Error::Auth(_)));
        assert!(matches!(refusal(401, oauth("invalid_client").as_bytes()), Error::Auth(_)));
        // The service busy or failing: retried, never "sign in again".
        for status in [429, 500, 502, 503, 504] {
            let e = refusal(status, b"<html>Service Unavailable</html>");
            assert!(e.is_transient() && e.status() == Some(status), "{status}: {e}");
            let e = refusal(status, oauth("temporarily_unavailable").as_bytes());
            assert!(e.is_transient(), "{status}: {e}");
        }
        // A proxy's or captive portal's page isn't a refused sign-in either.
        let portal = refusal(403, b"<html>Please log in to the hotel Wi-Fi</html>");
        assert!(matches!(portal, Error::Status { status: 403, .. }));
    }

    struct NoStore;
    impl TokenStore for NoStore {
        fn load(&self) -> Result<Option<String>> {
            Ok(None)
        }
        fn save(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn clear(&self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn a_401_drops_only_the_token_that_got_it() {
        let auth = Auth::new(reqwest::Client::new(), "x".into(), "s", Box::new(NoStore));
        // Another request already refreshed after its own 401 on "old".
        *auth.access.lock().await =
            Some(Access { token: "new".into(), refresh_at: Instant::now() + Duration::from_secs(3600) });
        auth.invalidate("old").await;
        assert_eq!(auth.access_token().await.unwrap(), "new", "the newer token is kept");
        auth.invalidate("new").await;
        assert!(auth.access.lock().await.is_none());
    }

    struct SignedIn;
    impl TokenStore for SignedIn {
        fn load(&self) -> Result<Option<String>> {
            Ok(Some("rt".into()))
        }
        fn save(&self, _: &str) -> Result<()> {
            Ok(())
        }
        fn clear(&self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn no_token_request_goes_out_while_the_endpoint_asked_to_wait() {
        // The token endpoint resolves to a local listener that counts
        // connections (any attempt fails its TLS handshake there).
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let seen = std::sync::Arc::clone(&connections);
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                drop(sock);
            }
        });
        let http = reqwest::Client::builder().resolve("login.microsoftonline.com", addr).build().unwrap();
        let auth = Auth::new(http, "x".into(), "s", Box::new(SignedIn));
        *auth.retry_at.lock().unwrap() = Some(Instant::now() + Duration::from_secs(60));
        for _ in 0..3 {
            let e = auth.access_token().await.unwrap_err();
            assert!(e.is_transient() && e.status() == Some(429), "{e}");
        }
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert!(auth.retry_after() > Duration::from_secs(50), "the wait isn't consumed");

        // Once the wait is over, the endpoint is asked again.
        *auth.retry_at.lock().unwrap() = Some(Instant::now());
        assert!(auth.access_token().await.is_err());
        assert_eq!(connections.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[cfg(windows)]
    #[test]
    fn dpapi_store_roundtrip() {
        let dir = std::env::temp_dir().join(format!("oneup-auth-test-{}", std::process::id()));
        let store = DpapiFileStore::new(dir.join("token.dpapi"));
        assert_eq!(store.load().unwrap(), None);
        store.save("rt-123").unwrap();
        assert!(usable_sign_in(&dir.join("token.dpapi")));
        store.note_refused(true).unwrap();
        assert!(!usable_sign_in(&dir.join("token.dpapi")), "still there, but refused");
        assert_eq!(store.load().unwrap().as_deref(), Some("rt-123"), "kept");
        store.save("rt-123").unwrap();
        assert!(usable_sign_in(&dir.join("token.dpapi")), "a new sign-in counts again");
        store.note_refused(true).unwrap();
        assert_eq!(store.load().unwrap().as_deref(), Some("rt-123"));
        assert_ne!(std::fs::read(dir.join("token.dpapi")).unwrap(), b"rt-123");
        store.clear().unwrap();
        store.clear().unwrap();
        assert_eq!(store.load().unwrap(), None);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
