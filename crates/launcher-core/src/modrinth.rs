//! Modrinth API client, dependency planning, and transactional installation.

use crate::download::{
    self, DownloadError, DownloadItem, DownloadResourceKind, DownloadSource, DownloadSourceKind,
};
use crate::http;
use crate::mod_compatibility::{
    ModChangeKind, ModChangeOperation, ModChangePreview, ModCompatibilityContext,
    ModCompatibilityIssue, ModCompatibilityIssueCode, ModCompatibilityReport,
    ModRuntimeEnvironment, ModSuggestedAction, ModrinthModReference, preview_mod_changes,
};
use crate::mod_dependencies::ModEnvironment;
use crate::mods::{ModScanReport, scan_instance_mods};
use crate::ownership::{FileProtection, ManagedFileRecord, ManagedFileStore};
use crate::packs::{LoaderKind, LoaderRef};
use crate::paths;
use crate::task::{CancelToken, TaskErrorCode, TaskFailure, TaskId};
use crate::transaction::{ExpectedPath, FileTransaction};
use anyhow::Context;
use reqwest::blocking::Client;
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const MODRINTH_API_BASE: &str = "https://api.modrinth.com/v2";
pub const MODRINTH_OWNER_PREFIX: &str = "modrinth:";
pub const MODRINTH_SOURCE_PREFIX: &str = "modrinth:";

const MODRINTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MODRINTH_RETRY_AFTER_HEADER: &str = "retry-after";
const DEFAULT_RETRIES: u32 = 2;
const DEFAULT_RETRY_CAP: Duration = Duration::from_secs(15);
const MAX_RETRIES: u32 = 8;
const MAX_RETRY_CAP: Duration = Duration::from_secs(60);
const MAX_QUERY_RETRY_AFTER: Duration = Duration::from_secs(60);
const MAX_HASH_BATCH: usize = 100;
const MAX_JSON_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ERROR_RESPONSE_BYTES: u64 = 16 * 1024;
const MAX_LOOKUP_ID_BYTES: usize = 128;
const MAX_FILENAME_CHARS: usize = 180;
const DEFAULT_MAX_DEPTH: usize = 16;
const DEFAULT_MAX_ENTRIES: usize = 256;
const MAX_PLAN_DEPTH: usize = 64;
const MAX_PLAN_ENTRIES: usize = 2048;
const MAX_DEPENDENCY_CONSTRAINT_RESTARTS: usize = 64;
const MAX_CACHED_VERSION_FILE_BYTES: u64 = 512 * 1024 * 1024;
const CACHE_FILE_DOWNLOAD_RETRIES: u32 = 2;

pub type ModrinthResult<T> = std::result::Result<T, ModrinthError>;

#[derive(Debug)]
pub struct ModrinthError {
    failure: TaskFailure,
    status: Option<u16>,
    public_code: Option<ModrinthErrorCode>,
    public_message: Option<String>,
}

impl ModrinthError {
    pub fn new(code: TaskErrorCode, message: impl Into<String>) -> Self {
        Self {
            failure: TaskFailure::new(code, message),
            status: None,
            public_code: None,
            public_message: None,
        }
    }

    fn with_status(mut self, status: StatusCode) -> Self {
        self.status = Some(status.as_u16());
        self
    }

    fn with_user_message(mut self, code: ModrinthErrorCode, message: impl Into<String>) -> Self {
        self.public_code = Some(code);
        self.public_message = Some(message.into());
        self
    }

    pub fn code(&self) -> TaskErrorCode {
        self.failure.error.code
    }

    pub fn status(&self) -> Option<u16> {
        self.status
    }

    pub fn message(&self) -> &str {
        &self.failure.error.message
    }

    pub fn failure(&self) -> &TaskFailure {
        &self.failure
    }

    pub fn into_anyhow(self) -> anyhow::Error {
        anyhow::Error::new(self)
    }
}

impl fmt::Display for ModrinthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.failure.error.message)
    }
}

impl std::error::Error for ModrinthError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.failure)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModrinthSide {
    Required,
    Optional,
    Unsupported,
    #[default]
    Unknown,
}

impl ModrinthSide {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Optional => "optional",
            Self::Unsupported => "unsupported",
            Self::Unknown => "unknown",
        }
    }
}

impl<'de> Deserialize<'de> for ModrinthSide {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(match value.trim().to_ascii_lowercase().as_str() {
            "required" => Self::Required,
            "optional" => Self::Optional,
            "unsupported" => Self::Unsupported,
            _ => Self::Unknown,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModrinthSearchIndex {
    #[default]
    Relevance,
    Downloads,
    Updated,
    Newest,
    Follows,
}

impl ModrinthSearchIndex {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Relevance => "relevance",
            Self::Downloads => "downloads",
            Self::Updated => "updated",
            Self::Newest => "newest",
            Self::Follows => "follows",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModrinthVersionType {
    Release,
    Beta,
    Alpha,
    #[default]
    Unknown,
}

impl ModrinthVersionType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Beta => "beta",
            Self::Alpha => "alpha",
            Self::Unknown => "unknown",
        }
    }

    fn rank(self) -> u8 {
        match self {
            Self::Release => 0,
            Self::Beta => 1,
            Self::Alpha => 2,
            Self::Unknown => 3,
        }
    }
}

impl<'de> Deserialize<'de> for ModrinthVersionType {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(match value.trim().to_ascii_lowercase().as_str() {
            "release" => Self::Release,
            "beta" => Self::Beta,
            "alpha" => Self::Alpha,
            _ => Self::Unknown,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModrinthDependencyType {
    #[default]
    Required,
    Optional,
    Incompatible,
    Embedded,
    Unknown,
}

impl ModrinthDependencyType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Optional => "optional",
            Self::Incompatible => "incompatible",
            Self::Embedded => "embedded",
            Self::Unknown => "unknown",
        }
    }
}

impl<'de> Deserialize<'de> for ModrinthDependencyType {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        Ok(match value.trim().to_ascii_lowercase().as_str() {
            "required" => Self::Required,
            "optional" => Self::Optional,
            "incompatible" => Self::Incompatible,
            "embedded" => Self::Embedded,
            _ => Self::Unknown,
        })
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ModrinthReleasePolicy {
    pub beta: bool,
    pub alpha: bool,
}

impl ModrinthReleasePolicy {
    pub const RELEASE_ONLY: Self = Self {
        beta: false,
        alpha: false,
    };

    pub const fn release_only() -> Self {
        Self::RELEASE_ONLY
    }

    pub const fn with_beta(mut self) -> Self {
        self.beta = true;
        self
    }

    pub const fn with_prerelease(mut self) -> Self {
        self.beta = true;
        self.alpha = true;
        self
    }

    pub fn accepts(self, version_type: ModrinthVersionType) -> bool {
        match version_type {
            ModrinthVersionType::Release => true,
            ModrinthVersionType::Beta => self.beta,
            ModrinthVersionType::Alpha | ModrinthVersionType::Unknown => self.alpha,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ModrinthClient {
    base_url: String,
    client: Client,
    retries: u32,
    retry_cap: Duration,
    request_timeout: Duration,
    rate_limit_until: Arc<Mutex<Option<Instant>>>,
}

impl ModrinthClient {
    pub fn official() -> ModrinthResult<Self> {
        Self::new(MODRINTH_API_BASE)
    }

    pub fn new(base_url: impl Into<String>) -> ModrinthResult<Self> {
        let base_url = normalize_base_url(&base_url.into())?;
        let client = http::client().map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Network,
                format!("create Modrinth HTTP client: {error:#}"),
            )
        })?;
        Ok(Self {
            base_url,
            client,
            retries: DEFAULT_RETRIES,
            retry_cap: DEFAULT_RETRY_CAP,
            request_timeout: MODRINTH_REQUEST_TIMEOUT,
            rate_limit_until: Arc::new(Mutex::new(None)),
        })
    }

    pub fn with_timeout(base_url: impl Into<String>, timeout: Duration) -> ModrinthResult<Self> {
        let base_url = normalize_base_url(&base_url.into())?;
        let client = http::client_with_timeout(timeout).map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Network,
                format!("create Modrinth HTTP client: {error:#}"),
            )
        })?;
        Ok(Self {
            base_url,
            client,
            retries: DEFAULT_RETRIES,
            retry_cap: DEFAULT_RETRY_CAP,
            request_timeout: timeout,
            rate_limit_until: Arc::new(Mutex::new(None)),
        })
    }

    pub fn with_client(base_url: impl Into<String>, client: Client) -> ModrinthResult<Self> {
        Ok(Self {
            base_url: normalize_base_url(&base_url.into())?,
            client,
            retries: DEFAULT_RETRIES,
            retry_cap: DEFAULT_RETRY_CAP,
            request_timeout: MODRINTH_REQUEST_TIMEOUT,
            rate_limit_until: Arc::new(Mutex::new(None)),
        })
    }

    pub fn with_retry_policy(mut self, retries: u32, retry_cap: Duration) -> Self {
        self.retries = retries.min(MAX_RETRIES);
        self.retry_cap = retry_cap.min(MAX_RETRY_CAP);
        self
    }

    pub fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.request_timeout = request_timeout;
        self
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    pub fn search(&self, query: &ModrinthSearchQuery) -> ModrinthResult<ModrinthSearchResults> {
        validate_search_query(query)?;
        let mut facets = vec![vec!["project_type:mod".to_string()]];
        if let Some(game_version) = query.game_version.as_deref() {
            facets.push(vec![format!("versions:{}", game_version.trim())]);
        }
        if let Some(loader) = query.loader.as_deref() {
            facets.push(vec![format!("categories:{}", loader.trim())]);
        }
        if let Some(side) = query.client_side {
            facets.push(vec![format!("client_side:{}", side.as_str())]);
        }
        facets.extend(query.facets.iter().cloned());
        let facets = serde_json::to_string(&facets).map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                format!("serialize Modrinth search facets: {error}"),
            )
        })?;

        let params = vec![
            ("query", query.query.clone()),
            ("limit", query.limit.to_string()),
            ("offset", query.offset.to_string()),
            ("index", query.index.as_str().to_string()),
            ("facets", facets),
        ];
        self.get_json("search", &params)
    }

    pub fn project(&self, project: &str) -> ModrinthResult<ModrinthProject> {
        let project = validate_lookup_id(project, "Modrinth project id")?;
        self.get_json(&format!("project/{project}"), &[])
    }

    pub fn versions(
        &self,
        project: &str,
        filter: &ModrinthVersionFilter,
    ) -> ModrinthResult<Vec<ModrinthVersion>> {
        let project = validate_lookup_id(project, "Modrinth project id")?;
        validate_version_filter(filter)?;
        let mut params = Vec::new();
        if !filter.game_versions.is_empty() {
            params.push((
                "game_versions",
                serde_json::to_string(&filter.game_versions).map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::InvalidPlan,
                        format!("serialize Modrinth game versions: {error}"),
                    )
                })?,
            ));
        }
        if !filter.loaders.is_empty() {
            params.push((
                "loaders",
                serde_json::to_string(&filter.loaders).map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::InvalidPlan,
                        format!("serialize Modrinth loaders: {error}"),
                    )
                })?,
            ));
        }
        self.get_json(&format!("project/{project}/version"), &params)
    }

    pub fn version(&self, version_id: &str) -> ModrinthResult<ModrinthVersion> {
        let version_id = validate_lookup_id(version_id, "Modrinth version id")?;
        self.get_json(&format!("version/{version_id}"), &[])
    }

    pub fn project_with_cancel(
        &self,
        project: &str,
        cancel: &CancelToken,
    ) -> ModrinthResult<ModrinthProject> {
        let project = validate_lookup_id(project, "Modrinth project id")?;
        self.get_json_with_cancel(&format!("project/{project}"), &[], cancel)
    }

    pub fn project_members_with_cancel(
        &self,
        project: &str,
        cancel: &CancelToken,
    ) -> ModrinthResult<Vec<ModrinthTeamMember>> {
        let project = validate_lookup_id(project, "Modrinth project id")?;
        self.get_json_with_cancel(&format!("project/{project}/members"), &[], cancel)
    }

    pub fn versions_with_cancel(
        &self,
        project: &str,
        filter: &ModrinthVersionFilter,
        cancel: &CancelToken,
    ) -> ModrinthResult<Vec<ModrinthVersion>> {
        let project = validate_lookup_id(project, "Modrinth project id")?;
        validate_version_filter(filter)?;
        let mut params = Vec::new();
        if !filter.game_versions.is_empty() {
            params.push((
                "game_versions",
                serde_json::to_string(&filter.game_versions).map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::InvalidPlan,
                        format!("serialize Modrinth game versions: {error}"),
                    )
                })?,
            ));
        }
        if !filter.loaders.is_empty() {
            params.push((
                "loaders",
                serde_json::to_string(&filter.loaders).map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::InvalidPlan,
                        format!("serialize Modrinth loaders: {error}"),
                    )
                })?,
            ));
        }
        self.get_json_with_cancel(&format!("project/{project}/version"), &params, cancel)
    }

    pub fn version_with_cancel(
        &self,
        version_id: &str,
        cancel: &CancelToken,
    ) -> ModrinthResult<ModrinthVersion> {
        let version_id = validate_lookup_id(version_id, "Modrinth version id")?;
        self.get_json_with_cancel(&format!("version/{version_id}"), &[], cancel)
    }

    pub fn version_file_by_sha1_with_cancel(
        &self,
        sha1: &str,
        cancel: &CancelToken,
    ) -> ModrinthResult<Option<ModrinthVersion>> {
        let sha1 = validate_hash_digest(sha1, 40, "SHA-1")?;
        let params = [("algorithm", "sha1")];
        let url = self.endpoint(&format!("version_file/{sha1}"));
        match self.get_bytes_with_cancel(&url, &params, None, cancel) {
            Ok(bytes) => parse_json_response(&url, &bytes).map(Some),
            Err(error) if error.status() == Some(404) => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub fn version_files_by_sha1_with_cancel(
        &self,
        hashes: &[String],
        cancel: &CancelToken,
    ) -> ModrinthResult<BTreeMap<String, ModrinthVersion>> {
        ensure_query_not_cancelled(cancel)?;
        let mut normalized = BTreeSet::new();
        for hash in hashes {
            normalized.insert(validate_hash_digest(hash, 40, "SHA-1")?);
        }
        if normalized.len() > MAX_HASH_BATCH {
            return Err(ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                format!("Modrinth hash batch may contain at most {MAX_HASH_BATCH} SHA-1 digests"),
            ));
        }
        if normalized.is_empty() {
            return Ok(BTreeMap::new());
        }
        let requested = normalized.into_iter().collect::<Vec<_>>();
        let requested_set = requested.iter().cloned().collect::<BTreeSet<_>>();
        let body = serde_json::to_vec(&serde_json::json!({
            "hashes": &requested,
            "algorithm": "sha1",
        }))
        .map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Other,
                format!("serialize Modrinth hash lookup request: {error}"),
            )
        })?;
        let url = self.endpoint("version_files");
        let bytes =
            match self.request_bytes_with_cancel(Method::POST, &url, &[], Some(body), cancel) {
                Ok(bytes) => bytes,
                Err(error) if error.status() == Some(404) => return Ok(BTreeMap::new()),
                Err(error) => return Err(error),
            };
        let mut response: BTreeMap<String, ModrinthVersion> = parse_json_response(&url, &bytes)?;
        response = response
            .into_iter()
            .filter(|(hash, _)| requested_set.contains(&hash.to_ascii_lowercase()))
            .map(|(hash, version)| (hash.to_ascii_lowercase(), version))
            .collect();
        Ok(response)
    }

    pub fn cache_version_file<F>(
        &self,
        cache_root: &Path,
        version: &ModrinthVersion,
        file: &ModrinthFile,
        cancel: &CancelToken,
        mut progress: F,
    ) -> ModrinthResult<PathBuf>
    where
        F: FnMut(ModrinthInstallProgress),
    {
        ensure_not_cancelled(cancel)?;
        let (_, download) = prepare_plan_entry(version, file, 0)?;
        if download.size > MAX_CACHED_VERSION_FILE_BYTES {
            return Err(ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                format!(
                    "candidate file {} is {} bytes, exceeding the {}-byte isolated cache limit",
                    download.filename, download.size, MAX_CACHED_VERSION_FILE_BYTES
                ),
            )
            .with_user_message(
                ModrinthErrorCode::InvalidPlan,
                format!(
                    "候选文件 {} 超过隔离缓存大小上限（{} MiB），无法缓存。",
                    download.filename,
                    MAX_CACHED_VERSION_FILE_BYTES / (1024 * 1024)
                ),
            ));
        }
        let cache_root = std::path::absolute(cache_root).map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Io,
                format!(
                    "resolve version cache root {}: {error}",
                    cache_root.display()
                ),
            )
        })?;
        let cache_root = paths::safe_absolute_directory(&cache_root).map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Security,
                format!("prepare isolated version cache root: {error:#}"),
            )
            .with_user_message(
                ModrinthErrorCode::UnsafeFile,
                "候选文件隔离缓存目录不安全（包含符号链接或非目录组件），已拒绝缓存。",
            )
        })?;
        let files_dir = paths::safe_directory(&cache_root, "files").map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Security,
                format!("prepare isolated version cache files directory: {error:#}"),
            )
            .with_user_message(
                ModrinthErrorCode::UnsafeFile,
                "候选文件隔离缓存目录不安全（包含符号链接或重解析点），已拒绝缓存。",
            )
        })?;
        let digest = download
            .sha512
            .as_deref()
            .or(download.sha1.as_deref())
            .ok_or_else(|| {
                ModrinthError::new(
                    TaskErrorCode::InvalidPlan,
                    "validated Modrinth file has no cache digest",
                )
            })?;
        let relative_path = format!("files/{digest}.jar");
        let target = files_dir.join(format!("{digest}.jar"));
        if let Ok(metadata) = fs::symlink_metadata(&target)
            && (paths::is_link_or_reparse(&metadata) || !metadata.is_file())
        {
            return Err(ModrinthError::new(
                TaskErrorCode::Security,
                format!(
                    "isolated version cache target is not a regular file: {}",
                    target.display()
                ),
            )
            .with_user_message(
                ModrinthErrorCode::UnsafeFile,
                "候选文件缓存目标不是普通文件，已拒绝覆盖。",
            ));
        }

        let mut item =
            DownloadItem::new(&cache_root, relative_path, DownloadResourceKind::PackFile)
                .with_size(download.size)
                .with_retries(CACHE_FILE_DOWNLOAD_RETRIES)
                .with_max_bytes(MAX_CACHED_VERSION_FILE_BYTES)
                .with_source(
                    DownloadSource::new(&download.url, DownloadSourceKind::Official)
                        .with_origin(origin_of(&download.url)?),
                );
        if let Some(sha512) = download.sha512.as_deref() {
            item = item.with_sha512(sha512);
        }
        if let Some(sha1) = download.sha1.as_deref() {
            item = item.with_sha1(sha1);
        }

        let filename = download.filename.clone();
        let report = download::download(&self.client, &item, cancel, |update| {
            progress(ModrinthInstallProgress {
                phase: ModrinthInstallPhase::Download,
                completed_files: 0,
                total_files: 1,
                completed_bytes: update.completed_bytes,
                total_bytes: update.total_bytes.max(download.size),
                current_file: Some(filename.clone()),
                message: format!(
                    "正在缓存候选文件 {}（{}/{} 字节）",
                    filename, update.completed_bytes, update.total_bytes
                ),
            });
        })
        .map_err(|error| download_error(&download.filename, error))?;
        ensure_not_cancelled(cancel)?;
        let metadata = fs::symlink_metadata(&target).map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Io,
                format!("inspect cached candidate {}: {error}", target.display()),
            )
        })?;
        if paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
            return Err(ModrinthError::new(
                TaskErrorCode::Security,
                format!(
                    "cached candidate is not a regular file: {}",
                    target.display()
                ),
            ));
        }
        if metadata.len() != download.size {
            return Err(ModrinthError::new(
                TaskErrorCode::SizeMismatch,
                format!(
                    "cached candidate {} has size {}, expected {}",
                    target.display(),
                    metadata.len(),
                    download.size
                ),
            ));
        }
        progress(ModrinthInstallProgress {
            phase: ModrinthInstallPhase::Commit,
            completed_files: 1,
            total_files: 1,
            completed_bytes: report.bytes,
            total_bytes: download.size,
            current_file: Some(download.filename),
            message: "候选文件已完成隔离缓存与哈希校验".to_string(),
        });
        Ok(target)
    }

    pub fn plan(
        &self,
        version_id: &str,
        options: &ModrinthPlanOptions,
        installed: Option<&ModrinthInstalledMods>,
    ) -> ModrinthResult<ModrinthPlan> {
        self.plan_internal(version_id, options, installed, None)
    }

    pub fn plan_with_cancel(
        &self,
        version_id: &str,
        options: &ModrinthPlanOptions,
        installed: Option<&ModrinthInstalledMods>,
        cancel: &CancelToken,
    ) -> ModrinthResult<ModrinthPlan> {
        self.plan_internal(version_id, options, installed, Some(cancel))
    }

    fn plan_internal(
        &self,
        version_id: &str,
        options: &ModrinthPlanOptions,
        installed: Option<&ModrinthInstalledMods>,
        cancel: Option<&CancelToken>,
    ) -> ModrinthResult<ModrinthPlan> {
        validate_plan_options(options)?;
        let version_id = validate_lookup_id(version_id, "Modrinth version id")?;
        let mut effective_options = options.clone();
        let mut restarts = 0_usize;
        loop {
            if let Some(token) = cancel {
                ensure_query_not_cancelled(token)?;
            }
            let (mut plan, restart) =
                self.plan_once(version_id, &effective_options, installed, cancel)?;
            if let Some(token) = cancel {
                ensure_query_not_cancelled(token)?;
            }
            let Some(restart) = restart else {
                finalize_plan(&mut plan, &effective_options);
                return Ok(plan);
            };
            let already_applied = version_override_for(&effective_options, &restart.project_id)
                .is_some_and(|version| version.eq_ignore_ascii_case(&restart.version_id));
            let max_restarts = effective_options
                .max_entries
                .clamp(1, MAX_DEPENDENCY_CONSTRAINT_RESTARTS);
            if already_applied || restarts >= max_restarts {
                plan.conflicts.push(plan_issue(
                    ModrinthPlanIssueKind::Conflict,
                    None,
                    Some(&restart.project_id),
                    Some(&restart.version_id),
                    format!(
                        "无法在当前依赖上限内联合满足项目 {} 的版本约束。",
                        restart.project_id
                    ),
                    true,
                ));
                finalize_plan(&mut plan, &effective_options);
                return Ok(plan);
            }
            effective_options
                .version_overrides
                .insert(restart.project_id.to_ascii_lowercase(), restart.version_id);
            restarts = restarts.saturating_add(1);
        }
    }

    fn plan_once<'a>(
        &self,
        version_id: &str,
        options: &'a ModrinthPlanOptions,
        installed: Option<&'a ModrinthInstalledMods>,
        cancel: Option<&'a CancelToken>,
    ) -> ModrinthResult<(ModrinthPlan, Option<PlanRestart>)> {
        let root = match cancel {
            Some(token) => {
                ensure_query_not_cancelled(token)?;
                self.version_with_cancel(version_id, token)?
            }
            None => self.version(version_id)?,
        };
        let mut plan = ModrinthPlan::default();
        let mut state = PlanState {
            options,
            installed,
            cancel,
            version_cache: HashMap::new(),
            project_version_cache: HashMap::new(),
            project_name_cache: HashMap::new(),
            resolved: BTreeMap::new(),
            pinned_projects: BTreeSet::new(),
            planned_paths: BTreeMap::new(),
            replacement_paths: BTreeMap::new(),
            unmanaged_versions: HashMap::new(),
            incompatibilities: Vec::new(),
            restart_pin: None,
            issue_keys: HashSet::new(),
            entry_count: 0,
        };
        state
            .version_cache
            .insert(root.id.to_ascii_lowercase(), root.clone());
        self.identify_unmanaged_versions(&mut state)?;

        if let Some(reason) = incompatibility(&root, &options.game_version, &options.loader) {
            push_plan_issue(
                &mut plan,
                &mut state,
                plan_issue(
                    ModrinthPlanIssueKind::Incompatible,
                    None,
                    Some(&root.project_id),
                    Some(&root.id),
                    format!(
                        "selected version {} is incompatible: {reason}",
                        root.version_number
                    ),
                    true,
                ),
            );
            finalize_plan(&mut plan, options);
            return Ok((plan, None));
        }

        let Some(file) = primary_file(&root) else {
            push_plan_issue(
                &mut plan,
                &mut state,
                plan_issue(
                    ModrinthPlanIssueKind::Missing,
                    None,
                    Some(&root.project_id),
                    Some(&root.id),
                    format!("version {} has no downloadable file", root.version_number),
                    true,
                ),
            );
            finalize_plan(&mut plan, options);
            return Ok((plan, None));
        };

        let (entry, download) = match prepare_plan_entry(&root, file, 0) {
            Ok(value) => value,
            Err(error) => {
                let issue = plan_issue_from_error(
                    error,
                    None,
                    Some(&root.project_id),
                    Some(&root.id),
                    true,
                );
                push_plan_issue(&mut plan, &mut state, issue);
                finalize_plan(&mut plan, options);
                return Ok((plan, None));
            }
        };

        let project_key = root.project_id.to_ascii_lowercase();
        let decision = self.evaluate_target(
            &root, file, &entry, &download, false, None, None, &mut state, &mut plan,
        );
        match decision {
            TargetDecision::Satisfied(entry) => {
                plan.satisfied.push(entry);
            }
            TargetDecision::Download {
                entry, download, ..
            } => {
                plan.total_bytes = plan.total_bytes.saturating_add(entry.file.size);
                plan.download_items.push(download);
            }
            TargetDecision::Blocked => {
                plan.primary = Some(entry);
                state.resolved.insert(project_key.clone(), root.id.clone());
                state.pinned_projects.insert(project_key);
                finalize_plan(&mut plan, options);
                return Ok((plan, None));
            }
        }
        state.resolved.insert(project_key.clone(), root.id.clone());
        state.pinned_projects.insert(project_key.clone());
        plan.primary = Some(entry);
        state.entry_count = 1;

        let mut path = vec![project_key];
        self.plan_dependencies(&root, 0, &mut path, &mut state, &mut plan);
        if let Some(restart) = state.restart_pin.take() {
            return Ok((plan, Some(restart)));
        }
        self.evaluate_incompatible_dependencies(&mut state, &mut plan);
        Ok((plan, None))
    }

    fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
    ) -> ModrinthResult<T> {
        let url = format!(
            "{}/{}",
            self.base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        );
        let pairs = query
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let bytes = self.get_bytes(&url, &pairs)?;
        serde_json::from_slice(&bytes).map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Other,
                format!("parse Modrinth JSON from {url}: {error}"),
            )
        })
    }

    fn endpoint(&self, path: &str) -> String {
        format!(
            "{}/{}",
            self.base_url.trim_end_matches('/'),
            path.trim_start_matches('/')
        )
    }

    fn get_json_with_cancel<T: DeserializeOwned>(
        &self,
        path: &str,
        query: &[(&str, String)],
        cancel: &CancelToken,
    ) -> ModrinthResult<T> {
        let url = self.endpoint(path);
        let pairs = query
            .iter()
            .map(|(name, value)| (*name, value.as_str()))
            .collect::<Vec<_>>();
        let bytes = self.get_bytes_with_cancel(&url, &pairs, None, cancel)?;
        parse_json_response(&url, &bytes)
    }

    fn get_bytes_with_cancel(
        &self,
        url: &str,
        query: &[(&str, &str)],
        body: Option<Vec<u8>>,
        cancel: &CancelToken,
    ) -> ModrinthResult<Vec<u8>> {
        self.request_bytes_with_cancel(Method::GET, url, query, body, cancel)
    }

    fn request_bytes_with_cancel(
        &self,
        method: Method,
        url: &str,
        query: &[(&str, &str)],
        body: Option<Vec<u8>>,
        cancel: &CancelToken,
    ) -> ModrinthResult<Vec<u8>> {
        let query = query
            .iter()
            .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
            .collect::<Vec<_>>();
        let mut retry = 0_u32;
        loop {
            self.wait_for_rate_limit(cancel)?;
            let response = execute_query_request_with_cancel(
                self.client.clone(),
                method.clone(),
                url.to_string(),
                query.clone(),
                body.clone(),
                self.request_timeout,
                cancel,
            )?;
            let status = response.status;
            if status.is_success() {
                return Ok(response.body);
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                let attempt = retry.saturating_add(1);
                let delay = query_retry_after_delay(
                    response.retry_after.as_deref(),
                    attempt,
                    self.retry_cap,
                )?;
                let deadline = Instant::now()
                    .checked_add(delay)
                    .unwrap_or_else(Instant::now);
                self.defer_until(deadline);
                if retry < self.retries {
                    self.wait_for_rate_limit(cancel)?;
                    retry = retry.saturating_add(1);
                    continue;
                }
                return Err(response_error_from_body(url, status, &response.body));
            }
            return Err(response_error_from_body(url, status, &response.body));
        }
    }

    fn defer_until(&self, deadline: Instant) {
        let mut current = self
            .rate_limit_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let existing = *current;
        if existing.is_none_or(|existing| existing < deadline) {
            *current = Some(deadline);
        }
    }

    fn wait_for_rate_limit(&self, cancel: &CancelToken) -> ModrinthResult<()> {
        let deadline = *self
            .rate_limit_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(deadline) = deadline else {
            ensure_query_not_cancelled(cancel)?;
            return Ok(());
        };
        loop {
            ensure_query_not_cancelled(cancel)?;
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            thread::sleep((deadline - now).min(Duration::from_millis(25)));
        }
        let mut current = self
            .rate_limit_until
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let existing = *current;
        if existing.is_some_and(|existing| existing <= Instant::now()) {
            *current = None;
        }
        ensure_query_not_cancelled(cancel)
    }

    fn get_bytes(&self, url: &str, query: &[(&str, &str)]) -> ModrinthResult<Vec<u8>> {
        let mut retry = 0_u32;
        loop {
            self.wait_for_rate_limit(&CancelToken::new())?;
            let response = self
                .client
                .get(url)
                .query(query)
                .timeout(self.request_timeout)
                .send()
                .map_err(|error| request_error(url, &error))?;
            let status = response.status();
            if status.is_success() {
                return read_success_body(url, response);
            }
            if status == StatusCode::TOO_MANY_REQUESTS {
                let retry_after = response
                    .headers()
                    .get(MODRINTH_RETRY_AFTER_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                let delay = retry_after_delay(
                    retry_after.as_deref(),
                    retry.saturating_add(1),
                    self.retry_cap,
                );
                let deadline = Instant::now()
                    .checked_add(delay)
                    .unwrap_or_else(Instant::now);
                self.defer_until(deadline);
                if retry < self.retries {
                    drop(response);
                    if !delay.is_zero() {
                        thread::sleep(delay);
                    }
                    retry = retry.saturating_add(1);
                    continue;
                }
            }
            return Err(response_error(url, status, response));
        }
    }

    fn cached_version(
        &self,
        version_id: &str,
        state: &mut PlanState<'_>,
    ) -> ModrinthResult<ModrinthVersion> {
        let key = version_id.to_ascii_lowercase();
        if let Some(version) = state.version_cache.get(&key) {
            return Ok(version.clone());
        }
        let version = match state.cancel {
            Some(cancel) => self.version_with_cancel(version_id, cancel)?,
            None => self.version(version_id)?,
        };
        state.version_cache.insert(key, version.clone());
        Ok(version)
    }

    fn cached_project_versions(
        &self,
        project_id: &str,
        filter: &ModrinthVersionFilter,
        state: &mut PlanState<'_>,
    ) -> ModrinthResult<Vec<ModrinthVersion>> {
        let key = format!(
            "{}|{}|{}",
            project_id.to_ascii_lowercase(),
            filter.game_versions.join(","),
            filter.loaders.join(",")
        );
        if let Some(versions) = state.project_version_cache.get(&key) {
            return Ok(versions.clone());
        }
        let versions = match state.cancel {
            Some(cancel) => self.versions_with_cancel(project_id, filter, cancel)?,
            None => self.versions(project_id, filter)?,
        };
        state.project_version_cache.insert(key, versions.clone());
        Ok(versions)
    }

    fn project_display_name(
        &self,
        project_id: &str,
        fallback: &ModrinthVersion,
        state: &mut PlanState<'_>,
    ) -> String {
        let key = project_id.to_ascii_lowercase();
        if let Some(name) = state.project_name_cache.get(&key) {
            return name.clone();
        }
        let project = match state.cancel {
            Some(cancel) => self.project_with_cancel(project_id, cancel),
            None => self.project(project_id),
        };
        let name = project
            .ok()
            .map(|project| project.title.trim().to_string())
            .filter(|name| !name.is_empty())
            .or_else(|| {
                let name = fallback.name.trim();
                (!name.is_empty()).then(|| name.to_string())
            })
            .unwrap_or_else(|| "该模组".to_string());
        state.project_name_cache.insert(key, name.clone());
        name
    }

    fn identify_unmanaged_versions(&self, state: &mut PlanState<'_>) -> ModrinthResult<()> {
        let Some(installed) = state.installed else {
            return Ok(());
        };
        if installed.unmanaged_sha1.is_empty() && installed.known_unmanaged.is_empty() {
            return Ok(());
        }
        for (path, (project_id, version_id)) in &installed.known_unmanaged {
            let path_key = path.to_ascii_lowercase();
            if !installed.unmanaged_paths.contains(&path_key)
                || state.unmanaged_versions.contains_key(&path_key)
            {
                continue;
            }
            let Ok(version) = self.cached_version(version_id, state) else {
                continue;
            };
            if !version.project_id.eq_ignore_ascii_case(project_id) {
                continue;
            }
            state.unmanaged_versions.insert(path_key, version.clone());
            state
                .version_cache
                .entry(version.id.to_ascii_lowercase())
                .or_insert(version);
        }
        let hashes = installed
            .unmanaged_sha1
            .iter()
            .filter(|(path, _)| {
                !state
                    .unmanaged_versions
                    .contains_key(&path.to_ascii_lowercase())
            })
            .map(|(_, hash)| hash)
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        if hashes.is_empty() {
            return Ok(());
        }
        let mut identified = BTreeMap::new();
        let fallback_cancel = CancelToken::new();
        let cancel = state.cancel.unwrap_or(&fallback_cancel);
        ensure_query_not_cancelled(cancel)?;
        for chunk in hashes.chunks(MAX_HASH_BATCH) {
            ensure_query_not_cancelled(cancel)?;
            let response = self.version_files_by_sha1_with_cancel(chunk, cancel)?;
            for (hash, version) in response {
                identified.insert(hash.to_ascii_lowercase(), version);
            }
        }
        for (path, hash) in &installed.unmanaged_sha1 {
            if state
                .unmanaged_versions
                .contains_key(&path.to_ascii_lowercase())
            {
                continue;
            }
            if let Some(version) = identified.get(&hash.to_ascii_lowercase()) {
                state
                    .unmanaged_versions
                    .insert(path.to_ascii_lowercase(), version.clone());
                state
                    .version_cache
                    .entry(version.id.to_ascii_lowercase())
                    .or_insert_with(|| version.clone());
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    fn build_replacement(
        &self,
        target: &ModrinthVersion,
        file: &ModrinthFile,
        entry: &ModrinthPlanEntry,
        current: &ModrinthInstalledFileState,
        is_dependency: bool,
        required_by: Option<&str>,
        conflict_reason: Option<&str>,
        can_confirm: bool,
        state: &mut PlanState<'_>,
    ) -> ModrinthReplacement {
        let project_name = self.project_display_name(&target.project_id, target, state);
        let current_metadata = if current.version_id.eq_ignore_ascii_case(&target.id) {
            None
        } else {
            self.cached_version(&current.version_id, state).ok()
        };
        let installed_version_number = if current.version_id.eq_ignore_ascii_case(&target.id) {
            target.version_number.clone()
        } else if let Some(version) = current_metadata.as_ref()
            && !version.version_number.trim().is_empty()
        {
            version.version_number.clone()
        } else {
            "未知版本".to_string()
        };
        let replacement_type = if current.version_id.eq_ignore_ascii_case(&target.id) {
            ModrinthReplacementType::Reinstall
        } else if is_dependency {
            ModrinthReplacementType::DependencyReplacement
        } else if let Some(installed) = current_metadata.as_ref() {
            classify_replacement_type(target, installed)
        } else {
            classify_replacement_type_by_number(&target.version_number, &installed_version_number)
        };
        let target_version_number = if target.version_number.trim().is_empty() {
            "未知版本".to_string()
        } else {
            target.version_number.clone()
        };
        let reason = if let Some(reason) = conflict_reason {
            reason.to_string()
        } else if !current.exists {
            if current.version_id.eq_ignore_ascii_case(&target.id) {
                format!(
                    "已安装记录指向 {project_name} {installed_version_number}，但实际文件已丢失。需要确认重新安装后才能继续安装。"
                )
            } else {
                let change = replacement_action_label(replacement_type);
                format!(
                    "已安装 {project_name} {installed_version_number}，但旧文件已丢失；当前选择 {target_version_number}。需要确认{change}后才能继续安装。"
                )
            }
        } else if current.version_id.eq_ignore_ascii_case(&target.id) && !current.enabled {
            format!(
                "已安装 {project_name} {installed_version_number}，但该模组当前处于禁用状态。需要确认重新启用后才能继续安装。"
            )
        } else if is_dependency {
            let dependent = required_by
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .unwrap_or("所需模组");
            if current.version_id.eq_ignore_ascii_case(&target.id) && !current.enabled {
                format!(
                    "依赖 {project_name} {installed_version_number} 已安装但处于禁用状态。需要确认重新启用后才能继续安装。"
                )
            } else {
                format!(
                    "{dependent} 需要 {project_name} {target_version_number}，而当前已安装 {installed_version_number}。需要确认替换依赖版本后才能继续安装。"
                )
            }
        } else {
            let action = replacement_action_label(replacement_type);
            format!(
                "已安装 {project_name} {installed_version_number}，当前选择 {target_version_number}。需要确认{action}后才能继续安装。"
            )
        };
        let mut replacement = ModrinthReplacement {
            project_id: target.project_id.clone(),
            project_name,
            installed_version_id: current.version_id.clone(),
            installed_version_number,
            target_version_id: target.id.clone(),
            target_version_number,
            installed_file_name: current.actual_file_name.clone(),
            target_file_name: entry.filename.clone(),
            installed_relative_path: current.actual_relative_path.clone(),
            target_relative_path: entry.relative_path.clone(),
            installed_sha256: current.actual_sha256.clone(),
            installed_expected_sha256: Some(current.expected_sha256.clone()),
            installed_applied_sha256: Some(current.applied_sha256.clone()),
            installed_enabled: current.enabled,
            installed_status: current.status,
            target_size: file.size,
            target_sha1: file.hashes.sha1.clone(),
            target_sha512: file.hashes.sha512.clone(),
            replacement_type,
            reason,
            requires_confirmation: true,
            can_confirm,
            confirmation_token: String::new(),
            technical_details: Some(format!(
                "projectId={}; installedVersionId={}; installedPath={}; installedStatus={:?}; targetVersionId={}; targetPath={}",
                target.project_id,
                current.version_id,
                current.actual_relative_path,
                current.status,
                target.id,
                entry.relative_path
            )),
        };
        replacement.confirmation_token =
            replacement_confirmation_token(&replacement, state.options);
        replacement
    }

    fn target_occupation(
        installed: &ModrinthInstalledMods,
        project_id: &str,
        entry: &ModrinthPlanEntry,
        project_states: &[ModrinthInstalledFileState],
        allowed_unmanaged_path: Option<&str>,
    ) -> Option<(ModrinthErrorCode, String, String)> {
        let own_paths = project_states
            .iter()
            .filter(|state| state.exists)
            .map(|state| state.actual_relative_path.to_ascii_lowercase())
            .collect::<HashSet<_>>();
        let owner = format!("{MODRINTH_OWNER_PREFIX}{project_id}");
        for candidate in [
            entry.relative_path.clone(),
            format!("{}.disabled", entry.relative_path),
        ] {
            let key = candidate.to_ascii_lowercase();
            if own_paths.contains(&key) {
                continue;
            }
            if allowed_unmanaged_path.is_some_and(|allowed| allowed.eq_ignore_ascii_case(&key)) {
                continue;
            }
            if let Some(other_owner) = installed.foreign_paths.get(&key) {
                return Some((
                    ModrinthErrorCode::ForeignOwnedFile,
                    format!(
                        "目标文件 {} 已由其他来源管理，无法安全覆盖。",
                        entry.filename
                    ),
                    format!("path={key}; owner={other_owner}"),
                ));
            }
            if let Some(other_owner) = installed.record_owners.get(&key) {
                let same_modrinth_project =
                    parse_modrinth_identity(other_owner, "").is_some_and(|(other_project, _)| {
                        other_project.eq_ignore_ascii_case(project_id)
                    });
                if !same_modrinth_project && !other_owner.eq_ignore_ascii_case(&owner) {
                    return Some((
                        ModrinthErrorCode::ForeignOwnedFile,
                        format!(
                            "目标文件 {} 已由其他来源或其他模组管理，无法安全覆盖。",
                            entry.filename
                        ),
                        format!("path={key}; owner={other_owner}"),
                    ));
                }
            }
            if installed.unmanaged_paths.contains(&key)
                || (installed.actual_paths.contains(&key)
                    && !installed.record_owners.contains_key(&key))
            {
                return Some((
                    ModrinthErrorCode::UnmanagedFile,
                    format!(
                        "模组目录中已存在同名文件 {}，但它不是由 Mossbridge 安装的。为保护手动添加的文件，安装已停止。",
                        entry.filename
                    ),
                    format!("path={key}; unmanaged=true"),
                ));
            }
        }
        None
    }

    #[allow(clippy::too_many_arguments)]
    fn evaluate_target(
        &self,
        target: &ModrinthVersion,
        file: &ModrinthFile,
        entry: &ModrinthPlanEntry,
        download: &ModrinthDownload,
        is_dependency: bool,
        dependency: Option<&ModrinthDependency>,
        required_by: Option<&str>,
        state: &mut PlanState<'_>,
        plan: &mut ModrinthPlan,
    ) -> TargetDecision {
        let project_key = target.project_id.to_ascii_lowercase();
        let path_key = entry.relative_path.to_ascii_lowercase();
        if let Some(other) = state.planned_paths.get(&path_key)
            && !other.eq_ignore_ascii_case(&project_key)
        {
            let mut issue = plan_issue(
                ModrinthPlanIssueKind::Conflict,
                dependency,
                Some(&target.project_id),
                Some(&target.id),
                format!("目标文件 {} 与安装计划中的其他文件冲突。", entry.filename),
                true,
            );
            issue.code = Some(ModrinthErrorCode::InvalidPlan);
            issue.technical_details = Some(format!(
                "targetPath={}; conflictingProject={other}",
                entry.relative_path
            ));
            push_plan_issue(plan, state, issue);
            return TargetDecision::Blocked;
        }
        if let Some(other) = state.replacement_paths.get(&path_key)
            && !other.eq_ignore_ascii_case(&project_key)
        {
            let mut issue = plan_issue(
                ModrinthPlanIssueKind::Conflict,
                dependency,
                Some(&target.project_id),
                Some(&target.id),
                format!("目标文件 {} 与待替换的旧文件路径冲突。", entry.filename),
                true,
            );
            issue.code = Some(ModrinthErrorCode::InvalidPlan);
            issue.technical_details = Some(format!(
                "targetPath={}; replacementProject={other}",
                entry.relative_path
            ));
            push_plan_issue(plan, state, issue);
            return TargetDecision::Blocked;
        }

        let Some(installed) = state.installed else {
            state.planned_paths.insert(path_key, project_key);
            return TargetDecision::Download {
                entry: entry.clone(),
                download: download.clone(),
            };
        };

        let mut project_states = installed.project_states(&target.project_id).to_vec();
        if project_states.is_empty()
            && let Some(version_id) = installed.project_version(&target.project_id)
        {
            project_states.push(ModrinthInstalledFileState {
                project_id: target.project_id.clone(),
                version_id: version_id.to_string(),
                record_relative_path: entry.relative_path.clone(),
                actual_relative_path: entry.relative_path.clone(),
                actual_file_name: entry.filename.clone(),
                expected_sha256: String::new(),
                applied_sha256: String::new(),
                actual_sha256: None,
                exists: true,
                enabled: true,
                modified: false,
                duplicate: false,
                protection: FileProtection::Managed,
                status: if version_id.is_empty() {
                    ModrinthInstalledFileStatus::Corrupt
                } else {
                    ModrinthInstalledFileStatus::Healthy
                },
            });
        }

        let existing_before_occupation = project_states
            .iter()
            .filter(|current| current.exists)
            .collect::<Vec<_>>();
        if existing_before_occupation.len() == 1
            && existing_before_occupation[0]
                .version_id
                .eq_ignore_ascii_case(&target.id)
            && existing_before_occupation[0].status == ModrinthInstalledFileStatus::Healthy
        {
            state.planned_paths.insert(path_key, project_key);
            return TargetDecision::Satisfied(entry.clone());
        }

        let mut unmanaged_matches = installed
            .unmanaged_paths
            .iter()
            .filter_map(|path| {
                state
                    .unmanaged_versions
                    .get(path)
                    .filter(|version| version.project_id.eq_ignore_ascii_case(&target.project_id))
                    .map(|version| (path.clone(), version.clone()))
            })
            .collect::<Vec<_>>();
        unmanaged_matches.sort_by(|left, right| left.0.cmp(&right.0));
        if unmanaged_matches.len() > 1 {
            let message = format!(
                "检测到多个未由 Mossbridge 管理的同项目手动文件（{}），无法判断应替换哪一个，请先手动整理。",
                unmanaged_matches
                    .iter()
                    .map(|(path, _)| path.as_str())
                    .collect::<Vec<_>>()
                    .join("、")
            );
            let mut issue = plan_issue(
                ModrinthPlanIssueKind::Conflict,
                dependency,
                Some(&target.project_id),
                Some(&target.id),
                message,
                true,
            );
            issue.code = Some(ModrinthErrorCode::UnmanagedFile);
            push_plan_issue(plan, state, issue);
            state.planned_paths.insert(path_key, project_key);
            return TargetDecision::Blocked;
        }
        let unmanaged_match = unmanaged_matches.pop();
        let allowed_unmanaged_path = unmanaged_match.as_ref().map(|(path, _)| path.as_str());
        if let Some((code, message, details)) = Self::target_occupation(
            installed,
            &target.project_id,
            entry,
            &project_states,
            allowed_unmanaged_path,
        ) {
            let mut issue = plan_issue(
                ModrinthPlanIssueKind::Conflict,
                dependency,
                Some(&target.project_id),
                Some(&target.id),
                message,
                true,
            );
            issue.code = Some(code);
            issue.technical_details = Some(details);
            push_plan_issue(plan, state, issue);
            state.planned_paths.insert(path_key, project_key);
            return TargetDecision::Blocked;
        }

        if let Some((unmanaged_path, version)) = unmanaged_match {
            let file_name = unmanaged_path
                .rsplit('/')
                .next()
                .unwrap_or(unmanaged_path.as_str())
                .to_string();
            let path_key_lower = unmanaged_path.to_ascii_lowercase();
            let enabled = !file_name.to_ascii_lowercase().ends_with(".disabled");
            let exact_active_official_file = enabled
                && version.id.eq_ignore_ascii_case(&target.id)
                && installed
                    .unmanaged_sha1
                    .get(&path_key_lower)
                    .zip(file.hashes.sha1.as_deref())
                    .is_some_and(|(actual, expected)| actual.eq_ignore_ascii_case(expected));
            if exact_active_official_file {
                state.planned_paths.insert(path_key, project_key);
                return TargetDecision::Satisfied(entry.clone());
            }
            let Some(actual_sha256) = installed.unmanaged_sha256.get(&path_key_lower).cloned()
            else {
                let message = format!(
                    "检测到未由 Mossbridge 管理的同项目文件 {file_name}，但无法计算其 SHA-256，已拒绝替换。"
                );
                let mut issue = plan_issue(
                    ModrinthPlanIssueKind::Conflict,
                    dependency,
                    Some(&target.project_id),
                    Some(&target.id),
                    message,
                    true,
                );
                issue.code = Some(ModrinthErrorCode::UnmanagedFile);
                push_plan_issue(plan, state, issue);
                state.planned_paths.insert(path_key, project_key);
                return TargetDecision::Blocked;
            };
            let project_name = self.project_display_name(&target.project_id, target, state);
            let version_number = if version.version_number.trim().is_empty() {
                "未知版本".to_string()
            } else {
                version.version_number.clone()
            };
            let current = ModrinthInstalledFileState {
                project_id: target.project_id.clone(),
                version_id: version.id.clone(),
                record_relative_path: unmanaged_path.clone(),
                actual_relative_path: unmanaged_path.clone(),
                actual_file_name: file_name.clone(),
                expected_sha256: actual_sha256.clone(),
                applied_sha256: actual_sha256.clone(),
                actual_sha256: Some(actual_sha256),
                exists: true,
                enabled,
                modified: false,
                duplicate: false,
                protection: FileProtection::Managed,
                status: if enabled {
                    ModrinthInstalledFileStatus::Healthy
                } else {
                    ModrinthInstalledFileStatus::Disabled
                },
            };
            let reason = format!(
                "检测到手动添加的 {file_name}（{project_name} {version_number}）。需要确认替换该文件后才能安装 {}。",
                target.version_number
            );
            let mut replacement = self.build_replacement(
                target,
                file,
                entry,
                &current,
                is_dependency,
                required_by,
                Some(&reason),
                true,
                state,
            );
            replacement.installed_expected_sha256 = None;
            replacement.installed_applied_sha256 = None;
            replacement.confirmation_token =
                replacement_confirmation_token(&replacement, state.options);
            state
                .replacement_paths
                .insert(path_key_lower, project_key.clone());
            state.planned_paths.insert(path_key, project_key);
            plan.replacements.push(replacement);
            return TargetDecision::Download {
                entry: entry.clone(),
                download: download.clone(),
            };
        }

        let existing = project_states
            .iter()
            .filter(|current| current.exists)
            .cloned()
            .collect::<Vec<_>>();
        let missing_record = project_states
            .iter()
            .find(|current| !current.exists)
            .cloned();

        if existing.is_empty() {
            state.planned_paths.insert(path_key, project_key.clone());
            if let Some(current) = missing_record {
                let replacement = self.build_replacement(
                    target,
                    file,
                    entry,
                    &current,
                    is_dependency,
                    required_by,
                    None,
                    true,
                    state,
                );
                state.replacement_paths.insert(
                    current.actual_relative_path.to_ascii_lowercase(),
                    project_key,
                );
                plan.replacements.push(replacement.clone());
                return TargetDecision::Download {
                    entry: entry.clone(),
                    download: download.clone(),
                };
            }
            return TargetDecision::Download {
                entry: entry.clone(),
                download: download.clone(),
            };
        }

        if existing.len() > 1 {
            let current = &existing[0];
            let reason = format!(
                "检测到多个已安装的 {} 文件，无法自动判断应保留哪个文件。请先清理重复文件。",
                self.project_display_name(&target.project_id, target, state)
            );
            let replacement = self.build_replacement(
                target,
                file,
                entry,
                current,
                is_dependency,
                required_by,
                Some(&reason),
                false,
                state,
            );
            state.replacement_paths.insert(
                current.actual_relative_path.to_ascii_lowercase(),
                project_key.clone(),
            );
            plan.replacements.push(replacement);
            let mut issue = plan_issue(
                ModrinthPlanIssueKind::Conflict,
                dependency,
                Some(&target.project_id),
                Some(&target.id),
                reason,
                true,
            );
            issue.code = Some(ModrinthErrorCode::DuplicateManagedFile);
            issue.technical_details = Some(format!(
                "projectId={}; existingPaths={:?}",
                target.project_id,
                existing
                    .iter()
                    .map(|state| state.actual_relative_path.as_str())
                    .collect::<Vec<_>>()
            ));
            push_plan_issue(plan, state, issue);
            state.planned_paths.insert(path_key, project_key);
            return TargetDecision::Blocked;
        }

        let current = &existing[0];
        let exact_version = current.version_id.eq_ignore_ascii_case(&target.id);
        if exact_version && current.status == ModrinthInstalledFileStatus::Healthy {
            state.planned_paths.insert(path_key, project_key);
            return TargetDecision::Satisfied(entry.clone());
        }

        let conflict = match current.status {
            ModrinthInstalledFileStatus::Modified => Some((
                ModrinthErrorCode::ModifiedManagedFile,
                format!(
                    "已安装的 {} 文件已被修改，无法自动覆盖。请先恢复或移走该文件后再安装。",
                    self.project_display_name(&target.project_id, target, state)
                ),
            )),
            ModrinthInstalledFileStatus::Corrupt => Some((
                ModrinthErrorCode::ModifiedManagedFile,
                format!(
                    "已安装的 {} 记录或文件摘要不一致，无法自动覆盖。请先修复或移走该文件后再安装。",
                    self.project_display_name(&target.project_id, target, state)
                ),
            )),
            ModrinthInstalledFileStatus::NonRegular => Some((
                ModrinthErrorCode::NonRegularFile,
                format!(
                    "{} 对应的路径不是普通文件，无法安全替换。",
                    current.actual_file_name
                ),
            )),
            ModrinthInstalledFileStatus::Duplicate => Some((
                ModrinthErrorCode::DuplicateManagedFile,
                format!(
                    "检测到多个已安装的 {} 文件，无法自动替换。",
                    self.project_display_name(&target.project_id, target, state)
                ),
            )),
            ModrinthInstalledFileStatus::Missing => Some((
                ModrinthErrorCode::ModifiedManagedFile,
                format!(
                    "{} 的已安装状态异常，无法自动替换。",
                    current.actual_file_name
                ),
            )),
            ModrinthInstalledFileStatus::Healthy | ModrinthInstalledFileStatus::Disabled
                if current.protection == FileProtection::UserData =>
            {
                Some((
                    ModrinthErrorCode::ForeignOwnedFile,
                    format!(
                        "{} 被标记为用户保护文件，无法自动替换。",
                        current.actual_file_name
                    ),
                ))
            }
            ModrinthInstalledFileStatus::Healthy | ModrinthInstalledFileStatus::Disabled => None,
        };

        let old_key = current.actual_relative_path.to_ascii_lowercase();
        if let Some(other) = state.planned_paths.get(&old_key)
            && !other.eq_ignore_ascii_case(&project_key)
        {
            let message = format!(
                "{} 的旧文件路径与另一个模组的目标文件冲突，无法安全替换。",
                current.actual_file_name
            );
            let mut issue = plan_issue(
                ModrinthPlanIssueKind::Conflict,
                dependency,
                Some(&target.project_id),
                Some(&target.id),
                message,
                true,
            );
            issue.code = Some(ModrinthErrorCode::InvalidPlan);
            issue.technical_details = Some(format!(
                "installedPath={}; conflictingProject={other}",
                current.actual_relative_path
            ));
            push_plan_issue(plan, state, issue);
            state.planned_paths.insert(path_key, project_key);
            return TargetDecision::Blocked;
        }

        let replacement = self.build_replacement(
            target,
            file,
            entry,
            current,
            is_dependency,
            required_by,
            conflict.as_ref().map(|(_, message)| message.as_str()),
            conflict.is_none(),
            state,
        );
        let old_key = current.actual_relative_path.to_ascii_lowercase();
        state
            .replacement_paths
            .insert(old_key.clone(), project_key.clone());
        state.planned_paths.insert(path_key, project_key);
        plan.replacements.push(replacement.clone());
        if let Some((code, message)) = conflict {
            let mut issue = plan_issue(
                ModrinthPlanIssueKind::Conflict,
                dependency,
                Some(&target.project_id),
                Some(&target.id),
                message,
                true,
            );
            issue.code = Some(code);
            issue.technical_details = replacement.technical_details.clone();
            push_plan_issue(plan, state, issue);
            return TargetDecision::Blocked;
        }
        TargetDecision::Download {
            entry: entry.clone(),
            download: download.clone(),
        }
    }

    fn resolve_dependency(
        &self,
        dependency: &ModrinthDependency,
        state: &mut PlanState<'_>,
    ) -> ModrinthResult<ResolvedDependency> {
        let (version, pinned) = if let Some(version_id) = nonempty(dependency.version_id.as_deref())
        {
            let version = self.cached_version(version_id, state)?;
            if let Some(project_id) = nonempty(dependency.project_id.as_deref())
                && !project_id.eq_ignore_ascii_case(&version.project_id)
            {
                return Err(ModrinthError::new(
                    TaskErrorCode::InvalidPlan,
                    format!(
                        "dependency {version_id} belongs to project {} but declared project {project_id}",
                        version.project_id
                    ),
                ));
            }
            if let Some(reason) =
                incompatibility(&version, &state.options.game_version, &state.options.loader)
            {
                return Err(ModrinthError::new(
                    TaskErrorCode::InvalidPlan,
                    format!(
                        "pinned dependency {} is incompatible: {reason}",
                        version.version_number
                    ),
                ));
            }
            (version, true)
        } else if let Some(project_id) = nonempty(dependency.project_id.as_deref()) {
            if let Some(override_version_id) = version_override_for(state.options, project_id) {
                let version = self.cached_version(override_version_id, state)?;
                if !version.project_id.eq_ignore_ascii_case(project_id) {
                    return Err(ModrinthError::new(
                        TaskErrorCode::InvalidPlan,
                        format!(
                            "dependency override {override_version_id} belongs to project {} instead of {project_id}",
                            version.project_id
                        ),
                    ));
                }
                if let Some(reason) =
                    incompatibility(&version, &state.options.game_version, &state.options.loader)
                {
                    return Err(ModrinthError::new(
                        TaskErrorCode::InvalidPlan,
                        format!(
                            "dependency override {} is incompatible: {reason}",
                            version.version_number
                        ),
                    ));
                }
                if !state
                    .options
                    .release_policy
                    .accepts(crate::mod_recommendation::effective_channel(&version))
                {
                    return Err(ModrinthError::new(
                        TaskErrorCode::InvalidPlan,
                        format!(
                            "dependency override {} is {:?} and rejected by the active release channel policy",
                            version.version_number, version.version_type
                        ),
                    ));
                }
                (version, false)
            } else {
                let filter = ModrinthVersionFilter {
                    game_versions: vec![state.options.game_version.clone()],
                    loaders: vec![state.options.loader.clone()],
                };
                let versions = self.cached_project_versions(project_id, &filter, state)?;
                let selected = select_version(
                    &versions,
                    &state.options.game_version,
                    &state.options.loader,
                    state.options.release_policy,
                )?;
                if !selected.version.project_id.eq_ignore_ascii_case(project_id) {
                    return Err(ModrinthError::new(
                        TaskErrorCode::InvalidPlan,
                        format!(
                            "Modrinth returned version {} for project {} instead of {project_id}",
                            selected.version.id, selected.version.project_id
                        ),
                    ));
                }
                (selected.version, false)
            }
        } else {
            return Err(ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                "dependency declares neither a version id nor a project id",
            ));
        };

        let file = primary_file(&version).cloned().ok_or_else(|| {
            ModrinthError::new(
                TaskErrorCode::NotFound,
                format!(
                    "version {} of project {} has no downloadable file",
                    version.version_number, version.project_id
                ),
            )
        })?;
        Ok(ResolvedDependency {
            version,
            file,
            pinned,
        })
    }

    fn plan_dependencies(
        &self,
        version: &ModrinthVersion,
        depth: usize,
        path: &mut Vec<String>,
        state: &mut PlanState<'_>,
        plan: &mut ModrinthPlan,
    ) {
        if state.restart_pin.is_some() {
            return;
        }
        if depth >= state.options.max_depth {
            if version
                .dependencies
                .iter()
                .any(|dependency| dependency.dependency_type == ModrinthDependencyType::Required)
            {
                push_plan_issue(
                    plan,
                    state,
                    plan_issue(
                        ModrinthPlanIssueKind::ResourceLimit,
                        None,
                        Some(&version.project_id),
                        Some(&version.id),
                        format!(
                            "dependency depth limit {} reached at version {}",
                            state.options.max_depth, version.version_number
                        ),
                        true,
                    ),
                );
            }
            return;
        }

        for dependency in &version.dependencies {
            match dependency.dependency_type {
                ModrinthDependencyType::Required => {
                    let retained = dependency
                        .version_id
                        .as_ref()
                        .and_then(|pin| {
                            state
                                .options
                                .retained_pins
                                .get(&(version.id.clone(), pin.clone()))
                        })
                        .map(|id| ModrinthDependency {
                            version_id: Some(id.clone()),
                            ..dependency.clone()
                        });
                    self.plan_required_dependency(
                        retained.as_ref().unwrap_or(dependency),
                        version,
                        depth + 1,
                        path,
                        state,
                        plan,
                    );
                }
                ModrinthDependencyType::Optional => {
                    self.plan_optional_dependency(dependency, depth + 1, state, plan);
                }
                ModrinthDependencyType::Embedded => {
                    self.plan_embedded_dependency(dependency, depth + 1, state, plan);
                }
                ModrinthDependencyType::Incompatible => {
                    state
                        .incompatibilities
                        .push((version.clone(), dependency.clone()));
                }
                ModrinthDependencyType::Unknown => {
                    push_plan_issue(
                        plan,
                        state,
                        plan_issue(
                            ModrinthPlanIssueKind::Unresolved,
                            Some(dependency),
                            dependency.project_id.as_deref(),
                            dependency.version_id.as_deref(),
                            format!(
                                "version {} of {} has a dependency with an unknown type",
                                version.version_number, version.project_id
                            ),
                            true,
                        ),
                    );
                }
            }
            if state.restart_pin.is_some() {
                return;
            }
        }
    }

    fn plan_required_dependency(
        &self,
        dependency: &ModrinthDependency,
        required_by: &ModrinthVersion,
        depth: usize,
        path: &mut Vec<String>,
        state: &mut PlanState<'_>,
        plan: &mut ModrinthPlan,
    ) {
        if state.restart_pin.is_some() {
            return;
        }
        if let Some(project_id) = nonempty(dependency.project_id.as_deref()) {
            let project_key = project_id.to_ascii_lowercase();
            if let Some(existing) = state.resolved.get(&project_key).cloned() {
                if let Some(version_id) = nonempty(dependency.version_id.as_deref()) {
                    if !existing.eq_ignore_ascii_case(version_id) {
                        if state.pinned_projects.contains(&project_key) {
                            push_plan_issue(
                                plan,
                                state,
                                plan_issue(
                                    ModrinthPlanIssueKind::Conflict,
                                    Some(dependency),
                                    Some(project_id),
                                    Some(version_id),
                                    format!(
                                        "project {project_id} is required at both {existing} and {version_id}"
                                    ),
                                    true,
                                ),
                            );
                        } else {
                            state.restart_pin = Some(PlanRestart {
                                project_id: project_key.clone(),
                                version_id: version_id.to_string(),
                            });
                        }
                        return;
                    }
                    state.pinned_projects.insert(project_key.clone());
                }
                if path
                    .iter()
                    .any(|ancestor| ancestor.eq_ignore_ascii_case(&project_key))
                {
                    push_plan_issue(
                        plan,
                        state,
                        plan_issue(
                            ModrinthPlanIssueKind::Cycle,
                            Some(dependency),
                            Some(project_id),
                            Some(existing.as_str()),
                            format!("dependency cycle detected at project {project_id}"),
                            false,
                        ),
                    );
                }
                return;
            }
            if dependency.version_id.is_none()
                && version_override_for(state.options, project_id).is_none()
                && let Some(installed) = state.installed
            {
                let existing = installed
                    .project_states(project_id)
                    .iter()
                    .filter(|current| current.exists)
                    .collect::<Vec<_>>();
                if existing.len() == 1
                    && existing[0].status == ModrinthInstalledFileStatus::Healthy
                    && let Ok(installed_version) =
                        self.cached_version(&existing[0].version_id, state)
                    && incompatibility(
                        &installed_version,
                        &state.options.game_version,
                        &state.options.loader,
                    )
                    .is_none()
                    && let Some(file) = primary_file(&installed_version)
                    && let Ok((entry, _)) = prepare_plan_entry(&installed_version, file, depth)
                {
                    let planned_key = entry.relative_path.to_ascii_lowercase();
                    if let Some(other) = state.planned_paths.get(&planned_key)
                        && !other.eq_ignore_ascii_case(&project_key)
                    {
                        let mut issue = plan_issue(
                            ModrinthPlanIssueKind::Conflict,
                            Some(dependency),
                            Some(project_id),
                            Some(&installed_version.id),
                            format!("依赖文件 {} 与安装计划中的其他文件冲突。", entry.filename),
                            true,
                        );
                        issue.code = Some(ModrinthErrorCode::InvalidPlan);
                        issue.technical_details = Some(format!(
                            "path={}; conflictingProject={other}",
                            entry.relative_path
                        ));
                        push_plan_issue(plan, state, issue);
                        return;
                    }
                    state.planned_paths.insert(planned_key, project_key.clone());
                    state
                        .resolved
                        .insert(project_key.clone(), installed_version.id.clone());
                    state.entry_count = state.entry_count.saturating_add(1);
                    plan.satisfied.push(entry);
                    path.push(project_key);
                    self.plan_dependencies(&installed_version, depth, path, state, plan);
                    path.pop();
                    return;
                }
            }
        }
        let resolved = match self.resolve_dependency(dependency, state) {
            Ok(resolved) => resolved,
            Err(error) => {
                let issue = plan_issue_from_error(
                    error,
                    Some(dependency),
                    dependency.project_id.as_deref(),
                    dependency.version_id.as_deref(),
                    true,
                );
                push_plan_issue(plan, state, issue);
                return;
            }
        };

        let project_key = resolved.version.project_id.to_ascii_lowercase();
        let version_id = resolved.version.id.clone();
        if path
            .iter()
            .any(|ancestor| ancestor.eq_ignore_ascii_case(&project_key))
        {
            push_plan_issue(
                plan,
                state,
                plan_issue(
                    ModrinthPlanIssueKind::Cycle,
                    Some(dependency),
                    Some(&resolved.version.project_id),
                    Some(&version_id),
                    format!(
                        "dependency cycle detected at project {} version {}",
                        resolved.version.project_id, resolved.version.version_number
                    ),
                    false,
                ),
            );
        }

        if let Some(existing) = state.resolved.get(&project_key).cloned() {
            if existing.eq_ignore_ascii_case(&version_id) {
                if resolved.pinned {
                    state.pinned_projects.insert(project_key);
                }
                return;
            }
            if resolved.pinned {
                if state.pinned_projects.contains(&project_key) {
                    push_plan_issue(
                        plan,
                        state,
                        plan_issue(
                            ModrinthPlanIssueKind::Conflict,
                            Some(dependency),
                            Some(&resolved.version.project_id),
                            Some(&version_id),
                            format!(
                                "project {} is required at both {} and {}",
                                resolved.version.project_id, existing, version_id
                            ),
                            true,
                        ),
                    );
                } else {
                    state.restart_pin = Some(PlanRestart {
                        project_id: project_key.clone(),
                        version_id: version_id.clone(),
                    });
                }
            }
            return;
        }
        if resolved.pinned {
            state.pinned_projects.insert(project_key.clone());
        }

        let (entry, download) = match prepare_plan_entry(&resolved.version, &resolved.file, depth) {
            Ok(value) => value,
            Err(error) => {
                let issue = plan_issue_from_error(
                    error,
                    Some(dependency),
                    Some(&resolved.version.project_id),
                    Some(&version_id),
                    true,
                );
                push_plan_issue(plan, state, issue);
                return;
            }
        };

        let decision = self.evaluate_target(
            &resolved.version,
            &resolved.file,
            &entry,
            &download,
            true,
            Some(dependency),
            Some(required_by.name.as_str()),
            state,
            plan,
        );
        match decision {
            TargetDecision::Satisfied(entry) => {
                state.entry_count = state.entry_count.saturating_add(1);
                state
                    .resolved
                    .insert(project_key.clone(), version_id.clone());
                plan.satisfied.push(entry);
                path.push(project_key);
                self.plan_dependencies(&resolved.version, depth, path, state, plan);
                path.pop();
            }
            TargetDecision::Download {
                entry, download, ..
            } => {
                if state.entry_count >= state.options.max_entries {
                    push_plan_issue(
                        plan,
                        state,
                        plan_issue(
                            ModrinthPlanIssueKind::ResourceLimit,
                            Some(dependency),
                            Some(&resolved.version.project_id),
                            Some(&version_id),
                            format!(
                                "dependency entry limit {} reached before installing {} version {}",
                                state.options.max_entries,
                                resolved.version.name,
                                resolved.version.version_number
                            ),
                            true,
                        ),
                    );
                    return;
                }
                state.entry_count = state.entry_count.saturating_add(1);
                state
                    .resolved
                    .insert(project_key.clone(), version_id.clone());
                plan.total_bytes = plan.total_bytes.saturating_add(entry.file.size);
                plan.download_items.push(download);
                plan.required.push(entry);
                path.push(project_key);
                self.plan_dependencies(&resolved.version, depth, path, state, plan);
                path.pop();
            }
            TargetDecision::Blocked => {
                state
                    .resolved
                    .insert(project_key.clone(), version_id.clone());
            }
        }
    }

    fn evaluate_incompatible_dependencies(
        &self,
        state: &mut PlanState<'_>,
        plan: &mut ModrinthPlan,
    ) {
        let declarations = std::mem::take(&mut state.incompatibilities);
        for (provider, dependency) in declarations {
            let declared_project = nonempty(dependency.project_id.as_deref());
            let declared_version = nonempty(dependency.version_id.as_deref());
            if declared_project.is_none() && declared_version.is_none() {
                continue;
            }

            let mut matched = None;
            for (project_key, version_id) in &state.resolved {
                let project_matches = declared_project
                    .is_none_or(|project| project.eq_ignore_ascii_case(project_key));
                let version_matches =
                    declared_version.is_none_or(|version| version.eq_ignore_ascii_case(version_id));
                if project_matches && version_matches {
                    matched = Some((project_key.clone(), version_id.clone(), "planned"));
                    break;
                }
            }
            if matched.is_none()
                && let Some(installed) = state.installed
            {
                'installed: for (project_key, states) in &installed.states {
                    if state.resolved.contains_key(project_key) {
                        continue;
                    }
                    if declared_project
                        .is_some_and(|project| !project.eq_ignore_ascii_case(project_key))
                    {
                        continue;
                    }
                    for current in states {
                        if !current.exists || !current.enabled {
                            continue;
                        }
                        if declared_version
                            .is_none_or(|version| version.eq_ignore_ascii_case(&current.version_id))
                        {
                            matched = Some((
                                current.project_id.clone(),
                                current.version_id.clone(),
                                "installed",
                            ));
                            break 'installed;
                        }
                    }
                }
            }

            let Some((matched_project, matched_version_id, source)) = matched else {
                continue;
            };
            let matched_project = declared_project
                .map(str::to_string)
                .or_else(|| {
                    state
                        .version_cache
                        .values()
                        .find(|version| version.id.eq_ignore_ascii_case(&matched_version_id))
                        .map(|version| version.project_id.clone())
                })
                .unwrap_or(matched_project);
            let provider_name =
                nonempty(Some(provider.name.as_str())).unwrap_or(provider.project_id.as_str());
            let provider_version =
                nonempty(Some(provider.version_number.as_str())).unwrap_or(provider.id.as_str());
            let matched_number = state
                .version_cache
                .values()
                .find(|version| version.id.eq_ignore_ascii_case(&matched_version_id))
                .and_then(|version| nonempty(Some(version.version_number.as_str())));
            let matched_label = matched_number
                .map(|number| format!("{matched_project} {number}（{}）", matched_version_id))
                .unwrap_or_else(|| format!("{matched_project} {matched_version_id}"));
            let source_label = if source == "planned" {
                "安装后将存在"
            } else {
                "当前已启用"
            };
            let message = format!(
                "“{provider_name} {provider_version}”声明与{source_label}的 {matched_label} 不兼容。"
            );
            let mut issue = plan_issue(
                ModrinthPlanIssueKind::Incompatible,
                Some(&dependency),
                Some(&matched_project),
                Some(&matched_version_id),
                message,
                true,
            );
            issue.technical_details = Some(format!(
                "provider={}@{}; matched={}@{}; source={source}",
                provider.project_id, provider.id, matched_project, matched_version_id
            ));
            push_plan_issue(plan, state, issue);
        }
    }

    fn plan_optional_dependency(
        &self,
        dependency: &ModrinthDependency,
        depth: usize,
        state: &mut PlanState<'_>,
        plan: &mut ModrinthPlan,
    ) {
        if state.restart_pin.is_some() {
            return;
        }
        if let Some(project_id) = nonempty(dependency.project_id.as_deref())
            && state
                .resolved
                .contains_key(&project_id.to_ascii_lowercase())
        {
            return;
        }
        let resolved = match self.resolve_dependency(dependency, state) {
            Ok(resolved) => resolved,
            Err(error) => {
                let issue = plan_issue_from_error(
                    error,
                    Some(dependency),
                    dependency.project_id.as_deref(),
                    dependency.version_id.as_deref(),
                    false,
                );
                push_plan_issue(plan, state, issue);
                return;
            }
        };
        let project_key = resolved.version.project_id.to_ascii_lowercase();
        if state
            .resolved
            .get(&project_key)
            .is_some_and(|version| version.eq_ignore_ascii_case(&resolved.version.id))
        {
            return;
        }
        if state.entry_count >= state.options.max_entries {
            push_plan_issue(
                plan,
                state,
                plan_issue(
                    ModrinthPlanIssueKind::ResourceLimit,
                    Some(dependency),
                    Some(&resolved.version.project_id),
                    Some(&resolved.version.id),
                    format!(
                        "dependency entry limit {} reached while listing optional dependency {}",
                        state.options.max_entries, resolved.version.project_id
                    ),
                    false,
                ),
            );
            return;
        }
        match prepare_plan_entry(&resolved.version, &resolved.file, depth) {
            Ok((entry, _)) => {
                if state
                    .planned_paths
                    .get(&entry.relative_path.to_ascii_lowercase())
                    .is_some_and(|other| !other.eq_ignore_ascii_case(&project_key))
                {
                    push_plan_issue(
                        plan,
                        state,
                        plan_issue(
                            ModrinthPlanIssueKind::Conflict,
                            Some(dependency),
                            Some(&resolved.version.project_id),
                            Some(&resolved.version.id),
                            format!(
                                "optional dependency file {} collides with a required file",
                                entry.relative_path
                            ),
                            false,
                        ),
                    );
                    return;
                }
                state.entry_count = state.entry_count.saturating_add(1);
                plan.optional.push(entry);
            }
            Err(error) => {
                let issue = plan_issue_from_error(
                    error,
                    Some(dependency),
                    Some(&resolved.version.project_id),
                    Some(&resolved.version.id),
                    false,
                );
                push_plan_issue(plan, state, issue);
            }
        }
    }

    fn plan_embedded_dependency(
        &self,
        dependency: &ModrinthDependency,
        depth: usize,
        state: &mut PlanState<'_>,
        plan: &mut ModrinthPlan,
    ) {
        if state.restart_pin.is_some() {
            return;
        }
        if let Some(project_id) = nonempty(dependency.project_id.as_deref())
            && state
                .resolved
                .contains_key(&project_id.to_ascii_lowercase())
        {
            return;
        }
        let resolved = match self.resolve_dependency(dependency, state) {
            Ok(resolved) => resolved,
            Err(error) => {
                let issue = plan_issue_from_error(
                    error,
                    Some(dependency),
                    dependency.project_id.as_deref(),
                    dependency.version_id.as_deref(),
                    false,
                );
                push_plan_issue(plan, state, issue);
                return;
            }
        };
        let project_key = resolved.version.project_id.to_ascii_lowercase();
        let already_resolved = state
            .resolved
            .get(&project_key)
            .is_some_and(|version| version.eq_ignore_ascii_case(&resolved.version.id));
        if state.entry_count >= state.options.max_entries {
            return;
        }
        match prepare_plan_entry(&resolved.version, &resolved.file, depth) {
            Ok((entry, _)) => {
                state.entry_count = state.entry_count.saturating_add(1);
                if already_resolved {
                    plan.satisfied.push(entry);
                } else {
                    state
                        .resolved
                        .insert(project_key, resolved.version.id.clone());
                    plan.embedded.push(entry);
                }
            }
            Err(error) => {
                let issue = plan_issue_from_error(
                    error,
                    Some(dependency),
                    Some(&resolved.version.project_id),
                    Some(&resolved.version.id),
                    false,
                );
                push_plan_issue(plan, state, issue);
            }
        }
    }

    pub fn authorize_install(
        plan: &ModrinthPlan,
        authorization: &ModrinthInstallAuthorization,
    ) -> Result<(), ModrinthInstallError> {
        if let Some(issue) = plan.blocking_issues().next() {
            let code = issue.code.unwrap_or_else(|| default_issue_code(issue.kind));
            let mut error = ModrinthInstallError::new(
                code,
                friendly_issue_message(issue),
                issue
                    .technical_details
                    .clone()
                    .or_else(|| Some(issue.message.clone())),
                Some(plan),
            );
            error.rejected_replacements = plan
                .replacements
                .iter()
                .filter(|replacement| !replacement.can_confirm)
                .cloned()
                .collect::<Vec<_>>()
                .into_boxed_slice();
            return Err(error);
        }

        if plan.plan_token.is_empty() {
            return Err(ModrinthInstallError::new(
                ModrinthErrorCode::ReplacementConfirmationStale,
                "安装计划缺少有效校验令牌，请重新生成安装计划后再安装。",
                Some("plan token is empty".to_string()),
                Some(plan),
            ));
        }

        if plan.replacements.is_empty() {
            if !authorization.replacement_confirmations.is_empty() {
                return Err(ModrinthInstallError::new(
                    ModrinthErrorCode::ReplacementConfirmationStale,
                    "安装计划已发生变化，请重新生成安装计划后再确认。",
                    Some("confirmations were provided for a plan without replacements".to_string()),
                    Some(plan),
                ));
            }
            if authorization
                .plan_token
                .as_deref()
                .is_some_and(|token| token != plan.plan_token)
            {
                return Err(ModrinthInstallError::new(
                    ModrinthErrorCode::ReplacementConfirmationStale,
                    "确认后安装状态已发生变化，请重新生成安装计划并确认。",
                    Some("plan token mismatch".to_string()),
                    Some(plan),
                ));
            }
            return Ok(());
        }

        let unconfirmed_all = || {
            let mut error = ModrinthInstallError::new(
                ModrinthErrorCode::ReplacementConfirmationRequired,
                required_confirmation_message(&plan.replacements),
                Some("install requires explicit replacement confirmations".to_string()),
                Some(plan),
            );
            error.unconfirmed_replacements = plan.replacements.clone().into_boxed_slice();
            error
        };
        let Some(plan_token) = authorization.plan_token.as_deref() else {
            if authorization.replacement_confirmations.is_empty() {
                return Err(unconfirmed_all());
            }
            return Err(ModrinthInstallError::new(
                ModrinthErrorCode::ReplacementConfirmationStale,
                "缺少安装计划校验信息，请重新生成安装计划并逐项确认。",
                Some("plan token is missing".to_string()),
                Some(plan),
            ));
        };
        if plan.plan_token.is_empty() || plan_token != plan.plan_token {
            return Err(ModrinthInstallError::new(
                ModrinthErrorCode::ReplacementConfirmationStale,
                "确认后安装状态已发生变化，请重新生成安装计划并确认。",
                Some("plan token mismatch".to_string()),
                Some(plan),
            ));
        }

        let mut provided = BTreeMap::new();
        for confirmation in &authorization.replacement_confirmations {
            let key = replacement_key(
                &confirmation.project_id,
                &confirmation.installed_version_id,
                &confirmation.target_version_id,
            );
            if provided.insert(key, confirmation).is_some() {
                return Err(ModrinthInstallError::new(
                    ModrinthErrorCode::ReplacementConfirmationStale,
                    "确认信息包含重复项目，请重新生成安装计划并逐项确认。",
                    Some("duplicate replacement confirmation".to_string()),
                    Some(plan),
                ));
            }
        }

        let mut unconfirmed = Vec::new();
        let mut rejected = Vec::new();
        for replacement in &plan.replacements {
            let key = replacement_key(
                &replacement.project_id,
                &replacement.installed_version_id,
                &replacement.target_version_id,
            );
            match provided.remove(&key) {
                Some(confirmation) if confirmation == &replacement.confirmation() => {}
                Some(_) => rejected.push(replacement.clone()),
                None => unconfirmed.push(replacement.clone()),
            }
        }
        if !provided.is_empty() {
            rejected.extend(plan.replacements.iter().cloned());
        }
        if !rejected.is_empty() {
            let mut error = ModrinthInstallError::new(
                ModrinthErrorCode::ReplacementConfirmationStale,
                "确认信息已过期或与实际文件状态不一致，请重新生成安装计划并确认。",
                Some("replacement confirmation does not match the current plan".to_string()),
                Some(plan),
            );
            error.rejected_replacements = rejected.into_boxed_slice();
            return Err(error);
        }
        if !unconfirmed.is_empty() {
            let mut error = unconfirmed_all();
            error.message = required_confirmation_message(&unconfirmed);
            error.unconfirmed_replacements = unconfirmed.into_boxed_slice();
            return Err(error);
        }
        Ok(())
    }

    pub fn install_authorized<F>(
        &self,
        game_root: &Path,
        plan: &ModrinthPlan,
        authorization: &ModrinthInstallAuthorization,
        cancel: &CancelToken,
        progress: F,
    ) -> Result<ModrinthInstallReport, ModrinthInstallError>
    where
        F: FnMut(ModrinthInstallProgress),
    {
        Self::authorize_install(plan, authorization)?;
        self.install_impl(game_root, plan, cancel, progress)
            .map_err(|error| ModrinthInstallError::from_modrinth(&error, Some(plan)))
    }

    pub fn install<F>(
        &self,
        game_root: &Path,
        plan: &ModrinthPlan,
        cancel: &CancelToken,
        progress: F,
    ) -> ModrinthResult<ModrinthInstallReport>
    where
        F: FnMut(ModrinthInstallProgress),
    {
        if plan.requires_confirmation || !plan.replacements.is_empty() {
            return Err(ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                "Modrinth replacement requires explicit confirmation",
            )
            .with_user_message(
                ModrinthErrorCode::ReplacementConfirmationRequired,
                required_confirmation_message(&plan.replacements),
            ));
        }
        self.install_impl(game_root, plan, cancel, progress)
    }

    fn install_impl<F>(
        &self,
        game_root: &Path,
        plan: &ModrinthPlan,
        cancel: &CancelToken,
        mut progress: F,
    ) -> ModrinthResult<ModrinthInstallReport>
    where
        F: FnMut(ModrinthInstallProgress),
    {
        ensure_not_cancelled(cancel)?;
        if plan.plan_token.is_empty() {
            return Err(ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                "安装计划缺少有效校验令牌，请重新生成安装计划后再安装。",
            )
            .with_user_message(
                ModrinthErrorCode::ReplacementConfirmationStale,
                "安装计划缺少有效校验令牌，请重新生成安装计划后再安装。",
            ));
        }
        recover_pending_transactions(game_root)?;
        let files = validate_install_downloads(game_root, plan)?;
        let skipped = install_skips(plan);
        if files.is_empty() {
            if !plan.replacements.is_empty() {
                return Err(ModrinthError::new(
                    TaskErrorCode::InvalidPlan,
                    "Modrinth plan contains replacements without downloadable target files",
                ));
            }
            let store = ManagedFileStore::load(game_root).map_err(|error| {
                ModrinthError::new(
                    TaskErrorCode::Io,
                    format!("load managed file store: {error:#}"),
                )
            })?;
            let (rescan, rescan_error) = scan_after_install(game_root);
            return Ok(ModrinthInstallReport {
                installed: Vec::new(),
                skipped,
                conflicts: plan.conflicts.clone(),
                bytes: 0,
                ownership_revision: store.revision,
                replaced: plan.replacements.clone(),
                removed_files: Vec::new(),
                rescan,
                rescan_error,
                compatibility: None,
            });
        }

        let store = ManagedFileStore::load(game_root).map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Io,
                format!("load managed file store: {error:#}"),
            )
        })?;
        validate_replacement_snapshots(game_root, &store, plan, cancel)?;
        for file in &files {
            check_install_destination(game_root, &store, plan, file, cancel)?;
        }

        let staging = StagingDirectory::create(game_root)?;
        let total_bytes = plan.total_bytes;
        let total_files = files.len();
        let mut completed_bytes = 0_u64;
        let mut downloads = Vec::with_capacity(files.len());

        for (index, file) in files.iter().enumerate() {
            ensure_not_cancelled(cancel)?;
            progress(ModrinthInstallProgress {
                phase: ModrinthInstallPhase::Download,
                completed_files: index,
                total_files,
                completed_bytes,
                total_bytes,
                current_file: Some(file.download.relative_path.clone()),
                message: format!(
                    "downloading {} ({}/{})",
                    file.download.relative_path,
                    index + 1,
                    total_files
                ),
            });

            let mut item = DownloadItem::new(
                staging.root(),
                &file.download.relative_path,
                DownloadResourceKind::PackFile,
            )
            .with_size(file.download.size)
            .with_retries(2)
            .with_source(
                DownloadSource::new(&file.download.url, DownloadSourceKind::Official)
                    .with_origin(origin_of(&file.download.url)?),
            );
            if let Some(sha512) = file.download.sha512.as_deref() {
                item = item.with_sha512(sha512);
            } else if let Some(sha1) = file.download.sha1.as_deref() {
                item = item.with_sha1(sha1);
            }

            let completed_before = completed_bytes;
            let report = download::download(&self.client, &item, cancel, |update| {
                progress(ModrinthInstallProgress {
                    phase: ModrinthInstallPhase::Download,
                    completed_files: index,
                    total_files,
                    completed_bytes: completed_before.saturating_add(update.completed_bytes),
                    total_bytes,
                    current_file: Some(file.download.relative_path.clone()),
                    message: format!(
                        "downloading {}: {}/{} bytes",
                        file.download.relative_path, update.completed_bytes, update.total_bytes
                    ),
                });
            })
            .map_err(|error| download_error(&file.download.relative_path, error))?;
            ensure_not_cancelled(cancel)?;

            let staged_path = staging.path_for(&file.download.relative_path)?;
            let applied_sha256 = download::hash_file_sha256_with_cancel(&staged_path, cancel)
                .map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::Io,
                        format!(
                            "verify staged download {}: {error:#}",
                            staged_path.display()
                        ),
                    )
                })?;
            if !applied_sha256.eq_ignore_ascii_case(&report.sha256) {
                return Err(ModrinthError::new(
                    TaskErrorCode::HashMismatch,
                    format!(
                        "staged download {} changed after verification",
                        file.download.relative_path
                    ),
                ));
            }
            completed_bytes = completed_bytes.saturating_add(report.bytes);
            downloads.push((file.clone(), report, applied_sha256));
        }

        ensure_not_cancelled(cancel)?;
        let mut transaction =
            FileTransaction::new(game_root, "modrinth-install").map_err(|error| {
                ModrinthError::new(
                    TaskErrorCode::Io,
                    format!("create installation transaction: {error:#}"),
                )
            })?;
        let mut current_store = ManagedFileStore::load(game_root).map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Io,
                format!("reload managed file store: {error:#}"),
            )
        })?;
        validate_replacement_snapshots(game_root, &current_store, plan, cancel)?;
        for file in &files {
            check_install_destination(game_root, &current_store, plan, file, cancel)?;
        }

        ensure_not_cancelled(cancel)?;
        let compatibility_preview =
            preview_install_compatibility(game_root, &staging, plan, &files, cancel)?;
        if let Some(error) = compatibility_gate_error(&compatibility_preview) {
            return Err(error);
        }
        if !plan.compatibility_fingerprint.is_empty() {
            let actual_fingerprint = compatibility_fingerprint(&compatibility_preview);
            if actual_fingerprint != plan.compatibility_fingerprint {
                let message =
                    "安装前重新计算的兼容性指纹与计划不一致，请重新生成安装计划并确认后再安装。";
                return Err(ModrinthError::new(TaskErrorCode::InvalidPlan, message)
                    .with_user_message(ModrinthErrorCode::ReplacementConfirmationStale, message));
            }
        }
        ensure_not_cancelled(cancel)?;
        validate_replacement_snapshots(game_root, &current_store, plan, cancel)?;
        for file in &files {
            check_install_destination(game_root, &current_store, plan, file, cancel)?;
        }
        ensure_not_cancelled(cancel)?;
        progress(ModrinthInstallProgress {
            phase: ModrinthInstallPhase::Commit,
            completed_files: total_files,
            total_files,
            completed_bytes,
            total_bytes,
            current_file: None,
            message: "committing Modrinth installation".to_string(),
        });

        let target_keys = files
            .iter()
            .map(|file| file.download.relative_path.to_ascii_lowercase())
            .collect::<HashSet<_>>();
        let mut prepared_paths = HashSet::<String>::new();
        let mut removed_files = Vec::new();
        for replacement in &plan.replacements {
            ensure_not_cancelled(cancel)?;
            let Some(expected_sha256) = replacement.installed_sha256.as_deref() else {
                continue;
            };
            let old_key = replacement.installed_relative_path.to_ascii_lowercase();
            if !prepared_paths.insert(old_key.clone()) {
                continue;
            }
            let old_destination =
                paths::safe_destination(game_root, &replacement.installed_relative_path).map_err(
                    |error| {
                        ModrinthError::new(
                            TaskErrorCode::Security,
                            format!(
                                "resolve replaced Modrinth path {}: {error:#}",
                                replacement.installed_relative_path
                            ),
                        )
                    },
                )?;
            transaction
                .prepare_path_verified(
                    &old_destination,
                    ExpectedPath::FileSha256(expected_sha256.to_string()),
                )
                .map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::InvalidPlan,
                        format!(
                            "prepare replaced Modrinth path {}: {error:#}",
                            replacement.installed_relative_path
                        ),
                    )
                    .with_user_message(
                        ModrinthErrorCode::ReplacementConfirmationStale,
                        format!(
                            "{} 的文件在确认后发生变化，请重新生成安装计划并确认。",
                            replacement.installed_file_name
                        ),
                    )
                })?;
            if !target_keys.contains(&old_key) {
                removed_files.push(replacement.installed_relative_path.clone());
            }
        }

        let mut installed = Vec::with_capacity(downloads.len());
        for (file, _, applied_sha256) in &downloads {
            ensure_not_cancelled(cancel)?;
            let staged_path = staging.path_for(&file.download.relative_path)?;
            let destination = paths::safe_destination(game_root, &file.download.relative_path)
                .map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::Security,
                        format!("resolve Modrinth destination: {error:#}"),
                    )
                })?;
            let target_key = file.download.relative_path.to_ascii_lowercase();
            if prepared_paths.insert(target_key) {
                transaction
                    .prepare_path_verified(&destination, ExpectedPath::Absent)
                    .map_err(|error| {
                        ModrinthError::new(
                            TaskErrorCode::InvalidPlan,
                            format!(
                                "prepare transaction target {}: {error:#}",
                                destination.display()
                            ),
                        )
                        .with_user_message(
                            ModrinthErrorCode::ReplacementConfirmationStale,
                            format!(
                                "{} 的目标位置在确认后发生变化，请重新生成安装计划并确认。",
                                file.download.filename
                            ),
                        )
                    })?;
            }
            fs::copy(&staged_path, &destination)
                .with_context(|| {
                    format!(
                        "copy staged Modrinth file {} to {}",
                        staged_path.display(),
                        destination.display()
                    )
                })
                .map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::Io,
                        format!("install {}: {error:#}", file.download.relative_path),
                    )
                })?;
            OpenOptions::new()
                .read(true)
                .write(true)
                .open(&destination)
                .and_then(|file| file.sync_all())
                .with_context(|| format!("sync installed file {}", destination.display()))
                .map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::Io,
                        format!("sync {}: {error:#}", file.download.relative_path),
                    )
                })?;
            let final_sha256 = download::hash_file_sha256_with_cancel(&destination, cancel)
                .map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::Io,
                        format!("verify installed file {}: {error:#}", destination.display()),
                    )
                })?;
            if !final_sha256.eq_ignore_ascii_case(applied_sha256) {
                return Err(ModrinthError::new(
                    TaskErrorCode::HashMismatch,
                    format!(
                        "installed file {} does not match its verified download",
                        file.download.relative_path
                    ),
                ));
            }
            installed.push(ModrinthInstalledFile {
                relative_path: file.download.relative_path.clone(),
                project_id: file.download.project_id.clone(),
                version_id: file.download.version_id.clone(),
                sha256: final_sha256,
                size: file.download.size,
            });
        }

        let mut affected_projects = plan
            .replacements
            .iter()
            .map(|replacement| replacement.project_id.to_ascii_lowercase())
            .collect::<HashSet<_>>();
        for file in &installed {
            affected_projects.insert(file.project_id.to_ascii_lowercase());
        }
        current_store.files.retain(|record| {
            let same_path = installed.iter().any(|file| {
                record
                    .relative_path
                    .eq_ignore_ascii_case(&file.relative_path)
            });
            let same_managed_project = record
                .relative_path
                .to_ascii_lowercase()
                .starts_with("mods/")
                && parse_modrinth_identity(&record.owner, &record.source).is_some_and(
                    |(project_id, _)| affected_projects.contains(&project_id.to_ascii_lowercase()),
                );
            !same_path && !same_managed_project
        });
        for file in &installed {
            current_store.files.push(ManagedFileRecord {
                relative_path: file.relative_path.clone(),
                source: format!("{MODRINTH_SOURCE_PREFIX}{}", file.version_id),
                owner: format!("{MODRINTH_OWNER_PREFIX}{}", file.project_id),
                expected_sha256: file.sha256.clone(),
                applied_sha256: file.sha256.clone(),
                updated_at: unix_seconds(),
                protection: FileProtection::Managed,
            });
        }
        current_store
            .files
            .sort_by_key(|record| record.relative_path.to_ascii_lowercase());
        current_store.validate().map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Other,
                format!("validate updated managed file store: {error:#}"),
            )
        })?;
        let ownership_revision = current_store
            .persist_in_transaction(game_root, &mut transaction)
            .map_err(|error| {
                ModrinthError::new(
                    TaskErrorCode::Io,
                    format!("persist managed file store: {error:#}"),
                )
            })?;
        ensure_not_cancelled(cancel)?;
        transaction.commit().map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Io,
                format!("commit Modrinth installation: {error:#}"),
            )
        })?;

        let (rescan, rescan_error) = scan_after_install(game_root);
        Ok(ModrinthInstallReport {
            installed,
            skipped,
            conflicts: plan.conflicts.clone(),
            bytes: completed_bytes,
            ownership_revision,
            replaced: plan.replacements.clone(),
            removed_files,
            rescan,
            rescan_error,
            compatibility: Some(compatibility_preview),
        })
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthSearchHit {
    pub project_id: String,
    #[serde(default)]
    pub project_type: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub versions: Vec<String>,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub follows: u64,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub date_modified: String,
    #[serde(default)]
    pub client_side: ModrinthSide,
    #[serde(default)]
    pub server_side: ModrinthSide,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthSearchResults {
    #[serde(default)]
    pub hits: Vec<ModrinthSearchHit>,
    #[serde(default)]
    pub offset: u32,
    #[serde(default)]
    pub limit: u32,
    #[serde(default)]
    pub total_hits: u32,
}

#[derive(Clone, Debug)]
pub struct ModrinthSearchQuery {
    pub query: String,
    pub game_version: Option<String>,
    pub loader: Option<String>,
    pub client_side: Option<ModrinthSide>,
    pub limit: u32,
    pub offset: u32,
    pub index: ModrinthSearchIndex,
    pub facets: Vec<Vec<String>>,
}

impl Default for ModrinthSearchQuery {
    fn default() -> Self {
        Self {
            query: String::new(),
            game_version: None,
            loader: None,
            client_side: None,
            limit: 20,
            offset: 0,
            index: ModrinthSearchIndex::Relevance,
            facets: Vec::new(),
        }
    }
}

impl ModrinthSearchQuery {
    pub fn new(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            ..Self::default()
        }
    }

    pub fn game_version(mut self, game_version: impl Into<String>) -> Self {
        self.game_version = Some(game_version.into());
        self
    }

    pub fn loader(mut self, loader: impl Into<String>) -> Self {
        self.loader = Some(loader.into());
        self
    }

    pub fn client_side(mut self, side: ModrinthSide) -> Self {
        self.client_side = Some(side);
        self
    }

    pub fn page(mut self, limit: u32, offset: u32) -> Self {
        self.limit = limit;
        self.offset = offset;
        self
    }

    pub fn index(mut self, index: ModrinthSearchIndex) -> Self {
        self.index = index;
        self
    }

    pub fn facet(mut self, group: Vec<String>) -> Self {
        self.facets.push(group);
        self
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthProject {
    pub id: String,
    #[serde(default)]
    pub slug: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub project_type: String,
    #[serde(default)]
    pub published: String,
    #[serde(default)]
    pub updated: String,
    #[serde(default)]
    pub date_modified: String,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub followers: u64,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
    #[serde(default)]
    pub versions: Vec<String>,
    #[serde(default)]
    pub client_side: ModrinthSide,
    #[serde(default)]
    pub server_side: ModrinthSide,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthTeamMemberUser {
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub name: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthTeamMember {
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub user: ModrinthTeamMemberUser,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthVersionFilter {
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
}

impl ModrinthVersionFilter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn game_version(mut self, game_version: impl Into<String>) -> Self {
        self.game_versions.push(game_version.into());
        self
    }

    pub fn loader(mut self, loader: impl Into<String>) -> Self {
        self.loaders.push(loader.into());
        self
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthFileHashes {
    #[serde(default)]
    pub sha1: Option<String>,
    #[serde(default)]
    pub sha512: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthFile {
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub filename: String,
    #[serde(default)]
    pub primary: bool,
    #[serde(default)]
    pub size: u64,
    #[serde(default)]
    pub hashes: ModrinthFileHashes,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthDependency {
    #[serde(default)]
    pub version_id: Option<String>,
    #[serde(default)]
    pub project_id: Option<String>,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub dependency_type: ModrinthDependencyType,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthVersion {
    pub id: String,
    pub project_id: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub version_number: String,
    #[serde(default)]
    pub version_type: ModrinthVersionType,
    #[serde(default)]
    pub game_versions: Vec<String>,
    #[serde(default)]
    pub loaders: Vec<String>,
    #[serde(default)]
    pub date_published: String,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub files: Vec<ModrinthFile>,
    #[serde(default)]
    pub dependencies: Vec<ModrinthDependency>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthSelectedVersion {
    pub version: ModrinthVersion,
    pub file: ModrinthFile,
}

pub fn primary_file(version: &ModrinthVersion) -> Option<&ModrinthFile> {
    version
        .files
        .iter()
        .find(|file| file.primary && !file.url.trim().is_empty())
        .or_else(|| {
            version
                .files
                .iter()
                .find(|file| !file.url.trim().is_empty())
        })
}

pub fn incompatibility(
    version: &ModrinthVersion,
    game_version: &str,
    loader: &str,
) -> Option<String> {
    if !version
        .game_versions
        .iter()
        .any(|value| value.eq_ignore_ascii_case(game_version))
    {
        return Some(format!(
            "does not list Minecraft {game_version} (supported: {})",
            version.game_versions.join(", ")
        ));
    }
    if !version
        .loaders
        .iter()
        .any(|value| value.eq_ignore_ascii_case(loader))
    {
        return Some(format!(
            "does not list loader {loader} (supported: {})",
            version.loaders.join(", ")
        ));
    }
    None
}

pub fn select_version(
    versions: &[ModrinthVersion],
    game_version: &str,
    loader: &str,
    policy: ModrinthReleasePolicy,
) -> ModrinthResult<ModrinthSelectedVersion> {
    if game_version.trim().is_empty() || loader.trim().is_empty() {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            "game version and loader are required when selecting a Modrinth version",
        ));
    }
    let mut candidates = versions
        .iter()
        .filter(|version| {
            incompatibility(version, game_version, loader).is_none()
                && policy.accepts(crate::mod_recommendation::effective_channel(version))
                && primary_file(version).is_some()
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        left.version_type
            .rank()
            .cmp(&right.version_type.rank())
            .then_with(|| right.date_published.cmp(&left.date_published))
            .then_with(|| right.downloads.cmp(&left.downloads))
            .then_with(|| right.version_number.cmp(&left.version_number))
    });
    let Some(version) = candidates.first() else {
        let compatible_exists = versions
            .iter()
            .any(|version| incompatibility(version, game_version, loader).is_none());
        let (code, reason) = if compatible_exists {
            (
                TaskErrorCode::InvalidPlan,
                "compatible versions exist but none match the selected release policy and have a downloadable file",
            )
        } else {
            (
                TaskErrorCode::NotFound,
                "no version supports the requested Minecraft version and loader",
            )
        };
        return Err(ModrinthError::new(
            code,
            format!("{reason} (Minecraft {game_version}, loader {loader})"),
        ));
    };
    let file = primary_file(version).ok_or_else(|| {
        ModrinthError::new(
            TaskErrorCode::NotFound,
            format!("version {} has no primary file", version.version_number),
        )
    })?;
    Ok(ModrinthSelectedVersion {
        version: (*version).clone(),
        file: file.clone(),
    })
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModrinthErrorCode {
    InvalidPlan,
    NotFound,
    Incompatible,
    DependencyConflict,
    CompatibilityConflict,
    UnsafeFile,
    ReplacementConfirmationRequired,
    ReplacementConfirmationStale,
    ModifiedManagedFile,
    ForeignOwnedFile,
    UnmanagedFile,
    DuplicateManagedFile,
    NonRegularFile,
    DownloadFailed,
    VerificationFailed,
    Cancelled,
    Io,
    #[default]
    Other,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModrinthReplacementType {
    Upgrade,
    Downgrade,
    Reinstall,
    #[serde(alias = "dependency_replace")]
    DependencyReplacement,
}

impl ModrinthReplacementType {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Upgrade => "upgrade",
            Self::Downgrade => "downgrade",
            Self::Reinstall => "reinstall",
            Self::DependencyReplacement => "dependency_replacement",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModrinthInstalledFileStatus {
    #[default]
    Healthy,
    Disabled,
    Missing,
    Modified,
    Corrupt,
    NonRegular,
    Duplicate,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthInstalledFileState {
    pub project_id: String,
    pub version_id: String,
    pub record_relative_path: String,
    pub actual_relative_path: String,
    pub actual_file_name: String,
    pub expected_sha256: String,
    pub applied_sha256: String,
    pub actual_sha256: Option<String>,
    pub exists: bool,
    pub enabled: bool,
    pub modified: bool,
    pub duplicate: bool,
    pub protection: FileProtection,
    pub status: ModrinthInstalledFileStatus,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthReplacement {
    pub project_id: String,
    pub project_name: String,
    pub installed_version_id: String,
    pub installed_version_number: String,
    pub target_version_id: String,
    pub target_version_number: String,
    pub installed_file_name: String,
    pub target_file_name: String,
    pub installed_relative_path: String,
    pub target_relative_path: String,
    pub installed_sha256: Option<String>,
    pub installed_expected_sha256: Option<String>,
    pub installed_applied_sha256: Option<String>,
    pub installed_enabled: bool,
    pub installed_status: ModrinthInstalledFileStatus,
    pub target_size: u64,
    pub target_sha1: Option<String>,
    pub target_sha512: Option<String>,
    pub replacement_type: ModrinthReplacementType,
    pub reason: String,
    pub requires_confirmation: bool,
    pub can_confirm: bool,
    pub confirmation_token: String,
    pub technical_details: Option<String>,
}

impl ModrinthReplacement {
    pub fn confirmation(&self) -> ModrinthReplacementConfirmation {
        ModrinthReplacementConfirmation {
            project_id: self.project_id.clone(),
            installed_version_id: self.installed_version_id.clone(),
            target_version_id: self.target_version_id.clone(),
            installed_file_name: self.installed_file_name.clone(),
            target_file_name: self.target_file_name.clone(),
            installed_sha256: self.installed_sha256.clone(),
            installed_enabled: self.installed_enabled,
            replacement_type: self.replacement_type,
            confirmation_token: self.confirmation_token.clone(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthReplacementConfirmation {
    #[serde(alias = "project_id")]
    pub project_id: String,
    #[serde(alias = "installed_version_id")]
    pub installed_version_id: String,
    #[serde(alias = "target_version_id")]
    pub target_version_id: String,
    #[serde(alias = "installed_file_name")]
    pub installed_file_name: String,
    #[serde(alias = "target_file_name")]
    pub target_file_name: String,
    #[serde(default, alias = "installed_sha256")]
    pub installed_sha256: Option<String>,
    #[serde(alias = "installed_enabled")]
    pub installed_enabled: bool,
    #[serde(alias = "replacement_type")]
    pub replacement_type: ModrinthReplacementType,
    #[serde(alias = "confirmation_token")]
    pub confirmation_token: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthInstallAuthorization {
    #[serde(default, alias = "plan_token")]
    pub plan_token: Option<String>,
    #[serde(default, alias = "replacement_confirmations")]
    pub replacement_confirmations: Vec<ModrinthReplacementConfirmation>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthInstallError {
    pub code: ModrinthErrorCode,
    pub message: String,
    pub technical_details: Option<String>,
    pub plan: Option<Box<ModrinthPlan>>,
    pub unconfirmed_replacements: Box<[ModrinthReplacement]>,
    pub rejected_replacements: Box<[ModrinthReplacement]>,
    pub conflicts: Box<[ModrinthPlanIssue]>,
}

impl fmt::Display for ModrinthInstallError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ModrinthInstallError {}

impl ModrinthInstallError {
    fn new(
        code: ModrinthErrorCode,
        message: impl Into<String>,
        technical_details: Option<String>,
        plan: Option<&ModrinthPlan>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            technical_details,
            plan: plan.cloned().map(Box::new),
            unconfirmed_replacements: Vec::new().into_boxed_slice(),
            rejected_replacements: Vec::new().into_boxed_slice(),
            conflicts: plan
                .map(|plan| plan.blocking_issues().cloned().collect::<Vec<_>>())
                .unwrap_or_default()
                .into_boxed_slice(),
        }
    }

    fn from_modrinth(error: &ModrinthError, plan: Option<&ModrinthPlan>) -> Self {
        let error_code = error.code();
        let technical_details = error.message().to_string();
        let public_code = error.public_code;
        let public_message = error.public_message.clone();
        let (default_code, default_message) = match error_code {
            TaskErrorCode::Cancelled => (
                ModrinthErrorCode::Cancelled,
                "Modrinth 安装已取消，原有文件保持不变。".to_string(),
            ),
            TaskErrorCode::HashMismatch | TaskErrorCode::SizeMismatch => (
                ModrinthErrorCode::VerificationFailed,
                "下载文件校验失败，已取消安装并保留原有文件。".to_string(),
            ),
            TaskErrorCode::Network | TaskErrorCode::Timeout => (
                ModrinthErrorCode::DownloadFailed,
                "下载 Modrinth 文件失败，已保留原有文件。请检查网络后重新安装。".to_string(),
            ),
            TaskErrorCode::Security => (
                ModrinthErrorCode::UnsafeFile,
                "目标文件存在所有权或路径安全冲突，未修改任何文件。".to_string(),
            ),
            TaskErrorCode::InvalidPlan | TaskErrorCode::DependencyFailed => (
                ModrinthErrorCode::InvalidPlan,
                plan.and_then(|plan| plan.blocking_issues().next())
                    .map(|issue| issue.message.clone())
                    .unwrap_or_else(|| {
                        "安装计划无效或已发生变化，请重新生成安装计划。".to_string()
                    }),
            ),
            TaskErrorCode::NotFound => (
                ModrinthErrorCode::NotFound,
                "找不到请求的 Modrinth 项目或版本。".to_string(),
            ),
            _ => (
                ModrinthErrorCode::Io,
                "安装过程中发生文件操作错误，未完成写入，原有文件保持不变。".to_string(),
            ),
        };
        let code = public_code.unwrap_or(default_code);
        let message = public_message.unwrap_or(default_message);
        let mut failure = Self::new(code, message, Some(technical_details), plan);
        if let Some(plan) = plan {
            failure.conflicts = plan
                .blocking_issues()
                .cloned()
                .collect::<Vec<_>>()
                .into_boxed_slice();
        }
        failure
    }

    pub fn from_modrinth_error(error: ModrinthError) -> Self {
        Self::from_modrinth(&error, None)
    }

    pub fn from_modrinth_ref(error: &ModrinthError) -> Self {
        Self::from_modrinth(error, None)
    }

    pub fn other(message: impl Into<String>, technical_details: Option<String>) -> Self {
        Self::new(ModrinthErrorCode::Other, message, technical_details, None)
    }

    pub fn with_plan(mut self, plan: &ModrinthPlan) -> Self {
        self.plan = Some(Box::new(plan.clone()));
        self.conflicts = plan
            .blocking_issues()
            .cloned()
            .collect::<Vec<_>>()
            .into_boxed_slice();
        self
    }

    pub fn task_error_code(&self) -> TaskErrorCode {
        match self.code {
            ModrinthErrorCode::Cancelled => TaskErrorCode::Cancelled,
            ModrinthErrorCode::NotFound => TaskErrorCode::NotFound,
            ModrinthErrorCode::ReplacementConfirmationRequired
            | ModrinthErrorCode::ReplacementConfirmationStale
            | ModrinthErrorCode::ModifiedManagedFile
            | ModrinthErrorCode::ForeignOwnedFile
            | ModrinthErrorCode::UnmanagedFile
            | ModrinthErrorCode::DuplicateManagedFile
            | ModrinthErrorCode::InvalidPlan
            | ModrinthErrorCode::Incompatible
            | ModrinthErrorCode::CompatibilityConflict
            | ModrinthErrorCode::DependencyConflict => TaskErrorCode::InvalidPlan,
            ModrinthErrorCode::UnsafeFile | ModrinthErrorCode::NonRegularFile => {
                TaskErrorCode::Security
            }
            ModrinthErrorCode::DownloadFailed => TaskErrorCode::Network,
            ModrinthErrorCode::VerificationFailed => TaskErrorCode::HashMismatch,
            ModrinthErrorCode::Io => TaskErrorCode::Io,
            ModrinthErrorCode::Other => TaskErrorCode::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModrinthPlanIssueKind {
    Missing,
    Unresolved,
    Incompatible,
    Conflict,
    Cycle,
    ResourceLimit,
    UnsafeFile,
}

impl ModrinthPlanIssueKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Unresolved => "unresolved",
            Self::Incompatible => "incompatible",
            Self::Conflict => "conflict",
            Self::Cycle => "cycle",
            Self::ResourceLimit => "resource_limit",
            Self::UnsafeFile => "unsafe_file",
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthPlanIssue {
    pub kind: ModrinthPlanIssueKind,
    #[serde(alias = "projectId")]
    pub project_id: Option<String>,
    #[serde(alias = "versionId")]
    pub version_id: Option<String>,
    #[serde(alias = "dependencyType")]
    pub dependency_type: Option<ModrinthDependencyType>,
    pub message: String,
    pub blocking: bool,
    #[serde(default)]
    pub code: Option<ModrinthErrorCode>,
    #[serde(default, alias = "technicalDetails")]
    pub technical_details: Option<String>,
}

impl ModrinthPlanIssue {
    pub fn task_error_code(&self) -> TaskErrorCode {
        match self.kind {
            ModrinthPlanIssueKind::Missing => TaskErrorCode::NotFound,
            ModrinthPlanIssueKind::Unresolved => TaskErrorCode::DependencyFailed,
            ModrinthPlanIssueKind::Incompatible
            | ModrinthPlanIssueKind::Conflict
            | ModrinthPlanIssueKind::Cycle
            | ModrinthPlanIssueKind::ResourceLimit => TaskErrorCode::InvalidPlan,
            ModrinthPlanIssueKind::UnsafeFile => TaskErrorCode::Security,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthPlanEntry {
    pub project_id: String,
    pub version_id: String,
    pub name: String,
    pub version_number: String,
    pub version_type: ModrinthVersionType,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    pub file: ModrinthFile,
    pub filename: String,
    pub relative_path: String,
    pub depth: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthDownload {
    pub project_id: String,
    pub version_id: String,
    pub filename: String,
    pub relative_path: String,
    pub url: String,
    pub size: u64,
    pub sha1: Option<String>,
    pub sha512: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthPlan {
    pub primary: Option<ModrinthPlanEntry>,
    pub required: Vec<ModrinthPlanEntry>,
    pub optional: Vec<ModrinthPlanEntry>,
    pub embedded: Vec<ModrinthPlanEntry>,
    pub satisfied: Vec<ModrinthPlanEntry>,
    pub missing: Vec<ModrinthPlanIssue>,
    pub unresolved: Vec<ModrinthPlanIssue>,
    pub incompatible: Vec<ModrinthPlanIssue>,
    pub conflicts: Vec<ModrinthPlanIssue>,
    pub cycles: Vec<ModrinthPlanIssue>,
    pub total_bytes: u64,
    pub download_items: Vec<ModrinthDownload>,
    #[serde(default)]
    pub replacements: Vec<ModrinthReplacement>,
    #[serde(default)]
    pub requires_confirmation: bool,
    #[serde(default)]
    pub plan_token: String,
    #[serde(default)]
    pub compatibility_context: ModCompatibilityContext,
    #[serde(default)]
    pub compatibility_fingerprint: String,
    #[serde(default)]
    pub environment: ModrinthPlanEnvironment,
}

impl ModrinthPlan {
    pub fn blocking_issues(&self) -> impl Iterator<Item = &ModrinthPlanIssue> {
        self.missing
            .iter()
            .chain(&self.unresolved)
            .chain(&self.incompatible)
            .chain(&self.conflicts)
            .chain(&self.cycles)
            .filter(|issue| issue.blocking)
    }

    pub fn is_installable(&self) -> bool {
        self.primary.is_some() && self.blocking_issues().next().is_none()
    }

    pub fn replacement_confirmations(&self) -> Vec<ModrinthReplacementConfirmation> {
        self.replacements
            .iter()
            .map(ModrinthReplacement::confirmation)
            .collect()
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthInstalledMods {
    #[serde(default)]
    pub projects: BTreeMap<String, String>,
    #[serde(default)]
    pub filenames: BTreeSet<String>,
    #[serde(default)]
    pub states: BTreeMap<String, Vec<ModrinthInstalledFileState>>,
    #[serde(default)]
    pub actual_paths: BTreeSet<String>,
    #[serde(default)]
    pub unmanaged_paths: BTreeSet<String>,
    #[serde(default)]
    pub foreign_paths: BTreeMap<String, String>,
    #[serde(default)]
    pub record_owners: BTreeMap<String, String>,
    #[serde(default)]
    pub unmanaged_sha1: BTreeMap<String, String>,
    #[serde(default)]
    pub unmanaged_sha256: BTreeMap<String, String>,
    #[serde(default)]
    pub known_unmanaged: BTreeMap<String, (String, String)>,
}

impl ModrinthInstalledMods {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_project(&mut self, project_id: impl Into<String>, version_id: impl Into<String>) {
        self.projects
            .insert(project_id.into().to_ascii_lowercase(), version_id.into());
    }

    pub fn insert_filename(&mut self, filename: impl Into<String>) {
        let filename = filename.into();
        if let Some(name) = filename.rsplit('/').next() {
            self.filenames.insert(name.to_ascii_lowercase());
        }
    }

    pub fn project_version(&self, project_id: &str) -> Option<&str> {
        self.projects
            .get(&project_id.to_ascii_lowercase())
            .map(String::as_str)
    }

    pub fn has_filename(&self, filename: &str) -> bool {
        self.filenames.contains(&filename.to_ascii_lowercase())
    }

    pub fn from_managed_store(store: &ManagedFileStore) -> Self {
        let mut installed = Self::new();
        for record in &store.files {
            if record
                .relative_path
                .to_ascii_lowercase()
                .starts_with("mods/")
                && let Some(filename) = record.relative_path.rsplit('/').next()
            {
                installed.filenames.insert(filename.to_ascii_lowercase());
            }
            let Some((project_id, version_id)) =
                parse_modrinth_identity(&record.owner, &record.source)
            else {
                continue;
            };
            installed
                .projects
                .entry(project_id.to_ascii_lowercase())
                .or_insert(version_id);
        }
        installed
    }

    pub fn inspect(
        game_root: &Path,
        store: &ManagedFileStore,
        cancel: &CancelToken,
    ) -> ModrinthResult<Self> {
        inspect_installed_mods(game_root, store, cancel)
    }

    pub fn project_states(&self, project_id: &str) -> &[ModrinthInstalledFileState] {
        self.states
            .get(&project_id.to_ascii_lowercase())
            .map(Vec::as_slice)
            .unwrap_or_default()
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthPlanEnvironment {
    #[serde(default)]
    pub game_version: String,
    #[serde(default)]
    pub loader: String,
    #[serde(default)]
    pub loader_version: Option<String>,
    #[serde(default)]
    pub java_major: Option<u32>,
    #[serde(default = "default_plan_side")]
    pub side: ModEnvironment,
}

impl Default for ModrinthPlanEnvironment {
    fn default() -> Self {
        Self {
            game_version: String::new(),
            loader: String::new(),
            loader_version: None,
            java_major: None,
            side: default_plan_side(),
        }
    }
}

impl From<&ModrinthPlanOptions> for ModrinthPlanEnvironment {
    fn from(options: &ModrinthPlanOptions) -> Self {
        Self {
            game_version: options.game_version.clone(),
            loader: options.loader.clone(),
            loader_version: options.loader_version.clone(),
            java_major: options.java_major,
            side: options.side,
        }
    }
}

fn default_plan_side() -> ModEnvironment {
    ModEnvironment::Client
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthPlanOptions {
    pub game_version: String,
    pub loader: String,
    #[serde(default)]
    pub java_major: Option<u32>,
    #[serde(default)]
    pub loader_version: Option<String>,
    #[serde(default = "default_plan_side")]
    pub side: ModEnvironment,
    #[serde(default)]
    pub release_policy: ModrinthReleasePolicy,
    #[serde(default = "default_max_depth")]
    pub max_depth: usize,
    #[serde(default = "default_max_entries")]
    pub max_entries: usize,
    #[serde(default)]
    pub allow_replace_installed: bool,
    #[serde(skip)]
    pub version_overrides: BTreeMap<String, String>,
    // Only the recommendation engine can request a trial substitution. Scope it
    // to one parent and pin so another dependency's exact requirement survives.
    #[serde(skip)]
    pub(crate) retained_pins: BTreeMap<(String, String), String>,
}

impl ModrinthPlanOptions {
    pub fn new(game_version: impl Into<String>, loader: impl Into<String>) -> Self {
        Self {
            game_version: game_version.into(),
            loader: loader.into(),
            java_major: None,
            loader_version: None,
            side: default_plan_side(),
            release_policy: ModrinthReleasePolicy::release_only(),
            max_depth: DEFAULT_MAX_DEPTH,
            max_entries: DEFAULT_MAX_ENTRIES,
            allow_replace_installed: false,
            version_overrides: BTreeMap::new(),
            retained_pins: BTreeMap::new(),
        }
    }

    pub fn release_policy(mut self, policy: ModrinthReleasePolicy) -> Self {
        self.release_policy = policy;
        self
    }

    pub fn java_major(mut self, java_major: Option<u32>) -> Self {
        self.java_major = java_major;
        self
    }

    pub fn loader_version(mut self, loader_version: impl Into<String>) -> Self {
        let loader_version = loader_version.into();
        self.loader_version = nonempty(Some(loader_version.as_str())).map(str::to_string);
        self
    }

    pub fn side(mut self, side: ModEnvironment) -> Self {
        self.side = side;
        self
    }

    pub fn limits(mut self, max_depth: usize, max_entries: usize) -> Self {
        self.max_depth = max_depth;
        self.max_entries = max_entries;
        self
    }

    pub fn allow_replace_installed(mut self, allow: bool) -> Self {
        self.allow_replace_installed = allow;
        self
    }

    pub fn with_version_override(
        mut self,
        project_id: impl Into<String>,
        version_id: impl Into<String>,
    ) -> Self {
        self.version_overrides.insert(
            project_id.into().trim().to_ascii_lowercase(),
            version_id.into().trim().to_string(),
        );
        self
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ModrinthInstallPhase {
    Download,
    Commit,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthInstallProgress {
    pub phase: ModrinthInstallPhase,
    pub completed_files: usize,
    pub total_files: usize,
    pub completed_bytes: u64,
    pub total_bytes: u64,
    pub current_file: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthInstalledFile {
    pub relative_path: String,
    pub project_id: String,
    pub version_id: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthInstallSkip {
    pub relative_path: String,
    pub project_id: String,
    pub version_id: String,
    pub reason: String,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthInstallReport {
    pub installed: Vec<ModrinthInstalledFile>,
    pub skipped: Vec<ModrinthInstallSkip>,
    pub conflicts: Vec<ModrinthPlanIssue>,
    pub bytes: u64,
    pub ownership_revision: u64,
    #[serde(default)]
    pub replaced: Vec<ModrinthReplacement>,
    #[serde(default)]
    pub removed_files: Vec<String>,
    #[serde(default)]
    pub rescan: Option<ModScanReport>,
    #[serde(default)]
    pub rescan_error: Option<String>,
    #[serde(default)]
    pub compatibility: Option<ModChangePreview>,
}

struct ResolvedDependency {
    version: ModrinthVersion,
    file: ModrinthFile,
    pinned: bool,
}

#[derive(Clone, Debug)]
struct PlanRestart {
    project_id: String,
    version_id: String,
}

struct PlanState<'a> {
    options: &'a ModrinthPlanOptions,
    installed: Option<&'a ModrinthInstalledMods>,
    cancel: Option<&'a CancelToken>,
    version_cache: HashMap<String, ModrinthVersion>,
    project_version_cache: HashMap<String, Vec<ModrinthVersion>>,
    project_name_cache: HashMap<String, String>,
    resolved: BTreeMap<String, String>,
    pinned_projects: BTreeSet<String>,
    planned_paths: BTreeMap<String, String>,
    replacement_paths: BTreeMap<String, String>,
    unmanaged_versions: HashMap<String, ModrinthVersion>,
    incompatibilities: Vec<(ModrinthVersion, ModrinthDependency)>,
    restart_pin: Option<PlanRestart>,
    issue_keys: HashSet<String>,
    entry_count: usize,
}

enum TargetDecision {
    Satisfied(ModrinthPlanEntry),
    Download {
        entry: ModrinthPlanEntry,
        download: ModrinthDownload,
    },
    Blocked,
}

#[derive(Clone)]
struct InstallFile {
    download: ModrinthDownload,
}

struct StagingDirectory {
    root: PathBuf,
}

impl StagingDirectory {
    fn create(game_root: &Path) -> ModrinthResult<Self> {
        let id = TaskId::new("modrinth-install").to_string();
        let root = paths::safe_directory(game_root, &format!(".mossbridge/staging/{id}")).map_err(
            |error| {
                ModrinthError::new(
                    TaskErrorCode::Io,
                    format!("create Modrinth staging directory: {error:#}"),
                )
            },
        )?;
        Ok(Self { root })
    }

    fn root(&self) -> &Path {
        &self.root
    }

    fn path_for(&self, relative: &str) -> ModrinthResult<PathBuf> {
        paths::safe_destination(&self.root, relative).map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Security,
                format!("resolve staged Modrinth path {relative}: {error:#}"),
            )
        })
    }
}

impl Drop for StagingDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
        if let Some(parent) = self.root.parent() {
            let _ = fs::remove_dir(parent);
        }
    }
}

#[derive(Deserialize)]
struct ModrinthApiError {
    #[serde(default)]
    error: String,
    #[serde(default)]
    description: String,
}

fn default_max_depth() -> usize {
    DEFAULT_MAX_DEPTH
}

fn default_max_entries() -> usize {
    DEFAULT_MAX_ENTRIES
}

fn normalize_base_url(value: &str) -> ModrinthResult<String> {
    let value = value.trim();
    let url = reqwest::Url::parse(value).map_err(|error| {
        ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            format!("invalid Modrinth base URL {value}: {error}"),
        )
    })?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            "Modrinth base URL must use HTTP or HTTPS and include a host",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ModrinthError::new(
            TaskErrorCode::Security,
            "Modrinth base URL must not contain credentials",
        ));
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            "Modrinth base URL must not contain a query or fragment",
        ));
    }
    Ok(url.as_str().trim_end_matches('/').to_string())
}

fn validate_lookup_id<'a>(value: &'a str, label: &str) -> ModrinthResult<&'a str> {
    let value = value.trim();
    if value.is_empty() {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            format!("{label} is empty"),
        ));
    }
    if value.len() > MAX_LOOKUP_ID_BYTES {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            format!("{label} is too long"),
        ));
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(ModrinthError::new(
            TaskErrorCode::Security,
            format!("{label} contains unsupported characters"),
        ));
    }
    Ok(value)
}

fn validate_search_query(query: &ModrinthSearchQuery) -> ModrinthResult<()> {
    if query.query.chars().count() > 256 || query.query.chars().any(char::is_control) {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            "Modrinth search query is too long or contains control characters",
        ));
    }
    if query.limit == 0 || query.limit > 100 {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            "Modrinth search limit must be between 1 and 100",
        ));
    }
    if query.offset > 10_000 {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            "Modrinth search offset exceeds the supported limit",
        ));
    }
    for (label, value) in [
        ("game version", query.game_version.as_deref()),
        ("loader", query.loader.as_deref()),
    ] {
        if let Some(value) = value {
            validate_filter_value(value, label)?;
        }
    }
    if query.client_side == Some(ModrinthSide::Unknown) {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            "Modrinth client-side filter cannot be unknown",
        ));
    }
    for group in &query.facets {
        if group.is_empty() {
            return Err(ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                "Modrinth facet groups must not be empty",
            ));
        }
        for value in group {
            validate_filter_value(value, "facet")?;
        }
    }
    Ok(())
}

fn validate_version_filter(filter: &ModrinthVersionFilter) -> ModrinthResult<()> {
    for value in &filter.game_versions {
        validate_filter_value(value, "game version")?;
    }
    for value in &filter.loaders {
        validate_filter_value(value, "loader")?;
    }
    Ok(())
}

fn validate_filter_value(value: &str, label: &str) -> ModrinthResult<()> {
    let value = value.trim();
    if value.is_empty() {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            format!("Modrinth {label} is empty"),
        ));
    }
    if value.len() > 128 || value.chars().any(char::is_control) {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            format!("Modrinth {label} is too long or contains control characters"),
        ));
    }
    Ok(())
}

fn validate_plan_options(options: &ModrinthPlanOptions) -> ModrinthResult<()> {
    validate_filter_value(&options.game_version, "game version")?;
    validate_filter_value(&options.loader, "loader")?;
    let mut override_projects = BTreeSet::new();
    for (project_id, version_id) in &options.version_overrides {
        validate_lookup_id(project_id, "dependency override project id")?;
        validate_lookup_id(version_id, "dependency override version id")?;
        if !override_projects.insert(project_id.trim().to_ascii_lowercase()) {
            return Err(ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                format!("dependency override repeats project id {project_id}"),
            ));
        }
    }
    if options.max_depth == 0 || options.max_depth > MAX_PLAN_DEPTH {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            format!("dependency depth limit must be between 1 and {MAX_PLAN_DEPTH}"),
        ));
    }
    if options.max_entries == 0 || options.max_entries > MAX_PLAN_ENTRIES {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            format!("dependency entry limit must be between 1 and {MAX_PLAN_ENTRIES}"),
        ));
    }
    Ok(())
}

fn version_override_for<'a>(options: &'a ModrinthPlanOptions, project_id: &str) -> Option<&'a str> {
    let project_id = project_id.trim();
    options
        .version_overrides
        .iter()
        .find(|(project, version)| {
            project.trim().eq_ignore_ascii_case(project_id)
                && nonempty(Some(version.as_str())).is_some()
        })
        .map(|(_, version)| version.trim())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ActualModKind {
    RegularFile,
    Directory,
    Link,
    Other,
}

#[derive(Clone, Debug)]
struct ActualModEntry {
    relative_path: String,
    file_name: String,
    kind: ActualModKind,
}

fn inspect_installed_mods(
    game_root: &Path,
    store: &ManagedFileStore,
    cancel: &CancelToken,
) -> ModrinthResult<ModrinthInstalledMods> {
    store
        .validate()
        .map_err(|error| ModrinthError::new(TaskErrorCode::Io, format!("{error:#}")))?;
    let mut installed = ModrinthInstalledMods::new();
    let mods_path = paths::safe_destination_for_inspection(game_root, "mods").map_err(|error| {
        ModrinthError::new(
            TaskErrorCode::Security,
            format!("inspect mods directory: {error:#}"),
        )
    })?;
    let mut actual = BTreeMap::<String, ActualModEntry>::new();
    match fs::symlink_metadata(&mods_path) {
        Ok(metadata) if paths::is_link_or_reparse(&metadata) => {
            return Err(ModrinthError::new(
                TaskErrorCode::Security,
                "mods directory is a link or reparse point",
            ));
        }
        Ok(metadata) if !metadata.is_dir() => {
            return Err(ModrinthError::new(
                TaskErrorCode::Security,
                "mods path is not a directory",
            ));
        }
        Ok(_) => {
            let entries = fs::read_dir(&mods_path).map_err(|error| {
                ModrinthError::new(TaskErrorCode::Io, format!("read mods directory: {error:#}"))
            })?;
            for entry in entries {
                let entry = entry.map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::Io,
                        format!("read mods directory entry: {error:#}"),
                    )
                })?;
                let Some(file_name) = entry.file_name().to_str().map(str::to_string) else {
                    continue;
                };
                let metadata = fs::symlink_metadata(entry.path()).map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::Io,
                        format!("inspect mod file {file_name}: {error:#}"),
                    )
                })?;
                let kind = if paths::is_link_or_reparse(&metadata) {
                    ActualModKind::Link
                } else if metadata.is_file() {
                    ActualModKind::RegularFile
                } else if metadata.is_dir() {
                    ActualModKind::Directory
                } else {
                    ActualModKind::Other
                };
                let relative_path = format!("mods/{file_name}");
                actual.insert(
                    relative_path.to_ascii_lowercase(),
                    ActualModEntry {
                        relative_path,
                        file_name,
                        kind,
                    },
                );
            }
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(ModrinthError::new(
                TaskErrorCode::Io,
                format!("inspect mods directory: {error:#}"),
            ));
        }
    }

    installed.actual_paths = actual.keys().cloned().collect();
    let mut claimed = HashSet::<String>::new();

    for record in &store.files {
        if !record
            .relative_path
            .to_ascii_lowercase()
            .starts_with("mods/")
        {
            continue;
        }
        let candidates = mod_record_candidates(&record.relative_path);
        installed.record_owners.insert(
            record.relative_path.to_ascii_lowercase(),
            record.owner.clone(),
        );
        let matched = candidates
            .iter()
            .filter_map(|candidate| actual.get(&candidate.to_ascii_lowercase()).cloned())
            .collect::<Vec<_>>();
        let matched_paths = matched
            .iter()
            .map(|entry| entry.relative_path.to_ascii_lowercase())
            .collect::<Vec<_>>();
        for key in &matched_paths {
            claimed.insert(key.clone());
            installed
                .record_owners
                .insert(key.clone(), record.owner.clone());
        }

        let modrinth_identity = parse_modrinth_identity(&record.owner, &record.source);
        let Some((project_id, identity_version_id)) = modrinth_identity else {
            let owner = if record
                .owner
                .trim()
                .to_ascii_lowercase()
                .starts_with(MODRINTH_OWNER_PREFIX)
            {
                "modrinth:"
            } else {
                record.owner.as_str()
            };
            for key in matched_paths {
                installed
                    .foreign_paths
                    .insert(key.clone(), owner.to_string());
            }
            continue;
        };
        let version_id = identity_version_id;
        let corrupt_record = version_id.is_empty()
            || !record
                .expected_sha256
                .eq_ignore_ascii_case(&record.applied_sha256);
        let duplicate = matched.len() > 1;
        if matched.is_empty() {
            let file_name = record
                .relative_path
                .rsplit('/')
                .next()
                .unwrap_or_default()
                .to_string();
            append_installed_state(
                &mut installed,
                ModrinthInstalledFileState {
                    project_id: project_id.clone(),
                    version_id: version_id.clone(),
                    record_relative_path: record.relative_path.clone(),
                    actual_relative_path: record.relative_path.clone(),
                    actual_file_name: file_name,
                    expected_sha256: record.expected_sha256.clone(),
                    applied_sha256: record.applied_sha256.clone(),
                    actual_sha256: None,
                    exists: false,
                    enabled: false,
                    modified: false,
                    duplicate: false,
                    protection: record.protection,
                    status: if corrupt_record {
                        ModrinthInstalledFileStatus::Corrupt
                    } else {
                        ModrinthInstalledFileStatus::Missing
                    },
                },
            );
            installed
                .projects
                .entry(project_id.to_ascii_lowercase())
                .or_insert_with(|| version_id.clone());
            continue;
        }

        for entry in matched {
            cancel.check().map_err(|error| {
                ModrinthError::new(
                    TaskErrorCode::Cancelled,
                    format!("inspect installed mods: {error:#}"),
                )
            })?;
            installed
                .filenames
                .insert(entry.file_name.to_ascii_lowercase());
            let enabled = !entry.file_name.to_ascii_lowercase().ends_with(".disabled");
            let (actual_sha256, non_regular, modified) = if entry.kind == ActualModKind::RegularFile
            {
                let path = paths::safe_destination_for_inspection(game_root, &entry.relative_path)
                    .map_err(|error| {
                        ModrinthError::new(
                            TaskErrorCode::Security,
                            format!("inspect installed mod path: {error:#}"),
                        )
                    })?;
                let hash =
                    download::hash_file_sha256_with_cancel(&path, cancel).map_err(|error| {
                        ModrinthError::new(
                            TaskErrorCode::Io,
                            format!("hash installed mod {}: {error:#}", entry.relative_path),
                        )
                    })?;
                let modified = !hash.eq_ignore_ascii_case(&record.applied_sha256);
                (Some(hash), false, modified)
            } else {
                (None, true, false)
            };
            let status = if duplicate {
                ModrinthInstalledFileStatus::Duplicate
            } else if non_regular {
                ModrinthInstalledFileStatus::NonRegular
            } else if corrupt_record {
                ModrinthInstalledFileStatus::Corrupt
            } else if modified {
                ModrinthInstalledFileStatus::Modified
            } else if !enabled {
                ModrinthInstalledFileStatus::Disabled
            } else {
                ModrinthInstalledFileStatus::Healthy
            };
            append_installed_state(
                &mut installed,
                ModrinthInstalledFileState {
                    project_id: project_id.clone(),
                    version_id: version_id.clone(),
                    record_relative_path: record.relative_path.clone(),
                    actual_relative_path: entry.relative_path,
                    actual_file_name: entry.file_name,
                    expected_sha256: record.expected_sha256.clone(),
                    applied_sha256: record.applied_sha256.clone(),
                    actual_sha256,
                    exists: true,
                    enabled,
                    modified,
                    duplicate,
                    protection: record.protection,
                    status,
                },
            );
            installed
                .projects
                .entry(project_id.to_ascii_lowercase())
                .or_insert_with(|| version_id.clone());
        }
    }

    for state in installed.states.values().flatten() {
        claimed.insert(state.actual_relative_path.to_ascii_lowercase());
    }
    installed.unmanaged_paths = actual
        .keys()
        .filter(|path| !claimed.contains(*path))
        .cloned()
        .collect();
    for path in &installed.unmanaged_paths {
        let Some(entry) = actual.get(path) else {
            continue;
        };
        if entry.kind != ActualModKind::RegularFile
            || crate::mods::classify_mod_file(&entry.file_name).is_none()
        {
            continue;
        }
        let absolute =
            paths::safe_destination_for_inspection(game_root, path).map_err(|error| {
                ModrinthError::new(
                    TaskErrorCode::Security,
                    format!("inspect unmanaged mod path: {error:#}"),
                )
            })?;
        let (sha1, sha256) = hash_unmanaged_file_with_cancel(&absolute, cancel)?;
        installed.unmanaged_sha1.insert(path.clone(), sha1);
        installed.unmanaged_sha256.insert(path.clone(), sha256);
    }
    Ok(installed)
}

fn append_installed_state(
    installed: &mut ModrinthInstalledMods,
    state: ModrinthInstalledFileState,
) {
    installed
        .states
        .entry(state.project_id.to_ascii_lowercase())
        .or_default()
        .push(state);
}

fn mod_record_candidates(relative_path: &str) -> Vec<String> {
    let normalized = relative_path.trim().replace('\\', "/");
    let lower = normalized.to_ascii_lowercase();
    if !lower.starts_with("mods/") {
        return Vec::new();
    }
    let mut candidates = vec![normalized.clone()];
    if lower.ends_with(".disabled") {
        let stripped = &normalized[..normalized.len() - ".disabled".len()];
        if !stripped.eq_ignore_ascii_case(&normalized) && !stripped.is_empty() {
            candidates.push(stripped.to_string());
        }
    } else {
        candidates.push(format!("{normalized}.disabled"));
    }
    candidates
}

fn parse_modrinth_identity(owner: &str, source: &str) -> Option<(String, String)> {
    let owner = owner.trim();
    let prefix = owner.get(..MODRINTH_OWNER_PREFIX.len())?;
    if !prefix.eq_ignore_ascii_case(MODRINTH_OWNER_PREFIX) {
        return None;
    }
    let rest = owner[MODRINTH_OWNER_PREFIX.len()..].trim();
    let (project_id, owner_version_id) = rest
        .split_once(':')
        .map_or((rest, ""), |(project, version)| {
            (project.trim(), version.trim())
        });
    if project_id.is_empty() {
        return None;
    }
    let source = source.trim();
    let record_version_id = source
        .get(..MODRINTH_SOURCE_PREFIX.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(MODRINTH_SOURCE_PREFIX))
        .map(|_| source[MODRINTH_SOURCE_PREFIX.len()..].trim())
        .unwrap_or_default();
    let version_id = if owner_version_id.is_empty() {
        record_version_id
    } else {
        owner_version_id
    };
    Some((project_id.to_string(), version_id.to_string()))
}

fn hash_unmanaged_file_with_cancel(
    path: &Path,
    cancel: &CancelToken,
) -> ModrinthResult<(String, String)> {
    ensure_not_cancelled(cancel)?;
    let mut file = fs::File::open(path).map_err(|error| {
        ModrinthError::new(
            TaskErrorCode::Io,
            format!("open unmanaged mod {}: {error}", path.display()),
        )
    })?;
    let mut sha1 = Sha1::new();
    let mut sha256 = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        ensure_not_cancelled(cancel)?;
        let read = file.read(&mut buffer).map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Io,
                format!("hash unmanaged mod {}: {error}", path.display()),
            )
        })?;
        if read == 0 {
            break;
        }
        sha1.update(&buffer[..read]);
        sha256.update(&buffer[..read]);
    }
    Ok((hex::encode(sha1.finalize()), hex::encode(sha256.finalize())))
}

fn request_error(url: &str, error: &reqwest::Error) -> ModrinthError {
    let code = if error.is_timeout() {
        TaskErrorCode::Timeout
    } else {
        TaskErrorCode::Network
    };
    let mut message = format!("request Modrinth {url} failed: {error}");
    let mut source = std::error::Error::source(error);
    while let Some(error) = source {
        message.push_str(&format!(": {error}"));
        source = error.source();
    }
    ModrinthError::new(code, message)
}

struct QueryHttpResponse {
    status: StatusCode,
    retry_after: Option<String>,
    body: Vec<u8>,
}

fn execute_query_request(
    client: Client,
    method: Method,
    url: String,
    query: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    timeout: Duration,
) -> ModrinthResult<QueryHttpResponse> {
    let mut request = client.request(method, &url).query(&query).timeout(timeout);
    if let Some(body) = body {
        request = request
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .body(body);
    }
    let response = request
        .send()
        .map_err(|error| request_error(&url, &error))?;
    let status = response.status();
    let retry_after = response
        .headers()
        .get(MODRINTH_RETRY_AFTER_HEADER)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let success = status.is_success();
    let limit = if success {
        MAX_JSON_RESPONSE_BYTES
    } else {
        MAX_ERROR_RESPONSE_BYTES
    };
    if success
        && response
            .content_length()
            .is_some_and(|length| length > limit)
    {
        return Err(ModrinthError::new(
            TaskErrorCode::Other,
            format!("Modrinth response from {url} exceeds the JSON size limit"),
        ));
    }
    let mut body = Vec::new();
    response
        .take(limit.saturating_add(1))
        .read_to_end(&mut body)
        .map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Network,
                format!("read Modrinth response from {url}: {error}"),
            )
        })?;
    if success && body.len() as u64 > limit {
        return Err(ModrinthError::new(
            TaskErrorCode::Other,
            format!("Modrinth response from {url} exceeds the JSON size limit"),
        ));
    }
    if !success && body.len() as u64 > limit {
        body.truncate(limit as usize);
    }
    Ok(QueryHttpResponse {
        status,
        retry_after,
        body,
    })
}

#[allow(clippy::too_many_arguments)]
fn execute_query_request_with_cancel(
    client: Client,
    method: Method,
    url: String,
    query: Vec<(String, String)>,
    body: Option<Vec<u8>>,
    timeout: Duration,
    cancel: &CancelToken,
) -> ModrinthResult<QueryHttpResponse> {
    ensure_query_not_cancelled(cancel)?;
    let (sender, receiver) = mpsc::sync_channel(1);
    let worker_url = url.clone();
    let worker_cancel = cancel.clone();
    thread::spawn(move || {
        let result = if worker_cancel.is_cancelled() {
            Err(query_cancelled_error())
        } else {
            execute_query_request(client, method, worker_url, query, body, timeout)
        };
        let _ = sender.send(result);
    });
    loop {
        ensure_query_not_cancelled(cancel)?;
        match receiver.recv_timeout(Duration::from_millis(20)) {
            Ok(result) => return result,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                return Err(ModrinthError::new(
                    TaskErrorCode::Network,
                    format!("Modrinth request worker for {url} ended without a response"),
                ));
            }
        }
    }
}

fn parse_json_response<T: DeserializeOwned>(url: &str, bytes: &[u8]) -> ModrinthResult<T> {
    serde_json::from_slice(bytes).map_err(|error| {
        ModrinthError::new(
            TaskErrorCode::Other,
            format!("parse Modrinth JSON from {url}: {error}"),
        )
    })
}

fn read_success_body(url: &str, response: reqwest::blocking::Response) -> ModrinthResult<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > MAX_JSON_RESPONSE_BYTES)
    {
        return Err(ModrinthError::new(
            TaskErrorCode::Other,
            format!("Modrinth response from {url} exceeds the JSON size limit"),
        ));
    }
    let mut bytes = Vec::new();
    response
        .take(MAX_JSON_RESPONSE_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Network,
                format!("read Modrinth response from {url}: {error}"),
            )
        })?;
    if bytes.len() as u64 > MAX_JSON_RESPONSE_BYTES {
        return Err(ModrinthError::new(
            TaskErrorCode::Other,
            format!("Modrinth response from {url} exceeds the JSON size limit"),
        ));
    }
    Ok(bytes)
}

fn response_error(
    url: &str,
    status: StatusCode,
    response: reqwest::blocking::Response,
) -> ModrinthError {
    let mut body = Vec::new();
    let _ = response
        .take(MAX_ERROR_RESPONSE_BYTES.saturating_add(1))
        .read_to_end(&mut body);
    response_error_from_body(url, status, &body)
}

fn response_error_from_body(url: &str, status: StatusCode, body: &[u8]) -> ModrinthError {
    let api_error = serde_json::from_slice::<ModrinthApiError>(body).ok();
    let detail = api_error
        .as_ref()
        .map(|error| {
            if !error.description.trim().is_empty() {
                error.description.trim().to_string()
            } else {
                error.error.trim().to_string()
            }
        })
        .filter(|detail| !detail.is_empty())
        .unwrap_or_else(|| truncate_text(&String::from_utf8_lossy(body), 400));
    let code = match status.as_u16() {
        400 | 422 => TaskErrorCode::InvalidPlan,
        401 | 403 => TaskErrorCode::Authentication,
        404 => TaskErrorCode::NotFound,
        408 => TaskErrorCode::Timeout,
        429 => TaskErrorCode::Network,
        500..=599 => TaskErrorCode::Network,
        _ => TaskErrorCode::Other,
    };
    let suffix = if detail.is_empty() {
        String::new()
    } else {
        format!(": {detail}")
    };
    ModrinthError::new(
        code,
        format!("Modrinth API {url} returned HTTP {status}{suffix}"),
    )
    .with_status(status)
}

fn query_retry_after_delay(
    value: Option<&str>,
    attempt: u32,
    cap: Duration,
) -> ModrinthResult<Duration> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(retry_after_delay(None, attempt, cap));
    };
    let requested = if let Ok(seconds) = value.parse::<u64>() {
        Some(Duration::from_secs(seconds))
    } else {
        parse_http_date_seconds(value).map(|timestamp| {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or_default();
            Duration::from_secs(timestamp.saturating_sub(now))
        })
    };
    let Some(requested) = requested else {
        return Ok(retry_after_delay(Some(value), attempt, cap));
    };
    if requested > MAX_QUERY_RETRY_AFTER {
        return Err(ModrinthError::new(
            TaskErrorCode::Network,
            format!(
                "Modrinth Retry-After requires waiting {} seconds, exceeding the {} second query limit",
                requested.as_secs(),
                MAX_QUERY_RETRY_AFTER.as_secs()
            ),
        ));
    }
    Ok(requested)
}

fn parse_http_date_seconds(value: &str) -> Option<u64> {
    let parts = value.split_whitespace().collect::<Vec<_>>();
    if parts.len() != 6 || !parts[0].ends_with(',') || !parts[5].eq_ignore_ascii_case("GMT") {
        return None;
    }
    let day = parts[1].parse::<u32>().ok()?;
    let month = match parts[2].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year = parts[3].parse::<i64>().ok()?;
    let time = parts[4]
        .split(':')
        .map(|part| part.parse::<u32>().ok())
        .collect::<Option<Vec<_>>>()?;
    if time.len() != 3
        || !(1..=31).contains(&day)
        || !(0..=23).contains(&time[0])
        || !(0..=59).contains(&time[1])
        || !(0..=60).contains(&time[2])
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(i64::from(time[0]) * 3_600)?
        .checked_add(i64::from(time[1]) * 60)?
        .checked_add(i64::from(time[2]))?;
    u64::try_from(seconds).ok()
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_index = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_index + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn validate_hash_digest(value: &str, expected_len: usize, label: &str) -> ModrinthResult<String> {
    let value = value.trim().to_ascii_lowercase();
    if value.len() != expected_len || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            format!(
                "Modrinth {label} digest must contain exactly {expected_len} hexadecimal characters"
            ),
        ));
    }
    Ok(value)
}

fn retry_after_delay(value: Option<&str>, attempt: u32, cap: Duration) -> Duration {
    let seconds = value
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or_else(|| u64::from(attempt.max(1)));
    Duration::from_secs(seconds).min(cap)
}

fn truncate_text(value: &str, max_chars: usize) -> String {
    value.chars().take(max_chars).collect()
}

fn nonempty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn prepare_plan_entry(
    version: &ModrinthVersion,
    file: &ModrinthFile,
    depth: usize,
) -> ModrinthResult<(ModrinthPlanEntry, ModrinthDownload)> {
    let filename = sanitize_filename(&file.filename)?;
    let relative_path = format!("mods/{filename}");
    let url = validate_download_url(&file.url)?;
    let sha1 = validate_optional_hash(file.hashes.sha1.as_deref(), 40, "SHA-1")?;
    let sha512 = validate_optional_hash(file.hashes.sha512.as_deref(), 128, "SHA-512")?;
    if sha1.is_none() && sha512.is_none() {
        return Err(ModrinthError::new(
            TaskErrorCode::Security,
            format!(
                "Modrinth file {} has neither a SHA-1 nor SHA-512 digest",
                file.filename
            ),
        ));
    }
    let entry = ModrinthPlanEntry {
        project_id: version.project_id.clone(),
        version_id: version.id.clone(),
        name: version.name.clone(),
        version_number: version.version_number.clone(),
        version_type: version.version_type,
        game_versions: version.game_versions.clone(),
        loaders: version.loaders.clone(),
        file: file.clone(),
        filename: filename.clone(),
        relative_path: relative_path.clone(),
        depth,
    };
    let download = ModrinthDownload {
        project_id: version.project_id.clone(),
        version_id: version.id.clone(),
        filename,
        relative_path,
        url,
        size: file.size,
        sha1,
        sha512,
    };
    Ok((entry, download))
}

pub fn sanitize_filename(value: &str) -> ModrinthResult<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(unsafe_filename(value, "filename is empty"));
    }
    if matches!(trimmed, "." | "..") {
        return Err(unsafe_filename(value, "filename is a traversal segment"));
    }
    if trimmed.contains('/') || trimmed.contains('\\') {
        return Err(unsafe_filename(
            value,
            "filename contains a path separator or traversal",
        ));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(unsafe_filename(
            value,
            "filename contains control characters",
        ));
    }

    let mut name = trimmed
        .chars()
        .map(|character| {
            if matches!(character, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '_'
            } else {
                character
            }
        })
        .collect::<String>();
    while name.ends_with(' ') || name.ends_with('.') {
        name.pop();
    }
    if name.is_empty() || matches!(name.as_str(), "." | "..") {
        return Err(unsafe_filename(
            value,
            "filename is empty after sanitization",
        ));
    }

    let stem = name
        .split('.')
        .next()
        .unwrap_or(name.as_str())
        .trim_end_matches([' ', '.'])
        .to_ascii_uppercase();
    if is_reserved_windows_name(&stem) {
        name.insert(0, '_');
    }

    if name.chars().count() > MAX_FILENAME_CHARS {
        let extension = name
            .rsplit_once('.')
            .map(|(_, extension)| extension)
            .filter(|extension| !extension.is_empty() && extension.chars().count() <= 16);
        let suffix = extension
            .map(|extension| format!(".{extension}"))
            .unwrap_or_default();
        let keep = MAX_FILENAME_CHARS
            .saturating_sub(suffix.chars().count())
            .max(1);
        let stem = name
            .chars()
            .take(keep)
            .collect::<String>()
            .trim_end_matches([' ', '.'])
            .to_string();
        name = format!("{stem}{suffix}");
    }

    mossbridge_protocol::validate_relative_path(&format!("mods/{name}"), "Modrinth 文件名", false)
        .map_err(|error| unsafe_filename(value, &format!("{error:#}")))?;
    Ok(name)
}

fn unsafe_filename(value: &str, reason: &str) -> ModrinthError {
    ModrinthError::new(
        TaskErrorCode::Security,
        format!("unsafe Modrinth filename {value:?}: {reason}"),
    )
}

fn is_reserved_windows_name(stem: &str) -> bool {
    if matches!(
        stem,
        "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let Some(number) = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"))
    else {
        return false;
    };
    number.len() == 1 && matches!(number.as_bytes().first(), Some(b'1'..=b'9'))
}

fn validate_optional_hash(
    value: Option<&str>,
    length: usize,
    label: &str,
) -> ModrinthResult<Option<String>> {
    let Some(value) = nonempty(value) else {
        return Ok(None);
    };
    if value.len() != length || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(ModrinthError::new(
            TaskErrorCode::Security,
            format!("Modrinth returned an invalid {label} digest"),
        ));
    }
    Ok(Some(value.to_ascii_lowercase()))
}

fn validate_download_url(value: &str) -> ModrinthResult<String> {
    let value = value.trim();
    let url = reqwest::Url::parse(value).map_err(|error| {
        ModrinthError::new(
            TaskErrorCode::Security,
            format!("invalid Modrinth download URL: {error}"),
        )
    })?;
    let host = url.host_str().ok_or_else(|| {
        ModrinthError::new(TaskErrorCode::Security, "Modrinth download URL has no host")
    })?;
    let allowed_scheme = match url.scheme() {
        "https" => true,
        "http" => is_loopback_host(host),
        _ => false,
    };
    if !allowed_scheme {
        return Err(ModrinthError::new(
            TaskErrorCode::Security,
            "Modrinth downloads must use HTTPS (HTTP is only allowed for loopback test servers)",
        ));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ModrinthError::new(
            TaskErrorCode::Security,
            "Modrinth download URL must not contain credentials",
        ));
    }
    Ok(url.to_string())
}

fn is_loopback_host(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<IpAddr>()
            .map(|address| address.is_loopback())
            .unwrap_or(false)
}

fn origin_of(url: &str) -> ModrinthResult<String> {
    let parsed = reqwest::Url::parse(url).map_err(|error| {
        ModrinthError::new(
            TaskErrorCode::Security,
            format!("invalid Modrinth download URL: {error}"),
        )
    })?;
    Ok(parsed.origin().ascii_serialization())
}

fn plan_issue(
    kind: ModrinthPlanIssueKind,
    dependency: Option<&ModrinthDependency>,
    project_id: Option<&str>,
    version_id: Option<&str>,
    message: impl Into<String>,
    blocking: bool,
) -> ModrinthPlanIssue {
    let raw_message = message.into();
    let (message, technical_details) = if contains_cjk(&raw_message) {
        (raw_message, None)
    } else {
        (generic_issue_message(kind).to_string(), Some(raw_message))
    };
    ModrinthPlanIssue {
        kind,
        project_id: project_id.map(str::to_string),
        version_id: version_id.map(str::to_string),
        dependency_type: dependency.map(|dependency| dependency.dependency_type),
        message,
        blocking,
        code: Some(default_issue_code(kind)),
        technical_details,
    }
}

fn default_issue_code(kind: ModrinthPlanIssueKind) -> ModrinthErrorCode {
    match kind {
        ModrinthPlanIssueKind::Missing => ModrinthErrorCode::NotFound,
        ModrinthPlanIssueKind::Unresolved => ModrinthErrorCode::DependencyConflict,
        ModrinthPlanIssueKind::Incompatible => ModrinthErrorCode::Incompatible,
        ModrinthPlanIssueKind::Conflict => ModrinthErrorCode::InvalidPlan,
        ModrinthPlanIssueKind::Cycle => ModrinthErrorCode::DependencyConflict,
        ModrinthPlanIssueKind::ResourceLimit => ModrinthErrorCode::InvalidPlan,
        ModrinthPlanIssueKind::UnsafeFile => ModrinthErrorCode::UnsafeFile,
    }
}

fn friendly_issue_message(issue: &ModrinthPlanIssue) -> String {
    if contains_cjk(&issue.message) {
        return issue.message.clone();
    }
    generic_issue_message(issue.kind).to_string()
}

fn contains_cjk(value: &str) -> bool {
    value
        .chars()
        .any(|character| ('\u{4e00}'..='\u{9fff}').contains(&character))
}

fn generic_issue_message(kind: ModrinthPlanIssueKind) -> &'static str {
    match kind {
        ModrinthPlanIssueKind::Missing => "安装计划缺少必要的模组文件或依赖。",
        ModrinthPlanIssueKind::Unresolved => "依赖解析未完成，请检查网络后重新生成安装计划。",
        ModrinthPlanIssueKind::Incompatible => "所选版本与当前 Minecraft 版本或模组加载器不兼容。",
        ModrinthPlanIssueKind::Conflict => "安装计划存在模组冲突，请先处理冲突后重试。",
        ModrinthPlanIssueKind::Cycle => "检测到循环依赖，无法生成安装计划。",
        ModrinthPlanIssueKind::ResourceLimit => "依赖数量或层级超过限制，无法生成安装计划。",
        ModrinthPlanIssueKind::UnsafeFile => "下载文件名或目标路径不安全，已停止安装。",
    }
}

fn required_confirmation_message(replacements: &[ModrinthReplacement]) -> String {
    if replacements.len() == 1 {
        return replacements[0].reason.clone();
    }
    let items = replacements
        .iter()
        .map(|replacement| {
            format!(
                "{} {} -> {}",
                replacement.project_name,
                replacement.installed_version_number,
                replacement.target_version_number
            )
        })
        .collect::<Vec<_>>()
        .join("；");
    format!(
        "以下 {} 项版本替换需要逐项确认：{items}",
        replacements.len()
    )
}

fn replacement_key(
    project_id: &str,
    installed_version_id: &str,
    target_version_id: &str,
) -> (String, String, String) {
    (
        project_id.to_ascii_lowercase(),
        installed_version_id.to_ascii_lowercase(),
        target_version_id.to_ascii_lowercase(),
    )
}

fn validate_replacement_snapshots(
    game_root: &Path,
    store: &ManagedFileStore,
    plan: &ModrinthPlan,
    cancel: &CancelToken,
) -> ModrinthResult<()> {
    if plan.replacements.is_empty() && plan.plan_token.is_empty() {
        return Ok(());
    }
    let installed = ModrinthInstalledMods::inspect(game_root, store, cancel)?;
    for replacement in &plan.replacements {
        let unmanaged_replacement = replacement.installed_sha256.is_some()
            && replacement.installed_expected_sha256.is_none()
            && replacement.installed_applied_sha256.is_none();
        let state = installed
            .project_states(&replacement.project_id)
            .iter()
            .find(|state| {
                state
                    .actual_relative_path
                    .eq_ignore_ascii_case(&replacement.installed_relative_path)
                    && state
                        .version_id
                        .eq_ignore_ascii_case(&replacement.installed_version_id)
            });
        let matches = if unmanaged_replacement {
            let key = replacement.installed_relative_path.to_ascii_lowercase();
            let actual_sha256 = replacement.installed_sha256.as_deref();
            let enabled = !replacement
                .installed_file_name
                .to_ascii_lowercase()
                .ends_with(".disabled");
            installed.unmanaged_paths.contains(&key)
                && !installed.record_owners.contains_key(&key)
                && installed.unmanaged_sha256.get(&key).map(String::as_str) == actual_sha256
                && replacement.installed_enabled == enabled
                && replacement.installed_status
                    == if enabled {
                        ModrinthInstalledFileStatus::Healthy
                    } else {
                        ModrinthInstalledFileStatus::Disabled
                    }
        } else {
            state.is_some_and(|state| {
                state.exists == replacement.installed_sha256.is_some()
                    && state.actual_sha256 == replacement.installed_sha256
                    && state.enabled == replacement.installed_enabled
                    && state.status == replacement.installed_status
                    && !state.duplicate
                    && Some(state.expected_sha256.as_str())
                        == replacement.installed_expected_sha256.as_deref()
                    && Some(state.applied_sha256.as_str())
                        == replacement.installed_applied_sha256.as_deref()
            })
        };
        if !matches {
            let current_status = state
                .map(|state| format!("{:?}", state.status))
                .unwrap_or_else(|| "missing".to_string());
            return Err(ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                format!(
                    "replacement state changed for project {} ({} -> {}); expected {:?}, current {}",
                    replacement.project_id,
                    replacement.installed_version_id,
                    replacement.target_version_id,
                    replacement.installed_status,
                    current_status
                ),
            )
            .with_user_message(
                ModrinthErrorCode::ReplacementConfirmationStale,
                format!(
                    "{} 的安装状态在确认后发生变化，请重新生成安装计划并确认。",
                    replacement.project_name
                ),
            ));
        }
    }

    let expected_old_paths = plan
        .replacements
        .iter()
        .filter(|replacement| replacement.installed_sha256.is_some())
        .map(|replacement| replacement.installed_relative_path.to_ascii_lowercase())
        .collect::<HashSet<_>>();
    for item in &plan.download_items {
        let key = item.relative_path.to_ascii_lowercase();
        if !expected_old_paths.contains(&key) && installed.actual_paths.contains(&key) {
            let expected_owner = format!("{MODRINTH_OWNER_PREFIX}{}", item.project_id);
            let same_owner_managed = store.files.iter().any(|record| {
                record
                    .relative_path
                    .eq_ignore_ascii_case(&item.relative_path)
                    && record.owner.eq_ignore_ascii_case(&expected_owner)
            });
            if same_owner_managed {
                return Err(ModrinthError::new(
                    TaskErrorCode::InvalidPlan,
                    format!(
                        "target path appeared after confirmation: {}",
                        item.relative_path
                    ),
                )
                .with_user_message(
                    ModrinthErrorCode::ReplacementConfirmationStale,
                    format!(
                        "{} 的目标位置在确认后出现新文件，请重新生成安装计划并确认。",
                        item.filename
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn scan_after_install(game_root: &Path) -> (Option<ModScanReport>, Option<String>) {
    match scan_instance_mods(game_root) {
        Ok(report) => (Some(report), None),
        Err(error) => (None, Some(format!("{error:#}"))),
    }
}

fn recover_pending_transactions(game_root: &Path) -> ModrinthResult<()> {
    let transaction_dir = game_root.join(".mossbridge-tx");
    if fs::symlink_metadata(&transaction_dir).is_err() {
        return Ok(());
    }
    FileTransaction::recover(game_root)
        .map(|_| ())
        .map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Io,
                format!("recover interrupted Modrinth transaction: {error:#}"),
            )
        })
}

fn plan_issue_from_error(
    error: ModrinthError,
    dependency: Option<&ModrinthDependency>,
    project_id: Option<&str>,
    version_id: Option<&str>,
    blocking: bool,
) -> ModrinthPlanIssue {
    let kind = match error.code() {
        TaskErrorCode::NotFound => ModrinthPlanIssueKind::Missing,
        TaskErrorCode::InvalidPlan => ModrinthPlanIssueKind::Incompatible,
        TaskErrorCode::Security => ModrinthPlanIssueKind::UnsafeFile,
        _ => ModrinthPlanIssueKind::Unresolved,
    };
    let mut issue = plan_issue(
        kind,
        dependency,
        project_id,
        version_id,
        error.message().to_string(),
        blocking,
    );
    issue.code = Some(match error.code() {
        TaskErrorCode::NotFound => ModrinthErrorCode::NotFound,
        TaskErrorCode::InvalidPlan => ModrinthErrorCode::InvalidPlan,
        TaskErrorCode::Security => ModrinthErrorCode::UnsafeFile,
        TaskErrorCode::DependencyFailed => ModrinthErrorCode::DependencyConflict,
        TaskErrorCode::Cancelled => ModrinthErrorCode::Cancelled,
        TaskErrorCode::Io => ModrinthErrorCode::Io,
        _ => ModrinthErrorCode::Other,
    });
    issue.technical_details = Some(error.message().to_string());
    issue
}

fn replacement_action_label(replacement_type: ModrinthReplacementType) -> &'static str {
    match replacement_type {
        ModrinthReplacementType::Upgrade => "升级",
        ModrinthReplacementType::Downgrade => "降级",
        ModrinthReplacementType::Reinstall => "重新安装",
        ModrinthReplacementType::DependencyReplacement => "替换依赖版本",
    }
}

fn classify_replacement_type(
    target: &ModrinthVersion,
    installed: &ModrinthVersion,
) -> ModrinthReplacementType {
    if target.id.eq_ignore_ascii_case(&installed.id) {
        return ModrinthReplacementType::Reinstall;
    }
    if !target.date_published.trim().is_empty() && !installed.date_published.trim().is_empty() {
        match target.date_published.cmp(&installed.date_published) {
            Ordering::Greater => return ModrinthReplacementType::Upgrade,
            Ordering::Less => return ModrinthReplacementType::Downgrade,
            Ordering::Equal => {}
        }
    }
    classify_replacement_type_by_number(&target.version_number, &installed.version_number)
}

fn classify_replacement_type_by_number(target: &str, installed: &str) -> ModrinthReplacementType {
    match compare_version_numbers(target, installed) {
        Ordering::Less => ModrinthReplacementType::Downgrade,
        Ordering::Greater | Ordering::Equal => ModrinthReplacementType::Upgrade,
    }
}

fn compare_version_numbers(left: &str, right: &str) -> Ordering {
    fn tokens(value: &str) -> Vec<(bool, String)> {
        let mut result = Vec::new();
        let mut current = String::new();
        let mut current_digits = None;
        for character in value.chars() {
            if !character.is_ascii_alphanumeric() {
                if let Some(digits) = current_digits.take() {
                    result.push((digits, std::mem::take(&mut current)));
                }
                continue;
            }
            let digits = character.is_ascii_digit();
            if current_digits.is_some_and(|existing| existing != digits) {
                result.push((
                    current_digits.unwrap_or(false),
                    std::mem::take(&mut current),
                ));
            }
            current_digits = Some(digits);
            current.push(character.to_ascii_lowercase());
        }
        if let Some(digits) = current_digits {
            result.push((digits, current));
        }
        result
    }

    let left_tokens = tokens(left);
    let right_tokens = tokens(right);
    for (left, right) in left_tokens.iter().zip(&right_tokens) {
        let ordering = match (left.0, right.0) {
            (true, true) => {
                let left_number = left.1.trim_start_matches('0');
                let right_number = right.1.trim_start_matches('0');
                left_number
                    .len()
                    .cmp(&right_number.len())
                    .then_with(|| left_number.cmp(right_number))
            }
            _ => left.1.cmp(&right.1),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    left_tokens.len().cmp(&right_tokens.len())
}

fn hash_text(value: &str) -> String {
    hex::encode(Sha256::digest(value.as_bytes()))
}

fn replacement_confirmation_token(
    replacement: &ModrinthReplacement,
    options: &ModrinthPlanOptions,
) -> String {
    let mut canonical = String::new();
    for value in [
        "mossbridge-modrinth-replacement-v1",
        options.game_version.as_str(),
        options.loader.as_str(),
        replacement.project_id.as_str(),
        replacement.installed_version_id.as_str(),
        replacement.target_version_id.as_str(),
        replacement.installed_file_name.as_str(),
        replacement.target_file_name.as_str(),
        replacement.installed_relative_path.as_str(),
        replacement.target_relative_path.as_str(),
        replacement.installed_sha256.as_deref().unwrap_or(""),
        replacement
            .installed_expected_sha256
            .as_deref()
            .unwrap_or(""),
        replacement
            .installed_applied_sha256
            .as_deref()
            .unwrap_or(""),
        replacement.target_sha1.as_deref().unwrap_or(""),
        replacement.target_sha512.as_deref().unwrap_or(""),
        replacement.replacement_type.as_str(),
    ] {
        canonical.push_str(value);
        canonical.push('\n');
    }
    canonical.push_str(if replacement.installed_enabled {
        "enabled\n"
    } else {
        "disabled\n"
    });
    canonical.push_str(if replacement.can_confirm {
        "confirmable\n"
    } else {
        "blocked\n"
    });
    canonical.push_str(&replacement.target_size.to_string());
    canonical.push('\n');
    hash_text(&canonical)
}

fn compute_plan_token(plan: &ModrinthPlan, options: &ModrinthPlanOptions) -> String {
    let mut canonical = String::new();
    canonical.push_str("mossbridge-modrinth-plan-v1\n");
    canonical.push_str(&options.game_version);
    canonical.push('\n');
    canonical.push_str(&options.loader);
    canonical.push('\n');
    canonical.push_str(options.loader_version.as_deref().unwrap_or(""));
    canonical.push('\n');
    match options.java_major {
        Some(major) => canonical.push_str(&major.to_string()),
        None => canonical.push_str("none"),
    }
    canonical.push('\n');
    canonical.push_str(mod_environment_token(options.side));
    canonical.push('\n');
    canonical.push_str(&hash_text(
        &serde_json::to_string(&plan.environment).unwrap_or_default(),
    ));
    canonical.push('\n');
    canonical.push_str(&plan.compatibility_fingerprint);
    canonical.push('\n');
    canonical.push_str(&hash_text(
        &serde_json::to_string(&plan.compatibility_context).unwrap_or_default(),
    ));
    canonical.push('\n');
    canonical.push_str(&format!(
        "{}\n{}\n{}\n{}\n",
        options.release_policy.beta,
        options.release_policy.alpha,
        options.max_depth,
        options.max_entries
    ));
    if let Some(primary) = &plan.primary {
        canonical.push_str(&format!(
            "primary|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}\n",
            primary.project_id,
            primary.version_id,
            primary.version_number,
            primary.version_type.as_str(),
            primary.filename,
            primary.relative_path,
            primary.file.url,
            primary.file.size,
            primary.file.hashes.sha1.as_deref().unwrap_or(""),
            primary.file.hashes.sha512.as_deref().unwrap_or(""),
            primary.depth
        ));
    }
    for collection in [
        &plan.required,
        &plan.optional,
        &plan.embedded,
        &plan.satisfied,
    ] {
        for entry in collection {
            canonical.push_str(&format!(
                "entry|{}|{}|{}|{}\n",
                entry.project_id, entry.version_id, entry.relative_path, entry.file.url
            ));
        }
    }
    for entry in &plan.satisfied {
        canonical.push_str(&format!(
            "satisfied|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}\n",
            entry.project_id,
            entry.version_id,
            entry.version_number,
            entry.version_type.as_str(),
            entry.filename,
            entry.relative_path,
            entry.file.url,
            entry.file.size,
            entry.file.hashes.sha1.as_deref().unwrap_or(""),
            entry.file.hashes.sha512.as_deref().unwrap_or(""),
            entry.depth
        ));
    }
    for item in &plan.download_items {
        canonical.push_str(&format!(
            "download|{}|{}|{}|{}|{}|{}\n",
            item.project_id,
            item.version_id,
            item.relative_path,
            item.size,
            item.sha1.as_deref().unwrap_or(""),
            item.sha512.as_deref().unwrap_or("")
        ));
    }
    for replacement in &plan.replacements {
        canonical.push_str(&format!(
            "replacement|{}|{}|{}|{}|{}\n",
            replacement.project_id,
            replacement.installed_version_id,
            replacement.target_version_id,
            replacement.can_confirm,
            replacement.confirmation_token
        ));
    }
    for issue in plan.blocking_issues() {
        canonical.push_str(&format!(
            "issue|{}|{}|{}|{}|{}\n",
            issue.kind.as_str(),
            issue.project_id.as_deref().unwrap_or(""),
            issue.version_id.as_deref().unwrap_or(""),
            issue.message,
            issue.technical_details.as_deref().unwrap_or("")
        ));
    }
    hash_text(&canonical)
}

fn finalize_plan(plan: &mut ModrinthPlan, options: &ModrinthPlanOptions) {
    plan.environment = ModrinthPlanEnvironment::from(options);
    plan.requires_confirmation = !plan.replacements.is_empty();
    plan.plan_token = compute_plan_token(plan, options);
}

pub fn refresh_plan_token(
    plan: &mut ModrinthPlan,
    options: &ModrinthPlanOptions,
) -> ModrinthResult<()> {
    validate_plan_options(options)?;
    finalize_plan(plan, options);
    Ok(())
}

fn mod_environment_token(side: ModEnvironment) -> &'static str {
    match side {
        ModEnvironment::Client => "client",
        ModEnvironment::Server => "server",
        ModEnvironment::Both => "both",
    }
}

#[derive(Serialize)]
struct CompatibilityFingerprintChange<'a> {
    kind: ModChangeKind,
    relative_path: &'a str,
    previous_relative_path: Option<&'a str>,
    mod_id: Option<&'a str>,
    mod_name: Option<&'a str>,
    previous_version: Option<&'a str>,
    resulting_version: Option<&'a str>,
}

#[derive(Serialize)]
struct CompatibilityFingerprintMaterial<'a> {
    minecraft_version: Option<&'a str>,
    loader: Option<&'a LoaderRef>,
    before: &'a ModCompatibilityReport,
    after: &'a ModCompatibilityReport,
    introduced_issues: &'a [ModCompatibilityIssue],
    resolved_issues: &'a [ModCompatibilityIssue],
    changes: Vec<CompatibilityFingerprintChange<'a>>,
}

pub fn compatibility_fingerprint(preview: &ModChangePreview) -> String {
    let mut before = preview.before.clone();
    let mut after = preview.after.clone();
    before.instance_id.clear();
    after.instance_id.clear();
    let hint_key = |hint: &crate::mod_compatibility::ModrinthDependencyHint| {
        serde_json::to_string(hint).unwrap_or_default()
    };
    let issue_key =
        |issue: &ModCompatibilityIssue| serde_json::to_string(issue).unwrap_or_default();
    before.dependency_hints.sort_by_key(hint_key);
    after.dependency_hints.sort_by_key(hint_key);
    before.issues.sort_by_key(issue_key);
    after.issues.sort_by_key(issue_key);
    let mut introduced_issues = preview.introduced_issues.clone();
    let mut resolved_issues = preview.resolved_issues.clone();
    introduced_issues.sort_by_key(issue_key);
    resolved_issues.sort_by_key(issue_key);
    let mut changes = preview
        .changes
        .iter()
        .map(|change| CompatibilityFingerprintChange {
            kind: change.kind,
            relative_path: &change.relative_path,
            previous_relative_path: change.previous_relative_path.as_deref(),
            mod_id: change.mod_id.as_deref(),
            mod_name: change.mod_name.as_deref(),
            previous_version: change.previous_version.as_deref(),
            resulting_version: change.resulting_version.as_deref(),
        })
        .collect::<Vec<_>>();
    changes.sort_by(|left, right| {
        format!("{:?}", left.kind)
            .cmp(&format!("{:?}", right.kind))
            .then_with(|| left.relative_path.cmp(right.relative_path))
            .then_with(|| {
                left.previous_relative_path
                    .cmp(&right.previous_relative_path)
            })
            .then_with(|| left.mod_id.cmp(&right.mod_id))
            .then_with(|| left.resulting_version.cmp(&right.resulting_version))
    });
    let material = CompatibilityFingerprintMaterial {
        minecraft_version: preview.minecraft_version.as_deref(),
        loader: preview.loader.as_ref(),
        before: &before,
        after: &after,
        introduced_issues: &introduced_issues,
        resolved_issues: &resolved_issues,
        changes,
    };
    let bytes =
        serde_json::to_vec(&material).unwrap_or_else(|_| format!("{:?}", preview).into_bytes());
    hash_text(&String::from_utf8_lossy(&bytes))
}

fn plan_loader_kind(loader: &str) -> Option<LoaderKind> {
    match loader.trim().to_ascii_lowercase().as_str() {
        "fabric" => Some(LoaderKind::Fabric),
        "quilt" => Some(LoaderKind::Quilt),
        "forge" => Some(LoaderKind::Forge),
        "neoforge" => Some(LoaderKind::NeoForge),
        _ => None,
    }
}

fn plan_runtime_environment(
    game_root: &Path,
    plan: &ModrinthPlan,
) -> ModrinthResult<ModRuntimeEnvironment> {
    let game_version = nonempty(Some(&plan.environment.game_version))
        .map(str::to_string)
        .or_else(|| {
            plan.primary
                .as_ref()
                .and_then(|primary| primary.game_versions.first())
                .and_then(|version| nonempty(Some(version)))
                .map(str::to_string)
        });
    let loader = nonempty(Some(&plan.environment.loader))
        .and_then(plan_loader_kind)
        .or_else(|| {
            plan.primary.as_ref().and_then(|primary| {
                primary
                    .loaders
                    .iter()
                    .find_map(|loader| plan_loader_kind(loader))
            })
        })
        .map(|kind| LoaderRef {
            kind,
            version: plan.environment.loader_version.clone().unwrap_or_default(),
        });
    let instance_id = game_root
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or("instance")
        .to_string();
    Ok(
        ModRuntimeEnvironment::new(instance_id, game_version, loader)
            .with_java_major(plan.environment.java_major)
            .with_side(plan.environment.side),
    )
}

fn build_install_change_operations(
    staging: &StagingDirectory,
    plan: &ModrinthPlan,
    files: &[InstallFile],
    cancel: &CancelToken,
) -> ModrinthResult<Vec<ModChangeOperation>> {
    ensure_not_cancelled(cancel)?;
    let mut operations = Vec::new();
    let mut matched_downloads = HashSet::new();
    for replacement in &plan.replacements {
        ensure_not_cancelled(cancel)?;
        let target_path = replacement.target_relative_path.as_str();
        let Some(index) = files.iter().position(|file| {
            file.download
                .project_id
                .eq_ignore_ascii_case(&replacement.project_id)
                && file
                    .download
                    .version_id
                    .eq_ignore_ascii_case(&replacement.target_version_id)
                && file
                    .download
                    .relative_path
                    .eq_ignore_ascii_case(target_path)
        }) else {
            return Err(ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                format!(
                    "replacement target {} ({}) is missing from the download plan",
                    target_path, replacement.target_version_id
                ),
            ));
        };
        matched_downloads.insert(index);
        let download = &files[index].download;
        let target_source = staging.path_for(&download.relative_path)?;
        let modrinth = Some(ModrinthModReference {
            project_id: download.project_id.clone(),
            version_id: Some(download.version_id.clone()),
        });
        if replacement.installed_sha256.is_some() {
            if replacement
                .installed_relative_path
                .eq_ignore_ascii_case(target_path)
            {
                operations.push(ModChangeOperation::Replace {
                    relative_path: replacement.installed_relative_path.clone(),
                    source_path: target_source,
                    enabled: None,
                    modrinth,
                });
            } else {
                operations.push(ModChangeOperation::Delete {
                    relative_path: replacement.installed_relative_path.clone(),
                });
                operations.push(ModChangeOperation::Add {
                    source_path: target_source,
                    destination: Some(target_path.to_string()),
                    enabled: None,
                    modrinth,
                });
            }
        } else {
            operations.push(ModChangeOperation::Add {
                source_path: target_source,
                destination: Some(target_path.to_string()),
                enabled: None,
                modrinth,
            });
        }
    }
    for (index, file) in files.iter().enumerate() {
        if matched_downloads.contains(&index) {
            continue;
        }
        ensure_not_cancelled(cancel)?;
        operations.push(ModChangeOperation::Add {
            source_path: staging.path_for(&file.download.relative_path)?,
            destination: Some(file.download.relative_path.clone()),
            enabled: None,
            modrinth: Some(ModrinthModReference {
                project_id: file.download.project_id.clone(),
                version_id: Some(file.download.version_id.clone()),
            }),
        });
    }
    Ok(operations)
}

fn preview_install_compatibility(
    game_root: &Path,
    staging: &StagingDirectory,
    plan: &ModrinthPlan,
    files: &[InstallFile],
    cancel: &CancelToken,
) -> ModrinthResult<ModChangePreview> {
    let environment = plan_runtime_environment(game_root, plan)?;
    let operations = build_install_change_operations(staging, plan, files, cancel)?;
    ensure_not_cancelled(cancel)?;
    preview_mod_changes(
        game_root,
        &environment,
        &operations,
        &plan.compatibility_context,
    )
    .map_err(|error| {
        let message = format!("安装前兼容性复核失败，已取消安装且未修改任何文件：{error:#}");
        ModrinthError::new(TaskErrorCode::InvalidPlan, message.clone())
            .with_user_message(ModrinthErrorCode::CompatibilityConflict, message)
    })
}

fn suggested_action_label(action: ModSuggestedAction) -> &'static str {
    match action {
        ModSuggestedAction::InstallDependency => "安装缺失的必需依赖",
        ModSuggestedAction::EnableDependency => "启用已被禁用的依赖",
        ModSuggestedAction::UpdateDependency => "更新相关依赖版本",
        ModSuggestedAction::DowngradeDependency => "降级相关依赖到兼容版本",
        ModSuggestedAction::DisableMod => "禁用冲突模组",
        ModSuggestedAction::RemoveDuplicate => "移除重复安装的模组",
        ModSuggestedAction::ChangeLoader => "切换到匹配的加载器版本",
        ModSuggestedAction::ManualReview => "人工确认版本、依赖或元数据",
    }
}

fn compatibility_gate_error(preview: &ModChangePreview) -> Option<ModrinthError> {
    let blocking = preview
        .introduced_issues
        .iter()
        .filter(|issue| issue.blocking)
        .collect::<Vec<_>>();
    if blocking.is_empty() && !preview.has_new_blocking_issues {
        return None;
    }

    let issue_details = blocking
        .iter()
        .take(8)
        .map(|issue| {
            let name = if issue.mod_name.trim().is_empty() {
                issue.mod_id.as_str()
            } else {
                issue.mod_name.as_str()
            };
            format!("{}：{}", name, issue.message.trim())
        })
        .collect::<Vec<_>>()
        .join("；");
    let mut suggestions = BTreeSet::new();
    for issue in &blocking {
        suggestions.insert(suggested_action_label(issue.suggested_action).to_string());
    }
    let blocking_dependencies = blocking
        .iter()
        .filter(|issue| {
            matches!(
                issue.code,
                ModCompatibilityIssueCode::MissingRequiredDependency
                    | ModCompatibilityIssueCode::MissingEmbeddedDependency
                    | ModCompatibilityIssueCode::DisabledRequiredDependency
            )
        })
        .filter_map(|issue| issue.related_mod_id.as_deref())
        .map(str::to_ascii_lowercase)
        .collect::<HashSet<_>>();
    for hint in &preview.after.dependency_hints {
        if blocking_dependencies.contains(&hint.target_mod_id.to_ascii_lowercase()) {
            suggestions.insert(if hint.auto_install_allowed {
                format!(
                    "安装缺失依赖“{}”（可由求解器加入安装计划）",
                    hint.target_mod_id
                )
            } else {
                format!("人工确认缺失依赖“{}”的来源", hint.target_mod_id)
            });
        }
    }
    suggestions
        .insert("改用兼容的模组版本，或联合调整受影响的已安装模组后重新生成计划".to_string());
    let issue_summary = if issue_details.is_empty() {
        "安装后存在新的阻断性兼容问题".to_string()
    } else {
        issue_details
    };
    let suggestion_summary = suggestions
        .into_iter()
        .take(8)
        .collect::<Vec<_>>()
        .join("；");
    let message = format!(
        "安装后将新增 {} 项阻断性兼容问题，已取消提交且未修改任何文件。问题：{}。替代建议：{}。",
        blocking.len().max(1),
        issue_summary,
        suggestion_summary
    );
    Some(
        ModrinthError::new(TaskErrorCode::InvalidPlan, message.clone())
            .with_user_message(ModrinthErrorCode::CompatibilityConflict, message),
    )
}

fn push_plan_issue(plan: &mut ModrinthPlan, state: &mut PlanState<'_>, issue: ModrinthPlanIssue) {
    let key = format!(
        "{}|{}|{}|{}",
        issue.kind.as_str(),
        issue.project_id.as_deref().unwrap_or_default(),
        issue.version_id.as_deref().unwrap_or_default(),
        issue.message
    );
    if !state.issue_keys.insert(key) {
        return;
    }
    match issue.kind {
        ModrinthPlanIssueKind::Missing => plan.missing.push(issue),
        ModrinthPlanIssueKind::Incompatible => plan.incompatible.push(issue),
        ModrinthPlanIssueKind::Conflict => plan.conflicts.push(issue),
        ModrinthPlanIssueKind::Cycle => plan.cycles.push(issue),
        ModrinthPlanIssueKind::Unresolved
        | ModrinthPlanIssueKind::ResourceLimit
        | ModrinthPlanIssueKind::UnsafeFile => plan.unresolved.push(issue),
    }
}

fn validate_install_downloads(
    game_root: &Path,
    plan: &ModrinthPlan,
) -> ModrinthResult<Vec<InstallFile>> {
    if plan.primary.is_none() {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            "Modrinth plan has no primary entry",
        ));
    }
    if let Some(issue) = plan.blocking_issues().next() {
        return Err(ModrinthError::new(
            TaskErrorCode::InvalidPlan,
            format!(
                "Modrinth plan is not installable: {}: {}",
                issue.kind.as_str(),
                issue.message
            ),
        ));
    }
    let mut paths = HashMap::<String, String>::new();
    let mut projects = HashMap::<String, String>::new();
    let mut files = Vec::with_capacity(plan.download_items.len());
    for item in &plan.download_items {
        let project_id = validate_install_component(&item.project_id, "project")?;
        let version_id = validate_install_component(&item.version_id, "version")?;
        let filename = sanitize_filename(&item.filename)?;
        if filename != item.filename {
            return Err(ModrinthError::new(
                TaskErrorCode::Security,
                format!(
                    "Modrinth plan filename {:?} is not sanitized",
                    item.filename
                ),
            ));
        }
        let expected_relative = format!("mods/{filename}");
        if item.relative_path != expected_relative {
            return Err(ModrinthError::new(
                TaskErrorCode::Security,
                format!(
                    "Modrinth plan path {:?} must be exactly {expected_relative:?}",
                    item.relative_path
                ),
            ));
        }
        let url = validate_download_url(&item.url)?;
        let sha1 = validate_optional_hash(item.sha1.as_deref(), 40, "SHA-1")?;
        let sha512 = validate_optional_hash(item.sha512.as_deref(), 128, "SHA-512")?;
        if sha1.is_none() && sha512.is_none() {
            return Err(ModrinthError::new(
                TaskErrorCode::Security,
                format!("Modrinth plan file {} has no digest", item.filename),
            ));
        }
        let path_key = item.relative_path.to_ascii_lowercase();
        if paths.insert(path_key, project_id.to_string()).is_some() {
            return Err(ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                format!(
                    "Modrinth plan contains duplicate path {}",
                    item.relative_path
                ),
            ));
        }
        if let Some(existing) = projects.insert(project_id.to_string(), version_id.to_string())
            && !existing.eq_ignore_ascii_case(version_id)
        {
            return Err(ModrinthError::new(
                TaskErrorCode::InvalidPlan,
                format!("Modrinth plan contains two versions of project {project_id}"),
            ));
        }

        let download = ModrinthDownload {
            project_id: project_id.to_string(),
            version_id: version_id.to_string(),
            filename,
            relative_path: item.relative_path.clone(),
            url,
            size: item.size,
            sha1,
            sha512,
        };
        paths::safe_destination_for_inspection(game_root, &download.relative_path).map_err(
            |error| {
                ModrinthError::new(
                    TaskErrorCode::Security,
                    format!(
                        "inspect Modrinth destination {}: {error:#}",
                        download.relative_path
                    ),
                )
            },
        )?;
        files.push(InstallFile { download });
    }
    Ok(files)
}

fn validate_install_component<'a>(value: &'a str, label: &str) -> ModrinthResult<&'a str> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > MAX_LOOKUP_ID_BYTES
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    {
        return Err(ModrinthError::new(
            TaskErrorCode::Security,
            format!("Modrinth plan has an invalid {label} id"),
        ));
    }
    Ok(value)
}

fn check_install_destination(
    game_root: &Path,
    store: &ManagedFileStore,
    plan: &ModrinthPlan,
    file: &InstallFile,
    cancel: &CancelToken,
) -> ModrinthResult<()> {
    let owner = format!("{MODRINTH_OWNER_PREFIX}{}", file.download.project_id);
    let record = store.files.iter().find(|record| {
        record
            .relative_path
            .eq_ignore_ascii_case(&file.download.relative_path)
    });
    let destination =
        paths::safe_destination_for_inspection(game_root, &file.download.relative_path).map_err(
            |error| {
                ModrinthError::new(
                    TaskErrorCode::Security,
                    format!(
                        "inspect Modrinth destination {}: {error:#}",
                        file.download.relative_path
                    ),
                )
            },
        )?;
    let metadata = match fs::symlink_metadata(&destination) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(ModrinthError::new(
                TaskErrorCode::Io,
                format!("inspect {}: {error}", destination.display()),
            ));
        }
    };

    let Some(record) = record else {
        if let Some(metadata) = metadata {
            let unmanaged_replacement = plan.replacements.iter().find(|replacement| {
                replacement.installed_sha256.is_some()
                    && replacement.installed_expected_sha256.is_none()
                    && replacement.installed_applied_sha256.is_none()
                    && replacement
                        .installed_relative_path
                        .eq_ignore_ascii_case(&file.download.relative_path)
            });
            let Some(replacement) = unmanaged_replacement else {
                return Err(ModrinthError::new(
                    TaskErrorCode::Security,
                    format!(
                        "refusing to take over unowned file {}",
                        file.download.relative_path
                    ),
                ));
            };
            if paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
                return Err(ModrinthError::new(
                    TaskErrorCode::Security,
                    format!(
                        "unmanaged replacement destination {} is not a regular file",
                        destination.display()
                    ),
                )
                .with_user_message(
                    ModrinthErrorCode::ReplacementConfirmationStale,
                    format!(
                        "{} 在确认后不再是普通文件，请重新生成安装计划并确认。",
                        replacement.installed_file_name
                    ),
                ));
            }
            let actual =
                download::hash_file_sha256_with_cancel(&destination, cancel).map_err(|error| {
                    ModrinthError::new(
                        TaskErrorCode::Io,
                        format!(
                            "hash unmanaged replacement {}: {error:#}",
                            destination.display()
                        ),
                    )
                })?;
            if replacement
                .installed_sha256
                .as_deref()
                .is_none_or(|expected| !actual.eq_ignore_ascii_case(expected))
            {
                return Err(ModrinthError::new(
                    TaskErrorCode::Security,
                    format!(
                        "unmanaged replacement {} changed after confirmation",
                        file.download.relative_path
                    ),
                )
                .with_user_message(
                    ModrinthErrorCode::ReplacementConfirmationStale,
                    format!(
                        "手动模组 {} 的文件在确认后发生变化，请重新生成安装计划并确认。",
                        replacement.installed_file_name
                    ),
                ));
            }
            return Ok(());
        }
        return Ok(());
    };

    if !record.owner.eq_ignore_ascii_case(&owner) {
        return Err(ModrinthError::new(
            TaskErrorCode::Security,
            format!(
                "refusing to overwrite {} owned by {} with {}",
                file.download.relative_path, record.owner, owner
            ),
        ));
    }
    if record.protection == FileProtection::UserData {
        return Err(ModrinthError::new(
            TaskErrorCode::Security,
            format!(
                "refusing to overwrite user-protected managed file {}",
                file.download.relative_path
            ),
        ));
    }
    let Some(metadata) = metadata else {
        return Ok(());
    };
    if paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
        return Err(ModrinthError::new(
            TaskErrorCode::Security,
            format!(
                "Modrinth destination {} is not a regular file",
                destination.display()
            ),
        ));
    }
    let actual = download::hash_file_sha256_with_cancel(&destination, cancel).map_err(|error| {
        ModrinthError::new(
            TaskErrorCode::Io,
            format!(
                "hash existing managed file {}: {error:#}",
                destination.display()
            ),
        )
    })?;
    if !actual.eq_ignore_ascii_case(&record.applied_sha256) {
        return Err(ModrinthError::new(
            TaskErrorCode::Security,
            format!(
                "refusing to overwrite user-modified managed file {}",
                file.download.relative_path
            ),
        ));
    }
    Ok(())
}

fn install_skips(plan: &ModrinthPlan) -> Vec<ModrinthInstallSkip> {
    let mut skips = Vec::new();
    for entry in &plan.optional {
        skips.push(ModrinthInstallSkip {
            relative_path: entry.relative_path.clone(),
            project_id: entry.project_id.clone(),
            version_id: entry.version_id.clone(),
            reason: "optional dependency requires explicit user selection".to_string(),
        });
    }
    for entry in &plan.embedded {
        skips.push(ModrinthInstallSkip {
            relative_path: entry.relative_path.clone(),
            project_id: entry.project_id.clone(),
            version_id: entry.version_id.clone(),
            reason: "dependency is embedded in another mod and is not downloaded".to_string(),
        });
    }
    for entry in &plan.satisfied {
        skips.push(ModrinthInstallSkip {
            relative_path: entry.relative_path.clone(),
            project_id: entry.project_id.clone(),
            version_id: entry.version_id.clone(),
            reason: "dependency is already installed".to_string(),
        });
    }
    skips
}

fn download_error(relative_path: &str, error: DownloadError) -> ModrinthError {
    let code = error.code();
    ModrinthError::new(code, format!("download {relative_path} failed: {error}"))
}

fn ensure_not_cancelled(cancel: &CancelToken) -> ModrinthResult<()> {
    if cancel.is_cancelled() {
        Err(ModrinthError::new(
            TaskErrorCode::Cancelled,
            "Modrinth installation was cancelled",
        ))
    } else {
        Ok(())
    }
}

fn ensure_query_not_cancelled(cancel: &CancelToken) -> ModrinthResult<()> {
    if cancel.is_cancelled() {
        Err(query_cancelled_error())
    } else {
        Ok(())
    }
}

fn query_cancelled_error() -> ModrinthError {
    ModrinthError::new(TaskErrorCode::Cancelled, "Modrinth request was cancelled")
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mod_test_support::write_jar_entries;
    use crate::mods::ModSource;
    use crate::ownership::{ManagedFileRecord, ManagedFileStore};
    use crate::task::task_error_code;
    use reqwest::blocking::Client;
    use serde_json::{Value, json};
    use sha1::Sha1;
    use sha2::{Digest, Sha256, Sha512};
    use std::collections::HashMap;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    struct TestResponse {
        status: u16,
        body: Vec<u8>,
        headers: Vec<(String, String)>,
    }

    #[test]
    fn tauri_models_accept_snake_case_and_emit_camel_case() {
        let hit: ModrinthSearchHit = serde_json::from_value(json!({
            "project_id": "P1",
            "project_type": "mod",
            "title": "Example",
            "icon_url": "https://cdn.example/icon.png",
            "date_modified": "2026-01-02T03:04:05Z",
            "client_side": "required",
            "server_side": "optional"
        }))
        .expect("parse snake_case search hit");
        let hit_value = serde_json::to_value(&hit).expect("serialize search hit");
        assert_eq!(hit_value["projectId"], "P1");
        assert_eq!(hit_value["iconUrl"], "https://cdn.example/icon.png");
        assert!(hit_value.get("project_id").is_none());

        let version: ModrinthVersion = serde_json::from_value(json!({
            "id": "V1",
            "project_id": "P1",
            "version_number": "1.0.0",
            "version_type": "release",
            "game_versions": ["1.21.1"],
            "loaders": ["fabric"],
            "date_published": "2026-01-02T03:04:05Z",
            "files": []
        }))
        .expect("parse snake_case version");
        let version_value = serde_json::to_value(&version).expect("serialize version");
        assert_eq!(version_value["projectId"], "P1");
        assert_eq!(version_value["versionNumber"], "1.0.0");
        assert_eq!(version_value["gameVersions"][0], "1.21.1");

        let plan = ModrinthPlan {
            total_bytes: 42,
            download_items: vec![ModrinthDownload {
                project_id: "P1".to_string(),
                version_id: "V1".to_string(),
                filename: "example.jar".to_string(),
                relative_path: "mods/example.jar".to_string(),
                url: "https://cdn.example/example.jar".to_string(),
                size: 42,
                sha1: None,
                sha512: None,
            }],
            ..ModrinthPlan::default()
        };
        let plan_value = serde_json::to_value(&plan).expect("serialize plan");
        assert_eq!(plan_value["totalBytes"], 42);
        assert_eq!(
            plan_value["downloadItems"][0]["relativePath"],
            "mods/example.jar"
        );

        let report = ModrinthInstallReport {
            installed: vec![ModrinthInstalledFile {
                relative_path: "mods/example.jar".to_string(),
                project_id: "P1".to_string(),
                version_id: "V1".to_string(),
                sha256: "a".repeat(64),
                size: 42,
            }],
            ownership_revision: 3,
            ..ModrinthInstallReport::default()
        };
        let report_value = serde_json::to_value(&report).expect("serialize report");
        assert_eq!(
            report_value["installed"][0]["relativePath"],
            "mods/example.jar"
        );
        assert_eq!(report_value["ownershipRevision"], 3);

        let issue = ModrinthPlanIssue {
            kind: ModrinthPlanIssueKind::Conflict,
            project_id: Some("P1".to_string()),
            version_id: Some("V1".to_string()),
            dependency_type: Some(ModrinthDependencyType::Required),
            message: "conflict".to_string(),
            blocking: true,
            code: Some(ModrinthErrorCode::InvalidPlan),
            technical_details: Some("details".to_string()),
        };
        let issue_value = serde_json::to_value(&issue).expect("serialize plan issue");
        assert_eq!(issue_value["projectId"], "P1");
        assert_eq!(issue_value["dependencyType"], "required");
        assert_eq!(issue_value["technicalDetails"], "details");
        let round_trip: ModrinthPlanIssue =
            serde_json::from_value(issue_value.clone()).expect("deserialize camelCase issue");
        assert_eq!(round_trip.project_id.as_deref(), Some("P1"));
        assert_eq!(round_trip.version_id.as_deref(), Some("V1"));
        assert_eq!(
            round_trip.dependency_type,
            Some(ModrinthDependencyType::Required)
        );
        assert_eq!(round_trip.technical_details.as_deref(), Some("details"));
        let legacy: ModrinthPlanIssue = serde_json::from_value(json!({
            "kind": "conflict",
            "project_id": "P1",
            "version_id": "V1",
            "dependency_type": "required",
            "message": "conflict",
            "blocking": true,
            "code": "invalid_plan",
            "technical_details": "details"
        }))
        .expect("deserialize snake_case issue");
        assert_eq!(legacy.project_id.as_deref(), Some("P1"));
        assert_eq!(legacy.technical_details.as_deref(), Some("details"));
    }

    #[test]
    fn plan_token_tracks_environment_fingerprint_and_satisfied_entries() {
        let item = download_item(
            "A",
            "a1",
            "A-a1.jar",
            "https://cdn.modrinth.com/data/A/versions/a1/A-a1.jar".to_string(),
            b"token-plan-bytes",
        );
        let mut plan = manual_plan(vec![item]);
        let mut options = ModrinthPlanOptions::new("1.21.1", "fabric");
        let serialized_options =
            serde_json::to_value(options.clone().with_version_override("A", "a1"))
                .expect("serialize plan options");
        assert!(serialized_options.get("versionOverrides").is_none());
        assert!(serialized_options.get("version_overrides").is_none());
        let decoded_options: ModrinthPlanOptions = serde_json::from_value(json!({
            "game_version": "1.21.1",
            "loader": "fabric"
        }))
        .expect("deserialize plan options without overrides");
        assert!(decoded_options.version_overrides.is_empty());
        refresh_plan_token(&mut plan, &options).expect("baseline plan token");
        let baseline = plan.plan_token.clone();
        assert!(!baseline.is_empty());

        let refresh = |plan: &mut ModrinthPlan, options: &ModrinthPlanOptions| {
            refresh_plan_token(plan, options).expect("refresh plan token");
            plan.plan_token.clone()
        };
        let mut previous = baseline.clone();
        options.java_major = Some(21);
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        assert_eq!(plan.environment.java_major, Some(21));
        previous = next;

        options.loader_version = Some("0.16.14".to_string());
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        assert_eq!(plan.environment.loader_version.as_deref(), Some("0.16.14"));
        previous = next;

        options.side = ModEnvironment::Server;
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        assert_eq!(plan.environment.side, ModEnvironment::Server);
        previous = next;

        options.game_version = "1.21.4".to_string();
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        previous = next;

        options.loader = "neoforge".to_string();
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        previous = next;

        options.release_policy = ModrinthReleasePolicy::release_only().with_beta();
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        previous = next;

        options.max_depth = 8;
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        previous = next;

        options.max_entries = 64;
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        previous = next;

        plan.compatibility_fingerprint = "a".repeat(64);
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        previous = next;
        plan.compatibility_fingerprint = "b".repeat(64);
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        previous = next;

        plan.compatibility_context.trusted_project_mappings.push(
            crate::mod_compatibility::ModrinthProjectMapping {
                mod_id: "example".to_string(),
                project_id: "A".to_string(),
                version_id: Some("a1".to_string()),
                source: crate::mod_compatibility::ModrinthMappingSource::UserConfirmed,
            },
        );
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        previous = next;

        let mut satisfied = plan.primary.clone().expect("primary entry");
        satisfied.project_id = "B".to_string();
        satisfied.version_id = "b1".to_string();
        satisfied.version_number = "1.0.0".to_string();
        satisfied.filename = "B-b1.jar".to_string();
        satisfied.relative_path = "mods/B-b1.jar".to_string();
        satisfied.file.filename = "B-b1.jar".to_string();
        satisfied.file.url = "https://cdn.modrinth.com/data/B/versions/b1/B-b1.jar".to_string();
        plan.satisfied.push(satisfied);
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        previous = next;

        plan.satisfied[0].version_number = "2.0.0".to_string();
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        previous = next;

        plan.satisfied[0].file.hashes.sha512 = Some("c".repeat(128));
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        previous = next;

        plan.satisfied[0].file.size += 1;
        let next = refresh(&mut plan, &options);
        assert_ne!(next, previous);
        assert_ne!(next, baseline);
        let mut tampered_environment = plan.clone();
        tampered_environment.environment.java_major = Some(8);
        assert_ne!(
            compute_plan_token(&tampered_environment, &options),
            plan.plan_token
        );

        let mut install_plan = manual_plan(vec![download_item(
            "A",
            "a1",
            "A-a1.jar",
            "https://cdn.modrinth.com/data/A/versions/a1/A-a1.jar".to_string(),
            b"authorize-token-bytes",
        )]);
        let default_options = ModrinthPlanOptions::new("1.21.1", "fabric");
        refresh_plan_token(&mut install_plan, &default_options).expect("install plan token");
        ModrinthClient::authorize_install(
            &install_plan,
            &ModrinthInstallAuthorization {
                plan_token: Some("0".repeat(64)),
                replacement_confirmations: Vec::new(),
            },
        )
        .expect_err("mismatched token must be rejected even without replacements");
        ModrinthClient::authorize_install(
            &install_plan,
            &ModrinthInstallAuthorization {
                plan_token: Some(install_plan.plan_token.clone()),
                replacement_confirmations: Vec::new(),
            },
        )
        .expect("matching token accepted");
        ModrinthClient::authorize_install(&install_plan, &ModrinthInstallAuthorization::default())
            .expect("legacy empty authorization remains accepted when token exists");
        install_plan.plan_token.clear();
        let empty_error = ModrinthClient::authorize_install(
            &install_plan,
            &ModrinthInstallAuthorization::default(),
        )
        .expect_err("empty plan token must be rejected");
        assert_eq!(
            empty_error.code,
            ModrinthErrorCode::ReplacementConfirmationStale
        );
    }

    impl TestResponse {
        fn bytes(bytes: &[u8]) -> Self {
            Self {
                status: 200,
                body: bytes.to_vec(),
                headers: Vec::new(),
            }
        }

        fn json(value: Value) -> Self {
            Self {
                status: 200,
                body: serde_json::to_vec(&value).expect("serialize test response"),
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            }
        }

        fn not_found() -> Self {
            Self {
                status: 404,
                body: b"{\"error\":\"not found\",\"description\":\"not found\"}".to_vec(),
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
            }
        }
    }

    type TestHandler = dyn Fn(&str, usize) -> TestResponse + Send + Sync + 'static;

    struct SharedTestState {
        handler: Option<Arc<TestHandler>>,
        counts: HashMap<String, usize>,
        requests: Vec<String>,
    }

    struct SharedTestServer {
        address: SocketAddr,
        state: Mutex<SharedTestState>,
    }

    impl SharedTestServer {
        fn shared() -> Arc<Self> {
            static SHARED: OnceLock<Arc<SharedTestServer>> = OnceLock::new();
            Arc::clone(SHARED.get_or_init(|| {
                let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
                let address = listener.local_addr().expect("server address");
                let shared = Arc::new(Self {
                    address,
                    state: Mutex::new(SharedTestState {
                        handler: None,
                        counts: HashMap::new(),
                        requests: Vec::new(),
                    }),
                });
                let thread_shared = Arc::clone(&shared);
                thread::spawn(move || {
                    while let Ok((mut stream, _)) = listener.accept() {
                        let shared = Arc::clone(&thread_shared);
                        thread::spawn(move || {
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_nodelay(true);
                            let Some(request) = read_request(&mut stream) else {
                                return;
                            };
                            let target = request
                                .lines()
                                .next()
                                .and_then(|line| line.split_whitespace().nth(1))
                                .unwrap_or("/")
                                .to_string();
                            let path = target.split('?').next().unwrap_or("/").to_string();
                            let (handler, sequence) = {
                                let mut state = shared
                                    .state
                                    .lock()
                                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                                state.requests.push(target);
                                let handler = state.handler.clone();
                                let count = {
                                    let count = state.counts.entry(path.clone()).or_insert(0);
                                    *count += 1;
                                    *count
                                };
                                (handler, count)
                            };
                            let response = handler
                                .map(|handler| handler(&path, sequence))
                                .unwrap_or_else(TestResponse::not_found);
                            write_response(&mut stream, response);
                        });
                    }
                });
                shared
            }))
        }
    }

    struct TestServer {
        shared: Arc<SharedTestServer>,
        _serial: std::sync::MutexGuard<'static, ()>,
    }

    static TEST_SERVER_LOCK: Mutex<()> = Mutex::new(());

    impl TestServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&str, usize) -> TestResponse + Send + Sync + 'static,
        {
            let serial = TEST_SERVER_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let shared = SharedTestServer::shared();
            {
                let mut state = shared
                    .state
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.handler = Some(Arc::new(handler));
                state.counts.clear();
                state.requests.clear();
            }
            Self {
                shared,
                _serial: serial,
            }
        }

        fn url(&self, path: &str) -> String {
            format!("http://{}{}", self.shared.address, path)
        }

        fn base_url(&self) -> String {
            self.url("/v2")
        }

        fn request_targets(&self) -> Vec<String> {
            self.shared
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .requests
                .clone()
        }
    }

    struct TempDirectory(PathBuf);

    impl TempDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mossbridge-modrinth-{label}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .expect("clock")
                    .as_nanos()
            ));
            fs::create_dir_all(&path).expect("create temporary directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn join(&self, relative: &str) -> PathBuf {
            self.0.join(relative)
        }
    }

    impl Drop for TempDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn read_request(stream: &mut TcpStream) -> Option<String> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut request = Vec::new();
        let mut buffer = [0_u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            match stream.read(&mut buffer) {
                Ok(0) => break,
                Err(error) => {
                    eprintln!("Modrinth test server read failed: {error}");
                    break;
                }
                Ok(read) => request.extend_from_slice(&buffer[..read]),
            }
        }
        if request.is_empty() {
            None
        } else {
            Some(String::from_utf8_lossy(&request).into_owned())
        }
    }

    fn write_response(stream: &mut TcpStream, response: TestResponse) {
        let reason = match response.status {
            200 => "OK",
            404 => "Not Found",
            429 => "Too Many Requests",
            500 => "Internal Server Error",
            _ => "Error",
        };
        let mut header = format!(
            "HTTP/1.1 {} {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            response.status,
            reason,
            response.body.len()
        );
        for (name, value) in &response.headers {
            header.push_str(&format!("{name}: {value}\r\n"));
        }
        header.push_str("\r\n");
        if stream.write_all(header.as_bytes()).is_err() {
            return;
        }
        let _ = stream.write_all(&response.body);
        let _ = stream.flush();
    }

    fn mock_client(server: &TestServer) -> ModrinthClient {
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .user_agent("mossbridge/test")
            .build()
            .expect("build test client");
        ModrinthClient::with_client(server.base_url(), client)
            .expect("create Modrinth test client")
            .with_retry_policy(1, Duration::from_millis(100))
            .with_request_timeout(Duration::from_secs(5))
    }

    fn sha1_hex(bytes: &[u8]) -> String {
        hex::encode(Sha1::digest(bytes))
    }

    fn sha256_hex(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn sha512_hex(bytes: &[u8]) -> String {
        hex::encode(Sha512::digest(bytes))
    }

    fn sample_file(project: &str, version: &str) -> ModrinthFile {
        ModrinthFile {
            url: format!(
                "https://cdn.modrinth.com/data/{project}/versions/{version}/{version}.jar"
            ),
            filename: format!("{project}-{version}.jar"),
            primary: true,
            size: 10,
            hashes: ModrinthFileHashes {
                sha1: Some("a".repeat(40)),
                sha512: Some("b".repeat(128)),
            },
        }
    }

    fn sample_version(
        id: &str,
        project: &str,
        version_type: ModrinthVersionType,
        date_published: &str,
        game_versions: &[&str],
        loaders: &[&str],
    ) -> ModrinthVersion {
        ModrinthVersion {
            id: id.to_string(),
            project_id: project.to_string(),
            name: format!("{project} {id}"),
            version_number: id.to_string(),
            version_type,
            game_versions: game_versions
                .iter()
                .map(|value| (*value).to_string())
                .collect(),
            loaders: loaders.iter().map(|value| (*value).to_string()).collect(),
            date_published: date_published.to_string(),
            downloads: 1,
            files: vec![sample_file(project, id)],
            dependencies: Vec::new(),
            changelog: None,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn version_json_full(
        id: &str,
        project: &str,
        version_number: &str,
        version_type: &str,
        date_published: &str,
        game_versions: &[&str],
        loaders: &[&str],
        dependencies: Vec<Value>,
    ) -> Value {
        let sha1 = "a".repeat(40);
        let sha512 = "b".repeat(128);
        json!({
            "id": id,
            "project_id": project,
            "name": format!("{project} {version_number}"),
            "version_number": version_number,
            "version_type": version_type,
            "game_versions": game_versions,
            "loaders": loaders,
            "date_published": date_published,
            "downloads": 10,
            "files": [{
                "url": format!("https://cdn.modrinth.com/data/{project}/versions/{id}/{id}.jar"),
                "filename": format!("{project}-{id}.jar"),
                "primary": true,
                "size": 10,
                "hashes": {"sha1": sha1, "sha512": sha512}
            }],
            "dependencies": dependencies
        })
    }

    fn version_json(
        id: &str,
        project: &str,
        version_number: &str,
        version_type: &str,
        date_published: &str,
        dependencies: Vec<Value>,
    ) -> Value {
        version_json_full(
            id,
            project,
            version_number,
            version_type,
            date_published,
            &["1.21.1"],
            &["fabric"],
            dependencies,
        )
    }

    fn dep_required_exact(project: &str, version: &str) -> Value {
        json!({
            "project_id": project,
            "version_id": version,
            "dependency_type": "required"
        })
    }

    fn dep_required_project(project: &str) -> Value {
        json!({"project_id": project, "dependency_type": "required"})
    }

    fn dep_optional_project(project: &str) -> Value {
        json!({"project_id": project, "dependency_type": "optional"})
    }

    fn dep_embedded_exact(project: &str, version: &str) -> Value {
        json!({
            "project_id": project,
            "version_id": version,
            "dependency_type": "embedded"
        })
    }

    fn dep_incompatible_project(project: &str) -> Value {
        json!({"project_id": project, "dependency_type": "incompatible"})
    }

    fn dep_incompatible_exact(project: &str, version: &str) -> Value {
        json!({
            "project_id": project,
            "version_id": version,
            "dependency_type": "incompatible"
        })
    }

    fn fabric_jar_bytes(label: &str, id: &str, version: &str, extra: Value) -> Vec<u8> {
        fabric_jar_bytes_with_payload(label, id, version, extra, &[])
    }

    fn fabric_jar_bytes_with_payload(
        label: &str,
        id: &str,
        version: &str,
        extra: Value,
        payload: &[u8],
    ) -> Vec<u8> {
        let mut metadata = json!({
            "schemaVersion": 1,
            "id": id,
            "version": version,
            "name": format!("{id} display"),
            "environment": "*"
        });
        if let Some(extra) = extra.as_object() {
            for (key, value) in extra {
                metadata
                    .as_object_mut()
                    .expect("fabric metadata object")
                    .insert(key.clone(), value.clone());
            }
        }
        let encoded = serde_json::to_vec(&metadata).expect("serialize fabric metadata");
        let directory = TempDirectory::new(label);
        let path = directory.join("fixture.jar");
        let mut entries = vec![("fabric.mod.json", encoded.as_slice())];
        if !payload.is_empty() {
            entries.push(("assets/payload.bin", payload));
        }
        write_jar_entries(&path, &entries);
        fs::read(&path).expect("read fabric jar fixture")
    }

    fn route_map(entries: Vec<(&str, Value)>) -> HashMap<String, Value> {
        entries
            .into_iter()
            .map(|(path, value)| (path.to_string(), value))
            .collect()
    }

    fn routes_server(routes: HashMap<String, Value>) -> TestServer {
        let routes = Arc::new(routes);
        TestServer::start(move |path, _| match routes.get(path) {
            Some(value) => TestResponse::json(value.clone()),
            None => TestResponse::not_found(),
        })
    }

    fn query_pairs(target: &str) -> HashMap<String, String> {
        let url = reqwest::Url::parse(&format!("http://example.invalid{target}"))
            .expect("parse captured request target");
        url.query_pairs().into_owned().collect::<HashMap<_, _>>()
    }

    fn download_item(
        project: &str,
        version: &str,
        filename: &str,
        url: String,
        bytes: &[u8],
    ) -> ModrinthDownload {
        ModrinthDownload {
            project_id: project.to_string(),
            version_id: version.to_string(),
            filename: filename.to_string(),
            relative_path: format!("mods/{filename}"),
            url,
            size: bytes.len() as u64,
            sha1: Some(sha1_hex(bytes)),
            sha512: Some(sha512_hex(bytes)),
        }
    }

    fn manual_plan(items: Vec<ModrinthDownload>) -> ModrinthPlan {
        let primary = items.first().map(|item| ModrinthPlanEntry {
            project_id: item.project_id.clone(),
            version_id: item.version_id.clone(),
            name: item.version_id.clone(),
            version_number: item.version_id.clone(),
            version_type: ModrinthVersionType::Release,
            game_versions: vec!["1.21.1".to_string()],
            loaders: vec!["fabric".to_string()],
            file: ModrinthFile {
                url: item.url.clone(),
                filename: item.filename.clone(),
                primary: true,
                size: item.size,
                hashes: ModrinthFileHashes {
                    sha1: item.sha1.clone(),
                    sha512: item.sha512.clone(),
                },
            },
            filename: item.filename.clone(),
            relative_path: item.relative_path.clone(),
            depth: 0,
        });
        let mut plan = ModrinthPlan {
            primary,
            total_bytes: items.iter().map(|item| item.size).sum(),
            download_items: items,
            ..ModrinthPlan::default()
        };
        finalize_plan(&mut plan, &ModrinthPlanOptions::new("1.21.1", "fabric"));
        plan
    }

    fn managed_record(
        relative_path: &str,
        source: &str,
        owner: &str,
        sha256: &str,
    ) -> ManagedFileRecord {
        ManagedFileRecord {
            relative_path: relative_path.to_string(),
            source: source.to_string(),
            owner: owner.to_string(),
            expected_sha256: sha256.to_string(),
            applied_sha256: sha256.to_string(),
            updated_at: 1,
            protection: FileProtection::Managed,
        }
    }

    fn shared_base_url() -> String {
        format!("http://{}", SharedTestServer::shared().address)
    }

    #[allow(clippy::too_many_arguments)]
    fn version_json_with_download(
        id: &str,
        project: &str,
        version_number: &str,
        version_type: &str,
        date_published: &str,
        loaders: &[&str],
        dependencies: Vec<Value>,
        url: String,
        filename: &str,
        bytes: &[u8],
    ) -> Value {
        let mut value = version_json_full(
            id,
            project,
            version_number,
            version_type,
            date_published,
            &["1.21.1"],
            loaders,
            dependencies,
        );
        value["files"] = json!([{
            "url": url,
            "filename": filename,
            "primary": true,
            "size": bytes.len(),
            "hashes": {
                "sha1": sha1_hex(bytes),
                "sha512": sha512_hex(bytes)
            }
        }]);
        value
    }

    fn seed_managed_mod(
        root: &Path,
        record_relative_path: &str,
        actual_relative_path: &str,
        project_id: &str,
        version_id: &str,
        bytes: &[u8],
    ) -> String {
        let actual_path = root.join(actual_relative_path);
        fs::create_dir_all(actual_path.parent().expect("mod parent"))
            .expect("create mod directory");
        fs::write(&actual_path, bytes).expect("write managed mod");
        let sha256 = sha256_hex(bytes);
        let mut store = ManagedFileStore::load(root).expect("load ownership store");
        store.files.push(ManagedFileRecord {
            relative_path: record_relative_path.to_string(),
            source: format!("{MODRINTH_SOURCE_PREFIX}{version_id}"),
            owner: format!("{MODRINTH_OWNER_PREFIX}{project_id}"),
            expected_sha256: sha256.clone(),
            applied_sha256: sha256.clone(),
            updated_at: 1,
            protection: FileProtection::Managed,
        });
        store.persist(root).expect("persist ownership store");
        sha256
    }

    #[allow(clippy::too_many_arguments)]
    fn manual_replacement(
        target: &ModrinthDownload,
        installed_version_id: &str,
        installed_version_number: &str,
        installed_relative_path: &str,
        installed_sha256: Option<&str>,
        record_sha256: &str,
        installed_enabled: bool,
        installed_status: ModrinthInstalledFileStatus,
        replacement_type: ModrinthReplacementType,
        can_confirm: bool,
        reason: &str,
        options: &ModrinthPlanOptions,
    ) -> ModrinthReplacement {
        let installed_file_name = installed_relative_path
            .rsplit('/')
            .next()
            .unwrap_or(installed_relative_path)
            .to_string();
        let mut replacement = ModrinthReplacement {
            project_id: target.project_id.clone(),
            project_name: format!("{} project", target.project_id),
            installed_version_id: installed_version_id.to_string(),
            installed_version_number: installed_version_number.to_string(),
            target_version_id: target.version_id.clone(),
            target_version_number: target.version_id.clone(),
            installed_file_name,
            target_file_name: target.filename.clone(),
            installed_relative_path: installed_relative_path.to_string(),
            target_relative_path: target.relative_path.clone(),
            installed_sha256: installed_sha256.map(str::to_string),
            installed_expected_sha256: Some(record_sha256.to_string()),
            installed_applied_sha256: Some(record_sha256.to_string()),
            installed_enabled,
            installed_status,
            target_size: target.size,
            target_sha1: target.sha1.clone(),
            target_sha512: target.sha512.clone(),
            replacement_type,
            reason: reason.to_string(),
            requires_confirmation: true,
            can_confirm,
            confirmation_token: String::new(),
            technical_details: None,
        };
        replacement.confirmation_token = replacement_confirmation_token(&replacement, options);
        replacement
    }

    fn manual_replacement_plan(
        items: Vec<ModrinthDownload>,
        replacements: Vec<ModrinthReplacement>,
        options: &ModrinthPlanOptions,
    ) -> ModrinthPlan {
        let mut plan = manual_plan(items);
        plan.replacements = replacements;
        finalize_plan(&mut plan, options);
        plan
    }

    fn authorization_for(plan: &ModrinthPlan) -> ModrinthInstallAuthorization {
        ModrinthInstallAuthorization {
            plan_token: Some(plan.plan_token.clone()),
            replacement_confirmations: plan.replacement_confirmations(),
        }
    }

    #[test]
    fn parses_search_project_and_version_fixtures() {
        let search: ModrinthSearchResults = serde_json::from_value(json!({
            "hits": [{
                "project_id": "AANobbMI",
                "project_type": "mod",
                "slug": "sodium",
                "author": "jellysquid3",
                "title": "Sodium",
                "description": "Modern rendering engine",
                "categories": ["fabric", "optimization"],
                "versions": ["mc1.21.1-0.6.0"],
                "downloads": 12345,
                "follows": 678,
                "icon_url": "https://cdn.modrinth.com/data/AANobbMI/icon.png",
                "date_modified": "2025-01-02T03:04:05Z",
                "client_side": "required",
                "server_side": "unsupported"
            }],
            "offset": 0,
            "limit": 20,
            "total_hits": 1
        }))
        .expect("parse search fixture");
        assert_eq!(search.total_hits, 1);
        let hit = &search.hits[0];
        assert_eq!(hit.project_id, "AANobbMI");
        assert_eq!(hit.author, "jellysquid3");
        assert_eq!(hit.follows, 678);
        assert_eq!(hit.client_side, ModrinthSide::Required);
        assert_eq!(hit.server_side, ModrinthSide::Unsupported);
        assert_eq!(hit.categories, vec!["fabric", "optimization"]);

        let project: ModrinthProject = serde_json::from_value(json!({
            "id": "AANobbMI",
            "slug": "sodium",
            "title": "Sodium",
            "description": "Modern rendering engine",
            "project_type": "mod",
            "published": "2020-01-01T00:00:00Z",
            "updated": "2025-01-02T03:04:05Z",
            "date_modified": "2025-01-02T03:04:05Z",
            "downloads": 12345,
            "followers": 678,
            "icon_url": "https://cdn.modrinth.com/data/AANobbMI/icon.png",
            "categories": ["fabric", "optimization"],
            "game_versions": ["1.21.1"],
            "loaders": ["fabric"],
            "versions": ["v1"],
            "client_side": "required",
            "server_side": "unsupported"
        }))
        .expect("parse project fixture");
        assert_eq!(project.id, "AANobbMI");
        assert_eq!(project.followers, 678);
        assert_eq!(project.game_versions, vec!["1.21.1"]);
        assert_eq!(project.versions, vec!["v1"]);

        let version: ModrinthVersion = serde_json::from_value(version_json(
            "v1",
            "AANobbMI",
            "0.6.0",
            "release",
            "2025-01-02T03:04:05Z",
            vec![json!({
                "project_id": "P7dR8mSH",
                "version_id": null,
                "file_name": "fabric-api.jar",
                "dependency_type": "required"
            })],
        ))
        .expect("parse version fixture");
        assert_eq!(version.version_type, ModrinthVersionType::Release);
        assert_eq!(version.files[0].size, 10);
        assert_eq!(
            version.files[0].hashes.sha1.as_deref(),
            Some("a".repeat(40).as_str())
        );
        assert_eq!(
            version.files[0].hashes.sha512.as_deref(),
            Some("b".repeat(128).as_str())
        );
        assert_eq!(
            version.dependencies[0].dependency_type,
            ModrinthDependencyType::Required
        );
        assert_eq!(
            version.dependencies[0].file_name.as_deref(),
            Some("fabric-api.jar")
        );
    }

    #[test]
    fn search_project_and_version_endpoints_parse_and_send_filters() {
        let search_results = json!({
            "hits": [{
                "project_id": "AANobbMI",
                "slug": "sodium",
                "author": "jellysquid3",
                "title": "Sodium",
                "description": "Modern rendering engine",
                "categories": ["fabric"],
                "versions": ["1.21.1"],
                "downloads": 10,
                "follows": 2,
                "client_side": "required",
                "server_side": "unsupported"
            }],
            "offset": 0,
            "limit": 20,
            "total_hits": 1
        });
        let project = json!({
            "id": "AANobbMI",
            "slug": "sodium",
            "title": "Sodium",
            "description": "Modern rendering engine",
            "project_type": "mod",
            "downloads": 10,
            "followers": 2,
            "categories": ["fabric"],
            "game_versions": ["1.21.1"],
            "loaders": ["fabric"],
            "versions": ["v1"],
            "client_side": "required",
            "server_side": "unsupported"
        });
        let versions = json!([version_json(
            "v1",
            "AANobbMI",
            "1.0.0",
            "release",
            "2025-01-01T00:00:00Z",
            Vec::new()
        )]);
        let server = routes_server(route_map(vec![
            ("/v2/search", search_results),
            ("/v2/project/AANobbMI", project),
            ("/v2/project/AANobbMI/version", versions),
        ]));
        let client = mock_client(&server);

        let results = client
            .search(
                &ModrinthSearchQuery::new("sodium")
                    .game_version("1.21.1")
                    .loader("fabric")
                    .client_side(ModrinthSide::Required)
                    .page(20, 0)
                    .index(ModrinthSearchIndex::Downloads),
            )
            .expect("search");
        assert_eq!(results.hits[0].title, "Sodium");
        assert_eq!(results.hits[0].author, "jellysquid3");

        let project = client.project("AANobbMI").expect("project details");
        assert_eq!(project.title, "Sodium");
        assert_eq!(project.loaders, vec!["fabric"]);

        let versions = client
            .versions(
                "AANobbMI",
                &ModrinthVersionFilter::new()
                    .game_version("1.21.1")
                    .loader("fabric"),
            )
            .expect("project versions");
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].version_number, "1.0.0");

        let targets = server.request_targets();
        let search_target = targets
            .iter()
            .find(|target| target.starts_with("/v2/search?"))
            .expect("search request");
        let search_query = query_pairs(search_target);
        assert_eq!(
            search_query.get("index").map(String::as_str),
            Some("downloads")
        );
        let facets: Vec<Vec<String>> =
            serde_json::from_str(search_query.get("facets").expect("facets query parameter"))
                .expect("parse facets");
        assert!(facets.contains(&vec!["project_type:mod".to_string()]));
        assert!(facets.contains(&vec!["versions:1.21.1".to_string()]));
        assert!(facets.contains(&vec!["categories:fabric".to_string()]));
        assert!(facets.contains(&vec!["client_side:required".to_string()]));

        let version_target = targets
            .iter()
            .find(|target| target.starts_with("/v2/project/AANobbMI/version?"))
            .expect("versions request");
        let version_query = query_pairs(version_target);
        assert_eq!(
            version_query.get("game_versions").map(String::as_str),
            Some("[\"1.21.1\"]")
        );
        assert_eq!(
            version_query.get("loaders").map(String::as_str),
            Some("[\"fabric\"]")
        );
    }

    #[test]
    fn selects_exact_game_version_and_loader() {
        let versions = vec![
            sample_version(
                "wrong-game",
                "A",
                ModrinthVersionType::Release,
                "2025-01-01",
                &["1.20.1"],
                &["fabric"],
            ),
            sample_version(
                "wrong-loader",
                "A",
                ModrinthVersionType::Release,
                "2025-01-01",
                &["1.21.1"],
                &["forge"],
            ),
            sample_version(
                "match",
                "A",
                ModrinthVersionType::Release,
                "2025-01-01",
                &["1.21.1"],
                &["fabric"],
            ),
        ];
        let selected = select_version(
            &versions,
            "1.21.1",
            "fabric",
            ModrinthReleasePolicy::release_only(),
        )
        .expect("select compatible version");
        assert_eq!(selected.version.id, "match");
        assert_eq!(selected.file.filename, "A-match.jar");
    }

    #[test]
    fn release_is_preferred_and_beta_alpha_require_explicit_policy() {
        let versions = vec![
            sample_version(
                "alpha",
                "A",
                ModrinthVersionType::Alpha,
                "2026-01-01",
                &["1.21.1"],
                &["fabric"],
            ),
            sample_version(
                "beta",
                "A",
                ModrinthVersionType::Beta,
                "2025-06-01",
                &["1.21.1"],
                &["fabric"],
            ),
            sample_version(
                "release",
                "A",
                ModrinthVersionType::Release,
                "2024-01-01",
                &["1.21.1"],
                &["fabric"],
            ),
        ];
        assert_eq!(
            select_version(
                &versions,
                "1.21.1",
                "fabric",
                ModrinthReleasePolicy::release_only()
            )
            .expect("release only")
            .version
            .id,
            "release"
        );
        assert_eq!(
            select_version(
                &versions,
                "1.21.1",
                "fabric",
                ModrinthReleasePolicy::release_only().with_beta()
            )
            .expect("release preferred over newer beta")
            .version
            .id,
            "release"
        );

        let beta_only = vec![sample_version(
            "beta",
            "A",
            ModrinthVersionType::Beta,
            "2025-06-01",
            &["1.21.1"],
            &["fabric"],
        )];
        assert!(
            select_version(
                &beta_only,
                "1.21.1",
                "fabric",
                ModrinthReleasePolicy::release_only()
            )
            .is_err()
        );
        assert_eq!(
            select_version(
                &beta_only,
                "1.21.1",
                "fabric",
                ModrinthReleasePolicy::release_only().with_beta()
            )
            .expect("beta allowed")
            .version
            .id,
            "beta"
        );

        let alpha_only = vec![sample_version(
            "alpha",
            "A",
            ModrinthVersionType::Alpha,
            "2026-01-01",
            &["1.21.1"],
            &["fabric"],
        )];
        assert!(
            select_version(
                &alpha_only,
                "1.21.1",
                "fabric",
                ModrinthReleasePolicy::release_only().with_beta()
            )
            .is_err()
        );
        assert_eq!(
            select_version(
                &alpha_only,
                "1.21.1",
                "fabric",
                ModrinthReleasePolicy::release_only().with_prerelease()
            )
            .expect("alpha allowed")
            .version
            .id,
            "alpha"
        );
    }

    #[test]
    fn required_dependencies_resolve_recursively_and_dedupe() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a1",
                version_json(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_exact("B", "b2"), dep_required_project("B")],
                ),
            ),
            (
                "/v2/version/b2",
                version_json(
                    "b2",
                    "B",
                    "2.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_project("C")],
                ),
            ),
            (
                "/v2/project/C/version",
                json!([
                    version_json(
                        "c-beta",
                        "C",
                        "1.1.0-beta",
                        "beta",
                        "2025-06-01T00:00:00Z",
                        Vec::new()
                    ),
                    version_json(
                        "c0",
                        "C",
                        "1.0.0",
                        "release",
                        "2024-01-01T00:00:00Z",
                        Vec::new()
                    )
                ]),
            ),
        ]));
        let client = mock_client(&server);
        let plan = client
            .plan("a1", &ModrinthPlanOptions::new("1.21.1", "fabric"), None)
            .expect("plan dependencies");

        assert_eq!(
            plan.primary.as_ref().map(|entry| entry.version_id.as_str()),
            Some("a1")
        );
        assert_eq!(
            plan.required
                .iter()
                .map(|entry| entry.version_id.as_str())
                .collect::<Vec<_>>(),
            vec!["b2", "c0"]
        );
        assert_eq!(plan.download_items.len(), 3);
        assert_eq!(plan.total_bytes, 30);
        assert!(plan.is_installable());

        let targets = server.request_targets();
        assert_eq!(
            targets
                .iter()
                .filter(|target| target.starts_with("/v2/project/C/version"))
                .count(),
            1
        );
        let c_request = targets
            .iter()
            .find(|target| target.starts_with("/v2/project/C/version"))
            .expect("C versions request");
        let c_query = query_pairs(c_request);
        assert_eq!(
            c_query.get("game_versions").map(String::as_str),
            Some("[\"1.21.1\"]")
        );
        assert_eq!(
            c_query.get("loaders").map(String::as_str),
            Some("[\"fabric\"]")
        );
    }

    #[test]
    fn pinned_dependencies_are_validated_and_missing_or_incompatible_are_reported() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a1",
                version_json(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![
                        dep_required_exact("B", "missing-b2"),
                        dep_required_exact("E", "e1"),
                    ],
                ),
            ),
            (
                "/v2/version/e1",
                version_json_full(
                    "e1",
                    "E",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    &["1.20.1"],
                    &["fabric"],
                    Vec::new(),
                ),
            ),
        ]));
        let client = mock_client(&server);
        let plan = client
            .plan("a1", &ModrinthPlanOptions::new("1.21.1", "fabric"), None)
            .expect("plan with missing and incompatible dependencies");

        assert!(
            plan.missing
                .iter()
                .any(|issue| issue.project_id.as_deref() == Some("B"))
        );
        assert!(
            plan.incompatible
                .iter()
                .any(|issue| issue.project_id.as_deref() == Some("E"))
        );
        assert!(
            plan.download_items
                .iter()
                .all(|item| item.project_id != "B")
        );
        assert_eq!(plan.download_items.len(), 1);
        assert!(!plan.is_installable());
    }

    #[test]
    fn optional_and_embedded_dependencies_are_reported_but_not_downloaded() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a1",
                version_json(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_optional_project("O"), dep_embedded_exact("M", "m1")],
                ),
            ),
            (
                "/v2/project/O/version",
                json!([version_json(
                    "o1",
                    "O",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new()
                )]),
            ),
            (
                "/v2/version/m1",
                version_json(
                    "m1",
                    "M",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
        ]));
        let client = mock_client(&server);
        let plan = client
            .plan("a1", &ModrinthPlanOptions::new("1.21.1", "fabric"), None)
            .expect("plan optional and embedded dependencies");

        assert_eq!(
            plan.optional
                .iter()
                .map(|entry| entry.project_id.as_str())
                .collect::<Vec<_>>(),
            vec!["O"]
        );
        assert_eq!(
            plan.embedded
                .iter()
                .map(|entry| entry.project_id.as_str())
                .collect::<Vec<_>>(),
            vec!["M"]
        );
        assert_eq!(plan.download_items.len(), 1);
        assert_eq!(plan.download_items[0].project_id, "A");
        assert!(plan.is_installable());
    }

    #[test]
    fn incompatible_dependency_blocks_only_when_conflicting_version_is_present() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a-unrelated",
                version_json(
                    "a-unrelated",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_incompatible_exact("X", "x2")],
                ),
            ),
            (
                "/v2/version/a-planned",
                version_json(
                    "a-planned",
                    "A",
                    "1.1.0",
                    "release",
                    "2025-02-01T00:00:00Z",
                    vec![
                        dep_incompatible_exact("X", "x2"),
                        dep_required_exact("X", "x2"),
                    ],
                ),
            ),
            (
                "/v2/version/a-project",
                version_json(
                    "a-project",
                    "A",
                    "1.2.0",
                    "release",
                    "2025-02-01T00:00:00Z",
                    vec![dep_incompatible_project("X")],
                ),
            ),
            (
                "/v2/version/x2",
                version_json(
                    "x2",
                    "X",
                    "2.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
        ]));
        let client = mock_client(&server);
        let options = ModrinthPlanOptions::new("1.21.1", "fabric");

        let unrelated = client
            .plan("a-unrelated", &options, None)
            .expect("plan with absent incompatible target");
        assert!(unrelated.incompatible.is_empty());
        assert!(unrelated.is_installable());

        let planned = client
            .plan("a-planned", &options, None)
            .expect("plan with incompatible version resolved later");
        assert_eq!(planned.incompatible.len(), 1);
        assert!(planned.incompatible[0].blocking);
        assert_eq!(planned.incompatible[0].project_id.as_deref(), Some("X"));
        assert_eq!(planned.incompatible[0].version_id.as_deref(), Some("x2"));
        assert!(!planned.is_installable());

        let enabled_root = TempDirectory::new("incompatible-installed-enabled");
        seed_managed_mod(
            enabled_root.path(),
            "mods/X-x2.jar",
            "mods/X-x2.jar",
            "X",
            "x2",
            b"installed-x2",
        );
        let enabled_store =
            ManagedFileStore::load(enabled_root.path()).expect("load enabled store");
        let enabled_installed = ModrinthInstalledMods::inspect(
            enabled_root.path(),
            &enabled_store,
            &CancelToken::new(),
        )
        .expect("inspect enabled X");
        let enabled_plan = client
            .plan("a-unrelated", &options, Some(&enabled_installed))
            .expect("plan with incompatible installed target");
        assert_eq!(enabled_plan.incompatible.len(), 1);
        assert!(enabled_plan.incompatible[0].blocking);
        assert!(!enabled_plan.is_installable());

        let older_root = TempDirectory::new("incompatible-installed-older");
        seed_managed_mod(
            older_root.path(),
            "mods/X-x1.jar",
            "mods/X-x1.jar",
            "X",
            "x1",
            b"installed-x1",
        );
        let older_store = ManagedFileStore::load(older_root.path()).expect("load older store");
        let older_installed =
            ModrinthInstalledMods::inspect(older_root.path(), &older_store, &CancelToken::new())
                .expect("inspect older X");
        let older_plan = client
            .plan("a-unrelated", &options, Some(&older_installed))
            .expect("plan with compatible installed target version");
        assert!(older_plan.incompatible.is_empty());
        assert!(older_plan.is_installable());
        let project_level = client
            .plan("a-project", &options, Some(&older_installed))
            .expect("plan with project-level incompatible installed mod");
        assert_eq!(project_level.incompatible.len(), 1);
        assert!(project_level.incompatible[0].blocking);
        assert!(!project_level.is_installable());

        let disabled_root = TempDirectory::new("incompatible-installed-disabled");
        seed_managed_mod(
            disabled_root.path(),
            "mods/X-x2.jar",
            "mods/X-x2.jar.disabled",
            "X",
            "x2",
            b"disabled-x2",
        );
        let disabled_store =
            ManagedFileStore::load(disabled_root.path()).expect("load disabled store");
        let disabled_installed = ModrinthInstalledMods::inspect(
            disabled_root.path(),
            &disabled_store,
            &CancelToken::new(),
        )
        .expect("inspect disabled X");
        let disabled_plan = client
            .plan("a-unrelated", &options, Some(&disabled_installed))
            .expect("plan with disabled incompatible target");
        assert!(disabled_plan.incompatible.is_empty());
        assert!(disabled_plan.is_installable());
        let project_level_disabled = client
            .plan("a-project", &options, Some(&disabled_installed))
            .expect("plan with disabled incompatible mod");
        assert!(project_level_disabled.incompatible.is_empty());
        assert!(project_level_disabled.is_installable());
    }

    #[test]
    fn version_overrides_and_multi_host_exact_constraints_are_joined() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a1",
                version_json(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-06-01T00:00:00Z",
                    vec![dep_required_project("B"), dep_required_project("H")],
                ),
            ),
            (
                "/v2/project/H/version",
                json!([version_json(
                    "h1",
                    "H",
                    "1.0.0",
                    "release",
                    "2025-05-01T00:00:00Z",
                    vec![dep_required_exact("B", "b1")],
                )]),
            ),
            (
                "/v2/version/h1",
                version_json(
                    "h1",
                    "H",
                    "1.0.0",
                    "release",
                    "2025-05-01T00:00:00Z",
                    vec![dep_required_exact("B", "b1")],
                ),
            ),
            (
                "/v2/project/B/version",
                json!([
                    version_json(
                        "b2",
                        "B",
                        "2.0.0",
                        "release",
                        "2025-05-01T00:00:00Z",
                        Vec::new(),
                    ),
                    version_json(
                        "b1",
                        "B",
                        "1.0.0",
                        "release",
                        "2025-01-01T00:00:00Z",
                        Vec::new(),
                    )
                ]),
            ),
            (
                "/v2/version/b2",
                version_json(
                    "b2",
                    "B",
                    "2.0.0",
                    "release",
                    "2025-05-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/b1",
                version_json(
                    "b1",
                    "B",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/a2",
                version_json(
                    "a2",
                    "A",
                    "2.0.0",
                    "release",
                    "2025-06-01T00:00:00Z",
                    vec![dep_required_project("C")],
                ),
            ),
            (
                "/v2/project/C/version",
                json!([
                    version_json(
                        "c2",
                        "C",
                        "2.0.0",
                        "release",
                        "2025-05-01T00:00:00Z",
                        Vec::new(),
                    ),
                    version_json(
                        "c1",
                        "C",
                        "1.0.0",
                        "release",
                        "2025-02-01T00:00:00Z",
                        Vec::new(),
                    ),
                    version_json(
                        "cbeta",
                        "C",
                        "3.0.0-beta.1",
                        "beta",
                        "2025-07-01T00:00:00Z",
                        Vec::new(),
                    )
                ]),
            ),
            (
                "/v2/version/c2",
                version_json(
                    "c2",
                    "C",
                    "2.0.0",
                    "release",
                    "2025-05-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/c1",
                version_json(
                    "c1",
                    "C",
                    "1.0.0",
                    "release",
                    "2025-02-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/cbeta",
                version_json(
                    "cbeta",
                    "C",
                    "3.0.0-beta.1",
                    "beta",
                    "2025-07-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/wrong1",
                version_json(
                    "wrong1",
                    "X",
                    "1.0.0",
                    "release",
                    "2025-02-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/a3",
                version_json(
                    "a3",
                    "A",
                    "3.0.0",
                    "release",
                    "2025-06-01T00:00:00Z",
                    vec![dep_required_exact("D", "d1"), dep_required_exact("D", "d2")],
                ),
            ),
            (
                "/v2/version/d1",
                version_json(
                    "d1",
                    "D",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/d2",
                version_json(
                    "d2",
                    "D",
                    "2.0.0",
                    "release",
                    "2025-02-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/a6",
                version_json(
                    "a6",
                    "A",
                    "6.0.0",
                    "release",
                    "2025-06-01T00:00:00Z",
                    vec![dep_required_project("B")],
                ),
            ),
        ]));
        let client = mock_client(&server);
        let options = ModrinthPlanOptions::new("1.21.1", "fabric");

        let joined = client
            .plan("a1", &options, None)
            .expect("join project-only and transitive exact constraints");
        assert!(joined.is_installable());
        assert!(joined.conflicts.is_empty());
        assert_eq!(
            joined
                .required
                .iter()
                .map(|entry| (entry.project_id.as_str(), entry.version_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("B", "b1"), ("H", "h1")]
        );
        assert_eq!(
            joined
                .download_items
                .iter()
                .map(|item| (item.project_id.as_str(), item.version_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("A", "a1"), ("B", "b1"), ("H", "h1")]
        );

        let override_c1 = options.clone().with_version_override("C", "c1");
        let overridden = client
            .plan("a2", &override_c1, None)
            .expect("project-only override");
        assert!(overridden.is_installable());
        assert_eq!(overridden.required.len(), 1);
        assert_eq!(overridden.required[0].project_id, "C");
        assert_eq!(overridden.required[0].version_id, "c1");

        let override_beta = options.clone().with_version_override("C", "cbeta");
        let beta_rejected = client
            .plan("a2", &override_beta, None)
            .expect("beta override rejected by release channel");
        assert!(!beta_rejected.is_installable());
        assert!(beta_rejected.blocking_issues().any(|issue| {
            issue
                .technical_details
                .as_deref()
                .is_some_and(|details| details.contains("release channel"))
        }));
        let beta_allowed = client
            .plan(
                "a2",
                &override_beta
                    .clone()
                    .release_policy(ModrinthReleasePolicy::release_only().with_beta()),
                None,
            )
            .expect("beta override accepted when opted in");
        assert!(beta_allowed.is_installable());
        assert_eq!(beta_allowed.required[0].version_id, "cbeta");

        let wrong_project = options.clone().with_version_override("C", "wrong1");
        let mismatch = client
            .plan("a2", &wrong_project, None)
            .expect("override with wrong project");
        assert!(!mismatch.is_installable());
        assert!(mismatch.blocking_issues().any(|issue| {
            issue
                .technical_details
                .as_deref()
                .is_some_and(|details| details.contains("belongs to project X"))
        }));

        let incompatible_pins = client
            .plan("a3", &options, None)
            .expect("conflicting hard pins");
        assert!(!incompatible_pins.is_installable());
        assert_eq!(incompatible_pins.conflicts.len(), 1);
        assert_eq!(
            incompatible_pins.conflicts[0].project_id.as_deref(),
            Some("D")
        );

        let installed_root = TempDirectory::new("override-installed-dependency");
        seed_managed_mod(
            installed_root.path(),
            "mods/B-b2.jar",
            "mods/B-b2.jar",
            "B",
            "b2",
            b"installed-b2",
        );
        let store = ManagedFileStore::load(installed_root.path()).expect("load installed store");
        let installed =
            ModrinthInstalledMods::inspect(installed_root.path(), &store, &CancelToken::new())
                .expect("inspect installed B");
        let replaced = client
            .plan(
                "a6",
                &options.clone().with_version_override("B", "b1"),
                Some(&installed),
            )
            .expect("override replaces healthy installed dependency version");
        assert!(replaced.is_installable());
        assert_eq!(replaced.replacements.len(), 1);
        assert_eq!(replaced.replacements[0].installed_version_id, "b2");
        assert_eq!(replaced.replacements[0].target_version_id, "b1");
        assert_eq!(
            replaced
                .download_items
                .iter()
                .find(|item| item.project_id == "B")
                .map(|item| item.version_id.as_str()),
            Some("b1")
        );
    }

    #[test]
    fn dependency_cycles_are_detected_without_duplicate_downloads() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a1",
                version_json(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_exact("B", "b2")],
                ),
            ),
            (
                "/v2/version/b2",
                version_json(
                    "b2",
                    "B",
                    "2.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_exact("A", "a1")],
                ),
            ),
        ]));
        let client = mock_client(&server);
        let plan = client
            .plan("a1", &ModrinthPlanOptions::new("1.21.1", "fabric"), None)
            .expect("plan cyclic dependencies");

        assert_eq!(plan.required.len(), 1);
        assert_eq!(plan.required[0].project_id, "B");
        assert_eq!(plan.download_items.len(), 2);
        assert_eq!(plan.cycles.len(), 1);
        assert!(!plan.cycles[0].blocking);
        assert!(plan.is_installable());
    }

    #[test]
    fn depth_and_entry_limits_stop_unbounded_resolution() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a1",
                version_json(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_exact("B", "b1")],
                ),
            ),
            (
                "/v2/version/b1",
                version_json(
                    "b1",
                    "B",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_exact("C", "c1")],
                ),
            ),
            (
                "/v2/version/c1",
                version_json(
                    "c1",
                    "C",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
        ]));
        let client = mock_client(&server);
        let depth_limited = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric").limits(1, 64),
                None,
            )
            .expect("plan with depth limit");
        assert!(
            depth_limited
                .unresolved
                .iter()
                .any(|issue| issue.kind == ModrinthPlanIssueKind::ResourceLimit)
        );
        assert_eq!(depth_limited.download_items.len(), 2);
        assert!(!depth_limited.is_installable());

        let entry_limited = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric").limits(16, 2),
                None,
            )
            .expect("plan with entry limit");
        assert!(
            entry_limited
                .unresolved
                .iter()
                .any(|issue| issue.kind == ModrinthPlanIssueKind::ResourceLimit)
        );
        assert_eq!(entry_limited.download_items.len(), 2);
        assert!(!entry_limited.is_installable());
    }

    #[test]
    fn installed_versions_are_satisfied_or_reported_as_dependency_replacements() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a1",
                version_json(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_exact("B", "b2"), dep_required_project("C")],
                ),
            ),
            (
                "/v2/version/b2",
                version_json(
                    "b2",
                    "B",
                    "2.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/project/C/version",
                json!([version_json(
                    "c0",
                    "C",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new()
                )]),
            ),
        ]));
        let client = mock_client(&server);
        let mut installed = ModrinthInstalledMods::new();
        installed.insert_project("B", "b2");
        installed.insert_project("C", "c-old");
        let plan = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric"),
                Some(&installed),
            )
            .expect("plan with installed mods");

        assert_eq!(
            plan.satisfied
                .iter()
                .map(|entry| entry.project_id.as_str())
                .collect::<Vec<_>>(),
            vec!["B"]
        );
        assert!(plan.conflicts.is_empty());
        assert_eq!(plan.required.len(), 1);
        assert_eq!(plan.required[0].project_id, "C");
        assert_eq!(plan.download_items.len(), 2);
        assert_eq!(plan.replacements.len(), 1);
        assert_eq!(plan.replacements[0].project_id, "C");
        assert_eq!(
            plan.replacements[0].replacement_type,
            ModrinthReplacementType::DependencyReplacement
        );
        assert!(plan.replacements[0].requires_confirmation);
        assert!(plan.replacements[0].can_confirm);
        assert!(plan.requires_confirmation);
        assert!(plan.is_installable());
    }

    #[test]
    fn planning_continues_through_satisfied_primary_and_dependencies() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a1",
                version_json(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_exact("B", "b2")],
                ),
            ),
            (
                "/v2/version/b2",
                version_json(
                    "b2",
                    "B",
                    "2.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_project("C")],
                ),
            ),
            (
                "/v2/project/C/version",
                json!([version_json(
                    "c1",
                    "C",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new()
                )]),
            ),
        ]));
        let client = mock_client(&server);
        let mut installed = ModrinthInstalledMods::new();
        installed.insert_project("A", "a1");
        installed.insert_project("B", "b2");

        let plan = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric"),
                Some(&installed),
            )
            .expect("plan through satisfied mods");

        assert_eq!(
            plan.satisfied
                .iter()
                .map(|entry| entry.project_id.as_str())
                .collect::<Vec<_>>(),
            vec!["A", "B"]
        );
        assert_eq!(plan.required.len(), 1);
        assert_eq!(plan.required[0].project_id, "C");
        assert_eq!(plan.download_items.len(), 1);
        assert_eq!(plan.download_items[0].project_id, "C");
        assert_eq!(plan.total_bytes, 10);
        assert!(plan.conflicts.is_empty());
        assert!(plan.is_installable());
    }

    #[test]
    fn filename_alone_does_not_satisfy_a_dependency() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a1",
                version_json(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_exact("B", "b2")],
                ),
            ),
            (
                "/v2/version/b2",
                version_json(
                    "b2",
                    "B",
                    "2.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
        ]));
        let client = mock_client(&server);
        let mut installed = ModrinthInstalledMods::new();
        installed.insert_filename("B-b2.jar");
        let plan = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric"),
                Some(&installed),
            )
            .expect("plan with unowned filename");

        assert!(plan.satisfied.is_empty());
        assert_eq!(plan.required.len(), 1);
        assert_eq!(plan.required[0].project_id, "B");
        assert_eq!(plan.download_items.len(), 2);
        assert!(plan.is_installable());
    }

    #[test]
    fn different_installed_primary_version_requires_confirmation_despite_legacy_flag() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a0",
                version_json(
                    "a0",
                    "A",
                    "0.9.0",
                    "release",
                    "2024-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/a1",
                version_json(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
        ]));
        let client = mock_client(&server);
        let mut installed = ModrinthInstalledMods::new();
        installed.insert_project("A", "a0");
        let plan = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric"),
                Some(&installed),
            )
            .expect("plan primary replacement");
        assert!(plan.conflicts.is_empty());
        assert_eq!(plan.replacements.len(), 1);
        assert_eq!(
            plan.replacements[0].replacement_type,
            ModrinthReplacementType::Upgrade
        );
        assert!(plan.replacements[0].requires_confirmation);
        assert!(plan.requires_confirmation);
        assert!(plan.is_installable());

        let replacement = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric").allow_replace_installed(true),
                Some(&installed),
            )
            .expect("plan allowed primary replacement");
        assert!(replacement.conflicts.is_empty());
        assert_eq!(replacement.replacements.len(), 1);
        assert!(replacement.replacements[0].requires_confirmation);
        assert!(replacement.requires_confirmation);
        assert_eq!(replacement.download_items.len(), 1);
        assert!(replacement.is_installable());
    }

    #[test]
    fn filename_traversal_is_rejected_and_windows_invalid_names_are_sanitized() {
        assert!(sanitize_filename("../evil.jar").is_err());
        assert!(sanitize_filename("..\\evil.jar").is_err());
        assert!(sanitize_filename("folder/evil.jar").is_err());
        assert!(sanitize_filename("").is_err());
        assert!(sanitize_filename("...").is_err());
        assert_eq!(
            sanitize_filename("bad:name?.jar").expect("sanitize invalid characters"),
            "bad_name_.jar"
        );
        assert_eq!(
            sanitize_filename("CON.jar").expect("sanitize reserved name"),
            "_CON.jar"
        );
        assert_eq!(
            sanitize_filename("COM7").expect("sanitize reserved device"),
            "_COM7"
        );
        assert_eq!(
            sanitize_filename("  trailing.  ").expect("trim trailing dots and spaces"),
            "trailing"
        );
    }

    #[test]
    fn retry_after_delay_parses_seconds_and_caps_waits() {
        let cap = Duration::from_secs(10);
        assert_eq!(retry_after_delay(Some("120"), 1, cap), cap);
        assert_eq!(retry_after_delay(Some("0"), 1, cap), Duration::ZERO);
        assert_eq!(retry_after_delay(None, 2, cap), Duration::from_secs(2));
        assert_eq!(
            retry_after_delay(Some("not-a-number"), 3, Duration::from_secs(2)),
            Duration::from_secs(2)
        );
    }

    #[test]
    fn rate_limit_429_is_retried_with_retry_after() {
        let version = version_json(
            "retry1",
            "A",
            "1.0.0",
            "release",
            "2025-01-01T00:00:00Z",
            Vec::new(),
        );
        let server = TestServer::start(move |path, sequence| {
            if path == "/v2/version/retry1" && sequence == 1 {
                TestResponse {
                    status: 429,
                    body: b"{\"error\":\"rate limited\"}".to_vec(),
                    headers: vec![("Retry-After".to_string(), "0".to_string())],
                }
            } else if path == "/v2/version/retry1" {
                TestResponse::json(version.clone())
            } else {
                TestResponse::not_found()
            }
        });
        let client = mock_client(&server);
        let parsed = client
            .version("retry1")
            .expect("retry rate-limited request");
        assert_eq!(parsed.id, "retry1");
        assert_eq!(
            server
                .request_targets()
                .iter()
                .filter(|target| target.starts_with("/v2/version/retry1"))
                .count(),
            2
        );
    }

    #[test]
    fn json_http_errors_map_to_task_failure_codes() {
        let server = TestServer::start(|_, _| TestResponse::not_found());
        let client = mock_client(&server);
        let error = client.version("missing").expect_err("404 response");
        assert_eq!(error.code(), TaskErrorCode::NotFound);
        assert_eq!(error.status(), Some(404));
        assert!(error.message().contains("not found"));
        assert_eq!(
            task_error_code(&error.into_anyhow()),
            Some(TaskErrorCode::NotFound)
        );
    }

    #[test]
    fn cache_version_file_is_isolated_content_addressed_and_validated() {
        let ok_bytes = b"isolated-cache-ok-bytes";
        let fallback_bytes = b"isolated-cache-sha1-fallback";
        let expected_bad_bytes = b"expected-bad-bytes";
        let tampered_bytes = b"tampered-bytes";
        let cancelled_bytes = b"cancelled-cache-bytes";
        let ok_bytes_for_server = ok_bytes.to_vec();
        let fallback_bytes_for_server = fallback_bytes.to_vec();
        let tampered_bytes_for_server = tampered_bytes.to_vec();
        let server = TestServer::start(move |path, _| match path {
            "/files/ok.jar" => TestResponse::bytes(&ok_bytes_for_server),
            "/files/fallback.jar" => TestResponse::bytes(&fallback_bytes_for_server),
            "/files/bad.jar" => TestResponse::bytes(&tampered_bytes_for_server),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("version-file-cache");
        let cache_root = root.join("cache");
        let cancel = CancelToken::new();

        let make_file =
            |filename: &str, path: &str, bytes: &[u8], include_sha512: bool| ModrinthFile {
                url: server.url(path),
                filename: filename.to_string(),
                primary: true,
                size: bytes.len() as u64,
                hashes: ModrinthFileHashes {
                    sha1: Some(sha1_hex(bytes)),
                    sha512: include_sha512.then(|| sha512_hex(bytes)),
                },
            };
        let ok_file = make_file("A-a1.jar", "/files/ok.jar", ok_bytes, true);
        let ok_version = ModrinthVersion {
            files: vec![ok_file.clone()],
            ..sample_version(
                "a1",
                "A",
                ModrinthVersionType::Release,
                "2025-01-01T00:00:00Z",
                &["1.21.1"],
                &["fabric"],
            )
        };
        let ok_path = client
            .cache_version_file(&cache_root, &ok_version, &ok_file, &cancel, |_| {})
            .expect("cache version file");
        assert_eq!(
            ok_path.file_name().and_then(|name| name.to_str()),
            Some(format!("{}.jar", sha512_hex(ok_bytes)).as_str())
        );
        assert_eq!(fs::read(&ok_path).expect("read cached file"), ok_bytes);
        assert!(ok_path.starts_with(&cache_root));
        let downloads_after_first = server
            .request_targets()
            .iter()
            .filter(|target| target.starts_with("/files/ok.jar"))
            .count();
        assert_eq!(downloads_after_first, 1);

        let cached_again = client
            .cache_version_file(&cache_root, &ok_version, &ok_file, &cancel, |_| {})
            .expect("offline cache hit");
        assert_eq!(cached_again, ok_path);
        assert_eq!(
            fs::read(&cached_again).expect("read reused cache"),
            ok_bytes
        );
        assert_eq!(
            server
                .request_targets()
                .iter()
                .filter(|target| target.starts_with("/files/ok.jar"))
                .count(),
            downloads_after_first
        );

        fs::write(&ok_path, b"corrupt-cache").expect("corrupt cached file");
        client
            .cache_version_file(&cache_root, &ok_version, &ok_file, &cancel, |_| {})
            .expect("repair corrupt cache entry");
        assert_eq!(fs::read(&ok_path).expect("read repaired cache"), ok_bytes);
        assert_eq!(
            server
                .request_targets()
                .iter()
                .filter(|target| target.starts_with("/files/ok.jar"))
                .count(),
            downloads_after_first + 1
        );

        let fallback_file = make_file("B-b1.jar", "/files/fallback.jar", fallback_bytes, false);
        let fallback_version = ModrinthVersion {
            files: vec![fallback_file.clone()],
            ..sample_version(
                "b1",
                "B",
                ModrinthVersionType::Release,
                "2025-01-01T00:00:00Z",
                &["1.21.1"],
                &["fabric"],
            )
        };
        let fallback_path = client
            .cache_version_file(
                &cache_root,
                &fallback_version,
                &fallback_file,
                &cancel,
                |_| {},
            )
            .expect("cache with SHA-1 fallback");
        assert_eq!(
            fallback_path.file_name().and_then(|name| name.to_str()),
            Some(format!("{}.jar", sha1_hex(fallback_bytes)).as_str())
        );
        assert_eq!(
            fs::read(&fallback_path).expect("read fallback cache"),
            fallback_bytes
        );

        let bad_file = make_file("C-c1.jar", "/files/bad.jar", expected_bad_bytes, true);
        let bad_version = ModrinthVersion {
            files: vec![bad_file.clone()],
            ..sample_version(
                "c1",
                "C",
                ModrinthVersionType::Release,
                "2025-01-01T00:00:00Z",
                &["1.21.1"],
                &["fabric"],
            )
        };
        let bad_error = client
            .cache_version_file(&cache_root, &bad_version, &bad_file, &cancel, |_| {})
            .expect_err("hash mismatch must fail");
        assert!(
            matches!(
                bad_error.code(),
                TaskErrorCode::HashMismatch | TaskErrorCode::SizeMismatch
            ),
            "unexpected hash failure code: {:?}",
            bad_error.code()
        );
        assert!(
            !cache_root
                .join("files")
                .join(format!("{}.jar", sha512_hex(expected_bad_bytes)))
                .exists()
        );

        let cancelled_file = make_file("D-d1.jar", "/files/cancelled.jar", cancelled_bytes, true);
        let cancelled_version = ModrinthVersion {
            files: vec![cancelled_file.clone()],
            ..sample_version(
                "d1",
                "D",
                ModrinthVersionType::Release,
                "2025-01-01T00:00:00Z",
                &["1.21.1"],
                &["fabric"],
            )
        };
        let cancelled_token = CancelToken::new();
        cancelled_token.cancel();
        let cancelled_error = client
            .cache_version_file(
                &cache_root,
                &cancelled_version,
                &cancelled_file,
                &cancelled_token,
                |_| {},
            )
            .expect_err("cancelled cache request must fail");
        assert_eq!(cancelled_error.code(), TaskErrorCode::Cancelled);
        assert!(
            !server
                .request_targets()
                .iter()
                .any(|target| target.starts_with("/files/cancelled.jar"))
        );
        assert!(
            !cache_root
                .join("files")
                .join(format!("{}.jar", sha512_hex(cancelled_bytes)))
                .exists()
        );

        let unsafe_target_dir = cache_root
            .join("files")
            .join(format!("{}.jar", sha512_hex(b"directory-target")));
        fs::create_dir(&unsafe_target_dir).expect("create conflicting cache target directory");
        let dir_file = make_file(
            "E-e1.jar",
            "/files/directory.jar",
            b"directory-target",
            true,
        );
        let dir_version = ModrinthVersion {
            files: vec![dir_file.clone()],
            ..sample_version(
                "e1",
                "E",
                ModrinthVersionType::Release,
                "2025-01-01T00:00:00Z",
                &["1.21.1"],
                &["fabric"],
            )
        };
        let dir_error = client
            .cache_version_file(&cache_root, &dir_version, &dir_file, &cancel, |_| {})
            .expect_err("directory cache target must be rejected");
        assert_eq!(dir_error.code(), TaskErrorCode::Security);
        assert!(
            !server
                .request_targets()
                .iter()
                .any(|target| target.starts_with("/files/directory.jar"))
        );

        let file_root = root.join("not-a-directory");
        fs::write(&file_root, b"x").expect("write cache root file");
        let root_error = client
            .cache_version_file(&file_root, &ok_version, &ok_file, &cancel, |_| {})
            .expect_err("file cache root must be rejected");
        assert_eq!(root_error.code(), TaskErrorCode::Security);
    }

    #[test]
    fn installs_downloads_transactionally_and_records_ownership() {
        let server = TestServer::start(|path, _| match path {
            "/alpha.jar" => TestResponse::bytes(b"PK\x03\x04alpha-mod"),
            "/beta.jar" => TestResponse::bytes(b"PK\x03\x04beta-mod"),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("install-success");
        let alpha_bytes = b"PK\x03\x04alpha-mod";
        let beta_bytes = b"PK\x03\x04beta-mod";
        let plan = manual_plan(vec![
            download_item(
                "A",
                "a1",
                "alpha.jar",
                server.url("/alpha.jar"),
                alpha_bytes,
            ),
            download_item("B", "b1", "beta.jar", server.url("/beta.jar"), beta_bytes),
        ]);

        let report = client
            .install(root.path(), &plan, &CancelToken::new(), |_| {})
            .expect("install plan");

        assert_eq!(report.installed.len(), 2);
        assert_eq!(
            report
                .installed
                .iter()
                .map(|file| file.relative_path.as_str())
                .collect::<Vec<_>>(),
            vec!["mods/alpha.jar", "mods/beta.jar"]
        );
        assert_eq!(report.bytes, (alpha_bytes.len() + beta_bytes.len()) as u64);
        assert_eq!(report.ownership_revision, 1);
        assert_eq!(
            fs::read(root.join("mods/alpha.jar")).expect("alpha"),
            alpha_bytes
        );
        assert_eq!(
            fs::read(root.join("mods/beta.jar")).expect("beta"),
            beta_bytes
        );

        let store = ManagedFileStore::load(root.path()).expect("load ownership");
        assert_eq!(store.revision, 1);
        assert_eq!(store.files.len(), 2);
        let alpha_record = store
            .files
            .iter()
            .find(|record| record.relative_path == "mods/alpha.jar")
            .expect("alpha ownership record");
        assert_eq!(alpha_record.owner, "modrinth:A");
        assert_eq!(alpha_record.source, "modrinth:a1");
        assert_eq!(alpha_record.protection, FileProtection::Managed);
        assert_eq!(alpha_record.applied_sha256, sha256_hex(alpha_bytes));
        assert_eq!(alpha_record.expected_sha256, sha256_hex(alpha_bytes));

        let staging = root.join(".mossbridge/staging");
        if let Ok(mut entries) = fs::read_dir(&staging) {
            assert!(
                entries.next().is_none(),
                "staging directory must be cleaned"
            );
        }
    }

    #[test]
    fn hash_mismatch_leaves_no_target_and_preserves_ownership() {
        let server = TestServer::start(|path, _| match path {
            "/bad.jar" => TestResponse::bytes(b"tampered"),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("install-hash-mismatch");
        let mut store = ManagedFileStore::default();
        let unrelated = sha256_hex(b"unrelated");
        store.files.push(managed_record(
            "mods/other.jar",
            "modrinth:other1",
            "modrinth:OTHER",
            &unrelated,
        ));
        store.persist(root.path()).expect("persist initial store");
        assert_eq!(store.revision, 1);

        let expected = b"expected";
        let item = ModrinthDownload {
            project_id: "A".to_string(),
            version_id: "a1".to_string(),
            filename: "bad.jar".to_string(),
            relative_path: "mods/bad.jar".to_string(),
            url: server.url("/bad.jar"),
            size: 8,
            sha1: Some(sha1_hex(expected)),
            sha512: Some(sha512_hex(expected)),
        };
        let plan = manual_plan(vec![item]);
        let error = client
            .install(root.path(), &plan, &CancelToken::new(), |_| {})
            .expect_err("hash mismatch must fail");

        assert_eq!(error.code(), TaskErrorCode::HashMismatch);
        assert!(!root.join("mods/bad.jar").exists());
        let reloaded = ManagedFileStore::load(root.path()).expect("reload ownership");
        assert_eq!(reloaded.revision, 1);
        assert_eq!(reloaded.files.len(), 1);
        assert_eq!(reloaded.files[0].relative_path, "mods/other.jar");
        assert_eq!(reloaded.files[0].owner, "modrinth:OTHER");
        let staging = root.join(".mossbridge/staging");
        if let Ok(mut entries) = fs::read_dir(&staging) {
            assert!(
                entries.next().is_none(),
                "staging directory must be cleaned"
            );
        }
    }

    #[test]
    fn cancellation_leaves_no_partial_mods_or_ownership_changes() {
        let server = TestServer::start(|path, _| match path {
            "/first.jar" => TestResponse::bytes(b"first-mod-bytes"),
            "/second.jar" => TestResponse::bytes(b"second-mod-bytes"),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("install-cancel");
        let plan = manual_plan(vec![
            download_item(
                "A",
                "a1",
                "first.jar",
                server.url("/first.jar"),
                b"first-mod-bytes",
            ),
            download_item(
                "B",
                "b1",
                "second.jar",
                server.url("/second.jar"),
                b"second-mod-bytes",
            ),
        ]);
        let token = CancelToken::new();
        let token_from_progress = token.clone();
        let error = client
            .install(root.path(), &plan, &token, move |progress| {
                if progress.completed_bytes > 0 {
                    token_from_progress.cancel();
                }
            })
            .expect_err("cancelled installation must fail");

        assert_eq!(error.code(), TaskErrorCode::Cancelled);
        assert!(!root.join("mods/first.jar").exists());
        assert!(!root.join("mods/second.jar").exists());
        let store = ManagedFileStore::load(root.path()).expect("load ownership");
        assert!(store.files.is_empty());
        let staging = root.join(".mossbridge/staging");
        if let Ok(mut entries) = fs::read_dir(&staging) {
            assert!(
                entries.next().is_none(),
                "staging directory must be cleaned"
            );
        }
    }

    #[test]
    fn install_gate_blocks_new_blocking_compatibility_issue_and_preserves_state() {
        let base = shared_base_url();
        let candidate_bytes = fabric_jar_bytes(
            "gate-candidate-fixture",
            "candidate",
            "1.0.0",
            json!({
                "depends": {
                    "minecraft": "1.21.1",
                    "fabricloader": ">=0.16.0",
                    "requireddep": ">=1.0.0"
                }
            }),
        );
        let existing_bytes = fabric_jar_bytes(
            "gate-existing-fixture",
            "existing",
            "1.0.0",
            json!({
                "depends": {
                    "minecraft": "1.21.1",
                    "fabricloader": ">=0.16.0"
                }
            }),
        );
        let candidate_for_server = Arc::new(candidate_bytes.clone());
        let candidate_for_response = Arc::clone(&candidate_for_server);
        let base_for_server = base.clone();
        let server = TestServer::start(move |path, _| match path {
            "/v2/version/cand1" => TestResponse::json(version_json_with_download(
                "cand1",
                "CAND",
                "1.0.0",
                "release",
                "2025-01-01T00:00:00Z",
                &["fabric"],
                Vec::new(),
                format!("{base_for_server}/files/candidate.jar"),
                "CAND-cand1.jar",
                &candidate_for_response,
            )),
            "/files/candidate.jar" => TestResponse::bytes(&candidate_for_response),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("install-compatibility-gate");
        seed_managed_mod(
            root.path(),
            "mods/existing.jar",
            "mods/existing.jar",
            "EXISTING",
            "existing1",
            &existing_bytes,
        );
        let store_before = ManagedFileStore::load(root.path()).expect("load store before");
        assert_eq!(store_before.revision, 1);
        let installed =
            ModrinthInstalledMods::inspect(root.path(), &store_before, &CancelToken::new())
                .expect("inspect before");
        let options = ModrinthPlanOptions::new("1.21.1", "fabric")
            .loader_version("0.16.14")
            .java_major(Some(21))
            .side(ModEnvironment::Client);
        let plan = client
            .plan("cand1", &options, Some(&installed))
            .expect("plan candidate");
        assert!(plan.is_installable());
        assert_eq!(plan.download_items.len(), 1);

        let error = client
            .install_authorized(
                root.path(),
                &plan,
                &authorization_for(&plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("new blocking compatibility issue must block commit");
        assert_eq!(error.code, ModrinthErrorCode::CompatibilityConflict);
        assert!(error.message.contains("阻断性兼容问题"));
        assert!(error.message.contains("requireddep"));
        assert!(error.message.contains("替代建议"));

        assert_eq!(
            fs::read(root.join("mods/existing.jar")).expect("existing file remains"),
            existing_bytes
        );
        assert!(!root.join("mods/CAND-cand1.jar").exists());
        let store_after = ManagedFileStore::load(root.path()).expect("load store after");
        assert_eq!(store_after.revision, store_before.revision);
        assert_eq!(store_after.files.len(), 1);
        assert_eq!(store_after.files[0].owner, "modrinth:EXISTING");
        if let Ok(entries) = fs::read_dir(root.join(".mossbridge-tx")) {
            for entry in entries.flatten() {
                assert!(
                    !entry
                        .file_name()
                        .to_string_lossy()
                        .starts_with("modrinth-install-"),
                    "failed gate must clean up transaction workspace"
                );
            }
        }
    }

    #[test]
    fn install_rejects_stale_fingerprint_and_success_reports_compatibility_preview() {
        let base = shared_base_url();
        let mut state = 0x1234_5678_u32;
        let payload = (0..(256 * 1024))
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect::<Vec<_>>();
        let standalone_bytes = fabric_jar_bytes_with_payload(
            "standalone-install-fixture",
            "standalone",
            "1.0.0",
            json!({
                "depends": {
                    "minecraft": "1.21.1",
                    "fabricloader": ">=0.16.0"
                }
            }),
            &payload,
        );
        let keep_bytes = fabric_jar_bytes(
            "keep-existing-fixture",
            "keeper",
            "1.0.0",
            json!({
                "depends": {
                    "minecraft": "1.21.1",
                    "fabricloader": ">=0.16.0"
                }
            }),
        );
        let standalone_for_server = Arc::new(standalone_bytes.clone());
        let standalone_for_response = Arc::clone(&standalone_for_server);
        let base_for_server = base.clone();
        let server = TestServer::start(move |path, _| match path {
            "/v2/version/stand1" => TestResponse::json(version_json_with_download(
                "stand1",
                "STAND",
                "1.0.0",
                "release",
                "2025-01-01T00:00:00Z",
                &["fabric"],
                Vec::new(),
                format!("{base_for_server}/files/standalone.jar"),
                "STAND-stand1.jar",
                &standalone_for_response,
            )),
            "/files/standalone.jar" => TestResponse::bytes(&standalone_for_response),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("install-fingerprint");
        seed_managed_mod(
            root.path(),
            "mods/keeper.jar",
            "mods/keeper.jar",
            "KEEPER",
            "keeper1",
            &keep_bytes,
        );
        let store_before = ManagedFileStore::load(root.path()).expect("load store before");
        let installed =
            ModrinthInstalledMods::inspect(root.path(), &store_before, &CancelToken::new())
                .expect("inspect before");
        let options = ModrinthPlanOptions::new("1.21.1", "fabric")
            .loader_version("0.16.14")
            .java_major(Some(21));
        let plan = client
            .plan("stand1", &options, Some(&installed))
            .expect("plan standalone");
        assert!(plan.is_installable());
        assert!(plan.compatibility_fingerprint.is_empty());

        let mut stale_fingerprint = plan.clone();
        stale_fingerprint.compatibility_fingerprint = "f".repeat(64);
        refresh_plan_token(&mut stale_fingerprint, &options).expect("refresh stale plan token");
        assert_ne!(stale_fingerprint.plan_token, plan.plan_token);
        let error = client
            .install_authorized(
                root.path(),
                &stale_fingerprint,
                &authorization_for(&stale_fingerprint),
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("mismatched compatibility fingerprint must fail");
        assert_eq!(error.code, ModrinthErrorCode::ReplacementConfirmationStale);
        assert!(!root.join("mods/STAND-stand1.jar").exists());

        let changed_options = options.clone().java_major(Some(17));
        let mut changed_environment = plan.clone();
        refresh_plan_token(&mut changed_environment, &changed_options)
            .expect("refresh changed environment token");
        assert_ne!(changed_environment.plan_token, plan.plan_token);
        let old_token = ModrinthInstallAuthorization {
            plan_token: Some(plan.plan_token.clone()),
            replacement_confirmations: Vec::new(),
        };
        let stale_error = client
            .install_authorized(
                root.path(),
                &changed_environment,
                &old_token,
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("old environment token must be stale");
        assert_eq!(
            stale_error.code,
            ModrinthErrorCode::ReplacementConfirmationStale
        );

        let watcher = {
            let game_root = root.path().to_path_buf();
            thread::spawn(move || {
                let transactions = game_root.join(".mossbridge-tx");
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while std::time::Instant::now() < deadline {
                    if let Ok(entries) = fs::read_dir(&transactions) {
                        for entry in entries.flatten() {
                            if entry
                                .file_name()
                                .to_string_lossy()
                                .starts_with("modrinth-install-")
                                && fs::create_dir(entry.path().join("committed")).is_ok()
                            {
                                return true;
                            }
                        }
                    }
                    thread::yield_now();
                }
                false
            })
        };
        let failed = client
            .install_authorized(
                root.path(),
                &plan,
                &authorization_for(&plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("forced commit failure must rollback");
        assert!(watcher.join().expect("join commit watcher"));
        assert_eq!(failed.code, ModrinthErrorCode::Io);
        assert_eq!(
            fs::read(root.join("mods/keeper.jar")).expect("keeper remains"),
            keep_bytes
        );
        assert!(!root.join("mods/STAND-stand1.jar").exists());
        let rolled_back = ManagedFileStore::load(root.path()).expect("load rolled back store");
        assert_eq!(rolled_back.revision, store_before.revision);
        assert_eq!(rolled_back.files.len(), 1);
        assert_eq!(rolled_back.files[0].owner, "modrinth:KEEPER");

        let report = client
            .install_authorized(
                root.path(),
                &plan,
                &authorization_for(&plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect("install succeeds without new blocking issues");
        assert_eq!(report.installed.len(), 1);
        assert_eq!(
            fs::read(root.join("mods/STAND-stand1.jar")).expect("installed standalone"),
            standalone_bytes
        );
        let preview = report
            .compatibility
            .as_ref()
            .expect("install report includes compatibility preview");
        assert!(!preview.has_new_blocking_issues);
        assert!(
            preview
                .introduced_issues
                .iter()
                .all(|issue| !issue.blocking)
        );
        assert!(preview.changes.iter().any(|change| {
            change.kind == ModChangeKind::Add && change.relative_path == "mods/STAND-stand1.jar"
        }));
        assert_eq!(report.ownership_revision, store_before.revision + 1);
    }

    #[test]
    fn install_rejects_another_owners_file_without_network_or_changes() {
        let server = TestServer::start(|path, _| match path {
            "/alpha.jar" => TestResponse::bytes(b"new-content"),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("install-other-owner");
        fs::create_dir_all(root.join("mods")).expect("create mods");
        fs::write(root.join("mods/alpha.jar"), b"old-content").expect("write old mod");
        let mut store = ManagedFileStore::default();
        store.files.push(managed_record(
            "mods/alpha.jar",
            "curseforge:123",
            "curseforge:42",
            &sha256_hex(b"old-content"),
        ));
        store.persist(root.path()).expect("persist ownership");
        let plan = manual_plan(vec![download_item(
            "A",
            "a1",
            "alpha.jar",
            server.url("/alpha.jar"),
            b"new-content",
        )]);

        let error = client
            .install(root.path(), &plan, &CancelToken::new(), |_| {})
            .expect_err("another owner must block installation");

        assert_eq!(error.code(), TaskErrorCode::Security);
        assert_eq!(
            fs::read(root.join("mods/alpha.jar")).expect("old content"),
            b"old-content"
        );
        let reloaded = ManagedFileStore::load(root.path()).expect("reload ownership");
        assert_eq!(reloaded.revision, 1);
        assert_eq!(reloaded.files[0].owner, "curseforge:42");
        assert!(server.request_targets().is_empty());
    }

    #[test]
    fn install_rejects_unowned_existing_files_and_path_traversal() {
        let server = TestServer::start(|path, _| match path {
            "/alpha.jar" => TestResponse::bytes(b"new-content"),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("install-unowned");
        fs::create_dir_all(root.join("mods")).expect("create mods");
        fs::write(root.join("mods/alpha.jar"), b"user-content").expect("write user mod");
        let plan = manual_plan(vec![download_item(
            "A",
            "a1",
            "alpha.jar",
            server.url("/alpha.jar"),
            b"new-content",
        )]);
        let error = client
            .install(root.path(), &plan, &CancelToken::new(), |_| {})
            .expect_err("unowned file must block installation");
        assert_eq!(error.code(), TaskErrorCode::Security);
        assert_eq!(
            fs::read(root.join("mods/alpha.jar")).expect("user content"),
            b"user-content"
        );
        assert!(server.request_targets().is_empty());

        let mut traversal = download_item(
            "B",
            "b1",
            "escape.jar",
            server.url("/alpha.jar"),
            b"new-content",
        );
        traversal.relative_path = "../escape.jar".to_string();
        let traversal_plan = manual_plan(vec![traversal]);
        let error = client
            .install(root.path(), &traversal_plan, &CancelToken::new(), |_| {})
            .expect_err("traversal path must be rejected");
        assert_eq!(error.code(), TaskErrorCode::Security);
        assert!(
            !root
                .path()
                .parent()
                .expect("parent")
                .join("escape.jar")
                .exists()
        );
    }

    #[test]
    fn installed_mods_can_be_built_from_the_managed_store() {
        let mut store = ManagedFileStore::default();
        store.files.push(managed_record(
            "mods/alpha.jar",
            "modrinth:a1",
            "modrinth:A",
            &"c".repeat(64),
        ));
        store.files.push(managed_record(
            "mods/beta.jar",
            "curseforge:9",
            "curseforge:3",
            &"d".repeat(64),
        ));
        let installed = ModrinthInstalledMods::from_managed_store(&store);
        assert_eq!(installed.project_version("A"), Some("a1"));
        assert_eq!(installed.project_version("a"), Some("a1"));
        assert_eq!(installed.project_version("B"), None);
        assert!(installed.has_filename("ALPHA.JAR"));
        assert!(installed.has_filename("beta.jar"));
    }

    #[derive(Clone, Debug)]
    struct QueryTestRequest {
        method: String,
        target: String,
        body: Vec<u8>,
    }

    struct QueryTestServer {
        address: SocketAddr,
        requests: Arc<Mutex<Vec<QueryTestRequest>>>,
    }

    impl QueryTestServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&QueryTestRequest, usize) -> TestResponse + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind query test server");
            let address = listener.local_addr().expect("query server address");
            let requests = Arc::new(Mutex::new(Vec::new()));
            let requests_for_thread = Arc::clone(&requests);
            let handler = Arc::new(handler);
            thread::spawn(move || {
                while let Ok((mut stream, _)) = listener.accept() {
                    let requests = Arc::clone(&requests_for_thread);
                    let handler = Arc::clone(&handler);
                    thread::spawn(move || {
                        let Some(request) = read_query_test_request(&mut stream) else {
                            return;
                        };
                        let sequence = {
                            let mut requests = requests
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner);
                            requests.push(request.clone());
                            requests.len()
                        };
                        write_response(&mut stream, handler(&request, sequence));
                    });
                }
            });
            Self { address, requests }
        }

        fn base_url(&self) -> String {
            format!("http://{}/v2", self.address)
        }

        fn requests(&self) -> Vec<QueryTestRequest> {
            self.requests
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }
    }

    fn read_query_test_request(stream: &mut TcpStream) -> Option<QueryTestRequest> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        while !bytes.windows(4).any(|window| window == b"\r\n\r\n") {
            let read = stream.read(&mut buffer).ok()?;
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&buffer[..read]);
        }
        let header_end = bytes.windows(4).position(|window| window == b"\r\n\r\n")? + 4;
        let headers = String::from_utf8_lossy(&bytes[..header_end]);
        let mut lines = headers.lines();
        let mut request_line = lines.next()?.split_whitespace();
        let method = request_line.next()?.to_string();
        let target = request_line.next()?.to_string();
        let content_length = lines
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let mut body = bytes[header_end..].to_vec();
        while body.len() < content_length {
            let read = stream.read(&mut buffer).ok()?;
            if read == 0 {
                break;
            }
            body.extend_from_slice(&buffer[..read]);
        }
        body.truncate(content_length);
        Some(QueryTestRequest {
            method,
            target,
            body,
        })
    }

    fn query_test_client(server: &QueryTestServer) -> ModrinthClient {
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .user_agent("mossbridge/query-test")
            .build()
            .expect("build query test client");
        ModrinthClient::with_client(server.base_url(), client).expect("query test Modrinth client")
    }

    #[test]
    fn plan_with_cancel_stops_in_flight_metadata_request() {
        let target = version_json(
            "a1",
            "A",
            "1.0.0",
            "release",
            "2025-01-01T00:00:00Z",
            Vec::new(),
        );
        let server = QueryTestServer::start(move |request, _| {
            if request.target.starts_with("/v2/version/a1") {
                thread::sleep(Duration::from_millis(150));
            }
            TestResponse::json(target.clone())
        });
        let client = query_test_client(&server);
        let cancel = CancelToken::new();
        let cancel_from_thread = cancel.clone();
        let canceller = thread::spawn(move || {
            thread::sleep(Duration::from_millis(20));
            cancel_from_thread.cancel();
        });
        let error = client
            .plan_with_cancel(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric"),
                None,
                &cancel,
            )
            .expect_err("cancelled plan query must stop");
        canceller.join().expect("join canceller");
        assert_eq!(error.code(), TaskErrorCode::Cancelled);
        assert_eq!(server.requests().len(), 1);
    }

    #[test]
    fn cancelable_hash_lookup_sends_only_digests_and_normalizes_response() {
        let hash = "a".repeat(40);
        let mut version = version_json_full(
            "v1",
            "P1",
            "1.0.0",
            "release",
            "2026-01-02T03:04:05Z",
            &["1.21.1"],
            &["fabric"],
            Vec::new(),
        );
        version["changelog"] = json!("Fixed a crash");
        let expected_hash = hash.clone();
        let server = QueryTestServer::start(move |request, _| {
            assert_eq!(request.method, "POST");
            assert_eq!(request.target, "/v2/version_files");
            let body: Value = serde_json::from_slice(&request.body).expect("JSON request body");
            let object = body.as_object().expect("JSON object body");
            assert_eq!(object.len(), 2);
            assert_eq!(body["algorithm"], "sha1");
            assert_eq!(body["hashes"], json!([expected_hash.clone()]));
            let mut response = serde_json::Map::new();
            response.insert(expected_hash.to_uppercase(), version.clone());
            TestResponse::json(Value::Object(response))
        });
        let client = query_test_client(&server);
        let found = client
            .version_files_by_sha1_with_cancel(
                &[hash.clone(), hash.to_uppercase()],
                &CancelToken::new(),
            )
            .expect("hash lookup");
        assert_eq!(found.len(), 1);
        assert_eq!(found[&hash].id, "v1");
        assert_eq!(found[&hash].changelog.as_deref(), Some("Fixed a crash"));
        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert!(
            !String::from_utf8_lossy(&requests[0].body).contains("mods/"),
            "hash lookup must not include local paths"
        );

        let missing = QueryTestServer::start(|_, _| TestResponse::not_found());
        let client = query_test_client(&missing);
        assert!(
            client
                .version_file_by_sha1_with_cancel(&hash, &CancelToken::new())
                .expect("404 hash lookup")
                .is_none()
        );
        assert_eq!(
            missing.requests()[0].target,
            format!("/v2/version_file/{hash}?algorithm=sha1")
        );
        assert!(
            client
                .version_files_by_sha1_with_cancel(&["not-a-sha1".to_string()], &CancelToken::new())
                .is_err()
        );
        assert!(
            client
                .version_file_by_sha1_with_cancel("../outside", &CancelToken::new())
                .is_err()
        );

        let member: ModrinthTeamMember = serde_json::from_value(json!({
            "role": "Owner",
            "user": {"username": "alice", "name": "Alice"}
        }))
        .expect("parse team member");
        assert_eq!(member.role, "Owner");
        assert_eq!(member.user.username, "alice");
        assert_eq!(member.user.name.as_deref(), Some("Alice"));
    }

    #[test]
    fn cancelable_query_honors_retry_after_and_shared_rate_limit() {
        assert_eq!(
            parse_http_date_seconds("Thu, 01 Jan 1970 00:00:01 GMT"),
            Some(1)
        );
        assert!(
            query_retry_after_delay(Some("120"), 1, Duration::from_secs(1)).is_err(),
            "an excessive Retry-After must fail instead of retrying early"
        );
        let project = json!({
            "id": "P1",
            "title": "Project One",
            "project_type": "mod",
            "client_side": "required",
            "server_side": "optional"
        });
        let project_for_handler = project.clone();
        let server = QueryTestServer::start(move |_, sequence| {
            if sequence == 1 {
                TestResponse {
                    status: 429,
                    body: br#"{"error":"rate limited"}"#.to_vec(),
                    headers: vec![("Retry-After".to_string(), "1".to_string())],
                }
            } else {
                TestResponse::json(project_for_handler.clone())
            }
        });
        let client = query_test_client(&server).with_retry_policy(0, Duration::from_millis(10));
        let token = CancelToken::new();
        let error = client
            .project_with_cancel("P1", &token)
            .expect_err("first rate-limited response must fail when retries are disabled");
        assert_eq!(error.status(), Some(429));

        let started = std::time::Instant::now();
        let resolved_project = client
            .project_with_cancel("P1", &token)
            .expect("follow-up request after Retry-After");
        assert_eq!(resolved_project.id, "P1");
        assert!(
            started.elapsed() >= Duration::from_millis(850),
            "follow-up requests must wait for the shared Retry-After deadline"
        );
        assert_eq!(server.requests().len(), 2);

        let server = QueryTestServer::start(move |_, sequence| {
            if sequence == 1 {
                TestResponse {
                    status: 429,
                    body: br#"{"error":"rate limited"}"#.to_vec(),
                    headers: vec![("Retry-After".to_string(), "0".to_string())],
                }
            } else {
                TestResponse::json(project.clone())
            }
        });
        let client = query_test_client(&server).with_retry_policy(1, Duration::from_millis(10));
        assert_eq!(
            client
                .project_with_cancel("P1", &CancelToken::new())
                .expect("retry after Retry-After")
                .id,
            "P1"
        );
        assert_eq!(server.requests().len(), 2);
    }

    #[test]
    fn cancelable_query_stops_during_retry_wait_and_in_flight_request() {
        let server = QueryTestServer::start(|_, _| TestResponse {
            status: 429,
            body: br#"{"error":"rate limited"}"#.to_vec(),
            headers: vec![("Retry-After".to_string(), "5".to_string())],
        });
        let client = query_test_client(&server).with_retry_policy(1, Duration::from_secs(5));
        let token = CancelToken::new();
        let cancel = token.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel.cancel();
        });
        let started = std::time::Instant::now();
        let error = client
            .project_with_cancel("P1", &token)
            .expect_err("Retry-After wait must be cancellable");
        assert_eq!(error.code(), TaskErrorCode::Cancelled);
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(server.requests().len(), 1);

        let slow = QueryTestServer::start(|_, _| {
            thread::sleep(Duration::from_millis(900));
            TestResponse::json(json!({
                "id": "SLOW",
                "title": "Slow",
                "project_type": "mod",
                "client_side": "required",
                "server_side": "optional"
            }))
        });
        let client = query_test_client(&slow);
        let token = CancelToken::new();
        let cancel = token.clone();
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(80));
            cancel.cancel();
        });
        let started = std::time::Instant::now();
        let error = client
            .project_with_cancel("SLOW", &token)
            .expect_err("in-flight request must be cancellable");
        assert_eq!(error.code(), TaskErrorCode::Cancelled);
        assert!(started.elapsed() < Duration::from_millis(600));
    }

    #[test]
    fn inspection_detects_healthy_missing_disabled_modified_duplicate_and_unmanaged_files() {
        let server = routes_server(route_map(vec![(
            "/v2/version/a1",
            version_json(
                "a1",
                "A",
                "1.0.0",
                "release",
                "2025-01-01T00:00:00Z",
                Vec::new(),
            ),
        )]));
        let client = mock_client(&server);
        let options = ModrinthPlanOptions::new("1.21.1", "fabric");
        let root = TempDirectory::new("inspect-matrix");
        seed_managed_mod(
            root.path(),
            "mods/A-a1.jar",
            "mods/A-a1.jar",
            "A",
            "a1",
            b"healthy-content",
        );

        let store = ManagedFileStore::load(root.path()).expect("load store");
        let healthy = ModrinthInstalledMods::inspect(root.path(), &store, &CancelToken::new())
            .expect("inspect healthy");
        assert_eq!(
            healthy.project_states("A")[0].status,
            ModrinthInstalledFileStatus::Healthy
        );
        let repeated = client
            .plan("a1", &options, Some(&healthy))
            .expect("repeat healthy plan");
        assert_eq!(repeated.download_items.len(), 0);
        assert_eq!(repeated.replacements.len(), 0);
        assert_eq!(
            repeated
                .satisfied
                .iter()
                .map(|entry| entry.project_id.as_str())
                .collect::<Vec<_>>(),
            vec!["A"]
        );

        fs::remove_file(root.join("mods/A-a1.jar")).expect("delete installed file");
        let missing = ModrinthInstalledMods::inspect(root.path(), &store, &CancelToken::new())
            .expect("inspect missing");
        assert_eq!(
            missing.project_states("A")[0].status,
            ModrinthInstalledFileStatus::Missing
        );
        let missing_plan = client
            .plan("a1", &options, Some(&missing))
            .expect("plan missing reinstall");
        assert_eq!(missing_plan.replacements.len(), 1);
        assert_eq!(
            missing_plan.replacements[0].replacement_type,
            ModrinthReplacementType::Reinstall
        );
        assert_eq!(
            missing_plan.replacements[0].installed_status,
            ModrinthInstalledFileStatus::Missing
        );
        assert!(missing_plan.replacements[0].can_confirm);
        assert_eq!(missing_plan.download_items.len(), 1);

        fs::write(root.join("mods/A-a1.jar.disabled"), b"healthy-content")
            .expect("write disabled mod");
        let disabled = ModrinthInstalledMods::inspect(root.path(), &store, &CancelToken::new())
            .expect("inspect disabled");
        assert_eq!(
            disabled.project_states("A")[0].status,
            ModrinthInstalledFileStatus::Disabled
        );
        assert!(!disabled.project_states("A")[0].enabled);
        let disabled_plan = client
            .plan("a1", &options, Some(&disabled))
            .expect("plan disabled reinstall");
        assert_eq!(disabled_plan.replacements.len(), 1);
        assert_eq!(
            disabled_plan.replacements[0].installed_file_name,
            "A-a1.jar.disabled"
        );
        assert!(!disabled_plan.replacements[0].installed_enabled);
        assert_eq!(disabled_plan.download_items.len(), 1);

        fs::write(root.join("mods/A-a1.jar"), b"healthy-content").expect("write duplicate active");
        let duplicate = ModrinthInstalledMods::inspect(root.path(), &store, &CancelToken::new())
            .expect("inspect duplicate");
        assert!(
            duplicate
                .project_states("A")
                .iter()
                .any(|state| state.duplicate)
        );
        let duplicate_plan = client
            .plan("a1", &options, Some(&duplicate))
            .expect("plan duplicate conflict");
        assert!(!duplicate_plan.is_installable());
        assert_eq!(
            duplicate_plan.conflicts[0].code,
            Some(ModrinthErrorCode::DuplicateManagedFile)
        );
        assert!(!duplicate_plan.replacements[0].can_confirm);

        let unmanaged_root = TempDirectory::new("inspect-unmanaged");
        fs::create_dir_all(unmanaged_root.join("mods")).expect("create mods");
        fs::write(unmanaged_root.join("mods/A-a1.jar"), b"manual-content")
            .expect("write manual mod");
        let empty_store = ManagedFileStore::load(unmanaged_root.path()).expect("empty store");
        let unmanaged = ModrinthInstalledMods::inspect(
            unmanaged_root.path(),
            &empty_store,
            &CancelToken::new(),
        )
        .expect("inspect unmanaged");
        assert!(unmanaged.unmanaged_paths.contains("mods/a-a1.jar"));
        let unmanaged_plan = client
            .plan("a1", &options, Some(&unmanaged))
            .expect("plan unmanaged conflict");
        assert!(!unmanaged_plan.is_installable());
        assert_eq!(
            unmanaged_plan.conflicts[0].code,
            Some(ModrinthErrorCode::UnmanagedFile)
        );
        assert!(
            unmanaged_plan.conflicts[0]
                .message
                .contains("不是由 Mossbridge 安装")
        );
        assert!(unmanaged_plan.replacements.is_empty());

        let modified_root = TempDirectory::new("inspect-modified");
        seed_managed_mod(
            modified_root.path(),
            "mods/A-a1.jar",
            "mods/A-a1.jar",
            "A",
            "a1",
            b"original-content",
        );
        fs::write(modified_root.join("mods/A-a1.jar"), b"user-edited").expect("modify managed mod");
        let modified_store = ManagedFileStore::load(modified_root.path()).expect("load store");
        let modified = ModrinthInstalledMods::inspect(
            modified_root.path(),
            &modified_store,
            &CancelToken::new(),
        )
        .expect("inspect modified");
        assert_eq!(
            modified.project_states("A")[0].status,
            ModrinthInstalledFileStatus::Modified
        );
        let modified_plan = client
            .plan("a1", &options, Some(&modified))
            .expect("plan modified conflict");
        assert!(!modified_plan.is_installable());
        assert_eq!(
            modified_plan.conflicts[0].code,
            Some(ModrinthErrorCode::ModifiedManagedFile)
        );
        assert_eq!(modified_plan.replacements.len(), 1);
        assert!(!modified_plan.replacements[0].can_confirm);

        let corrupt_root = TempDirectory::new("inspect-corrupt-record");
        seed_managed_mod(
            corrupt_root.path(),
            "mods/A-a1.jar",
            "mods/A-a1.jar",
            "A",
            "a1",
            b"record-content",
        );
        let mut corrupt_store =
            ManagedFileStore::load(corrupt_root.path()).expect("load corrupt store");
        corrupt_store.files[0].expected_sha256 = "f".repeat(64);
        corrupt_store
            .persist(corrupt_root.path())
            .expect("persist corrupt store");
        let corrupt = ModrinthInstalledMods::inspect(
            corrupt_root.path(),
            &corrupt_store,
            &CancelToken::new(),
        )
        .expect("inspect corrupt record");
        assert_eq!(
            corrupt.project_states("A")[0].status,
            ModrinthInstalledFileStatus::Corrupt
        );

        let foreign_root = TempDirectory::new("inspect-foreign-owner");
        fs::create_dir_all(foreign_root.join("mods")).expect("create foreign mods");
        fs::write(foreign_root.join("mods/A-a1.jar"), b"pack-content")
            .expect("write foreign pack mod");
        let mut foreign_store = ManagedFileStore::default();
        foreign_store.files.push(managed_record(
            "mods/A-a1.jar",
            "pack:example",
            "pack:example",
            &sha256_hex(b"pack-content"),
        ));
        foreign_store
            .persist(foreign_root.path())
            .expect("persist foreign store");
        let foreign = ModrinthInstalledMods::inspect(
            foreign_root.path(),
            &foreign_store,
            &CancelToken::new(),
        )
        .expect("inspect foreign owner");
        let foreign_plan = client
            .plan("a1", &options, Some(&foreign))
            .expect("plan foreign owner conflict");
        assert!(!foreign_plan.is_installable());
        assert_eq!(
            foreign_plan.conflicts[0].code,
            Some(ModrinthErrorCode::ForeignOwnedFile)
        );
    }

    #[test]
    fn identified_unmanaged_file_same_path_replacement_rolls_back_and_succeeds() {
        let root = TempDirectory::new("unmanaged-same-path");
        let metadata = json!({
            "depends": {
                "minecraft": "1.21.1",
                "fabricloader": ">=0.16.0"
            }
        });
        let manual_bytes = fabric_jar_bytes(
            "unmanaged-manual-fixture",
            "sodiumlike",
            "0.9.0",
            metadata.clone(),
        );
        let target_bytes = fabric_jar_bytes(
            "unmanaged-target-fixture",
            "sodiumlike",
            "1.0.0",
            metadata.clone(),
        );
        let unrelated_bytes = fabric_jar_bytes(
            "unmanaged-unrelated-fixture",
            "unrelated",
            "1.0.0",
            metadata,
        );
        fs::create_dir_all(root.join("mods")).expect("create mods");
        fs::write(root.join("mods/manual-sodium.jar"), &manual_bytes).expect("write manual mod");
        seed_managed_mod(
            root.path(),
            "mods/unrelated.jar",
            "mods/unrelated.jar",
            "OTHER",
            "other1",
            &unrelated_bytes,
        );
        let manual_sha1 = sha1_hex(&manual_bytes);
        let manual_sha256 = sha256_hex(&manual_bytes);
        let manual_version = version_json(
            "old",
            "A",
            "0.9.0",
            "release",
            "2024-01-01T00:00:00Z",
            Vec::new(),
        );
        let target_bytes = Arc::new(target_bytes);
        let target_bytes_for_server = Arc::clone(&target_bytes);
        let base_cell = Arc::new(OnceLock::<String>::new());
        let base_for_server = Arc::clone(&base_cell);
        let sha1_for_server = manual_sha1.clone();
        let server = QueryTestServer::start(move |request, _| {
            let path = request.target.split('?').next().unwrap_or("/");
            let base = base_for_server
                .get()
                .expect("server base URL initialized")
                .clone();
            match (request.method.as_str(), path) {
                ("GET", "/v2/version/a1") => TestResponse::json(version_json_with_download(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    &["fabric"],
                    Vec::new(),
                    format!("{base}/files/a1.jar"),
                    "manual-sodium.jar",
                    &target_bytes_for_server,
                )),
                ("GET", "/files/a1.jar") => TestResponse::bytes(&target_bytes_for_server),
                ("POST", "/v2/version_files") => {
                    let body: Value =
                        serde_json::from_slice(&request.body).expect("hash lookup body");
                    assert_eq!(body["algorithm"], "sha1");
                    assert!(
                        body["hashes"]
                            .as_array()
                            .expect("hashes array")
                            .iter()
                            .any(|hash| hash.as_str() == Some(sha1_for_server.as_str()))
                    );
                    let mut mapping = serde_json::Map::new();
                    mapping.insert(sha1_for_server.clone(), manual_version.clone());
                    TestResponse::json(Value::Object(mapping))
                }
                _ => TestResponse::not_found(),
            }
        });
        base_cell
            .set(format!("http://{}", server.address))
            .expect("set server base URL");
        let client = query_test_client(&server);
        let store = ManagedFileStore::load(root.path()).expect("load initial store");
        assert_eq!(store.revision, 1);
        let installed = ModrinthInstalledMods::inspect(root.path(), &store, &CancelToken::new())
            .expect("inspect unmanaged file");
        assert_eq!(
            installed.unmanaged_sha1.get("mods/manual-sodium.jar"),
            Some(&manual_sha1)
        );
        assert_eq!(
            installed.unmanaged_sha256.get("mods/manual-sodium.jar"),
            Some(&manual_sha256)
        );

        let options = ModrinthPlanOptions::new("1.21.1", "fabric")
            .loader_version("0.16.14")
            .java_major(Some(21));
        let plan = client
            .plan("a1", &options, Some(&installed))
            .expect("plan with identified unmanaged file");
        assert!(plan.is_installable());
        assert!(plan.conflicts.is_empty());
        assert!(plan.requires_confirmation);
        assert_eq!(plan.replacements.len(), 1);
        let replacement = &plan.replacements[0];
        assert!(replacement.can_confirm);
        assert_eq!(
            replacement.installed_relative_path,
            "mods/manual-sodium.jar"
        );
        assert_eq!(replacement.target_relative_path, "mods/manual-sodium.jar");
        assert_eq!(
            replacement.installed_sha256.as_deref(),
            Some(manual_sha256.as_str())
        );
        assert!(replacement.installed_expected_sha256.is_none());
        assert!(replacement.installed_applied_sha256.is_none());
        assert_eq!(plan.download_items.len(), 1);

        let unconfirmed = client
            .install_authorized(
                root.path(),
                &plan,
                &ModrinthInstallAuthorization::default(),
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("unconfirmed unmanaged replacement must fail");
        assert_eq!(
            unconfirmed.code,
            ModrinthErrorCode::ReplacementConfirmationRequired
        );
        assert_eq!(
            fs::read(root.join("mods/manual-sodium.jar")).expect("manual file remains"),
            manual_bytes
        );
        assert!(!root.join("mods/A-a1.jar").exists());

        let commit_watcher = {
            let game_root = root.path().to_path_buf();
            thread::spawn(move || {
                let transactions = game_root.join(".mossbridge-tx");
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                while std::time::Instant::now() < deadline {
                    if let Ok(entries) = fs::read_dir(&transactions) {
                        for entry in entries.flatten() {
                            if entry
                                .file_name()
                                .to_string_lossy()
                                .starts_with("modrinth-install-")
                                && fs::create_dir(entry.path().join("committed")).is_ok()
                            {
                                return true;
                            }
                        }
                    }
                    thread::yield_now();
                }
                false
            })
        };
        let failed = client
            .install_authorized(
                root.path(),
                &plan,
                &authorization_for(&plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("forced commit failure must roll back");
        assert!(commit_watcher.join().expect("join commit watcher"));
        assert_eq!(failed.code, ModrinthErrorCode::Io);
        assert_eq!(
            fs::read(root.join("mods/manual-sodium.jar")).expect("manual file restored"),
            manual_bytes
        );
        assert!(!root.join("mods/A-a1.jar").exists());
        let rolled_back_store = ManagedFileStore::load(root.path()).expect("reload store");
        assert_eq!(rolled_back_store.revision, 1);
        assert_eq!(rolled_back_store.files.len(), 1);
        assert_eq!(rolled_back_store.files[0].owner, "modrinth:OTHER");

        let report = client
            .install_authorized(
                root.path(),
                &plan,
                &authorization_for(&plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect("confirmed replacement succeeds");
        assert_eq!(report.replaced.len(), 1);
        assert_eq!(report.installed.len(), 1);
        assert_eq!(
            fs::read(root.join("mods/manual-sodium.jar")).expect("replaced file"),
            target_bytes.as_slice()
        );
        let updated_store = ManagedFileStore::load(root.path()).expect("load updated store");
        assert_eq!(updated_store.revision, 2);
        assert_eq!(updated_store.files.len(), 2);
        let replaced_record = updated_store
            .files
            .iter()
            .find(|record| record.relative_path == "mods/manual-sodium.jar")
            .expect("replacement ownership record");
        assert_eq!(replaced_record.owner, "modrinth:A");
        assert_eq!(replaced_record.source, "modrinth:a1");
        assert_eq!(
            replaced_record.applied_sha256,
            sha256_hex(target_bytes.as_slice())
        );
    }

    #[test]
    fn identified_unmanaged_file_different_path_can_be_replaced() {
        let root = TempDirectory::new("unmanaged-different-path");
        let manual_bytes = b"manual-sodium-jar";
        let target_bytes = b"official-sodium-jar";
        fs::create_dir_all(root.join("mods")).expect("create mods");
        fs::write(root.join("mods/manual-sodium.jar"), manual_bytes).expect("write manual mod");
        let manual_sha1 = sha1_hex(manual_bytes);
        let manual_version = version_json(
            "old",
            "A",
            "0.9.0",
            "release",
            "2024-01-01T00:00:00Z",
            Vec::new(),
        );
        let target_bytes = Arc::new(target_bytes.to_vec());
        let target_bytes_for_server = Arc::clone(&target_bytes);
        let base_cell = Arc::new(OnceLock::<String>::new());
        let base_for_server = Arc::clone(&base_cell);
        let sha1_for_server = manual_sha1.clone();
        let server = QueryTestServer::start(move |request, _| {
            let path = request.target.split('?').next().unwrap_or("/");
            let base = base_for_server
                .get()
                .expect("server base URL initialized")
                .clone();
            match (request.method.as_str(), path) {
                ("GET", "/v2/version/a1") => TestResponse::json(version_json_with_download(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    &["fabric"],
                    Vec::new(),
                    format!("{base}/files/a1.jar"),
                    "A-a1.jar",
                    &target_bytes_for_server,
                )),
                ("GET", "/files/a1.jar") => TestResponse::bytes(&target_bytes_for_server),
                ("POST", "/v2/version_files") => {
                    let body: Value =
                        serde_json::from_slice(&request.body).expect("hash lookup body");
                    assert_eq!(body["algorithm"], "sha1");
                    let mut mapping = serde_json::Map::new();
                    mapping.insert(sha1_for_server.clone(), manual_version.clone());
                    TestResponse::json(Value::Object(mapping))
                }
                _ => TestResponse::not_found(),
            }
        });
        base_cell
            .set(format!("http://{}", server.address))
            .expect("set server base URL");
        let client = query_test_client(&server);
        let store = ManagedFileStore::load(root.path()).expect("load store");
        let installed = ModrinthInstalledMods::inspect(root.path(), &store, &CancelToken::new())
            .expect("inspect manual mod");
        let plan = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric"),
                Some(&installed),
            )
            .expect("plan replacement with different filename");
        assert!(plan.is_installable());
        assert_eq!(plan.replacements.len(), 1);
        assert_eq!(
            plan.replacements[0].installed_relative_path,
            "mods/manual-sodium.jar"
        );
        assert_eq!(plan.replacements[0].target_relative_path, "mods/A-a1.jar");
        assert!(plan.replacements[0].can_confirm);

        let report = client
            .install_authorized(
                root.path(),
                &plan,
                &authorization_for(&plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect("install replacement with different filename");
        assert_eq!(report.removed_files, vec!["mods/manual-sodium.jar"]);
        assert!(!root.join("mods/manual-sodium.jar").exists());
        assert_eq!(
            fs::read(root.join("mods/A-a1.jar")).expect("new file"),
            target_bytes.as_slice()
        );
        let updated_store = ManagedFileStore::load(root.path()).expect("load updated store");
        assert_eq!(updated_store.revision, 1);
        assert_eq!(updated_store.files.len(), 1);
        assert_eq!(updated_store.files[0].relative_path, "mods/A-a1.jar");
        assert_eq!(updated_store.files[0].owner, "modrinth:A");
        let preview = report.compatibility.expect("compatibility preview");
        assert!(
            preview
                .changes
                .iter()
                .any(|change| change.kind == ModChangeKind::Delete)
        );
        assert!(
            preview
                .changes
                .iter()
                .any(|change| change.kind == ModChangeKind::Add)
        );
        assert!(!preview.has_new_blocking_issues);
    }

    #[test]
    fn identified_unmanaged_exact_version_is_satisfied_unless_disabled() {
        let manual_bytes = b"exact-manual-version";
        let manual_sha1 = sha1_hex(manual_bytes);
        let target = version_json_with_download(
            "a1",
            "A",
            "1.0.0",
            "release",
            "2025-01-01T00:00:00Z",
            &["fabric"],
            Vec::new(),
            "https://cdn.modrinth.com/data/A/versions/a1/A-a1.jar".to_string(),
            "A-a1.jar",
            manual_bytes,
        );
        let sha1_for_server = manual_sha1.clone();
        let server = QueryTestServer::start(move |request, _| {
            let path = request.target.split('?').next().unwrap_or("/");
            match (request.method.as_str(), path) {
                ("GET", "/v2/version/a1") => TestResponse::json(target.clone()),
                ("POST", "/v2/version_files") => {
                    let mut mapping = serde_json::Map::new();
                    mapping.insert(sha1_for_server.clone(), target.clone());
                    TestResponse::json(Value::Object(mapping))
                }
                _ => TestResponse::not_found(),
            }
        });
        let client = query_test_client(&server);
        let options = ModrinthPlanOptions::new("1.21.1", "fabric");

        let enabled_root = TempDirectory::new("unmanaged-exact-enabled");
        fs::create_dir_all(enabled_root.join("mods")).expect("create mods");
        fs::write(enabled_root.join("mods/manual-a.jar"), manual_bytes).expect("write manual mod");
        let enabled_store = ManagedFileStore::load(enabled_root.path()).expect("load store");
        let enabled_installed = ModrinthInstalledMods::inspect(
            enabled_root.path(),
            &enabled_store,
            &CancelToken::new(),
        )
        .expect("inspect exact unmanaged file");
        let satisfied = client
            .plan("a1", &options, Some(&enabled_installed))
            .expect("plan exact unmanaged version");
        assert!(satisfied.is_installable());
        assert!(!satisfied.requires_confirmation);
        assert!(satisfied.replacements.is_empty());
        assert!(satisfied.download_items.is_empty());
        assert_eq!(satisfied.satisfied.len(), 1);
        assert_eq!(satisfied.satisfied[0].version_id, "a1");
        let report = client
            .install_authorized(
                enabled_root.path(),
                &satisfied,
                &authorization_for(&satisfied),
                &CancelToken::new(),
                |_| {},
            )
            .expect("satisfied plan is a no-op");
        assert!(report.installed.is_empty());
        assert!(report.compatibility.is_none());
        assert_eq!(
            fs::read(enabled_root.join("mods/manual-a.jar")).expect("manual file remains"),
            manual_bytes
        );

        let disabled_root = TempDirectory::new("unmanaged-exact-disabled");
        fs::create_dir_all(disabled_root.join("mods")).expect("create disabled mods");
        fs::write(
            disabled_root.join("mods/manual-a.jar.disabled"),
            manual_bytes,
        )
        .expect("write disabled manual mod");
        let disabled_store =
            ManagedFileStore::load(disabled_root.path()).expect("load disabled store");
        let disabled_installed = ModrinthInstalledMods::inspect(
            disabled_root.path(),
            &disabled_store,
            &CancelToken::new(),
        )
        .expect("inspect disabled unmanaged file");
        let reenable = client
            .plan("a1", &options, Some(&disabled_installed))
            .expect("disabled exact unmanaged version needs confirmation");
        assert!(reenable.is_installable());
        assert_eq!(reenable.replacements.len(), 1);
        assert!(reenable.replacements[0].can_confirm);
        assert_eq!(
            reenable.replacements[0].installed_relative_path,
            "mods/manual-a.jar.disabled"
        );
        assert_eq!(reenable.download_items.len(), 1);
    }

    #[test]
    fn unidentified_unmanaged_file_at_target_path_remains_blocked() {
        let root = TempDirectory::new("unmanaged-unidentified");
        fs::create_dir_all(root.join("mods")).expect("create mods");
        fs::write(root.join("mods/A-a1.jar"), b"unknown-manual-file").expect("write manual file");
        let target = version_json(
            "a1",
            "A",
            "1.0.0",
            "release",
            "2025-01-01T00:00:00Z",
            Vec::new(),
        );
        let server = QueryTestServer::start(move |request, _| {
            let path = request.target.split('?').next().unwrap_or("/");
            match (request.method.as_str(), path) {
                ("GET", "/v2/version/a1") => TestResponse::json(target.clone()),
                ("POST", "/v2/version_files") => TestResponse::json(json!({})),
                _ => TestResponse::not_found(),
            }
        });
        let client = query_test_client(&server);
        let store = ManagedFileStore::load(root.path()).expect("load store");
        let installed = ModrinthInstalledMods::inspect(root.path(), &store, &CancelToken::new())
            .expect("inspect manual file");
        let plan = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric"),
                Some(&installed),
            )
            .expect("plan against unidentified manual target");
        assert!(!plan.is_installable());
        assert!(plan.replacements.is_empty());
        assert!(plan.conflicts.iter().any(|issue| {
            issue.code == Some(ModrinthErrorCode::UnmanagedFile)
                && issue.message.contains("A-a1.jar")
        }));
        assert!(plan.download_items.is_empty());
    }

    #[test]
    fn planner_reports_upgrade_downgrade_and_multiple_dependency_replacements() {
        let routes = route_map(vec![
            (
                "/v2/version/a0",
                version_json(
                    "a0",
                    "A",
                    "1.0.0",
                    "release",
                    "2024-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/a2",
                version_json(
                    "a2",
                    "A",
                    "2.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_exact("B", "b2"), dep_required_exact("C", "c2")],
                ),
            ),
            (
                "/v2/version/b1",
                version_json(
                    "b1",
                    "B",
                    "1.0.0",
                    "release",
                    "2024-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/b2",
                version_json(
                    "b2",
                    "B",
                    "2.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/c1",
                version_json(
                    "c1",
                    "C",
                    "1.0.0",
                    "release",
                    "2024-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/version/c2",
                version_json(
                    "c2",
                    "C",
                    "2.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
        ]);
        let server = routes_server(routes);
        let client = mock_client(&server);
        let options = ModrinthPlanOptions::new("1.21.1", "fabric");
        let root = TempDirectory::new("planner-multiple-replacements");
        seed_managed_mod(
            root.path(),
            "mods/A-a0.jar",
            "mods/A-a0.jar",
            "A",
            "a0",
            b"a0",
        );
        seed_managed_mod(
            root.path(),
            "mods/B-b1.jar",
            "mods/B-b1.jar",
            "B",
            "b1",
            b"b1",
        );
        seed_managed_mod(
            root.path(),
            "mods/C-c1.jar",
            "mods/C-c1.jar",
            "C",
            "c1",
            b"c1",
        );
        let store = ManagedFileStore::load(root.path()).expect("load store");
        let installed = ModrinthInstalledMods::inspect(root.path(), &store, &CancelToken::new())
            .expect("inspect installed");
        let plan = client
            .plan("a2", &options, Some(&installed))
            .expect("plan multiple replacements");
        assert!(plan.is_installable());
        assert!(plan.requires_confirmation);
        assert_eq!(plan.download_items.len(), 3);
        assert_eq!(plan.replacements.len(), 3);
        let replacement_a = plan
            .replacements
            .iter()
            .find(|replacement| replacement.project_id == "A")
            .expect("A replacement");
        assert_eq!(
            replacement_a.replacement_type,
            ModrinthReplacementType::Upgrade
        );
        let replacement_b = plan
            .replacements
            .iter()
            .find(|replacement| replacement.project_id == "B")
            .expect("B replacement");
        assert_eq!(
            replacement_b.replacement_type,
            ModrinthReplacementType::DependencyReplacement
        );
        assert!(replacement_b.reason.contains("需要确认替换依赖版本"));
        assert!(
            plan.replacements
                .iter()
                .all(|replacement| replacement.requires_confirmation && replacement.can_confirm)
        );

        let error =
            ModrinthClient::authorize_install(&plan, &ModrinthInstallAuthorization::default())
                .expect_err("unconfirmed replacements must be rejected");
        assert_eq!(
            error.code,
            ModrinthErrorCode::ReplacementConfirmationRequired
        );
        assert_eq!(error.unconfirmed_replacements.len(), 3);

        let partial = ModrinthInstallAuthorization {
            plan_token: Some(plan.plan_token.clone()),
            replacement_confirmations: vec![replacement_a.confirmation()],
        };
        let error = ModrinthClient::authorize_install(&plan, &partial)
            .expect_err("partial confirmations must be rejected");
        assert_eq!(
            error.code,
            ModrinthErrorCode::ReplacementConfirmationRequired
        );
        assert_eq!(error.unconfirmed_replacements.len(), 2);

        let mut stale = authorization_for(&plan);
        stale.replacement_confirmations[0].confirmation_token = "0".repeat(64);
        let error = ModrinthClient::authorize_install(&plan, &stale)
            .expect_err("stale confirmation must be rejected");
        assert_eq!(error.code, ModrinthErrorCode::ReplacementConfirmationStale);
        ModrinthClient::authorize_install(&plan, &authorization_for(&plan))
            .expect("all confirmations accepted");

        let downgrade_root = TempDirectory::new("planner-downgrade");
        seed_managed_mod(
            downgrade_root.path(),
            "mods/A-a2.jar",
            "mods/A-a2.jar",
            "A",
            "a2",
            b"a2",
        );
        let downgrade_store =
            ManagedFileStore::load(downgrade_root.path()).expect("load downgrade store");
        let downgrade_installed = ModrinthInstalledMods::inspect(
            downgrade_root.path(),
            &downgrade_store,
            &CancelToken::new(),
        )
        .expect("inspect downgrade");
        let downgrade_plan = client
            .plan("a0", &options, Some(&downgrade_installed))
            .expect("plan downgrade");
        assert_eq!(downgrade_plan.replacements.len(), 1);
        assert_eq!(
            downgrade_plan.replacements[0].replacement_type,
            ModrinthReplacementType::Downgrade
        );
        assert!(downgrade_plan.replacements[0].reason.contains("降级"));
        assert_eq!(downgrade_plan.replacements[0].project_name, "A 1.0.0");
    }

    #[test]
    fn project_only_dependency_accepts_compatible_installed_version() {
        let server = routes_server(route_map(vec![
            (
                "/v2/version/a1",
                version_json(
                    "a1",
                    "A",
                    "1.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    vec![dep_required_project("B")],
                ),
            ),
            (
                "/v2/version/b1",
                version_json(
                    "b1",
                    "B",
                    "1.0.0",
                    "release",
                    "2024-01-01T00:00:00Z",
                    Vec::new(),
                ),
            ),
            (
                "/v2/project/B/version",
                json!([version_json(
                    "b2",
                    "B",
                    "2.0.0",
                    "release",
                    "2025-01-01T00:00:00Z",
                    Vec::new()
                )]),
            ),
        ]));
        let client = mock_client(&server);
        let root = TempDirectory::new("project-only-dependency");
        seed_managed_mod(
            root.path(),
            "mods/B-b1.jar",
            "mods/B-b1.jar",
            "B",
            "b1",
            b"b1",
        );
        let store = ManagedFileStore::load(root.path()).expect("load store");
        let installed = ModrinthInstalledMods::inspect(root.path(), &store, &CancelToken::new())
            .expect("inspect installed");
        let plan = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric"),
                Some(&installed),
            )
            .expect("plan project-only dependency");
        assert_eq!(
            plan.satisfied
                .iter()
                .map(|entry| (entry.project_id.as_str(), entry.version_id.as_str()))
                .collect::<Vec<_>>(),
            vec![("B", "b1")]
        );
        assert!(plan.replacements.is_empty());
        assert_eq!(plan.download_items.len(), 1);
        assert_eq!(plan.download_items[0].project_id, "A");
    }

    #[test]
    fn authorized_install_handles_empty_unrelated_and_repeated_installs() {
        let base = shared_base_url();
        let a_bytes = b"PK\x03\x04alpha-live-test";
        let b_bytes = b"PK\x03\x04beta-live-test";
        let base_for_server = base.clone();
        let server = TestServer::start(move |path, _| match path {
            "/v2/version/a1" => TestResponse::json(version_json_with_download(
                "a1",
                "A",
                "1.0.0",
                "release",
                "2025-01-01T00:00:00Z",
                &["neoforge"],
                Vec::new(),
                format!("{base_for_server}/files/a1.jar"),
                "A-a1.jar",
                a_bytes,
            )),
            "/v2/version/b1" => TestResponse::json(version_json_with_download(
                "b1",
                "B",
                "1.0.0",
                "release",
                "2025-01-01T00:00:00Z",
                &["neoforge"],
                Vec::new(),
                format!("{base_for_server}/files/b1.jar"),
                "B-b1.jar",
                b_bytes,
            )),
            "/files/a1.jar" => TestResponse::bytes(a_bytes),
            "/files/b1.jar" => TestResponse::bytes(b_bytes),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("authorized-flow");
        let options = ModrinthPlanOptions::new("1.21.1", "neoforge");
        let empty_store = ManagedFileStore::load(root.path()).expect("empty store");
        let empty = ModrinthInstalledMods::inspect(root.path(), &empty_store, &CancelToken::new())
            .expect("inspect empty");
        let first_plan = client
            .plan("a1", &options, Some(&empty))
            .expect("plan empty instance");
        assert!(first_plan.replacements.is_empty());
        assert_eq!(first_plan.download_items.len(), 1);
        let first = client
            .install_authorized(
                root.path(),
                &first_plan,
                &authorization_for(&first_plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect("install into empty instance");
        assert_eq!(first.installed.len(), 1);
        assert_eq!(fs::read(root.join("mods/A-a1.jar")).unwrap(), a_bytes);
        assert_eq!(first.rescan.as_ref().unwrap().mods.len(), 1);

        fs::write(root.join("mods/User-added.jar"), b"manual").expect("write unrelated manual mod");
        let store_after_first = ManagedFileStore::load(root.path()).expect("load store");
        let installed_after_first =
            ModrinthInstalledMods::inspect(root.path(), &store_after_first, &CancelToken::new())
                .expect("inspect after first");
        let second_plan = client
            .plan("b1", &options, Some(&installed_after_first))
            .expect("plan unrelated install");
        let second = client
            .install_authorized(
                root.path(),
                &second_plan,
                &authorization_for(&second_plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect("install unrelated mod");
        assert_eq!(second.installed.len(), 1);
        assert_eq!(fs::read(root.join("mods/A-a1.jar")).unwrap(), a_bytes);
        assert_eq!(fs::read(root.join("mods/B-b1.jar")).unwrap(), b_bytes);
        assert_eq!(
            fs::read(root.join("mods/User-added.jar")).unwrap(),
            b"manual"
        );

        let store_before_repeat = ManagedFileStore::load(root.path()).expect("load store before");
        let installed_before_repeat =
            ModrinthInstalledMods::inspect(root.path(), &store_before_repeat, &CancelToken::new())
                .expect("inspect before repeat");
        let repeat_plan = client
            .plan("a1", &options, Some(&installed_before_repeat))
            .expect("plan repeat");
        assert_eq!(repeat_plan.download_items.len(), 0);
        assert!(repeat_plan.replacements.is_empty());
        let repeat = client
            .install_authorized(
                root.path(),
                &repeat_plan,
                &authorization_for(&repeat_plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect("repeat install");
        assert_eq!(repeat.installed.len(), 0);
        assert_eq!(repeat.ownership_revision, store_before_repeat.revision);
        assert_eq!(fs::read(root.join("mods/A-a1.jar")).unwrap(), a_bytes);
    }

    #[test]
    fn authorized_replacement_removes_old_filename_and_updates_ownership_and_rescan() {
        let new_bytes = b"PK\x03\x04new-sodium-version";
        let server = TestServer::start(move |path, _| match path {
            "/files/new.jar" => TestResponse::bytes(new_bytes),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("replace-different-filename");
        let old_sha = seed_managed_mod(
            root.path(),
            "mods/B-b1.jar",
            "mods/B-b1.jar",
            "B",
            "b1",
            b"old-sodium-version",
        );
        seed_managed_mod(
            root.path(),
            "mods/C-c1.jar",
            "mods/C-c1.jar",
            "C",
            "c1",
            b"unrelated-managed",
        );
        fs::write(root.join("mods/User.jar"), b"manual").expect("write manual mod");
        let options = ModrinthPlanOptions::new("1.21.1", "neoforge");
        let item = download_item(
            "B",
            "b2",
            "B-b2.jar",
            server.url("/files/new.jar"),
            new_bytes,
        );
        let replacement = manual_replacement(
            &item,
            "b1",
            "1.0.0",
            "mods/B-b1.jar",
            Some(&old_sha),
            &old_sha,
            true,
            ModrinthInstalledFileStatus::Healthy,
            ModrinthReplacementType::Upgrade,
            true,
            "已安装 B 1.0.0，当前选择 2.0.0。需要确认升级后才能继续安装。",
            &options,
        );
        let plan = manual_replacement_plan(vec![item], vec![replacement], &options);
        let report = client
            .install_authorized(
                root.path(),
                &plan,
                &authorization_for(&plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect("install confirmed replacement");

        assert!(!root.join("mods/B-b1.jar").exists());
        assert_eq!(fs::read(root.join("mods/B-b2.jar")).unwrap(), new_bytes);
        assert_eq!(
            fs::read(root.join("mods/C-c1.jar")).unwrap(),
            b"unrelated-managed"
        );
        assert_eq!(fs::read(root.join("mods/User.jar")).unwrap(), b"manual");
        assert_eq!(report.removed_files, vec!["mods/B-b1.jar"]);
        assert_eq!(report.replaced.len(), 1);
        assert_eq!(report.ownership_revision, 3);
        let store = ManagedFileStore::load(root.path()).expect("load updated ownership");
        assert_eq!(store.files.len(), 2);
        let replaced_record = store
            .files
            .iter()
            .find(|record| record.owner == "modrinth:B")
            .expect("new B ownership record");
        assert_eq!(replaced_record.relative_path, "mods/B-b2.jar");
        assert_eq!(replaced_record.source, "modrinth:b2");
        assert_eq!(replaced_record.applied_sha256, sha256_hex(new_bytes));
        assert!(
            store
                .files
                .iter()
                .any(|record| record.relative_path == "mods/C-c1.jar")
        );
        let rescan = report.rescan.expect("post-install rescan");
        assert_eq!(rescan.mods.len(), 3);
        assert_eq!(
            rescan
                .find("mods/B-b2.jar")
                .expect("rescanned target")
                .source,
            ModSource::Modrinth {
                project_id: "B".to_string(),
                version_id: "b2".to_string(),
            }
        );
        assert!(!root.join("mods/B-b1.jar.disabled").exists());
    }

    #[test]
    fn authorized_install_applies_multiple_dependency_replacements_atomically() {
        let b_bytes = b"PK\x03\x04new-b";
        let c_bytes = b"PK\x03\x04new-c";
        let server = TestServer::start(move |path, _| match path {
            "/files/b.jar" => TestResponse::bytes(b_bytes),
            "/files/c.jar" => TestResponse::bytes(c_bytes),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("replace-multiple");
        let old_b = seed_managed_mod(
            root.path(),
            "mods/B-b1.jar",
            "mods/B-b1.jar",
            "B",
            "b1",
            b"old-b",
        );
        let old_c = seed_managed_mod(
            root.path(),
            "mods/C-c1.jar",
            "mods/C-c1.jar",
            "C",
            "c1",
            b"old-c",
        );
        let options = ModrinthPlanOptions::new("1.21.1", "neoforge");
        let item_b = download_item("B", "b2", "B-b2.jar", server.url("/files/b.jar"), b_bytes);
        let item_c = download_item("C", "c2", "C-c2.jar", server.url("/files/c.jar"), c_bytes);
        let replacement_b = manual_replacement(
            &item_b,
            "b1",
            "1.0.0",
            "mods/B-b1.jar",
            Some(&old_b),
            &old_b,
            true,
            ModrinthInstalledFileStatus::Healthy,
            ModrinthReplacementType::DependencyReplacement,
            true,
            "需要确认替换依赖版本",
            &options,
        );
        let replacement_c = manual_replacement(
            &item_c,
            "c1",
            "1.0.0",
            "mods/C-c1.jar",
            Some(&old_c),
            &old_c,
            true,
            ModrinthInstalledFileStatus::Healthy,
            ModrinthReplacementType::DependencyReplacement,
            true,
            "需要确认替换依赖版本",
            &options,
        );
        let plan = manual_replacement_plan(
            vec![item_b, item_c],
            vec![replacement_b, replacement_c],
            &options,
        );
        let report = client
            .install_authorized(
                root.path(),
                &plan,
                &authorization_for(&plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect("install multiple replacements");

        assert_eq!(report.installed.len(), 2);
        assert_eq!(report.removed_files.len(), 2);
        assert!(!root.join("mods/B-b1.jar").exists());
        assert!(!root.join("mods/C-c1.jar").exists());
        assert_eq!(fs::read(root.join("mods/B-b2.jar")).unwrap(), b_bytes);
        assert_eq!(fs::read(root.join("mods/C-c2.jar")).unwrap(), c_bytes);
        let store = ManagedFileStore::load(root.path()).expect("load ownership");
        assert_eq!(store.files.len(), 2);
        assert!(
            store
                .files
                .iter()
                .all(|record| record.relative_path.ends_with("-b2.jar")
                    || record.relative_path.ends_with("-c2.jar"))
        );
    }

    #[test]
    fn authorized_install_handles_disabled_and_missing_records() {
        let d_bytes = b"PK\x03\x04new-d";
        let e_bytes = b"PK\x03\x04new-e";
        let server = TestServer::start(move |path, _| match path {
            "/files/d.jar" => TestResponse::bytes(d_bytes),
            "/files/e.jar" => TestResponse::bytes(e_bytes),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let options = ModrinthPlanOptions::new("1.21.1", "neoforge");

        let disabled_root = TempDirectory::new("replace-disabled");
        let old_d = seed_managed_mod(
            disabled_root.path(),
            "mods/D-d1.jar",
            "mods/D-d1.jar.disabled",
            "D",
            "d1",
            b"old-disabled-d",
        );
        let disabled_store =
            ManagedFileStore::load(disabled_root.path()).expect("load disabled store");
        let disabled_installed = ModrinthInstalledMods::inspect(
            disabled_root.path(),
            &disabled_store,
            &CancelToken::new(),
        )
        .expect("inspect disabled");
        assert_eq!(
            disabled_installed.project_states("D")[0].actual_relative_path,
            "mods/D-d1.jar.disabled"
        );
        let item_d = download_item("D", "d2", "D-d2.jar", server.url("/files/d.jar"), d_bytes);
        let replacement_d = manual_replacement(
            &item_d,
            "d1",
            "1.0.0",
            "mods/D-d1.jar.disabled",
            Some(&old_d),
            &old_d,
            false,
            ModrinthInstalledFileStatus::Disabled,
            ModrinthReplacementType::Upgrade,
            true,
            "需要确认升级并重新启用",
            &options,
        );
        let plan_d = manual_replacement_plan(vec![item_d], vec![replacement_d], &options);
        client
            .install_authorized(
                disabled_root.path(),
                &plan_d,
                &authorization_for(&plan_d),
                &CancelToken::new(),
                |_| {},
            )
            .expect("replace disabled mod");
        assert!(!disabled_root.join("mods/D-d1.jar.disabled").exists());
        assert!(!disabled_root.join("mods/D-d1.jar").exists());
        assert_eq!(
            fs::read(disabled_root.join("mods/D-d2.jar")).unwrap(),
            d_bytes
        );
        let store_d = ManagedFileStore::load(disabled_root.path()).expect("load disabled result");
        assert_eq!(store_d.files.len(), 1);
        assert_eq!(store_d.files[0].relative_path, "mods/D-d2.jar");

        let missing_root = TempDirectory::new("replace-missing");
        let old_e = seed_managed_mod(
            missing_root.path(),
            "mods/E-e1.jar",
            "mods/E-e1.jar",
            "E",
            "e1",
            b"missing-record-content",
        );
        fs::remove_file(missing_root.join("mods/E-e1.jar")).expect("delete installed file");
        let missing_store =
            ManagedFileStore::load(missing_root.path()).expect("load missing store");
        let missing_installed = ModrinthInstalledMods::inspect(
            missing_root.path(),
            &missing_store,
            &CancelToken::new(),
        )
        .expect("inspect missing");
        assert_eq!(
            missing_installed.project_states("E")[0].status,
            ModrinthInstalledFileStatus::Missing
        );
        let item_e = download_item("E", "e2", "E-e2.jar", server.url("/files/e.jar"), e_bytes);
        let replacement_e = manual_replacement(
            &item_e,
            "e1",
            "1.0.0",
            "mods/E-e1.jar",
            None,
            &old_e,
            false,
            ModrinthInstalledFileStatus::Missing,
            ModrinthReplacementType::Upgrade,
            true,
            "旧文件已丢失，需要确认升级",
            &options,
        );
        let plan_e = manual_replacement_plan(vec![item_e], vec![replacement_e], &options);
        let report_e = client
            .install_authorized(
                missing_root.path(),
                &plan_e,
                &authorization_for(&plan_e),
                &CancelToken::new(),
                |_| {},
            )
            .expect("replace missing record");
        assert!(report_e.removed_files.is_empty());
        assert_eq!(
            fs::read(missing_root.join("mods/E-e2.jar")).unwrap(),
            e_bytes
        );
        let store_e = ManagedFileStore::load(missing_root.path()).expect("load missing result");
        assert_eq!(store_e.files.len(), 1);
        assert_eq!(store_e.files[0].relative_path, "mods/E-e2.jar");
    }

    #[test]
    fn failed_download_preserves_old_version_and_can_be_retried() {
        let new_bytes = b"PK\x03\x04retry-new";
        let should_fail = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let should_fail_for_server = Arc::clone(&should_fail);
        let server = TestServer::start(move |path, _| match path {
            "/files/new.jar" => {
                if should_fail_for_server.load(std::sync::atomic::Ordering::SeqCst) {
                    TestResponse {
                        status: 500,
                        body: b"temporary failure".to_vec(),
                        headers: Vec::new(),
                    }
                } else {
                    TestResponse::bytes(new_bytes)
                }
            }
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("retry-download");
        let old_sha = seed_managed_mod(
            root.path(),
            "mods/R-r1.jar",
            "mods/R-r1.jar",
            "R",
            "r1",
            b"old-retry-content",
        );
        let options = ModrinthPlanOptions::new("1.21.1", "neoforge");
        let item = download_item(
            "R",
            "r2",
            "R-r2.jar",
            server.url("/files/new.jar"),
            new_bytes,
        );
        let replacement = manual_replacement(
            &item,
            "r1",
            "1.0.0",
            "mods/R-r1.jar",
            Some(&old_sha),
            &old_sha,
            true,
            ModrinthInstalledFileStatus::Healthy,
            ModrinthReplacementType::Upgrade,
            true,
            "需要确认升级",
            &options,
        );
        let plan = manual_replacement_plan(vec![item], vec![replacement], &options);
        let error = client
            .install_authorized(
                root.path(),
                &plan,
                &authorization_for(&plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("download failure must fail installation");
        assert_eq!(error.code, ModrinthErrorCode::DownloadFailed);
        assert_eq!(
            fs::read(root.join("mods/R-r1.jar")).unwrap(),
            b"old-retry-content"
        );
        assert!(!root.join("mods/R-r2.jar").exists());
        let store = ManagedFileStore::load(root.path()).expect("load store after failure");
        assert_eq!(store.revision, 1);
        assert_eq!(store.files.len(), 1);
        assert_eq!(store.files[0].source, "modrinth:r1");

        should_fail.store(false, std::sync::atomic::Ordering::SeqCst);
        client
            .install_authorized(
                root.path(),
                &plan,
                &authorization_for(&plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect("retry after download failure");
        assert!(!root.join("mods/R-r1.jar").exists());
        assert_eq!(fs::read(root.join("mods/R-r2.jar")).unwrap(), new_bytes);
        let store = ManagedFileStore::load(root.path()).expect("load store after retry");
        assert_eq!(store.revision, 2);
        assert_eq!(store.files.len(), 1);
        assert_eq!(store.files[0].relative_path, "mods/R-r2.jar");
        assert_eq!(store.files[0].source, "modrinth:r2");
    }

    #[test]
    fn stale_confirmation_is_rejected_when_installed_file_changes_after_planning() {
        let server = TestServer::start(|path, _| match path {
            "/files/new.jar" => TestResponse::bytes(b"new"),
            _ => TestResponse::not_found(),
        });
        let client = mock_client(&server);
        let root = TempDirectory::new("stale-confirmation");
        let old_sha = seed_managed_mod(
            root.path(),
            "mods/S-s1.jar",
            "mods/S-s1.jar",
            "S",
            "s1",
            b"old",
        );
        let options = ModrinthPlanOptions::new("1.21.1", "neoforge");
        let item = download_item("S", "s2", "S-s2.jar", server.url("/files/new.jar"), b"new");
        let replacement = manual_replacement(
            &item,
            "s1",
            "1.0.0",
            "mods/S-s1.jar",
            Some(&old_sha),
            &old_sha,
            true,
            ModrinthInstalledFileStatus::Healthy,
            ModrinthReplacementType::Upgrade,
            true,
            "需要确认升级",
            &options,
        );
        let plan = manual_replacement_plan(vec![item.clone()], vec![replacement.clone()], &options);
        let unconfirmed = client
            .install_authorized(
                root.path(),
                &plan,
                &ModrinthInstallAuthorization::default(),
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("unconfirmed replacement must fail");
        assert_eq!(
            unconfirmed.code,
            ModrinthErrorCode::ReplacementConfirmationRequired
        );
        assert_eq!(unconfirmed.unconfirmed_replacements.len(), 1);
        assert!(server.request_targets().is_empty());

        fs::write(root.join("mods/S-s1.jar"), b"tampered-after-confirmation")
            .expect("modify file after confirmation");
        let stale = client
            .install_authorized(
                root.path(),
                &plan,
                &authorization_for(&plan),
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("changed file must invalidate confirmation");
        assert_eq!(stale.code, ModrinthErrorCode::ReplacementConfirmationStale);
        assert!(server.request_targets().is_empty());
        assert_eq!(
            fs::read(root.join("mods/S-s1.jar")).unwrap(),
            b"tampered-after-confirmation"
        );
        assert!(!root.join("mods/S-s2.jar").exists());
        let store = ManagedFileStore::load(root.path()).expect("load store");
        assert_eq!(store.revision, 1);
        assert_eq!(store.files[0].source, "modrinth:s1");
    }
}
