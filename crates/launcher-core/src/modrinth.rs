//! Modrinth API client, dependency planning, and transactional installation.

use crate::download::{
    self, DownloadError, DownloadItem, DownloadResourceKind, DownloadSource, DownloadSourceKind,
};
use crate::http;
use crate::ownership::{FileProtection, ManagedFileRecord, ManagedFileStore};
use crate::paths;
use crate::task::{CancelToken, TaskErrorCode, TaskFailure, TaskId};
use crate::transaction::FileTransaction;
use anyhow::Context;
use reqwest::StatusCode;
use reqwest::blocking::Client;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::fs;
use std::io::Read;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const MODRINTH_API_BASE: &str = "https://api.modrinth.com/v2";
pub const MODRINTH_OWNER_PREFIX: &str = "modrinth:";
pub const MODRINTH_SOURCE_PREFIX: &str = "modrinth:";

const MODRINTH_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const MODRINTH_RETRY_AFTER_HEADER: &str = "retry-after";
const DEFAULT_RETRIES: u32 = 2;
const DEFAULT_RETRY_CAP: Duration = Duration::from_secs(15);
const MAX_RETRIES: u32 = 8;
const MAX_RETRY_CAP: Duration = Duration::from_secs(60);
const MAX_JSON_RESPONSE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ERROR_RESPONSE_BYTES: u64 = 16 * 1024;
const MAX_LOOKUP_ID_BYTES: usize = 128;
const MAX_FILENAME_CHARS: usize = 180;
const DEFAULT_MAX_DEPTH: usize = 16;
const DEFAULT_MAX_ENTRIES: usize = 256;
const MAX_PLAN_DEPTH: usize = 64;
const MAX_PLAN_ENTRIES: usize = 2048;

pub type ModrinthResult<T> = std::result::Result<T, ModrinthError>;

#[derive(Debug)]
pub struct ModrinthError {
    failure: TaskFailure,
    status: Option<u16>,
}

impl ModrinthError {
    pub fn new(code: TaskErrorCode, message: impl Into<String>) -> Self {
        Self {
            failure: TaskFailure::new(code, message),
            status: None,
        }
    }

    fn with_status(mut self, status: StatusCode) -> Self {
        self.status = Some(status.as_u16());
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
        })
    }

    pub fn with_client(base_url: impl Into<String>, client: Client) -> ModrinthResult<Self> {
        Ok(Self {
            base_url: normalize_base_url(&base_url.into())?,
            client,
            retries: DEFAULT_RETRIES,
            retry_cap: DEFAULT_RETRY_CAP,
            request_timeout: MODRINTH_REQUEST_TIMEOUT,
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

    pub fn plan(
        &self,
        version_id: &str,
        options: &ModrinthPlanOptions,
        installed: Option<&ModrinthInstalledMods>,
    ) -> ModrinthResult<ModrinthPlan> {
        validate_plan_options(options)?;
        let version_id = validate_lookup_id(version_id, "Modrinth version id")?;
        let root = self.version(version_id)?;
        let mut plan = ModrinthPlan::default();
        let mut state = PlanState {
            options,
            installed,
            version_cache: HashMap::new(),
            project_version_cache: HashMap::new(),
            resolved: BTreeMap::new(),
            planned_paths: BTreeMap::new(),
            issue_keys: HashSet::new(),
            entry_count: 0,
        };
        state
            .version_cache
            .insert(root.id.to_ascii_lowercase(), root.clone());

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
            return Ok(plan);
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
            return Ok(plan);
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
                return Ok(plan);
            }
        };

        let project_key = root.project_id.to_ascii_lowercase();
        let mut root_satisfied = false;
        if let Some(installed) = installed {
            if let Some(current) = installed.project_version(&root.project_id) {
                if current.eq_ignore_ascii_case(&root.id) {
                    root_satisfied = true;
                } else if !options.allow_replace_installed {
                    push_plan_issue(
                        &mut plan,
                        &mut state,
                        plan_issue(
                            ModrinthPlanIssueKind::Conflict,
                            None,
                            Some(&root.project_id),
                            Some(&root.id),
                            format!(
                                "project {} is already installed at version {}; refusing to replace it without allow_replace_installed",
                                root.project_id, current
                            ),
                            true,
                        ),
                    );
                    plan.primary = Some(entry);
                    return Ok(plan);
                }
            } else if installed.has_filename(&entry.filename) {
                root_satisfied = true;
            }
        }

        if root_satisfied {
            plan.satisfied.push(entry.clone());
        } else {
            plan.total_bytes = plan.total_bytes.saturating_add(entry.file.size);
            plan.download_items.push(download);
        }
        state.resolved.insert(project_key.clone(), root.id.clone());
        state.planned_paths.insert(
            entry.relative_path.to_ascii_lowercase(),
            project_key.clone(),
        );
        plan.primary = Some(entry);
        state.entry_count = 1;

        let mut path = vec![project_key];
        self.plan_dependencies(&root, 0, &mut path, &mut state, &mut plan);
        Ok(plan)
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

    fn get_bytes(&self, url: &str, query: &[(&str, &str)]) -> ModrinthResult<Vec<u8>> {
        let mut retry = 0_u32;
        loop {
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
            if status == StatusCode::TOO_MANY_REQUESTS && retry < self.retries {
                let retry_after = response
                    .headers()
                    .get(MODRINTH_RETRY_AFTER_HEADER)
                    .and_then(|value| value.to_str().ok())
                    .map(str::to_string);
                drop(response);
                let delay = retry_after_delay(
                    retry_after.as_deref(),
                    retry.saturating_add(1),
                    self.retry_cap,
                );
                if !delay.is_zero() {
                    thread::sleep(delay);
                }
                retry = retry.saturating_add(1);
                continue;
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
        let version = self.version(version_id)?;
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
        let versions = self.versions(project_id, filter)?;
        state.project_version_cache.insert(key, versions.clone());
        Ok(versions)
    }

    fn resolve_dependency(
        &self,
        dependency: &ModrinthDependency,
        state: &mut PlanState<'_>,
    ) -> ModrinthResult<ResolvedDependency> {
        let version = if let Some(version_id) = nonempty(dependency.version_id.as_deref()) {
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
            version
        } else if let Some(project_id) = nonempty(dependency.project_id.as_deref()) {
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
            selected.version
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
        Ok(ResolvedDependency { version, file })
    }

    fn plan_dependencies(
        &self,
        version: &ModrinthVersion,
        depth: usize,
        path: &mut Vec<String>,
        state: &mut PlanState<'_>,
        plan: &mut ModrinthPlan,
    ) {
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
                    self.plan_required_dependency(dependency, depth + 1, path, state, plan);
                }
                ModrinthDependencyType::Optional => {
                    self.plan_optional_dependency(dependency, depth + 1, state, plan);
                }
                ModrinthDependencyType::Embedded => {
                    self.plan_embedded_dependency(dependency, depth + 1, state, plan);
                }
                ModrinthDependencyType::Incompatible => {
                    push_plan_issue(
                        plan,
                        state,
                        plan_issue(
                            ModrinthPlanIssueKind::Incompatible,
                            Some(dependency),
                            dependency.project_id.as_deref(),
                            dependency.version_id.as_deref(),
                            format!(
                                "version {} of {} declares an incompatible dependency",
                                version.version_number, version.project_id
                            ),
                            true,
                        ),
                    );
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
        }
    }

    fn plan_required_dependency(
        &self,
        dependency: &ModrinthDependency,
        depth: usize,
        path: &mut Vec<String>,
        state: &mut PlanState<'_>,
        plan: &mut ModrinthPlan,
    ) {
        if let Some(project_id) = nonempty(dependency.project_id.as_deref()) {
            let project_key = project_id.to_ascii_lowercase();
            if let Some(existing) = state.resolved.get(&project_key).cloned() {
                if let Some(version_id) = nonempty(dependency.version_id.as_deref())
                    && !existing.eq_ignore_ascii_case(version_id)
                {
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
                } else if path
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

        if let Some(existing) = state.resolved.get(&project_key) {
            if existing.eq_ignore_ascii_case(&version_id) {
                return;
            }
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
            return;
        }

        if let Some(installed) = state.installed
            && let Some(current) = installed.project_version(&resolved.version.project_id)
        {
            if current.eq_ignore_ascii_case(&version_id) {
                if let Ok((entry, _)) = prepare_plan_entry(&resolved.version, &resolved.file, depth)
                {
                    state.planned_paths.insert(
                        entry.relative_path.to_ascii_lowercase(),
                        project_key.clone(),
                    );
                    state.resolved.insert(project_key.clone(), version_id);
                    state.entry_count = state.entry_count.saturating_add(1);
                    plan.satisfied.push(entry);
                    path.push(project_key);
                    self.plan_dependencies(&resolved.version, depth, path, state, plan);
                    path.pop();
                }
                return;
            }
            if !state.options.allow_replace_installed {
                push_plan_issue(
                    plan,
                    state,
                    plan_issue(
                        ModrinthPlanIssueKind::Conflict,
                        Some(dependency),
                        Some(&resolved.version.project_id),
                        Some(&version_id),
                        format!(
                            "project {} is installed at version {}; refusing to replace it with {} without allow_replace_installed",
                            resolved.version.project_id, current, version_id
                        ),
                        true,
                    ),
                );
                return;
            }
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

        if let Some(other) = state
            .planned_paths
            .get(&entry.relative_path.to_ascii_lowercase())
            && !other.eq_ignore_ascii_case(&project_key)
        {
            push_plan_issue(
                plan,
                state,
                plan_issue(
                    ModrinthPlanIssueKind::Conflict,
                    Some(dependency),
                    Some(&resolved.version.project_id),
                    Some(&version_id),
                    format!(
                        "dependency file {} collides with a file from another project",
                        entry.relative_path
                    ),
                    true,
                ),
            );
            return;
        }

        if let Some(installed) = state.installed
            && installed.has_filename(&entry.filename)
        {
            state.planned_paths.insert(
                entry.relative_path.to_ascii_lowercase(),
                project_key.clone(),
            );
            state.resolved.insert(project_key.clone(), version_id);
            state.entry_count = state.entry_count.saturating_add(1);
            plan.satisfied.push(entry);
            path.push(project_key);
            self.plan_dependencies(&resolved.version, depth, path, state, plan);
            path.pop();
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
                    Some(&version_id),
                    format!(
                        "dependency entry limit {} reached before installing {}",
                        state.options.max_entries, resolved.version.project_id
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
        state.planned_paths.insert(
            entry.relative_path.to_ascii_lowercase(),
            project_key.clone(),
        );
        plan.total_bytes = plan.total_bytes.saturating_add(entry.file.size);
        plan.download_items.push(download);
        plan.required.push(entry);

        path.push(project_key);
        self.plan_dependencies(&resolved.version, depth, path, state, plan);
        path.pop();
    }

    fn plan_optional_dependency(
        &self,
        dependency: &ModrinthDependency,
        depth: usize,
        state: &mut PlanState<'_>,
        plan: &mut ModrinthPlan,
    ) {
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

    pub fn install<F>(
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
        let files = validate_install_downloads(game_root, plan)?;
        let skipped = install_skips(plan);
        if files.is_empty() {
            let store = ManagedFileStore::load(game_root).map_err(|error| {
                ModrinthError::new(
                    TaskErrorCode::Io,
                    format!("load managed file store: {error:#}"),
                )
            })?;
            return Ok(ModrinthInstallReport {
                installed: Vec::new(),
                skipped,
                conflicts: plan.conflicts.clone(),
                bytes: 0,
                ownership_revision: store.revision,
            });
        }

        let store = ManagedFileStore::load(game_root).map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Io,
                format!("load managed file store: {error:#}"),
            )
        })?;
        for file in &files {
            check_install_destination(game_root, &store, file, cancel)?;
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
        progress(ModrinthInstallProgress {
            phase: ModrinthInstallPhase::Commit,
            completed_files: total_files,
            total_files,
            completed_bytes,
            total_bytes,
            current_file: None,
            message: "committing Modrinth installation".to_string(),
        });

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
        for file in &files {
            check_install_destination(game_root, &current_store, file, cancel)?;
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
            transaction.prepare_path(&destination).map_err(|error| {
                ModrinthError::new(
                    TaskErrorCode::Io,
                    format!(
                        "prepare transaction target {}: {error:#}",
                        destination.display()
                    ),
                )
            })?;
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

        for file in &installed {
            current_store.files.retain(|record| {
                !record
                    .relative_path
                    .eq_ignore_ascii_case(&file.relative_path)
            });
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
        transaction.commit().map_err(|error| {
            ModrinthError::new(
                TaskErrorCode::Io,
                format!("commit Modrinth installation: {error:#}"),
            )
        })?;

        Ok(ModrinthInstallReport {
            installed,
            skipped,
            conflicts: plan.conflicts.clone(),
            bytes: completed_bytes,
            ownership_revision,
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
                && policy.accepts(version.version_type)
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
    pub project_id: Option<String>,
    pub version_id: Option<String>,
    pub dependency_type: Option<ModrinthDependencyType>,
    pub message: String,
    pub blocking: bool,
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
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthInstalledMods {
    #[serde(default)]
    pub projects: BTreeMap<String, String>,
    #[serde(default)]
    pub filenames: BTreeSet<String>,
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
            let Some(project_id) = record.owner.strip_prefix(MODRINTH_OWNER_PREFIX) else {
                continue;
            };
            let project_id = project_id.trim();
            if project_id.is_empty() {
                continue;
            }
            let version_id = record
                .source
                .strip_prefix(MODRINTH_SOURCE_PREFIX)
                .unwrap_or_default()
                .trim();
            installed
                .projects
                .entry(project_id.to_ascii_lowercase())
                .or_insert_with(|| version_id.to_string());
        }
        installed
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all(serialize = "camelCase", deserialize = "snake_case"))]
pub struct ModrinthPlanOptions {
    pub game_version: String,
    pub loader: String,
    #[serde(default)]
    pub release_policy: ModrinthReleasePolicy,
    #[serde(default = "default_max_depth")]
    pub max_depth: usize,
    #[serde(default = "default_max_entries")]
    pub max_entries: usize,
    #[serde(default)]
    pub allow_replace_installed: bool,
}

impl ModrinthPlanOptions {
    pub fn new(game_version: impl Into<String>, loader: impl Into<String>) -> Self {
        Self {
            game_version: game_version.into(),
            loader: loader.into(),
            release_policy: ModrinthReleasePolicy::release_only(),
            max_depth: DEFAULT_MAX_DEPTH,
            max_entries: DEFAULT_MAX_ENTRIES,
            allow_replace_installed: false,
        }
    }

    pub fn release_policy(mut self, policy: ModrinthReleasePolicy) -> Self {
        self.release_policy = policy;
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
}

struct ResolvedDependency {
    version: ModrinthVersion,
    file: ModrinthFile,
}

struct PlanState<'a> {
    options: &'a ModrinthPlanOptions,
    installed: Option<&'a ModrinthInstalledMods>,
    version_cache: HashMap<String, ModrinthVersion>,
    project_version_cache: HashMap<String, Vec<ModrinthVersion>>,
    resolved: BTreeMap<String, String>,
    planned_paths: BTreeMap<String, String>,
    issue_keys: HashSet<String>,
    entry_count: usize,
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
    let api_error = serde_json::from_slice::<ModrinthApiError>(&body).ok();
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
        .unwrap_or_else(|| truncate_text(&String::from_utf8_lossy(&body), 400));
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
    ModrinthPlanIssue {
        kind,
        project_id: project_id.map(str::to_string),
        version_id: version_id.map(str::to_string),
        dependency_type: dependency.map(|dependency| dependency.dependency_type),
        message: message.into(),
        blocking,
    }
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
    plan_issue(
        kind,
        dependency,
        project_id,
        version_id,
        error.message().to_string(),
        blocking,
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
        if metadata.is_some() {
            return Err(ModrinthError::new(
                TaskErrorCode::Security,
                format!(
                    "refusing to take over unowned file {}",
                    file.download.relative_path
                ),
            ));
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

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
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
        ModrinthPlan {
            primary,
            total_bytes: items.iter().map(|item| item.size).sum(),
            download_items: items,
            ..ModrinthPlan::default()
        }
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
    fn incompatible_dependency_blocks_the_plan() {
        let server = routes_server(route_map(vec![(
            "/v2/version/a1",
            version_json(
                "a1",
                "A",
                "1.0.0",
                "release",
                "2025-01-01T00:00:00Z",
                vec![dep_incompatible_project("X")],
            ),
        )]));
        let client = mock_client(&server);
        let plan = client
            .plan("a1", &ModrinthPlanOptions::new("1.21.1", "fabric"), None)
            .expect("plan with incompatible dependency");
        assert_eq!(plan.incompatible.len(), 1);
        assert!(plan.incompatible[0].blocking);
        assert!(!plan.is_installable());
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
    fn installed_versions_are_satisfied_or_reported_as_conflicts() {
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
        assert_eq!(plan.conflicts.len(), 1);
        assert_eq!(plan.conflicts[0].project_id.as_deref(), Some("C"));
        assert!(plan.conflicts[0].blocking);
        assert!(plan.required.is_empty());
        assert_eq!(plan.download_items.len(), 1);
        assert!(!plan.is_installable());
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
    fn installed_filename_satisfies_a_dependency_without_downloading_it() {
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
            .expect("plan satisfied by filename");

        assert_eq!(plan.satisfied.len(), 1);
        assert_eq!(plan.satisfied[0].project_id, "B");
        assert!(plan.required.is_empty());
        assert_eq!(plan.download_items.len(), 1);
        assert!(plan.is_installable());
    }

    #[test]
    fn different_installed_primary_version_is_a_conflict_unless_replacement_is_allowed() {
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
        let mut installed = ModrinthInstalledMods::new();
        installed.insert_project("A", "a0");
        let plan = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric"),
                Some(&installed),
            )
            .expect("plan conflicting primary");
        assert_eq!(plan.conflicts.len(), 1);
        assert!(!plan.is_installable());

        let replacement = client
            .plan(
                "a1",
                &ModrinthPlanOptions::new("1.21.1", "fabric").allow_replace_installed(true),
                Some(&installed),
            )
            .expect("plan allowed primary replacement");
        assert!(replacement.conflicts.is_empty());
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
}
