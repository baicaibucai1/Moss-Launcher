//! Loader-aware dependency metadata parsing and version constraint evaluation.
//!
//! The parser only reads archive entries and never extracts them to disk. Fabric,
//! Forge, and NeoForge retain their own metadata semantics instead of being
//! normalized through string comparison.

use crate::packs::LoaderKind;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Cursor, Read, Seek};
use std::path::Path;
use toml::Value as TomlValue;
use zip::ZipArchive;

pub const FABRIC_METADATA_PATH: &str = "fabric.mod.json";
pub const QUILT_METADATA_PATH: &str = "quilt.mod.json";
pub const FORGE_METADATA_PATH: &str = "META-INF/mods.toml";
pub const NEOFORGE_METADATA_PATH: &str = "META-INF/neoforge.mods.toml";
pub const JARJAR_METADATA_PATH: &str = "META-INF/jarjar/metadata.json";
pub const RUNTIME_JAVA_ID: &str = "java";
pub const RUNTIME_MINECRAFT_ID: &str = "minecraft";
pub const RUNTIME_FABRIC_LOADER_ID: &str = "fabricloader";
pub const RUNTIME_FORGE_ID: &str = "forge";
pub const RUNTIME_NEOFORGE_ID: &str = "neoforge";

const MAX_ARCHIVE_ENTRIES: usize = 65_536;
const MAX_METADATA_BYTES: u64 = 1024 * 1024;
const MAX_NESTED_JAR_BYTES: u64 = 64 * 1024 * 1024;
const MAX_EMBEDDED_JARS: usize = 64;
const MAX_EMBEDDED_DEPTH: usize = 2;
const MAX_MESSAGE_CHARS: usize = 512;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModEnvironment {
    Client,
    Server,
    Both,
}

impl ModEnvironment {
    pub fn supports(self, runtime: ModEnvironment) -> bool {
        match runtime {
            Self::Both => true,
            Self::Client => matches!(self, Self::Client | Self::Both),
            Self::Server => matches!(self, Self::Server | Self::Both),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ModDependencyKind {
    Required,
    Optional,
    Recommended,
    Incompatible,
    Conflict,
    Embedded,
    Unknown,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum VersionRangeScheme {
    Fabric,
    Maven,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionConstraint {
    pub raw: String,
    pub alternatives: Vec<String>,
    pub scheme: VersionRangeScheme,
}

impl VersionConstraint {
    pub fn any(scheme: VersionRangeScheme) -> Self {
        Self {
            raw: String::new(),
            alternatives: Vec::new(),
            scheme,
        }
    }

    pub fn new(scheme: VersionRangeScheme, alternatives: Vec<String>) -> Self {
        let alternatives = alternatives
            .into_iter()
            .map(|value| value.trim().to_string())
            .collect::<Vec<_>>();
        let raw = alternatives.join(" || ");
        Self {
            raw,
            alternatives,
            scheme,
        }
    }

    pub fn from_raw(scheme: VersionRangeScheme, raw: impl Into<String>) -> Self {
        let raw = raw.into().trim().to_string();
        if raw.is_empty() {
            return Self::any(scheme);
        }
        Self {
            alternatives: vec![raw.clone()],
            raw,
            scheme,
        }
    }

    pub fn is_any(&self) -> bool {
        self.alternatives.is_empty()
            || self
                .alternatives
                .iter()
                .any(|value| value.trim().is_empty() || value.trim() == "*")
    }

    pub fn display(&self) -> String {
        if self.raw.trim().is_empty() {
            "*".to_string()
        } else {
            self.raw.clone()
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum VersionMatch {
    Compatible,
    Incompatible,
    IncompatibleLow,
    IncompatibleHigh,
    Unknown,
}

impl VersionMatch {
    pub fn is_compatible(self) -> bool {
        matches!(self, Self::Compatible)
    }

    pub fn is_incompatible(self) -> bool {
        matches!(
            self,
            Self::Incompatible | Self::IncompatibleLow | Self::IncompatibleHigh
        )
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VersionEvaluation {
    pub outcome: VersionMatch,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl VersionEvaluation {
    fn compatible() -> Self {
        Self {
            outcome: VersionMatch::Compatible,
            reason: None,
        }
    }

    fn incompatible(outcome: VersionMatch) -> Self {
        Self {
            outcome,
            reason: None,
        }
    }

    fn unknown(reason: impl Into<String>) -> Self {
        Self {
            outcome: VersionMatch::Unknown,
            reason: Some(reason.into()),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModDependency {
    pub target_mod_id: String,
    pub kind: ModDependencyKind,
    pub version: VersionConstraint,
    pub environment: ModEnvironment,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ordering: Option<String>,
    pub source: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModMetadata {
    pub mod_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    pub loader: LoaderKind,
    pub environment: ModEnvironment,
    #[serde(default)]
    pub provides: Vec<String>,
    #[serde(default)]
    pub dependencies: Vec<ModDependency>,
    pub metadata_file: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModManifest {
    pub loader: LoaderKind,
    pub metadata_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mod_loader: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader_requirement: Option<VersionConstraint>,
    #[serde(default)]
    pub mods: Vec<ModMetadata>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddedJar {
    pub parent_metadata_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub jar_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maven_group: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub maven_artifact: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version_range: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub included_version: Option<String>,
    #[serde(default)]
    pub obfuscated: bool,
    #[serde(default)]
    pub mods: Vec<ModMetadata>,
    #[serde(default)]
    pub loader_requirements: Vec<EmbeddedLoaderRequirement>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub nested_jars: Vec<EmbeddedJar>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EmbeddedLoaderRequirement {
    pub loader: LoaderKind,
    pub metadata_file: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mod_loader: Option<String>,
    pub requirement: VersionConstraint,
    pub mod_id: String,
    pub mod_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mod_version: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum MetadataDiagnosticCode {
    MissingMetadata,
    InvalidMetadata,
    UnsupportedDependencyType,
    UnsupportedQuiltDependencies,
    MissingEmbeddedJar,
    InvalidEmbeddedJar,
    EmbeddedVersionConflict,
    EmbeddedVersionUnknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MetadataDiagnostic {
    pub code: MetadataDiagnosticCode,
    pub metadata_file: String,
    pub message: String,
    pub blocking: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModArchiveMetadata {
    #[serde(default)]
    pub manifests: Vec<ModManifest>,
    #[serde(default)]
    pub embedded_jars: Vec<EmbeddedJar>,
    #[serde(default)]
    pub diagnostics: Vec<MetadataDiagnostic>,
}

impl ModArchiveMetadata {
    pub fn has_recognized_loader(&self, loader: LoaderKind) -> bool {
        self.manifests
            .iter()
            .any(|manifest| loaders_are_compatible(manifest.loader, loader))
    }

    pub fn compatible_manifests(&self, loader: LoaderKind) -> impl Iterator<Item = &ModManifest> {
        self.manifests
            .iter()
            .filter(move |manifest| loaders_are_compatible(manifest.loader, loader))
    }
}

pub fn loaders_are_compatible(metadata_loader: LoaderKind, runtime_loader: LoaderKind) -> bool {
    metadata_loader == runtime_loader
        || matches!(
            (metadata_loader, runtime_loader),
            (LoaderKind::Fabric, LoaderKind::Quilt)
        )
}

pub fn dependency_kind_from_modrinth(
    dependency_type: crate::modrinth::ModrinthDependencyType,
) -> ModDependencyKind {
    use crate::modrinth::ModrinthDependencyType;
    match dependency_type {
        ModrinthDependencyType::Required => ModDependencyKind::Required,
        ModrinthDependencyType::Optional => ModDependencyKind::Optional,
        ModrinthDependencyType::Incompatible => ModDependencyKind::Incompatible,
        ModrinthDependencyType::Embedded => ModDependencyKind::Embedded,
        ModrinthDependencyType::Unknown => ModDependencyKind::Unknown,
    }
}

pub fn evaluate_version_constraint(
    constraint: &VersionConstraint,
    actual_version: &str,
) -> VersionEvaluation {
    if constraint.is_any() {
        return VersionEvaluation::compatible();
    }
    let actual = actual_version.trim();
    if actual.is_empty() || actual.chars().any(char::is_whitespace) {
        return VersionEvaluation::unknown("实际版本为空或格式不可识别");
    }

    let mut outcomes = Vec::with_capacity(constraint.alternatives.len());
    for alternative in &constraint.alternatives {
        let evaluation = match constraint.scheme {
            VersionRangeScheme::Fabric => evaluate_fabric_expression(alternative, actual),
            VersionRangeScheme::Maven => evaluate_maven_expression(alternative, actual),
        };
        if evaluation.outcome == VersionMatch::Compatible {
            return evaluation;
        }
        outcomes.push(evaluation);
    }

    if outcomes
        .iter()
        .any(|evaluation| evaluation.outcome == VersionMatch::Unknown)
    {
        let reason = outcomes
            .iter()
            .find_map(|evaluation| evaluation.reason.clone())
            .unwrap_or_else(|| "版本约束包含无法可靠判断的表达式".to_string());
        return VersionEvaluation::unknown(reason);
    }

    let all_low = outcomes
        .iter()
        .all(|evaluation| evaluation.outcome == VersionMatch::IncompatibleLow);
    let all_high = outcomes
        .iter()
        .all(|evaluation| evaluation.outcome == VersionMatch::IncompatibleHigh);
    if all_low {
        VersionEvaluation::incompatible(VersionMatch::IncompatibleLow)
    } else if all_high {
        VersionEvaluation::incompatible(VersionMatch::IncompatibleHigh)
    } else {
        VersionEvaluation::incompatible(VersionMatch::Incompatible)
    }
}

pub fn compare_versions(scheme: VersionRangeScheme, left: &str, right: &str) -> Option<Ordering> {
    match scheme {
        VersionRangeScheme::Fabric => {
            let left = FabricVersion::parse(left.trim())?;
            let right = FabricVersion::parse(right.trim())?;
            if left.semantic && right.semantic {
                Some(left.compare_semantic(&right))
            } else if left == right {
                Some(Ordering::Equal)
            } else {
                None
            }
        }
        VersionRangeScheme::Maven => {
            let left = MavenVersion::parse(left.trim())?;
            let right = MavenVersion::parse(right.trim())?;
            Some(left.compare(&right))
        }
    }
}

pub fn inspect_mod_archive(path: &Path) -> Result<ModArchiveMetadata> {
    let metadata = std::fs::symlink_metadata(path)
        .with_context(|| format!("读取模组文件信息失败：{}", path.display()))?;
    if crate::paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
        bail!("模组路径不是普通文件：{}", path.display());
    }
    let file = File::open(path).with_context(|| format!("打开模组文件失败：{}", path.display()))?;
    Ok(inspect_archive_reader(file, 0, &mut 0))
}

pub fn inspect_mod_archive_bytes(bytes: &[u8]) -> ModArchiveMetadata {
    inspect_archive_reader(Cursor::new(bytes), 0, &mut 0)
}

fn inspect_archive_reader<R: Read + Seek>(
    reader: R,
    depth: usize,
    embedded_count: &mut usize,
) -> ModArchiveMetadata {
    let mut metadata = ModArchiveMetadata::default();
    let mut archive = match ZipArchive::new(reader) {
        Ok(archive) => archive,
        Err(error) => {
            metadata.diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidMetadata,
                "archive",
                format!("无法读取模组归档：{error}"),
                false,
            ));
            return metadata;
        }
    };
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        metadata.diagnostics.push(diagnostic(
            MetadataDiagnosticCode::InvalidMetadata,
            "archive",
            format!("模组归档条目数超过安全上限（{MAX_ARCHIVE_ENTRIES}）"),
            false,
        ));
        return metadata;
    }

    let mut entries = BTreeMap::new();
    for index in 0..archive.len() {
        match archive.by_index(index) {
            Ok(entry) => {
                let normalized = normalize_archive_name(entry.name());
                entries
                    .entry(normalized.to_ascii_lowercase())
                    .or_insert(normalized);
            }
            Err(error) => {
                metadata.diagnostics.push(diagnostic(
                    MetadataDiagnosticCode::InvalidMetadata,
                    "archive",
                    format!("读取归档条目失败：{error}"),
                    false,
                ));
                return metadata;
            }
        }
    }

    let manifest_info = entries
        .get("meta-inf/manifest.mf")
        .and_then(|name| read_archive_entry(&mut archive, name, MAX_METADATA_BYTES).ok())
        .map(|bytes| parse_manifest_headers(&bytes))
        .unwrap_or_default();

    let manifest_kinds = [
        (FABRIC_METADATA_PATH, LoaderKind::Fabric),
        (QUILT_METADATA_PATH, LoaderKind::Quilt),
        (NEOFORGE_METADATA_PATH, LoaderKind::NeoForge),
        (FORGE_METADATA_PATH, LoaderKind::Forge),
    ];
    let mut found_manifest = false;
    let mut fabric_embedded_paths = Vec::new();
    for (expected, loader) in manifest_kinds {
        let lower = expected.to_ascii_lowercase();
        let Some(actual) = entries.get(&lower) else {
            continue;
        };
        found_manifest = true;
        let bytes = match read_archive_entry(&mut archive, actual, MAX_METADATA_BYTES) {
            Ok(bytes) => bytes,
            Err(error) => {
                metadata.diagnostics.push(diagnostic(
                    MetadataDiagnosticCode::InvalidMetadata,
                    expected,
                    format!("无法读取 {expected}：{error:#}"),
                    false,
                ));
                continue;
            }
        };
        let parsed = match loader {
            LoaderKind::Fabric => parse_fabric_manifest(&bytes, &manifest_info),
            LoaderKind::Quilt => parse_quilt_manifest(&bytes),
            LoaderKind::Forge | LoaderKind::NeoForge => {
                parse_loader_toml_manifest(&bytes, loader, &manifest_info)
            }
            LoaderKind::Vanilla => unreachable!("vanilla is never an archive loader"),
        };
        match parsed {
            Ok((manifest, embedded_paths, mut diagnostics)) => {
                metadata.manifests.push(manifest);
                metadata.diagnostics.append(&mut diagnostics);
                fabric_embedded_paths.extend(embedded_paths);
            }
            Err(error) => metadata.diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidMetadata,
                expected,
                format!("{expected} 元数据无法解析：{error:#}"),
                false,
            )),
        }
    }
    if !found_manifest {
        metadata.diagnostics.push(diagnostic(
            MetadataDiagnosticCode::MissingMetadata,
            "archive",
            "归档中未找到 Fabric、Forge 或 NeoForge 支持的模组元数据",
            false,
        ));
    }

    if depth < MAX_EMBEDDED_DEPTH {
        for jar_path in fabric_embedded_paths {
            if *embedded_count >= MAX_EMBEDDED_JARS {
                metadata.diagnostics.push(diagnostic(
                    MetadataDiagnosticCode::InvalidMetadata,
                    FABRIC_METADATA_PATH,
                    format!("嵌入式 JAR 数量超过安全上限（{MAX_EMBEDDED_JARS}）"),
                    false,
                ));
                break;
            }
            *embedded_count += 1;
            metadata.embedded_jars.push(inspect_nested_jar_entry(
                &mut archive,
                &entries,
                FABRIC_METADATA_PATH,
                &jar_path,
                None,
                None,
                None,
                None,
                false,
                depth,
                embedded_count,
                &mut metadata.diagnostics,
            ));
        }
    }

    if depth < MAX_EMBEDDED_DEPTH
        && let Some(actual) = entries.get(&JARJAR_METADATA_PATH.to_ascii_lowercase())
    {
        match read_archive_entry(&mut archive, actual, MAX_METADATA_BYTES) {
            Ok(bytes) => parse_jarjar_metadata(
                &bytes,
                &mut archive,
                &entries,
                depth,
                embedded_count,
                &mut metadata,
            ),
            Err(error) => metadata.diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidMetadata,
                JARJAR_METADATA_PATH,
                format!("无法读取 {JARJAR_METADATA_PATH}：{error:#}"),
                false,
            )),
        }
    }

    metadata
}

fn diagnostic(
    code: MetadataDiagnosticCode,
    metadata_file: impl Into<String>,
    message: impl Into<String>,
    blocking: bool,
) -> MetadataDiagnostic {
    MetadataDiagnostic {
        code,
        metadata_file: metadata_file.into(),
        message: clean_text(&message.into(), MAX_MESSAGE_CHARS),
        blocking,
    }
}

fn normalize_archive_name(name: &str) -> String {
    name.trim_start_matches('/').replace('\\', "/")
}

fn find_entry<'a>(entries: &'a BTreeMap<String, String>, path: &str) -> Option<&'a String> {
    let normalized = normalize_archive_name(path);
    entries.get(&normalized.to_ascii_lowercase())
}

fn read_archive_entry<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    name: &str,
    limit: u64,
) -> Result<Vec<u8>> {
    let mut entry = archive
        .by_name(name)
        .with_context(|| format!("找不到归档条目 {name}"))?;
    if entry.is_dir() {
        bail!("{name} 是目录");
    }
    if entry
        .unix_mode()
        .is_some_and(|mode| mode & 0o170000 == 0o120000)
    {
        bail!("{name} 是符号链接");
    }
    if entry.size() > limit {
        bail!("{name} 超过读取上限 {limit} 字节");
    }
    let capacity = usize::try_from(entry.size().min(limit))
        .unwrap_or(0)
        .saturating_add(1);
    let mut bytes = Vec::with_capacity(capacity);
    entry
        .by_ref()
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("读取归档条目 {name} 失败"))?;
    if bytes.len() as u64 > limit {
        bail!("{name} 解压后超过读取上限 {limit} 字节");
    }
    Ok(bytes)
}

fn parse_manifest_headers(bytes: &[u8]) -> BTreeMap<String, String> {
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
    }
    let mut headers = BTreeMap::new();
    for line in logical_lines.into_iter().take(4096) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        if !name.is_empty() && name.len() <= 128 {
            headers
                .entry(name)
                .or_insert_with(|| value.trim().to_string());
        }
    }
    headers
}

fn resolve_manifest_placeholders(
    value: Option<String>,
    headers: &BTreeMap<String, String>,
) -> Option<String> {
    let value = value?;
    let version = headers
        .get("implementation-version")
        .or_else(|| headers.get("specification-version"))
        .or_else(|| headers.get("bundle-version"))
        .or_else(|| headers.get("mod-version"));
    let resolved = value.replace(
        "${file.jarVersion}",
        version.map(String::as_str).unwrap_or(""),
    );
    let resolved = resolved.trim();
    (!resolved.is_empty()).then(|| resolved.to_string())
}

fn strip_utf8_bom(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

fn json_text(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::String(value) => {
            let value = clean_text(value, 8192);
            (!value.is_empty()).then_some(value)
        }
        Value::Number(value) => Some(value.to_string()),
        _ => None,
    }
}

fn required_json_string(value: Option<&Value>, label: &str) -> Result<String> {
    json_text(value)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .with_context(|| format!("{label} 缺失或为空"))
}

fn json_string_list(value: Option<&Value>) -> Vec<String> {
    let mut result = Vec::new();
    match value {
        Some(Value::String(value)) => push_unique_ci(&mut result, clean_text(value, 256)),
        Some(Value::Array(values)) => {
            for value in values {
                if let Some(value) = json_text(Some(value)) {
                    push_unique_ci(&mut result, clean_text(&value, 256));
                }
            }
        }
        _ => {}
    }
    result
}

fn push_unique_ci(values: &mut Vec<String>, value: String) {
    let value = clean_text(&value, 256);
    if !value.is_empty()
        && !values
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(&value))
    {
        values.push(value);
    }
}

fn parse_fabric_environment(value: Option<&Value>) -> ModEnvironment {
    let values = match value {
        Some(Value::String(value)) => vec![value.trim().to_ascii_lowercase()],
        Some(Value::Array(values)) => values
            .iter()
            .filter_map(Value::as_str)
            .map(|value| value.trim().to_ascii_lowercase())
            .collect(),
        _ => Vec::new(),
    };
    let client = values
        .iter()
        .any(|value| matches!(value.as_str(), "client" | "*"));
    let server = values
        .iter()
        .any(|value| matches!(value.as_str(), "server" | "*"));
    match (client, server) {
        (true, true) => ModEnvironment::Both,
        (true, false) => ModEnvironment::Client,
        (false, true) => ModEnvironment::Server,
        (false, false) => ModEnvironment::Both,
    }
}

fn parse_fabric_manifest(
    bytes: &[u8],
    headers: &BTreeMap<String, String>,
) -> Result<(ModManifest, Vec<String>, Vec<MetadataDiagnostic>)> {
    let value: Value =
        serde_json::from_slice(strip_utf8_bom(bytes)).context("fabric.mod.json 不是有效的 JSON")?;
    let object = value
        .as_object()
        .context("fabric.mod.json 顶层必须是对象")?;
    let mod_id = required_json_string(object.get("id"), "fabric.mod.json id")?;
    let name = json_text(object.get("name")).unwrap_or_else(|| mod_id.clone());
    let version = resolve_manifest_placeholders(json_text(object.get("version")), headers);
    let environment = parse_fabric_environment(object.get("environment"));
    let provides = json_string_list(object.get("provides"))
        .into_iter()
        .filter(|provided| !provided.eq_ignore_ascii_case(&mod_id))
        .collect();

    let mut diagnostics = Vec::new();
    if let Some(raw_environment) = object.get("environment") {
        let valid = match raw_environment {
            Value::String(value) => matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "client" | "server" | "*"
            ),
            Value::Array(values) => {
                !values.is_empty()
                    && values.iter().all(|value| {
                        value.as_str().is_some_and(|value| {
                            matches!(
                                value.trim().to_ascii_lowercase().as_str(),
                                "client" | "server" | "*"
                            )
                        })
                    })
            }
            _ => false,
        };
        if !valid {
            diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidMetadata,
                FABRIC_METADATA_PATH,
                "fabric.mod.json 的 environment 只能是 client、server、* 或这些值的数组",
                false,
            ));
        }
    }
    let mut dependencies = Vec::new();
    let sections = [
        ("depends", ModDependencyKind::Required),
        ("recommends", ModDependencyKind::Recommended),
        ("suggests", ModDependencyKind::Optional),
        ("breaks", ModDependencyKind::Incompatible),
        ("conflicts", ModDependencyKind::Conflict),
    ];
    for (section, kind) in sections {
        let Some(raw_section) = object.get(section) else {
            continue;
        };
        let Some(values) = raw_section.as_object() else {
            diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidMetadata,
                FABRIC_METADATA_PATH,
                format!("fabric.mod.json 的 {section} 必须是对象"),
                false,
            ));
            continue;
        };
        for (target, value) in values {
            let target = target.trim();
            if target.is_empty() {
                diagnostics.push(diagnostic(
                    MetadataDiagnosticCode::InvalidMetadata,
                    FABRIC_METADATA_PATH,
                    format!("fabric.mod.json 的 {section} 中存在空的 Mod ID"),
                    false,
                ));
                continue;
            }
            let alternatives = match value {
                Value::String(value) => vec![value.trim().to_string()],
                Value::Array(values) => {
                    let mut parsed = Vec::new();
                    let mut valid = true;
                    for item in values {
                        if let Some(text) = item.as_str() {
                            parsed.push(text.trim().to_string());
                        } else {
                            valid = false;
                        }
                    }
                    if !valid {
                        diagnostics.push(diagnostic(
                            MetadataDiagnosticCode::InvalidMetadata,
                            FABRIC_METADATA_PATH,
                            format!(
                                "fabric.mod.json 的 {section}.{target} 只能使用字符串或字符串数组"
                            ),
                            false,
                        ));
                        continue;
                    }
                    if parsed.is_empty() {
                        diagnostics.push(diagnostic(
                            MetadataDiagnosticCode::InvalidMetadata,
                            FABRIC_METADATA_PATH,
                            format!("fabric.mod.json 的 {section}.{target} 版本条件数组不能为空"),
                            false,
                        ));
                        continue;
                    }
                    parsed
                }
                _ => {
                    diagnostics.push(diagnostic(
                        MetadataDiagnosticCode::InvalidMetadata,
                        FABRIC_METADATA_PATH,
                        format!("fabric.mod.json 的 {section}.{target} 必须是字符串或字符串数组"),
                        false,
                    ));
                    continue;
                }
            };
            dependencies.push(ModDependency {
                target_mod_id: target.to_string(),
                kind,
                version: VersionConstraint::new(VersionRangeScheme::Fabric, alternatives),
                environment: ModEnvironment::Both,
                reason: None,
                ordering: None,
                source: format!("{FABRIC_METADATA_PATH}:{section}.{target}"),
            });
        }
    }

    let mut embedded_paths = Vec::new();
    if let Some(jars) = object.get("jars") {
        match jars {
            Value::Array(entries) => {
                for entry in entries {
                    let path = match entry {
                        Value::String(path) => Some(path.as_str()),
                        Value::Object(object) => object.get("file").and_then(Value::as_str),
                        _ => None,
                    };
                    match path {
                        Some(path) if !path.trim().is_empty() => {
                            embedded_paths.push(path.trim().to_string());
                        }
                        _ => diagnostics.push(diagnostic(
                            MetadataDiagnosticCode::InvalidEmbeddedJar,
                            FABRIC_METADATA_PATH,
                            "fabric.mod.json 的 jars 条目缺少 file 路径",
                            false,
                        )),
                    }
                }
            }
            _ => diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidMetadata,
                FABRIC_METADATA_PATH,
                "fabric.mod.json 的 jars 必须是数组",
                false,
            )),
        }
    }

    let manifest = ModManifest {
        loader: LoaderKind::Fabric,
        metadata_file: FABRIC_METADATA_PATH.to_string(),
        mod_loader: None,
        loader_requirement: None,
        mods: vec![ModMetadata {
            mod_id,
            name,
            version,
            loader: LoaderKind::Fabric,
            environment,
            provides,
            dependencies,
            metadata_file: FABRIC_METADATA_PATH.to_string(),
        }],
    };
    Ok((manifest, embedded_paths, diagnostics))
}

fn parse_quilt_manifest(
    bytes: &[u8],
) -> Result<(ModManifest, Vec<String>, Vec<MetadataDiagnostic>)> {
    let value: Value =
        serde_json::from_slice(strip_utf8_bom(bytes)).context("quilt.mod.json 不是有效的 JSON")?;
    let root = value.as_object().context("quilt.mod.json 顶层必须是对象")?;
    let loader = root
        .get("quilt_loader")
        .and_then(Value::as_object)
        .context("quilt.mod.json 缺少 quilt_loader 对象")?;
    let mod_id = required_json_string(loader.get("id"), "quilt_loader.id")?;
    let metadata_object = loader.get("metadata").and_then(Value::as_object);
    let name = metadata_object
        .and_then(|metadata| json_text(metadata.get("name")))
        .unwrap_or_else(|| mod_id.clone());
    let version = json_text(loader.get("version"));
    let environment = root
        .get("minecraft")
        .and_then(Value::as_object)
        .and_then(|minecraft| minecraft.get("environment"))
        .map(|value| parse_fabric_environment(Some(value)))
        .unwrap_or(ModEnvironment::Both);
    let provides = json_string_list(loader.get("provides"));
    let mut diagnostics = Vec::new();
    let has_dependencies = match loader.get("depends") {
        Some(Value::Array(values)) => !values.is_empty(),
        Some(Value::Object(values)) => !values.is_empty(),
        Some(_) => true,
        None => false,
    };
    if has_dependencies {
        diagnostics.push(diagnostic(
            MetadataDiagnosticCode::UnsupportedQuiltDependencies,
            QUILT_METADATA_PATH,
            "当前分析器未完整实现 Quilt 依赖版本语义，未对该文件的 depends 作阻断判断",
            false,
        ));
    }

    Ok((
        ModManifest {
            loader: LoaderKind::Quilt,
            metadata_file: QUILT_METADATA_PATH.to_string(),
            mod_loader: None,
            loader_requirement: None,
            mods: vec![ModMetadata {
                mod_id,
                name,
                version,
                loader: LoaderKind::Quilt,
                environment,
                provides,
                dependencies: Vec::new(),
                metadata_file: QUILT_METADATA_PATH.to_string(),
            }],
        },
        Vec::new(),
        diagnostics,
    ))
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoaderTomlDocument {
    #[serde(default)]
    mod_loader: Option<String>,
    #[serde(default)]
    loader_version: Option<String>,
    #[serde(default)]
    mods: Vec<LoaderTomlMod>,
    #[serde(default)]
    dependencies: BTreeMap<String, Vec<LoaderTomlDependency>>,
    #[serde(default)]
    features: BTreeMap<String, BTreeMap<String, TomlValue>>,
    #[serde(default)]
    client_side_only: Option<bool>,
    #[serde(default)]
    server_side_only: Option<bool>,
    #[serde(default)]
    environment: Option<String>,
    #[serde(default)]
    side: Option<String>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoaderTomlMod {
    #[serde(default)]
    mod_id: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    provides: Vec<String>,
    #[serde(default)]
    environment: Option<String>,
    #[serde(default)]
    side: Option<String>,
    #[serde(default)]
    client_side_only: Option<bool>,
    #[serde(default)]
    server_side_only: Option<bool>,
}

#[derive(Clone, Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LoaderTomlDependency {
    #[serde(default)]
    mod_id: Option<String>,
    #[serde(default)]
    mandatory: Option<bool>,
    #[serde(default, rename = "type")]
    dependency_type: Option<String>,
    #[serde(default)]
    version_range: Option<String>,
    #[serde(default)]
    side: Option<String>,
    #[serde(default)]
    ordering: Option<String>,
    #[serde(default)]
    reason: Option<String>,
}

fn parse_loader_toml_manifest(
    bytes: &[u8],
    loader: LoaderKind,
    headers: &BTreeMap<String, String>,
) -> Result<(ModManifest, Vec<String>, Vec<MetadataDiagnostic>)> {
    let metadata_file = match loader {
        LoaderKind::Forge => FORGE_METADATA_PATH,
        LoaderKind::NeoForge => NEOFORGE_METADATA_PATH,
        _ => bail!("非 Forge/NeoForge 加载器"),
    };
    let text = std::str::from_utf8(strip_utf8_bom(bytes)).context("mods.toml 不是有效的 UTF-8")?;
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let document: LoaderTomlDocument =
        toml::from_str(text).with_context(|| format!("{metadata_file} 不是有效的 TOML"))?;
    if document.mods.is_empty() {
        bail!("{metadata_file} 缺少 [[mods]] 条目");
    }

    let mut diagnostics = Vec::new();
    let mod_loader = document
        .mod_loader
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string);
    let loader_requirement = document
        .loader_version
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|raw| VersionConstraint::from_raw(VersionRangeScheme::Maven, raw));

    let mut mods = Vec::with_capacity(document.mods.len());
    for entry in &document.mods {
        let Some(mod_id) = entry
            .mod_id
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
        else {
            diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidMetadata,
                metadata_file,
                format!("{metadata_file} 的 [[mods]] 条目缺少 modId"),
                false,
            ));
            continue;
        };
        let name = entry
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or(&mod_id)
            .to_string();
        let version = resolve_manifest_placeholders(entry.version.clone(), headers);
        let environment = parse_toml_mod_environment(entry, &document);
        let mut provides = Vec::new();
        for provided in &entry.provides {
            let provided = clean_text(provided, 256);
            if !provided.is_empty() && !provided.eq_ignore_ascii_case(&mod_id) {
                push_unique_ci(&mut provides, provided);
            }
        }

        let mut dependencies = Vec::new();
        let declared_dependencies = document.dependencies.get(&mod_id).or_else(|| {
            document
                .dependencies
                .iter()
                .find(|(owner, _)| owner.eq_ignore_ascii_case(&mod_id))
                .map(|(_, values)| values)
        });
        if let Some(declared) = declared_dependencies {
            for dependency in declared {
                let Some(target) = dependency
                    .mod_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                else {
                    diagnostics.push(diagnostic(
                        MetadataDiagnosticCode::InvalidMetadata,
                        metadata_file,
                        format!("{metadata_file} 中 {mod_id} 的依赖缺少 modId"),
                        false,
                    ));
                    continue;
                };
                let mut kind = parse_toml_dependency_kind(dependency);
                let environment = match parse_toml_side(dependency.side.as_deref()) {
                    Some(environment) => environment,
                    None => {
                        diagnostics.push(diagnostic(
                            MetadataDiagnosticCode::InvalidMetadata,
                            metadata_file,
                            format!(
                                "{metadata_file} 中 {mod_id} 对 {target} 的 side 无法识别：{}",
                                dependency.side.as_deref().unwrap_or("")
                            ),
                            false,
                        ));
                        kind = ModDependencyKind::Unknown;
                        ModEnvironment::Both
                    }
                };
                let version_range = dependency
                    .version_range
                    .as_deref()
                    .map(|value| {
                        resolve_manifest_placeholders(Some(value.to_string()), headers)
                            .unwrap_or_else(|| value.to_string())
                    })
                    .unwrap_or_default();
                dependencies.push(ModDependency {
                    target_mod_id: target.clone(),
                    kind,
                    version: VersionConstraint::from_raw(VersionRangeScheme::Maven, version_range),
                    environment,
                    reason: dependency
                        .reason
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(|value| clean_text(value, 512)),
                    ordering: dependency
                        .ordering
                        .as_deref()
                        .map(str::trim)
                        .filter(|value| !value.is_empty())
                        .map(|value| value.to_ascii_uppercase()),
                    source: format!("{metadata_file}:dependencies.{mod_id}.{target}"),
                });
            }
        }

        if let Some(feature_table) = document.features.get(&mod_id).or_else(|| {
            document
                .features
                .iter()
                .find(|(owner, _)| owner.eq_ignore_ascii_case(&mod_id))
                .map(|(_, values)| values)
        }) {
            let java_range = feature_table
                .iter()
                .find(|(key, _)| {
                    key.eq_ignore_ascii_case("java_version")
                        || key.eq_ignore_ascii_case("javaVersion")
                })
                .and_then(|(_, value)| value.as_str())
                .map(str::trim)
                .filter(|value| !value.is_empty());
            if let Some(java_range) = java_range {
                dependencies.push(ModDependency {
                    target_mod_id: RUNTIME_JAVA_ID.to_string(),
                    kind: ModDependencyKind::Required,
                    version: VersionConstraint::from_raw(VersionRangeScheme::Maven, java_range),
                    environment: ModEnvironment::Both,
                    reason: None,
                    ordering: None,
                    source: format!("{metadata_file}:features.{mod_id}.java_version"),
                });
            }
        }

        mods.push(ModMetadata {
            mod_id,
            name,
            version,
            loader,
            environment,
            provides,
            dependencies,
            metadata_file: metadata_file.to_string(),
        });
    }

    for owner in document.dependencies.keys() {
        if !mods
            .iter()
            .any(|metadata| metadata.mod_id.eq_ignore_ascii_case(owner))
        {
            diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidMetadata,
                metadata_file,
                format!("{metadata_file} 的 [[dependencies.{owner}]] 没有对应模组"),
                false,
            ));
        }
    }

    if mods.is_empty() {
        bail!("{metadata_file} 中没有可用的 [[mods]] 条目");
    }
    Ok((
        ModManifest {
            loader,
            metadata_file: metadata_file.to_string(),
            mod_loader,
            loader_requirement,
            mods,
        },
        Vec::new(),
        diagnostics,
    ))
}

fn parse_toml_mod_environment(
    entry: &LoaderTomlMod,
    document: &LoaderTomlDocument,
) -> ModEnvironment {
    if entry.server_side_only == Some(true) {
        return ModEnvironment::Server;
    }
    if entry.client_side_only == Some(true) {
        return ModEnvironment::Client;
    }
    entry
        .environment
        .as_deref()
        .or(entry.side.as_deref())
        .and_then(|value| parse_toml_side(Some(value)))
        .or_else(|| {
            document
                .environment
                .as_deref()
                .or(document.side.as_deref())
                .and_then(|value| parse_toml_side(Some(value)))
        })
        .or_else(|| {
            if document.server_side_only == Some(true) {
                Some(ModEnvironment::Server)
            } else if document.client_side_only == Some(true) {
                Some(ModEnvironment::Client)
            } else {
                None
            }
        })
        .unwrap_or(ModEnvironment::Both)
}

fn parse_toml_side(value: Option<&str>) -> Option<ModEnvironment> {
    let value = value?.trim();
    if value.is_empty() || value.eq_ignore_ascii_case("both") || value == "*" {
        Some(ModEnvironment::Both)
    } else if value.eq_ignore_ascii_case("client") {
        Some(ModEnvironment::Client)
    } else if value.eq_ignore_ascii_case("server") {
        Some(ModEnvironment::Server)
    } else {
        None
    }
}

fn parse_toml_dependency_kind(dependency: &LoaderTomlDependency) -> ModDependencyKind {
    if let Some(raw_type) = dependency.dependency_type.as_deref() {
        let normalized = raw_type.trim().to_ascii_lowercase();
        let kind = match normalized.as_str() {
            "required" | "mandatory" => ModDependencyKind::Required,
            "optional" => ModDependencyKind::Optional,
            "recommended" | "recommend" => ModDependencyKind::Recommended,
            "incompatible" => ModDependencyKind::Incompatible,
            "discouraged" | "conflict" | "conflicts" => ModDependencyKind::Conflict,
            "embedded" | "bundled" => ModDependencyKind::Embedded,
            _ => ModDependencyKind::Unknown,
        };
        return kind;
    }
    if let Some(mandatory) = dependency.mandatory {
        return if mandatory {
            ModDependencyKind::Required
        } else {
            ModDependencyKind::Optional
        };
    }
    ModDependencyKind::Required
}

#[allow(clippy::too_many_arguments)]
fn inspect_nested_jar_entry<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    entries: &BTreeMap<String, String>,
    parent_metadata_file: &str,
    jar_path: &str,
    maven_group: Option<String>,
    maven_artifact: Option<String>,
    version_range: Option<String>,
    included_version: Option<String>,
    obfuscated: bool,
    depth: usize,
    embedded_count: &mut usize,
    diagnostics: &mut Vec<MetadataDiagnostic>,
) -> EmbeddedJar {
    let mut embedded = EmbeddedJar {
        parent_metadata_file: parent_metadata_file.to_string(),
        jar_path: Some(jar_path.to_string()),
        maven_group,
        maven_artifact,
        version_range,
        included_version,
        obfuscated,
        mods: Vec::new(),
        loader_requirements: Vec::new(),
        nested_jars: Vec::new(),
        error: None,
    };
    let Some(actual) = find_entry(entries, jar_path) else {
        embedded.error = Some(format!("找不到声明的嵌入式 JAR：{jar_path}"));
        diagnostics.push(diagnostic(
            MetadataDiagnosticCode::MissingEmbeddedJar,
            parent_metadata_file,
            format!("找不到声明的嵌入式 JAR：{jar_path}"),
            false,
        ));
        return embedded;
    };
    let bytes = match read_archive_entry(archive, actual, MAX_NESTED_JAR_BYTES) {
        Ok(bytes) => bytes,
        Err(error) => {
            embedded.error = Some(format!("无法读取嵌入式 JAR {jar_path}：{error:#}"));
            diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidEmbeddedJar,
                parent_metadata_file,
                format!("无法读取嵌入式 JAR {jar_path}：{error:#}"),
                false,
            ));
            return embedded;
        }
    };
    let nested = inspect_archive_reader(Cursor::new(bytes), depth + 1, embedded_count);
    let ModArchiveMetadata {
        manifests,
        embedded_jars,
        diagnostics: nested_diagnostics,
    } = nested;
    for manifest in manifests {
        if let Some(requirement) = manifest.loader_requirement.clone()
            && let Some(metadata) = manifest.mods.first()
        {
            embedded
                .loader_requirements
                .push(EmbeddedLoaderRequirement {
                    loader: manifest.loader,
                    metadata_file: manifest.metadata_file.clone(),
                    mod_loader: manifest.mod_loader.clone(),
                    requirement,
                    mod_id: metadata.mod_id.clone(),
                    mod_name: metadata.name.clone(),
                    mod_version: metadata.version.clone(),
                });
        }
        embedded.mods.extend(manifest.mods);
    }
    embedded.nested_jars = embedded_jars;
    let fatal_diagnostics = nested_diagnostics
        .into_iter()
        .filter(|entry| entry.code != MetadataDiagnosticCode::MissingMetadata)
        .collect::<Vec<_>>();
    if !fatal_diagnostics.is_empty() {
        let detail = fatal_diagnostics
            .iter()
            .map(|entry| entry.message.as_str())
            .collect::<Vec<_>>()
            .join("；");
        if embedded.mods.is_empty() && embedded.nested_jars.is_empty() {
            embedded.error = Some(detail);
        }
        for entry in fatal_diagnostics {
            diagnostics.push(diagnostic(
                entry.code,
                parent_metadata_file,
                format!("嵌入式 JAR {jar_path}：{}", entry.message),
                entry.blocking,
            ));
        }
    }
    embedded
}

#[derive(Clone, Debug, Deserialize)]
struct JarJarDocument {
    #[serde(default)]
    jars: Vec<JarJarEntry>,
}

#[derive(Clone, Debug, Deserialize)]
struct JarJarEntry {
    identifier: JarJarIdentifier,
    #[serde(default)]
    version: Option<JarJarVersion>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default, rename = "isObfuscated")]
    obfuscated: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct JarJarIdentifier {
    #[serde(default)]
    group: Option<String>,
    #[serde(default)]
    artifact: String,
}

#[derive(Clone, Debug, Deserialize)]
struct JarJarVersion {
    #[serde(default)]
    range: Option<String>,
    #[serde(default, rename = "artifactVersion")]
    artifact_version: Option<String>,
}

// ModDevGradle represents local file dependencies with an empty group,
// a Java module name and an exact, content-derived version.
fn is_local_jarjar_dependency(entry: &JarJarEntry) -> bool {
    let Some(version) = &entry.version else {
        return false;
    };
    let Some(hash) = version.artifact_version.as_deref() else {
        return false;
    };
    entry.identifier.group.as_deref() == Some("")
        && entry.identifier.artifact.split('.').all(|part| {
            let mut chars = part.chars();
            chars
                .next()
                .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, '_' | '$'))
                && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '$'))
        })
        && hash.len() == 32
        && hash.bytes().all(|c| c.is_ascii_hexdigit())
        && version.range.as_deref() == Some(format!("[{hash}]").as_str())
        && entry
            .path
            .as_deref()
            .and_then(|p| p.strip_prefix("META-INF/jarjar/"))
            .and_then(|p| p.strip_suffix(".jar"))
            .is_some_and(|stem| !stem.is_empty() && !stem.contains(['/', '\\', ':']))
}

fn parse_jarjar_metadata<R: Read + Seek>(
    bytes: &[u8],
    archive: &mut ZipArchive<R>,
    entries: &BTreeMap<String, String>,
    depth: usize,
    embedded_count: &mut usize,
    metadata: &mut ModArchiveMetadata,
) {
    let document: JarJarDocument = match serde_json::from_slice(strip_utf8_bom(bytes)) {
        Ok(document) => document,
        Err(error) => {
            metadata.diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidMetadata,
                JARJAR_METADATA_PATH,
                format!("{JARJAR_METADATA_PATH} 不是有效的 Jar-in-Jar 元数据：{error}"),
                false,
            ));
            return;
        }
    };
    if document.jars.len() > MAX_EMBEDDED_JARS {
        metadata.diagnostics.push(diagnostic(
            MetadataDiagnosticCode::InvalidMetadata,
            JARJAR_METADATA_PATH,
            format!("Jar-in-Jar 条目数超过安全上限（{MAX_EMBEDDED_JARS}）"),
            false,
        ));
        return;
    }

    for entry in document.jars {
        let group = entry
            .identifier
            .group
            .as_deref()
            .unwrap_or_default()
            .trim()
            .to_string();
        let artifact = entry.identifier.artifact.trim().to_string();
        if artifact.is_empty() || (group.is_empty() && !is_local_jarjar_dependency(&entry)) {
            metadata.diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidMetadata,
                JARJAR_METADATA_PATH,
                "Jar-in-Jar 条目的 identifier.group 或 identifier.artifact 为空",
                false,
            ));
        }
        let version_range = entry
            .version
            .as_ref()
            .and_then(|version| version.range.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);
        let included_version = entry
            .version
            .as_ref()
            .and_then(|version| version.artifact_version.as_deref())
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string);

        let Some(path) = entry
            .path
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        else {
            validate_jarjar_entry_range(
                &group,
                &artifact,
                version_range.as_deref(),
                included_version.as_deref(),
                None,
                &mut metadata.diagnostics,
            );
            metadata.embedded_jars.push(EmbeddedJar {
                parent_metadata_file: JARJAR_METADATA_PATH.to_string(),
                jar_path: None,
                maven_group: (!group.is_empty()).then_some(group),
                maven_artifact: (!artifact.is_empty()).then_some(artifact),
                version_range,
                included_version,
                obfuscated: entry.obfuscated,
                mods: Vec::new(),
                loader_requirements: Vec::new(),
                nested_jars: Vec::new(),
                error: None,
            });
            continue;
        };

        if *embedded_count >= MAX_EMBEDDED_JARS {
            metadata.diagnostics.push(diagnostic(
                MetadataDiagnosticCode::InvalidMetadata,
                JARJAR_METADATA_PATH,
                format!("嵌入式 JAR 数量超过安全上限（{MAX_EMBEDDED_JARS}）"),
                false,
            ));
            break;
        }
        *embedded_count += 1;
        let embedded = inspect_nested_jar_entry(
            archive,
            entries,
            JARJAR_METADATA_PATH,
            path,
            (!group.is_empty()).then_some(group),
            (!artifact.is_empty()).then_some(artifact),
            version_range,
            included_version,
            entry.obfuscated,
            depth,
            embedded_count,
            &mut metadata.diagnostics,
        );
        let fallback_version = embedded
            .mods
            .iter()
            .find_map(|metadata| metadata.version.as_deref());
        validate_jarjar_entry_range(
            embedded.maven_group.as_deref().unwrap_or_default(),
            embedded.maven_artifact.as_deref().unwrap_or_default(),
            embedded.version_range.as_deref(),
            embedded.included_version.as_deref(),
            fallback_version,
            &mut metadata.diagnostics,
        );
        metadata.embedded_jars.push(embedded);
    }
}

fn validate_jarjar_entry_range(
    group: &str,
    artifact: &str,
    version_range: Option<&str>,
    declared_version: Option<&str>,
    fallback_version: Option<&str>,
    diagnostics: &mut Vec<MetadataDiagnostic>,
) {
    let Some(range) = version_range
        .map(str::trim)
        .filter(|value| !value.is_empty())
    else {
        return;
    };
    if group.is_empty() || artifact.is_empty() {
        return;
    }
    let constraint = VersionConstraint::from_raw(VersionRangeScheme::Maven, range);
    if constraint.is_any() {
        return;
    }
    let Some(candidate) = declared_version
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            fallback_version
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
    else {
        diagnostics.push(diagnostic(
            MetadataDiagnosticCode::EmbeddedVersionUnknown,
            JARJAR_METADATA_PATH,
            format!(
                "无法判断嵌入式依赖 {group}:{artifact} 是否满足 {range}：条目未声明 artifactVersion，且内嵌 JAR 元数据中没有可用版本"
            ),
            false,
        ));
        return;
    };
    match evaluate_version_constraint(&constraint, candidate).outcome {
        VersionMatch::Compatible => {}
        VersionMatch::Incompatible
        | VersionMatch::IncompatibleLow
        | VersionMatch::IncompatibleHigh => {
            diagnostics.push(diagnostic(
                MetadataDiagnosticCode::EmbeddedVersionConflict,
                JARJAR_METADATA_PATH,
                format!(
                    "嵌入式依赖 {group}:{artifact} 的候选版本 {candidate} 不满足其声明范围 {range}"
                ),
                true,
            ));
        }
        VersionMatch::Unknown => {
            diagnostics.push(diagnostic(
                MetadataDiagnosticCode::EmbeddedVersionUnknown,
                JARJAR_METADATA_PATH,
                format!(
                    "无法可靠判断嵌入式依赖 {group}:{artifact} 的版本 {candidate} 是否满足 {range}"
                ),
                false,
            ));
        }
    }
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

#[derive(Clone, Debug)]
enum FabricPreIdentifier {
    Numeric(String),
    Alpha(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct FabricVersion {
    raw: String,
    components: Vec<String>,
    prerelease: Option<Vec<FabricPreIdentifier>>,
    semantic: bool,
}

impl FabricVersion {
    fn parse(raw: &str) -> Option<Self> {
        if raw.is_empty() || raw.chars().any(char::is_whitespace) {
            return None;
        }
        let without_build = raw.split_once('+').map_or(raw, |(version, _)| version);
        if let Some((_, build)) = raw.split_once('+')
            && (build.is_empty()
                || !build.chars().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '-' | '.')
                }))
        {
            return None;
        }
        let (core, prerelease_raw) = without_build
            .split_once('-')
            .map_or((without_build, None), |(core, pre)| (core, Some(pre)));
        let mut components = Vec::new();
        let mut valid = !core.is_empty();
        for component in core.split('.') {
            if component.is_empty()
                || !component
                    .chars()
                    .all(|character| character.is_ascii_digit())
                || (component.len() > 1 && component.starts_with('0'))
            {
                valid = false;
                break;
            }
            components.push(component.to_string());
        }
        let prerelease = if let Some(prerelease_raw) = prerelease_raw {
            let mut identifiers = Vec::new();
            if prerelease_raw.is_empty() {
                valid = false;
            }
            for identifier in prerelease_raw.split('.') {
                if identifier.is_empty()
                    || !identifier
                        .chars()
                        .all(|character| character.is_ascii_alphanumeric() || character == '-')
                {
                    valid = false;
                    break;
                }
                if identifier
                    .chars()
                    .all(|character| character.is_ascii_digit())
                {
                    identifiers.push(FabricPreIdentifier::Numeric(identifier.to_string()));
                } else {
                    identifiers.push(FabricPreIdentifier::Alpha(identifier.to_string()));
                }
            }
            Some(identifiers)
        } else {
            None
        };
        if valid && !components.is_empty() {
            Some(Self {
                raw: raw.to_string(),
                components,
                prerelease,
                semantic: true,
            })
        } else {
            Some(Self {
                raw: raw.to_string(),
                components: Vec::new(),
                prerelease: None,
                semantic: false,
            })
        }
    }

    fn semantic_components(components: &[String]) -> Self {
        Self {
            raw: components.join("."),
            components: components.to_vec(),
            prerelease: None,
            semantic: true,
        }
    }

    fn component(&self, index: usize) -> &str {
        self.components
            .get(index)
            .map(String::as_str)
            .unwrap_or("0")
    }

    fn compare_numeric(left: &str, right: &str) -> Ordering {
        let left = left.trim_start_matches('0');
        let right = right.trim_start_matches('0');
        let left = if left.is_empty() { "0" } else { left };
        let right = if right.is_empty() { "0" } else { right };
        left.len().cmp(&right.len()).then_with(|| left.cmp(right))
    }

    fn compare_semantic(&self, other: &Self) -> Ordering {
        let component_count = self.components.len().max(other.components.len());
        for index in 0..component_count {
            let ordering = Self::compare_numeric(self.component(index), other.component(index));
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        match (&self.prerelease, &other.prerelease) {
            (None, None) => Ordering::Equal,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(left), Some(right)) => {
                for (left_id, right_id) in left.iter().zip(right) {
                    let ordering = match (left_id, right_id) {
                        (
                            FabricPreIdentifier::Numeric(left),
                            FabricPreIdentifier::Numeric(right),
                        ) => Self::compare_numeric(left, right),
                        (FabricPreIdentifier::Numeric(_), FabricPreIdentifier::Alpha(_)) => {
                            Ordering::Less
                        }
                        (FabricPreIdentifier::Alpha(_), FabricPreIdentifier::Numeric(_)) => {
                            Ordering::Greater
                        }
                        (FabricPreIdentifier::Alpha(left), FabricPreIdentifier::Alpha(right)) => {
                            left.cmp(right)
                        }
                    };
                    if ordering != Ordering::Equal {
                        return ordering;
                    }
                }
                left.len().cmp(&right.len())
            }
        }
    }
}

impl PartialEq for FabricPreIdentifier {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Numeric(left), Self::Numeric(right)) => {
                FabricVersion::compare_numeric(left, right) == Ordering::Equal
            }
            (Self::Alpha(left), Self::Alpha(right)) => left == right,
            _ => false,
        }
    }
}

impl Eq for FabricPreIdentifier {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum FabricOperator {
    GreaterEqual,
    LessEqual,
    Greater,
    Less,
    Equal,
    SameMinor,
    SameMajor,
    NextPatchRange,
}

#[derive(Clone, Debug)]
struct FabricTerm {
    operator: FabricOperator,
    target: FabricVersion,
    upper: Option<FabricVersion>,
}

fn parse_fabric_terms(expression: &str) -> std::result::Result<Vec<FabricTerm>, String> {
    if expression.contains("||") || expression.contains(',') {
        return Err("Fabric 版本表达式包含不受支持的运算符".to_string());
    }
    let mut terms = Vec::new();
    for raw_term in expression.split_whitespace() {
        if raw_term.is_empty() || raw_term == "*" {
            continue;
        }
        let (operator, version_text) = if let Some(value) = raw_term.strip_prefix(">=") {
            (FabricOperator::GreaterEqual, value)
        } else if let Some(value) = raw_term.strip_prefix("<=") {
            (FabricOperator::LessEqual, value)
        } else if let Some(value) = raw_term.strip_prefix('>') {
            (FabricOperator::Greater, value)
        } else if let Some(value) = raw_term.strip_prefix('<') {
            (FabricOperator::Less, value)
        } else if let Some(value) = raw_term.strip_prefix('=') {
            (FabricOperator::Equal, value)
        } else if let Some(value) = raw_term.strip_prefix('~') {
            (FabricOperator::SameMinor, value)
        } else if let Some(value) = raw_term.strip_prefix('^') {
            (FabricOperator::SameMajor, value)
        } else {
            (FabricOperator::Equal, raw_term)
        };
        if version_text.is_empty() {
            return Err(format!("Fabric 版本条件“{raw_term}”缺少版本号"));
        }

        let components = version_text.split('.').collect::<Vec<_>>();
        let wildcard_position = components
            .iter()
            .position(|component| matches!(component.to_ascii_lowercase().as_str(), "x" | "*"));
        if let Some(position) = wildcard_position {
            if operator != FabricOperator::Equal
                || position != components.len() - 1
                || position == 0
                || components[..position].iter().any(|part| {
                    part.is_empty() || !part.chars().all(|character| character.is_ascii_digit())
                })
            {
                return Err(format!("Fabric 通配版本条件“{raw_term}”无效"));
            }
            let numeric = components[..position]
                .iter()
                .map(|value| value.to_string())
                .collect::<Vec<_>>();
            let target = FabricVersion::semantic_components(&numeric);
            match components.len() {
                2 => terms.push(FabricTerm {
                    operator: FabricOperator::SameMajor,
                    target,
                    upper: None,
                }),
                3 => terms.push(FabricTerm {
                    operator: FabricOperator::SameMinor,
                    target,
                    upper: None,
                }),
                count if count > 3 => {
                    let mut upper_components = numeric.clone();
                    let last = upper_components
                        .last_mut()
                        .expect("wildcard always has at least one numeric component");
                    *last = increment_decimal(last)?;
                    let upper = FabricVersion::semantic_components(&upper_components);
                    terms.push(FabricTerm {
                        operator: FabricOperator::NextPatchRange,
                        target,
                        upper: Some(upper),
                    });
                }
                _ => return Err(format!("Fabric 通配版本条件“{raw_term}”无效")),
            }
            continue;
        }

        let target = FabricVersion::parse(version_text)
            .ok_or_else(|| format!("Fabric 版本“{version_text}”无法识别"))?;
        if !target.semantic {
            if matches!(
                operator,
                FabricOperator::Greater
                    | FabricOperator::Less
                    | FabricOperator::SameMinor
                    | FabricOperator::SameMajor
            ) {
                return Err(format!(
                    "非语义化 Fabric 版本“{version_text}”不支持该范围运算符"
                ));
            }
            let normalized = if operator == FabricOperator::Equal
                || operator == FabricOperator::GreaterEqual
                || operator == FabricOperator::LessEqual
            {
                FabricOperator::Equal
            } else {
                return Err(format!("Fabric 版本条件“{raw_term}”无法可靠判断"));
            };
            terms.push(FabricTerm {
                operator: normalized,
                target,
                upper: None,
            });
        } else {
            terms.push(FabricTerm {
                operator,
                target,
                upper: None,
            });
        }
    }
    Ok(terms)
}

fn increment_decimal(value: &str) -> std::result::Result<String, String> {
    let mut digits = value.as_bytes().to_vec();
    let mut carry = 1_u8;
    for digit in digits.iter_mut().rev() {
        let sum = digit.saturating_sub(b'0') + carry;
        *digit = b'0' + (sum % 10);
        carry = sum / 10;
        if carry == 0 {
            break;
        }
    }
    if carry > 0 {
        digits.insert(0, b'1');
    }
    String::from_utf8(digits).map_err(|_| "版本号递增失败".to_string())
}

fn evaluate_fabric_expression(expression: &str, actual_raw: &str) -> VersionEvaluation {
    let terms = match parse_fabric_terms(expression.trim()) {
        Ok(terms) => terms,
        Err(reason) => return VersionEvaluation::unknown(reason),
    };
    if terms.is_empty() {
        return VersionEvaluation::compatible();
    }
    let Some(actual) = FabricVersion::parse(actual_raw) else {
        return VersionEvaluation::unknown("实际版本格式无法识别");
    };
    let mut failures = Vec::new();
    for term in &terms {
        let result = evaluate_fabric_term(&actual, term);
        if result.outcome == VersionMatch::Compatible {
            continue;
        }
        if result.outcome == VersionMatch::Unknown {
            return result;
        }
        failures.push(result.outcome);
    }
    if failures.is_empty() {
        return VersionEvaluation::compatible();
    }
    if failures
        .iter()
        .all(|outcome| *outcome == VersionMatch::IncompatibleLow)
    {
        VersionEvaluation::incompatible(VersionMatch::IncompatibleLow)
    } else if failures
        .iter()
        .all(|outcome| *outcome == VersionMatch::IncompatibleHigh)
    {
        VersionEvaluation::incompatible(VersionMatch::IncompatibleHigh)
    } else {
        VersionEvaluation::incompatible(VersionMatch::Incompatible)
    }
}

fn evaluate_fabric_term(actual: &FabricVersion, term: &FabricTerm) -> VersionEvaluation {
    let target = &term.target;
    if !target.semantic {
        return if actual.semantic {
            VersionEvaluation::incompatible(VersionMatch::Incompatible)
        } else if actual.raw == target.raw {
            VersionEvaluation::compatible()
        } else {
            VersionEvaluation::incompatible(VersionMatch::Incompatible)
        };
    }
    if !actual.semantic {
        return VersionEvaluation::unknown("实际版本不是 Fabric 语义化版本");
    }
    let comparison = actual.compare_semantic(target);
    let matched = match term.operator {
        FabricOperator::GreaterEqual => comparison != Ordering::Less,
        FabricOperator::LessEqual => comparison != Ordering::Greater,
        FabricOperator::Greater => comparison == Ordering::Greater,
        FabricOperator::Less => comparison == Ordering::Less,
        FabricOperator::Equal => comparison == Ordering::Equal,
        FabricOperator::SameMinor => {
            comparison != Ordering::Less
                && FabricVersion::compare_numeric(actual.component(0), target.component(0))
                    == Ordering::Equal
                && FabricVersion::compare_numeric(actual.component(1), target.component(1))
                    == Ordering::Equal
        }
        FabricOperator::SameMajor => {
            comparison != Ordering::Less
                && FabricVersion::compare_numeric(actual.component(0), target.component(0))
                    == Ordering::Equal
        }
        FabricOperator::NextPatchRange => {
            let upper = term
                .upper
                .as_ref()
                .expect("next-patch range always has an upper bound");
            comparison != Ordering::Less && actual.compare_semantic(upper) == Ordering::Less
        }
    };
    if matched {
        return VersionEvaluation::compatible();
    }
    let outcome = match term.operator {
        FabricOperator::Equal => compare_direction(comparison),
        FabricOperator::GreaterEqual | FabricOperator::Greater => {
            if comparison != Ordering::Greater {
                VersionMatch::IncompatibleLow
            } else {
                VersionMatch::Incompatible
            }
        }
        FabricOperator::LessEqual | FabricOperator::Less => {
            if comparison != Ordering::Less {
                VersionMatch::IncompatibleHigh
            } else {
                VersionMatch::Incompatible
            }
        }
        FabricOperator::SameMinor | FabricOperator::SameMajor | FabricOperator::NextPatchRange => {
            if comparison == Ordering::Less {
                VersionMatch::IncompatibleLow
            } else {
                VersionMatch::IncompatibleHigh
            }
        }
    };
    VersionEvaluation::incompatible(outcome)
}

fn compare_direction(comparison: Ordering) -> VersionMatch {
    match comparison {
        Ordering::Less => VersionMatch::IncompatibleLow,
        Ordering::Greater => VersionMatch::IncompatibleHigh,
        Ordering::Equal => VersionMatch::Compatible,
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum MavenPart {
    Number(String),
    Qualifier { rank: u8, label: Option<String> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct MavenVersion {
    parts: Vec<MavenPart>,
}

impl MavenVersion {
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let raw = if let Some((base, build)) = raw.split_once('+') {
            if base.is_empty()
                || build.is_empty()
                || build.contains('+')
                || !build.chars().all(|character| {
                    character.is_ascii_alphanumeric() || matches!(character, '-' | '.')
                })
            {
                return None;
            }
            base
        } else {
            raw
        };
        if raw.is_empty()
            || raw.chars().any(|character| {
                character.is_whitespace() || matches!(character, '[' | ']' | '(' | ')' | ',')
            })
            || looks_like_maven_timestamp_snapshot(raw)
        {
            return None;
        }
        let mut parts = Vec::new();
        let characters = raw.chars().collect::<Vec<_>>();
        let mut index = 0;
        while index < characters.len() {
            let character = characters[index];
            if matches!(character, '.' | '-' | '_' | '+') {
                index += 1;
                continue;
            }
            if character.is_ascii_digit() {
                let start = index;
                while index < characters.len() && characters[index].is_ascii_digit() {
                    index += 1;
                }
                let digits = characters[start..index].iter().collect::<String>();
                let trimmed = digits.trim_start_matches('0');
                parts.push(MavenPart::Number(if trimmed.is_empty() {
                    "0".to_string()
                } else {
                    trimmed.to_string()
                }));
            } else if character.is_ascii_alphabetic() {
                let start = index;
                while index < characters.len() && characters[index].is_ascii_alphabetic() {
                    index += 1;
                }
                let token = characters[start..index]
                    .iter()
                    .collect::<String>()
                    .to_ascii_lowercase();
                let (rank, label) = maven_qualifier(token);
                while parts.len() > 1
                    && matches!(parts.last(), Some(MavenPart::Number(value)) if value == "0")
                {
                    parts.pop();
                }
                parts.push(MavenPart::Qualifier { rank, label });
            } else {
                return None;
            }
        }
        while parts.len() > 1
            && matches!(parts.last(), Some(MavenPart::Number(value)) if value == "0")
        {
            parts.pop();
        }
        if parts.is_empty() {
            return None;
        }
        Some(Self { parts })
    }

    fn compare(&self, other: &Self) -> Ordering {
        let missing = MavenPart::Qualifier {
            rank: 5,
            label: None,
        };
        let count = self.parts.len().max(other.parts.len());
        for index in 0..count {
            let left = self.parts.get(index).unwrap_or(&missing);
            let right = other.parts.get(index).unwrap_or(&missing);
            let ordering = compare_maven_parts(left, right);
            if ordering != Ordering::Equal {
                return ordering;
            }
        }
        Ordering::Equal
    }
}

fn looks_like_maven_timestamp_snapshot(raw: &str) -> bool {
    if !raw.is_ascii() {
        return false;
    }
    let Some((prefix, build_number)) = raw.rsplit_once('-') else {
        return false;
    };
    if build_number.is_empty()
        || !build_number
            .chars()
            .all(|character| character.is_ascii_digit())
    {
        return false;
    }
    let Some((date_and_version, time)) = prefix.rsplit_once('.') else {
        return false;
    };
    if time.len() != 6 || !time.chars().all(|character| character.is_ascii_digit()) {
        return false;
    }
    if date_and_version.len() <= 9 {
        return false;
    }
    let split_at = date_and_version.len() - 8;
    let separator = date_and_version.as_bytes()[split_at - 1];
    matches!(separator, b'-' | b'.')
        && !date_and_version[..split_at - 1].is_empty()
        && date_and_version[split_at..]
            .chars()
            .all(|character| character.is_ascii_digit())
}

fn maven_qualifier(token: String) -> (u8, Option<String>) {
    let normalized = match token.as_str() {
        "a" => "alpha",
        "b" => "beta",
        "m" => "milestone",
        "cr" => "rc",
        "ga" | "final" | "release" => "",
        other => other,
    };
    let rank = match normalized {
        "alpha" => 0,
        "beta" => 1,
        "milestone" => 2,
        "rc" => 3,
        "snapshot" => 4,
        "" => 5,
        "sp" => 6,
        _ => 7,
    };
    (rank, (rank == 7).then(|| normalized.to_string()))
}

fn compare_maven_parts(left: &MavenPart, right: &MavenPart) -> Ordering {
    match (left, right) {
        (MavenPart::Number(left), MavenPart::Number(right)) => {
            FabricVersion::compare_numeric(left, right)
        }
        (MavenPart::Number(_), MavenPart::Qualifier { .. }) => Ordering::Greater,
        (MavenPart::Qualifier { .. }, MavenPart::Number(_)) => Ordering::Less,
        (
            MavenPart::Qualifier {
                rank: left_rank,
                label: left_label,
            },
            MavenPart::Qualifier {
                rank: right_rank,
                label: right_label,
            },
        ) => left_rank
            .cmp(right_rank)
            .then_with(|| match (left_label, right_label) {
                (Some(left), Some(right)) => left.cmp(right),
                _ => Ordering::Equal,
            }),
    }
}

#[derive(Clone, Debug)]
struct MavenInterval {
    lower: Option<(MavenVersion, bool)>,
    upper: Option<(MavenVersion, bool)>,
    exact: bool,
}

fn parse_maven_intervals(raw: &str) -> std::result::Result<Vec<MavenInterval>, String> {
    let raw = raw.trim();
    if raw.is_empty() || raw == "*" {
        return Ok(Vec::new());
    }
    if !raw.starts_with('[') && !raw.starts_with('(') {
        if raw.contains('[')
            || raw.contains(']')
            || raw.contains('(')
            || raw.contains(')')
            || raw.contains(',')
            || raw.starts_with('>')
            || raw.starts_with('<')
            || raw.starts_with('~')
            || raw.starts_with('^')
        {
            return Err(format!("Maven 版本范围“{raw}”格式无法识别"));
        }
        MavenVersion::parse(raw).ok_or_else(|| format!("Maven 推荐版本“{raw}”格式无法识别"))?;
        // A bare Maven version is a soft requirement. Forge's
        // VersionRange::containsVersion accepts every version for it.
        return Ok(Vec::new());
    }

    let characters = raw.chars().collect::<Vec<_>>();
    let mut intervals = Vec::new();
    let mut index = 0;
    while index < characters.len() {
        while index < characters.len() && characters[index].is_whitespace() {
            index += 1;
        }
        if index >= characters.len() {
            break;
        }
        let opening = characters[index];
        if !matches!(opening, '[' | '(') {
            return Err(format!("Maven 版本范围“{raw}”缺少区间起始符"));
        }
        let start = index;
        index += 1;
        while index < characters.len() && !matches!(characters[index], ']' | ')') {
            if matches!(characters[index], '[' | '(') {
                return Err(format!("Maven 版本范围“{raw}”存在嵌套区间"));
            }
            index += 1;
        }
        if index >= characters.len() {
            return Err(format!("Maven 版本范围“{raw}”缺少区间结束符"));
        }
        let closing = characters[index];
        let content = characters[start + 1..index].iter().collect::<String>();
        index += 1;
        let lower_inclusive = opening == '[';
        let upper_inclusive = closing == ']';
        if content.contains(',') {
            let mut pieces = content.split(',');
            let lower_raw = pieces.next().unwrap_or_default().trim();
            let upper_raw = pieces.next().unwrap_or_default().trim();
            if pieces.next().is_some() {
                return Err(format!("Maven 版本范围“{raw}”的区间格式无效"));
            }
            let lower = if lower_raw.is_empty() {
                None
            } else {
                Some(
                    MavenVersion::parse(lower_raw)
                        .map(|version| (version, lower_inclusive))
                        .ok_or_else(|| format!("Maven 下限版本“{lower_raw}”格式无法识别"))?,
                )
            };
            let upper = if upper_raw.is_empty() {
                None
            } else {
                Some(
                    MavenVersion::parse(upper_raw)
                        .map(|version| (version, upper_inclusive))
                        .ok_or_else(|| format!("Maven 上限版本“{upper_raw}”格式无法识别"))?,
                )
            };
            if lower.is_none() && upper.is_none() {
                return Err(format!("Maven 版本范围“{raw}”的区间没有边界"));
            }
            intervals.push(MavenInterval {
                lower,
                upper,
                exact: false,
            });
        } else {
            let version_raw = content.trim();
            if version_raw.is_empty() || opening != '[' || closing != ']' {
                return Err(format!("Maven 精确版本区间“{raw}”必须写作 [version]"));
            }
            let version = MavenVersion::parse(version_raw)
                .ok_or_else(|| format!("Maven 精确版本“{version_raw}”格式无法识别"))?;
            intervals.push(MavenInterval {
                lower: Some((version.clone(), true)),
                upper: Some((version, true)),
                exact: true,
            });
        }
        while index < characters.len() && characters[index].is_whitespace() {
            index += 1;
        }
        if index >= characters.len() {
            break;
        }
        if characters[index] != ',' {
            return Err(format!("Maven 版本范围“{raw}”的多区间分隔符无效"));
        }
        index += 1;
        while index < characters.len() && characters[index].is_whitespace() {
            index += 1;
        }
        if index >= characters.len() {
            return Err(format!("Maven 版本范围“{raw}”以多余逗号结尾"));
        }
    }
    if intervals.is_empty() {
        return Err(format!("Maven 版本范围“{raw}”为空"));
    }
    Ok(intervals)
}

fn evaluate_maven_expression(expression: &str, actual_raw: &str) -> VersionEvaluation {
    let intervals = match parse_maven_intervals(expression.trim()) {
        Ok(intervals) => intervals,
        Err(reason) => return VersionEvaluation::unknown(reason),
    };
    if intervals.is_empty() {
        return VersionEvaluation::compatible();
    }
    let Some(actual) = MavenVersion::parse(actual_raw) else {
        return VersionEvaluation::unknown("实际版本不符合 Maven 版本格式");
    };
    let mut failures = Vec::new();
    for interval in &intervals {
        if let Some((lower, inclusive)) = &interval.lower {
            let comparison = actual.compare(lower);
            let satisfied = if *inclusive {
                comparison != Ordering::Less
            } else {
                comparison == Ordering::Greater
            };
            if !satisfied {
                failures.push(if interval.exact {
                    compare_direction(comparison)
                } else {
                    VersionMatch::IncompatibleLow
                });
                continue;
            }
        }
        if let Some((upper, inclusive)) = &interval.upper {
            let comparison = actual.compare(upper);
            let satisfied = if *inclusive {
                comparison != Ordering::Greater
            } else {
                comparison == Ordering::Less
            };
            if !satisfied {
                failures.push(if interval.exact {
                    compare_direction(comparison)
                } else {
                    VersionMatch::IncompatibleHigh
                });
                continue;
            }
        }
        return VersionEvaluation::compatible();
    }
    if failures
        .iter()
        .all(|outcome| *outcome == VersionMatch::IncompatibleLow)
    {
        VersionEvaluation::incompatible(VersionMatch::IncompatibleLow)
    } else if failures
        .iter()
        .all(|outcome| *outcome == VersionMatch::IncompatibleHigh)
    {
        VersionEvaluation::incompatible(VersionMatch::IncompatibleHigh)
    } else {
        VersionEvaluation::incompatible(VersionMatch::Incompatible)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_jarjar_requires_an_explicit_empty_group_and_exact_file_version() {
        let entry: JarJarEntry = serde_json::from_value(serde_json::json!({
            "identifier":{"group":"","artifact":"org.lwjgl.vma"},
            "version":{"range":"[4d205a13a4184ca328db634092fdc194]","artifactVersion":"4d205a13a4184ca328db634092fdc194"},
            "path":"META-INF/jarjar/lwjgl-vma-3.3.4-merged.jar"
        })).unwrap();
        assert!(is_local_jarjar_dependency(&entry));
        let mut bad = entry.clone();
        bad.identifier.group = None;
        assert!(!is_local_jarjar_dependency(&bad));
        let mut bad = entry.clone();
        bad.identifier.artifact.clear();
        assert!(!is_local_jarjar_dependency(&bad));
        let mut bad = entry.clone();
        bad.path = Some("META-INF/jarjar/../foo.jar".into());
        assert!(!is_local_jarjar_dependency(&bad));
        let mut bad = entry;
        bad.version.as_mut().unwrap().range = Some("[0,)".into());
        assert!(!is_local_jarjar_dependency(&bad));
    }

    fn fabric(raw: &str, actual: &str) -> VersionMatch {
        evaluate_version_constraint(
            &VersionConstraint::from_raw(VersionRangeScheme::Fabric, raw),
            actual,
        )
        .outcome
    }

    fn maven(raw: &str, actual: &str) -> VersionMatch {
        evaluate_version_constraint(
            &VersionConstraint::from_raw(VersionRangeScheme::Maven, raw),
            actual,
        )
        .outcome
    }

    #[test]
    fn fabric_ranges_follow_loader_predicates() {
        assert_eq!(fabric(">=26.1 <26.2", "26.1.2"), VersionMatch::Compatible);
        assert_eq!(
            fabric(">=26.1 <26.2", "26.2.0"),
            VersionMatch::IncompatibleHigh
        );
        assert_eq!(fabric("^1.20", "1.21.0-beta.1"), VersionMatch::Compatible);
        assert_eq!(fabric("^1.20", "27.0"), VersionMatch::IncompatibleHigh);
        assert_eq!(fabric("~1.20.1", "1.20.9"), VersionMatch::Compatible);
        assert_eq!(fabric("~1.20.1", "1.21.0"), VersionMatch::IncompatibleHigh);
        assert_eq!(fabric("1.20.x", "1.20.4"), VersionMatch::Compatible);
        assert_eq!(fabric("1.20.1.x", "1.20.1.5"), VersionMatch::Compatible);
        assert_eq!(fabric("1.20.1.x", "1.20.2"), VersionMatch::IncompatibleHigh);
        assert_eq!(fabric("1.20.1", "1.20.1+build.7"), VersionMatch::Compatible);
        assert_eq!(
            fabric("1.20.1+build.1", "1.20.1+build.9"),
            VersionMatch::Compatible
        );
        assert_eq!(fabric(">=1.0", "0.9"), VersionMatch::IncompatibleLow);
        assert_eq!(
            fabric("1.0.0-rc.1", "1.0.0-rc.2"),
            VersionMatch::IncompatibleHigh
        );
        assert_eq!(
            fabric("1.0.0-alpha", "1.0.0-beta"),
            VersionMatch::IncompatibleHigh
        );
        assert_eq!(
            fabric("1.0.0", "1.0.0-alpha"),
            VersionMatch::IncompatibleLow
        );
        assert_eq!(fabric("*", "anything"), VersionMatch::Compatible);
        assert_eq!(fabric("", "anything"), VersionMatch::Compatible);
    }

    #[test]
    fn fabric_arrays_are_or_and_unsupported_syntax_is_unknown() {
        let constraint = VersionConstraint::new(
            VersionRangeScheme::Fabric,
            vec![">=1.0 <1.5".to_string(), ">=2.0".to_string()],
        );
        assert_eq!(
            evaluate_version_constraint(&constraint, "1.4").outcome,
            VersionMatch::Compatible
        );
        assert_eq!(
            evaluate_version_constraint(&constraint, "2.1").outcome,
            VersionMatch::Compatible
        );
        assert_eq!(
            evaluate_version_constraint(&constraint, "1.8").outcome,
            VersionMatch::Incompatible
        );
        assert_eq!(fabric(">=1.0 || <2.0", "1.5"), VersionMatch::Unknown);
        assert_eq!(fabric(">23w31a", "23w32a"), VersionMatch::Unknown);
        assert_eq!(fabric(">=23w31a", "23w31a"), VersionMatch::Compatible);
        assert_eq!(fabric(">=23w31a", "23w32a"), VersionMatch::Incompatible);
    }

    #[test]
    fn maven_ranges_handle_bounds_exact_and_unions() {
        assert_eq!(maven("[1.0,2.0)", "1.0"), VersionMatch::Compatible);
        assert_eq!(maven("[1.0,2.0)", "2.0"), VersionMatch::IncompatibleHigh);
        assert_eq!(maven("[1.0,2.0)", "0.9"), VersionMatch::IncompatibleLow);
        assert_eq!(maven("(1.0,2.0]", "1.0"), VersionMatch::IncompatibleLow);
        assert_eq!(maven("(1.0,2.0]", "2.0"), VersionMatch::Compatible);
        assert_eq!(maven("[1.0,)", "3.0"), VersionMatch::Compatible);
        assert_eq!(maven("(,2.0]", "1.5"), VersionMatch::Compatible);
        assert_eq!(maven("[1.0]", "1.0.0"), VersionMatch::Compatible);
        assert_eq!(maven("[1.0]", "1.0.1"), VersionMatch::IncompatibleHigh);
        assert_eq!(maven("(,1.0],[1.2,)", "1.1"), VersionMatch::Incompatible);
        assert_eq!(maven("(,1.0],[1.2,)", "1.3"), VersionMatch::Compatible);
        assert_eq!(maven("[1.0,2.0),[3.0,)", "3.1"), VersionMatch::Compatible);
        assert_eq!(maven("1.0", "9.9"), VersionMatch::Compatible);
        assert_eq!(maven("", "9.9"), VersionMatch::Compatible);
        assert_eq!(maven("*", "9.9"), VersionMatch::Compatible);
    }

    #[test]
    fn maven_versions_use_qualifier_ordering() {
        assert_eq!(
            maven("[1.0,2.0)", "1.0-alpha"),
            VersionMatch::IncompatibleLow
        );
        assert_eq!(maven("[1.0-beta,1.0)", "1.0-rc1"), VersionMatch::Compatible);
        assert_eq!(maven("[1.0-rc,)", "1.0"), VersionMatch::Compatible);
        assert_eq!(maven("[1.0,)", "1.0-rc1"), VersionMatch::IncompatibleLow);
        assert_eq!(maven("[1.0,)", "1.0-sp1"), VersionMatch::Compatible);
        assert_eq!(
            compare_versions(VersionRangeScheme::Maven, "1.0-rc1", "1.0"),
            Some(Ordering::Less)
        );
        assert_eq!(
            compare_versions(VersionRangeScheme::Maven, "1.0", "1.0.0"),
            Some(Ordering::Equal)
        );
        assert_eq!(
            compare_versions(VersionRangeScheme::Maven, "1.0-alpha", "1.0-beta"),
            Some(Ordering::Less)
        );
        assert_eq!(maven("[1.0]", "1.0.0+mc1.21.1"), VersionMatch::Compatible);
        assert_eq!(
            compare_versions(VersionRangeScheme::Maven, "1.0.0+build.1", "1.0.0+build.9"),
            Some(Ordering::Equal)
        );
    }

    #[test]
    fn malformed_and_unknown_ranges_never_become_conflicts() {
        for raw in ["[1.0,2.0", "(1.0)", "[1.0,2.0,3.0]", ">=1.0", "~1.0"] {
            assert_eq!(
                maven(raw, "1.5"),
                VersionMatch::Unknown,
                "range {raw} must be unknown under Maven semantics"
            );
        }
        assert!(looks_like_maven_timestamp_snapshot(
            "1.20-20240101.123456-1"
        ));
        assert!(MavenVersion::parse("1.20-20240101.123456-1").is_none());
        assert_eq!(
            maven("[1.20,)", "1.20-20240101.123456-1"),
            VersionMatch::Unknown
        );
        assert_eq!(fabric("1.x.2", "1.1.2"), VersionMatch::Unknown);
    }
}
