mod resume;
use crate::task::{CancelToken, TaskErrorCode, is_cancelled_error};
use crate::{http, paths};
use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256, Sha512};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

const COPY_BUFFER_BYTES: usize = 64 * 1024;
const MAX_UNIFIED_DOWNLOAD_BYTES: u64 = 8 * 1024 * 1024 * 1024;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DownloadResourceKind {
    JavaRuntime,
    LoaderInstaller,
    PackFile,
    ServerFile,
    PackArchive,
    MinecraftMetadata,
    Other,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DownloadSourceKind {
    Official,
    Server,
    Mirror,
    Direct,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DownloadFailureKind {
    Cancelled,
    Timeout,
    Network,
    HttpStatus,
    InvalidSource,
    HashMismatch,
    SizeMismatch,
    Io,
    Security,
    Other,
}

impl DownloadFailureKind {
    pub fn task_error_code(self) -> TaskErrorCode {
        match self {
            Self::Cancelled => TaskErrorCode::Cancelled,
            Self::Timeout => TaskErrorCode::Timeout,
            Self::Network => TaskErrorCode::Network,
            Self::HttpStatus => TaskErrorCode::Network,
            Self::InvalidSource => TaskErrorCode::Security,
            Self::HashMismatch => TaskErrorCode::HashMismatch,
            Self::SizeMismatch => TaskErrorCode::SizeMismatch,
            Self::Io => TaskErrorCode::Io,
            Self::Security => TaskErrorCode::Security,
            Self::Other => TaskErrorCode::Other,
        }
    }
}

#[derive(Clone)]
pub struct DownloadSource {
    url: String,
    kind: DownloadSourceKind,
    headers: Vec<(String, String)>,
    expected_origin: Option<String>,
}

impl DownloadSource {
    pub fn new(url: impl Into<String>, kind: DownloadSourceKind) -> Self {
        Self {
            url: url.into(),
            kind,
            headers: Vec::new(),
            expected_origin: None,
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn with_origin(mut self, origin: impl Into<String>) -> Self {
        self.expected_origin = Some(origin.into());
        self
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn kind(&self) -> DownloadSourceKind {
        self.kind
    }
}

impl fmt::Debug for DownloadSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DownloadSource")
            .field("url", &self.url)
            .field("kind", &self.kind)
            .field("header_count", &self.headers.len())
            .field("expected_origin", &self.expected_origin)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct DownloadItem {
    resumable: bool,
    root: PathBuf,
    relative_path: String,
    resource: DownloadResourceKind,
    sources: Vec<DownloadSource>,
    size: Option<u64>,
    sha256: Option<String>,
    sha512: Option<String>,
    sha1: Option<String>,
    overwrite: bool,
    executable: bool,
    retries: u32,
    timeout: Option<Duration>,
    max_bytes: Option<u64>,
}

impl DownloadItem {
    pub fn new(
        root: impl Into<PathBuf>,
        relative_path: impl Into<String>,
        resource: DownloadResourceKind,
    ) -> Self {
        Self {
            resumable: false,
            root: root.into(),
            relative_path: relative_path.into(),
            resource,
            sources: Vec::new(),
            size: None,
            sha256: None,
            sha512: None,
            sha1: None,
            overwrite: true,
            executable: false,
            retries: 3,
            timeout: None,
            max_bytes: None,
        }
    }

    pub(crate) fn resumable(mut self) -> Self {
        self.resumable = true;
        self
    }

    pub fn with_source(mut self, source: DownloadSource) -> Self {
        self.sources.push(source);
        self
    }

    pub fn with_size(mut self, size: u64) -> Self {
        self.size = Some(size);
        self
    }

    pub fn with_sha256(mut self, digest: impl Into<String>) -> Self {
        self.sha256 = Some(digest.into());
        self
    }

    pub fn with_sha512(mut self, digest: impl Into<String>) -> Self {
        self.sha512 = Some(digest.into());
        self
    }

    pub fn with_sha1(mut self, digest: impl Into<String>) -> Self {
        self.sha1 = Some(digest.into());
        self
    }

    pub fn with_overwrite(mut self, overwrite: bool) -> Self {
        self.overwrite = overwrite;
        self
    }

    pub fn with_executable(mut self, executable: bool) -> Self {
        self.executable = executable;
        self
    }

    pub fn with_retries(mut self, retries: u32) -> Self {
        self.retries = retries;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = Some(timeout);
        self
    }

    pub fn with_max_bytes(mut self, max_bytes: u64) -> Self {
        self.max_bytes = Some(max_bytes);
        self
    }

    pub fn relative_path(&self) -> &str {
        &self.relative_path
    }

    pub fn resource(&self) -> DownloadResourceKind {
        self.resource
    }

    pub fn expected_size(&self) -> Option<u64> {
        self.size
    }

    pub fn expected_sha256(&self) -> Option<&str> {
        self.sha256.as_deref()
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DownloadStatus {
    Downloaded,
    AlreadyValid,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadAttemptReport {
    pub source: DownloadSourceKind,
    pub url: String,
    pub attempt: u32,
    pub elapsed_ms: u64,
    pub bytes: u64,
    pub failure_kind: Option<DownloadFailureKind>,
    pub error: Option<String>,
    pub insecure_transport: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadReport {
    pub path: String,
    pub relative_path: String,
    pub resource: DownloadResourceKind,
    pub status: DownloadStatus,
    pub bytes: u64,
    pub sha256: String,
    pub elapsed_ms: u64,
    pub attempts: Vec<DownloadAttemptReport>,
    pub insecure_transport: bool,
    pub executable: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadFailureReport {
    pub path: String,
    pub relative_path: String,
    pub resource: DownloadResourceKind,
    pub attempts: Vec<DownloadAttemptReport>,
    pub error: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadProgress {
    pub relative_path: String,
    pub resource: DownloadResourceKind,
    pub source: DownloadSourceKind,
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub speed_bps: u64,
    pub message: String,
}

#[derive(Debug)]
pub struct DownloadError {
    report: DownloadFailureReport,
}

impl DownloadError {
    pub fn report(&self) -> &DownloadFailureReport {
        &self.report
    }

    pub fn code(&self) -> TaskErrorCode {
        if self.report.error.starts_with("download was cancelled") {
            return TaskErrorCode::Cancelled;
        }
        self.report
            .attempts
            .iter()
            .rev()
            .find_map(|attempt| attempt.failure_kind)
            .map(DownloadFailureKind::task_error_code)
            .unwrap_or(TaskErrorCode::Other)
    }
}

impl fmt::Display for DownloadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            formatter,
            "download {} failed after {} attempt(s):",
            self.report.relative_path,
            self.report.attempts.len()
        )?;
        for attempt in &self.report.attempts {
            writeln!(
                formatter,
                "  [{}] {} attempt {} in {} ms: {}",
                attempt.source_key(),
                attempt.url,
                attempt.attempt,
                attempt.elapsed_ms,
                attempt.error.as_deref().unwrap_or("unknown error")
            )?;
        }
        write!(formatter, "{}", self.report.error)
    }
}

impl std::error::Error for DownloadError {}

impl DownloadAttemptReport {
    fn source_key(&self) -> &'static str {
        match self.source {
            DownloadSourceKind::Official => "official",
            DownloadSourceKind::Server => "server",
            DownloadSourceKind::Mirror => "mirror",
            DownloadSourceKind::Direct => "direct",
        }
    }
}

struct AttemptFailure {
    kind: DownloadFailureKind,
    message: String,
    retryable: bool,
    restart: bool,
}

impl AttemptFailure {
    fn new(kind: DownloadFailureKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            retryable: true,
            restart: false,
        }
    }

    fn permanent(mut self) -> Self {
        self.retryable = false;
        self
    }
}

pub fn download<F>(
    client: &Client,
    item: &DownloadItem,
    cancel: &CancelToken,
    mut progress: F,
) -> Result<DownloadReport, DownloadError>
where
    F: FnMut(DownloadProgress),
{
    let started = Instant::now();
    let empty_report = |error: String| DownloadFailureReport {
        path: item
            .root
            .join(&item.relative_path)
            .to_string_lossy()
            .into_owned(),
        relative_path: item.relative_path.clone(),
        resource: item.resource,
        attempts: Vec::new(),
        error,
    };

    if let Err(error) = validate_item(item) {
        return Err(DownloadError {
            report: empty_report(format!("{error:#}")),
        });
    }

    let destination = match paths::safe_destination(&item.root, &item.relative_path) {
        Ok(path) => path,
        Err(error) => {
            return Err(DownloadError {
                report: empty_report(format!("{error:#}")),
            });
        }
    };

    if cancel.is_cancelled() {
        return Err(cancelled_error(
            item,
            started,
            Vec::new(),
            "download was cancelled before validating an existing file",
        ));
    }

    if destination.is_file() {
        match verify_existing(&destination, item, cancel) {
            Ok(Some(sha256)) => {
                return Ok(DownloadReport {
                    path: destination.to_string_lossy().into_owned(),
                    relative_path: item.relative_path.clone(),
                    resource: item.resource,
                    status: DownloadStatus::AlreadyValid,
                    bytes: item.size.unwrap_or(0),
                    sha256,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    attempts: Vec::new(),
                    insecure_transport: false,
                    executable: item.executable,
                });
            }
            Ok(None) => {}
            Err(error) => {
                if is_cancelled_error(&error) {
                    return Err(cancelled_error(
                        item,
                        started,
                        Vec::new(),
                        "download was cancelled while validating an existing file",
                    ));
                }
                return Err(DownloadError {
                    report: empty_report(format!("{error:#}")),
                });
            }
        }
        if !item.overwrite {
            return Err(DownloadError {
                report: empty_report(
                    "destination exists but does not match the expected digest, and overwrite is disabled"
                        .to_string(),
                ),
            });
        }
    }

    if cancel.is_cancelled() {
        return Err(cancelled_error(
            item,
            started,
            Vec::new(),
            "download was cancelled before the first attempt",
        ));
    }

    let parent = destination
        .parent()
        .context("download destination has no parent")
        .map_err(|error| DownloadError {
            report: empty_report(format!("{error:#}")),
        })?;
    fs::create_dir_all(parent).map_err(|error| DownloadError {
        report: empty_report(format!(
            "create download directory {}: {error}",
            parent.display()
        )),
    })?;

    let resume_key = resume::key(item);
    let repairing = destination.is_file();
    let mut attempts = Vec::new();

    for source in &item.sources {
        let attempts_per_source = item.retries.saturating_add(1);
        for attempt in 1..=attempts_per_source {
            if cancel.is_cancelled() {
                return Err(cancelled_error(
                    item,
                    started,
                    attempts,
                    "download was cancelled",
                ));
            }

            let attempt_started = Instant::now();
            let mut attempt_bytes = 0_u64;
            let temp = match &resume_key {
                Some(key) => parent.join(format!(
                    "{key}{}",
                    (u128::from(std::process::id()) << 96)
                        | ((std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis()
                            & 0xffffffffffff)
                            << 48)
                        | u128::from(TEMP_COUNTER.fetch_add(1, Ordering::Relaxed))
                )),
                None => temporary_path(&destination),
            };
            let mut result = download_from_source(
                client,
                item,
                source,
                &temp,
                cancel,
                &mut progress,
                &mut attempt_bytes,
            );
            if matches!(&result, Err(f) if f.restart) && !cancel.is_cancelled() {
                let _ = fs::remove_file(&temp);
                attempt_bytes = 0;
                result = download_from_source(
                    client,
                    item,
                    source,
                    &temp,
                    cancel,
                    &mut progress,
                    &mut attempt_bytes,
                );
            }
            match result {
                Ok((mut report, verified_file)) => {
                    let insecure_transport = report.insecure_transport;
                    // Keep the checkpoint locked until its name is no longer
                    // visible to another worker scanning this directory.
                    if let Err(error) = replace_file(&temp, &destination) {
                        drop(verified_file);
                        let _ = fs::remove_file(&temp);
                        let message = format!(
                            "replace {} with the verified download: {error}",
                            destination.display()
                        );
                        attempts.push(DownloadAttemptReport {
                            source: source.kind,
                            url: redact_url(&source.url),
                            attempt,
                            elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                            bytes: attempt_bytes,
                            failure_kind: Some(DownloadFailureKind::Io),
                            error: Some(message.clone()),
                            insecure_transport,
                        });
                        return Err(DownloadError {
                            report: DownloadFailureReport {
                                path: destination.to_string_lossy().into_owned(),
                                relative_path: item.relative_path.clone(),
                                resource: item.resource,
                                attempts,
                                error: message,
                            },
                        });
                    }
                    attempts.push(DownloadAttemptReport {
                        source: source.kind,
                        url: redact_url(&source.url),
                        attempt,
                        elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                        bytes: attempt_bytes,
                        failure_kind: None,
                        error: None,
                        insecure_transport,
                    });
                    cancel.record_download(
                        attempts.iter().any(|a| a.source != source.kind),
                        repairing,
                        report.bytes.saturating_sub(attempt_bytes),
                    );
                    drop(verified_file);
                    report.attempts = attempts;
                    return Ok(report);
                }
                Err(failure) => {
                    let keep = resume_key.is_some()
                        && matches!(
                            failure.kind,
                            DownloadFailureKind::Cancelled
                                | DownloadFailureKind::Network
                                | DownloadFailureKind::Timeout
                        )
                        && fs::metadata(&temp).is_ok_and(|m| m.len() > 0);
                    if !keep {
                        let _ = fs::remove_file(&temp);
                    }
                    let cancelled = failure.kind == DownloadFailureKind::Cancelled;
                    attempts.push(DownloadAttemptReport {
                        source: source.kind,
                        url: redact_url(&source.url),
                        attempt,
                        elapsed_ms: attempt_started.elapsed().as_millis() as u64,
                        bytes: attempt_bytes,
                        failure_kind: Some(failure.kind),
                        error: Some(failure.message),
                        insecure_transport: source.url.starts_with("http://"),
                    });
                    if cancelled {
                        return Err(DownloadError {
                            report: DownloadFailureReport {
                                path: destination.to_string_lossy().into_owned(),
                                relative_path: item.relative_path.clone(),
                                resource: item.resource,
                                attempts,
                                error: "download was cancelled".to_string(),
                            },
                        });
                    }
                    if attempt < attempts_per_source && failure.retryable {
                        if sleep_until_cancelled(
                            Duration::from_millis(200_u64.saturating_mul(attempt as u64)),
                            cancel,
                        )
                        .is_err()
                        {
                            return Err(cancelled_error(
                                item,
                                started,
                                attempts,
                                "download was cancelled while waiting to retry",
                            ));
                        }
                    } else {
                        break;
                    }
                }
            }
        }
    }

    let error = attempts
        .last()
        .and_then(|attempt| attempt.error.clone())
        .unwrap_or_else(|| "no download source was available".to_string());
    Err(DownloadError {
        report: DownloadFailureReport {
            path: destination.to_string_lossy().into_owned(),
            relative_path: item.relative_path.clone(),
            resource: item.resource,
            attempts,
            error,
        },
    })
}

fn validate_item(item: &DownloadItem) -> Result<()> {
    if item.relative_path.trim().is_empty() {
        bail!("download destination is empty");
    }
    if item.sources.is_empty() {
        bail!("download item has no candidate sources");
    }
    if item.sha256.is_none() && item.sha512.is_none() && item.sha1.is_none() {
        bail!("download item must provide a cryptographic digest");
    }
    validate_hash(item.sha256.as_deref(), 64, "SHA-256")?;
    validate_hash(item.sha512.as_deref(), 128, "SHA-512")?;
    validate_hash(item.sha1.as_deref(), 40, "SHA-1")?;

    let max_bytes = item.max_bytes.unwrap_or(MAX_UNIFIED_DOWNLOAD_BYTES);
    if let Some(size) = item.size
        && size > max_bytes
    {
        bail!("declared download size {size} exceeds the limit {max_bytes}");
    }
    Ok(())
}

fn validate_hash(value: Option<&str>, length: usize, label: &str) -> Result<()> {
    let Some(value) = value else {
        return Ok(());
    };
    if value.len() != length || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("{label} digest has an invalid format");
    }
    Ok(())
}

pub(crate) fn verify_existing(
    path: &Path,
    item: &DownloadItem,
    cancel: &CancelToken,
) -> Result<Option<String>> {
    cancel.check()?;
    let metadata = fs::symlink_metadata(path)
        .with_context(|| format!("inspect existing file {}", path.display()))?;
    if !metadata.file_type().is_file() {
        return Ok(None);
    }
    if let Some(expected_size) = item.size
        && metadata.len() != expected_size
    {
        return Ok(None);
    }

    let actual = hash_existing(path, item, cancel)?;
    if matches_hash(item.sha256.as_deref(), &actual.sha256)
        && matches_hash(item.sha512.as_deref(), &actual.sha512)
        && matches_hash(item.sha1.as_deref(), &actual.sha1)
    {
        Ok(Some(actual.sha256))
    } else {
        Ok(None)
    }
}

fn hash_existing(path: &Path, item: &DownloadItem, cancel: &CancelToken) -> Result<ActualHashes> {
    let mut file =
        File::open(path).with_context(|| format!("open existing download {}", path.display()))?;
    let mut hasher = MultiHasher::new(item.sha512.is_some(), item.sha1.is_some());
    let mut buffer = [0_u8; COPY_BUFFER_BYTES];
    loop {
        cancel.check()?;
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("hash existing download {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    cancel.check()?;
    Ok(hasher.finish())
}

fn download_from_source<F>(
    client: &Client,
    item: &DownloadItem,
    source: &DownloadSource,
    temp: &Path,
    cancel: &CancelToken,
    progress: &mut F,
    attempt_bytes: &mut u64,
) -> Result<(DownloadReport, File), AttemptFailure>
where
    F: FnMut(DownloadProgress),
{
    let source_url = validate_source_url(source)?;
    let strict_client = if source.headers.is_empty() {
        None
    } else {
        Some(strict_sensitive_client(item, &source_url)?)
    };
    let effective_client = strict_client.as_ref().unwrap_or(client);
    let mut request = effective_client.get(source_url.clone());
    if let Some(timeout) = item.timeout {
        request = request.timeout(timeout);
    }
    for (name, value) in &source.headers {
        request = request.header(name, value);
    }
    let key = resume::key(item);
    let mut prefix = key.as_ref().and_then(|k| {
        resume::find(
            temp.parent()?,
            k,
            item.size
                .or(item.max_bytes)
                .unwrap_or(MAX_UNIFIED_DOWNLOAD_BYTES),
        )
    });
    if let Some(p) = &prefix {
        request = request
            .header(reqwest::header::RANGE, format!("bytes={}-", p.len))
            .header(reqwest::header::ACCEPT_ENCODING, "identity");
    }
    let mut response = request.send().map_err(map_reqwest_error)?;
    validate_final_url(source_url.as_str(), response.url())?;
    validate_source_origin(source, response.url())?;
    let mut total_range = None;
    if let Some(p) = prefix.take() {
        if response.status() == reqwest::StatusCode::OK {
            p.discard();
        } else if response.status().is_success()
            || response.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE
        {
            total_range = response
                .headers()
                .get(reqwest::header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .and_then(|h| resume::range_total(h, p.len, item.size, response.content_length()));
            if total_range.is_none() || response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
                p.discard();
                let mut failure = AttemptFailure::new(
                    DownloadFailureKind::SizeMismatch,
                    "续传范围无效，改为完整下载",
                );
                failure.restart = true;
                return Err(failure);
            }
            prefix = Some(p);
        }
    } else if response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(AttemptFailure::new(
            DownloadFailureKind::SizeMismatch,
            "未要求分段却收到部分文件",
        )
        .permanent());
    }
    if !response.status().is_success() {
        let status = response.status();
        let failure = AttemptFailure::new(
            DownloadFailureKind::HttpStatus,
            format!("HTTP {status} from {}", response.url()),
        );
        return Err(
            if status == reqwest::StatusCode::REQUEST_TIMEOUT
                || status == reqwest::StatusCode::TOO_MANY_REQUESTS
                || status.is_server_error()
            {
                failure
            } else {
                failure.permanent()
            },
        );
    }

    let content_length = total_range.or_else(|| response.content_length());
    if let (Some(expected), Some(actual)) = (item.size, content_length)
        && expected != actual
    {
        return Err(AttemptFailure::new(
            DownloadFailureKind::SizeMismatch,
            format!("content-length mismatch: expected {expected}, got {actual}"),
        )
        .permanent());
    }
    let total = item.size.or(content_length).unwrap_or(0);
    let max_bytes = item
        .max_bytes
        .unwrap_or(MAX_UNIFIED_DOWNLOAD_BYTES)
        .min(item.size.unwrap_or(u64::MAX));
    if total > max_bytes {
        return Err(AttemptFailure::new(
            DownloadFailureKind::SizeMismatch,
            format!("download size {total} exceeds limit {max_bytes}"),
        )
        .permanent());
    }

    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp)
        .map_err(|error| {
            AttemptFailure::new(
                DownloadFailureKind::Io,
                format!("create temporary download {}: {error}", temp.display()),
            )
        })?;
    if key.is_some() {
        file.try_lock().map_err(|e| {
            AttemptFailure::new(DownloadFailureKind::Io, format!("锁定下载缓存失败：{e}"))
        })?;
    }
    let mut hasher = MultiHasher::new(item.sha512.is_some(), item.sha1.is_some());
    let offset = prefix.as_ref().map_or(0, |p| p.len);
    if let Some(mut p) = prefix {
        p.copy_to(&mut file, &mut hasher, cancel)?;
        p.discard();
    }
    let started = Instant::now();
    let mut last_report = Instant::now() - Duration::from_secs(1);
    let mut buffer = [0_u8; COPY_BUFFER_BYTES];
    let mut written = offset;
    progress(DownloadProgress {
        relative_path: item.relative_path.clone(),
        resource: item.resource,
        source: source.kind,
        completed_bytes: offset,
        total_bytes: total,
        speed_bps: 0,
        message: if offset > 0 {
            format!("从 {offset} 字节继续下载")
        } else {
            "starting download".to_string()
        },
    });

    loop {
        if cancel.is_cancelled() {
            drop(file);
            return Err(AttemptFailure::new(
                DownloadFailureKind::Cancelled,
                "download was cancelled",
            ));
        }
        let read = response.read(&mut buffer).map_err(|error| {
            AttemptFailure::new(
                if is_timeout_io(&error) {
                    DownloadFailureKind::Timeout
                } else {
                    DownloadFailureKind::Network
                },
                format!("read response from {source_url}: {error}"),
            )
        })?;
        if read == 0 {
            break;
        }
        written = written.saturating_add(read as u64);
        if written > max_bytes {
            drop(file);
            let _ = fs::remove_file(temp);
            return Err(AttemptFailure::new(
                DownloadFailureKind::SizeMismatch,
                format!("response exceeds size limit {max_bytes}"),
            )
            .permanent());
        }
        if item.size.is_some_and(|expected| written > expected) {
            drop(file);
            let _ = fs::remove_file(temp);
            return Err(AttemptFailure::new(
                DownloadFailureKind::SizeMismatch,
                "response exceeds the declared size",
            )
            .permanent());
        }
        if let Err(error) = file.write_all(&buffer[..read]) {
            drop(file);
            let _ = fs::remove_file(temp);
            return Err(AttemptFailure::new(
                DownloadFailureKind::Io,
                format!("write temporary download {}: {error}", temp.display()),
            ));
        }
        hasher.update(&buffer[..read]);
        *attempt_bytes = written - offset;
        cancel.transferred(read as u64, written, total);
        if last_report.elapsed() >= Duration::from_millis(100) || written == total {
            last_report = Instant::now();
            let elapsed_ms = started.elapsed().as_millis().max(1) as u64;
            progress(DownloadProgress {
                relative_path: item.relative_path.clone(),
                resource: item.resource,
                source: source.kind,
                completed_bytes: written,
                total_bytes: total.max(written),
                speed_bps: attempt_bytes.saturating_mul(1000) / elapsed_ms,
                message: format!("downloaded {written} bytes"),
            });
        }
    }

    file.flush().map_err(|error| {
        AttemptFailure::new(
            DownloadFailureKind::Io,
            format!("flush temporary download {}: {error}", temp.display()),
        )
    })?;
    file.sync_all().map_err(|error| {
        AttemptFailure::new(
            DownloadFailureKind::Io,
            format!("sync temporary download {}: {error}", temp.display()),
        )
    })?;
    if let Some(expected) = item.size.or(total_range)
        && written != expected
    {
        if key.is_some() && written < expected {
            return Err(AttemptFailure::new(
                DownloadFailureKind::Network,
                "下载连接提前结束，保留断点",
            ));
        }
        let _ = fs::remove_file(temp);
        return Err(AttemptFailure::new(
            DownloadFailureKind::SizeMismatch,
            format!("size mismatch: expected {expected}, downloaded {written}"),
        )
        .permanent());
    }
    let hashes = hasher.finish();
    verify_hashes(item, &hashes).map_err(|mut failure| {
        let _ = fs::remove_file(temp);
        failure.restart = offset > 0;
        failure
    })?;
    progress(DownloadProgress {
        relative_path: item.relative_path.clone(),
        resource: item.resource,
        source: source.kind,
        completed_bytes: written,
        total_bytes: written,
        speed_bps: attempt_bytes.saturating_mul(1000) / started.elapsed().as_millis().max(1) as u64,
        message: "download verified".to_string(),
    });

    Ok((
        DownloadReport {
            path: item
                .root
                .join(&item.relative_path)
                .to_string_lossy()
                .into_owned(),
            relative_path: item.relative_path.clone(),
            resource: item.resource,
            status: DownloadStatus::Downloaded,
            bytes: written,
            sha256: hashes.sha256,
            elapsed_ms: started.elapsed().as_millis() as u64,
            attempts: Vec::new(),
            insecure_transport: source_url.scheme() == "http",
            executable: item.executable,
        },
        file,
    ))
}

fn validate_source_url(source: &DownloadSource) -> Result<reqwest::Url, AttemptFailure> {
    let url = reqwest::Url::parse(&source.url).map_err(|error| {
        AttemptFailure::new(
            DownloadFailureKind::InvalidSource,
            format!("invalid download URL {}: {error}", redact_url(&source.url)),
        )
        .permanent()
    })?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(AttemptFailure::new(
            DownloadFailureKind::InvalidSource,
            format!(
                "download URL must use HTTP(S) and include a host: {}",
                redact_url(&source.url)
            ),
        )
        .permanent());
    }
    if url.username() != "" || authority_has_credentials(&url) {
        return Err(AttemptFailure::new(
            DownloadFailureKind::Security,
            "download URL must not contain credentials",
        )
        .permanent());
    }
    validate_source_origin(source, &url)?;
    Ok(url)
}

fn validate_source_origin(
    source: &DownloadSource,
    url: &reqwest::Url,
) -> Result<(), AttemptFailure> {
    let Some(expected) = source.expected_origin.as_deref() else {
        return Ok(());
    };
    let actual = url.origin().ascii_serialization();
    if !actual.eq_ignore_ascii_case(expected) {
        return Err(AttemptFailure::new(
            DownloadFailureKind::Security,
            format!("download URL origin {actual} does not match expected origin {expected}"),
        )
        .permanent());
    }
    Ok(())
}

fn validate_final_url(original: &str, final_url: &reqwest::Url) -> Result<(), AttemptFailure> {
    if !matches!(final_url.scheme(), "http" | "https") || final_url.host_str().is_none() {
        return Err(AttemptFailure::new(
            DownloadFailureKind::InvalidSource,
            format!("download redirected to an unsupported URL: {final_url}"),
        )
        .permanent());
    }
    if final_url.username() != "" || authority_has_credentials(final_url) {
        return Err(AttemptFailure::new(
            DownloadFailureKind::Security,
            "download redirected to a URL containing credentials",
        )
        .permanent());
    }
    if original.starts_with("https://") && final_url.scheme() == "http" {
        return Err(AttemptFailure::new(
            DownloadFailureKind::Security,
            "HTTPS download was redirected to insecure HTTP",
        )
        .permanent());
    }
    Ok(())
}

fn strict_sensitive_client(
    item: &DownloadItem,
    url: &reqwest::Url,
) -> Result<Client, AttemptFailure> {
    let expected_origin = url.origin().ascii_serialization();
    let timeout = item.timeout.unwrap_or(Duration::from_secs(120));
    let policy = Policy::custom(move |attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("sensitive download exceeded the redirect limit");
        }
        if let Err(reason) = validate_sensitive_redirect(&expected_origin, attempt.url()) {
            return attempt.error(reason);
        }
        attempt.follow()
    });
    http::server_client(url, timeout, policy).map_err(|error| {
        AttemptFailure::new(
            DownloadFailureKind::Security,
            format!("could not create strict download client: {error:#}"),
        )
        .permanent()
    })
}

fn validate_sensitive_redirect(expected_origin: &str, next: &reqwest::Url) -> Result<(), String> {
    if !matches!(next.scheme(), "http" | "https") || next.host_str().is_none() {
        return Err("sensitive download redirected to an unsupported URL".to_string());
    }
    if next.username() != "" || authority_has_credentials(next) {
        return Err("sensitive download redirected to a URL containing credentials".to_string());
    }
    let actual_origin = next.origin().ascii_serialization();
    if !actual_origin.eq_ignore_ascii_case(expected_origin) {
        return Err(format!(
            "sensitive download redirected from {expected_origin} to a different origin {actual_origin}"
        ));
    }
    Ok(())
}

fn map_reqwest_error(error: reqwest::Error) -> AttemptFailure {
    let message = describe_error_chain(&error);
    if error.is_timeout() {
        AttemptFailure::new(
            DownloadFailureKind::Timeout,
            format!("request timed out: {message}"),
        )
    } else if error.is_connect() {
        AttemptFailure::new(
            DownloadFailureKind::Network,
            format!("connection failed: {message}"),
        )
    } else {
        AttemptFailure::new(
            DownloadFailureKind::Network,
            format!("request failed: {message}"),
        )
    }
}

fn describe_error_chain(error: &(dyn std::error::Error + 'static)) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(cause) = source {
        let cause_message = cause.to_string();
        if !cause_message.is_empty() && !message.contains(&cause_message) {
            message.push_str(": ");
            message.push_str(&cause_message);
        }
        source = cause.source();
    }
    message
}

fn is_timeout_io(error: &std::io::Error) -> bool {
    if error.kind() == std::io::ErrorKind::TimedOut || error.raw_os_error() == Some(10060) {
        return true;
    }
    let mut source = error
        .get_ref()
        .map(|inner| inner as &(dyn std::error::Error + 'static));
    while let Some(cause) = source {
        if cause
            .downcast_ref::<reqwest::Error>()
            .is_some_and(reqwest::Error::is_timeout)
        {
            return true;
        }
        source = cause.source();
    }
    let message = error.to_string().to_ascii_lowercase();
    message.contains("timed out") || message.contains("timeout")
}

fn verify_hashes(item: &DownloadItem, hashes: &ActualHashes) -> Result<(), AttemptFailure> {
    if let Some(expected) = &item.sha256
        && !expected.eq_ignore_ascii_case(&hashes.sha256)
    {
        return Err(AttemptFailure::new(
            DownloadFailureKind::HashMismatch,
            format!(
                "SHA-256 mismatch: expected {expected}, got {}",
                hashes.sha256
            ),
        )
        .permanent());
    }
    if let Some(expected) = &item.sha512
        && !expected.eq_ignore_ascii_case(&hashes.sha512)
    {
        return Err(AttemptFailure::new(
            DownloadFailureKind::HashMismatch,
            format!(
                "SHA-512 mismatch: expected {expected}, got {}",
                hashes.sha512
            ),
        )
        .permanent());
    }
    if let Some(expected) = &item.sha1
        && !expected.eq_ignore_ascii_case(&hashes.sha1)
    {
        return Err(AttemptFailure::new(
            DownloadFailureKind::HashMismatch,
            format!("SHA-1 mismatch: expected {expected}, got {}", hashes.sha1),
        )
        .permanent());
    }
    Ok(())
}

fn matches_hash(expected: Option<&str>, actual: &str) -> bool {
    expected.is_none_or(|expected| expected.eq_ignore_ascii_case(actual))
}

struct ActualHashes {
    sha256: String,
    sha512: String,
    sha1: String,
}

struct MultiHasher {
    sha256: Sha256,
    sha512: Option<Sha512>,
    sha1: Option<Sha1>,
}

impl MultiHasher {
    fn new(sha512: bool, sha1: bool) -> Self {
        Self {
            sha256: Sha256::new(),
            sha512: sha512.then(Sha512::new),
            sha1: sha1.then(Sha1::new),
        }
    }

    fn update(&mut self, bytes: &[u8]) {
        self.sha256.update(bytes);
        if let Some(sha512) = &mut self.sha512 {
            sha512.update(bytes);
        }
        if let Some(sha1) = &mut self.sha1 {
            sha1.update(bytes);
        }
    }

    fn finish(self) -> ActualHashes {
        ActualHashes {
            sha256: hex::encode(self.sha256.finalize()),
            sha512: self
                .sha512
                .map(|hasher| hex::encode(hasher.finalize()))
                .unwrap_or_default(),
            sha1: self
                .sha1
                .map(|hasher| hex::encode(hasher.finalize()))
                .unwrap_or_default(),
        }
    }
}

fn cancel_error_kind(error: &anyhow::Error) -> Option<DownloadFailureKind> {
    if crate::task::is_cancelled_error(error) {
        Some(DownloadFailureKind::Cancelled)
    } else {
        None
    }
}

fn sleep_until_cancelled(duration: Duration, cancel: &CancelToken) -> Result<(), ()> {
    let started = Instant::now();
    while started.elapsed() < duration {
        if cancel.is_cancelled() {
            return Err(());
        }
        let remaining = duration.saturating_sub(started.elapsed());
        thread::sleep(remaining.min(Duration::from_millis(25)));
    }
    if cancel.is_cancelled() {
        Err(())
    } else {
        Ok(())
    }
}

fn cancelled_error(
    item: &DownloadItem,
    _started: Instant,
    attempts: Vec<DownloadAttemptReport>,
    message: &str,
) -> DownloadError {
    DownloadError {
        report: DownloadFailureReport {
            path: item
                .root
                .join(&item.relative_path)
                .to_string_lossy()
                .into_owned(),
            relative_path: item.relative_path.clone(),
            resource: item.resource,
            attempts,
            error: message.to_string(),
        },
    }
}

fn temporary_path(destination: &Path) -> PathBuf {
    let sequence = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("download");
    destination.with_file_name(format!(".{name}.part-{}-{sequence}", std::process::id()))
}

fn replace_file(temp: &Path, destination: &Path) -> Result<()> {
    let backup = temp.with_added_extension("previous");
    let _ = fs::remove_file(&backup);
    let existed = destination.exists();
    if existed {
        fs::rename(destination, &backup).with_context(|| {
            format!(
                "move existing download {} to {}",
                destination.display(),
                backup.display()
            )
        })?;
    }
    match fs::rename(temp, destination) {
        Ok(()) => {
            let _ = fs::remove_file(backup);
            Ok(())
        }
        Err(error) => {
            if existed && backup.exists() {
                let _ = fs::rename(&backup, destination);
            }
            Err(error).with_context(|| {
                format!(
                    "move verified download {} to {}",
                    temp.display(),
                    destination.display()
                )
            })
        }
    }
}

fn authority_has_credentials(url: &reqwest::Url) -> bool {
    url.as_str()
        .split('/')
        .nth(2)
        .is_some_and(|authority| authority.contains('@'))
}

fn redact_url(value: &str) -> String {
    match reqwest::Url::parse(value) {
        Ok(url) => {
            if authority_has_credentials(&url) {
                "<url-with-credentials>".to_string()
            } else {
                url.to_string()
            }
        }
        Err(_) => "<invalid-url>".to_string(),
    }
}

pub fn hash_file_sha256(path: &Path) -> Result<String> {
    hash_file_sha256_inner(path, None)
}

pub fn hash_file_sha256_with_cancel(path: &Path, cancel: &CancelToken) -> Result<String> {
    hash_file_sha256_inner(path, Some(cancel))
}

fn hash_file_sha256_inner(path: &Path, cancel: Option<&CancelToken>) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; COPY_BUFFER_BYTES];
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
    if let Some(cancel) = cancel {
        cancel.check()?;
    }
    Ok(hex::encode(hasher.finalize()))
}

pub fn classify_task_error(error: &anyhow::Error) -> TaskErrorCode {
    if let Some(failure) = error
        .chain()
        .find_map(|source| source.downcast_ref::<crate::task::TaskFailure>())
    {
        return failure.error.code;
    }
    if let Some(download) = error
        .chain()
        .find_map(|source| source.downcast_ref::<DownloadError>())
    {
        return download.code();
    }
    if let Some(kind) = cancel_error_kind(error) {
        return kind.task_error_code();
    }
    if let Some(error) = error
        .chain()
        .find_map(|source| source.downcast_ref::<reqwest::Error>())
    {
        return if error.is_timeout() {
            TaskErrorCode::Timeout
        } else {
            TaskErrorCode::Network
        };
    }
    if let Some(error) = error
        .chain()
        .find_map(|source| source.downcast_ref::<std::io::Error>())
    {
        if is_timeout_io(error) {
            return TaskErrorCode::Timeout;
        }
        return match error.kind() {
            std::io::ErrorKind::NotFound => TaskErrorCode::NotFound,
            std::io::ErrorKind::PermissionDenied => TaskErrorCode::Security,
            _ => TaskErrorCode::Io,
        };
    }
    TaskErrorCode::Other
}

#[cfg(test)]
mod tests {
    use super::{
        DownloadAttemptReport, DownloadError, DownloadFailureKind, DownloadFailureReport,
        DownloadItem, DownloadResourceKind, DownloadSource, DownloadSourceKind, DownloadStatus,
        classify_task_error, download, validate_sensitive_redirect,
    };
    use crate::task::CancelToken;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    };
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct TestServer {
        address: String,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    struct TestResponse {
        status: u16,
        body: Vec<u8>,
        delay: Duration,
        chunk_size: Option<usize>,
        chunk_delay: Duration,
    }

    impl TestResponse {
        fn ok(body: impl Into<Vec<u8>>) -> Self {
            Self {
                status: 200,
                body: body.into(),
                delay: Duration::ZERO,
                chunk_size: None,
                chunk_delay: Duration::ZERO,
            }
        }
    }

    impl TestServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&str, usize) -> TestResponse + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            listener
                .set_nonblocking(true)
                .expect("nonblocking listener");
            let address = listener.local_addr().expect("local address").to_string();
            let stop = Arc::new(AtomicBool::new(false));
            let stop_for_thread = Arc::clone(&stop);
            let counts = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
            let handler = Arc::new(handler);
            let handle = thread::spawn(move || {
                while !stop_for_thread.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let _ = stream.set_nonblocking(false);
                            let counts = Arc::clone(&counts);
                            let handler = Arc::clone(&handler);
                            thread::spawn(move || {
                                serve(stream, counts, handler);
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(2));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                address,
                stop,
                handle: Some(handle),
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.address, path)
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn serve<F>(mut stream: TcpStream, counts: Arc<Mutex<HashMap<String, usize>>>, handler: Arc<F>)
    where
        F: Fn(&str, usize) -> TestResponse + Send + Sync + 'static,
    {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return,
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
        let request = String::from_utf8_lossy(&request);
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/")
            .split('?')
            .next()
            .unwrap_or("/")
            .to_string();
        let sequence = {
            let mut counts = counts.lock().unwrap();
            let count = counts.entry(path.clone()).or_insert(0);
            *count += 1;
            *count
        };
        let response = handler(&path, sequence);
        thread::sleep(response.delay);
        let header = format!(
            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response.status,
            if response.status == 200 {
                "OK"
            } else {
                "ERROR"
            },
            response.body.len()
        );
        if stream.write_all(header.as_bytes()).is_err() {
            return;
        }
        if let Some(chunk_size) = response.chunk_size {
            for chunk in response.body.chunks(chunk_size.max(1)) {
                if stream.write_all(chunk).is_err() {
                    return;
                }
                let _ = stream.flush();
                thread::sleep(response.chunk_delay);
            }
        } else {
            let _ = stream.write_all(&response.body);
        }
    }

    fn temporary_root(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "mossbridge-download-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn digest(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn client() -> reqwest::blocking::Client {
        reqwest::blocking::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap()
    }

    #[test]
    fn interrupted_file_resumes_on_the_other_source_and_rehashes_the_prefix() {
        let root = temporary_root("resume");
        let bytes = vec![42u8; 1048576];
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let item = DownloadItem::new(&root, "game.jar", DownloadResourceKind::MinecraftMetadata)
            .resumable()
            .with_size(bytes.len() as u64)
            .with_sha256(digest(&bytes))
            .with_retries(0)
            .with_source(DownloadSource::new(
                format!("{url}/upstream"),
                DownloadSourceKind::Official,
            ))
            .with_source(DownloadSource::new(
                format!("{url}/mirror"),
                DownloadSourceKind::Mirror,
            ));
        fs::write(root.join("game.jar"), b"broken").unwrap();
        let server = thread::spawn(move || {
            for pass in 0..2 {
                let (mut socket, _) = listener.accept().unwrap();
                let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert!(std::io::BufRead::read_line(&mut reader, &mut request).unwrap() > 0);
                }
                if pass == 0 {
                    write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n"
                    )
                    .unwrap();
                    socket.write_all(&bytes[..262144]).unwrap();
                } else {
                    assert!(request.to_lowercase().contains("range: bytes=262144-"));
                    write!(socket,"HTTP/1.1 206 Partial Content\r\nContent-Length: 786432\r\nContent-Range: bytes 262144-1048575/1048576\r\nConnection: close\r\n\r\n").unwrap();
                    socket.write_all(&bytes[262144..]).unwrap();
                }
            }
        });
        let run = crate::task::TaskRegistry::default().start("game-install");
        let report = download(&client(), &item, &run.context().cancel_token(), |_| {}).unwrap();
        server.join().unwrap();
        assert_eq!(report.attempts[1].bytes, 786432);
        assert_eq!(report.bytes, 1048576);
        let stats = run.task().snapshot().recovery;
        assert_eq!(
            (stats.switches, stats.repaired_files, stats.resumed_bytes),
            (1, 1, 262144)
        );
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        assert_eq!(
            fs::read(root.join("game.jar")).unwrap(),
            vec![42u8; 1048576]
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancelled_public_download_resumes_across_tasks_and_rejects_corrupt_prefixes() {
        for corrupt in [false, true] {
            let root = temporary_root("resume-task");
            let bytes = vec![8_u8; 1048576];
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let item =
                DownloadItem::new(&root, "game.jar", DownloadResourceKind::MinecraftMetadata)
                    .resumable()
                    .with_size(bytes.len() as u64)
                    .with_sha256(digest(&bytes))
                    .with_retries(0)
                    .with_source(DownloadSource::new(
                        format!("http://{}/client", listener.local_addr().unwrap()),
                        DownloadSourceKind::Official,
                    ));
            let server = thread::spawn(move || {
                for pass in 0..if corrupt { 3 } else { 2 } {
                    let (mut socket, _) = listener.accept().unwrap();
                    let mut reader = std::io::BufReader::new(socket.try_clone().unwrap());
                    let mut request = String::new();
                    while !request.ends_with("\r\n\r\n") {
                        assert!(
                            std::io::BufRead::read_line(&mut reader, &mut request).unwrap() > 0
                        );
                    }
                    let offset = request
                        .to_ascii_lowercase()
                        .lines()
                        .find_map(|s| s.strip_prefix("range: bytes="))
                        .map(|value| value.trim_end_matches('-').parse::<usize>().unwrap());
                    if pass == 1 {
                        let start = offset.unwrap();
                        assert!((1..1048576).contains(&start));
                        write!(socket,"HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {start}-1048575/1048576\r\nConnection: close\r\n\r\n",bytes.len()-start).unwrap();
                        socket.write_all(&bytes[start..]).unwrap();
                    } else {
                        assert!(offset.is_none());
                        write!(socket,"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\nConnection: close\r\n\r\n").unwrap();
                        if pass == 0 {
                            let _ = socket.write_all(&bytes[..131072]);
                        } else {
                            socket.write_all(&bytes).unwrap();
                        }
                    }
                }
            });
            let cancel = CancelToken::new();
            let error = download(&client(), &item, &cancel, |update| {
                if update.completed_bytes > 0 {
                    cancel.cancel();
                }
            })
            .unwrap_err();
            assert_eq!(error.code(), crate::task::TaskErrorCode::Cancelled);
            assert!(!root.join("game.jar").exists());
            let prefix = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
            let size = fs::metadata(&prefix).unwrap().len();
            if corrupt {
                fs::write(prefix, vec![0; size as usize]).unwrap();
            }
            let run = crate::task::TaskRegistry::default().start("game-install");
            download(&client(), &item, &run.context().cancel_token(), |_| {}).unwrap();
            server.join().unwrap();
            assert_eq!(
                run.task().snapshot().recovery.resumed_bytes,
                if corrupt { 0 } else { size }
            );
            assert_eq!(
                fs::read(root.join("game.jar")).unwrap(),
                vec![8_u8; 1048576]
            );
            assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn checkpoint_is_replaced_if_range_is_ignored_or_rejected() {
        for reject in [false, true] {
            let root = temporary_root("range");
            let bytes = vec![3; 1048576];
            let server = TestServer::start(move |_, n| {
                if reject && n == 1 {
                    TestResponse {
                        status: 416,
                        ..TestResponse::ok(vec![])
                    }
                } else {
                    TestResponse::ok(vec![3; 1048576])
                }
            });
            let item =
                DownloadItem::new(&root, "client.jar", DownloadResourceKind::MinecraftMetadata)
                    .resumable()
                    .with_size(bytes.len() as u64)
                    .with_sha256(digest(&bytes))
                    .with_retries(0)
                    .with_source(DownloadSource::new(
                        server.url("/a"),
                        DownloadSourceKind::Official,
                    ));
            let key = super::resume::key(&item).unwrap();
            fs::write(root.join(format!("{key}1")), b"damaged fragment").unwrap();
            download(&client(), &item, &CancelToken::new(), |_| {}).unwrap();
            assert_eq!(fs::read(root.join("client.jar")).unwrap(), bytes);
            assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn candidate_sources_fall_back_in_order() {
        let server = TestServer::start(|path, _| match path {
            "/bad" => TestResponse {
                status: 404,
                ..TestResponse::ok(Vec::new())
            },
            "/good" => TestResponse::ok(b"hello"),
            _ => TestResponse {
                status: 404,
                ..TestResponse::ok(Vec::new())
            },
        });
        let root = temporary_root("fallback");
        let item = DownloadItem::new(&root, "mods/example.jar", DownloadResourceKind::PackFile)
            .with_size(5)
            .with_sha256(digest(b"hello"))
            .with_source(DownloadSource::new(
                server.url("/bad"),
                DownloadSourceKind::Official,
            ))
            .with_source(DownloadSource::new(
                server.url("/good"),
                DownloadSourceKind::Mirror,
            ))
            .with_retries(0);
        let report = download(&client(), &item, &CancelToken::new(), |_| {}).unwrap();
        assert_eq!(report.status, DownloadStatus::Downloaded);
        assert_eq!(report.attempts.len(), 2);
        assert_eq!(fs::read(root.join("mods/example.jar")).unwrap(), b"hello");
        assert_eq!(
            report.attempts[0].failure_kind,
            Some(DownloadFailureKind::HttpStatus)
        );
        assert!(report.attempts[1].failure_kind.is_none());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn source_origin_mismatch_is_rejected_before_network_access() {
        let server = TestServer::start(|_, _| TestResponse::ok(b"unexpected"));
        let root = temporary_root("origin");
        let item = DownloadItem::new(&root, "pack.mrpack", DownloadResourceKind::PackArchive)
            .with_sha256(digest(b"unexpected"))
            .with_source(
                DownloadSource::new(server.url("/pack.mrpack"), DownloadSourceKind::Server)
                    .with_origin("http://example.invalid"),
            )
            .with_retries(0);

        let error = download(&client(), &item, &CancelToken::new(), |_| {}).unwrap_err();

        assert_eq!(error.code(), crate::task::TaskErrorCode::Security);
        assert!(!root.join("pack.mrpack").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn retries_transient_failures() {
        let server = TestServer::start(|path, sequence| {
            if path == "/retry" && sequence < 3 {
                TestResponse {
                    status: 503,
                    ..TestResponse::ok(Vec::new())
                }
            } else {
                TestResponse::ok(b"retry-ok")
            }
        });
        let root = temporary_root("retry");
        let item = DownloadItem::new(&root, "cache/file.bin", DownloadResourceKind::ServerFile)
            .with_size(8)
            .with_sha256(digest(b"retry-ok"))
            .with_source(DownloadSource::new(
                server.url("/retry"),
                DownloadSourceKind::Server,
            ))
            .with_retries(3);
        let report = download(&client(), &item, &CancelToken::new(), |_| {}).unwrap();
        assert_eq!(report.attempts.len(), 3);
        assert_eq!(fs::read(root.join("cache/file.bin")).unwrap(), b"retry-ok");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn timeout_is_reported_without_leaving_a_partial_file() {
        let server = TestServer::start(|_, _| TestResponse {
            status: 200,
            body: b"late".to_vec(),
            delay: Duration::from_millis(300),
            chunk_size: None,
            chunk_delay: Duration::ZERO,
        });
        let root = temporary_root("timeout");
        let item = DownloadItem::new(&root, "file.bin", DownloadResourceKind::PackFile)
            .with_size(4)
            .with_sha256(digest(b"late"))
            .with_source(DownloadSource::new(
                server.url("/slow"),
                DownloadSourceKind::Direct,
            ))
            .with_timeout(Duration::from_millis(80))
            .with_retries(0);
        let error = download(&client(), &item, &CancelToken::new(), |_| {}).unwrap_err();
        assert_eq!(
            error.code(),
            crate::task::TaskErrorCode::Timeout,
            "{:#?}",
            error.report()
        );
        assert!(!root.join("file.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancellation_interrupts_an_active_download() {
        let body = vec![7_u8; 4 * 1024 * 1024];
        let expected = digest(&body);
        let server = TestServer::start(move |_, _| TestResponse {
            status: 200,
            body: body.clone(),
            delay: Duration::ZERO,
            chunk_size: Some(16 * 1024),
            chunk_delay: Duration::from_millis(2),
        });
        let root = temporary_root("cancel");
        let item = DownloadItem::new(&root, "large.bin", DownloadResourceKind::PackFile)
            .with_size(4 * 1024 * 1024)
            .with_sha256(expected)
            .with_source(DownloadSource::new(
                server.url("/large"),
                DownloadSourceKind::Direct,
            ));
        let token = CancelToken::new();
        let token_for_task = token.clone();
        let root_for_task = root.clone();
        let (sender, receiver) = std::sync::mpsc::channel();
        let handle = thread::spawn(move || {
            let result = download(&client(), &item, &token_for_task, move |progress| {
                if progress.completed_bytes > 0 {
                    let _ = sender.send(());
                }
            });
            (result, root_for_task)
        });
        receiver
            .recv_timeout(Duration::from_secs(3))
            .expect("download should report progress");
        token.cancel();
        let (result, root) = handle.join().unwrap();
        let error = result.expect_err("cancelled download must fail");
        assert_eq!(error.code(), crate::task::TaskErrorCode::Cancelled);
        assert!(!root.join("large.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn digest_mismatch_is_reported_and_destination_is_untouched() {
        let server = TestServer::start(|_, _| TestResponse::ok(b"corrupt"));
        let root = temporary_root("hash");
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::write(root.join("mods/file.jar"), b"old").unwrap();
        let item = DownloadItem::new(&root, "mods/file.jar", DownloadResourceKind::PackFile)
            .with_size(7)
            .with_sha256(digest(b"expected"))
            .with_source(DownloadSource::new(
                server.url("/bad"),
                DownloadSourceKind::Direct,
            ))
            .with_retries(0);
        let error = download(&client(), &item, &CancelToken::new(), |_| {}).unwrap_err();
        assert_eq!(error.code(), crate::task::TaskErrorCode::HashMismatch);
        assert_eq!(fs::read(root.join("mods/file.jar")).unwrap(), b"old");
        assert_eq!(error.report().attempts.len(), 1);
        assert!(error.to_string().contains("SHA-256 mismatch"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failure_code_uses_the_last_attempt() {
        let attempt = |kind| DownloadAttemptReport {
            source: DownloadSourceKind::Direct,
            url: "https://example.invalid/file".to_string(),
            attempt: 1,
            elapsed_ms: 0,
            bytes: 0,
            failure_kind: Some(kind),
            error: Some(format!("{kind:?}")),
            insecure_transport: false,
        };
        let error = DownloadError {
            report: DownloadFailureReport {
                path: "file.bin".to_string(),
                relative_path: "file.bin".to_string(),
                resource: DownloadResourceKind::PackFile,
                attempts: vec![
                    attempt(DownloadFailureKind::HashMismatch),
                    attempt(DownloadFailureKind::Timeout),
                ],
                error: "timed out".to_string(),
            },
        };

        assert_eq!(error.code(), crate::task::TaskErrorCode::Timeout);
    }

    #[test]
    fn cancellation_before_the_first_attempt_has_a_cancelled_code() {
        let root = temporary_root("pre-cancel");
        let item = DownloadItem::new(&root, "file.bin", DownloadResourceKind::PackFile)
            .with_sha256(digest(b"never-downloaded"))
            .with_source(DownloadSource::new(
                "http://127.0.0.1:1/not-used",
                DownloadSourceKind::Direct,
            ));
        let token = CancelToken::new();
        token.cancel();

        let error = download(&client(), &item, &token, |_| {}).unwrap_err();

        assert_eq!(error.code(), crate::task::TaskErrorCode::Cancelled);
        assert!(error.report().attempts.is_empty());
        assert!(!root.join("file.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cancellation_is_honored_before_reusing_an_existing_file() {
        let root = temporary_root("existing-cancel");
        let destination = root.join("cached.bin");
        fs::write(&destination, b"cached").unwrap();
        let item = DownloadItem::new(&root, "cached.bin", DownloadResourceKind::ServerFile)
            .with_size(6)
            .with_sha256(digest(b"cached"))
            .with_source(DownloadSource::new(
                "http://127.0.0.1:1/not-used",
                DownloadSourceKind::Server,
            ));
        let token = CancelToken::new();
        token.cancel();

        let error = download(&client(), &item, &token, |_| {}).unwrap_err();

        assert_eq!(error.code(), crate::task::TaskErrorCode::Cancelled);
        assert!(error.report().attempts.is_empty());
        assert_eq!(fs::read(&destination).unwrap(), b"cached");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hash_file_honors_a_pre_cancelled_token() {
        let root = temporary_root("hash-cancel");
        let path = root.join("file.bin");
        fs::write(&path, b"contents").unwrap();
        let token = CancelToken::new();
        token.cancel();

        let error = super::hash_file_sha256_with_cancel(&path, &token)
            .expect_err("pre-cancelled hashing must stop");

        assert!(crate::task::is_cancelled_error(&error));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn classifies_io_errors_through_context() {
        let timeout = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "metadata request timed out",
        ))
        .context("request Adoptium metadata");
        assert_eq!(
            classify_task_error(&timeout),
            crate::task::TaskErrorCode::Timeout
        );

        let missing = anyhow::Error::new(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing runtime",
        ))
        .context("open runtime");
        assert_eq!(
            classify_task_error(&missing),
            crate::task::TaskErrorCode::NotFound
        );
    }

    #[test]
    fn failure_report_contains_each_candidate_and_elapsed_time() {
        let server = TestServer::start(|_, _| TestResponse {
            status: 500,
            ..TestResponse::ok(Vec::new())
        });
        let root = temporary_root("report");
        let item = DownloadItem::new(&root, "file.bin", DownloadResourceKind::PackFile)
            .with_sha256(digest(b"anything"))
            .with_source(DownloadSource::new(
                server.url("/one"),
                DownloadSourceKind::Official,
            ))
            .with_source(DownloadSource::new(
                server.url("/two"),
                DownloadSourceKind::Mirror,
            ))
            .with_retries(0);
        let error = download(&client(), &item, &CancelToken::new(), |_| {}).unwrap_err();
        assert_eq!(error.report().attempts.len(), 2);
        assert!(error.report().attempts.iter().all(|attempt| {
            attempt.failure_kind == Some(DownloadFailureKind::HttpStatus) && attempt.error.is_some()
        }));
        assert!(error.to_string().contains("official"));
        assert!(error.to_string().contains("mirror"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn existing_verified_file_is_skipped() {
        let root = temporary_root("existing");
        let destination = root.join("cached.bin");
        fs::write(&destination, b"cached").unwrap();
        let item = DownloadItem::new(&root, "cached.bin", DownloadResourceKind::ServerFile)
            .with_size(6)
            .with_sha256(digest(b"cached"))
            .with_source(DownloadSource::new(
                "http://127.0.0.1:1/not-used",
                DownloadSourceKind::Server,
            ));
        let report = download(&client(), &item, &CancelToken::new(), |_| {}).unwrap();
        assert_eq!(report.status, DownloadStatus::AlreadyValid);
        assert!(report.attempts.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn zero_byte_files_can_be_downloaded_and_reused() {
        let server = TestServer::start(|_, _| TestResponse::ok(Vec::new()));
        let root = temporary_root("empty-file");
        let item = DownloadItem::new(&root, "config/empty.toml", DownloadResourceKind::ServerFile)
            .with_size(0)
            .with_sha256(digest(b""))
            .with_max_bytes(0)
            .with_source(DownloadSource::new(
                server.url("/empty"),
                DownloadSourceKind::Server,
            ));

        let report = download(&client(), &item, &CancelToken::new(), |_| {}).unwrap();
        assert_eq!(report.status, DownloadStatus::Downloaded);
        assert_eq!(report.bytes, 0);
        assert_eq!(
            fs::metadata(root.join("config/empty.toml")).unwrap().len(),
            0
        );

        let report = download(&client(), &item, &CancelToken::new(), |_| {}).unwrap();
        assert_eq!(report.status, DownloadStatus::AlreadyValid);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_path_traversal_before_downloading() {
        let root = temporary_root("traversal");
        let error = download(
            &client(),
            &DownloadItem::new(&root, "../escape.bin", DownloadResourceKind::PackFile)
                .with_sha256(digest(b"x"))
                .with_source(DownloadSource::new(
                    "http://127.0.0.1:1/file",
                    DownloadSourceKind::Direct,
                )),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap_err();
        assert!(error.to_string().contains("相对路径") || error.to_string().contains("不是安全"));
        assert!(!root.parent().unwrap().join("escape.bin").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_source_credentials() {
        let root = temporary_root("credentials");
        let error: DownloadError = download(
            &client(),
            &DownloadItem::new(&root, "file.bin", DownloadResourceKind::PackFile)
                .with_sha256(digest(b"x"))
                .with_source(DownloadSource::new(
                    "https://user:pw@example.com/file",
                    DownloadSourceKind::Direct,
                ))
                .with_retries(0),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap_err();
        assert_eq!(error.code(), crate::task::TaskErrorCode::Security);
        assert!(!error.to_string().contains("secret"));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn sensitive_redirects_reject_downgrade_and_cross_origin() {
        let source = reqwest::Url::parse("https://api.example.com/file").unwrap();
        let expected_origin = source.origin().ascii_serialization();
        let same_origin = reqwest::Url::parse("https://api.example.com/cdn/file").unwrap();
        assert!(validate_sensitive_redirect(&expected_origin, &same_origin).is_ok());

        let downgrade = reqwest::Url::parse("http://api.example.com/cdn/file").unwrap();
        let error = validate_sensitive_redirect(&expected_origin, &downgrade).unwrap_err();
        assert!(error.contains("different origin"));

        let cross_origin = reqwest::Url::parse("https://cdn.example.com/file").unwrap();
        let error = validate_sensitive_redirect(&expected_origin, &cross_origin).unwrap_err();
        assert!(error.contains("different origin"));
    }
}
