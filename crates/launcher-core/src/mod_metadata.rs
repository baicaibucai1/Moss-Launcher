use crate::mod_icons::{ExtractedIcon, ModIconRef, extract_archive_icon, extract_inline_icon};
use anyhow::{Context, Result, bail};
use mossbridge_protocol::validate_relative_path;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use zip::ZipArchive;

pub const MAX_ARCHIVE_ENTRIES: usize = 65_536;
pub const MAX_MOD_METADATA_BYTES: u64 = 1024 * 1024;
pub const MAX_ARCHIVE_UNCOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;
pub const MAX_ARCHIVE_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
pub const MAX_ARCHIVE_COMPRESSION_RATIO: u64 = 500;
const COMPRESSION_RATIO_MIN_SIZE: u64 = 8 * 1024 * 1024;
const MAX_ARCHIVE_PATH_CHARS: usize = 1024;
const MAX_ICON_CANDIDATES: usize = 32;
const MAX_INLINE_ICON_CHARS: usize = 16 * 1024;
const MAX_ICON_PATH_CHARS: usize = 512;

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveMetadata {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mod_id: Option<String>,
    #[serde(default)]
    pub mod_ids: Vec<String>,
    #[serde(default)]
    pub authors: Vec<String>,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub loaders: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub environment: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub minecraft_dependency: Option<String>,
    #[serde(default)]
    pub minecraft_versions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader_dependency: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArchiveAnalysis {
    #[serde(default)]
    pub metadata: ArchiveMetadata,
    #[serde(default)]
    pub parse_error: Option<String>,
    #[serde(default)]
    pub warning: Option<String>,
    #[serde(default)]
    pub safe_to_import: bool,
    #[serde(default)]
    pub safety_error: Option<String>,
    #[serde(default)]
    pub icon: Option<ModIconRef>,
}

pub struct AnalyzedArchive {
    pub analysis: ArchiveAnalysis,
    pub icon: Option<ExtractedIcon>,
}

impl ArchiveAnalysis {
    fn failed(message: String) -> Self {
        Self {
            metadata: ArchiveMetadata::default(),
            parse_error: Some(message.clone()),
            warning: Some("使用文件名作为后备信息".to_string()),
            safe_to_import: false,
            safety_error: Some(message),
            icon: None,
        }
    }
}

#[derive(Default)]
struct ValidatedArchive {
    entries: BTreeMap<String, String>,
}

impl ValidatedArchive {
    fn entry(&self, normalized: &str) -> Option<&str> {
        self.entries
            .get(&normalized.to_ascii_lowercase())
            .map(String::as_str)
    }
}

#[derive(Clone, Debug, Default)]
struct IconCandidate {
    path: Option<String>,
    data_url: Option<String>,
    priority: u32,
}

#[derive(Default)]
struct ParsedFields {
    metadata: ArchiveMetadata,
    icons: Vec<IconCandidate>,
    warnings: Vec<String>,
}

#[derive(Clone, Copy)]
enum ManifestKind {
    Fabric,
    Quilt,
    Forge,
    NeoForge,
}

impl ManifestKind {
    fn loader(self) -> &'static str {
        match self {
            Self::Fabric => "fabric",
            Self::Quilt => "quilt",
            Self::Forge => "forge",
            Self::NeoForge => "neoforge",
        }
    }
}

#[derive(Default)]
struct ManifestInfo {
    headers: BTreeMap<String, String>,
}

impl ManifestInfo {
    fn value(&self, keys: &[&str]) -> Option<String> {
        keys.iter()
            .find_map(|key| self.headers.get(*key))
            .map(|value| clean_text(value, 2048))
            .filter(|value| !value.is_empty())
    }

    fn title(&self) -> Option<String> {
        self.value(&["implementation-title", "specification-title", "bundle-name"])
    }

    fn version(&self) -> Option<String> {
        self.value(&[
            "implementation-version",
            "specification-version",
            "bundle-version",
            "mod-version",
        ])
    }

    fn vendor(&self) -> Option<String> {
        self.value(&[
            "implementation-vendor",
            "specification-vendor",
            "bundle-vendor",
            "mod-author",
        ])
    }

    fn mod_id(&self) -> Option<String> {
        self.value(&["mod-id", "modid", "mod_id"])
    }

    fn loader(&self) -> Option<String> {
        self.value(&["mod-loader", "modloader", "loader"])
            .and_then(|value| normalize_loader_name(&value))
    }

    fn useful(&self) -> bool {
        self.title().is_some()
            || self.version().is_some()
            || self.vendor().is_some()
            || self.mod_id().is_some()
            || self.loader().is_some()
    }
}

pub fn analyze_archive(path: &Path) -> AnalyzedArchive {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) => {
            return AnalyzedArchive {
                analysis: ArchiveAnalysis::failed(format!(
                    "无法打开 JAR 文件 {}：{error}",
                    path.display()
                )),
                icon: None,
            };
        }
    };
    let mut archive = match ZipArchive::new(file) {
        Ok(archive) => archive,
        Err(error) => {
            return AnalyzedArchive {
                analysis: ArchiveAnalysis::failed(format!(
                    "无法读取 JAR 归档（不是有效或完整的 ZIP）：{error}"
                )),
                icon: None,
            };
        }
    };
    let validated = match validate_archive(&mut archive) {
        Ok(validated) => validated,
        Err(message) => {
            return AnalyzedArchive {
                analysis: ArchiveAnalysis::failed(message),
                icon: None,
            };
        }
    };

    let mut safety_errors = Vec::new();
    let manifest = match validated.entry("META-INF/MANIFEST.MF") {
        Some(entry_name) => match read_small_entry(
            &mut archive,
            entry_name,
            MAX_MOD_METADATA_BYTES,
            "META-INF/MANIFEST.MF",
        ) {
            Ok(bytes) => parse_manifest_info(&bytes),
            Err(error) => {
                safety_errors.push(format!("无法安全读取 META-INF/MANIFEST.MF：{error:#}"));
                ManifestInfo::default()
            }
        },
        None => ManifestInfo::default(),
    };

    let manifest_kinds = [
        ("fabric.mod.json", ManifestKind::Fabric),
        ("quilt.mod.json", ManifestKind::Quilt),
        ("META-INF/neoforge.mods.toml", ManifestKind::NeoForge),
        ("META-INF/mods.toml", ManifestKind::Forge),
    ];
    let mut found_manifest = false;
    let mut parsed_fields = Vec::new();
    let mut parse_errors = Vec::new();
    let mut icon_candidates = Vec::new();
    for (expected, kind) in manifest_kinds {
        let Some(entry_name) = validated.entry(expected) else {
            continue;
        };
        found_manifest = true;
        let bytes =
            match read_small_entry(&mut archive, entry_name, MAX_MOD_METADATA_BYTES, expected) {
                Ok(bytes) => bytes,
                Err(error) => {
                    safety_errors.push(format!("无法安全读取 {expected}：{error:#}"));
                    continue;
                }
            };
        match parse_manifest(kind, &bytes, &manifest) {
            Ok(fields) => {
                icon_candidates.extend(fields.icons.iter().cloned());
                parsed_fields.push(fields);
            }
            Err(error) => parse_errors.push(format!("{expected}：{error:#}")),
        }
    }

    let mut metadata = ArchiveMetadata::default();
    let mut warnings = Vec::new();
    if !parsed_fields.is_empty() {
        merge_parsed_fields(&mut metadata, parsed_fields, &mut warnings);
        apply_manifest_fallbacks(&mut metadata, &manifest);
        if !parse_errors.is_empty() {
            append_message(
                &mut warnings,
                &format!("部分模组元数据解析失败：{}", parse_errors.join("; ")),
            );
        }
    } else if manifest.useful() {
        metadata = metadata_from_manifest(&manifest);
        if found_manifest && !parse_errors.is_empty() {
            append_message(
                &mut warnings,
                &format!(
                    "专用模组元数据解析失败，已使用 META-INF/MANIFEST.MF：{}",
                    parse_errors.join("; ")
                ),
            );
        }
    }

    let mut parse_error = None;
    if metadata.mod_ids.is_empty() && metadata.mod_id.is_none() {
        if found_manifest && !parse_errors.is_empty() {
            parse_error = Some(parse_errors.join("; "));
            append_message(&mut warnings, "使用文件名作为后备信息");
        } else if !found_manifest && !manifest.useful() {
            append_message(&mut warnings, "未找到受支持的模组元数据");
        }
    }
    normalize_metadata(&mut metadata);

    let safe_to_import = safety_errors.is_empty();
    let safety_error = (!safety_errors.is_empty()).then(|| safety_errors.join("；"));
    if let Some(error) = &safety_error
        && parse_error.is_none()
    {
        parse_error = Some(error.clone());
    }

    let icon = if safe_to_import {
        extract_best_icon(&mut archive, &validated, icon_candidates)
    } else {
        None
    };
    let icon_reference = icon.as_ref().map(ExtractedIcon::reference);
    AnalyzedArchive {
        analysis: ArchiveAnalysis {
            metadata,
            parse_error,
            warning: (!warnings.is_empty()).then(|| warnings.join("; ")),
            safe_to_import,
            safety_error,
            icon: icon_reference,
        },
        icon,
    }
}

fn validate_archive<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
) -> std::result::Result<ValidatedArchive, String> {
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        return Err(format!(
            "JAR 条目过多：{}，上限为 {MAX_ARCHIVE_ENTRIES}",
            archive.len()
        ));
    }
    let mut entries = BTreeMap::new();
    let mut total_uncompressed = 0_u64;
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| format!("JAR 第 {index} 个条目无法读取：{error}"))?;
        let raw_name = entry.name();
        let canonical = validate_archive_entry_name(raw_name, entry.is_dir())?;
        let unix_mode = entry.unix_mode();
        if unix_mode.is_some_and(|mode| mode & 0o170000 == 0o120000) {
            return Err(format!("JAR 包含符号链接条目：{raw_name}"));
        }
        if let Some(mode) = unix_mode
            && mode & 0o170000 != 0
            && mode & 0o170000 != 0o100000
            && mode & 0o170000 != 0o040000
        {
            return Err(format!("JAR 包含不支持的特殊文件条目：{raw_name}"));
        }
        let size = entry.size();
        if size > MAX_ARCHIVE_ENTRY_BYTES {
            return Err(format!(
                "JAR 条目 {raw_name} 解压后过大：{size} 字节，上限为 {MAX_ARCHIVE_ENTRY_BYTES}"
            ));
        }
        total_uncompressed = total_uncompressed
            .checked_add(size)
            .ok_or_else(|| "JAR 总解压大小溢出".to_string())?;
        if total_uncompressed > MAX_ARCHIVE_UNCOMPRESSED_BYTES {
            return Err(format!(
                "JAR 总解压大小超过上限 {MAX_ARCHIVE_UNCOMPRESSED_BYTES} 字节"
            ));
        }
        if size >= COMPRESSION_RATIO_MIN_SIZE {
            let compressed = entry.compressed_size();
            if compressed == 0 || size / compressed > MAX_ARCHIVE_COMPRESSION_RATIO {
                return Err(format!(
                    "JAR 条目 {raw_name} 压缩比异常，可能为压缩炸弹（{size}/{compressed}）"
                ));
            }
        }
        let key = canonical.to_ascii_lowercase();
        if entries.insert(key, entry.name().to_string()).is_some() {
            return Err(format!("JAR 包含重复或仅大小写不同的条目：{raw_name}"));
        }
    }
    Ok(ValidatedArchive { entries })
}

fn validate_archive_entry_name(
    raw_name: &str,
    is_dir: bool,
) -> std::result::Result<String, String> {
    if raw_name.is_empty()
        || raw_name.chars().count() > MAX_ARCHIVE_PATH_CHARS
        || raw_name.starts_with('/')
        || raw_name.contains('\\')
        || raw_name.contains(':')
        || raw_name.chars().any(|character| character.is_control())
    {
        return Err(format!("JAR 包含异常条目路径：{raw_name}"));
    }
    let canonical = raw_name.strip_suffix('/').unwrap_or(raw_name);
    if canonical.is_empty() || (!is_dir && raw_name.ends_with('/')) {
        return Err(format!("JAR 包含异常条目路径：{raw_name}"));
    }
    let parts = canonical.split('/').collect::<Vec<_>>();
    if parts
        .iter()
        .any(|part| part.is_empty() || matches!(*part, "." | "..") || part.ends_with([' ', '.']))
    {
        return Err(format!("JAR 包含目录穿越或危险条目路径：{raw_name}"));
    }
    validate_relative_path(canonical, "archive entry", false)
        .map_err(|error| format!("JAR 条目路径不安全 {raw_name}：{error:#}"))?;
    Ok(canonical.to_string())
}

fn read_small_entry<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    entry_name: &str,
    max_bytes: u64,
    label: &str,
) -> Result<Vec<u8>> {
    let mut entry = archive
        .by_name(entry_name)
        .with_context(|| format!("read {label}"))?;
    if entry.is_dir() {
        bail!("{label} 是目录");
    }
    if entry
        .unix_mode()
        .is_some_and(|mode| mode & 0o170000 == 0o120000)
    {
        bail!("{label} 是符号链接");
    }
    if entry.size() > max_bytes {
        bail!("{label} 解压后超过 {max_bytes} 字节限制");
    }
    let capacity = usize::try_from(entry.size().min(max_bytes))
        .unwrap_or(0)
        .saturating_add(1);
    let mut bytes = Vec::with_capacity(capacity);
    entry
        .by_ref()
        .take(max_bytes + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("decompress {label}"))?;
    if bytes.len() as u64 > max_bytes {
        bail!("{label} 解压后超过 {max_bytes} 字节限制");
    }
    if bytes.len() as u64 != entry.size() {
        bail!("{label} 解压大小与归档声明不一致");
    }
    Ok(bytes)
}

fn extract_best_icon<R: Read + std::io::Seek>(
    archive: &mut ZipArchive<R>,
    validated: &ValidatedArchive,
    mut candidates: Vec<IconCandidate>,
) -> Option<ExtractedIcon> {
    candidates.truncate(MAX_ICON_CANDIDATES);
    candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.priority));
    let mut seen = HashSet::new();
    for candidate in candidates {
        if let Some(data_url) = candidate.data_url {
            if !seen.insert(data_url.to_ascii_lowercase()) {
                continue;
            }
            if let Some(icon) = extract_inline_icon(&data_url) {
                return Some(icon);
            }
            continue;
        }
        let Some(path) = candidate.path else {
            continue;
        };
        let key = path.to_ascii_lowercase();
        if !seen.insert(key.clone()) {
            continue;
        }
        let Some(entry_name) = validated.entry(&key) else {
            continue;
        };
        if let Some(icon) = extract_archive_icon(archive, entry_name) {
            return Some(icon);
        }
    }
    None
}

fn merge_parsed_fields(
    metadata: &mut ArchiveMetadata,
    fields: Vec<ParsedFields>,
    warnings: &mut Vec<String>,
) {
    for parsed in fields {
        for warning in parsed.warnings {
            append_message(warnings, &warning);
        }
        let source = parsed.metadata;
        if metadata.name.is_none() {
            metadata.name = source.name;
        }
        if metadata.version.is_none() {
            metadata.version = source.version;
        }
        if metadata.mod_id.is_none() {
            metadata.mod_id = source.mod_id;
        }
        for mod_id in source.mod_ids {
            push_unique_case_insensitive(&mut metadata.mod_ids, mod_id);
        }
        for author in source.authors {
            push_unique_case_insensitive(&mut metadata.authors, author);
        }
        if metadata.description.is_empty() {
            metadata.description = source.description;
        }
        for loader in source.loaders {
            push_unique_ci(&mut metadata.loaders, loader);
        }
        if metadata.environment.is_none() {
            metadata.environment = source.environment;
        }
        if metadata.minecraft_dependency.is_none() {
            metadata.minecraft_dependency = source.minecraft_dependency;
        }
        for version in source.minecraft_versions {
            push_unique_ci(&mut metadata.minecraft_versions, version);
        }
        if metadata.loader_dependency.is_none() {
            metadata.loader_dependency = source.loader_dependency;
        }
    }
}

fn apply_manifest_fallbacks(metadata: &mut ArchiveMetadata, manifest: &ManifestInfo) {
    if metadata.version.is_none() {
        metadata.version = manifest.version();
    }
    if metadata.name.is_none() {
        metadata.name = manifest.title().or_else(|| metadata.mod_id.clone());
    }
    if metadata.authors.is_empty()
        && let Some(vendor) = manifest.vendor()
    {
        metadata.authors = split_people(&vendor);
    }
}

fn metadata_from_manifest(manifest: &ManifestInfo) -> ArchiveMetadata {
    let mod_id = manifest.mod_id();
    let mut mod_ids = Vec::new();
    if let Some(mod_id) = &mod_id {
        mod_ids.push(mod_id.clone());
    }
    let authors = manifest
        .vendor()
        .map(|vendor| split_people(&vendor))
        .unwrap_or_default();
    ArchiveMetadata {
        name: manifest.title().or_else(|| mod_id.clone()),
        version: manifest.version(),
        mod_id,
        mod_ids,
        authors,
        description: manifest
            .value(&["description", "bundle-description"])
            .unwrap_or_default(),
        loaders: manifest.loader().into_iter().collect(),
        environment: None,
        minecraft_dependency: None,
        minecraft_versions: Vec::new(),
        loader_dependency: None,
    }
}

fn normalize_metadata(metadata: &mut ArchiveMetadata) {
    metadata.name = metadata
        .name
        .take()
        .map(|value| clean_text(&value, 512))
        .filter(|value| !value.is_empty());
    metadata.version = metadata
        .version
        .take()
        .map(|value| clean_text(&value, 256))
        .filter(|value| !value.is_empty());
    metadata.mod_id = metadata.mod_id.take().and_then(clean_mod_id);
    if metadata.mod_ids.is_empty()
        && let Some(mod_id) = &metadata.mod_id
    {
        metadata.mod_ids.push(mod_id.clone());
    }
    let mut cleaned_ids = Vec::new();
    for mod_id in metadata.mod_ids.drain(..) {
        if let Some(mod_id) = clean_mod_id(mod_id) {
            push_unique_ci(&mut cleaned_ids, mod_id);
        }
        if cleaned_ids.len() >= 128 {
            break;
        }
    }
    metadata.mod_ids = cleaned_ids;
    if metadata.mod_id.is_none() {
        metadata.mod_id = metadata.mod_ids.first().cloned();
    }
    metadata.authors = deduplicate_authors(std::mem::take(&mut metadata.authors));
    metadata.loaders = deduplicate_ci(std::mem::take(&mut metadata.loaders), 16, 64);
    metadata.minecraft_versions =
        deduplicate_ci(std::mem::take(&mut metadata.minecraft_versions), 64, 256);
    metadata.minecraft_dependency = metadata
        .minecraft_dependency
        .take()
        .map(|value| clean_text(&value, 1024))
        .filter(|value| !value.is_empty());
    metadata.loader_dependency = metadata
        .loader_dependency
        .take()
        .map(|value| clean_text(&value, 1024))
        .filter(|value| !value.is_empty());
    metadata.environment = metadata
        .environment
        .take()
        .map(|value| clean_text(&value, 64))
        .filter(|value| !value.is_empty());
    if metadata.description.chars().count() > 8192 {
        metadata.description = clean_text(&metadata.description, 8192);
    }
}

fn clean_mod_id(value: String) -> Option<String> {
    let value = clean_text(&value, 256);
    if value.is_empty()
        || value
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
    {
        None
    } else {
        Some(value)
    }
}

fn push_unique_ci(values: &mut Vec<String>, value: String) {
    if !values
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(&value))
    {
        values.push(value);
    }
}

fn push_unique_case_insensitive(values: &mut Vec<String>, value: String) {
    push_unique_ci(values, value);
}

fn deduplicate_ci(values: Vec<String>, max_items: usize, max_chars: usize) -> Vec<String> {
    let mut result = Vec::new();
    for value in values {
        let value = clean_text(&value, max_chars);
        if value.is_empty() {
            continue;
        }
        push_unique_ci(&mut result, value);
        if result.len() >= max_items {
            break;
        }
    }
    result
}

fn parse_manifest_info(bytes: &[u8]) -> ManifestInfo {
    let text = String::from_utf8_lossy(bytes);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let mut logical_lines: Vec<String> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(continuation) = line.strip_prefix(' ') {
            if let Some(last) = logical_lines.last_mut() {
                last.push_str(continuation);
            }
        } else {
            logical_lines.push(line.to_string());
        }
        if logical_lines.len() >= 4096 {
            break;
        }
    }
    let mut headers = BTreeMap::new();
    for line in logical_lines {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() || name.len() > 128 {
            continue;
        }
        headers
            .entry(name)
            .or_insert_with(|| value.trim().to_string());
    }
    ManifestInfo { headers }
}

fn parse_manifest(
    kind: ManifestKind,
    bytes: &[u8],
    manifest: &ManifestInfo,
) -> Result<ParsedFields> {
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    match kind {
        ManifestKind::Fabric => parse_fabric_metadata(bytes, manifest),
        ManifestKind::Quilt => parse_quilt_metadata(bytes, manifest),
        ManifestKind::Forge | ManifestKind::NeoForge => {
            parse_toml_metadata(bytes, kind.loader(), manifest)
        }
    }
}

fn parse_fabric_metadata(bytes: &[u8], manifest: &ManifestInfo) -> Result<ParsedFields> {
    let value: Value =
        serde_json::from_slice(bytes).context("fabric.mod.json is not valid JSON")?;
    let object = value
        .as_object()
        .context("fabric.mod.json is not a JSON object")?;
    let mod_id = required_json_string(object.get("id"), "fabric.mod.json id")?;
    let mut warnings = Vec::new();
    let version = resolve_version(json_text(object.get("version")), manifest, &mut warnings);
    let name = json_text(object.get("name")).or_else(|| Some(mod_id.clone()));
    let authors = json_author_list(object.get("authors"));
    let description = json_text(object.get("description")).unwrap_or_default();
    let mut icons = Vec::new();
    collect_fabric_icons(object.get("icon"), &mut icons);
    let environment = json_text(object.get("environment"));
    let (minecraft_dependency, loader_dependency, minecraft_versions) =
        parse_fabric_dependencies(object.get("depends"));
    let metadata = ArchiveMetadata {
        name,
        version,
        mod_id: Some(mod_id.clone()),
        mod_ids: vec![mod_id],
        authors,
        description: clean_text(&description, 8192),
        loaders: vec!["fabric".to_string()],
        environment,
        minecraft_dependency,
        minecraft_versions,
        loader_dependency,
    };
    Ok(ParsedFields {
        metadata,
        icons,
        warnings,
    })
}

fn parse_quilt_metadata(bytes: &[u8], manifest: &ManifestInfo) -> Result<ParsedFields> {
    let value: Value = serde_json::from_slice(bytes).context("quilt.mod.json is not valid JSON")?;
    let root = value
        .as_object()
        .context("quilt.mod.json is not a JSON object")?;
    let loader = root
        .get("quilt_loader")
        .and_then(Value::as_object)
        .context("quilt.mod.json has no quilt_loader object")?;
    let mod_id = required_json_string(loader.get("id"), "quilt_loader.id")?;
    let metadata_object = loader.get("metadata").and_then(Value::as_object);
    let mut warnings = Vec::new();
    let version = resolve_version(json_text(loader.get("version")), manifest, &mut warnings);
    let name = metadata_object
        .and_then(|metadata| json_text(metadata.get("name")))
        .or_else(|| Some(mod_id.clone()));
    let mut authors = Vec::new();
    if let Some(metadata) = metadata_object {
        authors.extend(json_author_list(metadata.get("contributors")));
        authors.extend(json_author_list(metadata.get("authors")));
    }
    let description = metadata_object
        .and_then(|metadata| json_text(metadata.get("description")))
        .unwrap_or_default();
    let mut icons = Vec::new();
    if let Some(metadata) = metadata_object {
        collect_fabric_icons(metadata.get("icon"), &mut icons);
    }
    collect_fabric_icons(loader.get("icon"), &mut icons);
    let environment = root
        .get("minecraft")
        .and_then(Value::as_object)
        .and_then(|minecraft| json_text(minecraft.get("environment")));
    let (minecraft_dependency, loader_dependency, minecraft_versions) =
        parse_quilt_dependencies(loader.get("depends"));
    let metadata = ArchiveMetadata {
        name,
        version,
        mod_id: Some(mod_id.clone()),
        mod_ids: vec![mod_id],
        authors: deduplicate_authors(authors),
        description: clean_text(&description, 8192),
        loaders: vec!["quilt".to_string()],
        environment,
        minecraft_dependency,
        minecraft_versions,
        loader_dependency,
    };
    Ok(ParsedFields {
        metadata,
        icons,
        warnings,
    })
}

fn parse_quilt_dependencies(
    value: Option<&Value>,
) -> (Option<String>, Option<String>, Vec<String>) {
    let mut minecraft = Vec::new();
    let mut loader = None;
    match value {
        Some(Value::Array(entries)) => {
            for entry in entries {
                let Some(object) = entry.as_object() else {
                    continue;
                };
                let Some(id) = json_text(object.get("id")) else {
                    continue;
                };
                let versions = object
                    .get("versions")
                    .map(constraint_values)
                    .unwrap_or_default();
                if id.eq_ignore_ascii_case("minecraft") {
                    minecraft.extend(versions);
                } else if is_loader_dependency_id(&id) && loader.is_none() {
                    loader = versions.first().cloned();
                }
            }
        }
        Some(Value::Object(dependencies)) => {
            for (id, value) in dependencies {
                let versions = constraint_values(value);
                if id.eq_ignore_ascii_case("minecraft") {
                    minecraft.extend(versions);
                } else if is_loader_dependency_id(id) && loader.is_none() {
                    loader = versions.first().cloned();
                }
            }
        }
        _ => {}
    }
    let minecraft = deduplicate_ci(minecraft, 64, 256);
    let raw = (!minecraft.is_empty()).then(|| minecraft.join(", "));
    (raw, loader, minecraft)
}

fn required_json_string(value: Option<&Value>, label: &str) -> Result<String> {
    json_text(value)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{label} is missing or empty"))
}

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
                    Value::String(value) => Some(value.clone()),
                    Value::Number(value) => Some(value.to_string()),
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

fn constraint_values(value: &Value) -> Vec<String> {
    match value {
        Value::String(value) => {
            let value = clean_text(value, 256);
            (!value.is_empty()).then_some(value).into_iter().collect()
        }
        Value::Number(value) => vec![value.to_string()],
        Value::Array(values) => values
            .iter()
            .flat_map(constraint_values)
            .collect::<Vec<_>>(),
        _ => Vec::new(),
    }
}

fn json_author_list(value: Option<&Value>) -> Vec<String> {
    let mut authors = Vec::new();
    match value {
        Some(Value::String(author)) => authors.push(author.clone()),
        Some(Value::Array(values)) => {
            for value in values {
                if let Some(author) = json_author(value) {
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

fn json_author(value: &Value) -> Option<String> {
    match value {
        Value::Object(object) => object
            .get("name")
            .and_then(|value| json_text(Some(value)))
            .or_else(|| json_text(Some(value))),
        _ => json_text(Some(value)),
    }
}

fn deduplicate_authors(authors: Vec<String>) -> Vec<String> {
    deduplicate_ci(authors, 32, 256)
}

fn parse_fabric_dependencies(
    value: Option<&Value>,
) -> (Option<String>, Option<String>, Vec<String>) {
    let Some(depends) = value.and_then(Value::as_object) else {
        return (None, None, Vec::new());
    };
    let mut minecraft = Vec::new();
    let mut loader = None;
    for (key, value) in depends {
        let versions = constraint_values(value);
        if key.eq_ignore_ascii_case("minecraft") {
            minecraft.extend(versions);
        } else if is_loader_dependency_id(key) && loader.is_none() {
            loader = versions.first().cloned();
        }
    }
    let minecraft = deduplicate_ci(minecraft, 64, 256);
    let raw = (!minecraft.is_empty()).then(|| minecraft.join(", "));
    (raw, loader, minecraft)
}

fn is_loader_dependency_id(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "fabricloader" | "fabric-loader" | "quilt_loader" | "quilt-loader" | "forge" | "neoforge"
    )
}

fn collect_fabric_icons(value: Option<&Value>, icons: &mut Vec<IconCandidate>) {
    let Some(value) = value else {
        return;
    };
    match value {
        Value::String(icon) => push_icon_candidate(icon, 0, icons),
        Value::Object(entries) => {
            let mut candidates = Vec::new();
            for (size, icon) in entries {
                let Some(icon) = icon.as_str() else {
                    continue;
                };
                let priority = size.trim().parse::<u32>().unwrap_or(0);
                if let Some(candidate) = icon_candidate(icon, priority) {
                    candidates.push(candidate);
                }
            }
            candidates.sort_by_key(|candidate| std::cmp::Reverse(candidate.priority));
            icons.extend(candidates);
        }
        _ => {}
    }
    icons.sort_by_key(|candidate| std::cmp::Reverse(candidate.priority));
    if icons.len() > MAX_ICON_CANDIDATES {
        icons.truncate(MAX_ICON_CANDIDATES);
    }
}

fn push_icon_candidate(icon: &str, priority: u32, icons: &mut Vec<IconCandidate>) {
    if let Some(candidate) = icon_candidate(icon, priority) {
        icons.push(candidate);
    }
}

fn icon_candidate(icon: &str, priority: u32) -> Option<IconCandidate> {
    let icon = icon.trim();
    if icon.is_empty() {
        return None;
    }
    if icon
        .get(..22)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:image/png;base64,"))
    {
        return (icon.chars().count() <= MAX_INLINE_ICON_CHARS).then(|| IconCandidate {
            path: None,
            data_url: Some(icon.to_string()),
            priority,
        });
    }
    if icon
        .get(..5)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("data:"))
    {
        return None;
    }
    if icon.chars().count() > MAX_ICON_PATH_CHARS {
        return None;
    }
    let normalized = icon.replace('\\', "/");
    let parts = normalized.split('/').collect::<Vec<_>>();
    if normalized.starts_with('/')
        || normalized.contains(':')
        || normalized.chars().any(|character| character.is_control())
        || parts
            .iter()
            .any(|part| part.is_empty() || matches!(*part, "." | ".."))
    {
        return None;
    }
    validate_relative_path(&normalized, "mod icon", false).ok()?;
    Some(IconCandidate {
        path: Some(normalized),
        data_url: None,
        priority,
    })
}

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

fn resolve_version(
    value: Option<String>,
    manifest: &ManifestInfo,
    warnings: &mut Vec<String>,
) -> Option<String> {
    let raw = value?;
    let (resolved, unresolved) = resolve_version_placeholders(&raw, manifest.version().as_deref());
    if unresolved {
        warnings.push(format!("版本占位符无法从 META-INF/MANIFEST.MF 解析：{raw}"));
    }
    resolved
}

fn resolve_version_placeholders(
    value: &str,
    manifest_version: Option<&str>,
) -> (Option<String>, bool) {
    let mut output = String::new();
    let mut rest = value;
    let mut unresolved = false;
    while let Some(start) = rest.find("${") {
        output.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let Some(end) = after.find('}') else {
            output.push_str("${");
            rest = after;
            continue;
        };
        let token = &after[..end];
        if token.eq_ignore_ascii_case("version") || token.eq_ignore_ascii_case("file.jarVersion") {
            if let Some(version) = manifest_version
                && !version.is_empty()
            {
                output.push_str(version);
            } else {
                unresolved = true;
            }
        } else {
            unresolved = true;
        }
        rest = &after[end + 1..];
    }
    output.push_str(rest);
    let trimmed = output.trim();
    let resolved = if unresolved {
        trimmed
            .trim_matches(|character: char| {
                character.is_whitespace() || matches!(character, '-' | '_' | '.')
            })
            .to_string()
    } else {
        trimmed.to_string()
    };
    ((!resolved.is_empty()).then_some(resolved), unresolved)
}

enum TomlSection {
    None,
    Mods,
    Dependency(String),
    Other,
}

fn parse_toml_metadata(
    bytes: &[u8],
    loader: &str,
    manifest: &ManifestInfo,
) -> Result<ParsedFields> {
    let text = std::str::from_utf8(bytes).context("mods.toml is not UTF-8")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let lines = text.lines().collect::<Vec<_>>();
    let mut mods = Vec::<BTreeMap<String, String>>::new();
    let mut dependencies = Vec::<(String, BTreeMap<String, String>)>::new();
    let mut section = TomlSection::None;
    let mut index = 0_usize;

    while index < lines.len() {
        let line = lines[index];
        let trimmed = strip_toml_comment(line.trim());
        if trimmed.is_empty() {
            index += 1;
            continue;
        }
        if trimmed.starts_with('[') {
            section = parse_toml_header(trimmed);
            match &section {
                TomlSection::Mods => mods.push(BTreeMap::new()),
                TomlSection::Dependency(owner) => {
                    dependencies.push((owner.clone(), BTreeMap::new()));
                }
                _ => {}
            }
            index += 1;
            continue;
        }
        let values = match &section {
            TomlSection::Mods => mods.last_mut(),
            TomlSection::Dependency(_) => dependencies.last_mut().map(|(_, values)| values),
            TomlSection::None | TomlSection::Other => None,
        };
        let Some(values) = values else {
            index += 1;
            continue;
        };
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

    if mods.is_empty() {
        bail!("mods.toml has no [[mods]] entry");
    }
    let mut metadata = ArchiveMetadata::default();
    let mut warnings = Vec::new();
    let mut icons = Vec::new();
    for values in &mods {
        let Some(mod_id) = values
            .get("modid")
            .or_else(|| values.get("mod_id"))
            .map(|value| clean_text(value, 256))
            .filter(|value| !value.is_empty())
        else {
            continue;
        };
        if metadata.mod_ids.is_empty() {
            metadata.mod_id = Some(mod_id.clone());
            metadata.name = values
                .get("displayname")
                .or_else(|| values.get("display_name"))
                .map(|value| clean_text(value, 512))
                .filter(|value| !value.is_empty())
                .or_else(|| Some(mod_id.clone()));
            metadata.version =
                resolve_version(values.get("version").cloned(), manifest, &mut warnings);
            metadata.description = values
                .get("description")
                .map(|value| clean_text(value, 8192))
                .unwrap_or_default();
        }
        push_unique_ci(&mut metadata.mod_ids, mod_id);
        if let Some(authors) = values.get("authors") {
            metadata.authors.extend(toml_author_list(authors));
        }
        if let Some(logo) = values.get("logofile").or_else(|| values.get("logo_file")) {
            push_icon_candidate(logo, 0, &mut icons);
        }
    }
    if metadata.mod_ids.is_empty() {
        bail!("mods.toml first mod has no modId");
    }
    metadata.authors = deduplicate_authors(std::mem::take(&mut metadata.authors));
    metadata.loaders.push(loader.to_string());

    for (owner, values) in dependencies {
        let dependency_id = values
            .get("modid")
            .or_else(|| values.get("mod_id"))
            .map(|value| clean_text(value, 256))
            .unwrap_or_default();
        let applies = owner.is_empty()
            || metadata
                .mod_ids
                .iter()
                .any(|mod_id| mod_id.eq_ignore_ascii_case(&owner));
        if !applies {
            continue;
        }
        let range = values
            .get("versionrange")
            .or_else(|| values.get("version_range"))
            .or_else(|| values.get("version"))
            .cloned()
            .and_then(|value| resolve_version(Some(value), manifest, &mut warnings))
            .map(|value| clean_text(&value, 256))
            .filter(|value| !value.is_empty());
        if dependency_id.eq_ignore_ascii_case("minecraft") {
            if metadata.minecraft_dependency.is_none() {
                metadata.minecraft_dependency = range.clone();
            }
            if let Some(range) = range {
                metadata.minecraft_versions.extend(
                    range
                        .split(';')
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(str::to_string),
                );
            }
        } else if is_loader_dependency_id(&dependency_id) && metadata.loader_dependency.is_none() {
            metadata.loader_dependency = range;
        }
    }

    if icons.len() > MAX_ICON_CANDIDATES {
        icons.truncate(MAX_ICON_CANDIDATES);
    }
    Ok(ParsedFields {
        metadata,
        icons,
        warnings,
    })
}

fn parse_toml_header(header: &str) -> TomlSection {
    let Some(inner) = header
        .strip_prefix("[[")
        .and_then(|value| value.strip_suffix("]]"))
    else {
        return TomlSection::Other;
    };
    let inner = inner.trim();
    if inner.eq_ignore_ascii_case("mods") {
        return TomlSection::Mods;
    }
    let mut parts = inner.splitn(2, '.');
    let first = parts
        .next()
        .unwrap_or_default()
        .trim()
        .trim_matches(['"', '\'']);
    if first.eq_ignore_ascii_case("dependencies") {
        let owner = parts
            .next()
            .unwrap_or_default()
            .trim()
            .trim_matches(['"', '\''])
            .to_string();
        return TomlSection::Dependency(owner);
    }
    TomlSection::Other
}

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

fn normalize_toml_key(key: &str) -> String {
    key.trim()
        .trim_matches('"')
        .trim_matches('\'')
        .trim()
        .to_ascii_lowercase()
}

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

fn triple_quote_delimiter(value: &str) -> Option<&'static str> {
    if value.starts_with("\"\"\"") {
        Some("\"\"\"")
    } else if value.starts_with("'''") {
        Some("'''")
    } else {
        None
    }
}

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

fn split_people(value: &str) -> Vec<String> {
    deduplicate_authors(
        value
            .split([',', ';'])
            .map(str::trim)
            .map(str::to_string)
            .collect(),
    )
}

fn normalize_loader_name(value: &str) -> Option<String> {
    let normalized = value.trim().to_ascii_lowercase();
    let normalized = match normalized.as_str() {
        "fabricloader" | "fabric-loader" | "fabric" => "fabric",
        "quiltloader" | "quilt-loader" | "quilt" => "quilt",
        "forge" => "forge",
        "neoforge" | "neo-forge" => "neoforge",
        _ => return None,
    };
    Some(normalized.to_string())
}

fn append_message(messages: &mut Vec<String>, message: &str) {
    if !messages.iter().any(|existing| existing == message) {
        messages.push(message.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::{ArchiveMetadata, analyze_archive, resolve_version_placeholders};
    use serde_json::json;
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "mossbridge-mod-metadata-{label}-{}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_jar(path: &PathBuf, entries: &[(&str, &[u8])]) {
        let file = File::create(path).unwrap();
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
        for (name, bytes) in entries {
            writer.start_file(*name, options).unwrap();
            writer.write_all(bytes).unwrap();
        }
        writer.finish().unwrap();
    }

    #[test]
    fn resolves_version_placeholders_and_manifest_fallback() {
        assert_eq!(
            resolve_version_placeholders("${version}", Some("2.4.1")).0,
            Some("2.4.1".to_string())
        );
        assert_eq!(
            resolve_version_placeholders("1.0-${file.jarVersion}", Some("9.8.7")).0,
            Some("1.0-9.8.7".to_string())
        );
        assert_eq!(
            resolve_version_placeholders("${version}", None),
            (None, true)
        );

        let temp = TestDirectory::new("manifest");
        let path = temp.0.join("fallback.jar");
        write_jar(
            &path,
            &[
                (
                    "META-INF/MANIFEST.MF",
                    b"Manifest-Version: 1.0\r\nImplementation-Title: Manifest Mod\r\nImplementation-Version: 5.2.0\r\nImplementation-Vendor: Alice, Bob\r\n\r\n",
                ),
            ],
        );
        let analyzed = analyze_archive(&path);
        assert!(analyzed.analysis.safe_to_import);
        assert_eq!(
            analyzed.analysis.metadata.name.as_deref(),
            Some("Manifest Mod")
        );
        assert_eq!(analyzed.analysis.metadata.version.as_deref(), Some("5.2.0"));
        assert_eq!(analyzed.analysis.metadata.authors, ["Alice", "Bob"]);
    }

    #[test]
    fn parses_multiple_forge_mods_dependencies_and_placeholders() {
        let temp = TestDirectory::new("multi-forge");
        let path = temp.0.join("multi.jar");
        let forge = br#"
[[mods]]
modId = "alpha_mod"
version = "${file.jarVersion}"
displayName = "Alpha"
authors = ["Alice", "Bob"]
logoFile = "assets/alpha.png"

[[mods]]
modId = "beta_mod"
version = "2.0.0"
displayName = "Beta"
authors = ["Bob", "Carol"]

[[dependencies.alpha_mod]]
modId = "minecraft"
versionRange = "[1.21.1,1.22)"
mandatory = true

[[dependencies.alpha_mod]]
modId = "neoforge"
versionRange = "[21.1,)"
"#;
        write_jar(
            &path,
            &[
                ("META-INF/MANIFEST.MF", b"Implementation-Version: 1.7.3\n"),
                ("META-INF/mods.toml", forge),
            ],
        );
        let analyzed = analyze_archive(&path);
        assert_eq!(
            analyzed.analysis.metadata,
            ArchiveMetadata {
                name: Some("Alpha".to_string()),
                version: Some("1.7.3".to_string()),
                mod_id: Some("alpha_mod".to_string()),
                mod_ids: vec!["alpha_mod".to_string(), "beta_mod".to_string()],
                authors: vec!["Alice".to_string(), "Bob".to_string(), "Carol".to_string()],
                description: String::new(),
                loaders: vec!["forge".to_string()],
                environment: None,
                minecraft_dependency: Some("[1.21.1,1.22)".to_string()),
                minecraft_versions: vec!["[1.21.1,1.22)".to_string()],
                loader_dependency: Some("[21.1,)".to_string()),
            }
        );
        assert!(analyzed.analysis.safe_to_import);
    }

    #[test]
    fn rejects_traversal_symlinks_and_compression_bombs() {
        let temp = TestDirectory::new("unsafe");
        let traversal = temp.0.join("traversal.jar");
        write_jar(
            &traversal,
            &[
                ("fabric.mod.json", br#"{"id":"safe","version":"1"}"#),
                ("../outside.txt", b"blocked"),
            ],
        );
        let analyzed = analyze_archive(&traversal);
        assert!(!analyzed.analysis.safe_to_import);
        assert!(analyzed.analysis.safety_error.unwrap().contains("目录穿越"));

        let symlink = temp.0.join("symlink.jar");
        let file = File::create(&symlink).unwrap();
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer.add_symlink("link", "target", options).unwrap();
        writer.finish().unwrap();
        let analyzed = analyze_archive(&symlink);
        assert!(!analyzed.analysis.safe_to_import);
        assert!(analyzed.analysis.safety_error.unwrap().contains("符号链接"));

        let bomb = temp.0.join("bomb.jar");
        write_jar(
            &bomb,
            &[
                ("fabric.mod.json", br#"{"id":"bomb","version":"1"}"#),
                ("assets/padding.bin", &vec![0_u8; 12 * 1024 * 1024]),
            ],
        );
        let analyzed = analyze_archive(&bomb);
        assert!(!analyzed.analysis.safe_to_import);
        assert!(analyzed.analysis.safety_error.unwrap().contains("压缩炸弹"));
    }

    #[test]
    fn malformed_metadata_in_valid_zip_remains_importable_with_fallback() {
        let temp = TestDirectory::new("malformed");
        let path = temp.0.join("broken.jar");
        write_jar(&path, &[("fabric.mod.json", b"{ not json")]);
        let analyzed = analyze_archive(&path);
        assert!(analyzed.analysis.safe_to_import);
        assert!(analyzed.analysis.parse_error.is_some());
        assert!(analyzed.analysis.warning.is_some());

        let not_zip = temp.0.join("bad.jar");
        fs::write(&not_zip, b"not a zip").unwrap();
        let analyzed = analyze_archive(&not_zip);
        assert!(!analyzed.analysis.safe_to_import);
        assert!(analyzed.analysis.safety_error.unwrap().contains("ZIP"));
    }

    #[test]
    fn fabric_and_quilt_metadata_include_dependency_constraints() {
        let temp = TestDirectory::new("fabric");
        let fabric_path = temp.0.join("fabric.jar");
        let fabric = serde_json::to_vec(&json!({
            "id": "fabric_mod",
            "version": "${version}",
            "name": "Fabric Mod",
            "authors": [{"name": "Alice"}],
            "depends": {"minecraft": ["1.20.1", "1.21.1"], "fabricloader": ">=0.16"}
        }))
        .unwrap();
        write_jar(
            &fabric_path,
            &[
                ("META-INF/MANIFEST.MF", b"Implementation-Version: 1.2.3\n"),
                ("fabric.mod.json", &fabric),
            ],
        );
        let analyzed = analyze_archive(&fabric_path);
        assert_eq!(analyzed.analysis.metadata.version.as_deref(), Some("1.2.3"));
        assert_eq!(analyzed.analysis.metadata.authors, ["Alice"]);
        assert_eq!(
            analyzed.analysis.metadata.minecraft_versions,
            ["1.20.1", "1.21.1"]
        );
        assert_eq!(
            analyzed.analysis.metadata.loader_dependency.as_deref(),
            Some(">=0.16")
        );
    }
}
