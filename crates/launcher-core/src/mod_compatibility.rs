//! Instance-level mod compatibility analysis and read-only change simulation.
//!
//! This module builds an in-memory snapshot under an instance's `mods`
//! directory, parses loader metadata without extracting archives, and reports
//! actionable Chinese diagnostics. Preview operations never modify the
//! instance or pending source files.

use crate::mod_dependencies::{
    JARJAR_METADATA_PATH, MetadataDiagnosticCode, ModArchiveMetadata, ModDependency,
    ModDependencyKind, ModEnvironment, RUNTIME_FABRIC_LOADER_ID, RUNTIME_FORGE_ID, RUNTIME_JAVA_ID,
    RUNTIME_MINECRAFT_ID, RUNTIME_NEOFORGE_ID, VersionConstraint, VersionMatch, VersionRangeScheme,
    compare_versions, evaluate_version_constraint, inspect_mod_archive, loaders_are_compatible,
};
use crate::modrinth::{ModrinthDependencyType, ModrinthVersion};
use crate::mods::{InstalledMod, ModSource, scan_instance_mods};
use crate::packs::{LoaderKind, LoaderRef};
use anyhow::{Context, Result, bail};
use mossbridge_protocol::validate_relative_path;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModIssueSeverity {
    Error,
    Warning,
    Info,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModSuggestedAction {
    InstallDependency,
    EnableDependency,
    UpdateDependency,
    DowngradeDependency,
    DisableMod,
    RemoveDuplicate,
    ChangeLoader,
    ManualReview,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModCompatibilityIssueCode {
    MissingRequiredDependency,
    MissingRecommendedDependency,
    MissingOptionalDependency,
    MissingEmbeddedDependency,
    DisabledRequiredDependency,
    DisabledDependency,
    IncompatibleDependencyVersion,
    DuplicateMod,
    ExplicitIncompatible,
    ModConflict,
    IncompatibleMinecraftVersion,
    IncompatibleLoader,
    IncompatibleLoaderVersion,
    IncompatibleJavaVersion,
    ServerOnlyModOnClient,
    ClientOnlyModOnServer,
    DependencyCycle,
    UnrecognizedMetadata,
    UnsupportedDependencyDeclaration,
    UnknownVersionRequirement,
    EmbeddedDependencyConflict,
    AnalysisIncomplete,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModCompatibilityIssue {
    pub code: ModCompatibilityIssueCode,
    pub severity: ModIssueSeverity,
    pub blocking: bool,
    pub mod_id: String,
    pub mod_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub installed_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_mod_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub related_mod_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actual_version: Option<String>,
    pub message: String,
    pub suggested_action: ModSuggestedAction,
    pub source: String,
    #[serde(default)]
    pub affected_files: Vec<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModrinthMappingSource {
    ModrinthOwnership,
    OfficialMetadata,
    UserConfirmed,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthProjectMapping {
    pub mod_id: String,
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    #[serde(default = "default_mapping_source")]
    pub source: ModrinthMappingSource,
}

fn default_mapping_source() -> ModrinthMappingSource {
    ModrinthMappingSource::UserConfirmed
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthOfficialDependency {
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    pub dependency_type: ModrinthDependencyType,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthOfficialMetadata {
    pub provider_mod_id: String,
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    #[serde(default)]
    pub dependencies: Vec<ModrinthOfficialDependency>,
}

impl ModrinthOfficialMetadata {
    pub fn from_modrinth_version(
        provider_mod_id: impl Into<String>,
        version: &ModrinthVersion,
    ) -> Self {
        Self {
            provider_mod_id: provider_mod_id.into(),
            project_id: version.project_id.clone(),
            version_id: Some(version.id.clone()),
            dependencies: version
                .dependencies
                .iter()
                .filter_map(|dependency| {
                    dependency
                        .project_id
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(|project_id| ModrinthOfficialDependency {
                            project_id: project_id.to_string(),
                            version_id: dependency
                                .version_id
                                .as_deref()
                                .map(str::trim)
                                .filter(|value| !value.is_empty())
                                .map(str::to_string),
                            dependency_type: dependency.dependency_type,
                        })
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModCompatibilityContext {
    #[serde(default)]
    pub trusted_project_mappings: Vec<ModrinthProjectMapping>,
    #[serde(default)]
    pub official_metadata: Vec<ModrinthOfficialMetadata>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModrinthHintSource {
    OfficialDependency,
    TrustedMapping,
    SearchSuggestion,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthDependencyHint {
    pub target_mod_id: String,
    pub requested_by_mod_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    pub search_query: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub game_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<String>,
    pub auto_install_allowed: bool,
    pub source: ModrinthHintSource,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModRuntimeEnvironment {
    pub instance_id: String,
    #[serde(default)]
    pub minecraft_version: Option<String>,
    #[serde(default)]
    pub loader: Option<LoaderRef>,
    #[serde(default)]
    pub java_major: Option<u32>,
    #[serde(default = "default_runtime_side")]
    pub side: ModEnvironment,
}

fn default_runtime_side() -> ModEnvironment {
    ModEnvironment::Client
}

impl ModRuntimeEnvironment {
    pub fn new(
        instance_id: impl Into<String>,
        minecraft_version: Option<String>,
        loader: Option<LoaderRef>,
    ) -> Self {
        Self {
            instance_id: instance_id.into(),
            minecraft_version,
            loader,
            java_major: None,
            side: ModEnvironment::Client,
        }
    }

    pub fn with_java_major(mut self, java_major: Option<u32>) -> Self {
        self.java_major = java_major;
        self
    }

    pub fn with_side(mut self, side: ModEnvironment) -> Self {
        self.side = side;
        self
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModCompatibilityReport {
    pub instance_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minecraft_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderRef>,
    pub side: ModEnvironment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub java_major: Option<u32>,
    pub total_mods: usize,
    pub enabled_mods: usize,
    pub disabled_mods: usize,
    pub error_count: usize,
    pub warning_count: usize,
    pub unknown_count: usize,
    pub issues: Vec<ModCompatibilityIssue>,
    #[serde(default)]
    pub dependency_hints: Vec<ModrinthDependencyHint>,
}

impl ModCompatibilityReport {
    pub fn has_blocking_issues(&self) -> bool {
        self.issues.iter().any(|issue| issue.blocking)
    }

    pub fn issues_for(&self, mod_id: &str) -> impl Iterator<Item = &ModCompatibilityIssue> {
        self.issues
            .iter()
            .filter(move |issue| issue.mod_id.eq_ignore_ascii_case(mod_id))
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModChangeKind {
    Add,
    Replace,
    Upgrade,
    Downgrade,
    Disable,
    Delete,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModrinthModReference {
    pub project_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ModChangeOperation {
    Add {
        source_path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        destination: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        modrinth: Option<ModrinthModReference>,
    },
    Replace {
        relative_path: String,
        source_path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        modrinth: Option<ModrinthModReference>,
    },
    Upgrade {
        relative_path: String,
        source_path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        modrinth: Option<ModrinthModReference>,
    },
    Downgrade {
        relative_path: String,
        source_path: PathBuf,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        enabled: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        modrinth: Option<ModrinthModReference>,
    },
    Disable {
        relative_path: String,
    },
    Delete {
        relative_path: String,
    },
}

impl ModChangeOperation {
    pub fn kind(&self) -> ModChangeKind {
        match self {
            Self::Add { .. } => ModChangeKind::Add,
            Self::Replace { .. } => ModChangeKind::Replace,
            Self::Upgrade { .. } => ModChangeKind::Upgrade,
            Self::Downgrade { .. } => ModChangeKind::Downgrade,
            Self::Disable { .. } => ModChangeKind::Disable,
            Self::Delete { .. } => ModChangeKind::Delete,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppliedModChange {
    pub kind: ModChangeKind,
    pub relative_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_relative_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mod_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mod_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resulting_version: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum DependencyResolutionStatus {
    Satisfied,
    Missing,
    Disabled,
    IncompatibleLow,
    IncompatibleHigh,
    Incompatible,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AffectedDependent {
    pub changed_mod_id: String,
    pub changed_mod_name: String,
    pub changed_file: String,
    pub operation: ModChangeKind,
    pub dependent_mod_id: String,
    pub dependent_mod_name: String,
    pub dependent_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resulting_version: Option<String>,
    pub before_status: DependencyResolutionStatus,
    pub after_status: DependencyResolutionStatus,
    pub message: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModChangePreview {
    pub instance_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minecraft_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderRef>,
    pub changes: Vec<AppliedModChange>,
    pub before: ModCompatibilityReport,
    pub after: ModCompatibilityReport,
    pub introduced_issues: Vec<ModCompatibilityIssue>,
    pub resolved_issues: Vec<ModCompatibilityIssue>,
    pub affected_dependents: Vec<AffectedDependent>,
    pub has_new_blocking_issues: bool,
}

#[derive(Clone, Debug)]
struct SnapshotFile {
    relative_path: String,
    enabled: bool,
    source: ModSource,
    metadata: ModArchiveMetadata,
    fallback_mod_id: String,
    fallback_name: String,
    fallback_version: Option<String>,
}

#[derive(Clone, Debug, Default)]
struct ScannerNotice {
    skipped_entries: usize,
    truncated: bool,
    warning_count: usize,
}

#[derive(Clone, Debug)]
struct Snapshot {
    files: Vec<SnapshotFile>,
    notice: ScannerNotice,
}

fn load_instance_snapshot(game_root: &Path) -> Result<Snapshot> {
    let report = scan_instance_mods(game_root)?;
    Ok(snapshot_from_scan(game_root, &report))
}

fn snapshot_from_scan(game_root: &Path, report: &crate::mods::ModScanReport) -> Snapshot {
    let notice = ScannerNotice {
        skipped_entries: report.skipped_entries,
        truncated: report.truncated,
        warning_count: report.warnings.len(),
    };
    let files = report
        .mods
        .iter()
        .map(|installed| {
            let path = game_root.join(&installed.relative_path);
            snapshot_file_from_installed(installed, &path)
        })
        .collect();
    Snapshot { files, notice }
}

/// Retain metadata, never icons or JAR contents, for repeated diagnostic previews.
pub struct LaunchIndex {
    snapshot: Snapshot,
    environment: ModRuntimeEnvironment,
    pub report: ModCompatibilityReport,
}

impl LaunchIndex {
    pub fn from_scan(
        root: &Path,
        scan: &crate::mods::ModScanReport,
        environment: ModRuntimeEnvironment,
    ) -> Self {
        let snapshot = snapshot_from_scan(root, scan);
        let report = analyze_snapshot(&snapshot, &environment, &ModCompatibilityContext::default());
        Self {
            snapshot,
            environment,
            report,
        }
    }

    /// Only warn about problems introduced by the trial. Existing errors
    /// are the reason the player wants to try a smaller set in the first place.
    pub fn trial_issues(&self, skipped: &HashSet<String>) -> Vec<ModCompatibilityIssue> {
        let mut trial = self.snapshot.clone();
        trial
            .files
            .retain(|file| !skipped.contains(&file.relative_path));
        let previous: HashSet<_> = self
            .report
            .issues
            .iter()
            .map(issue_diff_fingerprint)
            .collect();
        analyze_snapshot(
            &trial,
            &self.environment,
            &ModCompatibilityContext::default(),
        )
        .issues
        .into_iter()
        .filter(|issue| issue.blocking && !previous.contains(&issue_diff_fingerprint(issue)))
        .collect()
    }
}

fn snapshot_file_from_installed(installed: &InstalledMod, path: &Path) -> SnapshotFile {
    let metadata = inspect_mod_archive(path)
        .unwrap_or_else(|error| failed_archive_metadata(format!("无法读取模组文件：{error:#}")));
    SnapshotFile {
        relative_path: installed.relative_path.clone(),
        enabled: installed.enabled,
        source: installed.source.clone(),
        metadata,
        fallback_mod_id: installed.mod_id.clone(),
        fallback_name: installed.name.clone(),
        fallback_version: (!installed.version.trim().is_empty()).then(|| installed.version.clone()),
    }
}

fn snapshot_file_from_pending(
    source_path: &Path,
    relative_path: String,
    enabled: bool,
    source: ModSource,
) -> Result<SnapshotFile> {
    let metadata = inspect_mod_archive(source_path)
        .with_context(|| format!("无法读取待安装模组文件：{}", source_path.display()))
        .unwrap_or_else(|error| {
            failed_archive_metadata(format!("无法读取待安装模组文件：{error:#}"))
        });
    let fallback = fallback_name_for_path(source_path);
    Ok(SnapshotFile {
        relative_path,
        enabled,
        source,
        metadata,
        fallback_mod_id: fallback.clone(),
        fallback_name: fallback,
        fallback_version: None,
    })
}

fn failed_archive_metadata(message: String) -> ModArchiveMetadata {
    ModArchiveMetadata {
        diagnostics: vec![crate::mod_dependencies::MetadataDiagnostic {
            code: MetadataDiagnosticCode::InvalidMetadata,
            metadata_file: "archive".to_string(),
            message,
            blocking: false,
        }],
        ..ModArchiveMetadata::default()
    }
}

fn fallback_name_for_path(path: &Path) -> String {
    let name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or("unknown-mod");
    let lower = name.to_ascii_lowercase();
    let mut stem = name;
    if lower.ends_with(".disabled") {
        stem = &name[..name.len() - ".disabled".len()];
    }
    if stem.to_ascii_lowercase().ends_with(".jar") {
        stem = &stem[..stem.len() - ".jar".len()];
    }
    let stem = stem.trim();
    if stem.is_empty() {
        name.to_string()
    } else {
        stem.to_string()
    }
}

#[derive(Clone, Debug)]
struct Unit {
    file_index: usize,
    mod_id: String,
    name: String,
    version: Option<String>,
    loader: LoaderKind,
    environment: ModEnvironment,
    provides: Vec<String>,
    dependencies: Vec<ModDependency>,
    metadata_file: String,
    embedded_path: Option<String>,
    maven_group: Option<String>,
    maven_artifact: Option<String>,
    embedded_version_range: Option<String>,
    embedded_included_version: Option<String>,
    source: ModSource,
    enabled: bool,
    key: String,
}

impl Unit {
    fn actual_file(&self, snapshot: &Snapshot) -> String {
        snapshot.files[self.file_index].relative_path.clone()
    }
}

fn collect_units(snapshot: &Snapshot, runtime_loader: Option<LoaderKind>) -> Vec<Unit> {
    let mut units = Vec::new();
    for (file_index, file) in snapshot.files.iter().enumerate() {
        let mut ordinal = 0_usize;
        let prefer_quilt_metadata = runtime_loader == Some(LoaderKind::Quilt)
            && file
                .metadata
                .manifests
                .iter()
                .any(|manifest| manifest.loader == LoaderKind::Quilt);
        for manifest in &file.metadata.manifests {
            if prefer_quilt_metadata && manifest.loader == LoaderKind::Fabric {
                continue;
            }
            for metadata in &manifest.mods {
                let key = format!(
                    "{}::{}::{}",
                    file.relative_path.to_ascii_lowercase(),
                    metadata.mod_id.to_ascii_lowercase(),
                    ordinal
                );
                ordinal += 1;
                units.push(Unit {
                    file_index,
                    mod_id: metadata.mod_id.clone(),
                    name: metadata.name.clone(),
                    version: metadata.version.clone(),
                    loader: metadata.loader,
                    environment: metadata.environment,
                    provides: metadata.provides.clone(),
                    dependencies: metadata.dependencies.clone(),
                    metadata_file: metadata.metadata_file.clone(),
                    embedded_path: None,
                    maven_group: None,
                    maven_artifact: None,
                    embedded_version_range: None,
                    embedded_included_version: None,
                    source: file.source.clone(),
                    enabled: file.enabled,
                    key,
                });
            }
        }
        for embedded in &file.metadata.embedded_jars {
            collect_embedded_units(
                file_index,
                file,
                embedded,
                "",
                &mut ordinal,
                &mut units,
                runtime_loader,
            );
        }
    }
    units
}

fn collect_embedded_units(
    file_index: usize,
    file: &SnapshotFile,
    embedded: &crate::mod_dependencies::EmbeddedJar,
    prefix: &str,
    ordinal: &mut usize,
    units: &mut Vec<Unit>,
    runtime_loader: Option<LoaderKind>,
) {
    let embedded_path = match embedded.jar_path.as_deref() {
        Some(path) if prefix.is_empty() => path.to_string(),
        Some(path) => format!("{prefix}!/{path}"),
        None if !prefix.is_empty() => prefix.to_string(),
        None => "embedded".to_string(),
    };
    let prefer_quilt_metadata = runtime_loader == Some(LoaderKind::Quilt)
        && embedded
            .mods
            .iter()
            .any(|metadata| metadata.loader == LoaderKind::Quilt);
    for metadata in &embedded.mods {
        if prefer_quilt_metadata && metadata.loader == LoaderKind::Fabric {
            continue;
        }
        let key = format!(
            "{}::{}::{}::{}",
            file.relative_path.to_ascii_lowercase(),
            embedded_path.to_ascii_lowercase(),
            metadata.mod_id.to_ascii_lowercase(),
            *ordinal
        );
        *ordinal += 1;
        units.push(Unit {
            file_index,
            mod_id: metadata.mod_id.clone(),
            name: metadata.name.clone(),
            version: metadata
                .version
                .clone()
                .or_else(|| embedded.included_version.clone()),
            loader: metadata.loader,
            environment: metadata.environment,
            provides: metadata.provides.clone(),
            dependencies: metadata.dependencies.clone(),
            metadata_file: metadata.metadata_file.clone(),
            embedded_path: Some(embedded_path.clone()),
            maven_group: embedded.maven_group.clone(),
            maven_artifact: embedded.maven_artifact.clone(),
            embedded_version_range: embedded.version_range.clone(),
            embedded_included_version: embedded.included_version.clone(),
            source: file.source.clone(),
            enabled: file.enabled,
            key,
        });
    }
    for nested in &embedded.nested_jars {
        collect_embedded_units(
            file_index,
            file,
            nested,
            &embedded_path,
            ordinal,
            units,
            runtime_loader,
        );
    }
}

fn embedded_host_compatible(
    file: &SnapshotFile,
    embedded_path: &str,
    runtime_loader: Option<LoaderKind>,
    runtime_side: ModEnvironment,
) -> bool {
    let mut chain = Vec::new();
    find_embedded_chain(&file.metadata.embedded_jars, "", embedded_path, &mut chain);
    let outer_embedded = chain.first().copied();
    let parent_metadata_file = outer_embedded
        .map(|embedded| embedded.parent_metadata_file.as_str())
        .unwrap_or_default();
    let mut hosts = file.metadata.manifests.iter().filter(|manifest| {
        if parent_metadata_file.eq_ignore_ascii_case(JARJAR_METADATA_PATH) {
            manifest.loader != LoaderKind::Fabric && manifest.loader != LoaderKind::Quilt
        } else {
            manifest
                .metadata_file
                .eq_ignore_ascii_case(parent_metadata_file)
        }
    });
    let host_compatible = hosts.any(|manifest| {
        runtime_loader.is_some_and(|loader| loaders_are_compatible(manifest.loader, loader))
            && manifest
                .mods
                .iter()
                .any(|metadata| metadata.environment.supports(runtime_side))
    });
    if !host_compatible {
        return false;
    }
    chain
        .iter()
        .take(chain.len().saturating_sub(1))
        .all(|ancestor| {
            ancestor.mods.is_empty()
                || ancestor.mods.iter().any(|metadata| {
                    runtime_loader
                        .is_some_and(|loader| loaders_are_compatible(metadata.loader, loader))
                        && metadata.environment.supports(runtime_side)
                })
        })
}

fn find_embedded_chain<'a>(
    embedded_jars: &'a [crate::mod_dependencies::EmbeddedJar],
    prefix: &str,
    target_path: &str,
    chain: &mut Vec<&'a crate::mod_dependencies::EmbeddedJar>,
) -> bool {
    for embedded in embedded_jars {
        let path = match embedded.jar_path.as_deref() {
            Some(path) if prefix.is_empty() => path.to_string(),
            Some(path) => format!("{prefix}!/{path}"),
            None if !prefix.is_empty() => prefix.to_string(),
            None => "embedded".to_string(),
        };
        if target_path == path {
            chain.push(embedded);
            return true;
        }
        if target_path.starts_with(&format!("{path}!/")) {
            chain.push(embedded);
            if find_embedded_chain(&embedded.nested_jars, &path, target_path, chain) {
                return true;
            }
            chain.pop();
        }
    }
    false
}

fn unit_runtime_compatibility(
    snapshot: &Snapshot,
    unit: &Unit,
    runtime_loader: Option<LoaderKind>,
    runtime_side: ModEnvironment,
) -> (bool, bool) {
    let host_compatible = unit.embedded_path.as_deref().is_none_or(|embedded_path| {
        embedded_host_compatible(
            &snapshot.files[unit.file_index],
            embedded_path,
            runtime_loader,
            runtime_side,
        )
    });
    let loader_compatible = host_compatible
        && runtime_loader.is_some_and(|loader| loaders_are_compatible(unit.loader, loader));
    let side_compatible = host_compatible && unit.environment.supports(runtime_side);
    (loader_compatible, side_compatible)
}
fn metadata_loader_for_file(metadata_file: &str) -> Option<LoaderKind> {
    if metadata_file.eq_ignore_ascii_case(crate::mod_dependencies::FABRIC_METADATA_PATH) {
        Some(LoaderKind::Fabric)
    } else if metadata_file.eq_ignore_ascii_case(crate::mod_dependencies::QUILT_METADATA_PATH) {
        Some(LoaderKind::Quilt)
    } else if metadata_file.eq_ignore_ascii_case(crate::mod_dependencies::FORGE_METADATA_PATH) {
        Some(LoaderKind::Forge)
    } else if metadata_file.eq_ignore_ascii_case(crate::mod_dependencies::NEOFORGE_METADATA_PATH) {
        Some(LoaderKind::NeoForge)
    } else {
        None
    }
}

fn diagnostic_relevant_to_runtime(
    file: &SnapshotFile,
    diagnostic: &crate::mod_dependencies::MetadataDiagnostic,
    runtime_loader: Option<LoaderKind>,
) -> bool {
    if let Some(diagnostic_loader) = metadata_loader_for_file(&diagnostic.metadata_file) {
        if runtime_loader == Some(LoaderKind::Quilt)
            && diagnostic_loader == LoaderKind::Fabric
            && file
                .metadata
                .manifests
                .iter()
                .any(|manifest| manifest.loader == LoaderKind::Quilt)
        {
            return false;
        }
        return runtime_loader
            .is_some_and(|loader| loaders_are_compatible(diagnostic_loader, loader));
    }
    if diagnostic
        .metadata_file
        .eq_ignore_ascii_case(JARJAR_METADATA_PATH)
    {
        return runtime_loader.is_some_and(|loader| {
            matches!(loader, LoaderKind::Forge | LoaderKind::NeoForge)
                && file.metadata.manifests.iter().any(|manifest| {
                    loaders_are_compatible(manifest.loader, loader)
                        && matches!(manifest.loader, LoaderKind::Forge | LoaderKind::NeoForge)
                })
        });
    }
    true
}

fn runtime_loader_kind(environment: &ModRuntimeEnvironment) -> Option<LoaderKind> {
    environment
        .loader
        .as_ref()
        .map(|loader| loader.kind)
        .filter(|kind| *kind != LoaderKind::Vanilla)
}

fn metadata_identity(
    file: &SnapshotFile,
    runtime_loader: Option<LoaderKind>,
) -> (String, String, Option<String>) {
    let preferred = runtime_loader
        .and_then(|loader| {
            file.metadata
                .manifests
                .iter()
                .find(|manifest| manifest.loader == loader)
                .or_else(|| {
                    file.metadata
                        .manifests
                        .iter()
                        .find(|manifest| loaders_are_compatible(manifest.loader, loader))
                })
        })
        .or_else(|| file.metadata.manifests.first());
    if let Some(manifest) = preferred
        && let Some(metadata) = manifest.mods.first()
    {
        return (
            metadata.mod_id.clone(),
            metadata.name.clone(),
            metadata.version.clone(),
        );
    }
    (
        file.fallback_mod_id.clone(),
        file.fallback_name.clone(),
        file.fallback_version.clone(),
    )
}

fn loader_display(kind: LoaderKind) -> &'static str {
    match kind {
        LoaderKind::Vanilla => "原版（无模组加载器）",
        LoaderKind::Fabric => "Fabric",
        LoaderKind::Quilt => "Quilt",
        LoaderKind::Forge => "Forge",
        LoaderKind::NeoForge => "NeoForge",
    }
}

fn loader_slug(kind: LoaderKind) -> Option<&'static str> {
    match kind {
        LoaderKind::Vanilla => None,
        LoaderKind::Fabric => Some("fabric"),
        LoaderKind::Quilt => Some("quilt"),
        LoaderKind::Forge => Some("forge"),
        LoaderKind::NeoForge => Some("neoforge"),
    }
}

#[derive(Clone, Debug)]
struct Catalog {
    providers: BTreeMap<String, Vec<usize>>,
}

impl Catalog {
    fn build(units: &[Unit], eligible: &[bool]) -> Self {
        let mut providers: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (index, unit) in units.iter().enumerate() {
            if !eligible[index] {
                continue;
            }
            let mut ids = Vec::new();
            push_case_insensitive(&mut ids, &unit.mod_id);
            for provided in &unit.provides {
                push_case_insensitive(&mut ids, provided);
            }
            for id in ids {
                providers
                    .entry(id.to_ascii_lowercase())
                    .or_default()
                    .push(index);
            }
        }
        for indexes in providers.values_mut() {
            indexes.sort_unstable();
            indexes.dedup();
        }
        Self { providers }
    }

    fn providers_for(&self, mod_id: &str) -> Vec<usize> {
        self.providers
            .get(&mod_id.trim().to_ascii_lowercase())
            .cloned()
            .unwrap_or_default()
    }
}

fn push_case_insensitive(values: &mut Vec<String>, value: &str) {
    let value = value.trim();
    if !value.is_empty()
        && !values
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(value))
    {
        values.push(value.to_string());
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum RuntimeDependencyKind {
    Minecraft,
    Java,
    FabricLoader,
    QuiltLoader,
    Forge,
    NeoForge,
    FmlFamily,
}

fn runtime_dependency_kind(target: &str) -> Option<RuntimeDependencyKind> {
    let normalized = target.trim().to_ascii_lowercase();
    match normalized.as_str() {
        RUNTIME_MINECRAFT_ID => Some(RuntimeDependencyKind::Minecraft),
        RUNTIME_JAVA_ID => Some(RuntimeDependencyKind::Java),
        RUNTIME_FABRIC_LOADER_ID | "fabric-loader" => Some(RuntimeDependencyKind::FabricLoader),
        "quilt_loader" | "quilt-loader" => Some(RuntimeDependencyKind::QuiltLoader),
        RUNTIME_FORGE_ID => Some(RuntimeDependencyKind::Forge),
        RUNTIME_NEOFORGE_ID => Some(RuntimeDependencyKind::NeoForge),
        "fml" | "javafml" | "lowcodefml" => Some(RuntimeDependencyKind::FmlFamily),
        _ => None,
    }
}

#[derive(Clone, Debug)]
struct RuntimeEvaluation {
    outcome: VersionMatch,
    actual_version: Option<String>,
    reason: Option<String>,
    target_available: bool,
}

// FML 4.0.45 VersionSupportMatrix checks these additional mod versions
// after a normal Maven range mismatch on the NeoForge 1.21.1 runtime.
pub(crate) fn accepts_runtime_alias(
    environment: &ModRuntimeEnvironment,
    id: &str,
    constraint: &VersionConstraint,
) -> bool {
    if constraint.scheme != VersionRangeScheme::Maven
        || environment.minecraft_version.as_deref() != Some("1.21.1")
        || !environment.loader.as_ref().is_some_and(|loader| {
            loader.kind == LoaderKind::NeoForge && loader.version.starts_with("21.1.")
        })
    {
        return false;
    }
    let alias = match id {
        "minecraft" => "1.21",
        "neoforge" => "21.0.166",
        _ => return false,
    };
    evaluate_version_constraint(constraint, alias).outcome == VersionMatch::Compatible
}

fn evaluate_runtime_dependency(
    kind: RuntimeDependencyKind,
    constraint: &VersionConstraint,
    environment: &ModRuntimeEnvironment,
) -> RuntimeEvaluation {
    let mut result = evaluate_runtime_direct(kind, constraint, environment);
    let id = match kind {
        RuntimeDependencyKind::Minecraft => "minecraft",
        RuntimeDependencyKind::NeoForge => "neoforge",
        _ => return result,
    };
    if result.outcome != VersionMatch::Compatible
        && accepts_runtime_alias(environment, id, constraint)
    {
        result.outcome = VersionMatch::Compatible;
        result.reason = None;
    }
    result
}

fn evaluate_runtime_direct(
    kind: RuntimeDependencyKind,
    constraint: &VersionConstraint,
    environment: &ModRuntimeEnvironment,
) -> RuntimeEvaluation {
    match kind {
        RuntimeDependencyKind::Minecraft => {
            let actual = environment
                .minecraft_version
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty());
            evaluate_known_runtime_version(
                constraint,
                actual,
                true,
                "实例未声明 Minecraft 版本",
                "Minecraft",
            )
        }
        RuntimeDependencyKind::Java => {
            let actual = environment.java_major.map(|major| major.to_string());
            evaluate_known_runtime_version(
                constraint,
                actual.as_deref(),
                true,
                "实例未确定 Java 主版本",
                "Java",
            )
        }
        RuntimeDependencyKind::FabricLoader => {
            let actual = environment
                .loader
                .as_ref()
                .filter(|loader| loader.kind == LoaderKind::Fabric)
                .map(|loader| loader.version.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            evaluate_known_runtime_version(
                constraint,
                actual,
                environment.loader.as_ref().is_some_and(|loader| {
                    matches!(loader.kind, LoaderKind::Fabric | LoaderKind::Quilt)
                }),
                "Fabric Loader 版本未知或当前加载器不支持 Fabric 模组",
                "Fabric Loader",
            )
        }
        RuntimeDependencyKind::QuiltLoader => {
            let actual = environment
                .loader
                .as_ref()
                .filter(|loader| loader.kind == LoaderKind::Quilt)
                .map(|loader| loader.version.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            evaluate_known_runtime_version(
                constraint,
                actual,
                environment
                    .loader
                    .as_ref()
                    .is_some_and(|loader| loader.kind == LoaderKind::Quilt),
                "Quilt Loader 版本未知或当前加载器不是 Quilt",
                "Quilt Loader",
            )
        }
        RuntimeDependencyKind::Forge => {
            let actual = environment
                .loader
                .as_ref()
                .filter(|loader| loader.kind == LoaderKind::Forge)
                .map(|loader| loader.version.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            evaluate_known_runtime_version(
                constraint,
                actual,
                environment
                    .loader
                    .as_ref()
                    .is_some_and(|loader| loader.kind == LoaderKind::Forge),
                "Forge 版本未知或当前加载器不是 Forge",
                "Forge",
            )
        }
        RuntimeDependencyKind::NeoForge => {
            let actual = environment
                .loader
                .as_ref()
                .filter(|loader| loader.kind == LoaderKind::NeoForge)
                .map(|loader| loader.version.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            evaluate_known_runtime_version(
                constraint,
                actual,
                environment
                    .loader
                    .as_ref()
                    .is_some_and(|loader| loader.kind == LoaderKind::NeoForge),
                "NeoForge 版本未知或当前加载器不是 NeoForge",
                "NeoForge",
            )
        }
        RuntimeDependencyKind::FmlFamily => {
            let available = environment.loader.as_ref().is_some_and(|loader| {
                matches!(loader.kind, LoaderKind::Forge | LoaderKind::NeoForge)
            });
            if !available {
                RuntimeEvaluation {
                    outcome: VersionMatch::Incompatible,
                    actual_version: environment
                        .loader
                        .as_ref()
                        .map(|loader| loader.version.clone()),
                    reason: Some("当前运行环境不提供 FML 语言加载器".to_string()),
                    target_available: false,
                }
            } else if constraint.is_any() {
                RuntimeEvaluation {
                    outcome: VersionMatch::Compatible,
                    actual_version: environment
                        .loader
                        .as_ref()
                        .map(|loader| loader.version.clone()),
                    reason: None,
                    target_available: true,
                }
            } else {
                RuntimeEvaluation {
                    outcome: VersionMatch::Unknown,
                    actual_version: environment
                        .loader
                        .as_ref()
                        .map(|loader| loader.version.clone()),
                    reason: Some(
                        "FML 语言加载器版本与 Forge/NeoForge 发行版本并非同一编号".to_string(),
                    ),
                    target_available: true,
                }
            }
        }
    }
}

fn evaluate_known_runtime_version(
    constraint: &VersionConstraint,
    actual: Option<&str>,
    target_available: bool,
    unknown_reason: &str,
    label: &str,
) -> RuntimeEvaluation {
    if !target_available {
        return RuntimeEvaluation {
            outcome: VersionMatch::Incompatible,
            actual_version: actual.map(str::to_string),
            reason: Some(format!("当前运行环境不提供 {label}")),
            target_available: false,
        };
    }
    let Some(actual) = actual else {
        if constraint.is_any() {
            return RuntimeEvaluation {
                outcome: VersionMatch::Compatible,
                actual_version: None,
                reason: None,
                target_available,
            };
        }
        return RuntimeEvaluation {
            outcome: VersionMatch::Unknown,
            actual_version: None,
            reason: Some(unknown_reason.to_string()),
            target_available,
        };
    };
    if label == "Minecraft"
        && constraint.scheme == VersionRangeScheme::Maven
        && !constraint.is_any()
        && looks_like_unstable_minecraft_version(actual)
    {
        return RuntimeEvaluation {
            outcome: VersionMatch::Unknown,
            actual_version: Some(actual.to_string()),
            reason: Some(
                "Maven 版本排序不保证适用于 Minecraft 快照、预发布版或候选版，未作确定性不兼容判断"
                    .to_string(),
            ),
            target_available,
        };
    }
    let evaluation = evaluate_version_constraint(constraint, actual);
    RuntimeEvaluation {
        outcome: evaluation.outcome,
        actual_version: Some(actual.to_string()),
        reason: evaluation.reason,
        target_available,
    }
}

pub(crate) fn looks_like_unstable_minecraft_version(version: &str) -> bool {
    let lower = version.trim().to_ascii_lowercase();
    if lower.contains('-')
        || lower.contains("snapshot")
        || lower.contains("pre")
        || lower.contains("rc")
    {
        return true;
    }
    let Some(w_index) = lower.find('w') else {
        return false;
    };
    w_index > 0
        && lower[..w_index]
            .chars()
            .all(|character| character.is_ascii_digit())
        && lower[w_index + 1..]
            .chars()
            .any(|character| character.is_ascii_alphabetic())
}

#[derive(Clone, Debug)]
struct DependencyResolution {
    state: DependencyState,
}

#[derive(Clone, Debug)]
enum DependencyState {
    Satisfied {
        actual_version: Option<String>,
    },
    Disabled {
        provider: usize,
        actual_version: Option<String>,
    },
    Incompatible {
        provider: Option<usize>,
        actual_version: Option<String>,
        outcome: VersionMatch,
        reason: Option<String>,
        runtime_unavailable: bool,
    },
    Missing,
    Unknown {
        provider: Option<usize>,
        actual_version: Option<String>,
        reason: String,
    },
}

impl DependencyResolution {
    fn status(&self) -> DependencyResolutionStatus {
        match &self.state {
            DependencyState::Satisfied { .. } => DependencyResolutionStatus::Satisfied,
            DependencyState::Disabled { .. } => DependencyResolutionStatus::Disabled,
            DependencyState::Incompatible { outcome, .. } => match outcome {
                VersionMatch::IncompatibleLow => DependencyResolutionStatus::IncompatibleLow,
                VersionMatch::IncompatibleHigh => DependencyResolutionStatus::IncompatibleHigh,
                _ => DependencyResolutionStatus::Incompatible,
            },
            DependencyState::Missing => DependencyResolutionStatus::Missing,
            DependencyState::Unknown { .. } => DependencyResolutionStatus::Unknown,
        }
    }

    fn actual_version(&self) -> Option<&str> {
        match &self.state {
            DependencyState::Satisfied { actual_version, .. }
            | DependencyState::Disabled { actual_version, .. }
            | DependencyState::Incompatible { actual_version, .. }
            | DependencyState::Unknown { actual_version, .. } => actual_version.as_deref(),
            DependencyState::Missing => None,
        }
    }
}

fn resolve_dependency(
    dependency: &ModDependency,
    units: &[Unit],
    active: &[bool],
    catalog: &Catalog,
    environment: &ModRuntimeEnvironment,
    selected_provider: Option<usize>,
) -> DependencyResolution {
    if let Some(kind) = runtime_dependency_kind(&dependency.target_mod_id) {
        let evaluation = evaluate_runtime_dependency(kind, &dependency.version, environment);
        return RuntimeEvaluationResolution::from_evaluation(evaluation);
    }
    let providers = match selected_provider {
        Some(provider) => vec![provider],
        None => catalog.providers_for(&dependency.target_mod_id),
    };
    if providers.is_empty() {
        return DependencyResolution {
            state: DependencyState::Missing,
        };
    }
    let enabled = providers
        .iter()
        .copied()
        .filter(|index| active.get(*index).copied().unwrap_or(false))
        .collect::<Vec<_>>();
    if enabled.is_empty() {
        let provider = providers[0];
        return DependencyResolution {
            state: DependencyState::Disabled {
                provider,
                actual_version: units[provider].version.clone(),
            },
        };
    }

    let mut incompatible = Vec::new();
    let mut unknown = Vec::new();
    for provider in enabled {
        let unit = &units[provider];
        let Some(actual) = unit
            .version
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            unknown.push((provider, None, "前置模组未声明版本".to_string()));
            continue;
        };
        let evaluation = evaluate_version_constraint(&dependency.version, actual);
        match evaluation.outcome {
            VersionMatch::Compatible => {
                return DependencyResolution {
                    state: DependencyState::Satisfied {
                        actual_version: Some(actual.to_string()),
                    },
                };
            }
            VersionMatch::Unknown => {
                unknown.push((
                    provider,
                    Some(actual.to_string()),
                    evaluation
                        .reason
                        .unwrap_or_else(|| "版本约束无法可靠判断".to_string()),
                ));
            }
            VersionMatch::Incompatible
            | VersionMatch::IncompatibleLow
            | VersionMatch::IncompatibleHigh => {
                incompatible.push((provider, actual.to_string(), evaluation.outcome));
            }
        }
    }
    if !unknown.is_empty() {
        let (provider, actual, reason) = unknown.remove(0);
        return DependencyResolution {
            state: DependencyState::Unknown {
                provider: Some(provider),
                actual_version: actual,
                reason,
            },
        };
    }
    let (provider, actual, outcome) = incompatible.remove(0);
    let combined_outcome = if incompatible
        .iter()
        .all(|(_, _, other)| *other == VersionMatch::IncompatibleLow)
        && outcome == VersionMatch::IncompatibleLow
    {
        VersionMatch::IncompatibleLow
    } else if incompatible
        .iter()
        .all(|(_, _, other)| *other == VersionMatch::IncompatibleHigh)
        && outcome == VersionMatch::IncompatibleHigh
    {
        VersionMatch::IncompatibleHigh
    } else {
        VersionMatch::Incompatible
    };
    DependencyResolution {
        state: DependencyState::Incompatible {
            provider: Some(provider),
            actual_version: Some(actual),
            outcome: combined_outcome,
            reason: None,
            runtime_unavailable: false,
        },
    }
}

struct RuntimeEvaluationResolution;

impl RuntimeEvaluationResolution {
    fn from_evaluation(evaluation: RuntimeEvaluation) -> DependencyResolution {
        let state = match evaluation.outcome {
            VersionMatch::Compatible => DependencyState::Satisfied {
                actual_version: evaluation.actual_version,
            },
            VersionMatch::Unknown => DependencyState::Unknown {
                provider: None,
                actual_version: evaluation.actual_version,
                reason: evaluation
                    .reason
                    .unwrap_or_else(|| "运行环境版本无法可靠判断".to_string()),
            },
            VersionMatch::Incompatible
            | VersionMatch::IncompatibleLow
            | VersionMatch::IncompatibleHigh => DependencyState::Incompatible {
                provider: None,
                actual_version: evaluation.actual_version,
                outcome: evaluation.outcome,
                reason: evaluation.reason,
                runtime_unavailable: !evaluation.target_available,
            },
        };
        DependencyResolution { state }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum SolverVersionKind {
    ModVersion,
    EmbeddedArtifactVersion,
}

#[derive(Clone, Debug)]
enum SolverConstraintOrigin {
    Dependency {
        dependent_index: usize,
        dependency_index: usize,
    },
    EmbeddedHost {
        host_file: String,
        host_name: String,
        host_mod_id: String,
        embedded_paths: Vec<String>,
        coordinate: Option<(String, String)>,
    },
}

#[derive(Clone, Debug)]
struct SolverConstraint {
    target_mod_id: String,
    version_kind: SolverVersionKind,
    alternatives: Vec<VersionConstraint>,
    origin: SolverConstraintOrigin,
}

#[derive(Clone, Debug)]
struct SolverGroup {
    providers: Vec<usize>,
    constraints: Vec<SolverConstraint>,
    targets: BTreeSet<String>,
    selected: Option<usize>,
    unresolved_conflict: bool,
}

#[derive(Clone, Debug, Default)]
struct ProviderResolutionPlan {
    groups: Vec<SolverGroup>,
    target_groups: HashMap<String, usize>,
}

impl ProviderResolutionPlan {
    fn selected_for_target(&self, target_mod_id: &str) -> Option<usize> {
        self.target_groups
            .get(&target_mod_id.trim().to_ascii_lowercase())
            .and_then(|group| self.groups.get(*group))
            .and_then(|group| group.selected)
    }

    fn target_has_conflict(&self, target_mod_id: &str) -> bool {
        let key = target_mod_id.trim().to_ascii_lowercase();
        self.target_groups
            .get(&key)
            .and_then(|group| self.groups.get(*group))
            .is_some_and(|group| group.unresolved_conflict)
            || self
                .groups
                .iter()
                .any(|group| group.unresolved_conflict && group.targets.contains(&key))
    }
}

fn is_global_hard_dependency(dependency: &ModDependency) -> bool {
    dependency.kind == ModDependencyKind::Required
        || (dependency.kind == ModDependencyKind::Optional
            && dependency.version.scheme == VersionRangeScheme::Maven)
}

fn nonempty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|value| !value.is_empty())
}

fn unit_mod_version(unit: &Unit) -> Option<&str> {
    nonempty_trimmed(unit.version.as_deref())
        .or_else(|| nonempty_trimmed(unit.embedded_included_version.as_deref()))
}

fn unit_embedded_artifact_version(unit: &Unit) -> Option<&str> {
    nonempty_trimmed(unit.embedded_included_version.as_deref())
        .or_else(|| nonempty_trimmed(unit.version.as_deref()))
}

fn evaluate_solver_constraint(constraint: &SolverConstraint, unit: &Unit) -> VersionMatch {
    if constraint.alternatives.is_empty()
        || constraint
            .alternatives
            .iter()
            .any(VersionConstraint::is_any)
    {
        return VersionMatch::Compatible;
    }
    let version = match constraint.version_kind {
        SolverVersionKind::ModVersion => unit_mod_version(unit),
        SolverVersionKind::EmbeddedArtifactVersion => unit_embedded_artifact_version(unit),
    };
    let Some(version) = version else {
        return VersionMatch::Unknown;
    };
    let mut outcomes = Vec::new();
    for alternative in &constraint.alternatives {
        let evaluation = evaluate_version_constraint(alternative, version);
        if evaluation.outcome == VersionMatch::Compatible {
            return VersionMatch::Compatible;
        }
        outcomes.push(evaluation.outcome);
    }
    if outcomes.contains(&VersionMatch::Unknown) {
        return VersionMatch::Unknown;
    }
    let all_low = outcomes
        .iter()
        .all(|outcome| *outcome == VersionMatch::IncompatibleLow);
    let all_high = outcomes
        .iter()
        .all(|outcome| *outcome == VersionMatch::IncompatibleHigh);
    if all_low {
        VersionMatch::IncompatibleLow
    } else if all_high {
        VersionMatch::IncompatibleHigh
    } else {
        VersionMatch::Incompatible
    }
}

fn active_providers_for_target(
    catalog: &Catalog,
    active: &[bool],
    target_mod_id: &str,
) -> Vec<usize> {
    catalog
        .providers_for(target_mod_id)
        .into_iter()
        .filter(|index| active.get(*index).copied().unwrap_or(false))
        .collect()
}

fn ensure_solver_group(
    groups: &mut Vec<SolverGroup>,
    group_by_providers: &mut BTreeMap<Vec<usize>, usize>,
    providers: Vec<usize>,
) -> usize {
    if let Some(index) = group_by_providers.get(&providers) {
        return *index;
    }
    let index = groups.len();
    groups.push(SolverGroup {
        providers: providers.clone(),
        constraints: Vec::new(),
        targets: BTreeSet::new(),
        selected: None,
        unresolved_conflict: false,
    });
    group_by_providers.insert(providers, index);
    index
}

fn compare_provider_preference(
    left_index: usize,
    right_index: usize,
    group: &SolverGroup,
    units: &[Unit],
) -> Ordering {
    let left = &units[left_index];
    let right = &units[right_index];
    let left_top_level = left.embedded_path.is_none();
    let right_top_level = right.embedded_path.is_none();
    match right_top_level.cmp(&left_top_level) {
        Ordering::Equal => {}
        order => return order,
    }
    let left_real_id = group
        .targets
        .iter()
        .any(|target| left.mod_id.eq_ignore_ascii_case(target));
    let right_real_id = group
        .targets
        .iter()
        .any(|target| right.mod_id.eq_ignore_ascii_case(target));
    match right_real_id.cmp(&left_real_id) {
        Ordering::Equal => {}
        order => return order,
    }
    let scheme = group
        .constraints
        .iter()
        .flat_map(|constraint| constraint.alternatives.iter())
        .map(|constraint| constraint.scheme)
        .next()
        .unwrap_or({
            if matches!(left.loader, LoaderKind::Forge | LoaderKind::NeoForge) {
                VersionRangeScheme::Maven
            } else {
                VersionRangeScheme::Fabric
            }
        });
    let left_version = unit_mod_version(left);
    let right_version = unit_mod_version(right);
    if let (Some(left_version), Some(right_version)) = (left_version, right_version)
        && let Some(order) = compare_versions(scheme, left_version, right_version)
        && order != Ordering::Equal
    {
        return match order {
            Ordering::Greater => Ordering::Less,
            Ordering::Less => Ordering::Greater,
            Ordering::Equal => Ordering::Equal,
        };
    }
    left.key.cmp(&right.key)
}

fn choose_preferred_provider(
    candidates: &[usize],
    group: &SolverGroup,
    units: &[Unit],
) -> Option<usize> {
    candidates
        .iter()
        .copied()
        .min_by(|left, right| compare_provider_preference(*left, *right, group, units))
}

fn build_provider_resolution_plan(
    snapshot: &Snapshot,
    units: &[Unit],
    active: &[bool],
    catalog: &Catalog,
    environment: &ModRuntimeEnvironment,
) -> ProviderResolutionPlan {
    let mut plan = ProviderResolutionPlan::default();
    let mut group_by_providers: BTreeMap<Vec<usize>, usize> = BTreeMap::new();

    for (dependent_index, unit) in units.iter().enumerate() {
        if !active[dependent_index] {
            continue;
        }
        for (dependency_index, dependency) in unit.dependencies.iter().enumerate() {
            if !dependency.environment.supports(environment.side)
                || runtime_dependency_kind(&dependency.target_mod_id).is_some()
            {
                continue;
            }
            let target_key = dependency.target_mod_id.trim().to_ascii_lowercase();
            let providers = active_providers_for_target(catalog, active, &target_key);
            let group_index =
                ensure_solver_group(&mut plan.groups, &mut group_by_providers, providers);
            plan.target_groups
                .entry(target_key.clone())
                .or_insert(group_index);
            plan.groups[group_index].targets.insert(target_key);
            if is_global_hard_dependency(dependency) && !dependency.version.is_any() {
                plan.groups[group_index].constraints.push(SolverConstraint {
                    target_mod_id: dependency.target_mod_id.clone(),
                    version_kind: SolverVersionKind::ModVersion,
                    alternatives: vec![dependency.version.clone()],
                    origin: SolverConstraintOrigin::Dependency {
                        dependent_index,
                        dependency_index,
                    },
                });
            }
        }
    }

    type EmbeddedHostKey = (String, String, Option<(String, String)>);
    struct EmbeddedHostGroup {
        host_file: String,
        host_name: String,
        host_mod_id: String,
        target_mod_id: String,
        embedded_paths: BTreeSet<String>,
        coordinate: Option<(String, String)>,
        ranges: Vec<VersionConstraint>,
    }
    let mut embedded_hosts: BTreeMap<EmbeddedHostKey, EmbeddedHostGroup> = BTreeMap::new();
    for (index, unit) in units.iter().enumerate() {
        if !active[index] {
            continue;
        }
        let Some(range) = nonempty_trimmed(unit.embedded_version_range.as_deref()) else {
            continue;
        };
        let host_file = unit.actual_file(snapshot);
        let mod_key = unit.mod_id.to_ascii_lowercase();
        let coordinate = match (
            nonempty_trimmed(unit.maven_group.as_deref()),
            nonempty_trimmed(unit.maven_artifact.as_deref()),
        ) {
            (Some(group), Some(artifact)) => {
                Some((group.to_ascii_lowercase(), artifact.to_ascii_lowercase()))
            }
            _ => None,
        };
        let key = (
            host_file.to_ascii_lowercase(),
            mod_key.clone(),
            coordinate.clone(),
        );
        let outer_host = units.iter().find(|candidate| {
            candidate.file_index == unit.file_index && candidate.embedded_path.is_none()
        });
        let entry = embedded_hosts
            .entry(key)
            .or_insert_with(|| EmbeddedHostGroup {
                host_file,
                host_name: outer_host
                    .map(|host| host.name.clone())
                    .unwrap_or_else(|| unit.name.clone()),
                host_mod_id: outer_host
                    .map(|host| host.mod_id.clone())
                    .unwrap_or_else(|| unit.mod_id.clone()),
                target_mod_id: unit.mod_id.clone(),
                embedded_paths: BTreeSet::new(),
                coordinate,
                ranges: Vec::new(),
            });
        if let Some(path) = &unit.embedded_path {
            entry.embedded_paths.insert(path.clone());
        }
        if !entry
            .ranges
            .iter()
            .any(|existing| existing.raw.eq_ignore_ascii_case(range))
            && range != "*"
        {
            entry.ranges.push(VersionConstraint::from_raw(
                VersionRangeScheme::Maven,
                range,
            ));
        }
    }

    for host in embedded_hosts.into_values() {
        if host.ranges.is_empty() {
            continue;
        }
        let target_key = host.target_mod_id.trim().to_ascii_lowercase();
        let mut providers = active_providers_for_target(catalog, active, &target_key);
        if let Some((group, artifact)) = &host.coordinate {
            for (index, unit) in units.iter().enumerate() {
                if !active[index] {
                    continue;
                }
                let same_coordinate = nonempty_trimmed(unit.maven_group.as_deref())
                    .zip(nonempty_trimmed(unit.maven_artifact.as_deref()))
                    .is_some_and(|(candidate_group, candidate_artifact)| {
                        candidate_group.eq_ignore_ascii_case(group)
                            && candidate_artifact.eq_ignore_ascii_case(artifact)
                    });
                if same_coordinate {
                    providers.push(index);
                }
            }
        }
        providers.sort_unstable();
        providers.dedup();
        let group_index = ensure_solver_group(&mut plan.groups, &mut group_by_providers, providers);
        plan.target_groups
            .entry(target_key.clone())
            .or_insert(group_index);
        plan.groups[group_index].targets.insert(target_key);
        let origin = SolverConstraintOrigin::EmbeddedHost {
            host_file: host.host_file,
            host_name: host.host_name,
            host_mod_id: host.host_mod_id.clone(),
            embedded_paths: host.embedded_paths.into_iter().collect(),
            coordinate: host.coordinate,
        };
        plan.groups[group_index].constraints.push(SolverConstraint {
            target_mod_id: host.target_mod_id,
            version_kind: SolverVersionKind::EmbeddedArtifactVersion,
            alternatives: host.ranges,
            origin,
        });
    }

    for group in &mut plan.groups {
        if group.providers.is_empty() {
            continue;
        }
        let mut fully_compatible = Vec::new();
        let mut unverified = Vec::new();
        let mut has_unknown_evaluation = false;
        for provider_index in &group.providers {
            let unit = &units[*provider_index];
            let mut has_incompatible = false;
            let mut has_unknown = false;
            for constraint in &group.constraints {
                match evaluate_solver_constraint(constraint, unit) {
                    VersionMatch::Compatible => {}
                    VersionMatch::Unknown => {
                        has_unknown = true;
                        has_unknown_evaluation = true;
                    }
                    VersionMatch::Incompatible
                    | VersionMatch::IncompatibleLow
                    | VersionMatch::IncompatibleHigh => {
                        has_incompatible = true;
                    }
                }
            }
            if has_incompatible {
                continue;
            }
            if has_unknown {
                unverified.push(*provider_index);
            } else {
                fully_compatible.push(*provider_index);
            }
        }
        group.selected = choose_preferred_provider(&fully_compatible, group, units)
            .or_else(|| choose_preferred_provider(&unverified, group, units));
        group.unresolved_conflict =
            group.selected.is_none() && group.constraints.len() > 1 && !has_unknown_evaluation;
    }

    plan
}

fn collect_global_conflict_issues(
    snapshot: &Snapshot,
    units: &[Unit],
    plan: &ProviderResolutionPlan,
    issues: &mut Vec<ModCompatibilityIssue>,
) {
    for group in &plan.groups {
        if !group.unresolved_conflict {
            continue;
        }
        let target_mod_id = group
            .targets
            .iter()
            .next()
            .cloned()
            .or_else(|| {
                group
                    .constraints
                    .first()
                    .map(|constraint| constraint.target_mod_id.to_ascii_lowercase())
            })
            .unwrap_or_else(|| "unknown".to_string());
        let target_name = group
            .providers
            .first()
            .map(|index| units[*index].name.clone())
            .unwrap_or_else(|| target_mod_id.clone());
        let mut required_versions = Vec::new();
        let mut detail_parts = Vec::new();
        let mut affected_files = BTreeSet::new();
        for constraint in &group.constraints {
            let range_text = constraint
                .alternatives
                .iter()
                .map(VersionConstraint::display)
                .collect::<Vec<_>>()
                .join(" 或 ");
            if !required_versions.contains(&range_text) {
                required_versions.push(range_text.clone());
            }
            match &constraint.origin {
                SolverConstraintOrigin::Dependency {
                    dependent_index,
                    dependency_index,
                } => {
                    let dependent = &units[*dependent_index];
                    let dependency = &dependent.dependencies[*dependency_index];
                    let file = dependent.actual_file(snapshot);
                    affected_files.insert(file.clone());
                    detail_parts.push(format!(
                        "模组“{}”（{}，{}）要求“{}”版本 {}",
                        dependent.name,
                        dependent.mod_id,
                        dependent.version.as_deref().unwrap_or("未知版本"),
                        dependency.target_mod_id,
                        dependency.version.display()
                    ));
                }
                SolverConstraintOrigin::EmbeddedHost {
                    host_file,
                    host_name,
                    host_mod_id,
                    embedded_paths,
                    coordinate,
                } => {
                    affected_files.insert(host_file.clone());
                    let coordinate_text = coordinate
                        .as_ref()
                        .map(|(group, artifact)| format!("（{group}:{artifact}）"))
                        .unwrap_or_default();
                    let path_text = if embedded_paths.is_empty() {
                        String::new()
                    } else {
                        format!("，内嵌路径 {}", embedded_paths.join("、"))
                    };
                    detail_parts.push(format!(
                        "宿主“{}”（{}，{}）的嵌入式依赖{}要求版本 {}{}",
                        host_name, host_mod_id, host_file, coordinate_text, range_text, path_text
                    ));
                }
            }
        }
        let mut candidate_versions = Vec::new();
        let mut candidate_details = Vec::new();
        for provider_index in &group.providers {
            let unit = &units[*provider_index];
            let version = unit_mod_version(unit).unwrap_or("未知版本");
            let artifact_version = unit_embedded_artifact_version(unit);
            let version_text = match artifact_version {
                Some(artifact) if !artifact.eq_ignore_ascii_case(version) => {
                    format!("{version} / 内嵌版本 {artifact}")
                }
                _ => version.to_string(),
            };
            candidate_versions.push(version_text.clone());
            let file = unit.actual_file(snapshot);
            affected_files.insert(file.clone());
            let location = match unit.embedded_path.as_deref() {
                Some(path) => format!("{file}!/{path}"),
                None => file,
            };
            let coordinate = match (
                nonempty_trimmed(unit.maven_group.as_deref()),
                nonempty_trimmed(unit.maven_artifact.as_deref()),
            ) {
                (Some(group), Some(artifact)) => format!(" [{group}:{artifact}]"),
                _ => String::new(),
            };
            candidate_details.push(format!(
                "{}（{}，{}，{}）{}",
                unit.name, unit.mod_id, version_text, location, coordinate
            ));
        }
        let message = format!(
            "依赖“{}”无法同时满足所有已启用模组的约束：{}。可用候选：{}。请调整或替换相关模组版本。",
            target_mod_id,
            detail_parts.join("；"),
            candidate_details.join("；")
        );
        let mut issue = base_issue(
            ModCompatibilityIssueCode::EmbeddedDependencyConflict,
            ModIssueSeverity::Error,
            true,
            target_mod_id,
            target_name,
            (!candidate_versions.is_empty()).then(|| candidate_versions.join(", ")),
            message,
            ModSuggestedAction::ManualReview,
            "dependencySolver",
            affected_files.into_iter().collect::<Vec<_>>(),
        );
        issue.required_version =
            (!required_versions.is_empty()).then(|| required_versions.join("；"));
        issue.actual_version = issue.installed_version.clone();
        issues.push(issue);
    }
}

#[allow(clippy::too_many_arguments)]
fn base_issue(
    code: ModCompatibilityIssueCode,
    severity: ModIssueSeverity,
    blocking: bool,
    mod_id: impl Into<String>,
    mod_name: impl Into<String>,
    installed_version: Option<String>,
    message: impl Into<String>,
    suggested_action: ModSuggestedAction,
    source: impl Into<String>,
    affected_files: Vec<String>,
) -> ModCompatibilityIssue {
    let mut affected_files = affected_files;
    affected_files.sort();
    affected_files.dedup();
    ModCompatibilityIssue {
        code,
        severity,
        blocking,
        mod_id: mod_id.into(),
        mod_name: mod_name.into(),
        installed_version,
        related_mod_id: None,
        related_mod_name: None,
        required_version: None,
        actual_version: None,
        message: message.into(),
        suggested_action,
        source: source.into(),
        affected_files,
    }
}

#[allow(clippy::too_many_arguments)]
fn unit_issue(
    unit: &Unit,
    snapshot: &Snapshot,
    code: ModCompatibilityIssueCode,
    severity: ModIssueSeverity,
    blocking: bool,
    message: impl Into<String>,
    action: ModSuggestedAction,
    source: impl Into<String>,
) -> ModCompatibilityIssue {
    base_issue(
        code,
        severity,
        blocking,
        unit.mod_id.clone(),
        unit.name.clone(),
        unit.version.clone(),
        message,
        action,
        source,
        vec![unit.actual_file(snapshot)],
    )
}

pub fn analyze_instance_mods(
    game_root: &Path,
    environment: &ModRuntimeEnvironment,
    context: &ModCompatibilityContext,
) -> Result<ModCompatibilityReport> {
    let snapshot = load_instance_snapshot(game_root)?;
    Ok(analyze_snapshot(&snapshot, environment, context))
}

fn analyze_snapshot(
    snapshot: &Snapshot,
    environment: &ModRuntimeEnvironment,
    context: &ModCompatibilityContext,
) -> ModCompatibilityReport {
    let runtime_loader = runtime_loader_kind(environment);
    let units = collect_units(snapshot, runtime_loader);
    let compatibility = units
        .iter()
        .map(|unit| unit_runtime_compatibility(snapshot, unit, runtime_loader, environment.side))
        .collect::<Vec<_>>();
    let loader_compatible = compatibility
        .iter()
        .map(|(loader, _)| *loader)
        .collect::<Vec<_>>();
    let side_compatible = compatibility
        .iter()
        .map(|(_, side)| *side)
        .collect::<Vec<_>>();
    let active = units
        .iter()
        .enumerate()
        .map(|(index, unit)| unit.enabled && loader_compatible[index] && side_compatible[index])
        .collect::<Vec<_>>();
    let eligible = units
        .iter()
        .enumerate()
        .map(|(index, unit)| {
            loader_compatible[index]
                && side_compatible[index]
                && (unit.embedded_path.is_none() || unit.enabled)
        })
        .collect::<Vec<_>>();
    let catalog = Catalog::build(&units, &eligible);
    let provider_plan =
        build_provider_resolution_plan(snapshot, &units, &active, &catalog, environment);

    let mut issues = Vec::new();
    let mut missing_requests = Vec::new();
    let mut missing_request_keys = BTreeSet::new();
    let mut conflict_pairs = BTreeSet::new();

    collect_scanner_issues(snapshot, &mut issues);
    collect_metadata_and_loader_issues(
        snapshot,
        &units,
        runtime_loader,
        loader_compatible.as_slice(),
        &mut issues,
    );
    collect_side_issues(
        snapshot,
        &units,
        loader_compatible.as_slice(),
        side_compatible.as_slice(),
        environment,
        &mut issues,
    );
    collect_loader_version_issues(snapshot, runtime_loader, environment, &mut issues);
    collect_duplicate_issues(snapshot, &units, loader_compatible.as_slice(), &mut issues);
    collect_global_conflict_issues(snapshot, &units, &provider_plan, &mut issues);

    for (index, unit) in units.iter().enumerate() {
        if !active[index] {
            continue;
        }
        for dependency in unit
            .dependencies
            .iter()
            .filter(|dependency| dependency.environment.supports(environment.side))
        {
            if runtime_dependency_kind(&dependency.target_mod_id).is_none()
                && provider_plan.target_has_conflict(&dependency.target_mod_id)
                && dependency.kind != ModDependencyKind::Unknown
            {
                continue;
            }
            let selected_provider = provider_plan.selected_for_target(&dependency.target_mod_id);
            match dependency.kind {
                ModDependencyKind::Required
                | ModDependencyKind::Optional
                | ModDependencyKind::Recommended => {
                    let resolution = resolve_dependency(
                        dependency,
                        &units,
                        &active,
                        &catalog,
                        environment,
                        selected_provider,
                    );
                    collect_dependency_issue(
                        snapshot,
                        &units,
                        index,
                        dependency,
                        &resolution,
                        environment.side,
                        &mut issues,
                        &mut missing_requests,
                        &mut missing_request_keys,
                    );
                }
                ModDependencyKind::Embedded => {
                    let resolution = resolve_dependency(
                        dependency,
                        &units,
                        &active,
                        &catalog,
                        environment,
                        selected_provider,
                    );
                    if matches!(resolution.state, DependencyState::Missing)
                        && runtime_dependency_kind(&dependency.target_mod_id).is_none()
                    {
                        let mut issue = unit_issue(
                            unit,
                            snapshot,
                            ModCompatibilityIssueCode::MissingEmbeddedDependency,
                            ModIssueSeverity::Warning,
                            false,
                            format!(
                                "模组“{}”声明了嵌入式依赖“{}”，但归档中未识别到对应的嵌入式模组。",
                                unit.name, dependency.target_mod_id
                            ),
                            ModSuggestedAction::ManualReview,
                            &dependency.source,
                        );
                        issue.related_mod_id = Some(dependency.target_mod_id.clone());
                        issue.required_version = Some(dependency.version.display());
                        issues.push(issue);
                    }
                }
                ModDependencyKind::Incompatible | ModDependencyKind::Conflict => {
                    collect_conflict_issue(
                        snapshot,
                        &units,
                        &active,
                        &catalog,
                        index,
                        dependency,
                        environment,
                        selected_provider,
                        &mut issues,
                        &mut conflict_pairs,
                    );
                }
                ModDependencyKind::Unknown => {
                    let issue = unit_issue(
                        unit,
                        snapshot,
                        ModCompatibilityIssueCode::UnsupportedDependencyDeclaration,
                        ModIssueSeverity::Unknown,
                        false,
                        format!(
                            "模组“{}”对“{}”声明了无法识别的依赖类型，未将其误判为必需或冲突。",
                            unit.name, dependency.target_mod_id
                        ),
                        ModSuggestedAction::ManualReview,
                        &dependency.source,
                    );
                    issues.push(issue);
                }
            }
        }
    }

    collect_cycle_issues(
        snapshot,
        &units,
        &active,
        &catalog,
        &provider_plan,
        environment,
        &mut issues,
    );

    let hints = build_dependency_hints(snapshot, &units, &missing_requests, environment, context);
    let issues = normalize_issues(issues);
    let error_count = issues
        .iter()
        .filter(|issue| issue.severity == ModIssueSeverity::Error)
        .count();
    let warning_count = issues
        .iter()
        .filter(|issue| issue.severity == ModIssueSeverity::Warning)
        .count();
    let unknown_count = issues
        .iter()
        .filter(|issue| issue.severity == ModIssueSeverity::Unknown)
        .count();
    let enabled_mods = snapshot.files.iter().filter(|file| file.enabled).count();
    let total_mods = snapshot.files.len();
    ModCompatibilityReport {
        instance_id: environment.instance_id.clone(),
        minecraft_version: environment.minecraft_version.clone(),
        loader: environment.loader.clone(),
        side: environment.side,
        java_major: environment.java_major,
        total_mods,
        enabled_mods,
        disabled_mods: total_mods.saturating_sub(enabled_mods),
        error_count,
        warning_count,
        unknown_count,
        issues,
        dependency_hints: hints,
    }
}

fn collect_scanner_issues(snapshot: &Snapshot, issues: &mut Vec<ModCompatibilityIssue>) {
    if snapshot.notice.skipped_entries == 0
        && !snapshot.notice.truncated
        && snapshot.notice.warning_count == 0
    {
        return;
    }
    let details = if snapshot.notice.truncated {
        "模组条目数量超过安全扫描上限，部分文件未纳入分析。".to_string()
    } else if snapshot.notice.skipped_entries > 0 {
        format!(
            "有 {} 个模组条目因路径或文件类型不安全而被跳过。",
            snapshot.notice.skipped_entries
        )
    } else {
        format!(
            "扫描模组目录时出现 {} 条告警，部分文件信息可能不完整。",
            snapshot.notice.warning_count
        )
    };
    issues.push(base_issue(
        ModCompatibilityIssueCode::AnalysisIncomplete,
        ModIssueSeverity::Warning,
        false,
        "",
        "模组目录扫描",
        None,
        format!("{details}请检查模组目录后重新分析。"),
        ModSuggestedAction::ManualReview,
        "scanner",
        Vec::new(),
    ));
}

fn collect_metadata_and_loader_issues(
    snapshot: &Snapshot,
    _units: &[Unit],
    runtime_loader: Option<LoaderKind>,
    _loader_compatible: &[bool],
    issues: &mut Vec<ModCompatibilityIssue>,
) {
    for file in &snapshot.files {
        let has_manifests = !file.metadata.manifests.is_empty();
        let matching_loader = runtime_loader.is_some_and(|loader| {
            file.metadata
                .manifests
                .iter()
                .any(|manifest| loaders_are_compatible(manifest.loader, loader))
        });
        let (mod_id, mod_name, installed_version) = metadata_identity(file, runtime_loader);

        if !has_manifests {
            let detail = file
                .metadata
                .diagnostics
                .iter()
                .map(|diagnostic| diagnostic.message.as_str())
                .collect::<Vec<_>>()
                .join("；");
            let message = if detail.is_empty() {
                format!(
                    "无法识别模组文件“{}”的加载器元数据，请确认文件完整且包含受支持的 Fabric、Forge 或 NeoForge 元数据。",
                    file.relative_path
                )
            } else {
                format!(
                    "无法识别模组文件“{}”的加载器元数据：{detail}。请人工确认该文件是否完整。",
                    file.relative_path
                )
            };
            issues.push(base_issue(
                ModCompatibilityIssueCode::UnrecognizedMetadata,
                ModIssueSeverity::Unknown,
                false,
                mod_id,
                mod_name,
                installed_version,
                message,
                ModSuggestedAction::ManualReview,
                "archive",
                vec![file.relative_path.clone()],
            ));
            continue;
        }

        let has_matching_diagnostic = runtime_loader.is_some_and(|loader| {
            file.metadata.diagnostics.iter().any(|diagnostic| {
                metadata_loader_for_file(&diagnostic.metadata_file).is_some_and(
                    |diagnostic_loader| loaders_are_compatible(diagnostic_loader, loader),
                )
            })
        });
        if !matching_loader && !has_matching_diagnostic {
            if file.enabled {
                let supported = file
                    .metadata
                    .manifests
                    .iter()
                    .map(|manifest| loader_display(manifest.loader))
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect::<Vec<_>>()
                    .join("、");
                let actual = runtime_loader
                    .map(loader_display)
                    .unwrap_or("原版（无模组加载器）");
                let mut issue = base_issue(
                    ModCompatibilityIssueCode::IncompatibleLoader,
                    ModIssueSeverity::Error,
                    true,
                    mod_id,
                    mod_name.clone(),
                    installed_version,
                    format!(
                        "模组“{}”仅提供 {supported} 元数据，与当前实例的 {actual} 加载器不兼容。",
                        mod_name
                    ),
                    ModSuggestedAction::ChangeLoader,
                    file.metadata
                        .manifests
                        .first()
                        .map(|manifest| manifest.metadata_file.as_str())
                        .unwrap_or("archive"),
                    vec![file.relative_path.clone()],
                );
                issue.required_version = Some(supported);
                issue.actual_version = Some(actual.to_string());
                issues.push(issue);
            }
            continue;
        }

        for diagnostic in &file.metadata.diagnostics {
            if !diagnostic_relevant_to_runtime(file, diagnostic, runtime_loader) {
                continue;
            }
            if !file.enabled && diagnostic.code == MetadataDiagnosticCode::EmbeddedVersionConflict {
                // A disabled archive is never loaded, so its embedded
                // constraints cannot block this instance.
                let mut issue = base_issue(
                    ModCompatibilityIssueCode::EmbeddedDependencyConflict,
                    ModIssueSeverity::Unknown,
                    false,
                    mod_id.clone(),
                    mod_name.clone(),
                    installed_version.clone(),
                    format!(
                        "已禁用的模组文件“{}”包含嵌入式依赖约束问题：{}",
                        file.relative_path, diagnostic.message
                    ),
                    ModSuggestedAction::ManualReview,
                    &diagnostic.metadata_file,
                    vec![file.relative_path.clone()],
                );
                issue.source = diagnostic.metadata_file.clone();
                issues.push(issue);
                continue;
            }
            let (code, severity, blocking, action, message) = match diagnostic.code {
                MetadataDiagnosticCode::EmbeddedVersionConflict => (
                    ModCompatibilityIssueCode::EmbeddedDependencyConflict,
                    ModIssueSeverity::Error,
                    true,
                    ModSuggestedAction::ManualReview,
                    format!(
                        "模组“{}”的嵌入式依赖版本约束冲突：{}。",
                        mod_name, diagnostic.message
                    ),
                ),
                MetadataDiagnosticCode::EmbeddedVersionUnknown => (
                    ModCompatibilityIssueCode::UnknownVersionRequirement,
                    ModIssueSeverity::Unknown,
                    false,
                    ModSuggestedAction::ManualReview,
                    format!(
                        "无法可靠判断模组“{}”的嵌入式依赖版本：{}。",
                        mod_name, diagnostic.message
                    ),
                ),
                MetadataDiagnosticCode::UnsupportedDependencyType => (
                    ModCompatibilityIssueCode::UnsupportedDependencyDeclaration,
                    ModIssueSeverity::Unknown,
                    false,
                    ModSuggestedAction::ManualReview,
                    format!(
                        "模组“{}”包含无法识别的依赖声明：{}。",
                        mod_name, diagnostic.message
                    ),
                ),
                MetadataDiagnosticCode::UnsupportedQuiltDependencies => (
                    ModCompatibilityIssueCode::UnsupportedDependencyDeclaration,
                    ModIssueSeverity::Unknown,
                    false,
                    ModSuggestedAction::ManualReview,
                    format!(
                        "模组“{}”的 Quilt 依赖未完整分析：{}。",
                        mod_name, diagnostic.message
                    ),
                ),
                MetadataDiagnosticCode::MissingMetadata
                | MetadataDiagnosticCode::InvalidMetadata
                | MetadataDiagnosticCode::MissingEmbeddedJar
                | MetadataDiagnosticCode::InvalidEmbeddedJar => (
                    ModCompatibilityIssueCode::UnrecognizedMetadata,
                    ModIssueSeverity::Unknown,
                    false,
                    ModSuggestedAction::ManualReview,
                    format!(
                        "模组文件“{}”存在无法可靠识别的元数据：{}。",
                        file.relative_path, diagnostic.message
                    ),
                ),
            };
            issues.push(base_issue(
                code,
                severity,
                blocking,
                mod_id.clone(),
                mod_name.clone(),
                installed_version.clone(),
                message,
                action,
                &diagnostic.metadata_file,
                vec![file.relative_path.clone()],
            ));
        }
    }
}

fn collect_side_issues(
    snapshot: &Snapshot,
    units: &[Unit],
    loader_compatible: &[bool],
    side_compatible: &[bool],
    environment: &ModRuntimeEnvironment,
    issues: &mut Vec<ModCompatibilityIssue>,
) {
    for (index, unit) in units.iter().enumerate() {
        if !unit.enabled || !loader_compatible[index] || side_compatible[index] {
            continue;
        }
        let (code, message) = match (unit.environment, environment.side) {
            (ModEnvironment::Server, ModEnvironment::Client) => (
                ModCompatibilityIssueCode::ServerOnlyModOnClient,
                format!(
                    "模组“{}”是纯服务端模组，当前实例为客户端；它不会在客户端提供功能。",
                    unit.name
                ),
            ),
            (ModEnvironment::Client, ModEnvironment::Server) => (
                ModCompatibilityIssueCode::ClientOnlyModOnServer,
                format!(
                    "模组“{}”是纯客户端模组，当前实例为服务端；它不会在服务端提供功能。",
                    unit.name
                ),
            ),
            _ => continue,
        };
        issues.push(unit_issue(
            unit,
            snapshot,
            code,
            ModIssueSeverity::Warning,
            false,
            message,
            ModSuggestedAction::DisableMod,
            &unit.metadata_file,
        ));
    }
}

fn collect_loader_version_issues(
    snapshot: &Snapshot,
    runtime_loader: Option<LoaderKind>,
    environment: &ModRuntimeEnvironment,
    issues: &mut Vec<ModCompatibilityIssue>,
) {
    let Some(runtime_loader) = runtime_loader else {
        return;
    };
    for file in &snapshot.files {
        if !file.enabled {
            continue;
        }
        for manifest in &file.metadata.manifests {
            if runtime_loader == LoaderKind::Quilt
                && manifest.loader == LoaderKind::Fabric
                && file
                    .metadata
                    .manifests
                    .iter()
                    .any(|candidate| candidate.loader == LoaderKind::Quilt)
            {
                continue;
            }
            if !loaders_are_compatible(manifest.loader, runtime_loader) {
                continue;
            }
            if !manifest
                .mods
                .iter()
                .any(|metadata| metadata.environment.supports(environment.side))
            {
                continue;
            }
            let Some(requirement) = &manifest.loader_requirement else {
                continue;
            };
            let Some(metadata) = manifest.mods.first() else {
                continue;
            };
            let has_explicit_neoforge = manifest.mods.iter().any(|metadata| {
                metadata.dependencies.iter().any(|dependency| {
                    dependency.kind == ModDependencyKind::Required
                        && dependency
                            .target_mod_id
                            .eq_ignore_ascii_case(RUNTIME_NEOFORGE_ID)
                })
            });
            evaluate_loader_version_requirement(
                manifest.loader,
                &manifest.metadata_file,
                manifest.mod_loader.as_deref(),
                requirement,
                &metadata.mod_id,
                &metadata.name,
                metadata.version.as_deref(),
                has_explicit_neoforge,
                environment,
                &file.relative_path,
                issues,
            );
        }
        collect_embedded_loader_version_issues(
            &file.metadata.embedded_jars,
            "",
            file,
            runtime_loader,
            environment,
            issues,
        );
    }
}

fn collect_embedded_loader_version_issues(
    embedded_jars: &[crate::mod_dependencies::EmbeddedJar],
    prefix: &str,
    file: &SnapshotFile,
    runtime_loader: LoaderKind,
    environment: &ModRuntimeEnvironment,
    issues: &mut Vec<ModCompatibilityIssue>,
) {
    for embedded in embedded_jars {
        let embedded_path = match embedded.jar_path.as_deref() {
            Some(path) if prefix.is_empty() => path.to_string(),
            Some(path) => format!("{prefix}!/{path}"),
            None if !prefix.is_empty() => prefix.to_string(),
            None => "embedded".to_string(),
        };
        if !embedded_host_compatible(file, &embedded_path, Some(runtime_loader), environment.side) {
            continue;
        }
        for requirement in &embedded.loader_requirements {
            if !loaders_are_compatible(requirement.loader, runtime_loader) {
                continue;
            }
            if !embedded.mods.iter().any(|metadata| {
                metadata.mod_id.eq_ignore_ascii_case(&requirement.mod_id)
                    && metadata.environment.supports(environment.side)
            }) {
                continue;
            }
            let has_explicit_neoforge = embedded.mods.iter().any(|metadata| {
                metadata.mod_id.eq_ignore_ascii_case(&requirement.mod_id)
                    && metadata.dependencies.iter().any(|dependency| {
                        dependency.kind == ModDependencyKind::Required
                            && dependency
                                .target_mod_id
                                .eq_ignore_ascii_case(RUNTIME_NEOFORGE_ID)
                    })
            });
            evaluate_loader_version_requirement(
                requirement.loader,
                &requirement.metadata_file,
                requirement.mod_loader.as_deref(),
                &requirement.requirement,
                &requirement.mod_id,
                &requirement.mod_name,
                requirement.mod_version.as_deref(),
                has_explicit_neoforge,
                environment,
                &file.relative_path,
                issues,
            );
        }
        collect_embedded_loader_version_issues(
            &embedded.nested_jars,
            &embedded_path,
            file,
            runtime_loader,
            environment,
            issues,
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_loader_version_requirement(
    loader_kind: LoaderKind,
    metadata_file: &str,
    mod_loader: Option<&str>,
    requirement: &VersionConstraint,
    mod_id: &str,
    mod_name: &str,
    mod_version: Option<&str>,
    has_explicit_neoforge: bool,
    environment: &ModRuntimeEnvironment,
    file_path: &str,
    issues: &mut Vec<ModCompatibilityIssue>,
) {
    let Some(loader) = environment.loader.as_ref() else {
        return;
    };
    let language_supported = mod_loader.is_some_and(|value| {
        value.eq_ignore_ascii_case("javafml") || value.eq_ignore_ascii_case("lowcodefml")
    });
    let unknown_loader_requirement = |message: String| {
        base_issue(
            ModCompatibilityIssueCode::UnknownVersionRequirement,
            ModIssueSeverity::Unknown,
            false,
            mod_id,
            mod_name,
            mod_version.map(str::to_string),
            message,
            ModSuggestedAction::ManualReview,
            metadata_file,
            vec![file_path.to_string()],
        )
    };

    if !language_supported {
        issues.push(unknown_loader_requirement(format!(
            "模组“{}”使用了非 Java 语言加载器“{}”，无法按 Forge/NeoForge 的 javafml 主版本规则判断 loaderVersion“{}”。",
            mod_name,
            mod_loader.unwrap_or("未声明"),
            requirement.display()
        )));
        return;
    }
    if requirement.is_any() {
        return;
    }
    if loader_kind == LoaderKind::NeoForge {
        if !has_explicit_neoforge {
            issues.push(unknown_loader_requirement(format!(
                "模组“{}”的 loaderVersion=“{}”属于 FML 语言加载器版本，与 NeoForge {} 的发行版本编号不同；请结合显式 neoforge 依赖或人工确认。",
                mod_name,
                requirement.display(),
                loader.version
            )));
        }
        return;
    }
    if loader_kind != LoaderKind::Forge {
        return;
    }
    let Some(forge_major) =
        forge_language_major(&loader.version, environment.minecraft_version.as_deref())
    else {
        issues.push(unknown_loader_requirement(format!(
            "模组“{}”要求 Forge 语言加载器版本 {}，但无法从实际版本“{}”确定主版本。",
            mod_name,
            requirement.display(),
            loader.version
        )));
        return;
    };
    let evaluation = evaluate_version_constraint(requirement, &forge_major);
    match evaluation.outcome {
        VersionMatch::Compatible => {}
        VersionMatch::Incompatible
        | VersionMatch::IncompatibleLow
        | VersionMatch::IncompatibleHigh => {
            let mut issue = base_issue(
                ModCompatibilityIssueCode::IncompatibleLoaderVersion,
                ModIssueSeverity::Error,
                true,
                mod_id,
                mod_name,
                mod_version.map(str::to_string),
                format!(
                    "模组“{}”要求 Forge 语言加载器版本 {}，但当前加载器主版本为 {}。",
                    mod_name,
                    requirement.display(),
                    forge_major
                ),
                ModSuggestedAction::ChangeLoader,
                metadata_file,
                vec![file_path.to_string()],
            );
            issue.required_version = Some(requirement.display());
            issue.actual_version = Some(forge_major);
            issues.push(issue);
        }
        VersionMatch::Unknown => issues.push(unknown_loader_requirement(format!(
            "无法可靠判断模组“{}”的 Forge 语言加载器约束“{}”。",
            mod_name,
            requirement.display()
        ))),
    }
}

fn forge_language_major(loader_version: &str, minecraft_version: Option<&str>) -> Option<String> {
    let mut value = loader_version.trim();
    if let Some(minecraft_version) = minecraft_version {
        let prefix = format!("{minecraft_version}-");
        if value
            .to_ascii_lowercase()
            .starts_with(&prefix.to_ascii_lowercase())
        {
            value = &value[prefix.len()..];
        }
    }
    let major = value
        .split(['.', '-', '+'])
        .next()
        .unwrap_or_default()
        .trim();
    (!major.is_empty() && major.chars().all(|character| character.is_ascii_digit()))
        .then(|| major.to_string())
}

fn collect_duplicate_issues(
    snapshot: &Snapshot,
    units: &[Unit],
    loader_compatible: &[bool],
    issues: &mut Vec<ModCompatibilityIssue>,
) {
    // Changing the enabled flag renames the file. Even unrelated mod IDs
    // can occupy each other's destination, preventing that operation.
    let enabled: BTreeMap<_, _> = snapshot
        .files
        .iter()
        .filter(|f| f.enabled)
        .map(|f| (f.relative_path.to_lowercase(), f))
        .collect();
    for file in snapshot.files.iter().filter(|f| !f.enabled) {
        let Ok(target) = set_relative_path_enabled(&file.relative_path, true) else {
            continue;
        };
        if let Some(other) = enabled.get(&target.to_lowercase()) {
            issues.push(base_issue(
                ModCompatibilityIssueCode::ModConflict,
                ModIssueSeverity::Warning,
                false,
                file.fallback_mod_id.clone(),
                file.fallback_name.clone(),
                file.fallback_version.clone(),
                format!(
                    "启用 {} 时会与 {} 重名。请先备份并移走其中一份，再切换启用状态。",
                    file.relative_path, other.relative_path
                ),
                ModSuggestedAction::ManualReview,
                "fileName",
                vec![file.relative_path.clone(), other.relative_path.clone()],
            ));
        }
    }
    let mut groups: BTreeMap<String, BTreeMap<usize, Vec<usize>>> = BTreeMap::new();
    for (index, unit) in units.iter().enumerate() {
        if !loader_compatible[index] || unit.embedded_path.is_some() {
            continue;
        }
        groups
            .entry(unit.mod_id.to_ascii_lowercase())
            .or_default()
            .entry(unit.file_index)
            .or_default()
            .push(index);
    }
    for file_groups in groups.values() {
        if file_groups.len() < 2 {
            continue;
        }
        let unique = file_groups
            .values()
            .filter_map(|indexes| indexes.first().copied())
            .collect::<Vec<_>>();
        let first = &units[unique[0]];
        let enabled_count = unique.iter().filter(|index| units[**index].enabled).count();
        let mut versions = unique
            .iter()
            .filter_map(|index| units[*index].version.clone())
            .collect::<Vec<_>>();
        versions.sort();
        versions.dedup();
        let distinct_versions = versions.len() > 1;
        let blocking = enabled_count >= 2;
        let severity = if blocking {
            ModIssueSeverity::Error
        } else {
            ModIssueSeverity::Warning
        };
        let version_text = if versions.is_empty() {
            "未知版本".to_string()
        } else {
            versions.join("、")
        };
        let message = if distinct_versions {
            if blocking {
                format!(
                    "检测到同一 Mod“{}”启用了多个不同版本：{version_text}；加载器会因重复 Mod ID 拒绝加载。",
                    first.mod_id
                )
            } else {
                format!(
                    "检测到同一 Mod“{}”在目录中存在多个不同版本：{version_text}；请清理未使用的版本。",
                    first.mod_id
                )
            }
        } else if blocking {
            format!(
                "检测到 Mod“{}”被重复启用（版本 {version_text}），加载器会因重复 Mod ID 拒绝加载。",
                first.mod_id
            )
        } else {
            format!(
                "检测到 Mod“{}”存在重复文件（版本 {version_text}），其中一个处于禁用状态。",
                first.mod_id
            )
        };
        let affected_files = unique
            .iter()
            .map(|index| units[*index].actual_file(snapshot))
            .collect::<Vec<_>>();
        let mut issue = base_issue(
            ModCompatibilityIssueCode::DuplicateMod,
            severity,
            blocking,
            first.mod_id.clone(),
            first.name.clone(),
            (!versions.is_empty()).then(|| versions.join(", ")),
            message,
            ModSuggestedAction::RemoveDuplicate,
            "modIds",
            affected_files,
        );
        issue.actual_version = (!versions.is_empty()).then(|| versions.join(", "));
        issues.push(issue);
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_dependency_issue(
    snapshot: &Snapshot,
    units: &[Unit],
    dependent_index: usize,
    dependency: &ModDependency,
    resolution: &DependencyResolution,
    _runtime_side: ModEnvironment,
    issues: &mut Vec<ModCompatibilityIssue>,
    missing_requests: &mut Vec<MissingRequest>,
    missing_request_keys: &mut BTreeSet<String>,
) {
    let dependent = &units[dependent_index];
    let is_required = dependency.kind == ModDependencyKind::Required;
    let optional_mismatch_blocking = dependency.kind == ModDependencyKind::Optional
        && dependency.version.scheme == VersionRangeScheme::Maven;
    let required_version = dependency.version.display();

    match &resolution.state {
        DependencyState::Satisfied { .. } => {}
        DependencyState::Missing => {
            let (code, severity, blocking, action) = match dependency.kind {
                ModDependencyKind::Required => (
                    ModCompatibilityIssueCode::MissingRequiredDependency,
                    ModIssueSeverity::Error,
                    true,
                    ModSuggestedAction::InstallDependency,
                ),
                ModDependencyKind::Recommended => (
                    ModCompatibilityIssueCode::MissingRecommendedDependency,
                    ModIssueSeverity::Warning,
                    false,
                    ModSuggestedAction::InstallDependency,
                ),
                _ => (
                    ModCompatibilityIssueCode::MissingOptionalDependency,
                    ModIssueSeverity::Info,
                    false,
                    ModSuggestedAction::InstallDependency,
                ),
            };
            let mut issue = unit_issue(
                dependent,
                snapshot,
                code,
                severity,
                blocking,
                match dependency.kind {
                    ModDependencyKind::Required => format!(
                        "模组“{}”缺少必需前置“{}”（要求版本 {}）。",
                        dependent.name, dependency.target_mod_id, required_version
                    ),
                    ModDependencyKind::Recommended => format!(
                        "模组“{}”推荐安装前置“{}”（建议版本 {}），当前未安装；这不会阻断启动。",
                        dependent.name, dependency.target_mod_id, required_version
                    ),
                    _ => format!(
                        "模组“{}”的可选前置“{}”（建议版本 {}）当前未安装；这不会阻断启动。",
                        dependent.name, dependency.target_mod_id, required_version
                    ),
                },
                action,
                &dependency.source,
            );
            issue.related_mod_id = Some(dependency.target_mod_id.clone());
            issue.required_version = Some(required_version.clone());
            issues.push(issue);
            if is_required {
                let key = format!(
                    "{}|{}|{}",
                    dependent.key,
                    dependency.target_mod_id.to_ascii_lowercase(),
                    required_version
                );
                if missing_request_keys.insert(key) {
                    missing_requests.push(MissingRequest {
                        provider_index: dependent_index,
                        target_mod_id: dependency.target_mod_id.clone(),
                        required_version: required_version.clone(),
                    });
                }
            }
        }
        DependencyState::Disabled {
            provider,
            actual_version,
        } => {
            let provider_unit = &units[*provider];
            let (severity, blocking) = match dependency.kind {
                ModDependencyKind::Required => (ModIssueSeverity::Error, true),
                ModDependencyKind::Recommended => (ModIssueSeverity::Warning, false),
                _ => (ModIssueSeverity::Info, false),
            };
            let mut issue = unit_issue(
                dependent,
                snapshot,
                if is_required {
                    ModCompatibilityIssueCode::DisabledRequiredDependency
                } else {
                    ModCompatibilityIssueCode::DisabledDependency
                },
                severity,
                blocking,
                if is_required {
                    format!(
                        "模组“{}”依赖的前置“{}”（由模组“{}”提供，要求版本 {}）已安装但处于禁用状态。",
                        dependent.name,
                        dependency.target_mod_id,
                        provider_unit.name,
                        required_version
                    )
                } else {
                    format!(
                        "模组“{}”的前置“{}”（由模组“{}”提供）已安装但被禁用。",
                        dependent.name, dependency.target_mod_id, provider_unit.name
                    )
                },
                ModSuggestedAction::EnableDependency,
                &dependency.source,
            );
            issue.related_mod_id = Some(dependency.target_mod_id.clone());
            issue.related_mod_name = Some(provider_unit.name.clone());
            issue.required_version = Some(required_version.clone());
            issue.actual_version = actual_version.clone();
            issue
                .affected_files
                .push(provider_unit.actual_file(snapshot));
            issues.push(issue);
        }
        DependencyState::Incompatible {
            provider,
            actual_version,
            outcome,
            reason,
            runtime_unavailable,
        } => {
            let actual_text = actual_version.clone().unwrap_or_else(|| "未知".to_string());
            let blocking = is_required || optional_mismatch_blocking;
            let severity = if blocking {
                ModIssueSeverity::Error
            } else if dependency.kind == ModDependencyKind::Recommended {
                ModIssueSeverity::Warning
            } else {
                ModIssueSeverity::Info
            };
            let target_kind = runtime_dependency_kind(&dependency.target_mod_id);
            let (code, action, label) = match target_kind {
                Some(RuntimeDependencyKind::Minecraft) => (
                    ModCompatibilityIssueCode::IncompatibleMinecraftVersion,
                    ModSuggestedAction::ManualReview,
                    "Minecraft",
                ),
                Some(RuntimeDependencyKind::Java) => (
                    ModCompatibilityIssueCode::IncompatibleJavaVersion,
                    ModSuggestedAction::ManualReview,
                    "Java",
                ),
                Some(_) => (
                    ModCompatibilityIssueCode::IncompatibleLoaderVersion,
                    ModSuggestedAction::ChangeLoader,
                    dependency.target_mod_id.as_str(),
                ),
                None => (
                    ModCompatibilityIssueCode::IncompatibleDependencyVersion,
                    match outcome {
                        VersionMatch::IncompatibleLow => ModSuggestedAction::UpdateDependency,
                        VersionMatch::IncompatibleHigh => ModSuggestedAction::DowngradeDependency,
                        _ => ModSuggestedAction::ManualReview,
                    },
                    dependency.target_mod_id.as_str(),
                ),
            };
            let provider_unit = provider.map(|index| &units[index]);
            let direction = match outcome {
                VersionMatch::IncompatibleLow => "低于要求的最低版本",
                VersionMatch::IncompatibleHigh => "高于允许的最高版本",
                _ => "不满足所要求的版本范围",
            };
            let mut message = if *runtime_unavailable {
                format!(
                    "模组“{}”要求运行环境提供 {label}（版本 {}），但当前实例不满足该加载器环境。",
                    dependent.name, required_version
                )
            } else if let Some(provider_unit) = provider_unit {
                if provider_unit
                    .mod_id
                    .eq_ignore_ascii_case(&dependency.target_mod_id)
                {
                    format!(
                        "模组“{}”要求前置“{}”版本为 {}，但已安装版本 {} {direction}。",
                        dependent.name, dependency.target_mod_id, required_version, actual_text
                    )
                } else {
                    format!(
                        "模组“{}”要求前置“{}”版本为 {}（由“{}”提供），但提供者版本 {} {direction}。",
                        dependent.name,
                        dependency.target_mod_id,
                        required_version,
                        provider_unit.name,
                        actual_text
                    )
                }
            } else {
                format!(
                    "模组“{}”要求 {label} 版本为 {}，但当前版本 {} {direction}。",
                    dependent.name, required_version, actual_text
                )
            };
            if let Some(reason) = reason
                && !reason.trim().is_empty()
            {
                message.push_str(&format!("（{reason}）"));
            }
            let mut issue = unit_issue(
                dependent,
                snapshot,
                code,
                severity,
                blocking,
                message,
                action,
                &dependency.source,
            );
            issue.related_mod_id = Some(dependency.target_mod_id.clone());
            issue.related_mod_name = provider_unit.map(|unit| unit.name.clone()).or_else(|| {
                target_kind.map(|kind| match kind {
                    RuntimeDependencyKind::Minecraft => "Minecraft".to_string(),
                    RuntimeDependencyKind::Java => "Java".to_string(),
                    RuntimeDependencyKind::FabricLoader => "Fabric Loader".to_string(),
                    RuntimeDependencyKind::QuiltLoader => "Quilt Loader".to_string(),
                    RuntimeDependencyKind::Forge => "Forge".to_string(),
                    RuntimeDependencyKind::NeoForge => "NeoForge".to_string(),
                    RuntimeDependencyKind::FmlFamily => "FML".to_string(),
                })
            });
            issue.required_version = Some(required_version);
            issue.actual_version = actual_version.clone();
            if let Some(provider) = provider {
                issue
                    .affected_files
                    .push(units[*provider].actual_file(snapshot));
            }
            issues.push(issue);
        }
        DependencyState::Unknown {
            provider,
            actual_version,
            reason,
        } => {
            let provider_unit = provider.map(|index| &units[index]);
            let mut issue = unit_issue(
                dependent,
                snapshot,
                ModCompatibilityIssueCode::UnknownVersionRequirement,
                ModIssueSeverity::Unknown,
                false,
                format!(
                    "无法可靠判断模组“{}”对“{}”的版本约束“{}”是否满足（实际版本：{}）：{}。已按未知处理，不判定为必然冲突。",
                    dependent.name,
                    dependency.target_mod_id,
                    required_version,
                    actual_version.as_deref().unwrap_or("未知"),
                    reason
                ),
                ModSuggestedAction::ManualReview,
                &dependency.source,
            );
            issue.related_mod_id = Some(dependency.target_mod_id.clone());
            issue.related_mod_name = provider_unit.map(|unit| unit.name.clone());
            issue.required_version = Some(required_version);
            issue.actual_version = actual_version.clone();
            if let Some(provider) = provider {
                issue
                    .affected_files
                    .push(units[*provider].actual_file(snapshot));
            }
            issues.push(issue);
        }
    }
}

#[derive(Clone, Debug)]
struct MissingRequest {
    provider_index: usize,
    target_mod_id: String,
    required_version: String,
}

#[allow(clippy::too_many_arguments)]
fn collect_conflict_issue(
    snapshot: &Snapshot,
    units: &[Unit],
    active: &[bool],
    catalog: &Catalog,
    declaring_index: usize,
    dependency: &ModDependency,
    environment: &ModRuntimeEnvironment,
    selected_provider: Option<usize>,
    issues: &mut Vec<ModCompatibilityIssue>,
    conflict_pairs: &mut BTreeSet<String>,
) {
    let declaring = &units[declaring_index];
    let is_hard = dependency.kind == ModDependencyKind::Incompatible;
    let (severity, blocking, issue_code, action) = if is_hard {
        (
            ModIssueSeverity::Error,
            true,
            ModCompatibilityIssueCode::ExplicitIncompatible,
            ModSuggestedAction::DisableMod,
        )
    } else {
        (
            ModIssueSeverity::Warning,
            false,
            ModCompatibilityIssueCode::ModConflict,
            ModSuggestedAction::ManualReview,
        )
    };

    if let Some(kind) = runtime_dependency_kind(&dependency.target_mod_id) {
        let evaluation = evaluate_runtime_dependency(kind, &dependency.version, environment);
        match evaluation.outcome {
            VersionMatch::Compatible => {
                let mut issue = unit_issue(
                    declaring,
                    snapshot,
                    issue_code,
                    severity,
                    blocking,
                    if is_hard {
                        format!(
                            "模组“{}”明确声明与运行环境 {} 的版本 {} 不兼容。",
                            declaring.name,
                            dependency.target_mod_id,
                            dependency.version.display()
                        )
                    } else {
                        format!(
                            "模组“{}”声明与运行环境 {} 的版本 {} 存在冲突，请人工确认。",
                            declaring.name,
                            dependency.target_mod_id,
                            dependency.version.display()
                        )
                    },
                    action,
                    &dependency.source,
                );
                issue.related_mod_id = Some(dependency.target_mod_id.clone());
                issue.required_version = Some(dependency.version.display());
                issue.actual_version = evaluation.actual_version;
                issues.push(issue);
            }
            VersionMatch::Unknown => {
                let issue = unit_issue(
                    declaring,
                    snapshot,
                    ModCompatibilityIssueCode::UnknownVersionRequirement,
                    ModIssueSeverity::Unknown,
                    false,
                    format!(
                        "无法可靠判断模组“{}”对 {} 的冲突范围“{}”；已按未知处理。",
                        declaring.name,
                        dependency.target_mod_id,
                        dependency.version.display()
                    ),
                    ModSuggestedAction::ManualReview,
                    &dependency.source,
                );
                issues.push(issue);
            }
            _ => {}
        }
        return;
    }

    let providers = match selected_provider {
        Some(provider) => {
            let selected = &units[provider];
            let provides_target = selected
                .mod_id
                .eq_ignore_ascii_case(&dependency.target_mod_id)
                || selected
                    .provides
                    .iter()
                    .any(|provided| provided.eq_ignore_ascii_case(&dependency.target_mod_id));
            if provider != declaring_index
                && active.get(provider).copied().unwrap_or(false)
                && provides_target
            {
                vec![provider]
            } else {
                Vec::new()
            }
        }
        None => catalog
            .providers_for(&dependency.target_mod_id)
            .into_iter()
            .filter(|index| {
                active.get(*index).copied().unwrap_or(false) && *index != declaring_index
            })
            .collect::<Vec<_>>(),
    };
    if providers.is_empty() {
        return;
    }
    let mut matched = None;
    let mut unknown = None;
    for provider in providers {
        let Some(actual) = units[provider].version.as_deref() else {
            unknown = Some((provider, "目标模组未声明版本".to_string()));
            continue;
        };
        let evaluation = evaluate_version_constraint(&dependency.version, actual);
        match evaluation.outcome {
            VersionMatch::Compatible => {
                matched = Some(provider);
                break;
            }
            VersionMatch::Unknown => {
                unknown = Some((
                    provider,
                    evaluation
                        .reason
                        .unwrap_or_else(|| "冲突范围无法可靠判断".to_string()),
                ));
            }
            _ => {}
        }
    }
    if let Some(unknown) = unknown
        && matched.is_none()
    {
        let mut issue = unit_issue(
            declaring,
            snapshot,
            ModCompatibilityIssueCode::UnknownVersionRequirement,
            ModIssueSeverity::Unknown,
            false,
            format!(
                "无法可靠判断模组“{}”对“{}”声明的冲突范围“{}”（{}）；已按未知处理，未判定为冲突。",
                declaring.name,
                dependency.target_mod_id,
                dependency.version.display(),
                unknown.1
            ),
            ModSuggestedAction::ManualReview,
            &dependency.source,
        );
        issue.related_mod_id = Some(dependency.target_mod_id.clone());
        issue.related_mod_name = Some(units[unknown.0].name.clone());
        issue.required_version = Some(dependency.version.display());
        issue.actual_version = units[unknown.0].version.clone();
        issues.push(issue);
        return;
    }
    let Some(provider) = matched else {
        return;
    };
    let related = &units[provider];
    let pair_key = {
        let mut pair = [
            declaring.mod_id.to_ascii_lowercase(),
            related.mod_id.to_ascii_lowercase(),
        ];
        pair.sort();
        format!("{}|{}|{}", is_hard, pair[0], pair[1])
    };
    if !conflict_pairs.insert(pair_key) {
        return;
    }
    let mut issue = unit_issue(
        declaring,
        snapshot,
        issue_code,
        severity,
        blocking,
        if is_hard {
            format!(
                "模组“{}”明确声明与“{}”（版本 {}，当前 {}）不兼容；两者不能同时启用。",
                declaring.name,
                related.name,
                dependency.version.display(),
                related.version.as_deref().unwrap_or("未知")
            )
        } else {
            format!(
                "模组“{}”声明与“{}”（版本 {}，当前 {}）存在冲突，请人工确认；该声明本身不阻断加载。",
                declaring.name,
                related.name,
                dependency.version.display(),
                related.version.as_deref().unwrap_or("未知")
            )
        },
        action,
        &dependency.source,
    );
    issue.related_mod_id = Some(related.mod_id.clone());
    issue.related_mod_name = Some(related.name.clone());
    issue.required_version = Some(dependency.version.display());
    issue.actual_version = related.version.clone();
    issue.affected_files.push(related.actual_file(snapshot));
    issues.push(issue);
}

fn collect_cycle_issues(
    snapshot: &Snapshot,
    units: &[Unit],
    active: &[bool],
    catalog: &Catalog,
    provider_plan: &ProviderResolutionPlan,
    environment: &ModRuntimeEnvironment,
    issues: &mut Vec<ModCompatibilityIssue>,
) {
    let count = units.len();
    let mut adjacency = vec![Vec::<usize>::new(); count];
    for (dependent_index, unit) in units.iter().enumerate() {
        if !active[dependent_index] {
            continue;
        }
        for dependency in &unit.dependencies {
            if dependency.kind != ModDependencyKind::Required
                || !dependency.environment.supports(environment.side)
                || runtime_dependency_kind(&dependency.target_mod_id).is_some()
            {
                continue;
            }
            if provider_plan.target_has_conflict(&dependency.target_mod_id) {
                continue;
            }
            let providers = match provider_plan.selected_for_target(&dependency.target_mod_id) {
                Some(provider) => vec![provider],
                None => catalog.providers_for(&dependency.target_mod_id),
            };
            for provider in providers {
                if provider != dependent_index && active.get(provider).copied().unwrap_or(false) {
                    adjacency[dependent_index].push(provider);
                }
            }
        }
        adjacency[dependent_index].sort_unstable();
        adjacency[dependent_index].dedup();
    }

    let mut index = 0_usize;
    let mut indices = vec![None; count];
    let mut lowlinks = vec![0_usize; count];
    let mut stack = Vec::new();
    let mut on_stack = vec![false; count];
    let mut components = Vec::new();
    for node in 0..count {
        if active[node] && indices[node].is_none() {
            tarjan(
                node,
                &adjacency,
                &mut index,
                &mut indices,
                &mut lowlinks,
                &mut stack,
                &mut on_stack,
                &mut components,
            );
        }
    }

    let mut seen_components = BTreeSet::new();
    for mut component in components {
        if component.len() < 2 {
            continue;
        }
        component.sort_unstable();
        let signature = component
            .iter()
            .map(|index| units[*index].key.as_str())
            .collect::<Vec<_>>()
            .join("|");
        if !seen_components.insert(signature) {
            continue;
        }
        let cycle = find_cycle_path(&adjacency, &component).unwrap_or_else(|| component.clone());
        let cycle_units = cycle.iter().map(|index| &units[*index]).collect::<Vec<_>>();
        let path_text = cycle_units
            .iter()
            .chain(cycle_units.first())
            .map(|unit| format!("{}（{}）", unit.name, unit.mod_id))
            .collect::<Vec<_>>()
            .join(" → ");
        let first = cycle_units[0];
        let second = cycle_units.get(1).copied();
        let affected_files = cycle_units
            .iter()
            .map(|unit| unit.actual_file(snapshot))
            .collect::<Vec<_>>();
        let mut issue = base_issue(
            ModCompatibilityIssueCode::DependencyCycle,
            ModIssueSeverity::Warning,
            false,
            first.mod_id.clone(),
            first.name.clone(),
            first.version.clone(),
            format!(
                "检测到前置依赖环：{path_text}。普通必需依赖环不一定是加载阻断问题，请人工确认加载顺序。"
            ),
            ModSuggestedAction::ManualReview,
            "dependencyGraph",
            affected_files,
        );
        issue.related_mod_id = second.map(|unit| unit.mod_id.clone());
        issue.related_mod_name = second.map(|unit| unit.name.clone());
        issues.push(issue);
    }
}

#[allow(clippy::too_many_arguments)]
fn tarjan(
    node: usize,
    adjacency: &[Vec<usize>],
    next_index: &mut usize,
    indices: &mut [Option<usize>],
    lowlinks: &mut [usize],
    stack: &mut Vec<usize>,
    on_stack: &mut [bool],
    components: &mut Vec<Vec<usize>>,
) {
    let current_index = *next_index;
    *next_index += 1;
    indices[node] = Some(current_index);
    lowlinks[node] = current_index;
    stack.push(node);
    on_stack[node] = true;

    for &neighbor in &adjacency[node] {
        if indices[neighbor].is_none() {
            tarjan(
                neighbor, adjacency, next_index, indices, lowlinks, stack, on_stack, components,
            );
            lowlinks[node] = lowlinks[node].min(lowlinks[neighbor]);
        } else if on_stack[neighbor]
            && let Some(neighbor_index) = indices[neighbor]
        {
            lowlinks[node] = lowlinks[node].min(neighbor_index);
        }
    }

    if lowlinks[node] == current_index {
        let mut component = Vec::new();
        while let Some(member) = stack.pop() {
            on_stack[member] = false;
            component.push(member);
            if member == node {
                break;
            }
        }
        components.push(component);
    }
}

fn find_cycle_path(adjacency: &[Vec<usize>], component: &[usize]) -> Option<Vec<usize>> {
    let members = component.iter().copied().collect::<HashSet<_>>();
    let start = *component.first()?;
    let mut stack = vec![start];
    let mut in_path = HashSet::from([start]);
    let mut visited_edges = HashSet::new();
    find_cycle_dfs(
        start,
        start,
        adjacency,
        &members,
        &mut stack,
        &mut in_path,
        &mut visited_edges,
    )
}

fn find_cycle_dfs(
    start: usize,
    node: usize,
    adjacency: &[Vec<usize>],
    members: &HashSet<usize>,
    stack: &mut Vec<usize>,
    in_path: &mut HashSet<usize>,
    visited_edges: &mut HashSet<(usize, usize)>,
) -> Option<Vec<usize>> {
    for &neighbor in &adjacency[node] {
        if !members.contains(&neighbor) {
            continue;
        }
        if neighbor == start && stack.len() > 1 {
            return Some(stack.clone());
        }
        if !in_path.contains(&neighbor) && visited_edges.insert((node, neighbor)) {
            stack.push(neighbor);
            in_path.insert(neighbor);
            if let Some(cycle) = find_cycle_dfs(
                start,
                neighbor,
                adjacency,
                members,
                stack,
                in_path,
                visited_edges,
            ) {
                return Some(cycle);
            }
            in_path.remove(&neighbor);
            stack.pop();
        }
    }
    None
}

fn normalize_issues(mut issues: Vec<ModCompatibilityIssue>) -> Vec<ModCompatibilityIssue> {
    for issue in &mut issues {
        issue.affected_files.sort();
        issue.affected_files.dedup();
    }
    let mut seen = BTreeSet::new();
    issues.retain(|issue| seen.insert(full_issue_fingerprint(issue)));
    issues.sort_by(|left, right| {
        severity_rank(left.severity)
            .cmp(&severity_rank(right.severity))
            .then_with(|| right.blocking.cmp(&left.blocking))
            .then_with(|| issue_code_rank(left.code).cmp(&issue_code_rank(right.code)))
            .then_with(|| {
                left.mod_id
                    .to_ascii_lowercase()
                    .cmp(&right.mod_id.to_ascii_lowercase())
            })
            .then_with(|| {
                left.related_mod_id
                    .as_deref()
                    .unwrap_or_default()
                    .to_ascii_lowercase()
                    .cmp(
                        &right
                            .related_mod_id
                            .as_deref()
                            .unwrap_or_default()
                            .to_ascii_lowercase(),
                    )
            })
            .then_with(|| left.source.cmp(&right.source))
            .then_with(|| left.message.cmp(&right.message))
    });
    issues
}

fn severity_rank(severity: ModIssueSeverity) -> u8 {
    match severity {
        ModIssueSeverity::Error => 0,
        ModIssueSeverity::Warning => 1,
        ModIssueSeverity::Unknown => 2,
        ModIssueSeverity::Info => 3,
    }
}

fn issue_code_rank(code: ModCompatibilityIssueCode) -> u8 {
    match code {
        ModCompatibilityIssueCode::MissingRequiredDependency => 0,
        ModCompatibilityIssueCode::DisabledRequiredDependency => 1,
        ModCompatibilityIssueCode::IncompatibleDependencyVersion => 2,
        ModCompatibilityIssueCode::ExplicitIncompatible => 3,
        ModCompatibilityIssueCode::IncompatibleMinecraftVersion => 4,
        ModCompatibilityIssueCode::IncompatibleLoader => 5,
        ModCompatibilityIssueCode::IncompatibleLoaderVersion => 6,
        ModCompatibilityIssueCode::IncompatibleJavaVersion => 7,
        ModCompatibilityIssueCode::DuplicateMod => 8,
        ModCompatibilityIssueCode::EmbeddedDependencyConflict => 9,
        ModCompatibilityIssueCode::DependencyCycle => 10,
        ModCompatibilityIssueCode::ModConflict => 11,
        ModCompatibilityIssueCode::ServerOnlyModOnClient => 12,
        ModCompatibilityIssueCode::ClientOnlyModOnServer => 13,
        ModCompatibilityIssueCode::MissingRecommendedDependency => 14,
        ModCompatibilityIssueCode::MissingEmbeddedDependency => 15,
        ModCompatibilityIssueCode::UnrecognizedMetadata => 16,
        ModCompatibilityIssueCode::UnsupportedDependencyDeclaration => 17,
        ModCompatibilityIssueCode::UnknownVersionRequirement => 18,
        ModCompatibilityIssueCode::MissingOptionalDependency => 19,
        ModCompatibilityIssueCode::DisabledDependency => 20,
        ModCompatibilityIssueCode::AnalysisIncomplete => 21,
    }
}

fn full_issue_fingerprint(issue: &ModCompatibilityIssue) -> String {
    format!(
        "{:?}|{:?}|{}|{}|{}|{}|{}|{}|{}",
        issue.code,
        issue.severity,
        issue.blocking,
        issue.mod_id.to_ascii_lowercase(),
        issue
            .related_mod_id
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase(),
        issue.required_version.as_deref().unwrap_or_default(),
        issue.actual_version.as_deref().unwrap_or_default(),
        issue.source,
        issue.affected_files.join(",")
    )
}

fn issue_diff_fingerprint(issue: &ModCompatibilityIssue) -> String {
    format!(
        "{:?}|{:?}|{}|{}|{}|{}|{}",
        issue.code,
        issue.severity,
        issue.blocking,
        issue.mod_id.to_ascii_lowercase(),
        issue
            .related_mod_id
            .as_deref()
            .unwrap_or_default()
            .to_ascii_lowercase(),
        issue.required_version.as_deref().unwrap_or_default(),
        issue.source
    )
}

#[derive(Clone, Debug)]
struct CollectedMapping {
    project_id: String,
    version_id: Option<String>,
}

fn collect_project_mappings(
    snapshot: &Snapshot,
    context: &ModCompatibilityContext,
) -> HashMap<String, Vec<CollectedMapping>> {
    let mut mappings: HashMap<String, Vec<CollectedMapping>> = HashMap::new();
    for file in &snapshot.files {
        let ModSource::Modrinth {
            project_id,
            version_id,
        } = &file.source
        else {
            continue;
        };
        let project_id = project_id.trim();
        if project_id.is_empty() {
            continue;
        }
        let version_id = (!version_id.trim().is_empty()).then(|| version_id.trim().to_string());
        let mut mod_ids = Vec::new();
        for manifest in &file.metadata.manifests {
            for metadata in &manifest.mods {
                push_case_insensitive(&mut mod_ids, &metadata.mod_id);
            }
        }
        collect_embedded_metadata_ids(&file.metadata.embedded_jars, &mut mod_ids);
        for mod_id in mod_ids {
            add_collected_mapping(&mut mappings, &mod_id, project_id, version_id.clone());
        }
    }
    for mapping in &context.trusted_project_mappings {
        let mod_id = mapping.mod_id.trim();
        let project_id = mapping.project_id.trim();
        if mod_id.is_empty() || project_id.is_empty() {
            continue;
        }
        let version_id = mapping
            .version_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        add_collected_mapping(&mut mappings, mod_id, project_id, version_id);
    }
    mappings
}

fn collect_embedded_metadata_ids(
    embedded_jars: &[crate::mod_dependencies::EmbeddedJar],
    ids: &mut Vec<String>,
) {
    for embedded in embedded_jars {
        for metadata in &embedded.mods {
            push_case_insensitive(ids, &metadata.mod_id);
        }
        collect_embedded_metadata_ids(&embedded.nested_jars, ids);
    }
}

fn add_collected_mapping(
    mappings: &mut HashMap<String, Vec<CollectedMapping>>,
    mod_id: &str,
    project_id: &str,
    version_id: Option<String>,
) {
    let entry = mappings.entry(mod_id.to_ascii_lowercase()).or_default();
    if let Some(existing) = entry
        .iter_mut()
        .find(|mapping| mapping.project_id.eq_ignore_ascii_case(project_id))
    {
        if existing.version_id.is_none() && version_id.is_some() {
            existing.version_id = version_id;
        }
        return;
    }
    entry.push(CollectedMapping {
        project_id: project_id.to_string(),
        version_id,
    });
}

fn build_dependency_hints(
    snapshot: &Snapshot,
    units: &[Unit],
    missing_requests: &[MissingRequest],
    environment: &ModRuntimeEnvironment,
    context: &ModCompatibilityContext,
) -> Vec<ModrinthDependencyHint> {
    if missing_requests.is_empty() {
        return Vec::new();
    }
    let mappings = collect_project_mappings(snapshot, context);
    let mut hints = Vec::new();
    let mut seen = BTreeSet::new();
    for request in missing_requests {
        let provider = &units[request.provider_index];
        let target_mappings = mappings
            .get(&request.target_mod_id.to_ascii_lowercase())
            .cloned()
            .unwrap_or_default();
        let unique_projects = target_mappings
            .iter()
            .map(|mapping| mapping.project_id.to_ascii_lowercase())
            .collect::<BTreeSet<_>>();

        let mut confirmed_project = None;
        let mut confirmed_version = None;
        let mut hint_source = ModrinthHintSource::SearchSuggestion;
        let message = if unique_projects.len() == 1 {
            let project_id = target_mappings[0].project_id.clone();
            confirmed_project = Some(project_id.clone());
            hint_source = ModrinthHintSource::TrustedMapping;
            let versions = target_mappings
                .iter()
                .filter_map(|mapping| mapping.version_id.clone())
                .collect::<BTreeSet<_>>();
            if versions.len() == 1 {
                confirmed_version = versions.into_iter().next();
            }

            if let Some(official_dependency) =
                find_official_dependency(provider, &project_id, &mappings, context)
            {
                hint_source = ModrinthHintSource::OfficialDependency;
                confirmed_project = Some(official_dependency.project_id.clone());
                confirmed_version = official_dependency.version_id.clone().or(confirmed_version);
            }
            match hint_source {
                ModrinthHintSource::OfficialDependency => format!(
                    "已通过 Modrinth 官方依赖数据确认前置“{}”对应项目 {}。",
                    request.target_mod_id, project_id
                ),
                _ => format!(
                    "已通过可信项目映射确认前置“{}”对应 Modrinth 项目 {}。",
                    request.target_mod_id, project_id
                ),
            }
        } else if unique_projects.len() > 1 {
            format!(
                "前置“{}”存在多个互相冲突的可信 Modrinth 项目映射，无法唯一确定；请先人工确认搜索结果。",
                request.target_mod_id
            )
        } else {
            format!(
                "无法唯一确定前置“{}”对应的 Modrinth 项目；请根据搜索结果由用户确认，禁止自动下载不明确的项目。",
                request.target_mod_id
            )
        };

        let auto_install_allowed = confirmed_project.is_some();
        if !auto_install_allowed && hint_source != ModrinthHintSource::SearchSuggestion {
            hint_source = ModrinthHintSource::SearchSuggestion;
        }
        let hint_key = format!(
            "{}|{}|{}",
            request.target_mod_id.to_ascii_lowercase(),
            provider.mod_id.to_ascii_lowercase(),
            request.required_version
        );
        if !seen.insert(hint_key) {
            continue;
        }
        hints.push(ModrinthDependencyHint {
            target_mod_id: request.target_mod_id.clone(),
            requested_by_mod_id: provider.mod_id.clone(),
            required_version: Some(request.required_version.clone()),
            project_id: confirmed_project,
            version_id: confirmed_version,
            search_query: request.target_mod_id.clone(),
            game_version: environment.minecraft_version.clone(),
            loader: environment
                .loader
                .as_ref()
                .and_then(|loader| loader_slug(loader.kind))
                .map(str::to_string),
            auto_install_allowed,
            source: hint_source,
            message,
        });
    }
    hints.sort_by(|left, right| {
        left.target_mod_id
            .to_ascii_lowercase()
            .cmp(&right.target_mod_id.to_ascii_lowercase())
            .then_with(|| {
                left.requested_by_mod_id
                    .to_ascii_lowercase()
                    .cmp(&right.requested_by_mod_id.to_ascii_lowercase())
            })
            .then_with(|| left.required_version.cmp(&right.required_version))
    });
    hints
}

fn find_official_dependency(
    provider: &Unit,
    target_project_id: &str,
    mappings: &HashMap<String, Vec<CollectedMapping>>,
    context: &ModCompatibilityContext,
) -> Option<ModrinthOfficialDependency> {
    let source_project = match &provider.source {
        ModSource::Modrinth { project_id, .. } => Some(project_id.as_str()),
        _ => None,
    };
    let source_version = match &provider.source {
        ModSource::Modrinth { version_id, .. } => {
            (!version_id.trim().is_empty()).then_some(version_id.as_str())
        }
        _ => None,
    };
    let mapped_versions = mappings
        .get(&provider.mod_id.to_ascii_lowercase())
        .into_iter()
        .flatten()
        .filter(|mapping| {
            source_project.is_none_or(|project| project.eq_ignore_ascii_case(&mapping.project_id))
        })
        .collect::<Vec<_>>();
    let mapped_projects = mapped_versions
        .iter()
        .map(|mapping| mapping.project_id.to_ascii_lowercase())
        .collect::<BTreeSet<_>>();
    let mapped_version_ids = mapped_versions
        .iter()
        .filter_map(|mapping| mapping.version_id.clone())
        .collect::<BTreeSet<_>>();
    if source_project.is_none() && mapped_projects.len() > 1 {
        return None;
    }

    for official in &context.official_metadata {
        if !official
            .provider_mod_id
            .eq_ignore_ascii_case(&provider.mod_id)
        {
            continue;
        }
        if let Some(project) = source_project
            && !project.eq_ignore_ascii_case(&official.project_id)
        {
            continue;
        }
        if source_project.is_none()
            && !mapped_projects.is_empty()
            && !mapped_projects.contains(&official.project_id.to_ascii_lowercase())
        {
            continue;
        }
        if source_version.is_none()
            && mapped_projects.len() == 1
            && !mapped_version_ids.is_empty()
            && !official.version_id.as_deref().is_some_and(|version| {
                mapped_version_ids
                    .iter()
                    .any(|mapped| mapped.eq_ignore_ascii_case(version))
            })
        {
            continue;
        }
        if let (Some(source_version), Some(official_version)) =
            (source_version, official.version_id.as_deref())
            && !source_version.eq_ignore_ascii_case(official_version)
        {
            continue;
        }
        if let Some(dependency) = official.dependencies.iter().find(|dependency| {
            dependency.dependency_type == ModrinthDependencyType::Required
                && dependency
                    .project_id
                    .eq_ignore_ascii_case(target_project_id)
        }) {
            return Some(dependency.clone());
        }
    }
    None
}

#[derive(Clone, Debug)]
struct ChangeTrace {
    operation: ModChangeKind,
    before_file: Option<SnapshotFile>,
    after_file: Option<SnapshotFile>,
}

pub fn preview_mod_changes(
    game_root: &Path,
    environment: &ModRuntimeEnvironment,
    operations: &[ModChangeOperation],
    context: &ModCompatibilityContext,
) -> Result<ModChangePreview> {
    let before_snapshot = load_instance_snapshot(game_root)?;
    let before_report = analyze_snapshot(&before_snapshot, environment, context);
    let (after_snapshot, changes, traces) = apply_operations(before_snapshot, operations)?;
    let after_report = analyze_snapshot(&after_snapshot, environment, context);

    let before_keys = before_report
        .issues
        .iter()
        .map(issue_diff_fingerprint)
        .collect::<HashSet<_>>();
    let after_keys = after_report
        .issues
        .iter()
        .map(issue_diff_fingerprint)
        .collect::<HashSet<_>>();
    let introduced_issues = after_report
        .issues
        .iter()
        .filter(|issue| !before_keys.contains(&issue_diff_fingerprint(issue)))
        .cloned()
        .collect::<Vec<_>>();
    let resolved_issues = before_report
        .issues
        .iter()
        .filter(|issue| !after_keys.contains(&issue_diff_fingerprint(issue)))
        .cloned()
        .collect::<Vec<_>>();
    let has_new_blocking_issues = introduced_issues.iter().any(|issue| issue.blocking);
    let affected_dependents = compute_affected_dependents(&traces, &after_snapshot, environment);

    Ok(ModChangePreview {
        instance_id: environment.instance_id.clone(),
        minecraft_version: environment.minecraft_version.clone(),
        loader: environment.loader.clone(),
        changes,
        before: before_report,
        after: after_report,
        introduced_issues,
        resolved_issues,
        affected_dependents,
        has_new_blocking_issues,
    })
}

fn apply_operations(
    mut snapshot: Snapshot,
    operations: &[ModChangeOperation],
) -> Result<(Snapshot, Vec<AppliedModChange>, Vec<ChangeTrace>)> {
    let mut changes = Vec::with_capacity(operations.len());
    let mut traces = Vec::with_capacity(operations.len());
    for operation in operations {
        match operation {
            ModChangeOperation::Add {
                source_path,
                destination,
                enabled,
                modrinth,
            } => {
                ensure_pending_source_exists(source_path)?;
                let raw_path = match destination {
                    Some(destination) => normalize_mod_relative_path(destination)?,
                    None => normalize_mod_relative_path(
                        source_path
                            .file_name()
                            .and_then(|name| name.to_str())
                            .context("待安装模组文件名不是有效 UTF-8")?,
                    )?,
                };
                let desired_enabled = enabled
                    .unwrap_or_else(|| !raw_path.to_ascii_lowercase().ends_with(".disabled"));
                let relative_path = set_relative_path_enabled(&raw_path, desired_enabled)?;
                if find_file_index(&snapshot, &relative_path).is_some() {
                    bail!("待新增的模组路径已经存在：{relative_path}");
                }
                let source = source_from_modrinth_ref(modrinth);
                let file = snapshot_file_from_pending(
                    source_path,
                    relative_path.clone(),
                    desired_enabled,
                    source,
                )?;
                let applied = applied_change_for_file(
                    ModChangeKind::Add,
                    &file,
                    None,
                    None,
                    Some(source_path.display().to_string()),
                );
                changes.push(applied);
                traces.push(ChangeTrace {
                    operation: ModChangeKind::Add,
                    before_file: None,
                    after_file: Some(file.clone()),
                });
                snapshot.files.push(file);
            }
            ModChangeOperation::Replace {
                relative_path,
                source_path,
                enabled,
                modrinth,
            }
            | ModChangeOperation::Upgrade {
                relative_path,
                source_path,
                enabled,
                modrinth,
            }
            | ModChangeOperation::Downgrade {
                relative_path,
                source_path,
                enabled,
                modrinth,
            } => {
                ensure_pending_source_exists(source_path)?;
                let target = normalize_mod_relative_path(relative_path)?;
                let Some(existing_index) = find_file_index(&snapshot, &target) else {
                    bail!("待替换的模组不存在：{target}");
                };
                let before_file = snapshot.files[existing_index].clone();
                let desired_enabled = enabled.unwrap_or(before_file.enabled);
                let new_relative_path =
                    set_relative_path_enabled(&before_file.relative_path, desired_enabled)?;
                if let Some(collision) = find_file_index(&snapshot, &new_relative_path)
                    && collision != existing_index
                {
                    bail!("替换后的模组路径与现有文件冲突：{new_relative_path}");
                }
                let source = source_from_modrinth_ref(modrinth);
                let new_file = snapshot_file_from_pending(
                    source_path,
                    new_relative_path,
                    desired_enabled,
                    source,
                )?;
                let applied = applied_change_for_file(
                    operation.kind(),
                    &new_file,
                    Some(&before_file),
                    Some(existing_index),
                    Some(source_path.display().to_string()),
                );
                changes.push(applied);
                traces.push(ChangeTrace {
                    operation: operation.kind(),
                    before_file: Some(before_file),
                    after_file: Some(new_file.clone()),
                });
                snapshot.files[existing_index] = new_file;
            }
            ModChangeOperation::Disable { relative_path } => {
                let target = normalize_mod_relative_path(relative_path)?;
                let Some(existing_index) = find_file_index(&snapshot, &target) else {
                    bail!("待禁用的模组不存在：{target}");
                };
                let before_file = snapshot.files[existing_index].clone();
                let new_relative_path =
                    set_relative_path_enabled(&before_file.relative_path, false)?;
                if let Some(collision) = find_file_index(&snapshot, &new_relative_path)
                    && collision != existing_index
                {
                    bail!("禁用模组时目标文件已存在：{new_relative_path}");
                }
                let mut after_file = before_file.clone();
                after_file.enabled = false;
                after_file.relative_path = new_relative_path.clone();
                let applied = applied_change_for_file(
                    ModChangeKind::Disable,
                    &after_file,
                    Some(&before_file),
                    Some(existing_index),
                    None,
                );
                changes.push(applied);
                traces.push(ChangeTrace {
                    operation: ModChangeKind::Disable,
                    before_file: Some(before_file),
                    after_file: Some(after_file.clone()),
                });
                snapshot.files[existing_index] = after_file;
            }
            ModChangeOperation::Delete { relative_path } => {
                let target = normalize_mod_relative_path(relative_path)?;
                let Some(existing_index) = find_file_index(&snapshot, &target) else {
                    bail!("待删除的模组不存在：{target}");
                };
                let before_file = snapshot.files.remove(existing_index);
                let applied = AppliedModChange {
                    kind: ModChangeKind::Delete,
                    relative_path: before_file.relative_path.clone(),
                    previous_relative_path: Some(before_file.relative_path.clone()),
                    source_path: None,
                    mod_id: primary_file_mod_id(&before_file),
                    mod_name: primary_file_mod_name(&before_file),
                    previous_version: primary_file_mod_version(&before_file),
                    resulting_version: None,
                };
                changes.push(applied);
                traces.push(ChangeTrace {
                    operation: ModChangeKind::Delete,
                    before_file: Some(before_file),
                    after_file: None,
                });
            }
        }
    }
    snapshot.files.sort_by(|left, right| {
        left.relative_path
            .to_ascii_lowercase()
            .cmp(&right.relative_path.to_ascii_lowercase())
            .then_with(|| left.relative_path.cmp(&right.relative_path))
    });
    Ok((snapshot, changes, traces))
}

fn ensure_pending_source_exists(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("无法读取待安装模组文件：{}", path.display()))?;
    if crate::paths::is_link_or_reparse(&metadata) {
        bail!("待安装模组不能是链接或重解析点：{}", path.display());
    }
    if !metadata.is_file() {
        bail!("待安装模组不是普通文件：{}", path.display());
    }
    Ok(())
}

fn normalize_mod_relative_path(raw: &str) -> Result<String> {
    let trimmed = raw.trim().replace('\\', "/");
    if trimmed.is_empty() {
        bail!("模组相对路径不能为空");
    }
    let normalized = if trimmed
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("mods/"))
    {
        format!("mods/{}", &trimmed[5..])
    } else {
        format!("mods/{}", trimmed.trim_start_matches('/'))
    };
    validate_relative_path(&normalized, "mod relative path", false)
        .map_err(|error| anyhow::anyhow!("模组相对路径不安全：{error}"))?;
    let file_part = normalized.strip_prefix("mods/").unwrap_or_default();
    if file_part.is_empty() || file_part.contains('/') || file_part == "." || file_part == ".." {
        bail!("模组路径必须位于 mods 目录根下：{normalized}");
    }
    let lower = file_part.to_ascii_lowercase();
    if !lower.ends_with(".jar")
        && !lower.ends_with(".jar.disabled")
        && !lower.ends_with(".disabled")
    {
        bail!("模组文件必须使用 .jar 或 .disabled 扩展名：{normalized}");
    }
    Ok(format!("mods/{file_part}"))
}

fn set_relative_path_enabled(relative_path: &str, enabled: bool) -> Result<String> {
    let normalized = normalize_mod_relative_path(relative_path)?;
    let file_name = normalized
        .strip_prefix("mods/")
        .expect("normalized mod path always has mods prefix");
    let lower = file_name.to_ascii_lowercase();
    let next_name = if enabled {
        if let Some(base) = lower.strip_suffix(".disabled") {
            let base = &file_name[..base.len()];
            if base.to_ascii_lowercase().ends_with(".jar") {
                base.to_string()
            } else {
                format!("{base}.jar")
            }
        } else if lower.ends_with(".jar") {
            file_name.to_string()
        } else {
            format!("{file_name}.jar")
        }
    } else if lower.ends_with(".disabled") {
        file_name.to_string()
    } else {
        format!("{file_name}.disabled")
    };
    normalize_mod_relative_path(&format!("mods/{next_name}"))
}

fn find_file_index(snapshot: &Snapshot, relative_path: &str) -> Option<usize> {
    snapshot
        .files
        .iter()
        .position(|file| file.relative_path.eq_ignore_ascii_case(relative_path))
}

fn source_from_modrinth_ref(reference: &Option<ModrinthModReference>) -> ModSource {
    match reference {
        Some(reference) if !reference.project_id.trim().is_empty() => ModSource::Modrinth {
            project_id: reference.project_id.trim().to_string(),
            version_id: reference
                .version_id
                .as_deref()
                .map(str::trim)
                .unwrap_or_default()
                .to_string(),
        },
        _ => ModSource::Player,
    }
}

fn primary_file_mod_id(file: &SnapshotFile) -> Option<String> {
    file.metadata
        .manifests
        .iter()
        .flat_map(|manifest| manifest.mods.iter())
        .map(|metadata| metadata.mod_id.clone())
        .next()
        .or_else(|| (!file.fallback_mod_id.is_empty()).then(|| file.fallback_mod_id.clone()))
}

fn primary_file_mod_name(file: &SnapshotFile) -> Option<String> {
    file.metadata
        .manifests
        .iter()
        .flat_map(|manifest| manifest.mods.iter())
        .map(|metadata| metadata.name.clone())
        .next()
        .or_else(|| (!file.fallback_name.is_empty()).then(|| file.fallback_name.clone()))
}

fn primary_file_mod_version(file: &SnapshotFile) -> Option<String> {
    file.metadata
        .manifests
        .iter()
        .flat_map(|manifest| manifest.mods.iter())
        .find_map(|metadata| metadata.version.clone())
        .or_else(|| file.fallback_version.clone())
}

fn applied_change_for_file(
    kind: ModChangeKind,
    resulting: &SnapshotFile,
    previous: Option<&SnapshotFile>,
    _replaced_index: Option<usize>,
    source_path: Option<String>,
) -> AppliedModChange {
    AppliedModChange {
        kind,
        relative_path: resulting.relative_path.clone(),
        previous_relative_path: previous.map(|file| file.relative_path.clone()),
        source_path,
        mod_id: primary_file_mod_id(resulting),
        mod_name: primary_file_mod_name(resulting),
        previous_version: previous.and_then(primary_file_mod_version),
        resulting_version: primary_file_mod_version(resulting),
    }
}

#[derive(Clone, Debug)]
struct RequirementObservation {
    key: String,
    dependent_key: String,
    dependent_mod_id: String,
    dependent_mod_name: String,
    dependent_file: String,
    target_mod_id: String,
    required_version: String,
    status: DependencyResolutionStatus,
    actual_version: Option<String>,
}

fn collect_requirement_observations(
    snapshot: &Snapshot,
    environment: &ModRuntimeEnvironment,
) -> Vec<RequirementObservation> {
    let runtime_loader = runtime_loader_kind(environment);
    let units = collect_units(snapshot, runtime_loader);
    let compatibility = units
        .iter()
        .map(|unit| unit_runtime_compatibility(snapshot, unit, runtime_loader, environment.side))
        .collect::<Vec<_>>();
    let loader_compatible = compatibility
        .iter()
        .map(|(loader, _)| *loader)
        .collect::<Vec<_>>();
    let side_compatible = compatibility
        .iter()
        .map(|(_, side)| *side)
        .collect::<Vec<_>>();
    let active = units
        .iter()
        .enumerate()
        .map(|(index, unit)| unit.enabled && loader_compatible[index] && side_compatible[index])
        .collect::<Vec<_>>();
    let eligible = units
        .iter()
        .enumerate()
        .map(|(index, unit)| {
            loader_compatible[index]
                && side_compatible[index]
                && (unit.embedded_path.is_none() || unit.enabled)
        })
        .collect::<Vec<_>>();
    let catalog = Catalog::build(&units, &eligible);
    let provider_plan =
        build_provider_resolution_plan(snapshot, &units, &active, &catalog, environment);
    let mut observations = Vec::new();
    for (unit_index, unit) in units.iter().enumerate() {
        if !active[unit_index] {
            continue;
        }
        for (dependency_index, dependency) in unit.dependencies.iter().enumerate() {
            if dependency.kind != ModDependencyKind::Required
                || !dependency.environment.supports(environment.side)
                || runtime_dependency_kind(&dependency.target_mod_id).is_some()
            {
                continue;
            }
            let selected_provider = provider_plan.selected_for_target(&dependency.target_mod_id);
            let resolution = if provider_plan.target_has_conflict(&dependency.target_mod_id) {
                DependencyResolution {
                    state: DependencyState::Unknown {
                        provider: None,
                        actual_version: None,
                        reason: "依赖约束不存在共同可用版本".to_string(),
                    },
                }
            } else {
                resolve_dependency(
                    dependency,
                    &units,
                    &active,
                    &catalog,
                    environment,
                    selected_provider,
                )
            };
            observations.push(RequirementObservation {
                key: format!(
                    "{}|{}|{}",
                    unit.key,
                    dependency_index,
                    dependency.target_mod_id.to_ascii_lowercase()
                ),
                dependent_key: unit.key.clone(),
                dependent_mod_id: unit.mod_id.clone(),
                dependent_mod_name: unit.name.clone(),
                dependent_file: unit.actual_file(snapshot),
                target_mod_id: dependency.target_mod_id.clone(),
                required_version: dependency.version.display(),
                status: resolution.status(),
                actual_version: resolution.actual_version().map(str::to_string),
            });
        }
    }
    observations
}

fn file_logical_mod_ids(
    file: &SnapshotFile,
    environment: &ModRuntimeEnvironment,
) -> BTreeSet<String> {
    let runtime_loader = runtime_loader_kind(environment);
    let mut ids = BTreeSet::new();
    let prefer_quilt_metadata = runtime_loader == Some(LoaderKind::Quilt)
        && file
            .metadata
            .manifests
            .iter()
            .any(|manifest| manifest.loader == LoaderKind::Quilt);
    for manifest in &file.metadata.manifests {
        if prefer_quilt_metadata && manifest.loader == LoaderKind::Fabric {
            continue;
        }
        if !runtime_loader.is_some_and(|loader| loaders_are_compatible(manifest.loader, loader)) {
            continue;
        }
        for metadata in &manifest.mods {
            if !metadata.environment.supports(environment.side) {
                continue;
            }
            ids.insert(metadata.mod_id.to_ascii_lowercase());
            for provided in &metadata.provides {
                ids.insert(provided.to_ascii_lowercase());
            }
        }
    }
    for embedded in &file.metadata.embedded_jars {
        collect_embedded_logical_ids(
            file,
            embedded,
            "",
            runtime_loader,
            environment.side,
            &mut ids,
        );
    }
    ids
}

fn collect_embedded_logical_ids(
    file: &SnapshotFile,
    embedded: &crate::mod_dependencies::EmbeddedJar,
    prefix: &str,
    runtime_loader: Option<LoaderKind>,
    runtime_side: ModEnvironment,
    ids: &mut BTreeSet<String>,
) {
    let path = match embedded.jar_path.as_deref() {
        Some(path) if prefix.is_empty() => path.to_string(),
        Some(path) => format!("{prefix}!/{path}"),
        None if !prefix.is_empty() => prefix.to_string(),
        None => "embedded".to_string(),
    };
    if !embedded_host_compatible(file, &path, runtime_loader, runtime_side) {
        return;
    }
    let prefer_quilt_metadata = runtime_loader == Some(LoaderKind::Quilt)
        && embedded
            .mods
            .iter()
            .any(|metadata| metadata.loader == LoaderKind::Quilt);
    for metadata in &embedded.mods {
        if prefer_quilt_metadata && metadata.loader == LoaderKind::Fabric {
            continue;
        }
        if runtime_loader.is_some_and(|loader| loaders_are_compatible(metadata.loader, loader))
            && metadata.environment.supports(runtime_side)
        {
            ids.insert(metadata.mod_id.to_ascii_lowercase());
            for provided in &metadata.provides {
                ids.insert(provided.to_ascii_lowercase());
            }
        }
    }
    for nested in &embedded.nested_jars {
        collect_embedded_logical_ids(file, nested, &path, runtime_loader, runtime_side, ids);
    }
}

fn file_identity_for_target(
    file: &SnapshotFile,
    target_mod_id: &str,
    environment: &ModRuntimeEnvironment,
) -> Option<(String, String, Option<String>)> {
    let runtime_loader = runtime_loader_kind(environment);
    let prefer_quilt_metadata = runtime_loader == Some(LoaderKind::Quilt)
        && file
            .metadata
            .manifests
            .iter()
            .any(|manifest| manifest.loader == LoaderKind::Quilt);
    for manifest in &file.metadata.manifests {
        if prefer_quilt_metadata && manifest.loader == LoaderKind::Fabric {
            continue;
        }
        if !runtime_loader.is_some_and(|loader| loaders_are_compatible(manifest.loader, loader)) {
            continue;
        }
        for metadata in &manifest.mods {
            let matches_actual = metadata.mod_id.eq_ignore_ascii_case(target_mod_id);
            let matches_provided = metadata
                .provides
                .iter()
                .any(|provided| provided.eq_ignore_ascii_case(target_mod_id));
            if matches_actual || matches_provided {
                return Some((
                    metadata.mod_id.clone(),
                    metadata.name.clone(),
                    metadata.version.clone(),
                ));
            }
        }
    }
    for embedded in &file.metadata.embedded_jars {
        if let Some(identity) =
            embedded_identity_for_target(file, embedded, "", target_mod_id, environment)
        {
            return Some(identity);
        }
    }
    None
}

fn embedded_identity_for_target(
    file: &SnapshotFile,
    embedded: &crate::mod_dependencies::EmbeddedJar,
    prefix: &str,
    target_mod_id: &str,
    environment: &ModRuntimeEnvironment,
) -> Option<(String, String, Option<String>)> {
    let runtime_loader = runtime_loader_kind(environment);
    let path = match embedded.jar_path.as_deref() {
        Some(path) if prefix.is_empty() => path.to_string(),
        Some(path) => format!("{prefix}!/{path}"),
        None if !prefix.is_empty() => prefix.to_string(),
        None => "embedded".to_string(),
    };
    if !embedded_host_compatible(file, &path, runtime_loader, environment.side) {
        return None;
    }
    let prefer_quilt_metadata = runtime_loader == Some(LoaderKind::Quilt)
        && embedded
            .mods
            .iter()
            .any(|metadata| metadata.loader == LoaderKind::Quilt);
    for metadata in &embedded.mods {
        if prefer_quilt_metadata && metadata.loader == LoaderKind::Fabric {
            continue;
        }
        if runtime_loader.is_some_and(|loader| loaders_are_compatible(metadata.loader, loader))
            && metadata.environment.supports(environment.side)
            && (metadata.mod_id.eq_ignore_ascii_case(target_mod_id)
                || metadata
                    .provides
                    .iter()
                    .any(|provided| provided.eq_ignore_ascii_case(target_mod_id)))
        {
            return Some((
                metadata.mod_id.clone(),
                metadata.name.clone(),
                metadata.version.clone(),
            ));
        }
    }
    for nested in &embedded.nested_jars {
        if let Some(identity) =
            embedded_identity_for_target(file, nested, &path, target_mod_id, environment)
        {
            return Some(identity);
        }
    }
    None
}

fn compute_affected_dependents(
    traces: &[ChangeTrace],
    after_snapshot: &Snapshot,
    environment: &ModRuntimeEnvironment,
) -> Vec<AffectedDependent> {
    if traces.is_empty() {
        return Vec::new();
    }
    let before_files = reconstruct_before_files(traces, after_snapshot);
    let before_snapshot = Snapshot {
        files: before_files,
        notice: ScannerNotice::default(),
    };
    let before_observations = collect_requirement_observations(&before_snapshot, environment);
    let after_observations = collect_requirement_observations(after_snapshot, environment);
    let before_by_key = before_observations
        .iter()
        .map(|observation| (observation.key.clone(), observation))
        .collect::<HashMap<_, _>>();
    let mut affected = Vec::new();
    let mut seen = BTreeSet::new();

    for (trace_index, trace) in traces.iter().enumerate() {
        let mut changed_ids = BTreeSet::new();
        if let Some(file) = &trace.before_file {
            changed_ids.extend(file_logical_mod_ids(file, environment));
        }
        if let Some(file) = &trace.after_file {
            changed_ids.extend(file_logical_mod_ids(file, environment));
        }
        if changed_ids.is_empty() {
            continue;
        }
        for observation in &after_observations {
            if !changed_ids.contains(&observation.target_mod_id.to_ascii_lowercase()) {
                continue;
            }
            if observation.status == DependencyResolutionStatus::Satisfied {
                continue;
            }
            let before = before_by_key.get(&observation.key).copied();
            let before_status = before
                .map(|item| item.status)
                .unwrap_or(DependencyResolutionStatus::Missing);
            let before_actual = before.and_then(|item| item.actual_version.as_deref());
            let versions_changed = before_actual != observation.actual_version.as_deref();
            let status_changed = before_status != observation.status;
            let removal_or_disable = matches!(
                trace.operation,
                ModChangeKind::Delete | ModChangeKind::Disable
            ) && before_status == DependencyResolutionStatus::Satisfied
                && observation.status != DependencyResolutionStatus::Satisfied;
            if !versions_changed && !status_changed && !removal_or_disable {
                continue;
            }
            let (changed_mod_id, changed_mod_name, previous_version, resulting_version) =
                change_identity_for_target(trace, &observation.target_mod_id, environment);
            let changed_file = trace
                .after_file
                .as_ref()
                .map(|file| file.relative_path.clone())
                .or_else(|| {
                    trace
                        .before_file
                        .as_ref()
                        .map(|file| file.relative_path.clone())
                })
                .unwrap_or_default();
            let reason = dependent_impact_message(
                observation,
                before_status,
                &changed_mod_name,
                previous_version.as_deref(),
                resulting_version.as_deref(),
            );
            let key = format!(
                "{}|{}|{}|{}",
                trace_index,
                observation.dependent_key,
                observation.target_mod_id.to_ascii_lowercase(),
                observation.required_version
            );
            if !seen.insert(key) {
                continue;
            }
            affected.push(AffectedDependent {
                changed_mod_id,
                changed_mod_name,
                changed_file,
                operation: trace.operation,
                dependent_mod_id: observation.dependent_mod_id.clone(),
                dependent_mod_name: observation.dependent_mod_name.clone(),
                dependent_file: observation.dependent_file.clone(),
                required_version: Some(observation.required_version.clone()),
                previous_version,
                resulting_version,
                before_status,
                after_status: observation.status,
                message: reason,
            });
        }
    }
    affected.sort_by(|left, right| {
        left.dependent_mod_id
            .to_ascii_lowercase()
            .cmp(&right.dependent_mod_id.to_ascii_lowercase())
            .then_with(|| {
                left.changed_mod_id
                    .to_ascii_lowercase()
                    .cmp(&right.changed_mod_id.to_ascii_lowercase())
            })
            .then_with(|| left.message.cmp(&right.message))
    });
    affected
}

fn reconstruct_before_files(
    traces: &[ChangeTrace],
    after_snapshot: &Snapshot,
) -> Vec<SnapshotFile> {
    let mut files = after_snapshot.files.clone();
    for trace in traces.iter().rev() {
        if let Some(after_file) = &trace.after_file {
            let after_path = after_file.relative_path.to_ascii_lowercase();
            if let Some(index) = files
                .iter()
                .position(|file| file.relative_path.to_ascii_lowercase() == after_path)
            {
                files.remove(index);
            }
        }
        if let Some(before_file) = &trace.before_file {
            files.push(before_file.clone());
        }
    }
    files.sort_by(|left, right| {
        left.relative_path
            .to_ascii_lowercase()
            .cmp(&right.relative_path.to_ascii_lowercase())
            .then_with(|| left.relative_path.cmp(&right.relative_path))
    });
    files
}

fn change_identity_for_target(
    trace: &ChangeTrace,
    target_mod_id: &str,
    environment: &ModRuntimeEnvironment,
) -> (String, String, Option<String>, Option<String>) {
    let previous = trace
        .before_file
        .as_ref()
        .and_then(|file| file_identity_for_target(file, target_mod_id, environment));
    let resulting = trace
        .after_file
        .as_ref()
        .and_then(|file| file_identity_for_target(file, target_mod_id, environment));
    let (mod_id, name) = resulting
        .as_ref()
        .or(previous.as_ref())
        .map(|(mod_id, name, _)| (mod_id.clone(), name.clone()))
        .unwrap_or_else(|| (target_mod_id.to_string(), target_mod_id.to_string()));
    (
        mod_id,
        name,
        previous.and_then(|(_, _, version)| version),
        resulting.and_then(|(_, _, version)| version),
    )
}

fn dependent_impact_message(
    observation: &RequirementObservation,
    before_status: DependencyResolutionStatus,
    changed_mod_name: &str,
    previous_version: Option<&str>,
    resulting_version: Option<&str>,
) -> String {
    let requirement = &observation.required_version;
    match observation.status {
        DependencyResolutionStatus::Satisfied => format!(
            "“{}”将发生变更（{} → {}），但模组“{}”的前置要求 {} 仍可满足。",
            changed_mod_name,
            previous_version.unwrap_or("未安装"),
            resulting_version.unwrap_or("未安装"),
            observation.dependent_mod_name,
            requirement
        ),
        DependencyResolutionStatus::Missing => format!(
            "变更后，模组“{}”依赖的前置“{}”（要求 {}）将缺失。",
            observation.dependent_mod_name, observation.target_mod_id, requirement
        ),
        DependencyResolutionStatus::Disabled => format!(
            "变更后，模组“{}”依赖的前置“{}”（要求 {}）将处于禁用状态。",
            observation.dependent_mod_name, observation.target_mod_id, requirement
        ),
        DependencyResolutionStatus::IncompatibleLow
        | DependencyResolutionStatus::IncompatibleHigh
        | DependencyResolutionStatus::Incompatible => format!(
            "模组“{}”要求前置“{}”版本为 {}，但“{}”由 {} 变为 {}，变更后不再满足该要求（变更前状态：{}）。",
            observation.dependent_mod_name,
            observation.target_mod_id,
            requirement,
            changed_mod_name,
            previous_version.unwrap_or("未安装"),
            resulting_version.unwrap_or("未安装"),
            dependency_status_label(before_status)
        ),
        DependencyResolutionStatus::Unknown => format!(
            "“{}”变更为 {} 后，无法可靠判断模组“{}”对前置“{}”的版本要求 {}；请人工确认。",
            changed_mod_name,
            resulting_version.unwrap_or("未安装"),
            observation.dependent_mod_name,
            observation.target_mod_id,
            requirement
        ),
    }
}

fn dependency_status_label(status: DependencyResolutionStatus) -> &'static str {
    match status {
        DependencyResolutionStatus::Satisfied => "满足",
        DependencyResolutionStatus::Missing => "缺失",
        DependencyResolutionStatus::Disabled => "已禁用",
        DependencyResolutionStatus::IncompatibleLow => "版本过低",
        DependencyResolutionStatus::IncompatibleHigh => "版本过高",
        DependencyResolutionStatus::Incompatible => "版本不匹配",
        DependencyResolutionStatus::Unknown => "未知",
    }
}
