use crate::paths;
use crate::server_status::parse_server_address;
use crate::{LoaderKind, LoaderRef};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const INSTANCE_MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const INSTANCE_MANIFEST_DIR: &str = ".mossbridge";
pub const INSTANCE_MANIFEST_FILE: &str = "instance.json";
pub const INSTANCE_MANIFEST_RELATIVE_PATH: &str = ".mossbridge/instance.json";

const MAX_MANIFEST_BYTES: u64 = 1024 * 1024;
const MAX_NAME_CHARS: usize = 80;
const MAX_ARGUMENT_BYTES: usize = 8192;
const MAX_ARGUMENTS: usize = 256;

fn default_schema_version() -> u32 {
    INSTANCE_MANIFEST_SCHEMA_VERSION
}

fn default_memory_mb() -> u32 {
    4096
}

fn default_auto_join() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum IsolationMode {
    Shared,
    #[default]
    Modded,
    Full,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceJavaConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub major: Option<u32>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub minecraft_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader: Option<LoaderRef>,
    #[serde(default)]
    pub server: String,
    #[serde(default = "default_auto_join")]
    pub auto_join: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default)]
    pub java: InstanceJavaConfig,
    #[serde(default = "default_memory_mb")]
    pub memory_mb: u32,
    #[serde(default)]
    pub jvm_args: Vec<String>,
    #[serde(default)]
    pub game_args: Vec<String>,
    #[serde(default)]
    pub isolation: IsolationMode,
    #[serde(default)]
    pub managed_files_version: u64,
    pub created_at: u64,
    pub updated_at: u64,
}

impl InstanceManifest {
    pub fn new(
        id: impl Into<String>,
        name: impl Into<String>,
        minecraft_version: impl Into<String>,
        server: impl Into<String>,
    ) -> Self {
        let now = unix_seconds();
        Self {
            schema_version: INSTANCE_MANIFEST_SCHEMA_VERSION,
            id: id.into(),
            name: name.into(),
            minecraft_version: minecraft_version.into(),
            loader: None,
            server: server.into(),
            auto_join: true,
            account: None,
            java: InstanceJavaConfig::default(),
            memory_mb: default_memory_mb(),
            jvm_args: Vec::new(),
            game_args: Vec::new(),
            isolation: IsolationMode::Modded,
            managed_files_version: 0,
            created_at: now,
            updated_at: now,
        }
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != INSTANCE_MANIFEST_SCHEMA_VERSION {
            bail!(
                "unsupported instance manifest schema version {}; expected {}",
                self.schema_version,
                INSTANCE_MANIFEST_SCHEMA_VERSION
            );
        }
        validate_id(&self.id)?;
        validate_name(&self.name)?;
        crate::version_catalog::validate_version_id(&self.minecraft_version)?;
        if self.minecraft_version.len() > 64 {
            bail!("Minecraft 版本过长");
        }
        if self.server.trim().is_empty() {
            if self.auto_join {
                bail!("实例 manifest 启用自动加入时必须提供服务器地址");
            }
        } else {
            parse_server_address(&self.server).context("实例 manifest 中的服务器地址无效")?;
        }
        if let Some(loader) = &self.loader {
            if loader.kind == LoaderKind::Vanilla {
                bail!("实例 manifest 不应保存 Vanilla 加载器引用");
            }
            validate_component(&loader.version, "加载器版本")?;
        }
        if let Some(account) = self.account.as_deref() {
            validate_text(account, "账户引用", 1024)?;
        }
        if let Some(path) = self.java.path.as_deref() {
            validate_text(path, "Java 路径", 4096)?;
        }
        if self.memory_mb < 512 || self.memory_mb > 1024 * 1024 {
            bail!("实例内存配置超出允许范围");
        }
        validate_arguments(&self.jvm_args, "JVM 参数")?;
        validate_arguments(&self.game_args, "游戏参数")?;
        Ok(())
    }

    pub fn touch(&mut self) {
        self.updated_at = unix_seconds();
    }
}

pub fn read_instance_manifest(instance_root: &Path) -> Result<InstanceManifest> {
    let path = instance_manifest_path(instance_root)?;
    let metadata = fs::symlink_metadata(&path)
        .with_context(|| format!("inspect instance manifest {}", path.display()))?;
    if paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
        bail!(
            "instance manifest is not a regular file: {}",
            path.display()
        );
    }
    if metadata.len() > MAX_MANIFEST_BYTES {
        bail!("instance manifest is too large: {}", path.display());
    }
    let bytes =
        fs::read(&path).with_context(|| format!("read instance manifest {}", path.display()))?;
    let manifest: InstanceManifest = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse instance manifest {}", path.display()))?;
    manifest.validate()?;
    Ok(manifest)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InstanceManifestSchemaProbe {
    #[serde(default = "default_schema_version")]
    schema_version: u32,
}

/// Reads only the schema version. Used to distinguish "this manifest was
/// written by a newer Mossbridge" from malformed JSON so recovery never
/// silently overwrites a manifest it does not understand.
pub fn instance_manifest_schema_version(instance_root: &Path) -> Result<Option<u32>> {
    let path = instance_manifest_path(instance_root)?;
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect instance manifest {}", path.display()));
        }
    };
    if paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
        bail!(
            "instance manifest is not a regular file: {}",
            path.display()
        );
    }
    if metadata.len() > MAX_MANIFEST_BYTES {
        bail!("instance manifest is too large: {}", path.display());
    }
    let bytes =
        fs::read(&path).with_context(|| format!("read instance manifest {}", path.display()))?;
    let probe: InstanceManifestSchemaProbe = serde_json::from_slice(&bytes)
        .with_context(|| format!("parse instance manifest schema {}", path.display()))?;
    Ok(Some(probe.schema_version))
}

pub fn write_instance_manifest(instance_root: &Path, manifest: &InstanceManifest) -> Result<()> {
    manifest.validate()?;
    let state_dir = paths::safe_directory(instance_root, INSTANCE_MANIFEST_DIR)?;
    let destination = paths::safe_destination(instance_root, INSTANCE_MANIFEST_RELATIVE_PATH)?;
    let bytes = serde_json::to_vec_pretty(manifest).context("serialize instance manifest")?;
    let temporary = state_dir.join(format!(
        ".{INSTANCE_MANIFEST_FILE}.tmp-{}-{}",
        std::process::id(),
        unix_nanos()
    ));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| format!("create {}", temporary.display()))?;
        file.write_all(&bytes)
            .with_context(|| format!("write {}", temporary.display()))?;
        file.write_all(b"\n")
            .with_context(|| format!("write {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", temporary.display()))?;
        fs::rename(&temporary, &destination).with_context(|| {
            format!("move {} to {}", temporary.display(), destination.display())
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub fn instance_manifest_exists(instance_root: &Path) -> Result<bool> {
    let path = instance_manifest_path(instance_root)?;
    match fs::symlink_metadata(&path) {
        Ok(metadata) if paths::is_link_or_reparse(&metadata) || !metadata.is_file() => {
            bail!(
                "instance manifest is not a regular file: {}",
                path.display()
            );
        }
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).with_context(|| format!("inspect {}", path.display())),
    }
}

pub fn instance_manifest_path(instance_root: &Path) -> Result<PathBuf> {
    if !instance_root.is_absolute() {
        bail!(
            "instance root must be an absolute path: {}",
            instance_root.display()
        );
    }
    let mut current = instance_root.to_path_buf();
    for segment in INSTANCE_MANIFEST_RELATIVE_PATH.split('/') {
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if paths::is_link_or_reparse(&metadata) => {
                bail!(
                    "instance manifest path contains a link: {}",
                    current.display()
                );
            }
            Ok(metadata)
                if current.file_name().and_then(|name| name.to_str())
                    == Some(INSTANCE_MANIFEST_FILE)
                    && !metadata.is_file() =>
            {
                bail!(
                    "instance manifest is not a regular file: {}",
                    current.display()
                );
            }
            Ok(metadata)
                if current.file_name().and_then(|name| name.to_str())
                    != Some(INSTANCE_MANIFEST_FILE)
                    && !metadata.is_dir() =>
            {
                bail!(
                    "instance manifest parent is not a directory: {}",
                    current.display()
                );
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error).with_context(|| {
                    format!("inspect instance manifest path {}", current.display())
                });
            }
        }
    }
    Ok(current)
}

pub fn backup_corrupt_instance_manifest(instance_root: &Path) -> Result<PathBuf> {
    let path = instance_manifest_path(instance_root)?;
    let backup = path.with_extension(format!("json.corrupt-{}", unix_nanos()));
    match fs::rename(&path, &backup) {
        Ok(()) => Ok(backup),
        Err(rename_error) => {
            fs::copy(&path, &backup).with_context(|| {
                format!(
                    "back up corrupt instance manifest {} to {} after rename failed: {rename_error}",
                    path.display(),
                    backup.display()
                )
            })?;
            fs::remove_file(&path)
                .with_context(|| format!("remove corrupt instance manifest {}", path.display()))?;
            Ok(backup)
        }
    }
}

pub fn validate_id(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        bail!("invalid instance id: {value}");
    }
    Ok(())
}

fn validate_name(value: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > MAX_NAME_CHARS {
        bail!("实例名称无效");
    }
    if value.chars().any(char::is_control) {
        bail!("实例名称包含控制字符");
    }
    Ok(())
}

fn validate_component(value: &str, label: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
    {
        bail!("{label}格式无效：{value}");
    }
    Ok(())
}

fn validate_text(value: &str, label: &str, max_bytes: usize) -> Result<()> {
    if value.is_empty() || value.len() > max_bytes || value.chars().any(char::is_control) {
        bail!("{label}格式无效");
    }
    Ok(())
}

fn validate_arguments(values: &[String], label: &str) -> Result<()> {
    if values.len() > MAX_ARGUMENTS {
        bail!("{label}数量过多");
    }
    for value in values {
        if value.len() > MAX_ARGUMENT_BYTES || value.contains('\0') {
            bail!("{label}包含无效内容");
        }
    }
    Ok(())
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

#[cfg(test)]
mod tests {
    use super::{
        INSTANCE_MANIFEST_RELATIVE_PATH, INSTANCE_MANIFEST_SCHEMA_VERSION, InstanceManifest,
        IsolationMode, read_instance_manifest, write_instance_manifest,
    };
    use crate::{LoaderKind, LoaderRef};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mossbridge-instance-manifest-{label}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn manifest() -> InstanceManifest {
        let mut manifest = InstanceManifest::new(
            "instance-1",
            "好友服务器",
            "1.21.1",
            "play.example.com:25565",
        );
        manifest.loader = Some(LoaderRef {
            kind: LoaderKind::NeoForge,
            version: "21.1.268".to_string(),
        });
        manifest.account = Some("server:https://accounts.example.com".to_string());
        manifest.isolation = IsolationMode::Full;
        manifest.jvm_args = vec!["-XX:+UseG1GC".to_string()];
        manifest.game_args = vec!["--demo".to_string()];
        manifest.managed_files_version = 7;
        manifest
    }

    #[test]
    fn manifest_round_trips_with_schema_and_camel_case() {
        let temp = TemporaryDirectory::new("roundtrip");
        let manifest = manifest();

        write_instance_manifest(&temp.0, &manifest).unwrap();
        let loaded = read_instance_manifest(&temp.0).unwrap();

        assert_eq!(loaded, manifest);
        assert_eq!(loaded.schema_version, INSTANCE_MANIFEST_SCHEMA_VERSION);
        let text = fs::read_to_string(temp.0.join(INSTANCE_MANIFEST_RELATIVE_PATH)).unwrap();
        assert!(text.contains("\"minecraftVersion\""));
        assert!(text.contains("\"managedFilesVersion\""));
    }

    #[test]
    fn rejects_unknown_schema_versions() {
        let temp = TemporaryDirectory::new("schema");
        let mut manifest = manifest();
        manifest.schema_version = 99;
        let error = write_instance_manifest(&temp.0, &manifest).unwrap_err();
        assert!(error.to_string().contains("schema version"));
    }

    #[test]
    fn rejects_traversal_ids_and_servers() {
        let temp = TemporaryDirectory::new("invalid");
        let mut invalid_id = manifest();
        invalid_id.id = "../escape".to_string();
        assert!(write_instance_manifest(&temp.0, &invalid_id).is_err());

        let mut invalid_server = manifest();
        invalid_server.server = "https://example.com".to_string();
        assert!(write_instance_manifest(&temp.0, &invalid_server).is_err());
    }

    #[test]
    fn a_regular_instance_can_omit_the_server_when_auto_join_is_disabled() {
        let temp = TemporaryDirectory::new("no-server");
        let mut manifest = manifest();
        manifest.server.clear();
        manifest.auto_join = false;

        write_instance_manifest(&temp.0, &manifest).unwrap();
        let loaded = read_instance_manifest(&temp.0).unwrap();

        assert!(loaded.server.is_empty());
        assert!(!loaded.auto_join);
    }

    #[test]
    fn corrupt_manifest_returns_a_diagnostic_error() {
        let temp = TemporaryDirectory::new("corrupt");
        let path = temp.0.join(INSTANCE_MANIFEST_RELATIVE_PATH);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, b"{broken").unwrap();

        let error = read_instance_manifest(&temp.0).unwrap_err();

        assert!(format!("{error:#}").contains("parse instance manifest"));
    }
}
