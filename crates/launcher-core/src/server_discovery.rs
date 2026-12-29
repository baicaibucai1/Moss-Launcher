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

/// Typed error context for clients that distinguish an ID change from other
/// security failures. The existing task error code stays Security.
#[derive(Debug)]
pub struct ServerIdentityMismatch;

impl std::fmt::Display for ServerIdentityMismatch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Server identity mismatch")
    }
}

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
        // A request-level deadline also covers a slowly streamed body.
        .timeout(DISCOVERY_TIMEOUT)
        .header(ACCEPT, "application/json")
        .send()
        .map_err(|error| {
            if error.is_timeout() {
                task_failure(TaskErrorCode::Timeout, "Server discovery request timed out")
            } else {
                task_failure(
                    TaskErrorCode::Network,
                    "Server discovery request failed; check the network and proxy settings",
                )
            }
        })?;
    validate_discovery_response(response, expected_server_id)
}

/// Check a received descriptor's status, media type, size, schema and identity.
/// The caller is responsible for authenticating the transport before this step.
pub fn validate_discovery_response(
    response: reqwest::blocking::Response,
    expected_server_id: Option<&str>,
) -> Result<ServerDescriptor> {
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
        .map_err(|error| {
            if error.kind() == std::io::ErrorKind::TimedOut {
                task_failure(
                    TaskErrorCode::Timeout,
                    "Reading the server descriptor timed out",
                )
            } else {
                task_failure(
                    TaskErrorCode::Network,
                    "Could not read the server descriptor response",
                )
            }
        })?;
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
        )
        .context(ServerIdentityMismatch));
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
    http::server_client(url, DISCOVERY_TIMEOUT, Policy::none()).map_err(|_| {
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

/// Validate a service origin using the discovery rules and return its stable
/// origin serialization. Host casing and an explicit default port collapse,
/// while protocol and non-default ports remain part of the trust scope.
pub fn normalize_discovery_origin(origin: &str) -> Result<String> {
    let mut endpoint = discovery_endpoint(origin)?;
    endpoint.set_path("/");
    endpoint.set_query(None);
    endpoint.set_fragment(None);
    Ok(endpoint.origin().ascii_serialization())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_error_code;
    use std::io::{ErrorKind, Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Instant;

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

    #[test]
    fn normalizes_only_equivalent_service_origins() {
        assert_eq!(
            normalize_discovery_origin("HTTPS://Example.COM:443/").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            normalize_discovery_origin("https://example.com").unwrap(),
            "https://example.com"
        );
        assert_eq!(
            normalize_discovery_origin("https://example.com:444").unwrap(),
            "https://example.com:444"
        );
        assert_eq!(
            normalize_discovery_origin("http://127.0.0.1:80").unwrap(),
            "http://127.0.0.1"
        );
        assert!(normalize_discovery_origin("https://example.com/path").is_err());
    }

    const VALID_DESCRIPTOR: &str = r#"{"protocolVersion":2,"serverId":"7ce348fb-b8b9-4253-9e37-7a54f52f9130","name":"Loopback Server","gameAddress":"play.example.test:25565","capabilities":[]}"#;

    fn assert_local_discovery(
        status: &str,
        content_type: &str,
        body: &str,
        expected_id: Option<&str>,
    ) -> Result<ServerDescriptor> {
        // Bind a fresh loopback listener for every test and keep the HTTP client
        // restricted to the explicit local discovery endpoint.
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let response_body = body.as_bytes().to_vec();
        let response_type = content_type.to_string();
        let response_status = status.to_string();
        let worker = thread::spawn(move || -> std::io::Result<()> {
            let deadline = Instant::now() + DISCOVERY_TIMEOUT;
            let mut stream = loop {
                match listener.accept() {
                    Ok((stream, _)) => break stream,
                    Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(e) => return Err(e),
                }
            };
            stream.set_nonblocking(false)?;
            stream.set_read_timeout(Some(DISCOVERY_TIMEOUT))?;
            stream.set_write_timeout(Some(DISCOVERY_TIMEOUT))?;
            let mut request = [0_u8; 4096];
            let mut length = 0;
            while !request[..length]
                .windows(4)
                .any(|bytes| bytes == b"\r\n\r\n")
            {
                let count = stream.read(&mut request[length..])?;
                assert!(count > 0, "incomplete or oversized request headers");
                length += count;
            }
            let request = String::from_utf8_lossy(&request[..length]).to_ascii_lowercase();
            assert!(request.starts_with("get /v2/server http/"));
            assert!(!request.contains("authorization:"));
            assert!(!request.contains("cookie:"));
            write!(
                stream,
                "HTTP/1.1 {response_status}\r\nContent-Type: {response_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response_body.len()
            )?;
            // A client may close immediately after rejecting Content-Length.
            match stream.write_all(&response_body) {
                Err(e)
                    if response_body.len() > MAX_DESCRIPTOR_BYTES
                        && matches!(
                            e.kind(),
                            ErrorKind::BrokenPipe
                                | ErrorKind::ConnectionReset
                                | ErrorKind::ConnectionAborted
                        ) =>
                {
                    Ok(())
                }
                result => result,
            }
        });
        let result = discover_server(&format!("http://{address}"), expected_id);
        worker.join().expect("join local HTTP server")?;
        result
    }

    #[test]
    fn discovers_a_valid_descriptor_without_credentials() {
        let descriptor =
            assert_local_discovery("200 OK", "application/json", VALID_DESCRIPTOR, None)
                .expect("valid descriptor");
        assert_eq!(descriptor.name, "Loopback Server");
        assert_eq!(descriptor.protocol_version, 2);
        assert_eq!(descriptor.capabilities, Vec::<String>::new());
        assert_eq!(descriptor.admission, None);
    }

    #[test]
    fn optional_admission_is_absent_when_sessions_are_not_advertised() {
        let descriptor = assert_local_discovery(
            "200 OK",
            "application/json; charset=utf-8",
            VALID_DESCRIPTOR,
            None,
        )
        .expect("valid descriptor without optional admission");
        assert!(descriptor.admission.is_none());
    }

    #[test]
    fn rejects_invalid_json_and_unsupported_versions() {
        let invalid_json = assert_local_discovery("200 OK", "application/json", "{bad json", None)
            .expect_err("invalid JSON must fail");
        assert_eq!(
            task_error_code(&invalid_json),
            Some(TaskErrorCode::Unsupported)
        );

        let unsupported =
            VALID_DESCRIPTOR.replace("\"protocolVersion\":2", "\"protocolVersion\":3");
        let invalid_version =
            assert_local_discovery("200 OK", "application/json", &unsupported, None)
                .expect_err("unsupported version must fail");
        assert_eq!(
            task_error_code(&invalid_version),
            Some(TaskErrorCode::Unsupported)
        );
    }

    #[test]
    fn rejects_a_server_identity_mismatch() {
        let error = assert_local_discovery(
            "200 OK",
            "application/json",
            VALID_DESCRIPTOR,
            Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa"),
        )
        .expect_err("identity mismatch must fail");
        assert!(error.is::<ServerIdentityMismatch>());
        assert_eq!(task_error_code(&error), Some(TaskErrorCode::Security));
    }

    #[test]
    fn redirects_and_oversized_bodies_are_not_legacy_servers() {
        let redirect =
            assert_local_discovery("302 Found", "application/json", "", None).unwrap_err();
        assert_eq!(task_error_code(&redirect), Some(TaskErrorCode::Security));
        assert!(!redirect.is::<ServerIdentityMismatch>());
        let big = " ".repeat(MAX_DESCRIPTOR_BYTES + 1);
        let oversized =
            assert_local_discovery("200 OK", "application/json", &big, None).unwrap_err();
        assert_eq!(
            task_error_code(&oversized),
            Some(TaskErrorCode::SizeMismatch)
        );
    }

    #[test]
    fn rejects_an_invalid_admission_policy() {
        let invalid = VALID_DESCRIPTOR.replace(
            "\"capabilities\":[]",
            "\"capabilities\":[\"sessions\"],\"admission\":{\"offline\":\"disabled\",\"official\":\"disabled\"}",
        );
        let error = assert_local_discovery("200 OK", "application/json", &invalid, None)
            .expect_err("invalid admission policy must fail");
        assert_eq!(task_error_code(&error), Some(TaskErrorCode::Unsupported));
    }

    #[test]
    fn returns_the_declared_partial_capabilities_and_admission() {
        let partial = VALID_DESCRIPTOR.replace(
            "\"capabilities\":[]",
            "\"capabilities\":[\"sessions\"],\"admission\":{\"offline\":\"invite\",\"official\":\"open\"}",
        );
        let descriptor = assert_local_discovery("200 OK", "application/json", &partial, None)
            .expect("valid partial capability description");
        assert_eq!(descriptor.capabilities, vec!["sessions"]);
        assert_eq!(
            descriptor.admission,
            Some(mossbridge_protocol::v2::AdmissionPolicy {
                offline: mossbridge_protocol::v2::EntryPolicy::Invite,
                official: mossbridge_protocol::v2::EntryPolicy::Open,
            })
        );
    }

    #[test]
    fn reports_404_for_an_old_server_and_redacts_error_details() {
        let old_server = assert_local_discovery(
            "404 Not Found",
            "application/json",
            "{\"error\":{\"message\":\"private_response_body\"}}",
            None,
        )
        .expect_err("V1 server does not provide V2 discovery");
        assert_eq!(task_error_code(&old_server), Some(TaskErrorCode::NotFound));
        assert!(!format!("{old_server:#}").contains("private_response_body"));

        let invalid_origin = discover_server("https://user@example.test", None)
            .expect_err("user information is not allowed");
        let message = format!("{invalid_origin:#}");
        assert!(!message.contains("user"));
        assert!(!message.contains("secret"));
    }
}
