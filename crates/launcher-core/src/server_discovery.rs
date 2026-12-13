//! Explicit V2 discovery. Reading a descriptor neither binds an instance nor grants access.

use crate::{TaskErrorCode, http, task_failure};
use anyhow::{Context, Result};
use mossbridge_protocol::MAX_URL_BYTES;
use mossbridge_protocol::v2::{
    DISCOVERY_PATH, MAX_DESCRIPTOR_BYTES, ServerDescriptor, parse_descriptor, validate_server_id,
};
use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::redirect::Policy;
use std::io::Read;
use std::time::Duration;
use url::{Host, Url};

const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(5);

/// GET the public descriptor from a service origin. An existing binding must pass
/// its pinned ID; a mismatch is an error, never an instruction to rebind.
pub fn discover_server(origin: &str, expected_server_id: Option<&str>) -> Result<ServerDescriptor> {
    let endpoint = discovery_endpoint(origin)?;
    if let Some(expected) = expected_server_id {
        validate_server_id(expected)
            .map_err(|_| task_failure(TaskErrorCode::InvalidPlan, "Invalid expected server ID"))?;
    }
    let response = discovery_client(&endpoint)?
        .get(endpoint)
        .header(ACCEPT, "application/json")
        .send()
        .context("Mossbridge server discovery request failed")?;
    let status = response.status();
    if status != StatusCode::OK {
        let code = match status {
            StatusCode::NOT_FOUND => TaskErrorCode::NotFound,
            status if status.is_redirection() => TaskErrorCode::Security,
            _ => TaskErrorCode::Network,
        };
        return Err(task_failure(
            code,
            format!("Server discovery returned HTTP {status}"),
        ));
    }
    let json = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"));
    if !json {
        return Err(task_failure(
            TaskErrorCode::Unsupported,
            "Expected application/json for server discovery",
        ));
    }
    let limit = MAX_DESCRIPTOR_BYTES as u64;
    if response
        .content_length()
        .is_some_and(|length| length > limit)
    {
        return Err(oversized_descriptor());
    }
    let mut bytes = Vec::new();
    response
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .context("Read server descriptor")?;
    if bytes.len() > MAX_DESCRIPTOR_BYTES {
        return Err(oversized_descriptor());
    }
    let descriptor = parse_descriptor(&bytes).map_err(|_| {
        task_failure(
            TaskErrorCode::Unsupported,
            "Invalid or unsupported V2 server descriptor",
        )
    })?;
    if expected_server_id.is_some_and(|expected| expected != descriptor.server_id) {
        return Err(task_failure(
            TaskErrorCode::Security,
            "Discovered server ID does not match the expected ID",
        ));
    }
    Ok(descriptor)
}

fn oversized_descriptor() -> anyhow::Error {
    task_failure(
        TaskErrorCode::SizeMismatch,
        format!("Server descriptor exceeds {MAX_DESCRIPTOR_BYTES} bytes"),
    )
}

fn is_loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

fn discovery_client(url: &Url) -> Result<Client> {
    // Never forward loopback requests (including plaintext HTTP) to a configured proxy.
    if is_loopback(url) {
        return Client::builder()
            .no_proxy()
            .user_agent(format!(
                "{}/{}",
                crate::LAUNCHER_NAME,
                crate::LAUNCHER_VERSION
            ))
            .timeout(DISCOVERY_TIMEOUT)
            .redirect(Policy::none())
            .build()
            .context("Create local discovery client");
    }
    http::client_with_timeout_and_redirects(DISCOVERY_TIMEOUT, Policy::none()).map_err(|_| {
        task_failure(
            TaskErrorCode::Network,
            "Create discovery client or check proxy settings",
        )
    })
}

fn discovery_endpoint(origin: &str) -> Result<Url> {
    let invalid_origin = || {
        task_failure(
            TaskErrorCode::InvalidPlan,
            "Expected a service origin such as https://host[:port] without credentials, path, query or fragment",
        )
    };
    // Check the input before URL normalization can erase a path like /a/..
    // or an empty userinfo component. Never echo rejected origins in errors.
    if origin.len() > MAX_URL_BYTES
        || origin
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(invalid_origin());
    }
    let (scheme, rest) = origin.split_once("://").ok_or_else(invalid_origin)?;
    if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
        return Err(invalid_origin());
    }
    let authority = rest.strip_suffix('/').unwrap_or(rest);
    if authority.is_empty()
        || authority.ends_with(':')
        || authority.contains(['@', '/', '\\', '?', '#'])
    {
        return Err(invalid_origin());
    }
    let mut url = Url::parse(origin).map_err(|_| invalid_origin())?;
    if url.host().is_none() || url.port() == Some(0) || url.path() != "/" {
        return Err(invalid_origin());
    }
    if url.scheme() != "https" && !(url.scheme() == "http" && is_loopback(&url)) {
        return Err(task_failure(
            TaskErrorCode::Security,
            "Server discovery requires HTTPS except for loopback HTTP",
        ));
    }
    url.set_path(DISCOVERY_PATH);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_only_a_fixed_path_on_an_explicit_service_origin() {
        for origin in [
            "https://example.com",
            "http://127.0.0.1:35384",
            "http://[::1]",
            "http://localhost",
        ] {
            let endpoint = discovery_endpoint(&format!("{origin}/")).unwrap();
            assert_eq!(endpoint.as_str(), format!("{origin}{DISCOVERY_PATH}"));
        }
        for invalid in [
            "play.example.com:25565",
            "https:example.org",
            "https:user@example.org?redirect=://other.example",
            "https:///example.org",
            "ftp://example.org",
            "http://example.org",
            "http://localhost.example.org",
            "http://[::2]",
            "https://user@example.org",
            "https://@example.org",
            "https://example.org/?secret",
            "https://example.org/#section",
            "https://example.org/..",
            "https://example.org/%2e/",
            "https://example.org//",
            "https://example.org\\a",
            "https://example.org:0",
            "https://example.org:",
            "https://example.\norg",
        ] {
            assert!(discovery_endpoint(invalid).is_err(), "{invalid}");
        }
    }
}
