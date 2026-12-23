use crate::arguments::{OsContext, rules_allow};
use crate::download::{self, DownloadItem, DownloadResourceKind};
use crate::http;
use crate::paths::{self, GamePaths};
use crate::task::{CancelToken, TaskErrorCode, task_failure};
use crate::version_catalog::validate_version_id;
use anyhow::{Context, Result, bail, ensure};
use reqwest::blocking::Client;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use std::thread;
use std::time::Duration;

pub use crate::version_catalog::VERSION_MANIFEST_URL;
const ASSET_BASE_URL: &str = "https://resources.download.minecraft.net";
const MAX_NATIVE_ARCHIVE_ENTRIES: usize = 4_096;
const MAX_NATIVE_FILE_BYTES: u64 = 128 * 1024 * 1024;
const MAX_NATIVE_TOTAL_BYTES: u64 = 512 * 1024 * 1024;
const MAX_MAVEN_CHECKSUM_BYTES: u64 = 16 * 1024;
static NATIVE_TEMP_COUNTER: AtomicUsize = AtomicUsize::new(1);
pub const VERSION_COMPLETE_MARKER: &str = ".mossbridge-version-complete";
pub const GAME_INSTALL_STATE_RELATIVE_PATH: &str = ".mossbridge/game-install.state";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LocalVersionState {
    Missing,
    Incomplete,
    Ready,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GameInstallStatus {
    Installing,
    Failed,
    Interrupted,
}

#[derive(Debug, Clone)]
pub struct InstalledVersion {
    pub id: String,
    pub version_json: Value,
    pub client_jar: PathBuf,
    pub classpath: Vec<PathBuf>,
    pub natives_dir: PathBuf,
    pub assets_dir: PathBuf,
    pub asset_index_id: String,
    pub logging_config: Option<PathBuf>,
    pub required_java_major: u64,
}

pub fn install_version(
    client: &Client,
    paths: &GamePaths,
    version_id: &str,
) -> Result<InstalledVersion> {
    install_version_with_control(client, paths, version_id, &CancelToken::new())
}

pub fn install_version_with_control(
    client: &Client,
    paths: &GamePaths,
    version_id: &str,
    cancel: &CancelToken,
) -> Result<InstalledVersion> {
    let json = official_metadata(client, paths, version_id, cancel)?;
    prepare_version_json(client, paths, version_id, version_id, json, cancel, None)
}

pub(crate) fn official_metadata(
    client: &Client,
    paths: &GamePaths,
    version_id: &str,
    cancel: &CancelToken,
) -> Result<Value> {
    cancel.check()?;
    validate_version_id(version_id)?;
    paths.ensure()?;
    cancel.begin_stage("metadata", 0);
    eprintln!("Fetching Mojang version manifest...");
    let manifest = crate::version_catalog::fetch_version_catalog(client)?;
    cancel.check()?;
    let summary = manifest
        .versions
        .iter()
        .find(|version| version.id == version_id)
        .with_context(|| format!("Minecraft version {version_id} not found"))?;

    let version_relative = format!("versions/{version_id}/{version_id}.json");
    let version_json_path = paths::safe_destination(&paths.runtime_root, &version_relative)?;
    eprintln!("Downloading version metadata for {version_id}...");
    download_verified(
        client,
        paths,
        &version_relative,
        &summary.url,
        Some(&summary.sha1),
        None,
        DownloadResourceKind::MinecraftMetadata,
        cancel,
    )?;
    cancel.check()?;
    let version_json: Value = serde_json::from_reader(io::BufReader::new(
        File::open(&version_json_path)
            .with_context(|| format!("open {}", version_json_path.display()))?,
    ))
    .context("parse version JSON")?;

    Ok(version_json)
}

pub fn prepare_local_version(
    client: &Client,
    paths: &GamePaths,
    version_id: &str,
) -> Result<InstalledVersion> {
    prepare_local_version_with_control(client, paths, version_id, &CancelToken::new())
}

pub fn prepare_local_version_with_control(
    client: &Client,
    paths: &GamePaths,
    version_id: &str,
    cancel: &CancelToken,
) -> Result<InstalledVersion> {
    prepare_inherited_version(client, paths, version_id, cancel, None)
}

pub(crate) fn prepare_inherited_version(
    client: &Client,
    paths: &GamePaths,
    version_id: &str,
    cancel: &CancelToken,
    verified: Option<&InstalledVersion>,
) -> Result<InstalledVersion> {
    cancel.check()?;
    validate_version_id(version_id)?;
    paths.ensure()?;
    let (version_json, base_version) = load_merged_version(paths, version_id)?;
    prepare_version_json(
        client,
        paths,
        version_id,
        &base_version,
        version_json,
        cancel,
        verified,
    )
}

pub fn local_version_installation_state(
    paths: &GamePaths,
    version_id: &str,
) -> Result<LocalVersionState> {
    local_version_installation_state_in(&paths.versions_dir(), version_id)
}

pub fn local_version_installation_state_in(
    versions_dir: &Path,
    version_id: &str,
) -> Result<LocalVersionState> {
    validate_version_id(version_id)?;
    let runtime_root = versions_dir
        .parent()
        .context("versions directory has no runtime parent")?;
    let relative = format!("{version_id}/{version_id}.json");
    let version_json = paths::safe_destination_for_inspection(versions_dir, &relative)?;
    let metadata = match fs::symlink_metadata(&version_json) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(LocalVersionState::Missing);
        }
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", version_json.display()));
        }
    };
    if paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
        return Ok(LocalVersionState::Incomplete);
    }
    let value: Value = match serde_json::from_reader(io::BufReader::new(File::open(&version_json)?))
    {
        Ok(value) => value,
        Err(_) => return Ok(LocalVersionState::Incomplete),
    };
    let Some(profile) = value.as_object() else {
        return Ok(LocalVersionState::Incomplete);
    };
    let client = match profile.get("downloads") {
        None => None,
        Some(Value::Object(downloads)) => downloads.get("client"),
        Some(_) => return Ok(LocalVersionState::Incomplete),
    };
    if client.is_some_and(|value| !value.is_object()) {
        return Ok(LocalVersionState::Incomplete);
    }
    let client_size = client.and_then(|value| value.get("size"));
    // Older profiles can omit the ID but still declare an asset index or client size.
    if profile
        .get("id")
        .is_some_and(|id| id.as_str() != Some(version_id))
        || (!profile.contains_key("id")
            && !profile.contains_key("assetIndex")
            && client_size.is_none())
    {
        return Ok(LocalVersionState::Incomplete);
    }

    let jar_relative = format!("{version_id}/{version_id}.jar");
    let jar = paths::safe_destination_for_inspection(versions_dir, &jar_relative)?;
    let jar_metadata = match fs::symlink_metadata(&jar) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(LocalVersionState::Incomplete);
        }
        Err(_) => return Ok(LocalVersionState::Incomplete),
    };
    if !jar_metadata.is_file()
        || jar_metadata.len() == 0
        || paths::is_link_or_reparse(&jar_metadata)
    {
        return Ok(LocalVersionState::Incomplete);
    }
    if client_size.is_some_and(|size| size.as_u64() != Some(jar_metadata.len())) {
        return Ok(LocalVersionState::Incomplete);
    }

    if let Some(index) = profile.get("assetIndex") {
        let Some(asset_index) = index.get("id").and_then(Value::as_str) else {
            return Ok(LocalVersionState::Incomplete);
        };
        if validate_version_id(asset_index).is_err() {
            return Ok(LocalVersionState::Incomplete);
        }
        let index_relative = format!("assets/indexes/{asset_index}.json");
        let index = paths::safe_destination_for_inspection(runtime_root, &index_relative)?;
        let index_ready = fs::symlink_metadata(&index)
            .is_ok_and(|metadata| metadata.is_file() && !paths::is_link_or_reparse(&metadata));
        if !index_ready {
            return Ok(LocalVersionState::Incomplete);
        }
    }

    let marker = versions_dir.join(version_id).join(VERSION_COMPLETE_MARKER);
    if let Ok(metadata) = fs::symlink_metadata(&marker) {
        if paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
            return Ok(LocalVersionState::Incomplete);
        }
        let recorded = fs::read_to_string(&marker).unwrap_or_default();
        if recorded.trim() != version_id {
            return Ok(LocalVersionState::Incomplete);
        }
    }
    Ok(LocalVersionState::Ready)
}

pub fn mark_version_complete(paths: &GamePaths, version_id: &str) -> Result<()> {
    validate_version_id(version_id)?;
    let relative = format!("versions/{version_id}/{VERSION_COMPLETE_MARKER}");
    let marker = paths::safe_destination(&paths.runtime_root, &relative)?;
    fs::write(&marker, format!("{version_id}\n"))
        .with_context(|| format!("write version completion marker {}", marker.display()))
}

pub fn begin_game_install(state_root: &Path, instance_id: &str) -> Result<()> {
    write_game_install_marker(state_root, instance_id, "installing")
}

pub fn fail_game_install(state_root: &Path, instance_id: &str) -> Result<()> {
    write_game_install_marker(state_root, instance_id, "failed")
}

pub fn interrupt_game_install(state_root: &Path, instance_id: &str) -> Result<()> {
    write_game_install_marker(state_root, instance_id, "interrupted")
}

pub fn finish_game_install(state_root: &Path, instance_id: &str) -> Result<()> {
    let marker = paths::safe_destination(state_root, GAME_INSTALL_STATE_RELATIVE_PATH)?;
    if write_game_install_marker(state_root, instance_id, "completed").is_err()
        && fs::remove_file(&marker).is_err()
    {
        bail!("could not finalize game installation state");
    }
    let _ = fs::remove_file(marker);
    Ok(())
}

pub fn read_game_install_status(
    state_root: &Path,
    expected_instance_id: &str,
) -> Result<Option<GameInstallStatus>> {
    let marker =
        paths::safe_destination_for_inspection(state_root, GAME_INSTALL_STATE_RELATIVE_PATH)?;
    let metadata = match fs::symlink_metadata(&marker) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("inspect game installation state"),
    };
    if paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
        bail!("game installation state is not a regular file");
    }
    let text = fs::read_to_string(&marker).context("read game installation state")?;
    let mut lines = text.lines();
    match lines.next() {
        Some("mossbridge-game-install-v1") => return Ok(None),
        Some("mossbridge-game-install-v2") => {}
        _ => bail!("unsupported game installation state"),
    }
    let instance_id = lines
        .next()
        .context("game installation state has no instance ID")?;
    if instance_id != expected_instance_id {
        return Ok(None);
    }
    let state = lines
        .next()
        .context("game installation state is incomplete")?;
    let pid = lines
        .next()
        .context("game installation state has no process ID")?
        .parse::<u32>()
        .context("game installation state has an invalid process ID")?;
    Ok(match state {
        "completed" => None,
        "failed" => Some(GameInstallStatus::Failed),
        "interrupted" => Some(GameInstallStatus::Interrupted),
        "installing" if pid == std::process::id() => Some(GameInstallStatus::Installing),
        "installing" => Some(GameInstallStatus::Interrupted),
        _ => bail!("unsupported game installation state"),
    })
}

fn write_game_install_marker(state_root: &Path, instance_id: &str, state: &str) -> Result<()> {
    ensure!(
        !instance_id.is_empty()
            && instance_id.len() <= 200
            && instance_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')),
        "invalid instance ID for installation state"
    );
    let marker = paths::safe_destination(state_root, GAME_INSTALL_STATE_RELATIVE_PATH)?;
    fs::write(
        &marker,
        format!(
            "mossbridge-game-install-v2\n{instance_id}\n{state}\n{}\n",
            std::process::id()
        ),
    )
    .with_context(|| format!("write game installation state {}", marker.display()))
}

// Only a base prepared in the same operation may vouch for asset objects.
// The index file itself is still verified against the child metadata.
pub(super) fn same_asset_index(
    base: &InstalledVersion,
    parent: &str,
    id: &str,
    index: &Value,
) -> bool {
    let Some(hash) = index["sha1"].as_str() else {
        return false;
    };
    base.id == parent
        && base.asset_index_id == id
        && hash.len() == 40
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
        && base
            .version_json
            .pointer("/assetIndex/sha1")
            .and_then(Value::as_str)
            == Some(hash)
}

pub(crate) fn prepare_version_json(
    client: &Client,
    paths: &GamePaths,
    version_id: &str,
    client_jar_version: &str,
    version_json: Value,
    cancel: &CancelToken,
    verified: Option<&InstalledVersion>,
) -> Result<InstalledVersion> {
    cancel.check()?;
    validate_version_id(client_jar_version)?;
    validate_version_id(version_id)?;
    let client_jar = paths::safe_destination(
        &paths.runtime_root,
        &format!("versions/{version_id}/{version_id}.jar"),
    )?;
    let base_client_jar = paths::safe_destination(
        &paths.runtime_root,
        &format!("versions/{client_jar_version}/{client_jar_version}.jar"),
    )?;
    let required_java_major = version_json
        .get("javaVersion")
        .and_then(|value| value.get("majorVersion"))
        .and_then(Value::as_u64)
        .unwrap_or(0);

    let client_download = version_json
        .get("downloads")
        .and_then(|value| value.get("client"))
        .context("version JSON has no client download")?;
    let client_url = required_str(client_download, "url")?;
    let client_sha1 = client_download.get("sha1").and_then(Value::as_str);
    let client_size = client_download.get("size").and_then(Value::as_u64);
    cancel.begin_stage("client", 0);
    if base_client_jar != client_jar {
        if !base_client_jar.is_file() {
            cancel.check()?;
            eprintln!("Downloading base client jar...");
            download_verified(
                client,
                paths,
                &format!("versions/{client_jar_version}/{client_jar_version}.jar"),
                client_url,
                client_sha1,
                client_size,
                DownloadResourceKind::MinecraftMetadata,
                cancel,
            )?;
            cancel.check()?;
        }
        if !client_jar.is_file() && fs::hard_link(&base_client_jar, &client_jar).is_err() {
            fs::copy(&base_client_jar, &client_jar).with_context(|| {
                format!(
                    "复制客户端 jar {} 到 {} 失败",
                    base_client_jar.display(),
                    client_jar.display()
                )
            })?;
        }
    }
    eprintln!("Downloading client jar...");
    download_verified(
        client,
        paths,
        &format!("versions/{version_id}/{version_id}.jar"),
        client_url,
        client_sha1,
        client_size,
        DownloadResourceKind::MinecraftMetadata,
        cancel,
    )?;
    cancel.check()?;

    let asset_index = version_json
        .get("assetIndex")
        .context("version JSON has no assetIndex")?;
    let asset_index_id = asset_index
        .get("id")
        .and_then(Value::as_str)
        .or_else(|| version_json.get("assets").and_then(Value::as_str))
        .context("assetIndex has no id")?
        .to_string();
    let asset_index_path = paths::safe_destination(
        &paths.runtime_root,
        &format!("assets/indexes/{asset_index_id}.json"),
    )?;
    cancel.begin_stage("asset-index", 0);
    eprintln!("Downloading asset index {asset_index_id}...");
    download_verified(
        client,
        paths,
        &format!("assets/indexes/{asset_index_id}.json"),
        required_str(asset_index, "url")?,
        asset_index.get("sha1").and_then(Value::as_str),
        asset_index.get("size").and_then(Value::as_u64),
        DownloadResourceKind::MinecraftMetadata,
        cancel,
    )?;
    cancel.check()?;
    if !verified.is_some_and(|base| {
        same_asset_index(base, client_jar_version, &asset_index_id, asset_index)
    }) {
        let asset_index_json: Value = serde_json::from_reader(io::BufReader::new(
            File::open(&asset_index_path)
                .with_context(|| format!("open {}", asset_index_path.display()))?,
        ))
        .context("parse asset index")?;
        download_assets(client, paths, &asset_index_json, cancel)?;
    }
    cancel.check()?;

    let libraries = version_json
        .get("libraries")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let natives_dir = paths::safe_directory(
        &paths.runtime_root,
        &format!("versions/{version_id}/natives"),
    )?;

    let os = OsContext::default();
    let features = HashMap::new();
    let mut classpath = Vec::new();

    let libraries: Vec<_> = libraries
        .into_iter()
        .filter(|library| rules_allow(library.get("rules"), &features, &os))
        .collect();
    cancel.begin_stage("libraries", libraries.len());
    eprintln!("Downloading {} libraries...", libraries.len());
    for (index, library) in libraries.iter().enumerate() {
        cancel.check()?;

        if let Some(path) = download_library(client, paths, library, cancel)? {
            classpath.push(path);
        }

        if let Some(classifier) = library
            .get("natives")
            .and_then(|value| value.get("windows"))
            .and_then(Value::as_str)
        {
            let classifier = classifier.replace("${arch}", "64");
            if let Some(artifact) = library
                .get("downloads")
                .and_then(|value| value.get("classifiers"))
                .and_then(|value| value.get(&classifier))
            {
                let path = download_artifact(client, paths, artifact, cancel)?;
                extract_natives(&path, &natives_dir, cancel)?;
            }
        }

        cancel.finish_file();
        if index % 20 == 0 {
            eprintln!("libraries {}/{}", index, libraries.len());
        }
    }
    classpath.push(client_jar.clone());

    cancel.begin_stage("verifying", 0);
    let logging_config = download_logging(client, paths, &version_json, cancel)?;
    cancel.check()?;

    eprintln!(
        "Ready: {version_id}, Java {required_java_major}+, {} classpath entries",
        classpath.len()
    );
    mark_version_complete(paths, version_id)?;

    Ok(InstalledVersion {
        id: version_id.to_string(),
        version_json,
        client_jar,
        classpath,
        natives_dir,
        assets_dir: paths.assets_dir(),
        asset_index_id,
        logging_config,
        required_java_major,
    })
}

pub(crate) fn load_merged_version(paths: &GamePaths, version_id: &str) -> Result<(Value, String)> {
    let mut visiting = HashSet::new();
    load_merged_version_inner(paths, version_id, &mut visiting, 0)
}

fn load_merged_version_inner(
    paths: &GamePaths,
    version_id: &str,
    visiting: &mut HashSet<String>,
    depth: usize,
) -> Result<(Value, String)> {
    if depth > 8 {
        bail!("版本继承链超过 8 层：{version_id}");
    }
    validate_version_id(version_id)?;
    if !visiting.insert(version_id.to_string()) {
        bail!("版本继承链出现循环：{version_id}");
    }

    let path = paths::safe_destination(
        &paths.runtime_root,
        &format!("versions/{version_id}/{version_id}.json"),
    )?;
    let version_json: Value = serde_json::from_reader(io::BufReader::new(
        File::open(&path).with_context(|| format!("打开版本元数据 {} 失败", path.display()))?,
    ))
    .with_context(|| format!("解析版本元数据 {} 失败", path.display()))?;

    let result = if let Some(parent_id) = version_json
        .get("inheritsFrom")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let (parent_json, base_version) =
            load_merged_version_inner(paths, parent_id, visiting, depth + 1)?;
        (merge_version_json(parent_json, version_json), base_version)
    } else {
        (version_json, version_id.to_string())
    };

    visiting.remove(version_id);
    Ok(result)
}

fn merge_version_json(parent: Value, child: Value) -> Value {
    let Some(mut merged) = parent.as_object().cloned() else {
        return child;
    };
    let Some(child) = child.as_object() else {
        return Value::Object(merged);
    };

    for (key, value) in child {
        match key.as_str() {
            "inheritsFrom" => {}
            "libraries" => {
                merged.insert(
                    key.clone(),
                    merge_libraries(merged.get(key).and_then(Value::as_array), value.as_array()),
                );
            }
            "arguments" => {
                merged.insert(
                    key.clone(),
                    merge_arguments(merged.get(key), value.as_object()),
                );
            }
            _ => {
                merged.insert(key.clone(), value.clone());
            }
        }
    }
    Value::Object(merged)
}

fn merge_libraries(parent: Option<&Vec<Value>>, child: Option<&Vec<Value>>) -> Value {
    let mut libraries = parent.cloned().unwrap_or_default();
    let mut positions = HashMap::new();
    for (index, library) in libraries.iter().enumerate() {
        if let Some(name) = library.get("name").and_then(Value::as_str) {
            positions.insert(name.to_string(), index);
        }
    }

    for library in child.into_iter().flatten() {
        if let Some(name) = library.get("name").and_then(Value::as_str)
            && let Some(index) = positions.get(name).copied()
        {
            libraries[index] = library.clone();
            continue;
        }
        if let Some(name) = library.get("name").and_then(Value::as_str) {
            positions.insert(name.to_string(), libraries.len());
        }
        libraries.push(library.clone());
    }
    Value::Array(libraries)
}

fn merge_arguments(
    parent: Option<&Value>,
    child: Option<&serde_json::Map<String, Value>>,
) -> Value {
    let mut merged = parent
        .and_then(Value::as_object)
        .cloned()
        .unwrap_or_default();
    let Some(child) = child else {
        return Value::Object(merged);
    };

    for (key, value) in child {
        if matches!(key.as_str(), "game" | "jvm") {
            let mut arguments = merged
                .get(key)
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if let Some(extra) = value.as_array() {
                arguments.extend(extra.iter().cloned());
            }
            merged.insert(key.clone(), Value::Array(arguments));
        } else {
            merged.insert(key.clone(), value.clone());
        }
    }
    Value::Object(merged)
}

pub(crate) fn download_artifact(
    client: &Client,
    paths: &GamePaths,
    artifact: &Value,
    cancel: &CancelToken,
) -> Result<PathBuf> {
    cancel.check()?;
    let path = required_str(artifact, "path")?;
    let relative = format!("libraries/{path}");
    let destination = paths::safe_destination(&paths.runtime_root, &relative)?;
    let url = artifact
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    let expected_sha1 = artifact.get("sha1").and_then(Value::as_str);
    if url.is_empty() {
        if !destination.is_file() {
            bail!(
                "运行库缺少下载地址，且本地文件不存在：{}",
                destination.display()
            );
        }
        if let Some(expected) = expected_sha1 {
            cancel.check()?;
            let actual = http::sha1_file(&destination)?;
            if !actual.eq_ignore_ascii_case(expected) {
                bail!(
                    "运行库 SHA-1 不匹配：{}（期望 {}，实际 {}）",
                    destination.display(),
                    expected,
                    actual
                );
            }
        }
        return Ok(destination);
    }
    download_verified(
        client,
        paths,
        &relative,
        url,
        expected_sha1,
        artifact.get("size").and_then(Value::as_u64),
        DownloadResourceKind::Other,
        cancel,
    )?;
    cancel.check()?;
    Ok(destination)
}

fn download_library(
    client: &Client,
    paths: &GamePaths,
    library: &Value,
    cancel: &CancelToken,
) -> Result<Option<PathBuf>> {
    cancel.check()?;
    if let Some(artifact) = library
        .get("downloads")
        .and_then(|value| value.get("artifact"))
    {
        return download_artifact(client, paths, artifact, cancel).map(Some);
    }

    let Some(name) = library.get("name").and_then(Value::as_str) else {
        return Ok(None);
    };
    let Some(relative) = maven_relative_path(name)? else {
        return Ok(None);
    };
    let base = library
        .get("url")
        .and_then(Value::as_str)
        .unwrap_or("https://libraries.minecraft.net/");
    let url = reqwest::Url::parse(base).with_context(|| format!("无效的 Maven 地址：{base}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        bail!("Maven 地址必须是 HTTP(S)：{base}");
    }
    let artifact_url = format!("{}/{}", base.trim_end_matches('/'), relative);
    let root_relative = format!("libraries/{relative}");
    let destination = paths::safe_destination(&paths.runtime_root, &root_relative)?;
    let sha1 = match library.get("sha1").and_then(Value::as_str) {
        Some(value) => validate_checksum(value, 40, "library SHA-1")?,
        None => fetch_maven_sha1(client, &artifact_url, cancel)?,
    };
    download_verified(
        client,
        paths,
        &root_relative,
        &artifact_url,
        Some(&sha1),
        library.get("size").and_then(Value::as_u64),
        DownloadResourceKind::Other,
        cancel,
    )?;
    cancel.check()?;
    Ok(Some(destination))
}

fn fetch_maven_sha1(client: &Client, artifact_url: &str, cancel: &CancelToken) -> Result<String> {
    cancel.check()?;
    let url = format!("{artifact_url}.sha1");
    let mut response = client
        .get(&url)
        .send()
        .with_context(|| format!("GET {url}"))?
        .error_for_status()
        .with_context(|| format!("Maven 校验文件不可用：{url}"))?;
    if response
        .content_length()
        .is_some_and(|length| length > MAX_MAVEN_CHECKSUM_BYTES)
    {
        bail!("Maven SHA-1 文件超过大小上限");
    }
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 1024];
    loop {
        cancel.check()?;
        let read = response
            .read(&mut buffer)
            .context("读取 Maven SHA-1 失败")?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..read]);
        if bytes.len() as u64 > MAX_MAVEN_CHECKSUM_BYTES {
            bail!("Maven SHA-1 文件超过大小上限");
        }
    }
    let text = String::from_utf8(bytes).context("Maven SHA-1 文件不是 UTF-8")?;
    let value = text
        .split_whitespace()
        .next()
        .context("Maven SHA-1 文件为空")?;
    validate_checksum(value, 40, "Maven SHA-1")
}

fn validate_checksum(value: &str, length: usize, label: &str) -> Result<String> {
    let value = value.trim().to_ascii_lowercase();
    if value.len() != length || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("{label} 格式无效");
    }
    Ok(value)
}

pub(crate) fn maven_relative_path(name: &str) -> Result<Option<String>> {
    let (coordinates, extension) = match name.split_once('@') {
        Some((coordinates, extension)) => (coordinates, extension),
        None => (name, "jar"),
    };
    let parts = coordinates.split(':').collect::<Vec<_>>();
    if !(3..=4).contains(&parts.len()) {
        return Ok(None);
    }
    let group = parts[0];
    let artifact = parts[1];
    let version = parts[2];
    let classifier = parts.get(3).copied();
    for (value, label) in [
        (group, "Maven group"),
        (artifact, "Maven artifact"),
        (version, "Maven version"),
        (extension, "Maven extension"),
    ] {
        validate_maven_component(value, label)?;
    }
    if let Some(classifier) = classifier {
        validate_maven_component(classifier, "Maven classifier")?;
    }
    for part in group.split('.') {
        validate_maven_component(part, "Maven group segment")?;
    }
    let group_path = group.replace('.', "/");
    let mut file = format!("{artifact}-{version}");
    if let Some(classifier) = classifier {
        file.push('-');
        file.push_str(classifier);
    }
    file.push('.');
    file.push_str(extension);
    Ok(Some(format!("{group_path}/{artifact}/{version}/{file}")))
}

fn validate_maven_component(value: &str, label: &str) -> Result<()> {
    if value.is_empty()
        || value == "."
        || value == ".."
        || value.len() > 128
        || value
            .bytes()
            .any(|byte| !byte.is_ascii_alphanumeric() && !matches!(byte, b'.' | b'-' | b'_' | b'+'))
    {
        bail!("{label} 格式无效：{value}");
    }
    Ok(())
}

fn download_assets(
    client: &Client,
    paths: &GamePaths,
    index: &Value,
    cancel: &CancelToken,
) -> Result<()> {
    cancel.check()?;
    let objects = index
        .get("objects")
        .and_then(Value::as_object)
        .context("asset index has no objects")?;

    let mut unique = HashMap::<String, u64>::new();
    for object in objects.values() {
        let hash = required_str(object, "hash")?;
        if hash.len() != 40 || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("invalid asset hash: {hash}");
        }
        let size = object
            .get("size")
            .and_then(Value::as_u64)
            .context("asset object has no size")?;
        unique.entry(hash.to_string()).or_insert(size);
    }

    let assets = Arc::new(unique.into_iter().collect::<Vec<_>>());
    let total = assets.len();
    cancel.begin_stage("assets", total);
    eprintln!("Downloading {total} unique asset objects with 4 workers...");
    if total == 0 {
        return Ok(());
    }
    let cache = Arc::new(std::sync::Mutex::new(
        crate::integrity::IntegrityCache::assets(&paths.runtime_root),
    ));
    let allow_cache = cancel.reuse_assets();
    let hits = Arc::new(AtomicUsize::new(0));
    let next = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let failed = Arc::new(AtomicBool::new(false));
    let worker_count = 4.min(total.max(1));
    let mut handles = Vec::with_capacity(worker_count);

    for _ in 0..worker_count {
        let client = client.clone();
        let paths = paths.clone();
        let assets = assets.clone();
        let cache = Arc::clone(&cache);
        let hits = Arc::clone(&hits);
        let next = Arc::clone(&next);
        let completed = Arc::clone(&completed);
        let failed = Arc::clone(&failed);
        let cancel = cancel.clone();

        handles.push(thread::spawn(move || -> Result<()> {
            loop {
                if failed.load(Ordering::Relaxed) {
                    break;
                }
                cancel.check()?;
                let index = next.fetch_add(1, Ordering::Relaxed);
                if index >= assets.len() {
                    break;
                }
                let (hash, size) = &assets[index];
                let prefix = &hash[..2];
                let relative = format!("assets/objects/{prefix}/{hash}");
                let url = format!("{ASSET_BASE_URL}/{prefix}/{hash}");
                // Only content-addressed Minecraft assets are eligible. The SHA-1
                // from the verified index is part of the exact relative path.
                let destination =
                    paths::safe_destination_for_inspection(&paths.runtime_root, &relative)?;
                let previous = fs::symlink_metadata(&destination).ok();
                let cached = allow_cache
                    && previous.as_ref().is_some_and(|metadata| {
                        metadata.len() == *size
                            && cache
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .matching_record(&relative, metadata)
                                .is_some()
                    });
                if cached {
                    hits.fetch_add(1, Ordering::Relaxed);
                } else {
                    let (path, digest) = download_verified_digest(
                        &client,
                        &paths,
                        &relative,
                        &url,
                        Some(hash),
                        Some(*size),
                        DownloadResourceKind::MinecraftMetadata,
                        &cancel,
                    )
                    .inspect_err(|_| {
                        failed.store(true, Ordering::Relaxed);
                    })?;
                    if let Ok(metadata) = fs::symlink_metadata(path)
                        && metadata.is_file()
                        && !paths::is_link_or_reparse(&metadata)
                        && metadata.len() == *size
                        && previous
                            .as_ref()
                            .is_none_or(|before| before.modified().ok() == metadata.modified().ok())
                    {
                        cache
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .remember(&relative, &metadata, &digest);
                    }
                }
                cancel.check()?;

                let done = completed.fetch_add(1, Ordering::Relaxed) + 1;
                cancel.finish_file();
                if done.checked_rem(200) == Some(0) || done == total {
                    eprintln!("assets {done}/{total}");
                }
            }
            Ok(())
        }));
    }

    let mut first_error = None;
    let mut panicked = false;
    for handle in handles {
        match handle.join() {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                failed.store(true, Ordering::Relaxed);
                if first_error.is_none() {
                    first_error = Some(error);
                }
            }
            Err(_) => {
                failed.store(true, Ordering::Relaxed);
                panicked = true;
            }
        }
    }
    if let Some(error) = first_error {
        return Err(error);
    }
    if panicked {
        bail!("asset download worker panicked");
    }
    cancel.check()?;
    cancel.record_cache_hits(hits.load(Ordering::Relaxed) as u64);
    if let Err(e) = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .save()
    {
        eprintln!("无法保存资源校验缓存，下次将重新校验：{e}");
    }
    Ok(())
}

fn download_logging(
    client: &Client,
    paths: &GamePaths,
    version_json: &Value,
    cancel: &CancelToken,
) -> Result<Option<PathBuf>> {
    cancel.check()?;
    let Some(file) = version_json
        .get("logging")
        .and_then(|value| value.get("client"))
        .and_then(|value| value.get("file"))
    else {
        return Ok(None);
    };

    let id = required_str(file, "id")?;
    let filename = id
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .context("invalid logging config id")?;
    let relative = format!("assets/log_configs/{filename}");
    let destination = paths::safe_destination(&paths.runtime_root, &relative)?;
    download_verified(
        client,
        paths,
        &relative,
        required_str(file, "url")?,
        file.get("sha1").and_then(Value::as_str),
        file.get("size").and_then(Value::as_u64),
        DownloadResourceKind::MinecraftMetadata,
        cancel,
    )?;
    cancel.check()?;
    Ok(Some(destination))
}

fn extract_natives(archive_path: &Path, destination: &Path, cancel: &CancelToken) -> Result<()> {
    cancel.check()?;
    let file = File::open(archive_path)
        .with_context(|| format!("open native archive {}", archive_path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .with_context(|| format!("read native archive {}", archive_path.display()))?;
    if archive.len() > MAX_NATIVE_ARCHIVE_ENTRIES {
        bail!(
            "native archive contains too many entries: {} (max {MAX_NATIVE_ARCHIVE_ENTRIES})",
            archive.len()
        );
    }

    let mut declared_total_bytes = 0_u64;
    let mut actual_total_bytes = 0_u64;
    for index in 0..archive.len() {
        cancel.check()?;
        let mut entry = archive
            .by_index(index)
            .with_context(|| format!("read entry {index} from {}", archive_path.display()))?;
        let name = entry.name().to_string();
        if name.ends_with('/') || name.starts_with("META-INF/") {
            continue;
        }

        let relative = Path::new(&name);
        if relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
        {
            bail!("unsafe native archive path: {name}");
        }

        if entry.size() > MAX_NATIVE_FILE_BYTES {
            bail!(
                "native archive entry exceeds the size limit: {name} ({} bytes)",
                entry.size()
            );
        }
        declared_total_bytes = declared_total_bytes
            .checked_add(entry.size())
            .context("native archive size overflow")?;
        if declared_total_bytes > MAX_NATIVE_TOTAL_BYTES {
            bail!(
                "native archive exceeds the total extraction limit ({MAX_NATIVE_TOTAL_BYTES} bytes)"
            );
        }

        let output = paths::safe_destination(destination, &name)?;
        match fs::symlink_metadata(&output) {
            Ok(metadata) if paths::is_link_or_reparse(&metadata) || !metadata.is_file() => {
                bail!("native output is not a regular file: {}", output.display());
            }
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| format!("inspect native {}", output.display()));
            }
        }
        let temporary = native_temp_path(&output)?;
        let entry_result = (|| -> Result<()> {
            let mut output_file = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .with_context(|| format!("create temporary native {}", temporary.display()))?;
            let mut buffer = [0_u8; 64 * 1024];
            let mut written = 0_u64;
            loop {
                cancel.check()?;
                let read = entry
                    .read(&mut buffer)
                    .with_context(|| format!("read native entry {name}"))?;
                if read == 0 {
                    break;
                }
                written = written
                    .checked_add(read as u64)
                    .context("native entry size overflow")?;
                actual_total_bytes = actual_total_bytes
                    .checked_add(read as u64)
                    .context("native archive actual size overflow")?;
                if written > MAX_NATIVE_FILE_BYTES {
                    bail!("native archive entry exceeded the size limit: {name}");
                }
                if actual_total_bytes > MAX_NATIVE_TOTAL_BYTES {
                    bail!(
                        "native archive exceeds the actual extraction limit ({MAX_NATIVE_TOTAL_BYTES} bytes)"
                    );
                }
                output_file
                    .write_all(&buffer[..read])
                    .with_context(|| format!("write native {}", output.display()))?;
            }
            output_file
                .flush()
                .with_context(|| format!("flush native {}", output.display()))?;
            output_file
                .sync_all()
                .with_context(|| format!("sync native {}", output.display()))?;
            drop(output_file);

            if written != entry.size() {
                bail!(
                    "native archive entry size mismatch for {name}: metadata declared {} bytes but {written} were extracted",
                    entry.size()
                );
            }
            commit_native_file(&temporary, &output)?;
            Ok(())
        })();
        if let Err(error) = entry_result {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }
    }

    Ok(())
}

fn commit_native_file(temporary: &Path, output: &Path) -> Result<()> {
    let backup = temporary.with_extension("previous");
    let _ = fs::remove_file(&backup);
    let existed = match fs::symlink_metadata(output) {
        Ok(metadata) if paths::is_link_or_reparse(&metadata) || !metadata.is_file() => {
            bail!("native output is not a regular file: {}", output.display());
        }
        Ok(_) => true,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => {
            return Err(error).with_context(|| format!("inspect native {}", output.display()));
        }
    };

    if existed {
        fs::rename(output, &backup).with_context(|| {
            format!(
                "move existing native {} to {}",
                output.display(),
                backup.display()
            )
        })?;
    }

    match fs::rename(temporary, output) {
        Ok(()) => {
            let _ = fs::remove_file(&backup);
            Ok(())
        }
        Err(error) => {
            let mut message = format!(
                "move native {} to {}",
                temporary.display(),
                output.display()
            );
            if existed && let Err(restore_error) = fs::rename(&backup, output) {
                message.push_str(&format!(
                    "; could not restore the previous native {}: {restore_error}",
                    output.display()
                ));
            }
            Err(error).with_context(|| message)
        }
    }
}

fn native_temp_path(output: &Path) -> Result<PathBuf> {
    let parent = output
        .parent()
        .with_context(|| format!("native output {} has no parent", output.display()))?;
    let name = output
        .file_name()
        .and_then(|name| name.to_str())
        .with_context(|| format!("native output {} has no file name", output.display()))?;
    let counter = NATIVE_TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(
        ".{name}.mossbridge-{}-{counter}.part",
        std::process::id()
    )))
}

fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing string field {key}"))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn download_verified(
    client: &Client,
    paths: &GamePaths,
    relative: &str,
    url: &str,
    expected_sha1: Option<&str>,
    size: Option<u64>,
    resource: DownloadResourceKind,
    cancel: &CancelToken,
) -> Result<PathBuf> {
    download_verified_digest(
        client,
        paths,
        relative,
        url,
        expected_sha1,
        size,
        resource,
        cancel,
    )
    .map(|(path, _)| path)
}

#[allow(clippy::too_many_arguments)]
fn download_verified_digest(
    client: &Client,
    paths: &GamePaths,
    relative: &str,
    url: &str,
    expected_sha1: Option<&str>,
    size: Option<u64>,
    resource: DownloadResourceKind,
    cancel: &CancelToken,
) -> Result<(PathBuf, String)> {
    cancel.check()?;
    let destination = paths::safe_destination(&paths.runtime_root, relative)?;
    let expected_sha1 = expected_sha1.with_context(|| {
        format!("Minecraft 文件 {relative} 的元数据缺少 SHA-1；已拒绝无摘要下载")
    })?;

    let sources = crate::game_sources::sources_for(url, size);
    let mut item = DownloadItem::new(&paths.runtime_root, relative, resource)
        .resumable()
        .with_sha1(expected_sha1)
        .with_timeout(Duration::from_secs(
            if size.is_some_and(|n| n < 1_048_576) {
                20
            } else {
                120
            },
        ))
        .with_retries(if sources.len() > 1 { 0 } else { 2 });
    for source in sources {
        item = item.with_source(source);
    }
    if let Some(size) = size.filter(|size| *size > 0) {
        item = item.with_size(size);
    }

    let result = download::download(client, &item, cancel, |_| {});
    crate::game_sources::record_download(url, &result);
    let report = result.map_err(map_download_error)?;
    Ok((destination, report.sha256))
}

fn map_download_error(error: download::DownloadError) -> anyhow::Error {
    if error.code() == TaskErrorCode::Cancelled {
        task_failure(TaskErrorCode::Cancelled, "Minecraft 下载已取消")
    } else {
        anyhow::Error::new(error)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GameInstallStatus, LocalVersionState, begin_game_install, commit_native_file,
        download_verified, extract_natives, fail_game_install, finish_game_install,
        local_version_installation_state, mark_version_complete, maven_relative_path,
        merge_version_json, read_game_install_status, validate_version_id,
    };
    use crate::paths::GamePaths;
    use crate::task::{CancelToken, is_cancelled_error};
    use serde_json::json;
    use std::fs::{self, File};
    use std::io::Write;
    use std::time::{SystemTime, UNIX_EPOCH};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    #[test]
    fn merges_loader_version_with_its_parent() {
        let parent = json!({
            "id": "1.21.1",
            "mainClass": "net.minecraft.client.main.Main",
            "downloads": { "client": { "url": "https://example.invalid/client.jar" } },
            "arguments": {
                "jvm": ["-cp", "${classpath}"],
                "game": ["--username", "${auth_player_name}"]
            },
            "libraries": [
                { "name": "example:parent:1" },
                { "name": "example:shared:1", "marker": "parent" }
            ]
        });
        let child = json!({
            "id": "neoforge-21.1.268",
            "inheritsFrom": "1.21.1",
            "mainClass": "cpw.mods.bootstraplauncher.BootstrapLauncher",
            "arguments": {
                "jvm": ["-DlibraryDirectory=${library_directory}"],
                "game": ["--launchTarget", "forgeclient"]
            },
            "libraries": [
                { "name": "example:shared:1", "marker": "child" },
                { "name": "example:loader:2" }
            ]
        });

        let merged = merge_version_json(parent, child);
        assert_eq!(merged["id"], "neoforge-21.1.268");
        assert_eq!(
            merged["mainClass"],
            "cpw.mods.bootstraplauncher.BootstrapLauncher"
        );
        assert!(merged.get("inheritsFrom").is_none());
        assert_eq!(
            merged["downloads"]["client"]["url"],
            "https://example.invalid/client.jar"
        );
        let libraries = merged["libraries"].as_array().unwrap();
        assert_eq!(libraries.len(), 3);
        assert_eq!(libraries[1]["marker"], "child");
        assert_eq!(libraries[2]["name"], "example:loader:2");
        assert_eq!(merged["arguments"]["jvm"].as_array().unwrap().len(), 3);
        assert_eq!(merged["arguments"]["game"].as_array().unwrap().len(), 4);
    }

    #[test]
    fn asset_cache_survives_new_tasks_and_repairs_force_full_validation() {
        let dir = tempfile::tempdir().unwrap();
        let paths = GamePaths::new(dir.path());
        paths.ensure().unwrap();
        let source = dir.path().join("fixture");
        fs::write(&source, b"synthetic").unwrap();
        let hash = crate::http::sha1_file(&source).unwrap();
        let dest = paths
            .assets_dir()
            .join("objects")
            .join(&hash[..2])
            .join(&hash);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::rename(&source, &dest).unwrap();
        let index = serde_json::json!({"objects":{"first":{"hash":hash,"size":9},"duplicate":{"hash":hash,"size":9}}});
        let registry = crate::TaskRegistry::new(8);
        let client = crate::http::client().unwrap();
        let run = |kind: &str| {
            let job = registry.start(kind);
            super::download_assets(&client, &paths, &index, &job.context().cancel_token()).unwrap();
            let hits = job.task().snapshot().recovery.cached_files;
            job.complete();
            hits
        };
        assert_eq!(run("game-install"), 0);
        assert_eq!(run("game-launch"), 1);
        assert_eq!(run("prepare-game"), 1);
        assert_eq!(run("game-install"), 0);
        fs::write(
            dir.path().join(".mossbridge/asset-integrity-v1.json"),
            b"broken",
        )
        .unwrap();
        assert_eq!(run("game-launch"), 0);
        assert_eq!(run("game-launch"), 1);
        let modified =
            std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        std::fs::OpenOptions::new()
            .write(true)
            .open(&dest)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(run("game-launch"), 0);
    }

    #[test]
    fn pre_cancelled_version_install_stops_before_network_access() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-version-cancel-{}-{unique}",
            std::process::id()
        ));
        let paths = GamePaths::new(root.clone());
        let client = crate::http::client().expect("build reqwest client");
        let cancel = CancelToken::new();
        cancel.cancel();

        let error = super::install_version_with_control(&client, &paths, "1.21.1", &cancel)
            .expect_err("pre-cancelled install must stop");

        assert!(is_cancelled_error(&error));
        assert!(!root.exists(), "pre-cancelled install created files");
    }

    #[test]
    fn rejects_required_downloads_without_a_digest() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-version-missing-digest-{}-{unique}",
            std::process::id()
        ));
        let paths = GamePaths::new(root.clone());
        let client = crate::http::client().expect("build reqwest client");
        let cancel = CancelToken::new();

        let error = download_verified(
            &client,
            &paths,
            "client.jar",
            "https://example.invalid/client.jar",
            None,
            None,
            crate::download::DownloadResourceKind::MinecraftMetadata,
            &cancel,
        )
        .expect_err("missing digests must fail closed");

        assert!(format!("{error:#}").contains("缺少 SHA-1"));
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn rejects_version_directory_traversal() {
        assert!(validate_version_id("neoforge-21.1.268").is_ok());
        assert!(validate_version_id("../outside").is_err());
        assert!(validate_version_id("a/b").is_err());
        assert!(validate_version_id("").is_err());
    }

    #[test]
    fn rejects_library_artifact_path_traversal() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-version-artifact-{}-{unique}",
            std::process::id()
        ));
        let paths = GamePaths::new(root.clone());
        let client = crate::http::client().expect("build reqwest client");
        let cancel = CancelToken::new();
        let artifact = json!({
            "path": "../outside.jar",
            "url": "https://example.invalid/outside.jar",
            "sha1": "0000000000000000000000000000000000000000"
        });

        let error = super::download_artifact(&client, &paths, &artifact, &cancel)
            .expect_err("artifact path traversal must be rejected");

        assert!(format!("{error:#}").contains("安全"));
        assert!(!root.join("outside.jar").exists());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn resolves_fabric_and_quilt_maven_coordinates() {
        assert_eq!(
            maven_relative_path("net.fabricmc:fabric-loader:0.16.14").unwrap(),
            Some("net/fabricmc/fabric-loader/0.16.14/fabric-loader-0.16.14.jar".to_string())
        );
        assert_eq!(
            maven_relative_path("org.quiltmc:quilt-loader:0.30.2").unwrap(),
            Some("org/quiltmc/quilt-loader/0.30.2/quilt-loader-0.30.2.jar".to_string())
        );
        assert_eq!(
            maven_relative_path("net.fabricmc:fabric-loader:0.16.14:src@zip").unwrap(),
            Some("net/fabricmc/fabric-loader/0.16.14/fabric-loader-0.16.14-src.zip".to_string())
        );
        assert_eq!(maven_relative_path("missing-parts").unwrap(), None);
        assert!(maven_relative_path("net.fabricmc:fabric-loader:../bad").is_err());
    }

    #[test]
    fn extracts_native_entries_only_into_the_destination() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-native-extract-{}-{unique}",
            std::process::id()
        ));
        let natives = root.join("natives");
        fs::create_dir_all(&natives).expect("create natives");
        let archive_path = root.join("native.zip");
        let file = File::create(&archive_path).expect("create archive");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer
            .start_file("dll/example.dll", options)
            .expect("start native entry");
        writer.write_all(b"native payload").expect("write native");
        writer.finish().expect("finish archive");

        let cancel = CancelToken::new();
        extract_natives(&archive_path, &natives, &cancel).expect("extract native");
        assert_eq!(
            fs::read(natives.join("dll/example.dll")).expect("read native"),
            b"native payload"
        );
        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn cancelled_native_extraction_stops_before_writing() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-native-cancel-{}-{unique}",
            std::process::id()
        ));
        let natives = root.join("natives");
        fs::create_dir_all(&natives).expect("create natives");
        let archive_path = root.join("native.zip");
        let file = File::create(&archive_path).expect("create archive");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer
            .start_file("example.dll", options)
            .expect("start native entry");
        writer.write_all(b"native payload").expect("write native");
        writer.finish().expect("finish archive");

        let cancel = CancelToken::new();
        cancel.cancel();
        let error = extract_natives(&archive_path, &natives, &cancel)
            .expect_err("cancelled extraction must stop");
        assert!(is_cancelled_error(&error));
        assert!(!natives.join("example.dll").exists());

        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn native_commit_preserves_the_previous_file_when_replacement_fails() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-native-commit-{}-{unique}",
            std::process::id()
        ));
        let natives = root.join("natives");
        fs::create_dir_all(&natives).expect("create natives");
        let output = natives.join("example.dll");
        fs::write(&output, b"previous native").expect("write previous native");
        let missing_temporary = natives.join(".example.dll.missing.part");

        let error = commit_native_file(&missing_temporary, &output)
            .expect_err("missing staged native must not commit");

        assert!(format!("{error:#}").contains("move native"));
        assert_eq!(
            fs::read(&output).expect("read previous native"),
            b"previous native"
        );
        assert!(
            !output
                .with_file_name(".example.dll.missing.previous")
                .exists()
        );
        fs::remove_dir_all(root).expect("remove root");
    }

    #[cfg(windows)]
    #[test]
    fn rejects_native_entries_through_a_symlinked_parent() {
        use std::os::windows::fs::symlink_dir;

        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-native-symlink-{}-{unique}",
            std::process::id()
        ));
        let natives = root.join("natives");
        let outside = root.join("outside");
        fs::create_dir_all(&natives).expect("create natives");
        fs::create_dir_all(&outside).expect("create outside");
        if symlink_dir(&outside, natives.join("dll")).is_err() {
            let _ = fs::remove_dir_all(root);
            return;
        }

        let archive_path = root.join("native.zip");
        let file = File::create(&archive_path).expect("create archive");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer
            .start_file("dll/escape.dll", options)
            .expect("start native entry");
        writer.write_all(b"must not escape").expect("write native");
        writer.finish().expect("finish archive");

        let cancel = CancelToken::new();
        let error = extract_natives(&archive_path, &natives, &cancel)
            .expect_err("symlinked native parent must be rejected");
        assert!(format!("{error:#}").contains("符号链接"));
        assert!(!outside.join("escape.dll").exists());

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn lightweight_install_state_requires_json_jar_and_asset_index() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-version-state-{}-{unique}",
            std::process::id()
        ));
        let paths = GamePaths::new(root.clone());
        paths.ensure().expect("create game paths");
        let version_id = "1.21.1";
        let version_dir = paths.version_dir(version_id);
        fs::create_dir_all(&version_dir).expect("create version directory");
        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Missing
        );

        fs::write(
            paths.version_json(version_id),
            serde_json::to_vec(&json!({"assetIndex": {"id": "17"}})).unwrap(),
        )
        .expect("write version JSON");
        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Incomplete
        );

        fs::write(paths.version_jar(version_id), b"jar").expect("write client jar");
        fs::create_dir_all(paths.asset_indexes_dir()).expect("create asset indexes");
        fs::write(paths.asset_indexes_dir().join("17.json"), b"{}").expect("write asset index");
        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Ready
        );

        mark_version_complete(&paths, version_id).expect("write completion marker");
        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Ready
        );
        fs::write(version_dir.join(super::VERSION_COMPLETE_MARKER), "wrong\n")
            .expect("write wrong marker");
        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Incomplete
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn regression_invalid_metadata_never_marks_a_nonempty_jar_ready() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-invalid-profile-{}-{unique}",
            std::process::id()
        ));
        let paths = GamePaths::new(root.clone());
        let id = "1.21.1";
        fs::create_dir_all(paths.version_dir(id)).unwrap();
        fs::write(paths.version_jar(id), b"jar").unwrap();
        for profile in [
            json!(null),
            json!([]),
            json!("broken"),
            json!({}),
            json!({"id":42}),
            json!({"id":"1.21.2"}),
            json!({"id":id,"downloads":null}),
            json!({"id":id,"downloads":{"client":"broken"}}),
            json!({"id":id,"downloads":{"client":{"size":0}}}),
            json!({"id":id,"assetIndex":[]}),
            json!({"id":id,"assetIndex":{}}),
            json!({"id":id,"assetIndex":{"id":false}}),
            json!({"id":id,"assetIndex":{"id":"../outside"}}),
        ] {
            fs::write(paths.version_json(id), profile.to_string()).unwrap();
            assert_eq!(
                local_version_installation_state(&paths, id).unwrap(),
                LocalVersionState::Incomplete,
                "{profile}"
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn client_jar_declared_size_is_checked_without_hashing() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-version-size-{}-{unique}",
            std::process::id()
        ));
        let paths = GamePaths::new(root.clone());
        paths.ensure().expect("create game paths");
        let version_id = "1.21.1";
        fs::create_dir_all(paths.version_dir(version_id)).expect("create version directory");
        fs::write(
            paths.version_json(version_id),
            serde_json::to_vec(&json!({
                "id": version_id,
                "downloads": {"client": {"size": 5000}}
            }))
            .unwrap(),
        )
        .expect("write version JSON");

        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Incomplete
        );
        fs::write(paths.version_jar(version_id), b"").expect("write empty jar");
        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Incomplete
        );
        fs::write(paths.version_jar(version_id), vec![0; 1]).expect("write short jar");
        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Incomplete
        );
        fs::write(paths.version_jar(version_id), vec![0; 6000]).expect("write long jar");
        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Incomplete
        );
        fs::write(paths.version_jar(version_id), vec![0; 5000]).expect("write exact jar");
        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Ready
        );

        fs::write(
            paths.version_json(version_id),
            serde_json::to_vec(&json!({"id": version_id})).unwrap(),
        )
        .expect("write legacy version JSON");
        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Ready
        );

        fs::write(
            paths.version_json(version_id),
            serde_json::to_vec(&json!({
                "id": version_id,
                "downloads": {"client": {"size": "5000"}}
            }))
            .unwrap(),
        )
        .expect("write invalid size JSON");
        assert_eq!(
            local_version_installation_state(&paths, version_id).unwrap(),
            LocalVersionState::Incomplete
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn game_install_markers_distinguish_failed_and_finished_states() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let parent = std::env::temp_dir().join(format!(
            "mossbridge-game-state-{}-{unique}",
            std::process::id()
        ));
        let state_a = parent.join("instance-a");
        let state_b = parent.join("instance-b");
        fs::create_dir_all(&state_a).expect("create A state");
        fs::create_dir_all(&state_b).expect("create B state");

        begin_game_install(&state_a, "instance-a").expect("begin A");
        assert_eq!(
            read_game_install_status(&state_a, "instance-a").unwrap(),
            Some(GameInstallStatus::Installing)
        );
        assert_eq!(
            read_game_install_status(&state_b, "instance-b").unwrap(),
            None
        );

        fail_game_install(&state_a, "instance-a").expect("fail A");
        assert_eq!(
            read_game_install_status(&state_a, "instance-a").unwrap(),
            Some(GameInstallStatus::Failed)
        );
        assert_eq!(
            read_game_install_status(&state_b, "instance-b").unwrap(),
            None
        );

        begin_game_install(&state_b, "instance-b").expect("begin B");
        finish_game_install(&state_b, "instance-b").expect("finish B");
        assert_eq!(
            read_game_install_status(&state_b, "instance-b").unwrap(),
            None
        );
        assert_eq!(
            read_game_install_status(&state_a, "instance-a").unwrap(),
            Some(GameInstallStatus::Failed)
        );

        fs::write(
            state_a.join(super::GAME_INSTALL_STATE_RELATIVE_PATH),
            b"mossbridge-game-install-v2\ninstance-a\ninstalling\n0\n",
        )
        .expect("write previous-process marker");
        assert_eq!(
            read_game_install_status(&state_a, "instance-a").unwrap(),
            Some(GameInstallStatus::Interrupted)
        );

        fs::write(
            state_a.join(super::GAME_INSTALL_STATE_RELATIVE_PATH),
            b"mossbridge-game-install-v1\ninstalling\n0\n",
        )
        .expect("write legacy marker");
        assert_eq!(
            read_game_install_status(&state_a, "instance-a").unwrap(),
            None,
            "unscoped legacy markers must not be assigned to an instance"
        );

        begin_game_install(&state_a, "instance-a").expect("restart A");
        finish_game_install(&state_a, "instance-a").expect("finish A");
        assert_eq!(
            read_game_install_status(&state_a, "instance-a").unwrap(),
            None
        );

        let _ = fs::remove_dir_all(parent);
    }
}
