//! Instance-aware Modrinth version recommendation and bounded dependency solving.
//!
//! The resolver combines Modrinth release metadata with the actual installed
//! files, downloaded candidate JAR metadata, loader-specific version rules and
//! the read-only compatibility analyzer. Candidate files are only written to a
//! content-addressed cache outside the instance's `mods/` directory.

use crate::download;
use crate::mod_compatibility::{
    AffectedDependent, ModChangeOperation, ModChangePreview, ModCompatibilityContext,
    ModCompatibilityIssue, ModCompatibilityIssueCode, ModCompatibilityReport, ModIssueSeverity,
    ModRuntimeEnvironment, ModSuggestedAction, ModrinthMappingSource, ModrinthModReference,
    ModrinthOfficialMetadata, ModrinthProjectMapping, analyze_instance_mods, preview_mod_changes,
};
use crate::mod_dependencies::{ModArchiveMetadata, inspect_mod_archive};
use crate::modrinth::{
    ModrinthClient, ModrinthError, ModrinthErrorCode, ModrinthFile, ModrinthInstallError,
    ModrinthInstalledMods, ModrinthPlan, ModrinthPlanEntry, ModrinthPlanIssue,
    ModrinthPlanIssueKind, ModrinthPlanOptions, ModrinthProject, ModrinthReleasePolicy,
    ModrinthReplacement, ModrinthSide, ModrinthVersion, ModrinthVersionFilter, ModrinthVersionType,
    primary_file,
};
use crate::mods::{ModScanReport, ModSource, scan_instance_mods};
use crate::ownership::ManagedFileStore;
use crate::packs::LoaderKind;
use crate::paths::is_link_or_reparse;
use crate::task::{CancelToken, TaskErrorCode, is_cancelled_error};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MOD_RECOMMENDATION_CACHE_SCHEMA_VERSION: u32 = 3;
pub const MOD_RECOMMENDATION_METADATA_PARSER_VERSION: u32 = 3;
pub const MOD_RECOMMENDATION_CACHE_FILE: &str = "mod-recommendation-cache.json";
pub const MOD_RECOMMENDATION_RESULT_TTL_SECONDS: u64 = 6 * 60 * 60;
pub const MOD_RECOMMENDATION_METADATA_TTL_SECONDS: u64 = 24 * 60 * 60;
pub const MOD_RECOMMENDATION_VERSION_TTL_SECONDS: u64 = 6 * 60 * 60;
pub const MOD_RECOMMENDATION_HASH_FOUND_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;
pub const MOD_RECOMMENDATION_HASH_MISS_TTL_SECONDS: u64 = 60 * 60;

const MAX_CACHE_BYTES: u64 = 64 * 1024 * 1024;
const MAX_CACHED_PROJECTS: usize = 256;
const MAX_CACHED_VERSION_LISTS: usize = 1024;
const MAX_CACHED_VERSION_DETAILS: usize = 2048;
const MAX_CACHED_HASHES: usize = 4096;
const DEFAULT_MAX_CANDIDATES: usize = 10;
const MAX_CANDIDATES_LIMIT: usize = 20;
const DEFAULT_MAX_DEPTH: usize = 6;
const DEFAULT_MAX_ENTRIES: usize = 32;
const MAX_TOTAL_DOWNLOADS: usize = 48;
const MAX_REPAIR_ROUNDS: usize = 3;
const MAX_REPAIR_ATTEMPTS: usize = 12;
const MAX_REPAIR_VERSIONS_PER_PROJECT: usize = 6;
const MAX_ALTERNATIVES: usize = 12;
const MAX_CHANGELOG_CHARS: usize = 64 * 1024;
const ENGINE_VERSION: u32 = 3;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RecommendationCompatibilityStatus {
    Compatible,
    CompatibleWithDependencies,
    RequiresChanges,
    Unverified,
    Incompatible,
    Unavailable,
}

impl RecommendationCompatibilityStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Compatible => "compatible",
            Self::CompatibleWithDependencies => "compatibleWithDependencies",
            Self::RequiresChanges => "requiresChanges",
            Self::Unverified => "unverified",
            Self::Incompatible => "incompatible",
            Self::Unavailable => "unavailable",
        }
    }

    pub fn priority(self) -> u8 {
        match self {
            Self::Compatible => 0,
            Self::CompatibleWithDependencies => 1,
            Self::RequiresChanges => 2,
            Self::Unverified => 3,
            Self::Incompatible => 4,
            Self::Unavailable => 5,
        }
    }

    pub fn is_verified(self) -> bool {
        matches!(
            self,
            Self::Compatible | Self::CompatibleWithDependencies | Self::RequiresChanges
        )
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum RecommendationConfidence {
    Verified,
    High,
    Medium,
    Low,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MetadataConflictKind {
    OfficialVersionMismatch,
    ReleaseChannelMismatch,
    MinecraftConstraintMismatch,
    LoaderConstraintMismatch,
    JavaConstraintMismatch,
    DependencyConstraintMismatch,
    UnknownMetadata,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModMetadataConflict {
    pub kind: MetadataConflictKind,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub official_value: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_value: Option<String>,
    pub blocking: bool,
    pub source: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecommendationDependency {
    pub project_id: String,
    pub version_id: String,
    pub version_number: String,
    pub display_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_version: Option<String>,
    pub name: String,
    pub file_name: String,
    pub relative_path: String,
    pub download_size: u64,
    pub release_type: ModrinthVersionType,
    pub already_installed: bool,
    pub requires_replacement: bool,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModVersionAlternative {
    pub version_id: String,
    pub version_number: String,
    pub display_version: String,
    pub release_type: ModrinthVersionType,
    pub published_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog: Option<String>,
    pub is_current: bool,
    pub compatibility_status: RecommendationCompatibilityStatus,
    pub recommended: bool,
    pub recommendation_reason: String,
    pub requires_confirmation: bool,
    pub download_size: u64,
    pub is_stable: bool,
    pub is_beta: bool,
    pub is_alpha: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModVersionRecommendation {
    pub project_id: String,
    pub version_id: String,
    pub version_number: String,
    pub display_version: String,
    pub raw_version: Option<String>,
    pub release_type: ModrinthVersionType,
    pub published_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changelog: Option<String>,
    pub compatibility_status: RecommendationCompatibilityStatus,
    pub recommended: bool,
    pub recommendation_reason: String,
    pub confidence: RecommendationConfidence,
    pub requires_confirmation: bool,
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
    pub download_size: u64,
    pub plan_token: String,
    pub is_current: bool,
    pub installable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility_preview: Option<ModChangePreview>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModRecommendationReport {
    pub instance_id: String,
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minecraft_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<crate::packs::LoaderRef>,
    pub java_major: Option<u32>,
    pub side: crate::mod_dependencies::ModEnvironment,
    pub generated_at: u64,
    pub from_cache: bool,
    pub stale: bool,
    pub baseline: ModCompatibilityReport,
    pub recommended_version_id: Option<String>,
    pub candidates: Vec<ModVersionRecommendation>,
    pub warnings: Vec<String>,
    pub cache_fingerprint: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedModInstallation {
    pub instance_id: String,
    pub project_id: String,
    pub requested_version_id: Option<String>,
    pub selected: Option<ModVersionRecommendation>,
    pub plan: Option<ModrinthPlan>,
    pub installable: bool,
    pub requires_confirmation: bool,
    pub blocking_issues: Vec<ModCompatibilityIssue>,
    pub warnings: Vec<String>,
    pub from_cache: bool,
    pub stale: bool,
}

pub const MAX_MOD_BATCH_ITEMS: usize = 32;
pub const MAX_MOD_BATCH_ENTRIES: usize = 512;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModBatchItem {
    #[serde(alias = "project_id")]
    pub project_id: String,
    #[serde(default, alias = "version_id")]
    pub version_id: Option<String>,
    #[serde(default, alias = "include_beta")]
    pub include_beta: bool,
    #[serde(default, alias = "include_alpha")]
    pub include_alpha: bool,
}

impl ModBatchItem {
    pub fn new(project_id: impl Into<String>, version_id: impl Into<Option<String>>) -> Self {
        Self {
            project_id: project_id.into(),
            version_id: version_id.into(),
            include_beta: false,
            include_alpha: false,
        }
    }

    pub fn release_policy(&self) -> ModrinthReleasePolicy {
        let mut policy = ModrinthReleasePolicy::release_only();
        if self.include_beta {
            policy = policy.with_beta();
        }
        if self.include_alpha {
            policy = policy.with_prerelease();
        }
        policy
    }
}

#[derive(Clone, Debug)]
pub struct ModRecommendationRequest {
    pub instance_id: String,
    pub game_root: PathBuf,
    pub cache_root: PathBuf,
    pub environment: ModRuntimeEnvironment,
    pub compatibility_context: ModCompatibilityContext,
    pub project_id: String,
    pub requested_version_id: Option<String>,
    pub prefetched_project: Option<ModrinthProject>,
    pub prefetched_versions: Option<Vec<ModrinthVersion>>,
    pub release_policy: ModrinthReleasePolicy,
    pub refresh: bool,
    pub max_candidates: usize,
    pub max_depth: usize,
    pub max_entries: usize,
}

impl ModRecommendationRequest {
    pub fn new(
        instance_id: impl Into<String>,
        game_root: impl Into<PathBuf>,
        cache_root: impl Into<PathBuf>,
        environment: ModRuntimeEnvironment,
        project_id: impl Into<String>,
    ) -> Self {
        Self {
            instance_id: instance_id.into(),
            game_root: game_root.into(),
            cache_root: cache_root.into(),
            environment,
            compatibility_context: ModCompatibilityContext::default(),
            project_id: project_id.into(),
            requested_version_id: None,
            prefetched_project: None,
            prefetched_versions: None,
            release_policy: ModrinthReleasePolicy::release_only(),
            refresh: false,
            max_candidates: DEFAULT_MAX_CANDIDATES,
            max_depth: DEFAULT_MAX_DEPTH,
            max_entries: DEFAULT_MAX_ENTRIES,
        }
    }

    pub fn version_id(mut self, version_id: Option<String>) -> Self {
        self.requested_version_id = version_id
            .map(|version_id| version_id.trim().to_string())
            .filter(|version_id| !version_id.is_empty());
        self
    }

    pub fn prefetched_metadata(
        mut self,
        project: ModrinthProject,
        versions: Vec<ModrinthVersion>,
    ) -> Self {
        self.prefetched_project = Some(project);
        self.prefetched_versions = Some(versions);
        self
    }

    pub fn release_policy(mut self, policy: ModrinthReleasePolicy) -> Self {
        self.release_policy = policy;
        self
    }

    pub fn compatibility_context(mut self, context: ModCompatibilityContext) -> Self {
        self.compatibility_context = context;
        self
    }

    pub fn refresh(mut self, refresh: bool) -> Self {
        self.refresh = refresh;
        self
    }

    pub fn limits(mut self, max_candidates: usize, max_depth: usize, max_entries: usize) -> Self {
        self.max_candidates = max_candidates.clamp(1, MAX_CANDIDATES_LIMIT);
        self.max_depth = max_depth.clamp(1, DEFAULT_MAX_DEPTH);
        self.max_entries = max_entries.clamp(1, DEFAULT_MAX_ENTRIES);
        self
    }
}

#[derive(Clone, Debug)]
pub struct ModRecommendationProgress {
    pub phase: String,
    pub completed: u64,
    pub total: u64,
    pub message: String,
}

impl ModRecommendationProgress {
    fn new(
        phase: impl Into<String>,
        completed: u64,
        total: u64,
        message: impl Into<String>,
    ) -> Self {
        Self {
            phase: phase.into(),
            completed,
            total: total.max(1),
            message: message.into(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedArchiveMetadata {
    parser_version: u32,
    file_sha256: String,
    metadata: ModArchiveMetadata,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedRecommendation {
    checked_at: u64,
    fingerprint: String,
    report: ModRecommendationReport,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedProjectMetadata {
    checked_at: u64,
    #[serde(with = "cached_project_json")]
    project: ModrinthProject,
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

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedHashLookup {
    checked_at: u64,
    project_id: Option<String>,
    version_id: Option<String>,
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

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RecommendationCacheFile {
    schema_version: u32,
    #[serde(default)]
    metadata: BTreeMap<String, CachedArchiveMetadata>,
    #[serde(default)]
    projects: BTreeMap<String, CachedProjectMetadata>,
    #[serde(default)]
    version_lists: BTreeMap<String, CachedVersionList>,
    #[serde(default)]
    version_details: BTreeMap<String, CachedVersionDetail>,
    #[serde(default)]
    hashes: BTreeMap<String, CachedHashLookup>,
    #[serde(default)]
    recommendations: BTreeMap<String, CachedRecommendation>,
}

impl Default for RecommendationCacheFile {
    fn default() -> Self {
        Self {
            schema_version: MOD_RECOMMENDATION_CACHE_SCHEMA_VERSION,
            metadata: BTreeMap::new(),
            projects: BTreeMap::new(),
            version_lists: BTreeMap::new(),
            version_details: BTreeMap::new(),
            hashes: BTreeMap::new(),
            recommendations: BTreeMap::new(),
        }
    }
}

#[derive(Clone, Debug)]
struct CachedLookup<T> {
    value: T,
    from_cache: bool,
    stale: bool,
    warning: Option<String>,
}

struct RecommendationCache {
    path: PathBuf,
    data: RecommendationCacheFile,
    writable: bool,
    dirty: bool,
}

impl RecommendationCache {
    fn load(cache_root: &Path) -> Result<(Self, Option<String>)> {
        let path = cache_root.join(MOD_RECOMMENDATION_CACHE_FILE);
        let mut warning = None;
        if let Err(error) = validate_safe_path(&path) {
            warning = Some(format!("模组推荐缓存路径不安全，已禁用缓存：{error:#}"));
            return Ok((
                Self {
                    path,
                    data: RecommendationCacheFile::default(),
                    writable: false,
                    dirty: false,
                },
                warning,
            ));
        }
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok((
                    Self {
                        path,
                        data: RecommendationCacheFile::default(),
                        writable: true,
                        dirty: false,
                    },
                    None,
                ));
            }
            Err(error) => {
                return Ok((
                    Self {
                        path,
                        data: RecommendationCacheFile::default(),
                        writable: true,
                        dirty: false,
                    },
                    Some(format!("无法读取模组推荐缓存，将重新建立：{error}")),
                ));
            }
        };
        if is_link_or_reparse(&metadata) || !metadata.is_file() {
            warning = Some("模组推荐缓存不是普通文件，已禁用缓存".to_string());
            return Ok((
                Self {
                    path,
                    data: RecommendationCacheFile::default(),
                    writable: false,
                    dirty: false,
                },
                warning,
            ));
        }
        if metadata.len() > MAX_CACHE_BYTES {
            return Ok((
                Self {
                    path,
                    data: RecommendationCacheFile::default(),
                    writable: true,
                    dirty: false,
                },
                Some("模组推荐缓存超过大小限制，将重新建立缓存".to_string()),
            ));
        }
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) => {
                return Ok((
                    Self {
                        path,
                        data: RecommendationCacheFile::default(),
                        writable: true,
                        dirty: false,
                    },
                    Some(format!("无法读取模组推荐缓存，将重新建立：{error}")),
                ));
            }
        };
        let mut data: RecommendationCacheFile = match serde_json::from_slice(&bytes) {
            Ok(data) => data,
            Err(error) => {
                return Ok((
                    Self {
                        path,
                        data: RecommendationCacheFile::default(),
                        writable: true,
                        dirty: false,
                    },
                    Some(format!("模组推荐缓存已损坏，将重新建立：{error}")),
                ));
            }
        };
        if data.schema_version != MOD_RECOMMENDATION_CACHE_SCHEMA_VERSION {
            data = RecommendationCacheFile::default();
            warning = Some("模组推荐缓存版本不受支持，已重新建立".to_string());
        }
        data.metadata.retain(|sha256, record| {
            is_sha256(sha256)
                && record.file_sha256.eq_ignore_ascii_case(sha256)
                && record.parser_version == MOD_RECOMMENDATION_METADATA_PARSER_VERSION
        });
        data.recommendations
            .retain(|fingerprint, cached| cached.fingerprint.eq_ignore_ascii_case(fingerprint));
        data.projects
            .retain(|key, cached| !key.trim().is_empty() && cached.checked_at > 0);
        data.version_lists
            .retain(|key, cached| !key.trim().is_empty() && cached.checked_at > 0);
        data.version_details
            .retain(|key, cached| !key.trim().is_empty() && cached.checked_at > 0);
        data.hashes.retain(|hash, _| is_sha1(hash));
        Ok((
            Self {
                path,
                data,
                writable: true,
                dirty: false,
            },
            warning,
        ))
    }

    fn save(&mut self) -> Result<()> {
        if !self.dirty || !self.writable {
            return Ok(());
        }
        self.prune();
        validate_safe_path(&self.path)?;
        let parent = self.path.parent().context("模组推荐缓存路径缺少父目录")?;
        crate::paths::safe_absolute_directory(parent)
            .with_context(|| format!("创建模组推荐缓存目录 {} 失败", parent.display()))?;
        if let Ok(metadata) = fs::symlink_metadata(&self.path)
            && (is_link_or_reparse(&metadata) || !metadata.is_file())
        {
            bail!("模组推荐缓存目标不是普通文件");
        }
        let bytes = serde_json::to_vec_pretty(&self.data).context("序列化模组推荐缓存失败")?;
        if bytes.len() as u64 > MAX_CACHE_BYTES {
            bail!("模组推荐缓存超过大小限制");
        }
        let temporary = self.path.with_file_name(format!(
            "{MOD_RECOMMENDATION_CACHE_FILE}.tmp-{}-{}",
            std::process::id(),
            unix_nanos()
        ));
        let result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .with_context(|| format!("创建临时推荐缓存 {} 失败", temporary.display()))?;
            file.write_all(&bytes)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
            fs::rename(&temporary, &self.path)
                .with_context(|| format!("替换模组推荐缓存 {} 失败", self.path.display()))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
        self.dirty = false;
        Ok(())
    }

    fn prune(&mut self) {
        prune_timestamped(&mut self.data.projects, MAX_CACHED_PROJECTS, |cached| {
            cached.checked_at
        });
        prune_timestamped(
            &mut self.data.version_lists,
            MAX_CACHED_VERSION_LISTS,
            |cached| cached.checked_at,
        );
        prune_timestamped(
            &mut self.data.version_details,
            MAX_CACHED_VERSION_DETAILS,
            |cached| cached.checked_at,
        );
        prune_timestamped(&mut self.data.hashes, MAX_CACHED_HASHES, |cached| {
            cached.checked_at
        });
        if self.data.recommendations.len() > 64 {
            prune_timestamped(&mut self.data.recommendations, 64, |cached| {
                cached.checked_at
            });
        }
        if self.data.metadata.len() > 2048 {
            let mut entries = self.data.metadata.keys().cloned().collect::<Vec<_>>();
            entries.sort();
            for key in entries
                .into_iter()
                .take(self.data.metadata.len().saturating_sub(2048))
            {
                self.data.metadata.remove(&key);
            }
        }
    }

    fn metadata_for(&mut self, path: &Path, sha256: &str) -> Result<ModArchiveMetadata> {
        if let Some(cached) = self.data.metadata.get(sha256) {
            return Ok(cached.metadata.clone());
        }
        let metadata = inspect_mod_archive(path)?;
        self.data.metadata.insert(
            sha256.to_string(),
            CachedArchiveMetadata {
                parser_version: MOD_RECOMMENDATION_METADATA_PARSER_VERSION,
                file_sha256: sha256.to_string(),
                metadata: metadata.clone(),
            },
        );
        self.dirty = true;
        Ok(metadata)
    }

    fn cached_project(
        &mut self,
        client: &ModrinthClient,
        project_id: &str,
        refresh: bool,
        now: u64,
        cancel: &CancelToken,
    ) -> Result<CachedLookup<ModrinthProject>> {
        ensure_not_cancelled(cancel)?;
        let key = project_id.trim().to_ascii_lowercase();
        let previous = self.data.projects.get(&key).cloned();
        if !refresh
            && let Some(previous) = &previous
            && is_fresh(
                previous.checked_at,
                now,
                MOD_RECOMMENDATION_METADATA_TTL_SECONDS,
            )
            && previous.project.id.eq_ignore_ascii_case(project_id)
        {
            return Ok(CachedLookup {
                value: previous.project.clone(),
                from_cache: true,
                stale: false,
                warning: None,
            });
        }
        let project = match client.project_with_cancel(project_id, cancel) {
            Ok(project) => project,
            Err(error) if is_cancelled_modrinth(&error) => return Err(error.into_anyhow()),
            Err(error) => {
                let message = format!("读取 Modrinth 项目 {project_id} 元数据失败：{error}");
                if let Some(previous) = previous {
                    return Ok(CachedLookup {
                        value: previous.project,
                        from_cache: true,
                        stale: true,
                        warning: Some(format!("{message}；已使用上次缓存的项目信息")),
                    });
                }
                return Err(error.into_anyhow()).context(message);
            }
        };
        if !project.id.eq_ignore_ascii_case(project_id) {
            bail!("Modrinth 返回了与请求不匹配的项目 ID：{project_id}");
        }
        self.data.projects.insert(
            key,
            CachedProjectMetadata {
                checked_at: now,
                project: project.clone(),
            },
        );
        self.dirty = true;
        Ok(CachedLookup {
            value: project,
            from_cache: false,
            stale: false,
            warning: None,
        })
    }

    fn cached_versions(
        &mut self,
        client: &ModrinthClient,
        project_id: &str,
        filter: &ModrinthVersionFilter,
        refresh: bool,
        now: u64,
        cancel: &CancelToken,
    ) -> Result<CachedLookup<Vec<ModrinthVersion>>> {
        ensure_not_cancelled(cancel)?;
        let key = format!(
            "{}|{}|{}",
            project_id.trim().to_ascii_lowercase(),
            filter.game_versions.join(","),
            filter.loaders.join(",")
        );
        let previous = self.data.version_lists.get(&key).cloned();
        if !refresh
            && let Some(previous) = &previous
            && is_fresh(
                previous.checked_at,
                now,
                MOD_RECOMMENDATION_VERSION_TTL_SECONDS,
            )
        {
            return Ok(CachedLookup {
                value: previous.versions.clone(),
                from_cache: true,
                stale: false,
                warning: None,
            });
        }
        let versions = match client.versions_with_cancel(project_id, filter, cancel) {
            Ok(versions) => versions,
            Err(error) if is_cancelled_modrinth(&error) => return Err(error.into_anyhow()),
            Err(error) => {
                let message = format!("读取项目 {project_id} 的版本列表失败：{error}");
                if let Some(previous) = previous {
                    return Ok(CachedLookup {
                        value: previous.versions,
                        from_cache: true,
                        stale: true,
                        warning: Some(format!("{message}；已使用上次缓存的版本列表")),
                    });
                }
                return Err(error.into_anyhow()).context(message);
            }
        };
        if versions.iter().any(|version| {
            !version.project_id.eq_ignore_ascii_case(project_id)
                || version.id.trim().is_empty()
                || version.id.chars().any(char::is_whitespace)
        }) {
            if let Some(previous) = previous {
                return Ok(CachedLookup {
                    value: previous.versions,
                    from_cache: true,
                    stale: true,
                    warning: Some(format!(
                        "Modrinth 返回了不属于项目 {project_id} 的版本数据；已使用上次缓存"
                    )),
                });
            }
            bail!("Modrinth 返回了不属于项目 {project_id} 的版本数据");
        }
        self.data.version_lists.insert(
            key,
            CachedVersionList {
                checked_at: now,
                versions: versions.clone(),
            },
        );
        self.dirty = true;
        Ok(CachedLookup {
            value: versions,
            from_cache: false,
            stale: false,
            warning: None,
        })
    }

    fn cached_version(
        &mut self,
        client: &ModrinthClient,
        project_id: Option<&str>,
        version_id: &str,
        refresh: bool,
        now: u64,
        cancel: &CancelToken,
    ) -> Result<CachedLookup<ModrinthVersion>> {
        ensure_not_cancelled(cancel)?;
        let key = version_id.trim().to_ascii_lowercase();
        let previous = self.data.version_details.get(&key).cloned();
        if !refresh
            && let Some(previous) = &previous
            && is_fresh(
                previous.checked_at,
                now,
                MOD_RECOMMENDATION_VERSION_TTL_SECONDS,
            )
            && previous.version.id.eq_ignore_ascii_case(version_id)
            && project_id.is_none_or(|project_id| {
                previous.version.project_id.eq_ignore_ascii_case(project_id)
            })
        {
            return Ok(CachedLookup {
                value: previous.version.clone(),
                from_cache: true,
                stale: false,
                warning: None,
            });
        }
        let version = match client.version_with_cancel(version_id, cancel) {
            Ok(version) => version,
            Err(error) if is_cancelled_modrinth(&error) => return Err(error.into_anyhow()),
            Err(error) => {
                let message = format!("读取 Modrinth 版本 {version_id} 详情失败：{error}");
                if let Some(previous) = previous
                    && previous.version.id.eq_ignore_ascii_case(version_id)
                    && project_id.is_none_or(|project_id| {
                        previous.version.project_id.eq_ignore_ascii_case(project_id)
                    })
                {
                    return Ok(CachedLookup {
                        value: previous.version,
                        from_cache: true,
                        stale: true,
                        warning: Some(format!("{message}；已使用上次缓存的版本详情")),
                    });
                }
                return Err(error.into_anyhow()).context(message);
            }
        };
        if let Some(project_id) = project_id
            && !version.project_id.eq_ignore_ascii_case(project_id)
        {
            self.data.version_details.remove(&key);
            self.dirty = true;
            bail!("Modrinth 版本 {version_id} 不属于项目 {project_id}");
        }
        if !version.id.eq_ignore_ascii_case(version_id) {
            self.data.version_details.remove(&key);
            self.dirty = true;
            bail!(
                "Modrinth 返回的版本 ID {} 与请求的 {version_id} 不一致",
                version.id
            );
        }
        self.data.version_details.insert(
            key,
            CachedVersionDetail {
                checked_at: now,
                version: version.clone(),
            },
        );
        self.dirty = true;
        Ok(CachedLookup {
            value: version,
            from_cache: false,
            stale: false,
            warning: None,
        })
    }

    fn resolve_unmanaged_hashes(
        &mut self,
        client: &ModrinthClient,
        unmanaged_sha1: &BTreeMap<String, String>,
        refresh: bool,
        now: u64,
        cancel: &CancelToken,
    ) -> Result<CachedLookup<BTreeMap<String, ModrinthVersion>>> {
        ensure_not_cancelled(cancel)?;
        let mut targets = BTreeMap::<String, (Option<String>, Option<String>)>::new();
        let mut hashes_to_fetch = BTreeSet::new();
        let mut from_cache = !unmanaged_sha1.is_empty();
        let mut stale = false;
        let mut warnings = Vec::new();
        for sha1 in unmanaged_sha1.values() {
            let hash = sha1.trim().to_ascii_lowercase();
            if !is_sha1(&hash) {
                continue;
            }
            if let Some(previous) = self.data.hashes.get(&hash) {
                let ttl = if previous.project_id.is_some() && previous.version_id.is_some() {
                    MOD_RECOMMENDATION_HASH_FOUND_TTL_SECONDS
                } else {
                    MOD_RECOMMENDATION_HASH_MISS_TTL_SECONDS
                };
                if !refresh && is_fresh(previous.checked_at, now, ttl) {
                    targets.insert(
                        hash,
                        (previous.project_id.clone(), previous.version_id.clone()),
                    );
                    continue;
                }
                targets.insert(
                    hash.clone(),
                    (previous.project_id.clone(), previous.version_id.clone()),
                );
            }
            from_cache = false;
            hashes_to_fetch.insert(hash);
        }
        for chunk in hashes_to_fetch
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .chunks(64)
        {
            ensure_not_cancelled(cancel)?;
            match client.version_files_by_sha1_with_cancel(chunk, cancel) {
                Ok(found) => {
                    for hash in chunk {
                        let version = found.get(hash);
                        let project_id = version.map(|version| version.project_id.clone());
                        let version_id = version.map(|version| version.id.clone());
                        targets.insert(hash.clone(), (project_id.clone(), version_id.clone()));
                        self.data.hashes.insert(
                            hash.clone(),
                            CachedHashLookup {
                                checked_at: now,
                                project_id,
                                version_id,
                            },
                        );
                    }
                    self.dirty = true;
                }
                Err(error) if is_cancelled_modrinth(&error) => {
                    return Err(error.into_anyhow());
                }
                Err(error) => {
                    warnings.push(format!(
                        "通过 Modrinth 文件摘要识别手动导入模组失败：{error}"
                    ));
                    stale = true;
                    targets.retain(|_, (project, version)| project.is_some() && version.is_some());
                }
            }
        }
        let mut versions = BTreeMap::new();
        for (path, sha1) in unmanaged_sha1 {
            let Some((Some(project_id), Some(version_id))) =
                targets.get(&sha1.trim().to_ascii_lowercase())
            else {
                continue;
            };
            match self.cached_version(client, Some(project_id), version_id, refresh, now, cancel) {
                Ok(lookup) => {
                    from_cache &= lookup.from_cache;
                    stale |= lookup.stale;
                    if let Some(warning) = lookup.warning {
                        warnings.push(warning);
                    }
                    versions.insert(path.to_ascii_lowercase(), lookup.value);
                }
                Err(error) if is_cancelled_error(&error) => return Err(error),
                Err(error) => {
                    stale = true;
                    warnings.push(format!(
                        "读取手动导入模组的 Modrinth 版本详情失败：{error:#}"
                    ));
                }
            }
        }
        Ok(CachedLookup {
            value: versions,
            from_cache,
            stale,
            warning: (!warnings.is_empty()).then(|| warnings.join("；")),
        })
    }
}

fn prune_timestamped<T>(
    values: &mut BTreeMap<String, T>,
    limit: usize,
    timestamp: impl Fn(&T) -> u64,
) {
    if values.len() <= limit {
        return;
    }
    let mut entries = values
        .iter()
        .map(|(key, value)| (timestamp(value), key.clone()))
        .collect::<Vec<_>>();
    entries.sort();
    for (_, key) in entries.into_iter().take(values.len().saturating_sub(limit)) {
        values.remove(&key);
    }
}

fn validate_safe_path(path: &Path) -> Result<()> {
    if !path.is_absolute() {
        bail!("路径必须是绝对路径：{}", path.display());
    }
    let mut current = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => current.push(component.as_os_str()),
            Component::Normal(_) => {
                current.push(component.as_os_str());
                match fs::symlink_metadata(&current) {
                    Ok(metadata) if is_link_or_reparse(&metadata) => {
                        bail!("路径包含符号链接或重解析点：{}", current.display());
                    }
                    Ok(metadata) if current != path && !metadata.is_dir() => {
                        bail!("路径中的父级不是目录：{}", current.display());
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("检查路径 {} 失败", current.display()));
                    }
                }
            }
            Component::CurDir | Component::ParentDir => {
                bail!("路径包含非法组件：{}", path.display())
            }
        }
    }
    Ok(())
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn is_sha1(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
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

fn bounded_changelog(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.chars().take(MAX_CHANGELOG_CHARS).collect())
}

fn ensure_not_cancelled(cancel: &CancelToken) -> anyhow::Result<()> {
    cancel.check()
}

fn requested_version_id(request: &ModRecommendationRequest) -> Option<&str> {
    request
        .requested_version_id
        .as_deref()
        .map(str::trim)
        .filter(|version_id| !version_id.is_empty())
}

fn is_cancelled_modrinth(error: &crate::modrinth::ModrinthError) -> bool {
    error.code() == TaskErrorCode::Cancelled
}

fn loader_slug(loader: Option<&crate::packs::LoaderRef>) -> Option<&'static str> {
    match loader.map(|loader| loader.kind) {
        Some(LoaderKind::Fabric) => Some("fabric"),
        Some(LoaderKind::Forge) => Some("forge"),
        Some(LoaderKind::NeoForge) => Some("neoforge"),
        Some(LoaderKind::Quilt) => Some("quilt"),
        None | Some(LoaderKind::Vanilla) => None,
    }
}

fn extract_numeric_tokens(value: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    for character in value.chars() {
        if character.is_ascii_digit() || character == '.' {
            current.push(character);
        } else if !current.is_empty() {
            let token = current.trim_matches('.').to_string();
            if !token.is_empty() {
                tokens.push(token);
            }
            current.clear();
        }
    }
    let token = current.trim_matches('.').to_string();
    if !token.is_empty() {
        tokens.push(token);
    }
    tokens
}

fn leading_numeric_version(value: &str) -> Option<String> {
    let value = value.trim();
    let value = value
        .strip_prefix('v')
        .or_else(|| value.strip_prefix('V'))
        .filter(|stripped| stripped.starts_with(|character: char| character.is_ascii_digit()))
        .unwrap_or(value);
    let mut end = 0;
    for (index, character) in value.char_indices() {
        if character.is_ascii_digit() || character == '.' {
            end = index + character.len_utf8();
        } else {
            break;
        }
    }
    let token = value[..end].trim_matches('.');
    if token.is_empty()
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
        || !token.bytes().any(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    Some(token.to_string())
}

fn strip_prefix_ignore_ascii_case(value: &str, prefix: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let prefix = prefix.to_ascii_lowercase();
    lower
        .strip_prefix(&prefix)
        .map(|remainder| value[value.len() - remainder.len()..].to_string())
}

fn normalized_mod_version_core(value: &str, minecraft_version: Option<&str>) -> Option<String> {
    let normalized = normalized_comparable_version(value, minecraft_version, None)?;
    if let Some(core) = leading_numeric_version(&normalized) {
        return Some(core);
    }
    let tokens = extract_numeric_tokens(&normalized);
    if let Some(minecraft_version) = minecraft_version {
        tokens
            .iter()
            .find(|token| !token.eq_ignore_ascii_case(minecraft_version.trim()))
            .cloned()
            .or_else(|| tokens.first().cloned())
    } else {
        tokens.into_iter().find(|token| token != "1")
    }
}

fn display_version(version: &ModrinthVersion, minecraft_version: Option<&str>) -> String {
    normalized_mod_version_core(&version.version_number, minecraft_version)
        .unwrap_or_else(|| version.version_number.trim().to_string())
}

fn strip_suffix_ignore_ascii_case(value: &str, suffix: &str) -> Option<String> {
    let lower = value.to_ascii_lowercase();
    let suffix = suffix.to_ascii_lowercase();
    lower
        .strip_suffix(&suffix)
        .map(|prefix| value[..prefix.len()].to_string())
}

fn normalized_comparable_version(
    value: &str,
    minecraft_version: Option<&str>,
    loader: Option<&str>,
) -> Option<String> {
    let mut normalized = value.trim();
    if let Some(stripped) = normalized
        .strip_prefix('v')
        .or_else(|| normalized.strip_prefix('V'))
        && stripped.starts_with(|character: char| character.is_ascii_digit())
    {
        normalized = stripped;
    }
    normalized = normalized.split('+').next().unwrap_or(normalized);
    let mut normalized = normalized.trim().to_string();
    let suffixes = loader
        .into_iter()
        .map(|loader| format!("-{loader}"))
        .chain([
            "-neoforge".to_string(),
            "-forge".to_string(),
            "-fabric".to_string(),
            "-quilt".to_string(),
        ])
        .collect::<Vec<_>>();
    for suffix in &suffixes {
        if let Some(stripped) = strip_suffix_ignore_ascii_case(&normalized, suffix)
            && !stripped.is_empty()
        {
            normalized = stripped;
            break;
        }
    }
    if let Some(minecraft_version) = minecraft_version
        && !minecraft_version.trim().is_empty()
    {
        let minecraft_version = minecraft_version.trim();
        for suffix in [
            format!("-mc{minecraft_version}"),
            format!(".mc{minecraft_version}"),
            format!("-{minecraft_version}"),
        ] {
            if let Some(stripped) = strip_suffix_ignore_ascii_case(&normalized, &suffix)
                && !stripped.is_empty()
            {
                normalized = stripped;
                break;
            }
        }
        for prefix in [
            format!("mc{minecraft_version}"),
            format!("mc-{minecraft_version}"),
            minecraft_version.to_string(),
        ] {
            let Some(remainder) = strip_prefix_ignore_ascii_case(&normalized, &prefix) else {
                continue;
            };
            let candidate = if remainder.starts_with(['-', '_', ' ']) {
                Some(remainder.trim_start_matches(['-', '_', ' ']))
            } else if remainder.starts_with('.') {
                let mut end = 0;
                for (index, character) in remainder.char_indices() {
                    if character.is_ascii_digit() || character == '.' {
                        end = index + character.len_utf8();
                    } else {
                        break;
                    }
                }
                let rest = &remainder[end..];
                (end > 1 && rest.starts_with(['-', '_', ' ']))
                    .then(|| rest.trim_start_matches(['-', '_', ' ']))
            } else {
                None
            };
            if let Some(trimmed) = candidate
                && !trimmed.is_empty()
                && !starts_with_release_marker(trimmed)
            {
                normalized = trimmed.to_string();
                break;
            }
        }
    }
    let normalized = normalized.trim_matches('-').trim();
    (!normalized.is_empty()).then(|| normalized.to_string())
}

fn starts_with_release_marker(value: &str) -> bool {
    let head = value
        .split(|character: char| !character.is_ascii_alphanumeric())
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    ["snapshot", "alpha", "beta", "rc", "pre", "dev"]
        .iter()
        .any(|marker| {
            head == *marker
                || head.strip_prefix(marker).is_some_and(|rest| {
                    !rest.is_empty() && rest.bytes().all(|byte| byte.is_ascii_digit())
                })
        })
}

pub(crate) fn effective_channel(version: &ModrinthVersion) -> ModrinthVersionType {
    if version.version_type != ModrinthVersionType::Release {
        return version.version_type;
    }
    let markers = release_markers(&version.version_number);
    if markers.contains("alpha") || markers.contains("snapshot") || markers.contains("dev") {
        ModrinthVersionType::Alpha
    } else if !markers.is_empty() {
        ModrinthVersionType::Beta
    } else {
        ModrinthVersionType::Release
    }
}

fn release_markers(value: &str) -> BTreeSet<&'static str> {
    let lower = value.to_ascii_lowercase();
    let mut markers = BTreeSet::new();
    for marker in ["snapshot", "alpha", "beta", "rc", "pre", "dev"] {
        if lower
            .split(|character: char| !character.is_ascii_alphanumeric())
            .any(|part| {
                part == marker
                    || part.strip_prefix(marker).is_some_and(|remainder| {
                        !remainder.is_empty() && remainder.bytes().all(|byte| byte.is_ascii_digit())
                    })
            })
        {
            markers.insert(marker);
        }
    }
    markers
}

fn parse_rfc3339_seconds(value: &str) -> Option<i64> {
    let value = value.trim();
    let bytes = value.as_bytes();
    if bytes.len() < 20
        || bytes.get(4) != Some(&b'-')
        || bytes.get(7) != Some(&b'-')
        || !matches!(bytes.get(10), Some(b'T' | b't' | b' '))
        || bytes.get(13) != Some(&b':')
        || bytes.get(16) != Some(&b':')
    {
        return None;
    }
    let parse = |start: usize, end: usize| -> Option<i64> {
        let text = value.get(start..end)?;
        text.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| text.parse().ok())
            .flatten()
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
    let mut position = 19;
    if bytes.get(position) == Some(&b'.') {
        position += 1;
        let digits_start = position;
        while bytes.get(position).is_some_and(u8::is_ascii_digit) {
            position += 1;
        }
        if position == digits_start {
            return None;
        }
    }
    let offset = match bytes.get(position) {
        Some(b'Z' | b'z') if position + 1 == bytes.len() => 0,
        Some(b'+' | b'-') if position + 6 == bytes.len() && bytes[position + 3] == b':' => {
            let hour = parse(position + 1, position + 3)?;
            let minute = parse(position + 4, position + 6)?;
            if hour > 23 || minute > 59 {
                return None;
            }
            let seconds = hour * 3600 + minute * 60;
            if bytes[position] == b'+' {
                -seconds
            } else {
                seconds
            }
        }
        _ => return None,
    };
    let mut year = year;
    year -= i64::from(month <= 2);
    let era = (if year >= 0 { year } else { year - 399 }) / 400;
    let year_of_era = year - era * 400;
    let month_prime = month + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * month_prime + 2) / 5 + day - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era * 146_097 + day_of_era - 719_468;
    Some(days * 86_400 + hour * 3600 + minute * 60 + second + offset)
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

fn compare_official_versions(
    left: &ModrinthVersion,
    right: &ModrinthVersion,
    minecraft_version: Option<&str>,
    loader: Option<&str>,
) -> Option<Ordering> {
    let left_comparable =
        normalized_comparable_version(&left.version_number, minecraft_version, loader);
    let right_comparable =
        normalized_comparable_version(&right.version_number, minecraft_version, loader);
    let version_order = match (&left_comparable, &right_comparable) {
        (Some(left), Some(right)) => crate::mod_dependencies::compare_versions(
            crate::mod_dependencies::VersionRangeScheme::Maven,
            left,
            right,
        ),
        _ if left
            .version_number
            .trim()
            .eq_ignore_ascii_case(right.version_number.trim()) =>
        {
            Some(Ordering::Equal)
        }
        _ => None,
    };
    version_order?;
    let left_time = parse_rfc3339_seconds(&left.date_published);
    let right_time = parse_rfc3339_seconds(&right.date_published);
    match (version_order, left_time, right_time) {
        (Some(Ordering::Less | Ordering::Greater), _, _) => version_order,
        (_, Some(left), Some(right)) => Some(left.cmp(&right)),
        _ => version_order,
    }
}

fn sort_candidate_versions(
    versions: &mut [ModrinthVersion],
    minecraft_version: Option<&str>,
    loader: Option<&str>,
) {
    versions.sort_by(|left, right| {
        let left_release = left.version_type == ModrinthVersionType::Release;
        let right_release = right.version_type == ModrinthVersionType::Release;
        right_release
            .cmp(&left_release)
            .then_with(
                || match compare_official_versions(right, left, minecraft_version, loader) {
                    Some(ordering) => ordering,
                    None => match (
                        parse_rfc3339_seconds(&right.date_published),
                        parse_rfc3339_seconds(&left.date_published),
                    ) {
                        (Some(right), Some(left)) => right.cmp(&left),
                        _ => Ordering::Equal,
                    },
                },
            )
            .then_with(|| right.date_published.cmp(&left.date_published))
            .then_with(|| right.id.cmp(&left.id))
    });
}

fn version_is_officially_compatible(
    version: &ModrinthVersion,
    environment: &ModRuntimeEnvironment,
) -> bool {
    let Some(loader) = loader_slug(environment.loader.as_ref()) else {
        return false;
    };
    let Some(game_version) = environment.minecraft_version.as_deref() else {
        return false;
    };
    version
        .game_versions
        .iter()
        .any(|value| value.eq_ignore_ascii_case(game_version))
        && version
            .loaders
            .iter()
            .any(|value| value.eq_ignore_ascii_case(loader))
        && primary_file(version).is_some()
}

fn instance_fingerprint(
    request: &ModRecommendationRequest,
    scan: &ModScanReport,
    installed: &ModrinthInstalledMods,
) -> String {
    let mut hasher = Sha256::new();
    let mut hash_field = |value: &[u8]| {
        hasher.update((value.len() as u64).to_le_bytes());
        hasher.update(value);
    };
    hash_field(&ENGINE_VERSION.to_le_bytes());
    hash_field(&MOD_RECOMMENDATION_CACHE_SCHEMA_VERSION.to_le_bytes());
    hash_field(&MOD_RECOMMENDATION_METADATA_PARSER_VERSION.to_le_bytes());
    hash_field(request.instance_id.as_bytes());
    hash_field(request.environment.instance_id.as_bytes());
    hash_field(request.game_root.as_os_str().to_string_lossy().as_bytes());
    hash_field(
        request
            .environment
            .minecraft_version
            .as_deref()
            .unwrap_or_default()
            .as_bytes(),
    );
    hash_field(
        request
            .environment
            .loader
            .as_ref()
            .map(|loader| format!("{:?}:{}", loader.kind, loader.version))
            .unwrap_or_default()
            .as_bytes(),
    );
    hash_field(format!("{:?}", request.environment.side).as_bytes());
    hash_field(
        request
            .environment
            .java_major
            .map(|major| major.to_string())
            .unwrap_or_default()
            .as_bytes(),
    );
    hash_field(&[u8::from(request.release_policy.beta)]);
    hash_field(&[u8::from(request.release_policy.alpha)]);
    hash_field(request.project_id.as_bytes());
    hash_field(requested_version_id(request).unwrap_or_default().as_bytes());
    hash_field(&(request.max_candidates as u64).to_le_bytes());
    hash_field(&(request.max_depth as u64).to_le_bytes());
    hash_field(&(request.max_entries as u64).to_le_bytes());
    hash_field(&serde_json::to_vec(&request.compatibility_context).unwrap_or_default());
    for installed_mod in &scan.mods {
        hash_field(installed_mod.relative_path.as_bytes());
        hash_field(installed_mod.sha256.as_bytes());
        hash_field(&[u8::from(installed_mod.enabled)]);
        hash_field(format!("{:?}", installed_mod.source).as_bytes());
        hash_field(&[u8::from(installed_mod.modified)]);
    }
    let mut projects = installed.projects.iter().collect::<Vec<_>>();
    projects.sort();
    for (project, version) in projects {
        hash_field(project.as_bytes());
        hash_field(version.as_bytes());
    }
    hex::encode(hasher.finalize())
}

#[derive(Clone, Debug)]
struct ArtifactInfo {
    project_id: String,
    version_id: String,
    path: PathBuf,
    metadata: ModArchiveMetadata,
    primary_mod_id: Option<String>,
    raw_version: Option<String>,
}

impl ArtifactInfo {
    fn top_level_mod_ids(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for manifest in &self.metadata.manifests {
            for metadata in &manifest.mods {
                let mod_id = metadata.mod_id.trim();
                if !mod_id.is_empty()
                    && !ids
                        .iter()
                        .any(|existing: &String| existing.eq_ignore_ascii_case(mod_id))
                {
                    ids.push(mod_id.to_string());
                }
            }
        }
        ids
    }
}

#[derive(Clone, Debug)]
struct PlannedArtifact {
    version: ModrinthVersion,
    relative_path: String,
    artifact: ArtifactInfo,
}

#[derive(Clone, Debug)]
struct CandidateEvaluation {
    recommendation: ModVersionRecommendation,
    plan: Option<ModrinthPlan>,
}

fn plan_options(request: &ModRecommendationRequest) -> ModrinthPlanOptions {
    let loader = loader_slug(request.environment.loader.as_ref()).unwrap_or("unknown");
    let mut options = ModrinthPlanOptions::new(
        request
            .environment
            .minecraft_version
            .clone()
            .unwrap_or_default(),
        loader,
    )
    .release_policy(request.release_policy)
    .limits(request.max_depth, request.max_entries);
    options.java_major = request.environment.java_major;
    options.loader_version = request
        .environment
        .loader
        .as_ref()
        .map(|loader| loader.version.clone());
    options.side = request.environment.side;
    options
}

fn build_base_context(
    request: &ModRecommendationRequest,
    scan: &ModScanReport,
    installed: &ModrinthInstalledMods,
    manual_versions: &BTreeMap<String, ModrinthVersion>,
) -> ModCompatibilityContext {
    let mut context = request.compatibility_context.clone();
    for installed_mod in &scan.mods {
        if let ModSource::Modrinth {
            project_id,
            version_id,
        } = &installed_mod.source
        {
            let mapping = ModrinthProjectMapping {
                mod_id: installed_mod.mod_id.clone(),
                project_id: project_id.clone(),
                version_id: (!version_id.trim().is_empty()).then(|| version_id.clone()),
                source: ModrinthMappingSource::ModrinthOwnership,
            };
            if !context.trusted_project_mappings.iter().any(|existing| {
                existing.mod_id.eq_ignore_ascii_case(&mapping.mod_id)
                    && existing
                        .project_id
                        .eq_ignore_ascii_case(&mapping.project_id)
            }) {
                context.trusted_project_mappings.push(mapping);
            }
        }
    }
    for (project_id, version_id) in &installed.projects {
        if !context
            .trusted_project_mappings
            .iter()
            .any(|mapping| mapping.project_id.eq_ignore_ascii_case(project_id))
            && let Some(installed_mod) = scan.mods.iter().find(|installed_mod| {
                installed_mod
                    .source
                    .clone()
                    .modrinth_project_id()
                    .is_some_and(|id| id.eq_ignore_ascii_case(project_id))
            })
        {
            context
                .trusted_project_mappings
                .push(ModrinthProjectMapping {
                    mod_id: installed_mod.mod_id.clone(),
                    project_id: project_id.clone(),
                    version_id: (!version_id.trim().is_empty()).then(|| version_id.clone()),
                    source: ModrinthMappingSource::ModrinthOwnership,
                });
        }
    }
    for (relative_path, version) in manual_versions {
        let Some(installed_mod) = scan.mods.iter().find(|installed_mod| {
            installed_mod
                .relative_path
                .eq_ignore_ascii_case(relative_path)
        }) else {
            continue;
        };
        for mod_id in std::iter::once(&installed_mod.mod_id)
            .chain(installed_mod.mod_ids.iter())
            .filter(|mod_id| !mod_id.trim().is_empty())
        {
            let mapping = ModrinthProjectMapping {
                mod_id: mod_id.clone(),
                project_id: version.project_id.clone(),
                version_id: Some(version.id.clone()),
                source: ModrinthMappingSource::OfficialMetadata,
            };
            if !context.trusted_project_mappings.iter().any(|existing| {
                existing.mod_id.eq_ignore_ascii_case(&mapping.mod_id)
                    && existing
                        .project_id
                        .eq_ignore_ascii_case(&mapping.project_id)
            }) {
                context.trusted_project_mappings.push(mapping);
            }
        }
        let metadata =
            ModrinthOfficialMetadata::from_modrinth_version(installed_mod.mod_id.clone(), version);
        if !context.official_metadata.iter().any(|existing| {
            existing
                .provider_mod_id
                .eq_ignore_ascii_case(&metadata.provider_mod_id)
                && existing.version_id == metadata.version_id
        }) {
            context.official_metadata.push(metadata);
        }
    }
    context
}

fn manual_version_hashes(
    scan: &ModScanReport,
    installed: &ModrinthInstalledMods,
    context: &ModCompatibilityContext,
) -> BTreeMap<String, String> {
    installed
        .unmanaged_sha1
        .iter()
        .filter(|(path, _)| {
            scan.mods.iter().any(|installed_mod| {
                if !installed_mod.relative_path.eq_ignore_ascii_case(path)
                    || !matches!(installed_mod.source, ModSource::Player | ModSource::Unknown)
                {
                    return false;
                }
                let already_mapped = context.trusted_project_mappings.iter().any(|mapping| {
                    std::iter::once(&installed_mod.mod_id)
                        .chain(installed_mod.mod_ids.iter())
                        .any(|mod_id| mod_id.eq_ignore_ascii_case(&mapping.mod_id))
                });
                !already_mapped
            })
        })
        .map(|(path, hash)| (path.to_ascii_lowercase(), hash.clone()))
        .collect()
}

fn manual_projects_by_mod_id(
    scan: &ModScanReport,
    manual_versions: &BTreeMap<String, ModrinthVersion>,
) -> HashMap<String, String> {
    let mut projects = HashMap::new();
    for (relative_path, version) in manual_versions {
        let Some(installed_mod) = scan.mods.iter().find(|installed_mod| {
            installed_mod
                .relative_path
                .eq_ignore_ascii_case(relative_path)
        }) else {
            continue;
        };
        for mod_id in std::iter::once(&installed_mod.mod_id)
            .chain(installed_mod.mod_ids.iter())
            .filter(|mod_id| !mod_id.trim().is_empty())
        {
            projects.insert(mod_id.to_ascii_lowercase(), version.project_id.clone());
        }
    }
    projects
}

fn populate_known_unmanaged(
    installed: &mut ModrinthInstalledMods,
    scan: &ModScanReport,
    manual_versions: &BTreeMap<String, ModrinthVersion>,
    context: &ModCompatibilityContext,
) {
    let mut known = BTreeMap::new();
    for path in &installed.unmanaged_paths {
        if let Some(version) = manual_versions.get(path) {
            known.insert(
                path.clone(),
                (version.project_id.clone(), version.id.clone()),
            );
            continue;
        }
        let Some(installed_mod) = scan.mods.iter().find(|installed_mod| {
            installed_mod.relative_path.eq_ignore_ascii_case(path)
                && matches!(installed_mod.source, ModSource::Player | ModSource::Unknown)
        }) else {
            continue;
        };
        let mapping = context.trusted_project_mappings.iter().find(|mapping| {
            mapping
                .version_id
                .as_deref()
                .is_some_and(|version| !version.is_empty())
                && std::iter::once(&installed_mod.mod_id)
                    .chain(installed_mod.mod_ids.iter())
                    .any(|mod_id| mod_id.eq_ignore_ascii_case(&mapping.mod_id))
        });
        if let Some(mapping) = mapping
            && let Some(version_id) = mapping.version_id.as_ref()
        {
            known.insert(
                path.clone(),
                (mapping.project_id.clone(), version_id.clone()),
            );
        }
    }
    installed.known_unmanaged = known;
}

trait ModSourceProjectExt {
    fn modrinth_project_id(&self) -> Option<&str>;
}

impl ModSourceProjectExt for ModSource {
    fn modrinth_project_id(&self) -> Option<&str> {
        match self {
            ModSource::Modrinth { project_id, .. } => Some(project_id),
            _ => None,
        }
    }
}

fn extend_context_with_artifacts(
    context: &mut ModCompatibilityContext,
    artifacts: &[PlannedArtifact],
    versions: &BTreeMap<String, ModrinthVersion>,
) {
    for planned in artifacts {
        for mod_id in planned.artifact.top_level_mod_ids() {
            let mapping = ModrinthProjectMapping {
                mod_id: mod_id.clone(),
                project_id: planned.artifact.project_id.clone(),
                version_id: Some(planned.artifact.version_id.clone()),
                source: ModrinthMappingSource::OfficialMetadata,
            };
            if !context.trusted_project_mappings.iter().any(|existing| {
                existing.mod_id.eq_ignore_ascii_case(&mapping.mod_id)
                    && existing
                        .project_id
                        .eq_ignore_ascii_case(&mapping.project_id)
            }) {
                context.trusted_project_mappings.push(mapping);
            }
            if let Some(version) = versions.get(&planned.version.id.to_ascii_lowercase()) {
                let metadata =
                    ModrinthOfficialMetadata::from_modrinth_version(mod_id.clone(), version);
                if !context.official_metadata.iter().any(|existing| {
                    existing
                        .provider_mod_id
                        .eq_ignore_ascii_case(&metadata.provider_mod_id)
                        && existing.version_id == metadata.version_id
                }) {
                    context.official_metadata.push(metadata);
                }
            }
        }
    }
}

fn metadata_for_artifact(
    cache: &mut RecommendationCache,
    path: &Path,
    sha256: &str,
) -> Result<ModArchiveMetadata> {
    cache.metadata_for(path, sha256)
}

fn inspect_artifact(
    path: &Path,
    metadata: ModArchiveMetadata,
    project_id: &str,
    version_id: &str,
    runtime_loader: Option<LoaderKind>,
) -> ArtifactInfo {
    let preferred = metadata
        .manifests
        .iter()
        .find(|manifest| runtime_loader.is_some_and(|loader| manifest.loader == loader))
        .or_else(|| metadata.manifests.first());
    let primary = preferred.and_then(|manifest| manifest.mods.first());
    let primary_mod_id = primary.map(|metadata| metadata.mod_id.clone());
    let raw_version = primary.and_then(|metadata| metadata.version.clone());
    ArtifactInfo {
        project_id: project_id.to_string(),
        version_id: version_id.to_string(),
        path: path.to_path_buf(),
        metadata,
        primary_mod_id,
        raw_version,
    }
}

fn download_planned_artifact(
    client: &ModrinthClient,
    request: &ModRecommendationRequest,
    cache: &mut RecommendationCache,
    version: &ModrinthVersion,
    file: &ModrinthFile,
    relative_path: &str,
    cancel: &CancelToken,
) -> Result<PlannedArtifact> {
    ensure_not_cancelled(cancel)?;
    let path = client
        .cache_version_file(&request.cache_root, version, file, cancel, |_progress| {})
        .map_err(|error| error.into_anyhow())
        .with_context(|| format!("缓存 Modrinth 候选文件 {} 失败", file.filename))?;
    let sha256 = download::hash_file_sha256_with_cancel(&path, cancel)
        .with_context(|| format!("计算候选文件摘要 {} 失败", file.filename))?;
    let metadata = metadata_for_artifact(cache, &path, &sha256)?;
    let artifact = inspect_artifact(
        &path,
        metadata,
        &version.project_id,
        &version.id,
        request
            .environment
            .loader
            .as_ref()
            .map(|loader| loader.kind),
    );
    Ok(PlannedArtifact {
        version: version.clone(),
        relative_path: relative_path.to_string(),
        artifact,
    })
}

fn installed_planned_artifact(
    request: &ModRecommendationRequest,
    cache: &mut RecommendationCache,
    installed: &ModrinthInstalledMods,
    version: &ModrinthVersion,
    file: &ModrinthFile,
    relative_path: &str,
    cancel: &CancelToken,
) -> Option<PlannedArtifact> {
    if cancel.is_cancelled() {
        return None;
    }
    let state = installed
        .project_states(&version.project_id)
        .iter()
        .find(|state| {
            state.exists
                && state.status == crate::modrinth::ModrinthInstalledFileStatus::Healthy
                && state.version_id.eq_ignore_ascii_case(&version.id)
        })?;
    let path = crate::paths::safe_destination_for_inspection(
        &request.game_root,
        &state.actual_relative_path,
    )
    .ok()?;
    let sha256 = download::hash_file_sha256_with_cancel(&path, cancel).ok()?;
    let actual_sha256 = state.actual_sha256.as_deref()?;
    if !sha256.eq_ignore_ascii_case(actual_sha256)
        || !sha256.eq_ignore_ascii_case(&state.applied_sha256)
        || !sha256.eq_ignore_ascii_case(&state.expected_sha256)
    {
        return None;
    }
    if let Some(expected_sha1) = file.hashes.sha1.as_deref() {
        let sha1 = crate::http::sha1_file_with_cancel(&path, cancel).ok()?;
        if !sha1.eq_ignore_ascii_case(expected_sha1) {
            return None;
        }
    }
    let metadata = metadata_for_artifact(cache, &path, &sha256).ok()?;
    let artifact = inspect_artifact(
        &path,
        metadata,
        &version.project_id,
        &version.id,
        request
            .environment
            .loader
            .as_ref()
            .map(|loader| loader.kind),
    );
    Some(PlannedArtifact {
        version: version.clone(),
        relative_path: relative_path.to_string(),
        artifact,
    })
}

fn download_item_version(
    client: &ModrinthClient,
    cache_versions: &mut HashMap<String, ModrinthVersion>,
    download: &crate::modrinth::ModrinthDownload,
    cancel: &CancelToken,
) -> anyhow::Result<ModrinthVersion> {
    let key = download.version_id.to_ascii_lowercase();
    if let Some(version) = cache_versions.get(&key) {
        return Ok(version.clone());
    }
    let version = client
        .version_with_cancel(&download.version_id, cancel)
        .map_err(|error| error.into_anyhow())?;
    cache_versions.insert(key, version.clone());
    Ok(version)
}

fn plan_download_file(download: &crate::modrinth::ModrinthDownload) -> ModrinthFile {
    ModrinthFile {
        url: download.url.clone(),
        filename: download.filename.clone(),
        primary: true,
        size: download.size,
        hashes: crate::modrinth::ModrinthFileHashes {
            sha1: download.sha1.clone(),
            sha512: download.sha512.clone(),
        },
    }
}

fn build_preview_operations(
    plan: &ModrinthPlan,
    artifacts: &[PlannedArtifact],
) -> Vec<ModChangeOperation> {
    let mut operations = Vec::new();
    let replacements_by_project = plan
        .replacements
        .iter()
        .map(|replacement| (replacement.project_id.to_ascii_lowercase(), replacement))
        .collect::<HashMap<_, _>>();
    let download_targets = plan
        .download_items
        .iter()
        .map(|download| {
            (
                download.project_id.to_ascii_lowercase(),
                download.version_id.to_ascii_lowercase(),
            )
        })
        .collect::<HashSet<_>>();
    for planned in artifacts {
        if !download_targets.contains(&(
            planned.artifact.project_id.to_ascii_lowercase(),
            planned.artifact.version_id.to_ascii_lowercase(),
        )) {
            continue;
        }
        let reference = Some(ModrinthModReference {
            project_id: planned.artifact.project_id.clone(),
            version_id: Some(planned.artifact.version_id.clone()),
        });
        let Some(replacement) = replacements_by_project
            .get(&planned.artifact.project_id.to_ascii_lowercase())
            .copied()
        else {
            operations.push(ModChangeOperation::Add {
                source_path: planned.artifact.path.clone(),
                destination: Some(planned.relative_path.clone()),
                enabled: Some(
                    !planned
                        .relative_path
                        .to_ascii_lowercase()
                        .ends_with(".disabled"),
                ),
                modrinth: reference,
            });
            continue;
        };
        if replacement.installed_status == crate::modrinth::ModrinthInstalledFileStatus::Missing {
            operations.push(ModChangeOperation::Add {
                source_path: planned.artifact.path.clone(),
                destination: Some(planned.relative_path.clone()),
                enabled: Some(true),
                modrinth: reference,
            });
            continue;
        }
        if replacement
            .installed_relative_path
            .eq_ignore_ascii_case(&planned.relative_path)
        {
            operations.push(ModChangeOperation::Replace {
                relative_path: replacement.installed_relative_path.clone(),
                source_path: planned.artifact.path.clone(),
                enabled: Some(replacement.installed_enabled),
                modrinth: reference,
            });
        } else {
            operations.push(ModChangeOperation::Delete {
                relative_path: replacement.installed_relative_path.clone(),
            });
            operations.push(ModChangeOperation::Add {
                source_path: planned.artifact.path.clone(),
                destination: Some(planned.relative_path.clone()),
                enabled: Some(true),
                modrinth: reference,
            });
        }
    }
    operations
}

fn dependency_view(
    entry: &ModrinthPlanEntry,
    plan: &ModrinthPlan,
    artifacts: &[PlannedArtifact],
    installed: &ModrinthInstalledMods,
    minecraft_version: Option<&str>,
) -> RecommendationDependency {
    let artifact = artifacts.iter().find(|planned| {
        planned
            .artifact
            .version_id
            .eq_ignore_ascii_case(&entry.version_id)
    });
    RecommendationDependency {
        project_id: entry.project_id.clone(),
        version_id: entry.version_id.clone(),
        version_number: entry.version_number.clone(),
        display_version: normalized_mod_version_core(&entry.version_number, minecraft_version)
            .unwrap_or_else(|| entry.version_number.clone()),
        raw_version: artifact.and_then(|planned| planned.artifact.raw_version.clone()),
        name: entry.name.clone(),
        file_name: entry.filename.clone(),
        relative_path: entry.relative_path.clone(),
        download_size: entry.file.size,
        release_type: entry.version_type,
        already_installed: installed
            .project_version(&entry.project_id)
            .is_some_and(|version| version.eq_ignore_ascii_case(&entry.version_id)),
        requires_replacement: plan.replacements.iter().any(|replacement| {
            replacement
                .project_id
                .eq_ignore_ascii_case(&entry.project_id)
        }),
    }
}

// Some releases cover both 1.x and 1.x.y and prefix the mod version with
// the former. Only recognize it when the release explicitly lists both.
fn artifact_version_label<'a>(official: &'a ModrinthVersion, game: Option<&str>) -> &'a str {
    let label = official.version_number.as_str();
    if let Some(game) = game
        && let Some((base, patch)) = game.rsplit_once('.')
        && base.contains('.')
        && patch.parse::<u32>().is_ok()
        && let Some(rest) = label.strip_prefix(base).and_then(|s| s.strip_prefix('-'))
        && rest.starts_with(|c: char| c.is_ascii_digit())
        && official.game_versions.iter().any(|v| v == base)
        && official.game_versions.iter().any(|v| v == game)
    {
        return rest;
    }
    label
}

fn metadata_conflicts_for_artifact(
    artifact: &ArtifactInfo,
    official: &ModrinthVersion,
    environment: &ModRuntimeEnvironment,
) -> Vec<ModMetadataConflict> {
    let mut conflicts = Vec::new();
    let minecraft_version = environment.minecraft_version.as_deref();
    let selected_metadata = select_official_metadata(artifact, official, environment);
    let raw_version = selected_metadata
        .and_then(|metadata| metadata.version.as_deref())
        .or(artifact.raw_version.as_deref());
    let label = artifact_version_label(official, minecraft_version);
    let official_core = normalized_mod_version_core(label, minecraft_version);
    let raw_core = raw_version.and_then(|raw| normalized_mod_version_core(raw, minecraft_version));
    let mut core_mismatch_reported = false;
    match (&official_core, &raw_core) {
        (Some(official_core), Some(raw_core)) if !official_core.eq_ignore_ascii_case(raw_core) => {
            core_mismatch_reported = true;
            conflicts.push(ModMetadataConflict {
                kind: MetadataConflictKind::OfficialVersionMismatch,
                message: format!(
                    "Modrinth 展示版本 {} 与 JAR 内部版本 {} 的核心版本号不一致",
                    official.version_number,
                    raw_version.unwrap_or("未知")
                ),
                official_value: Some(official.version_number.clone()),
                actual_value: raw_version.map(str::to_string),
                blocking: false,
                source: "jar-metadata".to_string(),
            });
        }
        (_, None) => conflicts.push(ModMetadataConflict {
            kind: MetadataConflictKind::UnknownMetadata,
            message: "候选 JAR 未提供可比较的内部版本号，无法仅凭 Modrinth 标签确认完全兼容"
                .to_string(),
            official_value: Some(official.version_number.clone()),
            actual_value: raw_version.map(str::to_string),
            blocking: false,
            source: "jar-metadata".to_string(),
        }),
        (None, Some(_)) => conflicts.push(ModMetadataConflict {
            kind: MetadataConflictKind::UnknownMetadata,
            message: format!(
                "无法从 Modrinth 展示版本 {} 提取可比较的核心版本号",
                official.version_number
            ),
            official_value: Some(official.version_number.clone()),
            actual_value: raw_version.map(str::to_string),
            blocking: false,
            source: "modrinth".to_string(),
        }),
        _ => {}
    }
    if !core_mismatch_reported {
        let loader = loader_slug(environment.loader.as_ref());
        let official_comparable = normalized_comparable_version(label, minecraft_version, loader);
        let raw_comparable = raw_version
            .and_then(|raw| normalized_comparable_version(raw, minecraft_version, loader));
        if let (Some(official_comparable), Some(raw_comparable)) =
            (official_comparable, raw_comparable)
            && matches!(
                crate::mod_dependencies::compare_versions(
                    crate::mod_dependencies::VersionRangeScheme::Maven,
                    &official_comparable,
                    &raw_comparable,
                ),
                Some(Ordering::Less | Ordering::Greater)
            )
        {
            conflicts.push(ModMetadataConflict {
                kind: MetadataConflictKind::OfficialVersionMismatch,
                message: format!(
                    "Modrinth 展示版本 {} 与 JAR 内部版本 {} 的可比较版本号不一致",
                    official.version_number,
                    raw_version.unwrap_or("未知")
                ),
                official_value: Some(official.version_number.clone()),
                actual_value: raw_version.map(str::to_string),
                blocking: false,
                source: "jar-metadata".to_string(),
            });
        }
    }
    let official_markers = release_markers(&official.version_number);
    let raw_markers = raw_version.map(release_markers).unwrap_or_default();
    if (!official_markers.is_empty() || !raw_markers.is_empty()) && official_markers != raw_markers
    {
        conflicts.push(ModMetadataConflict {
            kind: MetadataConflictKind::ReleaseChannelMismatch,
            message: format!(
                "Modrinth 版本渠道标记（{}）与 JAR 内部版本标记（{}）不一致",
                if official_markers.is_empty() {
                    "正式版".to_string()
                } else {
                    official_markers
                        .iter()
                        .copied()
                        .collect::<Vec<_>>()
                        .join("/")
                },
                if raw_markers.is_empty() {
                    "正式版".to_string()
                } else {
                    raw_markers.iter().copied().collect::<Vec<_>>().join("/")
                }
            ),
            official_value: Some(official.version_number.clone()),
            actual_value: raw_version.map(str::to_string),
            blocking: false,
            source: "jar-metadata".to_string(),
        });
    }

    for metadata in artifact_mod_metadata(artifact, environment) {
        for dependency in &metadata.dependencies {
            if dependency.kind != crate::mod_dependencies::ModDependencyKind::Required
                || !dependency.environment.supports(environment.side)
            {
                continue;
            }
            let target = dependency.target_mod_id.trim().to_ascii_lowercase();
            let (kind, actual) = match target.as_str() {
                "minecraft" => (
                    MetadataConflictKind::MinecraftConstraintMismatch,
                    environment.minecraft_version.clone(),
                ),
                "java" => (
                    MetadataConflictKind::JavaConstraintMismatch,
                    environment.java_major.map(|major| major.to_string()),
                ),
                "neoforge" => (
                    MetadataConflictKind::LoaderConstraintMismatch,
                    environment
                        .loader
                        .as_ref()
                        .filter(|loader| loader.kind == LoaderKind::NeoForge)
                        .map(|loader| loader.version.clone()),
                ),
                "forge" => (
                    MetadataConflictKind::LoaderConstraintMismatch,
                    environment
                        .loader
                        .as_ref()
                        .filter(|loader| loader.kind == LoaderKind::Forge)
                        .map(|loader| loader.version.clone()),
                ),
                "fabricloader" | "fabric-loader" => (
                    MetadataConflictKind::LoaderConstraintMismatch,
                    environment
                        .loader
                        .as_ref()
                        .filter(|loader| loader.kind == LoaderKind::Fabric)
                        .map(|loader| loader.version.clone()),
                ),
                _ => continue,
            };
            let Some(actual) = actual else {
                conflicts.push(ModMetadataConflict {
                    kind,
                    message: format!(
                        "JAR 声明了强制的 {} 约束 {}，但实例环境无法确定对应版本",
                        dependency.target_mod_id,
                        dependency.version.display()
                    ),
                    official_value: Some(dependency.version.display()),
                    actual_value: None,
                    blocking: false,
                    source: dependency.source.clone(),
                });
                continue;
            };
            if kind == MetadataConflictKind::MinecraftConstraintMismatch
                && dependency.version.scheme == crate::mod_dependencies::VersionRangeScheme::Maven
                && crate::mod_compatibility::looks_like_unstable_minecraft_version(&actual)
            {
                conflicts.push(ModMetadataConflict {
                    kind,
                    message: format!(
                        "Minecraft 快照或预发布版本 {} 不适用 Maven 版本排序，无法可靠判断 JAR 约束 {}",
                        actual,
                        dependency.version.display()
                    ),
                    official_value: Some(dependency.version.display()),
                    actual_value: Some(actual.clone()),
                    blocking: false,
                    source: dependency.source.clone(),
                });
                continue;
            }
            if crate::mod_compatibility::accepts_runtime_alias(
                environment,
                &target,
                &dependency.version,
            ) {
                continue;
            }
            let evaluation =
                crate::mod_dependencies::evaluate_version_constraint(&dependency.version, &actual);
            match evaluation.outcome {
                crate::mod_dependencies::VersionMatch::Compatible => {}
                crate::mod_dependencies::VersionMatch::Unknown => {
                    conflicts.push(ModMetadataConflict {
                        kind,
                        message: format!(
                            "JAR 声明的 {} 约束 {} 无法可靠判断是否接受实际版本 {}",
                            dependency.target_mod_id,
                            dependency.version.display(),
                            actual
                        ),
                        official_value: Some(dependency.version.display()),
                        actual_value: Some(actual.clone()),
                        blocking: false,
                        source: dependency.source.clone(),
                    });
                }
                crate::mod_dependencies::VersionMatch::Incompatible
                | crate::mod_dependencies::VersionMatch::IncompatibleLow
                | crate::mod_dependencies::VersionMatch::IncompatibleHigh => {
                    conflicts.push(ModMetadataConflict {
                        kind,
                        message: format!(
                            "JAR 内部强制约束 {} {} 不接受实例实际版本 {}；不能仅凭 Modrinth 兼容标记覆盖加载器规则",
                            dependency.target_mod_id,
                            dependency.version.display(),
                            actual
                        ),
                        official_value: Some(format!(
                            "Modrinth 标记兼容；JAR 约束 {}",
                            dependency.version.display()
                        )),
                        actual_value: Some(actual.clone()),
                        blocking: true,
                        source: dependency.source.clone(),
                    });
                }
            }
        }
    }
    conflicts
}

fn artifact_mod_metadata<'a>(
    artifact: &'a ArtifactInfo,
    environment: &ModRuntimeEnvironment,
) -> Vec<&'a crate::mod_dependencies::ModMetadata> {
    let runtime_loader = environment.loader.as_ref().map(|loader| loader.kind);
    let mut manifests = artifact
        .metadata
        .manifests
        .iter()
        .filter(|manifest| runtime_loader.is_some_and(|loader| manifest.loader == loader))
        .collect::<Vec<_>>();
    if manifests.is_empty() {
        manifests = artifact.metadata.manifests.iter().collect();
    }
    manifests
        .into_iter()
        .flat_map(|manifest| manifest.mods.iter())
        .collect()
}

fn select_official_metadata<'a>(
    artifact: &'a ArtifactInfo,
    official: &ModrinthVersion,
    environment: &ModRuntimeEnvironment,
) -> Option<&'a crate::mod_dependencies::ModMetadata> {
    let mods = artifact_mod_metadata(artifact, environment);
    let official_core = normalized_mod_version_core(
        &official.version_number,
        environment.minecraft_version.as_deref(),
    );
    mods.iter()
        .copied()
        .find(|metadata| {
            official_core.as_deref().is_some_and(|official_core| {
                metadata
                    .version
                    .as_deref()
                    .and_then(|version| {
                        normalized_mod_version_core(
                            version,
                            environment.minecraft_version.as_deref(),
                        )
                    })
                    .is_some_and(|core| core.eq_ignore_ascii_case(official_core))
            })
        })
        .or_else(|| {
            mods.iter()
                .copied()
                .find(|metadata| metadata.version.is_some())
        })
        .or_else(|| mods.first().copied())
}

fn diagnose_dependency_constraint_conflicts(
    root_artifact: &ArtifactInfo,
    artifacts: &[PlannedArtifact],
    environment: &ModRuntimeEnvironment,
) -> Vec<ModMetadataConflict> {
    let artifact_by_mod_id = artifacts
        .iter()
        .flat_map(|planned| {
            artifact_mod_metadata(&planned.artifact, environment)
                .into_iter()
                .map(move |metadata| (metadata.mod_id.to_ascii_lowercase(), (planned, metadata)))
        })
        .collect::<HashMap<_, _>>();
    let mut conflicts = Vec::new();
    for dependency in artifact_mod_metadata(root_artifact, environment)
        .into_iter()
        .flat_map(|metadata| metadata.dependencies.iter())
    {
        if dependency.kind != crate::mod_dependencies::ModDependencyKind::Required
            || !dependency.environment.supports(environment.side)
        {
            continue;
        }
        let Some((planned, metadata)) =
            artifact_by_mod_id.get(&dependency.target_mod_id.to_ascii_lowercase())
        else {
            continue;
        };
        let Some(actual) = metadata
            .version
            .as_deref()
            .or(Some(planned.version.version_number.as_str()))
        else {
            continue;
        };
        let evaluation =
            crate::mod_dependencies::evaluate_version_constraint(&dependency.version, actual);
        match evaluation.outcome {
            crate::mod_dependencies::VersionMatch::Compatible => {}
            crate::mod_dependencies::VersionMatch::Unknown => {
                conflicts.push(ModMetadataConflict {
                    kind: MetadataConflictKind::DependencyConstraintMismatch,
                    message: format!(
                        "JAR 对依赖 {} 的约束 {} 无法可靠判断候选版本 {}",
                        dependency.target_mod_id,
                        dependency.version.display(),
                        actual
                    ),
                    official_value: Some(dependency.version.display()),
                    actual_value: Some(actual.to_string()),
                    blocking: false,
                    source: dependency.source.clone(),
                });
            }
            crate::mod_dependencies::VersionMatch::Incompatible
            | crate::mod_dependencies::VersionMatch::IncompatibleLow
            | crate::mod_dependencies::VersionMatch::IncompatibleHigh => {
                conflicts.push(ModMetadataConflict {
                    kind: MetadataConflictKind::DependencyConstraintMismatch,
                    message: format!(
                        "JAR 内部约束 {} {} 不接受计划安装的依赖版本 {}",
                        dependency.target_mod_id,
                        dependency.version.display(),
                        actual
                    ),
                    official_value: Some(dependency.version.display()),
                    actual_value: Some(actual.to_string()),
                    blocking: true,
                    source: dependency.source.clone(),
                });
            }
        }
    }
    conflicts
}

fn merge_modrinth_plans(base: &mut ModrinthPlan, extra: &ModrinthPlan) -> bool {
    if extra.blocking_issues().next().is_some() || extra.primary.is_none() {
        return false;
    }
    let mut versions = BTreeMap::<String, String>::new();
    let mut paths = BTreeMap::<String, String>::new();
    let record_entry = |entry: &ModrinthPlanEntry,
                        versions: &mut BTreeMap<String, String>,
                        paths: &mut BTreeMap<String, String>|
     -> bool {
        let project = entry.project_id.to_ascii_lowercase();
        if let Some(existing) = versions.get(&project)
            && !existing.eq_ignore_ascii_case(&entry.version_id)
        {
            return false;
        }
        versions.insert(project, entry.version_id.clone());
        let path = entry.relative_path.to_ascii_lowercase();
        if let Some(existing) = paths.get(&path)
            && !existing.eq_ignore_ascii_case(&entry.project_id)
        {
            return false;
        }
        paths.insert(path, entry.project_id.clone());
        true
    };
    for entry in base
        .primary
        .iter()
        .chain(&base.required)
        .chain(&base.satisfied)
    {
        if !record_entry(entry, &mut versions, &mut paths) {
            return false;
        }
    }
    let extra_entries = extra
        .primary
        .iter()
        .chain(&extra.required)
        .chain(&extra.satisfied)
        .cloned()
        .collect::<Vec<_>>();
    for entry in &extra_entries {
        let project = entry.project_id.to_ascii_lowercase();
        if let Some(existing) = versions.get(&project) {
            if !existing.eq_ignore_ascii_case(&entry.version_id) {
                return false;
            }
            continue;
        }
        if !record_entry(entry, &mut versions, &mut paths) {
            return false;
        }
    }
    for replacement in &extra.replacements {
        if let Some(existing) = base.replacements.iter().find(|existing| {
            existing
                .project_id
                .eq_ignore_ascii_case(&replacement.project_id)
        }) && !existing
            .target_version_id
            .eq_ignore_ascii_case(&replacement.target_version_id)
        {
            return false;
        }
    }
    for download in &extra.download_items {
        if let Some(existing) = base.download_items.iter().find(|existing| {
            existing
                .project_id
                .eq_ignore_ascii_case(&download.project_id)
        }) && !existing
            .version_id
            .eq_ignore_ascii_case(&download.version_id)
        {
            return false;
        }
    }

    for entry in extra_entries {
        let project = entry.project_id.to_ascii_lowercase();
        let already_in_base = base
            .primary
            .iter()
            .chain(&base.required)
            .chain(&base.satisfied)
            .any(|existing| {
                existing.project_id.eq_ignore_ascii_case(&entry.project_id)
                    && existing.version_id.eq_ignore_ascii_case(&entry.version_id)
            });
        if already_in_base {
            continue;
        }
        let is_required = extra
            .primary
            .as_ref()
            .is_some_and(|primary| primary.project_id.eq_ignore_ascii_case(&entry.project_id))
            || extra
                .required
                .iter()
                .any(|required| required.project_id.eq_ignore_ascii_case(&project));
        if is_required {
            base.required.push(entry);
        } else if extra
            .satisfied
            .iter()
            .any(|satisfied| satisfied.project_id.eq_ignore_ascii_case(&project))
        {
            base.satisfied.push(entry);
        }
    }
    for replacement in &extra.replacements {
        if !base.replacements.iter().any(|existing| {
            existing
                .project_id
                .eq_ignore_ascii_case(&replacement.project_id)
                && existing
                    .target_version_id
                    .eq_ignore_ascii_case(&replacement.target_version_id)
        }) {
            base.replacements.push(replacement.clone());
        }
    }
    for download in &extra.download_items {
        if !base.download_items.iter().any(|existing| {
            existing
                .project_id
                .eq_ignore_ascii_case(&download.project_id)
        }) {
            base.download_items.push(download.clone());
        }
    }
    for optional in &extra.optional {
        if !base.optional.iter().any(|existing| {
            existing
                .project_id
                .eq_ignore_ascii_case(&optional.project_id)
        }) {
            base.optional.push(optional.clone());
        }
    }
    for embedded in &extra.embedded {
        if !base.embedded.iter().any(|existing| {
            existing
                .project_id
                .eq_ignore_ascii_case(&embedded.project_id)
        }) {
            base.embedded.push(embedded.clone());
        }
    }
    base.missing.extend(
        extra
            .missing
            .iter()
            .filter(|issue| !issue.blocking)
            .cloned(),
    );
    base.unresolved.extend(
        extra
            .unresolved
            .iter()
            .filter(|issue| !issue.blocking)
            .cloned(),
    );
    base.conflicts.extend(
        extra
            .conflicts
            .iter()
            .filter(|issue| !issue.blocking)
            .cloned(),
    );
    base.total_bytes = base
        .download_items
        .iter()
        .map(|download| download.size)
        .sum();
    base.requires_confirmation = !base.replacements.is_empty();
    true
}

fn plan_contains_project(plan: &ModrinthPlan, project_id: &str) -> bool {
    plan.primary
        .iter()
        .chain(&plan.required)
        .chain(&plan.optional)
        .chain(&plan.embedded)
        .chain(&plan.satisfied)
        .any(|entry| entry.project_id.eq_ignore_ascii_case(project_id))
        || plan
            .download_items
            .iter()
            .any(|download| download.project_id.eq_ignore_ascii_case(project_id))
        || plan
            .replacements
            .iter()
            .any(|replacement| replacement.project_id.eq_ignore_ascii_case(project_id))
}

fn planned_version_for_project(plan: &ModrinthPlan, project_id: &str) -> Option<String> {
    plan.download_items
        .iter()
        .find(|download| download.project_id.eq_ignore_ascii_case(project_id))
        .map(|download| download.version_id.clone())
        .or_else(|| {
            plan.primary
                .iter()
                .chain(&plan.required)
                .chain(&plan.optional)
                .chain(&plan.embedded)
                .chain(&plan.satisfied)
                .find(|entry| entry.project_id.eq_ignore_ascii_case(project_id))
                .map(|entry| entry.version_id.clone())
        })
        .or_else(|| {
            plan.replacements
                .iter()
                .find(|replacement| replacement.project_id.eq_ignore_ascii_case(project_id))
                .map(|replacement| replacement.target_version_id.clone())
        })
}

fn prune_artifacts_for_plan(
    artifacts: Vec<PlannedArtifact>,
    plan: &ModrinthPlan,
    root_version: &ModrinthVersion,
) -> Vec<PlannedArtifact> {
    let mut keys = HashSet::new();
    for (project_id, version_id) in plan
        .download_items
        .iter()
        .map(|download| (&download.project_id, &download.version_id))
    {
        keys.insert((
            project_id.to_ascii_lowercase(),
            version_id.to_ascii_lowercase(),
        ));
    }
    keys.insert((
        root_version.project_id.to_ascii_lowercase(),
        root_version.id.to_ascii_lowercase(),
    ));
    artifacts
        .into_iter()
        .filter(|planned| {
            keys.contains(&(
                planned.artifact.project_id.to_ascii_lowercase(),
                planned.artifact.version_id.to_ascii_lowercase(),
            ))
        })
        .collect()
}

fn blocking_issue_keys(preview: &ModChangePreview) -> HashSet<String> {
    preview
        .introduced_issues
        .iter()
        .filter(|issue| issue.blocking)
        .map(|issue| {
            format!(
                "{:?}|{}|{}|{}|{}",
                issue.code,
                issue.mod_id.to_ascii_lowercase(),
                issue
                    .related_mod_id
                    .as_deref()
                    .unwrap_or_default()
                    .to_ascii_lowercase(),
                issue.required_version.as_deref().unwrap_or_default(),
                issue.message
            )
        })
        .collect()
}

fn collect_repair_projects(
    preview: &ModChangePreview,
    scan: &ModScanReport,
    manual_projects: &HashMap<String, String>,
    artifacts: &[PlannedArtifact],
    plan: &ModrinthPlan,
    root_project_id: &str,
) -> Vec<String> {
    let mut project_by_mod_id = manual_projects.clone();
    for installed_mod in &scan.mods {
        if let ModSource::Modrinth { project_id, .. } = &installed_mod.source {
            for mod_id in std::iter::once(&installed_mod.mod_id)
                .chain(installed_mod.mod_ids.iter())
                .filter(|mod_id| !mod_id.trim().is_empty())
            {
                project_by_mod_id.insert(mod_id.to_ascii_lowercase(), project_id.clone());
            }
        }
    }
    for replacement in &plan.replacements {
        if let Some(installed_mod) = scan.mods.iter().find(|installed_mod| {
            installed_mod
                .relative_path
                .eq_ignore_ascii_case(&replacement.installed_relative_path)
        }) {
            for mod_id in std::iter::once(&installed_mod.mod_id)
                .chain(installed_mod.mod_ids.iter())
                .filter(|mod_id| !mod_id.trim().is_empty())
            {
                project_by_mod_id
                    .entry(mod_id.to_ascii_lowercase())
                    .or_insert_with(|| replacement.project_id.clone());
            }
        }
    }
    for planned in artifacts {
        let project_id = planned.artifact.project_id.clone();
        for mod_id in planned.top_level_mod_ids() {
            project_by_mod_id
                .entry(mod_id.to_ascii_lowercase())
                .or_insert_with(|| project_id.clone());
        }
    }
    let mut projects = Vec::new();
    for issue in &preview.introduced_issues {
        if !issue.blocking {
            continue;
        }
        for mod_id in [Some(&issue.mod_id), issue.related_mod_id.as_ref()]
            .into_iter()
            .flatten()
        {
            let Some(project_id) = project_by_mod_id.get(&mod_id.to_ascii_lowercase()) else {
                continue;
            };
            if project_id.eq_ignore_ascii_case(root_project_id)
                || plan
                    .primary
                    .as_ref()
                    .is_some_and(|primary| primary.project_id.eq_ignore_ascii_case(project_id))
            {
                continue;
            }
            if !projects
                .iter()
                .any(|existing: &String| existing.eq_ignore_ascii_case(project_id))
            {
                projects.push(project_id.clone());
            }
        }
    }
    projects
}

fn artifact_for_download<'a>(
    project_id: &str,
    version_id: &str,
    artifacts: &'a [PlannedArtifact],
) -> Option<&'a PlannedArtifact> {
    artifacts.iter().find(|planned| {
        planned.artifact.project_id.eq_ignore_ascii_case(project_id)
            && planned.artifact.version_id.eq_ignore_ascii_case(version_id)
    })
}

fn plan_issue_to_compat_issue(
    issue: &ModrinthPlanIssue,
    root: &ArtifactInfo,
) -> ModCompatibilityIssue {
    let code = match issue.kind {
        ModrinthPlanIssueKind::Missing => ModCompatibilityIssueCode::MissingRequiredDependency,
        ModrinthPlanIssueKind::Incompatible => {
            ModCompatibilityIssueCode::IncompatibleDependencyVersion
        }
        ModrinthPlanIssueKind::Conflict => ModCompatibilityIssueCode::ModConflict,
        ModrinthPlanIssueKind::Cycle => ModCompatibilityIssueCode::DependencyCycle,
        ModrinthPlanIssueKind::Unresolved
        | ModrinthPlanIssueKind::ResourceLimit
        | ModrinthPlanIssueKind::UnsafeFile => {
            ModCompatibilityIssueCode::UnsupportedDependencyDeclaration
        }
    };
    ModCompatibilityIssue {
        code,
        severity: ModIssueSeverity::Error,
        blocking: issue.blocking,
        mod_id: root.primary_mod_id.clone().unwrap_or_default(),
        mod_name: issue
            .project_id
            .clone()
            .unwrap_or_else(|| root.project_id.clone()),
        installed_version: root.raw_version.clone(),
        related_mod_id: issue.project_id.clone(),
        related_mod_name: None,
        required_version: None,
        actual_version: None,
        message: issue.message.clone(),
        suggested_action: ModSuggestedAction::ManualReview,
        source: "modrinth-plan".to_string(),
        affected_files: Vec::new(),
    }
}

fn metadata_conflict_issue(
    conflict: &ModMetadataConflict,
    root: &ArtifactInfo,
) -> ModCompatibilityIssue {
    let code = match conflict.kind {
        MetadataConflictKind::OfficialVersionMismatch
        | MetadataConflictKind::ReleaseChannelMismatch
        | MetadataConflictKind::UnknownMetadata => {
            ModCompatibilityIssueCode::UnknownVersionRequirement
        }
        MetadataConflictKind::MinecraftConstraintMismatch => {
            ModCompatibilityIssueCode::IncompatibleMinecraftVersion
        }
        MetadataConflictKind::LoaderConstraintMismatch => {
            ModCompatibilityIssueCode::IncompatibleLoaderVersion
        }
        MetadataConflictKind::JavaConstraintMismatch => {
            ModCompatibilityIssueCode::IncompatibleJavaVersion
        }
        MetadataConflictKind::DependencyConstraintMismatch => {
            ModCompatibilityIssueCode::IncompatibleDependencyVersion
        }
    };
    ModCompatibilityIssue {
        code,
        severity: if conflict.blocking {
            ModIssueSeverity::Error
        } else {
            ModIssueSeverity::Unknown
        },
        blocking: conflict.blocking,
        mod_id: root.primary_mod_id.clone().unwrap_or_default(),
        mod_name: root
            .primary_mod_id
            .clone()
            .unwrap_or_else(|| root.project_id.clone()),
        installed_version: root.raw_version.clone(),
        related_mod_id: None,
        related_mod_name: None,
        required_version: conflict.official_value.clone(),
        actual_version: conflict.actual_value.clone(),
        message: conflict.message.clone(),
        suggested_action: ModSuggestedAction::ManualReview,
        source: conflict.source.clone(),
        affected_files: Vec::new(),
    }
}

fn ensure_plan_artifacts(
    client: &ModrinthClient,
    request: &ModRecommendationRequest,
    cache: &mut RecommendationCache,
    plan: &ModrinthPlan,
    artifacts: &mut Vec<PlannedArtifact>,
    version_cache: &mut HashMap<String, ModrinthVersion>,
    cancel: &CancelToken,
) -> std::result::Result<(), String> {
    for download in &plan.download_items {
        if artifact_for_download(&download.project_id, &download.version_id, artifacts).is_some() {
            continue;
        }
        if artifacts.len() >= MAX_TOTAL_DOWNLOADS {
            return Err(format!(
                "候选文件下载数量超过预算上限 {MAX_TOTAL_DOWNLOADS}，其余兼容性待验证"
            ));
        }
        ensure_not_cancelled(cancel).map_err(|error| format!("{error:#}"))?;
        let version = match download_item_version(client, version_cache, download, cancel) {
            Ok(version) => version,
            Err(error) if is_cancelled_error(&error) => {
                return Err(error.to_string());
            }
            Err(error) => return Err(format!("读取候选文件版本信息失败：{error:#}")),
        };
        let file = plan_download_file(download);
        let planned = match download_planned_artifact(
            client,
            request,
            cache,
            &version,
            &file,
            &download.relative_path,
            cancel,
        ) {
            Ok(planned) => planned,
            Err(error) if is_cancelled_error(&error) => {
                return Err(error.to_string());
            }
            Err(error) => return Err(format!("下载候选文件失败：{error:#}")),
        };
        artifacts.push(planned);
    }
    Ok(())
}

fn context_for_artifacts(
    base: &ModCompatibilityContext,
    artifacts: &[PlannedArtifact],
) -> ModCompatibilityContext {
    let mut context = base.clone();
    let versions = artifacts
        .iter()
        .map(|planned| {
            (
                planned.artifact.version_id.to_ascii_lowercase(),
                planned.version.clone(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    extend_context_with_artifacts(&mut context, artifacts, &versions);
    context
}

fn all_metadata_conflicts(
    artifacts: &[PlannedArtifact],
    root_artifact: &ArtifactInfo,
    environment: &ModRuntimeEnvironment,
) -> Vec<ModMetadataConflict> {
    let mut conflicts = Vec::new();
    for planned in artifacts {
        conflicts.extend(metadata_conflicts_for_artifact(
            &planned.artifact,
            &planned.version,
            environment,
        ));
    }
    conflicts.extend(diagnose_dependency_constraint_conflicts(
        root_artifact,
        artifacts,
        environment,
    ));
    conflicts.sort_by(|left, right| {
        format!("{:?}", left.kind)
            .cmp(&format!("{:?}", right.kind))
            .then_with(|| left.source.cmp(&right.source))
            .then_with(|| left.message.cmp(&right.message))
            .then_with(|| left.official_value.cmp(&right.official_value))
            .then_with(|| left.actual_value.cmp(&right.actual_value))
            .then_with(|| left.blocking.cmp(&right.blocking))
    });
    conflicts.dedup();
    conflicts
}

#[allow(clippy::too_many_arguments)]
fn candidate_versions_for_project(
    client: &ModrinthClient,
    cache: &mut RecommendationCache,
    project_id: &str,
    request: &ModRecommendationRequest,
    now: u64,
    exclude_versions: &HashSet<String>,
    cancel: &CancelToken,
    warnings: &mut Vec<String>,
    stale: &mut bool,
) -> std::result::Result<Vec<ModrinthVersion>, String> {
    let Some(loader) = loader_slug(request.environment.loader.as_ref()) else {
        return Ok(Vec::new());
    };
    let game_version = request
        .environment
        .minecraft_version
        .clone()
        .unwrap_or_default();
    let filter = ModrinthVersionFilter::new()
        .game_version(game_version.clone())
        .loader(loader);
    let project = match cache.cached_project(client, project_id, request.refresh, now, cancel) {
        Ok(project) => project,
        Err(error) if cancel.is_cancelled() => return Err(error.to_string()),
        Err(error) => return Err(format!("读取项目 {project_id} 失败：{error:#}")),
    };
    if let Some(warning) = project.warning {
        warnings.push(warning);
    }
    *stale |= project.stale;
    if project.value.client_side == ModrinthSide::Unsupported {
        return Ok(Vec::new());
    }
    let versions =
        match cache.cached_versions(client, project_id, &filter, request.refresh, now, cancel) {
            Ok(versions) => versions,
            Err(error) if cancel.is_cancelled() => return Err(error.to_string()),
            Err(error) => return Err(format!("读取项目 {project_id} 版本列表失败：{error:#}")),
        };
    if let Some(warning) = versions.warning {
        warnings.push(warning);
    }
    *stale |= versions.stale;
    let mut versions = versions.value;
    for v in &mut versions {
        v.version_type = effective_channel(v);
    }
    versions.retain(|version| {
        version_is_officially_compatible(version, &request.environment)
            && request.release_policy.accepts(version.version_type)
            && !exclude_versions.contains(&version.id.to_ascii_lowercase())
    });
    sort_candidate_versions(&mut versions, Some(game_version.as_str()), Some(loader));
    versions.truncate(MAX_REPAIR_VERSIONS_PER_PROJECT);
    Ok(versions)
}

fn candidate_plan(
    client: &ModrinthClient,
    version_id: &str,
    options: &ModrinthPlanOptions,
    installed: &ModrinthInstalledMods,
    cancel: &CancelToken,
) -> std::result::Result<ModrinthPlan, String> {
    client
        .plan_with_cancel(version_id, options, Some(installed), cancel)
        .map_err(|error| error.to_string())
}

fn blocking_issues_for_changed(
    preview: &ModChangePreview,
    artifacts: &[PlannedArtifact],
    metadata_conflicts: &[ModMetadataConflict],
    root_artifact: &ArtifactInfo,
    plan: &ModrinthPlan,
) -> Vec<ModCompatibilityIssue> {
    let changed_mod_ids = artifacts
        .iter()
        .flat_map(|planned| planned.top_level_mod_ids())
        .map(|mod_id| mod_id.to_ascii_lowercase())
        .collect::<HashSet<_>>();
    let mut issues = preview
        .introduced_issues
        .iter()
        .filter(|issue| issue.blocking)
        .cloned()
        .collect::<Vec<_>>();
    for issue in &preview.after.issues {
        if !issue.blocking {
            continue;
        }
        let changed = changed_mod_ids.contains(&issue.mod_id.to_ascii_lowercase())
            || issue
                .related_mod_id
                .as_deref()
                .is_some_and(|mod_id| changed_mod_ids.contains(&mod_id.to_ascii_lowercase()));
        if changed {
            issues.push(issue.clone());
        }
    }
    for conflict in metadata_conflicts
        .iter()
        .filter(|conflict| conflict.blocking)
    {
        issues.push(metadata_conflict_issue(conflict, root_artifact));
    }
    for issue in plan.blocking_issues() {
        issues.push(plan_issue_to_compat_issue(issue, root_artifact));
    }
    let mut seen = BTreeSet::new();
    issues.retain(|issue| {
        seen.insert(format!(
            "{:?}|{}|{}|{}|{}",
            issue.code,
            issue.mod_id.to_ascii_lowercase(),
            issue
                .related_mod_id
                .as_deref()
                .unwrap_or_default()
                .to_ascii_lowercase(),
            issue.required_version.as_deref().unwrap_or_default(),
            issue.message
        ))
    });
    issues
}

fn recommendation_reason(
    status: RecommendationCompatibilityStatus,
    plan: &ModrinthPlan,
    blocking_issues: &[ModCompatibilityIssue],
    metadata_conflicts: &[ModMetadataConflict],
    budget_warning: Option<&str>,
) -> String {
    let new_required = plan
        .required
        .iter()
        .filter(|entry| {
            !plan.replacements.iter().any(|replacement| {
                replacement
                    .project_id
                    .eq_ignore_ascii_case(&entry.project_id)
            })
        })
        .collect::<Vec<_>>();
    match status {
        RecommendationCompatibilityStatus::Compatible => {
            if plan.replacements.is_empty() {
                "已结合当前实例模组、真实 JAR 元数据和加载器版本静态验证，无需修改现有模组或新增前置。"
                    .to_string()
            } else {
                "已结合当前实例模组、真实 JAR 元数据和加载器版本静态验证；安装所选版本需要用户确认替换当前模组文件。"
                    .to_string()
            }
        }
        RecommendationCompatibilityStatus::CompatibleWithDependencies => {
            let mut reason = format!(
                "静态验证兼容，但需要新增 {} 个必需前置：{}。",
                new_required.len(),
                new_required
                    .iter()
                    .map(|entry| entry.name.as_str())
                    .collect::<Vec<_>>()
                    .join("、")
            );
            if !plan.replacements.is_empty() {
                reason.push_str("安装时还需要用户确认替换当前模组文件。");
            }
            reason
        }
        RecommendationCompatibilityStatus::RequiresChanges => format!(
            "可通过联合调整满足当前实例，但需要用户确认替换 {} 个已安装版本：{}。",
            plan.replacements.len(),
            plan.replacements
                .iter()
                .map(|replacement| {
                    format!(
                        "{} {} → {}",
                        replacement.project_name,
                        replacement.installed_version_number,
                        replacement.target_version_number
                    )
                })
                .collect::<Vec<_>>()
                .join("；")
        ),
        RecommendationCompatibilityStatus::Unverified => {
            let mut reason = metadata_conflicts
                .iter()
                .find(|conflict| !conflict.blocking)
                .map(|conflict| conflict.message.clone())
                .or_else(|| budget_warning.map(str::to_string))
                .unwrap_or_else(|| {
                    "存在无法可靠确认的兼容性信息，不能标记为完全兼容。".to_string()
                });
            if !new_required.is_empty() || !plan.replacements.is_empty() {
                reason.push_str(&format!(
                    " 预计需新增 {} 个前置并替换 {} 个版本，请人工确认。",
                    new_required.len(),
                    plan.replacements.len()
                ));
            }
            reason
        }
        RecommendationCompatibilityStatus::Incompatible => blocking_issues
            .first()
            .map(|issue| format!("存在明确阻断：{}", issue.message))
            .unwrap_or_else(|| "与当前实例不兼容。".to_string()),
        RecommendationCompatibilityStatus::Unavailable => budget_warning
            .unwrap_or("候选文件无法获取或缺少必要元数据，暂不可用。")
            .to_string(),
    }
}

// Modrinth names a downloadable build, while the loader evaluates JAR ranges.
// Try the installed build only in a full preview, never in the raw installer.
fn retention_options(
    options: &ModrinthPlanOptions,
    plan: &ModrinthPlan,
    root: &ModrinthVersion,
    artifact: &ArtifactInfo,
    scan: &ModScanReport,
    environment: &ModRuntimeEnvironment,
) -> ModrinthPlanOptions {
    let mut trial = options.clone();
    let normalize = |value: &str| {
        normalized_comparable_version(value, Some(&options.game_version), Some(&options.loader))
    };
    for change in &plan.replacements {
        if !change.installed_enabled
            || change.installed_status != crate::modrinth::ModrinthInstalledFileStatus::Healthy
            || !root.dependencies.iter().any(|d| {
                d.dependency_type == crate::modrinth::ModrinthDependencyType::Required
                    && d.version_id.as_deref() == Some(change.target_version_id.as_str())
                    && d.project_id
                        .as_ref()
                        .is_none_or(|id| id == &change.project_id)
            })
        {
            continue;
        }
        let Some(local) = scan.find(&change.installed_relative_path) else {
            continue;
        };
        let (Some(current), Some(target)) = (
            normalize(&change.installed_version_number),
            normalize(&change.target_version_number),
        ) else {
            continue;
        };
        if crate::mod_dependencies::compare_versions(
            crate::mod_dependencies::VersionRangeScheme::Maven,
            &current,
            &target,
        ) != Some(Ordering::Greater)
        {
            continue;
        }
        let mut declared = false;
        let accepted = artifact_mod_metadata(artifact, environment)
            .into_iter()
            .flat_map(|m| &m.dependencies)
            .filter(|d| {
                d.kind == crate::mod_dependencies::ModDependencyKind::Required
                    && d.environment.supports(environment.side)
                    && d.target_mod_id.eq_ignore_ascii_case(&local.mod_id)
            })
            .all(|d| {
                declared = true;
                crate::mod_dependencies::evaluate_version_constraint(&d.version, &local.version)
                    .outcome
                    == crate::mod_dependencies::VersionMatch::Compatible
            });
        // Without a loader range only consider a patch update on the same line.
        let same_line = current
            .rsplit_once('.')
            .zip(target.rsplit_once('.'))
            .is_some_and(|((a, p), (b, q))| {
                a == b && a.contains('.') && p.parse::<u32>().is_ok() && q.parse::<u32>().is_ok()
            });
        if accepted && (declared || same_line) {
            trial.retained_pins.insert(
                (root.id.clone(), change.target_version_id.clone()),
                change.installed_version_id.clone(),
            );
        }
    }
    trial
}

#[allow(clippy::too_many_arguments)]
fn evaluate_root_candidate(
    client: &ModrinthClient,
    request: &ModRecommendationRequest,
    cache: &mut RecommendationCache,
    scan: &ModScanReport,
    installed: &ModrinthInstalledMods,
    manual_projects: &HashMap<String, String>,
    base_context: &ModCompatibilityContext,
    options: &ModrinthPlanOptions,
    root_version: &ModrinthVersion,
    try_retention: &mut bool,
    cancel: &CancelToken,
    warnings: &mut Vec<String>,
    metadata_stale: &mut bool,
    mut progress: impl FnMut(ModRecommendationProgress),
) -> Result<CandidateEvaluation> {
    ensure_not_cancelled(cancel)?;
    if !request
        .release_policy
        .accepts(effective_channel(root_version))
    {
        return Ok(unavailable_candidate(
            root_version,
            request,
            Vec::new(),
            Vec::new(),
            "该版本属于未启用的测试渠道，请先选择对应渠道。",
        ));
    }
    let candidate_index = |version: &ModrinthVersion| {
        format!("候选 {} ({})", display_version(version, None), version.id)
    };
    progress(ModRecommendationProgress::new(
        "checking",
        0,
        1,
        format!("正在分析 {}", candidate_index(root_version)),
    ));
    let Some(root_file) = primary_file(root_version).cloned() else {
        let conflict = ModMetadataConflict {
            kind: MetadataConflictKind::UnknownMetadata,
            message: "Modrinth 版本缺少可下载主文件".to_string(),
            official_value: Some(root_version.version_number.clone()),
            actual_value: None,
            blocking: false,
            source: "modrinth".to_string(),
        };
        return Ok(unavailable_candidate(
            root_version,
            request,
            vec![conflict],
            Vec::new(),
            "候选版本没有可用的主文件",
        ));
    };
    let root_filename = match crate::modrinth::sanitize_filename(&root_file.filename) {
        Ok(filename) => filename,
        Err(error) => {
            return Ok(unavailable_candidate(
                root_version,
                request,
                Vec::new(),
                Vec::new(),
                &format!("候选文件名不安全：{error}"),
            ));
        }
    };
    let fallback_relative_path = format!("mods/{root_filename}");

    let mut plan = match candidate_plan(client, &root_version.id, options, installed, cancel) {
        Ok(plan) => plan,
        Err(message) if cancel.is_cancelled() => {
            cancel.check()?;
            bail!("{message}");
        }
        Err(message) => {
            return Ok(unavailable_candidate(
                root_version,
                request,
                Vec::new(),
                Vec::new(),
                &format!("生成安装计划失败：{message}"),
            ));
        }
    };
    let root_relative_path = plan
        .primary
        .as_ref()
        .map(|entry| entry.relative_path.clone())
        .unwrap_or_else(|| fallback_relative_path.clone());
    let root_artifact = if let Some(local) = installed_planned_artifact(
        request,
        cache,
        installed,
        root_version,
        &root_file,
        &root_relative_path,
        cancel,
    ) {
        local
    } else {
        match download_planned_artifact(
            client,
            request,
            cache,
            root_version,
            &root_file,
            &root_relative_path,
            cancel,
        ) {
            Ok(planned) => planned,
            Err(error) if is_cancelled_error(&error) => return Err(error),
            Err(error) => {
                return Ok(unavailable_candidate(
                    root_version,
                    request,
                    Vec::new(),
                    Vec::new(),
                    &format!("下载或校验候选 JAR 失败：{error:#}"),
                ));
            }
        }
    };
    let root_artifact_info = root_artifact.artifact.clone();
    let trial = retention_options(
        options,
        &plan,
        root_version,
        &root_artifact_info,
        scan,
        &request.environment,
    );
    let options = if *try_retention
        && !trial.retained_pins.is_empty()
        && let Ok(retained) = candidate_plan(client, &root_version.id, &trial, installed, cancel)
        && retained.blocking_issues().next().is_none()
        && trial.retained_pins.values().all(|id| {
            retained
                .satisfied
                .iter()
                .any(|entry| &entry.version_id == id)
        }) {
        plan = retained;
        &trial
    } else {
        *try_retention = false;
        options
    };
    ensure_not_cancelled(cancel)?;
    let mut artifacts = vec![root_artifact];
    let mut metadata_conflicts =
        metadata_conflicts_for_artifact(&root_artifact_info, root_version, &request.environment);
    let root_metadata_blocking = metadata_conflicts.iter().any(|conflict| conflict.blocking);

    if plan.primary.is_none() || plan.blocking_issues().next().is_some() {
        let blocking_issues = blocking_issues_for_changed_without_preview(
            &metadata_conflicts,
            &root_artifact_info,
            &plan,
        );
        let mut recommendation = empty_recommendation(
            root_version,
            request,
            RecommendationCompatibilityStatus::Incompatible,
            &blocking_issues,
            metadata_conflicts,
            "plan_unavailable",
        );
        recommendation.recommendation_reason = recommendation_reason(
            recommendation.compatibility_status,
            &plan,
            &recommendation.blocking_issues,
            &recommendation.metadata_conflicts,
            None,
        );
        recommendation.confidence = RecommendationConfidence::Low;
        plan.compatibility_context = base_context.clone();
        plan.compatibility_fingerprint = String::new();
        crate::modrinth::refresh_plan_token(&mut plan, options)
            .map_err(|error| error.into_anyhow())?;
        recommendation.plan_token = plan.plan_token.clone();
        return Ok(CandidateEvaluation {
            recommendation,
            plan: None,
        });
    }
    if root_metadata_blocking {
        let blocking_issues = blocking_issues_for_changed_without_preview(
            &metadata_conflicts,
            &root_artifact_info,
            &plan,
        );
        let mut recommendation = empty_recommendation(
            root_version,
            request,
            RecommendationCompatibilityStatus::Incompatible,
            &blocking_issues,
            metadata_conflicts,
            "metadata_conflict",
        );
        recommendation.recommendation_reason = recommendation_reason(
            recommendation.compatibility_status,
            &plan,
            &recommendation.blocking_issues,
            &recommendation.metadata_conflicts,
            None,
        );
        recommendation.confidence = RecommendationConfidence::Low;
        return Ok(CandidateEvaluation {
            recommendation,
            plan: None,
        });
    }

    let mut version_cache =
        HashMap::from([(root_version.id.to_ascii_lowercase(), root_version.clone())]);
    let mut budget_warning = None;
    if let Err(message) = ensure_plan_artifacts(
        client,
        request,
        cache,
        &plan,
        &mut artifacts,
        &mut version_cache,
        cancel,
    ) {
        if cancel.is_cancelled() {
            cancel.check()?;
        }
        budget_warning = Some(message);
    }
    metadata_conflicts =
        all_metadata_conflicts(&artifacts, &root_artifact_info, &request.environment);
    let mut context = context_for_artifacts(base_context, &artifacts);
    let operations = build_preview_operations(&plan, &artifacts);
    let mut preview = if budget_warning.is_none() && !operations.is_empty() {
        match preview_mod_changes(
            &request.game_root,
            &request.environment,
            &operations,
            &context,
        ) {
            Ok(preview) => Some(preview),
            Err(error) => {
                budget_warning = Some(format!("无法模拟变更后的模组集合：{error:#}"));
                None
            }
        }
    } else if operations.is_empty() {
        match preview_mod_changes(&request.game_root, &request.environment, &[], &context) {
            Ok(preview) => Some(preview),
            Err(error) => {
                budget_warning = Some(format!("无法读取当前实例兼容性基线：{error:#}"));
                None
            }
        }
    } else {
        None
    };

    let mut repair_attempts = 0_usize;
    let mut search_options = options.clone();
    let mut tried_versions = HashMap::<String, HashSet<String>>::new();
    for _round in 0..MAX_REPAIR_ROUNDS {
        let Some(current_preview) = preview.as_ref() else {
            break;
        };
        if !current_preview.has_new_blocking_issues {
            break;
        }
        let repair_projects = collect_repair_projects(
            current_preview,
            scan,
            manual_projects,
            &artifacts,
            &plan,
            &root_version.project_id,
        );
        if repair_projects.is_empty() {
            break;
        }
        let current_blocking_keys = blocking_issue_keys(current_preview);
        let mut repaired = false;
        'repair: for project_id in repair_projects {
            let project_key = project_id.to_ascii_lowercase();
            let planned_before = plan_contains_project(&plan, &project_id);
            let exclude = tried_versions.entry(project_key).or_default();
            if let Some(version_id) = planned_version_for_project(&plan, &project_id) {
                exclude.insert(version_id.to_ascii_lowercase());
            }
            for state in installed.project_states(&project_id) {
                exclude.insert(state.version_id.to_ascii_lowercase());
            }
            let versions = match candidate_versions_for_project(
                client,
                cache,
                &project_id,
                request,
                unix_seconds(),
                exclude,
                cancel,
                warnings,
                metadata_stale,
            ) {
                Ok(versions) => versions,
                Err(_) if cancel.is_cancelled() => {
                    cancel.check()?;
                    continue;
                }
                Err(_) => continue,
            };
            for repair_version in versions {
                exclude.insert(repair_version.id.to_ascii_lowercase());
                if repair_attempts >= MAX_REPAIR_ATTEMPTS {
                    budget_warning = Some(format!(
                        "联合调整尝试超过预算上限 {MAX_REPAIR_ATTEMPTS}，其余组合待验证"
                    ));
                    break 'repair;
                }
                repair_attempts += 1;
                ensure_not_cancelled(cancel)?;
                let (merged, next_options) = if planned_before {
                    let attempt_options = search_options
                        .clone()
                        .with_version_override(&project_id, &repair_version.id);
                    let replanned = match candidate_plan(
                        client,
                        &root_version.id,
                        &attempt_options,
                        installed,
                        cancel,
                    ) {
                        Ok(plan) => plan,
                        Err(_) if cancel.is_cancelled() => {
                            cancel.check()?;
                            continue;
                        }
                        Err(_) => continue,
                    };
                    if !planned_version_for_project(&replanned, &project_id)
                        .is_some_and(|version| version.eq_ignore_ascii_case(&repair_version.id))
                    {
                        continue;
                    }
                    (replanned, attempt_options)
                } else {
                    let extra_plan = match candidate_plan(
                        client,
                        &repair_version.id,
                        &search_options,
                        installed,
                        cancel,
                    ) {
                        Ok(plan) => plan,
                        Err(_) if cancel.is_cancelled() => {
                            cancel.check()?;
                            continue;
                        }
                        Err(_) => continue,
                    };
                    let mut merged = plan.clone();
                    if !merge_modrinth_plans(&mut merged, &extra_plan) {
                        continue;
                    }
                    (merged, search_options.clone())
                };
                if merged.blocking_issues().next().is_some() {
                    continue;
                }
                let mut combined_artifacts =
                    prune_artifacts_for_plan(artifacts.clone(), &merged, root_version);
                if let Err(message) = ensure_plan_artifacts(
                    client,
                    request,
                    cache,
                    &merged,
                    &mut combined_artifacts,
                    &mut version_cache,
                    cancel,
                ) {
                    if cancel.is_cancelled() {
                        cancel.check()?;
                    }
                    budget_warning = Some(message);
                    continue;
                }
                let combined_conflicts = all_metadata_conflicts(
                    &combined_artifacts,
                    &root_artifact_info,
                    &request.environment,
                );
                if combined_conflicts.iter().any(|conflict| conflict.blocking) {
                    continue;
                }
                let combined_context = context_for_artifacts(base_context, &combined_artifacts);
                let combined_operations = build_preview_operations(&merged, &combined_artifacts);
                let combined_preview = match preview_mod_changes(
                    &request.game_root,
                    &request.environment,
                    &combined_operations,
                    &combined_context,
                ) {
                    Ok(preview) => preview,
                    Err(_) => continue,
                };
                if combined_preview.has_new_blocking_issues {
                    let combined_blocking_keys = blocking_issue_keys(&combined_preview);
                    let made_progress = current_blocking_keys
                        .iter()
                        .any(|key| !combined_blocking_keys.contains(key))
                        && combined_blocking_keys.len() <= current_blocking_keys.len();
                    if !made_progress {
                        continue;
                    }
                }
                plan = merged;
                search_options = next_options;
                artifacts = combined_artifacts;
                metadata_conflicts = combined_conflicts;
                context = combined_context;
                preview = Some(combined_preview);
                budget_warning = None;
                repaired = true;
                break 'repair;
            }
        }
        if !repaired {
            break;
        }
    }

    let Some(final_preview) = preview.as_ref() else {
        let warning = budget_warning.clone();
        return Ok(unavailable_candidate(
            root_version,
            request,
            metadata_conflicts,
            Vec::new(),
            warning
                .as_deref()
                .unwrap_or("无法完成隔离目录中的完整兼容性模拟"),
        ));
    };
    let mut blocking_issues = blocking_issues_for_changed(
        final_preview,
        &artifacts,
        &metadata_conflicts,
        &root_artifact_info,
        &plan,
    );
    if let Some(warning) = budget_warning.as_ref()
        && !warning.contains("待验证")
        && blocking_issues.is_empty()
    {
        for conflict in metadata_conflicts
            .iter()
            .filter(|conflict| !conflict.blocking)
        {
            let issue = metadata_conflict_issue(conflict, &root_artifact_info);
            if !blocking_issues.contains(&issue) {
                blocking_issues.push(issue);
            }
        }
    }
    let has_unknown_metadata = metadata_conflicts.iter().any(|conflict| !conflict.blocking);
    let has_unknown_issue = final_preview
        .introduced_issues
        .iter()
        .any(|issue| issue.severity == ModIssueSeverity::Unknown)
        || blocking_issues
            .iter()
            .any(|issue| issue.severity == ModIssueSeverity::Unknown);
    let is_current = installed
        .project_version(&root_version.project_id)
        .is_some_and(|version| version.eq_ignore_ascii_case(&root_version.id))
        || base_context.trusted_project_mappings.iter().any(|mapping| {
            mapping
                .project_id
                .eq_ignore_ascii_case(&root_version.project_id)
                && mapping
                    .version_id
                    .as_deref()
                    .is_some_and(|version| version.eq_ignore_ascii_case(&root_version.id))
        });
    let external_replacements = plan
        .replacements
        .iter()
        .filter(|replacement| {
            !replacement
                .project_id
                .eq_ignore_ascii_case(&root_version.project_id)
        })
        .count();

    let status = if !blocking_issues.is_empty() {
        RecommendationCompatibilityStatus::Incompatible
    } else if budget_warning.is_some() || has_unknown_metadata || has_unknown_issue {
        RecommendationCompatibilityStatus::Unverified
    } else if external_replacements > 0 {
        RecommendationCompatibilityStatus::RequiresChanges
    } else if !plan.required.is_empty() {
        RecommendationCompatibilityStatus::CompatibleWithDependencies
    } else {
        RecommendationCompatibilityStatus::Compatible
    };
    let confidence = match status {
        RecommendationCompatibilityStatus::Compatible
        | RecommendationCompatibilityStatus::CompatibleWithDependencies
        | RecommendationCompatibilityStatus::RequiresChanges => RecommendationConfidence::Verified,
        RecommendationCompatibilityStatus::Unverified => RecommendationConfidence::Medium,
        RecommendationCompatibilityStatus::Incompatible => RecommendationConfidence::Low,
        RecommendationCompatibilityStatus::Unavailable => RecommendationConfidence::Unknown,
    };

    plan.compatibility_context = context.clone();
    plan.compatibility_fingerprint = crate::modrinth::compatibility_fingerprint(final_preview);
    crate::modrinth::refresh_plan_token(&mut plan, options).map_err(|error| error.into_anyhow())?;
    let required_dependencies = plan
        .required
        .iter()
        .filter(|entry| {
            !plan.replacements.iter().any(|replacement| {
                replacement
                    .project_id
                    .eq_ignore_ascii_case(&entry.project_id)
            }) && !installed
                .project_version(&entry.project_id)
                .is_some_and(|version| version.eq_ignore_ascii_case(&entry.version_id))
        })
        .map(|entry| {
            dependency_view(
                entry,
                &plan,
                &artifacts,
                installed,
                request.environment.minecraft_version.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    let optional_dependencies = plan
        .optional
        .iter()
        .map(|entry| {
            dependency_view(
                entry,
                &plan,
                &artifacts,
                installed,
                request.environment.minecraft_version.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    let satisfied_dependencies = plan
        .satisfied
        .iter()
        .map(|entry| {
            dependency_view(
                entry,
                &plan,
                &artifacts,
                installed,
                request.environment.minecraft_version.as_deref(),
            )
        })
        .collect::<Vec<_>>();
    let mut warnings = Vec::new();
    for issue in plan
        .missing
        .iter()
        .chain(&plan.unresolved)
        .filter(|issue| !issue.blocking)
    {
        warnings.push(issue.message.clone());
    }
    for issue in &final_preview.introduced_issues {
        if !issue.blocking && issue.severity != ModIssueSeverity::Unknown {
            warnings.push(issue.message.clone());
        }
    }
    for conflict in metadata_conflicts
        .iter()
        .filter(|conflict| !conflict.blocking)
    {
        warnings.push(conflict.message.clone());
    }
    if let Some(budget_warning) = &budget_warning {
        warnings.push(budget_warning.clone());
    }
    if final_preview.before.has_blocking_issues() {
        warnings.push(format!(
            "当前实例在本次操作前已有 {} 个阻断问题；候选版本未引入新的阻断，但原问题仍需处理。",
            final_preview
                .before
                .issues
                .iter()
                .filter(|issue| issue.blocking)
                .count()
        ));
    }
    warnings.sort();
    warnings.dedup();
    let requires_confirmation = !plan.replacements.is_empty()
        || matches!(
            status,
            RecommendationCompatibilityStatus::Unverified
                | RecommendationCompatibilityStatus::RequiresChanges
        );
    let resolved_raw_version =
        select_official_metadata(&root_artifact_info, root_version, &request.environment)
            .and_then(|metadata| metadata.version.clone())
            .or_else(|| root_artifact_info.raw_version.clone());
    let mut recommendation = ModVersionRecommendation {
        project_id: root_version.project_id.clone(),
        version_id: root_version.id.clone(),
        version_number: root_version.version_number.clone(),
        display_version: display_version(
            root_version,
            request.environment.minecraft_version.as_deref(),
        ),
        raw_version: resolved_raw_version,
        release_type: root_version.version_type,
        published_at: root_version.date_published.clone(),
        changelog: bounded_changelog(root_version.changelog.as_deref()),
        compatibility_status: status,
        recommended: false,
        recommendation_reason: recommendation_reason(
            status,
            &plan,
            &blocking_issues,
            &metadata_conflicts,
            budget_warning.as_deref().or_else(|| {
                final_preview
                    .introduced_issues
                    .iter()
                    .find(|issue| issue.severity == ModIssueSeverity::Unknown)
                    .map(|issue| issue.message.as_str())
            }),
        ),
        confidence,
        requires_confirmation,
        required_dependencies,
        optional_dependencies,
        satisfied_dependencies,
        conflicts: blocking_issues.clone(),
        missing_dependencies: plan.missing.clone(),
        replacements: plan.replacements.clone(),
        affected_installed_mods: final_preview.affected_dependents.clone(),
        alternative_versions: Vec::new(),
        blocking_issues,
        warnings,
        metadata_conflicts,
        download_size: plan.total_bytes,
        plan_token: plan.plan_token.clone(),
        is_current,
        installable: status.is_verified(),
        compatibility_preview: Some(final_preview.clone()),
    };
    if status.is_verified() && *try_retention {
        for entry in &plan.satisfied {
            if options
                .retained_pins
                .values()
                .any(|id| id == &entry.version_id)
            {
                recommendation
                    .recommendation_reason
                    .push_str(&format!(" 保留已安装的 {}。", entry.name));
            }
        }
    }
    if !status.is_verified() {
        recommendation.installable = false;
    }
    progress(ModRecommendationProgress::new(
        "checking",
        1,
        1,
        format!(
            "{}：{}",
            recommendation.display_version,
            recommendation.compatibility_status.as_str()
        ),
    ));
    Ok(CandidateEvaluation {
        recommendation,
        plan: Some(plan),
    })
}

impl PlannedArtifact {
    fn top_level_mod_ids(&self) -> Vec<String> {
        self.artifact.top_level_mod_ids()
    }
}

fn blocking_issues_for_changed_without_preview(
    metadata_conflicts: &[ModMetadataConflict],
    root: &ArtifactInfo,
    plan: &ModrinthPlan,
) -> Vec<ModCompatibilityIssue> {
    let mut issues = metadata_conflicts
        .iter()
        .filter(|conflict| conflict.blocking)
        .map(|conflict| metadata_conflict_issue(conflict, root))
        .collect::<Vec<_>>();
    issues.extend(
        plan.blocking_issues()
            .map(|issue| plan_issue_to_compat_issue(issue, root)),
    );
    issues
}

fn empty_recommendation(
    version: &ModrinthVersion,
    request: &ModRecommendationRequest,
    status: RecommendationCompatibilityStatus,
    blocking_issues: &[ModCompatibilityIssue],
    metadata_conflicts: Vec<ModMetadataConflict>,
    _reason_key: &str,
) -> ModVersionRecommendation {
    ModVersionRecommendation {
        project_id: version.project_id.clone(),
        version_id: version.id.clone(),
        version_number: version.version_number.clone(),
        display_version: display_version(version, request.environment.minecraft_version.as_deref()),
        raw_version: None,
        release_type: version.version_type,
        published_at: version.date_published.clone(),
        changelog: bounded_changelog(version.changelog.as_deref()),
        compatibility_status: status,
        recommended: false,
        recommendation_reason: String::new(),
        confidence: RecommendationConfidence::Unknown,
        requires_confirmation: false,
        required_dependencies: Vec::new(),
        optional_dependencies: Vec::new(),
        satisfied_dependencies: Vec::new(),
        conflicts: blocking_issues.to_vec(),
        missing_dependencies: Vec::new(),
        replacements: Vec::new(),
        affected_installed_mods: Vec::new(),
        alternative_versions: Vec::new(),
        blocking_issues: blocking_issues.to_vec(),
        warnings: Vec::new(),
        metadata_conflicts,
        download_size: primary_file(version)
            .map(|file| file.size)
            .unwrap_or_default(),
        plan_token: String::new(),
        is_current: false,
        installable: false,
        compatibility_preview: None,
    }
}

fn unavailable_candidate(
    version: &ModrinthVersion,
    request: &ModRecommendationRequest,
    metadata_conflicts: Vec<ModMetadataConflict>,
    blocking_issues: Vec<ModCompatibilityIssue>,
    reason: &str,
) -> CandidateEvaluation {
    let mut recommendation = empty_recommendation(
        version,
        request,
        RecommendationCompatibilityStatus::Unavailable,
        &blocking_issues,
        metadata_conflicts,
        reason,
    );
    recommendation.recommendation_reason = reason.to_string();
    recommendation.warnings.push(reason.to_string());
    recommendation.confidence = RecommendationConfidence::Unknown;
    CandidateEvaluation {
        recommendation,
        plan: None,
    }
}

struct RecommendationComputation {
    report: ModRecommendationReport,
    plans: BTreeMap<String, ModrinthPlan>,
}

pub fn recommend_mod_versions(
    request: &ModRecommendationRequest,
    client: &ModrinthClient,
    cancel: &CancelToken,
    progress: impl FnMut(ModRecommendationProgress),
) -> Result<ModRecommendationReport> {
    Ok(recommend_internal(request, client, cancel, true, progress)?.report)
}

pub fn resolve_mod_installation(
    request: &ModRecommendationRequest,
    client: &ModrinthClient,
    cancel: &CancelToken,
    progress: impl FnMut(ModRecommendationProgress),
) -> Result<ResolvedModInstallation> {
    let computation = recommend_internal(request, client, cancel, false, progress)?;
    let selected = if let Some(requested) = requested_version_id(request) {
        computation
            .report
            .candidates
            .iter()
            .find(|candidate| candidate.version_id.eq_ignore_ascii_case(requested))
            .cloned()
    } else {
        computation
            .report
            .recommended_version_id
            .as_deref()
            .and_then(|recommended| {
                computation
                    .report
                    .candidates
                    .iter()
                    .find(|candidate| candidate.version_id.eq_ignore_ascii_case(recommended))
                    .cloned()
            })
    };
    let mut warnings = computation.report.warnings;
    if let Some(requested) = requested_version_id(request)
        && selected.is_none()
    {
        warnings.push(format!(
            "指定的版本 {requested} 不存在、无法读取或不属于该项目；不会回退安装其他版本"
        ));
    }
    let plan = selected.as_ref().and_then(|candidate| {
        computation
            .plans
            .get(&candidate.version_id.to_ascii_lowercase())
            .cloned()
    });
    let installable = selected
        .as_ref()
        .is_some_and(|candidate| candidate.installable && candidate.blocking_issues.is_empty())
        && plan.as_ref().is_some_and(ModrinthPlan::is_installable);
    let requires_confirmation = selected
        .as_ref()
        .is_some_and(|candidate| candidate.requires_confirmation);
    let blocking_issues = selected
        .as_ref()
        .map(|candidate| candidate.blocking_issues.clone())
        .unwrap_or_default();
    Ok(ResolvedModInstallation {
        instance_id: request.instance_id.clone(),
        project_id: request.project_id.clone(),
        requested_version_id: requested_version_id(request).map(str::to_string),
        selected,
        plan,
        installable,
        requires_confirmation,
        blocking_issues,
        warnings,
        from_cache: computation.report.from_cache,
        stale: computation.report.stale,
    })
}

fn batch_install_error(
    code: ModrinthErrorCode,
    message: impl Into<String>,
    technical_details: Option<String>,
    plan: Option<&ModrinthPlan>,
) -> ModrinthInstallError {
    let mut error = ModrinthInstallError::other(message, technical_details);
    error.code = code;
    if let Some(plan) = plan {
        error = error.with_plan(plan);
    }
    error
}

fn batch_cancelled_error(plan: Option<&ModrinthPlan>) -> ModrinthInstallError {
    batch_install_error(
        ModrinthErrorCode::Cancelled,
        "批量安装已取消，未修改任何文件。",
        Some("batch operation cancelled".to_string()),
        plan,
    )
}

fn batch_error_from_anyhow(
    context: &str,
    error: anyhow::Error,
    plan: Option<&ModrinthPlan>,
) -> ModrinthInstallError {
    if let Some(error) = error.downcast_ref::<ModrinthInstallError>() {
        let mut structured = error.clone();
        if structured.plan.is_none()
            && let Some(plan) = plan
        {
            structured = structured.with_plan(plan);
        }
        return structured;
    }
    if is_cancelled_error(&error) {
        return batch_cancelled_error(plan);
    }
    if let Some(error) = error.downcast_ref::<ModrinthError>() {
        let mut structured = ModrinthInstallError::from_modrinth_ref(error);
        if !context.trim().is_empty() {
            structured.message = format!("{context}：{}", structured.message);
        }
        if let Some(plan) = plan {
            structured = structured.with_plan(plan);
        }
        return structured;
    }
    batch_install_error(
        ModrinthErrorCode::InvalidPlan,
        format!("{context}：{error:#}"),
        Some(format!("{error:#}")),
        plan,
    )
}

fn batch_plan_issue(
    kind: ModrinthPlanIssueKind,
    code: ModrinthErrorCode,
    project_id: Option<&str>,
    version_id: Option<&str>,
    message: impl Into<String>,
    blocking: bool,
) -> ModrinthPlanIssue {
    ModrinthPlanIssue {
        kind,
        project_id: project_id.map(str::to_string),
        version_id: version_id.map(str::to_string),
        dependency_type: None,
        message: message.into(),
        blocking,
        code: Some(code),
        technical_details: None,
    }
}

fn compatibility_issue_to_plan_issue(issue: &ModCompatibilityIssue) -> ModrinthPlanIssue {
    let kind = match issue.code {
        ModCompatibilityIssueCode::MissingRequiredDependency
        | ModCompatibilityIssueCode::MissingEmbeddedDependency
        | ModCompatibilityIssueCode::DisabledRequiredDependency => ModrinthPlanIssueKind::Missing,
        ModCompatibilityIssueCode::DependencyCycle => ModrinthPlanIssueKind::Cycle,
        ModCompatibilityIssueCode::IncompatibleDependencyVersion
        | ModCompatibilityIssueCode::IncompatibleMinecraftVersion
        | ModCompatibilityIssueCode::IncompatibleLoader
        | ModCompatibilityIssueCode::IncompatibleLoaderVersion
        | ModCompatibilityIssueCode::IncompatibleJavaVersion => ModrinthPlanIssueKind::Incompatible,
        _ => ModrinthPlanIssueKind::Conflict,
    };
    ModrinthPlanIssue {
        kind,
        project_id: None,
        version_id: None,
        dependency_type: None,
        message: issue.message.clone(),
        blocking: issue.blocking,
        code: Some(ModrinthErrorCode::CompatibilityConflict),
        technical_details: Some(format!(
            "compatibilityIssue={:?}; modId={}; relatedModId={}",
            issue.code,
            issue.mod_id,
            issue.related_mod_id.as_deref().unwrap_or("")
        )),
    }
}

fn dedup_plan_issues(issues: &mut Vec<ModrinthPlanIssue>) {
    let mut seen = HashSet::new();
    issues.retain(|issue| {
        seen.insert(format!(
            "{}|{}|{}|{}|{}|{:?}",
            issue.kind.as_str(),
            issue.project_id.as_deref().unwrap_or(""),
            issue.version_id.as_deref().unwrap_or(""),
            issue.blocking,
            issue.message,
            issue.code
        ))
    });
}

fn normalize_batch_plan_issues(plan: &mut ModrinthPlan) {
    dedup_plan_issues(&mut plan.missing);
    dedup_plan_issues(&mut plan.unresolved);
    dedup_plan_issues(&mut plan.incompatible);
    dedup_plan_issues(&mut plan.conflicts);
    dedup_plan_issues(&mut plan.cycles);
}

fn push_unique_entry(entries: &mut Vec<ModrinthPlanEntry>, entry: &ModrinthPlanEntry) -> bool {
    if let Some(existing) = entries
        .iter_mut()
        .find(|existing| existing.project_id.eq_ignore_ascii_case(&entry.project_id))
    {
        if !existing.version_id.eq_ignore_ascii_case(&entry.version_id) {
            return false;
        }
        if entry.depth < existing.depth {
            *existing = entry.clone();
        }
        return false;
    }
    entries.push(entry.clone());
    true
}

fn push_unique_entry_pair(entries: &mut Vec<ModrinthPlanEntry>, entry: &ModrinthPlanEntry) -> bool {
    if entries.iter().any(|existing| {
        existing.project_id.eq_ignore_ascii_case(&entry.project_id)
            && existing.version_id.eq_ignore_ascii_case(&entry.version_id)
    }) {
        return false;
    }
    entries.push(entry.clone());
    true
}

fn record_batch_planned_version(
    planned_versions: &mut BTreeMap<String, String>,
    project_id: &str,
    version_id: &str,
    origin: &str,
    issues: &mut Vec<ModrinthPlanIssue>,
) -> bool {
    let key = project_id.to_ascii_lowercase();
    if let Some(existing) = planned_versions.get(&key) {
        if existing.eq_ignore_ascii_case(version_id) {
            return true;
        }
        issues.push(batch_plan_issue(
            ModrinthPlanIssueKind::Conflict,
            ModrinthErrorCode::DependencyConflict,
            Some(project_id),
            Some(version_id),
            format!(
                "批量安装计划存在矛盾版本：项目 {} 同时指向版本 {} 和 {}（{}）。",
                project_id, existing, version_id, origin
            ),
            true,
        ));
        return false;
    }
    planned_versions.insert(key, version_id.to_string());
    true
}

fn equivalent_downloads(
    left: &crate::modrinth::ModrinthDownload,
    right: &crate::modrinth::ModrinthDownload,
) -> bool {
    left.project_id.eq_ignore_ascii_case(&right.project_id)
        && left.version_id.eq_ignore_ascii_case(&right.version_id)
        && left
            .relative_path
            .eq_ignore_ascii_case(&right.relative_path)
        && left.url == right.url
        && left.size == right.size
        && left
            .sha1
            .as_deref()
            .zip(right.sha1.as_deref())
            .is_none_or(|(left, right)| left.eq_ignore_ascii_case(right))
        && left.sha1.is_some() == right.sha1.is_some()
        && left
            .sha512
            .as_deref()
            .zip(right.sha512.as_deref())
            .is_none_or(|(left, right)| left.eq_ignore_ascii_case(right))
        && left.sha512.is_some() == right.sha512.is_some()
}

fn equivalent_replacements(left: &ModrinthReplacement, right: &ModrinthReplacement) -> bool {
    left.project_id.eq_ignore_ascii_case(&right.project_id)
        && left
            .installed_version_id
            .eq_ignore_ascii_case(&right.installed_version_id)
        && left
            .target_version_id
            .eq_ignore_ascii_case(&right.target_version_id)
        && left
            .installed_relative_path
            .eq_ignore_ascii_case(&right.installed_relative_path)
        && left
            .target_relative_path
            .eq_ignore_ascii_case(&right.target_relative_path)
        && left
            .installed_sha256
            .as_deref()
            .zip(right.installed_sha256.as_deref())
            .is_none_or(|(left, right)| left.eq_ignore_ascii_case(right))
        && left.installed_sha256.is_some() == right.installed_sha256.is_some()
        && left.installed_enabled == right.installed_enabled
        && left.replacement_type == right.replacement_type
        && left.target_size == right.target_size
}

fn append_resolution_plan_issues(plan: &ModrinthPlan, combined: &mut ModrinthPlan) {
    combined.missing.extend(plan.missing.iter().cloned());
    combined.unresolved.extend(plan.unresolved.iter().cloned());
    combined
        .incompatible
        .extend(plan.incompatible.iter().cloned());
    combined.conflicts.extend(plan.conflicts.iter().cloned());
    combined.cycles.extend(plan.cycles.iter().cloned());
}

fn merge_batch_resolutions(
    resolutions: &[(ModBatchItem, ResolvedModInstallation)],
) -> ModrinthPlan {
    let mut combined = ModrinthPlan::default();
    let mut new_conflicts = Vec::new();
    let mut planned_versions = BTreeMap::<String, String>::new();
    let mut main_root_projects = BTreeSet::<String>::new();
    let mut main_entries = Vec::<ModrinthPlanEntry>::new();
    let mut dependency_required = Vec::<ModrinthPlanEntry>::new();

    for (item, resolution) in resolutions {
        if let Some(plan) = &resolution.plan {
            append_resolution_plan_issues(plan, &mut combined);
        }
        let Some(selected) = resolution.selected.as_ref() else {
            let reason = resolution
                .warnings
                .iter()
                .find(|warning| !warning.trim().is_empty())
                .cloned()
                .unwrap_or_else(|| "没有找到可安装的模组版本。".to_string());
            new_conflicts.push(batch_plan_issue(
                ModrinthPlanIssueKind::Missing,
                ModrinthErrorCode::NotFound,
                Some(item.project_id.trim()),
                item.version_id.as_deref(),
                format!(
                    "无法为项目 {} 生成联合安装计划：{}",
                    item.project_id.trim(),
                    reason
                ),
                true,
            ));
            continue;
        };
        if !selected
            .project_id
            .eq_ignore_ascii_case(item.project_id.trim())
        {
            new_conflicts.push(batch_plan_issue(
                ModrinthPlanIssueKind::Conflict,
                ModrinthErrorCode::DependencyConflict,
                Some(item.project_id.trim()),
                Some(&selected.version_id),
                format!(
                    "项目 {} 解析出的版本属于其他项目 {}，已拒绝生成批量计划。",
                    item.project_id.trim(),
                    selected.project_id
                ),
                true,
            ));
            continue;
        }
        if let Some(requested_version) = item.version_id.as_deref()
            && !selected
                .version_id
                .eq_ignore_ascii_case(requested_version.trim())
        {
            new_conflicts.push(batch_plan_issue(
                ModrinthPlanIssueKind::Conflict,
                ModrinthErrorCode::DependencyConflict,
                Some(&selected.project_id),
                Some(requested_version),
                format!(
                    "项目 {} 请求安装版本 {}，但解析结果为 {}；已拒绝混用不同版本。",
                    selected.project_id, requested_version, selected.version_id
                ),
                true,
            ));
            continue;
        }

        let mut has_blocking = false;
        for issue in &selected.blocking_issues {
            has_blocking |= issue.blocking;
            new_conflicts.push(compatibility_issue_to_plan_issue(issue));
        }
        if (!resolution.installable
            || !selected.installable
            || !selected.compatibility_status.is_verified())
            && !has_blocking
        {
            let reason = selected.recommendation_reason.trim();
            new_conflicts.push(batch_plan_issue(
                ModrinthPlanIssueKind::Conflict,
                ModrinthErrorCode::CompatibilityConflict,
                Some(&selected.project_id),
                Some(&selected.version_id),
                if reason.is_empty() {
                    "所选版本未通过联合兼容性预检，不能安装。".to_string()
                } else {
                    format!("所选版本未通过联合兼容性预检：{reason}")
                },
                true,
            ));
        }

        let Some(plan) = resolution.plan.as_ref() else {
            new_conflicts.push(batch_plan_issue(
                ModrinthPlanIssueKind::Unresolved,
                ModrinthErrorCode::DependencyConflict,
                Some(&selected.project_id),
                Some(&selected.version_id),
                format!(
                    "项目 {} 版本 {} 缺少可执行的安装计划。",
                    selected.project_id, selected.version_id
                ),
                true,
            ));
            continue;
        };
        let Some(primary) = plan.primary.as_ref() else {
            new_conflicts.push(batch_plan_issue(
                ModrinthPlanIssueKind::Unresolved,
                ModrinthErrorCode::DependencyConflict,
                Some(&selected.project_id),
                Some(&selected.version_id),
                format!(
                    "项目 {} 版本 {} 的安装计划缺少主项。",
                    selected.project_id, selected.version_id
                ),
                true,
            ));
            continue;
        };
        if !primary
            .project_id
            .eq_ignore_ascii_case(&selected.project_id)
            || !primary
                .version_id
                .eq_ignore_ascii_case(&selected.version_id)
        {
            new_conflicts.push(batch_plan_issue(
                ModrinthPlanIssueKind::Conflict,
                ModrinthErrorCode::DependencyConflict,
                Some(&selected.project_id),
                Some(&selected.version_id),
                format!(
                    "项目 {} 的主项与已选版本 {} 不一致，已拒绝生成批量计划。",
                    selected.project_id, selected.version_id
                ),
                true,
            ));
            continue;
        }
        if record_batch_planned_version(
            &mut planned_versions,
            &selected.project_id,
            &selected.version_id,
            "批量主项",
            &mut new_conflicts,
        ) {
            main_root_projects.insert(selected.project_id.to_ascii_lowercase());
            main_entries.push(primary.clone());
        }
    }

    let mut downloads_by_project = BTreeMap::<String, crate::modrinth::ModrinthDownload>::new();
    let mut download_path_owners = BTreeMap::<String, String>::new();
    for (_, resolution) in resolutions {
        let Some(plan) = resolution.plan.as_ref() else {
            continue;
        };
        for download in &plan.download_items {
            if !record_batch_planned_version(
                &mut planned_versions,
                &download.project_id,
                &download.version_id,
                "联合下载项",
                &mut new_conflicts,
            ) {
                continue;
            }
            let project_key = download.project_id.to_ascii_lowercase();
            if let Some(existing) = downloads_by_project.get(&project_key) {
                if !equivalent_downloads(existing, download) {
                    new_conflicts.push(batch_plan_issue(
                        ModrinthPlanIssueKind::Conflict,
                        ModrinthErrorCode::DependencyConflict,
                        Some(&download.project_id),
                        Some(&download.version_id),
                        format!(
                            "项目 {} 版本 {} 在联合计划中出现不一致的下载文件定义。",
                            download.project_id, download.version_id
                        ),
                        true,
                    ));
                }
                continue;
            }
            let path_key = download.relative_path.to_ascii_lowercase();
            if let Some(other) = download_path_owners.get(&path_key)
                && !other.eq_ignore_ascii_case(&project_key)
            {
                new_conflicts.push(batch_plan_issue(
                    ModrinthPlanIssueKind::Conflict,
                    ModrinthErrorCode::DependencyConflict,
                    Some(&download.project_id),
                    Some(&download.version_id),
                    format!(
                        "批量计划中的目标文件 {} 同时被项目 {} 和 {} 占用。",
                        download.relative_path, other, download.project_id
                    ),
                    true,
                ));
                continue;
            }
            download_path_owners.insert(path_key, project_key.clone());
            downloads_by_project.insert(project_key, download.clone());
        }
    }
    combined.download_items = downloads_by_project.values().cloned().collect();

    for (_, resolution) in resolutions {
        let Some(plan) = resolution.plan.as_ref() else {
            continue;
        };
        for required in &plan.required {
            if !record_batch_planned_version(
                &mut planned_versions,
                &required.project_id,
                &required.version_id,
                "必需依赖",
                &mut new_conflicts,
            ) {
                continue;
            }
            let project_key = required.project_id.to_ascii_lowercase();
            if main_root_projects.contains(&project_key) {
                continue;
            }
            let has_download = downloads_by_project
                .get(&project_key)
                .is_some_and(|download| {
                    download
                        .version_id
                        .eq_ignore_ascii_case(&required.version_id)
                });
            if !has_download {
                new_conflicts.push(batch_plan_issue(
                    ModrinthPlanIssueKind::Missing,
                    ModrinthErrorCode::DependencyConflict,
                    Some(&required.project_id),
                    Some(&required.version_id),
                    format!(
                        "必需依赖 {} 版本 {} 缺少对应的下载项。",
                        required.project_id, required.version_id
                    ),
                    true,
                ));
                continue;
            }
            if !push_unique_entry(&mut dependency_required, required) {
                let conflicting = dependency_required.iter().any(|existing| {
                    existing
                        .project_id
                        .eq_ignore_ascii_case(&required.project_id)
                        && !existing
                            .version_id
                            .eq_ignore_ascii_case(&required.version_id)
                });
                if conflicting {
                    new_conflicts.push(batch_plan_issue(
                        ModrinthPlanIssueKind::Conflict,
                        ModrinthErrorCode::DependencyConflict,
                        Some(&required.project_id),
                        Some(&required.version_id),
                        format!(
                            "必需依赖 {} 在批量计划中出现多个冲突版本。",
                            required.project_id
                        ),
                        true,
                    ));
                }
            }
        }
    }

    if let Some(primary) = main_entries.first() {
        combined.primary = Some(primary.clone());
    }
    for entry in main_entries.iter().skip(1) {
        if !push_unique_entry(&mut combined.required, entry) {
            let conflicting = combined.required.iter().any(|existing| {
                existing.project_id.eq_ignore_ascii_case(&entry.project_id)
                    && !existing.version_id.eq_ignore_ascii_case(&entry.version_id)
            });
            if conflicting {
                new_conflicts.push(batch_plan_issue(
                    ModrinthPlanIssueKind::Conflict,
                    ModrinthErrorCode::DependencyConflict,
                    Some(&entry.project_id),
                    Some(&entry.version_id),
                    format!("批量主项 {} 与其他主项版本矛盾。", entry.project_id),
                    true,
                ));
            }
        }
    }
    for entry in dependency_required {
        push_unique_entry(&mut combined.required, &entry);
    }

    let mut replacements_by_project = BTreeMap::<String, ModrinthReplacement>::new();
    let mut replacement_path_owners = BTreeMap::<String, String>::new();
    for (_, resolution) in resolutions {
        let Some(plan) = resolution.plan.as_ref() else {
            continue;
        };
        for replacement in &plan.replacements {
            if !record_batch_planned_version(
                &mut planned_versions,
                &replacement.project_id,
                &replacement.target_version_id,
                "替换目标",
                &mut new_conflicts,
            ) {
                continue;
            }
            let has_target_download = combined.download_items.iter().any(|download| {
                download
                    .project_id
                    .eq_ignore_ascii_case(&replacement.project_id)
                    && download
                        .version_id
                        .eq_ignore_ascii_case(&replacement.target_version_id)
                    && download
                        .relative_path
                        .eq_ignore_ascii_case(&replacement.target_relative_path)
            });
            if !has_target_download {
                new_conflicts.push(batch_plan_issue(
                    ModrinthPlanIssueKind::Conflict,
                    ModrinthErrorCode::ReplacementConfirmationStale,
                    Some(&replacement.project_id),
                    Some(&replacement.target_version_id),
                    format!(
                        "替换目标 {} 版本 {} 缺少匹配的联合下载项，已拒绝生成计划。",
                        replacement.project_id, replacement.target_version_id
                    ),
                    true,
                ));
                continue;
            }
            let project_key = replacement.project_id.to_ascii_lowercase();
            if let Some(existing) = replacements_by_project.get(&project_key) {
                if !equivalent_replacements(existing, replacement) {
                    new_conflicts.push(batch_plan_issue(
                        ModrinthPlanIssueKind::Conflict,
                        ModrinthErrorCode::ReplacementConfirmationStale,
                        Some(&replacement.project_id),
                        Some(&replacement.target_version_id),
                        format!(
                            "项目 {} 的替换确认存在多个不一致方案，请重新生成计划。",
                            replacement.project_id
                        ),
                        true,
                    ));
                }
                continue;
            }
            let installed_path_key = replacement.installed_relative_path.to_ascii_lowercase();
            if let Some(other) = replacement_path_owners.get(&installed_path_key)
                && !other.eq_ignore_ascii_case(&project_key)
            {
                new_conflicts.push(batch_plan_issue(
                    ModrinthPlanIssueKind::Conflict,
                    ModrinthErrorCode::ReplacementConfirmationStale,
                    Some(&replacement.project_id),
                    Some(&replacement.target_version_id),
                    format!(
                        "同一现有文件 {} 被项目 {} 和 {} 同时申请替换。",
                        replacement.installed_relative_path, other, replacement.project_id
                    ),
                    true,
                ));
                continue;
            }
            replacement_path_owners.insert(installed_path_key, project_key.clone());
            replacements_by_project.insert(project_key, replacement.clone());
        }
    }
    combined.replacements = replacements_by_project.values().cloned().collect();

    for (_, resolution) in resolutions {
        let Some(plan) = resolution.plan.as_ref() else {
            continue;
        };
        for embedded in &plan.embedded {
            let project_key = embedded.project_id.to_ascii_lowercase();
            if !record_batch_planned_version(
                &mut planned_versions,
                &embedded.project_id,
                &embedded.version_id,
                "内嵌依赖",
                &mut new_conflicts,
            ) {
                continue;
            }
            if main_root_projects.contains(&project_key)
                || downloads_by_project.contains_key(&project_key)
            {
                continue;
            }
            push_unique_entry_pair(&mut combined.embedded, embedded);
        }
        for optional in &plan.optional {
            let project_key = optional.project_id.to_ascii_lowercase();
            if main_root_projects.contains(&project_key)
                || planned_versions.contains_key(&project_key)
            {
                continue;
            }
            push_unique_entry_pair(&mut combined.optional, optional);
        }
    }

    let mut satisfied_versions = BTreeMap::<String, String>::new();
    for (_, resolution) in resolutions {
        let Some(plan) = resolution.plan.as_ref() else {
            continue;
        };
        for satisfied in &plan.satisfied {
            let project_key = satisfied.project_id.to_ascii_lowercase();
            if main_root_projects.contains(&project_key)
                || planned_versions.contains_key(&project_key)
            {
                continue;
            }
            if let Some(existing) = satisfied_versions.get(&project_key) {
                if !existing.eq_ignore_ascii_case(&satisfied.version_id) {
                    new_conflicts.push(batch_plan_issue(
                        ModrinthPlanIssueKind::Conflict,
                        ModrinthErrorCode::DependencyConflict,
                        Some(&satisfied.project_id),
                        Some(&satisfied.version_id),
                        format!(
                            "项目 {} 的已安装状态在不同预检路径中不一致（{} 与 {}）。",
                            satisfied.project_id, existing, satisfied.version_id
                        ),
                        true,
                    ));
                }
                continue;
            }
            satisfied_versions.insert(project_key, satisfied.version_id.clone());
            combined.satisfied.push(satisfied.clone());
        }
    }

    combined.conflicts.extend(new_conflicts);
    normalize_batch_plan_issues(&mut combined);
    combined.total_bytes = combined
        .download_items
        .iter()
        .map(|download| download.size)
        .sum();
    combined
}

fn preflight_batch_plan(
    combined: &mut ModrinthPlan,
    probe_request: &ModRecommendationRequest,
    base_context: &ModCompatibilityContext,
    client: &ModrinthClient,
    cancel: &CancelToken,
) -> std::result::Result<(), ModrinthInstallError> {
    if cancel.is_cancelled() {
        return Err(batch_cancelled_error(None));
    }
    let (mut cache, _) = RecommendationCache::load(&probe_request.cache_root)
        .map_err(|error| batch_error_from_anyhow("读取模组联合预检缓存失败", error, None))?;
    let environment = &probe_request.environment;
    let mut artifacts = Vec::<PlannedArtifact>::new();
    let mut version_cache = HashMap::<String, ModrinthVersion>::new();
    if let Err(message) = ensure_plan_artifacts(
        client,
        probe_request,
        &mut cache,
        combined,
        &mut artifacts,
        &mut version_cache,
        cancel,
    ) {
        if cancel.is_cancelled() {
            return Err(batch_cancelled_error(Some(combined)));
        }
        combined.conflicts.push(batch_plan_issue(
            ModrinthPlanIssueKind::Conflict,
            ModrinthErrorCode::CompatibilityConflict,
            None,
            None,
            format!("无法完成整批文件的隔离兼容性预检：{message}"),
            true,
        ));
        normalize_batch_plan_issues(combined);
        return Ok(());
    }

    let batch_context = context_for_artifacts(base_context, &artifacts);
    let mut seen_metadata_conflicts = Vec::<ModMetadataConflict>::new();
    for planned in &artifacts {
        let mut conflicts =
            metadata_conflicts_for_artifact(&planned.artifact, &planned.version, environment);
        conflicts.extend(diagnose_dependency_constraint_conflicts(
            &planned.artifact,
            &artifacts,
            environment,
        ));
        for conflict in conflicts {
            if seen_metadata_conflicts.contains(&conflict) {
                continue;
            }
            let mut issue = batch_plan_issue(
                ModrinthPlanIssueKind::Conflict,
                ModrinthErrorCode::CompatibilityConflict,
                Some(&planned.artifact.project_id),
                Some(&planned.artifact.version_id),
                conflict.message.clone(),
                conflict.blocking,
            );
            issue.technical_details = Some(format!(
                "metadataKind={:?}; source={}",
                conflict.kind, conflict.source
            ));
            combined.conflicts.push(issue);
            seen_metadata_conflicts.push(conflict);
        }
    }

    if cancel.is_cancelled() {
        return Err(batch_cancelled_error(Some(combined)));
    }
    let operations = build_preview_operations(combined, &artifacts);
    match preview_mod_changes(
        &probe_request.game_root,
        environment,
        &operations,
        &batch_context,
    ) {
        Ok(preview) => {
            combined.compatibility_fingerprint =
                crate::modrinth::compatibility_fingerprint(&preview);
            for issue in &preview.introduced_issues {
                if !issue.blocking
                    && issue.severity != ModIssueSeverity::Unknown
                    && issue.code == ModCompatibilityIssueCode::MissingRecommendedDependency
                {
                    continue;
                }
                let mut plan_issue = compatibility_issue_to_plan_issue(issue);
                plan_issue.message = format!("整批安装后将新增兼容性问题：{}", issue.message);
                combined.conflicts.push(plan_issue);
            }
        }
        Err(error) => {
            combined.conflicts.push(batch_plan_issue(
                ModrinthPlanIssueKind::Conflict,
                ModrinthErrorCode::CompatibilityConflict,
                None,
                None,
                format!("整批安装的提交前兼容性预览失败：{error:#}"),
                true,
            ));
        }
    }
    combined.compatibility_context = batch_context;
    normalize_batch_plan_issues(combined);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_mod_batch_installation(
    instance_id: &str,
    game_root: &Path,
    cache_root: &Path,
    environment: &ModRuntimeEnvironment,
    compatibility_context: &ModCompatibilityContext,
    items: &[ModBatchItem],
    client: &ModrinthClient,
    cancel: &CancelToken,
    mut progress: impl FnMut(ModRecommendationProgress),
) -> std::result::Result<ModrinthPlan, ModrinthInstallError> {
    if cancel.is_cancelled() {
        return Err(batch_cancelled_error(None));
    }
    let instance_id = instance_id.trim();
    if instance_id.is_empty() {
        return Err(batch_install_error(
            ModrinthErrorCode::InvalidPlan,
            "实例 ID 为空。",
            Some("instance id is empty".to_string()),
            None,
        ));
    }
    if environment
        .minecraft_version
        .as_deref()
        .is_none_or(|version| version.trim().is_empty())
    {
        return Err(batch_install_error(
            ModrinthErrorCode::Incompatible,
            "实例缺少 Minecraft 版本，无法生成批量安装计划。",
            Some("instance has no Minecraft version".to_string()),
            None,
        ));
    }
    if loader_slug(environment.loader.as_ref()).is_none() {
        return Err(batch_install_error(
            ModrinthErrorCode::Incompatible,
            "当前实例没有受支持的模组加载器，无法生成批量安装计划。",
            Some("instance has no supported mod loader".to_string()),
            None,
        ));
    }
    if items.is_empty() {
        return Err(batch_install_error(
            ModrinthErrorCode::InvalidPlan,
            "请至少选择一个要批量安装的模组。",
            Some("batch items are empty".to_string()),
            None,
        ));
    }
    if items.len() > MAX_MOD_BATCH_ITEMS {
        return Err(batch_install_error(
            ModrinthErrorCode::InvalidPlan,
            format!("批量安装最多支持 {MAX_MOD_BATCH_ITEMS} 个项目，请拆分后重试。"),
            Some(format!("batch item count {}", items.len())),
            None,
        ));
    }

    let mut normalized_items = Vec::with_capacity(items.len());
    let mut seen_projects = BTreeMap::<String, usize>::new();
    for (index, item) in items.iter().enumerate() {
        let project_id = item.project_id.trim();
        if project_id.is_empty() {
            return Err(batch_install_error(
                ModrinthErrorCode::InvalidPlan,
                format!("第 {} 个批量项目的 Modrinth 项目 ID 为空。", index + 1),
                Some("batch item project id is empty".to_string()),
                None,
            ));
        }
        let key = project_id.to_ascii_lowercase();
        if let Some(first_index) = seen_projects.insert(key, index) {
            return Err(batch_install_error(
                ModrinthErrorCode::InvalidPlan,
                format!(
                    "批量安装列表包含重复项目 {}（第 {} 项与第 {} 项）；请合并或移除重复项。",
                    project_id,
                    first_index + 1,
                    index + 1
                ),
                Some(format!("duplicate batch project {project_id}")),
                None,
            ));
        }
        let version_id = item
            .version_id
            .as_deref()
            .map(str::trim)
            .filter(|version| !version.is_empty())
            .map(str::to_string);
        normalized_items.push(ModBatchItem {
            project_id: project_id.to_string(),
            version_id,
            include_beta: item.include_beta,
            include_alpha: item.include_alpha,
        });
    }

    let total = normalized_items.len() as u64;
    let mut resolutions = Vec::with_capacity(normalized_items.len());
    for (index, item) in normalized_items.iter().enumerate() {
        if cancel.is_cancelled() {
            return Err(batch_cancelled_error(None));
        }
        progress(ModRecommendationProgress::new(
            "checking",
            index as u64,
            total,
            format!(
                "正在联合预检第 {}/{} 个模组：{}",
                index + 1,
                normalized_items.len(),
                item.project_id
            ),
        ));
        let max_candidates = if item.version_id.is_some() { 1 } else { 10 };
        let request = ModRecommendationRequest::new(
            instance_id,
            game_root,
            cache_root,
            environment.clone(),
            item.project_id.clone(),
        )
        .version_id(item.version_id.clone())
        .release_policy(item.release_policy())
        .compatibility_context(compatibility_context.clone())
        .limits(max_candidates, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ENTRIES);
        let resolution = resolve_mod_installation(&request, client, cancel, |update| {
            progress(ModRecommendationProgress::new(
                "checking",
                index as u64,
                total,
                format!("[{}] {}", item.project_id, update.message),
            ));
        })
        .map_err(|error| {
            batch_error_from_anyhow(
                &format!("联合预检项目 {} 失败", item.project_id),
                error,
                None,
            )
        })?;
        resolutions.push((item.clone(), resolution));
    }

    let mut combined = merge_batch_resolutions(&resolutions);
    let entry_count = combined.primary.iter().count()
        + combined.required.len()
        + combined.optional.len()
        + combined.embedded.len()
        + combined.satisfied.len();
    if entry_count > MAX_MOD_BATCH_ENTRIES {
        combined.conflicts.push(batch_plan_issue(
            ModrinthPlanIssueKind::ResourceLimit,
            ModrinthErrorCode::InvalidPlan,
            None,
            None,
            format!("批量计划包含 {entry_count} 个条目，超过 {MAX_MOD_BATCH_ENTRIES} 项上限。"),
            true,
        ));
    }

    progress(ModRecommendationProgress::new(
        "checking",
        total,
        total,
        "正在执行整批文件与兼容性联合预检",
    ));
    let probe_request = ModRecommendationRequest::new(
        instance_id,
        game_root,
        cache_root,
        environment.clone(),
        "batch",
    )
    .limits(10, DEFAULT_MAX_DEPTH, DEFAULT_MAX_ENTRIES);
    preflight_batch_plan(
        &mut combined,
        &probe_request,
        compatibility_context,
        client,
        cancel,
    )?;

    let mut union_policy = ModrinthReleasePolicy::release_only();
    if normalized_items.iter().any(|item| item.include_beta) {
        union_policy = union_policy.with_beta();
    }
    if normalized_items.iter().any(|item| item.include_alpha) {
        union_policy = union_policy.with_prerelease();
    }
    let mut plan_options = ModrinthPlanOptions::new(
        environment.minecraft_version.clone().unwrap_or_default(),
        loader_slug(environment.loader.as_ref()).unwrap_or("unknown"),
    )
    .release_policy(union_policy)
    .limits(DEFAULT_MAX_DEPTH, MAX_MOD_BATCH_ENTRIES)
    .java_major(environment.java_major)
    .side(environment.side);
    if let Some(loader_version) = environment
        .loader
        .as_ref()
        .map(|loader| loader.version.trim())
        .filter(|version| !version.is_empty())
    {
        plan_options = plan_options.loader_version(loader_version);
    }
    crate::modrinth::refresh_plan_token(&mut combined, &plan_options).map_err(|error| {
        batch_error_from_anyhow("刷新批量安装计划校验令牌失败", error.into_anyhow(), None)
    })?;
    normalize_batch_plan_issues(&mut combined);
    combined.total_bytes = combined
        .download_items
        .iter()
        .map(|download| download.size)
        .sum();

    if combined.primary.is_none() {
        let message = combined
            .blocking_issues()
            .next()
            .map(|issue| issue.message.clone())
            .unwrap_or_else(|| "没有可安装的批量模组计划。".to_string());
        return Err(batch_install_error(
            ModrinthErrorCode::InvalidPlan,
            message,
            Some(format!("batch item count={}", normalized_items.len())),
            Some(&combined),
        ));
    }
    progress(ModRecommendationProgress::new(
        "completed",
        total,
        total,
        "批量安装计划联合预检已完成",
    ));
    Ok(combined)
}

fn recommend_internal(
    request: &ModRecommendationRequest,
    client: &ModrinthClient,
    cancel: &CancelToken,
    allow_result_cache: bool,
    mut progress: impl FnMut(ModRecommendationProgress),
) -> Result<RecommendationComputation> {
    ensure_not_cancelled(cancel)?;
    if request.instance_id.trim().is_empty() {
        bail!("实例 ID 为空");
    }
    if request.project_id.trim().is_empty() {
        bail!("Modrinth 项目 ID 为空");
    }
    if request
        .environment
        .minecraft_version
        .as_deref()
        .is_none_or(|version| version.trim().is_empty())
    {
        bail!("实例缺少 Minecraft 版本，无法推荐模组版本");
    }
    if loader_slug(request.environment.loader.as_ref()).is_none() {
        bail!("当前实例没有受支持的模组加载器，无法推荐模组版本");
    }
    let now = unix_seconds();
    progress(ModRecommendationProgress::new(
        "checking",
        0,
        1,
        "正在读取实例模组与所有权状态",
    ));
    let transaction_dir = request.game_root.join(".mossbridge-tx");
    if fs::symlink_metadata(&transaction_dir).is_ok() {
        crate::transaction::FileTransaction::recover(&request.game_root)
            .context("恢复实例中断事务失败")?;
    }
    let scan = scan_instance_mods(&request.game_root).context("扫描实例模组失败")?;
    let store = ManagedFileStore::load(&request.game_root).context("读取实例文件所有权失败")?;
    let mut installed = ModrinthInstalledMods::inspect(&request.game_root, &store, cancel)
        .map_err(|error| error.into_anyhow())
        .context("检查实例模组文件状态失败")?;
    ensure_not_cancelled(cancel)?;
    let fingerprint = instance_fingerprint(request, &scan, &installed);
    let (mut cache, cache_load_warning) = RecommendationCache::load(&request.cache_root)?;
    let mut warnings = Vec::new();
    if let Some(warning) = cache_load_warning {
        warnings.push(warning);
    }
    let previous_cached = cache.data.recommendations.get(&fingerprint).cloned();
    if allow_result_cache
        && !request.refresh
        && let Some(cached) = previous_cached.as_ref()
        && is_fresh(
            cached.checked_at,
            now,
            MOD_RECOMMENDATION_RESULT_TTL_SECONDS,
        )
    {
        let mut report = cached.report.clone();
        report.from_cache = true;
        report.stale = cached.report.stale;
        if !warnings.is_empty() {
            let existing = report.warnings.clone();
            report.warnings.extend(
                warnings
                    .into_iter()
                    .filter(|warning| !existing.contains(warning)),
            );
        }
        progress(ModRecommendationProgress::new(
            "checking",
            1,
            1,
            "已复用实例级推荐缓存",
        ));
        return Ok(RecommendationComputation {
            report,
            plans: BTreeMap::new(),
        });
    }

    let mut metadata_stale = false;
    let manual_hashes = manual_version_hashes(&scan, &installed, &request.compatibility_context);
    let manual_versions = if manual_hashes.is_empty() {
        BTreeMap::new()
    } else {
        let lookup =
            cache.resolve_unmanaged_hashes(client, &manual_hashes, request.refresh, now, cancel)?;
        if let Some(warning) = lookup.warning {
            warnings.push(warning);
        }
        metadata_stale |= lookup.stale;
        lookup.value
    };
    let mut manual_projects = manual_projects_by_mod_id(&scan, &manual_versions);
    for mapping in &request.compatibility_context.trusted_project_mappings {
        manual_projects
            .entry(mapping.mod_id.to_ascii_lowercase())
            .or_insert_with(|| mapping.project_id.clone());
    }
    let base_context = build_base_context(request, &scan, &installed, &manual_versions);
    populate_known_unmanaged(&mut installed, &scan, &manual_versions, &base_context);
    let baseline = analyze_instance_mods(&request.game_root, &request.environment, &base_context)
        .context("分析当前实例兼容性失败")?;
    let project = if let Some(prefetched) = request.prefetched_project.clone() {
        if !prefetched.id.eq_ignore_ascii_case(&request.project_id) {
            bail!(
                "预取项目 {} 与请求项目 {} 不一致",
                prefetched.id,
                request.project_id
            );
        }
        prefetched
    } else {
        match cache.cached_project(client, &request.project_id, request.refresh, now, cancel) {
            Ok(lookup) => {
                if let Some(warning) = lookup.warning {
                    warnings.push(warning);
                }
                metadata_stale |= lookup.stale;
                lookup.value
            }
            Err(error) if is_cancelled_error(&error) => return Err(error),
            Err(error) => {
                if allow_result_cache && let Some(cached) = previous_cached {
                    let mut report = cached.report;
                    report.from_cache = true;
                    report.stale = true;
                    report.warnings.push(format!(
                        "读取 Modrinth 项目失败，已使用上次推荐缓存：{error:#}"
                    ));
                    return Ok(RecommendationComputation {
                        report,
                        plans: BTreeMap::new(),
                    });
                }
                return Err(error).context("读取 Modrinth 项目失败");
            }
        }
    };
    if project.client_side == ModrinthSide::Unsupported {
        let mut report_warnings = warnings;
        report_warnings.push("Modrinth 项目不支持客户端，当前客户端实例无法推荐版本".to_string());
        let report = ModRecommendationReport {
            instance_id: request.instance_id.clone(),
            project_id: request.project_id.clone(),
            minecraft_version: request.environment.minecraft_version.clone(),
            loader: request.environment.loader.clone(),
            java_major: request.environment.java_major,
            side: request.environment.side,
            generated_at: now,
            from_cache: false,
            stale: metadata_stale,
            baseline,
            recommended_version_id: None,
            candidates: Vec::new(),
            warnings: report_warnings,
            cache_fingerprint: fingerprint,
        };
        let _ = cache.save();
        return Ok(RecommendationComputation {
            report,
            plans: BTreeMap::new(),
        });
    }
    let loader = loader_slug(request.environment.loader.as_ref()).context("缺少模组加载器")?;
    let game_version = request
        .environment
        .minecraft_version
        .clone()
        .context("缺少 Minecraft 版本")?;
    let filter = ModrinthVersionFilter::new()
        .game_version(game_version.clone())
        .loader(loader);
    let mut versions = if let Some(prefetched) = request.prefetched_versions.clone() {
        prefetched
    } else {
        match cache.cached_versions(client, &project.id, &filter, request.refresh, now, cancel) {
            Ok(lookup) => {
                if let Some(warning) = lookup.warning {
                    warnings.push(warning);
                }
                metadata_stale |= lookup.stale;
                lookup.value
            }
            Err(error) if is_cancelled_error(&error) => return Err(error),
            Err(error) => {
                if allow_result_cache && let Some(cached) = previous_cached {
                    let mut report = cached.report;
                    report.from_cache = true;
                    report.stale = true;
                    report.warnings.push(format!(
                        "读取 Modrinth 版本列表失败，已使用上次推荐缓存：{error:#}"
                    ));
                    return Ok(RecommendationComputation {
                        report,
                        plans: BTreeMap::new(),
                    });
                }
                return Err(error).context("读取 Modrinth 版本列表失败");
            }
        }
    };
    if let Some(requested) = requested_version_id(request)
        && !versions
            .iter()
            .any(|version| version.id.eq_ignore_ascii_case(requested))
    {
        match cache.cached_version(
            client,
            Some(&project.id),
            requested,
            request.refresh,
            now,
            cancel,
        ) {
            Ok(lookup) => {
                if let Some(warning) = lookup.warning {
                    warnings.push(warning);
                }
                metadata_stale |= lookup.stale;
                if !lookup.value.project_id.eq_ignore_ascii_case(&project.id) {
                    bail!(
                        "Modrinth 版本 {} 不属于项目 {}",
                        lookup.value.id,
                        project.id
                    );
                }
                versions.push(lookup.value);
            }
            Err(error) if is_cancelled_error(&error) => return Err(error),
            Err(error) => {
                return Err(error).with_context(|| format!("无法读取指定版本 {requested}"));
            }
        }
    }
    for v in &mut versions {
        v.version_type = effective_channel(v);
    }
    versions.retain(|version| {
        version.project_id.eq_ignore_ascii_case(&project.id)
            && (request
                .requested_version_id
                .as_deref()
                .is_some_and(|requested| version.id.eq_ignore_ascii_case(requested))
                || (version_is_officially_compatible(version, &request.environment)
                    && request.release_policy.accepts(version.version_type)))
    });
    if let Some(requested) = requested_version_id(request) {
        versions.sort_by(|left, right| {
            right
                .id
                .eq_ignore_ascii_case(requested)
                .cmp(&left.id.eq_ignore_ascii_case(requested))
                .then_with(|| {
                    let left_release = left.version_type == ModrinthVersionType::Release;
                    let right_release = right.version_type == ModrinthVersionType::Release;
                    right_release.cmp(&left_release).then_with(|| {
                        match compare_official_versions(
                            right,
                            left,
                            Some(game_version.as_str()),
                            Some(loader),
                        ) {
                            Some(ordering) => ordering,
                            None => match (
                                parse_rfc3339_seconds(&right.date_published),
                                parse_rfc3339_seconds(&left.date_published),
                            ) {
                                (Some(right), Some(left)) => right.cmp(&left),
                                _ => Ordering::Equal,
                            },
                        }
                    })
                })
        });
    } else {
        sort_candidate_versions(&mut versions, Some(game_version.as_str()), Some(loader));
    }
    if versions.len() > request.max_candidates {
        warnings.push(format!(
            "共找到 {} 个官方兼容候选，按预算仅评估前 {} 个",
            versions.len(),
            request.max_candidates
        ));
        versions.truncate(request.max_candidates);
    }
    let options = plan_options(request);
    let total = versions.len().max(1) as u64;
    progress(ModRecommendationProgress::new(
        "checking",
        0,
        total,
        format!("正在评估 {} 个候选版本", versions.len()),
    ));
    let mut evaluated = Vec::<CandidateEvaluation>::new();
    for (index, version) in versions.iter().enumerate() {
        ensure_not_cancelled(cancel)?;
        progress(ModRecommendationProgress::new(
            "checking",
            index as u64,
            total,
            format!(
                "正在静态验证 {} ({}/{})",
                display_version(version, Some(game_version.as_str())),
                index + 1,
                versions.len()
            ),
        ));
        let mut evaluate = |retain: &mut bool| {
            evaluate_root_candidate(
                client,
                request,
                &mut cache,
                &scan,
                &installed,
                &manual_projects,
                &base_context,
                &options,
                version,
                retain,
                cancel,
                &mut warnings,
                &mut metadata_stale,
                |_| {},
            )
        };
        let mut retained = true;
        let evaluation = match evaluate(&mut retained) {
            Ok(trial) if retained && !trial.recommendation.installable => {
                match evaluate(&mut false) {
                    Ok(original) if original.recommendation.installable => original,
                    Err(error) if is_cancelled_error(&error) => return Err(error),
                    _ => trial,
                }
            }
            Ok(evaluation) => evaluation,
            Err(error) if is_cancelled_error(&error) => return Err(error),
            Err(error) => unavailable_candidate(
                version,
                request,
                Vec::new(),
                Vec::new(),
                &format!("候选版本分析失败：{error:#}"),
            ),
        };
        evaluated.push(evaluation);
        progress(ModRecommendationProgress::new(
            "checking",
            index as u64 + 1,
            total,
            format!("已完成 {} 个候选版本分析", index + 1),
        ));
    }
    if evaluated.is_empty() {
        warnings.push(format!(
            "Modrinth 项目 {} 没有满足 Minecraft {}、{} 与发布渠道策略的可下载版本",
            project.id, game_version, loader
        ));
    }
    if allow_result_cache
        && evaluated
            .iter()
            .all(|candidate| !candidate.recommendation.compatibility_status.is_verified())
        && previous_cached.as_ref().is_some_and(|cached| {
            cached
                .report
                .candidates
                .iter()
                .any(|candidate| candidate.compatibility_status.is_verified())
        })
        && let Some(cached) = previous_cached
    {
        let mut report = cached.report;
        report.from_cache = true;
        report.stale = true;
        report
            .warnings
            .push("本次网络或候选文件检查未得到已验证推荐，已保留上次有效缓存结果".to_string());
        return Ok(RecommendationComputation {
            report,
            plans: BTreeMap::new(),
        });
    }

    evaluated.sort_by(|left, right| {
        let left_rec = &left.recommendation;
        let right_rec = &right.recommendation;
        let left_version = evaluated_version(left, &versions);
        let right_version = evaluated_version(right, &versions);
        let left_stable = left_version
            .is_some_and(|version| version.version_type == ModrinthVersionType::Release);
        let right_stable = right_version
            .is_some_and(|version| version.version_type == ModrinthVersionType::Release);
        let left_external_replacements = left_rec
            .replacements
            .iter()
            .filter(|replacement| {
                !replacement
                    .project_id
                    .eq_ignore_ascii_case(&request.project_id)
            })
            .count();
        let right_external_replacements = right_rec
            .replacements
            .iter()
            .filter(|replacement| {
                !replacement
                    .project_id
                    .eq_ignore_ascii_case(&request.project_id)
            })
            .count();
        left_rec
            .compatibility_status
            .priority()
            .cmp(&right_rec.compatibility_status.priority())
            .then_with(|| left_external_replacements.cmp(&right_external_replacements))
            .then_with(|| right_stable.cmp(&left_stable))
            .then_with(|| match (left_version, right_version) {
                (Some(left), Some(right)) => {
                    match compare_official_versions(
                        right,
                        left,
                        Some(game_version.as_str()),
                        Some(loader),
                    ) {
                        Some(Ordering::Less) => Ordering::Less,
                        Some(Ordering::Greater) => Ordering::Greater,
                        Some(Ordering::Equal) => Ordering::Equal,
                        None => Ordering::Equal,
                    }
                }
                _ => Ordering::Equal,
            })
            .then_with(|| {
                left_rec
                    .required_dependencies
                    .len()
                    .cmp(&right_rec.required_dependencies.len())
            })
            .then_with(|| {
                left_rec
                    .replacements
                    .len()
                    .cmp(&right_rec.replacements.len())
            })
            .then_with(|| right_rec.version_id.cmp(&left_rec.version_id))
    });
    let recommended_index = evaluated.iter().position(|candidate| {
        candidate.recommendation.compatibility_status.is_verified()
            && candidate.recommendation.installable
    });
    for (index, candidate) in evaluated.iter_mut().enumerate() {
        candidate.recommendation.recommended = Some(index) == recommended_index;
    }
    let alternatives = evaluated
        .iter()
        .map(|candidate| ModVersionAlternative {
            version_id: candidate.recommendation.version_id.clone(),
            version_number: candidate.recommendation.version_number.clone(),
            display_version: candidate.recommendation.display_version.clone(),
            release_type: candidate.recommendation.release_type,
            published_at: candidate.recommendation.published_at.clone(),
            changelog: candidate.recommendation.changelog.clone(),
            is_current: candidate.recommendation.is_current,
            compatibility_status: candidate.recommendation.compatibility_status,
            recommended: candidate.recommendation.recommended,
            recommendation_reason: candidate.recommendation.recommendation_reason.clone(),
            requires_confirmation: candidate.recommendation.requires_confirmation,
            download_size: candidate.recommendation.download_size,
            is_stable: candidate.recommendation.release_type == ModrinthVersionType::Release,
            is_beta: candidate.recommendation.release_type == ModrinthVersionType::Beta,
            is_alpha: matches!(
                candidate.recommendation.release_type,
                ModrinthVersionType::Alpha | ModrinthVersionType::Unknown
            ),
        })
        .collect::<Vec<_>>();
    for candidate in &mut evaluated {
        candidate.recommendation.alternative_versions = alternatives
            .iter()
            .filter(|alternative| {
                !alternative
                    .version_id
                    .eq_ignore_ascii_case(&candidate.recommendation.version_id)
            })
            .take(MAX_ALTERNATIVES)
            .cloned()
            .collect();
        if candidate.recommendation.compatibility_status
            == RecommendationCompatibilityStatus::RequiresChanges
            && candidate.recommendation.recommended
        {
            candidate.recommendation.requires_confirmation = true;
        }
    }
    let recommended_version_id = recommended_index
        .and_then(|index| evaluated.get(index))
        .map(|candidate| candidate.recommendation.version_id.clone());
    let mut plans = BTreeMap::new();
    let mut candidates = Vec::with_capacity(evaluated.len());
    for candidate in evaluated {
        let key = candidate.recommendation.version_id.to_ascii_lowercase();
        if let Some(plan) = candidate.plan {
            plans.insert(key, plan);
        }
        candidates.push(candidate.recommendation);
    }
    warnings.sort();
    warnings.dedup();
    let report = ModRecommendationReport {
        instance_id: request.instance_id.clone(),
        project_id: project.id,
        minecraft_version: request.environment.minecraft_version.clone(),
        loader: request.environment.loader.clone(),
        java_major: request.environment.java_major,
        side: request.environment.side,
        generated_at: now,
        from_cache: false,
        stale: metadata_stale,
        baseline,
        recommended_version_id,
        candidates,
        warnings,
        cache_fingerprint: fingerprint.clone(),
    };
    if allow_result_cache && !metadata_stale {
        cache.data.recommendations.insert(
            fingerprint.clone(),
            CachedRecommendation {
                checked_at: now,
                fingerprint: fingerprint.clone(),
                report: report.clone(),
            },
        );
        if cache.data.recommendations.len() > 64 {
            let mut entries = cache
                .data
                .recommendations
                .iter()
                .map(|(key, cached)| (cached.checked_at, key.clone()))
                .collect::<Vec<_>>();
            entries.sort();
            for (_, key) in entries
                .into_iter()
                .take(cache.data.recommendations.len().saturating_sub(64))
            {
                cache.data.recommendations.remove(&key);
            }
        }
        cache.dirty = true;
    }
    if let Err(error) = cache.save() {
        eprintln!("保存模组推荐缓存失败：{error:#}");
    }
    Ok(RecommendationComputation { report, plans })
}

fn evaluated_version<'a>(
    evaluation: &CandidateEvaluation,
    versions: &'a [ModrinthVersion],
) -> Option<&'a ModrinthVersion> {
    versions.iter().find(|version| {
        version
            .id
            .eq_ignore_ascii_case(&evaluation.recommendation.version_id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mod_test_support::TestDirectory;
    use crate::modrinth::{ModrinthInstallAuthorization, ModrinthInstallReport};
    use crate::packs::LoaderRef;
    use reqwest::blocking::Client;
    use serde_json::{Value, json};
    use sha1::Sha1;
    use std::collections::VecDeque;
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
        path: String,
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
                body: serde_json::to_vec(&value).expect("serialize test JSON"),
                delay: Duration::ZERO,
            }
        }

        fn file(bytes: Vec<u8>) -> Self {
            Self {
                status: 200,
                headers: vec![(
                    "Content-Type".to_string(),
                    "application/java-archive".to_string(),
                )],
                body: bytes,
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

        fn text(status: u16, body: &str) -> Self {
            Self {
                status,
                headers: vec![("Content-Type".to_string(), "text/plain".to_string())],
                body: body.as_bytes().to_vec(),
                delay: Duration::ZERO,
            }
        }

        fn delayed(mut self, delay: Duration) -> Self {
            self.delay = delay;
            self
        }

        fn rate_limited(seconds: &str) -> Self {
            Self {
                status: 429,
                headers: vec![("Retry-After".to_string(), seconds.to_string())],
                body: b"{\"error\":\"rate limited\"}".to_vec(),
                delay: Duration::ZERO,
            }
        }
    }

    #[derive(Default)]
    struct Fixture {
        projects: BTreeMap<String, Value>,
        versions: BTreeMap<String, Vec<Value>>,
        files: BTreeMap<String, Vec<u8>>,
        hashes: BTreeMap<String, Value>,
        overrides: BTreeMap<String, TestResponse>,
        queued_overrides: BTreeMap<String, VecDeque<TestResponse>>,
    }

    impl Fixture {
        fn respond(&mut self, request: &RecordedRequest) -> TestResponse {
            if let Some(response) = self
                .queued_overrides
                .get_mut(&request.path)
                .and_then(VecDeque::pop_front)
            {
                return response;
            }
            if let Some(response) = self.overrides.get(&request.path) {
                return response.clone();
            }
            if request.method == "POST" && request.path == "/v2/version_files" {
                let body: Value = serde_json::from_slice(&request.body).unwrap_or(Value::Null);
                let mut response = serde_json::Map::new();
                for hash in body
                    .get("hashes")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if let Some(version) = self.hashes.get(hash) {
                        response.insert(hash.to_string(), version.clone());
                    }
                }
                return TestResponse::json(Value::Object(response));
            }
            if let Some(file_key) = request.path.strip_prefix("/files/") {
                return self
                    .files
                    .get(file_key.trim_end_matches(".jar"))
                    .cloned()
                    .map(TestResponse::file)
                    .unwrap_or_else(|| TestResponse::empty(404));
            }
            if let Some(project_path) = request.path.strip_prefix("/v2/project/") {
                if let Some(project_id) = project_path.strip_suffix("/version") {
                    return self
                        .versions
                        .get(project_id)
                        .cloned()
                        .map(|versions| TestResponse::json(Value::Array(versions)))
                        .unwrap_or_else(|| TestResponse::empty(404));
                }
                return self
                    .projects
                    .get(project_path)
                    .cloned()
                    .map(TestResponse::json)
                    .unwrap_or_else(|| TestResponse::empty(404));
            }
            if let Some(version_id) = request.path.strip_prefix("/v2/version/") {
                for versions in self.versions.values() {
                    if let Some(version) = versions.iter().find(|version| {
                        version.get("id").and_then(Value::as_str) == Some(version_id)
                    }) {
                        return TestResponse::json(version.clone());
                    }
                }
                return TestResponse::empty(404);
            }
            TestResponse::empty(404)
        }
    }

    struct TestServer {
        address: SocketAddr,
        fixture: Arc<Mutex<Fixture>>,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        active: Arc<Mutex<(usize, usize)>>,
        shutdown: Arc<AtomicBool>,
        listener_thread: Option<thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
            listener
                .set_nonblocking(true)
                .expect("set listener nonblocking");
            let address = listener.local_addr().expect("test server address");
            let fixture = Arc::new(Mutex::new(Fixture::default()));
            let requests = Arc::new(Mutex::new(Vec::new()));
            let active = Arc::new(Mutex::new((0_usize, 0_usize)));
            let shutdown = Arc::new(AtomicBool::new(false));
            let thread_fixture = Arc::clone(&fixture);
            let thread_requests = Arc::clone(&requests);
            let thread_active = Arc::clone(&active);
            let thread_shutdown = Arc::clone(&shutdown);
            let listener_thread = thread::spawn(move || {
                while !thread_shutdown.load(AtomicOrdering::Acquire) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let fixture = Arc::clone(&thread_fixture);
                            let requests = Arc::clone(&thread_requests);
                            let active = Arc::clone(&thread_active);
                            thread::spawn(move || {
                                handle_connection(stream, fixture, requests, active);
                            });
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
                fixture,
                requests,
                active,
                shutdown,
                listener_thread: Some(listener_thread),
            }
        }

        fn base_url(&self) -> String {
            format!("http://{}/v2", self.address)
        }

        fn origin(&self) -> String {
            format!("http://{}", self.address)
        }

        fn add_project(&self, project_id: &str, title: &str) {
            self.fixture
                .lock()
                .unwrap()
                .projects
                .insert(project_id.to_string(), project_value(project_id, title));
        }

        #[allow(clippy::too_many_arguments)]
        fn add_version(
            &self,
            project_id: &str,
            version_id: &str,
            version_number: &str,
            version_type: &str,
            published_at: &str,
            dependencies: Vec<Value>,
            jar: Vec<u8>,
            changelog: Option<&str>,
        ) -> Value {
            let sha1 = {
                let mut hasher = Sha1::new();
                hasher.update(&jar);
                hex::encode(hasher.finalize())
            };
            let file_name = format!("{project_id}-{version_id}.jar");
            let version = json!({
                "id": version_id,
                "project_id": project_id,
                "name": format!("{project_id} {version_number}"),
                "version_number": version_number,
                "version_type": version_type,
                "game_versions": ["1.21.1"],
                "loaders": ["neoforge"],
                "date_published": published_at,
                "downloads": 100,
                "files": [{
                    "url": format!("{}/files/{version_id}.jar", self.origin()),
                    "filename": file_name,
                    "primary": true,
                    "size": jar.len(),
                    "hashes": {"sha1": sha1, "sha512": null}
                }],
                "dependencies": dependencies,
                "changelog": changelog
            });
            let mut fixture = self.fixture.lock().unwrap();
            fixture.files.insert(version_id.to_string(), jar);
            fixture
                .versions
                .entry(project_id.to_string())
                .or_default()
                .push(version.clone());
            version
        }

        fn register_hash(&self, hash: &str, project_id: &str, version_id: &str) {
            let version = self
                .fixture
                .lock()
                .unwrap()
                .versions
                .get(project_id)
                .and_then(|versions| {
                    versions
                        .iter()
                        .find(|version| version["id"] == version_id)
                        .cloned()
                })
                .expect("registered version");
            self.fixture
                .lock()
                .unwrap()
                .hashes
                .insert(hash.to_string(), version);
        }

        fn set_override(&self, path: &str, response: TestResponse) {
            self.fixture
                .lock()
                .unwrap()
                .overrides
                .insert(path.to_string(), response);
        }

        fn queue_override(&self, path: &str, response: TestResponse) {
            self.fixture
                .lock()
                .unwrap()
                .queued_overrides
                .entry(path.to_string())
                .or_default()
                .push_back(response);
        }

        fn requests(&self) -> Vec<RecordedRequest> {
            self.requests.lock().unwrap().clone()
        }

        fn max_active(&self) -> usize {
            self.active.lock().unwrap().1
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

    fn handle_connection(
        mut stream: TcpStream,
        fixture: Arc<Mutex<Fixture>>,
        requests: Arc<Mutex<Vec<RecordedRequest>>>,
        active: Arc<Mutex<(usize, usize)>>,
    ) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_nodelay(true);
        let Some(request) = read_request(&mut stream) else {
            return;
        };
        {
            let mut active = active.lock().unwrap();
            active.0 += 1;
            active.1 = active.1.max(active.0);
        }
        requests.lock().unwrap().push(request.clone());
        let response = fixture.lock().unwrap().respond(&request);
        if !response.delay.is_zero() {
            thread::sleep(response.delay);
        }
        {
            let mut active = active.lock().unwrap();
            active.0 = active.0.saturating_sub(1);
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
        let content_length = lines
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while raw.len() < header_end + content_length {
            match stream.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(read) => raw.extend_from_slice(&buffer[..read]),
            }
        }
        let body_end = (header_end + content_length).min(raw.len());
        Some(RecordedRequest {
            method,
            path,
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
            .user_agent("mossbridge/recommendation-test")
            .build()
            .expect("build test HTTP client");
        ModrinthClient::with_client(server.base_url(), client)
            .expect("create test Modrinth client")
            .with_retry_policy(retries, Duration::from_secs(2))
            .with_request_timeout(timeout)
    }

    fn environment(instance_id: &str) -> ModRuntimeEnvironment {
        ModRuntimeEnvironment::new(
            instance_id,
            Some("1.21.1".to_string()),
            Some(LoaderRef {
                kind: LoaderKind::NeoForge,
                version: "21.1.268".to_string(),
            }),
        )
        .with_java_major(Some(21))
        .with_side(crate::mod_dependencies::ModEnvironment::Client)
    }

    fn project_value(project_id: &str, title: &str) -> Value {
        json!({
            "id": project_id,
            "slug": title.to_ascii_lowercase().replace(' ', "-"),
            "title": title,
            "description": format!("{title} test project"),
            "project_type": "mod",
            "game_versions": ["1.21.1"],
            "loaders": ["neoforge"],
            "versions": [],
            "client_side": "required",
            "server_side": "optional"
        })
    }

    fn environment_for(
        instance_id: &str,
        minecraft_version: &str,
        loader: LoaderRef,
    ) -> ModRuntimeEnvironment {
        ModRuntimeEnvironment::new(
            instance_id,
            Some(minecraft_version.to_string()),
            Some(loader),
        )
        .with_java_major(Some(21))
        .with_side(crate::mod_dependencies::ModEnvironment::Client)
    }

    fn request(
        directory: &TestDirectory,
        project_id: &str,
        requested_version: Option<&str>,
    ) -> ModRecommendationRequest {
        ModRecommendationRequest::new(
            "instance-test",
            directory.game_root(),
            directory.cache_root(),
            environment("instance-test"),
            project_id,
        )
        .version_id(requested_version.map(str::to_string))
        .limits(8, 6, 32)
    }

    fn dependency(kind: &str, project_id: Option<&str>, version_id: Option<&str>) -> Value {
        json!({
            "version_id": version_id,
            "project_id": project_id,
            "file_name": null,
            "dependency_type": kind
        })
    }

    fn jar_bytes(entries: &[(&str, &[u8])]) -> Vec<u8> {
        owned_jar_bytes(
            entries
                .iter()
                .map(|(name, bytes)| ((*name).to_string(), bytes.to_vec()))
                .collect(),
        )
    }

    fn owned_jar_bytes(entries: Vec<(String, Vec<u8>)>) -> Vec<u8> {
        let cursor = Cursor::new(Vec::new());
        let mut writer = ZipWriter::new(cursor);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, bytes) in &entries {
            writer
                .start_file(name.as_str(), options)
                .expect("start jar entry");
            writer.write_all(bytes).expect("write jar entry");
        }
        writer.finish().expect("finish jar").into_inner()
    }

    struct ModDependencySpec<'a> {
        kind: &'a str,
        target: &'a str,
        range: &'a str,
    }

    fn neoforge_toml(
        mod_id: &str,
        version: &str,
        dependencies: &[ModDependencySpec<'_>],
    ) -> Vec<u8> {
        let mut toml = format!(
            "modLoader = \"javafml\"\nloaderVersion = \"*\"\nlicense = \"MIT\"\n\n[[mods]]\nmodId = \"{mod_id}\"\nversion = \"{version}\"\ndisplayName = \"{mod_id}\"\n"
        );
        for dependency in dependencies {
            toml.push_str(&format!(
                "\n[[dependencies.{mod_id}]]\nmodId = \"{}\"\ntype = \"{}\"\nversionRange = \"{}\"\nordering = \"NONE\"\nside = \"BOTH\"\n",
                dependency.target, dependency.kind, dependency.range
            ));
        }
        toml.into_bytes()
    }

    fn neoforge_jar(
        mod_id: &str,
        version: &str,
        dependencies: &[ModDependencySpec<'_>],
    ) -> Vec<u8> {
        let metadata = neoforge_toml(mod_id, version, dependencies);
        jar_bytes(&[("META-INF/neoforge.mods.toml", metadata.as_slice())])
    }

    struct EmbeddedLibrary<'a> {
        group: &'a str,
        artifact: &'a str,
        range: &'a str,
        artifact_version: &'a str,
        bytes: Vec<u8>,
    }

    fn neoforge_library_jar(mod_id: &str, version: &str) -> Vec<u8> {
        neoforge_jar(
            mod_id,
            version,
            &[ModDependencySpec {
                kind: "required",
                target: "minecraft",
                range: "[1.21,1.22)",
            }],
        )
    }

    fn neoforge_jar_with_embedded(
        mod_id: &str,
        version: &str,
        dependencies: &[ModDependencySpec<'_>],
        embedded: &[EmbeddedLibrary<'_>],
    ) -> Vec<u8> {
        let metadata = neoforge_toml(mod_id, version, dependencies);
        let jars = embedded
            .iter()
            .map(|library| {
                json!({
                    "identifier": {
                        "group": library.group,
                        "artifact": library.artifact
                    },
                    "version": {
                        "range": library.range,
                        "artifactVersion": library.artifact_version
                    },
                    "path": format!("META-INF/jarjar/{}.jar", library.artifact),
                    "isObfuscated": false
                })
            })
            .collect::<Vec<_>>();
        let jarjar =
            serde_json::to_vec(&json!({ "jars": jars })).expect("serialize JarJar metadata");
        let mut entries = vec![
            ("META-INF/neoforge.mods.toml".to_string(), metadata),
            ("META-INF/jarjar/metadata.json".to_string(), jarjar),
        ];
        for library in embedded {
            entries.push((
                format!("META-INF/jarjar/{}.jar", library.artifact),
                library.bytes.clone(),
            ));
        }
        owned_jar_bytes(entries)
    }

    fn standard_minecraft_dependency() -> ModDependencySpec<'static> {
        ModDependencySpec {
            kind: "required",
            target: "minecraft",
            range: "[1.21,1.22)",
        }
    }

    fn neoforge_dependency() -> ModDependencySpec<'static> {
        ModDependencySpec {
            kind: "required",
            target: "neoforge",
            range: "[21.1.82,)",
        }
    }

    fn install_plan(
        client: &ModrinthClient,
        game_root: &Path,
        plan: &ModrinthPlan,
    ) -> anyhow::Result<ModrinthInstallReport> {
        let authorization = ModrinthInstallAuthorization {
            plan_token: Some(plan.plan_token.clone()),
            replacement_confirmations: plan.replacement_confirmations(),
        };
        client
            .install_authorized(game_root, plan, &authorization, &CancelToken::new(), |_| {})
            .map_err(|error| anyhow::anyhow!(error.message))
    }

    fn add_compatible_mod(
        server: &TestServer,
        project_id: &str,
        mod_id: &str,
        version_id: &str,
        version_number: &str,
        published_at: &str,
    ) -> Vec<u8> {
        let jar_version = version_number.split('+').next().unwrap_or(version_number);
        let jar = neoforge_jar(
            mod_id,
            &format!("{jar_version}+mc1.21.1"),
            &[standard_minecraft_dependency(), neoforge_dependency()],
        );
        server.add_project(project_id, mod_id);
        server.add_version(
            project_id,
            version_id,
            version_number,
            "release",
            published_at,
            vec![],
            jar.clone(),
            None,
        );
        jar
    }

    fn artifact_from_jar(
        directory: &TestDirectory,
        file_name: &str,
        bytes: &[u8],
        project_id: &str,
        version_id: &str,
    ) -> ArtifactInfo {
        let path = directory.path.join(file_name);
        fs::write(&path, bytes).expect("write test jar");
        let metadata = inspect_mod_archive(&path).expect("inspect test jar");
        inspect_artifact(
            &path,
            metadata,
            project_id,
            version_id,
            Some(LoaderKind::NeoForge),
        )
    }

    fn official_version(
        project_id: &str,
        version_id: &str,
        version_number: &str,
    ) -> ModrinthVersion {
        serde_json::from_value(json!({
            "id": version_id,
            "project_id": project_id,
            "name": version_number,
            "version_number": version_number,
            "version_type": "release",
            "game_versions": ["1.21.1"],
            "loaders": ["neoforge"],
            "date_published": "2026-01-01T00:00:00Z",
            "downloads": 1,
            "files": [],
            "dependencies": []
        }))
        .expect("construct official version")
    }

    #[test]
    fn multiversion_label_keeps_the_mod_prerelease_number() {
        let label = "1.21-0.9.3-alpha.2+gl-neo";
        let mut v = official_version("p", "v", label);
        v.game_versions = vec!["1.21.1".into()];
        assert_eq!(super::artifact_version_label(&v, Some("1.21.1")), label);
        v.game_versions.push("1.21".into());
        assert_eq!(
            super::artifact_version_label(&v, Some("1.21.1")),
            "0.9.3-alpha.2+gl-neo"
        );
        assert_eq!(super::artifact_version_label(&v, Some("1.21.2")), label);
        v.version_number = "1.21-beta.3".into();
        assert_eq!(
            super::artifact_version_label(&v, Some("1.21.1")),
            "1.21-beta.3"
        );
    }

    #[test]
    fn version_normalization_and_release_markers_preserve_reliable_ordering() {
        assert_eq!(
            normalized_mod_version_core("1.21.1-2.0.0+1.21.1-neoforge", Some("1.21.1")).as_deref(),
            Some("2.0.0")
        );
        assert_eq!(
            normalized_mod_version_core("1.8.12-snapshot+mc1.21.1-local", Some("1.21.1"))
                .as_deref(),
            Some("1.8.12")
        );
        assert_eq!(
            normalized_mod_version_core("1.21.1-2.0.0+1.21.1-neoforge", Some("1.21")).as_deref(),
            Some("2.0.0")
        );
        assert!(release_markers("1.0.0-beta1").contains("beta"));
        assert!(release_markers("1.0.0-rc2").contains("rc"));
        assert!(release_markers("1.0.0-pre3").contains("pre"));
        let beta_one = official_version("P", "B1", "1.0.0-beta.1+1.21.1-neoforge");
        let beta_two = official_version("P", "B2", "1.0.0-beta.2+1.21.1-neoforge");
        let release = official_version("P", "R", "1.0.0+1.21.1-neoforge");
        assert_eq!(
            compare_official_versions(&beta_one, &beta_two, Some("1.21.1"), Some("neoforge")),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_official_versions(&release, &beta_two, Some("1.21.1"), Some("neoforge")),
            Some(Ordering::Greater)
        );
        assert_eq!(parse_rfc3339_seconds("2026-02-30T00:00:00Z"), None);
        assert_eq!(parse_rfc3339_seconds("2026-01-01T00:00:00+25:00"), None);
    }

    #[test]
    fn fabric_exact_prerelease_minecraft_constraint_is_compatible() {
        let directory = TestDirectory::new("recommend-fabric-snapshot");
        let metadata = serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "id": "fabric_snapshot",
            "version": "1.0.0",
            "name": "Fabric Snapshot",
            "environment": "client",
            "depends": {
                "minecraft": "1.21.1-pre1",
                "fabricloader": ">=0.16"
            }
        }))
        .expect("serialize fabric metadata");
        let jar = jar_bytes(&[("fabric.mod.json", metadata.as_slice())]);
        let path = directory.path.join("fabric-snapshot.jar");
        fs::write(&path, &jar).expect("write jar");
        let artifact = inspect_artifact(
            &path,
            inspect_mod_archive(&path).expect("inspect jar"),
            "P_FABRIC",
            "V_FABRIC",
            Some(LoaderKind::Fabric),
        );
        let environment = environment_for(
            "instance-fabric",
            "1.21.1-pre1",
            LoaderRef {
                kind: LoaderKind::Fabric,
                version: "0.16.14".to_string(),
            },
        );
        let official = official_version("P_FABRIC", "V_FABRIC", "1.0.0+1.21.1-pre1");
        let conflicts = metadata_conflicts_for_artifact(&artifact, &official, &environment);
        assert!(
            conflicts.iter().all(|conflict| {
                conflict.kind != MetadataConflictKind::MinecraftConstraintMismatch
            }),
            "{conflicts:?}"
        );
    }

    #[test]
    fn multi_mod_manifest_selects_matching_main_mod_and_checks_all_dependencies() {
        let directory = TestDirectory::new("recommend-multi-mod");
        let toml = r#"
modLoader = "javafml"
loaderVersion = "*"
license = "MIT"

[[mods]]
modId = "library_first"
version = "9.0.0"
displayName = "Library First"

[[mods]]
modId = "main_second"
version = "2.0.0"
displayName = "Main Second"

[[dependencies.main_second]]
modId = "minecraft"
type = "required"
versionRange = "[1.20,1.21)"
side = "BOTH"
"#;
        let jar = jar_bytes(&[("META-INF/neoforge.mods.toml", toml.as_bytes())]);
        let artifact = artifact_from_jar(&directory, "multi-mod.jar", &jar, "P_MULTI", "V_MULTI");
        let official = official_version("P_MULTI", "V_MULTI", "2.0.0+1.21.1-neoforge");
        let conflicts =
            metadata_conflicts_for_artifact(&artifact, &official, &environment("instance-multi"));
        assert!(
            conflicts
                .iter()
                .all(|conflict| { conflict.kind != MetadataConflictKind::OfficialVersionMismatch })
        );
        assert!(conflicts.iter().any(|conflict| {
            conflict.kind == MetadataConflictKind::MinecraftConstraintMismatch && conflict.blocking
        }));
    }

    #[test]
    fn unstable_minecraft_version_constraint_is_unverified_not_blocking() {
        let directory = TestDirectory::new("recommend-unstable-mc");
        let jar = neoforge_jar(
            "snapshot_mod",
            "1.0.0+mc25w14a",
            &[
                ModDependencySpec {
                    kind: "required",
                    target: "minecraft",
                    range: "[1.21,1.22)",
                },
                neoforge_dependency(),
            ],
        );
        let artifact = artifact_from_jar(
            &directory,
            "snapshot-mod.jar",
            &jar,
            "P_SNAPSHOT",
            "V_SNAPSHOT",
        );
        let environment = environment_for(
            "instance-snapshot",
            "25w14a",
            LoaderRef {
                kind: LoaderKind::NeoForge,
                version: "21.1.268".to_string(),
            },
        );
        let official = official_version("P_SNAPSHOT", "V_SNAPSHOT", "1.0.0+25w14a-neoforge");
        let conflicts = metadata_conflicts_for_artifact(&artifact, &official, &environment);
        let minecraft_conflict = conflicts
            .iter()
            .find(|conflict| conflict.kind == MetadataConflictKind::MinecraftConstraintMismatch)
            .expect("unstable Minecraft conflict");
        assert!(!minecraft_conflict.blocking);
        assert!(conflicts.iter().all(|conflict| !conflict.blocking));
    }

    #[test]
    fn beta_patch_mismatch_is_detected_as_metadata_conflict() {
        let directory = TestDirectory::new("recommend-beta-mismatch");
        let jar = neoforge_jar(
            "beta_mod",
            "1.0.0-beta.1+mc1.21.1",
            &[standard_minecraft_dependency(), neoforge_dependency()],
        );
        let artifact = artifact_from_jar(&directory, "beta-mod.jar", &jar, "P_BETA", "V_BETA");
        let official = official_version("P_BETA", "V_BETA", "1.0.0-beta.2+1.21.1-neoforge");
        let conflicts =
            metadata_conflicts_for_artifact(&artifact, &official, &environment("instance-beta"));
        assert!(conflicts.iter().any(|conflict| {
            conflict.kind == MetadataConflictKind::OfficialVersionMismatch && !conflict.blocking
        }));
    }

    #[test]
    fn neoforge_runtime_matrix_applies_only_to_supported_versions() {
        use crate::mod_dependencies::{VersionConstraint, VersionRangeScheme};
        let range = VersionConstraint::from_raw(VersionRangeScheme::Maven, "[1.21,1.21.1)");
        let mut env = environment("matrix");
        assert!(crate::mod_compatibility::accepts_runtime_alias(
            &env,
            "minecraft",
            &range
        ));
        assert!(!crate::mod_compatibility::accepts_runtime_alias(
            &env, "java", &range
        ));
        env.loader.as_mut().unwrap().kind = LoaderKind::Forge;
        assert!(!crate::mod_compatibility::accepts_runtime_alias(
            &env,
            "minecraft",
            &range
        ));
        env.loader.as_mut().unwrap().kind = LoaderKind::NeoForge;
        env.minecraft_version = Some("1.21.2".into());
        assert!(!crate::mod_compatibility::accepts_runtime_alias(
            &env,
            "minecraft",
            &range
        ));
    }

    #[test]
    fn unverified_metadata_is_never_reported_as_fully_compatible_or_installable() {
        let directory = TestDirectory::new("recommend-unverified");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        server.add_project("P_BETA", "Beta Mod");
        server.add_version(
            "P_BETA",
            "V_BETA",
            "1.0.0-beta.2+1.21.1-neoforge",
            "release",
            "2026-01-01T00:00:00Z",
            vec![],
            neoforge_jar(
                "beta_mod",
                "1.0.0-beta.1+mc1.21.1",
                &[standard_minecraft_dependency(), neoforge_dependency()],
            ),
            None,
        );
        let stable = request(&directory, "P_BETA", None);
        let stable_report =
            recommend_mod_versions(&stable, &client, &CancelToken::new(), |_| {}).unwrap();
        assert!(stable_report.candidates.is_empty());
        let beta_request = request(&directory, "P_BETA", Some("V_BETA"))
            .release_policy(ModrinthReleasePolicy::release_only().with_beta());
        let resolved =
            resolve_mod_installation(&beta_request, &client, &CancelToken::new(), |_| {})
                .expect("resolve beta mod");
        let selected = resolved.selected.as_ref().expect("beta candidate");
        assert_eq!(
            selected.compatibility_status,
            RecommendationCompatibilityStatus::Unverified
        );
        assert!(!resolved.installable);
        assert!(selected.requires_confirmation);
        assert!(!selected.recommended);
        assert!(
            selected
                .metadata_conflicts
                .iter()
                .any(|conflict| conflict.kind == MetadataConflictKind::OfficialVersionMismatch)
        );

        server.add_project("P_RANGE", "Range Mod");
        server.add_version(
            "P_RANGE",
            "V_RANGE",
            "1.0.0+1.21.1-neoforge",
            "release",
            "2026-01-01T00:00:00Z",
            vec![],
            neoforge_jar(
                "range_mod",
                "1.0.0+mc1.21.1",
                &[
                    ModDependencySpec {
                        kind: "required",
                        target: "minecraft",
                        range: "[1.20,1.21)",
                    },
                    neoforge_dependency(),
                ],
            ),
            None,
        );
        let range_request = request(&directory, "P_RANGE", None);
        let report = recommend_mod_versions(&range_request, &client, &CancelToken::new(), |_| {})
            .expect("recommend range mod");
        assert_eq!(report.recommended_version_id, None);
        let candidate = &report.candidates[0];
        assert_eq!(
            candidate.compatibility_status,
            RecommendationCompatibilityStatus::Incompatible
        );
        assert!(!candidate.installable);
        assert!(candidate.blocking_issues.iter().any(|issue| {
            issue.code == ModCompatibilityIssueCode::IncompatibleMinecraftVersion
        }));
    }

    #[test]
    fn recommends_and_installs_compatible_forward_combination() {
        let directory = TestDirectory::new("recommend-forward");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        server.add_project("P_SODIUM", "Sodium");
        server.add_project("P_IRIS", "Iris");
        server.add_version(
            "P_SODIUM",
            "V_SODIUM_0815",
            "0.8.15+1.21.1-neoforge",
            "release",
            "2026-12-08T00:00:00Z",
            vec![],
            neoforge_jar(
                "sodium",
                "0.8.15+mc1.21.1",
                &[standard_minecraft_dependency(), neoforge_dependency()],
            ),
            Some("Sodium release"),
        );

        let sodium_request = request(&directory, "P_SODIUM", None);
        let sodium_report =
            recommend_mod_versions(&sodium_request, &client, &CancelToken::new(), |_| {})
                .expect("recommend Sodium");
        assert_eq!(
            sodium_report.recommended_version_id.as_deref(),
            Some("V_SODIUM_0815")
        );
        let sodium_candidate = &sodium_report.candidates[0];
        assert_eq!(
            sodium_candidate.compatibility_status,
            RecommendationCompatibilityStatus::Compatible,
            "warnings={:?}; metadata={:?}; blocking={:?}; preview={:?}",
            sodium_report.warnings,
            sodium_candidate.metadata_conflicts,
            sodium_candidate.blocking_issues,
            sodium_candidate.compatibility_preview
        );
        assert!(sodium_candidate.installable);
        let sodium_resolved =
            resolve_mod_installation(&sodium_request, &client, &CancelToken::new(), |_| {})
                .expect("resolve Sodium");
        install_plan(
            &client,
            &sodium_request.game_root,
            sodium_resolved.plan.as_ref().expect("Sodium plan"),
        )
        .expect("install Sodium");

        server.add_version(
            "P_IRIS",
            "V_IRIS_1812",
            "1.8.12+1.21.1-neoforge",
            "release",
            "2025-06-17T00:00:00Z",
            vec![dependency(
                "required",
                Some("P_SODIUM"),
                Some("V_SODIUM_0815"),
            )],
            neoforge_jar(
                "iris",
                "1.8.12+mc1.21.1",
                &[
                    standard_minecraft_dependency(),
                    ModDependencySpec {
                        kind: "required",
                        target: "sodium",
                        range: "[0.6,)",
                    },
                ],
            ),
            Some("Iris release"),
        );
        let iris_request = request(&directory, "P_IRIS", None);
        let iris_resolved =
            resolve_mod_installation(&iris_request, &client, &CancelToken::new(), |_| {})
                .expect("resolve Iris");
        let selected = iris_resolved.selected.as_ref().expect("Iris candidate");
        assert_eq!(
            selected.compatibility_status,
            RecommendationCompatibilityStatus::Compatible,
            "warnings={:?}; metadata={:?}; blocking={:?}; preview={:?}",
            iris_resolved.warnings,
            selected.metadata_conflicts,
            selected.blocking_issues,
            selected.compatibility_preview
        );
        assert!(iris_resolved.installable);
        assert!(iris_resolved.blocking_issues.is_empty());
        let report = install_plan(
            &client,
            &iris_request.game_root,
            iris_resolved.plan.as_ref().expect("Iris plan"),
        )
        .expect("install Iris");
        assert!(report.compatibility.is_some());
        let after = analyze_instance_mods(
            &iris_request.game_root,
            &iris_request.environment,
            &ModCompatibilityContext::default(),
        )
        .expect("analyze after install");
        assert!(!after.has_blocking_issues(), "{:?}", after.issues);
        assert_eq!(after.enabled_mods, 2);
    }

    #[test]
    fn reverse_install_proposes_and_installs_joint_iris_sodium_update() {
        let directory = TestDirectory::new("recommend-reverse-joint");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        server.add_project("P_SODIUM", "Sodium");
        server.add_project("P_IRIS", "Iris");

        server.add_version(
            "P_SODIUM",
            "V_SODIUM_0813",
            "0.8.13+1.21.1-neoforge",
            "release",
            "2026-08-01T00:00:00Z",
            vec![],
            neoforge_jar(
                "sodium",
                "0.8.13+mc1.21.1",
                &[standard_minecraft_dependency(), neoforge_dependency()],
            ),
            None,
        );
        server.add_version(
            "P_SODIUM",
            "V_SODIUM_0815",
            "0.8.15+1.21.1-neoforge",
            "release",
            "2026-12-08T00:00:00Z",
            vec![],
            neoforge_jar(
                "sodium",
                "0.8.15+mc1.21.1",
                &[
                    standard_minecraft_dependency(),
                    ModDependencySpec {
                        kind: "required",
                        target: "neoforge",
                        range: "[21.1.262,)",
                    },
                    ModDependencySpec {
                        kind: "incompatible",
                        target: "iris",
                        range: "(,1.8.13)",
                    },
                ],
            ),
            Some("Sodium 0.8.15"),
        );
        server.add_version(
            "P_IRIS",
            "V_IRIS_1812",
            "1.8.12+1.21.1-neoforge",
            "release",
            "2025-06-17T00:00:00Z",
            vec![dependency(
                "required",
                Some("P_SODIUM"),
                Some("V_SODIUM_0813"),
            )],
            neoforge_jar(
                "iris",
                "1.8.12+mc1.21.1",
                &[
                    standard_minecraft_dependency(),
                    ModDependencySpec {
                        kind: "required",
                        target: "sodium",
                        range: "[0.6,)",
                    },
                ],
            ),
            None,
        );
        server.add_version(
            "P_IRIS",
            "V_IRIS_1814",
            "1.8.14-beta.1+1.21.1-neoforge",
            "release",
            "2026-06-13T00:00:00Z",
            vec![dependency(
                "required",
                Some("P_SODIUM"),
                Some("V_SODIUM_0815"),
            )],
            neoforge_jar(
                "iris",
                "1.8.14-beta.1+mc1.21.1",
                &[
                    standard_minecraft_dependency(),
                    ModDependencySpec {
                        kind: "required",
                        target: "sodium",
                        range: "[0.6,)",
                    },
                ],
            ),
            None,
        );

        let iris_initial = request(&directory, "P_IRIS", Some("V_IRIS_1812"));
        let initial = resolve_mod_installation(&iris_initial, &client, &CancelToken::new(), |_| {})
            .expect("resolve initial Iris");
        assert!(initial.installable, "{:?}", initial.blocking_issues);
        install_plan(
            &client,
            &iris_initial.game_root,
            initial.plan.as_ref().expect("initial Iris plan"),
        )
        .expect("install initial Iris");

        let stable = request(&directory, "P_SODIUM", Some("V_SODIUM_0815"));
        let blocked =
            resolve_mod_installation(&stable, &client, &CancelToken::new(), |_| {}).unwrap();
        assert!(
            !blocked.installable,
            "must not silently pull a beta to repair a conflict"
        );
        let sodium_update =
            stable.release_policy(ModrinthReleasePolicy::release_only().with_beta());
        let resolved =
            resolve_mod_installation(&sodium_update, &client, &CancelToken::new(), |_| {})
                .expect("resolve Sodium update");
        let selected = resolved.selected.as_ref().expect("Sodium candidate");
        assert_eq!(
            selected.compatibility_status,
            RecommendationCompatibilityStatus::RequiresChanges,
            "warnings={:?}; blocking={:?}",
            resolved.warnings,
            resolved.blocking_issues
        );
        assert!(selected.requires_confirmation);
        assert!(resolved.requires_confirmation);
        assert!(resolved.installable, "{:?}", resolved.blocking_issues);
        assert!(selected.required_dependencies.is_empty());
        let replacement_projects = selected
            .replacements
            .iter()
            .map(|replacement| replacement.project_id.as_str())
            .collect::<BTreeSet<_>>();
        assert!(replacement_projects.contains("P_SODIUM"));
        assert!(replacement_projects.contains("P_IRIS"));
        install_plan(
            &client,
            &sodium_update.game_root,
            resolved.plan.as_ref().expect("joint update plan"),
        )
        .expect("install joint update");
        let store = ManagedFileStore::load(&sodium_update.game_root).expect("load store");
        assert!(store.files.iter().any(|record| {
            record.owner == "modrinth:P_SODIUM" && record.source == "modrinth:V_SODIUM_0815"
        }));
        assert!(store.files.iter().any(|record| {
            record.owner == "modrinth:P_IRIS" && record.source == "modrinth:V_IRIS_1814"
        }));
        let after = analyze_instance_mods(
            &sodium_update.game_root,
            &sodium_update.environment,
            &ModCompatibilityContext::default(),
        )
        .expect("analyze joint result");
        assert!(!after.has_blocking_issues(), "{:?}", after.issues);
    }

    #[test]
    fn compatible_higher_dependency_is_kept_but_upper_bound_requires_replacement() {
        for (range, retain) in [("[0.6,)", true), ("[0.8.13,0.8.14)", false)] {
            let directory = TestDirectory::new("recommend-older-fallback");
            let server = TestServer::start();
            let client = mock_client(&server, Duration::from_secs(5), 1);
            server.add_project("P_SODIUM", "Sodium");
            server.add_project("P_IRIS", "Iris");
            server.add_version(
                "P_SODIUM",
                "V_SODIUM_0813",
                "0.8.13+1.21.1-neoforge",
                "release",
                "2026-08-01T00:00:00Z",
                vec![],
                neoforge_jar(
                    "sodium",
                    "0.8.13+mc1.21.1",
                    &[standard_minecraft_dependency(), neoforge_dependency()],
                ),
                None,
            );
            server.add_version(
                "P_SODIUM",
                "V_SODIUM_0815",
                "0.8.15+1.21.1-neoforge",
                "release",
                "2026-12-08T00:00:00Z",
                vec![],
                neoforge_jar(
                    "sodium",
                    "0.8.15+mc1.21.1",
                    &[standard_minecraft_dependency(), neoforge_dependency()],
                ),
                None,
            );
            server.add_version(
                "P_IRIS",
                "V_IRIS_OLD",
                "1.8.12+1.21.1-neoforge",
                "release",
                "2025-06-17T00:00:00Z",
                vec![dependency(
                    "required",
                    Some("P_SODIUM"),
                    Some("V_SODIUM_0813"),
                )],
                neoforge_jar(
                    "iris",
                    "1.8.12+mc1.21.1",
                    &[
                        standard_minecraft_dependency(),
                        ModDependencySpec {
                            kind: "required",
                            target: "sodium",
                            range,
                        },
                    ],
                ),
                None,
            );
            server.add_version(
                "P_IRIS",
                "V_IRIS_LATEST",
                "1.9.0+1.21.1-neoforge",
                "release",
                "2026-10-01T00:00:00Z",
                vec![],
                neoforge_jar(
                    "iris",
                    "1.9.0+mc1.21.1",
                    &[
                        ModDependencySpec {
                            kind: "required",
                            target: "minecraft",
                            range: "[1.20,1.21)",
                        },
                        neoforge_dependency(),
                    ],
                ),
                None,
            );

            let sodium_request = request(&directory, "P_SODIUM", Some("V_SODIUM_0815"));
            let sodium_resolved =
                resolve_mod_installation(&sodium_request, &client, &CancelToken::new(), |_| {})
                    .expect("resolve Sodium");
            install_plan(
                &client,
                &sodium_request.game_root,
                sodium_resolved.plan.as_ref().expect("Sodium plan"),
            )
            .expect("install Sodium");

            let iris_request = request(&directory, "P_IRIS", None);
            let report =
                recommend_mod_versions(&iris_request, &client, &CancelToken::new(), |_| {})
                    .expect("recommend Iris");
            assert_eq!(report.recommended_version_id.as_deref(), Some("V_IRIS_OLD"));
            let latest = report
                .candidates
                .iter()
                .find(|candidate| candidate.version_id == "V_IRIS_LATEST")
                .expect("latest candidate");
            assert_eq!(
                latest.compatibility_status,
                RecommendationCompatibilityStatus::Incompatible
            );
            assert!(
                latest
                    .blocking_issues
                    .iter()
                    .any(|issue| issue.code
                        == ModCompatibilityIssueCode::IncompatibleMinecraftVersion)
            );
            let older = report
                .candidates
                .iter()
                .find(|candidate| candidate.version_id == "V_IRIS_OLD")
                .expect("older candidate");
            assert!(older.recommended);
            if retain {
                assert_eq!(
                    older.compatibility_status,
                    RecommendationCompatibilityStatus::Compatible
                );
                assert!(older.replacements.is_empty());
                assert!(
                    older
                        .satisfied_dependencies
                        .iter()
                        .any(|d| d.version_id == "V_SODIUM_0815")
                );
            } else {
                assert_eq!(
                    older.compatibility_status,
                    RecommendationCompatibilityStatus::RequiresChanges
                );
                assert!(
                    older
                        .replacements
                        .iter()
                        .any(|r| r.project_id == "P_SODIUM"
                            && r.target_version_id == "V_SODIUM_0813")
                );
            }
            assert!(
                older
                    .alternative_versions
                    .iter()
                    .any(|alternative| alternative.version_id == "V_IRIS_LATEST")
            );
        }
    }
    #[test]
    fn backtracks_planned_project_dependency_to_a_mutually_compatible_version() {
        let directory = TestDirectory::new("recommend-dependency-backtrack");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        server.add_project("P_DEP", "Shared Library");
        server.add_project("P_ROOT", "Root Mod");
        server.add_version(
            "P_DEP",
            "V_DEP_1",
            "1.0.0+1.21.1-neoforge",
            "release",
            "2025-01-01T00:00:00Z",
            vec![],
            neoforge_jar(
                "dep_lib",
                "1.0.0+mc1.21.1",
                &[standard_minecraft_dependency(), neoforge_dependency()],
            ),
            None,
        );
        server.add_version(
            "P_DEP",
            "V_DEP_2",
            "2.0.0+1.21.1-neoforge",
            "release",
            "2026-01-01T00:00:00Z",
            vec![],
            neoforge_jar(
                "dep_lib",
                "2.0.0+mc1.21.1",
                &[standard_minecraft_dependency(), neoforge_dependency()],
            ),
            None,
        );
        server.add_version(
            "P_ROOT",
            "V_ROOT",
            "1.0.0+1.21.1-neoforge",
            "release",
            "2026-02-01T00:00:00Z",
            vec![dependency("required", Some("P_DEP"), None)],
            neoforge_jar(
                "root_mod",
                "1.0.0+mc1.21.1",
                &[
                    standard_minecraft_dependency(),
                    neoforge_dependency(),
                    ModDependencySpec {
                        kind: "required",
                        target: "dep_lib",
                        range: "[1.0]",
                    },
                ],
            ),
            None,
        );
        let install_request = request(&directory, "P_ROOT", Some("V_ROOT"));
        let resolved =
            resolve_mod_installation(&install_request, &client, &CancelToken::new(), |_| {})
                .expect("resolve root");
        let selected = resolved.selected.as_ref().expect("root candidate");
        assert_eq!(
            selected.compatibility_status,
            RecommendationCompatibilityStatus::CompatibleWithDependencies,
            "warnings={:?}; blocking={:?}",
            resolved.warnings,
            resolved.blocking_issues
        );
        assert!(resolved.installable, "{:?}", resolved.blocking_issues);
        let required = resolved
            .plan
            .as_ref()
            .expect("root plan")
            .required
            .iter()
            .find(|entry| entry.project_id == "P_DEP")
            .expect("dependency entry");
        assert_eq!(required.version_id, "V_DEP_1");
        install_plan(
            &client,
            &install_request.game_root,
            resolved.plan.as_ref().expect("root plan"),
        )
        .expect("install backtracked plan");
        let after = analyze_instance_mods(
            &install_request.game_root,
            &install_request.environment,
            &ModCompatibilityContext::default(),
        )
        .expect("analyze installed plan");
        assert!(!after.has_blocking_issues(), "{:?}", after.issues);
    }

    #[test]
    fn reports_no_recommendation_when_dependency_constraints_have_no_solution() {
        let directory = TestDirectory::new("recommend-no-solution");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        server.add_project("P_DEP", "Shared Library");
        server.add_project("P_ROOT", "Root Mod");
        for (version_id, number, date) in [
            ("V_DEP_1", "1.0.0+1.21.1-neoforge", "2025-01-01T00:00:00Z"),
            ("V_DEP_2", "2.0.0+1.21.1-neoforge", "2026-01-01T00:00:00Z"),
        ] {
            let jar_version = if version_id == "V_DEP_1" {
                "1.0.0+mc1.21.1"
            } else {
                "2.0.0+mc1.21.1"
            };
            server.add_version(
                "P_DEP",
                version_id,
                number,
                "release",
                date,
                vec![],
                neoforge_jar(
                    "dep_lib",
                    jar_version,
                    &[standard_minecraft_dependency(), neoforge_dependency()],
                ),
                None,
            );
        }
        server.add_version(
            "P_ROOT",
            "V_ROOT",
            "1.0.0+1.21.1-neoforge",
            "release",
            "2026-02-01T00:00:00Z",
            vec![dependency("required", Some("P_DEP"), None)],
            neoforge_jar(
                "root_mod",
                "1.0.0+mc1.21.1",
                &[
                    standard_minecraft_dependency(),
                    neoforge_dependency(),
                    ModDependencySpec {
                        kind: "required",
                        target: "dep_lib",
                        range: "[3.0,)",
                    },
                ],
            ),
            None,
        );
        let root_request = request(&directory, "P_ROOT", Some("V_ROOT"));
        let report = recommend_mod_versions(&root_request, &client, &CancelToken::new(), |_| {})
            .expect("recommend root");
        assert_eq!(report.recommended_version_id, None);
        assert!(
            report
                .candidates
                .iter()
                .all(|candidate| candidate.compatibility_status
                    != RecommendationCompatibilityStatus::Compatible)
        );
        let resolved =
            resolve_mod_installation(&root_request, &client, &CancelToken::new(), |_| {})
                .expect("resolve root");
        assert!(!resolved.installable);
        let selected = resolved.selected.as_ref().expect("selected root");
        assert_eq!(
            selected.compatibility_status,
            RecommendationCompatibilityStatus::Incompatible
        );
        assert!(!selected.blocking_issues.is_empty());
        assert!(
            fs::read_dir(root_request.game_root.join("mods"))
                .expect("read mods")
                .next()
                .is_none()
        );
    }

    #[test]
    fn manual_imported_mod_is_identified_by_hash_and_replaced_only_after_confirmation() {
        let directory = TestDirectory::new("recommend-manual");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        server.add_project("P_IRIS", "Iris");
        let manual_jar = neoforge_jar(
            "iris",
            "1.8.12+mc1.21.1",
            &[standard_minecraft_dependency(), neoforge_dependency()],
        );
        let manual_path = directory.game_root().join("mods/manual-iris.jar");
        fs::create_dir_all(manual_path.parent().unwrap()).expect("create mods");
        fs::write(&manual_path, &manual_jar).expect("write manual jar");
        let manual_sha1 = crate::http::sha1_file(&manual_path).expect("hash manual jar");
        server.add_version(
            "P_IRIS",
            "V_IRIS_1812",
            "1.8.12+1.21.1-neoforge",
            "release",
            "2025-06-17T00:00:00Z",
            vec![],
            manual_jar.clone(),
            None,
        );
        server.add_version(
            "P_IRIS",
            "V_IRIS_1814",
            "1.8.14-beta.1+1.21.1-neoforge",
            "release",
            "2026-06-13T00:00:00Z",
            vec![],
            neoforge_jar(
                "iris",
                "1.8.14-beta.1+mc1.21.1",
                &[standard_minecraft_dependency(), neoforge_dependency()],
            ),
            None,
        );
        server.register_hash(&manual_sha1, "P_IRIS", "V_IRIS_1812");

        let stable = request(&directory, "P_IRIS", None);
        let stable_report =
            recommend_mod_versions(&stable, &client, &CancelToken::new(), |_| {}).unwrap();
        assert_eq!(
            stable_report.recommended_version_id.as_deref(),
            Some("V_IRIS_1812")
        );
        let update_request =
            stable.release_policy(ModrinthReleasePolicy::release_only().with_beta());
        let report = recommend_mod_versions(&update_request, &client, &CancelToken::new(), |_| {})
            .expect("recommend manual mod");
        let current = report
            .candidates
            .iter()
            .find(|candidate| candidate.version_id == "V_IRIS_1812")
            .expect("current candidate");
        assert!(current.is_current);
        assert_eq!(
            current.compatibility_status,
            RecommendationCompatibilityStatus::Compatible
        );
        assert_eq!(
            report.recommended_version_id.as_deref(),
            Some("V_IRIS_1812"),
            "stable takes priority over an optional beta"
        );
        let update = report
            .candidates
            .iter()
            .find(|candidate| candidate.version_id == "V_IRIS_1814")
            .expect("update candidate");
        assert_eq!(
            update.compatibility_status,
            RecommendationCompatibilityStatus::Compatible
        );
        assert!(update.requires_confirmation);
        let replacement = update
            .replacements
            .iter()
            .find(|replacement| replacement.project_id == "P_IRIS")
            .expect("manual replacement");
        assert_eq!(replacement.installed_relative_path, "mods/manual-iris.jar");
        assert!(replacement.can_confirm);
        assert_eq!(
            crate::http::sha1_file(&manual_path).expect("hash untouched jar"),
            manual_sha1
        );

        let update_request = update_request.version_id(Some("V_IRIS_1814".into()));
        let resolved =
            resolve_mod_installation(&update_request, &client, &CancelToken::new(), |_| {})
                .expect("resolve manual update");
        assert!(resolved.installable, "{:?}", resolved.blocking_issues);
        let plan = resolved.plan.as_ref().expect("manual update plan");
        let unconfirmed = client
            .install_authorized(
                &update_request.game_root,
                plan,
                &ModrinthInstallAuthorization {
                    plan_token: Some(plan.plan_token.clone()),
                    replacement_confirmations: Vec::new(),
                },
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("manual file replacement requires confirmation");
        assert_eq!(
            unconfirmed.code,
            crate::modrinth::ModrinthErrorCode::ReplacementConfirmationRequired
        );
        assert!(manual_path.is_file());
        install_plan(&client, &update_request.game_root, plan).expect("install confirmed update");
        assert!(!manual_path.exists());
        let store = ManagedFileStore::load(&update_request.game_root).expect("load store");
        assert!(store.files.iter().any(|record| {
            record.owner == "modrinth:P_IRIS" && record.source == "modrinth:V_IRIS_1814"
        }));
    }

    #[test]
    fn disabled_mod_is_excluded_from_effective_dependency_constraints() {
        let directory = TestDirectory::new("recommend-disabled");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        server.add_project("P_SODIUM", "Sodium");
        server.add_version(
            "P_SODIUM",
            "V_SODIUM",
            "0.8.15+1.21.1-neoforge",
            "release",
            "2026-12-08T00:00:00Z",
            vec![],
            neoforge_jar(
                "sodium",
                "0.8.15+mc1.21.1",
                &[
                    standard_minecraft_dependency(),
                    neoforge_dependency(),
                    ModDependencySpec {
                        kind: "incompatible",
                        target: "iris",
                        range: "(,1.8.13)",
                    },
                ],
            ),
            None,
        );
        let disabled_iris = directory.game_root().join("mods/iris.jar.disabled");
        fs::write(
            &disabled_iris,
            neoforge_jar(
                "iris",
                "1.8.12+mc1.21.1",
                &[standard_minecraft_dependency()],
            ),
        )
        .expect("write disabled mod");

        let sodium_request = request(&directory, "P_SODIUM", None);
        let resolved =
            resolve_mod_installation(&sodium_request, &client, &CancelToken::new(), |_| {})
                .expect("resolve Sodium");
        let selected = resolved.selected.as_ref().expect("Sodium candidate");
        assert_eq!(
            selected.compatibility_status,
            RecommendationCompatibilityStatus::Compatible,
            "blocking={:?}",
            resolved.blocking_issues
        );
        assert!(resolved.installable);
        assert!(selected.replacements.is_empty());
        assert_eq!(
            crate::mods::scan_instance_mods(&sodium_request.game_root)
                .expect("scan")
                .mods
                .iter()
                .filter(|installed| installed.enabled)
                .count(),
            0
        );
    }

    #[test]
    fn identical_embedded_dependencies_from_multiple_hosts_are_not_duplicates() {
        let directory = TestDirectory::new("recommend-embedded-same");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        let embedded = neoforge_library_jar("shared_lib", "1.0.0");
        for (project_id, mod_id, version_id) in [
            ("P_HOST_A", "host_a", "V_HOST_A"),
            ("P_HOST_B", "host_b", "V_HOST_B"),
        ] {
            server.add_project(project_id, mod_id);
            server.add_version(
                project_id,
                version_id,
                "1.0.0+1.21.1-neoforge",
                "release",
                "2026-01-01T00:00:00Z",
                vec![],
                neoforge_jar_with_embedded(
                    mod_id,
                    "1.0.0+mc1.21.1",
                    &[standard_minecraft_dependency(), neoforge_dependency()],
                    &[EmbeddedLibrary {
                        group: "org.example",
                        artifact: "shared-lib",
                        range: "[1.0,)",
                        artifact_version: "1.0.0",
                        bytes: embedded.clone(),
                    }],
                ),
                None,
            );
        }
        let request_a = request(&directory, "P_HOST_A", None);
        let resolved_a = resolve_mod_installation(&request_a, &client, &CancelToken::new(), |_| {})
            .expect("resolve host A");
        assert!(resolved_a.installable, "{:?}", resolved_a.blocking_issues);
        install_plan(
            &client,
            &request_a.game_root,
            resolved_a.plan.as_ref().expect("host A plan"),
        )
        .expect("install host A");

        let request_b = request(&directory, "P_HOST_B", None);
        let resolved_b = resolve_mod_installation(&request_b, &client, &CancelToken::new(), |_| {})
            .expect("resolve host B");
        let selected = resolved_b.selected.as_ref().expect("host B candidate");
        assert_eq!(
            selected.compatibility_status,
            RecommendationCompatibilityStatus::Compatible,
            "blocking={:?}; preview={:?}",
            resolved_b.blocking_issues,
            selected
                .compatibility_preview
                .as_ref()
                .map(|preview| &preview.after.issues)
        );
        assert!(resolved_b.installable);
        install_plan(
            &client,
            &request_b.game_root,
            resolved_b.plan.as_ref().expect("host B plan"),
        )
        .expect("install host B");
        let report = analyze_instance_mods(
            &request_b.game_root,
            &request_b.environment,
            &ModCompatibilityContext::default(),
        )
        .expect("analyze embedded result");
        assert!(!report.has_blocking_issues(), "{:?}", report.issues);
    }

    #[test]
    fn different_embedded_versions_select_a_common_compatible_candidate() {
        let directory = TestDirectory::new("recommend-embedded-common");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        let embedded_old = neoforge_library_jar("shared_lib", "1.0.0");
        let embedded_new = neoforge_library_jar("shared_lib", "1.1.0");
        for (project_id, mod_id, version_id, range, artifact_version, bytes) in [
            (
                "P_HOST_C",
                "host_c",
                "V_HOST_C",
                "[1.0,1.1)",
                "1.0.0",
                embedded_old,
            ),
            (
                "P_HOST_D",
                "host_d",
                "V_HOST_D",
                "[1.0,2.0)",
                "1.1.0",
                embedded_new,
            ),
        ] {
            server.add_project(project_id, mod_id);
            server.add_version(
                project_id,
                version_id,
                "1.0.0+1.21.1-neoforge",
                "release",
                "2026-01-01T00:00:00Z",
                vec![],
                neoforge_jar_with_embedded(
                    mod_id,
                    "1.0.0+mc1.21.1",
                    &[standard_minecraft_dependency(), neoforge_dependency()],
                    &[EmbeddedLibrary {
                        group: "org.example",
                        artifact: "shared-lib",
                        range,
                        artifact_version,
                        bytes,
                    }],
                ),
                None,
            );
        }
        let request_c = request(&directory, "P_HOST_C", None);
        let resolved_c = resolve_mod_installation(&request_c, &client, &CancelToken::new(), |_| {})
            .expect("resolve host C");
        assert!(resolved_c.installable, "{:?}", resolved_c.blocking_issues);
        install_plan(
            &client,
            &request_c.game_root,
            resolved_c.plan.as_ref().expect("host C plan"),
        )
        .expect("install host C");

        let request_d = request(&directory, "P_HOST_D", None);
        let resolved_d = resolve_mod_installation(&request_d, &client, &CancelToken::new(), |_| {})
            .expect("resolve host D");
        let selected = resolved_d.selected.as_ref().expect("host D candidate");
        assert_eq!(
            selected.compatibility_status,
            RecommendationCompatibilityStatus::Compatible,
            "blocking={:?}; preview={:?}",
            resolved_d.blocking_issues,
            selected
                .compatibility_preview
                .as_ref()
                .map(|preview| &preview.after.issues)
        );
        install_plan(
            &client,
            &request_d.game_root,
            resolved_d.plan.as_ref().expect("host D plan"),
        )
        .expect("install host D");
        let report = analyze_instance_mods(
            &request_d.game_root,
            &request_d.environment,
            &ModCompatibilityContext::default(),
        )
        .expect("analyze embedded result");
        assert!(!report.has_blocking_issues(), "{:?}", report.issues);
    }

    #[test]
    fn incompatible_embedded_ranges_block_recommendation() {
        let directory = TestDirectory::new("recommend-embedded-conflict");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        let embedded_old = neoforge_library_jar("shared_lib", "1.0.0");
        let embedded_new = neoforge_library_jar("shared_lib", "1.1.0");
        for (project_id, mod_id, version_id, range, artifact_version, bytes) in [
            (
                "P_HOST_E",
                "host_e",
                "V_HOST_E",
                "[1.0,1.1)",
                "1.0.0",
                embedded_old,
            ),
            (
                "P_HOST_F",
                "host_f",
                "V_HOST_F",
                "[1.1,2.0)",
                "1.1.0",
                embedded_new,
            ),
        ] {
            server.add_project(project_id, mod_id);
            server.add_version(
                project_id,
                version_id,
                "1.0.0+1.21.1-neoforge",
                "release",
                "2026-01-01T00:00:00Z",
                vec![],
                neoforge_jar_with_embedded(
                    mod_id,
                    "1.0.0+mc1.21.1",
                    &[standard_minecraft_dependency(), neoforge_dependency()],
                    &[EmbeddedLibrary {
                        group: "org.example",
                        artifact: "shared-lib",
                        range,
                        artifact_version,
                        bytes,
                    }],
                ),
                None,
            );
        }
        let request_e = request(&directory, "P_HOST_E", None);
        let resolved_e = resolve_mod_installation(&request_e, &client, &CancelToken::new(), |_| {})
            .expect("resolve host E");
        assert!(resolved_e.installable, "{:?}", resolved_e.blocking_issues);
        install_plan(
            &client,
            &request_e.game_root,
            resolved_e.plan.as_ref().expect("host E plan"),
        )
        .expect("install host E");

        let request_f = request(&directory, "P_HOST_F", Some("V_HOST_F"));
        let resolved_f = resolve_mod_installation(&request_f, &client, &CancelToken::new(), |_| {})
            .expect("resolve host F");
        assert!(
            !resolved_f.installable,
            "warnings={:?}; blocking={:?}; after={:?}",
            resolved_f.warnings,
            resolved_f.blocking_issues,
            resolved_f
                .selected
                .as_ref()
                .and_then(|candidate| candidate.compatibility_preview.as_ref())
                .map(|preview| &preview.after.issues)
        );
        let selected = resolved_f.selected.as_ref().expect("host F candidate");
        assert_eq!(
            selected.compatibility_status,
            RecommendationCompatibilityStatus::Incompatible
        );
        assert!(
            selected
                .blocking_issues
                .iter()
                .any(|issue| issue.code == ModCompatibilityIssueCode::EmbeddedDependencyConflict)
        );
    }

    #[test]
    fn recommendation_cache_roundtrips_and_invalidates_on_request_or_instance_change() {
        let directory = TestDirectory::new("recommend-cache");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        add_compatible_mod(
            &server,
            "P_CACHE",
            "cache_mod",
            "V_CACHE",
            "1.0.0+1.21.1-neoforge",
            "2026-01-01T00:00:00Z",
        );
        let base_request = request(&directory, "P_CACHE", None);
        fs::create_dir_all(directory.cache_root()).expect("create cache root");
        fs::write(
            directory.cache_root().join(MOD_RECOMMENDATION_CACHE_FILE),
            b"{broken cache",
        )
        .expect("write corrupt cache");
        let first = recommend_mod_versions(&base_request, &client, &CancelToken::new(), |_| {})
            .expect("first recommendation");
        assert!(!first.from_cache);
        assert!(
            first
                .warnings
                .iter()
                .any(|warning| warning.contains("损坏"))
        );
        assert_eq!(first.recommended_version_id.as_deref(), Some("V_CACHE"));
        let requests_after_first = server.requests().len();
        assert!(requests_after_first > 0);

        let second = recommend_mod_versions(&base_request, &client, &CancelToken::new(), |_| {})
            .expect("cached recommendation");
        assert!(second.from_cache);
        assert_eq!(second.recommended_version_id.as_deref(), Some("V_CACHE"));
        assert_eq!(server.requests().len(), requests_after_first);

        let cache_path = directory.cache_root().join(MOD_RECOMMENDATION_CACHE_FILE);
        let mut cache_json: Value =
            serde_json::from_slice(&fs::read(&cache_path).expect("read cache"))
                .expect("parse cache");
        cache_json["recommendations"][&first.cache_fingerprint]["checkedAt"] = json!(1);
        fs::write(
            &cache_path,
            serde_json::to_vec_pretty(&cache_json).expect("serialize cache"),
        )
        .expect("write expired cache");
        let expired = recommend_mod_versions(&base_request, &client, &CancelToken::new(), |_| {})
            .expect("expired result cache");
        assert!(!expired.from_cache);
        assert!(server.requests().len() > requests_after_first);
        let requests_after_expiry = server.requests().len();

        let mut changed_request = base_request.clone();
        changed_request.max_candidates = 3;
        let third = recommend_mod_versions(&changed_request, &client, &CancelToken::new(), |_| {})
            .expect("changed budget recommendation");
        assert!(!third.from_cache);
        assert!(server.requests().len() > requests_after_expiry);
        let requests_after_third = server.requests().len();

        let extra_mod = base_request.game_root.join("mods/extra.jar");
        fs::write(
            &extra_mod,
            neoforge_jar(
                "extra_mod",
                "1.0.0+mc1.21.1",
                &[standard_minecraft_dependency(), neoforge_dependency()],
            ),
        )
        .expect("write extra mod");
        let fourth = recommend_mod_versions(&changed_request, &client, &CancelToken::new(), |_| {})
            .expect("instance changed recommendation");
        assert!(!fourth.from_cache);
        assert!(server.requests().len() > requests_after_third);
        assert!(server.max_active() <= 4);

        let issue = ModrinthPlanIssue {
            kind: ModrinthPlanIssueKind::Missing,
            project_id: Some("P_MISSING".to_string()),
            version_id: Some("V_MISSING".to_string()),
            dependency_type: Some(crate::modrinth::ModrinthDependencyType::Required),
            message: "missing".to_string(),
            blocking: true,
            code: None,
            technical_details: Some("details".to_string()),
        };
        let encoded = serde_json::to_value(&issue).expect("serialize plan issue");
        let decoded: ModrinthPlanIssue =
            serde_json::from_value(encoded).expect("deserialize camelCase plan issue");
        assert_eq!(decoded.project_id.as_deref(), Some("P_MISSING"));
        assert_eq!(decoded.version_id.as_deref(), Some("V_MISSING"));
        assert_eq!(decoded.technical_details.as_deref(), Some("details"));
    }

    #[test]
    fn network_failure_preserves_last_valid_result_and_timeout_is_bounded() {
        let directory = TestDirectory::new("recommend-offline");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        add_compatible_mod(
            &server,
            "P_OFFLINE",
            "offline_mod",
            "V_OFFLINE",
            "1.0.0+1.21.1-neoforge",
            "2026-01-01T00:00:00Z",
        );
        let mut offline_request = request(&directory, "P_OFFLINE", None);
        let initial =
            recommend_mod_versions(&offline_request, &client, &CancelToken::new(), |_| {})
                .expect("initial online recommendation");
        assert_eq!(initial.recommended_version_id.as_deref(), Some("V_OFFLINE"));

        for path in ["/v2/project/P_OFFLINE", "/v2/project/P_OFFLINE/version"] {
            server.set_override(path, TestResponse::text(500, "network unavailable"));
        }
        offline_request.refresh = true;
        let offline =
            recommend_mod_versions(&offline_request, &client, &CancelToken::new(), |_| {})
                .expect("stale offline recommendation");
        assert!(offline.stale);
        assert_eq!(offline.recommended_version_id.as_deref(), Some("V_OFFLINE"));
        assert!(
            offline
                .warnings
                .iter()
                .any(|warning| { warning.contains("缓存") || warning.contains("失败") })
        );
        let (cache_after_offline, _) =
            RecommendationCache::load(&offline_request.cache_root).expect("load cache");
        let cached_entry = cache_after_offline
            .data
            .recommendations
            .get(&offline.cache_fingerprint)
            .expect("cached online recommendation");
        assert!(!cached_entry.report.stale);
        assert!(!cached_entry.report.from_cache);

        let timeout_directory = TestDirectory::new("recommend-timeout");
        let timeout_server = TestServer::start();
        add_compatible_mod(
            &timeout_server,
            "P_TIMEOUT",
            "timeout_mod",
            "V_TIMEOUT",
            "1.0.0+1.21.1-neoforge",
            "2026-01-01T00:00:00Z",
        );
        timeout_server.set_override(
            "/v2/project/P_TIMEOUT",
            TestResponse::json(project_value("P_TIMEOUT", "timeout_mod"))
                .delayed(Duration::from_millis(350)),
        );
        let timeout_client = mock_client(&timeout_server, Duration::from_millis(80), 0);
        let timeout_request = request(&timeout_directory, "P_TIMEOUT", None);
        let started = Instant::now();
        let timeout_result = recommend_mod_versions(
            &timeout_request,
            &timeout_client,
            &CancelToken::new(),
            |_| {},
        );
        let elapsed = started.elapsed();
        assert!(timeout_result.is_err());
        assert!(elapsed >= Duration::from_millis(50));
        assert!(elapsed < Duration::from_secs(2));
    }

    #[test]
    fn download_failure_returns_unavailable_without_writing_mods() {
        let directory = TestDirectory::new("recommend-download-failure");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 0);
        add_compatible_mod(
            &server,
            "P_FAIL",
            "fail_mod",
            "V_FAIL",
            "1.0.0+1.21.1-neoforge",
            "2026-01-01T00:00:00Z",
        );
        server.set_override("/files/V_FAIL.jar", TestResponse::empty(404));
        let failure_request = request(&directory, "P_FAIL", None);
        let report = recommend_mod_versions(&failure_request, &client, &CancelToken::new(), |_| {})
            .expect("report download failure");
        assert_eq!(report.recommended_version_id, None);
        assert_eq!(
            report.candidates[0].compatibility_status,
            RecommendationCompatibilityStatus::Unavailable
        );
        assert!(
            fs::read_dir(failure_request.game_root.join("mods"))
                .expect("read mods")
                .next()
                .is_none()
        );
    }

    #[test]
    fn cancellation_stops_in_flight_query_and_writes_nothing() {
        let directory = TestDirectory::new("recommend-cancel");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 0);
        add_compatible_mod(
            &server,
            "P_CANCEL",
            "cancel_mod",
            "V_CANCEL",
            "1.0.0+1.21.1-neoforge",
            "2026-01-01T00:00:00Z",
        );
        server.set_override(
            "/v2/project/P_CANCEL",
            TestResponse::json(project_value("P_CANCEL", "cancel_mod"))
                .delayed(Duration::from_millis(500)),
        );
        let cancel_request = request(&directory, "P_CANCEL", None);
        let cancel = CancelToken::new();
        let cancel_from_thread = cancel.clone();
        let worker_client = client.clone();
        let worker = thread::spawn(move || {
            recommend_mod_versions(&cancel_request, &worker_client, &cancel, |_| {})
        });
        thread::sleep(Duration::from_millis(80));
        cancel_from_thread.cancel();
        let result = worker.join().expect("cancellation worker");
        let error = result.expect_err("cancelled recommendation must fail");
        assert!(is_cancelled_error(&error), "{error:#}");
        assert!(
            fs::read_dir(directory.game_root().join("mods"))
                .expect("read mods")
                .next()
                .is_none()
        );
    }

    #[test]
    fn retry_after_is_honoured_before_retrying_rate_limited_request() {
        let directory = TestDirectory::new("recommend-rate-limit");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        add_compatible_mod(
            &server,
            "P_LIMIT",
            "limit_mod",
            "V_LIMIT",
            "1.0.0+1.21.1-neoforge",
            "2026-01-01T00:00:00Z",
        );
        server.queue_override("/v2/project/P_LIMIT", TestResponse::rate_limited("1"));
        server.queue_override(
            "/v2/project/P_LIMIT",
            TestResponse::json(project_value("P_LIMIT", "limit_mod")),
        );
        let limited_request = request(&directory, "P_LIMIT", None);
        let started = Instant::now();
        let report = recommend_mod_versions(&limited_request, &client, &CancelToken::new(), |_| {})
            .expect("recommendation after Retry-After");
        let elapsed = started.elapsed();
        assert_eq!(report.recommended_version_id.as_deref(), Some("V_LIMIT"));
        assert!(elapsed >= Duration::from_millis(850));
        assert!(
            server
                .requests()
                .iter()
                .filter(|request| request.path == "/v2/project/P_LIMIT")
                .count()
                >= 2
        );
    }

    #[test]
    fn stale_plan_token_and_new_blocking_conflict_never_commit_files() {
        let directory = TestDirectory::new("recommend-plan-expiry");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        add_compatible_mod(
            &server,
            "P_PLAN",
            "plan_mod",
            "V_PLAN",
            "1.0.0+1.21.1-neoforge",
            "2026-01-01T00:00:00Z",
        );
        let plan_request = request(&directory, "P_PLAN", None);
        let resolved =
            resolve_mod_installation(&plan_request, &client, &CancelToken::new(), |_| {})
                .expect("resolve plan");
        let plan = resolved.plan.as_ref().expect("plan");

        let stale_error = client
            .install_authorized(
                &plan_request.game_root,
                plan,
                &ModrinthInstallAuthorization {
                    plan_token: Some("stale-token".to_string()),
                    replacement_confirmations: Vec::new(),
                },
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("stale token must fail");
        assert_eq!(
            stale_error.code,
            crate::modrinth::ModrinthErrorCode::ReplacementConfirmationStale
        );
        assert!(
            fs::read_dir(plan_request.game_root.join("mods"))
                .expect("read mods")
                .next()
                .is_none()
        );

        let manual_duplicate = plan_request.game_root.join("mods/manual-plan-mod.jar");
        let duplicate_bytes = neoforge_jar(
            "plan_mod",
            "9.0.0+mc1.21.1",
            &[standard_minecraft_dependency(), neoforge_dependency()],
        );
        fs::write(&manual_duplicate, &duplicate_bytes).expect("write duplicate mod");
        let conflict_error = client
            .install_authorized(
                &plan_request.game_root,
                plan,
                &ModrinthInstallAuthorization {
                    plan_token: Some(plan.plan_token.clone()),
                    replacement_confirmations: Vec::new(),
                },
                &CancelToken::new(),
                |_| {},
            )
            .expect_err("new blocking conflict must block commit");
        assert_eq!(
            conflict_error.code,
            crate::modrinth::ModrinthErrorCode::CompatibilityConflict
        );
        assert_eq!(
            fs::read(&manual_duplicate).expect("read duplicate"),
            duplicate_bytes
        );
        let mods = fs::read_dir(plan_request.game_root.join("mods"))
            .expect("read mods")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect mods");
        assert_eq!(mods.len(), 1);
        assert_eq!(mods[0].file_name().to_string_lossy(), "manual-plan-mod.jar");
    }

    #[test]
    fn fingerprint_changes_for_each_environment_and_request_dimension() {
        let directory = TestDirectory::new("recommend-fingerprint");
        let game_root = directory.game_root();
        let scan = scan_instance_mods(&game_root).expect("scan");
        let installed = ModrinthInstalledMods::default();
        let base = request(&directory, "PROJECT_A", None);
        let baseline = instance_fingerprint(&base, &scan, &installed);

        let mut changed = base.clone();
        changed.release_policy = ModrinthReleasePolicy::release_only().with_beta();
        assert_ne!(instance_fingerprint(&changed, &scan, &installed), baseline);

        let mut changed = base.clone();
        changed.environment.java_major = Some(17);
        assert_ne!(instance_fingerprint(&changed, &scan, &installed), baseline);

        let mut changed = base.clone();
        changed.environment.side = crate::mod_dependencies::ModEnvironment::Server;
        assert_ne!(instance_fingerprint(&changed, &scan, &installed), baseline);

        let mut changed = base.clone();
        changed.environment.loader.as_mut().expect("loader").version = "21.1.269".to_string();
        assert_ne!(instance_fingerprint(&changed, &scan, &installed), baseline);

        let mut changed = base.clone();
        changed
            .compatibility_context
            .trusted_project_mappings
            .push(ModrinthProjectMapping {
                mod_id: "mapped".to_string(),
                project_id: "PROJECT_B".to_string(),
                version_id: Some("VERSION_B".to_string()),
                source: ModrinthMappingSource::UserConfirmed,
            });
        assert_ne!(instance_fingerprint(&changed, &scan, &installed), baseline);

        let mut collision_probe_a = base.clone();
        collision_probe_a.instance_id = "AB".to_string();
        collision_probe_a.project_id = "C".to_string();
        let mut collision_probe_b = base.clone();
        collision_probe_b.instance_id = "A".to_string();
        collision_probe_b.project_id = "BC".to_string();
        assert_ne!(
            instance_fingerprint(&collision_probe_a, &scan, &installed),
            instance_fingerprint(&collision_probe_b, &scan, &installed)
        );

        let empty_request = request(&directory, "PROJECT_A", Some("   "));
        assert_eq!(empty_request.requested_version_id, None);
        let mut direct_blank = request(&directory, "PROJECT_A", None);
        direct_blank.requested_version_id = Some("  ".to_string());
        assert_eq!(requested_version_id(&direct_blank), None);
    }

    #[test]
    fn requested_version_from_another_project_is_rejected_even_with_stale_cache() {
        let directory = TestDirectory::new("recommend-cross-project");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        add_compatible_mod(
            &server,
            "P_ONE",
            "one_mod",
            "V_ONE",
            "1.0.0+1.21.1-neoforge",
            "2026-01-01T00:00:00Z",
        );
        add_compatible_mod(
            &server,
            "P_TWO",
            "two_mod",
            "V_TWO",
            "1.0.0+1.21.1-neoforge",
            "2026-01-01T00:00:00Z",
        );
        let two_request = request(&directory, "P_TWO", Some("V_TWO"));
        recommend_mod_versions(&two_request, &client, &CancelToken::new(), |_| {})
            .expect("cache P_TWO version detail");
        let (mut seeded_cache, _) =
            RecommendationCache::load(&two_request.cache_root).expect("load cache");
        seeded_cache.data.version_details.insert(
            "v_two".to_string(),
            CachedVersionDetail {
                checked_at: unix_seconds(),
                version: official_version("P_TWO", "V_TWO", "1.0.0+1.21.1-neoforge"),
            },
        );
        seeded_cache.dirty = true;
        seeded_cache.save().expect("save seeded cache");

        let mut cross_request = request(&directory, "P_ONE", None);
        cross_request.requested_version_id = Some("V_TWO".to_string());
        let error = recommend_mod_versions(&cross_request, &client, &CancelToken::new(), |_| {})
            .expect_err("cross-project version must be rejected");
        assert!(format!("{error:#}").contains("不属于项目"), "{error:#}");
    }

    #[test]
    fn batch_plan_merges_shared_dependency_and_installs_in_one_authorized_plan() {
        let directory = TestDirectory::new("batch-shared-install");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        for (project, mod_id, version_id, version) in [
            ("P_LIB", "lib_mod", "V_LIB", "1.0.0+1.21.1-neoforge"),
            ("P_A", "alpha_mod", "V_A", "1.0.0+1.21.1-neoforge"),
            ("P_B", "beta_mod", "V_B", "1.0.0+1.21.1-neoforge"),
        ] {
            server.add_project(project, mod_id);
            let deps = if project == "P_LIB" {
                vec![]
            } else {
                vec![dependency("required", Some("P_LIB"), Some("V_LIB"))]
            };
            server.add_version(
                project,
                version_id,
                version,
                "release",
                "2026-01-01T00:00:00Z",
                deps,
                neoforge_jar(
                    mod_id,
                    version.split('+').next().unwrap_or(version),
                    &[standard_minecraft_dependency(), neoforge_dependency()],
                ),
                None,
            );
        }
        let game_root = directory.game_root();
        let items = vec![
            ModBatchItem {
                project_id: "P_A".to_string(),
                version_id: Some("V_A".to_string()),
                include_beta: false,
                include_alpha: false,
            },
            ModBatchItem {
                project_id: "P_B".to_string(),
                version_id: Some("V_B".to_string()),
                include_beta: false,
                include_alpha: false,
            },
        ];
        let plan = resolve_mod_batch_installation(
            "instance-test",
            &game_root,
            &directory.cache_root(),
            &environment("instance-test"),
            &ModCompatibilityContext::default(),
            &items,
            &client,
            &CancelToken::new(),
            |_| {},
        )
        .expect("resolve batch plan");
        assert!(
            plan.blocking_issues().next().is_none(),
            "{:#?}",
            plan.conflicts
        );
        assert_eq!(plan.primary.as_ref().unwrap().project_id, "P_A");
        assert_eq!(plan.download_items.len(), 3);
        assert!(plan.required.iter().any(|entry| entry.project_id == "P_B"));
        assert!(
            plan.required
                .iter()
                .any(|entry| entry.project_id == "P_LIB")
        );
        assert!(!plan.plan_token.is_empty());

        let report = install_plan(&client, &game_root, &plan).expect("install merged batch plan");
        assert_eq!(report.installed.len(), 3);
        assert_eq!(
            fs::read_dir(game_root.join("mods"))
                .expect("read installed mods")
                .count(),
            3
        );
    }

    #[test]
    fn batch_plan_blocks_contradictory_shared_dependency_versions_without_writing() {
        let directory = TestDirectory::new("batch-contradictory-dependency");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        server.add_project("P_LIB", "lib_mod");
        for (version_id, version) in [
            ("V_LIB_1", "1.0.0+1.21.1-neoforge"),
            ("V_LIB_2", "2.0.0+1.21.1-neoforge"),
        ] {
            server.add_version(
                "P_LIB",
                version_id,
                version,
                "release",
                "2026-01-01T00:00:00Z",
                vec![],
                neoforge_jar(
                    "lib_mod",
                    version.split('+').next().unwrap_or(version),
                    &[standard_minecraft_dependency(), neoforge_dependency()],
                ),
                None,
            );
        }
        for (project, mod_id, version_id, lib_version) in [
            ("P_A", "alpha_mod", "V_A", "V_LIB_1"),
            ("P_B", "beta_mod", "V_B", "V_LIB_2"),
        ] {
            server.add_project(project, mod_id);
            server.add_version(
                project,
                version_id,
                "1.0.0+1.21.1-neoforge",
                "release",
                "2026-01-01T00:00:00Z",
                vec![dependency("required", Some("P_LIB"), Some(lib_version))],
                neoforge_jar(
                    mod_id,
                    "1.0.0+mc1.21.1",
                    &[standard_minecraft_dependency(), neoforge_dependency()],
                ),
                None,
            );
        }
        let game_root = directory.game_root();
        let items = vec![
            ModBatchItem {
                project_id: "P_A".to_string(),
                version_id: Some("V_A".to_string()),
                include_beta: false,
                include_alpha: false,
            },
            ModBatchItem {
                project_id: "P_B".to_string(),
                version_id: Some("V_B".to_string()),
                include_beta: false,
                include_alpha: false,
            },
        ];
        let plan = resolve_mod_batch_installation(
            "instance-test",
            &game_root,
            &directory.cache_root(),
            &environment("instance-test"),
            &ModCompatibilityContext::default(),
            &items,
            &client,
            &CancelToken::new(),
            |_| {},
        )
        .expect("resolve blocked batch plan");
        assert!(!plan.is_installable());
        assert!(plan.conflicts.iter().any(|issue| {
            issue.blocking
                && issue.code == Some(ModrinthErrorCode::DependencyConflict)
                && issue.message.contains("矛盾版本")
        }));
        let authorization = ModrinthInstallAuthorization {
            plan_token: Some(plan.plan_token.clone()),
            replacement_confirmations: vec![],
        };
        let error = ModrinthClient::authorize_install(&plan, &authorization)
            .expect_err("blocked batch plan must not authorize");
        assert_eq!(error.code, ModrinthErrorCode::DependencyConflict);
        assert_eq!(
            fs::read_dir(game_root.join("mods"))
                .expect("read mods")
                .count(),
            0
        );
    }

    #[test]
    fn batch_plan_detects_reverse_conflict_between_new_items_before_commit() {
        let directory = TestDirectory::new("batch-reverse-conflict");
        let server = TestServer::start();
        let client = mock_client(&server, Duration::from_secs(5), 1);
        server.add_project("P_ALPHA", "alpha_mod");
        server.add_version(
            "P_ALPHA",
            "V_ALPHA",
            "1.0.0+1.21.1-neoforge",
            "release",
            "2026-01-01T00:00:00Z",
            vec![],
            neoforge_jar(
                "alpha_mod",
                "1.0.0+mc1.21.1",
                &[
                    standard_minecraft_dependency(),
                    neoforge_dependency(),
                    ModDependencySpec {
                        kind: "incompatible",
                        target: "beta_mod",
                        range: "[1.0.0,2.0.0)",
                    },
                ],
            ),
            None,
        );
        server.add_project("P_BETA", "beta_mod");
        server.add_version(
            "P_BETA",
            "V_BETA",
            "1.0.0+1.21.1-neoforge",
            "release",
            "2026-01-01T00:00:00Z",
            vec![],
            neoforge_jar(
                "beta_mod",
                "1.0.0+mc1.21.1",
                &[standard_minecraft_dependency(), neoforge_dependency()],
            ),
            None,
        );
        let game_root = directory.game_root();
        let items = vec![
            ModBatchItem {
                project_id: "P_ALPHA".to_string(),
                version_id: Some("V_ALPHA".to_string()),
                include_beta: false,
                include_alpha: false,
            },
            ModBatchItem {
                project_id: "P_BETA".to_string(),
                version_id: Some("V_BETA".to_string()),
                include_beta: false,
                include_alpha: false,
            },
        ];
        let plan = resolve_mod_batch_installation(
            "instance-test",
            &game_root,
            &directory.cache_root(),
            &environment("instance-test"),
            &ModCompatibilityContext::default(),
            &items,
            &client,
            &CancelToken::new(),
            |_| {},
        )
        .expect("resolve reverse conflict plan");
        assert!(!plan.is_installable());
        assert!(plan.conflicts.iter().any(|issue| {
            issue.blocking
                && issue.code == Some(ModrinthErrorCode::CompatibilityConflict)
                && (issue.message.contains("alpha_mod") || issue.message.contains("beta_mod"))
        }));
        assert_eq!(
            fs::read_dir(game_root.join("mods"))
                .expect("read mods")
                .count(),
            0
        );
    }
}
