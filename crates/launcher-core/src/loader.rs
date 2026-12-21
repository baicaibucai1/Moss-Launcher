mod neoforge;
use crate::download::{self, DownloadItem, DownloadResourceKind};
use crate::http;
use crate::paths::{self, GamePaths};
use crate::process::hide_console_window;
use crate::task::{CancelToken, TaskErrorCode, task_failure};
use crate::transaction::FileTransaction;
use crate::version::{
    InstalledVersion, install_version_with_control, prepare_local_version_with_control,
};
use anyhow::{Context, Result, bail};
use reqwest::blocking::Client;
use reqwest::redirect::Policy;
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use url::Url;

use crate::{LoaderKind, LoaderRef};

const NEOFORGE_MAVEN: &str = "https://maven.neoforged.net/releases";
const FORGE_MAVEN: &str = "https://maven.minecraftforge.net";
const FABRIC_META: &str = "https://meta.fabricmc.net/v2";
const QUILT_META: &str = "https://meta.quiltmc.org/v3";
const INSTALLER_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const COMPLETE_MARKER: &str = ".mossbridge-complete";
const MAX_CHECKSUM_RESPONSE_BYTES: u64 = 16 * 1024;

#[derive(Clone, Debug)]
pub struct LoaderInstallProgress {
    pub stage: &'static str,
    pub message: String,
}

#[derive(Clone, Debug)]
pub struct LoaderInstallResult {
    pub version: InstalledVersion,
    pub loader_id: String,
    pub installer_sha256: Option<String>,
    pub reused: bool,
}

pub fn install_loader<F>(
    client: &Client,
    paths: &GamePaths,
    minecraft_version: &str,
    loader: &LoaderRef,
    java: Option<&Path>,
    progress: F,
) -> Result<LoaderInstallResult>
where
    F: FnMut(LoaderInstallProgress),
{
    install_loader_with_control(
        client,
        paths,
        minecraft_version,
        loader,
        java,
        progress,
        &CancelToken::new(),
    )
}

pub fn install_loader_with_control<F>(
    client: &Client,
    paths: &GamePaths,
    minecraft_version: &str,
    loader: &LoaderRef,
    java: Option<&Path>,
    progress: F,
    cancel: &CancelToken,
) -> Result<LoaderInstallResult>
where
    F: FnMut(LoaderInstallProgress),
{
    cancel.check()?;
    match loader.kind {
        LoaderKind::NeoForge => {
            let java = java.context("安装 NeoForge 需要兼容的 Java 运行时")?;
            install_neoforge_controlled(
                client,
                paths,
                minecraft_version,
                &loader.version,
                java,
                progress,
                cancel,
            )
        }
        LoaderKind::Forge => {
            let java = java.context("安装 Forge 需要兼容的 Java 运行时")?;
            install_forge_controlled(
                client,
                paths,
                minecraft_version,
                &loader.version,
                java,
                progress,
                cancel,
            )
        }
        LoaderKind::Fabric => install_profile_loader_controlled(
            client,
            paths,
            minecraft_version,
            &loader.version,
            ProfileLoader::Fabric,
            progress,
            cancel,
        ),
        LoaderKind::Quilt => install_profile_loader_controlled(
            client,
            paths,
            minecraft_version,
            &loader.version,
            ProfileLoader::Quilt,
            progress,
            cancel,
        ),
        LoaderKind::Vanilla => bail!("LoaderRef 不能是 Vanilla"),
    }
}

pub fn install_neoforge<F>(
    client: &Client,
    paths: &GamePaths,
    minecraft_version: &str,
    loader_version: &str,
    java: &Path,
    progress: F,
) -> Result<LoaderInstallResult>
where
    F: FnMut(LoaderInstallProgress),
{
    install_neoforge_controlled(
        client,
        paths,
        minecraft_version,
        loader_version,
        java,
        progress,
        &CancelToken::new(),
    )
}

fn install_neoforge_controlled<F>(
    client: &Client,
    paths: &GamePaths,
    minecraft_version: &str,
    loader_version: &str,
    java: &Path,
    mut progress: F,
    cancel: &CancelToken,
) -> Result<LoaderInstallResult>
where
    F: FnMut(LoaderInstallProgress),
{
    cancel.check()?;
    FileTransaction::recover(&paths.runtime_root).context("恢复上次中断的加载器安装失败")?;
    validate_version_component(minecraft_version, "Minecraft 版本")?;
    validate_version_component(loader_version, "NeoForge 版本")?;
    if !java.is_file() {
        bail!("Java 可执行文件不存在：{}", java.display());
    }

    let loader_id = format!("neoforge-{loader_version}");
    let version_dir = paths.version_dir(&loader_id);
    let version_json = paths.version_json(&loader_id);

    progress(LoaderInstallProgress {
        stage: "checking",
        message: format!("正在准备 Minecraft {minecraft_version} 原版文件"),
    });
    let vanilla = install_version_with_control(client, paths, minecraft_version, cancel)?;
    cancel.check()?;

    if usable_profile(&version_json, minecraft_version, &loader_id)
        && neoforge::reusable(paths, &version_dir, loader_version)
    {
        progress(LoaderInstallProgress {
            stage: "preparing",
            message: format!("NeoForge {loader_version} 已安装，正在校验运行库"),
        });
        let version = prepare_local_version_with_control(client, paths, &loader_id, cancel)?;
        return Ok(LoaderInstallResult {
            version,
            loader_id,
            installer_sha256: None,
            reused: true,
        });
    }

    let installer_url = format!(
        "{NEOFORGE_MAVEN}/net/neoforged/neoforge/{loader_version}/neoforge-{loader_version}-installer.jar"
    );
    let installer_relative = format!(
        "downloads/loaders/neoforge/{loader_version}/neoforge-{loader_version}-installer.jar"
    );
    let installer_path = paths::safe_destination(&paths.runtime_root, &installer_relative)?;

    progress(LoaderInstallProgress {
        stage: "downloading",
        message: format!("正在获取 NeoForge {loader_version} 安装器校验值"),
    });
    let expected_sha256 = neoforge::installer_hash(client, loader_version, &installer_url, cancel)?;
    progress(LoaderInstallProgress {
        stage: "downloading",
        message: format!("正在下载 NeoForge {loader_version} 安装器"),
    });
    let download_report = download_loader_installer(
        client,
        paths,
        &installer_relative,
        &installer_url,
        Some(&expected_sha256),
        cancel,
    )?;
    cancel.check()?;
    if download_report.attempts.len() > 1
        && let Some(last) = download_report.attempts.last()
    {
        let source = if last.source == download::DownloadSourceKind::Mirror {
            "BMCLAPI 镜像"
        } else {
            "官方源"
        };
        progress(LoaderInstallProgress {
            stage: "downloading",
            message: format!("已自动切换到{source}，NeoForge 安装器 SHA-256 校验通过"),
        });
    }
    let installer_sha256 = download_report.sha256;
    let profile = neoforge::profile(&installer_path, minecraft_version, loader_version)?;
    let coordinate = profile
        .pointer("/data/PATCHED/client")
        .and_then(Value::as_str)
        .context("NeoForge 安装清单没有声明客户端补丁文件，请检查加载器版本")?;
    let patched_client = neoforge::client_path(paths, loader_version, coordinate)?;
    let mut mapping_cache = None;
    if let Some(mapping) = vanilla.version_json.pointer("/downloads/client_mappings")
        && let Some(mapping_version) = neoforge::mapping_version(&profile, minecraft_version)
    {
        progress(LoaderInstallProgress {
            stage: "checking",
            message: format!("正在校验 Minecraft {minecraft_version} 客户端映射文件"),
        });
        let verified = prepare_client_mappings(client, paths, mapping_version, mapping, cancel)
            .context("校验或修复 Minecraft 客户端映射文件失败，请检查下载源后重试")?;
        mapping_cache = Some(neoforge::mapping_cache(minecraft_version, &verified)?);
    }
    drop(vanilla);
    neoforge::prepare_libraries(client, paths, &profile, &mut progress, cancel)?;

    let mut transaction = FileTransaction::new(&paths.runtime_root, "neoforge-loader")?;
    transaction.prepare_path(&version_dir)?;
    if patched_client.is_file() && !neoforge::valid_client(&patched_client) {
        transaction.prepare_path(&patched_client)?;
    }
    transaction.prepare_path_preserve(&paths.runtime_root.join("launcher_profiles.json"))?;
    ensure_launcher_profiles(&paths.runtime_root)?;

    let log_path = loader_log_path(paths, &format!("neoforge-{loader_version}"));
    run_installer(
        java,
        &installer_path,
        mapping_cache.as_deref(),
        &paths.runtime_root,
        &log_path,
        &format!("NeoForge {loader_version}"),
        &mut progress,
        cancel,
    )?;

    if !usable_profile(&version_json, minecraft_version, &loader_id) {
        bail!(
            "NeoForge 版本清单缺失或无效，请检查目录写入权限后重试。文件：{}，日志：{}",
            version_json.display(),
            log_path.display()
        );
    }
    if !neoforge::valid_client(&patched_client) {
        bail!(
            "NeoForge 补丁文件缺失或不完整，请检查剩余空间并重试安装。文件：{}，日志：{}",
            patched_client.display(),
            log_path.display()
        );
    }

    progress(LoaderInstallProgress {
        stage: "preparing",
        message: "NeoForge 已安装，正在校验加载器运行库".to_string(),
    });
    let version = prepare_local_version_with_control(client, paths, &loader_id, cancel)?;
    fs::write(
        version_dir.join(COMPLETE_MARKER),
        format!("NeoForge\n{loader_version}\n{coordinate}\n"),
    )
    .context("写入 NeoForge 完成标记失败")?;
    cancel.check()?;
    transaction.commit()?;
    Ok(LoaderInstallResult {
        version,
        loader_id,
        installer_sha256: Some(installer_sha256),
        reused: false,
    })
}

fn prepare_client_mappings(
    client: &Client,
    paths: &GamePaths,
    game: &str,
    entry: &Value,
    cancel: &CancelToken,
) -> Result<PathBuf> {
    validate_version_component(game, "Minecraft 版本")?;
    let sha1 = entry["sha1"].as_str().context("映射文件缺少 SHA-1")?;
    if sha1.len() != 40 || !sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("映射文件 SHA-1 格式无效");
    }
    let size = entry["size"]
        .as_u64()
        .filter(|n| (1..=64 * 1024 * 1024).contains(n))
        .context("映射文件大小异常")?;
    let url = entry["url"].as_str().context("缺少映射文件地址")?;
    if url != format!("https://piston-data.mojang.com/v1/objects/{sha1}/client.txt")
        && url != format!("https://launcher.mojang.com/v1/objects/{sha1}/client.txt")
    {
        bail!("映射文件地址与 Mojang 摘要不符");
    }
    let relative = format!("libraries/net/minecraft/client/{game}/client-{game}-mappings.txt");
    crate::version::download_verified(
        client,
        paths,
        &relative,
        url,
        Some(sha1),
        Some(size),
        DownloadResourceKind::MinecraftMetadata,
        cancel,
    )
}

pub fn install_forge<F>(
    client: &Client,
    paths: &GamePaths,
    minecraft_version: &str,
    loader_version: &str,
    java: &Path,
    progress: F,
) -> Result<LoaderInstallResult>
where
    F: FnMut(LoaderInstallProgress),
{
    install_forge_controlled(
        client,
        paths,
        minecraft_version,
        loader_version,
        java,
        progress,
        &CancelToken::new(),
    )
}

fn install_forge_controlled<F>(
    client: &Client,
    paths: &GamePaths,
    minecraft_version: &str,
    loader_version: &str,
    java: &Path,
    mut progress: F,
    cancel: &CancelToken,
) -> Result<LoaderInstallResult>
where
    F: FnMut(LoaderInstallProgress),
{
    cancel.check()?;
    FileTransaction::recover(&paths.runtime_root).context("恢复上次中断的加载器安装失败")?;
    validate_version_component(minecraft_version, "Minecraft 版本")?;
    let loader_version = loader_version
        .trim()
        .strip_prefix(&format!("{minecraft_version}-"))
        .unwrap_or(loader_version.trim())
        .to_string();
    validate_version_component(&loader_version, "Forge 版本")?;
    if !java.is_file() {
        bail!("Java 可执行文件不存在：{}", java.display());
    }

    progress(LoaderInstallProgress {
        stage: "checking",
        message: format!("正在准备 Minecraft {minecraft_version} 原版文件"),
    });
    install_version_with_control(client, paths, minecraft_version, cancel)?;
    cancel.check()?;

    if let Some(existing) =
        installed_loader_version_id(paths, minecraft_version, LoaderKind::Forge, &loader_version)?
        && usable_profile(&paths.version_json(&existing), minecraft_version, &existing)
        && complete_marker_matches(
            &paths.version_dir(&existing),
            LoaderKind::Forge,
            &loader_version,
        )
    {
        progress(LoaderInstallProgress {
            stage: "preparing",
            message: format!("Forge {loader_version} 已安装，正在校验运行库"),
        });
        let version = prepare_local_version_with_control(client, paths, &existing, cancel)?;
        return Ok(LoaderInstallResult {
            version,
            loader_id: existing,
            installer_sha256: None,
            reused: true,
        });
    }

    let installer_name = format!("forge-{minecraft_version}-{loader_version}-installer.jar");
    let installer_url = format!(
        "{FORGE_MAVEN}/net/minecraftforge/forge/{minecraft_version}-{loader_version}/{installer_name}"
    );
    let installer_relative = format!("downloads/loaders/forge/{loader_version}/{installer_name}");
    let installer_path = paths::safe_destination(&paths.runtime_root, &installer_relative)?;

    progress(LoaderInstallProgress {
        stage: "downloading",
        message: format!("正在获取 Forge {loader_version} 安装器校验值"),
    });
    let installer_sha256 =
        fetch_forge_installer(client, paths, &installer_relative, &installer_url, cancel)?;

    let mut transaction = FileTransaction::new(&paths.runtime_root, "forge-loader")?;
    for candidate in forge_version_candidates(minecraft_version, &loader_version) {
        transaction.prepare_path(&paths.version_dir(&candidate))?;
    }
    transaction.prepare_path_preserve(&paths.runtime_root.join("launcher_profiles.json"))?;
    ensure_launcher_profiles(&paths.runtime_root)?;

    let log_path = loader_log_path(
        paths,
        &format!("forge-{minecraft_version}-{loader_version}"),
    );
    run_installer(
        java,
        &installer_path,
        None,
        &paths.runtime_root,
        &log_path,
        &format!("Forge {loader_version}"),
        &mut progress,
        cancel,
    )?;

    let loader_id =
        installed_loader_version_id(paths, minecraft_version, LoaderKind::Forge, &loader_version)?
            .with_context(|| {
                format!(
                    "Forge 安装器未生成可识别的版本清单。日志：{}",
                    log_path.display()
                )
            })?;
    progress(LoaderInstallProgress {
        stage: "preparing",
        message: "Forge 已安装，正在校验加载器运行库".to_string(),
    });
    let version = prepare_local_version_with_control(client, paths, &loader_id, cancel)?;
    write_complete_marker(
        &paths.version_dir(&loader_id),
        LoaderKind::Forge,
        &loader_version,
    )?;
    cancel.check()?;
    transaction.commit()?;
    Ok(LoaderInstallResult {
        version,
        loader_id,
        installer_sha256: Some(installer_sha256),
        reused: false,
    })
}

#[derive(Clone, Copy)]
enum ProfileLoader {
    Fabric,
    Quilt,
}

fn install_profile_loader_controlled<F>(
    client: &Client,
    paths: &GamePaths,
    minecraft_version: &str,
    loader_version: &str,
    loader: ProfileLoader,
    mut progress: F,
    cancel: &CancelToken,
) -> Result<LoaderInstallResult>
where
    F: FnMut(LoaderInstallProgress),
{
    cancel.check()?;
    FileTransaction::recover(&paths.runtime_root).context("恢复上次中断的加载器安装失败")?;
    validate_version_component(minecraft_version, "Minecraft 版本")?;
    validate_version_component(loader_version, "加载器版本")?;
    let (kind, prefix, meta) = match loader {
        ProfileLoader::Fabric => (LoaderKind::Fabric, "fabric-loader", FABRIC_META),
        ProfileLoader::Quilt => (LoaderKind::Quilt, "quilt-loader", QUILT_META),
    };
    let loader_id = format!("{prefix}-{loader_version}-{minecraft_version}");
    let version_dir = paths.version_dir(&loader_id);
    let version_json = paths.version_json(&loader_id);

    progress(LoaderInstallProgress {
        stage: "checking",
        message: format!(
            "正在准备 Minecraft {minecraft_version} + {}",
            loader_label(kind)
        ),
    });
    install_version_with_control(client, paths, minecraft_version, cancel)?;
    cancel.check()?;

    if usable_profile(&version_json, minecraft_version, &loader_id)
        && complete_marker_matches(&version_dir, kind, loader_version)
    {
        progress(LoaderInstallProgress {
            stage: "preparing",
            message: format!(
                "{} {loader_version} 已安装，正在校验运行库",
                loader_label(kind)
            ),
        });
        let version = prepare_local_version_with_control(client, paths, &loader_id, cancel)?;
        return Ok(LoaderInstallResult {
            version,
            loader_id,
            installer_sha256: None,
            reused: true,
        });
    }

    progress(LoaderInstallProgress {
        stage: "downloading",
        message: format!("正在获取 {} {loader_version} Profile", loader_label(kind)),
    });
    let url = format!("{meta}/versions/loader/{minecraft_version}/{loader_version}/profile/json");
    cancel.check()?;
    let mut profile = http::get_json::<Value>(client, &url)
        .with_context(|| format!("获取 {} Profile 失败", loader_label(kind)))?;
    cancel.check()?;
    let inherits = profile.get("inheritsFrom").and_then(Value::as_str);
    if inherits != Some(minecraft_version) {
        bail!(
            "{} Profile 继承版本不是 {minecraft_version}",
            loader_label(kind)
        );
    }
    if profile
        .get("mainClass")
        .and_then(Value::as_str)
        .is_none_or(str::is_empty)
    {
        bail!("{} Profile 缺少 mainClass", loader_label(kind));
    }
    let object = profile
        .as_object_mut()
        .context("加载器 Profile 不是 JSON 对象")?;
    object.insert("id".to_string(), Value::String(loader_id.clone()));

    let mut transaction = FileTransaction::new(&paths.runtime_root, prefix)?;
    transaction.prepare_path(&version_dir)?;
    if let Some(parent) = version_json.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建版本目录 {} 失败", parent.display()))?;
    }
    let temporary =
        version_json.with_extension(format!("json.tmp-{}-{}", std::process::id(), unix_nanos()));
    let result = (|| -> Result<()> {
        let mut file = File::create(&temporary)
            .with_context(|| format!("创建版本清单 {} 失败", temporary.display()))?;
        serde_json::to_writer_pretty(&mut file, &profile)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&temporary, &version_json)
            .with_context(|| format!("保存版本清单 {} 失败", version_json.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result?;

    progress(LoaderInstallProgress {
        stage: "preparing",
        message: format!("{} 已下载，正在准备运行库", loader_label(kind)),
    });
    let version = prepare_local_version_with_control(client, paths, &loader_id, cancel)?;
    write_complete_marker(&version_dir, kind, loader_version)?;
    cancel.check()?;
    transaction.commit()?;
    Ok(LoaderInstallResult {
        version,
        loader_id,
        installer_sha256: None,
        reused: false,
    })
}

#[allow(clippy::too_many_arguments)]
fn run_installer<F>(
    java: &Path,
    installer_path: &Path,
    mapping_cache: Option<&Path>,
    root: &Path,
    log_path: &Path,
    label: &str,
    progress: &mut F,
    cancel: &CancelToken,
) -> Result<()>
where
    F: FnMut(LoaderInstallProgress),
{
    cancel.check()?;
    if let Some(parent) = log_path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("创建加载器日志目录 {} 失败", parent.display()))?;
    }
    let log = File::create(log_path)
        .with_context(|| format!("创建加载器日志 {} 失败", log_path.display()))?;
    let stderr = log.try_clone().context("复制加载器日志句柄失败")?;
    progress(LoaderInstallProgress {
        stage: "installing",
        message: format!("正在安装 {label}，首次安装需要下载运行库"),
    });

    let mut command = Command::new(java);
    command
        .arg("-Djava.awt.headless=true")
        .args(java_proxy_arguments());
    if let Some(cache) = mapping_cache {
        command
            .arg("-cp")
            .arg(
                std::env::join_paths([installer_path, cache])
                    .context("无法设置 NeoForge 安装器类路径")?,
            )
            .arg("net.minecraftforge.installer.SimpleInstaller");
    } else {
        command.arg("-jar").arg(installer_path);
    }
    command
        .arg("--installClient")
        .arg(root)
        .current_dir(root)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log))
        .stderr(Stdio::from(stderr));
    hide_console_window(&mut command);

    let mut child = command
        .spawn()
        .with_context(|| format!("启动 {label} 安装器 {} 失败", java.display()))?;
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().context("查询安装器状态失败")? {
            break status;
        }
        if cancel.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            cancel.check()?;
        }
        if started.elapsed() > INSTALLER_TIMEOUT {
            let _ = child.kill();
            let _ = child.wait();
            return Err(task_failure(
                TaskErrorCode::Timeout,
                format!("{label} 安装超时。日志：{}", log_path.display()),
            ));
        }
        thread::sleep(Duration::from_millis(500));
    };
    if !status.success() {
        let tail = read_log_tail(log_path, 16 * 1024).unwrap_or_default();
        if let Some(code) = installer_network_error(&tail) {
            return Err(task_failure(
                code,
                format!(
                    "{label} 安装器联网失败。请检查代理与下载设置后重试，已校验的依赖将复用。日志：{}",
                    log_path.display()
                ),
            ));
        }
        bail!(
            "{label} 安装器退出码 {}。日志：{}\n{}",
            status.code().unwrap_or(-1),
            log_path.display(),
            installer_failure_summary(&tail)
        );
    }
    Ok(())
}

pub fn installed_loader_version_id(
    paths: &GamePaths,
    minecraft_version: &str,
    kind: LoaderKind,
    loader_version: &str,
) -> Result<Option<String>> {
    let versions = match fs::read_dir(paths.versions_dir()) {
        Ok(versions) => versions,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error).context("读取版本目录失败"),
    };
    let mut matches = Vec::new();
    for entry in versions.take(512) {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let id = entry.file_name().to_string_lossy().into_owned();
        let json_path = entry.path().join(format!("{id}.json"));
        let Ok(file) = File::open(&json_path) else {
            continue;
        };
        let Ok(profile) = serde_json::from_reader::<_, Value>(file) else {
            continue;
        };
        if profile.get("inheritsFrom").and_then(Value::as_str) != Some(minecraft_version) {
            continue;
        }
        if version_profile_matches(&id, &profile, kind, loader_version) {
            matches.push(id);
        }
    }
    matches.sort();
    match matches.len() {
        0 => Ok(None),
        1 => Ok(matches.pop()),
        _ => bail!(
            "发现多个匹配的 {} 版本：{}",
            loader_label(kind),
            matches.join(", ")
        ),
    }
}

pub fn installed_loader_complete(
    paths: &GamePaths,
    version_id: &str,
    kind: LoaderKind,
    loader_version: &str,
) -> bool {
    complete_marker_matches(&paths.version_dir(version_id), kind, loader_version)
}

fn version_profile_matches(
    id: &str,
    profile: &Value,
    kind: LoaderKind,
    loader_version: &str,
) -> bool {
    let libraries = profile
        .get("libraries")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    libraries.iter().any(|library| {
        let Some(name) = library.get("name").and_then(Value::as_str) else {
            return false;
        };
        let parts = name.split(':').collect::<Vec<_>>();
        if parts.len() < 3 {
            return false;
        }
        let group = parts[0];
        let artifact = parts[1];
        let version = parts[2];
        match kind {
            LoaderKind::Forge => {
                group == "net.minecraftforge"
                    && matches!(artifact, "forge" | "fmlloader")
                    && (version == loader_version
                        || version.ends_with(&format!("-{loader_version}")))
            }
            LoaderKind::NeoForge => {
                group == "net.neoforged" && artifact == "neoforge" && version == loader_version
            }
            LoaderKind::Fabric => {
                group == "net.fabricmc" && artifact == "fabric-loader" && version == loader_version
            }
            LoaderKind::Quilt => {
                group == "org.quiltmc" && artifact == "quilt-loader" && version == loader_version
            }
            LoaderKind::Vanilla => false,
        }
    }) || match kind {
        LoaderKind::Forge => id.contains("forge") && id.ends_with(loader_version),
        LoaderKind::NeoForge => id == format!("neoforge-{loader_version}"),
        LoaderKind::Fabric => id == format!("fabric-loader-{loader_version}"),
        LoaderKind::Quilt => id == format!("quilt-loader-{loader_version}"),
        LoaderKind::Vanilla => false,
    }
}

fn forge_version_candidates(minecraft_version: &str, loader_version: &str) -> Vec<String> {
    vec![
        format!("{minecraft_version}-forge-{loader_version}"),
        format!("forge-{minecraft_version}-{loader_version}"),
        format!("forge-{loader_version}"),
    ]
}

fn loader_label(kind: LoaderKind) -> &'static str {
    match kind {
        LoaderKind::Vanilla => "Vanilla",
        LoaderKind::Fabric => "Fabric",
        LoaderKind::Quilt => "Quilt",
        LoaderKind::Forge => "Forge",
        LoaderKind::NeoForge => "NeoForge",
    }
}

fn usable_profile(path: &Path, game: &str, id: &str) -> bool {
    if !fs::symlink_metadata(path)
        .is_ok_and(|m| m.is_file() && !paths::is_link_or_reparse(&m) && m.len() <= 8 * 1024 * 1024)
    {
        return false;
    }
    let Some(doc) = fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    else {
        return false;
    };
    doc["id"] == id
        && doc["inheritsFrom"] == game
        && doc["mainClass"]
            .as_str()
            .is_some_and(|s| !s.trim().is_empty())
        && doc["libraries"]
            .as_array()
            .is_some_and(|v| !v.is_empty() && v.iter().all(|lib| lib["name"].is_string()))
}

fn complete_marker_matches(version_dir: &Path, kind: LoaderKind, version: &str) -> bool {
    let marker = version_dir.join(COMPLETE_MARKER);
    let Ok(text) = fs::read_to_string(marker) else {
        return false;
    };
    let mut lines = text.lines();
    lines.next() == Some(loader_label(kind)) && lines.next() == Some(version)
}

fn write_complete_marker(version_dir: &Path, kind: LoaderKind, version: &str) -> Result<()> {
    let marker = version_dir.join(COMPLETE_MARKER);
    fs::write(&marker, format!("{}\n{version}\n", loader_label(kind)))
        .with_context(|| format!("写入加载器完成标记 {} 失败", marker.display()))
}

fn loader_log_path(paths: &GamePaths, name: &str) -> PathBuf {
    paths
        .root
        .join("logs")
        .join("loaders")
        .join(format!("{name}-install.log"))
}

fn fetch_forge_installer(
    client: &Client,
    paths: &GamePaths,
    installer_relative: &str,
    installer_url: &str,
    cancel: &CancelToken,
) -> Result<String> {
    cancel.check()?;
    let expected = fetch_sha256(client, installer_url, cancel).with_context(|| {
        format!("无法获取 Forge 安装器 SHA-256；已拒绝降级到 SHA-1：{installer_url}.sha256")
    })?;
    let report = download_loader_installer(
        client,
        paths,
        installer_relative,
        installer_url,
        Some(&expected),
        cancel,
    )?;
    cancel.check()?;
    Ok(report.sha256)
}

fn download_loader_installer(
    client: &Client,
    paths: &GamePaths,
    relative: &str,
    url: &str,
    expected_sha256: Option<&str>,
    cancel: &CancelToken,
) -> Result<download::DownloadReport> {
    let sources = crate::game_sources::sources(url);
    let multiple = sources.len() > 1;
    let mut item = DownloadItem::new(
        &paths.runtime_root,
        relative,
        DownloadResourceKind::LoaderInstaller,
    )
    .resumable()
    .with_timeout(if multiple {
        Duration::from_secs(120)
    } else {
        INSTALLER_TIMEOUT
    })
    .with_retries(if multiple { 0 } else { 2 })
    .with_overwrite(true);
    for source in sources {
        item = item.with_source(source);
    }
    if let Some(expected) = expected_sha256 {
        item = item.with_sha256(expected);
    } else {
        bail!("加载器安装器缺少可验证的摘要");
    }

    let result = download::download(client, &item, cancel, |_| {});
    crate::game_sources::record_download(url, &result);
    result.map_err(|error| {
        if error.code() == TaskErrorCode::Cancelled {
            task_failure(TaskErrorCode::Cancelled, "加载器安装器下载已取消")
        } else {
            anyhow::Error::new(error)
        }
    })
}

fn fetch_sha256(client: &Client, artifact_url: &str, cancel: &CancelToken) -> Result<String> {
    fetch_checksum(
        client,
        &format!("{artifact_url}.sha256"),
        64,
        "SHA-256",
        cancel,
    )
}

fn fetch_checksum(
    _client: &Client,
    checksum_url: &str,
    length: usize,
    label: &str,
    cancel: &CancelToken,
) -> Result<String> {
    cancel.check()?;
    let client = http::client_with_timeout_and_redirects(
        Duration::from_secs(30),
        checksum_redirect_policy(),
    )?;
    let mut response = client
        .get(checksum_url)
        .send()
        .with_context(|| format!("GET {checksum_url}"))?
        .error_for_status()
        .with_context(|| format!("HTTP 状态异常：{checksum_url}"))?;
    validate_checksum_url(checksum_url, response.url())?;
    if response
        .content_length()
        .is_some_and(|size| size > MAX_CHECKSUM_RESPONSE_BYTES)
    {
        bail!("{label} 校验值响应过大");
    }
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(MAX_CHECKSUM_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .context("读取安装器校验值失败")?;
    if bytes.len() as u64 > MAX_CHECKSUM_RESPONSE_BYTES {
        bail!("{label} 校验值响应过大");
    }
    let text = std::str::from_utf8(&bytes).context("安装器校验值不是 UTF-8 文本")?;
    let hash = text
        .split_whitespace()
        .next()
        .context("安装器校验值为空")?
        .to_ascii_lowercase();
    if hash.len() != length || !hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("{label} 格式无效");
    }
    Ok(hash)
}

fn checksum_redirect_policy() -> Policy {
    Policy::custom(|attempt| {
        if attempt.previous().len() >= 5 {
            return attempt.error("checksum download exceeded the redirect limit");
        }
        let next = attempt.url();
        if !matches!(next.scheme(), "http" | "https") || next.host_str().is_none() {
            return attempt.error("checksum download redirected to an unsupported URL");
        }
        if next.username() != ""
            || next
                .as_str()
                .split('/')
                .nth(2)
                .is_some_and(|authority| authority.contains('@'))
        {
            return attempt.error("checksum download redirected to a URL containing credentials");
        }
        if attempt.previous().iter().any(|url| url.scheme() == "https") && next.scheme() != "https"
        {
            return attempt.error("checksum download was redirected to insecure HTTP");
        }
        attempt.follow()
    })
}

fn validate_checksum_url(original: &str, final_url: &url::Url) -> Result<()> {
    if !matches!(final_url.scheme(), "http" | "https") || final_url.host_str().is_none() {
        bail!("校验值下载重定向到了不支持的地址");
    }
    if final_url.username() != ""
        || final_url
            .as_str()
            .split('/')
            .nth(2)
            .is_some_and(|authority| authority.contains('@'))
    {
        bail!("校验值下载重定向到了包含凭据的地址");
    }
    if original.starts_with("https://") && final_url.scheme() != "https" {
        bail!("校验值下载从 HTTPS 降级到了 HTTP");
    }
    Ok(())
}

fn ensure_launcher_profiles(root: &Path) -> Result<()> {
    let path = root.join("launcher_profiles.json");
    if path.is_file() {
        let value: Value = serde_json::from_reader(
            File::open(&path).with_context(|| format!("打开 {} 失败", path.display()))?,
        )
        .with_context(|| format!("{} 不是有效 JSON", path.display()))?;
        if !value.is_object() {
            bail!("{} 不是有效的启动器配置文件", path.display());
        }
        return Ok(());
    }

    let temporary =
        path.with_extension(format!("json.tmp-{}-{}", std::process::id(), unix_nanos()));
    let mut file =
        File::create(&temporary).with_context(|| format!("创建 {} 失败", temporary.display()))?;
    serde_json::to_writer_pretty(
        &mut file,
        &json!({
            "profiles": {},
            "settings": {},
            "version": 3
        }),
    )
    .context("写入 launcher_profiles.json 失败")?;
    file.write_all(b"\n")?;
    file.flush()?;
    fs::rename(&temporary, &path)
        .with_context(|| format!("移动 {} 到 {} 失败", temporary.display(), path.display()))?;
    Ok(())
}

fn java_proxy_arguments() -> Vec<String> {
    let Some(proxy) = http::configured_proxy() else {
        return Vec::new();
    };
    let Ok(proxy) = Url::parse(&proxy) else {
        return Vec::new();
    };
    if !matches!(proxy.scheme(), "http" | "https") {
        return Vec::new();
    }
    let Some(host) = proxy.host_str() else {
        return Vec::new();
    };
    let port = proxy.port_or_known_default().unwrap_or(8080);
    let mut arguments = vec![
        format!("-Dhttp.proxyHost={host}"),
        format!("-Dhttp.proxyPort={port}"),
        format!("-Dhttps.proxyHost={host}"),
        format!("-Dhttps.proxyPort={port}"),
    ];
    if !proxy.username().is_empty() {
        arguments.push(format!("-Dhttp.proxyUser={}", proxy.username()));
        arguments.push(format!("-Dhttps.proxyUser={}", proxy.username()));
    }
    arguments
}

fn installer_network_error(tail: &str) -> Option<TaskErrorCode> {
    if tail.contains("java.net.SocketTimeoutException")
        || tail.contains("java.net.http.HttpTimeoutException")
    {
        return Some(TaskErrorCode::Timeout);
    }
    [
        "java.net.UnknownHostException",
        "java.net.ConnectException",
        "java.net.NoRouteToHostException",
        "java.net.SocketException",
        "javax.net.ssl.SSLHandshakeException",
    ]
    .iter()
    .any(|s| tail.contains(s))
    .then_some(TaskErrorCode::Network)
}

fn installer_failure_summary(tail: &str) -> String {
    if tail.contains("loadProguard") && tail.contains("ArrayIndexOutOfBoundsException") {
        return "无法解析 Minecraft 映射文件。请重试安装以重新校验映射，若仍失败请检查加载器版本。"
            .into();
    }
    let lines = || tail.lines().rev().map(str::trim);
    lines()
        .find(|l| l.starts_with("Caused by:"))
        .or_else(|| {
            lines().find(|l| {
                !l.starts_with("at ")
                    && ["Exception", "ERROR", "Failed", "Error:"]
                        .iter()
                        .any(|s| l.contains(s))
            })
        })
        .unwrap_or("安装器未报告明确原因，请查看安装日志。")
        .chars()
        .take(320)
        .collect()
}

fn read_log_tail(path: &Path, max_bytes: u64) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("打开 {} 失败", path.display()))?;
    let length = file.metadata()?.len();
    if length > max_bytes {
        file.seek(SeekFrom::End(-(max_bytes as i64)))?;
    }
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes).trim().to_string())
}

fn validate_version_component(value: &str, label: &str) -> Result<()> {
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

fn unix_nanos() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        complete_marker_matches, forge_version_candidates, installed_loader_version_id,
        version_profile_matches, write_complete_marker,
    };
    use crate::LoaderKind;
    use crate::paths::GamePaths;
    use serde_json::json;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn damaged_profile_cannot_be_reused_with_a_valid_marker() {
        let file = std::env::temp_dir().join(format!("moss-profile-{}.json", super::unix_nanos()));
        let valid = json!({"id":"example","inheritsFrom":"1.21.10","mainClass":"client.Main","libraries":[{"name":"test:lib:1"}]});
        fs::write(&file, valid.to_string()).unwrap();
        assert!(super::usable_profile(&file, "1.21.10", "example"));
        assert!(!super::usable_profile(&file, "1.21.1", "example"));
        fs::write(&file, b"{").unwrap();
        assert!(!super::usable_profile(&file, "1.21.10", "example"));
        fs::remove_file(file).unwrap();
    }

    #[test]
    fn loader_failure_hides_success_noise_and_preserves_root_cause() {
        assert_eq!(
            super::installer_network_error("Caused by: java.net.UnknownHostException"),
            Some(super::TaskErrorCode::Network)
        );
        assert_eq!(
            super::installer_network_error("java.net.SocketTimeoutException"),
            Some(super::TaskErrorCode::Timeout)
        );
        assert_eq!(
            super::installer_network_error("ArrayIndexOutOfBoundsException"),
            None
        );
        let log = "Download completed\nCaused by: Error: a\nCaused by: Error: b\n  at test.java";
        assert_eq!(super::installer_failure_summary(log), "Caused by: Error: b");
        assert!(
            super::installer_failure_summary(
                "ArrayIndexOutOfBoundsException\n at InternalUtils.loadProguard"
            )
            .contains("映射")
        );
    }

    #[test]
    fn verified_client_mapping_is_reused_without_network() {
        let root = std::env::temp_dir().join(format!("moss-mapping-{}", super::unix_nanos()));
        let paths = GamePaths::new(root.clone());
        let dir = paths.libraries_dir().join("net/minecraft/client/1.21.10");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("client-1.21.10-mappings.txt"), b"abc").unwrap();
        let hash = "a9993e364706816aba3e25717850c26c9cd0d89d";
        let mut entry = json!({"sha1":hash, "size":3,
            "url":format!("https://piston-data.mojang.com/v1/objects/{hash}/client.txt")});
        let client = crate::http::client().unwrap();
        let prepare = |value: &serde_json::Value| {
            super::prepare_client_mappings(
                &client,
                &paths,
                "1.21.10",
                value,
                &crate::task::CancelToken::new(),
            )
        };
        prepare(&entry).unwrap();
        entry["url"] = json!("https://example.invalid/client.txt");
        assert!(prepare(&entry).is_err());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[ignore = "downloads Mojang client mappings in an isolated directory"]
    fn repair_truncated_client_mapping() {
        let root = std::env::temp_dir().join(format!("moss-mapping-{}", super::unix_nanos()));
        fs::create_dir(&root).unwrap();
        let paths = GamePaths::new(root.clone());
        let dir = paths.libraries_dir().join("net/minecraft/client/1.21.10");
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join("client-1.21.10-mappings.txt");
        fs::write(&dest, b"truncated").unwrap();
        let hash = "7e62354a697f95cf5e7d5981face0583676a9ef7";
        let entry = json!({"sha1": hash, "size": 11_511_143,
            "url": format!("https://piston-data.mojang.com/v1/objects/{hash}/client.txt")});
        let client = crate::http::client().unwrap();
        let result = super::prepare_client_mappings(
            &client,
            &paths,
            "1.21.10",
            &entry,
            &crate::task::CancelToken::new(),
        );
        let actual = crate::http::sha1_file(&dest);
        let size = fs::metadata(&dest).map(|m| m.len());
        fs::remove_dir_all(root).unwrap();
        result.unwrap();
        assert_eq!(size.unwrap(), 11_511_143);
        assert_eq!(actual.unwrap(), hash);
    }

    #[test]
    fn neoforge_client_paths_follow_installer_artifacts() {
        let root = std::env::temp_dir().join(format!("moss-neopath-{}", super::unix_nanos()));
        fs::create_dir(&root).unwrap();
        let paths = GamePaths::new(root.clone());
        use super::neoforge::client_path;
        for loader in ["21.10.64", "26.1.1.15-beta"] {
            let coordinate = format!("[net.neoforged:minecraft-client-patched:{loader}]");
            assert!(client_path(&paths, loader, &coordinate).unwrap().ends_with(format!("net/neoforged/minecraft-client-patched/{loader}/minecraft-client-patched-{loader}.jar")));
            assert!(client_path(&paths, "21.1.268", &coordinate).is_err());
        }
        assert!(client_path(&paths, "21.10.64", "[../client.jar]").is_err());
        assert!(
            client_path(
                &paths,
                "21.1.268",
                "[net.neoforged:neoforge:21.1.268:client]"
            )
            .unwrap()
            .ends_with("net/neoforged/neoforge/21.1.268/neoforge-21.1.268-client.jar")
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn matches_fabric_and_quilt_loader_profiles() {
        let fabric = json!({
            "libraries": [
                {"name": "net.fabricmc:fabric-loader:0.16.14"}
            ]
        });
        assert!(version_profile_matches(
            "fabric-loader-0.16.14-1.21.1",
            &fabric,
            LoaderKind::Fabric,
            "0.16.14"
        ));

        let quilt = json!({
            "libraries": [
                {"name": "org.quiltmc:quilt-loader:0.30.2"}
            ]
        });
        assert!(version_profile_matches(
            "quilt-loader-0.30.2-1.21.1",
            &quilt,
            LoaderKind::Quilt,
            "0.30.2"
        ));
        assert!(!version_profile_matches(
            "fabric-loader-0.16.14-1.21.1",
            &fabric,
            LoaderKind::Fabric,
            "0.16.15"
        ));
    }

    #[test]
    fn matches_forge_and_neoforge_profiles() {
        let forge = json!({
            "libraries": [
                {"name": "net.minecraftforge:forge:1.21.1-52.1.20"}
            ]
        });
        assert!(version_profile_matches(
            "1.21.1-forge-52.1.20",
            &forge,
            LoaderKind::Forge,
            "52.1.20"
        ));
        assert_eq!(
            forge_version_candidates("1.21.1", "52.1.20"),
            vec![
                "1.21.1-forge-52.1.20".to_string(),
                "forge-1.21.1-52.1.20".to_string(),
                "forge-52.1.20".to_string()
            ]
        );

        let neoforge = json!({
            "libraries": [
                {"name": "net.neoforged:neoforge:21.1.268"}
            ]
        });
        assert!(version_profile_matches(
            "neoforge-21.1.268",
            &neoforge,
            LoaderKind::NeoForge,
            "21.1.268"
        ));
    }

    #[test]
    fn loader_marker_requires_matching_kind_and_version() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let directory = std::env::temp_dir().join(format!(
            "mossbridge-loader-marker-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&directory).expect("create marker directory");
        write_complete_marker(&directory, LoaderKind::Forge, "52.1.20").expect("write marker");
        assert!(complete_marker_matches(
            &directory,
            LoaderKind::Forge,
            "52.1.20"
        ));
        assert!(!complete_marker_matches(
            &directory,
            LoaderKind::Forge,
            "52.1.21"
        ));
        assert!(!complete_marker_matches(
            &directory,
            LoaderKind::NeoForge,
            "52.1.20"
        ));
        fs::remove_dir_all(directory).expect("remove marker directory");
    }

    #[test]
    fn one_corrupt_version_directory_does_not_abort_loader_scan() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-loader-scan-{}-{unique}",
            std::process::id()
        ));
        let paths = GamePaths::new(root.clone());
        paths.ensure().expect("create game paths");
        let good = "fabric-loader-0.16.14-1.21.1";
        fs::create_dir_all(paths.version_dir(good)).expect("create loader directory");
        fs::write(
            paths.version_json(good),
            serde_json::to_vec(&json!({
                "inheritsFrom": "1.21.1",
                "libraries": [{"name": "net.fabricmc:fabric-loader:0.16.14"}]
            }))
            .unwrap(),
        )
        .expect("write loader profile");
        fs::create_dir_all(paths.version_dir("broken")).expect("create corrupt directory");
        fs::write(paths.version_json("broken"), b"{not valid json").expect("write corrupt profile");

        assert_eq!(
            installed_loader_version_id(&paths, "1.21.1", LoaderKind::Fabric, "0.16.14")
                .expect("scan valid profile"),
            Some(good.to_string())
        );

        fs::remove_dir_all(root).expect("remove temporary root");
    }

    #[test]
    fn pre_cancelled_loader_install_stops_before_network_access() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-loader-cancel-{}-{unique}",
            std::process::id()
        ));
        let paths = crate::paths::GamePaths::new(root.clone());
        let client = crate::http::client().expect("build reqwest client");
        let cancel = crate::task::CancelToken::new();
        cancel.cancel();
        let loader = crate::LoaderRef {
            kind: LoaderKind::Fabric,
            version: "0.16.14".to_string(),
        };

        let error = super::install_loader_with_control(
            &client,
            &paths,
            "1.21.1",
            &loader,
            None,
            |_| {},
            &cancel,
        )
        .expect_err("pre-cancelled loader install must stop");

        assert!(crate::task::is_cancelled_error(&error));
        if root.exists() {
            fs::remove_dir_all(root).expect("remove temporary root");
        }
    }
}
