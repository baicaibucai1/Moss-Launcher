use crate::download::{
    self, DownloadItem, DownloadResourceKind, DownloadSource, DownloadSourceKind,
};
use crate::http;
use crate::java::{JavaRuntime, inspect_java};
use crate::task::{CancelToken, TaskCancelled, TaskErrorCode};
use anyhow::{Context, Result, bail};
use mossbridge_protocol::validate_relative_path;
use serde::Deserialize;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;
use zip::ZipArchive;

const ADOPTIUM_ASSETS_API: &str = "https://api.adoptium.net/v3/assets/latest";
const TUNA_ADOPTIUM_MIRROR: &str = "https://mirrors.tuna.tsinghua.edu.cn/Adoptium";
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_EXTRACTED_BYTES: u64 = 768 * 1024 * 1024;
const MAX_ARCHIVE_ENTRIES: usize = 20_000;
const MAX_JAVA_SCAN_DEPTH: usize = 5;

#[derive(Debug, Deserialize)]
struct AdoptiumAsset {
    binary: AdoptiumBinary,
}

#[derive(Debug, Deserialize)]
struct AdoptiumBinary {
    os: String,
    architecture: String,
    image_type: String,
    package: AdoptiumPackage,
}

#[derive(Debug, Deserialize)]
struct AdoptiumPackage {
    name: String,
    link: String,
    size: u64,
    checksum: Option<String>,
}

pub fn install_temurin_jre<F>(install_root: &Path, major: u32, progress: F) -> Result<JavaRuntime>
where
    F: FnMut(u64, u64),
{
    install_temurin_jre_with_control(install_root, major, &CancelToken::new(), progress)
}

pub fn install_temurin_jre_with_control<F>(
    install_root: &Path,
    major: u32,
    cancel: &CancelToken,
    mut progress: F,
) -> Result<JavaRuntime>
where
    F: FnMut(u64, u64),
{
    if !cfg!(all(windows, target_arch = "x86_64")) {
        bail!("automatic Java installation is currently supported on Windows x64 only");
    }
    cancel.check()?;

    let runtime_root = install_root.join("runtime");
    crate::paths::safe_absolute_directory(&runtime_root)
        .with_context(|| format!("create Java runtime directory {}", runtime_root.display()))?;
    let destination = runtime_root.join(format!("temurin-{major}"));
    let destination_java = destination.join("bin").join(java_executable());
    if let Ok(runtime) = inspect_java(&destination_java)
        && runtime.major >= major
    {
        return Ok(runtime);
    }

    let client = http::client_with_timeout(Duration::from_secs(30 * 60))?;
    let asset = fetch_latest_asset(&client, major, cancel)?;
    let checksum = asset
        .binary
        .package
        .checksum
        .as_deref()
        .context("Adoptium did not return a SHA-256 checksum")?;
    validate_sha256(checksum)?;
    if asset.binary.package.size == 0 || asset.binary.package.size > MAX_ARCHIVE_BYTES {
        bail!(
            "Adoptium Java archive size is outside the supported range: {} bytes",
            asset.binary.package.size
        );
    }
    let download_urls = download_urls(&asset.binary.package, major)?;

    let unique = unique_suffix();
    let archive_name = format!(".temurin-{major}-{unique}.zip");
    let archive = runtime_root.join(&archive_name);
    let staging = runtime_root.join(format!(".temurin-{major}-extract-{unique}"));
    let mut item = DownloadItem::new(
        &runtime_root,
        &archive_name,
        DownloadResourceKind::JavaRuntime,
    )
    .with_size(asset.binary.package.size)
    .with_sha256(checksum)
    .with_timeout(Duration::from_secs(30 * 60))
    .with_retries(1)
    .with_max_bytes(MAX_ARCHIVE_BYTES)
    .with_overwrite(false);
    for (index, url) in download_urls.iter().enumerate() {
        item = item.with_source(DownloadSource::new(
            url,
            if index == 0 {
                DownloadSourceKind::Mirror
            } else {
                DownloadSourceKind::Official
            },
        ));
    }
    let download_result = download::download(&client, &item, cancel, |update| {
        progress(update.completed_bytes, update.total_bytes);
    })
    .map_err(|error| {
        if error.code() == TaskErrorCode::Cancelled {
            anyhow::Error::new(TaskCancelled).context("Java runtime download was cancelled")
        } else {
            anyhow::Error::new(error)
        }
    });
    if let Err(error) = download_result {
        let _ = fs::remove_file(&archive);
        return Err(error);
    }

    let install_result = (|| -> Result<JavaRuntime> {
        cancel.check()?;
        crate::paths::safe_absolute_directory(&staging)
            .with_context(|| format!("create Java extraction directory {}", staging.display()))?;
        extract_archive_with_control(&archive, &staging, Some(cancel))?;
        let java_home = unique_java_home(&staging, major)?;
        cancel.check()?;
        replace_runtime(&java_home, &destination, major)?;
        let runtime = inspect_java(&destination.join("bin").join(java_executable()))
            .context("verify installed Java runtime")?;
        if runtime.major < major {
            bail!(
                "installed Java runtime is too old: Java {} (need {major}+)",
                runtime.major
            );
        }
        Ok(runtime)
    })();

    let _ = fs::remove_file(&archive);
    let _ = fs::remove_dir_all(&staging);
    install_result
}

fn fetch_latest_asset(
    client: &reqwest::blocking::Client,
    major: u32,
    cancel: &CancelToken,
) -> Result<AdoptiumAsset> {
    let url = format!("{ADOPTIUM_ASSETS_API}/{major}/hotspot");
    cancel.check()?;
    let assets = client
        .get(&url)
        .query(&[
            ("architecture", "x64"),
            ("image_type", "jre"),
            ("os", "windows"),
            ("vendor", "eclipse"),
        ])
        .timeout(Duration::from_secs(30))
        .send()
        .with_context(|| format!("request Adoptium Java metadata from {url}"))?
        .error_for_status()
        .context("Adoptium Java metadata request failed")?
        .json::<Vec<AdoptiumAsset>>()
        .context("parse Adoptium Java metadata")?;
    cancel.check()?;

    assets
        .into_iter()
        .find(|asset| {
            asset.binary.os == "windows"
                && asset.binary.architecture == "x64"
                && asset.binary.image_type == "jre"
                && asset
                    .binary
                    .package
                    .name
                    .to_ascii_lowercase()
                    .ends_with(".zip")
        })
        .context("Adoptium did not return a Windows x64 JRE zip")
}

fn download_urls(package: &AdoptiumPackage, major: u32) -> Result<Vec<String>> {
    if package.name.contains(['/', '\\']) {
        bail!("Adoptium returned an invalid Java archive name");
    }
    let official =
        Url::parse(&package.link).context("Adoptium returned an invalid Java archive URL")?;
    if official.scheme() != "https" {
        bail!("Adoptium returned a non-HTTPS Java archive URL");
    }

    let mirror = format!(
        "{TUNA_ADOPTIUM_MIRROR}/{major}/jre/x64/windows/{}",
        package.name
    );
    Ok(vec![mirror, official.to_string()])
}

#[cfg(test)]
fn extract_archive(archive_path: &Path, destination: &Path) -> Result<()> {
    extract_archive_with_control(archive_path, destination, None)
}

fn extract_archive_with_control(
    archive_path: &Path,
    destination: &Path,
    cancel: Option<&CancelToken>,
) -> Result<()> {
    let file = File::open(archive_path)
        .with_context(|| format!("open Java archive {}", archive_path.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("read Java archive {}", archive_path.display()))?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        bail!("Java archive contains too many entries");
    }

    let mut total_bytes = 0_u64;
    for index in 0..archive.len() {
        if cancel.is_some_and(CancelToken::is_cancelled) {
            return Err(anyhow::Error::new(TaskCancelled));
        }
        let entry = archive
            .by_index(index)
            .with_context(|| format!("read Java archive entry {index}"))?;
        let name = entry.name().to_string();
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            bail!("Java archive contains a symbolic link: {name}");
        }
        validate_relative_path(&name, "Java archive entry", entry.is_dir())?;
        let output = destination.join(name.trim_end_matches('/'));
        if entry.is_dir() {
            fs::create_dir_all(&output)
                .with_context(|| format!("create Java directory {}", output.display()))?;
            continue;
        }

        let declared_size = entry.size();
        total_bytes = total_bytes
            .checked_add(declared_size)
            .context("Java archive extracted size overflow")?;
        if total_bytes > MAX_EXTRACTED_BYTES {
            bail!("Java archive exceeds the extracted size limit");
        }
        if let Some(parent) = output.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create Java directory {}", parent.display()))?;
        }
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&output)
            .with_context(|| format!("create Java file {}", output.display()))?;
        let limit = declared_size
            .checked_add(1)
            .context("Java archive entry size overflow")?;
        let mut limited = entry.take(limit);
        let mut copied = 0_u64;
        let mut buffer = [0_u8; 64 * 1024];
        loop {
            if cancel.is_some_and(CancelToken::is_cancelled) {
                return Err(anyhow::Error::new(TaskCancelled));
            }
            let read = limited
                .read(&mut buffer)
                .with_context(|| format!("extract Java file {}", output.display()))?;
            if read == 0 {
                break;
            }
            file.write_all(&buffer[..read])
                .with_context(|| format!("write Java file {}", output.display()))?;
            copied = copied
                .checked_add(read as u64)
                .context("Java archive extracted size overflow")?;
        }
        if copied != declared_size {
            bail!("Java archive entry size mismatch: {name}");
        }
        file.flush()
            .with_context(|| format!("flush Java file {}", output.display()))?;
    }
    Ok(())
}

fn unique_java_home(staging: &Path, minimum_major: u32) -> Result<PathBuf> {
    let mut homes = Vec::new();
    collect_java_homes(staging, 0, &mut homes)?;
    if homes.is_empty() {
        bail!("Java archive does not contain bin/{}", java_executable());
    }

    let mut matching = Vec::new();
    for home in homes {
        let java = home.join("bin").join(java_executable());
        if let Ok(runtime) = inspect_java(&java)
            && runtime.major >= minimum_major
        {
            matching.push(home);
        }
    }
    match matching.as_slice() {
        [] => bail!("Java archive does not contain a Java {minimum_major}+ runtime"),
        [home] => Ok(home.clone()),
        _ => bail!("Java archive contains multiple Java runtimes"),
    }
}

fn collect_java_homes(directory: &Path, depth: usize, homes: &mut Vec<PathBuf>) -> Result<()> {
    if depth > MAX_JAVA_SCAN_DEPTH {
        return Ok(());
    }
    if directory.join("bin").join(java_executable()).is_file() {
        homes.push(directory.to_path_buf());
        return Ok(());
    }

    let mut children = Vec::new();
    for entry in fs::read_dir(directory)
        .with_context(|| format!("read Java extraction directory {}", directory.display()))?
    {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            children.push(entry.path());
        }
    }
    children.sort();
    for child in children {
        collect_java_homes(&child, depth + 1, homes)?;
    }
    Ok(())
}

fn replace_runtime(java_home: &Path, destination: &Path, minimum_major: u32) -> Result<()> {
    let backup = destination.with_extension(format!("backup-{}", unique_suffix()));
    let had_existing = destination.exists();
    if had_existing {
        fs::rename(destination, &backup).with_context(|| {
            format!(
                "move existing Java runtime {} to {}",
                destination.display(),
                backup.display()
            )
        })?;
    }

    if let Err(error) = fs::rename(java_home, destination) {
        if had_existing {
            let _ = fs::rename(&backup, destination);
        }
        return Err(error)
            .with_context(|| format!("move Java runtime to {}", destination.display()));
    }

    if let Ok(runtime) = inspect_java(&destination.join("bin").join(java_executable()))
        && runtime.major >= minimum_major
    {
        let _ = fs::remove_dir_all(&backup);
        return Ok(());
    }

    let _ = fs::remove_dir_all(destination);
    if had_existing {
        let _ = fs::rename(&backup, destination);
    }
    bail!("installed Java runtime could not be verified")
}

fn validate_sha256(value: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("Adoptium returned an invalid SHA-256 checksum");
    }
    Ok(())
}

fn unique_suffix() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    format!("{}-{nanos}", std::process::id())
}

fn java_executable() -> &'static str {
    if cfg!(windows) { "java.exe" } else { "java" }
}

#[cfg(test)]
mod tests {
    use super::{AdoptiumAsset, AdoptiumPackage, download_urls, extract_archive, validate_sha256};
    use serde_json::json;
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    fn temporary_directory(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mossbridge-java-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn parses_adoptium_asset_metadata() {
        let asset: AdoptiumAsset = serde_json::from_value(json!({
            "release_name": "jdk-21.0.13.1+2",
            "binary": {
                "os": "windows",
                "architecture": "x64",
                "image_type": "jre",
                "package": {
                    "name": "OpenJDK21U-jre_x64_windows_hotspot_21.0.13.1_2.zip",
                    "link": "https://example.com/java.zip",
                    "size": 49108427,
                    "checksum": "e15ee1e54a5a3b38027a09cedfa87bc3348d7dd3ce50866dd3d9671d7fffc6c1"
                }
            }
        }))
        .unwrap();

        assert_eq!(asset.binary.package.size, 49_108_427);
        assert!(asset.binary.package.name.ends_with(".zip"));
    }

    #[test]
    fn validates_sha256_metadata() {
        assert!(validate_sha256(&"a".repeat(64)).is_ok());
        assert!(validate_sha256("abc").is_err());
        assert!(validate_sha256(&"z".repeat(64)).is_err());
    }

    #[test]
    fn prefers_the_mirror_before_the_official_release() {
        let package = AdoptiumPackage {
            name: "OpenJDK21U-jre_x64_windows_hotspot_21.0.13.1_2.zip".to_string(),
            link: "https://github.com/adoptium/temurin21-binaries/releases/download/test.zip"
                .to_string(),
            size: 49_108_427,
            checksum: Some("a".repeat(64)),
        };

        let urls = download_urls(&package, 21).unwrap();
        assert!(urls[0].starts_with("https://mirrors.tuna.tsinghua.edu.cn/Adoptium/21/"));
        assert!(urls[1].starts_with("https://github.com/"));
    }

    #[test]
    fn rejects_archive_path_traversal() {
        let root = temporary_directory("zip-slip");
        let archive_path = root.join("bad.zip");
        let file = File::create(&archive_path).unwrap();
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer.start_file("../escape.txt", options).unwrap();
        writer.write_all(b"nope").unwrap();
        writer.finish().unwrap();

        let staging = root.join("staging");
        fs::create_dir_all(&staging).unwrap();
        let error = extract_archive(&archive_path, &staging).expect_err("reject zip traversal");

        assert!(format!("{error:#}").contains("非法路径段"));
        assert!(!root.join("escape.txt").exists());
        fs::remove_dir_all(root).unwrap();
    }
}
