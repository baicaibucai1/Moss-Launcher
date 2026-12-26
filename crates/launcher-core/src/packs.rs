use crate::curseforge;
use crate::download::{
    self, DownloadItem, DownloadResourceKind, DownloadSource, DownloadSourceKind, DownloadStatus,
};
use crate::http;
use crate::ownership::UpdatePlan;
use crate::ownership::{
    DesiredManagedFile, ManagedFileStore, UpdateChange, UpdateOptions, build_update_plan_cached,
};
use crate::paths;
use crate::task::{CancelToken, TaskErrorCode, task_failure};
use crate::transaction::FileTransaction;
use anyhow::{Context, Result, bail};
pub use mossbridge_protocol::{LoaderKind, LoaderRef};
use mossbridge_protocol::{
    MAX_CLIENT_FILE_BYTES, MAX_CLIENT_TOTAL_BYTES, MAX_PACK_METADATA_BYTES, PACK_METADATA_PATH,
    PackServerMetadata, validate_pack_server_metadata, validate_relative_path,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest as _, Sha256};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipArchive, ZipWriter};

const MODRINTH_INDEX: &str = "modrinth.index.json";
const CURSEFORGE_MANIFEST: &str = "manifest.json";
const MULTIMC_MANIFEST: &str = "mmc-pack.json";
const MULTIMC_INSTANCE: &str = "instance.cfg";
const MAX_ARCHIVE_ENTRIES: usize = 50_000;
const MAX_MANIFEST_BYTES: u64 = 8 * 1024 * 1024;
const MAX_VERSION_PROFILE_BYTES: u64 = 2 * 1024 * 1024;
const MAX_INSTANCE_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_VERSION_PROFILES: usize = 128;
const MAX_PACK_FILES: usize = 20_000;
const MAX_CENTRAL_DIRECTORY_BYTES: u64 = 32 * 1024 * 1024;
const MAX_ENTRY_NAME_BYTES: usize = 4 * 1024;
const EOCD_SIGNATURE: u32 = 0x0605_4b50;
const ZIP64_LOCATOR_SIGNATURE: u32 = 0x0706_4b50;
const ZIP64_EOCD_SIGNATURE: u32 = 0x0606_4b50;
const CENTRAL_DIRECTORY_SIGNATURE: u32 = 0x0201_4b50;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum PackFormat {
    Modrinth,
    CurseForge,
    MultiMc,
    CompleteZip,
}

impl PackFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::Modrinth => "Modrinth .mrpack",
            Self::CurseForge => "CurseForge 整合包",
            Self::MultiMc => "MultiMC / Prism 实例",
            Self::CompleteZip => "完整实例 ZIP",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FileSide {
    Client,
    Server,
    Both,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackFile {
    pub path: String,
    pub side: FileSide,
    pub size: u64,
    pub sha256: Option<String>,
    pub sha1: Option<String>,
    pub sha512: Option<String>,
    pub downloads: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackOverride {
    pub path: String,
    pub size: u64,
    pub source: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackPackage {
    pub project_id: u64,
    pub file_id: u64,
    pub required: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackContent {
    pub path: String,
    pub file_count: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackDescriptor {
    pub format: PackFormat,
    #[serde(default)]
    pub recommended_memory_mb: Option<u32>,
    pub name: String,
    pub version: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_id: Option<String>,
    pub game_version: Option<String>,
    pub loader: Option<LoaderRef>,
    pub server: Option<String>,
    pub server_name: Option<String>,
    pub auto_join: bool,
    pub files: Vec<PackFile>,
    pub overrides: Vec<PackOverride>,
    pub packages: Vec<PackPackage>,
    pub content: Vec<PackContent>,
    pub embedded_file_count: usize,
    pub embedded_bytes: u64,
    pub confidence: f32,
    pub evidence: Vec<String>,
    pub missing: Vec<String>,
    pub warnings: Vec<String>,
}

impl PackDescriptor {
    pub fn total_download_bytes(&self) -> u64 {
        self.files
            .iter()
            .fold(0_u64, |total, file| total.saturating_add(file.size))
    }

    pub fn client_file_count(&self) -> usize {
        self.files
            .iter()
            .filter(|file| matches!(file.side, FileSide::Client | FileSide::Both))
            .count()
    }

    pub fn hashed_file_count(&self) -> usize {
        self.files
            .iter()
            .filter(|file| file.sha256.is_some() || file.sha1.is_some() || file.sha512.is_some())
            .count()
    }

    pub fn download_hosts(&self) -> Vec<String> {
        let mut hosts = BTreeSet::new();
        for file in &self.files {
            for download in &file.downloads {
                if let Ok(url) = reqwest::Url::parse(download)
                    && let Some(host) = url.host_str()
                {
                    hosts.insert(host.to_string());
                }
            }
        }
        hosts.into_iter().collect()
    }
}

fn normalized_owner_component(value: &str) -> String {
    let trimmed = value.trim();
    if !trimmed.is_empty()
        && trimmed.len() <= 96
        && trimmed
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b':'))
    {
        return trimmed.to_ascii_lowercase();
    }
    hex::encode(Sha256::digest(value.as_bytes()))
}

#[cfg(test)]
fn stable_pack_owner_id(
    descriptor: &PackDescriptor,
    pack_path: &Path,
    requested_owner: Option<&str>,
) -> Result<String> {
    pack_owner_with_cancel(descriptor, pack_path, requested_owner, &CancelToken::new())
}

fn pack_owner_with_cancel(
    descriptor: &PackDescriptor,
    pack_path: &Path,
    requested_owner: Option<&str>,
    cancel: &CancelToken,
) -> Result<String> {
    if let Some(requested) = requested_owner
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let requested = requested
            .strip_prefix("pack:source:")
            .or_else(|| requested.strip_prefix("pack:"))
            .unwrap_or(requested);
        return Ok(format!(
            "pack:source:{}",
            normalized_owner_component(requested)
        ));
    }

    match descriptor.format {
        PackFormat::Modrinth => {
            if let Some(project_id) = descriptor
                .project_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return Ok(format!(
                    "pack:modrinth:{}",
                    normalized_owner_component(project_id)
                ));
            }
        }
        PackFormat::CurseForge => {
            if let Some(project_id) = descriptor
                .project_id
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
            {
                return Ok(format!(
                    "pack:curseforge:{}",
                    normalized_owner_component(project_id)
                ));
            }
            let mut packages = descriptor
                .packages
                .iter()
                .map(|package| package.project_id)
                .collect::<Vec<_>>();
            packages.sort_unstable();
            packages.dedup();
            if packages.is_empty() {
                return Ok(format!(
                    "pack:zip:{}",
                    normalized_pack_content_sha256(pack_path, cancel)?
                ));
            }
            let mut hasher = Sha256::new();
            hasher.update(b"mossbridge-curseforge-owner-v2\0");
            for project_id in packages {
                hasher.update(project_id.to_le_bytes());
            }
            return Ok(format!(
                "pack:curseforge:{}",
                hex::encode(hasher.finalize())
            ));
        }
        PackFormat::CompleteZip | PackFormat::MultiMc => {}
    }

    Ok(format!(
        "pack:zip:{}",
        normalized_pack_content_sha256(pack_path, cancel)?
    ))
}

/// Hashes the logical ZIP content rather than the archive container. Two ZIPs
/// with identical entries but different compression/order therefore map to the
/// same conservative content-scoped owner.
fn normalized_pack_content_sha256(pack_path: &Path, cancel: &CancelToken) -> Result<String> {
    cancel.check()?;
    let file =
        File::open(pack_path).with_context(|| format!("无法打开整合包 {}", pack_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("无法读取 ZIP 结构 {}", pack_path.display()))?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        bail!("整合包条目数量超过上限，无法计算内容身份");
    }

    let mut names = archive.file_names().map(str::to_owned).collect::<Vec<_>>();
    names.sort_unstable();
    let mut buffer = [0_u8; 64 * 1024];

    let mut hasher = Sha256::new();
    hasher.update(b"mossbridge-pack-content-v1\0");
    for name in names {
        cancel.check()?;
        let mut entry = archive
            .by_name(&name)
            .with_context(|| format!("读取整合包条目 {name} 失败"))?;
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
        if entry.is_dir() {
            hasher.update([1_u8]);
            continue;
        }
        hasher.update([0_u8]);
        loop {
            cancel.check()?;
            let read = entry
                .read(&mut buffer)
                .with_context(|| format!("读取整合包条目内容 {name} 失败"))?;
            if read == 0 {
                break;
            }
            hasher.update(&buffer[..read]);
        }
    }
    Ok(hex::encode(hasher.finalize()))
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackInstallReport {
    #[serde(default)]
    pub snapshot_ready: bool,
    #[serde(default)]
    pub cached_files: u64,
    pub installed_files: usize,
    pub skipped_files: usize,
    pub downloaded_bytes: u64,
    pub override_files: usize,
    pub deleted_files: usize,
    pub protected_files: usize,
    pub conflict_files: usize,
}

#[derive(Clone)]
pub struct PackInstallOptions {
    pub wait_for_downloads: Option<crate::task::TaskContext>,
    pub curseforge_api_key: Option<String>,
    /// Only when the caller owns a freshly allocated instance. Never managed or updated.
    pub seed_bundled_worlds: bool,
    /// Stable publisher/catalog identity supplied by the caller. Display names
    /// must never be used as ownership keys.
    pub owner_id: Option<String>,
    /// Existing user-confirmed pack. Ordinary imports keep separate content identities.
    pub update_owner: Option<String>,
    pub protect_user_data: bool,
    pub protected_prefixes: Vec<String>,
}

impl Default for PackInstallOptions {
    fn default() -> Self {
        let options = UpdateOptions::default();
        Self {
            wait_for_downloads: None,
            curseforge_api_key: None,
            seed_bundled_worlds: false,
            owner_id: None,
            update_owner: None,
            protect_user_data: options.protect_user_data,
            protected_prefixes: options.protected_prefixes,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct PackInstallProgress<'a> {
    pub current: usize,
    pub total: usize,
    pub path: &'a str,
}

#[derive(Clone, Debug)]
pub struct PackExportOptions {
    pub name: String,
    pub version: String,
    pub game_version: String,
    pub loader: Option<LoaderRef>,
    pub server: Option<String>,
    pub server_name: Option<String>,
    pub auto_join: bool,
    pub include_user_files: bool,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackExportReport {
    pub file_count: usize,
    pub bytes: u64,
    pub path: String,
}

#[derive(Debug)]
struct ArchiveEntry {
    name: String,
    size: u64,
    is_dir: bool,
}

#[derive(Debug)]
struct InstallableOverride {
    archive_name: String,
    relative_path: String,
    size: u64,
}

#[derive(Debug)]
struct InstallFile {
    local_path: Option<PathBuf>,
    relative_path: String,
    size: u64,
    sha256: Option<String>,
    sha1: Option<String>,
    sha512: Option<String>,
    download_urls: Vec<String>,
    curseforge_protected: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModrinthIndex {
    format_version: u32,
    game: String,
    version_id: String,
    name: String,
    #[serde(default, alias = "project_id")]
    project_id: Option<String>,
    #[serde(default)]
    files: Vec<ModrinthFile>,
    #[serde(default)]
    dependencies: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModrinthFile {
    path: String,
    #[serde(default)]
    hashes: HashMap<String, String>,
    #[serde(default)]
    downloads: Vec<String>,
    #[serde(default)]
    file_size: u64,
    #[serde(default)]
    env: Option<ModrinthEnv>,
}

#[derive(Debug, Default, Deserialize)]
struct ModrinthEnv {
    client: Option<String>,
    server: Option<String>,
}

#[derive(Clone, Debug)]
struct ManifestLocation {
    path: String,
    root: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurseForgeManifest {
    manifest_type: String,
    manifest_version: u32,
    #[serde(default, alias = "project_id")]
    project_id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    version: String,
    minecraft: CurseForgeMinecraft,
    #[serde(default)]
    files: Vec<CurseForgeFile>,
    #[serde(default)]
    overrides: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurseForgeMinecraft {
    version: String,
    #[serde(default)]
    recommended_ram: Option<u32>,
    #[serde(default)]
    mod_loaders: Vec<CurseForgeLoader>,
    #[serde(default)]
    libraries: Vec<Value>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurseForgeLoader {
    id: String,
    #[serde(default)]
    primary: bool,
}

#[derive(Debug, Deserialize)]
struct CurseForgeFile {
    #[serde(rename = "projectID")]
    project_id: u64,
    #[serde(rename = "fileID")]
    file_id: u64,
    #[serde(default = "default_true")]
    required: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct MultiMcPack {
    #[serde(default = "default_multimc_format")]
    format_version: u32,
    #[serde(default)]
    components: Vec<MultiMcComponent>,
}

fn default_multimc_format() -> u32 {
    1
}

#[derive(Debug, Deserialize)]
struct MultiMcComponent {
    uid: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    important: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct VersionProfile {
    #[serde(default)]
    id: String,
    #[serde(default)]
    inherits_from: Option<String>,
    #[serde(rename = "type", default)]
    _kind: Option<String>,
    #[serde(default)]
    libraries: Vec<VersionLibrary>,
}

#[derive(Debug, Deserialize)]
struct VersionLibrary {
    #[serde(default)]
    name: String,
}

#[derive(Debug, Default)]
struct ArchiveIndex {
    files: HashMap<String, u64>,
    dirs: HashSet<String>,
    top_level_dirs: Vec<String>,
}

impl ArchiveIndex {
    fn new(entries: &[ArchiveEntry]) -> Self {
        let mut index = Self::default();
        let mut top_level = BTreeSet::new();

        for entry in entries {
            if is_archive_junk(&entry.name) {
                continue;
            }

            let normalized = entry.name.to_lowercase();
            if entry.is_dir {
                let directory = normalized.trim_end_matches('/');
                add_directory_prefixes(&mut index.dirs, directory);
            } else {
                index.files.insert(normalized.clone(), entry.size);
                if let Some((parent, _)) = normalized.rsplit_once('/') {
                    add_directory_prefixes(&mut index.dirs, parent);
                }
            }

            if let Some((top, _)) = entry.name.split_once('/') {
                top_level.insert(top.to_string());
            }
        }

        index.top_level_dirs = top_level.into_iter().collect();
        index
    }

    fn has_dir(&self, root: &str, relative: &str) -> bool {
        self.dirs.contains(&join_lower(root, relative))
    }

    fn has_file(&self, root: &str, relative: &str) -> bool {
        self.files.contains_key(&join_lower(root, relative))
    }
}

fn add_directory_prefixes(dirs: &mut HashSet<String>, path: &str) {
    let mut current = String::new();
    for segment in path.split('/') {
        if segment.is_empty() {
            continue;
        }
        if !current.is_empty() {
            current.push('/');
        }
        current.push_str(segment);
        dirs.insert(current.clone());
    }
}

fn join_lower(root: &str, relative: &str) -> String {
    if root.is_empty() {
        relative.to_lowercase()
    } else {
        format!("{}/{}", root.to_lowercase(), relative.to_lowercase())
    }
}

fn is_archive_junk(name: &str) -> bool {
    name.split('/')
        .any(|segment| segment.eq_ignore_ascii_case("__MACOSX"))
        || name
            .rsplit('/')
            .next()
            .is_some_and(|file| file.eq_ignore_ascii_case(".DS_Store"))
}

#[derive(Clone, Debug)]
struct LayoutCandidate {
    root: String,
    score: u32,
    anchors: usize,
    markers: Vec<&'static str>,
}

pub fn inspect_pack(path: &Path) -> Result<PackDescriptor> {
    preflight_archive(path)?;
    let file = File::open(path).with_context(|| format!("无法打开整合包 {}", path.display()))?;
    let mut archive =
        ZipArchive::new(file).with_context(|| format!("无法读取 ZIP 结构 {}", path.display()))?;

    if archive.len() > MAX_ARCHIVE_ENTRIES {
        bail!(
            "压缩包包含 {} 个条目，超过识别上限 {}",
            archive.len(),
            MAX_ARCHIVE_ENTRIES
        );
    }

    let entries = scan_archive_entries(&mut archive)?;
    let index = ArchiveIndex::new(&entries);

    let modrinth = single_rooted_manifest(&entries, MODRINTH_INDEX)?;
    let multimc = single_rooted_manifest(&entries, MULTIMC_MANIFEST)?;
    let curseforge = load_curseforge_manifests(&mut archive, &entries)?;

    let hmcl = hmcl_manifest(&entries, &index)?;
    let signature_count = usize::from(hmcl.is_some())
        + usize::from(modrinth.is_some())
        + usize::from(!curseforge.is_empty())
        + usize::from(multimc.is_some());
    if signature_count > 1 {
        bail!("压缩包同时包含多种整合包清单，无法确定有效格式");
    }

    if let Some(location) = modrinth {
        return parse_modrinth_pack(&mut archive, &entries, &location);
    }
    if let Some((location, manifest)) = curseforge.into_iter().next() {
        return parse_curseforge_pack(&mut archive, &entries, path, &location, manifest);
    }
    if let Some(location) = multimc {
        return parse_multimc_pack(&mut archive, &entries, &index, path, &location);
    }

    if let Some(location) = hmcl {
        return parse_hmcl(&mut archive, &entries, &index, &location, path);
    }
    parse_complete_zip(&mut archive, &entries, &index, path)
}

fn parse_modrinth_pack(
    archive: &mut ZipArchive<File>,
    entries: &[ArchiveEntry],
    location: &ManifestLocation,
) -> Result<PackDescriptor> {
    let index = read_modrinth_index(archive, &location.path)?;

    if index.format_version != 1 {
        bail!(
            "不支持的 Modrinth 清单版本 {}，当前仅支持 formatVersion 1",
            index.format_version
        );
    }
    if index.game != "minecraft" {
        bail!("整合包目标游戏为 {}，不是 Minecraft", index.game);
    }

    let name = index.name.trim();
    if name.is_empty() {
        bail!("Modrinth 清单缺少整合包名称");
    }
    let version = index.version_id.trim();
    if version.is_empty() {
        bail!("Modrinth 清单缺少整合包版本号");
    }
    let project_id = index
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);

    let mut warnings = Vec::new();
    let mut missing = Vec::new();
    let files = parse_pack_files(index.files, &mut warnings)?;
    let overrides = collect_overrides(entries, &location.root)?;
    let (server, server_name, auto_join) =
        read_pack_server_metadata(archive, entries, &mut warnings);
    let (game_version, loader) =
        resolve_dependencies(&index.dependencies, &mut warnings, &mut missing)?;

    if files.is_empty() {
        warnings.push("清单没有远程下载文件，只能依赖 overrides 内容".to_string());
    }

    let mut evidence = vec![
        format!("发现 {}", location.path),
        "formatVersion = 1".to_string(),
        "game = minecraft".to_string(),
    ];
    if let Some(loader) = &loader {
        evidence.push(format!("加载器依赖 = {:?} {}", loader.kind, loader.version));
    } else if game_version.is_some() {
        evidence.push("未声明加载器依赖，按 Vanilla 处理".to_string());
    }
    if !overrides.is_empty() {
        evidence.push(format!("发现 {} 个 overrides 文件", overrides.len()));
    }
    if let Some(server) = &server {
        evidence.push(format!("整合包内置服务器地址 = {server}"));
    }

    let mut confidence = 1.0_f32;
    confidence -= missing.len() as f32 * 0.25;
    if !warnings.is_empty() {
        confidence -= 0.02;
    }
    let auto_join = auto_join.unwrap_or(server.is_some());

    Ok(PackDescriptor {
        format: PackFormat::Modrinth,
        recommended_memory_mb: None,
        name: name.to_string(),
        version: version.to_string(),
        project_id,
        game_version,
        loader,
        server,
        server_name,
        auto_join,
        files,
        overrides,
        packages: Vec::new(),
        content: Vec::new(),
        embedded_file_count: 0,
        embedded_bytes: 0,
        confidence: confidence.clamp(0.2, 1.0),
        evidence,
        missing,
        warnings,
    })
}

fn load_curseforge_manifests(
    archive: &mut ZipArchive<File>,
    entries: &[ArchiveEntry],
) -> Result<Vec<(ManifestLocation, CurseForgeManifest)>> {
    let mut manifests = Vec::new();
    for location in rooted_manifest_locations(entries, CURSEFORGE_MANIFEST) {
        if let Some(manifest) = read_curseforge_manifest(archive, &location)? {
            manifests.push((location, manifest));
        }
    }

    if manifests.len() > 1 {
        bail!("压缩包包含多个 CurseForge {CURSEFORGE_MANIFEST}，无法确定有效清单");
    }
    Ok(manifests)
}

fn read_curseforge_manifest(
    archive: &mut ZipArchive<File>,
    location: &ManifestLocation,
) -> Result<Option<CurseForgeManifest>> {
    let value: Value =
        read_json_entry(archive, &location.path, MAX_MANIFEST_BYTES, &location.path)?;
    let Some(object) = value.as_object() else {
        return Ok(None);
    };

    let manifest_type = object.get("manifestType").and_then(Value::as_str);
    let looks_like_curseforge = manifest_type.is_some()
        || object.get("manifestVersion").is_some()
        || (object.get("minecraft").is_some() && object.get("files").is_some());
    if !looks_like_curseforge {
        return Ok(None);
    }
    if let Some(kind) = manifest_type
        && kind != "minecraftModpack"
    {
        bail!(
            "{} 的 manifestType 为 {kind}，不是 CurseForge 整合包",
            location.path
        );
    }

    let manifest = serde_json::from_value(value)
        .with_context(|| format!("{} 不是有效的 CurseForge 清单", location.path))?;
    Ok(Some(manifest))
}

fn parse_curseforge_pack(
    archive: &mut ZipArchive<File>,
    entries: &[ArchiveEntry],
    path: &Path,
    location: &ManifestLocation,
    manifest: CurseForgeManifest,
) -> Result<PackDescriptor> {
    if manifest.manifest_type != "minecraftModpack" {
        bail!("{} 的 manifestType 不是 minecraftModpack", location.path);
    }
    if manifest.manifest_version != 1 {
        bail!(
            "不支持的 CurseForge manifestVersion {}，当前仅支持 1",
            manifest.manifest_version
        );
    }
    let project_id = manifest
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);

    let minecraft_version = manifest.minecraft.version.trim();
    if minecraft_version.is_empty() {
        bail!("CurseForge 清单缺少 minecraft.version");
    }
    let minecraft_version = minecraft_version.to_string();

    let mut warnings = Vec::new();
    let mut missing = Vec::new();
    let loader_count = manifest.minecraft.mod_loaders.len();
    let primary_count = manifest
        .minecraft
        .mod_loaders
        .iter()
        .filter(|loader| loader.primary)
        .count();
    let loader = if loader_count == 0 {
        warnings.push("CurseForge 清单未声明加载器，按 Vanilla 处理".to_string());
        None
    } else {
        let selected = match (primary_count, loader_count) {
            (1, _) => manifest
                .minecraft
                .mod_loaders
                .iter()
                .find(|loader| loader.primary)
                .expect("primary loader should exist"),
            (0, 1) => &manifest.minecraft.mod_loaders[0],
            (0, _) => bail!("CurseForge 清单声明了多个加载器但没有 primary，无法确定启动环境"),
            _ => bail!("CurseForge 清单声明了多个 primary 加载器，无法确定启动环境"),
        };
        let id = selected.id.trim();
        if id.is_empty() {
            bail!("CurseForge 加载器 ID 为空");
        }
        let loader = parse_loader_id(id, Some(&minecraft_version))?;
        if !selected.primary {
            warnings.push("唯一加载器没有标注 primary，已按默认加载器处理".to_string());
        }
        if loader_count > 1 {
            warnings.push(format!(
                "清单声明了 {loader_count} 个加载器，使用 primary 项 {}",
                selected.id
            ));
        }
        Some(loader)
    };

    if !manifest.minecraft.libraries.is_empty() {
        warnings.push(format!(
            "清单声明了 {} 个额外 minecraft.libraries，当前仅识别",
            manifest.minecraft.libraries.len()
        ));
        missing.push("minecraft.libraries".to_string());
    }

    if manifest.files.len() > MAX_PACK_FILES {
        bail!(
            "CurseForge 清单包含 {} 个文件引用，超过识别上限 {}",
            manifest.files.len(),
            MAX_PACK_FILES
        );
    }

    let mut packages = Vec::with_capacity(manifest.files.len());
    let mut projects = HashSet::new();
    let mut files = HashSet::new();
    let mut optional = 0_usize;
    for file in manifest.files {
        if file.project_id == 0 || file.file_id == 0 {
            bail!("CurseForge 清单包含无效的 projectID/fileID");
        }
        if !projects.insert(file.project_id) {
            bail!("CurseForge 清单包含重复 projectID {}", file.project_id);
        }
        if !files.insert(file.file_id) {
            bail!("CurseForge 清单包含重复 fileID {}", file.file_id);
        }
        if !file.required {
            optional += 1;
        }
        packages.push(PackPackage {
            project_id: file.project_id,
            file_id: file.file_id,
            required: file.required,
        });
    }
    if optional > 0 {
        warnings.push(format!(
            "{optional} 个 CurseForge 文件为可选依赖，当前仅识别"
        ));
    }

    let overrides_dir = match manifest.overrides.as_deref() {
        None => "overrides".to_string(),
        Some(value) => {
            let value = value.trim().trim_matches('/');
            if value.is_empty() {
                bail!("CurseForge overrides 目录为空");
            }
            validate_relative_path(value, "CurseForge overrides 目录", false)?;
            value.to_string()
        }
    };
    let overrides = collect_overrides_in(entries, &location.root, &overrides_dir)?;
    let (server, server_name, auto_join) =
        read_pack_server_metadata(archive, entries, &mut warnings);

    let name = if manifest.name.trim().is_empty() {
        missing.push("name".to_string());
        archive_name(path, &location.root)
    } else {
        manifest.name.trim().to_string()
    };
    let version = if manifest.version.trim().is_empty() {
        missing.push("packVersion".to_string());
        "未标注".to_string()
    } else {
        manifest.version.trim().to_string()
    };

    if packages.iter().any(|p| p.required) {
        warnings.push("有 Key 时使用 CurseForge 官方 API，无 Key 时通过 MCIM 镜像解析项目与文件 ID（仅官方源模式需 Key）。受限文件按哈希查询 Modrinth，仍缺少的文件可放在系统下载文件夹或整合包旁。".to_string());
    }

    let mut evidence = vec![
        format!("发现 {}", location.path),
        "manifestType = minecraftModpack".to_string(),
        "manifestVersion = 1".to_string(),
        format!("minecraft.version = {minecraft_version}"),
    ];
    if let Some(loader) = &loader {
        evidence.push(format!("modLoaders = {:?} {}", loader.kind, loader.version));
    }
    if !packages.is_empty() {
        evidence.push(format!(
            "发现 {} 个 CurseForge projectID/fileID 引用",
            packages.len()
        ));
    }
    if !overrides.is_empty() {
        evidence.push(format!(
            "发现 {} 个 {overrides_dir} 覆盖文件",
            overrides.len()
        ));
    }
    if let Some(server) = &server {
        evidence.push(format!("整合包内置服务器地址 = {server}"));
    }

    let mut confidence = 0.95_f32 - missing.len() as f32 * 0.1;
    if !warnings.is_empty() {
        confidence -= 0.03;
    }
    let auto_join = auto_join.unwrap_or(server.is_some());

    Ok(PackDescriptor {
        format: PackFormat::CurseForge,
        recommended_memory_mb: manifest
            .minecraft
            .recommended_ram
            .filter(|n| (512..=65536).contains(n)),
        name,
        version,
        project_id,
        game_version: Some(minecraft_version),
        loader,
        server,
        server_name,
        auto_join,
        files: Vec::new(),
        overrides,
        packages,
        content: Vec::new(),
        embedded_file_count: 0,
        embedded_bytes: 0,
        confidence: confidence.clamp(0.3, 1.0),
        evidence,
        missing,
        warnings,
    })
}

fn parse_multimc_pack(
    archive: &mut ZipArchive<File>,
    entries: &[ArchiveEntry],
    index: &ArchiveIndex,
    path: &Path,
    location: &ManifestLocation,
) -> Result<PackDescriptor> {
    let pack: MultiMcPack =
        read_json_entry(archive, &location.path, MAX_MANIFEST_BYTES, &location.path)?;
    if pack.format_version != 1 {
        bail!(
            "不支持的 MultiMC formatVersion {}，当前仅支持 1",
            pack.format_version
        );
    }
    if pack.components.is_empty() {
        bail!("{} 没有 components", location.path);
    }

    let mut game_version = None;
    let mut loaders = Vec::new();
    let mut unknown_components = Vec::new();
    for component in &pack.components {
        let uid = component.uid.trim().to_ascii_lowercase();
        let version = component.version.trim();
        match uid.as_str() {
            "net.minecraft" => {
                if version.is_empty() {
                    bail!("MultiMC net.minecraft 组件缺少版本号");
                }
                if game_version.replace(version.to_string()).is_some() {
                    bail!("MultiMC 实例包含多个 net.minecraft 组件");
                }
            }
            "net.neoforged" | "net.neoforged.neoforge" => loaders.push(LoaderRef {
                kind: LoaderKind::NeoForge,
                version: version.to_string(),
            }),
            "net.minecraftforge" => loaders.push(LoaderRef {
                kind: LoaderKind::Forge,
                version: version.to_string(),
            }),
            "net.fabricmc.fabric-loader" => loaders.push(LoaderRef {
                kind: LoaderKind::Fabric,
                version: version.to_string(),
            }),
            "org.quiltmc.quilt-loader" => loaders.push(LoaderRef {
                kind: LoaderKind::Quilt,
                version: version.to_string(),
            }),
            _ if component.important => unknown_components.push(component.uid.clone()),
            _ => {}
        }
    }

    let game_version = game_version.context("MultiMC 实例缺少 net.minecraft 组件")?;
    if loaders.len() > 1 {
        bail!("MultiMC 实例包含多个加载器组件，无法确定启动环境");
    }
    if loaders.iter().any(|loader| loader.version.is_empty()) {
        bail!("MultiMC 加载器组件缺少版本号");
    }
    let loader = loaders.into_iter().next();

    let has_instance = entries.iter().any(|entry| {
        !entry.is_dir
            && entry
                .name
                .eq_ignore_ascii_case(&join_display(&location.root, MULTIMC_INSTANCE))
    });
    let has_minecraft = index.has_dir(&location.root, "minecraft");
    let has_dot_minecraft = index.has_dir(&location.root, ".minecraft");
    if has_minecraft && has_dot_minecraft {
        bail!("MultiMC 实例同时包含 minecraft 和 .minecraft，无法确定游戏目录");
    }
    let embedded_root = if has_minecraft {
        join_display(&location.root, "minecraft")
    } else if has_dot_minecraft {
        join_display(&location.root, ".minecraft")
    } else {
        location.root.clone()
    };
    let (content, embedded_file_count, embedded_bytes) = summarize_content(entries, &embedded_root);

    let name = read_instance_name(archive, &location.root)?
        .unwrap_or_else(|| archive_name(path, &location.root));
    let mut warnings = Vec::new();
    let mut missing = vec!["packVersion".to_string()];
    let (server, server_name, auto_join) =
        read_pack_server_metadata(archive, entries, &mut warnings);
    if !has_instance {
        warnings.push("缺少 instance.cfg，可能不是完整的 MultiMC / Prism 实例".to_string());
    }
    if loader.is_none() {
        missing.push("loader".to_string());
        warnings.push("mmc-pack.json 未声明加载器组件，按 Vanilla 处理".to_string());
    }
    if !unknown_components.is_empty() {
        warnings.push(format!(
            "存在未识别的 MultiMC 组件：{}",
            unknown_components.join(", ")
        ));
    }
    if !has_minecraft && !has_dot_minecraft {
        missing.push("gameDirectory".into());
    }
    if !unknown_components.is_empty() {
        missing.push("unsupportedComponent".into());
    }
    warnings.push("仅导入游戏内容，不执行启动脚本，不迁移账户、运行库和个人存档。".into());

    let mut evidence = vec![
        format!("发现 {}", location.path),
        format!("formatVersion = {}", pack.format_version),
        format!("net.minecraft = {game_version}"),
        format!("包内 {embedded_file_count} 个文件，共 {embedded_bytes} 字节"),
    ];
    if let Some(loader) = &loader {
        evidence.push(format!("加载器组件 = {:?} {}", loader.kind, loader.version));
    }
    if let Some(server) = &server {
        evidence.push(format!("实例内置服务器地址 = {server}"));
    }

    let mut confidence = 0.9_f32;
    if loader.is_none() {
        confidence -= 0.15;
    }
    if !has_instance {
        confidence -= 0.05;
    }
    if !warnings.is_empty() {
        confidence -= 0.03;
    }
    let auto_join = auto_join.unwrap_or(server.is_some());

    Ok(PackDescriptor {
        format: PackFormat::MultiMc,
        recommended_memory_mb: None,
        name,
        version: "未标注".to_string(),
        project_id: None,
        game_version: Some(game_version),
        loader,
        server,
        server_name,
        auto_join,
        files: Vec::new(),
        overrides: Vec::new(),
        packages: Vec::new(),
        content,
        embedded_file_count,
        embedded_bytes,
        confidence: confidence.clamp(0.3, 1.0),
        evidence,
        missing,
        warnings,
    })
}

fn hmcl_manifest(
    entries: &[ArchiveEntry],
    index: &ArchiveIndex,
) -> Result<Option<ManifestLocation>> {
    let mut manifests = rooted_manifest_locations(entries, "modpack.json")
        .into_iter()
        .filter(|m| index.has_file(&m.root, "minecraft/pack.json"));
    let first = manifests.next();
    if manifests.next().is_some() {
        bail!("存在多个 HMCL 清单");
    }
    Ok(first)
}

fn parse_hmcl(
    archive: &mut ZipArchive<File>,
    entries: &[ArchiveEntry],
    index: &ArchiveIndex,
    location: &ManifestLocation,
    path: &Path,
) -> Result<PackDescriptor> {
    let root = join_display(&location.root, "minecraft");
    if looks_like_server_directory(index, &root) {
        bail!("HMCL 包包含服务端目录");
    }
    let meta: Value = read_json_entry(
        archive,
        &location.path,
        MAX_MANIFEST_BYTES,
        "HMCL modpack.json",
    )?;
    let game: Value = read_json_entry(
        archive,
        &join_display(&root, "pack.json"),
        MAX_VERSION_PROFILE_BYTES,
        "HMCL pack.json",
    )?;
    let version = game["jar"]
        .as_str()
        .or_else(|| game["inheritsFrom"].as_str())
        .filter(|v| is_minecraft_version(v))
        .context("HMCL 未声明可识别的 Minecraft 版本")?;
    let mut loader = None;
    for layer in std::iter::once(&game).chain(game["patches"].as_array().into_iter().flatten()) {
        let libs: Vec<VersionLibrary> = serde_json::from_value(
            layer
                .get("libraries")
                .cloned()
                .unwrap_or_else(|| serde_json::json!([])),
        )?;
        let patch = match (layer["id"].as_str(), layer["version"].as_str()) {
            (Some(id @ ("forge" | "neoforge" | "fabric" | "quilt")), Some(v)) => {
                Some(parse_loader_id(&format!("{id}-{v}"), Some(version))?)
            }
            _ => None,
        };
        if let Some(mut found) = patch.or_else(|| loader_from_libraries(&libs)) {
            if found.kind == LoaderKind::Forge
                && let Some(v) = found.version.strip_prefix(&format!("{version}-"))
            {
                found.version = v.to_owned();
            }
            if loader.as_ref().is_some_and(|prev| prev != &found) {
                bail!("HMCL 清单有冲突的加载器");
            }
            loader = Some(found);
        }
    }
    let (content, embedded_file_count, embedded_bytes) = summarize_content(entries, &root);
    Ok(PackDescriptor {
        format: PackFormat::CompleteZip,
        recommended_memory_mb: None,
        name: meta["name"]
            .as_str()
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| archive_name(path, &location.root)),
        version: meta["version"].as_str().unwrap_or("未标注").into(),
        project_id: None,
        game_version: Some(version.to_owned()),
        loader,
        server: None,
        server_name: None,
        auto_join: false,
        files: vec![],
        overrides: vec![],
        packages: vec![],
        content,
        embedded_file_count,
        embedded_bytes,
        confidence: 0.95,
        evidence: vec!["HMCL modpack.json + minecraft/pack.json".into()],
        missing: vec![],
        warnings: vec![
            "HMCL 导出包仅迁移游戏内容，忽略原启动器参数、脚本、账户与个人存档。".into(),
        ],
    })
}

fn parse_complete_zip(
    archive: &mut ZipArchive<File>,
    entries: &[ArchiveEntry],
    index: &ArchiveIndex,
    path: &Path,
) -> Result<PackDescriptor> {
    if looks_like_server_directory(index, "") {
        bail!("这是 Minecraft 服务端目录，不是客户端整合包");
    }
    let Some(layout) = detect_layout(index)? else {
        bail!(
            "无法识别为 Minecraft 整合包：未发现 Modrinth、CurseForge、MultiMC 清单或可导入的游戏目录"
        );
    };
    if looks_like_server_directory(index, &layout.root) {
        bail!("这是 Minecraft 服务端目录，不是客户端整合包");
    }

    let (content, embedded_file_count, embedded_bytes) = summarize_content(entries, &layout.root);
    if embedded_file_count == 0 {
        bail!("整合包中没有可导入的文件");
    }

    let mut warnings = Vec::new();
    let mut missing = vec!["packVersion".to_string()];
    let (server, server_name, auto_join) =
        read_pack_server_metadata(archive, entries, &mut warnings);
    let (game_version, loader, profile_count, vanilla_confirmed) =
        infer_complete_zip_metadata(archive, entries, index, &layout.root, &mut warnings);
    if game_version.is_none() {
        missing.push("minecraftVersion".to_string());
    }
    if loader.is_none() && !vanilla_confirmed {
        missing.push("loader".to_string());
    }
    if game_version.is_some() {
        warnings.push(
            "完整实例 ZIP 将导入客户端内容；共享 versions/libraries/assets 由启动器重新准备"
                .to_string(),
        );
    }

    let mut evidence = vec![
        format!("发现完整游戏目录特征：{}", layout.markers.join(", ")),
        format!("包内 {embedded_file_count} 个文件，共 {embedded_bytes} 字节"),
    ];
    if !layout.root.is_empty() {
        evidence.push(format!("已剥离顶层目录 {}", layout.root));
    }
    if profile_count > 0 {
        evidence.push(format!(
            "发现 {profile_count} 个 versions/<id>/<id>.json 版本清单"
        ));
    }
    if let Some(game_version) = &game_version {
        evidence.push(format!("推断 Minecraft 版本 = {game_version}"));
    }
    if let Some(loader) = &loader {
        evidence.push(format!("推断加载器 = {:?} {}", loader.kind, loader.version));
    } else if vanilla_confirmed {
        evidence.push("版本清单未声明加载器，按 Vanilla 处理".to_string());
    }
    if let Some(server) = &server {
        evidence.push(format!("完整实例内置服务器地址 = {server}"));
    }

    let mut confidence = 0.5_f32;
    if game_version.is_some() {
        confidence += 0.2;
    } else {
        confidence -= 0.15;
    }
    if loader.is_some() {
        confidence += 0.15;
    } else if !vanilla_confirmed {
        confidence -= 0.15;
    }
    if profile_count > 0 {
        confidence += 0.05;
    }
    if !warnings.is_empty() {
        confidence -= 0.03;
    }
    let auto_join = auto_join.unwrap_or(server.is_some());

    Ok(PackDescriptor {
        format: PackFormat::CompleteZip,
        recommended_memory_mb: None,
        name: archive_name(path, &layout.root),
        version: "未标注".to_string(),
        project_id: None,
        game_version,
        loader,
        server,
        server_name,
        auto_join,
        files: Vec::new(),
        overrides: Vec::new(),
        packages: Vec::new(),
        content,
        embedded_file_count,
        embedded_bytes,
        confidence: confidence.clamp(0.2, 0.95),
        evidence,
        missing,
        warnings,
    })
}

fn infer_complete_zip_metadata(
    archive: &mut ZipArchive<File>,
    entries: &[ArchiveEntry],
    index: &ArchiveIndex,
    root: &str,
    warnings: &mut Vec<String>,
) -> (Option<String>, Option<LoaderRef>, usize, bool) {
    let profiles = collect_version_profiles(archive, entries, root, warnings);
    let mut game_versions = BTreeSet::new();
    let mut loader_map = BTreeMap::new();

    for (directory, profile) in &profiles {
        let (game_version, loader) = infer_version_profile(profile, directory);
        if let Some(game_version) = game_version {
            game_versions.insert(game_version);
        }
        if let Some(loader) = loader {
            loader_map.insert(format!("{:?}:{}", loader.kind, loader.version), loader);
        }
    }

    let game_version = if game_versions.len() == 1 {
        game_versions.into_iter().next()
    } else {
        if game_versions.len() > 1 {
            warnings.push(format!(
                "发现多个 Minecraft 版本：{}",
                game_versions.into_iter().collect::<Vec<_>>().join(", ")
            ));
        }
        None
    };

    let loader_count = loader_map.len();
    let mut loader_values = loader_map.into_values();
    let loader = if loader_count == 1 {
        loader_values.next()
    } else {
        None
    };

    if loader_count > 1 {
        warnings.push("发现多个加载器版本，需要用户确认".to_string());
    }
    if profiles.is_empty() {
        warnings.push("未找到 versions/<id>/<id>.json，无法推断版本和加载器".to_string());
    } else if loader_count == 0 {
        if index.has_dir(root, "mods") {
            warnings.push("版本清单未声明加载器，但存在 mods 目录，加载器需要确认".to_string());
        } else {
            warnings.push("版本清单未声明加载器，且没有 mods 目录，按 Vanilla 处理".to_string());
        }
    }

    let vanilla_confirmed =
        !profiles.is_empty() && loader_count == 0 && !index.has_dir(root, "mods");
    (game_version, loader, profiles.len(), vanilla_confirmed)
}

fn collect_version_profiles(
    archive: &mut ZipArchive<File>,
    entries: &[ArchiveEntry],
    root: &str,
    warnings: &mut Vec<String>,
) -> Vec<(String, VersionProfile)> {
    let mut profiles = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| !entry.is_dir && !is_archive_junk(&entry.name))
    {
        let Some(relative) = strip_layout_root(&entry.name, root) else {
            continue;
        };
        let mut parts = relative.split('/');
        let Some(versions) = parts.next() else {
            continue;
        };
        if !versions.eq_ignore_ascii_case("versions") {
            continue;
        }
        let Some(directory) = parts.next() else {
            continue;
        };
        let Some(file) = parts.next() else {
            continue;
        };
        if parts.next().is_some() || !file.eq_ignore_ascii_case(&format!("{directory}.json")) {
            continue;
        }
        if profiles.len() >= MAX_VERSION_PROFILES {
            warnings.push(format!(
                "版本清单超过 {MAX_VERSION_PROFILES} 个，后续已跳过"
            ));
            break;
        }
        if entry.size > MAX_VERSION_PROFILE_BYTES {
            warnings.push(format!("版本 JSON {} 超过识别上限，已跳过", entry.name));
            continue;
        }

        match read_json_entry::<VersionProfile>(
            archive,
            &entry.name,
            MAX_VERSION_PROFILE_BYTES,
            "版本 JSON",
        ) {
            Ok(profile) => {
                if !profile.id.trim().is_empty()
                    && !profile.id.trim().eq_ignore_ascii_case(directory)
                {
                    warnings.push(format!(
                        "版本 JSON id {} 与目录名 {} 不一致",
                        profile.id, directory
                    ));
                }
                profiles.push((directory.to_string(), profile));
            }
            Err(error) => warnings.push(format!("无法解析版本 JSON {}：{error:#}", entry.name)),
        }
    }
    profiles
}

fn infer_version_profile(
    profile: &VersionProfile,
    directory: &str,
) -> (Option<String>, Option<LoaderRef>) {
    let id = if profile.id.trim().is_empty() {
        directory
    } else {
        profile.id.trim()
    };
    let game_version = profile
        .inherits_from
        .as_deref()
        .filter(|value| is_minecraft_version(value))
        .map(str::to_string)
        .or_else(|| is_minecraft_version(id).then(|| id.to_string()))
        .or_else(|| find_minecraft_version_in(id));
    let loader = loader_from_libraries(&profile.libraries).or_else(|| loader_from_profile_id(id));
    (game_version, loader)
}

fn loader_from_libraries(libraries: &[VersionLibrary]) -> Option<LoaderRef> {
    for library in libraries {
        let mut parts = library.name.split(':');
        let Some(group) = parts.next() else {
            continue;
        };
        let Some(artifact) = parts.next() else {
            continue;
        };
        let Some(version) = parts.next() else {
            continue;
        };
        let version = version.trim();
        if version.is_empty() {
            continue;
        }
        let kind = match (
            group.to_ascii_lowercase().as_str(),
            artifact.to_ascii_lowercase().as_str(),
        ) {
            ("net.neoforged", "forge" | "neoforge") => LoaderKind::NeoForge,
            ("net.minecraftforge", "forge" | "fmlloader") => LoaderKind::Forge,
            ("net.fabricmc", "fabric-loader") => LoaderKind::Fabric,
            ("org.quiltmc", "quilt-loader") => LoaderKind::Quilt,
            _ => continue,
        };
        return Some(LoaderRef {
            kind,
            version: version.to_string(),
        });
    }
    None
}

fn loader_from_profile_id(id: &str) -> Option<LoaderRef> {
    let lower = id.to_ascii_lowercase();
    let (marker, kind) = if lower.contains("neoforge") {
        ("neoforge", LoaderKind::NeoForge)
    } else if lower.contains("quilt-loader") {
        ("quilt-loader", LoaderKind::Quilt)
    } else if lower.contains("fabric-loader") {
        ("fabric-loader", LoaderKind::Fabric)
    } else if lower.contains("forge") {
        ("forge", LoaderKind::Forge)
    } else if lower.contains("quilt") {
        ("quilt", LoaderKind::Quilt)
    } else if lower.contains("fabric") {
        ("fabric", LoaderKind::Fabric)
    } else {
        return None;
    };

    let index = lower.find(marker)?;
    let suffix = &id[index + marker.len()..];
    let version = suffix
        .trim_start_matches(['-', '_'])
        .split(['-', '_', '+'])
        .find(|segment| !segment.is_empty())?;
    Some(LoaderRef {
        kind,
        version: version.to_string(),
    })
}

fn parse_loader_id(id: &str, game_version: Option<&str>) -> Result<LoaderRef> {
    let (prefix, mut version) = id
        .split_once('-')
        .with_context(|| format!("加载器 ID {id} 缺少版本号"))?;
    let kind = match prefix.to_ascii_lowercase().as_str() {
        "neoforge" => LoaderKind::NeoForge,
        "forge" => LoaderKind::Forge,
        "fabric" => LoaderKind::Fabric,
        "quilt" => LoaderKind::Quilt,
        other => bail!("不支持的加载器 {other}"),
    };
    if let Some(game_version) = game_version
        && let Some(rest) = version.strip_prefix(&format!("{game_version}-"))
        && !rest.is_empty()
    {
        version = rest;
    }
    if version.trim().is_empty() {
        bail!("加载器 {id} 缺少版本号");
    }
    Ok(LoaderRef {
        kind,
        version: version.trim().to_string(),
    })
}

fn is_minecraft_version(value: &str) -> bool {
    let mut parts = value.split('.');
    if parts.next() != Some("1") {
        return false;
    }
    let mut segments = 1_usize;
    for part in parts {
        if part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()) {
            return false;
        }
        segments += 1;
    }
    (2..=3).contains(&segments)
}

fn find_minecraft_version_in(value: &str) -> Option<String> {
    value
        .split(['-', '_', '+'])
        .find(|token| is_minecraft_version(token))
        .map(str::to_string)
}

const LAYOUT_MARKERS: &[(&str, u32, bool, bool)] = &[
    ("versions", 3, true, true),
    ("libraries", 3, true, true),
    ("mods", 2, true, true),
    ("config", 2, true, true),
    ("options.txt", 2, true, false),
    ("mmc-pack.json", 2, true, false),
    ("instance.cfg", 2, true, false),
    ("assets", 2, false, true),
    ("servers.dat", 1, false, false),
    ("resourcepacks", 1, false, true),
    ("shaderpacks", 1, false, true),
    ("saves", 1, false, true),
    ("logs", 1, false, true),
    ("crash-reports", 1, false, true),
    ("launcher_profiles.json", 1, false, false),
    ("usercache.json", 1, false, false),
];

fn detect_layout(index: &ArchiveIndex) -> Result<Option<LayoutCandidate>> {
    let mut scored = layout_candidates(index)
        .into_iter()
        .filter_map(|root| score_layout(index, &root))
        .collect::<Vec<_>>();
    if scored.is_empty() {
        return Ok(None);
    }

    scored.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| right.anchors.cmp(&left.anchors))
            .then_with(|| left.root.cmp(&right.root))
    });
    let best = scored[0].clone();
    if scored.len() > 1 {
        bail!("压缩包包含多个可能的游戏目录，无法确定有效根目录");
    }
    Ok(Some(best))
}

fn layout_candidates(index: &ArchiveIndex) -> Vec<String> {
    let mut candidates = BTreeSet::new();
    candidates.insert(String::new());

    for special in [".minecraft", "minecraft"] {
        if index.dirs.contains(special) {
            candidates.insert(special.to_string());
        }
    }

    for top in index.top_level_dirs.iter().take(256) {
        candidates.insert(top.clone());
        for special in [".minecraft", "minecraft"] {
            let nested = format!("{top}/{special}");
            if index.dirs.contains(&nested.to_lowercase()) {
                candidates.insert(nested);
            }
        }
    }

    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|candidate| seen.insert(candidate.to_lowercase()))
        .collect()
}

fn score_layout(index: &ArchiveIndex, root: &str) -> Option<LayoutCandidate> {
    let mut score = 0_u32;
    let mut anchors = 0_usize;
    let mut markers = Vec::new();
    for (relative, weight, anchor, is_dir) in LAYOUT_MARKERS {
        let present = if *is_dir {
            index.has_dir(root, relative)
        } else {
            index.has_file(root, relative)
        };
        if present {
            score += *weight;
            if *anchor {
                anchors += 1;
            }
            markers.push(*relative);
        }
    }
    if score < 2 || anchors == 0 {
        return None;
    }

    let has_game_root = ["versions", "libraries", "mods", "config", "options.txt"]
        .iter()
        .any(|relative| index.has_dir(root, relative) || index.has_file(root, relative));
    if !has_game_root
        && (index.has_file(root, "pack.mcmeta")
            || index.has_file(root, "fabric.mod.json")
            || index.has_file(root, "META-INF/mods.toml")
            || index.has_file(root, "META-INF/neoforge.mods.toml"))
    {
        return None;
    }

    Some(LayoutCandidate {
        root: root.to_string(),
        score,
        anchors,
        markers,
    })
}

fn looks_like_server_directory(index: &ArchiveIndex, root: &str) -> bool {
    index.has_file(root, "server.properties")
        && (index.has_file(root, "eula.txt") || index.has_dir(root, "world"))
}

fn strip_layout_root<'a>(name: &'a str, root: &str) -> Option<&'a str> {
    if root.is_empty() {
        return Some(name);
    }
    if name.len() <= root.len() {
        return None;
    }
    let prefix = name.get(..root.len())?;
    if !prefix.eq_ignore_ascii_case(root) {
        return None;
    }
    name.get(root.len()..)?.strip_prefix('/')
}

fn summarize_content(entries: &[ArchiveEntry], root: &str) -> (Vec<PackContent>, usize, u64) {
    let mut groups = BTreeMap::<String, (usize, u64)>::new();
    let mut total_count = 0_usize;
    let mut total_bytes = 0_u64;

    for entry in entries
        .iter()
        .filter(|entry| !entry.is_dir && !is_archive_junk(&entry.name))
    {
        let Some(relative) = strip_layout_root(&entry.name, root) else {
            continue;
        };
        if relative.is_empty() {
            continue;
        }
        let group = relative.split('/').next().unwrap_or(relative).to_string();
        let slot = groups.entry(group).or_default();
        slot.0 += 1;
        slot.1 = slot.1.saturating_add(entry.size);
        total_count += 1;
        total_bytes = total_bytes.saturating_add(entry.size);
    }

    let mut content = groups
        .into_iter()
        .map(|(path, (file_count, bytes))| PackContent {
            path,
            file_count,
            bytes,
        })
        .collect::<Vec<_>>();
    content.sort_by(|left, right| {
        right
            .bytes
            .cmp(&left.bytes)
            .then_with(|| right.file_count.cmp(&left.file_count))
            .then_with(|| left.path.cmp(&right.path))
    });

    if content.len() > 32 {
        let rest = content.split_off(31);
        let rest_count = rest.iter().map(|group| group.file_count).sum();
        let rest_bytes = rest
            .iter()
            .fold(0_u64, |total, group| total.saturating_add(group.bytes));
        content.push(PackContent {
            path: "(其他)".to_string(),
            file_count: rest_count,
            bytes: rest_bytes,
        });
    }

    (content, total_count, total_bytes)
}

fn join_display(root: &str, child: &str) -> String {
    if root.is_empty() {
        child.to_string()
    } else {
        format!("{root}/{child}")
    }
}

fn archive_name(path: &Path, layout_root: &str) -> String {
    if !layout_root.is_empty() {
        let top = layout_root.split('/').next().unwrap_or(layout_root).trim();
        let lower = top.to_ascii_lowercase();
        if !top.is_empty() && lower != ".minecraft" && lower != "minecraft" {
            return top.to_string();
        }
    }
    path.file_stem()
        .and_then(|stem| stem.to_str())
        .map(str::trim)
        .filter(|stem| !stem.is_empty())
        .unwrap_or("未命名整合包")
        .to_string()
}

fn read_instance_name(archive: &mut ZipArchive<File>, root: &str) -> Result<Option<String>> {
    let Some(text) = read_text_entry(
        archive,
        &join_display(root, MULTIMC_INSTANCE),
        MAX_INSTANCE_CONFIG_BYTES,
        MULTIMC_INSTANCE,
    )?
    else {
        return Ok(None);
    };

    for line in text.lines() {
        if let Some(value) = line.trim().strip_prefix("name=") {
            let value = value.trim();
            if !value.is_empty() {
                return Ok(Some(value.to_string()));
            }
        }
    }
    Ok(None)
}

fn read_json_entry<T: serde::de::DeserializeOwned>(
    archive: &mut ZipArchive<File>,
    path: &str,
    limit: u64,
    label: &str,
) -> Result<T> {
    let entry = archive
        .by_name(path)
        .with_context(|| format!("读取 {path} 失败"))?;
    if entry.size() > limit {
        bail!(
            "{label} 大小为 {} 字节，超过识别上限 {} 字节",
            entry.size(),
            limit
        );
    }

    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("解压 {path} 失败"))?;
    if bytes.len() as u64 > limit {
        bail!("{label} 解压后超过识别上限");
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(bytes).with_context(|| format!("{label} 不是有效的 JSON"))
}

fn read_pack_server_metadata(
    archive: &mut ZipArchive<File>,
    entries: &[ArchiveEntry],
    warnings: &mut Vec<String>,
) -> (Option<String>, Option<String>, Option<bool>) {
    let suffix = format!("/{PACK_METADATA_PATH}");
    let mut candidates = entries
        .iter()
        .filter(|entry| {
            !entry.is_dir && {
                let lower = entry.name.to_ascii_lowercase();
                lower == PACK_METADATA_PATH || lower.ends_with(&suffix)
            }
        })
        .collect::<Vec<_>>();
    if candidates.is_empty() {
        return (None, None, None);
    }
    candidates.sort_by_key(|entry| pack_server_metadata_priority(&entry.name));
    let candidate = candidates[0];
    if candidates.len() > 1 {
        warnings.push(format!(
            "发现 {} 个服务器元数据文件，使用 {}",
            candidates.len(),
            candidate.name
        ));
    }
    if candidate.size > MAX_PACK_METADATA_BYTES {
        warnings.push(format!(
            "服务器元数据 {} 超过 {} 字节，已忽略",
            candidate.name, MAX_PACK_METADATA_BYTES
        ));
        return (None, None, None);
    }

    let metadata: PackServerMetadata = match read_json_entry(
        archive,
        &candidate.name,
        MAX_PACK_METADATA_BYTES,
        "服务器元数据",
    ) {
        Ok(metadata) => metadata,
        Err(error) => {
            warnings.push(format!("无法读取服务器元数据 {}：{error}", candidate.name));
            return (None, None, None);
        }
    };
    if let Err(error) = validate_pack_server_metadata(&metadata) {
        warnings.push(format!(
            "服务器元数据 {} 未通过校验：{error}",
            candidate.name
        ));
        return (None, None, None);
    }

    let server_name = metadata
        .name
        .map(|name| name.trim().to_string())
        .filter(|name| !name.is_empty());
    (
        Some(metadata.server.trim().to_string()),
        server_name,
        Some(metadata.auto_join),
    )
}

fn pack_server_metadata_priority(name: &str) -> (u8, usize) {
    let lower = name.to_ascii_lowercase();
    let rank = if lower.ends_with(&format!("/overrides/{PACK_METADATA_PATH}")) {
        0
    } else if lower.ends_with(&format!("/client-overrides/{PACK_METADATA_PATH}")) {
        1
    } else if lower == PACK_METADATA_PATH {
        2
    } else {
        3
    };
    (rank, lower.matches('/').count())
}

fn read_text_entry(
    archive: &mut ZipArchive<File>,
    path: &str,
    limit: u64,
    label: &str,
) -> Result<Option<String>> {
    let entry = match archive.by_name(path) {
        Ok(entry) => entry,
        Err(_) => return Ok(None),
    };
    if entry.size() > limit {
        bail!(
            "{label} 大小为 {} 字节，超过识别上限 {} 字节",
            entry.size(),
            limit
        );
    }

    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("解压 {path} 失败"))?;
    if bytes.len() as u64 > limit {
        bail!("{label} 解压后超过识别上限");
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

#[derive(Debug)]
struct CentralDirectorySummary {
    entry_count: u64,
    size: u64,
    offset: u64,
}

fn preflight_archive(path: &Path) -> Result<()> {
    let mut file =
        File::open(path).with_context(|| format!("无法打开整合包 {}", path.display()))?;
    let file_len = file
        .metadata()
        .with_context(|| format!("无法读取整合包大小 {}", path.display()))?
        .len();
    let directory = locate_central_directory(&mut file, file_len)?;

    if directory.entry_count > MAX_ARCHIVE_ENTRIES as u64 {
        bail!(
            "压缩包包含 {} 个条目，超过识别上限 {}",
            directory.entry_count,
            MAX_ARCHIVE_ENTRIES
        );
    }
    if directory.size > MAX_CENTRAL_DIRECTORY_BYTES {
        bail!(
            "压缩包中央目录为 {} 字节，超过识别上限 {} 字节",
            directory.size,
            MAX_CENTRAL_DIRECTORY_BYTES
        );
    }
    let directory_end = directory
        .offset
        .checked_add(directory.size)
        .context("ZIP 中央目录范围溢出")?;
    if directory_end > file_len {
        bail!("ZIP 中央目录超出文件范围，压缩包可能已损坏");
    }

    scan_raw_central_directory(&mut file, &directory)
}

fn locate_central_directory(file: &mut File, file_len: u64) -> Result<CentralDirectorySummary> {
    if file_len < 22 {
        bail!("ZIP 文件过小，缺少中央目录结束记录");
    }

    let tail_len = file_len.min(22 + 0xFFFF) as usize;
    file.seek(SeekFrom::Start(file_len - tail_len as u64))
        .context("无法定位 ZIP 中央目录结束记录")?;
    let mut tail = vec![0_u8; tail_len];
    file.read_exact(&mut tail)
        .context("无法读取 ZIP 中央目录结束记录")?;

    for offset in (0..=tail_len - 22).rev() {
        if u32_at(&tail, offset)? != EOCD_SIGNATURE {
            continue;
        }

        let comment_len = usize::from(u16_at(&tail, offset + 20)?);
        if offset + 22 + comment_len != tail_len {
            continue;
        }

        let eocd = &tail[offset..offset + 22];
        let eocd_absolute = file_len - tail_len as u64 + offset as u64;
        return parse_central_directory(file, eocd, eocd_absolute, file_len);
    }

    bail!("ZIP 缺少有效的中央目录结束记录，压缩包可能已损坏")
}

fn parse_central_directory(
    file: &mut File,
    eocd: &[u8],
    eocd_absolute: u64,
    file_len: u64,
) -> Result<CentralDirectorySummary> {
    let disk_number = u32::from(u16_at(eocd, 4)?);
    let directory_disk = u32::from(u16_at(eocd, 6)?);
    let entries_on_disk = u64::from(u16_at(eocd, 8)?);
    let entry_count = u64::from(u16_at(eocd, 10)?);
    let directory_size = u64::from(u32_at(eocd, 12)?);
    let directory_offset = u64::from(u32_at(eocd, 16)?);

    let uses_zip64 = entries_on_disk == u64::from(u16::MAX)
        || entry_count == u64::from(u16::MAX)
        || directory_size == u64::from(u32::MAX)
        || directory_offset == u64::from(u32::MAX);
    if uses_zip64 {
        return read_zip64_central_directory(file, eocd_absolute, file_len);
    }

    if disk_number != 0 || directory_disk != 0 || entries_on_disk != entry_count {
        bail!("不支持分卷 ZIP 整合包");
    }

    Ok(CentralDirectorySummary {
        entry_count,
        size: directory_size,
        offset: directory_offset,
    })
}

fn read_zip64_central_directory(
    file: &mut File,
    eocd_absolute: u64,
    file_len: u64,
) -> Result<CentralDirectorySummary> {
    let locator_offset = eocd_absolute
        .checked_sub(20)
        .context("ZIP64 定位记录缺失")?;
    file.seek(SeekFrom::Start(locator_offset))
        .context("无法定位 ZIP64 中央目录结束记录")?;
    let mut locator = [0_u8; 20];
    file.read_exact(&mut locator)
        .context("无法读取 ZIP64 定位记录")?;
    if u32_at(&locator, 0)? != ZIP64_LOCATOR_SIGNATURE {
        bail!("ZIP64 定位记录签名无效");
    }

    let locator_disk = u32_at(&locator, 4)?;
    let zip64_eocd_offset = u64_at(&locator, 8)?;
    let total_disks = u32_at(&locator, 16)?;
    if locator_disk != 0 || total_disks > 1 {
        bail!("不支持分卷 ZIP64 整合包");
    }
    let zip64_end = zip64_eocd_offset
        .checked_add(56)
        .context("ZIP64 中央目录结束记录范围溢出")?;
    if zip64_end > file_len {
        bail!("ZIP64 中央目录结束记录超出文件范围");
    }

    file.seek(SeekFrom::Start(zip64_eocd_offset))
        .context("无法定位 ZIP64 中央目录结束记录")?;
    let mut eocd = [0_u8; 56];
    file.read_exact(&mut eocd)
        .context("无法读取 ZIP64 中央目录结束记录")?;
    if u32_at(&eocd, 0)? != ZIP64_EOCD_SIGNATURE {
        bail!("ZIP64 中央目录结束记录签名无效");
    }
    if u64_at(&eocd, 4)? < 44 {
        bail!("ZIP64 中央目录结束记录长度无效");
    }

    let disk_number = u32_at(&eocd, 16)?;
    let directory_disk = u32_at(&eocd, 20)?;
    let entries_on_disk = u64_at(&eocd, 24)?;
    let entry_count = u64_at(&eocd, 32)?;
    let directory_size = u64_at(&eocd, 40)?;
    let directory_offset = u64_at(&eocd, 48)?;
    if disk_number != 0 || directory_disk != 0 || entries_on_disk != entry_count {
        bail!("不支持分卷 ZIP64 整合包");
    }

    Ok(CentralDirectorySummary {
        entry_count,
        size: directory_size,
        offset: directory_offset,
    })
}

fn scan_raw_central_directory(file: &mut File, directory: &CentralDirectorySummary) -> Result<()> {
    file.seek(SeekFrom::Start(directory.offset))
        .context("无法定位 ZIP 中央目录")?;

    let mut seen_paths = HashSet::new();
    let mut consumed = 0_u64;
    for index in 0..directory.entry_count {
        let mut header = [0_u8; 46];
        file.read_exact(&mut header)
            .with_context(|| format!("无法读取 ZIP 中央目录条目 {index}"))?;
        if u32_at(&header, 0)? != CENTRAL_DIRECTORY_SIGNATURE {
            bail!("ZIP 中央目录条目 {index} 签名无效");
        }

        let name_len = usize::from(u16_at(&header, 28)?);
        let extra_len = usize::from(u16_at(&header, 30)?);
        let comment_len = usize::from(u16_at(&header, 32)?);
        if name_len == 0 {
            bail!("压缩包包含空路径条目");
        }
        if name_len > MAX_ENTRY_NAME_BYTES {
            bail!("压缩包条目名称超过识别上限 {} 字节", MAX_ENTRY_NAME_BYTES);
        }

        let record_size = 46_u64
            .checked_add(name_len as u64)
            .and_then(|size| size.checked_add(extra_len as u64))
            .and_then(|size| size.checked_add(comment_len as u64))
            .context("ZIP 中央目录条目长度溢出")?;
        let record_end = consumed
            .checked_add(record_size)
            .context("ZIP 中央目录条目范围溢出")?;
        if record_end > directory.size {
            bail!("ZIP 中央目录条目 {index} 超出目录范围");
        }

        let mut raw_name = vec![0_u8; name_len];
        file.read_exact(&mut raw_name)
            .with_context(|| format!("无法读取 ZIP 中央目录条目 {index} 的名称"))?;
        let name = String::from_utf8_lossy(&raw_name);
        validate_relative_path(&name, "压缩包条目", name.ends_with('/'))?;

        let normalized = name.trim_end_matches('/').to_lowercase();
        if !seen_paths.insert(normalized) {
            bail!("压缩包包含重复或大小写冲突条目：{name}");
        }

        let remainder = u64::from(u16_at(&header, 30)?) + u64::from(u16_at(&header, 32)?);
        file.seek(SeekFrom::Current(remainder as i64))
            .context("无法跳过 ZIP 中央目录扩展字段")?;
        consumed = record_end;
    }

    Ok(())
}

fn u16_at(bytes: &[u8], offset: usize) -> Result<u16> {
    let value = bytes.get(offset..offset + 2).context("ZIP 记录不完整")?;
    Ok(u16::from_le_bytes([value[0], value[1]]))
}

fn u32_at(bytes: &[u8], offset: usize) -> Result<u32> {
    let value = bytes.get(offset..offset + 4).context("ZIP 记录不完整")?;
    Ok(u32::from_le_bytes([value[0], value[1], value[2], value[3]]))
}

fn u64_at(bytes: &[u8], offset: usize) -> Result<u64> {
    let value = bytes.get(offset..offset + 8).context("ZIP 记录不完整")?;
    Ok(u64::from_le_bytes([
        value[0], value[1], value[2], value[3], value[4], value[5], value[6], value[7],
    ]))
}

fn scan_archive_entries(archive: &mut ZipArchive<File>) -> Result<Vec<ArchiveEntry>> {
    let mut entries = Vec::with_capacity(archive.len());

    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .with_context(|| format!("读取压缩包条目 {index} 失败"))?;
        let name = entry.name().to_string();
        if name.is_empty() {
            bail!("压缩包包含空路径条目");
        }
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            bail!("压缩包包含不支持的符号链接：{name}");
        }
        validate_relative_path(&name, "压缩包条目", entry.is_dir())?;
        entries.push(ArchiveEntry {
            name,
            size: entry.size(),
            is_dir: entry.is_dir(),
        });
    }

    Ok(entries)
}

fn rooted_manifest_locations(entries: &[ArchiveEntry], file_name: &str) -> Vec<ManifestLocation> {
    let suffix = format!("/{file_name}");
    entries
        .iter()
        .filter(|entry| !entry.is_dir && !is_archive_junk(&entry.name))
        .filter_map(|entry| {
            if entry.name == file_name {
                return Some(ManifestLocation {
                    path: entry.name.clone(),
                    root: String::new(),
                });
            }

            let root = entry.name.strip_suffix(&suffix)?;
            if root.is_empty() || root.contains('/') {
                return None;
            }
            Some(ManifestLocation {
                path: entry.name.clone(),
                root: root.to_string(),
            })
        })
        .collect()
}

fn single_rooted_manifest(
    entries: &[ArchiveEntry],
    file_name: &str,
) -> Result<Option<ManifestLocation>> {
    let mut matches = rooted_manifest_locations(entries, file_name);
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.pop()),
        _ => bail!("压缩包包含多个 {file_name}，无法确定有效清单"),
    }
}

fn read_modrinth_index(
    archive: &mut ZipArchive<File>,
    manifest_path: &str,
) -> Result<ModrinthIndex> {
    let entry = archive
        .by_name(manifest_path)
        .with_context(|| format!("读取 {manifest_path} 失败"))?;
    if entry.size() > MAX_MANIFEST_BYTES {
        bail!(
            "{manifest_path} 大小为 {} 字节，超过识别上限 {} 字节",
            entry.size(),
            MAX_MANIFEST_BYTES
        );
    }

    let mut bytes = Vec::with_capacity(entry.size() as usize);
    entry
        .take(MAX_MANIFEST_BYTES + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("解压 {manifest_path} 失败"))?;
    if bytes.len() as u64 > MAX_MANIFEST_BYTES {
        bail!("{manifest_path} 解压后超过识别上限");
    }

    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(&bytes);
    serde_json::from_slice(bytes)
        .with_context(|| format!("{manifest_path} 不是有效的 Modrinth JSON 清单"))
}

fn parse_pack_files(
    raw_files: Vec<ModrinthFile>,
    warnings: &mut Vec<String>,
) -> Result<Vec<PackFile>> {
    if raw_files.len() > MAX_PACK_FILES {
        bail!(
            "清单包含 {} 个文件，超过识别上限 {}",
            raw_files.len(),
            MAX_PACK_FILES
        );
    }

    let mut files = Vec::with_capacity(raw_files.len());
    let mut seen_paths = HashSet::new();
    let mut http_files = 0_usize;
    let mut missing_hash_files = 0_usize;
    let mut unknown_env_files = 0_usize;
    let mut total_download_bytes = 0_u64;

    for file in raw_files {
        validate_relative_path(&file.path, "清单文件路径", false)?;
        let normalized_path = file.path.to_lowercase();
        if !seen_paths.insert(normalized_path) {
            bail!("清单包含大小写冲突或重复的文件路径：{}", file.path);
        }

        if file.downloads.is_empty() {
            bail!("文件 {} 没有下载地址", file.path);
        }

        let mut downloads = Vec::with_capacity(file.downloads.len());
        let mut uses_http = false;
        for download in file.downloads {
            let url = reqwest::Url::parse(&download)
                .with_context(|| format!("文件 {} 的下载地址无效", file.path))?;
            match url.scheme() {
                "https" => {}
                "http" => uses_http = true,
                scheme => bail!("文件 {} 使用不支持的下载协议 {scheme}", file.path),
            }
            if url.host_str().is_none() {
                bail!("文件 {} 的下载地址缺少主机名", file.path);
            }
            downloads.push(url.to_string());
        }
        if uses_http {
            http_files += 1;
        }

        let sha256 = parse_hash(&file.hashes, "sha256", 64)?;
        let sha1 = parse_hash(&file.hashes, "sha1", 40)?;
        let sha512 = parse_hash(&file.hashes, "sha512", 128)?;
        if sha256.is_none() && sha1.is_none() && sha512.is_none() {
            missing_hash_files += 1;
        }
        total_download_bytes = total_download_bytes
            .checked_add(file.file_size)
            .with_context(|| format!("清单声明的文件总大小溢出：{}", file.path))?;

        let side = file_side(file.env.as_ref());
        if file.env.as_ref().is_some_and(|env| {
            env_value_is_invalid(env.client.as_deref())
                || env_value_is_invalid(env.server.as_deref())
        }) {
            unknown_env_files += 1;
        }

        files.push(PackFile {
            path: file.path,
            side,
            size: file.file_size,
            sha256,
            sha1,
            sha512,
            downloads,
        });
    }

    if http_files > 0 {
        warnings.push(format!(
            "{http_files} 个文件提供 HTTP 下载地址，建议核对下载源可信度"
        ));
    }
    if missing_hash_files > 0 {
        warnings.push(format!(
            "{missing_hash_files} 个文件缺少 SHA-256/SHA-1/SHA-512 校验值"
        ));
    }
    if unknown_env_files > 0 {
        warnings.push(format!(
            "{unknown_env_files} 个文件的 client/server 环境标记无法识别"
        ));
    }

    Ok(files)
}

fn parse_hash(
    hashes: &HashMap<String, String>,
    algorithm: &str,
    expected_length: usize,
) -> Result<Option<String>> {
    let Some(hash) = hashes.get(algorithm) else {
        return Ok(None);
    };
    let hash = hash.trim().to_ascii_lowercase();
    if hash.len() != expected_length || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("{algorithm} 校验值格式无效");
    }
    Ok(Some(hash))
}

fn file_side(env: Option<&ModrinthEnv>) -> FileSide {
    let Some(env) = env else {
        return FileSide::Both;
    };

    match (
        env.client.as_deref() == Some("unsupported"),
        env.server.as_deref() == Some("unsupported"),
    ) {
        (true, false) => FileSide::Server,
        (false, true) => FileSide::Client,
        _ => FileSide::Both,
    }
}

fn env_value_is_invalid(value: Option<&str>) -> bool {
    value.is_some_and(|value| !matches!(value, "required" | "optional" | "unsupported"))
}

fn resolve_dependencies(
    dependencies: &HashMap<String, String>,
    warnings: &mut Vec<String>,
    missing: &mut Vec<String>,
) -> Result<(Option<String>, Option<LoaderRef>)> {
    let mut game_version = None;
    let mut loaders = Vec::new();
    let mut unknown = Vec::new();

    for (key, value) in dependencies {
        let value = value.trim();
        if value.is_empty() {
            bail!("依赖项 {key} 缺少版本号");
        }

        match key.as_str() {
            "minecraft" => game_version = Some(value.to_string()),
            "neoforge" => loaders.push(LoaderRef {
                kind: LoaderKind::NeoForge,
                version: value.to_string(),
            }),
            "forge" => loaders.push(LoaderRef {
                kind: LoaderKind::Forge,
                version: value.to_string(),
            }),
            "fabric-loader" | "fabric" => loaders.push(LoaderRef {
                kind: LoaderKind::Fabric,
                version: value.to_string(),
            }),
            "quilt-loader" | "quilt" => loaders.push(LoaderRef {
                kind: LoaderKind::Quilt,
                version: value.to_string(),
            }),
            _ => unknown.push(key.clone()),
        }
    }

    match loaders.len() {
        0 => {}
        1 => {}
        _ => bail!("清单声明了多个加载器依赖，无法确定启动环境"),
    }

    if game_version.is_none() {
        missing.push("dependencies.minecraft".to_string());
    }
    if !unknown.is_empty() {
        unknown.sort();
        warnings.push(format!("存在未识别的依赖项：{}", unknown.join(", ")));
    }

    Ok((game_version, loaders.into_iter().next()))
}

fn collect_overrides(entries: &[ArchiveEntry], root_prefix: &str) -> Result<Vec<PackOverride>> {
    let mut overrides = Vec::new();

    for directory in ["overrides", "client-overrides", "server-overrides"] {
        overrides.extend(collect_overrides_in(entries, root_prefix, directory)?);
    }

    Ok(overrides)
}

fn collect_overrides_in(
    entries: &[ArchiveEntry],
    root_prefix: &str,
    directory: &str,
) -> Result<Vec<PackOverride>> {
    let prefix = if root_prefix.is_empty() {
        format!("{directory}/")
    } else {
        format!("{root_prefix}/{directory}/")
    };
    let mut overrides = Vec::new();

    for entry in entries
        .iter()
        .filter(|entry| !entry.is_dir && !is_archive_junk(&entry.name))
    {
        let Some(relative) = strip_case_prefix(&entry.name, &prefix) else {
            continue;
        };
        if relative.is_empty() {
            continue;
        }
        if paths::is_reserved_instance_path(relative) {
            continue;
        }

        validate_relative_path(relative, "overrides 路径", false)?;
        overrides.push(PackOverride {
            path: relative.to_string(),
            size: entry.size,
            source: directory.to_string(),
        });
    }

    Ok(overrides)
}

fn strip_case_prefix<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    if value.len() < prefix.len() {
        return None;
    }
    let candidate = value.get(..prefix.len())?;
    if !candidate.eq_ignore_ascii_case(prefix) {
        return None;
    }
    value.get(prefix.len()..)
}

pub fn install_pack<F>(pack_path: &Path, game_root: &Path, progress: F) -> Result<PackInstallReport>
where
    F: FnMut(PackInstallProgress<'_>),
{
    install_pack_with_options(
        pack_path,
        game_root,
        &PackInstallOptions::default(),
        progress,
    )
}

pub fn install_pack_with_options<F>(
    pack_path: &Path,
    game_root: &Path,
    options: &PackInstallOptions,
    progress: F,
) -> Result<PackInstallReport>
where
    F: FnMut(PackInstallProgress<'_>),
{
    install_pack_with_options_controlled(
        pack_path,
        game_root,
        options,
        &CancelToken::new(),
        progress,
    )
}

pub fn install_pack_with_options_controlled<F>(
    pack_path: &Path,
    game_root: &Path,
    options: &PackInstallOptions,
    cancel: &CancelToken,
    progress: F,
) -> Result<PackInstallReport>
where
    F: FnMut(PackInstallProgress<'_>),
{
    install_pack_with_options_controlled_with_commit(
        pack_path,
        game_root,
        options,
        cancel,
        |_| Ok(()),
        progress,
    )
}

pub fn install_pack_with_options_controlled_with_commit<F, C>(
    pack_path: &Path,
    game_root: &Path,
    options: &PackInstallOptions,
    cancel: &CancelToken,
    before_commit: C,
    progress: F,
) -> Result<PackInstallReport>
where
    F: FnMut(PackInstallProgress<'_>),
    C: FnMut(&mut FileTransaction) -> Result<()>,
{
    let mut job = install::PackJob::new(
        pack_path,
        game_root,
        options,
        cancel,
        before_commit,
        progress,
    );
    for (_, kind) in install::STAGES {
        job.execute(kind)?;
    }
    Ok(job.report)
}

mod extract;
mod install;
pub use install::{install_pack_planned, update_pack_planned};

fn validate_install_paths(
    client_files: &[InstallFile],
    overrides: &[InstallableOverride],
) -> Result<()> {
    let mut total_bytes = 0_u64;
    let mut paths = HashSet::new();

    for file in client_files {
        if file.download_urls.is_empty() && file.local_path.is_none() {
            bail!("整合包文件 {} 没有下载地址", file.relative_path);
        }
        if file.sha256.is_none() && file.sha1.is_none() && file.sha512.is_none() {
            bail!(
                "整合包文件 {} 缺少 SHA-256/SHA-1/SHA-512 校验值",
                file.relative_path
            );
        }
        if file.size > MAX_CLIENT_FILE_BYTES {
            bail!(
                "整合包文件 {} 超过单文件大小上限：{} 字节",
                file.relative_path,
                file.size
            );
        }
        total_bytes = total_bytes
            .checked_add(file.size)
            .context("整合包文件总大小溢出")?;
        if total_bytes > MAX_CLIENT_TOTAL_BYTES {
            bail!("整合包客户端文件总大小超过安装上限");
        }
        validate_relative_path(&file.relative_path, "整合包文件路径", false)?;
        paths::ensure_managed_path_allowed(&file.relative_path, "整合包文件")?;
        if !paths.insert(file.relative_path.to_lowercase()) {
            bail!("整合包文件路径重复：{}", file.relative_path);
        }
    }

    for entry in overrides {
        if entry.size > MAX_CLIENT_FILE_BYTES {
            bail!(
                "overrides 文件 {} 超过单文件大小上限：{} 字节",
                entry.relative_path,
                entry.size
            );
        }
        total_bytes = total_bytes
            .checked_add(entry.size)
            .context("整合包安装总大小溢出")?;
        if total_bytes > MAX_CLIENT_TOTAL_BYTES {
            bail!("整合包安装总大小超过上限");
        }
        validate_relative_path(&entry.relative_path, "overrides 路径", false)?;
        if !is_pack_seed(&entry.relative_path) {
            paths::ensure_managed_path_allowed(&entry.relative_path, "overrides 文件")?;
        }
        if !paths.insert(entry.relative_path.to_lowercase()) {
            bail!("整合包安装路径重复：{}", entry.relative_path);
        }
    }

    for path in &paths {
        for (index, _) in path.match_indices('/') {
            if paths.contains(&path[..index]) {
                bail!("整合包安装路径同时作为文件和目录：{path}");
            }
        }
    }

    Ok(())
}

fn record_plan_skip(
    report: &mut PackInstallReport,
    entry: Option<&crate::ownership::UpdatePlanEntry>,
) {
    match entry.map(|entry| entry.change) {
        Some(UpdateChange::UserModified | UpdateChange::Extra) => report.protected_files += 1,
        Some(UpdateChange::Conflict) => report.conflict_files += 1,
        _ => {}
    }
}

// Recheck the file actually moved into the transaction, not only the
// pathname seen during planning. A competing save must survive rollback.
fn prepare_pack_path(
    transaction: &mut FileTransaction,
    destination: &Path,
    entry: Option<&crate::ownership::UpdatePlanEntry>,
) -> Result<()> {
    use crate::transaction::ExpectedPath;
    let expected = match entry {
        Some(e) if matches!(e.change, UpdateChange::Changed | UpdateChange::Deleted) => {
            let old = e.existing.as_ref().context("缺少整合包文件归属")?;
            ExpectedPath::FileSha256(old.applied_sha256.clone())
        }
        Some(e) if e.change == UpdateChange::Added => ExpectedPath::Absent,
        None => ExpectedPath::Absent, // first-install world or options seed
        _ => bail!("计划未允许改动该整合包文件"),
    };
    transaction.prepare_path_verified(destination, expected)
}

fn remove_deleted_files(
    game_root: &Path,
    plan: &UpdatePlan,
    transaction: &mut FileTransaction,
    cancel: &CancelToken,
) -> Result<usize> {
    let mut deleted = 0;
    for entry in plan.deletions() {
        plan.validate_deletion(entry, game_root, cancel)?;
        let destination = safe_destination(game_root, &entry.relative_path)?;
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if metadata.is_file() && !crate::paths::is_link_or_reparse(&metadata) => {
                prepare_pack_path(transaction, &destination, Some(entry))?;
                deleted += 1;
            }
            Ok(_) => bail!("受管理文件不是普通文件：{}", destination.display()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect managed file {}", destination.display()));
            }
        }
    }
    Ok(deleted)
}

fn scan_modrinth_overrides(pack_path: &Path) -> Result<Vec<InstallableOverride>> {
    preflight_archive(pack_path)?;
    let file =
        File::open(pack_path).with_context(|| format!("无法打开整合包 {}", pack_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("无法读取 ZIP 结构 {}", pack_path.display()))?;
    let entries = scan_archive_entries(&mut archive)?;
    let manifest = single_rooted_manifest(&entries, MODRINTH_INDEX)?
        .context("未找到 modrinth.index.json，这不是可安装的 Modrinth .mrpack")?;
    scan_override_directories(&entries, &manifest.root, &["overrides", "client-overrides"])
}

fn scan_curseforge_overrides(pack_path: &Path) -> Result<Vec<InstallableOverride>> {
    preflight_archive(pack_path)?;
    let file =
        File::open(pack_path).with_context(|| format!("无法打开整合包 {}", pack_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("无法读取 ZIP 结构 {}", pack_path.display()))?;
    let entries = scan_archive_entries(&mut archive)?;
    let (location, manifest) = load_curseforge_manifests(&mut archive, &entries)?
        .into_iter()
        .next()
        .context("未找到 CurseForge manifest.json")?;
    let override_dir = manifest.overrides.as_deref().unwrap_or("overrides").trim();
    validate_relative_path(override_dir, "CurseForge overrides 目录", false)?;
    scan_override_directories(&entries, &location.root, &[override_dir])
}

fn is_pack_seed(path: &str) -> bool {
    path == "options.txt"
        || (path.starts_with("saves/")
            && path.split('/').count() >= 3
            && !path.to_ascii_lowercase().ends_with("/session.lock"))
}

fn scan_override_directories(
    entries: &[ArchiveEntry],
    root_prefix: &str,
    directories: &[&str],
) -> Result<Vec<InstallableOverride>> {
    let mut seen = HashSet::new();
    let mut overrides = Vec::new();

    for entry in entries
        .iter()
        .filter(|entry| !entry.is_dir && !is_archive_junk(&entry.name))
    {
        for directory in directories {
            let prefix = if root_prefix.is_empty() {
                format!("{directory}/")
            } else {
                format!("{root_prefix}/{directory}/")
            };
            let Some(relative) = strip_case_prefix(&entry.name, &prefix) else {
                continue;
            };
            if relative.is_empty() {
                continue;
            }
            if paths::is_reserved_instance_path(relative) && !is_pack_seed(relative) {
                continue;
            }

            validate_relative_path(relative, "overrides 路径", false)?;
            if !seen.insert(relative.to_lowercase()) {
                bail!("overrides 包含大小写冲突或重复路径：{relative}");
            }
            overrides.push(InstallableOverride {
                archive_name: entry.name.clone(),
                relative_path: relative.to_string(),
                size: entry.size,
            });
            break;
        }
    }

    Ok(overrides)
}

fn scan_complete_zip_install_entries(pack_path: &Path) -> Result<Vec<InstallableOverride>> {
    preflight_archive(pack_path)?;
    let file =
        File::open(pack_path).with_context(|| format!("无法打开整合包 {}", pack_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("无法读取 ZIP 结构 {}", pack_path.display()))?;
    let entries = scan_archive_entries(&mut archive)?;
    let index = ArchiveIndex::new(&entries);
    if looks_like_server_directory(&index, "") {
        bail!("这是 Minecraft 服务端目录，不是客户端整合包");
    }
    let (root, portable) = if let Some(m) = single_rooted_manifest(&entries, MULTIMC_MANIFEST)? {
        let dir = match (
            index.has_dir(&m.root, "minecraft"),
            index.has_dir(&m.root, ".minecraft"),
        ) {
            (true, false) => "minecraft",
            (false, true) => ".minecraft",
            _ => bail!("MultiMC 游戏目录不明确"),
        };
        (join_display(&m.root, dir), true)
    } else if let Some(m) = hmcl_manifest(&entries, &index)? {
        (join_display(&m.root, "minecraft"), true)
    } else {
        (
            detect_layout(&index)?
                .context("无法确定完整实例 ZIP 的游戏根目录")?
                .root,
            false,
        )
    };
    if looks_like_server_directory(&index, &root) {
        bail!("这是 Minecraft 服务端目录，不是客户端整合包");
    }

    let mut seen = HashSet::new();
    let mut result = Vec::new();
    for entry in entries
        .iter()
        .filter(|entry| !entry.is_dir && !is_archive_junk(&entry.name))
    {
        let Some(relative) = strip_layout_root(&entry.name, &root) else {
            continue;
        };
        if relative.is_empty()
            || paths::is_reserved_instance_path(relative)
            || should_skip_complete_zip_path(relative)
            || (portable
                && !matches!(
                    relative
                        .split('/')
                        .next()
                        .unwrap_or_default()
                        .to_ascii_lowercase()
                        .as_str(),
                    "mods"
                        | "config"
                        | "defaultconfigs"
                        | "kubejs"
                        | "scripts"
                        | "resourcepacks"
                        | "shaderpacks"
                        | "resources"
                        | "tacz"
                        | "customnpcs"
                        | "fancymenu_data"
                        | "patchouli_books"
                ))
        {
            continue;
        }
        validate_relative_path(relative, "完整实例 ZIP 文件路径", false)?;
        if !seen.insert(relative.to_lowercase()) {
            bail!("完整实例 ZIP 包含重复或大小写冲突路径：{relative}");
        }
        result.push(InstallableOverride {
            archive_name: entry.name.clone(),
            relative_path: relative.to_string(),
            size: entry.size,
        });
    }
    Ok(result)
}

fn should_skip_complete_zip_path(relative: &str) -> bool {
    let lower = relative.to_ascii_lowercase();
    let first = lower.split('/').next().unwrap_or_default();
    if matches!(
        first,
        "versions"
            | "libraries"
            | "assets"
            | "logs"
            | "crash-reports"
            | "screenshots"
            | "saves"
            | "downloads"
            | "server-resource-packs"
            | ".mossbridge"
            | ".mossbridge-tx"
    ) {
        return true;
    }
    matches!(
        lower.as_str(),
        "options.txt"
            | "servers.dat"
            | "launcher_profiles.json"
            | "launcher_accounts.json"
            | "launcher_accounts_microsoft_store.json"
            | "realms_persistence.json"
            | "usercache.json"
            | "quickplay.log"
            | "quickplay.log.gz"
    )
}

fn pack_download_item(game_root: &Path, file: &InstallFile) -> DownloadItem {
    let mut item = DownloadItem::new(
        game_root,
        &file.relative_path,
        DownloadResourceKind::PackFile,
    )
    .with_size(file.size)
    .with_timeout(Duration::from_secs(30 * 60))
    .with_retries(1)
    .with_max_bytes(file.size)
    .with_overwrite(false);
    if let Some(sha256) = file.sha256.as_deref() {
        item = item.with_sha256(sha256);
    }
    if let Some(sha512) = file.sha512.as_deref() {
        item = item.with_sha512(sha512);
    }
    if let Some(sha1) = file.sha1.as_deref() {
        item = item.with_sha1(sha1);
    }

    item
}

fn download_pack_file(
    client: &reqwest::blocking::Client,
    game_root: &Path,
    file: &InstallFile,
    curseforge_api_key: Option<&str>,
    cancel: &CancelToken,
) -> Result<download::DownloadReport> {
    let mut item = pack_download_item(game_root, file);
    for (index, url) in file.download_urls.iter().enumerate() {
        let parsed =
            reqwest::Url::parse(url).with_context(|| format!("整合包下载地址无效：{url}"))?;
        let mut source = DownloadSource::new(
            url.as_str(),
            if index == 0 && parsed.host_str() != Some("mod.mcimirror.top") {
                DownloadSourceKind::Official
            } else {
                DownloadSourceKind::Mirror
            },
        );
        if file.curseforge_protected {
            if parsed.scheme() != "https" {
                bail!("CurseForge 受保护文件必须使用 HTTPS：{url}");
            }
            let api_key = curseforge_api_key.context("CurseForge 下载凭据已丢失")?;
            source = source
                .with_header("x-api-key", api_key)
                .with_origin(parsed.origin().ascii_serialization());
        }
        item = item.with_source(source);
    }

    download::download(client, &item, cancel, |_| {}).map_err(|error| {
        if error.code() == TaskErrorCode::Cancelled {
            task_failure(TaskErrorCode::Cancelled, "整合包安装已取消")
        } else {
            anyhow::Error::new(error)
        }
    })
}

pub fn export_instance_mrpack<F>(
    game_root: &Path,
    destination: &Path,
    options: &PackExportOptions,
    progress: F,
) -> Result<PackExportReport>
where
    F: FnMut(PackInstallProgress<'_>),
{
    export_instance_mrpack_with_control(
        game_root,
        destination,
        options,
        progress,
        &CancelToken::new(),
    )
}

fn export_backup_path(destination: &Path) -> PathBuf {
    let mut name = destination
        .file_name()
        .map(|value| value.to_os_string())
        .unwrap_or_default();
    name.push(".previous");
    destination.with_file_name(name)
}

fn recover_interrupted_export(destination: &Path, backup: &Path) -> Result<()> {
    if !destination.exists() && backup.exists() {
        fs::rename(backup, destination)
            .with_context(|| format!("恢复上次中断的整合包导出 {}", backup.display()))?;
    }
    Ok(())
}

pub fn export_instance_mrpack_with_control<F>(
    game_root: &Path,
    destination: &Path,
    options: &PackExportOptions,
    mut progress: F,
    cancel: &CancelToken,
) -> Result<PackExportReport>
where
    F: FnMut(PackInstallProgress<'_>),
{
    cancel.check()?;
    let name = options.name.trim();
    if name.is_empty() || name.chars().count() > 100 || name.chars().any(char::is_control) {
        bail!("整合包名称无效");
    }
    let version = options.version.trim();
    if version.is_empty() || version.len() > 64 || version.chars().any(char::is_control) {
        bail!("整合包版本无效");
    }
    validate_relative_path(&options.game_version, "Minecraft 版本", false)?;
    if let Some(loader) = &options.loader
        && loader.kind != LoaderKind::Vanilla
    {
        validate_relative_path(loader.version.trim(), "加载器版本", false)?;
    }

    let root = dunce::canonicalize(game_root)
        .with_context(|| format!("解析实例目录 {} 失败", game_root.display()))?;
    let destination = if destination
        .extension()
        .and_then(|value| value.to_str())
        .is_some_and(|value| value.eq_ignore_ascii_case("mrpack"))
    {
        destination.to_path_buf()
    } else {
        destination.with_extension("mrpack")
    };
    let destination_parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(destination_parent)
        .with_context(|| format!("创建导出目录 {} 失败", destination_parent.display()))?;
    let destination_name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .context("导出文件名无效")?;
    let destination_absolute = dunce::canonicalize(destination_parent)?.join(destination_name);
    if destination_absolute.starts_with(&root) {
        bail!("不能把整合包导出到实例目录内部");
    }
    let export_backup = export_backup_path(&destination_absolute);
    recover_interrupted_export(&destination_absolute, &export_backup)?;

    let files = collect_export_files(&root, options.include_user_files)?;
    if files.len() > MAX_PACK_FILES {
        bail!("导出文件数量超过上限 {}", MAX_PACK_FILES);
    }
    let total_bytes = files.iter().try_fold(0_u64, |total, file| {
        let next = total.checked_add(file.size).context("导出文件总大小溢出")?;
        if next > MAX_CLIENT_TOTAL_BYTES {
            bail!("导出文件总大小超过上限");
        }
        Ok::<_, anyhow::Error>(next)
    })?;

    let mut dependencies = serde_json::Map::new();
    dependencies.insert(
        "minecraft".to_string(),
        Value::String(options.game_version.trim().to_string()),
    );
    if let Some(loader) = &options.loader {
        let key = match loader.kind {
            LoaderKind::Vanilla => None,
            LoaderKind::Fabric => Some("fabric-loader"),
            LoaderKind::Quilt => Some("quilt-loader"),
            LoaderKind::Forge => Some("forge"),
            LoaderKind::NeoForge => Some("neoforge"),
        };
        if let Some(key) = key {
            dependencies.insert(
                key.to_string(),
                Value::String(loader.version.trim().to_string()),
            );
        }
    }
    let manifest = serde_json::json!({
        "formatVersion": 1,
        "game": "minecraft",
        "versionId": version,
        "name": name,
        "files": [],
        "dependencies": dependencies
    });
    let server_metadata = options
        .server
        .as_deref()
        .map(str::trim)
        .filter(|server| !server.is_empty())
        .map(|server| {
            let metadata = PackServerMetadata {
                schema_version: mossbridge_protocol::PACK_METADATA_SCHEMA_VERSION,
                server: server.to_string(),
                name: options
                    .server_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_string)
                    .or_else(|| Some(name.to_string())),
                auto_join: options.auto_join,
            };
            validate_pack_server_metadata(&metadata)?;
            Ok::<_, anyhow::Error>(metadata)
        })
        .transpose()?;

    let temporary = destination_absolute.with_extension(format!(
        "mrpack.tmp-{}-{}",
        std::process::id(),
        unix_nanos()
    ));
    let result = (|| -> Result<PackExportReport> {
        let file = File::create(&temporary)
            .with_context(|| format!("创建临时整合包 {} 失败", temporary.display()))?;
        let mut writer = ZipWriter::new(file);
        let zip_options =
            SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        writer
            .start_file(MODRINTH_INDEX, zip_options)
            .context("创建 Modrinth 清单条目失败")?;
        writer
            .write_all(&serde_json::to_vec_pretty(&manifest)?)
            .context("写入 Modrinth 清单失败")?;
        writer.write_all(b"\n")?;
        if let Some(metadata) = &server_metadata {
            writer
                .start_file(format!("overrides/{PACK_METADATA_PATH}"), zip_options)
                .context("创建服务器元数据条目失败")?;
            writer
                .write_all(&serde_json::to_vec_pretty(metadata)?)
                .context("写入服务器元数据失败")?;
            writer.write_all(b"\n")?;
        }

        for (index, entry) in files.iter().enumerate() {
            cancel.check()?;
            progress(PackInstallProgress {
                current: index + 1,
                total: files.len(),
                path: &entry.relative_path,
            });
            let archive_path = format!("overrides/{}", entry.relative_path);
            writer
                .start_file(archive_path, zip_options)
                .with_context(|| format!("创建导出条目 {} 失败", entry.relative_path))?;
            let mut source = File::open(&entry.absolute_path)
                .with_context(|| format!("打开 {} 失败", entry.absolute_path.display()))?;
            let copied = std::io::copy(&mut source, &mut writer)
                .with_context(|| format!("写入导出条目 {} 失败", entry.relative_path))?;
            if copied != entry.size {
                bail!(
                    "导出文件 {} 大小发生变化：期望 {}，实际 {copied}",
                    entry.relative_path,
                    entry.size
                );
            }
        }

        cancel.check()?;
        let file = writer.finish().context("完成整合包导出失败")?;
        file.sync_all().context("同步导出整合包失败")?;
        if temporary.exists() {
            if destination_absolute.exists() {
                let _ = fs::remove_file(&export_backup);
                fs::rename(&destination_absolute, &export_backup).with_context(|| {
                    format!("备份旧整合包 {} 失败", destination_absolute.display())
                })?;
            }
            if let Err(error) = fs::rename(&temporary, &destination_absolute) {
                if export_backup.exists() {
                    let _ = fs::rename(&export_backup, &destination_absolute);
                }
                return Err(error).with_context(|| {
                    format!("保存整合包到 {} 失败", destination_absolute.display())
                });
            }
            let _ = fs::remove_file(&export_backup);
        }

        Ok(PackExportReport {
            file_count: files.len(),
            bytes: total_bytes,
            path: destination_absolute.to_string_lossy().into_owned(),
        })
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[derive(Debug)]
struct ExportFile {
    absolute_path: PathBuf,
    relative_path: String,
    size: u64,
}

fn collect_export_files(root: &Path, include_user_files: bool) -> Result<Vec<ExportFile>> {
    let mut files = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(directory) = stack.pop() {
        let mut entries = fs::read_dir(&directory)
            .with_context(|| format!("读取导出目录 {} 失败", directory.display()))?
            .collect::<std::io::Result<Vec<_>>>()
            .with_context(|| format!("读取导出目录 {} 失败", directory.display()))?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = entry.path();
            let metadata = fs::symlink_metadata(&path)
                .with_context(|| format!("读取导出条目 {} 失败", path.display()))?;
            if paths::is_link_or_reparse(&metadata) {
                continue;
            }
            let relative = path
                .strip_prefix(root)
                .with_context(|| format!("导出路径 {} 不在实例目录内", path.display()))?;
            let relative = relative
                .components()
                .map(|component| match component {
                    std::path::Component::Normal(value) => value
                        .to_str()
                        .map(str::to_string)
                        .with_context(|| format!("导出路径不是有效 Unicode：{}", path.display())),
                    _ => bail!("导出路径不安全：{}", path.display()),
                })
                .collect::<Result<Vec<_>>>()?
                .join("/");
            if should_skip_export_path(&relative, include_user_files) {
                continue;
            }
            if metadata.is_dir() {
                stack.push(path);
            } else if metadata.is_file() {
                if metadata.len() > MAX_CLIENT_FILE_BYTES {
                    bail!("导出文件 {relative} 超过单文件大小上限");
                }
                validate_relative_path(&relative, "导出文件路径", false)?;
                files.push(ExportFile {
                    absolute_path: path,
                    relative_path: relative,
                    size: metadata.len(),
                });
            }
        }
    }
    files.sort_by(|left, right| left.relative_path.cmp(&right.relative_path));
    Ok(files)
}

fn should_skip_export_path(relative: &str, include_user_files: bool) -> bool {
    let lower = relative.to_ascii_lowercase();
    let first = lower.split('/').next().unwrap_or_default();
    if matches!(
        first,
        "versions"
            | "libraries"
            | "assets"
            | "logs"
            | "crash-reports"
            | "screenshots"
            | "downloads"
            | "server-resource-packs"
            | ".mossbridge"
            | ".mossbridge-tx"
            | ".git"
            | "node_modules"
    ) {
        return true;
    }
    if matches!(
        lower.as_str(),
        "launcher_profiles.json"
            | "launcher_accounts.json"
            | "launcher_accounts_microsoft_store.json"
            | "realms_persistence.json"
            | "usercache.json"
            | "quickplay.log"
            | "quickplay.log.gz"
    ) {
        return true;
    }
    if !include_user_files
        && (first == "saves"
            || matches!(
                lower.as_str(),
                "options.txt" | "servers.dat" | "servers.dat_old"
            ))
    {
        return true;
    }
    false
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

fn safe_destination(root: &Path, relative: &str) -> Result<PathBuf> {
    paths::safe_destination(root, relative)
}

static OVERRIDE_TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

fn write_override_atomic<R: Read>(entry: R, destination: &Path, expected_size: u64) -> Result<()> {
    let parent = destination
        .parent()
        .with_context(|| format!("安装目标没有父目录：{}", destination.display()))?;
    let file_name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("override");
    let sequence = OVERRIDE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".{file_name}.mossbridge-{}-{sequence}.part",
        std::process::id()
    ));

    let result = (|| -> Result<()> {
        let mut output = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| format!("创建临时文件 {} 失败", temporary.display()))?;
        let limit = expected_size
            .checked_add(1)
            .context("overrides 文件大小溢出")?;
        let mut limited = entry.take(limit);
        let written = std::io::copy(&mut limited, &mut output)
            .with_context(|| format!("解压 overrides 文件 {} 失败", destination.display()))?;
        if written != expected_size {
            bail!(
                "overrides 文件 {} 大小不一致：期望 {expected_size}，实际 {written}",
                destination.display()
            );
        }
        output.flush()?;
        output.sync_all()?;
        if destination.exists() {
            fs::remove_file(destination)
                .with_context(|| format!("替换 overrides 文件 {} 失败", destination.display()))?;
        }
        fs::rename(&temporary, destination).with_context(|| {
            format!(
                "移动 overrides 文件 {} 到 {} 失败",
                temporary.display(),
                destination.display()
            )
        })?;
        Ok(())
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::{
        FileSide, InstallFile, LoaderKind, PackFormat, PackPackage, download_pack_file,
        export_backup_path, inspect_pack, install_pack, install_pack_with_options_controlled,
        install_pack_with_options_controlled_with_commit, normalized_pack_content_sha256,
        recover_interrupted_export, stable_pack_owner_id, strip_case_prefix, strip_layout_root,
        validate_relative_path,
    };
    use crate::download::DownloadStatus;
    use crate::http;
    use crate::ownership::ManagedFileStore;
    use crate::task::CancelToken;
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};
    use std::fs::{self, File};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::{Path, PathBuf};
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    fn temporary_pack(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mossbridge-{label}-{}-{unique}.mrpack",
            std::process::id()
        ))
    }

    fn temporary_game_root(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("system clock should be after the Unix epoch")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mossbridge-game-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn layout_prefix_stripping_does_not_split_utf8_boundaries() {
        assert_eq!(
            strip_layout_root("a/mods/example.jar", "a"),
            Some("mods/example.jar")
        );
        assert_eq!(strip_layout_root("界/x", "a"), None);
        assert_eq!(strip_layout_root("界界界界/x", "overrides"), None);
        assert_eq!(
            strip_case_prefix("overrides/mods/example.jar", "overrides/"),
            Some("mods/example.jar")
        );
        assert_eq!(strip_case_prefix("界界界界/x", "overrides/"), None);
    }

    fn write_pack(path: &Path, manifest: &Value, extra_files: &[(&str, &[u8])]) {
        let file = File::create(path).expect("create test pack");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

        writer
            .start_file("modrinth.index.json", options)
            .expect("start manifest");
        writer
            .write_all(
                serde_json::to_string_pretty(manifest)
                    .expect("serialize manifest")
                    .as_bytes(),
            )
            .expect("write manifest");

        for (name, contents) in extra_files {
            writer.start_file(*name, options).expect("start extra file");
            writer.write_all(contents).expect("write extra file");
        }

        writer.finish().expect("finish test pack");
    }

    fn write_archive(path: &Path, files: &[(&str, &[u8])]) {
        let file = File::create(path).expect("create test archive");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

        for (name, contents) in files {
            writer.start_file(*name, options).expect("start test file");
            writer.write_all(contents).expect("write test file");
        }

        writer.finish().expect("finish test archive");
    }

    fn push_u16(bytes: &mut Vec<u8>, value: u16) {
        bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn push_u32(bytes: &mut Vec<u8>, value: u32) {
        bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn write_duplicate_name_archive(path: &Path) {
        let name = b"modrinth.index.json";
        let mut archive = Vec::new();
        let mut central_directory = Vec::new();

        for _ in 0..2 {
            let local_offset = archive.len() as u32;
            push_u32(&mut archive, 0x0403_4b50);
            push_u16(&mut archive, 20);
            push_u16(&mut archive, 0);
            push_u16(&mut archive, 0);
            push_u16(&mut archive, 0);
            push_u16(&mut archive, 0);
            push_u32(&mut archive, 0);
            push_u32(&mut archive, 0);
            push_u32(&mut archive, 0);
            push_u16(&mut archive, name.len() as u16);
            push_u16(&mut archive, 0);
            archive.extend_from_slice(name);

            push_u32(&mut central_directory, 0x0201_4b50);
            push_u16(&mut central_directory, 20);
            push_u16(&mut central_directory, 20);
            push_u16(&mut central_directory, 0);
            push_u16(&mut central_directory, 0);
            push_u16(&mut central_directory, 0);
            push_u16(&mut central_directory, 0);
            push_u32(&mut central_directory, 0);
            push_u32(&mut central_directory, 0);
            push_u32(&mut central_directory, 0);
            push_u16(&mut central_directory, name.len() as u16);
            push_u16(&mut central_directory, 0);
            push_u16(&mut central_directory, 0);
            push_u16(&mut central_directory, 0);
            push_u16(&mut central_directory, 0);
            push_u32(&mut central_directory, 0);
            push_u32(&mut central_directory, local_offset);
            central_directory.extend_from_slice(name);
        }

        let central_offset = archive.len() as u32;
        let central_size = central_directory.len() as u32;
        archive.extend_from_slice(&central_directory);
        push_u32(&mut archive, 0x0605_4b50);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, 0);
        push_u16(&mut archive, 2);
        push_u16(&mut archive, 2);
        push_u32(&mut archive, central_size);
        push_u32(&mut archive, central_offset);
        push_u16(&mut archive, 0);

        fs::write(path, archive).expect("write duplicate-name test pack");
    }

    fn minimal_manifest() -> Value {
        json!({
            "formatVersion": 1,
            "game": "minecraft",
            "versionId": "1.0.0",
            "name": "Test Pack",
            "files": [
                {
                    "path": "mods/example.jar",
                    "hashes": {
                        "sha1": "0123456789abcdef0123456789abcdef01234567",
                        "sha512": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
                    },
                    "downloads": ["https://example.com/example.jar"],
                    "fileSize": 1234,
                    "env": {
                        "client": "required",
                        "server": "unsupported"
                    }
                }
            ],
            "dependencies": {
                "minecraft": "1.21.1",
                "neoforge": "21.1.268"
            }
        })
    }

    fn install_manifest() -> Value {
        let mut manifest = minimal_manifest();
        manifest["files"] = json!([]);
        manifest
    }

    fn curseforge_manifest() -> Value {
        json!({
            "manifestType": "minecraftModpack",
            "manifestVersion": 1,
            "name": "CurseForge Test",
            "version": "2.0.0",
            "minecraft": {
                "version": "1.21.1",
                "modLoaders": [
                    {
                        "id": "neoforge-21.1.268",
                        "primary": true
                    }
                ]
            },
            "files": [
                {
                    "projectID": 12345,
                    "fileID": 67890,
                    "required": true
                }
            ]
        })
    }

    #[test]
    fn recognizes_modrinth_manifest_and_overrides() {
        let path = temporary_pack("valid");
        write_pack(
            &path,
            &minimal_manifest(),
            &[("overrides/config/example.toml", b"enabled = true")],
        );

        let descriptor = inspect_pack(&path).expect("recognize pack");

        assert_eq!(descriptor.format, PackFormat::Modrinth);
        assert_eq!(descriptor.name, "Test Pack");
        assert_eq!(descriptor.game_version.as_deref(), Some("1.21.1"));
        let loader = descriptor.loader.expect("loader");
        assert_eq!(loader.kind, LoaderKind::NeoForge);
        assert_eq!(loader.version, "21.1.268");
        assert_eq!(descriptor.files.len(), 1);
        assert_eq!(descriptor.files[0].side, FileSide::Client);
        assert_eq!(descriptor.overrides.len(), 1);
        assert_eq!(descriptor.overrides[0].path, "config/example.toml");
        assert!(descriptor.warnings.is_empty());

        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn reads_embedded_server_metadata_without_installing_it() {
        let path = temporary_pack("server-metadata");
        write_pack(
            &path,
            &minimal_manifest(),
            &[
                (
                    "overrides/.mossbridge/server.json",
                    br#"{"schemaVersion":1,"server":"mc.example.com:35383","name":"Example Server","autoJoin":false}"#,
                ),
                ("overrides/config/example.toml", b"enabled = true"),
            ],
        );

        let descriptor = inspect_pack(&path).expect("recognize pack");
        assert_eq!(descriptor.server.as_deref(), Some("mc.example.com:35383"));
        assert_eq!(descriptor.server_name.as_deref(), Some("Example Server"));
        assert!(!descriptor.auto_join);
        assert_eq!(descriptor.overrides.len(), 1);
        assert_eq!(descriptor.overrides[0].path, "config/example.toml");
        assert!(
            descriptor
                .evidence
                .iter()
                .any(|line| line.contains("mc.example.com:35383"))
        );

        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn auto_join_defaults_to_the_presence_of_an_embedded_server() {
        let with_server = temporary_pack("auto-join-server");
        write_pack(
            &with_server,
            &minimal_manifest(),
            &[(
                "overrides/.mossbridge/server.json",
                br#"{"schemaVersion":1,"server":"mc.example.com:35383"}"#,
            )],
        );
        let descriptor = inspect_pack(&with_server).expect("recognize pack with server");
        assert!(descriptor.server.is_some());
        assert!(descriptor.auto_join);
        fs::remove_file(with_server).expect("remove test pack");

        let without_server = temporary_pack("auto-join-none");
        write_pack(
            &without_server,
            &minimal_manifest(),
            &[("overrides/config/example.toml", b"enabled = true")],
        );
        let descriptor = inspect_pack(&without_server).expect("recognize pack without server");
        assert!(descriptor.server.is_none());
        assert!(!descriptor.auto_join);
        fs::remove_file(without_server).expect("remove test pack");
    }

    #[test]
    fn ignores_invalid_embedded_server_metadata_with_a_warning() {
        let path = temporary_pack("bad-server-metadata");
        write_pack(
            &path,
            &minimal_manifest(),
            &[(
                "overrides/.mossbridge/server.json",
                br#"{"schemaVersion":1,"server":"https://example.com"}"#,
            )],
        );

        let descriptor = inspect_pack(&path).expect("recognize pack");
        assert!(descriptor.server.is_none());
        assert!(
            descriptor
                .warnings
                .iter()
                .any(|warning| warning.contains("服务器元数据"))
        );

        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn recognizes_pack_wrapped_in_a_single_top_level_directory() {
        let path = temporary_pack("wrapped");
        let file = File::create(&path).expect("create test pack");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

        writer
            .start_file("Wrapped/modrinth.index.json", options)
            .expect("start manifest");
        writer
            .write_all(
                serde_json::to_string(&minimal_manifest())
                    .expect("serialize manifest")
                    .as_bytes(),
            )
            .expect("write manifest");
        writer
            .start_file("Wrapped/overrides/config/example.toml", options)
            .expect("start override");
        writer.write_all(b"enabled = true").expect("write override");
        writer.finish().expect("finish test pack");

        let descriptor = inspect_pack(&path).expect("recognize wrapped pack");

        assert_eq!(descriptor.overrides.len(), 1);
        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn rejects_manifest_paths_that_escape_the_game_directory() {
        let path = temporary_pack("unsafe");
        let mut manifest = minimal_manifest();
        manifest["files"][0]["path"] = json!("../outside.jar");
        write_pack(&path, &manifest, &[]);

        let error = inspect_pack(&path).expect_err("reject unsafe path");

        assert!(format!("{error:#}").contains("非法路径段"));
        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn rejects_unsafe_archive_entries_even_when_the_manifest_is_valid() {
        let path = temporary_pack("unsafe-entry");
        write_pack(&path, &minimal_manifest(), &[("../escape.txt", b"nope")]);

        let error = inspect_pack(&path).expect_err("reject unsafe archive entry");

        assert!(format!("{error:#}").contains("非法路径段"));
        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn rejects_case_insensitive_duplicate_file_paths() {
        let path = temporary_pack("duplicate");
        let mut manifest = minimal_manifest();
        let mut second = manifest["files"][0].clone();
        second["path"] = json!("mods/EXAMPLE.jar");
        manifest["files"]
            .as_array_mut()
            .expect("files array")
            .push(second);
        write_pack(&path, &manifest, &[]);

        let error = inspect_pack(&path).expect_err("reject duplicate paths");

        assert!(format!("{error:#}").contains("重复的文件路径"));
        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn rejects_duplicate_names_in_the_raw_central_directory() {
        let path = temporary_pack("raw-duplicate");
        write_duplicate_name_archive(&path);

        let error = inspect_pack(&path).expect_err("reject duplicate central directory names");

        assert!(format!("{error:#}").contains("重复或大小写冲突条目"));
        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn rejects_unknown_archives() {
        let path = temporary_pack("unknown");
        write_archive(&path, &[("readme.txt", b"not a pack")]);

        let error = inspect_pack(&path).expect_err("reject unknown archive");

        assert!(format!("{error:#}").contains("无法识别"));
        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn recognizes_curseforge_manifest_and_overrides() {
        let path = temporary_pack("curseforge");
        let manifest =
            serde_json::to_string_pretty(&curseforge_manifest()).expect("serialize manifest");
        write_archive(
            &path,
            &[
                ("manifest.json", manifest.as_bytes()),
                ("overrides/config/example.toml", b"enabled = true"),
            ],
        );

        let descriptor = inspect_pack(&path).expect("recognize CurseForge pack");

        assert_eq!(descriptor.format, PackFormat::CurseForge);
        assert_eq!(descriptor.name, "CurseForge Test");
        assert_eq!(descriptor.version, "2.0.0");
        assert_eq!(descriptor.game_version.as_deref(), Some("1.21.1"));
        let loader = descriptor.loader.expect("loader");
        assert_eq!(loader.kind, LoaderKind::NeoForge);
        assert_eq!(loader.version, "21.1.268");
        assert_eq!(descriptor.packages.len(), 1);
        assert_eq!(descriptor.packages[0].project_id, 12345);
        assert_eq!(descriptor.packages[0].file_id, 67890);
        assert_eq!(descriptor.overrides.len(), 1);
        assert_eq!(descriptor.overrides[0].path, "config/example.toml");
        assert!(descriptor.files.is_empty());

        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn rejects_invalid_curseforge_manifests() {
        let cases = [
            (
                "type",
                json!({
                    "manifestType": "minecraftResourcePack",
                    "manifestVersion": 1,
                    "name": "Wrong Type",
                    "version": "1",
                    "minecraft": {"version": "1.21.1", "modLoaders": []},
                    "files": []
                }),
                "manifestType",
            ),
            (
                "version",
                json!({
                    "manifestType": "minecraftModpack",
                    "manifestVersion": 2,
                    "name": "Wrong Version",
                    "version": "1",
                    "minecraft": {"version": "1.21.1", "modLoaders": []},
                    "files": []
                }),
                "manifestVersion",
            ),
        ];

        for (label, manifest, expected) in cases {
            let path = temporary_pack(label);
            let text = serde_json::to_string(&manifest).expect("serialize manifest");
            write_archive(&path, &[("manifest.json", text.as_bytes())]);

            let error = inspect_pack(&path).expect_err("reject invalid CurseForge manifest");

            assert!(
                format!("{error:#}").contains(expected),
                "{label}: {error:#}"
            );
            fs::remove_file(path).expect("remove test pack");
        }
    }

    #[test]
    fn rejects_duplicate_curseforge_project_references() {
        let path = temporary_pack("curseforge-duplicate");
        let mut manifest = curseforge_manifest();
        manifest["files"]
            .as_array_mut()
            .expect("files array")
            .push(json!({
                "projectID": 12345,
                "fileID": 99999,
                "required": false
            }));
        let text = serde_json::to_string(&manifest).expect("serialize manifest");
        write_archive(&path, &[("manifest.json", text.as_bytes())]);

        let error = inspect_pack(&path).expect_err("reject duplicate project");

        assert!(format!("{error:#}").contains("重复 projectID"));
        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn recognizes_wrapped_complete_zip_and_infers_neoforge() {
        let path = temporary_pack("complete-zip");
        let profile = json!({
            "id": "1.21.1-neoforge-21.1.268",
            "inheritsFrom": "1.21.1",
            "type": "release",
            "libraries": [
                {"name": "net.neoforged:neoforge:21.1.268"}
            ]
        });
        let profile = serde_json::to_string(&profile).expect("serialize profile");
        write_archive(
            &path,
            &[
                (
                    "Pack/.minecraft/versions/1.21.1-neoforge-21.1.268/1.21.1-neoforge-21.1.268.json",
                    profile.as_bytes(),
                ),
                ("Pack/.minecraft/mods/example.jar", b"mod"),
                ("Pack/.minecraft/config/example.toml", b"enabled = true"),
            ],
        );

        let descriptor = inspect_pack(&path).expect("recognize complete zip");

        assert_eq!(descriptor.format, PackFormat::CompleteZip);
        assert_eq!(descriptor.name, "Pack");
        assert_eq!(descriptor.game_version.as_deref(), Some("1.21.1"));
        let loader = descriptor.loader.expect("loader");
        assert_eq!(loader.kind, LoaderKind::NeoForge);
        assert_eq!(loader.version, "21.1.268");
        assert_eq!(descriptor.embedded_file_count, 3);
        assert!(
            descriptor
                .content
                .iter()
                .any(|group| group.path == "mods" && group.file_count == 1)
        );

        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn recognizes_overlay_zip_without_metadata() {
        let path = temporary_pack("overlay");
        write_archive(
            &path,
            &[
                ("mods/example.jar", b"mod"),
                ("config/example.toml", b"enabled = true"),
            ],
        );

        let descriptor = inspect_pack(&path).expect("recognize overlay");

        assert_eq!(descriptor.format, PackFormat::CompleteZip);
        assert!(descriptor.game_version.is_none());
        assert!(descriptor.loader.is_none());
        assert!(
            descriptor
                .missing
                .iter()
                .any(|field| field == "minecraftVersion")
        );
        assert!(descriptor.missing.iter().any(|field| field == "loader"));
        assert!(descriptor.confidence < 0.8);
        assert_eq!(descriptor.embedded_file_count, 2);

        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn rejects_ambiguous_game_roots() {
        let path = temporary_pack("ambiguous-roots");
        write_archive(
            &path,
            &[
                ("mods/root.jar", b"root mod"),
                ("Pack/mods/wrapped.jar", b"wrapped mod"),
                ("Pack/config/example.toml", b"enabled = true"),
            ],
        );

        let error = inspect_pack(&path).expect_err("reject ambiguous roots");

        assert!(format!("{error:#}").contains("多个可能的游戏目录"));
        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn recognizes_multimc_instance() {
        let path = temporary_pack("multimc");
        let pack = json!({
            "formatVersion": 1,
            "components": [
                {
                    "uid": "net.minecraft",
                    "version": "1.21.1",
                    "important": true
                },
                {
                    "uid": "net.neoforged",
                    "version": "21.1.268",
                    "important": true
                }
            ]
        });
        let pack = serde_json::to_string(&pack).expect("serialize mmc pack");
        write_archive(
            &path,
            &[
                ("Instance/mmc-pack.json", pack.as_bytes()),
                (
                    "Instance/instance.cfg",
                    b"name=Prism Test\nInstanceType=OneSix\n",
                ),
                ("Instance/minecraft/mods/example.jar", b"mod"),
            ],
        );

        let descriptor = inspect_pack(&path).expect("recognize MultiMC instance");

        assert_eq!(descriptor.format, PackFormat::MultiMc);
        assert_eq!(descriptor.name, "Prism Test");
        assert_eq!(descriptor.game_version.as_deref(), Some("1.21.1"));
        let loader = descriptor.loader.expect("loader");
        assert_eq!(loader.kind, LoaderKind::NeoForge);
        assert_eq!(loader.version, "21.1.268");
        assert_eq!(descriptor.embedded_file_count, 1);

        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn rejects_server_directories() {
        let path = temporary_pack("server-dir");
        write_archive(
            &path,
            &[
                ("server.properties", b"motd=Moss\n"),
                ("eula.txt", b"eula=true\n"),
                ("world/level.dat", b"world"),
            ],
        );

        let error = inspect_pack(&path).expect_err("reject server directory");

        assert!(format!("{error:#}").contains("服务端"));
        fs::remove_file(path).expect("remove test pack");
    }

    #[test]
    fn imports_hmcl_game_content_and_ignores_launcher_commands() {
        let path = temporary_pack("hmcl");
        let root = temporary_game_root("hmcl");
        write_archive(&path,&[
            ("modpack.json",br#"{"name":"HMCL Test","version":"1.2"}"#),
            ("minecraft/pack.json",br#"{"jar":"1.20.1","libraries":[{"name":"net.minecraftforge:forge:1.20.1-47.4.22"}]}"#),
            ("minecraft/mods/a.jar",b"test"),("minecraft/options.txt",b"personal"),("minecraft/run.bat",b"skip")
        ]);
        let pack = inspect_pack(&path).unwrap();
        assert_eq!(pack.loader.unwrap().version, "47.4.22");
        install_pack(&path, &root, |_| {}).unwrap();
        assert!(root.join("mods/a.jar").exists());
        assert!(
            !root.join("options.txt").exists()
                && !root.join("pack.json").exists()
                && !root.join("run.bat").exists()
        );
        fs::remove_dir_all(root).unwrap();
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn imports_multimc_game_content_only() {
        let path = temporary_pack("install-multimc");
        let game_root = temporary_game_root("install-multimc");
        let pack = serde_json::to_string(&json!({
            "formatVersion": 1,
            "components": [
                {"uid": "net.minecraft", "version": "1.21.1", "important": true},
                {"uid": "net.neoforged", "version": "21.1.268", "important": true}
            ]
        }))
        .expect("serialize mmc pack");
        write_archive(
            &path,
            &[
                ("Instance/mmc-pack.json", pack.as_bytes()),
                ("Instance/minecraft/mods/example.jar", b"mod"),
            ],
        );

        install_pack(&path, &game_root, |_| {}).unwrap();
        assert_eq!(
            fs::read(game_root.join("mods/example.jar")).unwrap(),
            b"mod"
        );
        assert!(!game_root.join("mmc-pack.json").exists());

        fs::remove_file(path).expect("remove test pack");
        if game_root.exists() {
            fs::remove_dir_all(game_root).expect("remove game root");
        }
    }

    #[test]
    fn installs_complete_zip_without_runtime_or_personal_files() {
        let path = temporary_pack("install-complete-zip");
        let game_root = temporary_game_root("install-complete-zip");
        let profile = serde_json::to_string(&json!({
            "id": "1.21.1-neoforge-21.1.268",
            "inheritsFrom": "1.21.1",
            "type": "release",
            "libraries": [{"name": "net.neoforged:neoforge:21.1.268"}]
        }))
        .expect("serialize profile");
        write_archive(
            &path,
            &[
                (
                    "Pack/.minecraft/versions/1.21.1-neoforge-21.1.268/1.21.1-neoforge-21.1.268.json",
                    profile.as_bytes(),
                ),
                ("Pack/.minecraft/mods/example.jar", b"mod"),
                ("Pack/.minecraft/config/example.toml", b"enabled = true"),
                ("Pack/.minecraft/saves/world/level.dat", b"world"),
                ("Pack/.minecraft/logs/latest.log", b"log"),
                ("Pack/.minecraft/options.txt", b"fov:0.5"),
                (
                    "Pack/.minecraft/launcher_accounts.json",
                    b"{\"accounts\":{}}",
                ),
            ],
        );

        let report = install_pack(&path, &game_root, |_| {}).expect("install complete zip");

        assert_eq!(report.override_files, 2);
        assert_eq!(
            fs::read_to_string(game_root.join("mods/example.jar")).expect("read mod"),
            "mod"
        );
        assert!(game_root.join("config/example.toml").is_file());
        assert!(!game_root.join("saves").exists());
        assert!(!game_root.join("options.txt").exists());
        assert!(!game_root.join("launcher_accounts.json").exists());
        assert!(!game_root.join("versions").exists());

        fs::remove_file(path).expect("remove test pack");
        fs::remove_dir_all(game_root).expect("remove game root");
    }

    #[test]
    fn commit_hook_runs_before_commit_and_rolls_back_with_the_install() {
        let path = temporary_pack("install-commit-hook");
        let game_root = temporary_game_root("install-commit-hook");
        let profile = serde_json::to_string(&json!({
            "id": "1.21.1-neoforge-21.1.268",
            "inheritsFrom": "1.21.1",
            "type": "release",
            "libraries": [{"name": "net.neoforged:neoforge:21.1.268"}]
        }))
        .expect("serialize profile");
        write_archive(
            &path,
            &[
                (
                    "Pack/.minecraft/versions/1.21.1-neoforge-21.1.268/1.21.1-neoforge-21.1.268.json",
                    profile.as_bytes(),
                ),
                ("Pack/.minecraft/config/example.toml", b"new = true"),
            ],
        );
        fs::create_dir_all(game_root.join("config")).expect("create config");
        fs::write(game_root.join("config/example.toml"), b"old = true").expect("write old config");

        let error = install_pack_with_options_controlled_with_commit(
            &path,
            &game_root,
            &super::PackInstallOptions::default(),
            &CancelToken::new(),
            |transaction| {
                let marker = game_root.join("commit-marker");
                transaction.prepare_path(&marker)?;
                fs::write(&marker, b"ready")?;
                anyhow::bail!("abort before commit")
            },
            |_| {},
        )
        .expect_err("hook failure must abort the install");

        assert!(format!("{error:#}").contains("abort before commit"));
        assert_eq!(
            fs::read(game_root.join("config/example.toml")).expect("read restored config"),
            b"old = true"
        );
        assert!(!game_root.join("commit-marker").exists());

        fs::remove_file(path).expect("remove test pack");
        fs::remove_dir_all(game_root).expect("remove game root");
    }

    #[test]
    fn exports_instance_as_a_reimportable_mrpack() {
        let game_root = temporary_game_root("export");
        fs::create_dir_all(game_root.join("mods")).expect("create mods");
        fs::create_dir_all(game_root.join("config")).expect("create config");
        fs::create_dir_all(game_root.join("saves/world")).expect("create saves");
        fs::write(game_root.join("mods/example.jar"), b"mod").expect("write mod");
        fs::write(game_root.join("config/example.toml"), b"enabled = true").expect("write config");
        fs::write(game_root.join("saves/world/level.dat"), b"world").expect("write save");
        fs::write(game_root.join("options.txt"), b"fov:0.5").expect("write options");
        let destination = temporary_pack("export-output");
        let options = super::PackExportOptions {
            name: "Exported Pack".to_string(),
            version: "test-1".to_string(),
            game_version: "1.21.1".to_string(),
            loader: Some(super::LoaderRef {
                kind: LoaderKind::NeoForge,
                version: "21.1.268".to_string(),
            }),
            server: Some("mc.example.com:35383".to_string()),
            server_name: Some("Rhyme MC".to_string()),
            auto_join: true,
            include_user_files: false,
        };

        let report = super::export_instance_mrpack(&game_root, &destination, &options, |_| {})
            .expect("export instance");

        assert_eq!(report.file_count, 2);
        let descriptor = inspect_pack(&destination).expect("inspect exported pack");
        assert_eq!(descriptor.format, PackFormat::Modrinth);
        assert_eq!(descriptor.name, "Exported Pack");
        assert_eq!(descriptor.game_version.as_deref(), Some("1.21.1"));
        assert_eq!(
            descriptor.loader.expect("loader").kind,
            LoaderKind::NeoForge
        );
        assert_eq!(descriptor.server.as_deref(), Some("mc.example.com:35383"));
        assert_eq!(descriptor.server_name.as_deref(), Some("Rhyme MC"));
        assert!(descriptor.auto_join);
        assert_eq!(descriptor.overrides.len(), 2);

        let imported_root = temporary_game_root("export-import");
        install_pack(&destination, &imported_root, |_| {}).expect("reinstall exported pack");
        assert!(imported_root.join("mods/example.jar").is_file());
        assert!(imported_root.join("config/example.toml").is_file());
        assert!(!imported_root.join("saves").exists());
        assert!(!imported_root.join("options.txt").exists());
        assert!(
            imported_root
                .join(crate::ownership::MANAGED_FILES_RELATIVE_PATH)
                .is_file()
        );

        fs::remove_file(destination).expect("remove exported pack");
        fs::remove_dir_all(game_root).expect("remove export source");
        fs::remove_dir_all(imported_root).expect("remove imported root");
    }

    #[test]
    fn recovers_an_export_interrupted_during_backup_replacement() {
        let destination = temporary_pack("export-recovery");
        let backup = export_backup_path(&destination);
        fs::write(&backup, b"previous export").expect("write previous export");

        recover_interrupted_export(&destination, &backup).expect("recover export");

        assert_eq!(
            fs::read(&destination).expect("read recovered export"),
            b"previous export"
        );
        assert!(!backup.exists());
        let _ = fs::remove_file(destination);
    }

    #[test]
    fn cancelled_export_leaves_no_partial_archive() {
        let game_root = temporary_game_root("export-cancel");
        fs::create_dir_all(game_root.join("mods")).expect("create mods");
        fs::write(game_root.join("mods/example.jar"), b"mod").expect("write mod");
        let destination = temporary_pack("export-cancel-output");
        let options = super::PackExportOptions {
            name: "Cancelled Pack".to_string(),
            version: "test-1".to_string(),
            game_version: "1.21.1".to_string(),
            loader: None,
            server: None,
            server_name: None,
            auto_join: true,
            include_user_files: false,
        };
        let cancel = CancelToken::new();
        cancel.cancel();

        let error = super::export_instance_mrpack_with_control(
            &game_root,
            &destination,
            &options,
            |_| {},
            &cancel,
        )
        .expect_err("pre-cancelled export must stop");

        assert!(crate::task::is_cancelled_error(&error));
        assert!(!destination.exists());
        fs::remove_dir_all(game_root).expect("remove export source");
    }

    #[test]
    fn export_rejects_an_empty_loader_version() {
        let game_root = temporary_game_root("export-empty-loader");
        fs::create_dir_all(&game_root).expect("create game root");
        let destination = temporary_pack("export-empty-loader-output");
        let options = super::PackExportOptions {
            name: "Invalid Loader".to_string(),
            version: "test-1".to_string(),
            game_version: "1.21.1".to_string(),
            loader: Some(super::LoaderRef {
                kind: LoaderKind::NeoForge,
                version: "   ".to_string(),
            }),
            server: None,
            server_name: None,
            auto_join: true,
            include_user_files: false,
        };

        let error = super::export_instance_mrpack_with_control(
            &game_root,
            &destination,
            &options,
            |_| {},
            &CancelToken::new(),
        )
        .expect_err("empty loader versions must be rejected");

        assert!(format!("{error:#}").contains("加载器版本"));
        assert!(!destination.exists());
        fs::remove_dir_all(game_root).expect("remove export source");
    }

    #[test]
    fn cancelled_install_stops_before_reading_the_pack() {
        let game_root = temporary_game_root("install-cancel");
        let cancel = CancelToken::new();
        cancel.cancel();

        let error = super::install_pack_with_options_controlled(
            Path::new("missing-pack-for-cancellation.mrpack"),
            &game_root,
            &super::PackInstallOptions::default(),
            &cancel,
            |_| {},
        )
        .expect_err("pre-cancelled install must stop");

        assert!(crate::task::is_cancelled_error(&error));
        if game_root.exists() {
            fs::remove_dir_all(game_root).expect("remove game root");
        }
    }

    #[test]
    fn rejects_windows_incompatible_manifest_paths() {
        for path in [
            "mods/example.jar/",
            "mods/bad?.jar",
            "mods/bad|name.jar",
            "mods/COM1.txt",
            "mods/COM¹.txt",
        ] {
            assert!(
                validate_relative_path(path, "清单文件路径", false).is_err(),
                "{path} should be rejected"
            );
        }

        assert!(validate_relative_path("overrides/config/", "压缩包条目", true).is_ok());
    }

    #[test]
    fn rejects_remote_paths_that_collide_with_launcher_state() {
        let file = InstallFile {
            relative_path: "versions/1.21.1/1.21.1.json".to_string(),
            size: 1,
            sha256: Some("a".repeat(64)),
            sha1: None,
            sha512: None,
            download_urls: vec!["https://example.invalid/version.json".to_string()],
            local_path: None,
            curseforge_protected: false,
        };
        let error = super::validate_install_paths(&[file], &[])
            .expect_err("launcher-managed paths must be rejected");
        assert!(format!("{error:#}").contains("保留路径"));

        let override_entry = super::InstallableOverride {
            archive_name: "overrides/.mossbridge-tx/crashed/journal.json".to_string(),
            relative_path: ".mossbridge-tx/crashed/journal.json".to_string(),
            size: 1,
        };
        let error = super::validate_install_paths(&[], &[override_entry])
            .expect_err("transaction state must be rejected");
        assert!(format!("{error:#}").contains("保留路径"));
    }

    #[test]
    fn saturates_total_download_size_instead_of_panicking() {
        let descriptor = super::PackDescriptor {
            format: PackFormat::Modrinth,
            recommended_memory_mb: None,
            name: "Overflow".to_string(),
            version: "1.0.0".to_string(),
            project_id: None,
            game_version: None,
            loader: None,
            server: None,
            server_name: None,
            auto_join: true,
            files: vec![
                super::PackFile {
                    path: "mods/one.jar".to_string(),
                    side: FileSide::Both,
                    size: u64::MAX,
                    sha256: None,
                    sha1: None,
                    sha512: None,
                    downloads: vec!["https://example.com/one.jar".to_string()],
                },
                super::PackFile {
                    path: "mods/two.jar".to_string(),
                    side: FileSide::Both,
                    size: 1,
                    sha256: None,
                    sha1: None,
                    sha512: None,
                    downloads: vec!["https://example.com/two.jar".to_string()],
                },
            ],
            overrides: Vec::new(),
            packages: Vec::new(),
            content: Vec::new(),
            embedded_file_count: 0,
            embedded_bytes: 0,
            confidence: 1.0,
            evidence: Vec::new(),
            missing: Vec::new(),
            warnings: Vec::new(),
        };

        assert_eq!(descriptor.total_download_bytes(), u64::MAX);
    }

    #[test]
    fn seeds_world_once_without_managing_or_overwriting_player_data() {
        let pack = temporary_pack("world-seed");
        let root = temporary_game_root("world-seed");
        write_pack(
            &pack,
            &install_manifest(),
            &[
                ("overrides/saves/Map/level.dat", b"level"),
                ("overrides/saves/Map/region/r.0.0.mca", b"map"),
                ("overrides/saves/Map/session.lock", b"lock"),
                ("overrides/saves/Other/no-level.dat", b"skip"),
                ("overrides/options.txt", b"defaults"),
                ("overrides/servers.dat", b"skip"),
                ("overrides/config/demo.json", b"{}"),
            ],
        );
        let options = super::PackInstallOptions {
            seed_bundled_worlds: true,
            ..Default::default()
        };
        let result = super::install_pack_with_options(&pack, &root, &options, |_| {}).unwrap();
        assert_eq!(result.override_files, 4);
        assert_eq!(
            fs::read(root.join("saves/Map/region/r.0.0.mca")).unwrap(),
            b"map"
        );
        assert!(!root.join("saves/Other").exists());
        assert!(!root.join("servers.dat").exists());
        assert!(!root.join("saves/Map/session.lock").exists());
        fs::write(root.join("options.txt"), b"custom").unwrap();
        fs::write(root.join("saves/Map/level.dat"), b"progress").unwrap();
        super::install_pack_with_options(&pack, &root, &options, |_| {}).unwrap();
        assert_eq!(
            fs::read(root.join("saves/Map/level.dat")).unwrap(),
            b"progress"
        );
        assert_eq!(fs::read(root.join("options.txt")).unwrap(), b"custom");
        let store = crate::ownership::ManagedFileStore::load_or_recover(&root)
            .unwrap()
            .store;
        assert_eq!(store.files.len(), 1);
        fs::remove_file(pack).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn installs_client_overrides_and_reports_progress() {
        let pack = temporary_pack("install-overrides");
        let game_root = temporary_game_root("install-overrides");
        write_pack(
            &pack,
            &install_manifest(),
            &[
                ("overrides/config/example.toml", b"enabled = true"),
                ("client-overrides/resourcepacks/client.zip", b"pack"),
            ],
        );
        let mut progress = Vec::new();

        let report = install_pack(&pack, &game_root, |entry| {
            progress.push(entry.path.to_string());
        })
        .expect("install pack");

        assert_eq!(report.installed_files, 0);
        assert_eq!(report.skipped_files, 0);
        assert_eq!(report.override_files, 2);
        assert_eq!(progress.len(), 2);
        assert_eq!(
            fs::read_to_string(game_root.join("config/example.toml"))
                .expect("read installed override"),
            "enabled = true"
        );
        assert!(game_root.join("resourcepacks/client.zip").is_file());

        fs::remove_file(pack).expect("remove test pack");
        fs::remove_dir_all(game_root).expect("remove game root");
    }

    #[test]
    fn concurrent_saves_between_validation_and_backup_survive_pack_mutations() -> anyhow::Result<()>
    {
        use crate::ownership::{ManagedFileRecord, UpdateChange, UpdatePlan, UpdatePlanEntry};
        use crate::transaction::FileTransaction;
        for change in [
            UpdateChange::Added,
            UpdateChange::Changed,
            UpdateChange::Deleted,
        ] {
            let tmp = tempfile::tempdir()?;
            let root = tmp.path();
            let name = "pack.dat";
            let file = root.join(name);
            let old = if change == UpdateChange::Added {
                None
            } else {
                fs::write(&file, b"original")?;
                let digest = crate::download::hash_file_sha256(&file)?;
                Some(ManagedFileRecord {
                    relative_path: name.into(),
                    owner: "pack:test".into(),
                    source: "v1".into(),
                    applied_sha256: digest.clone(),
                    expected_sha256: digest,
                    protection: Default::default(),
                    updated_at: 1,
                })
            };
            let plan = UpdatePlan {
                entries: vec![UpdatePlanEntry {
                    relative_path: name.into(),
                    existing: old,
                    change,
                    desired: None,
                    reason: String::new(),
                }],
            };
            let cancel = CancelToken::new();
            let mut tx = FileTransaction::new(root, "concurrent-save")?;
            let prior = root.join("prior");
            fs::write(&prior, b"before")?;
            tx.prepare_path(&prior)?;
            fs::write(&prior, b"tentative")?;
            if change == UpdateChange::Deleted {
                plan.validate_deletion(&plan.entries[0], root, &cancel)?;
            } else {
                plan.validate_write(name, root, &cancel)?;
            }
            fs::write(&file, b"new edit")?;
            assert!(super::prepare_pack_path(&mut tx, &file, plan.entries_for(name)).is_err());
            drop(tx);
            assert_eq!(fs::read(&file)?, b"new edit");
            assert_eq!(fs::read(&prior)?, b"before");
        }
        Ok(())
    }

    #[test]
    fn pack_updates_preserve_user_files_and_delete_only_unchanged_managed_files() {
        let first_pack = temporary_pack("install-ownership-v1");
        let second_pack = temporary_pack("install-ownership-v2");
        let third_pack = temporary_pack("install-ownership-v3");
        let game_root = temporary_game_root("install-ownership");

        let mut first_manifest = install_manifest();
        first_manifest["versionId"] = json!("1.0.0");
        write_pack(
            &first_pack,
            &first_manifest,
            &[
                ("overrides/mods/managed.jar", b"managed v1"),
                ("overrides/config/settings.toml", b"default = true"),
            ],
        );
        let options = super::PackInstallOptions {
            owner_id: Some("integration-pack".to_string()),
            ..super::PackInstallOptions::default()
        };
        install_pack_with_options_controlled(
            &first_pack,
            &game_root,
            &options,
            &CancelToken::new(),
            |_| {},
        )
        .expect("install first pack");

        fs::write(game_root.join("mods/managed.jar"), b"user modified")
            .expect("modify managed file");
        fs::write(game_root.join("config/settings.toml"), b"user = true")
            .expect("modify user config");
        fs::create_dir_all(game_root.join("shaderpacks")).expect("create unknown directory");
        fs::write(game_root.join("shaderpacks/extra.zip"), b"unknown").expect("write unknown file");

        let mut second_manifest = install_manifest();
        second_manifest["versionId"] = json!("1.0.1");
        write_pack(
            &second_pack,
            &second_manifest,
            &[
                ("overrides/mods/managed.jar", b"managed v2"),
                ("overrides/mods/new.jar", b"new managed"),
                ("overrides/config/settings.toml", b"default = false"),
            ],
        );
        let report = install_pack_with_options_controlled(
            &second_pack,
            &game_root,
            &options,
            &CancelToken::new(),
            |_| {},
        )
        .expect("update pack");

        assert_eq!(report.deleted_files, 0);
        assert_eq!(report.conflict_files, 0);
        assert_eq!(report.protected_files, 2);
        assert_eq!(
            fs::read(game_root.join("mods/managed.jar")).expect("read preserved mod"),
            b"user modified"
        );
        assert_eq!(
            fs::read(game_root.join("config/settings.toml")).expect("read preserved config"),
            b"user = true"
        );
        assert_eq!(
            fs::read(game_root.join("mods/new.jar")).expect("read new managed mod"),
            b"new managed"
        );
        assert!(
            game_root.join("shaderpacks/extra.zip").is_file(),
            "unknown extra files must be preserved"
        );

        let mut third_manifest = install_manifest();
        third_manifest["versionId"] = json!("1.0.2");
        write_pack(&third_pack, &third_manifest, &[]);
        let report = install_pack_with_options_controlled(
            &third_pack,
            &game_root,
            &options,
            &CancelToken::new(),
            |_| {},
        )
        .expect("remove managed file");

        assert_eq!(report.deleted_files, 1);
        assert!(!game_root.join("mods/new.jar").exists());
        assert!(game_root.join("mods/managed.jar").is_file());
        assert!(game_root.join("config/settings.toml").is_file());
        assert!(game_root.join("shaderpacks/extra.zip").is_file());

        fs::remove_file(first_pack).expect("remove first pack");
        fs::remove_file(second_pack).expect("remove second pack");
        fs::remove_file(third_pack).expect("remove third pack");
        fs::remove_dir_all(game_root).expect("remove game root");
    }

    #[test]
    fn fresh_publication_rolls_back_and_upgrade_preserves_local_edits() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("pack.zip");
        let root = dir.path().join("game");
        let marker = root.join(".mossbridge/pending");
        fs::create_dir_all(marker.parent().unwrap()).unwrap();
        fs::write(&marker, b"pending").unwrap();
        let entries = [
            ("overrides/config/a.toml", b"original".as_slice()),
            ("overrides/mods/stable.jar", b"stable"),
            ("overrides/mods/change.jar", b"old"),
        ];
        write_pack(&pack, &install_manifest(), &entries);
        let mut opts = super::PackInstallOptions {
            seed_bundled_worlds: true,
            ..Default::default()
        };
        let cancel = CancelToken::new();
        let error = install_pack_with_options_controlled_with_commit(
            &pack,
            &root,
            &opts,
            &cancel,
            |_| {
                assert!(root.join("mods/stable.jar").is_file());
                anyhow::bail!("abort publication")
            },
            |_| {},
        )
        .unwrap_err();
        assert!(error.to_string().contains("abort publication"));
        assert!(!root.join("mods").exists() && !root.join("config").exists());
        assert!(marker.is_file());
        install_pack_with_options_controlled(&pack, &root, &opts, &cancel, |_| {}).unwrap();
        opts.update_owner =
            Some(stable_pack_owner_id(&inspect_pack(&pack).unwrap(), &pack, None).unwrap());
        fs::write(root.join("config/a.toml"), b"mine").unwrap();
        fs::write(root.join("mods/mine.jar"), b"other").unwrap();
        write_pack(
            &pack,
            &install_manifest(),
            &[entries[0], entries[1], (entries[2].0, b"new")],
        );
        let report =
            install_pack_with_options_controlled(&pack, &root, &opts, &cancel, |_| {}).unwrap();
        assert_eq!(report.override_files, 1);
        assert_eq!(report.skipped_files, 2);
        assert_eq!(fs::read(root.join("mods/change.jar")).unwrap(), b"new");
        assert_eq!(fs::read(root.join("config/a.toml")).unwrap(), b"mine");
        assert_eq!(fs::read(root.join("mods/mine.jar")).unwrap(), b"other");
    }

    fn many_entries() -> Vec<(String, Vec<u8>)> {
        (0..80)
            .map(|index| {
                let length = if index % 13 == 0 {
                    300_000 + index
                } else {
                    index
                };
                (
                    format!("overrides/config/目录{}/item-{index}.toml", index % 5),
                    vec![index as u8; length],
                )
            })
            .collect()
    }

    #[test]
    fn parallel_extract_checks_content_progress_and_world_seed() {
        let temp = tempfile::tempdir().unwrap();
        let pack = temp.path().join("demo.mrpack");
        let game = temp.path().join("fresh");
        let mut data = many_entries();
        data.extend([
            ("overrides/options.txt".into(), b"lang:zh_cn".to_vec()),
            ("overrides/saves/Test/level.dat".into(), b"test".to_vec()),
            (
                "overrides/saves/Test/session.lock".into(),
                b"must-not-copy".to_vec(),
            ),
        ]);
        let mut writer = ZipWriter::new(File::create(&pack).unwrap());
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        writer.start_file("modrinth.index.json", options).unwrap();
        writer
            .write_all(install_manifest().to_string().as_bytes())
            .unwrap();
        for (name, bytes) in &data {
            writer.start_file(name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        drop(writer.finish().unwrap());
        let mut paths = std::collections::HashSet::new();
        let report = super::install_pack_with_options(
            &pack,
            &game,
            &super::PackInstallOptions {
                seed_bundled_worlds: true,
                ..Default::default()
            },
            |event| {
                assert_eq!(event.current, paths.len() + 1);
                assert_eq!(event.total, data.len() - 1);
                assert!(paths.insert(event.path.to_owned()));
            },
        )
        .unwrap();
        assert_eq!(report.override_files, data.len() - 1);
        for (name, bytes) in &data {
            let relative = name.strip_prefix("overrides/").unwrap();
            let path = game.join(relative);
            if relative.ends_with("session.lock") {
                assert!(!path.exists());
                continue;
            }
            assert!(paths.contains(relative));
            assert_eq!(&fs::read(&path).unwrap(), bytes);
        }
    }

    #[test]
    fn parallel_extract_cancel_joins_workers_before_rollback_and_retry() {
        let temp = tempfile::tempdir().unwrap();
        let pack = temp.path().join("demo.mrpack");
        let root = temp.path().join("game");
        let data = many_entries();
        let entries = data
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_slice()))
            .collect::<Vec<_>>();
        write_pack(&pack, &install_manifest(), &entries);
        let opts = super::PackInstallOptions {
            seed_bundled_worlds: true,
            ..Default::default()
        };
        let cancel = CancelToken::new();
        let result = install_pack_with_options_controlled(&pack, &root, &opts, &cancel, |event| {
            if event.current == 4 {
                cancel.cancel();
            }
        });
        assert!(crate::is_cancelled_error(&result.unwrap_err()));
        assert!(!root.join("config").exists());
        assert!(!root.join(".mossbridge/managed-files.json").exists());
        assert_eq!(
            super::install_pack_with_options(&pack, &root, &opts, |_| {})
                .unwrap()
                .override_files,
            entries.len()
        );
    }

    #[test]
    fn staged_pack_preserves_files_that_appear_during_install() {
        let temp = tempfile::tempdir().unwrap();
        let pack = temp.path().join("demo.mrpack");
        let game = temp.path().join("existing-empty");
        fs::create_dir_all(&game).unwrap();
        let data = many_entries();
        let mut entries = data
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_slice()))
            .collect::<Vec<_>>();
        entries.push(("overrides/options.txt", b"ignored"));
        write_pack(&pack, &install_manifest(), &entries);
        let conflict = game.join("config/my-change.toml");
        let error = install_pack(&pack, &game, |event| {
            if event.current == 4 {
                assert!(!game.join("config").exists());
                fs::create_dir(game.join("config")).unwrap();
                fs::write(&conflict, b"mine").unwrap();
            }
        })
        .unwrap_err();
        assert!(format!("{error:#}").contains("已出现"), "{error:#}");
        assert_eq!(fs::read(&conflict).unwrap(), b"mine");
        assert_eq!(fs::read_dir(game.join("config")).unwrap().count(), 1);
        assert!(!game.join("options.txt").exists());
    }

    #[test]
    fn parallel_extract_crc_failure_keeps_original_instance_intact() {
        let temp = tempfile::tempdir().unwrap();
        let pack = temp.path().join("demo.mrpack");
        let root = temp.path().join("game");
        let data = many_entries();
        let entries = data
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_slice()))
            .collect::<Vec<_>>();
        write_pack(&pack, &install_manifest(), &entries);
        let mut bytes = fs::read(&pack).unwrap();
        let pos = bytes.windows(60).position(|v| v == [73u8; 60]).unwrap();
        bytes[pos] ^= 1;
        fs::write(&pack, bytes).unwrap();
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::write(root.join("mods/keep.jar"), b"mine").unwrap();
        let job = crate::TaskRegistry::new(2).start("pack-install");
        // An explicit source avoids hashing every ZIP member for a fallback
        // owner ID, so this CRC failure occurs during extraction, after writes.
        let opts = super::PackInstallOptions {
            owner_id: Some("test-source".into()),
            ..Default::default()
        };
        let err =
            super::install_pack_planned(&pack, &root, &opts, &job.context(), |_| Ok(()), |_| {})
                .unwrap_err();
        assert!(format!("{err:#}").contains("item-73.toml"), "{err:#}");
        let steps = job.task().snapshot().runtime_steps;
        assert_eq!(steps[4].status, crate::plan::StepStatus::Failed);
        for (name, _) in entries {
            assert!(!root.join(name.strip_prefix("overrides/").unwrap()).exists());
        }
        assert_eq!(fs::read(root.join("mods/keep.jar")).unwrap(), b"mine");
        assert!(!root.join(".mossbridge/managed-files.json").exists());
    }

    #[test]
    fn planned_pack_reuses_comparison_but_never_clobbers_user_edits() {
        use crate::plan::StepStatus;
        let temp = tempfile::tempdir().unwrap();
        let pack = temp.path().join("demo.mrpack");
        let root = temp.path().join("instance");
        write_pack(
            &pack,
            &install_manifest(),
            &[
                ("overrides/mods/test.jar", b"stable"),
                ("overrides/config/game.toml", b"original"),
            ],
        );
        let mut opts = super::PackInstallOptions::default();
        let registry = crate::TaskRegistry::new(8);
        let install = |options: &super::PackInstallOptions| {
            let job = registry.start("pack-install");
            let report = super::install_pack_planned(
                &pack,
                &root,
                options,
                &job.context(),
                |_| Ok(()),
                |_| {},
            )
            .unwrap();
            let task = job.task().snapshot();
            assert_eq!(task.runtime_steps.len(), 7);
            assert!(
                task.runtime_steps
                    .iter()
                    .all(|s| s.status == StepStatus::Completed)
            );
            assert_eq!(task.recovery.cached_files, report.cached_files);
            job.complete();
            report
        };
        assert_eq!(install(&opts).cached_files, 0);
        opts.update_owner =
            Some(stable_pack_owner_id(&inspect_pack(&pack).unwrap(), &pack, None).unwrap());
        let warm = install(&opts);
        assert_eq!(warm.cached_files, 2);
        assert_eq!(warm.override_files, 0);
        let config = root.join("config/game.toml");
        fs::write(&config, b"modified").unwrap();
        let changed = install(&opts);
        assert_eq!(changed.cached_files, 1);
        assert_eq!(fs::read(&config).unwrap(), b"modified");
        assert_eq!(changed.protected_files, 1);
        fs::write(root.join(".mossbridge/pack-integrity-v1.json"), b"bad").unwrap();
        assert_eq!(install(&opts).cached_files, 0);
        assert_eq!(fs::read(&config).unwrap(), b"modified");
    }

    #[test]
    fn update_snapshot_is_after_comparison_and_before_any_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let pack = temp.path().join("sample.mrpack");
        let root = temp.path().join("instance");
        let jar = root.join("mods/test.jar");
        let ledger = root.join(crate::ownership::MANAGED_FILES_RELATIVE_PATH);
        write_pack(
            &pack,
            &install_manifest(),
            &[("overrides/mods/test.jar", b"before")],
        );
        install_pack(&pack, &root, |_| {}).unwrap();
        let original = fs::read(&ledger).unwrap();
        let options = super::PackInstallOptions {
            update_owner: Some(
                stable_pack_owner_id(&inspect_pack(&pack).unwrap(), &pack, None).unwrap(),
            ),
            ..Default::default()
        };
        let registry = crate::TaskRegistry::new(8);
        let job = registry.start("instance-files");
        let report = super::update_pack_planned(&pack, &root, &options, &job.context(), || {
            anyhow::bail!("unexpected backup")
        })
        .unwrap();
        assert!(!report.snapshot_ready);
        assert_eq!(fs::read(&ledger).unwrap(), original);
        let steps = job.task().snapshot().runtime_steps;
        assert_eq!(steps.len(), 8);
        assert_eq!(steps[3].id, "pack-backup");

        write_pack(
            &pack,
            &install_manifest(),
            &[("overrides/mods/test.jar", b"after")],
        );
        let fail = registry.start("instance-files");
        let msg = super::update_pack_planned(&pack, &root, &options, &fail.context(), || {
            anyhow::bail!("no space")
        })
        .unwrap_err();
        assert!(format!("{msg:#}").contains("no space"));
        assert!(!format!("{msg:#}").contains("已保留"));
        assert_eq!(
            fail.task().snapshot().runtime_steps[3].status,
            crate::plan::StepStatus::Failed
        );
        assert_eq!(fs::read(&jar).unwrap(), b"before");
        assert_eq!(fs::read(&ledger).unwrap(), original);

        let cancelled = registry.start("instance-files");
        let token = cancelled.context().cancel_token();
        let err =
            super::update_pack_planned(&pack, &root, &options, &cancelled.context(), move || {
                token.cancel();
                Ok(())
            })
            .unwrap_err();
        assert!(crate::is_cancelled_error(&err));
        assert_eq!(fs::read(&jar).unwrap(), b"before");
        assert_eq!(fs::read(&ledger).unwrap(), original);

        let change = registry.start("instance-files");
        let file = jar.clone();
        let err =
            super::update_pack_planned(&pack, &root, &options, &change.context(), move || {
                fs::write(file, b"player")?;
                Ok(())
            })
            .unwrap_err();
        assert!(format!("{err:#}").contains("已保留"));
        assert_eq!(fs::read(jar).unwrap(), b"player");
        assert_eq!(fs::read(ledger).unwrap(), original);
    }

    #[test]
    fn update_with_only_new_source_still_keeps_rollback_point() {
        let temp = tempfile::tempdir().unwrap();
        let pack = temp.path().join("sample.mrpack");
        let root = temp.path().join("instance");
        let files = [("overrides/mods/test.jar", b"same".as_slice())];
        let mut manifest = install_manifest();
        write_pack(&pack, &manifest, &files);
        install_pack(&pack, &root, |_| {}).unwrap();
        let options = super::PackInstallOptions {
            update_owner: Some(
                stable_pack_owner_id(&inspect_pack(&pack).unwrap(), &pack, None).unwrap(),
            ),
            ..Default::default()
        };
        manifest["versionId"] = json!("1.0-new");
        write_pack(&pack, &manifest, &files);
        let job = crate::TaskRegistry::new(2).start("instance-files");
        let report =
            super::update_pack_planned(&pack, &root, &options, &job.context(), || Ok(())).unwrap();
        assert!(report.snapshot_ready);
        assert_eq!(report.override_files, 0);
        assert!(
            crate::ownership::ManagedFileStore::snapshot(&root)
                .unwrap()
                .files[0]
                .source
                .ends_with("1.0-new")
        );
    }

    #[test]
    fn planned_pack_does_not_trust_a_stale_cache_at_commit() {
        let temp = tempfile::tempdir().unwrap();
        let pack = temp.path().join("fixture.mrpack");
        let root = temp.path().join("game");
        write_pack(
            &pack,
            &install_manifest(),
            &[("overrides/mods/test.jar", b"stable")],
        );
        install_pack(&pack, &root, |_| {}).unwrap();
        let opts = super::PackInstallOptions {
            update_owner: Some(
                stable_pack_owner_id(&inspect_pack(&pack).unwrap(), &pack, None).unwrap(),
            ),
            ..Default::default()
        };
        let path = root.join("mods/test.jar");
        let stamp = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, b"edited").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(stamp)
            .unwrap();
        let job = crate::TaskRegistry::new(2).start("instance-files");
        let result =
            super::install_pack_planned(&pack, &root, &opts, &job.context(), |_| Ok(()), |_| {});
        assert_eq!(fs::read(&path).unwrap(), b"edited");
        let snap = job.task().snapshot();
        if snap.recovery.cached_files > 0 {
            assert!(result.is_err());
            assert_eq!(
                snap.runtime_steps[5].status,
                crate::plan::StepStatus::Failed
            );
            assert_eq!(
                snap.runtime_steps[6].status,
                crate::plan::StepStatus::Skipped
            );
        } else {
            assert_eq!(result.unwrap().protected_files, 1);
        }
    }

    #[test]
    fn planned_pack_commit_failure_and_cancellation_rollback_ledger_and_outputs() {
        use crate::plan::StepStatus;
        let temp = tempfile::tempdir().unwrap();
        let pack = temp.path().join("demo.mrpack");
        let root = temp.path().join("instance");
        write_pack(
            &pack,
            &install_manifest(),
            &[("overrides/mods/test.jar", b"original")],
        );
        let mut opts = super::PackInstallOptions::default();
        install_pack(&pack, &root, |_| {}).unwrap();
        opts.update_owner =
            Some(stable_pack_owner_id(&inspect_pack(&pack).unwrap(), &pack, None).unwrap());
        let ledger = root.join(".mossbridge/managed-files.json");
        let cache = root.join(".mossbridge/pack-integrity-v1.json");
        let baseline = (fs::read(&ledger).unwrap(), fs::read(&cache).unwrap());
        write_pack(
            &pack,
            &install_manifest(),
            &[("overrides/mods/test.jar", b"changed")],
        );
        for cancel in [true, false] {
            let job = crate::TaskRegistry::new(2).start("instance-files");
            let token = job.context().cancel_token();
            let result = super::install_pack_planned(
                &pack,
                &root,
                &opts,
                &job.context(),
                move |_| {
                    if cancel {
                        token.cancel();
                        Ok(())
                    } else {
                        anyhow::bail!("simulated commit failure")
                    }
                },
                |_| {},
            );
            assert!(result.is_err());
            let last = job.task().snapshot().runtime_steps.pop().unwrap();
            assert_eq!(last.id, "pack-commit");
            assert_eq!(
                last.status,
                if cancel {
                    StepStatus::Cancelled
                } else {
                    StepStatus::Failed
                }
            );
            assert_eq!(fs::read(root.join("mods/test.jar")).unwrap(), b"original");
            assert_eq!(fs::read(&ledger).unwrap(), baseline.0);
            assert_eq!(fs::read(&cache).unwrap(), baseline.1);
        }
    }

    #[test]
    fn explicit_upgrade_reuses_existing_content_owner_only_on_request() {
        let a = temporary_pack("explicit-a");
        let b = temporary_pack("explicit-b");
        let root = temporary_game_root("explicit-upgrade");
        let manifest = install_manifest();
        write_pack(&a, &manifest, &[("overrides/mods/old.jar", b"old")]);
        write_pack(&b, &manifest, &[("overrides/mods/new.jar", b"new")]);
        let cancel = CancelToken::new();
        let mut options = super::PackInstallOptions::default();
        install_pack_with_options_controlled(&a, &root, &options, &cancel, |_| {}).unwrap();
        options.update_owner = Some("pack:zip:wrong".into());
        assert!(
            install_pack_with_options_controlled(&b, &root, &options, &cancel, |_| {}).is_err()
        );
        assert!(root.join("mods/old.jar").is_file());
        options.update_owner =
            Some(stable_pack_owner_id(&inspect_pack(&a).unwrap(), &a, None).unwrap());
        let ledger = root.join(".mossbridge/managed-files.json");
        let original = fs::read(&ledger).unwrap();
        let old = fs::read(root.join("mods/old.jar")).unwrap();
        let world = root.join("saves/keep");
        fs::create_dir_all(&world).unwrap();
        fs::write(world.join("level.dat"), b"world").unwrap();
        let error = install_pack_with_options_controlled_with_commit(
            &b,
            &root,
            &options,
            &cancel,
            |_| {
                assert!(!root.join("mods/old.jar").exists());
                assert!(root.join("mods/new.jar").exists());
                anyhow::bail!("simulated upgrade commit failure")
            },
            |_| {},
        )
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("simulated upgrade commit failure")
        );
        assert_eq!(fs::read(&ledger).unwrap(), original);
        assert_eq!(fs::read(root.join("mods/old.jar")).unwrap(), old);
        assert!(!root.join("mods/new.jar").exists());
        assert_eq!(fs::read(world.join("level.dat")).unwrap(), b"world");
        let report =
            install_pack_with_options_controlled(&b, &root, &options, &cancel, |_| {}).unwrap();
        assert_eq!(report.deleted_files, 1);
        assert!(!root.join("mods/old.jar").exists());
        assert_eq!(fs::read(root.join("mods/new.jar")).unwrap(), b"new");
        fs::remove_file(a).unwrap();
        fs::remove_file(b).unwrap();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stable_pack_owner_uses_modrinth_project_id_not_display_name() {
        let first_pack = temporary_pack("owner-project-a");
        let second_pack = temporary_pack("owner-project-b");
        let mut first_manifest = install_manifest();
        first_manifest["name"] = json!("Same Display Name");
        first_manifest["projectId"] = json!("project-alpha");
        first_manifest["versionId"] = json!("1.0.0");
        write_pack(&first_pack, &first_manifest, &[]);

        let mut second_manifest = first_manifest.clone();
        second_manifest["projectId"] = json!("project-beta");
        second_manifest["versionId"] = json!("2.0.0");
        write_pack(&second_pack, &second_manifest, &[]);

        let first = inspect_pack(&first_pack).expect("inspect first pack");
        let second = inspect_pack(&second_pack).expect("inspect second pack");
        let first_owner = stable_pack_owner_id(&first, &first_pack, None).expect("first owner");
        let second_owner = stable_pack_owner_id(&second, &second_pack, None).expect("second owner");

        assert_eq!(first_owner, "pack:modrinth:project-alpha");
        assert_eq!(second_owner, "pack:modrinth:project-beta");
        assert_ne!(first_owner, second_owner);

        fs::remove_file(first_pack).expect("remove first pack");
        fs::remove_file(second_pack).expect("remove second pack");
    }

    #[test]
    fn same_display_name_with_different_projects_does_not_take_over_files() {
        let first_pack = temporary_pack("owner-install-project-a");
        let second_pack = temporary_pack("owner-install-project-b");
        let game_root = temporary_game_root("owner-install-projects");
        let mut first_manifest = install_manifest();
        first_manifest["name"] = json!("Same Display Name");
        first_manifest["projectId"] = json!("project-alpha");
        first_manifest["versionId"] = json!("1.0.0");
        write_pack(
            &first_pack,
            &first_manifest,
            &[("overrides/mods/shared.jar", b"alpha")],
        );

        let mut second_manifest = first_manifest.clone();
        second_manifest["projectId"] = json!("project-beta");
        second_manifest["versionId"] = json!("2.0.0");
        write_pack(
            &second_pack,
            &second_manifest,
            &[("overrides/mods/shared.jar", b"beta")],
        );

        install_pack_with_options_controlled(
            &first_pack,
            &game_root,
            &super::PackInstallOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .expect("install first project");
        let report = install_pack_with_options_controlled(
            &second_pack,
            &game_root,
            &super::PackInstallOptions::default(),
            &CancelToken::new(),
            |_| {},
        )
        .expect("install second project");

        assert_eq!(report.conflict_files, 1);
        assert_eq!(
            fs::read(game_root.join("mods/shared.jar")).expect("read preserved file"),
            b"alpha"
        );
        let store = ManagedFileStore::load(&game_root).expect("load ownership");
        assert_eq!(store.files.len(), 1);
        assert_eq!(store.files[0].owner, "pack:modrinth:project-alpha");

        fs::remove_file(first_pack).expect("remove first pack");
        fs::remove_file(second_pack).expect("remove second pack");
        fs::remove_dir_all(game_root).expect("remove game root");
    }

    #[test]
    fn caller_owner_is_stable_across_pack_versions() {
        let first_pack = temporary_pack("owner-caller-v1");
        let second_pack = temporary_pack("owner-caller-v2");
        let mut first_manifest = install_manifest();
        first_manifest["name"] = json!("Same Display Name");
        first_manifest["versionId"] = json!("1.0.0");
        write_pack(&first_pack, &first_manifest, &[]);
        let mut second_manifest = first_manifest.clone();
        second_manifest["versionId"] = json!("1.0.1");
        write_pack(&second_pack, &second_manifest, &[]);

        let first = inspect_pack(&first_pack).expect("inspect first pack");
        let second = inspect_pack(&second_pack).expect("inspect second pack");
        let first_owner =
            stable_pack_owner_id(&first, &first_pack, Some("server:pack-42")).expect("first owner");
        let second_owner = stable_pack_owner_id(&second, &second_pack, Some("server:pack-42"))
            .expect("second owner");

        assert_eq!(first_owner, "pack:source:server:pack-42");
        assert_eq!(first_owner, second_owner);

        fs::remove_file(first_pack).expect("remove first pack");
        fs::remove_file(second_pack).expect("remove second pack");
    }

    #[test]
    fn curseforge_owner_is_stable_when_file_ids_change() {
        let mut descriptor = super::PackDescriptor {
            format: PackFormat::CurseForge,
            recommended_memory_mb: None,
            name: "Same Display Name".to_string(),
            version: "1.0.0".to_string(),
            project_id: None,
            game_version: Some("1.21.1".to_string()),
            loader: None,
            server: None,
            server_name: None,
            auto_join: true,
            files: Vec::new(),
            overrides: Vec::new(),
            packages: vec![PackPackage {
                project_id: 4242,
                file_id: 100,
                required: true,
            }],
            content: Vec::new(),
            embedded_file_count: 0,
            embedded_bytes: 0,
            confidence: 1.0,
            evidence: Vec::new(),
            missing: Vec::new(),
            warnings: Vec::new(),
        };
        let first =
            stable_pack_owner_id(&descriptor, Path::new("unused"), None).expect("first owner");
        descriptor.version = "1.0.1".to_string();
        descriptor.packages[0].file_id = 200;
        let second =
            stable_pack_owner_id(&descriptor, Path::new("unused"), None).expect("second owner");

        assert_eq!(first, second);
        assert!(first.starts_with("pack:curseforge:"));
        assert!(!first.contains("same display name"));
    }

    #[test]
    fn curseforge_owner_distinguishes_same_name_project_sets() {
        let mut descriptor = super::PackDescriptor {
            format: PackFormat::CurseForge,
            recommended_memory_mb: None,
            name: "Same Display Name".to_string(),
            version: "1.0.0".to_string(),
            project_id: None,
            game_version: Some("1.21.1".to_string()),
            loader: None,
            server: None,
            server_name: None,
            auto_join: true,
            files: Vec::new(),
            overrides: Vec::new(),
            packages: vec![PackPackage {
                project_id: 4242,
                file_id: 100,
                required: true,
            }],
            content: Vec::new(),
            embedded_file_count: 0,
            embedded_bytes: 0,
            confidence: 1.0,
            evidence: Vec::new(),
            missing: Vec::new(),
            warnings: Vec::new(),
        };
        let first =
            stable_pack_owner_id(&descriptor, Path::new("unused"), None).expect("first owner");
        descriptor.packages[0].project_id = 9999;
        let second =
            stable_pack_owner_id(&descriptor, Path::new("unused"), None).expect("second owner");

        assert_ne!(first, second);
        assert!(first.starts_with("pack:curseforge:"));
        assert!(second.starts_with("pack:curseforge:"));
    }

    #[test]
    fn complete_zip_owner_uses_normalized_content_digest() {
        let pack = temporary_pack("owner-complete-zip");
        write_archive(
            &pack,
            &[
                ("Pack/.minecraft/mods/example.jar", b"mod"),
                ("Pack/.minecraft/config/example.toml", b"config = true"),
            ],
        );
        let descriptor = inspect_pack(&pack).expect("inspect complete zip");
        let owner = stable_pack_owner_id(&descriptor, &pack, None).expect("owner");
        let digest = normalized_pack_content_sha256(&pack, &CancelToken::new()).expect("digest");

        assert_eq!(owner, format!("pack:zip:{digest}"));
        assert!(!owner.contains(descriptor.name.trim()));

        fs::remove_file(pack).expect("remove pack");
    }

    #[test]
    fn legacy_pack_install_preserves_unowned_files_without_ownership_records() {
        let pack = temporary_pack("install-legacy-unowned");
        let game_root = temporary_game_root("install-legacy-unowned");
        fs::create_dir_all(game_root.join("mods")).expect("create mods");
        fs::write(game_root.join("mods/managed.jar"), b"legacy unowned")
            .expect("write legacy file");
        write_pack(
            &pack,
            &install_manifest(),
            &[("overrides/mods/managed.jar", b"pack content")],
        );

        let report = install_pack(&pack, &game_root, |_| {}).expect("install pack");

        assert_eq!(report.conflict_files, 1);
        assert_eq!(
            fs::read(game_root.join("mods/managed.jar")).expect("read legacy file"),
            b"legacy unowned"
        );
        let store = ManagedFileStore::load(&game_root).expect("load ownership store");
        assert!(
            store.files.is_empty(),
            "unowned legacy files must not be adopted automatically"
        );

        fs::remove_file(pack).expect("remove test pack");
        fs::remove_dir_all(game_root).expect("remove game root");
    }

    #[test]
    fn installs_wrapped_pack_and_skips_server_overrides() {
        let pack = temporary_pack("install-wrapped");
        let game_root = temporary_game_root("install-wrapped");
        let file = File::create(&pack).expect("create test pack");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);

        writer
            .start_file("Wrapped/modrinth.index.json", options)
            .expect("start manifest");
        writer
            .write_all(
                serde_json::to_string(&install_manifest())
                    .expect("serialize manifest")
                    .as_bytes(),
            )
            .expect("write manifest");
        writer
            .start_file("Wrapped/overrides/config/example.toml", options)
            .expect("start override");
        writer.write_all(b"enabled = true").expect("write override");
        writer
            .start_file("Wrapped/server-overrides/secret.toml", options)
            .expect("start server override");
        writer
            .write_all(b"server only")
            .expect("write server override");
        writer.finish().expect("finish test pack");

        let report = install_pack(&pack, &game_root, |_| {}).expect("install wrapped pack");

        assert_eq!(report.override_files, 1);
        assert!(game_root.join("config/example.toml").is_file());
        assert!(!game_root.join("secret.toml").exists());

        fs::remove_file(pack).expect("remove test pack");
        fs::remove_dir_all(game_root).expect("remove game root");
    }

    #[test]
    fn rejects_unsafe_override_paths_without_writing_outside_the_game_root() {
        let pack = temporary_pack("install-unsafe");
        let game_root = temporary_game_root("install-unsafe");
        write_pack(
            &pack,
            &install_manifest(),
            &[("overrides/../escape.txt", b"nope")],
        );

        let error = install_pack(&pack, &game_root, |_| {}).expect_err("reject unsafe override");

        assert!(format!("{error:#}").contains("非法路径段"));
        assert!(!game_root.join("escape.txt").exists());
        assert!(
            !game_root
                .parent()
                .expect("parent")
                .join("escape.txt")
                .exists()
        );

        fs::remove_file(pack).expect("remove test pack");
        if game_root.exists() {
            fs::remove_dir_all(game_root).expect("remove game root");
        }
    }

    #[test]
    fn rejects_remote_files_without_a_cryptographic_hash() {
        let pack = temporary_pack("install-no-hash");
        let game_root = temporary_game_root("install-no-hash");
        let mut manifest = minimal_manifest();
        manifest["files"][0]["hashes"] = json!({});
        write_pack(&pack, &manifest, &[]);

        let error = install_pack(&pack, &game_root, |_| {}).expect_err("reject unhashed file");

        assert!(format!("{error:#}").contains("缺少 SHA-256/SHA-1/SHA-512"));

        fs::remove_file(pack).expect("remove test pack");
        if game_root.exists() {
            fs::remove_dir_all(game_root).expect("remove game root");
        }
    }

    #[test]
    fn rejects_paths_that_are_both_files_and_directories() {
        let pack = temporary_pack("install-path-collision");
        let game_root = temporary_game_root("install-path-collision");
        write_pack(
            &pack,
            &minimal_manifest(),
            &[("overrides/mods/example.jar/nested.toml", b"collision")],
        );

        let error = install_pack(&pack, &game_root, |_| {}).expect_err("reject path collision");

        assert!(format!("{error:#}").contains("同时作为文件和目录"));

        fs::remove_file(pack).expect("remove test pack");
        if game_root.exists() {
            fs::remove_dir_all(game_root).expect("remove game root");
        }
    }

    #[test]
    fn reports_empty_installation_without_remote_or_override_files() {
        let pack = temporary_pack("install-empty");
        let game_root = temporary_game_root("install-empty");
        write_pack(&pack, &install_manifest(), &[]);

        let report = install_pack(&pack, &game_root, |_| {}).expect("install empty pack");

        assert_eq!(report, super::PackInstallReport::default());
        assert!(game_root.is_dir());

        fs::remove_file(pack).expect("remove test pack");
        fs::remove_dir_all(game_root).expect("remove game root");
    }

    #[test]
    fn pack_downloads_fall_back_to_the_next_candidate_source() {
        let payload = b"fallback payload";
        let server = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = server.local_addr().expect("test server address");
        let handle = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = server.accept().expect("accept test request");
                let mut request = [0_u8; 2048];
                let _ = stream.read(&mut request);
                let (status, body) = if index == 0 {
                    ("404 Not Found", b"missing".as_slice())
                } else {
                    ("200 OK", payload.as_slice())
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                stream.write_all(header.as_bytes()).unwrap();
                stream.write_all(body).unwrap();
            }
        });

        let game_root = temporary_game_root("candidate-fallback");
        fs::create_dir_all(&game_root).unwrap();
        let base = format!("http://{address}");
        let file = InstallFile {
            relative_path: "mods/example.jar".to_string(),
            size: payload.len() as u64,
            sha256: Some(hex::encode(Sha256::digest(payload))),
            sha1: None,
            sha512: None,
            download_urls: vec![format!("{base}/missing.jar"), format!("{base}/example.jar")],
            local_path: None,
            curseforge_protected: false,
        };
        let report = download_pack_file(
            &http::client().unwrap(),
            &game_root,
            &file,
            None,
            &CancelToken::new(),
        )
        .expect("fallback download should succeed");

        assert_eq!(report.status, DownloadStatus::Downloaded);
        assert_eq!(report.attempts.len(), 2);
        assert_eq!(
            fs::read(game_root.join("mods/example.jar")).unwrap(),
            payload
        );
        handle.join().unwrap();
        fs::remove_dir_all(game_root).unwrap();
    }

    #[test]
    fn curseforge_protected_downloads_require_https_before_network_access() {
        let root = temporary_game_root("curseforge-https");
        fs::create_dir_all(&root).expect("create game root");
        let file = InstallFile {
            relative_path: "mods/example.jar".to_string(),
            size: 4,
            sha1: Some("a".repeat(40)),
            sha256: None,
            sha512: None,
            download_urls: vec!["http://edge.forgecdn.net/files/1/2/example.jar".to_string()],
            local_path: None,
            curseforge_protected: true,
        };
        let client = http::client().expect("build client");
        let cancel = CancelToken::new();

        let error = download_pack_file(&client, &root, &file, Some("test-api-key"), &cancel)
            .expect_err("protected HTTP downloads must be rejected");
        assert!(format!("{error:#}").contains("HTTPS"));
        assert!(!root.join("mods/example.jar").exists());

        fs::remove_dir_all(root).expect("remove game root");
    }
}
