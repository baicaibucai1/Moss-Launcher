//! Mod identity, compatible-version history, and update-candidate discovery.
//!
//! This module is deliberately read-only with respect to installed mod files.
//! It only scans local metadata, computes file digests, queries cached or remote
//! Modrinth metadata, and returns structured candidates for a later replacement
//! transaction to apply.

use crate::http;
use crate::mod_compatibility::{
    AffectedDependent, ModChangePreview, ModCompatibilityContext, ModCompatibilityIssue,
    ModRuntimeEnvironment, ModrinthMappingSource, ModrinthOfficialMetadata, ModrinthProjectMapping,
};
use crate::mod_dependencies::ModEnvironment as RuntimeSide;
use crate::mod_recommendation::{
    ModMetadataConflict, ModRecommendationReport, ModRecommendationRequest, ModVersionAlternative,
    ModVersionRecommendation, RecommendationCompatibilityStatus, RecommendationConfidence,
    RecommendationDependency, recommend_mod_versions,
};
use crate::modrinth::{
    ModrinthClient, ModrinthPlanIssue, ModrinthProject, ModrinthReleasePolicy, ModrinthReplacement,
    ModrinthSide, ModrinthVersion, ModrinthVersionFilter, ModrinthVersionType, primary_file,
};
use crate::mods::{InstalledMod, ModSource, scan_instance_mods};
use crate::packs::{LoaderKind, LoaderRef};
use crate::paths::is_link_or_reparse;
use crate::task::{CancelToken, TaskErrorCode, is_cancelled_error};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MOD_UPDATES_CACHE_SCHEMA_VERSION: u32 = 2;
pub const MOD_UPDATES_CACHE_FILE: &str = "mod-updates-cache.json";
pub const MOD_UPDATES_RESULT_TTL_SECONDS: u64 = 6 * 60 * 60;

const MAX_CACHE_BYTES: u64 = 32 * 1024 * 1024;
const MAX_HASH_LOOKUP_BATCH: usize = 64;
const HASH_FOUND_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;
const HASH_MISS_TTL_SECONDS: u64 = 60 * 60;
const PROJECT_METADATA_TTL_SECONDS: u64 = 24 * 60 * 60;
const VERSION_LIST_TTL_SECONDS: u64 = 6 * 60 * 60;
const VERSION_DETAIL_TTL_SECONDS: u64 = 6 * 60 * 60;
const MAX_CACHED_HASHES: usize = 4096;
const MAX_CACHED_PROJECTS: usize = 1024;
const MAX_CACHED_VERSION_LISTS: usize = 4096;
const MAX_CACHED_VERSION_DETAILS: usize = 4096;
const MAX_CACHED_RESULTS_PER_INSTANCE: usize = 4096;
const MAX_CHANGELOG_CHARS: usize = 64 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ModEnvironment {
    pub game_version: String,
    pub loader: Option<String>,
}

impl ModEnvironment {
    pub fn new(game_version: impl Into<String>, loader: Option<String>) -> Self {
        Self {
            game_version: game_version.into(),
            loader,
        }
    }

    pub fn normalized(&self) -> Self {
        Self {
            game_version: self.game_version.trim().to_string(),
            loader: self
                .loader
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_ascii_lowercase),
        }
    }

    pub fn loader_name(&self) -> &str {
        self.loader.as_deref().unwrap_or("vanilla")
    }
}

#[derive(Clone, Debug)]
pub struct ModUpdateContext {
    pub instance_id: String,
    pub game_root: PathBuf,
    pub environment: ModEnvironment,
    pub cache_path: PathBuf,
    pub runtime_environment: Option<ModRuntimeEnvironment>,
    pub cache_root: PathBuf,
    pub compatibility_context: ModCompatibilityContext,
}

impl ModUpdateContext {
    pub fn new(
        instance_id: impl Into<String>,
        game_root: impl Into<PathBuf>,
        environment: ModEnvironment,
        cache_path: impl Into<PathBuf>,
    ) -> Self {
        let cache_path = cache_path.into();
        let cache_root = cache_path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .map(|parent| parent.join("mod-cache"))
            .unwrap_or_else(|| PathBuf::from("mod-cache"));
        Self {
            instance_id: instance_id.into(),
            game_root: game_root.into(),
            environment: environment.normalized(),
            cache_path,
            runtime_environment: None,
            cache_root,
            compatibility_context: ModCompatibilityContext::default(),
        }
    }

    pub fn with_runtime_environment(mut self, environment: ModRuntimeEnvironment) -> Self {
        self.runtime_environment = Some(environment);
        self
    }

    pub fn with_cache_root(mut self, cache_root: impl Into<PathBuf>) -> Self {
        self.cache_root = cache_root.into();
        self
    }

    pub fn with_compatibility_context(mut self, context: ModCompatibilityContext) -> Self {
        self.compatibility_context = context;
        self
    }
}

#[derive(Clone, Debug, Default)]
pub struct ModUpdateOptions {
    pub relative_path: Option<String>,
    pub include_beta: bool,
    pub include_alpha: bool,
    pub refresh: bool,
}

#[derive(Clone, Debug)]
pub struct CompatibleVersionsOptions {
    pub include_beta: bool,
    pub include_alpha: bool,
    pub refresh: bool,
}

impl Default for CompatibleVersionsOptions {
    fn default() -> Self {
        Self {
            include_beta: true,
            include_alpha: true,
            refresh: false,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ModUpdateProgress {
    pub phase: String,
    pub completed: u64,
    pub total: u64,
    pub message: String,
}

impl ModUpdateProgress {
    fn new(
        phase: impl Into<String>,
        completed: u64,
        total: u64,
        message: impl Into<String>,
    ) -> Self {
        Self {
            phase: phase.into(),
            completed,
            total,
            message: message.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModUpdateStatus {
    UpToDate,
    UpdateAvailable,
    NewerThanRecommended,
    Incompatible,
    Unknown,
    Unmanaged,
    Disabled,
    Missing,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModInstallationSource {
    Modrinth,
    Manual,
    Pack,
    Server,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModIdentificationSource {
    InstalledMetadata,
    ModrinthHash,
    Cache,
    LocalOnly,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModIdentity {
    pub relative_path: String,
    pub file_name: String,
    pub enabled: bool,
    pub size: u64,
    pub sha1: Option<String>,
    pub sha256: Option<String>,
    pub mod_id: Option<String>,
    pub project_id: Option<String>,
    pub version_id: Option<String>,
    pub version_number: Option<String>,
    pub project_name: Option<String>,
    pub authors: Vec<String>,
    pub description: Option<String>,
    pub published_at: Option<String>,
    pub icon_url: Option<String>,
    pub local_icon: Option<String>,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    pub environment: Option<String>,
    pub minecraft_dependency: Option<String>,
    pub loader_dependency: Option<String>,
    pub installation_source: ModInstallationSource,
    pub owner: Option<String>,
    pub managed: bool,
    pub modified: bool,
    pub identification_source: ModIdentificationSource,
    pub identification_error: Option<String>,
    pub parse_error: Option<String>,
    pub warning: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModVersionSummary {
    pub version_id: String,
    pub version_number: String,
    pub name: String,
    pub release_type: ModrinthVersionType,
    pub published_at: String,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    pub download_url: String,
    pub file_name: String,
    pub download_size: u64,
    pub sha1: Option<String>,
    pub sha512: Option<String>,
    pub changelog: Option<String>,
    pub is_current: bool,
    pub is_recommended: bool,
    pub is_stable: bool,
    pub is_beta: bool,
    pub is_alpha: bool,
    #[serde(default)]
    pub compatibility_status: Option<RecommendationCompatibilityStatus>,
    #[serde(default)]
    pub recommended: bool,
    #[serde(default)]
    pub recommendation_reason: Option<String>,
    #[serde(default)]
    pub confidence: Option<RecommendationConfidence>,
    #[serde(default)]
    pub requires_confirmation: bool,
    #[serde(default)]
    pub installable: bool,
    #[serde(default)]
    pub blocking_issue_count: usize,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModUpdateResult {
    pub relative_path: String,
    pub file_name: String,
    pub enabled: bool,
    pub identity: ModIdentity,
    pub project_id: Option<String>,
    pub current_version_id: Option<String>,
    pub current_version_number: Option<String>,
    pub recommended_version_id: Option<String>,
    pub recommended_version_number: Option<String>,
    pub latest_compatible_version: Option<ModVersionSummary>,
    pub recommended_version: Option<ModVersionSummary>,
    pub current_version: Option<ModVersionSummary>,
    pub release_type: ModrinthVersionType,
    pub published_at: Option<String>,
    pub changelog: Option<String>,
    pub download_size: Option<u64>,
    pub status: ModUpdateStatus,
    pub reason: String,
    pub checked_at: u64,
    pub from_cache: bool,
    pub stale: bool,
    #[serde(default)]
    pub compatibility_status: Option<RecommendationCompatibilityStatus>,
    #[serde(default)]
    pub confidence: Option<RecommendationConfidence>,
    #[serde(default)]
    pub recommendation_reason: Option<String>,
    #[serde(default)]
    pub requires_confirmation: bool,
    #[serde(default)]
    pub installable: bool,
    #[serde(default)]
    pub required_dependencies: Vec<RecommendationDependency>,
    #[serde(default)]
    pub optional_dependencies: Vec<RecommendationDependency>,
    #[serde(default)]
    pub satisfied_dependencies: Vec<RecommendationDependency>,
    #[serde(default)]
    pub conflicts: Vec<ModCompatibilityIssue>,
    #[serde(default)]
    pub missing_dependencies: Vec<ModrinthPlanIssue>,
    #[serde(default)]
    pub replacements: Vec<ModrinthReplacement>,
    #[serde(default)]
    pub affected_installed_mods: Vec<AffectedDependent>,
    #[serde(default)]
    pub alternative_versions: Vec<ModVersionAlternative>,
    #[serde(default)]
    pub blocking_issues: Vec<ModCompatibilityIssue>,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub metadata_conflicts: Vec<ModMetadataConflict>,
    #[serde(default)]
    pub plan_token: Option<String>,
    #[serde(default)]
    pub compatibility_preview: Option<ModChangePreview>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModUpdateCandidate {
    pub relative_path: String,
    pub file_name: String,
    pub current_file_name: String,
    pub current_file_sha256: Option<String>,
    pub project_id: String,
    pub current_version_id: Option<String>,
    pub current_version_number: Option<String>,
    pub target_version_id: String,
    pub target_version_number: String,
    pub release_type: ModrinthVersionType,
    pub published_at: String,
    pub changelog: Option<String>,
    pub download_size: u64,
    pub download_url: String,
    pub target_file_name: String,
    pub sha1: Option<String>,
    pub sha512: Option<String>,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    #[serde(default)]
    pub compatibility_status: Option<RecommendationCompatibilityStatus>,
    #[serde(default)]
    pub confidence: Option<RecommendationConfidence>,
    #[serde(default)]
    pub recommendation_reason: Option<String>,
    #[serde(default)]
    pub requires_confirmation: bool,
    #[serde(default)]
    pub installable: bool,
    #[serde(default)]
    pub required_dependencies: Vec<RecommendationDependency>,
    #[serde(default)]
    pub optional_dependencies: Vec<RecommendationDependency>,
    #[serde(default)]
    pub replacements: Vec<ModrinthReplacement>,
    #[serde(default)]
    pub blocking_issues: Vec<ModCompatibilityIssue>,
    #[serde(default)]
    pub metadata_conflicts: Vec<ModMetadataConflict>,
    #[serde(default)]
    pub affected_installed_mods: Vec<AffectedDependent>,
    #[serde(default)]
    pub plan_token: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModUpdateCheckReport {
    pub instance_id: String,
    pub game_version: String,
    pub loader: String,
    pub checked_at: u64,
    pub include_beta: bool,
    pub include_alpha: bool,
    pub from_cache: bool,
    pub stale: bool,
    pub warnings: Vec<String>,
    pub results: Vec<ModUpdateResult>,
    pub candidates: Vec<ModUpdateCandidate>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModIdentificationReport {
    pub instance_id: String,
    pub checked_at: u64,
    pub from_cache: bool,
    pub stale: bool,
    pub warnings: Vec<String>,
    pub mods: Vec<ModIdentity>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CompatibleModVersionsReport {
    pub instance_id: String,
    pub relative_path: String,
    pub project_id: String,
    pub game_version: String,
    pub loader: String,
    pub checked_at: u64,
    pub from_cache: bool,
    pub stale: bool,
    pub warnings: Vec<String>,
    pub current_version_id: Option<String>,
    pub recommended_version_id: Option<String>,
    pub versions: Vec<ModVersionSummary>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedHashTarget {
    project_id: String,
    version_id: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedHashLookup {
    checked_at: u64,
    #[serde(default)]
    found: Option<CachedHashTarget>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedProject {
    checked_at: u64,
    #[serde(with = "cached_project_json")]
    project: ModrinthProject,
    #[serde(default)]
    authors: Vec<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedVersionList {
    checked_at: u64,
    #[serde(with = "cached_versions_json")]
    versions: Vec<ModrinthVersion>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedVersionDetail {
    checked_at: u64,
    #[serde(with = "cached_version_json")]
    version: ModrinthVersion,
}

mod cached_project_json {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &ModrinthProject,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        modrinth_value_to_cache(value)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<ModrinthProject, D::Error> {
        modrinth_value_from_cache(serde_json::Value::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

mod cached_versions_json {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &[ModrinthVersion],
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        modrinth_value_to_cache(value)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Vec<ModrinthVersion>, D::Error> {
        modrinth_value_from_cache(serde_json::Value::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

mod cached_version_json {
    use super::*;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(
        value: &ModrinthVersion,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        modrinth_value_to_cache(value)
            .map_err(serde::ser::Error::custom)?
            .serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<ModrinthVersion, D::Error> {
        modrinth_value_from_cache(serde_json::Value::deserialize(deserializer)?)
            .map_err(serde::de::Error::custom)
    }
}

fn modrinth_value_to_cache<T: Serialize + ?Sized>(
    value: &T,
) -> serde_json::Result<serde_json::Value> {
    Ok(snake_case_value_keys(serde_json::to_value(value)?))
}

fn modrinth_value_from_cache<T: serde::de::DeserializeOwned>(
    value: serde_json::Value,
) -> std::result::Result<T, serde_json::Error> {
    serde_json::from_value(value)
}

fn snake_case_value_keys(value: serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.into_iter()
                .map(|(key, value)| {
                    let mut converted = String::with_capacity(key.len() + 4);
                    for (index, character) in key.chars().enumerate() {
                        if character.is_ascii_uppercase() {
                            if index > 0 {
                                converted.push('_');
                            }
                            converted.push(character.to_ascii_lowercase());
                        } else {
                            converted.push(character);
                        }
                    }
                    (converted, snake_case_value_keys(value))
                })
                .collect(),
        ),
        serde_json::Value::Array(values) => {
            serde_json::Value::Array(values.into_iter().map(snake_case_value_keys).collect())
        }
        other => other,
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct UpdateFingerprint {
    relative_path: String,
    sha256: String,
    size: u64,
    enabled: bool,
    source: String,
    managed: bool,
    modified: bool,
    game_version: String,
    loader: Option<String>,
    include_beta: bool,
    include_alpha: bool,
    #[serde(default)]
    runtime_environment: Option<ModRuntimeEnvironment>,
    #[serde(default)]
    instance_digest: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedUpdateResult {
    checked_at: u64,
    fingerprint: UpdateFingerprint,
    result: ModUpdateResult,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CacheFile {
    schema_version: u32,
    #[serde(default)]
    hashes: BTreeMap<String, CachedHashLookup>,
    #[serde(default)]
    projects: BTreeMap<String, CachedProject>,
    #[serde(default)]
    version_lists: BTreeMap<String, CachedVersionList>,
    #[serde(default)]
    version_details: BTreeMap<String, CachedVersionDetail>,
    #[serde(default)]
    results: BTreeMap<String, BTreeMap<String, CachedUpdateResult>>,
}

struct CacheStore {
    path: PathBuf,
    data: CacheFile,
    writable: bool,
    dirty: bool,
}

struct LoadedCache {
    store: CacheStore,
    warning: Option<String>,
}

impl CacheStore {
    fn load(path: PathBuf) -> LoadedCache {
        let empty = CacheFile {
            schema_version: MOD_UPDATES_CACHE_SCHEMA_VERSION,
            ..CacheFile::default()
        };
        let mut warning = None;
        if let Err(error) = validate_cache_path(&path) {
            warning = Some(format!("模组更新缓存路径不安全，已禁用缓存：{error:#}"));
            return LoadedCache {
                store: Self {
                    path,
                    data: empty,
                    writable: false,
                    dirty: false,
                },
                warning,
            };
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return LoadedCache {
                    store: Self {
                        path,
                        data: empty,
                        writable: true,
                        dirty: false,
                    },
                    warning,
                };
            }
            Err(error) => {
                warning = Some(format!("无法读取模组更新缓存，将使用空缓存：{error}"));
                return LoadedCache {
                    store: Self {
                        path,
                        data: empty,
                        writable: true,
                        dirty: false,
                    },
                    warning,
                };
            }
        };
        if is_link_or_reparse(&metadata) || !metadata.is_file() {
            warning = Some("模组更新缓存不是普通文件，已禁用缓存".to_string());
            return LoadedCache {
                store: Self {
                    path,
                    data: empty,
                    writable: false,
                    dirty: false,
                },
                warning,
            };
        }
        if metadata.len() > MAX_CACHE_BYTES {
            warning = Some("模组更新缓存超过大小限制，将重新建立缓存".to_string());
            return LoadedCache {
                store: Self {
                    path,
                    data: empty,
                    writable: true,
                    dirty: false,
                },
                warning,
            };
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                warning = Some(format!("无法读取模组更新缓存，将使用空缓存：{error}"));
                return LoadedCache {
                    store: Self {
                        path,
                        data: empty,
                        writable: true,
                        dirty: false,
                    },
                    warning,
                };
            }
        };
        let mut data: CacheFile = match serde_json::from_slice(&bytes) {
            Ok(data) => data,
            Err(error) => {
                warning = Some(format!("模组更新缓存已损坏，将重新建立缓存：{error}"));
                return LoadedCache {
                    store: Self {
                        path,
                        data: empty,
                        writable: true,
                        dirty: false,
                    },
                    warning,
                };
            }
        };
        if data.schema_version != MOD_UPDATES_CACHE_SCHEMA_VERSION {
            warning = Some(format!(
                "模组更新缓存格式版本 {} 不受支持，将重新建立缓存",
                data.schema_version
            ));
            data = empty;
        } else {
            sanitize_cache(&mut data);
        }
        LoadedCache {
            store: Self {
                path,
                data,
                writable: true,
                dirty: false,
            },
            warning,
        }
    }

    fn save(&mut self) -> Result<()> {
        if !self.dirty || !self.writable {
            return Ok(());
        }
        validate_cache_path(&self.path)?;
        prune_cache(&mut self.data);
        let parent = self.path.parent().context("模组更新缓存路径缺少父目录")?;
        crate::paths::safe_absolute_directory(parent)
            .with_context(|| format!("创建模组更新缓存目录 {} 失败", parent.display()))?;
        if let Ok(metadata) = fs::symlink_metadata(&self.path)
            && (is_link_or_reparse(&metadata) || !metadata.is_file())
        {
            bail!("模组更新缓存目标不是普通文件");
        }
        let bytes = serde_json::to_vec_pretty(&self.data).context("序列化模组更新缓存失败")?;
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            bail!("模组更新缓存超过大小限制");
        }
        let temporary = self.path.with_file_name(format!(
            "{MOD_UPDATES_CACHE_FILE}.tmp-{}-{}",
            std::process::id(),
            unix_nanos()
        ));
        let result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .with_context(|| format!("创建临时缓存文件 {} 失败", temporary.display()))?;
            file.write_all(&bytes)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)
                .with_context(|| format!("替换模组更新缓存 {} 失败", self.path.display()))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        self.dirty = false;
        Ok(())
    }
}

fn validate_cache_path(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("缓存路径必须是绝对路径：{}", path.display());
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                current.push(component.as_os_str());
            }
            Component::Normal(_) => {
                current.push(component.as_os_str());
                match fs::symlink_metadata(&current) {
                    Ok(metadata) if is_link_or_reparse(&metadata) => {
                        bail!("缓存路径包含符号链接或重解析点：{}", current.display());
                    }
                    Ok(metadata) if current != path && !metadata.is_dir() => {
                        bail!("缓存路径中的父级不是目录：{}", current.display());
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("检查缓存路径 {} 失败", current.display()));
                    }
                }
            }
            Component::CurDir | Component::ParentDir => {
                bail!("缓存路径包含非法组件：{}", path.display());
            }
        }
    }
    Ok(())
}

fn sanitize_cache(data: &mut CacheFile) {
    data.hashes.retain(|hash, entry| {
        is_sha1_hex(hash)
            && hash.bytes().all(|byte| !byte.is_ascii_uppercase())
            && entry.found.as_ref().is_none_or(|target| {
                is_lookup_id(&target.project_id) && is_lookup_id(&target.version_id)
            })
    });
    data.projects.retain(|key, entry| {
        is_lookup_id(key)
            && is_lookup_id(&entry.project.id)
            && key.eq_ignore_ascii_case(&entry.project.id)
            && key == &key.to_ascii_lowercase()
    });
    data.version_lists.retain(|key, entry| {
        version_list_key_is_valid(key)
            && entry.versions.iter().all(|version| {
                is_lookup_id(&version.id)
                    && is_lookup_id(&version.project_id)
                    && key
                        .split('|')
                        .next()
                        .is_some_and(|project| version.project_id.eq_ignore_ascii_case(project))
            })
    });
    data.version_details
        .retain(|key, entry| version_detail_entry_is_valid(key, &entry.version));
    for results in data.results.values_mut() {
        results.retain(|path, entry| result_entry_is_valid(path, entry));
    }
    data.results.retain(|instance_id, results| {
        is_lookup_id(instance_id)
            && instance_id == &instance_id.to_ascii_lowercase()
            && results.len() <= MAX_CACHED_RESULTS_PER_INSTANCE
    });
}

fn version_list_key_is_valid(key: &str) -> bool {
    let mut parts = key.split('|');
    let Some(project) = parts.next() else {
        return false;
    };
    let Some(game_version) = parts.next() else {
        return false;
    };
    let Some(loader) = parts.next() else {
        return false;
    };
    parts.next().is_none()
        && is_lookup_id(project)
        && !game_version.trim().is_empty()
        && !loader.trim().is_empty()
}

fn version_list_entry_is_valid(project_id: &str, versions: &[ModrinthVersion]) -> bool {
    versions.iter().all(|version| {
        is_lookup_id(&version.id)
            && is_lookup_id(&version.project_id)
            && version.project_id.eq_ignore_ascii_case(project_id)
    })
}

fn version_detail_entry_is_valid(key: &str, version: &ModrinthVersion) -> bool {
    is_lookup_id(key)
        && is_lookup_id(&version.id)
        && is_lookup_id(&version.project_id)
        && key.eq_ignore_ascii_case(&version.id)
        && key == key.to_ascii_lowercase()
}

fn result_entry_is_valid(path: &str, entry: &CachedUpdateResult) -> bool {
    let result = &entry.result;
    entry.fingerprint.relative_path.eq_ignore_ascii_case(path)
        && result.relative_path.eq_ignore_ascii_case(path)
        && result.identity.relative_path.eq_ignore_ascii_case(path)
        && result.project_id.as_deref().is_none_or(is_lookup_id)
        && result
            .current_version_id
            .as_deref()
            .is_none_or(is_lookup_id)
        && result
            .recommended_version_id
            .as_deref()
            .is_none_or(is_lookup_id)
        && match (
            result.recommended_version_id.as_deref(),
            result.recommended_version.as_ref(),
        ) {
            (Some(id), Some(summary)) => id.eq_ignore_ascii_case(&summary.version_id),
            (Some(_), None) => false,
            (None, _) => true,
        }
}

fn prune_cache(data: &mut CacheFile) {
    prune_oldest(&mut data.hashes, MAX_CACHED_HASHES, |entry| {
        entry.checked_at
    });
    prune_oldest(&mut data.projects, MAX_CACHED_PROJECTS, |entry| {
        entry.checked_at
    });
    prune_oldest(&mut data.version_lists, MAX_CACHED_VERSION_LISTS, |entry| {
        entry.checked_at
    });
    prune_oldest(
        &mut data.version_details,
        MAX_CACHED_VERSION_DETAILS,
        |entry| entry.checked_at,
    );
    for results in data.results.values_mut() {
        prune_oldest(results, MAX_CACHED_RESULTS_PER_INSTANCE, |entry| {
            entry.checked_at
        });
    }
}

fn prune_oldest<T>(map: &mut BTreeMap<String, T>, limit: usize, timestamp: impl Fn(&T) -> u64) {
    if map.len() <= limit {
        return;
    }
    let mut keys = map
        .iter()
        .map(|(key, value)| (timestamp(value), key.clone()))
        .collect::<Vec<_>>();
    keys.sort();
    for (_, key) in keys.into_iter().take(map.len().saturating_sub(limit)) {
        map.remove(&key);
    }
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

fn is_fresh(checked_at: u64, now: u64, ttl: u64) -> bool {
    now.checked_sub(checked_at).is_some_and(|age| age <= ttl)
}

fn is_sha1_hex(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_lookup_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn nonempty(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_string())
}

fn truncate_changelog(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.chars().take(MAX_CHANGELOG_CHARS).collect())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum VersionOrder {
    Older,
    Same,
    Newer,
    Unknown,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum PrereleaseToken {
    Numeric(u64),
    Text(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ParsedVersion {
    core: Vec<u64>,
    prerelease: Option<Vec<PrereleaseToken>>,
}

fn normalized_policy(include_beta: bool, include_alpha: bool) -> ModrinthReleasePolicy {
    ModrinthReleasePolicy {
        beta: include_beta || include_alpha,
        alpha: include_alpha,
    }
}

fn parse_rfc3339_seconds(value: &str) -> Option<i64> {
    let value = value.trim();
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || !matches!(bytes.get(10), Some(b'T' | b't'))
        || bytes.get(13) != Some(&b':')
        || bytes.get(16) != Some(&b':')
    {
        return None;
    }
    let parse = |start: usize, end: usize| -> Option<i64> {
        let text = value.get(start..end)?;
        if !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.parse::<i64>().ok()
    };
    let year = parse(0, 4)?;
    let month = parse(5, 7)?;
    let day = parse(8, 10)?;
    let hour = parse(11, 13)?;
    let minute = parse(14, 16)?;
    let second = parse(17, 19)?;
    if !(1..=12).contains(&month)
        || day < 1
        || day > days_in_month(year, month)
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&minute)
        || !(0..=60).contains(&second)
    {
        return None;
    }

    let mut position = 19_usize;
    if bytes.get(position) == Some(&b'.') {
        position += 1;
        let start = position;
        while bytes.get(position).is_some_and(u8::is_ascii_digit) {
            position += 1;
        }
        if position == start {
            return None;
        }
    }
    let offset_seconds = match bytes.get(position) {
        Some(b'Z' | b'z') if position + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-')) if position + 6 == bytes.len() => {
            if bytes.get(position + 3) != Some(&b':') {
                return None;
            }
            let offset_hour = parse(position + 1, position + 3)?;
            let offset_minute = parse(position + 4, position + 6)?;
            if offset_hour > 23 || offset_minute > 59 {
                return None;
            }
            let seconds = offset_hour * 3600 + offset_minute * 60;
            if *sign == b'+' { seconds } else { -seconds }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    Some(days * 86_400 + hour * 3600 + minute * 60 + second - offset_seconds)
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => 0,
    }
}

fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = year - i64::from(month <= 2);
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let year_of_era = year - era * 400;
    let month_prime = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn parse_semantic_version(value: &str) -> Option<ParsedVersion> {
    let mut value = value.trim();
    let without_prefix = value.strip_prefix('v').or_else(|| value.strip_prefix('V'));
    if let Some(stripped) = without_prefix
        && stripped.starts_with(|character: char| character.is_ascii_digit())
    {
        value = stripped;
    }
    let value = value.split_once('+').map_or(value, |(prefix, _)| prefix);
    let (core, prerelease) = value
        .split_once('-')
        .map_or((value, None), |(core, pre)| (core, Some(pre)));
    let mut components = Vec::new();
    for component in core.split('.') {
        if component.is_empty()
            || component.len() > 19
            || !component.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        components.push(component.parse::<u64>().ok()?);
        if components.len() > 8 {
            return None;
        }
    }
    if components.is_empty() {
        return None;
    }
    let prerelease = match prerelease {
        Some(value) => {
            if value.is_empty() {
                return None;
            }
            let mut tokens = Vec::new();
            for token in value.split('.') {
                if token.is_empty()
                    || token.len() > 64
                    || !token
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                {
                    return None;
                }
                if token.bytes().all(|byte| byte.is_ascii_digit()) {
                    tokens.push(PrereleaseToken::Numeric(token.parse::<u64>().ok()?));
                } else {
                    tokens.push(PrereleaseToken::Text(token.to_string()));
                }
            }
            Some(tokens)
        }
        None => None,
    };
    Some(ParsedVersion {
        core: components,
        prerelease,
    })
}

fn compare_parsed_versions(left: &ParsedVersion, right: &ParsedVersion) -> Ordering {
    let length = left.core.len().max(right.core.len());
    for index in 0..length {
        let left = left.core.get(index).copied().unwrap_or(0);
        let right = right.core.get(index).copied().unwrap_or(0);
        match left.cmp(&right) {
            Ordering::Equal => {}
            order => return order,
        }
    }
    match (&left.prerelease, &right.prerelease) {
        (None, None) => Ordering::Equal,
        (None, Some(_)) => Ordering::Greater,
        (Some(_), None) => Ordering::Less,
        (Some(left), Some(right)) => compare_prerelease(left, right),
    }
}

fn compare_prerelease(left: &[PrereleaseToken], right: &[PrereleaseToken]) -> Ordering {
    for index in 0..left.len().max(right.len()) {
        match (left.get(index), right.get(index)) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(PrereleaseToken::Numeric(left)), Some(PrereleaseToken::Numeric(right))) => {
                match left.cmp(right) {
                    Ordering::Equal => {}
                    order => return order,
                }
            }
            (Some(PrereleaseToken::Text(left)), Some(PrereleaseToken::Text(right))) => {
                match left.cmp(right) {
                    Ordering::Equal => {}
                    order => return order,
                }
            }
            (Some(PrereleaseToken::Numeric(_)), Some(PrereleaseToken::Text(_))) => {
                return Ordering::Less;
            }
            (Some(PrereleaseToken::Text(_)), Some(PrereleaseToken::Numeric(_))) => {
                return Ordering::Greater;
            }
        }
    }
    Ordering::Equal
}

fn release_type_rank(value: ModrinthVersionType) -> u8 {
    match value {
        ModrinthVersionType::Release => 0,
        ModrinthVersionType::Beta => 1,
        ModrinthVersionType::Alpha => 2,
        ModrinthVersionType::Unknown => 3,
    }
}

fn compare_versions(left: &ModrinthVersion, right: &ModrinthVersion) -> VersionOrder {
    let left_time = parse_rfc3339_seconds(&left.date_published);
    let right_time = parse_rfc3339_seconds(&right.date_published);
    let time_order = match (left_time, right_time) {
        (Some(left), Some(right)) => Some(left.cmp(&right)),
        _ => None,
    };
    let left_version = parse_semantic_version(&left.version_number);
    let right_version = parse_semantic_version(&right.version_number);
    let semantic_order = match (left_version, right_version) {
        (Some(left), Some(right)) => Some(compare_parsed_versions(&left, &right)),
        _ => None,
    };
    let order = match (time_order, semantic_order) {
        (Some(left), Some(right)) if left != Ordering::Equal && right != Ordering::Equal => {
            if left == right {
                Some(left)
            } else {
                return VersionOrder::Unknown;
            }
        }
        (Some(left), _) if left != Ordering::Equal => Some(left),
        (_, Some(right)) if right != Ordering::Equal => Some(right),
        (Some(Ordering::Equal), Some(Ordering::Equal)) => Some(Ordering::Equal),
        _ => None,
    };
    match order {
        Some(Ordering::Less) => VersionOrder::Older,
        Some(Ordering::Greater) => VersionOrder::Newer,
        Some(Ordering::Equal) => {
            match release_type_rank(left.version_type).cmp(&release_type_rank(right.version_type)) {
                Ordering::Less => VersionOrder::Newer,
                Ordering::Greater => VersionOrder::Older,
                Ordering::Equal => VersionOrder::Same,
            }
        }
        None => VersionOrder::Unknown,
    }
}

fn select_best_version<'a>(
    versions: impl IntoIterator<Item = &'a ModrinthVersion>,
) -> Option<&'a ModrinthVersion> {
    let mut best: Option<&ModrinthVersion> = None;
    for version in versions {
        let Some(current_best) = best else {
            best = Some(version);
            continue;
        };
        match compare_versions(version, current_best) {
            VersionOrder::Newer => best = Some(version),
            VersionOrder::Older | VersionOrder::Same => {}
            VersionOrder::Unknown => {}
        }
    }
    best
}

fn version_is_compatible(version: &ModrinthVersion, environment: &ModEnvironment) -> bool {
    let Some(loader) = environment.loader.as_deref() else {
        return false;
    };
    version
        .game_versions
        .iter()
        .any(|value| value.eq_ignore_ascii_case(&environment.game_version))
        && version
            .loaders
            .iter()
            .any(|value| value.eq_ignore_ascii_case(loader))
}

fn installation_source(source: &ModSource) -> ModInstallationSource {
    match source {
        ModSource::Modrinth { .. } => ModInstallationSource::Modrinth,
        ModSource::Player => ModInstallationSource::Manual,
        ModSource::Pack { .. } => ModInstallationSource::Pack,
        ModSource::Server => ModInstallationSource::Server,
        ModSource::Unknown => ModInstallationSource::Unknown,
    }
}

fn local_modrinth_ids(source: &ModSource) -> (Option<String>, Option<String>) {
    match source {
        ModSource::Modrinth {
            project_id,
            version_id,
        } => (
            nonempty(project_id).filter(|value| is_lookup_id(value)),
            nonempty(version_id).filter(|value| is_lookup_id(value)),
        ),
        ModSource::Pack { owner } => {
            let normalized = owner.trim().replace('\\', "/");
            let lower = normalized.to_ascii_lowercase();
            let project = lower
                .strip_prefix("pack:modrinth:")
                .or_else(|| lower.strip_prefix("modrinth:"))
                .and_then(|rest| rest.split([':', '/']).next())
                .map(str::trim)
                .filter(|value| is_lookup_id(value))
                .map(str::to_string);
            (project, None)
        }
        _ => (None, None),
    }
}

fn source_fingerprint(source: &ModSource) -> String {
    match source {
        ModSource::Player => "player".to_string(),
        ModSource::Modrinth {
            project_id,
            version_id,
        } => format!("modrinth:{project_id}:{version_id}"),
        ModSource::Pack { owner } => format!("pack:{owner}"),
        ModSource::Server => "server".to_string(),
        ModSource::Unknown => "unknown".to_string(),
    }
}

fn is_unmanaged_mod(installed: &InstalledMod) -> bool {
    matches!(
        installed.source,
        ModSource::Pack { .. } | ModSource::Server | ModSource::Unknown
    ) || installed.modified
}

fn version_summary(
    version: &ModrinthVersion,
    current_version_id: Option<&str>,
    recommended_version_id: Option<&str>,
) -> ModVersionSummary {
    let channel = crate::mod_recommendation::effective_channel(version);
    let file = primary_file(version);
    let is_recommended = recommended_version_id
        .is_some_and(|recommended| version.id.eq_ignore_ascii_case(recommended));
    ModVersionSummary {
        version_id: version.id.clone(),
        version_number: version.version_number.clone(),
        name: version.name.clone(),
        release_type: channel,
        published_at: version.date_published.clone(),
        game_versions: version.game_versions.clone(),
        loaders: version.loaders.clone(),
        download_url: file.map(|file| file.url.clone()).unwrap_or_default(),
        file_name: file.map(|file| file.filename.clone()).unwrap_or_default(),
        download_size: file.map(|file| file.size).unwrap_or_default(),
        sha1: file.and_then(|file| nonempty(file.hashes.sha1.as_deref().unwrap_or_default())),
        sha512: file.and_then(|file| nonempty(file.hashes.sha512.as_deref().unwrap_or_default())),
        changelog: truncate_changelog(version.changelog.as_deref()),
        is_current: current_version_id
            .is_some_and(|current| version.id.eq_ignore_ascii_case(current)),
        is_recommended,
        is_stable: channel == ModrinthVersionType::Release,
        is_beta: channel == ModrinthVersionType::Beta,
        is_alpha: matches!(
            channel,
            ModrinthVersionType::Alpha | ModrinthVersionType::Unknown
        ),
        compatibility_status: None,
        recommended: is_recommended,
        recommendation_reason: None,
        confidence: None,
        requires_confirmation: false,
        installable: false,
        blocking_issue_count: 0,
    }
}

fn summary_with_recommendation(
    version: &ModrinthVersion,
    current_version_id: Option<&str>,
    recommended_version_id: Option<&str>,
    recommendation: Option<&ModVersionRecommendation>,
) -> ModVersionSummary {
    let mut summary = version_summary(version, current_version_id, recommended_version_id);
    if let Some(recommendation) = recommendation {
        summary.is_current |= recommendation.is_current;
        summary.is_recommended = recommendation.recommended;
        summary.recommended = recommendation.recommended;
        summary.compatibility_status = Some(recommendation.compatibility_status);
        summary.recommendation_reason = Some(recommendation.recommendation_reason.clone());
        summary.confidence = Some(recommendation.confidence);
        summary.requires_confirmation = recommendation.requires_confirmation;
        summary.installable =
            recommendation.installable && recommendation.compatibility_status.is_verified();
        summary.blocking_issue_count = recommendation.blocking_issues.len();
    }
    summary
}

fn simple_update_result(
    installed: &InstalledMod,
    identity: ModIdentity,
    status: ModUpdateStatus,
    reason: impl Into<String>,
    checked_at: u64,
    from_cache: bool,
    stale: bool,
) -> ModUpdateResult {
    let current_version_id = identity.version_id.clone();
    let current_version_number = identity.version_number.clone();
    let project_id = identity.project_id.clone();
    ModUpdateResult {
        relative_path: installed.relative_path.clone(),
        file_name: installed.file_name.clone(),
        enabled: installed.enabled,
        identity,
        project_id,
        current_version_id,
        current_version_number,
        recommended_version_id: None,
        recommended_version_number: None,
        latest_compatible_version: None,
        recommended_version: None,
        current_version: None,
        release_type: ModrinthVersionType::Unknown,
        published_at: None,
        changelog: None,
        download_size: None,
        status,
        reason: reason.into(),
        checked_at,
        from_cache,
        stale,
        compatibility_status: None,
        confidence: None,
        recommendation_reason: None,
        requires_confirmation: false,
        installable: false,
        required_dependencies: Vec::new(),
        optional_dependencies: Vec::new(),
        satisfied_dependencies: Vec::new(),
        conflicts: Vec::new(),
        missing_dependencies: Vec::new(),
        replacements: Vec::new(),
        affected_installed_mods: Vec::new(),
        alternative_versions: Vec::new(),
        blocking_issues: Vec::new(),
        warnings: Vec::new(),
        metadata_conflicts: Vec::new(),
        plan_token: None,
        compatibility_preview: None,
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_update_candidate(
    installed: &InstalledMod,
    identity: ModIdentity,
    project: Option<&ModrinthProject>,
    versions: &[ModrinthVersion],
    environment: &ModEnvironment,
    report: Option<&ModRecommendationReport>,
    recommendation_error: Option<&str>,
    checked_at: u64,
    from_cache: bool,
    stale: bool,
) -> ModUpdateResult {
    let current_id = identity.version_id.clone();
    let current_version = current_id.as_deref().and_then(|id| {
        versions
            .iter()
            .find(|version| version.id.eq_ignore_ascii_case(id))
    });
    let project_client_unsupported =
        project.is_some_and(|project| project.client_side == ModrinthSide::Unsupported);
    if project_client_unsupported || environment.loader.is_none() {
        let reason = if project_client_unsupported {
            "Modrinth 项目标记为不支持客户端，当前实例无法使用"
        } else {
            "当前实例未安装受支持的模组加载器，无法判断可用更新"
        };
        return simple_update_result(
            installed,
            identity,
            ModUpdateStatus::Incompatible,
            reason,
            checked_at,
            from_cache,
            stale,
        );
    }

    let compatible = versions
        .iter()
        .filter(|version| version_is_compatible(version, environment))
        .collect::<Vec<_>>();
    let downloadable = compatible
        .iter()
        .copied()
        .filter(|version| primary_file(version).is_some())
        .collect::<Vec<_>>();
    if compatible.is_empty() || downloadable.is_empty() {
        return simple_update_result(
            installed,
            identity,
            ModUpdateStatus::Incompatible,
            format!(
                "没有同时支持 Minecraft {} 与 {} 客户端下载的版本",
                environment.game_version,
                environment.loader_name()
            ),
            checked_at,
            from_cache,
            stale,
        );
    }

    let Some(report) = report else {
        let reason = recommendation_error
            .map(str::to_string)
            .unwrap_or_else(|| "无法完成实例级模组兼容性分析".to_string());
        return simple_update_result(
            installed,
            identity,
            ModUpdateStatus::Unknown,
            reason,
            checked_at,
            from_cache,
            true,
        );
    };

    let recommended_id = report.recommended_version_id.clone().filter(|id| {
        report.candidates.iter().any(|candidate| {
            candidate.version_id.eq_ignore_ascii_case(id)
                && !matches!(
                    candidate.compatibility_status,
                    RecommendationCompatibilityStatus::Incompatible
                        | RecommendationCompatibilityStatus::Unavailable
                )
        })
    });
    let recommended_recommendation = recommended_id.as_deref().and_then(|id| {
        report
            .candidates
            .iter()
            .find(|candidate| candidate.version_id.eq_ignore_ascii_case(id))
    });
    let current_recommendation = current_id.as_deref().and_then(|id| {
        report
            .candidates
            .iter()
            .find(|candidate| candidate.version_id.eq_ignore_ascii_case(id))
    });
    let current_is_compatible = match current_recommendation {
        Some(candidate) => !matches!(
            candidate.compatibility_status,
            RecommendationCompatibilityStatus::Incompatible
                | RecommendationCompatibilityStatus::Unavailable
        ),
        None => current_version.is_some_and(|version| {
            version_is_compatible(version, environment) && primary_file(version).is_some()
        }),
    };
    let recommended_version = recommended_id.as_deref().and_then(|id| {
        versions
            .iter()
            .find(|version| version.id.eq_ignore_ascii_case(id))
    });

    let (status, reason) = if current_version.is_none() {
        let reason = if current_id.is_some() {
            "无法从 Modrinth 获取当前安装版本的详细信息"
        } else {
            "尚未识别当前安装版本的 Modrinth 版本 ID"
        };
        (ModUpdateStatus::Unknown, reason.to_string())
    } else if let Some(recommended) = recommended_recommendation {
        if matches!(
            recommended.compatibility_status,
            RecommendationCompatibilityStatus::Incompatible
                | RecommendationCompatibilityStatus::Unavailable
        ) {
            (
                ModUpdateStatus::Incompatible,
                recommended.recommendation_reason.clone(),
            )
        } else if !current_is_compatible {
            if recommended_selection_targets_different_version(
                current_id.as_deref(),
                &recommended.version_id,
            ) {
                let reason = if recommended.compatibility_status
                    == RecommendationCompatibilityStatus::Unverified
                {
                    format!(
                        "当前版本不兼容此实例环境，但存在兼容性尚未完全验证的新版本：{}",
                        recommended.recommendation_reason
                    )
                } else if recommended.requires_confirmation || !recommended.replacements.is_empty()
                {
                    "当前版本不兼容此实例环境，但存在需要用户确认调整的兼容版本".to_string()
                } else {
                    "当前版本不兼容此实例环境，但存在兼容当前环境的版本".to_string()
                };
                (ModUpdateStatus::UpdateAvailable, reason)
            } else {
                (
                    ModUpdateStatus::Incompatible,
                    "当前安装版本不兼容此实例的 Minecraft 版本或加载器".to_string(),
                )
            }
        } else if current_id
            .as_deref()
            .is_some_and(|current| current.eq_ignore_ascii_case(&recommended.version_id))
        {
            let reason = if recommended.compatibility_status
                == RecommendationCompatibilityStatus::Unverified
            {
                "当前版本兼容性尚未完全验证，但没有更合适的已验证版本".to_string()
            } else {
                "当前已是符合所选发布渠道的最新兼容版本".to_string()
            };
            (ModUpdateStatus::UpToDate, reason)
        } else if let Some(recommended_version) = recommended_version
            && let Some(current_version) = current_version
        {
            match compare_versions(recommended_version, current_version) {
                VersionOrder::Newer => {
                    let reason = match recommended.compatibility_status {
                        RecommendationCompatibilityStatus::Unverified => format!(
                            "存在兼容性尚未完全验证的新版本，需要人工确认，不能自动安装：{}",
                            recommended.recommendation_reason
                        ),
                        RecommendationCompatibilityStatus::RequiresChanges => {
                            "存在兼容当前实例的新版本，但需要用户确认联合调整已安装模组".to_string()
                        }
                        _ if !recommended.replacements.is_empty() => {
                            "存在兼容当前实例的新版本，但需要用户确认替换已安装模组".to_string()
                        }
                        RecommendationCompatibilityStatus::CompatibleWithDependencies => {
                            "存在兼容当前实例的新版本，需要一并安装前置依赖".to_string()
                        }
                        _ => "存在兼容当前实例的新版本".to_string(),
                    };
                    (ModUpdateStatus::UpdateAvailable, reason)
                }
                VersionOrder::Older => {
                    let reason = if current_version.version_type != ModrinthVersionType::Release
                        && recommended_version.version_type == ModrinthVersionType::Release
                    {
                        "当前测试版晚于推荐稳定版，不会自动降级到较早的正式版".to_string()
                    } else {
                        "当前版本晚于所选发布渠道的推荐版本，不会自动降级".to_string()
                    };
                    (ModUpdateStatus::NewerThanRecommended, reason)
                }
                VersionOrder::Same | VersionOrder::Unknown => (
                    ModUpdateStatus::Unknown,
                    "无法可靠比较当前版本与推荐版本的先后关系".to_string(),
                ),
            }
        } else {
            (
                ModUpdateStatus::Unknown,
                "推荐器未返回推荐版本的详细信息".to_string(),
            )
        }
    } else if let Some(unverified) = report
        .candidates
        .iter()
        .find(|c| c.compatibility_status == RecommendationCompatibilityStatus::Unverified)
    {
        (
            ModUpdateStatus::Unknown,
            format!(
                "无法可靠比较或验证候选版本：{}",
                unverified.recommendation_reason
            ),
        )
    } else if !current_is_compatible {
        (
            ModUpdateStatus::Incompatible,
            "当前安装版本不兼容此实例的 Minecraft 版本或加载器".to_string(),
        )
    } else if !report.candidates.is_empty()
        && report.candidates.iter().all(|candidate| {
            matches!(
                candidate.compatibility_status,
                RecommendationCompatibilityStatus::Incompatible
                    | RecommendationCompatibilityStatus::Unavailable
            )
        })
    {
        let first = &report.candidates[0];
        (
            ModUpdateStatus::Incompatible,
            first.recommendation_reason.clone(),
        )
    } else {
        (
            ModUpdateStatus::UpToDate,
            "所选发布渠道下没有可用的更新版本".to_string(),
        )
    };

    let latest = select_best_version(downloadable.iter().copied().filter(|version| {
        report
            .candidates
            .iter()
            .find(|candidate| candidate.version_id.eq_ignore_ascii_case(&version.id))
            .map_or_else(
                || current_id.as_deref() == Some(version.id.as_str()) && current_is_compatible,
                |candidate| candidate.compatibility_status.is_verified(),
            )
    }));
    let latest_summary = latest.map(|version| {
        let recommendation = report
            .candidates
            .iter()
            .find(|candidate| candidate.version_id.eq_ignore_ascii_case(&version.id));
        summary_with_recommendation(
            version,
            current_id.as_deref(),
            recommended_id.as_deref(),
            recommendation,
        )
    });
    let current_summary = current_version.map(|version| {
        summary_with_recommendation(
            version,
            current_id.as_deref(),
            recommended_id.as_deref(),
            current_recommendation,
        )
    });
    let recommended_summary = recommended_version.map(|version| {
        summary_with_recommendation(
            version,
            current_id.as_deref(),
            recommended_id.as_deref(),
            recommended_recommendation,
        )
    });

    let focus = recommended_version.or(current_version).or(latest);
    let release_type = focus
        .map(crate::mod_recommendation::effective_channel)
        .unwrap_or(ModrinthVersionType::Unknown);
    let published_at = focus.and_then(|version| nonempty(&version.date_published));
    let changelog = focus.and_then(|version| truncate_changelog(version.changelog.as_deref()));
    let download_size = focus.and_then(primary_file).map(|file| file.size);
    let current_version_number = current_version
        .and_then(|version| nonempty(&version.version_number))
        .or_else(|| identity.version_number.clone());
    let recommended_version_number =
        recommended_version.and_then(|version| nonempty(&version.version_number));
    let detail = recommended_recommendation.or_else(|| report.candidates.first());
    let compatibility_status = recommended_recommendation
        .map(|candidate| candidate.compatibility_status)
        .or_else(|| {
            matches!(
                status,
                ModUpdateStatus::Incompatible | ModUpdateStatus::Unknown
            )
            .then(|| report.candidates.first().map(|c| c.compatibility_status))
            .flatten()
        });
    let installable = status == ModUpdateStatus::UpdateAvailable
        && detail.is_some_and(|candidate| {
            candidate.installable && candidate.compatibility_status.is_verified()
        });
    let requires_confirmation = detail.is_some_and(|candidate| candidate.requires_confirmation)
        || (status == ModUpdateStatus::UpdateAvailable && !installable);
    let project_id = current_version
        .and_then(|version| nonempty(&version.project_id))
        .or_else(|| project.and_then(|project| nonempty(&project.id)))
        .or_else(|| identity.project_id.clone());

    ModUpdateResult {
        relative_path: installed.relative_path.clone(),
        file_name: installed.file_name.clone(),
        enabled: installed.enabled,
        identity,
        project_id,
        current_version_id: current_id,
        current_version_number,
        recommended_version_id: recommended_id,
        recommended_version_number,
        latest_compatible_version: latest_summary,
        recommended_version: recommended_summary,
        current_version: current_summary,
        release_type,
        published_at,
        changelog,
        download_size,
        status,
        reason,
        checked_at,
        from_cache,
        stale,
        compatibility_status,
        confidence: detail.map(|candidate| candidate.confidence),
        recommendation_reason: detail.map(|candidate| candidate.recommendation_reason.clone()),
        requires_confirmation,
        installable,
        required_dependencies: detail
            .map(|candidate| candidate.required_dependencies.clone())
            .unwrap_or_default(),
        optional_dependencies: detail
            .map(|candidate| candidate.optional_dependencies.clone())
            .unwrap_or_default(),
        satisfied_dependencies: detail
            .map(|candidate| candidate.satisfied_dependencies.clone())
            .unwrap_or_default(),
        conflicts: detail
            .map(|candidate| candidate.conflicts.clone())
            .unwrap_or_default(),
        missing_dependencies: detail
            .map(|candidate| candidate.missing_dependencies.clone())
            .unwrap_or_default(),
        replacements: detail
            .map(|candidate| candidate.replacements.clone())
            .unwrap_or_default(),
        affected_installed_mods: detail
            .map(|candidate| candidate.affected_installed_mods.clone())
            .unwrap_or_default(),
        alternative_versions: detail
            .map(|candidate| candidate.alternative_versions.clone())
            .unwrap_or_default(),
        blocking_issues: detail
            .map(|candidate| candidate.blocking_issues.clone())
            .unwrap_or_default(),
        warnings: detail
            .map(|candidate| candidate.warnings.clone())
            .unwrap_or_default(),
        metadata_conflicts: detail
            .map(|candidate| candidate.metadata_conflicts.clone())
            .unwrap_or_default(),
        plan_token: detail
            .map(|candidate| candidate.plan_token.clone())
            .filter(|token| !token.trim().is_empty()),
        compatibility_preview: detail.and_then(|candidate| candidate.compatibility_preview.clone()),
    }
}

fn recommended_selection_targets_different_version(
    current_version_id: Option<&str>,
    recommended_version_id: &str,
) -> bool {
    !current_version_id.is_some_and(|current| current.eq_ignore_ascii_case(recommended_version_id))
}

fn candidate_from_result(result: &ModUpdateResult) -> Option<ModUpdateCandidate> {
    if result.status != ModUpdateStatus::UpdateAvailable {
        return None;
    }
    let project_id = result.project_id.clone()?;
    let target = result.recommended_version.as_ref()?;
    if target.download_url.trim().is_empty() || target.file_name.trim().is_empty() {
        return None;
    }
    let installable = result.installable
        && target.installable
        && result
            .compatibility_status
            .is_some_and(RecommendationCompatibilityStatus::is_verified);
    Some(ModUpdateCandidate {
        relative_path: result.relative_path.clone(),
        file_name: result.file_name.clone(),
        current_file_name: result.file_name.clone(),
        current_file_sha256: result.identity.sha256.clone(),
        project_id,
        current_version_id: result.current_version_id.clone(),
        current_version_number: result.current_version_number.clone(),
        target_version_id: target.version_id.clone(),
        target_version_number: target.version_number.clone(),
        release_type: target.release_type,
        published_at: target.published_at.clone(),
        changelog: target.changelog.clone(),
        download_size: target.download_size,
        download_url: target.download_url.clone(),
        target_file_name: target.file_name.clone(),
        sha1: target.sha1.clone(),
        sha512: target.sha512.clone(),
        game_versions: target.game_versions.clone(),
        loaders: target.loaders.clone(),
        compatibility_status: result.compatibility_status.or(target.compatibility_status),
        confidence: result.confidence,
        recommendation_reason: result.recommendation_reason.clone(),
        requires_confirmation: result.requires_confirmation || !installable,
        installable,
        required_dependencies: result.required_dependencies.clone(),
        optional_dependencies: result.optional_dependencies.clone(),
        replacements: result.replacements.clone(),
        blocking_issues: result.blocking_issues.clone(),
        metadata_conflicts: result.metadata_conflicts.clone(),
        affected_installed_mods: result.affected_installed_mods.clone(),
        plan_token: result.plan_token.clone(),
    })
}

struct Fetched<T> {
    value: T,
    stale: bool,
    from_cache: bool,
    warning: Option<String>,
}

#[derive(Default)]
struct HashResolution {
    matches: BTreeMap<String, CachedHashTarget>,
    from_cache: BTreeSet<String>,
    stale: BTreeSet<String>,
    errors: BTreeMap<String, String>,
}

struct Engine<'a> {
    context: &'a ModUpdateContext,
    client: &'a ModrinthClient,
    cancel: &'a CancelToken,
    now: u64,
    refresh: bool,
    cache: CacheStore,
    warnings: Vec<String>,
}

impl<'a> Engine<'a> {
    fn new(
        context: &'a ModUpdateContext,
        client: &'a ModrinthClient,
        cancel: &'a CancelToken,
        refresh: bool,
        now: u64,
    ) -> Self {
        let loaded = CacheStore::load(context.cache_path.clone());
        let mut warnings = Vec::new();
        if let Some(warning) = loaded.warning {
            warnings.push(warning);
        }
        Self {
            context,
            client,
            cancel,
            now,
            refresh,
            cache: loaded.store,
            warnings,
        }
    }

    fn warn(&mut self, warning: impl Into<String>) {
        let warning = warning.into();
        if !warning.trim().is_empty() && !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }

    fn check_cancelled(&self) -> Result<()> {
        self.cancel.check()
    }

    fn save_cache(&mut self) {
        if let Err(error) = self.cache.save() {
            self.warn(format!("保存模组更新缓存失败：{error:#}"));
        }
    }

    fn cached_results(&self) -> Option<&BTreeMap<String, CachedUpdateResult>> {
        self.cache
            .data
            .results
            .get(&self.context.instance_id.to_ascii_lowercase())
    }

    fn cached_result(
        &self,
        relative_path: &str,
        fingerprint: &UpdateFingerprint,
    ) -> Option<CachedUpdateResult> {
        let key = relative_path.to_ascii_lowercase();
        self.cached_results()
            .and_then(|results| results.get(&key))
            .filter(|cached| cached.fingerprint == *fingerprint)
            .cloned()
    }

    fn store_result(
        &mut self,
        relative_path: &str,
        fingerprint: UpdateFingerprint,
        result: &ModUpdateResult,
    ) {
        let key = relative_path.to_ascii_lowercase();
        let results = self
            .cache
            .data
            .results
            .entry(self.context.instance_id.to_ascii_lowercase())
            .or_default();
        results.insert(
            key,
            CachedUpdateResult {
                checked_at: self.now,
                fingerprint,
                result: result.clone(),
            },
        );
        self.cache.dirty = true;
    }

    fn resolve_hashes(&mut self, requested: &BTreeSet<String>) -> Result<HashResolution> {
        let mut resolution = HashResolution::default();
        let mut network_hashes = Vec::new();
        for hash in requested {
            let hash = hash.to_ascii_lowercase();
            if let Some(cached) = self.cache.data.hashes.get(&hash) {
                let ttl = if cached.found.is_some() {
                    HASH_FOUND_TTL_SECONDS
                } else {
                    HASH_MISS_TTL_SECONDS
                };
                if !self.refresh && is_fresh(cached.checked_at, self.now, ttl) {
                    resolution.from_cache.insert(hash.clone());
                    if let Some(found) = &cached.found {
                        resolution.matches.insert(hash, found.clone());
                    }
                    continue;
                }
            }
            network_hashes.push(hash);
        }

        for chunk in network_hashes.chunks(MAX_HASH_LOOKUP_BATCH) {
            self.check_cancelled()?;
            match self
                .client
                .version_files_by_sha1_with_cancel(chunk, self.cancel)
            {
                Ok(found_versions) => {
                    for hash in chunk {
                        let found = found_versions.get(hash).and_then(|version| {
                            if is_lookup_id(&version.project_id) && is_lookup_id(&version.id) {
                                Some(CachedHashTarget {
                                    project_id: version.project_id.clone(),
                                    version_id: version.id.clone(),
                                })
                            } else {
                                None
                            }
                        });
                        if let Some(target) = &found {
                            resolution.matches.insert(hash.clone(), target.clone());
                        }
                        self.cache.data.hashes.insert(
                            hash.clone(),
                            CachedHashLookup {
                                checked_at: self.now,
                                found,
                            },
                        );
                    }
                    self.cache.dirty = true;
                }
                Err(error) if error.code() == TaskErrorCode::Cancelled => {
                    return Err(error.into_anyhow());
                }
                Err(error) => {
                    let message = format!("通过 Modrinth 文件摘要识别模组失败：{error}");
                    self.warn(message.clone());
                    for hash in chunk {
                        resolution.stale.insert(hash.clone());
                        resolution.errors.insert(hash.clone(), message.clone());
                        if let Some(cached) = self.cache.data.hashes.get(hash) {
                            resolution.from_cache.insert(hash.clone());
                            if let Some(found) = &cached.found {
                                resolution.matches.insert(hash.clone(), found.clone());
                            }
                        }
                    }
                }
            }
        }
        Ok(resolution)
    }

    fn fetch_project(&mut self, project_id: &str) -> Result<Fetched<CachedProject>> {
        self.check_cancelled()?;
        let project_id = project_id.trim();
        if !is_lookup_id(project_id) {
            bail!("无效的 Modrinth 项目 ID：{project_id}");
        }
        let key = project_id.to_ascii_lowercase();
        let previous = self.cache.data.projects.get(&key).cloned();
        let previous = previous.filter(|previous| {
            if is_lookup_id(&previous.project.id)
                && previous.project.id.eq_ignore_ascii_case(project_id)
            {
                return true;
            }
            self.cache.data.projects.remove(&key);
            self.cache.dirty = true;
            false
        });
        if !self.refresh
            && let Some(previous) = &previous
            && is_fresh(previous.checked_at, self.now, PROJECT_METADATA_TTL_SECONDS)
        {
            return Ok(Fetched {
                value: previous.clone(),
                stale: false,
                from_cache: true,
                warning: None,
            });
        }

        let project = match self.client.project_with_cancel(project_id, self.cancel) {
            Ok(project) => project,
            Err(error) if error.code() == TaskErrorCode::Cancelled => {
                return Err(error.into_anyhow());
            }
            Err(error) => {
                let message = format!("读取 Modrinth 项目 {project_id} 元数据失败：{error}");
                if let Some(previous) = previous {
                    self.warn(format!("{message}；已使用上次缓存的项目信息"));
                    return Ok(Fetched {
                        value: previous,
                        stale: true,
                        from_cache: true,
                        warning: Some(message),
                    });
                }
                bail!("{message}");
            }
        };
        if !is_lookup_id(&project.id) {
            bail!("Modrinth 返回了无效的项目 ID");
        }
        if !project.id.eq_ignore_ascii_case(project_id) {
            bail!(
                "Modrinth 返回的项目 ID {} 与请求的 {project_id} 不一致",
                project.id
            );
        }
        let previous_authors = previous
            .as_ref()
            .map(|cached| cached.authors.clone())
            .unwrap_or_default();
        let (authors, warning) = match self
            .client
            .project_members_with_cancel(&project.id, self.cancel)
        {
            Ok(members) => (member_names(members), None),
            Err(error) if error.code() == TaskErrorCode::Cancelled => {
                return Err(error.into_anyhow());
            }
            Err(error) => {
                let message = format!("读取项目 {project_id} 作者列表失败：{error}");
                self.warn(format!("{message}；作者信息已回退到缓存或本地元数据"));
                (previous_authors, Some(message))
            }
        };
        let cached = CachedProject {
            checked_at: self.now,
            project,
            authors,
        };
        self.cache.data.projects.insert(key, cached.clone());
        self.cache.dirty = true;
        Ok(Fetched {
            value: cached,
            stale: false,
            from_cache: false,
            warning,
        })
    }

    fn fetch_versions(&mut self, project_id: &str) -> Result<Fetched<CachedVersionList>> {
        self.check_cancelled()?;
        let project_id = project_id.trim();
        if !is_lookup_id(project_id) {
            bail!("无效的 Modrinth 项目 ID：{project_id}");
        }
        let key = version_list_cache_key(project_id, &self.context.environment);
        let previous = self.cache.data.version_lists.get(&key).cloned();
        let previous = previous.filter(|previous| {
            if version_list_entry_is_valid(project_id, &previous.versions) {
                return true;
            }
            self.cache.data.version_lists.remove(&key);
            self.cache.dirty = true;
            false
        });
        if !self.refresh
            && let Some(previous) = &previous
            && is_fresh(previous.checked_at, self.now, VERSION_LIST_TTL_SECONDS)
        {
            return Ok(Fetched {
                value: previous.clone(),
                stale: false,
                from_cache: true,
                warning: None,
            });
        }

        let versions = match self.client.versions_with_cancel(
            project_id,
            &ModrinthVersionFilter::new(),
            self.cancel,
        ) {
            Ok(versions) => versions,
            Err(error) if error.code() == TaskErrorCode::Cancelled => {
                return Err(error.into_anyhow());
            }
            Err(error) => {
                let message = format!("读取项目 {project_id} 的版本列表失败：{error}");
                if let Some(previous) = previous {
                    self.warn(format!("{message}；已使用上次缓存的版本列表"));
                    return Ok(Fetched {
                        value: previous,
                        stale: true,
                        from_cache: true,
                        warning: Some(message),
                    });
                }
                bail!("{message}");
            }
        };
        if versions.iter().any(|version| {
            !is_lookup_id(&version.id)
                || !is_lookup_id(&version.project_id)
                || !version.project_id.eq_ignore_ascii_case(project_id)
        }) {
            let message = format!("Modrinth 返回了不属于项目 {project_id} 的版本数据");
            if let Some(previous) = previous {
                self.warn(format!("{message}；已使用上次缓存的版本列表"));
                return Ok(Fetched {
                    value: previous,
                    stale: true,
                    from_cache: true,
                    warning: Some(message),
                });
            }
            bail!("{message}");
        }
        let cached = CachedVersionList {
            checked_at: self.now,
            versions,
        };
        self.cache.data.version_lists.insert(key, cached.clone());
        self.cache.dirty = true;
        Ok(Fetched {
            value: cached,
            stale: false,
            from_cache: false,
            warning: None,
        })
    }

    fn fetch_version_detail(
        &mut self,
        project_id: &str,
        version_id: &str,
    ) -> Result<Fetched<CachedVersionDetail>> {
        self.check_cancelled()?;
        if !is_lookup_id(project_id) || !is_lookup_id(version_id) {
            bail!("无效的 Modrinth 项目或版本 ID");
        }
        let key = version_id.to_ascii_lowercase();
        let previous = self.cache.data.version_details.get(&key).cloned();
        let previous = previous.filter(|previous| {
            if version_detail_entry_is_valid(&key, &previous.version)
                && previous.version.project_id.eq_ignore_ascii_case(project_id)
                && previous.version.id.eq_ignore_ascii_case(version_id)
            {
                return true;
            }
            self.cache.data.version_details.remove(&key);
            self.cache.dirty = true;
            false
        });
        if !self.refresh
            && let Some(previous) = &previous
            && is_fresh(previous.checked_at, self.now, VERSION_DETAIL_TTL_SECONDS)
        {
            return Ok(Fetched {
                value: previous.clone(),
                stale: false,
                from_cache: true,
                warning: None,
            });
        }
        let version = match self.client.version_with_cancel(version_id, self.cancel) {
            Ok(version) => version,
            Err(error) if error.code() == TaskErrorCode::Cancelled => {
                return Err(error.into_anyhow());
            }
            Err(error) => {
                let message = format!("读取 Modrinth 版本 {version_id} 详情失败：{error}");
                if let Some(previous) = previous {
                    self.warn(format!("{message}；已使用上次缓存的版本详情"));
                    return Ok(Fetched {
                        value: previous,
                        stale: true,
                        from_cache: true,
                        warning: Some(message),
                    });
                }
                bail!("{message}");
            }
        };
        if !version.project_id.eq_ignore_ascii_case(project_id) {
            bail!("Modrinth 版本 {version_id} 不属于项目 {project_id}");
        }
        if !version.id.eq_ignore_ascii_case(version_id) || !is_lookup_id(&version.id) {
            bail!("Modrinth 返回的版本 ID 与请求的 {version_id} 不一致");
        }
        let cached = CachedVersionDetail {
            checked_at: self.now,
            version,
        };
        self.cache.data.version_details.insert(key, cached.clone());
        self.cache.dirty = true;
        Ok(Fetched {
            value: cached,
            stale: false,
            from_cache: false,
            warning: None,
        })
    }
}

fn member_names(members: Vec<crate::modrinth::ModrinthTeamMember>) -> Vec<String> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    for member in members {
        let candidate = nonempty(member.user.name.as_deref().unwrap_or_default())
            .or_else(|| nonempty(&member.user.username));
        let Some(name) = candidate else {
            continue;
        };
        if seen.insert(name.to_ascii_lowercase()) {
            names.push(name);
        }
        if names.len() >= 32 {
            break;
        }
    }
    names
}

fn version_list_cache_key(project_id: &str, environment: &ModEnvironment) -> String {
    format!(
        "{}|{}|{}",
        project_id.to_ascii_lowercase(),
        environment.game_version.to_ascii_lowercase(),
        environment.loader_name().to_ascii_lowercase()
    )
}

#[allow(clippy::too_many_arguments)]
fn build_identity(
    installed: &InstalledMod,
    sha1: Option<String>,
    project_id: Option<String>,
    version_id: Option<String>,
    identification_source: ModIdentificationSource,
    project: Option<&CachedProject>,
    version: Option<&ModrinthVersion>,
    identification_error: Option<String>,
) -> ModIdentity {
    let remote_project = project.map(|cached| &cached.project);
    let authors = project
        .map(|cached| cached.authors.clone())
        .filter(|authors| !authors.is_empty())
        .unwrap_or_else(|| installed.authors.clone());
    let project_name = remote_project
        .and_then(|project| nonempty(&project.title))
        .or_else(|| nonempty(&installed.name));
    let description = remote_project
        .and_then(|project| nonempty(&project.description))
        .or_else(|| nonempty(&installed.description));
    let version_number = version
        .and_then(|version| nonempty(&version.version_number))
        .or_else(|| nonempty(&installed.version));
    let published_at = version.and_then(|version| nonempty(&version.date_published));
    let game_versions = version
        .map(|version| version.game_versions.clone())
        .filter(|values| !values.is_empty())
        .or_else(|| {
            remote_project
                .map(|project| project.game_versions.clone())
                .filter(|values| !values.is_empty())
        })
        .unwrap_or_default();
    let loaders = version
        .map(|version| version.loaders.clone())
        .filter(|values| !values.is_empty())
        .or_else(|| {
            remote_project
                .map(|project| project.loaders.clone())
                .filter(|values| !values.is_empty())
        })
        .unwrap_or_else(|| installed.loaders.clone());
    let project_id = project_id
        .filter(|value| is_lookup_id(value))
        .or_else(|| version.and_then(|version| nonempty(&version.project_id)));
    let version_id = version_id
        .filter(|value| is_lookup_id(value))
        .or_else(|| version.and_then(|version| nonempty(&version.id)));
    ModIdentity {
        relative_path: installed.relative_path.clone(),
        file_name: installed.file_name.clone(),
        enabled: installed.enabled,
        size: installed.size,
        sha1,
        sha256: nonempty(&installed.sha256),
        mod_id: nonempty(&installed.mod_id),
        project_id,
        version_id,
        version_number,
        project_name,
        authors,
        description,
        published_at,
        icon_url: remote_project
            .and_then(|project| project.icon_url.as_deref())
            .and_then(nonempty),
        local_icon: installed.icon.clone(),
        game_versions,
        loaders,
        environment: installed.environment.clone(),
        minecraft_dependency: installed.minecraft_dependency.clone(),
        loader_dependency: installed.loader_dependency.clone(),
        installation_source: installation_source(&installed.source),
        owner: installed.owner.clone(),
        managed: installed.managed,
        modified: installed.modified,
        identification_source,
        identification_error,
        parse_error: installed.parse_error.clone(),
        warning: installed.warning.clone(),
    }
}

struct PreparedMod {
    installed: InstalledMod,
    sha1: Option<String>,
    project_id: Option<String>,
    version_id: Option<String>,
    identification_source: ModIdentificationSource,
    hash_error: Option<String>,
    hash_network_error: Option<String>,
    hash_stale: bool,
    hash_from_cache: bool,
}

struct ResolvedIdentity {
    identity: ModIdentity,
    project: Option<CachedProject>,
    versions: Option<Vec<ModrinthVersion>>,
    current_version: Option<ModrinthVersion>,
    from_cache: bool,
    stale: bool,
    network_failure: Option<String>,
    warnings: Vec<String>,
}

fn normalize_relative_path(input: &str) -> Result<String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        bail!("模组相对路径为空");
    }
    if trimmed.chars().any(char::is_control) {
        bail!("模组相对路径包含控制字符");
    }
    let replaced = trimmed.replace('\\', "/");
    if replaced.starts_with('/') || replaced.contains(':') {
        bail!("模组路径必须是实例内的相对路径");
    }
    let lower = replaced.to_ascii_lowercase();
    let (within_mods, canonical) = if lower.starts_with("mods/") {
        let rest = &replaced[5..];
        if rest.contains('/') || rest.is_empty() {
            bail!("模组路径必须直接位于 mods 目录下");
        }
        (rest.to_string(), format!("mods/{rest}"))
    } else if replaced.contains('/') {
        bail!("模组路径必须直接位于 mods 目录下");
    } else {
        (replaced.clone(), format!("mods/{replaced}"))
    };
    if matches!(within_mods.as_str(), "." | "..") {
        bail!("模组相对路径无效");
    }
    Ok(canonical)
}

fn find_selected_mod<'a>(
    mods: &'a [InstalledMod],
    relative_path: Option<&str>,
) -> Result<(Vec<&'a InstalledMod>, Option<String>)> {
    let Some(relative_path) = relative_path else {
        return Ok((mods.iter().collect(), None));
    };
    let normalized = normalize_relative_path(relative_path)?;
    if let Some(found) = mods
        .iter()
        .find(|installed| installed.relative_path.eq_ignore_ascii_case(&normalized))
    {
        return Ok((vec![found], Some(found.relative_path.clone())));
    }
    Ok((Vec::new(), Some(normalized)))
}

fn missing_mod_result(
    context: &ModUpdateContext,
    relative_path: &str,
    now: u64,
) -> ModUpdateResult {
    let file_name = relative_path
        .rsplit('/')
        .next()
        .unwrap_or(relative_path)
        .to_string();
    let identity = ModIdentity {
        relative_path: relative_path.to_string(),
        file_name: file_name.clone(),
        enabled: false,
        size: 0,
        sha1: None,
        sha256: None,
        mod_id: None,
        project_id: None,
        version_id: None,
        version_number: None,
        project_name: None,
        authors: Vec::new(),
        description: None,
        published_at: None,
        icon_url: None,
        local_icon: None,
        game_versions: Vec::new(),
        loaders: Vec::new(),
        environment: None,
        minecraft_dependency: None,
        loader_dependency: None,
        installation_source: ModInstallationSource::Unknown,
        owner: None,
        managed: false,
        modified: false,
        identification_source: ModIdentificationSource::LocalOnly,
        identification_error: Some("模组文件不存在".to_string()),
        parse_error: None,
        warning: None,
    };
    ModUpdateResult {
        relative_path: relative_path.to_string(),
        file_name,
        enabled: false,
        identity,
        project_id: None,
        current_version_id: None,
        current_version_number: None,
        recommended_version_id: None,
        recommended_version_number: None,
        latest_compatible_version: None,
        recommended_version: None,
        current_version: None,
        release_type: ModrinthVersionType::Unknown,
        published_at: None,
        changelog: None,
        download_size: None,
        status: ModUpdateStatus::Missing,
        reason: format!(
            "实例「{}」的 mods 目录中不存在该模组文件",
            context.instance_id
        ),
        checked_at: now,
        from_cache: false,
        stale: false,
        compatibility_status: None,
        confidence: None,
        recommendation_reason: None,
        requires_confirmation: false,
        installable: false,
        required_dependencies: Vec::new(),
        optional_dependencies: Vec::new(),
        satisfied_dependencies: Vec::new(),
        conflicts: Vec::new(),
        missing_dependencies: Vec::new(),
        replacements: Vec::new(),
        affected_installed_mods: Vec::new(),
        alternative_versions: Vec::new(),
        blocking_issues: Vec::new(),
        warnings: Vec::new(),
        metadata_conflicts: Vec::new(),
        plan_token: None,
        compatibility_preview: None,
    }
}

fn prepare_mods(engine: &mut Engine<'_>, mods: &[&InstalledMod]) -> Result<Vec<PreparedMod>> {
    let mut prepared = Vec::with_capacity(mods.len());
    let mut hashes_to_resolve = BTreeSet::new();
    for installed in mods {
        engine.check_cancelled()?;
        let (local_project, local_version) = local_modrinth_ids(&installed.source);
        let has_installed_project = local_project.is_some();
        let needs_hash = local_project.is_none() || local_version.is_none();
        let mut sha1 = None;
        let mut hash_error = None;
        if needs_hash {
            let path = engine.context.game_root.join(&installed.relative_path);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if metadata.is_file() && !is_link_or_reparse(&metadata) => {
                    match http::sha1_file_with_cancel(&path, engine.cancel) {
                        Ok(hash) => {
                            hashes_to_resolve.insert(hash.clone());
                            sha1 = Some(hash);
                        }
                        Err(error) if is_cancelled_error(&error) => return Err(error),
                        Err(error) => {
                            let message = format!("计算模组文件 SHA-1 失败：{error:#}");
                            engine.warn(format!("{}：{message}", installed.file_name));
                            hash_error = Some(message);
                        }
                    }
                }
                Ok(_) => {
                    hash_error = Some("模组路径已不是普通文件".to_string());
                }
                Err(error) => {
                    hash_error = Some(format!("无法检查模组文件：{error}"));
                }
            }
        }
        let hash_from_cache = sha1.is_none() && hash_error.is_none();
        prepared.push(PreparedMod {
            installed: (*installed).clone(),
            sha1,
            project_id: local_project,
            version_id: local_version,
            identification_source: if has_installed_project {
                ModIdentificationSource::InstalledMetadata
            } else {
                ModIdentificationSource::LocalOnly
            },
            hash_error,
            hash_network_error: None,
            hash_stale: false,
            hash_from_cache,
        });
    }

    let resolution = engine.resolve_hashes(&hashes_to_resolve)?;
    for item in &mut prepared {
        let Some(hash) = item.sha1.as_deref() else {
            continue;
        };
        let hash = hash.to_ascii_lowercase();
        let from_cache = resolution.from_cache.contains(&hash);
        item.hash_from_cache = from_cache;
        if resolution.stale.contains(&hash) {
            item.hash_stale = true;
        }
        if let Some(error) = resolution.errors.get(&hash) {
            item.hash_network_error = Some(error.clone());
        }
        if let Some(target) = resolution.matches.get(&hash) {
            let compatible_project = item
                .project_id
                .as_deref()
                .is_none_or(|project| project.eq_ignore_ascii_case(&target.project_id));
            if compatible_project {
                if item.project_id.is_none() {
                    item.project_id = Some(target.project_id.clone());
                }
                if item.version_id.is_none() {
                    item.version_id = Some(target.version_id.clone());
                }
                if item.identification_source == ModIdentificationSource::LocalOnly {
                    item.identification_source = if from_cache {
                        ModIdentificationSource::Cache
                    } else {
                        ModIdentificationSource::ModrinthHash
                    };
                }
            }
        } else if item.hash_network_error.is_none()
            && item.project_id.is_none()
            && item.hash_error.is_none()
        {
            item.hash_error =
                Some("未能在 Modrinth 找到匹配的文件摘要，保留本地模组元数据".to_string());
        }
    }
    Ok(prepared)
}

fn resolve_identity(
    engine: &mut Engine<'_>,
    prepared: &PreparedMod,
    load_version_list: bool,
) -> Result<ResolvedIdentity> {
    engine.check_cancelled()?;
    let mut from_cache = prepared.hash_from_cache;
    let mut stale = prepared.hash_stale;
    let mut network_failure = prepared.hash_network_error.clone();
    let mut identification_errors = Vec::new();
    if let Some(error) = &prepared.hash_error {
        identification_errors.push(error.clone());
    }
    if let Some(error) = &prepared.hash_network_error {
        identification_errors.push(error.clone());
    }
    let mut warnings = Vec::new();
    let mut project = None;
    let mut versions = None;
    let mut version_detail = None;

    if let Some(project_id) = prepared.project_id.as_deref() {
        match engine.fetch_project(project_id) {
            Ok(fetched) => {
                from_cache &= fetched.from_cache;
                stale |= fetched.stale;
                if let Some(warning) = fetched.warning {
                    warnings.push(warning);
                }
                project = Some(fetched.value);
            }
            Err(error) if is_cancelled_error(&error) => return Err(error),
            Err(error) => {
                let message = format!("识别项目 {project_id} 失败：{error:#}");
                engine.warn(message.clone());
                identification_errors.push(message.clone());
                stale = true;
                network_failure.get_or_insert(message);
            }
        }

        let client_unsupported = project
            .as_ref()
            .is_some_and(|cached| cached.project.client_side == ModrinthSide::Unsupported);
        if load_version_list && !client_unsupported && engine.context.environment.loader.is_some() {
            match engine.fetch_versions(project_id) {
                Ok(fetched) => {
                    from_cache &= fetched.from_cache;
                    stale |= fetched.stale;
                    if let Some(warning) = fetched.warning {
                        warnings.push(warning);
                    }
                    versions = Some(fetched.value.versions);
                }
                Err(error) if is_cancelled_error(&error) => return Err(error),
                Err(error) => {
                    let message = format!("检查项目 {project_id} 的版本列表失败：{error:#}");
                    engine.warn(message.clone());
                    identification_errors.push(message.clone());
                    stale = true;
                    network_failure.get_or_insert(message);
                }
            }
        }

        if let Some(version_id) = prepared.version_id.as_deref() {
            let already_loaded = versions.as_ref().and_then(|versions| {
                versions
                    .iter()
                    .find(|version| version.id.eq_ignore_ascii_case(version_id))
                    .cloned()
            });
            version_detail = already_loaded;
            let need_detail = version_detail.is_none();
            if need_detail {
                match engine.fetch_version_detail(project_id, version_id) {
                    Ok(fetched) => {
                        from_cache &= fetched.from_cache;
                        stale |= fetched.stale;
                        if let Some(warning) = fetched.warning {
                            warnings.push(warning);
                        }
                        version_detail = Some(fetched.value.version);
                    }
                    Err(error) if is_cancelled_error(&error) => return Err(error),
                    Err(error) => {
                        let message = format!("读取当前版本 {version_id} 详情失败：{error:#}");
                        engine.warn(message.clone());
                        identification_errors.push(message.clone());
                        stale = true;
                        network_failure.get_or_insert(message);
                    }
                }
            } else if version_detail.is_none() && versions.is_some() {
                let message =
                    format!("当前版本 {version_id} 不在项目 {project_id} 返回的版本列表中");
                identification_errors.push(message);
            }
        }
    }

    if project.is_none()
        && prepared.version_id.is_none()
        && prepared.project_id.is_none()
        && identification_errors.is_empty()
    {
        identification_errors.push("未识别出 Modrinth 项目，保留本地模组元数据".to_string());
    }
    let identification_error = if identification_errors.is_empty() {
        None
    } else {
        Some(identification_errors.join("；"))
    };
    let identity = build_identity(
        &prepared.installed,
        prepared.sha1.clone(),
        prepared.project_id.clone(),
        prepared.version_id.clone(),
        prepared.identification_source,
        project.as_ref(),
        version_detail.as_ref(),
        identification_error,
    );
    Ok(ResolvedIdentity {
        identity,
        project,
        versions,
        current_version: version_detail,
        from_cache,
        stale,
        network_failure,
        warnings,
    })
}

pub fn identify_instance_mods(
    context: &ModUpdateContext,
    client: &ModrinthClient,
    refresh: bool,
    cancel: &CancelToken,
    progress: impl FnMut(ModUpdateProgress),
) -> Result<ModIdentificationReport> {
    identify_instance_mods_at(context, client, refresh, cancel, unix_seconds(), progress)
}

fn identify_instance_mods_at(
    context: &ModUpdateContext,
    client: &ModrinthClient,
    refresh: bool,
    cancel: &CancelToken,
    now: u64,
    mut progress: impl FnMut(ModUpdateProgress),
) -> Result<ModIdentificationReport> {
    let context = ModUpdateContext {
        environment: context.environment.normalized(),
        ..context.clone()
    };
    cancel.check()?;
    progress(ModUpdateProgress::new("checking", 0, 1, "正在扫描实例模组"));
    let scan = scan_instance_mods(&context.game_root).context("扫描实例模组失败")?;
    progress(ModUpdateProgress::new(
        "checking",
        1,
        1,
        format!("已发现 {} 个模组", scan.mods.len()),
    ));
    cancel.check()?;
    let mut engine = Engine::new(&context, client, cancel, refresh, now);
    for warning in scan.warnings {
        engine.warn(warning);
    }
    let mod_refs = scan.mods.iter().collect::<Vec<_>>();
    let total = mod_refs.len() as u64;
    let prepared = prepare_mods(&mut engine, &mod_refs)?;
    let mut identities = Vec::with_capacity(prepared.len());
    let mut from_cache = true;
    let mut stale = false;
    for (index, prepared_mod) in prepared.iter().enumerate() {
        cancel.check()?;
        let resolved = resolve_identity(&mut engine, prepared_mod, false)?;
        for warning in resolved.warnings {
            engine.warn(warning);
        }
        from_cache &= resolved.from_cache;
        stale |= resolved.stale;
        identities.push(resolved.identity);
        progress(ModUpdateProgress::new(
            "checking",
            index as u64 + 1,
            total.max(1),
            format!("已识别 {} / {}", index + 1, prepared.len()),
        ));
    }
    engine.save_cache();
    let warnings = engine.warnings;
    Ok(ModIdentificationReport {
        instance_id: context.instance_id,
        checked_at: now,
        from_cache,
        stale,
        warnings,
        mods: identities,
    })
}

pub fn check_mod_updates(
    context: &ModUpdateContext,
    client: &ModrinthClient,
    options: &ModUpdateOptions,
    cancel: &CancelToken,
    progress: impl FnMut(ModUpdateProgress),
) -> Result<ModUpdateCheckReport> {
    check_mod_updates_at(context, client, options, cancel, unix_seconds(), progress)
}

fn runtime_environment_for(context: &ModUpdateContext) -> ModRuntimeEnvironment {
    if let Some(environment) = &context.runtime_environment {
        return environment.clone();
    }
    let loader = context
        .environment
        .loader
        .as_deref()
        .and_then(|loader| match loader.to_ascii_lowercase().as_str() {
            "fabric" => Some(LoaderKind::Fabric),
            "quilt" => Some(LoaderKind::Quilt),
            "forge" => Some(LoaderKind::Forge),
            "neoforge" => Some(LoaderKind::NeoForge),
            _ => None,
        })
        .map(|kind| LoaderRef {
            kind,
            version: String::new(),
        });
    ModRuntimeEnvironment::new(
        context.instance_id.clone(),
        Some(context.environment.game_version.clone()),
        loader,
    )
    .with_side(RuntimeSide::Client)
}

fn add_project_mapping(
    context: &mut ModCompatibilityContext,
    mod_id: &str,
    project_id: &str,
    version_id: Option<&str>,
    source: ModrinthMappingSource,
) {
    let mod_id = mod_id.trim();
    let project_id = project_id.trim();
    if mod_id.is_empty() || project_id.is_empty() || !is_lookup_id(project_id) {
        return;
    }
    let version_id = version_id
        .map(str::trim)
        .filter(|version| !version.is_empty() && is_lookup_id(version));
    if context.trusted_project_mappings.iter().any(|existing| {
        existing.mod_id.eq_ignore_ascii_case(mod_id)
            && existing.project_id.eq_ignore_ascii_case(project_id)
    }) {
        return;
    }
    context
        .trusted_project_mappings
        .push(ModrinthProjectMapping {
            mod_id: mod_id.to_string(),
            project_id: project_id.to_string(),
            version_id: version_id.map(str::to_string),
            source,
        });
}

fn add_installed_mappings(
    context: &mut ModCompatibilityContext,
    installed: &InstalledMod,
    project_id: &str,
    version_id: Option<&str>,
    source: ModrinthMappingSource,
) {
    for mod_id in std::iter::once(&installed.mod_id).chain(installed.mod_ids.iter()) {
        add_project_mapping(context, mod_id, project_id, version_id, source);
    }
}

fn add_official_metadata(
    context: &mut ModCompatibilityContext,
    mod_id: &str,
    version: &ModrinthVersion,
) {
    let mod_id = mod_id.trim();
    if mod_id.is_empty() {
        return;
    }
    let metadata = ModrinthOfficialMetadata::from_modrinth_version(mod_id, version);
    if context.official_metadata.iter().any(|existing| {
        existing
            .provider_mod_id
            .eq_ignore_ascii_case(&metadata.provider_mod_id)
            && existing.version_id == metadata.version_id
    }) {
        return;
    }
    context.official_metadata.push(metadata);
}

fn fallback_stale_result(previous: CachedUpdateResult) -> ModUpdateResult {
    let mut result = previous.result;
    result.from_cache = true;
    result.stale = true;
    result.checked_at = previous.checked_at;
    result
}

fn check_mod_updates_at(
    context: &ModUpdateContext,
    client: &ModrinthClient,
    options: &ModUpdateOptions,
    cancel: &CancelToken,
    now: u64,
    mut progress: impl FnMut(ModUpdateProgress),
) -> Result<ModUpdateCheckReport> {
    let context = ModUpdateContext {
        environment: context.environment.normalized(),
        ..context.clone()
    };
    if context.environment.game_version.trim().is_empty() {
        bail!("实例缺少 Minecraft 版本，无法检查模组更新");
    }
    cancel.check()?;
    progress(ModUpdateProgress::new("checking", 0, 1, "正在扫描实例模组"));
    let scan = scan_instance_mods(&context.game_root).context("扫描实例模组失败")?;
    progress(ModUpdateProgress::new(
        "checking",
        1,
        1,
        format!("已发现 {} 个模组", scan.mods.len()),
    ));
    cancel.check()?;
    let mut engine = Engine::new(&context, client, cancel, options.refresh, now);
    for warning in scan.warnings {
        engine.warn(warning);
    }
    let (selected, missing_path) = find_selected_mod(&scan.mods, options.relative_path.as_deref())?;
    let policy = normalized_policy(options.include_beta, options.include_alpha);
    let mut slots: Vec<Option<ModUpdateResult>> = vec![None; selected.len()];
    let mut previous_results = BTreeMap::new();
    let mut eligible_indices = Vec::new();
    let mut eligible_mods = Vec::new();
    let mut compatibility_context = context.compatibility_context.clone();
    for installed in &scan.mods {
        let (project_id, version_id) = local_modrinth_ids(&installed.source);
        if let Some(project_id) = project_id {
            add_installed_mappings(
                &mut compatibility_context,
                installed,
                &project_id,
                version_id.as_deref(),
                ModrinthMappingSource::ModrinthOwnership,
            );
        }
    }

    for (index, installed) in selected.iter().enumerate() {
        cancel.check()?;
        let fingerprint = update_fingerprint(
            &context,
            installed,
            &scan.mods,
            options.include_beta,
            options.include_alpha,
        );
        if !installed.enabled {
            let identity = local_identity(installed);
            slots[index] = Some(simple_update_result(
                installed,
                identity,
                ModUpdateStatus::Disabled,
                "模组当前已禁用；启用后再检查更新",
                now,
                false,
                false,
            ));
            progress(ModUpdateProgress::new(
                "checking",
                index as u64 + 1,
                selected.len().max(1) as u64,
                format!("已检查 {} / {}", index + 1, selected.len()),
            ));
            continue;
        }
        if is_unmanaged_mod(installed) {
            let identity = local_identity(installed);
            let reason = match &installed.source {
                ModSource::Pack { owner } => {
                    format!("该模组由整合包托管（{owner}），不提供单独更新候选")
                }
                ModSource::Server => "该模组由服务器同步托管，不提供单独更新候选".to_string(),
                _ if installed.modified => {
                    "托管模组文件已被修改，不能安全确定可替换版本".to_string()
                }
                _ => "无法验证模组的托管来源，不提供更新候选".to_string(),
            };
            slots[index] = Some(simple_update_result(
                installed,
                identity,
                ModUpdateStatus::Unmanaged,
                reason,
                now,
                false,
                false,
            ));
            progress(ModUpdateProgress::new(
                "checking",
                index as u64 + 1,
                selected.len().max(1) as u64,
                format!("已检查 {} / {}", index + 1, selected.len()),
            ));
            continue;
        }
        if let Some(cached) = engine.cached_result(&installed.relative_path, &fingerprint) {
            if let Some(project_id) = cached.result.identity.project_id.as_deref() {
                add_installed_mappings(
                    &mut compatibility_context,
                    installed,
                    project_id,
                    cached.result.identity.version_id.as_deref(),
                    ModrinthMappingSource::OfficialMetadata,
                );
            }
            if !options.refresh && is_fresh(cached.checked_at, now, MOD_UPDATES_RESULT_TTL_SECONDS)
            {
                let mut result = cached.result;
                result.from_cache = true;
                result.stale = false;
                slots[index] = Some(result);
                progress(ModUpdateProgress::new(
                    "checking",
                    index as u64 + 1,
                    selected.len().max(1) as u64,
                    format!("已检查 {} / {}", index + 1, selected.len()),
                ));
                continue;
            }
            previous_results.insert(installed.relative_path.to_ascii_lowercase(), cached);
        }
        eligible_indices.push(index);
        eligible_mods.push(*installed);
    }

    let prepared = prepare_mods(&mut engine, &eligible_mods)?;
    for prepared_mod in &prepared {
        if let Some(project_id) = prepared_mod.project_id.as_deref() {
            add_installed_mappings(
                &mut compatibility_context,
                &prepared_mod.installed,
                project_id,
                prepared_mod.version_id.as_deref(),
                ModrinthMappingSource::OfficialMetadata,
            );
        }
    }
    let mut resolved_identities = Vec::with_capacity(prepared.len());
    for prepared_mod in &prepared {
        cancel.check()?;
        let resolved = resolve_identity(&mut engine, prepared_mod, true)?;
        for warning in &resolved.warnings {
            engine.warn(warning.clone());
        }
        resolved_identities.push(resolved);
    }
    for (prepared_mod, resolved) in prepared.iter().zip(resolved_identities.iter()) {
        let project_id = resolved
            .identity
            .project_id
            .as_deref()
            .or(prepared_mod.project_id.as_deref());
        let Some(project_id) = project_id else {
            continue;
        };
        let version_id = resolved
            .identity
            .version_id
            .as_deref()
            .or(prepared_mod.version_id.as_deref());
        add_installed_mappings(
            &mut compatibility_context,
            &prepared_mod.installed,
            project_id,
            version_id,
            ModrinthMappingSource::OfficialMetadata,
        );
        let current_version = resolved
            .current_version
            .as_ref()
            .filter(|version| version.project_id.eq_ignore_ascii_case(project_id))
            .or_else(|| {
                version_id.and_then(|version_id| {
                    resolved.versions.as_ref().and_then(|versions| {
                        versions
                            .iter()
                            .find(|version| version.id.eq_ignore_ascii_case(version_id))
                    })
                })
            });
        if let Some(current_version) = current_version {
            for mod_id in std::iter::once(&prepared_mod.installed.mod_id)
                .chain(prepared_mod.installed.mod_ids.iter())
            {
                add_official_metadata(&mut compatibility_context, mod_id, current_version);
            }
        }
    }

    for (prepared_index, (prepared_mod, resolved)) in
        prepared.iter().zip(resolved_identities).enumerate()
    {
        cancel.check()?;
        let selected_index = eligible_indices[prepared_index];
        let installed = prepared_mod.installed.clone();
        let fingerprint = update_fingerprint(
            &context,
            &installed,
            &scan.mods,
            options.include_beta,
            options.include_alpha,
        );
        let ResolvedIdentity {
            identity,
            project,
            versions,
            current_version,
            from_cache,
            stale,
            network_failure,
            warnings: _,
        } = resolved;
        if stale
            && let Some(previous) = previous_results
                .get(&installed.relative_path.to_ascii_lowercase())
                .cloned()
        {
            slots[selected_index] = Some(fallback_stale_result(previous));
            progress(ModUpdateProgress::new(
                "checking",
                selected_index as u64 + 1,
                selected.len().max(1) as u64,
                format!(
                    "网络检查失败，已保留 {} 的上次有效结果",
                    installed.file_name
                ),
            ));
            continue;
        }

        let project_unsupported = project
            .as_ref()
            .is_some_and(|cached| cached.project.client_side == ModrinthSide::Unsupported);
        let project_ref = project.as_ref().map(|cached| &cached.project);
        let result = if project_unsupported || context.environment.loader.is_none() {
            let mut result = evaluate_update_candidate(
                &installed,
                identity,
                project_ref,
                versions.as_deref().unwrap_or(&[]),
                &context.environment,
                None,
                None,
                now,
                from_cache,
                stale,
            );
            result.stale |= stale;
            result
        } else if versions.is_none() {
            let reason = network_failure
                .or_else(|| identity.identification_error.clone())
                .unwrap_or_else(|| "无法获取 Modrinth 版本信息，且没有可用的缓存数据".to_string());
            simple_update_result(
                &installed,
                identity,
                ModUpdateStatus::Unknown,
                reason,
                now,
                from_cache,
                true,
            )
        } else {
            let mut recommendation_versions = versions.unwrap_or_default();
            if let Some(current_version) = current_version
                && !recommendation_versions
                    .iter()
                    .any(|version| version.id.eq_ignore_ascii_case(&current_version.id))
            {
                recommendation_versions.push(current_version);
            }
            let project_id = identity
                .project_id
                .clone()
                .or_else(|| project_ref.map(|project| project.id.clone()))
                .or_else(|| prepared_mod.project_id.clone());
            let Some(project_id) = project_id else {
                let reason = identity
                    .identification_error
                    .clone()
                    .unwrap_or_else(|| "无法识别该模组的 Modrinth 项目".to_string());
                let mut result = simple_update_result(
                    &installed,
                    identity,
                    ModUpdateStatus::Unknown,
                    reason,
                    now,
                    from_cache,
                    true,
                );
                result.stale |= stale;
                slots[selected_index] = Some(result);
                progress(ModUpdateProgress::new(
                    "checking",
                    selected_index as u64 + 1,
                    selected.len().max(1) as u64,
                    format!("已检查 {} / {}", prepared_index + 1, prepared.len()),
                ));
                continue;
            };
            let mut request = ModRecommendationRequest::new(
                context.instance_id.clone(),
                context.game_root.clone(),
                context.cache_root.clone(),
                runtime_environment_for(&context),
                project_id,
            )
            .release_policy(policy)
            .compatibility_context(compatibility_context.clone())
            .refresh(options.refresh);
            if let Some(project) = project_ref {
                request =
                    request.prefetched_metadata(project.clone(), recommendation_versions.clone());
            }
            match recommend_mod_versions(&request, client, cancel, |_| {}) {
                Ok(report) => {
                    for warning in &report.warnings {
                        engine.warn(warning.clone());
                    }
                    let report_stale = report.stale;
                    let effective_from_cache = from_cache && report.from_cache;
                    let mut result = evaluate_update_candidate(
                        &installed,
                        identity,
                        project_ref,
                        &recommendation_versions,
                        &context.environment,
                        Some(&report),
                        None,
                        now,
                        effective_from_cache,
                        stale || report_stale,
                    );
                    if report_stale {
                        if let Some(previous) = previous_results
                            .get(&installed.relative_path.to_ascii_lowercase())
                            .cloned()
                        {
                            result = fallback_stale_result(previous);
                        } else {
                            result.stale = true;
                        }
                    }
                    result
                }
                Err(error) if is_cancelled_error(&error) => return Err(error),
                Err(error) => {
                    let message = format!("实例级兼容性分析失败：{error:#}");
                    engine.warn(message.clone());
                    if let Some(previous) = previous_results
                        .get(&installed.relative_path.to_ascii_lowercase())
                        .cloned()
                    {
                        fallback_stale_result(previous)
                    } else {
                        simple_update_result(
                            &installed,
                            identity,
                            ModUpdateStatus::Unknown,
                            message,
                            now,
                            from_cache,
                            true,
                        )
                    }
                }
            }
        };
        if !result.stale {
            engine.store_result(&installed.relative_path, fingerprint, &result);
        }
        slots[selected_index] = Some(result);
        progress(ModUpdateProgress::new(
            "checking",
            selected_index as u64 + 1,
            selected.len().max(1) as u64,
            format!("已检查 {} / {}", prepared_index + 1, prepared.len()),
        ));
    }

    let mut results = slots.into_iter().flatten().collect::<Vec<_>>();
    if let Some(missing_path) = missing_path
        && selected.is_empty()
    {
        results.push(missing_mod_result(&context, &missing_path, now));
    }
    cancel.check()?;
    let candidates = results
        .iter()
        .filter_map(candidate_from_result)
        .collect::<Vec<_>>();
    engine.save_cache();
    let from_cache = !results.is_empty() && results.iter().all(|result| result.from_cache);
    let stale = results.iter().any(|result| result.stale);
    Ok(ModUpdateCheckReport {
        instance_id: context.instance_id.clone(),
        game_version: context.environment.game_version.clone(),
        loader: context.environment.loader_name().to_string(),
        checked_at: now,
        include_beta: policy.beta,
        include_alpha: policy.alpha,
        from_cache,
        stale,
        warnings: engine.warnings,
        results,
        candidates,
    })
}

pub fn list_compatible_mod_versions(
    context: &ModUpdateContext,
    client: &ModrinthClient,
    relative_path: &str,
    options: &CompatibleVersionsOptions,
    cancel: &CancelToken,
    progress: impl FnMut(ModUpdateProgress),
) -> Result<CompatibleModVersionsReport> {
    list_compatible_mod_versions_at(
        context,
        client,
        relative_path,
        options,
        cancel,
        unix_seconds(),
        progress,
    )
}

fn list_compatible_mod_versions_at(
    context: &ModUpdateContext,
    client: &ModrinthClient,
    relative_path: &str,
    options: &CompatibleVersionsOptions,
    cancel: &CancelToken,
    now: u64,
    mut progress: impl FnMut(ModUpdateProgress),
) -> Result<CompatibleModVersionsReport> {
    let context = ModUpdateContext {
        environment: context.environment.normalized(),
        ..context.clone()
    };
    if context.environment.game_version.trim().is_empty() {
        bail!("实例缺少 Minecraft 版本，无法查询兼容版本");
    }
    cancel.check()?;
    progress(ModUpdateProgress::new("checking", 0, 1, "正在定位模组文件"));
    let scan = scan_instance_mods(&context.game_root).context("扫描实例模组失败")?;
    let normalized = normalize_relative_path(relative_path)?;
    let Some(installed) = scan
        .mods
        .iter()
        .find(|installed| installed.relative_path.eq_ignore_ascii_case(&normalized))
    else {
        bail!("模组文件不存在：{normalized}");
    };
    progress(ModUpdateProgress::new(
        "checking",
        1,
        1,
        format!("已定位模组 {}", installed.file_name),
    ));
    cancel.check()?;
    let mut engine = Engine::new(&context, client, cancel, options.refresh, now);
    for warning in scan.warnings {
        engine.warn(warning);
    }
    let prepared = prepare_mods(&mut engine, &[installed])?;
    let prepared = prepared.first().context("准备模组信息失败")?;
    let resolved = resolve_identity(&mut engine, prepared, true)?;
    for warning in &resolved.warnings {
        engine.warn(warning.clone());
    }
    let ResolvedIdentity {
        identity,
        project,
        versions,
        current_version,
        from_cache,
        stale,
        network_failure,
        ..
    } = resolved;
    let project_id = identity
        .project_id
        .clone()
        .context("无法识别该模组的 Modrinth 项目")?;
    let project_unsupported = project
        .as_ref()
        .is_some_and(|cached| cached.project.client_side == ModrinthSide::Unsupported);
    if versions.is_none() && !project_unsupported && context.environment.loader.is_some() {
        bail!(
            "读取兼容版本失败：{}",
            network_failure.unwrap_or_else(|| "没有可用的版本数据".to_string())
        );
    }
    let mut compatibility_context = context.compatibility_context.clone();
    for installed_mod in &scan.mods {
        let (project, version) = local_modrinth_ids(&installed_mod.source);
        if let Some(project) = project {
            add_installed_mappings(
                &mut compatibility_context,
                installed_mod,
                &project,
                version.as_deref(),
                ModrinthMappingSource::ModrinthOwnership,
            );
        }
    }
    add_installed_mappings(
        &mut compatibility_context,
        installed,
        &project_id,
        identity.version_id.as_deref(),
        ModrinthMappingSource::OfficialMetadata,
    );
    let current_version = current_version.or_else(|| {
        identity.version_id.as_deref().and_then(|version_id| {
            versions.as_ref().and_then(|versions| {
                versions
                    .iter()
                    .find(|version| version.id.eq_ignore_ascii_case(version_id))
                    .cloned()
            })
        })
    });
    if let Some(current_version) = current_version.as_ref() {
        for mod_id in std::iter::once(&installed.mod_id).chain(installed.mod_ids.iter()) {
            add_official_metadata(&mut compatibility_context, mod_id, current_version);
        }
    }
    let policy = normalized_policy(options.include_beta, options.include_alpha);
    let current_id = identity.version_id.clone();
    let mut recommendation_versions = versions.clone().unwrap_or_default();
    if let Some(current_version) = current_version
        && !recommendation_versions
            .iter()
            .any(|version| version.id.eq_ignore_ascii_case(&current_version.id))
    {
        recommendation_versions.push(current_version);
    }
    let mut request = ModRecommendationRequest::new(
        context.instance_id.clone(),
        context.game_root.clone(),
        context.cache_root.clone(),
        runtime_environment_for(&context),
        project_id.clone(),
    )
    .release_policy(policy)
    .compatibility_context(compatibility_context)
    .refresh(options.refresh)
    .limits(20, 6, 32);
    if let Some(project) = project.as_ref() {
        request =
            request.prefetched_metadata(project.project.clone(), recommendation_versions.clone());
    }
    let report =
        recommend_mod_versions(&request, client, cancel, |_| {}).context("分析模组兼容版本失败")?;
    for warning in &report.warnings {
        engine.warn(warning.clone());
    }
    if context.environment.loader.is_none() {
        engine.warn("当前实例未安装受支持的模组加载器，因此没有兼容的模组版本");
    } else if project_unsupported {
        engine.warn("Modrinth 项目标记为不支持客户端");
    } else if report.candidates.is_empty() {
        engine.warn(format!(
            "没有同时支持 Minecraft {} 与 {} 的可用版本",
            context.environment.game_version,
            context.environment.loader_name()
        ));
    }
    let mut items = report
        .candidates
        .iter()
        .filter_map(|recommendation| {
            let is_current = current_id
                .as_deref()
                .is_some_and(|current| current.eq_ignore_ascii_case(&recommendation.version_id));
            if matches!(
                recommendation.compatibility_status,
                RecommendationCompatibilityStatus::Incompatible
                    | RecommendationCompatibilityStatus::Unavailable
            ) && !is_current
            {
                return None;
            }
            let version = recommendation_versions
                .iter()
                .find(|version| version.id.eq_ignore_ascii_case(&recommendation.version_id))?;
            Some((version, recommendation))
        })
        .collect::<Vec<_>>();
    items.sort_by(|left, right| history_version_order(left.0, right.0));
    let recommended_id = report.recommended_version_id.clone().filter(|recommended| {
        items
            .iter()
            .any(|(version, _)| version.id.eq_ignore_ascii_case(recommended))
    });
    let versions = items
        .into_iter()
        .map(|(version, recommendation)| {
            summary_with_recommendation(
                version,
                current_id.as_deref(),
                recommended_id.as_deref(),
                Some(recommendation),
            )
        })
        .collect::<Vec<_>>();
    cancel.check()?;
    engine.save_cache();
    Ok(CompatibleModVersionsReport {
        instance_id: context.instance_id.clone(),
        relative_path: installed.relative_path.clone(),
        project_id,
        game_version: context.environment.game_version.clone(),
        loader: context.environment.loader_name().to_string(),
        checked_at: now,
        from_cache: from_cache && report.from_cache,
        stale: stale || report.stale,
        warnings: engine.warnings,
        current_version_id: current_id,
        recommended_version_id: recommended_id,
        versions,
    })
}

fn update_fingerprint(
    context: &ModUpdateContext,
    installed: &InstalledMod,
    all_mods: &[InstalledMod],
    include_beta: bool,
    include_alpha: bool,
) -> UpdateFingerprint {
    UpdateFingerprint {
        relative_path: installed.relative_path.clone(),
        sha256: installed.sha256.clone(),
        size: installed.size,
        enabled: installed.enabled,
        source: source_fingerprint(&installed.source),
        managed: installed.managed,
        modified: installed.modified,
        game_version: context.environment.game_version.clone(),
        loader: context.environment.loader.clone(),
        include_beta,
        include_alpha,
        runtime_environment: context.runtime_environment.clone(),
        instance_digest: instance_mods_digest(all_mods),
    }
}

fn instance_mods_digest(mods: &[InstalledMod]) -> String {
    let mut entries = mods
        .iter()
        .map(|installed| {
            format!(
                "{}|{}|{}|{}|{}|{}",
                installed.relative_path.to_ascii_lowercase(),
                installed.sha256,
                installed.enabled,
                source_fingerprint(&installed.source),
                installed.managed,
                installed.modified
            )
        })
        .collect::<Vec<_>>();
    entries.sort();
    let mut hasher = Sha256::new();
    for entry in entries {
        hasher.update((entry.len() as u64).to_le_bytes());
        hasher.update(entry.as_bytes());
    }
    hex::encode(hasher.finalize())
}

fn local_identity(installed: &InstalledMod) -> ModIdentity {
    let (project_id, version_id) = local_modrinth_ids(&installed.source);
    let identification_source = if project_id.is_some() {
        ModIdentificationSource::InstalledMetadata
    } else {
        ModIdentificationSource::LocalOnly
    };
    build_identity(
        installed,
        None,
        project_id,
        version_id,
        identification_source,
        None,
        None,
        None,
    )
}

fn history_version_order(left: &ModrinthVersion, right: &ModrinthVersion) -> Ordering {
    match compare_versions(left, right) {
        VersionOrder::Newer => Ordering::Less,
        VersionOrder::Older => Ordering::Greater,
        VersionOrder::Same => left.id.cmp(&right.id),
        VersionOrder::Unknown => {
            let left_time = parse_rfc3339_seconds(&left.date_published);
            let right_time = parse_rfc3339_seconds(&right.date_published);
            let time_order = match (left_time, right_time) {
                (Some(left), Some(right)) => Some(right.cmp(&left)),
                (Some(_), None) => Some(Ordering::Less),
                (None, Some(_)) => Some(Ordering::Greater),
                (None, None) => None,
            };
            if let Some(order) = time_order
                && order != Ordering::Equal
            {
                return order;
            }
            let left_version = parse_semantic_version(&left.version_number);
            let right_version = parse_semantic_version(&right.version_number);
            if let (Some(left), Some(right)) = (left_version, right_version) {
                let order = compare_parsed_versions(&right, &left);
                if order != Ordering::Equal {
                    return order;
                }
            }
            left.id.cmp(&right.id)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ownership::{FileProtection, ManagedFileRecord, ManagedFileStore};
    use reqwest::blocking::Client;
    use serde_json::{Value, json};
    use sha1::Sha1;
    use sha2::Sha512;
    use std::io::{Cursor, Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    #[derive(Clone, Debug)]
    struct RecordedRequest {
        method: String,
        target: String,
        path: String,
        host: String,
        body: Vec<u8>,
    }

    #[derive(Clone)]
    struct TestResponse {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        delay: Duration,
    }

    impl TestResponse {
        fn json(value: Value) -> Self {
            Self {
                status: 200,
                headers: vec![("Content-Type".to_string(), "application/json".to_string())],
                body: serde_json::to_vec(&value).unwrap(),
                delay: Duration::ZERO,
            }
        }

        fn empty(status: u16) -> Self {
            Self {
                status,
                headers: Vec::new(),
                body: Vec::new(),
                delay: Duration::ZERO,
            }
        }

        fn bytes(content_type: &str, body: Vec<u8>) -> Self {
            Self {
                status: 200,
                headers: vec![("Content-Type".to_string(), content_type.to_string())],
                body,
                delay: Duration::ZERO,
            }
        }

        fn rate_limited(seconds: &str) -> Self {
            Self {
                status: 429,
                headers: vec![("Retry-After".to_string(), seconds.to_string())],
                body: b"{\"error\":\"rate limited\"}".to_vec(),
                delay: Duration::ZERO,
            }
        }

        fn delayed(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }
    }

    type TestHandler = dyn Fn(&RecordedRequest) -> TestResponse + Send + Sync + 'static;

    struct ServerState {
        handler: Arc<TestHandler>,
        requests: Vec<RecordedRequest>,
        active: usize,
        max_active: usize,
    }

    struct TestServer {
        address: SocketAddr,
        state: Arc<Mutex<ServerState>>,
        shutdown: Arc<AtomicBool>,
        listener_thread: Option<thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn start<F>(handler: F) -> Self
        where
            F: Fn(&RecordedRequest) -> TestResponse + Send + Sync + 'static,
        {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            listener
                .set_nonblocking(true)
                .expect("set listener nonblocking");
            let address = listener.local_addr().expect("server address");
            let state = Arc::new(Mutex::new(ServerState {
                handler: Arc::new(handler),
                requests: Vec::new(),
                active: 0,
                max_active: 0,
            }));
            let shutdown = Arc::new(AtomicBool::new(false));
            let thread_state = Arc::clone(&state);
            let thread_shutdown = Arc::clone(&shutdown);
            let listener_thread = thread::spawn(move || {
                while !thread_shutdown.load(AtomicOrdering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let state = Arc::clone(&thread_state);
                            thread::spawn(move || handle_connection(stream, state));
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                address,
                state,
                shutdown,
                listener_thread: Some(listener_thread),
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}/v2", self.address)
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.state.lock().unwrap().requests.clone()
        }

        fn max_active(&self) -> usize {
            self.state.lock().unwrap().max_active
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.shutdown.store(true, AtomicOrdering::Release);
            if let Some(thread) = self.listener_thread.take() {
                let _ = thread.join();
            }
        }
    }

    fn handle_connection(mut stream: TcpStream, state: Arc<Mutex<ServerState>>) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_nodelay(true);
        let Some(request) = read_request(&mut stream) else {
            return;
        };
        let handler = {
            let mut state = state.lock().unwrap();
            state.active += 1;
            state.max_active = state.max_active.max(state.active);
            state.requests.push(request.clone());
            Arc::clone(&state.handler)
        };
        let response = handler(&request);
        if !response.delay.is_zero() {
            thread::sleep(response.delay);
        }
        {
            let mut state = state.lock().unwrap();
            state.active = state.active.saturating_sub(1);
        }
        write_response(&mut stream, response);
    }

    fn read_request(stream: &mut TcpStream) -> Option<RecordedRequest> {
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let mut raw = Vec::new();
        let mut buffer = [0_u8; 1024];
        let header_end = loop {
            if let Some(index) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
                break index + 4;
            }
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => return None,
                Ok(read) => raw.extend_from_slice(&buffer[..read]),
            }
            if raw.len() > 2 * 1024 * 1024 {
                return None;
            }
        };
        let header = String::from_utf8_lossy(&raw[..header_end]);
        let mut lines = header.lines();
        let request_line = lines.next()?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next()?.to_string();
        let target = parts.next()?.to_string();
        let path = target.split('?').next().unwrap_or("/").to_string();
        let mut host = String::new();
        let mut content_length = 0_usize;
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            if name.eq_ignore_ascii_case("host") {
                host = value.trim().to_string();
            } else if name.eq_ignore_ascii_case("content-length") {
                content_length = value.trim().parse::<usize>().unwrap_or(0);
            }
        }
        while raw.len() < header_end + content_length {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => raw.extend_from_slice(&buffer[..read]),
            }
        }
        let body_end = (header_end + content_length).min(raw.len());
        Some(RecordedRequest {
            method,
            target,
            path,
            host,
            body: raw[header_end..body_end].to_vec(),
        })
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
        for (name, value) in response.headers {
            header.push_str(&format!("{name}: {value}\r\n"));
        }
        header.push_str("\r\n");
        if stream.write_all(header.as_bytes()).is_ok() {
            let _ = stream.write_all(&response.body);
            let _ = stream.flush();
        }
    }

    fn mock_client(server: &TestServer, timeout: Duration, retries: u32) -> ModrinthClient {
        let client = Client::builder()
            .no_proxy()
            .timeout(timeout)
            .user_agent("mossbridge/test")
            .build()
            .expect("build test HTTP client");
        ModrinthClient::with_client(server.base_url(), client)
            .expect("create test Modrinth client")
            .with_retry_policy(retries, Duration::from_secs(2))
            .with_request_timeout(timeout)
    }

    #[derive(Default, Clone)]
    struct ApiFixture {
        projects: BTreeMap<String, Value>,
        members: BTreeMap<String, Value>,
        versions: BTreeMap<String, Vec<Value>>,
        hashes: BTreeMap<String, Value>,
        mod_ids: BTreeMap<String, String>,
        jar_overrides: BTreeMap<String, Value>,
    }

    impl ApiFixture {
        fn version_jar(&self, project_id: &str, version: &Value) -> Vec<u8> {
            let version_id = version
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or("version");
            let version_number = version
                .get("version_number")
                .and_then(Value::as_str)
                .unwrap_or("0.0.0");
            let mod_id = self
                .mod_ids
                .get(project_id)
                .map(String::as_str)
                .unwrap_or(project_id);
            let name = version
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or(mod_id);
            let minecraft = version
                .get("game_versions")
                .and_then(Value::as_array)
                .and_then(|values| values.first())
                .and_then(Value::as_str)
                .unwrap_or("1.21.1");
            let mut metadata = json!({
                "schemaVersion": 1,
                "id": mod_id,
                "version": version_number,
                "name": name,
                "description": format!("Mock candidate jar for {name}"),
                "authors": ["Mock Author"],
                "environment": "client",
                "depends": {"minecraft": minecraft, "fabricloader": ">=0.16"}
            });
            if let Some(Value::Object(overrides)) = self.jar_overrides.get(version_id)
                && let Some(target) = metadata.as_object_mut()
            {
                for (key, value) in overrides {
                    if value.is_null() {
                        target.remove(key);
                    } else {
                        target.insert(key.clone(), value.clone());
                    }
                }
            }
            let metadata = serde_json::to_vec(&metadata).unwrap();
            jar_bytes(&[("fabric.mod.json", &metadata)])
        }

        fn rewrite_version(&self, request: &RecordedRequest, mut version: Value) -> Value {
            let Some(project_id) = version
                .get("project_id")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                return version;
            };
            let Some(version_id) = version
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_string)
            else {
                return version;
            };
            let bytes = self.version_jar(&project_id, &version);
            let sha1 = hex::encode(Sha1::digest(&bytes));
            let sha512 = hex::encode(Sha512::digest(&bytes));
            let host = if request.host.trim().is_empty() {
                "127.0.0.1"
            } else {
                request.host.as_str()
            };
            let filename = version
                .get("files")
                .and_then(Value::as_array)
                .and_then(|files| files.first())
                .and_then(|file| file.get("filename"))
                .and_then(Value::as_str)
                .unwrap_or("mod.jar")
                .to_string();
            if let Some(files) = version.get_mut("files").and_then(Value::as_array_mut)
                && let Some(file) = files.first_mut()
            {
                file["url"] = Value::String(format!(
                    "http://{host}/mock-files/{project_id}/{version_id}/{filename}"
                ));
                file["size"] = json!(bytes.len());
                if let Some(hashes) = file.get_mut("hashes").and_then(Value::as_object_mut) {
                    hashes.insert("sha1".to_string(), Value::String(sha1));
                    hashes.insert("sha512".to_string(), Value::String(sha512));
                }
            }
            version
        }

        fn respond(&self, request: &RecordedRequest) -> TestResponse {
            let path = request.path.trim_start_matches("/v2");
            if request.method == "POST" && path == "/version_files" {
                let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
                let hashes = body
                    .get("hashes")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut response = serde_json::Map::new();
                for hash in hashes {
                    if let Some(hash) = hash.as_str()
                        && let Some(version) = self.hashes.get(hash)
                    {
                        response.insert(
                            hash.to_string(),
                            self.rewrite_version(request, version.clone()),
                        );
                    }
                }
                return TestResponse::json(Value::Object(response));
            }
            if request.method != "GET" {
                return TestResponse::empty(404);
            }
            if let Some(rest) = path.strip_prefix("/mock-files/") {
                let mut parts = rest.splitn(3, '/');
                let project_id = parts.next().unwrap_or_default();
                let version_id = parts.next().unwrap_or_default();
                if let Some(version) = self.versions.get(project_id).and_then(|versions| {
                    versions.iter().find(|version| {
                        version.get("id").and_then(Value::as_str) == Some(version_id)
                    })
                }) {
                    return TestResponse::bytes(
                        "application/java-archive",
                        self.version_jar(project_id, version),
                    );
                }
                return TestResponse::empty(404);
            }
            if let Some(project_id) = path.strip_prefix("/project/") {
                if let Some(project_id) = project_id.strip_suffix("/members") {
                    return self
                        .members
                        .get(project_id)
                        .cloned()
                        .map(TestResponse::json)
                        .unwrap_or_else(|| TestResponse::empty(404));
                }
                if let Some(project_id) = project_id.strip_suffix("/version") {
                    let versions = self
                        .versions
                        .get(project_id)
                        .cloned()
                        .unwrap_or_default()
                        .into_iter()
                        .map(|version| self.rewrite_version(request, version))
                        .collect::<Vec<_>>();
                    return TestResponse::json(Value::Array(versions));
                }
                return self
                    .projects
                    .get(project_id)
                    .cloned()
                    .map(TestResponse::json)
                    .unwrap_or_else(|| TestResponse::empty(404));
            }
            if let Some(version_id) = path.strip_prefix("/version/") {
                for versions in self.versions.values() {
                    if let Some(version) = versions.iter().find(|version| {
                        version.get("id").and_then(Value::as_str) == Some(version_id)
                    }) {
                        return TestResponse::json(self.rewrite_version(request, version.clone()));
                    }
                }
            }
            TestResponse::empty(404)
        }

        fn handler(self) -> impl Fn(&RecordedRequest) -> TestResponse + Send + Sync + 'static {
            move |request| self.respond(request)
        }
    }

    struct TestDirectory {
        path: PathBuf,
    }

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mossbridge-mod-updates-{label}-{}-{}",
                std::process::id(),
                unix_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }

        fn game_root(&self) -> PathBuf {
            let root = self.path.join("instance");
            fs::create_dir_all(root.join("mods")).unwrap();
            root
        }

        fn cache_path(&self) -> PathBuf {
            self.path.join("mod-updates-cache.json")
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn jar_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, bytes) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap().into_inner()
    }

    fn write_jar(path: &Path, entries: &[(&str, &[u8])]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, jar_bytes(entries)).unwrap();
    }

    fn write_fabric_jar(path: &Path, id: &str, name: &str, version: &str) {
        write_fabric_jar_with_depends(
            path,
            id,
            name,
            version,
            json!({"minecraft": "1.21.x", "fabricloader": ">=0.16"}),
            None,
        );
    }

    fn write_fabric_jar_with_depends(
        path: &Path,
        id: &str,
        name: &str,
        version: &str,
        depends: Value,
        breaks: Option<Value>,
    ) {
        let mut metadata = json!({
            "schemaVersion": 1,
            "id": id,
            "version": version,
            "name": name,
            "description": format!("Local description for {name}"),
            "authors": ["Local Author"],
            "icon": "assets/icon.png",
            "environment": "client",
            "depends": depends
        });
        if let Some(breaks) = breaks {
            metadata["breaks"] = breaks;
        }
        let metadata = serde_json::to_vec(&metadata).unwrap();
        write_jar(path, &[("fabric.mod.json", &metadata)]);
    }

    fn project_json(id: &str, title: &str, client_side: &str) -> Value {
        json!({
            "id": id,
            "slug": title.to_ascii_lowercase().replace(' ', "-"),
            "title": title,
            "description": format!("Remote description for {title}"),
            "project_type": "mod",
            "icon_url": format!("https://cdn.modrinth.com/data/{id}/icon.png"),
            "game_versions": ["1.21.1"],
            "loaders": ["fabric"],
            "versions": [],
            "client_side": client_side,
            "server_side": "optional"
        })
    }

    fn members_json() -> Value {
        json!([
            {"role": "Owner", "user": {"username": "alice", "name": "Alice"}},
            {"role": "Developer", "user": {"username": "bob", "name": null}}
        ])
    }

    #[allow(clippy::too_many_arguments)]
    fn version_json(
        id: &str,
        project_id: &str,
        version_number: &str,
        version_type: &str,
        date_published: &str,
        game_versions: &[&str],
        loaders: &[&str],
        changelog: Option<&str>,
    ) -> Value {
        json!({
            "id": id,
            "project_id": project_id,
            "name": format!("{project_id} {version_number}"),
            "version_number": version_number,
            "version_type": version_type,
            "game_versions": game_versions,
            "loaders": loaders,
            "date_published": date_published,
            "downloads": 100,
            "files": [{
                "url": format!("https://cdn.modrinth.com/data/{project_id}/versions/{id}/mod.jar"),
                "filename": format!("{project_id}-{version_number}.jar"),
                "primary": true,
                "size": 1234,
                "hashes": {"sha1": "a".repeat(40), "sha512": "b".repeat(128)}
            }],
            "dependencies": [],
            "changelog": changelog
        })
    }

    fn fixture_for_hash(
        fixture: &mut ApiFixture,
        hash: &str,
        project: &str,
        current: &str,
        versions: Vec<Value>,
        client_side: &str,
        mod_id: &str,
    ) {
        fixture.projects.insert(
            project.to_string(),
            project_json(project, "Example Mod", client_side),
        );
        fixture.members.insert(project.to_string(), members_json());
        let current_version = versions
            .iter()
            .find(|version| version.get("id").and_then(Value::as_str) == Some(current))
            .cloned()
            .unwrap();
        fixture.hashes.insert(hash.to_string(), current_version);
        fixture.versions.insert(project.to_string(), versions);
        fixture
            .mod_ids
            .insert(project.to_string(), mod_id.to_string());
    }

    fn context(
        directory: &TestDirectory,
        game_root: &Path,
        loader: Option<&str>,
    ) -> ModUpdateContext {
        let runtime_loader = loader.map(|name| LoaderRef {
            kind: match name {
                "fabric" => LoaderKind::Fabric,
                "quilt" => LoaderKind::Quilt,
                "forge" => LoaderKind::Forge,
                "neoforge" => LoaderKind::NeoForge,
                _ => LoaderKind::Fabric,
            },
            version: "0.16.10".to_string(),
        });
        ModUpdateContext::new(
            "instance-test",
            game_root,
            ModEnvironment::new("1.21.1", loader.map(str::to_string)),
            directory.cache_path(),
        )
        .with_runtime_environment(ModRuntimeEnvironment::new(
            "instance-test",
            Some("1.21.1".to_string()),
            runtime_loader,
        ))
        .with_cache_root(directory.path.join("mod-cache"))
    }

    fn write_managed_mod(
        game_root: &Path,
        file_name: &str,
        project_id: &str,
        version_id: &str,
    ) -> ManagedFileRecord {
        let relative_path = format!("mods/{file_name}");
        let path = game_root.join(&relative_path);
        let mod_id = file_name.trim_end_matches(".jar").replace('.', "_");
        write_fabric_jar(&path, &mod_id, "Managed Mod", "1.0.0");
        let sha256 = http::sha256_file(&path).unwrap();
        ManagedFileRecord {
            relative_path,
            source: format!("modrinth:{version_id}"),
            owner: format!("modrinth:{project_id}"),
            expected_sha256: sha256.clone(),
            applied_sha256: sha256,
            updated_at: 0,
            protection: FileProtection::Managed,
        }
    }

    fn persist_managed_records(game_root: &Path, records: Vec<ManagedFileRecord>) {
        let mut store = ManagedFileStore {
            files: records,
            ..ManagedFileStore::default()
        };
        store.persist(game_root).unwrap();
    }

    #[test]
    fn identifies_manual_jar_by_hash_and_reports_latest_version_up_to_date() {
        let temp = TestDirectory::new("identify-latest");
        let game_root = temp.game_root();
        let jar = game_root.join("mods/example.jar");
        write_fabric_jar(&jar, "example", "Local Example", "2.0.0");
        let sha1 = http::sha1_file(&jar).unwrap();
        let old = version_json(
            "v1",
            "P1",
            "1.0.0",
            "release",
            "2026-01-01T00:00:00Z",
            &["1.21.1"],
            &["fabric"],
            Some("Initial release"),
        );
        let current = version_json(
            "v2",
            "P1",
            "2.0.0",
            "release",
            "2026-02-01T00:00:00Z",
            &["1.21.1"],
            &["fabric"],
            Some("Latest release"),
        );
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &sha1,
            "P1",
            "v2",
            vec![old, current],
            "required",
            "example",
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let context = context(&temp, &game_root, Some("fabric"));

        let identified =
            identify_instance_mods(&context, &client, false, &CancelToken::new(), |_| {}).unwrap();
        assert_eq!(identified.mods.len(), 1);
        let identity = &identified.mods[0];
        assert_eq!(identity.mod_id.as_deref(), Some("example"));
        assert_eq!(identity.project_id.as_deref(), Some("P1"));
        assert_eq!(identity.version_id.as_deref(), Some("v2"));
        assert_eq!(identity.version_number.as_deref(), Some("2.0.0"));
        assert_eq!(identity.project_name.as_deref(), Some("Example Mod"));
        assert_eq!(identity.authors, ["Alice", "bob"]);
        assert_eq!(
            identity.description.as_deref(),
            Some("Remote description for Example Mod")
        );
        assert_eq!(
            identity.published_at.as_deref(),
            Some("2026-02-01T00:00:00Z")
        );
        assert_eq!(
            identity.icon_url.as_deref(),
            Some("https://cdn.modrinth.com/data/P1/icon.png")
        );
        assert_eq!(identity.game_versions, ["1.21.1"]);
        assert_eq!(identity.loaders, ["fabric"]);
        assert_eq!(identity.installation_source, ModInstallationSource::Manual);
        assert_eq!(
            identity.identification_source,
            ModIdentificationSource::ModrinthHash
        );
        assert_eq!(identity.sha1.as_deref(), Some(sha1.as_str()));
        assert!(identity.identification_error.is_none());

        let hash_requests = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "POST")
            .collect::<Vec<_>>();
        assert_eq!(hash_requests.len(), 1);
        assert_eq!(hash_requests[0].target, "/v2/version_files");
        let body: Value = serde_json::from_slice(&hash_requests[0].body).unwrap();
        let object = body.as_object().unwrap();
        assert_eq!(object.len(), 2);
        assert_eq!(body["algorithm"], "sha1");
        assert_eq!(body["hashes"], json!([sha1]));
        let request_text = String::from_utf8_lossy(&hash_requests[0].body);
        assert!(!request_text.contains("example.jar"));
        assert!(!request_text.contains("Local description"));
        assert!(!request_text.contains(&temp.path.to_string_lossy().to_string()));

        let first_check = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(first_check.results.len(), 1);
        let result = &first_check.results[0];
        assert_eq!(result.status, ModUpdateStatus::UpToDate);
        assert_eq!(result.recommended_version_id.as_deref(), Some("v2"));
        assert!(first_check.candidates.is_empty());
        assert!(!first_check.from_cache);
        let serialized = serde_json::to_value(result).unwrap();
        assert_eq!(serialized["status"], "upToDate");
        assert_eq!(serialized["projectId"], "P1");
        assert_eq!(serialized["recommendedVersionId"], "v2");
        assert!(serialized.get("project_id").is_none());

        let request_count = server.requests().len();
        let cached = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(server.requests().len(), request_count);
        assert!(cached.from_cache);
        assert_eq!(cached.results[0].status, ModUpdateStatus::UpToDate);
    }

    #[test]
    fn reports_available_update_with_structured_candidate() {
        let temp = TestDirectory::new("update-available");
        let game_root = temp.game_root();
        let jar = game_root.join("mods/example.jar");
        write_fabric_jar(&jar, "example", "Local Example", "1.0.0");
        let sha1 = http::sha1_file(&jar).unwrap();
        let sha256 = http::sha256_file(&jar).unwrap();
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &sha1,
            "P1",
            "v1",
            vec![
                version_json(
                    "v1",
                    "P1",
                    "1.0.0",
                    "release",
                    "2026-01-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    Some("Old"),
                ),
                version_json(
                    "v2",
                    "P1",
                    "1.1.0",
                    "release",
                    "2026-02-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    Some("Fixes and improvements"),
                ),
            ],
            "required",
            "example",
        );
        let candidate_bytes = fixture.version_jar("P1", &fixture.versions["P1"][1]);
        let candidate_size = candidate_bytes.len() as u64;
        let candidate_sha1 = hex::encode(Sha1::digest(&candidate_bytes));
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let report = check_mod_updates(
            &context(&temp, &game_root, Some("fabric")),
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        let result = &report.results[0];
        assert_eq!(result.status, ModUpdateStatus::UpdateAvailable);
        assert_eq!(result.project_id.as_deref(), Some("P1"));
        assert_eq!(result.current_version_id.as_deref(), Some("v1"));
        assert_eq!(result.current_version_number.as_deref(), Some("1.0.0"));
        assert_eq!(result.recommended_version_id.as_deref(), Some("v2"));
        assert_eq!(result.recommended_version_number.as_deref(), Some("1.1.0"));
        assert_eq!(result.release_type, ModrinthVersionType::Release);
        assert_eq!(result.published_at.as_deref(), Some("2026-02-01T00:00:00Z"));
        assert_eq!(result.changelog.as_deref(), Some("Fixes and improvements"));
        assert_eq!(result.download_size, Some(candidate_size));
        let latest = result.latest_compatible_version.as_ref().unwrap();
        assert_eq!(latest.version_id, "v2");
        assert!(latest.is_recommended);
        assert!(latest.is_stable);
        assert!(!latest.is_current);
        assert_eq!(report.candidates.len(), 1);
        let candidate = &report.candidates[0];
        assert_eq!(candidate.project_id, "P1");
        assert_eq!(candidate.current_version_id.as_deref(), Some("v1"));
        assert_eq!(candidate.target_version_id, "v2");
        assert_eq!(candidate.target_version_number, "1.1.0");
        assert_eq!(candidate.download_size, candidate_size);
        assert_eq!(candidate.sha1.as_deref(), Some(candidate_sha1.as_str()));
        assert_eq!(
            candidate.current_file_sha256.as_deref(),
            Some(sha256.as_str())
        );
    }

    #[test]
    fn selects_older_compatible_candidate_when_latest_conflicts() {
        let temp = TestDirectory::new("older-compatible");
        let game_root = temp.game_root();
        let consumer = game_root.join("mods/consumer.jar");
        write_fabric_jar(&consumer, "consumer", "Consumer", "1.0.0");
        let host = game_root.join("mods/host.jar");
        write_fabric_jar_with_depends(
            &host,
            "host",
            "Host",
            "1.0.0",
            json!({"minecraft": "1.21.x", "fabricloader": ">=0.16"}),
            Some(json!({"consumer": ">=2.0.0"})),
        );
        let consumer_sha1 = http::sha1_file(&consumer).unwrap();
        let host_sha1 = http::sha1_file(&host).unwrap();
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &consumer_sha1,
            "P_CONSUMER",
            "v1",
            vec![
                version_json(
                    "v1",
                    "P_CONSUMER",
                    "1.0.0",
                    "release",
                    "2026-01-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v2",
                    "P_CONSUMER",
                    "1.5.0",
                    "release",
                    "2026-02-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v3",
                    "P_CONSUMER",
                    "2.0.0",
                    "release",
                    "2026-03-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
            ],
            "required",
            "consumer",
        );
        fixture_for_hash(
            &mut fixture,
            &host_sha1,
            "P_HOST",
            "vh1",
            vec![version_json(
                "vh1",
                "P_HOST",
                "1.0.0",
                "release",
                "2026-01-01T00:00:00Z",
                &["1.21.1"],
                &["fabric"],
                None,
            )],
            "required",
            "host",
        );
        fixture.jar_overrides.insert(
            "vh1".to_string(),
            json!({"breaks": {"consumer": ">=2.0.0"}}),
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let report = check_mod_updates(
            &context(&temp, &game_root, Some("fabric")),
            &client,
            &ModUpdateOptions {
                relative_path: Some("mods/consumer.jar".to_string()),
                ..ModUpdateOptions::default()
            },
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        let result = report
            .results
            .iter()
            .find(|result| result.relative_path == "mods/consumer.jar")
            .unwrap();
        assert_eq!(result.status, ModUpdateStatus::UpdateAvailable);
        assert_eq!(result.recommended_version_id.as_deref(), Some("v2"));
        assert_eq!(
            result.compatibility_status,
            Some(RecommendationCompatibilityStatus::Compatible)
        );
        assert!(result.installable);
        let conflicting_latest = result
            .alternative_versions
            .iter()
            .find(|version| version.version_id == "v3")
            .expect("latest conflicting candidate should remain visible as an alternative");
        assert_eq!(
            conflicting_latest.compatibility_status,
            RecommendationCompatibilityStatus::Incompatible
        );
        assert!(!conflicting_latest.recommended);
        assert!(
            report
                .candidates
                .iter()
                .any(|candidate| candidate.project_id == "P_CONSUMER"
                    && candidate.target_version_id == "v2")
        );
    }

    #[test]
    fn reverse_dependency_constraint_rejects_blocking_update() {
        let temp = TestDirectory::new("reverse-conflict");
        let game_root = temp.game_root();
        let consumer = game_root.join("mods/consumer.jar");
        write_fabric_jar(&consumer, "consumer", "Consumer", "1.0.0");
        let host = game_root.join("mods/host.jar");
        write_fabric_jar_with_depends(
            &host,
            "host",
            "Host",
            "1.0.0",
            json!({"minecraft": "1.21.x", "fabricloader": ">=0.16"}),
            Some(json!({"consumer": ">=2.0.0"})),
        );
        let consumer_sha1 = http::sha1_file(&consumer).unwrap();
        let host_sha1 = http::sha1_file(&host).unwrap();
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &consumer_sha1,
            "P_CONSUMER",
            "v1",
            vec![
                version_json(
                    "v1",
                    "P_CONSUMER",
                    "1.0.0",
                    "release",
                    "2026-01-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v2",
                    "P_CONSUMER",
                    "2.0.0",
                    "release",
                    "2026-02-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
            ],
            "required",
            "consumer",
        );
        fixture_for_hash(
            &mut fixture,
            &host_sha1,
            "P_HOST",
            "vh1",
            vec![version_json(
                "vh1",
                "P_HOST",
                "1.0.0",
                "release",
                "2026-01-01T00:00:00Z",
                &["1.21.1"],
                &["fabric"],
                None,
            )],
            "required",
            "host",
        );
        fixture.jar_overrides.insert(
            "vh1".to_string(),
            json!({"breaks": {"consumer": ">=2.0.0"}}),
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let report = check_mod_updates(
            &context(&temp, &game_root, Some("fabric")),
            &client,
            &ModUpdateOptions {
                relative_path: Some("mods/consumer.jar".to_string()),
                ..ModUpdateOptions::default()
            },
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        let result = report
            .results
            .iter()
            .find(|result| result.relative_path == "mods/consumer.jar")
            .unwrap();
        assert_ne!(result.status, ModUpdateStatus::UpdateAvailable);
        assert_ne!(
            result.status,
            ModUpdateStatus::UpdateAvailable,
            "{result:#?}"
        );
        assert_ne!(result.recommended_version_id.as_deref(), Some("v2"));
        assert!(!result.installable);
        assert!(
            !report
                .candidates
                .iter()
                .any(|candidate| candidate.project_id == "P_CONSUMER")
        );
    }

    #[test]
    fn unverified_candidate_never_reports_fully_compatible() {
        let temp = TestDirectory::new("unverified-update");
        let game_root = temp.game_root();
        let jar = game_root.join("mods/example.jar");
        write_fabric_jar(&jar, "example", "Example", "1.0.0");
        let sha1 = http::sha1_file(&jar).unwrap();
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &sha1,
            "P1",
            "v1",
            vec![
                version_json(
                    "v1",
                    "P1",
                    "1.0.0",
                    "release",
                    "2026-01-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v2",
                    "P1",
                    "1.1.0",
                    "release",
                    "2026-02-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
            ],
            "required",
            "example",
        );
        fixture
            .jar_overrides
            .insert("v2".to_string(), json!({"version": "1.1.0-beta.1"}));
        fixture.jar_overrides.insert(
            "v1".to_string(),
            json!({"depends": {"minecraft": "[1.20.1]", "fabricloader": ">=0.16"}}),
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let report = check_mod_updates(
            &context(&temp, &game_root, Some("fabric")),
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        let result = &report.results[0];
        assert_eq!(result.status, ModUpdateStatus::Unknown);
        assert_eq!(
            result.compatibility_status,
            Some(RecommendationCompatibilityStatus::Unverified)
        );
        assert!(!result.installable);
        assert!(result.recommended_version_id.is_none());
        assert!(result.recommended_version.is_none());
        assert!(report.candidates.is_empty());
    }

    #[test]
    fn stable_policy_does_not_offer_older_release_as_beta_downgrade() {
        let temp = TestDirectory::new("newer-beta");
        let game_root = temp.game_root();
        let jar = game_root.join("mods/beta.jar");
        write_fabric_jar(&jar, "beta", "Beta Mod", "2.0.0-beta.1");
        let sha1 = http::sha1_file(&jar).unwrap();
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &sha1,
            "P1",
            "v2-beta",
            vec![
                version_json(
                    "v1",
                    "P1",
                    "1.0.0",
                    "release",
                    "2026-01-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v2-beta",
                    "P1",
                    "2.0.0-beta.1",
                    "beta",
                    "2026-02-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    Some("New beta"),
                ),
            ],
            "required",
            "beta",
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let context = context(&temp, &game_root, Some("fabric"));
        let report = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        let result = &report.results[0];
        assert_eq!(result.status, ModUpdateStatus::NewerThanRecommended);
        assert_eq!(result.current_version_id.as_deref(), Some("v2-beta"));
        assert_eq!(result.recommended_version_id.as_deref(), Some("v1"));
        assert_eq!(
            result
                .latest_compatible_version
                .as_ref()
                .unwrap()
                .version_id,
            "v2-beta"
        );
        assert!(report.candidates.is_empty());
        assert!(result.reason.contains("降级"));

        let beta_policy = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions {
                include_beta: true,
                refresh: true,
                ..ModUpdateOptions::default()
            },
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(
            beta_policy.results[0].status,
            ModUpdateStatus::NewerThanRecommended
        );
        assert_eq!(
            beta_policy.results[0].recommended_version_id.as_deref(),
            Some("v1")
        );
    }

    #[test]
    fn beta_only_project_obeys_release_channel_opt_in() {
        let temp = TestDirectory::new("beta-only");
        let game_root = temp.game_root();
        let jar = game_root.join("mods/beta.jar");
        write_fabric_jar(&jar, "beta", "Beta Mod", "1.0.0-beta.1");
        let sha1 = http::sha1_file(&jar).unwrap();
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &sha1,
            "P1",
            "b1",
            vec![
                version_json(
                    "b1",
                    "P1",
                    "1.0.0-beta.1",
                    "beta",
                    "2026-01-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "b2",
                    "P1",
                    "1.0.0-beta.2",
                    "beta",
                    "2026-02-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    Some("Beta 2"),
                ),
            ],
            "required",
            "beta",
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let context = context(&temp, &game_root, Some("fabric"));
        let stable_only = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(stable_only.results[0].status, ModUpdateStatus::UpToDate);
        assert!(stable_only.results[0].recommended_version_id.is_none());
        assert!(stable_only.candidates.is_empty());

        let with_beta = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions {
                include_beta: true,
                refresh: true,
                ..ModUpdateOptions::default()
            },
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(
            with_beta.results[0].status,
            ModUpdateStatus::UpdateAvailable
        );
        assert_eq!(
            with_beta.results[0].recommended_version_id.as_deref(),
            Some("b2")
        );
        assert_eq!(with_beta.candidates.len(), 1);
    }

    #[test]
    fn version_ordering_uses_semantics_not_string_comparison() {
        let temp = TestDirectory::new("semantic-order");
        let game_root = temp.game_root();
        let jar = game_root.join("mods/order.jar");
        write_fabric_jar(&jar, "order", "Order Mod", "1.9.0");
        let sha1 = http::sha1_file(&jar).unwrap();
        let date = "2026-03-01T00:00:00Z";
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &sha1,
            "P1",
            "v19",
            vec![
                version_json(
                    "v19",
                    "P1",
                    "1.9.0",
                    "release",
                    date,
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v110",
                    "P1",
                    "1.10.0",
                    "release",
                    date,
                    &["1.21.1"],
                    &["fabric"],
                    Some("1.10"),
                ),
            ],
            "required",
            "order",
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let report = check_mod_updates(
            &context(&temp, &game_root, Some("fabric")),
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(report.results[0].status, ModUpdateStatus::UpdateAvailable);
        assert_eq!(
            report.results[0].recommended_version_id.as_deref(),
            Some("v110")
        );
    }

    #[test]
    fn incomparable_versions_are_reported_as_unknown() {
        let temp = TestDirectory::new("unknown-order");
        let game_root = temp.game_root();
        let jar = game_root.join("mods/order.jar");
        write_fabric_jar(&jar, "order", "Order Mod", "build-a");
        let sha1 = http::sha1_file(&jar).unwrap();
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &sha1,
            "P1",
            "v1",
            vec![
                version_json(
                    "v1",
                    "P1",
                    "build-a",
                    "release",
                    "not-a-date",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v2",
                    "P1",
                    "build-b",
                    "release",
                    "not-a-date",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
            ],
            "required",
            "order",
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let report = check_mod_updates(
            &context(&temp, &game_root, Some("fabric")),
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        let result = &report.results[0];
        assert_eq!(result.status, ModUpdateStatus::Unknown);
        assert!(result.reason.contains("无法可靠比较"));
        assert!(report.candidates.is_empty());
    }

    #[test]
    fn environment_and_client_side_incompatibility_are_reported() {
        let temp = TestDirectory::new("incompatible");
        let game_root = temp.game_root();
        let env_record = write_managed_mod(&game_root, "env.jar", "P1", "v1");
        let client_record = write_managed_mod(&game_root, "client.jar", "P2", "v1");
        persist_managed_records(&game_root, vec![env_record, client_record]);
        let mut fixture = ApiFixture::default();
        fixture
            .projects
            .insert("P1".to_string(), project_json("P1", "Wrong MC", "required"));
        fixture.mod_ids.insert("P1".to_string(), "env".to_string());
        fixture.members.insert("P1".to_string(), members_json());
        fixture.versions.insert(
            "P1".to_string(),
            vec![version_json(
                "v1",
                "P1",
                "1.0.0",
                "release",
                "2026-01-01T00:00:00Z",
                &["1.20.1"],
                &["fabric"],
                None,
            )],
        );
        fixture.projects.insert(
            "P2".to_string(),
            project_json("P2", "Server Only", "unsupported"),
        );
        fixture
            .mod_ids
            .insert("P2".to_string(), "client".to_string());
        fixture.members.insert("P2".to_string(), members_json());
        fixture.versions.insert(
            "P2".to_string(),
            vec![version_json(
                "v1",
                "P2",
                "1.0.0",
                "release",
                "2026-01-01T00:00:00Z",
                &["1.21.1"],
                &["fabric"],
                None,
            )],
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let report = check_mod_updates(
            &context(&temp, &game_root, Some("fabric")),
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(report.results.len(), 2);
        assert!(
            report
                .results
                .iter()
                .all(|result| result.status == ModUpdateStatus::Incompatible)
        );
        let server_only = report
            .results
            .iter()
            .find(|result| result.file_name == "client.jar")
            .unwrap();
        assert!(server_only.reason.contains("不支持客户端"));
        assert!(report.candidates.is_empty());
    }

    #[test]
    fn unknown_manual_jar_preserves_local_metadata() {
        let temp = TestDirectory::new("unknown-manual");
        let game_root = temp.game_root();
        let jar = game_root.join("mods/local.jar");
        write_fabric_jar(&jar, "local_mod", "Local Only Mod", "7.8.9");
        let sha1 = http::sha1_file(&jar).unwrap();
        let server = TestServer::start(ApiFixture::default().handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let context = context(&temp, &game_root, Some("fabric"));
        let identified =
            identify_instance_mods(&context, &client, false, &CancelToken::new(), |_| {}).unwrap();
        let identity = &identified.mods[0];
        assert_eq!(identity.project_id, None);
        assert_eq!(identity.version_id, None);
        assert_eq!(identity.mod_id.as_deref(), Some("local_mod"));
        assert_eq!(identity.version_number.as_deref(), Some("7.8.9"));
        assert_eq!(identity.project_name.as_deref(), Some("Local Only Mod"));
        assert_eq!(identity.authors, ["Local Author"]);
        assert_eq!(
            identity.description.as_deref(),
            Some("Local description for Local Only Mod")
        );
        assert_eq!(identity.sha1.as_deref(), Some(sha1.as_str()));
        assert_eq!(identity.installation_source, ModInstallationSource::Manual);
        assert_eq!(
            identity.identification_source,
            ModIdentificationSource::LocalOnly
        );
        assert!(
            identity
                .identification_error
                .as_deref()
                .is_some_and(|message| message.contains("未能在 Modrinth 找到"))
        );

        let checked = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(checked.results[0].status, ModUpdateStatus::Unknown);
        assert_eq!(
            checked.results[0].identity.project_name.as_deref(),
            Some("Local Only Mod")
        );
        assert!(checked.candidates.is_empty());
    }

    #[test]
    fn modifying_mod_file_invalidates_update_result_and_hash_lookup() {
        let temp = TestDirectory::new("file-change");
        let game_root = temp.game_root();
        let jar = game_root.join("mods/example.jar");
        write_fabric_jar(&jar, "example", "Example Mod", "1.0.0");
        let old_hash = http::sha1_file(&jar).unwrap();
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &old_hash,
            "P1",
            "v1",
            vec![
                version_json(
                    "v1",
                    "P1",
                    "1.0.0",
                    "release",
                    "2026-01-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v2",
                    "P1",
                    "2.0.0",
                    "release",
                    "2026-02-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    Some("Update"),
                ),
            ],
            "required",
            "example",
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let context = context(&temp, &game_root, Some("fabric"));
        let before = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(before.results[0].status, ModUpdateStatus::UpdateAvailable);

        write_fabric_jar(&jar, "example", "Example Mod", "1.1.0-local");
        let new_hash = http::sha1_file(&jar).unwrap();
        assert_ne!(old_hash, new_hash);
        let request_count = server.requests().len();
        let after = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(after.results[0].status, ModUpdateStatus::Unknown);
        assert_ne!(after.results[0].status, before.results[0].status);
        assert!(server.requests().len() > request_count);
        let last_hash_body = server
            .requests()
            .into_iter()
            .rfind(|request| request.method == "POST")
            .unwrap()
            .body;
        let last_hash_body: Value = serde_json::from_slice(&last_hash_body).unwrap();
        assert_eq!(last_hash_body["hashes"], json!([new_hash]));
        assert!(after.candidates.is_empty());
    }

    #[test]
    fn cache_ttl_manual_refresh_and_environment_changes_invalidate_results() {
        let temp = TestDirectory::new("cache-invalidation");
        let game_root = temp.game_root();
        let jar = game_root.join("mods/example.jar");
        write_fabric_jar(&jar, "example", "Example Mod", "1.0.0");
        let sha1 = http::sha1_file(&jar).unwrap();
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &sha1,
            "P1",
            "v1",
            vec![
                version_json(
                    "v1",
                    "P1",
                    "1.0.0",
                    "release",
                    "2026-01-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v2",
                    "P1",
                    "2.0.0",
                    "release",
                    "2026-02-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    Some("Update"),
                ),
            ],
            "required",
            "example",
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let context = context(&temp, &game_root, Some("fabric"));
        let initial = check_mod_updates_at(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            1_000,
            |_| {},
        )
        .unwrap();
        assert_eq!(initial.results[0].status, ModUpdateStatus::UpdateAvailable);
        let cache_json: Value =
            serde_json::from_slice(&fs::read(temp.cache_path()).unwrap()).unwrap();
        assert_eq!(
            cache_json["schemaVersion"],
            MOD_UPDATES_CACHE_SCHEMA_VERSION
        );
        assert_eq!(
            cache_json["hashes"][sha1.as_str()]["found"]["projectId"],
            "P1"
        );
        assert_eq!(
            cache_json["projects"]["p1"]["project"]["title"],
            "Example Mod"
        );
        assert_eq!(
            cache_json["versionLists"]["p1|1.21.1|fabric"]["versions"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        assert!(cache_json["versionDetails"].is_object());
        assert_eq!(
            cache_json["results"]["instance-test"]["mods/example.jar"]["checkedAt"],
            1_000
        );
        let requests_after_initial = server.requests().len();
        let fresh = check_mod_updates_at(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            1_010,
            |_| {},
        )
        .unwrap();
        assert!(fresh.from_cache);
        assert_eq!(server.requests().len(), requests_after_initial);

        let refreshed = check_mod_updates_at(
            &context,
            &client,
            &ModUpdateOptions {
                refresh: true,
                ..ModUpdateOptions::default()
            },
            &CancelToken::new(),
            1_020,
            |_| {},
        )
        .unwrap();
        assert!(!refreshed.from_cache);
        let requests_after_refresh = server.requests().len();
        assert!(requests_after_refresh > requests_after_initial);

        let expired = check_mod_updates_at(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            1_020 + MOD_UPDATES_RESULT_TTL_SECONDS + 1,
            |_| {},
        )
        .unwrap();
        assert!(!expired.from_cache);
        let requests_after_expiry = server.requests().len();
        assert!(requests_after_expiry > requests_after_refresh);

        let changed_environment = ModUpdateContext::new(
            "instance-test",
            &game_root,
            ModEnvironment::new("1.20.1", Some("fabric".to_string())),
            temp.cache_path(),
        )
        .with_runtime_environment(ModRuntimeEnvironment::new(
            "instance-test",
            Some("1.20.1".to_string()),
            Some(LoaderRef {
                kind: LoaderKind::Fabric,
                version: "0.16.10".to_string(),
            }),
        ))
        .with_cache_root(temp.path.join("mod-cache"));
        let incompatible = check_mod_updates_at(
            &changed_environment,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            1_020 + MOD_UPDATES_RESULT_TTL_SECONDS + 2,
            |_| {},
        )
        .unwrap();
        assert_eq!(
            incompatible.results[0].status,
            ModUpdateStatus::Incompatible
        );
        assert!(server.requests().len() > requests_after_expiry);
    }

    #[test]
    fn network_failure_preserves_last_valid_cached_result() {
        let temp = TestDirectory::new("offline-fallback");
        let game_root = temp.game_root();
        let jar = game_root.join("mods/example.jar");
        write_fabric_jar(&jar, "example", "Example Mod", "1.0.0");
        let sha1 = http::sha1_file(&jar).unwrap();
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &sha1,
            "P1",
            "v1",
            vec![
                version_json(
                    "v1",
                    "P1",
                    "1.0.0",
                    "release",
                    "2026-01-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v2",
                    "P1",
                    "2.0.0",
                    "release",
                    "2026-02-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    Some("Update"),
                ),
            ],
            "required",
            "example",
        );
        let fixture = Arc::new(fixture);
        let offline = Arc::new(AtomicBool::new(false));
        let server = TestServer::start({
            let fixture = Arc::clone(&fixture);
            let offline = Arc::clone(&offline);
            move |request| {
                if offline.load(AtomicOrdering::Acquire) {
                    TestResponse::empty(500)
                } else {
                    fixture.respond(request)
                }
            }
        });
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let context = context(&temp, &game_root, Some("fabric"));
        let initial = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(initial.results[0].status, ModUpdateStatus::UpdateAvailable);

        offline.store(true, AtomicOrdering::Release);
        let fallback = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions {
                refresh: true,
                ..ModUpdateOptions::default()
            },
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert!(fallback.stale);
        assert!(fallback.results[0].stale);
        assert!(fallback.results[0].from_cache);
        assert_eq!(fallback.results[0].status, ModUpdateStatus::UpdateAvailable);
        assert_eq!(
            fallback.results[0].recommended_version_id.as_deref(),
            Some("v2")
        );
        assert_eq!(fallback.candidates.len(), 1);
        assert!(
            fallback
                .warnings
                .iter()
                .any(|warning| warning.contains("失败"))
        );
    }

    #[test]
    fn network_timeout_without_cache_yields_unknown_status() {
        let temp = TestDirectory::new("timeout");
        let game_root = temp.game_root();
        write_fabric_jar(
            &game_root.join("mods/example.jar"),
            "example",
            "Example Mod",
            "1.0.0",
        );
        let server = TestServer::start(|_| {
            TestResponse::json(json!({"unexpected": true})).delayed(Duration::from_millis(400))
        });
        let client = mock_client(&server, Duration::from_millis(80), 0);
        let report = check_mod_updates(
            &context(&temp, &game_root, Some("fabric")),
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        let result = &report.results[0];
        assert_eq!(result.status, ModUpdateStatus::Unknown);
        assert!(result.stale);
        assert!(report.stale);
        assert!(
            result
                .identity
                .project_name
                .as_deref()
                .is_some_and(|name| name.contains("Example Mod") || name.contains("example"))
        );
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("失败"))
        );
    }

    #[test]
    fn batch_query_is_sequential_and_single_filter_only_returns_selected_mod() {
        let temp = TestDirectory::new("batch");
        let game_root = temp.game_root();
        let jar_a = game_root.join("mods/a.jar");
        let jar_b = game_root.join("mods/b.jar");
        write_fabric_jar(&jar_a, "mod_a", "Mod A", "1.0.0");
        write_fabric_jar(&jar_b, "mod_b", "Mod B", "1.0.0");
        let hash_a = http::sha1_file(&jar_a).unwrap();
        let hash_b = http::sha1_file(&jar_b).unwrap();
        let mut fixture = ApiFixture::default();
        fixture_for_hash(
            &mut fixture,
            &hash_a,
            "PA",
            "a1",
            vec![
                version_json(
                    "a1",
                    "PA",
                    "1.0.0",
                    "release",
                    "2026-01-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "a2",
                    "PA",
                    "2.0.0",
                    "release",
                    "2026-02-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
            ],
            "required",
            "mod_a",
        );
        fixture_for_hash(
            &mut fixture,
            &hash_b,
            "PB",
            "b1",
            vec![version_json(
                "b1",
                "PB",
                "1.0.0",
                "release",
                "2026-01-01T00:00:00Z",
                &["1.21.1"],
                &["fabric"],
                None,
            )],
            "required",
            "mod_b",
        );
        let fixture = Arc::new(fixture);
        let server = TestServer::start({
            let fixture = Arc::clone(&fixture);
            move |request| {
                let mut response = fixture.respond(request);
                response.delay = Duration::from_millis(25);
                response
            }
        });
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let context = context(&temp, &game_root, Some("fabric"));
        let report = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(report.results.len(), 2);
        assert_eq!(report.results[0].status, ModUpdateStatus::UpdateAvailable);
        assert_eq!(report.results[1].status, ModUpdateStatus::UpToDate);
        assert_eq!(report.candidates.len(), 1);
        assert!(
            server.max_active() <= 1,
            "queries must not run concurrently"
        );
        let hash_posts = server
            .requests()
            .into_iter()
            .filter(|request| request.method == "POST")
            .collect::<Vec<_>>();
        assert_eq!(hash_posts.len(), 1);
        let body: Value = serde_json::from_slice(&hash_posts[0].body).unwrap();
        let mut requested = body["hashes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|value| value.as_str().unwrap().to_string())
            .collect::<Vec<_>>();
        requested.sort();
        let mut expected = vec![hash_a, hash_b];
        expected.sort();
        assert_eq!(requested, expected);

        let before = server.requests().len();
        let single = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions {
                relative_path: Some("b.jar".to_string()),
                refresh: true,
                ..ModUpdateOptions::default()
            },
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(single.results.len(), 1);
        assert_eq!(single.results[0].file_name, "b.jar");
        assert_eq!(single.results[0].status, ModUpdateStatus::UpToDate);
        let new_requests = &server.requests()[before..];
        assert!(
            new_requests
                .iter()
                .all(|request| !request.path.contains("/project/PA"))
        );
    }

    #[test]
    fn query_cancellation_returns_promptly_with_cancelled_error() {
        let temp = TestDirectory::new("cancel");
        let game_root = temp.game_root();
        write_fabric_jar(
            &game_root.join("mods/example.jar"),
            "example",
            "Example Mod",
            "1.0.0",
        );
        let server =
            TestServer::start(|_| TestResponse::json(json!({})).delayed(Duration::from_secs(1)));
        let client = mock_client(&server, Duration::from_secs(5), 0);
        let context = context(&temp, &game_root, Some("fabric"));
        let cancel = CancelToken::new();
        let worker_cancel = cancel.clone();
        let worker = thread::spawn(move || {
            check_mod_updates(
                &context,
                &client,
                &ModUpdateOptions::default(),
                &worker_cancel,
                |_| {},
            )
        });
        thread::sleep(Duration::from_millis(80));
        let started = Instant::now();
        cancel.cancel();
        let result = worker.join().expect("query thread should finish");
        assert!(started.elapsed() < Duration::from_millis(700));
        let error = result.expect_err("cancelled query must fail");
        assert!(is_cancelled_error(&error));
    }

    #[test]
    fn rate_limit_retry_after_delays_retry_and_following_requests() {
        let temp = TestDirectory::new("rate-limit");
        let game_root = temp.game_root();
        let record = write_managed_mod(&game_root, "owned.jar", "P1", "v1");
        persist_managed_records(&game_root, vec![record]);
        let mut fixture = ApiFixture::default();
        fixture
            .projects
            .insert("P1".to_string(), project_json("P1", "Rate Mod", "required"));
        fixture
            .mod_ids
            .insert("P1".to_string(), "owned".to_string());
        fixture.members.insert("P1".to_string(), members_json());
        fixture.versions.insert(
            "P1".to_string(),
            vec![version_json(
                "v1",
                "P1",
                "1.0.0",
                "release",
                "2026-01-01T00:00:00Z",
                &["1.21.1"],
                &["fabric"],
                None,
            )],
        );
        let fixture = Arc::new(fixture);
        let limited = Arc::new(AtomicBool::new(false));
        let timestamps = Arc::new(Mutex::new(Vec::<(String, Instant)>::new()));
        let server = TestServer::start({
            let fixture = Arc::clone(&fixture);
            let limited = Arc::clone(&limited);
            let timestamps = Arc::clone(&timestamps);
            move |request| {
                timestamps
                    .lock()
                    .unwrap()
                    .push((request.path.clone(), Instant::now()));
                if request.path == "/v2/project/P1" && !limited.swap(true, AtomicOrdering::AcqRel) {
                    TestResponse::rate_limited("1")
                } else {
                    fixture.respond(request)
                }
            }
        });
        let client = mock_client(&server, Duration::from_secs(4), 1);
        let report = check_mod_updates(
            &context(&temp, &game_root, Some("fabric")),
            &client,
            &ModUpdateOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(report.results[0].status, ModUpdateStatus::UpToDate);
        let timestamps = timestamps.lock().unwrap().clone();
        let project_calls = timestamps
            .iter()
            .filter(|(path, _)| path == "/v2/project/P1")
            .collect::<Vec<_>>();
        assert_eq!(project_calls.len(), 2);
        let members_call = timestamps
            .iter()
            .find(|(path, _)| path == "/v2/project/P1/members")
            .unwrap();
        assert!(
            members_call.1.duration_since(project_calls[0].1) >= Duration::from_millis(900),
            "Retry-After must delay retries and subsequent requests"
        );
    }

    #[test]
    fn compatible_history_marks_current_recommended_stable_beta_and_keeps_files() {
        let temp = TestDirectory::new("history");
        let game_root = temp.game_root();
        let record = write_managed_mod(&game_root, "history.jar", "P1", "v1");
        persist_managed_records(&game_root, vec![record.clone()]);
        let mod_path = game_root.join(&record.relative_path);
        let original_bytes = fs::read(&mod_path).unwrap();
        let mut fixture = ApiFixture::default();
        fixture.projects.insert(
            "P1".to_string(),
            project_json("P1", "History Mod", "required"),
        );
        fixture
            .mod_ids
            .insert("P1".to_string(), "history".to_string());
        fixture.members.insert("P1".to_string(), members_json());
        fixture.versions.insert(
            "P1".to_string(),
            vec![
                version_json(
                    "v1",
                    "P1",
                    "1.0.0",
                    "release",
                    "2026-01-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v2",
                    "P1",
                    "2.0.0-beta.1",
                    "beta",
                    "2026-02-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    Some("Beta"),
                ),
                version_json(
                    "v3",
                    "P1",
                    "3.0.0-alpha.1",
                    "alpha",
                    "2026-03-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    Some("Alpha"),
                ),
                version_json(
                    "v4",
                    "P1",
                    "4.0.0",
                    "release",
                    "2026-04-01T00:00:00Z",
                    &["1.20.1"],
                    &["fabric"],
                    None,
                ),
                version_json(
                    "v5",
                    "P1",
                    "5.0.0",
                    "release",
                    "2026-05-01T00:00:00Z",
                    &["1.21.1"],
                    &["fabric"],
                    Some("Stable"),
                ),
            ],
        );
        let server = TestServer::start(fixture.handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let report = list_compatible_mod_versions(
            &context(&temp, &game_root, Some("fabric")),
            &client,
            &record.relative_path,
            &CompatibleVersionsOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(report.project_id, "P1");
        assert_eq!(report.current_version_id.as_deref(), Some("v1"));
        assert_eq!(report.recommended_version_id.as_deref(), Some("v5"));
        let ids = report
            .versions
            .iter()
            .map(|version| version.version_id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["v5", "v3", "v2", "v1"]);
        let by_id = |id: &str| {
            report
                .versions
                .iter()
                .find(|version| version.version_id == id)
                .unwrap()
        };
        assert!(by_id("v1").is_current);
        assert!(by_id("v1").is_stable);
        assert!(by_id("v5").is_recommended);
        assert!(by_id("v5").recommended);
        assert!(by_id("v5").is_stable);
        assert_eq!(
            by_id("v5").compatibility_status,
            Some(RecommendationCompatibilityStatus::Compatible)
        );
        assert_eq!(
            by_id("v1").compatibility_status,
            Some(RecommendationCompatibilityStatus::Compatible)
        );
        assert!(by_id("v3").compatibility_status.is_some());
        assert!(!by_id("v3").recommended);
        assert!(by_id("v2").is_beta);
        assert!(by_id("v3").is_alpha);
        assert_eq!(by_id("v5").published_at, "2026-05-01T00:00:00Z");
        assert!(
            report
                .versions
                .iter()
                .all(|version| version.version_id != "v4")
        );
        assert_eq!(fs::read(&mod_path).unwrap(), original_bytes);
        assert!(mod_path.is_file());

        let stable_only = list_compatible_mod_versions(
            &context(&temp, &game_root, Some("fabric")),
            &client,
            &record.relative_path,
            &CompatibleVersionsOptions {
                include_beta: false,
                include_alpha: false,
                refresh: true,
            },
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(
            stable_only
                .versions
                .iter()
                .map(|version| version.version_id.as_str())
                .collect::<Vec<_>>(),
            ["v5", "v1"]
        );
    }

    #[test]
    fn disabled_unmanaged_and_missing_mods_return_their_statuses() {
        let temp = TestDirectory::new("statuses");
        let game_root = temp.game_root();
        write_fabric_jar(
            &game_root.join("mods/disabled.jar.disabled"),
            "disabled_mod",
            "Disabled Mod",
            "1.0.0",
        );
        let pack_path = game_root.join("mods/pack.jar");
        write_fabric_jar(&pack_path, "pack_mod", "Pack Mod", "1.0.0");
        let sha256 = http::sha256_file(&pack_path).unwrap();
        persist_managed_records(
            &game_root,
            vec![ManagedFileRecord {
                relative_path: "mods/pack.jar".to_string(),
                source: "pack:test".to_string(),
                owner: "pack:modrinth:pack-project".to_string(),
                expected_sha256: sha256.clone(),
                applied_sha256: sha256,
                updated_at: 0,
                protection: FileProtection::Managed,
            }],
        );
        let server = TestServer::start(ApiFixture::default().handler());
        let client = mock_client(&server, Duration::from_secs(3), 1);
        let context = context(&temp, &game_root, Some("fabric"));

        let disabled = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions {
                relative_path: Some("mods/disabled.jar.disabled".to_string()),
                ..ModUpdateOptions::default()
            },
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(disabled.results[0].status, ModUpdateStatus::Disabled);
        assert!(!disabled.results[0].enabled);

        let unmanaged = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions {
                relative_path: Some("mods/pack.jar".to_string()),
                ..ModUpdateOptions::default()
            },
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(unmanaged.results[0].status, ModUpdateStatus::Unmanaged);
        assert_eq!(
            unmanaged.results[0].identity.installation_source,
            ModInstallationSource::Pack
        );
        assert_eq!(
            unmanaged.results[0].identity.project_id.as_deref(),
            Some("pack-project")
        );

        let missing = check_mod_updates(
            &context,
            &client,
            &ModUpdateOptions {
                relative_path: Some("mods/does-not-exist.jar".to_string()),
                ..ModUpdateOptions::default()
            },
            &CancelToken::new(),
            |_| {},
        )
        .unwrap();
        assert_eq!(missing.results[0].status, ModUpdateStatus::Missing);
        assert!(server.requests().is_empty());
    }
}
