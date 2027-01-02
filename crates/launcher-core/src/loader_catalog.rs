//! Loader version catalog and compatibility lookup.

use crate::http;
use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::io::Read;
use std::time::Duration;

pub use crate::LoaderKind;

pub const FABRIC_LOADER_VERSIONS_URL: &str = "https://meta.fabricmc.net/v2/versions/loader";
pub const QUILT_LOADER_VERSIONS_URL: &str = "https://meta.quiltmc.org/v3/versions/loader";
pub const NEOFORGE_MAVEN_METADATA_URL: &str =
    "https://maven.neoforged.net/releases/net/neoforged/neoforge/maven-metadata.xml";
pub const FORGE_MAVEN_METADATA_URL: &str =
    "https://maven.minecraftforge.net/net/minecraftforge/forge/maven-metadata.xml";
pub const FORGE_PROMOTIONS_URL: &str =
    "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json";

const CATALOG_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_CATALOG_RESPONSE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_VERSION_COMPONENT_BYTES: usize = 64;

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoaderVersion {
    pub version: String,
    pub stable: bool,
    pub game_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub released_at: Option<String>,
    #[serde(default)]
    pub recommended: bool,
}

impl LoaderVersion {
    pub fn is_stable(&self) -> bool {
        self.stable
    }
}

/// Fetch compatible loader versions using the standard launcher HTTP policy.
///
/// Vanilla has no loader versions and returns an empty list without network
/// access.
pub fn fetch_loader_versions(kind: LoaderKind, game_version: &str) -> Result<Vec<LoaderVersion>> {
    validate_game_version(game_version)?;
    if kind == LoaderKind::Vanilla {
        return Ok(Vec::new());
    }
    let client =
        http::client_with_timeout(CATALOG_TIMEOUT).context("create loader catalog HTTP client")?;
    fetch_loader_versions_with_client(&client, kind, game_version)
}

/// Fetch compatible loader versions with a caller-provided blocking client.
pub fn fetch_loader_versions_with_client(
    client: &Client,
    kind: LoaderKind,
    game_version: &str,
) -> Result<Vec<LoaderVersion>> {
    validate_game_version(game_version)?;
    match kind {
        LoaderKind::Vanilla => Ok(Vec::new()),
        LoaderKind::Fabric => {
            let url = format!("{FABRIC_LOADER_VERSIONS_URL}/{game_version}");
            let body = fetch_text(client, &url)?;
            parse_fabric_versions(&body, game_version)
        }
        LoaderKind::Quilt => {
            let url = format!("{QUILT_LOADER_VERSIONS_URL}/{game_version}");
            let body = fetch_text(client, &url)?;
            parse_quilt_versions(&body, game_version)
        }
        LoaderKind::NeoForge => {
            let mut errors = Vec::new();
            let mut empty = false;
            for source in crate::game_sources::sources(NEOFORGE_MAVEN_METADATA_URL) {
                match fetch_text(client, source.url())
                    .and_then(|body| parse_neoforge_metadata(&body, game_version))
                {
                    Ok(versions) if !versions.is_empty() => return Ok(versions),
                    Ok(_) => empty = true,
                    Err(error) => errors.push(format!("{error:#}")),
                }
            }
            if empty {
                return Ok(Vec::new());
            }
            anyhow::bail!(
                "无法读取 NeoForge 版本列表，请在下载设置检查来源后重试。{}",
                errors.join("；")
            )
        }
        LoaderKind::Forge => fetch_forge_versions(client, game_version),
    }
}

/// Parse the Fabric meta loader response.
pub fn parse_fabric_versions(json: &str, game_version: &str) -> Result<Vec<LoaderVersion>> {
    parse_profile_loader_versions(json, game_version, LoaderKind::Fabric)
}

/// Parse the Quilt meta loader response.
pub fn parse_quilt_versions(json: &str, game_version: &str) -> Result<Vec<LoaderVersion>> {
    parse_profile_loader_versions(json, game_version, LoaderKind::Quilt)
}

/// Parse NeoForge Maven metadata and retain versions whose prefix maps to the
/// supplied Minecraft release.
pub fn parse_neoforge_metadata(xml: &str, game_version: &str) -> Result<Vec<LoaderVersion>> {
    validate_game_version(game_version)?;
    ensure_maven_metadata(xml)?;
    let prefix = neoforge_version_prefix(game_version)?;
    let mut versions = Vec::new();
    for value in extract_xml_versions(xml) {
        let Some(loader_version) = value.strip_prefix(&prefix) else {
            continue;
        };
        if !has_numeric_build(loader_version) || loader_version.contains('+') {
            continue;
        }
        validate_loader_version(&value)
            .with_context(|| format!("invalid NeoForge version in metadata: {value}"))?;
        let stable = is_stable_loader_version(&value);
        let channel = release_channel(&value).map(str::to_string);
        versions.push(LoaderVersion {
            version: value,
            stable,
            game_version: game_version.to_string(),
            channel,
            released_at: None,
            recommended: false,
        });
    }
    Ok(normalize_versions(versions))
}

/// Parse Forge Maven metadata, retaining only `{minecraft}-{loader}` versions.
pub fn parse_forge_metadata(xml: &str, game_version: &str) -> Result<Vec<LoaderVersion>> {
    validate_game_version(game_version)?;
    ensure_maven_metadata(xml)?;
    let prefix = format!("{game_version}-");
    let mut versions = Vec::new();
    for value in extract_xml_versions(xml) {
        let Some(loader_version) = value.strip_prefix(&prefix) else {
            continue;
        };
        if loader_version.is_empty() {
            continue;
        }
        validate_loader_version(loader_version)
            .with_context(|| format!("invalid Forge version in metadata: {value}"))?;
        versions.push(LoaderVersion {
            version: loader_version.to_string(),
            stable: is_stable_loader_version(loader_version),
            game_version: game_version.to_string(),
            channel: release_channel(loader_version).map(str::to_string),
            released_at: None,
            recommended: false,
        });
    }
    Ok(normalize_versions(versions))
}

/// Parse Forge's `promotions_slim.json` document for the requested game
/// version. Both `latest` and `recommended` promotions are stable.
pub fn parse_forge_promotions(json: &str, game_version: &str) -> Result<Vec<LoaderVersion>> {
    validate_game_version(game_version)?;
    let promotions: ForgePromotions =
        serde_json::from_str(json).context("parse Forge promotions JSON")?;
    let prefix = format!("{game_version}-");
    let mut versions = Vec::new();
    for (key, value) in promotions.promos {
        let Some(channel) = key.strip_prefix(&prefix) else {
            continue;
        };
        if !matches!(channel, "latest" | "recommended") {
            continue;
        }
        validate_loader_version(&value)
            .with_context(|| format!("invalid Forge version in promotion {key}"))?;
        versions.push(LoaderVersion {
            version: value,
            stable: true,
            game_version: game_version.to_string(),
            channel: Some(channel.to_string()),
            released_at: None,
            recommended: channel == "recommended",
        });
    }
    Ok(normalize_versions(versions))
}

/// Merge Maven and promotion-derived Forge entries, retaining recommendation
/// and stability information from either source.
pub fn merge_forge_versions(
    versions: Vec<LoaderVersion>,
    promotions: Vec<LoaderVersion>,
) -> Vec<LoaderVersion> {
    normalize_versions(versions.into_iter().chain(promotions).collect())
}

/// Return the preferred loader version. Forge prefers a version marked
/// `recommended`; every other loader returns its newest stable entry.
pub fn recommended(kind: LoaderKind, versions: &[LoaderVersion]) -> Option<&LoaderVersion> {
    match kind {
        LoaderKind::Vanilla => None,
        LoaderKind::Forge => versions
            .iter()
            .filter(|version| version.stable && version.recommended)
            .max_by(|left, right| compare_loader_versions(&left.version, &right.version))
            .or_else(|| newest_stable(versions)),
        LoaderKind::Fabric | LoaderKind::NeoForge | LoaderKind::Quilt => newest_stable(versions),
    }
}

pub fn recommended_loader_version(
    kind: LoaderKind,
    versions: &[LoaderVersion],
) -> Option<&LoaderVersion> {
    recommended(kind, versions)
}

/// Map a Minecraft release to the NeoForge version prefix.
///
/// Legacy releases drop the leading 1. Year-based releases retain all
/// components and use a zero patch for the initial release of each drop.
pub fn neoforge_version_prefix(game_version: &str) -> Result<String> {
    validate_game_version(game_version)?;
    let components: Vec<&str> = game_version.split('.').collect();
    let number = |s: &str| s.parse::<u16>().is_ok_and(|value| value.to_string() == s);
    if components.iter().all(|s| number(s)) {
        match components.as_slice() {
            ["1", minor, patch] => return Ok(format!("{minor}.{patch}.")),
            ["1", "21"] => return Ok("21.0.".into()),
            [year, drop, ..]
                if year.len() == 2 && *year >= "26" && *drop != "0" && components.len() <= 3 =>
            {
                let patch = components.get(2).copied().unwrap_or("0");
                return Ok(format!("{year}.{drop}.{patch}."));
            }
            _ => {}
        }
    }
    bail!("NeoForge 暂不支持识别 Minecraft {game_version}，请尝试正式版或其他加载器")
}

pub fn is_neoforge_version_compatible(game_version: &str, loader_version: &str) -> bool {
    let Ok(prefix) = neoforge_version_prefix(game_version) else {
        return false;
    };
    validate_loader_version(loader_version).is_ok()
        && !loader_version.contains('+')
        && loader_version
            .strip_prefix(&prefix)
            .is_some_and(has_numeric_build)
}

/// Classify loader builds with alpha, beta, pre-release, RC, snapshot, or dev
/// suffixes as unstable.
pub fn is_stable_loader_version(version: &str) -> bool {
    release_channel(version).is_none()
}

/// Natural, numeric-aware ascending comparison for loader version strings.
pub fn compare_loader_versions(left: &str, right: &str) -> Ordering {
    let left_parts = version_parts(left);
    let right_parts = version_parts(right);
    for (left_part, right_part) in left_parts.iter().zip(&right_parts) {
        let ordering = compare_version_part(left_part, right_part);
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    match left_parts.len().cmp(&right_parts.len()) {
        Ordering::Equal => Ordering::Equal,
        Ordering::Less => {
            if is_prerelease_part(right_parts.get(left_parts.len())) {
                Ordering::Greater
            } else {
                Ordering::Less
            }
        }
        Ordering::Greater => {
            if is_prerelease_part(left_parts.get(right_parts.len())) {
                Ordering::Less
            } else {
                Ordering::Greater
            }
        }
    }
}

/// Sort loader versions newest first with numeric-aware comparison.
pub fn sort_loader_versions(versions: &mut [LoaderVersion]) {
    versions.sort_by(|left, right| {
        compare_loader_versions(&right.version, &left.version)
            .then_with(|| left.version.cmp(&right.version))
    });
}

pub fn validate_game_version(game_version: &str) -> Result<()> {
    validate_version_component(game_version, "Minecraft version")
}

pub fn validate_loader_version(loader_version: &str) -> Result<()> {
    validate_version_component(loader_version, "loader version")
}

fn parse_profile_loader_versions(
    json: &str,
    game_version: &str,
    kind: LoaderKind,
) -> Result<Vec<LoaderVersion>> {
    let source = match kind {
        LoaderKind::Fabric => "Fabric",
        LoaderKind::Quilt => "Quilt",
        _ => anyhow::bail!("unsupported profile loader"),
    };
    validate_game_version(game_version)?;
    let entries: Vec<ProfileLoaderEntry> = serde_json::from_str(json)
        .with_context(|| format!("parse {source} loader versions JSON"))?;
    let mut versions = Vec::with_capacity(entries.len());
    for (index, entry) in entries.into_iter().enumerate() {
        validate_loader_version(&entry.loader.version).with_context(|| {
            format!(
                "invalid {source} loader version at index {index}: {}",
                entry.loader.version
            )
        })?;
        // Quilt v3 omits "stable". Only infer a release for an unqualified
        // major.minor.patch number. Preserve explicit metadata, including false.
        let stable =
            entry.loader.stable.unwrap_or_else(|| {
                kind == LoaderKind::Quilt
                    && entry.loader.version.split('.').count() == 3
                    && entry.loader.version.split('.').all(|part| {
                        !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit())
                    })
            });
        versions.push(LoaderVersion {
            version: entry.loader.version,
            stable,
            game_version: game_version.to_string(),
            channel: None,
            released_at: None,
            recommended: false,
        });
    }
    Ok(normalize_versions(versions))
}

fn fetch_forge_versions(client: &Client, game_version: &str) -> Result<Vec<LoaderVersion>> {
    let metadata = fetch_text(client, FORGE_MAVEN_METADATA_URL);
    let promotions = fetch_text(client, FORGE_PROMOTIONS_URL);
    match (metadata, promotions) {
        (Ok(metadata), Ok(promotions)) => {
            let versions = parse_forge_metadata(&metadata, game_version)?;
            let promotions = parse_forge_promotions(&promotions, game_version)?;
            Ok(merge_forge_versions(versions, promotions))
        }
        (Ok(metadata), Err(_)) => parse_forge_metadata(&metadata, game_version),
        (Err(_), Ok(promotions)) => parse_forge_promotions(&promotions, game_version),
        (Err(metadata_error), Err(promotions_error)) => Err(metadata_error.context(format!(
            "Forge promotions request also failed: {promotions_error:#}"
        ))),
    }
}

fn fetch_text(client: &Client, url: &str) -> Result<String> {
    let response = client
        .get(url)
        .send()
        .with_context(|| format!("GET {url}"))?
        .error_for_status()
        .with_context(|| format!("HTTP error for {url}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_CATALOG_RESPONSE_BYTES)
    {
        bail!("loader catalog response from {url} is too large");
    }
    let mut body = String::new();
    response
        .take(MAX_CATALOG_RESPONSE_BYTES + 1)
        .read_to_string(&mut body)
        .with_context(|| format!("read loader catalog response from {url}"))?;
    if body.len() as u64 > MAX_CATALOG_RESPONSE_BYTES {
        bail!("loader catalog response from {url} is too large");
    }
    Ok(body)
}

fn ensure_maven_metadata(xml: &str) -> Result<()> {
    if !xml.contains("<versions") {
        bail!("loader Maven metadata has no <versions> element");
    }
    Ok(())
}

fn extract_xml_versions(xml: &str) -> Vec<String> {
    let mut values = Vec::new();
    let mut remainder = xml;
    while let Some(start) = remainder.find("<version>") {
        remainder = &remainder[start + "<version>".len()..];
        let Some(end) = remainder.find("</version>") else {
            break;
        };
        let value = remainder[..end].trim();
        if !value.is_empty() {
            values.push(value.to_string());
        }
        remainder = &remainder[end + "</version>".len()..];
    }
    values
}

fn normalize_versions(versions: Vec<LoaderVersion>) -> Vec<LoaderVersion> {
    let mut merged: BTreeMap<String, LoaderVersion> = BTreeMap::new();
    for version in versions {
        match merged.entry(version.version.clone()) {
            std::collections::btree_map::Entry::Occupied(mut entry) => {
                let existing = entry.get_mut();
                existing.stable |= version.stable;
                existing.recommended |= version.recommended;
                existing.channel = preferred_channel(existing.channel.take(), version.channel);
                if existing.released_at.is_none() {
                    existing.released_at = version.released_at;
                }
            }
            std::collections::btree_map::Entry::Vacant(entry) => {
                entry.insert(version);
            }
        }
    }
    let mut versions: Vec<_> = merged.into_values().collect();
    sort_loader_versions(&mut versions);
    versions
}

fn preferred_channel(existing: Option<String>, incoming: Option<String>) -> Option<String> {
    match (existing, incoming) {
        (Some(existing), Some(incoming))
            if incoming == "recommended" || existing != "recommended" && incoming == "latest" =>
        {
            Some(incoming)
        }
        (Some(existing), Some(_)) => Some(existing),
        (Some(channel), None) | (None, Some(channel)) => Some(channel),
        (None, None) => None,
    }
}

fn newest_stable(versions: &[LoaderVersion]) -> Option<&LoaderVersion> {
    versions
        .iter()
        .filter(|version| version.stable)
        .max_by(|left, right| compare_loader_versions(&left.version, &right.version))
}

fn release_channel(version: &str) -> Option<&'static str> {
    for segment in version.split(['-', '+']).skip(1) {
        for token in segment.split('.') {
            let token = token.to_ascii_lowercase();
            for (prefix, channel) in [
                ("alpha", "alpha"),
                ("beta", "beta"),
                ("preview", "preview"),
                ("pre", "pre"),
                ("rc", "rc"),
                ("snapshot", "snapshot"),
                ("dev", "dev"),
                ("experimental", "experimental"),
            ] {
                if token.starts_with(prefix) {
                    return Some(channel);
                }
            }
        }
    }
    None
}

fn has_numeric_build(version: &str) -> bool {
    let core = version.split(['-', '+']).next().unwrap_or_default();
    !core.is_empty()
        && core
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn validate_version_component(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > MAX_VERSION_COMPONENT_BYTES
        || value == "."
        || value == ".."
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
    {
        bail!("invalid {label}: {value}");
    }
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
enum VersionPart {
    Number(String),
    Text(String),
}

fn version_parts(version: &str) -> Vec<VersionPart> {
    let bytes = version.as_bytes();
    let mut parts = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        let digits = bytes[index].is_ascii_digit();
        let start = index;
        while index < bytes.len() && bytes[index].is_ascii_digit() == digits {
            index += 1;
        }
        let value = &version[start..index];
        if digits {
            let trimmed = value.trim_start_matches('0');
            parts.push(VersionPart::Number(if trimmed.is_empty() {
                "0".to_string()
            } else {
                trimmed.to_string()
            }));
        } else {
            parts.push(VersionPart::Text(value.to_ascii_lowercase()));
        }
    }
    parts
}

fn compare_version_part(left: &VersionPart, right: &VersionPart) -> Ordering {
    match (left, right) {
        (VersionPart::Number(left), VersionPart::Number(right)) => {
            left.len().cmp(&right.len()).then_with(|| left.cmp(right))
        }
        (VersionPart::Text(left), VersionPart::Text(right)) => left.cmp(right),
        (VersionPart::Number(_), VersionPart::Text(_)) => Ordering::Greater,
        (VersionPart::Text(_), VersionPart::Number(_)) => Ordering::Less,
    }
}

fn is_prerelease_part(part: Option<&VersionPart>) -> bool {
    matches!(
        part,
        Some(VersionPart::Text(value)) if value.starts_with('-') || value.starts_with('+')
    )
}

#[derive(Debug, Deserialize)]
struct ProfileLoaderEntry {
    loader: ProfileLoaderInfo,
}

#[derive(Debug, Deserialize)]
struct ProfileLoaderInfo {
    version: String,
    stable: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct ForgePromotions {
    #[serde(default)]
    promos: BTreeMap<String, String>,
}

#[cfg(test)]
mod tests {
    use super::{
        LoaderVersion, compare_loader_versions, is_neoforge_version_compatible,
        is_stable_loader_version, merge_forge_versions, neoforge_version_prefix,
        parse_fabric_versions, parse_forge_metadata, parse_forge_promotions,
        parse_neoforge_metadata, parse_quilt_versions, recommended, sort_loader_versions,
        validate_game_version,
    };
    use crate::LoaderKind;
    use std::cmp::Ordering;

    const FABRIC_FIXTURE: &str = r#"[
        {"loader": {"version": "0.16.9", "stable": true}},
        {"loader": {"version": "0.16.15", "stable": false}},
        {"loader": {"version": "0.16.14", "stable": true}}
    ]"#;

    const QUILT_FIXTURE: &str = r#"[
        {"loader": {"version": "0.30.2", "stable": true}},
        {"loader": {"version": "0.30.3-beta", "stable": false}}
    ]"#;

    const NEOFORGE_FIXTURE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
        <metadata>
          <versioning>
            <versions>
              <version>21.1.99</version>
              <version>21.1.100-beta</version>
              <version>21.1.268</version>
              <version>21.2.1</version>
              <version>21.10.1</version>
              <version>21.1.foo</version>
              <version>20.4.237</version>
            </versions>
          </versioning>
        </metadata>"#;

    const FORGE_FIXTURE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
        <metadata>
          <versioning>
            <versions>
              <version>1.21.1-52.0.1</version>
              <version>1.21.1-52.0.10</version>
              <version>1.21.1-52.0.11-beta</version>
              <version>1.21.2-52.1.0</version>
              <version>1.21.10-52.10.0</version>
            </versions>
          </versioning>
        </metadata>"#;

    const FORGE_PROMOTIONS_FIXTURE: &str = r#"{
        "promos": {
            "1.21.1-recommended": "52.0.1",
            "1.21.1-latest": "52.0.10",
            "1.20.1-recommended": "47.2.0"
        }
    }"#;

    fn loader_version(version: &str, stable: bool) -> LoaderVersion {
        LoaderVersion {
            version: version.to_string(),
            stable,
            game_version: "1.21.1".to_string(),
            channel: None,
            released_at: None,
            recommended: false,
        }
    }

    #[test]
    fn parses_fabric_and_quilt_without_network() {
        let fabric = parse_fabric_versions(FABRIC_FIXTURE, "1.21.1").expect("parse Fabric");
        assert_eq!(
            fabric
                .iter()
                .map(|entry| entry.version.as_str())
                .collect::<Vec<_>>(),
            ["0.16.15", "0.16.14", "0.16.9"]
        );
        assert!(!fabric[0].stable);
        assert_eq!(
            recommended(LoaderKind::Fabric, &fabric).map(|entry| entry.version.as_str()),
            Some("0.16.14")
        );

        let quilt = parse_quilt_versions(QUILT_FIXTURE, "1.21.1").expect("parse Quilt");
        assert_eq!(quilt.len(), 2);
        assert!(!quilt[0].stable);
        assert_eq!(
            recommended(LoaderKind::Quilt, &quilt).map(|entry| entry.version.as_str()),
            Some("0.30.2")
        );
    }

    #[test]
    fn quilt_v3_missing_stability_only_recommends_plain_release_numbers() {
        let metadata = r#"[
            {"loader":{"version":"0.31.0-beta.2","build":2}},
            {"loader":{"version":"0.30.5-pre.1"}},
            {"loader":{"version":"0.30.4","stable":false}},
            {"loader":{"version":"0.30.3-build.1"}},
            {"loader":{"version":"0.30.2","build":1}},
            {"loader":{"version":"0.30"}}
        ]"#;
        let quilt = parse_quilt_versions(metadata, "1.21.1").unwrap();
        assert_eq!(quilt.iter().filter(|v| v.stable).count(), 1);
        assert_eq!(
            recommended(LoaderKind::Quilt, &quilt).unwrap().version,
            "0.30.2"
        );
        let fabric = parse_fabric_versions(metadata, "1.21.1").unwrap();
        assert!(fabric.iter().all(|v| !v.stable));
    }

    #[test]
    fn neoforge_filters_by_exact_game_prefix_and_sorts_numerically() {
        let versions = parse_neoforge_metadata(NEOFORGE_FIXTURE, "1.21.1").expect("parse NeoForge");
        assert_eq!(
            versions
                .iter()
                .map(|entry| entry.version.as_str())
                .collect::<Vec<_>>(),
            ["21.1.268", "21.1.100-beta", "21.1.99"]
        );
        assert!(versions[1].version.contains("beta"));
        assert!(!versions[1].stable);
        assert_eq!(
            recommended(LoaderKind::NeoForge, &versions).map(|entry| entry.version.as_str()),
            Some("21.1.268")
        );
        assert_eq!(
            neoforge_version_prefix("1.20.4").expect("derive prefix"),
            "20.4."
        );
        assert!(is_neoforge_version_compatible("1.21.1", "21.1.268"));
        assert!(!is_neoforge_version_compatible("1.21.1", "21.2.1"));
        assert!(!is_neoforge_version_compatible("1.21.1", "21.10.1"));
    }

    #[test]
    fn neoforge_year_releases_match_exact_patch_and_exclude_snapshot_builds() {
        let xml = "<versions><version>26.1.0.0-alpha.1+snapshot-1</version><version>26.1.0.19-beta</version><version>26.1.1.2-beta</version><version>26.1.1.15-beta</version><version>26.1.2.130</version><version>26.1.10.2</version></versions>";
        let versions = parse_neoforge_metadata(xml, "26.1.1").unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(versions[0].version, "26.1.1.15-beta");
        assert!(versions.iter().all(|entry| !entry.stable));
        assert_eq!(parse_neoforge_metadata(xml, "26.1").unwrap().len(), 1);
        assert!(is_neoforge_version_compatible("26.4", "26.4.0.31-beta"));
        assert!(!is_neoforge_version_compatible(
            "26.1",
            "26.1.0.0-alpha.1+snapshot-1"
        ));
        assert!(!is_neoforge_version_compatible("26.1.1", "26.1.2.130"));
        assert!(neoforge_version_prefix("26.1-snapshot-1").is_err());
    }

    #[test]
    fn forge_filters_exact_game_and_prefers_recommended() {
        let metadata = parse_forge_metadata(FORGE_FIXTURE, "1.21.1").expect("parse Forge metadata");
        let promotions =
            parse_forge_promotions(FORGE_PROMOTIONS_FIXTURE, "1.21.1").expect("parse promotions");
        let versions = merge_forge_versions(metadata, promotions);

        assert_eq!(
            versions
                .iter()
                .map(|entry| entry.version.as_str())
                .collect::<Vec<_>>(),
            ["52.0.11-beta", "52.0.10", "52.0.1"]
        );
        assert!(
            versions
                .iter()
                .find(|entry| entry.version == "52.0.1")
                .expect("recommended entry")
                .recommended
        );
        assert_eq!(
            recommended(LoaderKind::Forge, &versions).map(|entry| entry.version.as_str()),
            Some("52.0.1")
        );
    }

    #[test]
    fn stable_classification_and_numeric_sort_handle_common_suffixes() {
        assert!(is_stable_loader_version("52.0.10"));
        assert!(!is_stable_loader_version("52.0.10-beta"));
        assert!(!is_stable_loader_version("21.1.0-rc.2"));
        assert_eq!(compare_loader_versions("52.0.9", "52.0.10"), Ordering::Less);
        assert_eq!(
            compare_loader_versions("52.0.100", "52.0.99"),
            Ordering::Greater
        );
        assert_eq!(
            compare_loader_versions("0.16.14", "0.16.9"),
            Ordering::Greater
        );

        let mut versions = vec![
            loader_version("52.0.9", true),
            loader_version("52.0.100", true),
            loader_version("52.0.10", true),
        ];
        sort_loader_versions(&mut versions);
        assert_eq!(
            versions
                .iter()
                .map(|entry| entry.version.as_str())
                .collect::<Vec<_>>(),
            ["52.0.100", "52.0.10", "52.0.9"]
        );
    }

    #[test]
    fn recommended_falls_back_to_first_stable_for_non_forge() {
        let versions = vec![
            loader_version("0.17.0-beta", false),
            loader_version("0.16.13", true),
            loader_version("0.16.14", true),
        ];
        assert_eq!(
            recommended(LoaderKind::Fabric, &versions).map(|entry| entry.version.as_str()),
            Some("0.16.14")
        );
        assert!(recommended(LoaderKind::Vanilla, &versions).is_none());
    }

    #[test]
    fn rejects_invalid_or_unmappable_versions() {
        assert!(validate_game_version("../1.21.1").is_err());
        assert!(parse_fabric_versions("{}", "1.21.1").is_err());
        assert!(parse_neoforge_metadata("<metadata/>", "1.21.1").is_err());
        assert!(neoforge_version_prefix("24w14a").is_err());
        assert_eq!(neoforge_version_prefix("1.21").unwrap(), "21.0.");
        assert!(neoforge_version_prefix("1.21.1.1").is_err());
        assert!(parse_forge_metadata(FORGE_FIXTURE, "1.21/../1").is_err());
    }
}
