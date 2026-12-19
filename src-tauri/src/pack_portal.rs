use crate::AppState;
use crate::commands::{
    PackInspection, emit_stage_with_task, emit_task_snapshot, emit_task_stage,
    inspect_pack_for_display, pack_install_blocker,
};
use crate::instances::{CreateInstanceRequest, InstanceView};
use crate::tasks::AppTask;
use anyhow::{Context, Result, bail};
use launcher_core::{
    CancelToken, DownloadItem, DownloadResourceKind, DownloadSource, DownloadSourceKind,
    PackFormat, PackInstallOptions, TaskErrorCode, configured_curseforge_api_key, download,
    install_pack_with_options_controlled_with_commit, is_cancelled_error, safe_absolute_directory,
    task_failure,
};
use mossbridge_protocol::{PackCatalog, validate_pack_catalog};
use reqwest::blocking::{Client, Response};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::time::Duration;
use tauri::{AppHandle, State};
use url::Url;

const CATALOG_TIMEOUT: Duration = Duration::from_secs(12);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const MAX_PACK_BYTES: u64 = 8 * 1024 * 1024 * 1024;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerPackDownload {
    path: String,
    inspection: PackInspection,
    server: Option<String>,
    owner_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstallPackInstanceRequest {
    name: String,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    auto_join: Option<bool>,
    pack_path: String,
    #[serde(default)]
    owner_id: Option<String>,
}

#[tauri::command]
pub async fn list_server_packs(
    base_url: String,
    access_key: String,
) -> Result<PackCatalog, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let key = pack_credential(&base_url, &access_key)?;
        fetch_catalog(&base_url, &key)
    })
    .await
    .map_err(|error| format!("服务器整合包目录任务失败: {error}"))?
    .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn download_server_pack(
    app: AppHandle,
    state: State<'_, AppState>,
    base_url: String,
    access_key: String,
    pack_id: String,
) -> Result<ServerPackDownload, String> {
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "server-pack-download")?;
    let task_id = task.id();
    let context = task.context();
    context.set_phase("downloading");
    context.set_steps(0, 1);
    emit_task_stage(
        &app,
        &context,
        "downloading",
        "正在从服务器 CLI 下载整合包",
        "info",
    );
    let cancel = context.cancel_token();
    let task_handle = task.handle();
    let joined = tauri::async_runtime::spawn_blocking(
        move || -> (AppTask, anyhow::Result<ServerPackDownload>) {
            let result = pack_credential(&base_url, &access_key)
                .and_then(|key| download_pack(&base_url, &key, &pack_id, &cancel));
            (task, result)
        },
    )
    .await;

    match joined {
        Ok((task, Ok(download))) => {
            emit_stage_with_task(&app, &task_id, "ready", "服务器整合包下载完成", "success");
            let snapshot = task.complete();
            emit_task_snapshot(&app, &snapshot);
            Ok(download)
        }
        Ok((task, Err(error))) => {
            let message = format!("服务器整合包下载失败: {error:#}");
            let snapshot = if is_cancelled_error(&error) {
                task.cancel()
            } else {
                task.fail_from_error(&error)
            };
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &snapshot);
            Err(message)
        }
        Err(error) => {
            let message = format!("服务器整合包下载任务异常退出: {error}");
            let snapshot = task_handle.snapshot();
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &snapshot);
            Err(message)
        }
    }
}

fn resolve_pack_server(requested: Option<&str>, embedded: Option<&str>) -> String {
    match requested {
        Some(value) => value.trim().to_string(),
        None => embedded.unwrap_or_default().trim().to_string(),
    }
}

fn resolve_pack_auto_join(requested: Option<bool>, embedded_default: bool, server: &str) -> bool {
    requested.unwrap_or(embedded_default) && !server.trim().is_empty()
}

#[tauri::command]
pub async fn install_pack_instance(
    app: AppHandle,
    state: State<'_, AppState>,
    request: InstallPackInstanceRequest,
) -> Result<InstanceView, String> {
    let name = request.name.trim();
    let pack_path = PathBuf::from(request.pack_path.trim());
    if name.is_empty() {
        return Err("实例名称为空".to_string());
    }
    if pack_path.as_os_str().is_empty() {
        return Err("整合包路径为空".to_string());
    }
    if !pack_path.is_file() {
        return Err(format!("整合包不存在：{}", pack_path.display()));
    }

    let inspect_path = pack_path.clone();
    let descriptor =
        tauri::async_runtime::spawn_blocking(move || launcher_core::inspect_pack(&inspect_path))
            .await
            .map_err(|error| format!("整合包识别任务失败: {error}"))?
            .map_err(|error| format!("整合包识别失败: {error:#}"))?;
    if let Some(reason) = pack_install_blocker(&descriptor) {
        return Err(reason);
    }
    let server = resolve_pack_server(request.server.as_deref(), descriptor.server.as_deref());
    if !server.trim().is_empty() {
        launcher_core::parse_server_address(&server)
            .map_err(|error| format!("服务器地址无效：{server}（{error}）"))?;
    }
    let auto_join = resolve_pack_auto_join(request.auto_join, descriptor.auto_join, &server);
    let install_options = if descriptor.format == PackFormat::CurseForge {
        let api_key = configured_curseforge_api_key()
            .map_err(|error| format!("读取 CurseForge API key 失败: {error:#}"))?
            .ok_or_else(|| {
                "安装 CurseForge 整合包前，请先在设置中保存 CurseForge API key".to_string()
            })?;
        PackInstallOptions {
            curseforge_api_key: Some(api_key),
            owner_id: request.owner_id,
            ..PackInstallOptions::default()
        }
    } else {
        PackInstallOptions {
            owner_id: request.owner_id,
            ..PackInstallOptions::default()
        }
    };

    let state = state.inner().clone();
    let task = AppTask::begin(&state, "pack-install")?;
    let task_id = task.id();
    let context = task.context();
    context.set_phase("preparing");
    emit_task_stage(
        &app,
        &context,
        "preparing",
        "正在准备整合包安装目录",
        "info",
    );

    let state_for_task = state.clone();
    let app_for_task = app.clone();
    let context_for_task = context.clone();
    let pack_for_task = pack_path.clone();
    let pack_format = descriptor.format;
    let install_options_for_task = install_options.clone();
    let request = CreateInstanceRequest {
        name: name.to_string(),
        server: server.clone(),
        auto_join,
        minecraft_version: descriptor.game_version.clone(),
        loader: descriptor.loader.clone(),
        account: None,
        java: launcher_core::InstanceJavaConfig::default(),
        memory_mb: None,
        jvm_args: Vec::new(),
        game_args: Vec::new(),
        isolation: launcher_core::IsolationMode::Modded,
    };
    let task_handle = task.handle();
    let result = tauri::async_runtime::spawn_blocking(
        move || -> (AppTask, anyhow::Result<InstanceView>) {
        let result = (|| -> anyhow::Result<InstanceView> {
            let previous_active = state_for_task
                .list_instances()
                .context("读取当前实例失败")?
                .active_id;
            let created = state_for_task
                .create_pending_pack_install(&request)
                .context("创建实例失败")?;
            let mut rollback = InstanceRollback {
                state: state_for_task.clone(),
                instance_id: created.id.clone(),
                previous_active,
                armed: true,
            };
            let game_root = PathBuf::from(&created.game_root);
            let install_result = (|| -> anyhow::Result<()> {
                emit_task_stage(
                    &app_for_task,
                    &context_for_task,
                    "preparing",
                    "正在准备整合包安装目录",
                    "info",
                );
                safe_absolute_directory(&game_root)
                    .with_context(|| format!("创建实例目录 {}", game_root.display()))?;
                if pack_format == PackFormat::CurseForge {
                    emit_task_stage(
                        &app_for_task,
                        &context_for_task,
                        "checking",
                        "正在通过 CurseForge API 解析文件清单",
                        "info",
                    );
                }
                let cancel = context_for_task.cancel_token();
                let progress_context = context_for_task.clone();
                let commit_state = state_for_task.clone();
                let commit_instance_id = created.id.clone();
                let report = install_pack_with_options_controlled_with_commit(
                    &pack_for_task,
                    &game_root,
                    &install_options_for_task,
                    &cancel,
                    move |transaction| {
                        commit_state.prepare_pack_install_commit(
                            &commit_instance_id,
                            transaction,
                        )
                    },
                    |progress| {
                        progress_context.set_phase("downloading");
                        progress_context.set_steps(progress.current as u64, progress.total as u64);
                        emit_task_stage(
                            &app_for_task,
                            &progress_context,
                            "downloading",
                            format!(
                                "正在安装整合包 {}/{}：{}",
                                progress.current, progress.total, progress.path
                            ),
                            "info",
                        );
                    },
                )?;
                context_for_task.set_phase("completed");
                log::info!(
                    "installed modpack {} into {}: installed={}, skipped={}, overrides={}, bytes={}",
                    pack_for_task.display(),
                    game_root.display(),
                    report.installed_files,
                    report.skipped_files,
                    report.override_files,
                    report.downloaded_bytes
                );
                Ok(())
            })();
            match install_result {
                Ok(()) => {
                    if let Err(error) = state_for_task.complete_pack_install(&created.id) {
                        // The files were committed, but without a reliable
                        // completion transition the instance could be seen as
                        // pending and deleted on the next start. Fail closed by
                        // dropping this brand-new instance and reporting an
                        // error instead of returning a success that may vanish.
                        let error = error.context("清除整合包安装标记失败");
                        if let Err(rollback_error) = rollback.rollback() {
                            return Err(
                                error.context(format!("实例回滚失败: {rollback_error:#}"))
                            );
                        }
                        return Err(error);
                    }
                    rollback.disarm();
                    Ok(created)
                }
                Err(error) => {
                    if let Err(rollback_error) = rollback.rollback() {
                        return Err(error.context(format!(
                            "实例回滚失败: {rollback_error:#}"
                        )));
                    }
                    Err(error)
                }
            }
        })();
        (task, result)
    },
    )
    .await;

    match result {
        Ok((task, Ok(created))) => {
            emit_stage_with_task(
                &app,
                &task_id,
                "ready",
                format!("实例「{}」已创建，整合包安装完成", created.name),
                "success",
            );
            let snapshot = task.complete();
            emit_task_snapshot(&app, &snapshot);
            Ok(created)
        }
        Ok((task, Err(error))) => {
            let message = format!("整合包安装失败: {error:#}");
            let snapshot = if is_cancelled_error(&error) {
                task.cancel()
            } else {
                task.fail_from_error(&error)
            };
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &snapshot);
            Err(message)
        }
        Err(error) => {
            let message = format!("整合包安装任务异常退出: {error}");
            let snapshot = task_handle.snapshot();
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &snapshot);
            Err(message)
        }
    }
}

struct InstanceRollback {
    state: AppState,
    instance_id: String,
    previous_active: String,
    armed: bool,
}

impl InstanceRollback {
    fn disarm(&mut self) {
        self.armed = false;
    }

    fn rollback(&mut self) -> Result<()> {
        if !self.armed {
            return Ok(());
        }
        self.state
            .remove_instance(&self.instance_id, &self.previous_active)?;
        self.armed = false;
        Ok(())
    }
}

impl Drop for InstanceRollback {
    fn drop(&mut self) {
        if let Err(error) = self.rollback() {
            log::error!(
                "could not roll back instance {} after pack install failure: {error:#}",
                self.instance_id
            );
        }
    }
}

fn fetch_catalog(base_url: &str, access_key: &str) -> Result<PackCatalog> {
    let mut base = normalize_base_url(base_url)?;
    let catalog_url = base.join("v1/packs").context("构造整合包目录地址失败")?;
    let client = launcher_core::http::server_client(&catalog_url, CATALOG_TIMEOUT, Policy::none())?;
    let response = send_authorized(&client, catalog_url.clone(), access_key)?;
    let final_url = response.url().clone();
    if final_url.origin() != catalog_url.origin() {
        bail!("服务器 CLI 返回了跨域地址，已拒绝");
    }
    let mut catalog = response
        .json::<PackCatalog>()
        .context("解析服务器整合包目录失败")?;
    validate_pack_catalog(&catalog, final_url.as_str())
        .context("服务器整合包目录未通过安全校验")?;
    for pack in &mut catalog.packs {
        let download = final_url
            .join(&pack.download_url)
            .with_context(|| format!("解析整合包下载地址失败：{}", pack.file_name))?;
        if download.origin() != final_url.origin() {
            bail!("整合包下载地址指向了其他站点，已拒绝");
        }
        pack.download_url = download.to_string();
    }
    base.set_query(None);
    Ok(catalog)
}

fn download_pack(
    base_url: &str,
    access_key: &str,
    pack_id: &str,
    cancel: &CancelToken,
) -> Result<ServerPackDownload> {
    cancel.check()?;
    let pack_id = pack_id.trim();
    if pack_id.is_empty() {
        bail!("整合包 ID 为空");
    }
    let expected_origin = normalize_base_url(base_url)?.origin().ascii_serialization();
    let catalog = fetch_catalog(base_url, access_key)?;
    cancel.check()?;
    let pack = catalog
        .packs
        .iter()
        .find(|pack| pack.id.eq_ignore_ascii_case(pack_id))
        .with_context(|| format!("服务器上没有找到整合包：{pack_id}"))?;

    let directory = std::env::temp_dir().join("Mossbridge").join("packs");
    safe_absolute_directory(&directory)
        .with_context(|| format!("创建整合包缓存目录 {}", directory.display()))?;
    let prefix = pack.sha256.get(..16).unwrap_or(&pack.sha256);
    let relative = format!("{prefix}-{}", pack.file_name);
    let download_url = Url::parse(&pack.download_url).context("整合包下载地址无效")?;
    if download_url.origin().ascii_serialization() != expected_origin {
        bail!("整合包下载地址与服务器 CLI 不在同一站点，已拒绝");
    }

    let client =
        launcher_core::http::server_client(&download_url, DOWNLOAD_TIMEOUT, Policy::none())?;
    let mut source = DownloadSource::new(download_url.as_str(), DownloadSourceKind::Server)
        .with_origin(expected_origin);
    if !access_key.trim().is_empty() {
        source = source.with_header("Authorization", format!("Bearer {}", access_key.trim()));
    }
    let item = DownloadItem::new(&directory, &relative, DownloadResourceKind::PackArchive)
        .with_size(pack.size)
        .with_sha256(pack.sha256.clone())
        .with_timeout(DOWNLOAD_TIMEOUT)
        .with_max_bytes(MAX_PACK_BYTES)
        .with_overwrite(true)
        .with_source(source);
    let report = download::download(&client, &item, cancel, |_| {}).map_err(|error| {
        if error.code() == TaskErrorCode::Cancelled {
            task_failure(TaskErrorCode::Cancelled, "服务器整合包下载已取消")
        } else {
            anyhow::Error::new(error)
        }
    })?;
    cancel.check()?;
    let destination = PathBuf::from(report.path);

    let inspection = inspect_pack_for_display(&destination)?;
    let server = catalog.server.clone().or(inspection.server.clone());
    Ok(ServerPackDownload {
        path: destination.to_string_lossy().into_owned(),
        inspection,
        server,
        owner_id: Some(source_scoped_pack_owner_id(base_url, &pack.id)?),
    })
}

fn source_scoped_pack_owner_id(base_url: &str, pack_id: &str) -> Result<String> {
    let scope = normalize_base_url(base_url)?
        .as_str()
        .trim_end_matches('/')
        .to_ascii_lowercase();
    Ok(format!(
        "pack:source:{scope}:{}",
        pack_id.trim().to_ascii_lowercase()
    ))
}

fn normalize_base_url(raw: &str) -> Result<Url> {
    let raw = raw.trim();
    if raw.is_empty() {
        bail!("服务器 CLI 地址为空");
    }
    let candidate = if raw.contains("://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    };
    Url::parse(&launcher_core::normalize_cli_url(&candidate)?).context("服务器 CLI 地址无效")
}

// Only a bound device can reuse its own credential. Invitations must go
// through enrollment and must never be forwarded to pack endpoints.
fn pack_credential(base_url: &str, explicit: &str) -> Result<String> {
    let base = normalize_base_url(base_url)?;
    let key = explicit.trim();
    if key.starts_with("mbi_") {
        bail!("请先用邀请码绑定服务器账户");
    }
    if !key.is_empty() {
        return Ok(key.to_owned());
    }
    Ok(launcher_core::load_server_account_token(base.as_str())?.unwrap_or_default())
}

fn send_authorized(client: &Client, url: Url, access_key: &str) -> Result<Response> {
    let expected_origin = url.origin().ascii_serialization();
    let mut current = url;
    for redirect_count in 0..=3_u8 {
        let mut request = client.get(current.clone());
        if !access_key.trim().is_empty() {
            request = request.bearer_auth(access_key.trim());
        }
        let response = request
            .send()
            .with_context(|| format!("连接服务器 CLI 失败：{current}"))?;
        if response.status().is_redirection() {
            if redirect_count == 3 {
                bail!("服务器 CLI 目录请求重定向次数过多");
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .context("服务器 CLI 返回了缺少 Location 的重定向")?
                .to_str()
                .context("服务器 CLI 重定向地址不是有效文本")?;
            let next = current
                .join(location)
                .with_context(|| format!("服务器 CLI 重定向地址无效：{location}"))?;
            validate_catalog_redirect(&expected_origin, &current, &next)?;
            current = next;
            continue;
        }
        if matches!(response.status().as_u16(), 401 | 403) {
            bail!("鉴权失败，请填写邀请码或重新绑定服务器账户");
        }
        if response.status() == reqwest::StatusCode::NOT_FOUND {
            bail!("服务器 CLI 没有提供整合包目录");
        }
        if !response.status().is_success() {
            bail!("服务器 CLI 返回 HTTP {}", response.status());
        }
        let final_origin = response.url().origin().ascii_serialization();
        if !final_origin.eq_ignore_ascii_case(&expected_origin) {
            bail!("服务器 CLI 返回了跨域地址，已拒绝");
        }
        return Ok(response);
    }
    bail!("服务器 CLI 目录请求重定向次数过多")
}

fn validate_catalog_redirect(expected_origin: &str, current: &Url, next: &Url) -> Result<()> {
    if !matches!(next.scheme(), "http" | "https") || next.host_str().is_none() {
        bail!("服务器 CLI 重定向到了不支持的地址");
    }
    if !next.username().is_empty()
        || next
            .as_str()
            .split('/')
            .nth(2)
            .is_some_and(|authority| authority.contains('@'))
    {
        bail!("服务器 CLI 重定向地址包含账号或密钥");
    }
    if current.scheme() == "https" && next.scheme() != "https" {
        bail!("服务器 CLI 重定向降低了 HTTPS 安全性");
    }
    let actual_origin = next.origin().ascii_serialization();
    if !actual_origin.eq_ignore_ascii_case(expected_origin) {
        bail!("服务器 CLI 重定向到了其他站点，已拒绝");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        resolve_pack_auto_join, resolve_pack_server, send_authorized, source_scoped_pack_owner_id,
        validate_catalog_redirect,
    };
    use reqwest::redirect::Policy;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::thread;
    use std::time::Duration;
    use url::Url;

    #[test]
    #[ignore = "Requires an isolated CLI project and a disposable invitation"]
    fn invited_player_can_download_server_pack() -> anyhow::Result<()> {
        let base = std::env::var("MOSS_TEST_CLI")?;
        let code = std::env::var("MOSS_TEST_INVITATION")?;
        let url = super::normalize_base_url(&base)?;
        let config = launcher_core::fetch_account_config(url.as_str())?;
        assert!(config.enrollment_requires_key);
        assert!(super::fetch_catalog(&base, &code).is_err());
        let register =
            |name| launcher_core::enroll_account(url.as_str(), Some(&code), name, "Smoke test");
        let name = format!("Test{}", std::process::id());
        let enrolled = register(&name)?;
        assert!(register("SecondPlayer").is_err());
        let token = &enrolled.device_token;
        assert!(launcher_core::verify_account_session(url.as_str(), token, Some(&name))?.allowed);
        let catalog = super::fetch_catalog(&base, token)?;
        assert_eq!(catalog.server, config.server);
        let pack = catalog
            .packs
            .iter()
            .max_by_key(|pack| pack.size)
            .expect("published pack");
        let result = super::download_pack(&base, token, &pack.id, &super::CancelToken::new())?;
        assert_eq!(result.inspection.server, config.server);
        let inspection = serde_json::to_value(result.inspection)?;
        assert_eq!(inspection["autoJoin"], true);
        assert_eq!(inspection["installSupported"], true);
        println!(
            "Verified {} bytes, game {}",
            pack.size, inspection["gameVersion"]
        );
        Ok(())
    }

    fn read_request(stream: &mut TcpStream) -> String {
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("set read timeout");
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 1024];
        loop {
            let read = stream.read(&mut buffer).expect("read request");
            assert!(read > 0, "client closed the request early");
            bytes.extend_from_slice(&buffer[..read]);
            if bytes.windows(4).any(|window| window == b"\r\n\r\n") {
                break;
            }
        }
        String::from_utf8(bytes).expect("request is valid UTF-8")
    }

    #[test]
    fn catalog_redirect_policy_rejects_cross_origin_and_insecure_targets() {
        let current = Url::parse("https://portal.example/v1/packs").expect("current URL");
        let same_origin = Url::parse("https://portal.example/final").expect("same origin URL");
        assert!(
            validate_catalog_redirect(
                &current.origin().ascii_serialization(),
                &current,
                &same_origin
            )
            .is_ok()
        );

        let cross_origin = Url::parse("https://mirror.example/v1/packs").expect("cross origin URL");
        assert!(
            validate_catalog_redirect(
                &current.origin().ascii_serialization(),
                &current,
                &cross_origin
            )
            .is_err()
        );

        let downgrade = Url::parse("http://portal.example/final").expect("downgrade URL");
        assert!(
            validate_catalog_redirect(
                &current.origin().ascii_serialization(),
                &current,
                &downgrade
            )
            .is_err()
        );

        let credentials = Url::parse("https://user@portal.example/final").expect("credential URL");
        assert!(
            validate_catalog_redirect(
                &current.origin().ascii_serialization(),
                &current,
                &credentials
            )
            .is_err()
        );
    }

    #[test]
    fn portal_defaults_to_https_and_never_forwards_invitations() {
        assert_eq!(
            super::normalize_base_url("play.example.org:35386")
                .unwrap()
                .as_str(),
            "https://play.example.org:35386/"
        );
        assert!(super::normalize_base_url("http://play.example.org:35386").is_err());
        assert!(super::normalize_base_url("http://127.0.0.1:35386").is_ok());
        assert!(super::pack_credential("play.example.org:35386", " mbi_123 ").is_err());
    }

    #[test]
    fn pack_owner_is_scoped_to_the_catalog_origin() {
        let pack_id = format!("{:016x}", 42_u64);
        let first = source_scoped_pack_owner_id("https://one.example", &pack_id).unwrap();
        let second = source_scoped_pack_owner_id("https://two.example", &pack_id).unwrap();
        let repeated = source_scoped_pack_owner_id("https://one.example/", &pack_id).unwrap();

        assert_ne!(first, second);
        assert_eq!(first, repeated);
    }

    #[test]
    fn authorized_catalog_redirects_keep_the_bearer_on_the_same_origin() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("test server address");
        let server = thread::spawn(move || {
            for index in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let request = read_request(&mut stream);
                let request_lower = request.to_ascii_lowercase();
                let expected_path = if index == 0 { "/v1/packs" } else { "/final" };
                assert!(
                    request_lower.starts_with(&format!("get {expected_path} http/1.1")),
                    "unexpected request: {request_lower}"
                );
                assert!(
                    request_lower.contains("authorization: bearer test-key"),
                    "authorization header was not forwarded: {request_lower}"
                );
                if index == 0 {
                    stream
                        .write_all(
                            b"HTTP/1.1 302 Found\r\nLocation: /final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .expect("write redirect");
                } else {
                    stream
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        )
                        .expect("write response");
                }
            }
        });

        let client = reqwest::blocking::Client::builder()
            .redirect(Policy::none())
            .timeout(Duration::from_secs(5))
            .build()
            .expect("build client");
        let url = Url::parse(&format!("http://{address}/v1/packs")).expect("catalog URL");
        let response = send_authorized(&client, url, "test-key").expect("authorized redirect");
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        server.join().expect("test server");
    }

    #[test]
    fn embedded_pack_server_is_opt_in_and_auto_join_is_independent() {
        assert_eq!(
            resolve_pack_server(None, Some(" mc.example.com:25565 ")),
            "mc.example.com:25565"
        );
        assert_eq!(
            resolve_pack_server(Some("   "), Some("mc.example.com:25565")),
            ""
        );
        assert_eq!(
            resolve_pack_server(Some(" custom.example.com:25565 "), Some("mc.example.com")),
            "custom.example.com:25565"
        );

        assert!(resolve_pack_auto_join(None, true, "mc.example.com"));
        assert!(!resolve_pack_auto_join(None, false, "mc.example.com"));
        assert!(!resolve_pack_auto_join(Some(true), true, ""));
        assert!(resolve_pack_auto_join(Some(true), false, "mc.example.com"));
        assert!(!resolve_pack_auto_join(Some(false), true, "mc.example.com"));
    }
}
