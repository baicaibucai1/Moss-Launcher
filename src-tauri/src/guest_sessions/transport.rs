//! Draft session endpoints and local limits. Never propagate response bodies or HTTP errors.
use super::{Failure, now};
use reqwest::{
    StatusCode, Url,
    blocking::Client,
    header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderValue},
};
use serde::Deserialize;
use std::{
    collections::HashSet,
    io::Read,
    time::{Duration, Instant},
};

pub(super) const MAX_IN_FLIGHT: usize = 4;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_BODY: u64 = 16 * 1024;
const MAX_LIFETIME: u64 = 15 * 60;
const MAX_TOKEN: usize = 2048;
const MAX_SUBJECT: usize = 128;
const MAX_SCOPES: usize = 32;
const MAX_SCOPE: usize = 64;

// Neither the wire response nor the credential implements Debug or Serialize.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Response {
    session_token: String,
    expires_at: u64,
    subject_id: String,
    scopes: Vec<String>,
}

pub(super) struct Credential {
    // One identity for all grants of this login. Never sent to the WebView.
    pub login: std::sync::Arc<()>,
    pub release_generation: Option<String>,
    pub presentation_generation: Option<String>,
    value: HeaderValue,
    pub expires_at: u64,
    pub deadline: Instant,
}

impl Credential {
    pub(super) fn authorization(&self) -> HeaderValue {
        self.value.clone()
    }
    // Moving the wall clock back must not extend an already-issued session.
    pub fn expired(&self) -> bool {
        now() >= self.expires_at || Instant::now() >= self.deadline
    }
}

pub(super) fn allowed(origin: &str) -> bool {
    #[cfg(test)]
    if let Ok(url) = Url::parse(origin)
        && url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
    {
        return true;
    }
    origin.starts_with("https://")
}

#[cfg(test)]
mod test_https;
#[cfg(test)]
pub(super) use test_https::TestHttps;

fn endpoint(
    #[cfg(test)] https: Option<&TestHttps>,
    origin: &str,
    path: &str,
) -> Result<(Client, Url), Failure> {
    if !allowed(origin) {
        return Err(Failure::Source);
    }
    let mut url = Url::parse(origin).map_err(|_| Failure::Source)?;
    url.set_path(path);
    #[cfg(test)]
    if let Some(https) = https {
        return Ok((https.client(origin)?.clone(), url));
    }
    let local = matches!(url.host(), Some(url::Host::Ipv4(ip)) if ip.is_loopback())
        || matches!(url.host(), Some(url::Host::Ipv6(ip)) if ip.is_loopback())
        || url.host_str() == Some("localhost");
    let client = if local {
        Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .timeout(REQUEST_TIMEOUT)
            .build()
            .map_err(|_| Failure::Network)?
    } else {
        launcher_core::http::session_client(&url, REQUEST_TIMEOUT).map_err(|_| Failure::Network)?
    };
    Ok((client, url))
}

fn valid_id(id: &str, max: usize) -> bool {
    (1..=max).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.:".contains(&b))
}

fn parse(body: &[u8], clock: u64) -> Result<Credential, Failure> {
    // Serde also accepts positional arrays for structs. Require a JSON object.
    if body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
        return Err(Failure::Invalid);
    }
    let wire: Response = serde_json::from_slice(body).map_err(|_| Failure::Invalid)?;
    let token = wire.session_token.trim_end_matches('=');
    let mut unique = HashSet::new();
    if token.is_empty()
        || wire.session_token.len() > MAX_TOKEN
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~+/".contains(&b))
        || wire.expires_at <= clock
        || wire.expires_at - clock > MAX_LIFETIME
        || !valid_id(&wire.subject_id, MAX_SUBJECT)
        || wire.scopes.len() > MAX_SCOPES
        || !wire
            .scopes
            .iter()
            .all(|s| valid_id(s, MAX_SCOPE) && unique.insert(s.as_str()))
    {
        return Err(Failure::Invalid);
    }
    let mut header = HeaderValue::from_str(&format!("Bearer {}", wire.session_token))
        .map_err(|_| Failure::Invalid)?;
    header.set_sensitive(true);
    // A public local generation distinguishes re-logins, including within one second.
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    Ok(Credential {
        login: Default::default(),
        release_generation: unique.contains("release:read").then(|| {
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .to_string()
        }),
        presentation_generation: unique.contains("presentation:read").then(|| {
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                .to_string()
        }),
        value: header,
        expires_at: wire.expires_at,
        deadline: Instant::now() + Duration::from_secs(wire.expires_at - clock),
    })
}

#[cfg(test)]
thread_local! {
    pub(super) static LOGIN_SENDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    pub(super) static LOGOUT_SENDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn login(
    #[cfg(test)] https: Option<&TestHttps>,
    origin: &str,
    player: &str,
    check: impl FnOnce() -> Result<(), Failure>,
) -> Result<Credential, Failure> {
    let (client, url) = endpoint(
        #[cfg(test)]
        https,
        origin,
        "/v2/sessions",
    )?;
    let request = client
        .post(url)
        .timeout(REQUEST_TIMEOUT)
        .header(ACCEPT, "application/json")
        .json(&serde_json::json!({"method":"guest", "playerName":player}));
    check()?;
    #[cfg(test)]
    LOGIN_SENDS.set(LOGIN_SENDS.get() + 1);
    let response = request.send().map_err(|_| Failure::Network)?;
    match response.status() {
        StatusCode::OK | StatusCode::CREATED => (),
        status if status.is_client_error() => return Err(Failure::Rejected),
        _ => return Err(Failure::Invalid),
    }
    let mut types = response.headers().get_all(CONTENT_TYPE).iter();
    if !types
        .next()
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
        || types.next().is_some()
        || response.content_length().is_some_and(|n| n > MAX_BODY)
    {
        return Err(Failure::Invalid);
    }
    let mut body = Vec::new();
    response
        .take(MAX_BODY + 1)
        .read_to_end(&mut body)
        .map_err(|_| Failure::Network)?;
    if body.len() as u64 > MAX_BODY {
        return Err(Failure::Invalid);
    }
    parse(&body, now())
}

pub(super) fn logout(
    #[cfg(test)] https: Option<&TestHttps>,
    origin: &str,
    credential: Credential,
    check: impl FnOnce() -> Result<(), Failure>,
) -> Result<(), Failure> {
    let (client, url) = endpoint(
        #[cfg(test)]
        https,
        origin,
        "/v2/sessions/current",
    )?;
    check()?;
    if credential.expired() {
        return Err(Failure::Invalid);
    }
    let request = client
        .delete(url)
        .timeout(REQUEST_TIMEOUT)
        .header(AUTHORIZATION, credential.value);
    #[cfg(test)]
    LOGOUT_SENDS.set(LOGOUT_SENDS.get() + 1);
    let response = request.send().map_err(|_| Failure::Network)?;
    if response.status() != StatusCode::NO_CONTENT {
        return Err(Failure::Invalid);
    }
    Ok(())
}

pub(super) fn presentation(
    #[cfg(test)] https: Option<&TestHttps>,
    origin: &str,
    authorize: impl FnOnce() -> Result<HeaderValue, Failure>,
) -> Result<mossbridge_protocol::v2::presentation::Presentation, Failure> {
    use mossbridge_protocol::v2::presentation::{MAX_PRESENTATION_BYTES, parse_presentation};
    let (bytes, auth) = private_get(
        #[cfg(test)]
        https,
        origin,
        "/v2/presentation",
        MAX_PRESENTATION_BYTES,
        authorize,
    )?;
    let data = parse_presentation(&bytes).map_err(|_| Failure::Invalid)?;
    // Reject even escaped echoes of our own bearer before projecting text for IPC.
    let token = auth
        .to_str()
        .ok()
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(Failure::Invalid)?;
    if data.display_name.contains(token)
        || data
            .announcements
            .iter()
            .any(|a| a.title.contains(token) || a.body.contains(token))
    {
        return Err(Failure::Invalid);
    }
    Ok(data)
}

pub(super) fn private_get(
    #[cfg(test)] https: Option<&TestHttps>,
    origin: &str,
    path: &str,
    limit: usize,
    authorize: impl FnOnce() -> Result<HeaderValue, Failure>,
) -> Result<(Vec<u8>, HeaderValue), Failure> {
    let (client, url) = endpoint(
        #[cfg(test)]
        https,
        origin,
        path,
    )?;
    let auth = authorize()?;
    let response = client
        .get(url)
        .timeout(REQUEST_TIMEOUT)
        .header(ACCEPT, "application/json")
        .header(AUTHORIZATION, auth.clone())
        .send()
        .map_err(|_| Failure::Network)?;
    match response.status() {
        StatusCode::OK => (),
        StatusCode::UNAUTHORIZED => return Err(Failure::SessionExpired),
        StatusCode::FORBIDDEN => return Err(Failure::Unauthorized),
        StatusCode::NOT_FOUND if path != "/v2/presentation" => return Err(Failure::NoRelease),
        status if status.is_server_error() => return Err(Failure::Network),
        _ => return Err(Failure::Invalid),
    }
    {
        let mut headers = response
            .headers()
            .get_all(reqwest::header::CACHE_CONTROL)
            .iter();
        let policy = headers
            .next()
            .and_then(|v| v.to_str().ok())
            .ok_or(Failure::Invalid)?;
        let mut directives = policy
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .collect::<Vec<_>>();
        directives.sort_unstable();
        if headers.next().is_some() || directives != ["no-store", "private"] {
            return Err(Failure::Invalid);
        }
    }
    let mut types = response.headers().get_all(CONTENT_TYPE).iter();
    let mime = types
        .next()
        .and_then(|v| v.to_str().ok())
        .ok_or(Failure::Invalid)?;
    let mut parts = mime.split(';').map(str::trim);
    if !parts
        .next()
        .is_some_and(|s| s.eq_ignore_ascii_case("application/json"))
        || parts
            .next()
            .is_some_and(|s| !s.eq_ignore_ascii_case("charset=utf-8"))
        || parts.next().is_some()
        || types.next().is_some()
        || response
            .content_length()
            .is_some_and(|size| size > limit as u64)
    {
        return Err(Failure::Invalid);
    }
    let mut bytes = Vec::new();
    response
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| Failure::Network)?;
    if bytes.len() > limit {
        return Err(Failure::Invalid);
    }
    Ok((bytes, auth))
}
