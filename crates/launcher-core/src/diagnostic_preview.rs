//! Local-only diagnostic preview and one-time approval.
//!
//! This module never reads files, environment variables, credentials or the
//! network. Callers provide already-selected in-memory bytes and a confirmed
//! local context. All retained text is rebuilt from a deliberately narrow
//! allowlist; unrecognised lines are discarded.

use anyhow::{Result, ensure};
use mossbridge_protocol::v2::validate_server_id;
use sha2::{Digest, Sha256};
use std::fmt;
use url::{Host, Url};

pub const MAX_DIAGNOSTIC_INPUT_BYTES: usize = 1024 * 1024;
pub const MAX_DIAGNOSTIC_OUTPUT_BYTES: usize = 256 * 1024;
pub const MAX_DIAGNOSTIC_LIFETIME_SECONDS: u64 = 24 * 60 * 60;
pub const MIN_RETENTION_DAYS: u32 = 1;
pub const MAX_RETENTION_DAYS: u32 = 7;

const MAX_METADATA_ID_BYTES: usize = 200;
const MAX_REASON_BYTES: usize = 4096;
const MAX_SOURCE_LINE_BYTES: usize = 8192;
const MAX_SAFE_TOKEN_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DiagnosticKind {
    CrashReport,
    LauncherLogExcerpt,
}

impl DiagnosticKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CrashReport => "crash_report",
            Self::LauncherLogExcerpt => "launcher_log_excerpt",
        }
    }
}

/// The server-provided request metadata. Source bytes are supplied separately
/// and are never accepted through a network deserializer in this module.
pub struct Request {
    request_id: String,
    kind: DiagnosticKind,
    reason: String,
    expires_at: u64,
    max_bytes: u64,
    retention_days: u32,
}

impl Request {
    pub fn new(
        request_id: impl Into<String>,
        kind: DiagnosticKind,
        reason: impl Into<String>,
        expires_at: u64,
        max_bytes: u64,
        retention_days: u32,
    ) -> Result<Self> {
        let request_id = request_id.into();
        let reason = reason.into();
        validate_metadata_id(&request_id, "request ID")?;
        ensure!(
            (1..=MAX_REASON_BYTES).contains(&reason.len())
                && reason.trim() == reason
                && !reason.chars().any(char::is_control),
            "invalid diagnostic reason"
        );
        ensure!(expires_at > 0, "diagnostic request has no expiry");
        ensure!(max_bytes > 0, "diagnostic request has no size limit");
        ensure!(
            (MIN_RETENTION_DAYS..=MAX_RETENTION_DAYS).contains(&retention_days),
            "diagnostic retention must be 1-7 days"
        );
        Ok(Self {
            request_id,
            kind,
            reason,
            expires_at,
            max_bytes,
            retention_days,
        })
    }

    pub fn request_id(&self) -> &str {
        &self.request_id
    }

    pub fn kind(&self) -> DiagnosticKind {
        self.kind
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }

    pub fn expires_at(&self) -> u64 {
        self.expires_at
    }

    pub fn max_bytes(&self) -> u64 {
        self.max_bytes
    }

    pub fn retention_days(&self) -> u32 {
        self.retention_days
    }

    fn validate_at(&self, now: u64) -> Result<()> {
        ensure!(
            now < self.expires_at,
            "diagnostic request has expired or is not active"
        );
        ensure!(
            self.expires_at - now <= MAX_DIAGNOSTIC_LIFETIME_SECONDS,
            "diagnostic request lifetime exceeds 24 hours"
        );
        Ok(())
    }
}

impl fmt::Debug for Request {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Request")
            .field("request_id", &self.request_id)
            .field("kind", &self.kind)
            .field("expires_at", &self.expires_at)
            .field("max_bytes", &self.max_bytes)
            .field("retention_days", &self.retention_days)
            .finish_non_exhaustive()
    }
}

/// Locally confirmed identity and destination for one preview.
pub struct Context {
    origin: String,
    server_id: String,
    subject_id: String,
    instance_id: String,
}

impl Context {
    pub fn new(
        origin: impl Into<String>,
        server_id: impl Into<String>,
        subject_id: impl Into<String>,
        instance_id: impl Into<String>,
    ) -> Result<Self> {
        let origin = normalize_origin(&origin.into())?;
        let server_id = server_id.into();
        validate_server_id(&server_id)?;
        let subject_id = subject_id.into();
        let instance_id = instance_id.into();
        validate_metadata_id(&subject_id, "subject ID")?;
        validate_metadata_id(&instance_id, "instance ID")?;
        Ok(Self {
            origin,
            server_id,
            subject_id,
            instance_id,
        })
    }

    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub fn server_id(&self) -> &str {
        &self.server_id
    }

    pub fn subject_id(&self) -> &str {
        &self.subject_id
    }

    pub fn instance_id(&self) -> &str {
        &self.instance_id
    }

    fn matches(&self, other: &Self) -> bool {
        self.origin == other.origin
            && self.server_id == other.server_id
            && self.subject_id == other.subject_id
            && self.instance_id == other.instance_id
    }
}

impl fmt::Debug for Context {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Context")
            .field("origin", &self.origin)
            .field("server_id", &self.server_id)
            .field("subject_id", &"<redacted>")
            .field("instance_id", &"<redacted>")
            .finish()
    }
}

/// An immutable sanitized snapshot shown to the user. The exact bytes in this
/// snapshot are the only bytes an approved report can return.
pub struct Preview {
    context: Context,
    request: Request,
    text: String,
    sha256: String,
}

impl Preview {
    pub fn request(&self) -> &Request {
        &self.request
    }

    pub fn context(&self) -> &Context {
        &self.context
    }

    pub fn destination(&self) -> &str {
        self.context.origin()
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn byte_len(&self) -> usize {
        self.text.len()
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn approve(
        self,
        expected_context: &Context,
        request_id: &str,
        expected_sha256: &str,
        now: u64,
    ) -> Result<ApprovedReport> {
        self.verify_binding(expected_context, request_id, expected_sha256, now)?;
        Ok(ApprovedReport {
            context: self.context,
            request: self.request,
            text: self.text,
            sha256: self.sha256,
            consumed: false,
            invalidated: false,
        })
    }

    pub fn reject(self) {}

    fn verify_binding(
        &self,
        expected_context: &Context,
        request_id: &str,
        expected_sha256: &str,
        now: u64,
    ) -> Result<()> {
        ensure!(
            self.context.matches(expected_context),
            "diagnostic context changed"
        );
        ensure!(
            self.request.request_id == request_id,
            "diagnostic request ID changed"
        );
        ensure!(
            self.sha256 == expected_sha256,
            "diagnostic preview digest changed"
        );
        self.request.validate_at(now)
    }
}

impl fmt::Debug for Preview {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Preview")
            .field("request_id", &self.request.request_id)
            .field("kind", &self.request.kind)
            .field("destination", &self.context.origin)
            .field("bytes", &self.text.len())
            .field("sha256", &self.sha256)
            .field("expires_at", &self.request.expires_at)
            .finish_non_exhaustive()
    }
}

/// A binding-specific approval that can deliver its immutable text once.
pub struct ApprovedReport {
    context: Context,
    request: Request,
    text: String,
    sha256: String,
    consumed: bool,
    invalidated: bool,
}

impl ApprovedReport {
    pub fn origin(&self) -> &str {
        self.context.origin()
    }

    pub fn server_id(&self) -> &str {
        self.context.server_id()
    }

    pub fn subject_id(&self) -> &str {
        self.context.subject_id()
    }

    pub fn instance_id(&self) -> &str {
        self.context.instance_id()
    }

    pub fn request_id(&self) -> &str {
        self.request.request_id()
    }

    pub fn kind(&self) -> DiagnosticKind {
        self.request.kind()
    }

    pub fn sha256(&self) -> &str {
        &self.sha256
    }

    pub fn expires_at(&self) -> u64 {
        self.request.expires_at()
    }

    pub fn retention_days(&self) -> u32 {
        self.request.retention_days()
    }

    pub fn byte_len(&self) -> usize {
        self.text.len()
    }

    pub fn consumed(&self) -> bool {
        self.consumed
    }

    pub fn invalidated(&self) -> bool {
        self.invalidated
    }

    pub fn consume(
        &mut self,
        expected_context: &Context,
        request_id: &str,
        expected_sha256: &str,
        now: u64,
    ) -> Result<String> {
        if self.consumed {
            return Err(anyhow::anyhow!("diagnostic approval was already consumed"));
        }
        if self.invalidated {
            return Err(anyhow::anyhow!("diagnostic approval was invalidated"));
        }
        let validation = (|| -> Result<()> {
            ensure!(
                self.context.matches(expected_context),
                "diagnostic context changed"
            );
            ensure!(
                self.request.request_id == request_id,
                "diagnostic request ID changed"
            );
            ensure!(
                self.sha256 == expected_sha256,
                "diagnostic preview digest changed"
            );
            self.request.validate_at(now)
        })();
        if let Err(error) = validation {
            self.invalidate();
            return Err(error);
        }
        let text = self.text.clone();
        self.consumed = true;
        self.text.clear();
        Ok(text)
    }

    /// Invalidate on account/server/instance switching or explicit user cancel.
    /// Callers must invoke this before replacing the active diagnostic context.
    pub fn revoke(&mut self) {
        self.invalidate();
    }

    fn invalidate(&mut self) {
        self.invalidated = true;
        self.text.clear();
    }
}

impl fmt::Debug for ApprovedReport {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ApprovedReport")
            .field("request_id", &self.request.request_id)
            .field("kind", &self.request.kind)
            .field("origin", &self.context.origin)
            .field("bytes", &self.text.len())
            .field("sha256", &self.sha256)
            .field("expires_at", &self.request.expires_at)
            .field("consumed", &self.consumed)
            .field("invalidated", &self.invalidated)
            .finish_non_exhaustive()
    }
}

/// Sanitize caller-provided bytes into an immutable local preview.
pub fn prepare_preview(
    context: Context,
    request: Request,
    input: &[u8],
    now: u64,
) -> Result<Preview> {
    request.validate_at(now)?;
    ensure!(
        input.len() <= MAX_DIAGNOSTIC_INPUT_BYTES,
        "diagnostic input exceeds 1 MiB"
    );
    let text = sanitize(input, request.kind, request.max_bytes)?;
    let sha256 = hex::encode(Sha256::digest(text.as_bytes()));
    Ok(Preview {
        context,
        request,
        text,
        sha256,
    })
}

fn normalize_origin(origin: &str) -> Result<String> {
    ensure!(
        !origin.is_empty()
            && origin.len() <= 512
            && !origin.contains('@')
            && !origin
                .chars()
                .any(|character| character.is_whitespace() || character.is_control()),
        "invalid diagnostic destination"
    );
    let url = Url::parse(origin).map_err(|_| anyhow::anyhow!("invalid diagnostic destination"))?;
    ensure!(
        url.username().is_empty()
            && url.query().is_none()
            && url.fragment().is_none()
            && url.path() == "/",
        "diagnostic destination must be a normalized origin"
    );
    let loopback = match url.host() {
        Some(Host::Domain(host)) => host.eq_ignore_ascii_case("localhost"),
        Some(Host::Ipv4(address)) => address.is_loopback(),
        Some(Host::Ipv6(address)) => address.is_loopback(),
        None => false,
    };
    ensure!(
        url.scheme() == "https" || (url.scheme() == "http" && loopback),
        "diagnostic destination requires HTTPS except for loopback HTTP"
    );
    let normalized = url.origin().ascii_serialization();
    ensure!(
        normalized != "null",
        "invalid diagnostic destination origin"
    );
    Ok(normalized)
}

fn validate_metadata_id(value: &str, label: &str) -> Result<()> {
    ensure!(
        (1..=MAX_METADATA_ID_BYTES).contains(&value.len())
            && value.trim() == value
            && value.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')
            }),
        "invalid {label}"
    );
    Ok(())
}

fn sanitize(input: &[u8], kind: DiagnosticKind, max_bytes: u64) -> Result<String> {
    ensure!(!input.is_empty(), "diagnostic input is empty");
    ensure!(
        !input.contains(&0),
        "diagnostic input contains a forbidden control byte"
    );
    let input = std::str::from_utf8(input).map_err(|_| {
        anyhow::anyhow!("diagnostic input must be valid UTF-8 text, not binary data")
    })?;
    ensure!(
        !input.chars().any(forbidden_character),
        "diagnostic input contains forbidden control characters"
    );

    let mut retained = Vec::new();
    for raw_line in input.split('\n') {
        let raw_line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if raw_line.len() > MAX_SOURCE_LINE_BYTES || raw_line.trim().is_empty() {
            continue;
        }
        let line = strip_log_prefix(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if looks_like_chat_line(raw_line) {
            continue;
        }
        let exception = sanitize_exception(line);
        if exception.is_none() && contains_sensitive_marker(raw_line) {
            continue;
        }
        let safe = match kind {
            DiagnosticKind::CrashReport | DiagnosticKind::LauncherLogExcerpt => {
                exception.or_else(|| sanitize_line(line))
            }
        };
        if let Some(safe) = safe.filter(|line| !contains_sensitive_marker(line)) {
            retained.push(safe);
        }
    }

    ensure!(
        !retained.is_empty(),
        "no safe diagnostic content remains after filtering"
    );
    let mut text = retained.join("\n");
    text.push('\n');
    let limit = max_bytes.min(MAX_DIAGNOSTIC_OUTPUT_BYTES as u64) as usize;
    ensure!(
        text.len() <= limit,
        "sanitized diagnostic exceeds the approved size limit"
    );
    Ok(text)
}

fn forbidden_character(character: char) -> bool {
    if matches!(character, '\n' | '\r' | '\t') {
        return false;
    }
    character.is_control()
        || matches!(
            character,
            '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        )
}

fn strip_log_prefix(mut line: &str) -> &str {
    loop {
        let trimmed = line.trim_start();
        let Some(rest) = trimmed.strip_prefix('[') else {
            return trimmed;
        };
        let Some(end) = rest.find(']') else {
            return trimmed;
        };
        let prefix = &rest[..end];
        if prefix.is_empty()
            || prefix.len() > 80
            || !prefix.bytes().all(|byte| {
                byte.is_ascii_alphanumeric()
                    || matches!(byte, b' ' | b':' | b'.' | b'/' | b'_' | b'-' | b'+')
            })
        {
            return trimmed;
        }
        line = &rest[end + 1..];
    }
}

fn contains_sensitive_marker(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    const MARKERS: &[&str] = &[
        "bearer ",
        "authorization",
        "access token",
        "refresh token",
        "access_token",
        "refresh_token",
        "client secret",
        concat!("pass", "word"),
        "passwd",
        "api key",
        "apikey",
        "cookie",
        "session token",
        "email",
        "username",
        "user name",
        "http://",
        "https://",
        "www.",
        "\\\\",
        "c:\\",
        "/home/",
        "/users/",
        "/user/",
        "[chat]",
        "<player>",
        " said:",
        "jvm args",
        "jvm arguments",
        "-dhttp",
        "-dhttps",
    ];
    if MARKERS.iter().any(|marker| lower.contains(marker)) || line.contains('@') {
        return true;
    }
    contains_ipv4(line) || contains_ipv6(line)
}

fn looks_like_chat_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("[chat]") || (trimmed.starts_with('<') && trimmed.contains('>')) {
        return true;
    }
    let Some(colon) = trimmed.find(':') else {
        return false;
    };
    let speaker = &trimmed[..colon];
    !speaker.is_empty()
        && !speaker.chars().any(char::is_whitespace)
        && speaker
            .chars()
            .any(|character| character.is_ascii_alphabetic())
        && !trimmed[colon + 1..].trim().is_empty()
}

fn contains_ipv6(line: &str) -> bool {
    line.split(|character: char| {
        character.is_whitespace()
            || matches!(
                character,
                ',' | ';' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}'
            )
    })
    .map(|token| token.trim_matches(|character: char| matches!(character, '[' | ']')))
    .any(|token| {
        let address = token
            .split_once('%')
            .map_or(token, |(address, _zone)| address);
        let colons = address.bytes().filter(|byte| *byte == b':').count();
        colons >= 2
            && (colons >= 3
                || address.contains("::")
                || address.bytes().any(|byte| byte.is_ascii_alphabetic()))
            && address.bytes().any(|byte| byte.is_ascii_digit())
            && address
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() || matches!(byte, b':' | b'.'))
    })
}

fn contains_ipv4(line: &str) -> bool {
    let bytes = line.as_bytes();
    for start in 0..bytes.len() {
        if !bytes[start].is_ascii_digit() {
            continue;
        }
        if start > 0 && (bytes[start - 1].is_ascii_digit() || bytes[start - 1] == b'.') {
            continue;
        }
        let mut cursor = start;
        let mut complete = true;
        for part in 0..4 {
            let part_start = cursor;
            while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
                cursor += 1;
            }
            if part_start == cursor || cursor - part_start > 3 {
                complete = false;
                break;
            }
            if part < 3 {
                if cursor >= bytes.len() || bytes[cursor] != b'.' {
                    complete = false;
                    break;
                }
                cursor += 1;
            }
        }
        if complete
            && (cursor == bytes.len() || (!bytes[cursor].is_ascii_digit() && bytes[cursor] != b'.'))
        {
            return true;
        }
    }
    false
}

fn sanitize_line(line: &str) -> Option<String> {
    sanitize_stack_frame(line)
        .or_else(|| sanitize_exception(line))
        .or_else(|| sanitize_version(line))
        .or_else(|| sanitize_fixed_message(line))
}

fn sanitize_stack_frame(line: &str) -> Option<String> {
    let body = line.strip_prefix("at ")?.trim();
    let open = body.find('(')?;
    let owner = body[..open].trim();
    let suffix = body[open..].trim();
    if !safe_java_symbol(owner, true) || owner.len() > MAX_SAFE_TOKEN_BYTES {
        return None;
    }
    let safe_suffix = suffix == "(Native Method)" || suffix == "(Unknown Source)" || {
        let inner = suffix.strip_prefix('(')?.strip_suffix(')')?;
        let (file, line_number) = inner.rsplit_once(':')?;
        safe_source_file(file)
            && !line_number.is_empty()
            && line_number.bytes().all(|byte| byte.is_ascii_digit())
    };
    safe_suffix.then(|| format!("at {owner}{suffix}"))
}

fn safe_java_symbol(value: &str, allow_method_brackets: bool) -> bool {
    !value.is_empty()
        && value.bytes().all(|byte| {
            byte.is_ascii_alphanumeric()
                || matches!(byte, b'.' | b'$' | b'_')
                || (allow_method_brackets && matches!(byte, b'<' | b'>'))
        })
        && value.bytes().any(|byte| byte == b'.')
        && !value.starts_with('.')
        && !value.ends_with('.')
}

fn safe_source_file(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
}

fn sanitize_exception(line: &str) -> Option<String> {
    let (prefix, body, contextual) = if let Some(body) = line.strip_prefix("Caused by: ") {
        ("Caused by: ", body, true)
    } else if let Some(body) = line.strip_prefix("Suppressed: ") {
        ("Suppressed: ", body, true)
    } else if let Some(body) = line.strip_prefix("Exception in thread ") {
        let body = body.strip_prefix('"')?;
        let end = body.find('"')?;
        let rest = body[end + 1..].trim_start();
        ("", rest, true)
    } else {
        ("", line, false)
    };
    let class = body.split(':').next()?.trim();
    if !safe_java_symbol(class, false) {
        return None;
    }
    if !(contextual
        || class.ends_with("Exception")
        || class.ends_with("Error")
        || class.ends_with("Throwable"))
    {
        return None;
    }
    Some(format!("{prefix}{class}"))
}

fn sanitize_version(line: &str) -> Option<String> {
    const LABELS: &[&str] = &[
        "Java version",
        "Minecraft version",
        "NeoForge version",
        "Forge version",
        "Fabric Loader",
        "Quilt Loader",
        "Moss version",
        "Mossbridge version",
    ];
    for label in LABELS {
        let Some(index) = find_ascii_case_insensitive(line, label) else {
            continue;
        };
        let rest = &line[index + label.len()..];
        let rest = rest.trim_start();
        let rest = rest
            .strip_prefix(':')
            .or_else(|| rest.strip_prefix('='))
            .map(str::trim_start)?;
        let token = rest
            .split_ascii_whitespace()
            .next()?
            .trim_end_matches([',', ';']);
        if safe_version_for_label(label, token) {
            return Some(format!("{label}: {token}"));
        }
    }
    None
}

fn find_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    let haystack = haystack.as_bytes();
    let needle = needle.as_bytes();
    haystack
        .windows(needle.len())
        .position(|window| window.eq_ignore_ascii_case(needle))
}

fn safe_version_for_label(label: &str, value: &str) -> bool {
    if contains_ipv4(value) || contains_ipv6(value) {
        return false;
    }
    match label {
        "Java version" => safe_java_version(value),
        "Minecraft version" => safe_minecraft_version(value),
        "NeoForge version" | "Forge version" => safe_loader_version(value),
        "Fabric Loader" | "Quilt Loader" => safe_loader_version(value),
        "Moss version" | "Mossbridge version" => safe_dotted_version(value),
        _ => false,
    }
}

fn safe_java_version(value: &str) -> bool {
    let Some((core, suffix)) = numeric_prefix(value) else {
        return false;
    };
    let segments = core.split('.').count();
    (1..=4).contains(&segments)
        && valid_version_suffix(suffix, &["ea", "beta", "alpha", "rc", "b", "build", "lts"])
}

fn safe_minecraft_version(value: &str) -> bool {
    let bytes = value.as_bytes();
    if safe_snapshot_version(value) {
        return true;
    }
    if matches!(bytes.first(), Some(b'a' | b'b')) {
        let rest = &value[1..];
        return numeric_prefix(rest)
            .is_some_and(|(core, suffix)| suffix.is_empty() && core.split('.').count() >= 2);
    }
    let Some((core, suffix)) = numeric_prefix(value) else {
        return false;
    };
    if !(2..=3).contains(&core.split('.').count()) {
        return false;
    }
    if core.starts_with("1.") {
        return suffix.is_empty()
            || ["-pre", "-rc"].iter().any(|prefix| {
                suffix.strip_prefix(prefix).is_some_and(|number| {
                    !number.is_empty() && number.bytes().all(|byte| byte.is_ascii_digit())
                })
            });
    }
    let short_number = |part: &str| {
        (1..=2).contains(&part.len())
            && !part.starts_with('0')
            && part.bytes().all(|b| b.is_ascii_digit())
    };
    let mut parts = core.split('.');
    let year = parts.next().unwrap_or_default();
    year.len() == 2
        && year >= "26"
        && parts.all(short_number)
        && (suffix.is_empty()
            || ["-snapshot-", "-pre-", "-rc-"]
                .iter()
                .any(|prefix| suffix.strip_prefix(prefix).is_some_and(short_number)))
}

fn safe_snapshot_version(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 6
        && bytes[0].is_ascii_digit()
        && bytes[1].is_ascii_digit()
        && bytes[2] == b'w'
        && bytes[3].is_ascii_digit()
        && bytes[4].is_ascii_digit()
        && bytes[5].is_ascii_lowercase()
}

fn safe_loader_version(value: &str) -> bool {
    let Some((core, suffix)) = numeric_prefix(value) else {
        return false;
    };
    let segments = core.split('.').count();
    (2..=4).contains(&segments)
        && valid_version_suffix(suffix, &["beta", "alpha", "rc", "pre", "build"])
}

fn safe_dotted_version(value: &str) -> bool {
    let Some((core, suffix)) = numeric_prefix(value) else {
        return false;
    };
    (1..=4).contains(&core.split('.').count())
        && valid_version_suffix(suffix, &["beta", "alpha", "rc", "pre", "build"])
}

fn numeric_prefix(value: &str) -> Option<(&str, &str)> {
    if value.is_empty() || value.len() > 64 {
        return None;
    }
    let split = value
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(value.len());
    let core = &value[..split];
    if core.is_empty()
        || core.starts_with('.')
        || core.ends_with('.')
        || core
            .split('.')
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
    {
        return None;
    }
    Some((core, &value[split..]))
}

fn valid_version_suffix(suffix: &str, allowed_tags: &[&str]) -> bool {
    let stripped = suffix
        .strip_prefix('_')
        .or_else(|| suffix.strip_prefix('-'))
        .or_else(|| suffix.strip_prefix('+'));
    let Some(body) = stripped else {
        return suffix.is_empty();
    };
    !body.is_empty()
        && body.split(['.', '-', '_', '+']).all(|part| {
            !part.is_empty()
                && (part.bytes().all(|byte| byte.is_ascii_digit())
                    || allowed_tags.iter().any(|tag| {
                        part.to_ascii_lowercase()
                            .strip_prefix(tag)
                            .is_some_and(|number| number.bytes().all(|byte| byte.is_ascii_digit()))
                    }))
        })
}

fn sanitize_fixed_message(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    const FIXED: &[(&str, &str)] = &[
        ("starting minecraft", "Starting Minecraft"),
        ("stopping minecraft", "Stopping Minecraft"),
        ("minecraft has crashed", "Minecraft has crashed"),
        ("crash report saved", "Crash report saved"),
        ("failed to start minecraft", "Failed to start Minecraft"),
        ("mod loading completed", "Mod loading completed"),
        ("loading minecraft", "Loading Minecraft"),
    ];
    for &(needle, output) in FIXED {
        if lower.trim() == needle {
            return Some(output.to_owned());
        }
    }
    if let Some(code) = lower
        .strip_prefix("minecraft exited with code ")
        .or_else(|| lower.strip_prefix("minecraft exited with status "))
        && !code.is_empty()
        && code.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Some(format!("Minecraft exited with code {code}"));
    }
    if let Some(count) = lower.strip_prefix("loaded ")
        && let Some(count) = count.strip_suffix(" mods")
        && !count.is_empty()
        && count.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Some(format!("Loaded {count} mods"));
    }
    None
}
