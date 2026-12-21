//! Minecraft version catalog and on-disk cache.

use crate::game_sources;
use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;

pub const VERSION_MANIFEST_URL: &str =
    "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
pub const VERSION_MANIFEST_VERSION: u32 = 2;
pub const VERSION_CATALOG_SCHEMA_VERSION: u32 = 1;

const MAX_VERSION_ID_BYTES: usize = 128;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum VersionType {
    Release,
    Snapshot,
    OldBeta,
    OldAlpha,
}

impl VersionType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Snapshot => "snapshot",
            Self::OldBeta => "old_beta",
            Self::OldAlpha => "old_alpha",
        }
    }

    pub fn from_manifest_id(value: &str) -> Option<Self> {
        match value.trim() {
            "release" => Some(Self::Release),
            "snapshot" => Some(Self::Snapshot),
            "old_beta" => Some(Self::OldBeta),
            "old_alpha" => Some(Self::OldAlpha),
            _ => None,
        }
    }

    pub const fn is_stable(self) -> bool {
        matches!(self, Self::Release)
    }
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LatestVersions {
    #[serde(default)]
    pub release: String,
    #[serde(default)]
    pub snapshot: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MinecraftVersion {
    pub id: String,
    pub version_type: String,
    pub url: String,
    #[serde(default)]
    pub sha1: String,
    pub release_time: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compliance_level: Option<u32>,
    #[serde(default, skip_serializing)]
    pub installed: bool,
}

impl MinecraftVersion {
    pub fn kind(&self) -> Option<VersionType> {
        VersionType::from_manifest_id(&self.version_type)
    }

    pub fn is_release(&self) -> bool {
        self.kind() == Some(VersionType::Release)
    }

    pub fn is_snapshot(&self) -> bool {
        self.kind() == Some(VersionType::Snapshot)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionCatalog {
    #[serde(default)]
    pub mirror: bool,
    pub schema_version: u32,
    pub manifest_version: u32,
    pub fetched_at: u64,
    #[serde(default)]
    pub latest: LatestVersions,
    #[serde(default)]
    pub versions: Vec<MinecraftVersion>,
    #[serde(default, skip_serializing)]
    pub stale: bool,
}

impl VersionCatalog {
    pub fn find_version(&self, id: &str) -> Option<&MinecraftVersion> {
        self.versions.iter().find(|version| version.id == id)
    }

    pub fn latest_release(&self) -> Option<&MinecraftVersion> {
        self.find_version(&self.latest.release)
            .or_else(|| self.versions.iter().find(|version| version.is_release()))
    }

    pub fn latest_snapshot(&self) -> Option<&MinecraftVersion> {
        self.find_version(&self.latest.snapshot)
            .or_else(|| self.versions.iter().find(|version| version.is_snapshot()))
    }

    pub fn versions_of_type(&self, version_type: VersionType) -> Vec<&MinecraftVersion> {
        self.versions
            .iter()
            .filter(|version| {
                version
                    .version_type
                    .eq_ignore_ascii_case(version_type.as_str())
            })
            .collect()
    }

    pub fn releases(&self) -> Vec<&MinecraftVersion> {
        self.versions_of_type(VersionType::Release)
    }

    pub fn snapshots(&self) -> Vec<&MinecraftVersion> {
        self.versions_of_type(VersionType::Snapshot)
    }

    pub fn search(&self, query: &str) -> Vec<&MinecraftVersion> {
        self.filter_versions(None, Some(query))
    }

    pub fn filter_versions(
        &self,
        version_type: Option<VersionType>,
        query: Option<&str>,
    ) -> Vec<&MinecraftVersion> {
        let query = query.unwrap_or_default().trim().to_ascii_lowercase();
        self.versions
            .iter()
            .filter(|version| {
                version_type
                    .is_none_or(|kind| version.version_type.eq_ignore_ascii_case(kind.as_str()))
            })
            .filter(|version| query.is_empty() || version.id.to_ascii_lowercase().contains(&query))
            .collect()
    }
}

#[derive(Debug, Deserialize)]
struct MojangVersionManifest {
    #[serde(default)]
    latest: LatestVersions,
    #[serde(default)]
    versions: Vec<MojangVersionSummary>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MojangVersionSummary {
    id: String,
    #[serde(rename = "type")]
    version_type: String,
    url: String,
    #[serde(default)]
    sha1: String,
    #[serde(default)]
    release_time: String,
    #[serde(default)]
    compliance_level: Option<u32>,
}

/// Parse the raw Mojang `version_manifest_v2.json` document.
pub fn parse_manifest_json(json: &[u8]) -> Result<VersionCatalog> {
    let manifest: MojangVersionManifest =
        serde_json::from_slice(json).context("parse Mojang version manifest JSON")?;
    catalog_from_manifest(manifest, unix_timestamp())
}

/// Fetch and validate the official Mojang version manifest.
pub fn fetch_version_catalog(client: &Client) -> Result<VersionCatalog> {
    let mut errors = Vec::new();
    let mut last = None;
    for source in game_sources::sources(VERSION_MANIFEST_URL) {
        let mirror = source.kind() == crate::download::DownloadSourceKind::Mirror;
        match fetch_one(client, source.url()) {
            Ok(mut catalog) => {
                catalog.mirror = mirror;
                game_sources::remember_manifest(mirror);
                return Ok(catalog);
            }
            Err(error) => {
                errors.push(if mirror { "BMCLAPI" } else { "Mojang" });
                last = Some(error);
            }
        }
    }
    Err(last.unwrap_or_else(|| anyhow::anyhow!("没有可用下载源"))).with_context(|| {
        format!(
            "版本清单不可用，已尝试 {}。请检查下载设置",
            errors.join("、")
        )
    })
}

fn fetch_one(client: &Client, url: &str) -> Result<VersionCatalog> {
    const MAX: u64 = 4 * 1024 * 1024;
    let response = client
        .get(url)
        .timeout(std::time::Duration::from_secs(8))
        .send()?
        .error_for_status()?;
    let mut body = Vec::new();
    response.take(MAX + 1).read_to_end(&mut body)?;
    if body.len() as u64 > MAX {
        bail!("版本清单过大");
    }
    let catalog = parse_manifest_json(&body)?;
    if catalog.versions.is_empty() || catalog.latest_release().is_none() {
        bail!("清单缺少最新正式版");
    }
    for entry in &catalog.versions {
        if entry.sha1.len() != 40
            || !entry.sha1.bytes().all(|c| c.is_ascii_hexdigit())
            || !entry.url.starts_with(&format!(
                "https://piston-meta.mojang.com/v1/packages/{}/",
                entry.sha1
            ))
        {
            bail!("版本 {} 的元数据来源或摘要不合法", entry.id);
        }
    }
    Ok(catalog)
}

/// Read and validate a previously written catalog cache.
pub fn read_cached_catalog(cache_path: &Path) -> Result<VersionCatalog> {
    let cache_path = absolute_path(cache_path)?;
    let metadata = fs::symlink_metadata(&cache_path)
        .with_context(|| format!("inspect version catalog cache {}", cache_path.display()))?;
    if crate::paths::is_link_or_reparse(&metadata) {
        bail!(
            "version catalog cache is a symbolic link: {}",
            cache_path.display()
        );
    }
    if !metadata.is_file() {
        bail!(
            "version catalog cache is not a regular file: {}",
            cache_path.display()
        );
    }
    let file = File::open(&cache_path)
        .with_context(|| format!("open version catalog cache {}", cache_path.display()))?;
    let mut catalog: VersionCatalog = serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("parse version catalog cache {}", cache_path.display()))?;
    catalog.stale = false;
    for version in &mut catalog.versions {
        version.installed = false;
    }
    validate_catalog(&catalog)
        .with_context(|| format!("validate version catalog cache {}", cache_path.display()))?;
    Ok(catalog)
}

/// Read a catalog cache while requiring it to stay within `root` and rejecting
/// symbolic-link components in existing ancestors.
pub fn read_cached_catalog_in(root: &Path, cache_path: &Path) -> Result<VersionCatalog> {
    let (_, cache_path) = validate_cache_location(root, cache_path)?;
    read_cached_catalog(&cache_path)
}

/// Write the catalog through a synchronized sibling file and rename it into
/// place. The cache file's parent directory is treated as the caller's root.
pub fn write_cache(cache_path: &Path, catalog: &VersionCatalog) -> Result<()> {
    let cache_path = absolute_path(cache_path)?;
    let root = cache_path
        .parent()
        .context("version catalog cache path has no parent directory")?;
    write_cache_in(root, &cache_path, catalog)
}

/// Write the catalog atomically while requiring `cache_path` to stay within
/// the explicitly supplied `root`.
pub fn write_cache_in(root: &Path, cache_path: &Path, catalog: &VersionCatalog) -> Result<()> {
    validate_catalog(catalog).context("refuse to cache an invalid version catalog")?;

    let (root, cache_path) = validate_cache_location(root, cache_path)?;

    crate::paths::safe_absolute_directory(&root)?;
    let parent = cache_path
        .parent()
        .context("version catalog cache path has no parent directory")?;
    crate::paths::safe_absolute_directory(parent)?;
    match fs::symlink_metadata(&cache_path) {
        Ok(metadata) if crate::paths::is_link_or_reparse(&metadata) => {
            bail!(
                "version catalog cache is a symbolic link: {}",
                cache_path.display()
            );
        }
        Ok(metadata) if metadata.is_dir() => {
            bail!(
                "version catalog cache path is a directory: {}",
                cache_path.display()
            );
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", cache_path.display()));
        }
    }

    let (temporary, mut file) = create_temporary_file(&cache_path)?;
    let result = (|| -> Result<()> {
        {
            let mut writer = BufWriter::new(&mut file);
            serde_json::to_writer_pretty(&mut writer, catalog)
                .context("serialize version catalog")?;
            writer
                .flush()
                .context("flush temporary version catalog cache")?;
        }
        file.sync_all()
            .context("sync temporary version catalog cache")?;
        replace_file(&temporary, &cache_path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Load a catalog from cache or Mojang. A valid cache is returned without
/// network access unless `force_refresh` is set. If fetching fails, a valid
/// cached catalog is returned with `stale = true`.
pub fn load_version_catalog(
    client: &Client,
    cache_path: &Path,
    force_refresh: bool,
) -> Result<VersionCatalog> {
    let cache_path = absolute_path(cache_path)?;
    let root = cache_path
        .parent()
        .context("version catalog cache path has no parent directory")?;
    load_version_catalog_in(root, client, &cache_path, force_refresh)
}

/// Variant of [`load_version_catalog`] that constrains cache access to an
/// explicit caller root.
pub fn load_version_catalog_in(
    root: &Path,
    client: &Client,
    cache_path: &Path,
    force_refresh: bool,
) -> Result<VersionCatalog> {
    let (root, cache_path) = validate_cache_location(root, cache_path)?;
    let catalog = load_catalog_with(
        &cache_path,
        force_refresh,
        || fetch_version_catalog(client),
        |catalog| write_cache_in(&root, &cache_path, catalog),
    )?;
    game_sources::remember_manifest(catalog.mirror);
    Ok(catalog)
}

/// Scan installed version directories and return IDs that have a matching
/// `<id>/<id>.json` metadata file.
pub fn installed_version_ids(versions_dir: &Path) -> Result<BTreeSet<String>> {
    let mut installed = BTreeSet::new();
    let metadata = match fs::symlink_metadata(versions_dir) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(installed),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect versions directory {}", versions_dir.display()));
        }
    };
    if crate::paths::is_link_or_reparse(&metadata) {
        bail!(
            "versions directory is a symbolic link: {}",
            versions_dir.display()
        );
    }
    if !metadata.is_dir() {
        bail!(
            "versions directory is not a directory: {}",
            versions_dir.display()
        );
    }

    let entries = fs::read_dir(versions_dir)
        .with_context(|| format!("read versions directory {}", versions_dir.display()))?;
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let entry_metadata = match fs::symlink_metadata(entry.path()) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => continue,
        };
        if !entry_metadata.is_dir() || crate::paths::is_link_or_reparse(&entry_metadata) {
            continue;
        }
        let Ok(id) = entry.file_name().into_string() else {
            continue;
        };
        if validate_version_id(&id).is_err() {
            continue;
        }
        if matches!(
            crate::version::local_version_installation_state_in(versions_dir, &id),
            Ok(crate::version::LocalVersionState::Ready)
        ) {
            installed.insert(id);
        }
    }
    Ok(installed)
}

/// Mark catalog entries whose version JSON is present under `versions_dir`.
pub fn mark_installed(catalog: &mut VersionCatalog, versions_dir: &Path) -> Result<()> {
    let installed = installed_version_ids(versions_dir)?;
    for version in &mut catalog.versions {
        version.installed = installed.contains(&version.id);
    }
    Ok(())
}

/// Read `javaVersion.majorVersion` from one local version JSON. A missing file
/// or a JSON document without `javaVersion` returns `None`.
pub fn read_java_major(version_json_path: &Path) -> Result<Option<u32>> {
    let metadata = match fs::symlink_metadata(version_json_path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", version_json_path.display()));
        }
    };
    if crate::paths::is_link_or_reparse(&metadata) {
        bail!(
            "version JSON is a symbolic link: {}",
            version_json_path.display()
        );
    }
    if !metadata.is_file() {
        bail!(
            "version JSON is not a regular file: {}",
            version_json_path.display()
        );
    }
    let file = File::open(version_json_path)
        .with_context(|| format!("open {}", version_json_path.display()))?;
    let value: Value = serde_json::from_reader(BufReader::new(file))
        .with_context(|| format!("parse {}", version_json_path.display()))?;
    java_major_from_value(&value, version_json_path)
}

fn java_major_from_value(value: &Value, version_json_path: &Path) -> Result<Option<u32>> {
    let Some(major) = value
        .get("javaVersion")
        .and_then(|java| java.get("majorVersion"))
    else {
        return Ok(None);
    };
    let major = major.as_u64().with_context(|| {
        format!(
            "javaVersion.majorVersion is not an unsigned integer in {}",
            version_json_path.display()
        )
    })?;
    let major = u32::try_from(major).with_context(|| {
        format!(
            "javaVersion.majorVersion is out of range in {}",
            version_json_path.display()
        )
    })?;
    Ok(Some(major))
}

/// Read a Java requirement from a local version JSON, following
/// `inheritsFrom` without creating directories or downloading anything.
pub fn read_java_major_with_inherits(versions_dir: &Path, version_id: &str) -> Result<Option<u32>> {
    let mut current = version_id.to_owned();
    let mut visited = HashSet::new();
    for _ in 0..=8 {
        validate_version_id(&current)?;
        if !visited.insert(current.clone()) {
            bail!("version inheritance cycle while reading Java requirement");
        }
        let relative = format!("{current}/{current}.json");
        let path = crate::paths::safe_destination_for_inspection(versions_dir, &relative)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(error).with_context(|| format!("inspect {}", path.display()));
            }
        };
        if crate::paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
            bail!("version JSON is not a regular file: {}", path.display());
        }
        let value: Value = serde_json::from_reader(BufReader::new(
            File::open(&path).with_context(|| format!("open {}", path.display()))?,
        ))
        .with_context(|| format!("parse {}", path.display()))?;
        if let Some(major) = java_major_from_value(&value, &path)? {
            return Ok(Some(major));
        }
        let Some(parent) = value
            .get("inheritsFrom")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|parent| !parent.is_empty())
        else {
            return Ok(None);
        };
        current = parent.to_owned();
    }
    bail!("version inheritance chain is too deep while reading Java requirement")
}

/// Read the Java major version from an installed version's
/// `<versions_dir>/<id>/<id>.json` file.
pub fn read_installed_java_major(versions_dir: &Path, version_id: &str) -> Result<Option<u32>> {
    read_java_major_with_inherits(versions_dir, version_id)
}

/// Reject values that cannot safely be used as a version directory component.
pub fn validate_version_id(version_id: &str) -> Result<()> {
    if version_id.is_empty()
        || version_id.len() > MAX_VERSION_ID_BYTES
        || version_id.trim() != version_id
        || version_id.ends_with('.')
        || !version_id.bytes().all(|byte| {
            byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+' | b' ')
        })
    {
        bail!("invalid Minecraft version ID: {version_id}");
    }
    Ok(())
}

fn catalog_from_manifest(
    manifest: MojangVersionManifest,
    fetched_at: u64,
) -> Result<VersionCatalog> {
    let mut seen = BTreeSet::new();
    let mut versions = Vec::with_capacity(manifest.versions.len());
    for summary in manifest.versions {
        validate_version_id(&summary.id)?;
        if !seen.insert(summary.id.clone()) {
            bail!(
                "Mojang version manifest contains duplicate ID {}",
                summary.id
            );
        }
        let version_type = summary.version_type.trim().to_ascii_lowercase();
        if version_type.is_empty() {
            bail!("Mojang version {} has no version type", summary.id);
        }
        validate_manifest_url(&summary.url)
            .with_context(|| format!("Mojang version {} has an invalid URL", summary.id))?;
        if summary.sha1.trim().is_empty() {
            bail!("Mojang version {} has no SHA-1", summary.id);
        }
        if summary.release_time.trim().is_empty() {
            bail!("Mojang version {} has no release time", summary.id);
        }
        versions.push(MinecraftVersion {
            id: summary.id,
            version_type,
            url: summary.url,
            sha1: summary.sha1,
            release_time: summary.release_time,
            compliance_level: summary.compliance_level,
            installed: false,
        });
    }

    let catalog = VersionCatalog {
        mirror: false,
        schema_version: VERSION_CATALOG_SCHEMA_VERSION,
        manifest_version: VERSION_MANIFEST_VERSION,
        fetched_at,
        latest: manifest.latest,
        versions,
        stale: false,
    };
    validate_catalog(&catalog)?;
    Ok(catalog)
}

fn validate_catalog(catalog: &VersionCatalog) -> Result<()> {
    if catalog.schema_version != VERSION_CATALOG_SCHEMA_VERSION {
        bail!(
            "unsupported version catalog schema {} (expected {})",
            catalog.schema_version,
            VERSION_CATALOG_SCHEMA_VERSION
        );
    }
    if catalog.manifest_version != VERSION_MANIFEST_VERSION {
        bail!(
            "unsupported Mojang version manifest {} (expected {})",
            catalog.manifest_version,
            VERSION_MANIFEST_VERSION
        );
    }
    if !catalog.latest.release.is_empty() {
        validate_version_id(&catalog.latest.release)
            .context("invalid latest release ID in version catalog")?;
    }
    if !catalog.latest.snapshot.is_empty() {
        validate_version_id(&catalog.latest.snapshot)
            .context("invalid latest snapshot ID in version catalog")?;
    }

    let mut seen = BTreeSet::new();
    for version in &catalog.versions {
        validate_version_id(&version.id)
            .with_context(|| format!("invalid version ID {:?}", version.id))?;
        if !seen.insert(version.id.as_str()) {
            bail!("version catalog contains duplicate ID {}", version.id);
        }
        if version.version_type.trim().is_empty() {
            bail!("version {} has no version type", version.id);
        }
        validate_manifest_url(&version.url)
            .with_context(|| format!("version {} has an invalid URL", version.id))?;
        if version.sha1.trim().is_empty() {
            bail!("version {} has no SHA-1", version.id);
        }
        if version.release_time.trim().is_empty() {
            bail!("version {} has no release time", version.id);
        }
    }
    Ok(())
}

fn validate_manifest_url(value: &str) -> Result<()> {
    let url = Url::parse(value).with_context(|| format!("parse version metadata URL {value}"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        bail!("unsupported version metadata URL: {value}");
    }
    Ok(())
}

fn load_catalog_with<F, W>(
    cache_path: &Path,
    force_refresh: bool,
    fetch: F,
    write: W,
) -> Result<VersionCatalog>
where
    F: FnOnce() -> Result<VersionCatalog>,
    W: FnOnce(&VersionCatalog) -> Result<()>,
{
    let cached = read_cached_catalog(cache_path);
    if !force_refresh && let Ok(catalog) = &cached {
        return Ok(catalog.clone());
    }

    match fetch() {
        Ok(mut catalog) => {
            catalog.stale = false;
            validate_catalog(&catalog).context("validate fetched version catalog")?;
            write(&catalog)?;
            Ok(catalog)
        }
        Err(fetch_error) => match cached {
            Ok(mut catalog) => {
                catalog.stale = true;
                Ok(catalog)
            }
            Err(cache_error) => Err(fetch_error.context(format!(
                "no usable version catalog cache at {}: {cache_error:#}",
                cache_path.display()
            ))),
        },
    }
}

fn absolute_path(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        bail!("version catalog path is empty");
    }
    let path = std::path::absolute(path)
        .with_context(|| format!("resolve version catalog path {}", path.display()))?;
    if path
        .components()
        .any(|component| matches!(component, Component::ParentDir))
    {
        bail!(
            "version catalog path contains a parent-directory component: {}",
            path.display()
        );
    }
    Ok(path)
}

fn validate_cache_location(root: &Path, cache_path: &Path) -> Result<(PathBuf, PathBuf)> {
    let root = absolute_path(root)?;
    let cache_path = absolute_path(cache_path)?;
    let relative = cache_path.strip_prefix(&root).with_context(|| {
        format!(
            "version catalog cache {} is outside caller root {}",
            cache_path.display(),
            root.display()
        )
    })?;
    if relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        bail!("version catalog cache path is not a safe relative path");
    }
    let relative = relative
        .to_str()
        .context("version catalog cache path is not valid UTF-8")?;
    crate::paths::safe_destination_for_inspection(&root, relative)?;
    Ok((root, cache_path))
}

fn create_temporary_file(destination: &Path) -> Result<(PathBuf, File)> {
    for _ in 0..16 {
        let temporary = sibling_path(destination, "tmp")?;
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
        {
            Ok(file) => return Ok((temporary, file)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("create temporary cache {}", temporary.display()));
            }
        }
    }
    bail!(
        "could not allocate a unique temporary cache beside {}",
        destination.display()
    )
}

fn replace_file(temporary: &Path, destination: &Path) -> Result<()> {
    match fs::rename(temporary, destination) {
        Ok(()) => return Ok(()),
        Err(error) if !destination.exists() => {
            return Err(error).with_context(|| {
                format!(
                    "move version catalog cache {} to {}",
                    temporary.display(),
                    destination.display()
                )
            });
        }
        Err(_) => {}
    }

    let backup = sibling_path(destination, "previous")?;
    fs::rename(destination, &backup).with_context(|| {
        format!(
            "move existing version catalog cache {} to {}",
            destination.display(),
            backup.display()
        )
    })?;
    match fs::rename(temporary, destination) {
        Ok(()) => {
            let _ = fs::remove_file(backup);
            Ok(())
        }
        Err(error) => {
            let _ = fs::rename(&backup, destination);
            Err(error).with_context(|| {
                format!("install version catalog cache at {}", destination.display())
            })
        }
    }
}

fn sibling_path(destination: &Path, label: &str) -> Result<PathBuf> {
    let name = destination
        .file_name()
        .context("version catalog cache path has no file name")?;
    let mut temporary = name.to_os_string();
    temporary.push(format!(
        ".{label}-{}-{}-{}",
        std::process::id(),
        unix_nanos(),
        TEMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    Ok(destination.with_file_name(temporary))
}

fn unix_timestamp() -> u64 {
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

#[cfg(test)]
mod tests {
    use super::{
        VERSION_CATALOG_SCHEMA_VERSION, VERSION_MANIFEST_VERSION, VersionCatalog, VersionType,
        load_catalog_with, mark_installed, parse_manifest_json, read_cached_catalog,
        read_cached_catalog_in, read_installed_java_major, read_java_major,
        read_java_major_with_inherits, write_cache, write_cache_in,
    };
    use anyhow::anyhow;
    use serde_json::json;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    const MANIFEST_FIXTURE: &str = r#"{
        "latest": {
            "release": "1.21.1",
            "snapshot": "1.21.1-rc1"
        },
        "versions": [
            {
                "id": "1.21.1",
                "type": "release",
                "url": "https://piston-meta.mojang.com/v1/packages/example/1.21.1.json",
                "sha1": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "releaseTime": "2024-08-08T15:00:00+00:00",
                "complianceLevel": 1
            },
            {
                "id": "1.21.1-rc1",
                "type": "snapshot",
                "url": "https://piston-meta.mojang.com/v1/packages/example/1.21.1-rc1.json",
                "sha1": "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                "releaseTime": "2024-08-01T12:00:00+00:00",
                "complianceLevel": 1
            },
            {
                "id": "b1.7.3",
                "type": "old_beta",
                "url": "https://piston-meta.mojang.com/v1/packages/example/b1.7.3.json",
                "sha1": "cccccccccccccccccccccccccccccccccccccccc",
                "releaseTime": "2011-07-08T00:00:00+00:00"
            }
        ]
    }"#;

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "mossbridge-version-catalog-{label}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create test directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn fixture_catalog() -> VersionCatalog {
        parse_manifest_json(MANIFEST_FIXTURE.as_bytes()).expect("parse fixture")
    }

    #[test]
    fn historical_mojang_ids_are_valid_but_paths_and_ambiguous_names_are_not() {
        for id in ["1.14.2 Pre-Release 4", "3D Shareware v1.34"] {
            let json = MANIFEST_FIXTURE.replace("b1.7.3", id);
            assert!(
                parse_manifest_json(json.as_bytes())
                    .unwrap()
                    .find_version(id)
                    .is_some()
            );
        }
        for id in [
            "", ".", "..", " foo", "foo ", "foo.", "a/b", "a\\b", "a:b", "a\nb",
        ] {
            assert!(super::validate_version_id(id).is_err());
        }
    }

    #[test]
    fn parses_manifest_and_filters_versions() {
        let catalog = fixture_catalog();
        assert_eq!(catalog.schema_version, VERSION_CATALOG_SCHEMA_VERSION);
        assert_eq!(catalog.manifest_version, VERSION_MANIFEST_VERSION);
        assert_eq!(catalog.versions.len(), 3);
        assert_eq!(
            catalog
                .find_version("1.21.1")
                .and_then(|version| version.kind()),
            Some(VersionType::Release)
        );
        assert_eq!(catalog.releases().len(), 1);
        assert_eq!(catalog.snapshots().len(), 1);
        assert_eq!(
            catalog.latest_release().map(|version| version.id.as_str()),
            Some("1.21.1")
        );
        assert_eq!(
            catalog.latest_snapshot().map(|version| version.id.as_str()),
            Some("1.21.1-rc1")
        );

        let search = catalog.search("RC1");
        assert_eq!(search.len(), 1);
        assert_eq!(search[0].id, "1.21.1-rc1");

        let releases = catalog.filter_versions(Some(VersionType::Release), Some("1.21"));
        assert_eq!(releases.len(), 1);
        assert_eq!(releases[0].id, "1.21.1");
        assert!(catalog.search("missing").is_empty());
    }

    #[test]
    fn cache_round_trip_preserves_camel_case_catalog() {
        let temp = TemporaryDirectory::new("roundtrip");
        let cache = temp.path().join("version-catalog.json");
        let catalog = fixture_catalog();

        write_cache(&cache, &catalog).expect("write cache");
        let loaded = read_cached_catalog(&cache).expect("read cache");

        assert_eq!(loaded, catalog);
        let text = fs::read_to_string(&cache).expect("read cache text");
        assert!(text.contains("\"schemaVersion\""));
        assert!(text.contains("\"releaseTime\""));
        assert!(!text.contains("\"installed\""));
    }

    #[test]
    fn stale_cache_is_returned_when_fetch_fails() {
        let temp = TemporaryDirectory::new("stale");
        let cache = temp.path().join("version-catalog.json");
        let catalog = fixture_catalog();
        write_cache(&cache, &catalog).expect("write cache");

        let loaded = load_catalog_with(
            &cache,
            true,
            || Err(anyhow!("offline for test")),
            |_| Ok(()),
        )
        .expect("fall back to cache");

        assert!(loaded.stale);
        assert_eq!(loaded.versions, catalog.versions);
    }

    #[test]
    fn corrupt_cache_is_rebuilt_after_a_successful_fetch() {
        let temp = TemporaryDirectory::new("corrupt-rebuild");
        let cache = temp.path().join("version-catalog.json");
        fs::write(&cache, b"{broken").expect("write corrupt cache");
        let catalog = fixture_catalog();

        let loaded = load_catalog_with(
            &cache,
            false,
            || Ok(catalog.clone()),
            |fetched| write_cache(&cache, fetched),
        )
        .expect("rebuild corrupt cache");

        assert!(!loaded.stale);
        assert_eq!(
            read_cached_catalog(&cache)
                .expect("read rebuilt cache")
                .versions,
            catalog.versions
        );
    }

    #[test]
    fn corrupt_cache_and_fetch_failure_returns_an_actionable_error() {
        let temp = TemporaryDirectory::new("corrupt-error");
        let cache = temp.path().join("version-catalog.json");
        fs::write(&cache, b"{broken").expect("write corrupt cache");

        let error = load_catalog_with(
            &cache,
            false,
            || Err(anyhow!("offline for test")),
            |_| Ok(()),
        )
        .expect_err("both cache and fetch are unusable");
        let message = format!("{error:#}");
        assert!(message.contains("offline for test"));
        assert!(message.contains("no usable version catalog cache"));
    }

    #[test]
    fn cache_writes_cannot_escape_the_caller_root() {
        let temp = TemporaryDirectory::new("path-safety");
        let root = temp.path().join("data");
        fs::create_dir_all(&root).expect("create root");
        let outside = temp.path().join("outside.json");
        let catalog = fixture_catalog();

        assert!(write_cache_in(&root, &outside, &catalog).is_err());
        assert!(write_cache_in(&root, &root.join("catalog.json"), &catalog).is_ok());
        assert!(!outside.exists());
        assert!(read_cached_catalog_in(&root, &outside).is_err());

        let inside = root.join("catalog.json");
        write_cache_in(&root, &inside, &catalog).expect("write cache inside root");
        assert!(read_cached_catalog_in(&root, &inside).is_ok());
    }

    #[test]
    fn marks_only_versions_with_a_client_jar_and_metadata() {
        let temp = TemporaryDirectory::new("installed");
        let versions = temp.path().join("versions");
        fs::create_dir_all(versions.join("1.21.1")).expect("create installed version");
        fs::write(versions.join("1.21.1/1.21.1.json"), br#"{"id":"1.21.1"}"#)
            .expect("write version JSON");
        fs::write(versions.join("1.21.1/1.21.1.jar"), b"jar").expect("write client jar");
        fs::create_dir_all(versions.join("1.21.1-rc1")).expect("create incomplete version");
        let mut catalog = fixture_catalog();

        mark_installed(&mut catalog, &versions).expect("mark installed");

        assert!(catalog.find_version("1.21.1").expect("release").installed);
        assert!(
            !catalog
                .find_version("1.21.1-rc1")
                .expect("snapshot")
                .installed
        );
    }

    #[test]
    fn reads_java_major_from_local_version_json_without_faking_it() {
        let temp = TemporaryDirectory::new("java");
        let versions = temp.path().join("versions");
        let version_dir = versions.join("1.21.1");
        fs::create_dir_all(&version_dir).expect("create version directory");
        let version_json = version_dir.join("1.21.1.json");
        fs::write(
            &version_json,
            serde_json::to_vec(&json!({"javaVersion": {"majorVersion": 21}}))
                .expect("serialize version JSON"),
        )
        .expect("write version JSON");

        assert_eq!(read_java_major(&version_json).expect("read Java"), Some(21));
        assert_eq!(
            read_installed_java_major(&versions, "1.21.1").expect("read installed Java"),
            Some(21)
        );
        assert!(read_installed_java_major(&versions, "../escape").is_err());
    }

    #[test]
    fn java_major_follows_local_inherits_from_without_writing() {
        let temp = TemporaryDirectory::new("java-inherits");
        let versions = temp.path().join("versions");
        fs::create_dir_all(versions.join("1.21.1")).expect("create base version");
        fs::create_dir_all(versions.join("neoforge-21.1.268")).expect("create loader version");
        fs::write(
            versions.join("1.21.1/1.21.1.json"),
            serde_json::to_vec(&json!({"javaVersion": {"majorVersion": 21}}))
                .expect("serialize base JSON"),
        )
        .expect("write base JSON");
        fs::write(
            versions.join("neoforge-21.1.268/neoforge-21.1.268.json"),
            serde_json::to_vec(&json!({"inheritsFrom": "1.21.1"})).expect("serialize loader JSON"),
        )
        .expect("write loader JSON");
        let mut tree_before = fs::read_dir(&versions)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        tree_before.sort();

        assert_eq!(
            read_java_major_with_inherits(&versions, "neoforge-21.1.268")
                .expect("read inherited Java"),
            Some(21)
        );
        let mut tree_after = fs::read_dir(&versions)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        tree_after.sort();
        assert_eq!(tree_after, tree_before);
    }
}
