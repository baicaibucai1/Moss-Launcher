//! Instance-local mod discovery and management.
//!
//! This module only reads metadata and regular files. It never extracts or
//! executes archive entries.

use crate::mod_cache::{ModAnalysisOutcome, ModCache};
use crate::mod_metadata::{ArchiveAnalysis, ArchiveMetadata};
use crate::ownership::{
    FileProtection, MANAGED_FILES_RELATIVE_PATH, ManagedFileRecord, ManagedFileStore,
};
use crate::paths::is_link_or_reparse;
use anyhow::{Context, Result, bail};
use mossbridge_protocol::validate_relative_path;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zip::ZipArchive;

pub const MODS_DIRECTORY: &str = "mods";
pub const MAX_MODS_ENTRIES: usize = 4096;
pub use crate::mod_icons::MAX_INLINE_ICON_CHARS;
pub use crate::mod_metadata::{MAX_ARCHIVE_ENTRIES, MAX_MOD_METADATA_BYTES};
pub const MAX_LOCAL_MOD_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_SCAN_MOD_BYTES: u64 = 2 * 1024 * 1024 * 1024;
pub const MAX_ICON_PATH_CHARS: usize = 512;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum ModSource {
    Player,
    Modrinth {
        project_id: String,
        version_id: String,
    },
    Pack {
        owner: String,
    },
    Server,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModOwnership {
    pub owner: String,
    pub record_source: String,
    pub expected_sha256: String,
    pub applied_sha256: String,
    pub modified: bool,
    pub protection: FileProtection,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledMod {
    pub file_name: String,
    pub relative_path: String,
    pub enabled: bool,
    pub size: u64,
    pub sha256: String,
    pub name: String,
    pub version: String,
    pub mod_id: String,
    pub authors: Vec<String>,
    pub description: String,
    pub loaders: Vec<String>,
    pub mod_ids: Vec<String>,
    pub minecraft_versions: Vec<String>,
    pub icon: Option<String>,
    pub icon_cache_key: Option<String>,
    pub source: ModSource,
    pub owner: Option<String>,
    pub managed: bool,
    pub modified: bool,
    pub ownership: Option<ModOwnership>,
    pub environment: Option<String>,
    pub minecraft_dependency: Option<String>,
    pub loader_dependency: Option<String>,
    pub parse_error: Option<String>,
    pub warning: Option<String>,
}

impl InstalledMod {
    pub fn primary_loader(&self) -> Option<&str> {
        self.loaders.first().map(String::as_str)
    }

    pub fn is_owned_by_pack_or_server(&self) -> bool {
        matches!(
            self.source,
            ModSource::Pack { .. } | ModSource::Server | ModSource::Unknown
        ) && self.managed
    }
}

/// Compatibility name for callers that model the visible entry as metadata.
pub type ModMetadata = InstalledMod;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModScanReport {
    pub mods_dir: PathBuf,
    pub mods: Vec<InstalledMod>,
    pub warnings: Vec<String>,
    pub skipped_entries: usize,
    pub truncated: bool,
    pub cache_hits: usize,
    pub cache_misses: usize,
}

impl ModScanReport {
    pub fn entries(&self) -> &[InstalledMod] {
        &self.mods
    }

    pub fn find(&self, relative_path: &str) -> Option<&InstalledMod> {
        self.mods
            .iter()
            .find(|item| item.relative_path.eq_ignore_ascii_case(relative_path))
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ModOperationErrorKind {
    InvalidPath,
    NotFound,
    Conflict,
    UnsafePath,
    TooLarge,
    Io,
}

#[derive(Debug)]
pub struct ModOperationError {
    pub kind: ModOperationErrorKind,
    pub message: String,
}

impl ModOperationError {
    fn new(kind: ModOperationErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ModOperationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ModOperationError {}

pub fn mod_operation_error_kind(error: &anyhow::Error) -> Option<ModOperationErrorKind> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<ModOperationError>()
            .map(|error| error.kind)
    })
}

fn operation_error<T>(kind: ModOperationErrorKind, message: impl Into<String>) -> Result<T> {
    Err(anyhow::Error::new(ModOperationError::new(kind, message)))
}

#[allow(dead_code)]
#[derive(Default)]
struct ParsedModMetadata {
    name: Option<String>,
    version: Option<String>,
    mod_id: Option<String>,
    authors: Vec<String>,
    description: String,
    loaders: Vec<String>,
    icon: Option<String>,
    environment: Option<String>,
    minecraft_dependency: Option<String>,
    loader_dependency: Option<String>,
}

#[allow(dead_code)]
struct ParsedArchiveMetadata {
    metadata: ParsedModMetadata,
    parse_error: Option<String>,
    warning: Option<String>,
}

enum ScanOwnership {
    Trusted(BTreeMap<String, ManagedFileRecord>),
    Corrupt,
}

#[allow(dead_code)]
#[derive(Clone, Copy)]
enum ManifestKind {
    Fabric,
    Quilt,
    Forge,
    NeoForge,
}

struct NormalizedModPath {
    within_mods: String,
}

/// Returns the conventional mods directory for a specific instance root.
pub fn mods_dir(game_root: &Path) -> PathBuf {
    game_root.join(MODS_DIRECTORY)
}

/// Counts visible mod archive entries without opening or hashing the archives.
/// Used by the instance list to show a cheap summary; full metadata is only
/// loaded when the user opens the mod manager.
pub fn count_instance_mods(game_root: &Path) -> Result<usize> {
    let mods_path = mods_dir(game_root);
    let metadata = match fs::symlink_metadata(&mods_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(0),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect mods directory {}", mods_path.display()));
        }
    };
    if is_link_or_reparse(&metadata) {
        bail!(
            "mods directory is a link or reparse point: {}",
            mods_path.display()
        );
    }
    if !metadata.is_dir() {
        bail!("mods path is not a directory: {}", mods_path.display());
    }
    let mut count = 0;
    for entry in fs::read_dir(&mods_path)
        .with_context(|| format!("read mods directory {}", mods_path.display()))?
        .take(MAX_MODS_ENTRIES + 1)
    {
        if count > MAX_MODS_ENTRIES {
            break;
        }
        let entry = entry.with_context(|| format!("read entry in {}", mods_path.display()))?;
        let metadata = fs::symlink_metadata(entry.path())
            .with_context(|| format!("inspect {}", entry.path().display()))?;
        if !is_link_or_reparse(&metadata)
            && metadata.is_file()
            && classify_mod_file(&entry.file_name().to_string_lossy()).is_some()
        {
            count += 1;
        }
    }
    Ok(count)
}

pub fn scan_instance_mods(game_root: &Path) -> Result<ModScanReport> {
    scan_instance_mods_internal(game_root, None)
}

pub fn scan_instance_mods_with_cache(
    game_root: &Path,
    cache: &mut ModCache,
) -> Result<ModScanReport> {
    scan_instance_mods_internal(game_root, Some(cache))
}

fn scan_instance_mods_internal(
    game_root: &Path,
    mut cache: Option<&mut ModCache>,
) -> Result<ModScanReport> {
    let mods_path = mods_dir(game_root);
    let mut report = ModScanReport {
        mods_dir: mods_path.clone(),
        mods: Vec::new(),
        warnings: Vec::new(),
        skipped_entries: 0,
        truncated: false,
        cache_hits: 0,
        cache_misses: 0,
    };
    let cache_enabled = cache.is_some();

    match fs::symlink_metadata(game_root) {
        Ok(metadata) if is_link_or_reparse(&metadata) => {
            bail!(
                "game root is a link or reparse point: {}",
                game_root.display()
            );
        }
        Ok(metadata) if !metadata.is_dir() => {
            bail!("game root is not a directory: {}", game_root.display());
        }
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(report),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect game root {}", game_root.display()));
        }
    }

    let mods_metadata = match fs::symlink_metadata(&mods_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(report),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect mods directory {}", mods_path.display()));
        }
    };
    if is_link_or_reparse(&mods_metadata) {
        bail!(
            "mods directory is a link or reparse point: {}",
            mods_path.display()
        );
    }
    if !mods_metadata.is_dir() {
        bail!("mods path is not a directory: {}", mods_path.display());
    }

    let ownership = load_scan_ownership(game_root, &mut report.warnings);
    let (archive_names, archive_count_truncated) = list_mod_files(&mods_path, &mut report)?;
    if archive_count_truncated {
        report.truncated = true;
    }

    for file_name in archive_names {
        let Some(enabled) = classify_mod_file(&file_name) else {
            continue;
        };
        let path = mods_path.join(&file_name);
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) if is_link_or_reparse(&metadata) => {
                report.skipped_entries = report.skipped_entries.saturating_add(1);
                report.warnings.push(format!(
                    "skipped linked or reparse-point mod entry {}",
                    path.display()
                ));
                continue;
            }
            Ok(metadata) if metadata.is_file() => metadata,
            Ok(_) => {
                report.skipped_entries = report.skipped_entries.saturating_add(1);
                report
                    .warnings
                    .push(format!("skipped non-regular mod entry {}", path.display()));
                continue;
            }
            Err(error) => {
                report.skipped_entries = report.skipped_entries.saturating_add(1);
                report.warnings.push(format!(
                    "skipped mod {} because it could not be inspected: {error}",
                    path.display()
                ));
                continue;
            }
        };

        let size = metadata.len();
        let relative_path = format!("{MODS_DIRECTORY}/{file_name}");
        let sha256 = match sha256_file(&path) {
            Ok(hash) => hash,
            Err(error) => {
                report
                    .warnings
                    .push(format!("could not hash mod {}: {error:#}", path.display()));
                String::new()
            }
        };
        let parsed = if size > MAX_SCAN_MOD_BYTES {
            ModAnalysisOutcome {
                analysis: ArchiveAnalysis {
                    metadata: ArchiveMetadata::default(),
                    parse_error: Some(format!(
                        "mod file is larger than the {MAX_SCAN_MOD_BYTES}-byte inspection limit"
                    )),
                    warning: Some(
                        "using filename because the archive was not inspected".to_string(),
                    ),
                    safe_to_import: false,
                    safety_error: Some(format!("模组文件超过 {MAX_SCAN_MOD_BYTES} 字节扫描上限")),
                    icon: None,
                },
                cache_hit: false,
                icon_data_url: None,
            }
        } else if cache_enabled && !sha256.is_empty() {
            let outcome = cache
                .as_deref_mut()
                .expect("cache presence checked")
                .load_or_analyze(&path, &sha256);
            if outcome.cache_hit {
                report.cache_hits = report.cache_hits.saturating_add(1);
            } else {
                report.cache_misses = report.cache_misses.saturating_add(1);
            }
            outcome
        } else {
            ModCache::analyze_without_cache(&path)
        };
        let ModAnalysisOutcome {
            analysis,
            icon_data_url,
            ..
        } = parsed;
        let ArchiveAnalysis {
            metadata,
            parse_error,
            warning,
            icon: archived_icon,
            ..
        } = analysis;
        let fallback = fallback_mod_name(&file_name);
        let name = metadata.name.clone().unwrap_or_else(|| fallback.clone());
        let mod_id = metadata.mod_id.clone().unwrap_or_else(|| fallback.clone());
        let mut mod_ids = metadata.mod_ids.clone();
        if mod_ids.is_empty() {
            mod_ids.push(mod_id.clone());
        } else if !mod_ids
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&mod_id))
        {
            mod_ids.insert(0, mod_id.clone());
        }
        let icon = icon_data_url;
        let icon_cache_key = if cache_enabled {
            archived_icon.map(|icon| icon.key)
        } else {
            None
        };
        let mut mod_entry = InstalledMod {
            file_name: file_name.clone(),
            relative_path: relative_path.clone(),
            enabled,
            size,
            sha256: sha256.clone(),
            name,
            version: metadata.version.unwrap_or_default(),
            mod_id,
            authors: metadata.authors,
            description: metadata.description,
            loaders: metadata.loaders,
            mod_ids,
            minecraft_versions: metadata.minecraft_versions,
            icon,
            icon_cache_key,
            source: ModSource::Player,
            owner: None,
            managed: false,
            modified: false,
            ownership: None,
            environment: metadata.environment,
            minecraft_dependency: metadata.minecraft_dependency,
            loader_dependency: metadata.loader_dependency,
            parse_error,
            warning,
        };

        match &ownership {
            ScanOwnership::Trusted(records) => {
                if let Some(record) = managed_record_for_path(records, &relative_path, &file_name) {
                    let source = source_from_owner(&record.owner, &record.source);
                    let modified = if sha256.is_empty() {
                        false
                    } else {
                        !sha256.eq_ignore_ascii_case(&record.applied_sha256)
                    };
                    mod_entry.owner = Some(record.owner.clone());
                    mod_entry.managed = true;
                    mod_entry.modified = modified;
                    mod_entry.source = source;
                    mod_entry.ownership = Some(ModOwnership {
                        owner: record.owner.clone(),
                        record_source: record.source.clone(),
                        expected_sha256: record.expected_sha256.clone(),
                        applied_sha256: record.applied_sha256.clone(),
                        modified,
                        protection: record.protection,
                    });
                    if modified {
                        append_warning(
                            &mut mod_entry.warning,
                            "managed mod content differs from the ownership record",
                        );
                    }
                } else if mod_entry.owner.is_none() {
                    mod_entry.source = ModSource::Player;
                }
            }
            ScanOwnership::Corrupt => {
                mod_entry.source = ModSource::Unknown;
                append_warning(
                    &mut mod_entry.warning,
                    "ownership could not be verified because the managed file store is unreadable",
                );
            }
        }

        report.mods.push(mod_entry);
    }

    report.mods.sort_by(|left, right| {
        left.file_name
            .to_ascii_lowercase()
            .cmp(&right.file_name.to_ascii_lowercase())
            .then_with(|| left.file_name.cmp(&right.file_name))
    });
    Ok(report)
}

fn list_mod_files(mods_path: &Path, report: &mut ModScanReport) -> Result<(Vec<String>, bool)> {
    let mut names = Vec::new();
    let mut seen = HashSet::new();
    let mut truncated = false;

    let entries = fs::read_dir(mods_path)
        .with_context(|| format!("read mods directory {}", mods_path.display()))?;
    for (entry_count, entry) in entries.enumerate() {
        if entry_count >= MAX_MODS_ENTRIES {
            truncated = true;
            report.warnings.push(format!(
                "mods directory contains more than {MAX_MODS_ENTRIES} entries; scan was truncated"
            ));
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                report.skipped_entries = report.skipped_entries.saturating_add(1);
                report
                    .warnings
                    .push(format!("could not inspect a mods entry: {error}"));
                continue;
            }
        };
        let path = entry.path();
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) => {
                report.skipped_entries = report.skipped_entries.saturating_add(1);
                report.warnings.push(format!(
                    "could not inspect mods entry {}: {error}",
                    path.display()
                ));
                continue;
            }
        };
        if is_link_or_reparse(&metadata) {
            report.skipped_entries = report.skipped_entries.saturating_add(1);
            report.warnings.push(format!(
                "skipped linked or reparse-point mods entry {}",
                path.display()
            ));
            continue;
        }
        if !metadata.is_file() {
            if !metadata.is_dir() {
                report.skipped_entries = report.skipped_entries.saturating_add(1);
                report
                    .warnings
                    .push(format!("skipped non-regular mods entry {}", path.display()));
            }
            continue;
        }

        let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
            report.skipped_entries = report.skipped_entries.saturating_add(1);
            report
                .warnings
                .push("skipped a mod with a non-UTF-8 filename".to_string());
            continue;
        };
        if classify_mod_file(file_name).is_none() {
            continue;
        }
        let key = file_name.to_ascii_lowercase();
        if seen.insert(key) {
            names.push(file_name.to_string());
        }
    }

    Ok((names, truncated))
}

fn load_scan_ownership(game_root: &Path, warnings: &mut Vec<String>) -> ScanOwnership {
    match ManagedFileStore::load(game_root) {
        Ok(store) => ScanOwnership::Trusted(index_managed_records(store)),
        Err(error) => {
            let store_path = game_root.join(MANAGED_FILES_RELATIVE_PATH);
            match fs::symlink_metadata(&store_path) {
                Err(metadata_error) if metadata_error.kind() == ErrorKind::NotFound => {
                    ScanOwnership::Trusted(BTreeMap::new())
                }
                _ => {
                    warnings.push(format!(
                        "ignored unreadable managed file store {}: {error:#}",
                        store_path.display()
                    ));
                    ScanOwnership::Corrupt
                }
            }
        }
    }
}

pub(crate) fn index_managed_records(
    store: ManagedFileStore,
) -> BTreeMap<String, ManagedFileRecord> {
    let mut records = BTreeMap::new();
    for record in store.files {
        records
            .entry(record.relative_path.to_ascii_lowercase())
            .or_insert(record);
    }
    records
}

pub(crate) fn managed_record_for_path<'a>(
    records: &'a BTreeMap<String, ManagedFileRecord>,
    relative_path: &str,
    file_name: &str,
) -> Option<&'a ManagedFileRecord> {
    let exact = relative_path.to_ascii_lowercase();
    if let Some(record) = records.get(&exact) {
        return Some(record);
    }

    let lower_name = file_name.to_ascii_lowercase();
    if let Some(base) = lower_name.strip_suffix(".disabled") {
        let enabled_path = format!("{MODS_DIRECTORY}/{base}");
        if let Some(record) = records.get(&enabled_path) {
            return Some(record);
        }
        if !base.ends_with(".jar") {
            let enabled_jar_path = format!("{enabled_path}.jar");
            if let Some(record) = records.get(&enabled_jar_path) {
                return Some(record);
            }
        }
    } else {
        let disabled_path = format!("{relative_path}.disabled").to_ascii_lowercase();
        if let Some(record) = records.get(&disabled_path) {
            return Some(record);
        }
    }
    None
}

fn source_from_owner(owner: &str, record_source: &str) -> ModSource {
    let owner = owner.trim();
    if owner
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("pack:"))
    {
        return ModSource::Pack {
            owner: owner.to_string(),
        };
    }
    if owner
        .get(..7)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("server:"))
    {
        return ModSource::Server;
    }
    if owner
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("modrinth:"))
    {
        let rest = &owner[9..];
        let (project_id, owner_version_id) = rest
            .split_once(':')
            .map_or((rest.trim(), ""), |(project, version)| {
                (project.trim(), version.trim())
            });
        let record_source = record_source.trim();
        let record_version_id = record_source
            .get(..9)
            .filter(|prefix| prefix.eq_ignore_ascii_case("modrinth:"))
            .map(|_| record_source[9..].trim())
            .unwrap_or_default();
        let version_id = if owner_version_id.is_empty() {
            record_version_id
        } else {
            owner_version_id
        };
        if !project_id.is_empty() {
            return ModSource::Modrinth {
                project_id: project_id.to_string(),
                version_id: version_id.to_string(),
            };
        }
    }
    ModSource::Unknown
}

pub(crate) fn classify_mod_file(file_name: &str) -> Option<bool> {
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".jar") && lower.len() > 4 {
        return Some(true);
    }
    if lower.ends_with(".jar.disabled") && lower.len() > ".jar.disabled".len() {
        return Some(false);
    }
    if lower.ends_with(".disabled") && lower.len() > ".disabled".len() {
        return Some(false);
    }
    None
}

pub(crate) fn fallback_mod_name(file_name: &str) -> String {
    let mut stem = file_name;
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".disabled") {
        stem = &file_name[..file_name.len() - ".disabled".len()];
    }
    if stem.to_ascii_lowercase().ends_with(".jar") {
        stem = &stem[..stem.len() - ".jar".len()];
    }
    let stem = stem.trim();
    if stem.is_empty() {
        file_name.to_string()
    } else {
        stem.to_string()
    }
}

#[allow(dead_code)]
fn parse_archive_metadata(path: &Path) -> ParsedArchiveMetadata {
    let mut archive = match File::open(path) {
        Ok(file) => match ZipArchive::new(file) {
            Ok(archive) => archive,
            Err(error) => {
                return ParsedArchiveMetadata {
                    metadata: ParsedModMetadata::default(),
                    parse_error: Some(format!("not a readable ZIP archive: {error}")),
                    warning: Some("using filename because the archive is unreadable".to_string()),
                };
            }
        },
        Err(error) => {
            return ParsedArchiveMetadata {
                metadata: ParsedModMetadata::default(),
                parse_error: Some(format!("could not open mod archive: {error}")),
                warning: Some("using filename because the archive could not be opened".to_string()),
            };
        }
    };

    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return ParsedArchiveMetadata {
            metadata: ParsedModMetadata::default(),
            parse_error: Some(format!(
                "archive has more than {MAX_ARCHIVE_ENTRIES} entries"
            )),
            warning: Some(
                "using filename because the archive entry limit was exceeded".to_string(),
            ),
        };
    }

    let mut names = Vec::with_capacity(archive.len());
    for index in 0..archive.len() {
        match archive.by_index(index) {
            Ok(entry) => names.push(normalize_archive_name(entry.name())),
            Err(error) => {
                return ParsedArchiveMetadata {
                    metadata: ParsedModMetadata::default(),
                    parse_error: Some(format!("could not read archive entry {index}: {error}")),
                    warning: Some(
                        "using filename because an archive entry was unreadable".to_string(),
                    ),
                };
            }
        }
    }

    let manifests = [
        ("fabric.mod.json", ManifestKind::Fabric),
        ("quilt.mod.json", ManifestKind::Quilt),
        ("META-INF/neoforge.mods.toml", ManifestKind::NeoForge),
        ("META-INF/mods.toml", ManifestKind::Forge),
    ];
    let mut found_manifest = false;
    let mut errors = Vec::new();

    for (expected, kind) in manifests {
        let Some(actual) = find_archive_entry(&names, expected) else {
            continue;
        };
        found_manifest = true;
        let bytes = match read_small_archive_entry(&mut archive, &actual) {
            Ok(bytes) => bytes,
            Err(error) => {
                errors.push(format!("{actual}: {error:#}"));
                continue;
            }
        };
        match parse_manifest(kind, &bytes) {
            Ok(metadata) => {
                return ParsedArchiveMetadata {
                    metadata,
                    parse_error: None,
                    warning: None,
                };
            }
            Err(error) => errors.push(format!("{actual}: {error:#}")),
        }
    }

    if found_manifest {
        let error = errors.join("; ");
        ParsedArchiveMetadata {
            metadata: ParsedModMetadata::default(),
            parse_error: Some(if error.is_empty() {
                "supported mod metadata could not be parsed".to_string()
            } else {
                error
            }),
            warning: Some("using filename because mod metadata is malformed".to_string()),
        }
    } else {
        ParsedArchiveMetadata {
            metadata: ParsedModMetadata::default(),
            parse_error: None,
            warning: Some("no supported mod metadata was found".to_string()),
        }
    }
}

#[allow(dead_code)]
fn normalize_archive_name(name: &str) -> String {
    name.trim_start_matches('/').replace('\\', "/")
}

#[allow(dead_code)]
fn find_archive_entry(names: &[String], expected: &str) -> Option<String> {
    names
        .iter()
        .find(|name| name.eq_ignore_ascii_case(expected))
        .cloned()
}

#[allow(dead_code)]
fn read_small_archive_entry<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
) -> Result<Vec<u8>> {
    let mut entry = archive
        .by_name(name)
        .with_context(|| format!("read archive entry {name}"))?;
    if entry.is_dir() {
        bail!("metadata entry is a directory");
    }
    if entry
        .unix_mode()
        .is_some_and(|mode| mode & 0o170000 == 0o120000)
    {
        bail!("metadata entry is a symbolic link");
    }
    if entry.size() > MAX_MOD_METADATA_BYTES {
        bail!("metadata entry is larger than {MAX_MOD_METADATA_BYTES} bytes");
    }

    let capacity = usize::try_from(entry.size().min(MAX_MOD_METADATA_BYTES))
        .unwrap_or(0)
        .saturating_add(1);
    let mut bytes = Vec::with_capacity(capacity);
    entry
        .by_ref()
        .take(MAX_MOD_METADATA_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("read metadata entry {name}"))?;
    if bytes.len() as u64 > MAX_MOD_METADATA_BYTES {
        bail!("metadata entry expands beyond {MAX_MOD_METADATA_BYTES} bytes");
    }
    Ok(bytes)
}

#[allow(dead_code)]
fn parse_manifest(kind: ManifestKind, bytes: &[u8]) -> Result<ParsedModMetadata> {
    let bytes = strip_utf8_bom(bytes);
    match kind {
        ManifestKind::Fabric => parse_fabric_metadata(bytes),
        ManifestKind::Quilt => parse_quilt_metadata(bytes),
        ManifestKind::Forge => parse_toml_metadata(bytes, "forge"),
        ManifestKind::NeoForge => parse_toml_metadata(bytes, "neoforge"),
    }
}

#[allow(dead_code)]
fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

#[allow(dead_code)]
fn parse_fabric_metadata(bytes: &[u8]) -> Result<ParsedModMetadata> {
    let value: Value =
        serde_json::from_slice(bytes).context("fabric.mod.json is not valid JSON")?;
    let object = value
        .as_object()
        .context("fabric.mod.json is not a JSON object")?;
    let mod_id = required_json_string(object.get("id"), "fabric.mod.json id")?;
    let version = json_text(object.get("version"));
    let name = json_text(object.get("name")).or_else(|| Some(mod_id.clone()));
    let authors = json_author_list(object.get("authors"));
    let description = json_text(object.get("description")).unwrap_or_default();
    let icon = parse_icon(object.get("icon"));
    let environment = json_text(object.get("environment"));
    let (minecraft_dependency, loader_dependency) =
        parse_fabric_dependencies(object.get("depends"));

    Ok(ParsedModMetadata {
        name,
        version,
        mod_id: Some(mod_id),
        authors,
        description: clean_text(&description, 8192),
        loaders: vec!["fabric".to_string()],
        icon,
        environment,
        minecraft_dependency,
        loader_dependency,
    })
}

#[allow(dead_code)]
fn parse_quilt_metadata(bytes: &[u8]) -> Result<ParsedModMetadata> {
    let value: Value = serde_json::from_slice(bytes).context("quilt.mod.json is not valid JSON")?;
    let root = value
        .as_object()
        .context("quilt.mod.json is not a JSON object")?;
    let loader = root
        .get("quilt_loader")
        .and_then(Value::as_object)
        .context("quilt.mod.json has no quilt_loader object")?;
    let mod_id = required_json_string(loader.get("id"), "quilt_loader.id")?;
    let metadata = loader.get("metadata").and_then(Value::as_object);
    let version = json_text(loader.get("version"));
    let name = metadata
        .and_then(|metadata| json_text(metadata.get("name")))
        .or_else(|| Some(mod_id.clone()));
    let mut authors = Vec::new();
    if let Some(metadata) = metadata {
        authors.extend(json_author_list(metadata.get("contributors")));
        authors.extend(json_author_list(metadata.get("authors")));
    }
    let description = metadata
        .and_then(|metadata| json_text(metadata.get("description")))
        .unwrap_or_default();
    let icon = metadata
        .and_then(|metadata| parse_icon(metadata.get("icon")))
        .or_else(|| parse_icon(loader.get("icon")));
    let environment = root
        .get("minecraft")
        .and_then(Value::as_object)
        .and_then(|minecraft| json_text(minecraft.get("environment")));

    Ok(ParsedModMetadata {
        name,
        version,
        mod_id: Some(mod_id),
        authors: deduplicate_authors(authors),
        description: clean_text(&description, 8192),
        loaders: vec!["quilt".to_string()],
        icon,
        environment,
        minecraft_dependency: None,
        loader_dependency: None,
    })
}

#[allow(dead_code)]
fn required_json_string(value: Option<&Value>, label: &str) -> Result<String> {
    json_text(value)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{label} is missing or empty"))
}

#[allow(dead_code)]
fn json_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) => {
            let value = clean_text(value, 8192);
            (!value.is_empty()).then_some(value)
        }
        Value::Number(value) => Some(value.to_string()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Array(values) => {
            let joined = values
                .iter()
                .filter_map(|value| match value {
                    Value::String(value) => Some(value.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(", ");
            let joined = clean_text(&joined, 8192);
            (!joined.is_empty()).then_some(joined)
        }
        _ => None,
    }
}

#[allow(dead_code)]
fn json_author_list(value: Option<&Value>) -> Vec<String> {
    let mut authors = Vec::new();
    match value {
        Some(Value::String(author)) => authors.push(author.clone()),
        Some(Value::Array(values)) => {
            for value in values {
                if let Some(author) = json_text(Some(value)) {
                    authors.push(author);
                }
            }
        }
        Some(Value::Object(values)) => {
            authors.extend(values.keys().cloned());
        }
        _ => {}
    }
    deduplicate_authors(authors)
}

#[allow(dead_code)]
fn deduplicate_authors(authors: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for author in authors {
        let author = clean_text(&author, 256);
        if author.is_empty() {
            continue;
        }
        if seen.insert(author.to_ascii_lowercase()) {
            result.push(author);
        }
        if result.len() >= 32 {
            break;
        }
    }
    result
}

#[allow(dead_code)]
fn parse_fabric_dependencies(value: Option<&Value>) -> (Option<String>, Option<String>) {
    let Some(depends) = value.and_then(Value::as_object) else {
        return (None, None);
    };
    let mut minecraft = None;
    let mut loader = None;
    for (key, value) in depends {
        let text = json_text(Some(value));
        if key.eq_ignore_ascii_case("minecraft") {
            minecraft = text;
        } else if key.eq_ignore_ascii_case("fabricloader")
            || key.eq_ignore_ascii_case("fabric-loader")
            || key.eq_ignore_ascii_case("quilt_loader")
            || key.eq_ignore_ascii_case("forge")
            || key.eq_ignore_ascii_case("neoforge")
        {
            loader = text;
        }
    }
    (minecraft, loader)
}

#[allow(dead_code)]
fn parse_icon(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(icon) => normalize_icon(icon),
        Value::Object(icons) => {
            let mut candidates = Vec::new();
            for (size, icon) in icons {
                let Some(icon) = icon.as_str() else {
                    continue;
                };
                let Some(path) = normalize_icon(icon) else {
                    continue;
                };
                let size = size.trim().parse::<u32>().unwrap_or(u32::MAX);
                candidates.push((size, path));
            }
            candidates.sort_by_key(|(size, _)| {
                if *size == 64 {
                    (0_u8, *size)
                } else if *size == 128 {
                    (1_u8, *size)
                } else if *size >= 64 {
                    (2_u8, *size)
                } else {
                    (3_u8, *size)
                }
            });
            candidates.into_iter().next().map(|(_, path)| path)
        }
        _ => None,
    }
}

#[allow(dead_code)]
fn normalize_icon(icon: &str) -> Option<String> {
    let icon = icon.trim();
    if icon.is_empty() {
        return None;
    }
    if icon.starts_with("data:image/") {
        return (icon.chars().count() <= MAX_INLINE_ICON_CHARS).then(|| icon.to_string());
    }
    if icon.chars().count() > MAX_ICON_PATH_CHARS || icon.starts_with('/') {
        return None;
    }
    let normalized = icon.replace('\\', "/");
    if normalized
        .split('/')
        .any(|part| part.is_empty() || matches!(part, "." | ".."))
    {
        return None;
    }
    validate_relative_path(&normalized, "mod icon", false).ok()?;
    Some(normalized)
}

#[allow(dead_code)]
fn clean_text(value: &str, max_chars: usize) -> String {
    let mut result = String::new();
    for character in value.trim().chars().take(max_chars) {
        if character.is_control() && !matches!(character, '\n' | '\r' | '\t') {
            continue;
        }
        result.push(character);
    }
    result.trim().to_string()
}

#[allow(dead_code)]
fn parse_toml_metadata(bytes: &[u8], loader: &str) -> Result<ParsedModMetadata> {
    let text = std::str::from_utf8(bytes).context("mods.toml is not UTF-8")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines = text.lines().collect::<Vec<_>>();
    let mut values = BTreeMap::new();
    let mut found_mods = false;
    let mut in_mods = false;
    let mut index = 0_usize;

    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            index += 1;
            continue;
        }
        if trimmed.starts_with("[[mods]]") {
            if found_mods {
                break;
            }
            found_mods = true;
            in_mods = true;
            index += 1;
            continue;
        }
        if found_mods && (trimmed.starts_with("[[") || trimmed.starts_with('[')) {
            break;
        }
        if !in_mods {
            index += 1;
            continue;
        }

        let Some(equals) = find_unquoted_equals(line) else {
            index += 1;
            continue;
        };
        let key = normalize_toml_key(&line[..equals]);
        if key.is_empty() {
            index += 1;
            continue;
        }
        let value_start = line[equals + 1..].trim_start();
        let (value, last_line) = parse_toml_value(value_start, &lines, index)?;
        values.entry(key).or_insert(value);
        index = last_line.saturating_add(1);
    }

    if !found_mods {
        bail!("mods.toml has no [[mods]] entry");
    }

    let mod_id = values
        .get("modid")
        .or_else(|| values.get("mod_id"))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .context("mods.toml first mod has no modId")?;
    let name = values
        .get("displayname")
        .or_else(|| values.get("display_name"))
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| mod_id.clone());
    let version = values
        .get("version")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let authors = values
        .get("authors")
        .map(|value| toml_author_list(value))
        .unwrap_or_default();
    let description = values
        .get("description")
        .map(|value| clean_text(value, 8192))
        .unwrap_or_default();
    let icon = values
        .get("logofile")
        .or_else(|| values.get("logo_file"))
        .and_then(|value| normalize_icon(value));

    Ok(ParsedModMetadata {
        name: Some(name),
        version,
        mod_id: Some(mod_id),
        authors,
        description,
        loaders: vec![loader.to_string()],
        icon,
        environment: None,
        minecraft_dependency: None,
        loader_dependency: None,
    })
}

#[allow(dead_code)]
fn find_unquoted_equals(line: &str) -> Option<usize> {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some('"') if character == '\\' => escaped = true,
            Some(current) if character == current => quote = None,
            Some(_) => {}
            None if matches!(character, '"' | '\'') => quote = Some(character),
            None if character == '=' => return Some(index),
            None => {}
        }
    }
    None
}

#[allow(dead_code)]
fn normalize_toml_key(key: &str) -> String {
    key.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_ascii_lowercase()
}

#[allow(dead_code)]
fn parse_toml_value(first: &str, lines: &[&str], index: usize) -> Result<(String, usize)> {
    let first = first.trim_start();
    if let Some(delimiter) = triple_quote_delimiter(first) {
        let after_open = &first[delimiter.len()..];
        if let Some(close) = after_open.find(delimiter) {
            let content = &after_open[..close];
            return Ok((decode_toml_string(content, delimiter == "\"\"\"")?, index));
        }

        let mut content = String::new();
        content.push_str(after_open);
        content.push('\n');
        let mut current = index.saturating_add(1);
        while current < lines.len() {
            let line = lines[current];
            if let Some(close) = line.find(delimiter) {
                content.push_str(&line[..close]);
                return Ok((
                    decode_toml_string(&content, delimiter == "\"\"\"")?,
                    current,
                ));
            }
            content.push_str(line);
            content.push('\n');
            current += 1;
        }
        bail!("unterminated TOML multiline string");
    }

    if first.starts_with('"') {
        return parse_toml_basic_string(first).map(|value| (value, index));
    }
    if first.starts_with('\'') {
        return parse_toml_literal_string(first).map(|value| (value, index));
    }
    if first.starts_with('[') {
        return collect_toml_array(first, lines, index);
    }

    Ok((strip_toml_comment(first).trim().to_string(), index))
}

#[allow(dead_code)]
fn triple_quote_delimiter(value: &str) -> Option<&'static str> {
    if value.starts_with("\"\"\"") {
        Some("\"\"\"")
    } else if value.starts_with("'''") {
        Some("'''")
    } else {
        None
    }
}

#[allow(dead_code)]
fn parse_toml_basic_string(value: &str) -> Result<String> {
    let value = value.trim_start();
    let Some(mut input) = value.strip_prefix('"') else {
        bail!("expected a TOML basic string");
    };
    let mut result = String::new();
    while let Some(character) = input.chars().next() {
        input = &input[character.len_utf8()..];
        match character {
            '"' => return Ok(result),
            '\\' => {
                let Some(escaped) = input.chars().next() else {
                    bail!("unterminated TOML escape");
                };
                input = &input[escaped.len_utf8()..];
                result.push_str(&decode_toml_escape(escaped, &mut input)?);
            }
            character => result.push(character),
        }
    }
    bail!("unterminated TOML string")
}

#[allow(dead_code)]
fn parse_toml_literal_string(value: &str) -> Result<String> {
    let value = value.trim_start();
    let Some(input) = value.strip_prefix('\'') else {
        bail!("expected a TOML literal string");
    };
    let Some(end) = input.find('\'') else {
        bail!("unterminated TOML literal string");
    };
    Ok(input[..end].to_string())
}

#[allow(dead_code)]
fn decode_toml_string(value: &str, basic: bool) -> Result<String> {
    if !basic {
        return Ok(value.to_string());
    }
    let mut result = String::new();
    let mut input = value;
    while let Some(character) = input.chars().next() {
        input = &input[character.len_utf8()..];
        if character != '\\' {
            result.push(character);
            continue;
        }
        let Some(escaped) = input.chars().next() else {
            bail!("unterminated TOML escape");
        };
        input = &input[escaped.len_utf8()..];
        result.push_str(&decode_toml_escape(escaped, &mut input)?);
    }
    Ok(result)
}

#[allow(dead_code)]
fn decode_toml_escape(escaped: char, input: &mut &str) -> Result<String> {
    let decoded = match escaped {
        'b' => "\u{0008}".to_string(),
        't' => "\t".to_string(),
        'n' => "\n".to_string(),
        'f' => "\u{000c}".to_string(),
        'r' => "\r".to_string(),
        '"' => "\"".to_string(),
        '\\' => "\\".to_string(),
        'u' => decode_toml_unicode(input, 4)?,
        'U' => decode_toml_unicode(input, 8)?,
        other => other.to_string(),
    };
    Ok(decoded)
}

#[allow(dead_code)]
fn decode_toml_unicode(input: &mut &str, digits: usize) -> Result<String> {
    if input.len() < digits {
        bail!("short TOML Unicode escape");
    }
    let (hex, rest) = input.split_at(digits);
    if !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("invalid TOML Unicode escape");
    }
    let value = u32::from_str_radix(hex, 16).context("invalid TOML Unicode escape")?;
    let character = char::from_u32(value).context("invalid TOML Unicode scalar")?;
    *input = rest;
    Ok(character.to_string())
}

#[allow(dead_code)]
fn collect_toml_array(first: &str, lines: &[&str], index: usize) -> Result<(String, usize)> {
    let mut collected = strip_toml_comment(first).trim().to_string();
    if toml_array_is_closed(&collected) {
        return Ok((collected, index));
    }

    let mut current = index.saturating_add(1);
    while current < lines.len() {
        collected.push('\n');
        collected.push_str(strip_toml_comment(lines[current]).trim());
        if toml_array_is_closed(&collected) {
            return Ok((collected, current));
        }
        current += 1;
    }
    bail!("unterminated TOML array")
}

#[allow(dead_code)]
fn toml_array_is_closed(value: &str) -> bool {
    let mut depth = 0_i32;
    let mut quote = None;
    let mut escaped = false;
    for character in value.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some('"') if character == '\\' => escaped = true,
            Some(current) if character == current => quote = None,
            Some(_) => {}
            None if matches!(character, '"' | '\'') => quote = Some(character),
            None if character == '[' => depth += 1,
            None if character == ']' => {
                depth -= 1;
                if depth == 0 {
                    return true;
                }
            }
            None => {}
        }
    }
    false
}

#[allow(dead_code)]
fn strip_toml_comment(value: &str) -> &str {
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in value.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match quote {
            Some('"') if character == '\\' => escaped = true,
            Some(current) if character == current => quote = None,
            Some(_) => {}
            None if matches!(character, '"' | '\'') => quote = Some(character),
            None if character == '#' => return &value[..index],
            None => {}
        }
    }
    value
}

#[allow(dead_code)]
fn toml_author_list(value: &str) -> Vec<String> {
    let value = value.trim();
    let mut authors = Vec::new();
    if let Some(inner) = value
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
    {
        let mut input = inner.trim();
        while !input.is_empty() {
            input = input.trim_start_matches(|character: char| {
                character.is_whitespace() || character == ','
            });
            if input.is_empty() {
                break;
            }
            if input.starts_with('"') {
                match parse_toml_basic_string(input) {
                    Ok(author) => {
                        authors.push(author);
                        input = consume_quoted_prefix(input, '"');
                    }
                    Err(_) => break,
                }
            } else if input.starts_with('\'') {
                match parse_toml_literal_string(input) {
                    Ok(author) => {
                        authors.push(author);
                        input = consume_quoted_prefix(input, '\'');
                    }
                    Err(_) => break,
                }
            } else {
                let end = input.find(',').unwrap_or(input.len());
                authors.push(input[..end].trim().to_string());
                input = &input[end..];
            }
        }
    } else if value.starts_with('"') {
        if let Ok(author) = parse_toml_basic_string(value) {
            authors.extend(author.split(',').map(str::trim).map(str::to_string));
        }
    } else if value.starts_with('\'') {
        if let Ok(author) = parse_toml_literal_string(value) {
            authors.extend(author.split(',').map(str::trim).map(str::to_string));
        }
    } else {
        authors.extend(value.split(',').map(str::trim).map(str::to_string));
    }
    deduplicate_authors(authors)
}

#[allow(dead_code)]
fn consume_quoted_prefix(input: &str, quote: char) -> &str {
    let mut escaped = false;
    for (index, character) in input.char_indices().skip(1) {
        if quote == '"' && escaped {
            escaped = false;
            continue;
        }
        if quote == '"' && character == '\\' {
            escaped = true;
            continue;
        }
        if character == quote {
            return &input[index + character.len_utf8()..];
        }
    }
    ""
}

pub(crate) fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("open mod file {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("read mod file {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn append_warning(existing: &mut Option<String>, warning: &str) {
    match existing {
        Some(existing) if !existing.is_empty() => {
            existing.push_str("; ");
            existing.push_str(warning);
        }
        _ => *existing = Some(warning.to_string()),
    }
}

fn normalize_mod_relative_path(relative_path: &str) -> Result<NormalizedModPath> {
    let normalized = relative_path.trim().replace('\\', "/");
    if normalized.is_empty() {
        return operation_error(ModOperationErrorKind::InvalidPath, "mod path is empty");
    }
    if normalized.starts_with('/') || normalized.contains(':') {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            format!("mod path must be relative to the instance: {relative_path}"),
        );
    }

    let mut components = normalized.split('/').filter(|part| !part.is_empty());
    let first = components.next().ok_or_else(|| {
        ModOperationError::new(ModOperationErrorKind::InvalidPath, "mod path is empty")
    })?;
    let within_mods = if first.eq_ignore_ascii_case(MODS_DIRECTORY) {
        components.collect::<Vec<_>>().join("/")
    } else if normalized.contains('/') {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            format!("mod path must be directly inside mods/: {relative_path}"),
        );
    } else {
        first.to_string()
    };
    if within_mods.is_empty() {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            "mod path must name a file inside mods/",
        );
    }

    let root_relative = format!("{MODS_DIRECTORY}/{within_mods}");
    validate_relative_path(&root_relative, "mod path", false).map_err(|error| {
        anyhow::Error::new(ModOperationError::new(
            ModOperationErrorKind::InvalidPath,
            format!("unsafe mod path {relative_path}: {error:#}"),
        ))
    })?;
    Ok(NormalizedModPath { within_mods })
}

pub(crate) fn ensure_game_root(game_root: &Path) -> Result<()> {
    if game_root.as_os_str().is_empty() {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            "game root path is empty",
        );
    }
    let metadata = fs::symlink_metadata(game_root)
        .with_context(|| format!("inspect game root {}", game_root.display()))?;
    if is_link_or_reparse(&metadata) {
        return operation_error(
            ModOperationErrorKind::UnsafePath,
            format!(
                "game root is a link or reparse point: {}",
                game_root.display()
            ),
        );
    }
    if !metadata.is_dir() {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            format!("game root is not a directory: {}", game_root.display()),
        );
    }
    Ok(())
}

fn existing_mods_directory(game_root: &Path) -> Result<PathBuf> {
    ensure_game_root(game_root)?;
    let directory = mods_dir(game_root);
    let metadata = match fs::symlink_metadata(&directory) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            return operation_error(
                ModOperationErrorKind::NotFound,
                format!("mods directory does not exist: {}", directory.display()),
            );
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect mods directory {}", directory.display()));
        }
    };
    if is_link_or_reparse(&metadata) {
        return operation_error(
            ModOperationErrorKind::UnsafePath,
            format!(
                "mods directory is a link or reparse point: {}",
                directory.display()
            ),
        );
    }
    if !metadata.is_dir() {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            format!("mods path is not a directory: {}", directory.display()),
        );
    }
    Ok(directory)
}

pub(crate) fn ensure_mods_directory(game_root: &Path) -> Result<PathBuf> {
    ensure_game_root(game_root)?;
    let directory = mods_dir(game_root);
    match fs::symlink_metadata(&directory) {
        Ok(metadata) if is_link_or_reparse(&metadata) => operation_error(
            ModOperationErrorKind::UnsafePath,
            format!(
                "mods directory is a link or reparse point: {}",
                directory.display()
            ),
        ),
        Ok(metadata) if !metadata.is_dir() => operation_error(
            ModOperationErrorKind::InvalidPath,
            format!("mods path is not a directory: {}", directory.display()),
        ),
        Ok(_) => Ok(directory),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            fs::create_dir(&directory)
                .with_context(|| format!("create mods directory {}", directory.display()))?;
            let metadata = fs::symlink_metadata(&directory).with_context(|| {
                format!("inspect created mods directory {}", directory.display())
            })?;
            if is_link_or_reparse(&metadata) || !metadata.is_dir() {
                return operation_error(
                    ModOperationErrorKind::UnsafePath,
                    format!(
                        "created mods path is not a regular directory: {}",
                        directory.display()
                    ),
                );
            }
            Ok(directory)
        }
        Err(error) => {
            Err(error).with_context(|| format!("inspect mods directory {}", directory.display()))
        }
    }
}

fn resolve_existing_mod(game_root: &Path, relative_path: &str) -> Result<PathBuf> {
    let normalized = normalize_mod_relative_path(relative_path)?;
    let directory = existing_mods_directory(game_root)?;
    let mut destination = directory;
    let components = Path::new(&normalized.within_mods)
        .components()
        .collect::<Vec<_>>();
    if components.is_empty() {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            "mod path must name a file",
        );
    }

    for (index, component) in components.iter().enumerate() {
        let Component::Normal(segment) = component else {
            return operation_error(
                ModOperationErrorKind::UnsafePath,
                format!("unsafe mod path: {relative_path}"),
            );
        };
        destination.push(segment);
        let metadata = match fs::symlink_metadata(&destination) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => {
                return operation_error(
                    ModOperationErrorKind::NotFound,
                    format!("mod file does not exist: {}", destination.display()),
                );
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect mod path {}", destination.display()));
            }
        };
        if is_link_or_reparse(&metadata) {
            return operation_error(
                ModOperationErrorKind::UnsafePath,
                format!(
                    "mod path contains a link or reparse point: {}",
                    destination.display()
                ),
            );
        }
        if index + 1 == components.len() {
            if !metadata.is_file() {
                return operation_error(
                    ModOperationErrorKind::InvalidPath,
                    format!("mod path is not a regular file: {}", destination.display()),
                );
            }
        } else if !metadata.is_dir() {
            return operation_error(
                ModOperationErrorKind::InvalidPath,
                format!(
                    "mod path parent is not a directory: {}",
                    destination.display()
                ),
            );
        }
    }

    let Some(file_name) = destination.file_name().and_then(|name| name.to_str()) else {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            format!("mod filename is not valid UTF-8: {}", destination.display()),
        );
    };
    if classify_mod_file(file_name).is_none() {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            format!("not a recognized mod file: {}", destination.display()),
        );
    }
    Ok(destination)
}

/// Renames a mod between its enabled and disabled forms.
pub fn set_mod_enabled(game_root: &Path, relative_path: &str, enabled: bool) -> Result<()> {
    let source = resolve_existing_mod(game_root, relative_path)?;
    let file_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .context("mod filename is not valid UTF-8")?;
    let currently_enabled = classify_mod_file(file_name).context("not a recognized mod file")?;
    if currently_enabled == enabled {
        return Ok(());
    }

    let target_name = if enabled {
        enabled_name(file_name)?
    } else {
        format!("{file_name}.disabled")
    };
    let parent = source
        .parent()
        .context("mod path has no parent directory")?;
    if has_case_insensitive_file(parent, &target_name)? {
        return operation_error(
            ModOperationErrorKind::Conflict,
            format!(
                "cannot rename mod to {} because that file already exists",
                parent.join(&target_name).display()
            ),
        );
    }
    let destination = parent.join(target_name);
    if fs::symlink_metadata(&destination).is_ok() {
        return operation_error(
            ModOperationErrorKind::Conflict,
            format!("mod destination already exists: {}", destination.display()),
        );
    }

    let source_metadata = fs::symlink_metadata(&source)
        .with_context(|| format!("inspect mod {}", source.display()))?;
    if is_link_or_reparse(&source_metadata) || !source_metadata.is_file() {
        return operation_error(
            ModOperationErrorKind::UnsafePath,
            format!("mod source is not a regular file: {}", source.display()),
        );
    }

    fs::rename(&source, &destination).with_context(|| {
        format!(
            "atomically rename mod {} to {}",
            source.display(),
            destination.display()
        )
    })?;
    Ok(())
}

fn enabled_name(file_name: &str) -> Result<String> {
    let lower = file_name.to_ascii_lowercase();
    let Some(base) = lower
        .strip_suffix(".disabled")
        .map(|_| &file_name[..file_name.len() - ".disabled".len()])
    else {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            format!("mod filename is not disabled: {file_name}"),
        );
    };
    if base.is_empty() {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            "disabled mod filename has no base name",
        );
    }
    if base.to_ascii_lowercase().ends_with(".jar") {
        Ok(base.to_string())
    } else {
        Ok(format!("{base}.jar"))
    }
}

fn has_case_insensitive_file(parent: &Path, file_name: &str) -> Result<bool> {
    let expected = file_name.to_ascii_lowercase();
    let entries =
        fs::read_dir(parent).with_context(|| format!("read mod directory {}", parent.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("inspect mod directory {}", parent.display()))?;
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.to_ascii_lowercase() == expected {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Deletes a mod file inside this instance's `mods` directory.
///
/// Pack-owned, server-owned, unknown-owner, user-protected, and modified
/// managed files are rejected unless the explicit override variant is used.
pub fn delete_mod(game_root: &Path, relative_path: &str) -> Result<()> {
    delete_mod_with_options(game_root, relative_path, false)
}

pub fn delete_mod_allow_managed(game_root: &Path, relative_path: &str) -> Result<()> {
    delete_mod_with_options(game_root, relative_path, true)
}

pub fn delete_mod_with_options(
    game_root: &Path,
    relative_path: &str,
    allow_managed_delete: bool,
) -> Result<()> {
    let target = resolve_existing_mod(game_root, relative_path)?;
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .context("mod filename is not valid UTF-8")?;
    let relative = format!("{MODS_DIRECTORY}/{file_name}");

    if !allow_managed_delete {
        match ManagedFileStore::load(game_root) {
            Ok(store) => {
                let records = index_managed_records(store);
                if let Some(record) = managed_record_for_path(&records, &relative, file_name) {
                    let source = source_from_owner(&record.owner, &record.source);
                    let sha256 = sha256_file(&target)?;
                    let modified = !sha256.eq_ignore_ascii_case(&record.applied_sha256);
                    let protected_source = matches!(
                        source,
                        ModSource::Pack { .. } | ModSource::Server | ModSource::Unknown
                    );
                    if protected_source || modified || record.protection == FileProtection::UserData
                    {
                        return operation_error(
                            ModOperationErrorKind::Conflict,
                            format!(
                                "refusing to delete managed mod {} owned by {}; use an explicit managed-delete override",
                                relative, record.owner
                            ),
                        );
                    }
                }
            }
            Err(error) => {
                let store_path = game_root.join(MANAGED_FILES_RELATIVE_PATH);
                let store_exists = fs::symlink_metadata(&store_path).is_ok();
                if store_exists {
                    return operation_error(
                        ModOperationErrorKind::Conflict,
                        format!(
                            "refusing to delete {} because the managed file store is unreadable: {error:#}",
                            relative
                        ),
                    );
                }
            }
        }
    }

    let metadata = fs::symlink_metadata(&target)
        .with_context(|| format!("inspect mod {}", target.display()))?;
    if is_link_or_reparse(&metadata) || !metadata.is_file() {
        return operation_error(
            ModOperationErrorKind::UnsafePath,
            format!("mod is not a regular file: {}", target.display()),
        );
    }
    fs::remove_file(&target).with_context(|| format!("delete mod file {}", target.display()))?;
    Ok(())
}

/// Adds a local `.jar` by copying it into the selected instance's mods folder.
pub fn add_local_mod(game_root: &Path, source: &Path) -> Result<PathBuf> {
    add_local_mod_with_copy(game_root, source, true)
}

/// Adds a local `.jar`. When `copy` is false, the source is removed only after
/// the destination has been safely created.
pub fn add_local_mod_with_copy(game_root: &Path, source: &Path, copy: bool) -> Result<PathBuf> {
    let source_metadata = fs::symlink_metadata(source)
        .with_context(|| format!("inspect local mod source {}", source.display()))?;
    if is_link_or_reparse(&source_metadata) {
        return operation_error(
            ModOperationErrorKind::UnsafePath,
            format!(
                "local mod source is a link or reparse point: {}",
                source.display()
            ),
        );
    }
    if !source_metadata.is_file() {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            format!("local mod source is not a file: {}", source.display()),
        );
    }
    if source_metadata.len() > MAX_LOCAL_MOD_BYTES {
        return operation_error(
            ModOperationErrorKind::TooLarge,
            format!(
                "local mod is {} bytes; the limit is {MAX_LOCAL_MOD_BYTES} bytes",
                source_metadata.len()
            ),
        );
    }
    let file_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .context("local mod filename is not valid UTF-8")?
        .to_string();
    validate_local_jar_name(&file_name)?;

    let directory = ensure_mods_directory(game_root)?;
    if has_case_insensitive_file(&directory, &file_name)? {
        return operation_error(
            ModOperationErrorKind::Conflict,
            format!(
                "a mod named {file_name} already exists in {}",
                directory.display()
            ),
        );
    }
    let destination = directory.join(&file_name);
    if fs::symlink_metadata(&destination).is_ok() {
        return operation_error(
            ModOperationErrorKind::Conflict,
            format!("mod destination already exists: {}", destination.display()),
        );
    }

    let (temporary_path, mut temporary_file) = create_temporary_file(&directory)?;
    let copy_result = copy_mod_source(source, &mut temporary_file, source_metadata.len());
    if let Err(error) = copy_result {
        drop(temporary_file);
        let _ = fs::remove_file(&temporary_path);
        return Err(error);
    }
    if let Err(error) = temporary_file.sync_all() {
        drop(temporary_file);
        let _ = fs::remove_file(&temporary_path);
        return Err(error)
            .with_context(|| format!("flush temporary mod file {}", temporary_path.display()));
    }
    drop(temporary_file);

    if has_case_insensitive_file(&directory, &file_name)? {
        let _ = fs::remove_file(&temporary_path);
        return operation_error(
            ModOperationErrorKind::Conflict,
            format!(
                "a mod named {file_name} appeared in {} during installation",
                directory.display()
            ),
        );
    }
    if fs::symlink_metadata(&destination).is_ok() {
        let _ = fs::remove_file(&temporary_path);
        return operation_error(
            ModOperationErrorKind::Conflict,
            format!("mod destination already exists: {}", destination.display()),
        );
    }

    if let Err(error) = fs::rename(&temporary_path, &destination) {
        let _ = fs::remove_file(&temporary_path);
        return Err(error).with_context(|| {
            format!(
                "atomically install mod {} as {}",
                temporary_path.display(),
                destination.display()
            )
        });
    }

    if !copy {
        fs::remove_file(source)
            .with_context(|| format!("remove moved local mod source {}", source.display()))?;
    }
    Ok(destination)
}

pub(crate) fn validate_local_jar_name(file_name: &str) -> Result<()> {
    let lower = file_name.to_ascii_lowercase();
    if !lower.ends_with(".jar") || lower.len() <= ".jar".len() {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            format!("local mod must have a .jar filename: {file_name}"),
        );
    }
    if file_name.trim() != file_name
        || file_name.starts_with('.')
        || file_name.contains('/')
        || file_name.contains('\\')
    {
        return operation_error(
            ModOperationErrorKind::InvalidPath,
            format!("local mod has an unsafe filename: {file_name}"),
        );
    }
    validate_relative_path(file_name, "local mod filename", false).map_err(|error| {
        anyhow::Error::new(ModOperationError::new(
            ModOperationErrorKind::InvalidPath,
            format!("local mod has an unsafe filename {file_name}: {error:#}"),
        ))
    })?;
    Ok(())
}

fn create_temporary_file(directory: &Path) -> Result<(PathBuf, File)> {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    for attempt in 0..32_u32 {
        let path = directory.join(format!(
            ".mossbridge-add-{}-{unique}-{attempt}.tmp",
            std::process::id()
        ));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("create temporary mod file {}", path.display()));
            }
        }
    }
    bail!(
        "could not allocate a temporary file in {}",
        directory.display()
    )
}

fn copy_mod_source(source: &Path, destination: &mut File, expected_size: u64) -> Result<()> {
    let mut source_file =
        File::open(source).with_context(|| format!("open local mod {}", source.display()))?;
    let mut buffer = [0_u8; 64 * 1024];
    let mut copied = 0_u64;
    loop {
        let read = source_file
            .read(&mut buffer)
            .with_context(|| format!("read local mod {}", source.display()))?;
        if read == 0 {
            break;
        }
        copied = copied.saturating_add(read as u64);
        if copied > MAX_LOCAL_MOD_BYTES {
            bail!("local mod grew beyond the {MAX_LOCAL_MOD_BYTES}-byte limit while copying");
        }
        destination
            .write_all(&buffer[..read])
            .context("write temporary mod file")?;
    }
    if copied != expected_size {
        bail!(
            "local mod changed size while copying: expected {expected_size} bytes, copied {copied}"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_LOCAL_MOD_BYTES, ModOperationErrorKind, ModSource, add_local_mod,
        add_local_mod_with_copy, delete_mod, delete_mod_allow_managed, mod_operation_error_kind,
        scan_instance_mods, set_mod_enabled,
    };
    use crate::mod_cache::{ModCache, ModCacheLimits};
    use crate::mod_icons::test_png;
    use crate::ownership::{FileProtection, ManagedFileRecord, ManagedFileStore};
    use serde_json::json;
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    struct TestDirectory {
        path: PathBuf,
    }

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "mossbridge-mods-{label}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create test directory");
            Self { path }
        }

        fn game_root(&self) -> PathBuf {
            let root = self.path.join("instance");
            fs::create_dir_all(root.join("mods")).expect("create game root");
            root
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_jar(path: &Path, entries: &[(&str, &[u8])]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create jar parent");
        }
        let file = File::create(path).expect("create jar");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, bytes) in entries {
            writer.start_file(*name, options).expect("start jar entry");
            writer.write_all(bytes).expect("write jar entry");
        }
        writer.finish().expect("finish jar");
    }

    fn fabric_jar(path: &Path, id: &str, name: &str, version: &str) {
        let metadata = serde_json::to_vec(&json!({
            "schemaVersion": 1,
            "id": id,
            "version": version,
            "name": name,
            "description": "A fabric test mod",
            "authors": ["Alice", "Bob"],
            "icon": "assets/icon.png",
            "environment": "client",
            "depends": {
                "minecraft": "1.21.x",
                "fabricloader": ">=0.16"
            }
        }))
        .expect("serialize fabric metadata");
        write_jar(path, &[("fabric.mod.json", &metadata)]);
    }

    fn ownership_record(relative: &str, owner: &str, sha256: String) -> ManagedFileRecord {
        ManagedFileRecord {
            relative_path: relative.to_string(),
            source: "test".to_string(),
            owner: owner.to_string(),
            expected_sha256: sha256.clone(),
            applied_sha256: sha256,
            updated_at: 0,
            protection: FileProtection::Managed,
        }
    }

    #[test]
    fn parses_fabric_quilt_forge_and_neoforge_metadata() {
        let temp = TestDirectory::new("metadata");
        let root = temp.game_root();
        fabric_jar(
            &root.join("mods/fabric.jar"),
            "fabric_test",
            "Fabric Test",
            "1.2.3",
        );

        let quilt = serde_json::to_vec(&json!({
            "schema_version": 1,
            "quilt_loader": {
                "group": "test.group",
                "id": "quilt_test",
                "version": "2.0.0",
                "metadata": {
                    "name": "Quilt Test",
                    "description": "A quilt test mod",
                    "contributors": {"Carol": "Author"},
                    "icon": {"64": "quilt-64.png", "128": "quilt-128.png"}
                }
            },
            "minecraft": {"environment": "client"}
        }))
        .expect("serialize quilt metadata");
        write_jar(&root.join("mods/quilt.jar"), &[("quilt.mod.json", &quilt)]);

        let forge = br#"
modLoader="javafml"
[[mods]]
modId="forge_test"
version="3.1.4"
displayName="Forge Test"
authors="Dave, Erin"
description='''A forge
description'''
logoFile="forge-logo.png"
[[dependencies.forge_test]]
modId="minecraft"
"#;
        write_jar(
            &root.join("mods/forge.jar"),
            &[("META-INF/mods.toml", forge)],
        );

        let neoforge = br#"
[[mods]]
modId = "neoforge_test"
version = "4.5.6"
displayName = "NeoForge Test"
authors = ["Frank", "Grace"]
description = """A neo
description"""
logoFile = 'neo-logo.png'
"#;
        write_jar(
            &root.join("mods/neoforge.jar"),
            &[("META-INF/neoforge.mods.toml", neoforge)],
        );

        let report = scan_instance_mods(&root).expect("scan metadata mods");
        assert_eq!(report.mods.len(), 4, "report: {report:#?}");
        let fabric = report.find("mods/fabric.jar").expect("fabric mod");
        assert_eq!(fabric.name, "Fabric Test");
        assert_eq!(fabric.mod_id, "fabric_test");
        assert_eq!(fabric.mod_ids, ["fabric_test"]);
        assert_eq!(fabric.version, "1.2.3");
        assert_eq!(fabric.authors, ["Alice", "Bob"]);
        assert!(fabric.icon.is_none());
        assert!(fabric.icon_cache_key.is_none());
        assert_eq!(fabric.loaders, ["fabric"]);
        assert_eq!(fabric.minecraft_dependency.as_deref(), Some("1.21.x"));
        assert_eq!(fabric.minecraft_versions, ["1.21.x"]);

        let quilt = report.find("mods/quilt.jar").expect("quilt mod");
        assert_eq!(quilt.name, "Quilt Test");
        assert_eq!(quilt.mod_id, "quilt_test");
        assert_eq!(quilt.authors, ["Carol"]);
        assert!(quilt.icon.is_none());
        assert_eq!(quilt.loaders, ["quilt"]);

        let forge = report.find("mods/forge.jar").expect("forge mod");
        assert_eq!(forge.name, "Forge Test");
        assert_eq!(forge.mod_id, "forge_test");
        assert_eq!(forge.version, "3.1.4");
        assert_eq!(forge.authors, ["Dave", "Erin"]);
        assert!(forge.description.contains("A forge"));
        assert!(forge.icon.is_none());
        assert_eq!(forge.loaders, ["forge"]);

        let neoforge = report.find("mods/neoforge.jar").expect("neoforge mod");
        assert_eq!(neoforge.name, "NeoForge Test");
        assert_eq!(neoforge.mod_id, "neoforge_test");
        assert_eq!(neoforge.authors, ["Frank", "Grace"]);
        assert!(neoforge.description.contains("A neo"));
        assert!(neoforge.icon.is_none());
        assert_eq!(neoforge.loaders, ["neoforge"]);
    }

    #[test]
    fn malformed_metadata_falls_back_to_filename_without_failing_scan() {
        let temp = TestDirectory::new("malformed");
        let root = temp.game_root();
        write_jar(
            &root.join("mods/broken-json.jar"),
            &[("fabric.mod.json", b"{ definitely not json")],
        );
        write_jar(
            &root.join("mods/broken-toml.jar"),
            &[("META-INF/mods.toml", b"[[mods]]\nmodId = \"unterminated")],
        );
        fs::write(root.join("mods/not-a-mod.txt"), b"ignore me").expect("write non-mod");

        let report = scan_instance_mods(&root).expect("scan malformed mods");
        assert_eq!(report.mods.len(), 2);
        let json_mod = report.find("mods/broken-json.jar").expect("json mod");
        assert_eq!(json_mod.name, "broken-json");
        assert!(json_mod.parse_error.is_some());
        assert!(json_mod.warning.is_some());
        let toml_mod = report.find("mods/broken-toml.jar").expect("toml mod");
        assert_eq!(toml_mod.name, "broken-toml");
        assert!(toml_mod.parse_error.is_some());
        assert!(toml_mod.warning.is_some());
        assert!(report.find("mods/not-a-mod.txt").is_none());
    }

    #[test]
    fn uncached_scan_extracts_validated_png_instead_of_internal_paths() {
        let temp = TestDirectory::new("icon-data-url");
        let root = temp.game_root();
        let png = test_png(32, 32);
        let metadata = serde_json::to_vec(&json!({
            "id": "icon_test",
            "version": "1.0.0",
            "name": "Icon Test",
            "icon": "assets/icon.png"
        }))
        .unwrap();
        write_jar(
            &root.join("mods/icon.jar"),
            &[("fabric.mod.json", &metadata), ("assets/icon.png", &png)],
        );
        let report = scan_instance_mods(&root).unwrap();
        let installed = report.find("mods/icon.jar").unwrap();
        let icon = installed.icon.as_deref().expect("verified icon data URL");
        assert!(icon.starts_with("data:image/png;base64,"));
        assert!(!icon.contains("assets/icon.png"));
        assert!(installed.icon_cache_key.is_none());
    }

    #[test]
    fn cached_scan_returns_data_url_fallback_when_icon_cache_cannot_persist() {
        let temp = TestDirectory::new("cached-icon-fallback");
        let root = temp.game_root();
        let png = test_png(48, 48);
        let metadata = serde_json::to_vec(&json!({
            "id": "fallback_test",
            "version": "1.0.0",
            "name": "Fallback Test",
            "icon": "assets/icon.png"
        }))
        .unwrap();
        write_jar(
            &root.join("mods/fallback.jar"),
            &[("fabric.mod.json", &metadata), ("assets/icon.png", &png)],
        );
        let mut cache = ModCache::with_limits(
            temp.path.join("tiny-cache"),
            ModCacheLimits {
                max_total_bytes: 1,
                max_metadata_entries: 1,
                max_icon_entries: 1,
            },
        );
        let report = super::scan_instance_mods_with_cache(&root, &mut cache).unwrap();
        let installed = report.find("mods/fallback.jar").unwrap();
        assert!(installed.icon_cache_key.is_none());
        assert!(
            installed
                .icon
                .as_deref()
                .is_some_and(|icon| icon.starts_with("data:image/png;base64,"))
        );
    }

    #[test]
    fn disabled_suffix_detection_and_roundtrip_work() {
        let temp = TestDirectory::new("disabled");
        let root = temp.game_root();
        fabric_jar(
            &root.join("mods/example.jar.disabled"),
            "disabled_test",
            "Disabled Test",
            "1.0.0",
        );
        fabric_jar(
            &root.join("mods/alternate.disabled"),
            "alternate_test",
            "Alternate Test",
            "1.0.0",
        );

        let report = scan_instance_mods(&root).expect("scan disabled");
        assert_eq!(report.mods.len(), 2);
        let disabled = report.find("mods/example.jar.disabled").expect("disabled");
        assert!(!disabled.enabled);
        assert_eq!(disabled.mod_id, "disabled_test");
        assert_eq!(disabled.version, "1.0.0");
        assert_eq!(disabled.name, "Disabled Test");
        assert!(
            !report
                .find("mods/alternate.disabled")
                .expect("alternate")
                .enabled
        );

        set_mod_enabled(&root, "mods/example.jar.disabled", true).expect("enable mod");
        assert!(root.join("mods/example.jar").is_file());
        assert!(!root.join("mods/example.jar.disabled").exists());
        set_mod_enabled(&root, "example.jar", false).expect("disable mod");
        assert!(root.join("mods/example.jar.disabled").is_file());

        set_mod_enabled(&root, "mods/alternate.disabled", true).expect("enable alternate");
        assert!(root.join("mods/alternate.jar").is_file());
    }

    #[test]
    fn path_traversal_and_unsafe_mods_entries_are_rejected() {
        let temp = TestDirectory::new("traversal");
        let root = temp.game_root();
        fs::write(temp.path.join("outside.jar"), b"outside").expect("write outside");
        fs::write(root.join("mods/real.jar"), b"real").expect("write real");

        for path in [
            "../outside.jar",
            "mods/../outside.jar",
            "mods/..\\outside.jar",
            "../../outside.jar",
            "config/outside.jar",
            "C:/outside.jar",
        ] {
            assert!(set_mod_enabled(&root, path, false).is_err(), "path {path}");
            assert!(delete_mod(&root, path).is_err(), "path {path}");
        }

        #[cfg(any(unix, windows))]
        {
            let link = root.join("mods/link.jar");
            let link_result = create_file_link(&root.join("mods/real.jar"), &link);
            if link_result.is_ok() {
                let report = scan_instance_mods(&root).expect("scan link");
                assert!(report.find("mods/link.jar").is_none());
                assert!(
                    report
                        .warnings
                        .iter()
                        .any(|warning| warning.contains("linked"))
                );
                assert!(delete_mod(&root, "mods/link.jar").is_err());
            }
        }
    }

    #[test]
    fn deletion_is_limited_to_mods_and_pack_or_server_owned_files_conflict() {
        let temp = TestDirectory::new("delete");
        let root = temp.game_root();
        fs::write(root.join("mods/player.jar"), b"player").expect("write player jar");
        fs::write(temp.path.join("outside.jar"), b"outside").expect("write outside");
        assert!(delete_mod(&root, "../outside.jar").is_err());
        assert!(temp.path.join("outside.jar").is_file());
        delete_mod(&root, "mods/player.jar").expect("delete player mod");
        assert!(!root.join("mods/player.jar").exists());

        fs::write(root.join("mods/pack.jar"), b"pack").expect("write pack jar");
        fs::write(root.join("mods/server.jar"), b"server").expect("write server jar");
        let pack_hash = super::sha256_file(&root.join("mods/pack.jar")).expect("pack hash");
        let server_hash = super::sha256_file(&root.join("mods/server.jar")).expect("server hash");
        let mut store = ManagedFileStore {
            files: vec![
                ownership_record("mods/pack.jar", "pack:modrinth:test-pack", pack_hash),
                ownership_record("mods/server.jar", "server:example.test:25565", server_hash),
            ],
            ..ManagedFileStore::default()
        };
        store.persist(&root).expect("persist ownership");

        assert!(delete_mod(&root, "mods/pack.jar").is_err());
        assert!(delete_mod(&root, "mods/server.jar").is_err());
        assert!(root.join("mods/pack.jar").is_file());
        assert!(root.join("mods/server.jar").is_file());

        let error = delete_mod(&root, "mods/pack.jar").expect_err("pack conflict");
        assert_eq!(
            mod_operation_error_kind(&error),
            Some(ModOperationErrorKind::Conflict)
        );
        delete_mod_allow_managed(&root, "mods/pack.jar").expect("override pack delete");
        assert!(!root.join("mods/pack.jar").exists());
    }

    #[test]
    fn ownership_source_and_corrupt_store_are_handled_conservatively() {
        let temp = TestDirectory::new("ownership");
        let root = temp.game_root();
        fs::write(root.join("mods/managed.jar"), b"managed").expect("write managed");
        fs::write(root.join("mods/player.jar"), b"player").expect("write player");
        let managed_hash = super::sha256_file(&root.join("mods/managed.jar")).expect("hash");
        let mut store = ManagedFileStore {
            files: vec![ownership_record(
                "mods/managed.jar",
                "pack:modrinth:project-a",
                managed_hash,
            )],
            ..ManagedFileStore::default()
        };
        store.persist(&root).expect("persist store");

        let report = scan_instance_mods(&root).expect("scan owned");
        let managed = report.find("mods/managed.jar").expect("managed");
        assert!(managed.managed);
        assert_eq!(
            managed.source,
            ModSource::Pack {
                owner: "pack:modrinth:project-a".to_string()
            }
        );
        let player = report.find("mods/player.jar").expect("player");
        assert_eq!(player.source, ModSource::Player);
        assert!(!player.managed);

        fs::write(root.join(".mossbridge/managed-files.json"), b"{ corrupt")
            .expect("corrupt store");
        let report = scan_instance_mods(&root).expect("scan corrupt store");
        assert!(
            report
                .warnings
                .iter()
                .any(|warning| warning.contains("unreadable"))
        );
        assert_eq!(
            report.find("mods/player.jar").expect("player").source,
            ModSource::Unknown
        );
    }

    #[test]
    fn modrinth_ownership_reads_project_and_version_from_owner_and_record_source() {
        let temp = TestDirectory::new("modrinth-ownership");
        let root = temp.game_root();
        fs::write(root.join("mods/current.jar"), b"current").expect("write current mod");
        fs::write(root.join("mods/legacy.jar"), b"legacy").expect("write legacy mod");
        let current_hash =
            super::sha256_file(&root.join("mods/current.jar")).expect("hash current");
        let legacy_hash = super::sha256_file(&root.join("mods/legacy.jar")).expect("hash legacy");

        let mut current_record =
            ownership_record("mods/current.jar", "modrinth:project-a", current_hash);
        current_record.source = "modrinth:version-a".to_string();
        let mut legacy_record = ownership_record(
            "mods/legacy.jar",
            "modrinth:project-b:version-b",
            legacy_hash,
        );
        legacy_record.source = "legacy-source".to_string();
        let mut store = ManagedFileStore {
            files: vec![current_record, legacy_record],
            ..ManagedFileStore::default()
        };
        store.persist(&root).expect("persist ownership store");

        let report = scan_instance_mods(&root).expect("scan Modrinth ownership");
        assert_eq!(
            report.find("mods/current.jar").expect("current").source,
            ModSource::Modrinth {
                project_id: "project-a".to_string(),
                version_id: "version-a".to_string(),
            }
        );
        assert_eq!(
            report.find("mods/legacy.jar").expect("legacy").source,
            ModSource::Modrinth {
                project_id: "project-b".to_string(),
                version_id: "version-b".to_string(),
            }
        );
    }

    #[test]
    fn add_rejects_illegal_names_overwrites_and_oversized_sources() {
        let temp = TestDirectory::new("add");
        let root = temp.game_root();
        let source = temp.path.join("local.jar");
        fs::write(&source, b"local jar").expect("write source");
        fs::write(root.join("mods/local.jar"), b"existing").expect("write existing");
        assert!(add_local_mod(&root, &source).is_err());

        assert!(super::validate_local_jar_name("bad?.jar").is_err());
        assert!(super::validate_local_jar_name("CON.jar").is_err());
        assert!(super::validate_local_jar_name(".hidden.jar").is_err());

        let non_jar = temp.path.join("not-a-jar.zip");
        fs::write(&non_jar, b"zip").expect("write non jar");
        assert!(add_local_mod(&root, &non_jar).is_err());

        let disabled_source = temp.path.join("already.jar.disabled");
        fs::write(&disabled_source, b"disabled").expect("write disabled");
        assert!(add_local_mod(&root, &disabled_source).is_err());

        fs::remove_file(root.join("mods/local.jar")).expect("remove existing");
        let added = add_local_mod(&root, &source).expect("add local jar");
        assert_eq!(added, root.join("mods/local.jar"));
        assert_eq!(fs::read(&added).expect("read added"), b"local jar");
        assert!(source.is_file());

        let file = File::create(&source).expect("open source for growing");
        file.set_len(MAX_LOCAL_MOD_BYTES + 1)
            .expect("grow source beyond limit");
        assert!(add_local_mod(&root, &source).is_err());

        let move_dir = temp.path.join("move-instance");
        fs::create_dir_all(move_dir.join("mods")).expect("create move instance");
        let move_source = temp.path.join("move.jar");
        fs::write(&move_source, b"move").expect("write move source");
        add_local_mod_with_copy(&move_dir, &move_source, false).expect("move local jar");
        assert!(!move_source.exists());
        assert!(move_dir.join("mods/move.jar").is_file());
    }

    #[cfg(unix)]
    fn create_file_link(source: &Path, destination: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(source, destination)
    }

    #[cfg(windows)]
    fn create_file_link(source: &Path, destination: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(source, destination)
    }

    #[cfg(not(any(unix, windows)))]
    fn create_file_link(_source: &Path, _destination: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symlinks unsupported",
        ))
    }
}
