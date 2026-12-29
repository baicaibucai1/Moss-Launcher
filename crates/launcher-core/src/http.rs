use crate::process::hide_console_window;
use crate::task::CancelToken;
use anyhow::{Context, Result, bail};
use reqwest::blocking::{Client, Response};
use reqwest::redirect::Policy;
use sha1::{Digest, Sha1};
use sha2::{Sha256, Sha512};
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::Command;
use std::thread;
use std::time::Duration;

pub fn client() -> Result<Client> {
    client_with_timeout(Duration::from_secs(120))
}

pub fn client_with_timeout(timeout: Duration) -> Result<Client> {
    build_client(timeout, None, None)
}

pub fn client_with_timeout_and_redirects(timeout: Duration, redirects: Policy) -> Result<Client> {
    build_client(timeout, Some(redirects), None)
}

pub fn safe_redirect_policy(limit: usize) -> Policy {
    Policy::custom(move |attempt| {
        match validate_redirect_chain(attempt.previous(), attempt.url(), limit) {
            Ok(()) => attempt.follow(),
            Err(reason) => attempt.error(reason),
        }
    })
}

fn validate_redirect_chain(
    previous: &[reqwest::Url],
    next: &reqwest::Url,
    limit: usize,
) -> Result<(), String> {
    if previous.len() >= limit {
        return Err("download exceeded the redirect limit".to_string());
    }
    if !matches!(next.scheme(), "http" | "https") || next.host_str().is_none() {
        return Err("download redirected to an unsupported URL".to_string());
    }
    if next.username() != "" || next.password().is_some() {
        return Err("download redirected to a URL containing credentials".to_string());
    }
    if previous.iter().any(|url| url.scheme() == "https") && next.scheme() != "https" {
        return Err("HTTPS download was redirected to insecure HTTP".to_string());
    }
    Ok(())
}

// This shared NAT host has no operator-controlled DNS. Trust only the
// workshop's public leaf for its dedicated CLI origin, never for other ports,
// redirects, global download clients, or the operating system.
fn workshop_origin(url: &reqwest::Url) -> bool {
    url.origin().ascii_serialization() == "https://mc3.rhymc.com:35386"
}

pub fn server_client(url: &reqwest::Url, timeout: Duration, redirects: Policy) -> Result<Client> {
    build_client(timeout, Some(redirects), Some(url))
}

/// Keep the same origin-specific TLS and proxy settings as discovery. Never
/// redirect or replay a private request, even on a transport-level retry.
pub fn session_client(url: &reqwest::Url, timeout: Duration) -> Result<Client> {
    let builder = Client::builder().retry(reqwest::retry::never());
    configure_client(builder, timeout, Some(Policy::none()), Some(url))
}

fn build_client(
    timeout: Duration,
    redirects: Option<Policy>,
    server: Option<&reqwest::Url>,
) -> Result<Client> {
    configure_client(Client::builder(), timeout, redirects, server)
}

fn configure_client(
    builder: reqwest::blocking::ClientBuilder,
    timeout: Duration,
    redirects: Option<Policy>,
    server: Option<&reqwest::Url>,
) -> Result<Client> {
    let mut builder = builder
        .user_agent(format!(
            "{}/{}",
            crate::LAUNCHER_NAME,
            crate::LAUNCHER_VERSION
        ))
        .connect_timeout(timeout.min(Duration::from_secs(20)))
        .timeout(timeout);

    if server.is_some_and(workshop_origin) {
        builder = builder
            .add_root_certificate(reqwest::Certificate::from_pem(include_bytes!(
                "workshop.pem"
            ))?)
            .redirect(Policy::none());
    } else {
        builder = builder.redirect(redirects.unwrap_or_else(|| safe_redirect_policy(10)));
    }

    if let Some(proxy) = configured_proxy() {
        builder = builder
            .proxy(reqwest::Proxy::all(&proxy).with_context(|| format!("invalid proxy {proxy}"))?);
    }

    builder.build().context("create HTTP client")
}

pub fn configured_proxy() -> Option<String> {
    for name in [
        "MOSSBRIDGE_PROXY",
        "MC_LAUNCHER_PROXY",
        "HTTPS_PROXY",
        "https_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ] {
        if let Ok(value) = std::env::var(name) {
            let value = value.trim();
            if !value.is_empty() {
                return Some(value.to_string());
            }
        }
    }

    #[cfg(windows)]
    {
        windows_system_proxy()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

pub fn configured_proxy_display() -> Option<String> {
    let proxy = configured_proxy()?;
    proxy_display(&proxy)
}

fn proxy_display(proxy: &str) -> Option<String> {
    let parsed = reqwest::Url::parse(proxy).ok()?;
    let host = parsed.host_str()?;
    match parsed.port_or_known_default() {
        Some(port) => Some(format!("{}://{host}:{port}", parsed.scheme())),
        None => Some(format!("{}://{host}", parsed.scheme())),
    }
}

#[cfg(windows)]
fn windows_system_proxy() -> Option<String> {
    let enabled = query_registry_value(
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
        "ProxyEnable",
    )?;
    if !proxy_enabled(&enabled) {
        return None;
    }
    let server = query_registry_value(
        r"HKCU\Software\Microsoft\Windows\CurrentVersion\Internet Settings",
        "ProxyServer",
    )?;
    let server = server.trim();
    if server.is_empty() {
        return None;
    }
    let candidate = server
        .split(';')
        .find_map(|entry| {
            entry
                .strip_prefix("https=")
                .or_else(|| entry.strip_prefix("http="))
        })
        .unwrap_or(server)
        .trim();
    if candidate.is_empty() {
        return None;
    }
    if candidate.contains("://") {
        Some(candidate.to_string())
    } else {
        Some(format!("http://{candidate}"))
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn proxy_enabled(value: &str) -> bool {
    matches!(value.trim(), "1" | "0x1" | "0X1")
}

#[cfg(windows)]
fn query_registry_value(key: &str, name: &str) -> Option<String> {
    let mut command = Command::new("reg");
    command.args(["query", key, "/v", name]);
    hide_console_window(&mut command);
    let output = command.output().ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find(|line| line.contains(name))
        .and_then(|line| line.split_whitespace().last())
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
}

pub fn get_json<T: serde::de::DeserializeOwned>(client: &Client, url: &str) -> Result<T> {
    let response = client
        .get(url)
        .send()
        .with_context(|| format!("GET {url}"))?
        .error_for_status()
        .with_context(|| format!("HTTP error for {url}"))?;
    response
        .json::<T>()
        .with_context(|| format!("parse JSON from {url}"))
}

pub fn sha1_file(path: &Path) -> Result<String> {
    hash_file(path, HashAlgorithm::Sha1)
}

pub fn sha1_file_with_cancel(path: &Path, cancel: &CancelToken) -> Result<String> {
    hash_file_with_control(path, HashAlgorithm::Sha1, Some(cancel))
}

pub fn sha256_file(path: &Path) -> Result<String> {
    hash_file(path, HashAlgorithm::Sha256)
}

pub fn sha512_file(path: &Path) -> Result<String> {
    hash_file(path, HashAlgorithm::Sha512)
}

fn hash_file(path: &Path, algorithm: HashAlgorithm) -> Result<String> {
    hash_file_with_control(path, algorithm, None)
}

fn hash_file_with_control(
    path: &Path,
    algorithm: HashAlgorithm,
    cancel: Option<&CancelToken>,
) -> Result<String> {
    if let Some(cancel) = cancel {
        cancel.check()?;
    }
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = FileHasher::new(algorithm);
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        if let Some(cancel) = cancel {
            cancel.check()?;
        }
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher.finish())
}

pub fn download_if_needed(
    client: &Client,
    url: &str,
    destination: &Path,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
) -> Result<bool> {
    download_verified(
        client,
        url,
        destination,
        expected_sha1.map(|value| (HashAlgorithm::Sha1, value)),
        expected_size,
        None,
    )
}

pub fn download_if_needed_sha256(
    client: &Client,
    url: &str,
    destination: &Path,
    expected_sha256: Option<&str>,
    expected_size: Option<u64>,
) -> Result<bool> {
    download_verified(
        client,
        url,
        destination,
        expected_sha256.map(|value| (HashAlgorithm::Sha256, value)),
        expected_size,
        None,
    )
}

pub fn download_if_needed_sha512(
    client: &Client,
    url: &str,
    destination: &Path,
    expected_sha512: Option<&str>,
    expected_size: Option<u64>,
) -> Result<bool> {
    download_verified(
        client,
        url,
        destination,
        expected_sha512.map(|value| (HashAlgorithm::Sha512, value)),
        expected_size,
        None,
    )
}

pub fn download_if_needed_sha1_with_header(
    client: &Client,
    url: &str,
    destination: &Path,
    header_name: &str,
    header_value: &str,
    expected_sha1: Option<&str>,
    expected_size: Option<u64>,
) -> Result<bool> {
    download_verified(
        client,
        url,
        destination,
        expected_sha1.map(|value| (HashAlgorithm::Sha1, value)),
        expected_size,
        Some((header_name, header_value)),
    )
}

fn download_verified(
    client: &Client,
    url: &str,
    destination: &Path,
    expected_hash: Option<(HashAlgorithm, &str)>,
    expected_size: Option<u64>,
    request_header: Option<(&str, &str)>,
) -> Result<bool> {
    if destination.is_file() {
        if let Some((algorithm, expected)) = expected_hash {
            if hash_file(destination, algorithm)?.eq_ignore_ascii_case(expected) {
                return Ok(false);
            }
        } else if let Some(expected) = expected_size {
            if fs::metadata(destination)?.len() == expected {
                return Ok(false);
            }
        } else {
            return Ok(false);
        }
    }

    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("create parent directory {}", parent.display()))?;
    }

    let temp = temporary_path(destination);
    let mut last_error = None;

    for attempt in 1..=5 {
        match download_once(
            client,
            url,
            &temp,
            expected_hash,
            expected_size,
            request_header,
        ) {
            Ok(()) => {
                if destination.exists() {
                    fs::remove_file(destination)
                        .with_context(|| format!("replace {}", destination.display()))?;
                }
                fs::rename(&temp, destination).with_context(|| {
                    format!(
                        "move downloaded file {} to {}",
                        temp.display(),
                        destination.display()
                    )
                })?;
                return Ok(true);
            }
            Err(error) => {
                let _ = fs::remove_file(&temp);
                last_error = Some(error);
                if attempt < 5 {
                    thread::sleep(Duration::from_millis(750 * attempt as u64));
                }
            }
        }
    }

    Err(last_error.unwrap_or_else(|| anyhow::anyhow!("download failed")))
        .with_context(|| format!("download {url}"))
}

fn download_once(
    client: &Client,
    url: &str,
    destination: &Path,
    expected_hash: Option<(HashAlgorithm, &str)>,
    expected_size: Option<u64>,
    request_header: Option<(&str, &str)>,
) -> Result<()> {
    let mut request = client.get(url);
    if let Some((name, value)) = request_header {
        request = request.header(name, value);
    }
    let mut response: Response = request
        .send()
        .with_context(|| format!("GET {url}"))?
        .error_for_status()
        .with_context(|| format!("HTTP error for {url}"))?;

    match (expected_size, response.content_length()) {
        (Some(expected), Some(actual)) if actual != expected => {
            bail!("content-length mismatch for {url}: expected {expected}, got {actual}");
        }
        _ => {}
    }

    let mut file = File::create(destination)
        .with_context(|| format!("create temporary file {}", destination.display()))?;
    let mut hasher = expected_hash.map(|(algorithm, _)| FileHasher::new(algorithm));
    let mut buffer = [0_u8; 64 * 1024];
    let mut written = 0_u64;

    loop {
        let read = response.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        written = written
            .checked_add(read as u64)
            .context("downloaded size overflow")?;
        if expected_size.is_some_and(|expected| written > expected) {
            bail!("response exceeds expected size for {url}");
        }
        if let Some(hasher) = &mut hasher {
            hasher.update(&buffer[..read]);
        }
        file.write_all(&buffer[..read])?;
    }
    file.flush()?;

    if let (Some(hasher), Some((algorithm, expected))) = (hasher, expected_hash) {
        let actual = hasher.finish();
        if !actual.eq_ignore_ascii_case(expected) {
            bail!(
                "{} mismatch for {url}: expected {}, got {}",
                algorithm.label(),
                expected,
                actual
            );
        }
    }

    if let Some(expected) = expected_size {
        let actual = fs::metadata(destination)?.len();
        if actual != expected {
            bail!(
                "size mismatch for {url}: expected {}, got {}",
                expected,
                actual
            );
        }
    }

    Ok(())
}

#[derive(Clone, Copy)]
enum HashAlgorithm {
    Sha1,
    Sha256,
    Sha512,
}

impl HashAlgorithm {
    fn label(self) -> &'static str {
        match self {
            Self::Sha1 => "SHA-1",
            Self::Sha256 => "SHA-256",
            Self::Sha512 => "SHA-512",
        }
    }
}

enum FileHasher {
    Sha1(Sha1),
    Sha256(Sha256),
    Sha512(Sha512),
}

impl FileHasher {
    fn new(algorithm: HashAlgorithm) -> Self {
        match algorithm {
            HashAlgorithm::Sha1 => Self::Sha1(Sha1::new()),
            HashAlgorithm::Sha256 => Self::Sha256(Sha256::new()),
            HashAlgorithm::Sha512 => Self::Sha512(Sha512::new()),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        match self {
            Self::Sha1(hasher) => hasher.update(bytes),
            Self::Sha256(hasher) => hasher.update(bytes),
            Self::Sha512(hasher) => hasher.update(bytes),
        }
    }

    fn finish(self) -> String {
        match self {
            Self::Sha1(hasher) => hex::encode(hasher.finalize()),
            Self::Sha256(hasher) => hex::encode(hasher.finalize()),
            Self::Sha512(hasher) => hex::encode(hasher.finalize()),
        }
    }
}

fn temporary_path(destination: &Path) -> PathBuf {
    let extension = destination
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("tmp");
    destination.with_extension(format!("part-{}-{}", std::process::id(), extension))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{CancelToken, is_cancelled_error};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn workshop_trust_is_origin_scoped() {
        for (url, expected) in [
            ("https://mc3.rhymc.com:35386/v1/packs", true),
            ("https://mc3.rhymc.com:35385", false),
            ("http://mc3.rhymc.com:35386", false),
            ("https://mc3.rhymc.com.example.org:35386", false),
        ] {
            assert_eq!(
                super::workshop_origin(&reqwest::Url::parse(url).unwrap()),
                expected
            );
        }
    }

    #[test]
    fn proxy_display_omits_userinfo() {
        assert_eq!(
            proxy_display("http://launcher@127.0.0.1:7890").as_deref(),
            Some("http://127.0.0.1:7890")
        );
    }

    #[test]
    fn recognizes_registry_dword_proxy_flag() {
        assert!(proxy_enabled("0x1"));
        assert!(!proxy_enabled("0x0"));
    }

    #[test]
    fn redirect_validation_rejects_downgrade_credentials_and_bad_schemes() {
        let https = reqwest::Url::parse("https://downloads.example.com/file").unwrap();
        let http = reqwest::Url::parse("http://downloads.example.com/file").unwrap();
        let https_mirror = reqwest::Url::parse("https://mirror.example.com/file").unwrap();
        let credentials =
            reqwest::Url::parse("https://user:secret@downloads.example.com/file").unwrap();
        let file = reqwest::Url::parse("file:///tmp/file").unwrap();

        assert!(validate_redirect_chain(std::slice::from_ref(&https), &https_mirror, 10).is_ok());
        assert!(validate_redirect_chain(std::slice::from_ref(&http), &http, 10).is_ok());
        assert!(validate_redirect_chain(std::slice::from_ref(&https), &http, 10).is_err());
        assert!(validate_redirect_chain(std::slice::from_ref(&https), &credentials, 10).is_err());
        assert!(validate_redirect_chain(std::slice::from_ref(&https), &file, 10).is_err());

        let previous = vec![https; 3];
        assert!(validate_redirect_chain(&previous, &https_mirror, 3).is_err());
    }

    #[test]
    fn cancellable_sha1_preserves_hash_and_reports_cancellation() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-http-sha1-cancel-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&root).expect("create test directory");
        let path = root.join("mod.jar");
        fs::write(&path, b"test mod payload").expect("write test file");

        let expected = sha1_file(&path).expect("hash file");
        assert_eq!(
            sha1_file_with_cancel(&path, &CancelToken::new()).expect("hash uncancelled file"),
            expected
        );

        let cancel = CancelToken::new();
        cancel.cancel();
        let error = sha1_file_with_cancel(&path, &cancel).expect_err("cancelled hash must fail");
        assert!(is_cancelled_error(&error));

        fs::remove_dir_all(root).expect("remove test directory");
    }
}
