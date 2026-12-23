pub(crate) mod migration;
mod recovery;
use crate::commands::{
    emit_stage_with_task, emit_task_snapshot, emit_task_stage, prepare_instance_runtime,
};
use crate::instances::{CreateInstanceRequest, InstanceView};
use crate::tasks::AppTask;
use crate::{AppState, BusyGuard};
use anyhow::Context;
use launcher_core::paths::GamePaths;
use launcher_core::{
    CancelToken, InstalledVersion, LoaderKind, TaskFailure, http, is_cancelled_error,
    loader_catalog,
    mod_cache::{ModCache, ModCacheStats},
    mod_compatibility::{
        ModChangeOperation, ModChangePreview, ModCompatibilityContext, ModCompatibilityReport,
        ModRuntimeEnvironment, analyze_instance_mods as analyze_instance_mod_compatibility,
        preview_mod_changes as preview_instance_mod_changes,
    },
    mod_icons::ModIconPayload,
    mod_import::{
        LocalModImportOptions, LocalModImportReport, LocalModImportStatus,
        LocalModInspectionReport, import_local_mods as import_local_mod_files,
        inspect_local_mods as inspect_local_mod_files,
    },
    mod_recommendation::{
        ModRecommendationProgress, ModRecommendationRequest, RecommendationCompatibilityStatus,
        ResolvedModInstallation, resolve_mod_installation as resolve_candidate_installation,
    },
    modrinth::{
        ModrinthClient, ModrinthErrorCode, ModrinthInstallAuthorization, ModrinthInstallError,
        ModrinthInstallReport, ModrinthPlan, ModrinthPlanIssue, ModrinthPlanIssueKind,
        ModrinthPlanOptions, ModrinthReleasePolicy, ModrinthReplacementConfirmation,
        ModrinthSearchIndex, ModrinthSearchQuery, ModrinthSearchResults, ModrinthSide,
        ModrinthVersion, ModrinthVersionFilter,
    },
    mods::{
        ModScanReport, delete_mod_with_options, scan_instance_mods_with_cache, set_mod_enabled,
    },
    safe_absolute_directory, version_catalog,
};
use serde::Serialize;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, State};

fn modrinth_error(context: &str, error: anyhow::Error) -> ModrinthInstallError {
    if let Some(structured) = error.downcast_ref::<ModrinthInstallError>() {
        return structured.clone();
    }
    if let Some(error) = error.downcast_ref::<launcher_core::modrinth::ModrinthError>() {
        return ModrinthInstallError::from_modrinth_ref(error);
    }
    ModrinthInstallError::other(format!("{context}：{error}"), Some(format!("{error:#}")))
}

struct GameInstallMarkerGuard {
    state_root: PathBuf,
    instance_id: String,
    cancel: launcher_core::CancelToken,
    settled: bool,
}

impl GameInstallMarkerGuard {
    fn begin(
        state_root: PathBuf,
        instance_id: String,
        cancel: launcher_core::CancelToken,
    ) -> anyhow::Result<Self> {
        launcher_core::begin_game_install(&state_root, &instance_id)
            .context("记录实例安装状态失败")?;
        Ok(Self {
            state_root,
            instance_id,
            cancel,
            settled: false,
        })
    }

    fn finish(&mut self) -> anyhow::Result<()> {
        let result = launcher_core::finish_game_install(&self.state_root, &self.instance_id)
            .context("完成实例安装状态失败");
        if result.is_ok() {
            self.settled = true;
        }
        result
    }
}

impl Drop for GameInstallMarkerGuard {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let _ = if self.cancel.is_cancelled() {
            launcher_core::interrupt_game_install(&self.state_root, &self.instance_id)
        } else {
            launcher_core::fail_game_install(&self.state_root, &self.instance_id)
        };
    }
}

fn default_install() -> bool {
    true
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MinecraftVersionView {
    id: String,
    version_type: String,
    url: String,
    sha1: String,
    release_time: String,
    installed: bool,
    java_major: Option<u32>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MinecraftVersionCatalogView {
    mirror: bool,
    schema_version: u32,
    fetched_at: u64,
    stale: bool,
    latest_release: Option<String>,
    latest_snapshot: Option<String>,
    versions: Vec<MinecraftVersionView>,
}

fn data_root(state: &AppState) -> PathBuf {
    state
        .install_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state.install_root.clone())
}

#[tauri::command]
pub fn get_game_source() -> launcher_core::game_sources::GameSource {
    launcher_core::game_sources::policy()
}

#[tauri::command]
pub fn set_game_source(
    state: State<'_, AppState>,
    source: launcher_core::game_sources::GameSource,
) -> Result<(), String> {
    let path = data_root(&state).join("game-source.json");
    let bytes = serde_json::to_vec(&source).map_err(|e| e.to_string())?;
    crate::instances::atomic_write_file(&path, &bytes)
        .map_err(|e| format!("保存下载源失败: {e:#}"))?;
    launcher_core::game_sources::set_policy(source);
    Ok(())
}

fn catalog_cache_dir(state: &AppState) -> anyhow::Result<PathBuf> {
    let directory = data_root(state).join("catalog-cache");
    safe_absolute_directory(&directory)
        .with_context(|| format!("创建版本目录缓存 {}", directory.display()))
}

pub(crate) fn mod_cache_dir(state: &AppState) -> anyhow::Result<PathBuf> {
    let directory = data_root(state).join("mod-cache");
    safe_absolute_directory(&directory)
        .with_context(|| format!("创建模组缓存目录 {}", directory.display()))
}

fn cached_version_json_path(cache_dir: &Path, version_id: &str) -> anyhow::Result<PathBuf> {
    version_catalog::validate_version_id(version_id)?;
    let directory = safe_absolute_directory(&cache_dir.join("versions").join(version_id))
        .with_context(|| format!("创建版本元数据缓存目录 {version_id}"))?;
    Ok(directory.join(format!("{version_id}.json")))
}

#[tauri::command]
pub async fn list_minecraft_versions(
    state: State<'_, AppState>,
    refresh: Option<bool>,
) -> Result<MinecraftVersionCatalogView, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<MinecraftVersionCatalogView> {
        let cache_dir = catalog_cache_dir(&state)?;
        let cache_path = cache_dir.join(launcher_core::game_sources::catalog_file());
        let client = http::client_with_timeout(std::time::Duration::from_secs(20))?;
        let mut catalog = version_catalog::load_version_catalog_in(
            &cache_dir,
            &client,
            &cache_path,
            refresh.unwrap_or(false),
        )?;
        let runtime_root = state
            .active_instance()
            .map(|instance| instance.runtime_root)
            .unwrap_or_else(|_| state.install_root.clone());
        let versions_dir = runtime_root.join("versions");
        version_catalog::mark_installed(&mut catalog, &versions_dir)?;
        let versions = catalog
            .versions
            .iter()
            .map(|version| {
                let java_major = if version.installed {
                    version_catalog::read_installed_java_major(&versions_dir, &version.id)
                        .ok()
                        .flatten()
                        .and_then(|major| {
                            launcher_core::java::resolve_java_major(&version.id, Some(major))
                        })
                } else {
                    None
                };
                MinecraftVersionView {
                    id: version.id.clone(),
                    version_type: version.version_type.clone(),
                    url: version.url.clone(),
                    sha1: version.sha1.clone(),
                    release_time: version.release_time.clone(),
                    installed: version.installed,
                    java_major,
                }
            })
            .collect();
        Ok(MinecraftVersionCatalogView {
            mirror: catalog.mirror,
            schema_version: catalog.schema_version,
            fetched_at: catalog.fetched_at,
            stale: catalog.stale,
            latest_release: catalog.latest_release().map(|v| v.id.clone()),
            latest_snapshot: catalog.latest_snapshot().map(|v| v.id.clone()),
            versions,
        })
    })
    .await
    .map_err(|error| format!("版本目录任务异常退出: {error}"))?
    .map_err(|error| format!("读取 Minecraft 版本目录失败: {error:#}"))
}

#[tauri::command]
pub async fn list_loader_versions(
    kind: LoaderKind,
    minecraft_version: String,
    refresh: Option<bool>,
) -> Result<Vec<loader_catalog::LoaderVersion>, String> {
    let _ = refresh;
    tauri::async_runtime::spawn_blocking(move || {
        loader_catalog::fetch_loader_versions(kind, &minecraft_version)
            .map_err(|error| format!("读取加载器版本目录失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("加载器目录任务异常退出: {error}"))?
}

#[tauri::command]
pub async fn get_minecraft_version_java_major(
    state: State<'_, AppState>,
    version_id: String,
) -> Result<Option<u32>, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<Option<u32>> {
        version_catalog::validate_version_id(&version_id)?;
        let cache_dir = catalog_cache_dir(&state)?;
        let cache_path = cache_dir.join(launcher_core::game_sources::catalog_file());
        let client = http::client_with_timeout(std::time::Duration::from_secs(20))?;
        let catalog =
            version_catalog::load_version_catalog_in(&cache_dir, &client, &cache_path, false)?;
        let summary = catalog
            .find_version(&version_id)
            .with_context(|| format!("Minecraft 版本 {version_id} 不在官方清单中"))?;
        let path = cached_version_json_path(&cache_dir, &version_id)?;
        let metadata = launcher_core::game_sources::download_metadata(&client, summary, &path);
        match metadata {
            Ok(_) => {
                let declared = version_catalog::read_java_major(&path)?;
                Ok(launcher_core::java::resolve_java_major(
                    &version_id,
                    declared,
                ))
            }
            Err(error) => {
                if let Some(major) =
                    launcher_core::java::default_java_major_for_minecraft(&version_id)
                {
                    Ok(Some(major))
                } else {
                    Err(error)
                }
            }
        }
    })
    .await
    .map_err(|error| format!("版本 Java 检查任务异常退出: {error}"))?
    .map_err(|error| format!("读取版本 Java 要求失败: {error:#}"))
}

fn install_task(
    app: &AppHandle,
    state: &AppState,
    task: &AppTask,
    instance_id: String,
) -> anyhow::Result<InstanceView> {
    let context = task.context();
    let cancel = context.cancel_token();
    let instance = state.instance_by_id(&instance_id)?;
    task.handle().bind_instance(&instance.id);
    let mut install_marker = GameInstallMarkerGuard::begin(
        instance.state_root.clone(),
        instance.id.clone(),
        cancel.clone(),
    )?;

    context.set_phase("checking");
    emit_task_stage(
        app,
        &context,
        "checking",
        format!("正在检查「{}」的安装环境", instance.name),
        "info",
    );
    let paths =
        GamePaths::with_runtime_root(instance.game_root.clone(), instance.runtime_root.clone());
    let client = http::client()?;
    let emit = |stage: &str, message: String| {
        context.set_phase(stage);
        emit_task_stage(app, &context, stage, message, "info");
    };
    let installed: InstalledVersion = launcher_core::install_recovery::with_retry(
        &cancel,
        || {
            let java = recovery::installer_java(state, &instance, &cancel, emit, |done, total| {
                context.set_bytes(done, total)
            })?;
            context.set_bytes(0, 0);
            prepare_instance_runtime(&client, &paths, &instance, java.as_deref(), app, &context)
        },
        |reason| {
            context.set_phase("retrying");
            emit_task_stage(app, &context, "retrying", reason.to_string(), "warning");
        },
    )?;
    install_marker.finish()?;
    context.set_phase("completed");
    let instance = state.instance_by_id(&instance_id)?;
    context.set_steps(1, 1);
    emit_task_stage(
        app,
        &context,
        "ready",
        format!("「{}」已准备完成：{}", instance.name, installed.id),
        "success",
    );
    state
        .list_instances()?
        .instances
        .into_iter()
        .find(|view| view.id == instance_id)
        .ok_or_else(|| anyhow::anyhow!("实例不存在：{instance_id}"))
}

fn finish_install_task(
    app: &AppHandle,
    task: AppTask,
    task_id: &launcher_core::TaskId,
    result: anyhow::Result<InstanceView>,
    success_message: String,
) -> Result<InstanceView, String> {
    match result {
        Ok(view) => {
            emit_stage_with_task(app, task_id, "ready", success_message, "success");
            let snapshot = task.complete();
            emit_task_snapshot(app, &snapshot);
            Ok(view)
        }
        Err(error) => {
            let message = if is_cancelled_error(&error) {
                "实例安装已取消".to_string()
            } else {
                format!("实例安装失败: {error:#}")
            };
            let snapshot = if is_cancelled_error(&error) {
                task.cancel()
            } else {
                task.fail_from_error(&error)
            };
            emit_stage_with_task(app, task_id, "error", &message, "error");
            emit_task_snapshot(app, &snapshot);
            Err(message)
        }
    }
}

#[tauri::command]
pub async fn create_game_instance(
    app: AppHandle,
    state: State<'_, AppState>,
    request: CreateInstanceRequest,
    install: Option<bool>,
    migration: Option<migration::Approval>,
) -> Result<InstanceView, String> {
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "game-install")?;
    task.context().set_phase("creating-instance");
    let task_id = task.id();
    let app_for_task = app.clone();
    let state_for_task = state.clone();
    let install = install.unwrap_or_else(default_install);

    let joined =
        tauri::async_runtime::spawn_blocking(move || -> (AppTask, anyhow::Result<InstanceView>) {
            let result = (|| -> anyhow::Result<InstanceView> {
                if let Some(approval) = migration {
                    let context = task.context();
                    context.set_phase("migrating");
                    emit_task_stage(
                        &app_for_task,
                        &context,
                        "migrating",
                        "正在校验并复制选定的实例文件",
                        "info",
                    );
                    return migration::apply(
                        &state_for_task,
                        request,
                        approval,
                        &context.cancel_token(),
                        |id| install_task(&app_for_task, &state_for_task, &task, id),
                    );
                }
                let created = state_for_task.create_instance(&request)?;
                if !install {
                    return Ok(created);
                }
                install_task(&app_for_task, &state_for_task, &task, created.id.clone())
            })();
            // The task is consumed by install_task on success; on earlier
            // failures it is dropped by the closure and becomes interrupted.
            (task, result)
        })
        .await;

    match joined {
        Ok((task, result)) => finish_install_task(
            &app,
            task,
            &task_id,
            result,
            "实例已创建并完成游戏文件安装".to_string(),
        ),
        Err(error) => Err(format!("后台实例安装任务异常退出: {error}")),
    }
}

#[tauri::command]
pub async fn install_instance(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
) -> Result<InstanceView, String> {
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "game-install")?;
    task.context().set_phase("checking");
    let task_id = task.id();
    let app_for_task = app.clone();
    let state_for_task = state.clone();
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let id = instance_id.clone();
        let result = install_task(&app_for_task, &state_for_task, &task, id);
        (task, result)
    })
    .await;
    match joined {
        Ok((task, result)) => finish_install_task(
            &app,
            task,
            &task_id,
            result,
            "实例运行文件已准备完成".to_string(),
        ),
        Err(error) => Err(format!("后台实例安装任务异常退出: {error}")),
    }
}

#[tauri::command]
pub async fn list_instance_mods(
    state: State<'_, AppState>,
    instance_id: String,
) -> Result<ModScanReport, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let instance = state
            .instance_by_id(&instance_id)
            .map_err(|error| format!("读取实例失败: {error:#}"))?;
        let cache_dir =
            mod_cache_dir(&state).map_err(|error| format!("读取模组缓存目录失败: {error:#}"))?;
        let mut cache = ModCache::new(cache_dir);
        scan_instance_mods_with_cache(&instance.game_root, &mut cache)
            .map_err(|error| format!("扫描实例模组失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("模组扫描任务异常退出: {error}"))?
}

#[tauri::command]
pub async fn set_instance_mod_enabled(
    state: State<'_, AppState>,
    instance_id: String,
    relative_path: String,
    enabled: bool,
) -> Result<(), String> {
    let state = state.inner().clone();
    let busy = BusyGuard::acquire(&state)
        .ok_or_else(|| "已有任务正在进行，请等待当前操作结束".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _busy = busy;
        let instance = state
            .instance_by_id(&instance_id)
            .map_err(|error| format!("读取实例失败: {error:#}"))?;
        crate::backups::before_mod_update(&state, &instance, &launcher_core::CancelToken::new())
            .map_err(|e| format!("保留模组回退点失败，已停止操作。{e:#}"))?;
        set_mod_enabled(&instance.game_root, &relative_path, enabled)
            .map_err(|error| format!("更新模组启用状态失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("模组操作任务异常退出: {error}"))?
}

#[tauri::command]
pub async fn delete_instance_mod(
    state: State<'_, AppState>,
    instance_id: String,
    relative_path: String,
    allow_managed: Option<bool>,
) -> Result<(), String> {
    let state = state.inner().clone();
    let busy = BusyGuard::acquire(&state)
        .ok_or_else(|| "已有任务正在进行，请等待当前操作结束".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _busy = busy;
        let instance = state
            .instance_by_id(&instance_id)
            .map_err(|error| format!("读取实例失败: {error:#}"))?;
        crate::backups::before_mod_update(&state, &instance, &launcher_core::CancelToken::new())
            .map_err(|e| format!("保留模组回退点失败，已停止操作。{e:#}"))?;
        delete_mod_with_options(
            &instance.game_root,
            &relative_path,
            allow_managed.unwrap_or(false),
        )
        .map_err(|error| format!("删除模组失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("模组操作任务异常退出: {error}"))?
}

#[tauri::command]
pub async fn add_instance_mod(
    state: State<'_, AppState>,
    instance_id: String,
    source_path: String,
) -> Result<ModScanReport, String> {
    let state = state.inner().clone();
    let busy = BusyGuard::acquire(&state)
        .ok_or_else(|| "已有任务正在进行，请等待当前操作结束".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _busy = busy;
        let instance = state
            .instance_by_id(&instance_id)
            .map_err(|error| format!("读取实例失败: {error:#}"))?;
        let cache_dir =
            mod_cache_dir(&state).map_err(|error| format!("读取模组缓存目录失败: {error:#}"))?;
        let mut cache = ModCache::new(cache_dir);
        crate::backups::before_mod_update(&state, &instance, &launcher_core::CancelToken::new())
            .map_err(|e| format!("保留模组回退点失败，已停止操作。{e:#}"))?;
        let report = import_local_mod_files(
            &instance.game_root,
            &mut cache,
            &[source_path],
            &LocalModImportOptions::default(),
            &launcher_core::CancelToken::new(),
        )
        .map_err(|error| format!("添加本地模组失败: {error:#}"))?;
        if let Some(item) = report.items.iter().find(|item| {
            matches!(
                item.status,
                LocalModImportStatus::NeedsConfirmation
                    | LocalModImportStatus::Conflict
                    | LocalModImportStatus::Failed
                    | LocalModImportStatus::Cancelled
            )
        }) {
            return Err(format!("添加本地模组失败: {}", item.message));
        }
        scan_instance_mods_with_cache(&instance.game_root, &mut cache)
            .map_err(|error| format!("扫描实例模组失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("模组操作任务异常退出: {error}"))?
}

#[tauri::command]
pub async fn inspect_local_mods(
    state: State<'_, AppState>,
    instance_id: String,
    paths: Vec<String>,
) -> Result<LocalModInspectionReport, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let instance = state
            .instance_by_id(&instance_id)
            .map_err(|error| format!("读取实例失败: {error:#}"))?;
        let cache_dir =
            mod_cache_dir(&state).map_err(|error| format!("读取模组缓存目录失败: {error:#}"))?;
        let mut cache = ModCache::new(cache_dir);
        inspect_local_mod_files(&instance.game_root, &mut cache, &paths)
            .map_err(|error| format!("检查本地模组失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("本地模组检查任务异常退出: {error}"))?
}

#[tauri::command]
pub async fn import_local_mods(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    paths: Vec<String>,
    replace_existing: Option<bool>,
    replace_paths: Option<Vec<String>>,
) -> Result<LocalModImportReport, String> {
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "local-mod-import")?;
    let task_id = task.id();
    let context = task.context();
    context.set_phase("checking");
    context.set_steps(0, paths.len() as u64);
    emit_task_snapshot(&app, &context.handle().snapshot());
    emit_task_stage(
        &app,
        &context,
        "checking",
        format!("正在准备导入 {} 个本地模组", paths.len()),
        "info",
    );
    let app_for_task = app.clone();
    let state_for_task = state.clone();
    let context_for_task = context.clone();
    let joined = tauri::async_runtime::spawn_blocking(
        move || -> (AppTask, anyhow::Result<LocalModImportReport>) {
            let result = (|| -> anyhow::Result<LocalModImportReport> {
                let instance = state_for_task.instance_by_id(&instance_id)?;
                let cache_dir = mod_cache_dir(&state_for_task)?;
                let mut cache = ModCache::new(cache_dir);
                let options = LocalModImportOptions {
                    replace_existing: replace_existing.unwrap_or(false),
                    replace_paths: replace_paths.unwrap_or_default(),
                };
                context_for_task.set_phase("backup");
                crate::backups::before_mod_update(
                    &state_for_task,
                    &instance,
                    &context_for_task.cancel_token(),
                )?;
                context_for_task.set_phase("importing");
                emit_task_stage(
                    &app_for_task,
                    &context_for_task,
                    "importing",
                    format!("正在导入 {} 个本地模组", paths.len()),
                    "info",
                );
                let report = import_local_mod_files(
                    &instance.game_root,
                    &mut cache,
                    &paths,
                    &options,
                    &context_for_task.cancel_token(),
                )?;
                context_for_task.set_steps(paths.len() as u64, paths.len() as u64);
                Ok(report)
            })();
            (task, result)
        },
    )
    .await;

    match joined {
        Ok((task, Ok(report))) => {
            let snapshot = if report.cancelled {
                let message = format!("本地模组导入已取消：已处理 {} 个文件", report.items.len());
                emit_stage_with_task(&app, &task_id, "cancelled", &message, "info");
                task.cancel()
            } else {
                let level =
                    if report.failed > 0 || report.conflicts > 0 || report.needs_confirmation > 0 {
                        "warning"
                    } else {
                        "success"
                    };
                emit_stage_with_task(
                    &app,
                    &task_id,
                    "completed",
                    format!(
                        "导入完成：新增 {}，替换 {}，跳过 {}，需确认 {}，冲突 {}，失败 {}",
                        report.imported,
                        report.replaced,
                        report.skipped,
                        report.needs_confirmation,
                        report.conflicts,
                        report.failed
                    ),
                    level,
                );
                task.complete()
            };
            emit_task_snapshot(&app, &snapshot);
            Ok(report)
        }
        Ok((task, Err(error))) => {
            let message = format!("导入本地模组失败: {error:#}");
            let snapshot = task.fail_from_error(&error);
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &snapshot);
            Err(message)
        }
        Err(error) => Err(format!("本地模组导入任务异常退出: {error}")),
    }
}

#[tauri::command]
pub async fn get_mod_icon(
    state: State<'_, AppState>,
    cache_key: String,
) -> Result<Option<ModIconPayload>, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cache_dir =
            mod_cache_dir(&state).map_err(|error| format!("读取模组缓存目录失败: {error:#}"))?;
        let mut cache = ModCache::new(cache_dir);
        cache
            .get_icon_payload(&cache_key)
            .map_err(|error| format!("读取模组图标失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("模组图标读取任务异常退出: {error}"))?
}

#[tauri::command]
pub async fn get_mod_cache_stats(state: State<'_, AppState>) -> Result<ModCacheStats, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cache_dir =
            mod_cache_dir(&state).map_err(|error| format!("读取模组缓存目录失败: {error:#}"))?;
        ModCache::new(cache_dir)
            .stats()
            .map_err(|error| format!("读取模组缓存状态失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("模组缓存状态任务异常退出: {error}"))?
}

#[tauri::command]
pub async fn clear_mod_cache(state: State<'_, AppState>) -> Result<ModCacheStats, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cache_dir =
            mod_cache_dir(&state).map_err(|error| format!("读取模组缓存目录失败: {error:#}"))?;
        let mut cache = ModCache::new(cache_dir);
        cache
            .clear()
            .map_err(|error| format!("清理模组缓存失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("清理模组缓存任务异常退出: {error}"))?
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceModCount {
    instance_id: String,
    count: usize,
}

#[tauri::command]
pub async fn list_instance_mod_counts(
    state: State<'_, AppState>,
) -> Result<Vec<InstanceModCount>, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let list = state
            .list_instances()
            .map_err(|error| format!("读取实例列表失败: {error:#}"))?;
        let mut counts = Vec::with_capacity(list.instances.len());
        for instance in list.instances {
            let count =
                launcher_core::mods::count_instance_mods(std::path::Path::new(&instance.game_root))
                    .unwrap_or(0);
            counts.push(InstanceModCount {
                instance_id: instance.id,
                count,
            });
        }
        Ok(counts)
    })
    .await
    .map_err(|error| format!("模组统计任务异常退出: {error}"))?
}

fn modrinth_loader(kind: LoaderKind) -> Result<&'static str, String> {
    match kind {
        LoaderKind::Vanilla => Err(
            "原版实例没有模组加载器。请先在“版本与加载器”中安装 Fabric、Forge、NeoForge 或 Quilt"
                .to_string(),
        ),
        LoaderKind::Fabric => Ok("fabric"),
        LoaderKind::Forge => Ok("forge"),
        LoaderKind::NeoForge => Ok("neoforge"),
        LoaderKind::Quilt => Ok("quilt"),
    }
}

#[tauri::command]
pub async fn search_modrinth_mods(
    query: String,
    game_version: String,
    loader: LoaderKind,
    offset: Option<u32>,
    limit: Option<u32>,
    index: Option<String>,
) -> Result<ModrinthSearchResults, String> {
    let loader = modrinth_loader(loader)?;
    tauri::async_runtime::spawn_blocking(move || {
        let client = ModrinthClient::official().map_err(|error| error.to_string())?;
        let index = match index.as_deref().unwrap_or("relevance") {
            "downloads" => ModrinthSearchIndex::Downloads,
            "updated" => ModrinthSearchIndex::Updated,
            "newest" => ModrinthSearchIndex::Newest,
            "follows" => ModrinthSearchIndex::Follows,
            _ => ModrinthSearchIndex::Relevance,
        };
        let query = ModrinthSearchQuery::new(query)
            .game_version(game_version)
            .loader(loader)
            .client_side(ModrinthSide::Required)
            .page(limit.unwrap_or(20).clamp(1, 50), offset.unwrap_or(0))
            .index(index);
        client.search(&query).map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| format!("Modrinth 搜索任务异常退出: {error}"))?
}

#[tauri::command]
pub async fn list_modrinth_project_versions(
    project_id: String,
    game_version: String,
    loader: LoaderKind,
) -> Result<Vec<ModrinthVersion>, String> {
    let loader = modrinth_loader(loader)?;
    tauri::async_runtime::spawn_blocking(move || {
        let client = ModrinthClient::official().map_err(|error| error.to_string())?;
        let filter = ModrinthVersionFilter::new()
            .game_version(game_version)
            .loader(loader);
        client
            .versions(&project_id, &filter)
            .map_err(|error| error.to_string())
    })
    .await
    .map_err(|error| format!("Modrinth 版本任务异常退出: {error}"))?
}

fn recommendation_plan_options(
    environment: &ModRuntimeEnvironment,
    release_policy: ModrinthReleasePolicy,
    max_depth: usize,
    max_entries: usize,
) -> ModrinthPlanOptions {
    let loader = match environment.loader.as_ref().map(|loader| loader.kind) {
        Some(LoaderKind::Fabric) => "fabric",
        Some(LoaderKind::Forge) => "forge",
        Some(LoaderKind::NeoForge) => "neoforge",
        Some(LoaderKind::Quilt) => "quilt",
        _ => "unknown",
    };
    let mut options = ModrinthPlanOptions::new(
        environment.minecraft_version.clone().unwrap_or_default(),
        loader,
    )
    .release_policy(release_policy)
    .limits(max_depth, max_entries)
    .java_major(environment.java_major)
    .side(environment.side);
    options.loader_version = environment
        .loader
        .as_ref()
        .map(|loader| loader.version.clone());
    options
}

fn compatibility_plan_issue(
    project_id: &str,
    version_id: Option<&str>,
    message: impl Into<String>,
    technical_details: Option<String>,
) -> ModrinthPlanIssue {
    let message = message.into();
    let message = message.trim();
    ModrinthPlanIssue {
        kind: ModrinthPlanIssueKind::Conflict,
        project_id: Some(project_id.to_string()),
        version_id: version_id.map(str::to_string),
        dependency_type: None,
        message: if message.is_empty() {
            "当前版本未通过兼容性检查，不能直接安装。".to_string()
        } else {
            message.to_string()
        },
        blocking: true,
        code: Some(ModrinthErrorCode::CompatibilityConflict),
        technical_details,
    }
}

fn compatibility_gate_issues(resolution: &ResolvedModInstallation) -> Vec<ModrinthPlanIssue> {
    let selected = resolution.selected.as_ref();
    let project_id = selected
        .map(|selected| selected.project_id.clone())
        .unwrap_or_else(|| resolution.project_id.clone());
    let version_id = selected
        .map(|selected| selected.version_id.clone())
        .or_else(|| resolution.requested_version_id.clone());
    let mut issues = Vec::new();
    let Some(selected) = selected else {
        let warning = resolution
            .warnings
            .iter()
            .find(|warning| !warning.trim().is_empty());
        issues.push(compatibility_plan_issue(
            &project_id,
            version_id.as_deref(),
            warning
                .map(|warning| format!("没有找到可安装的模组版本：{warning}"))
                .unwrap_or_else(|| "没有找到可安装的模组版本。".to_string()),
            None,
        ));
        return issues;
    };
    match selected.compatibility_status {
        RecommendationCompatibilityStatus::Incompatible => {
            for issue in &selected.blocking_issues {
                issues.push(compatibility_plan_issue(
                    &project_id,
                    version_id.as_deref(),
                    issue.message.clone(),
                    Some(format!(
                        "compatibility issue: {:?} ({})",
                        issue.code, issue.source
                    )),
                ));
            }
            if issues.is_empty() {
                let reason = selected.recommendation_reason.trim();
                issues.push(compatibility_plan_issue(
                    &project_id,
                    version_id.as_deref(),
                    if reason.is_empty() {
                        "所选版本与当前实例不兼容，不能直接安装。".to_string()
                    } else {
                        format!("所选版本与当前实例不兼容，不能直接安装：{reason}")
                    },
                    None,
                ));
            }
        }
        RecommendationCompatibilityStatus::Unverified => {
            let reason = selected
                .metadata_conflicts
                .iter()
                .find(|conflict| !conflict.blocking)
                .map(|conflict| conflict.message.trim())
                .unwrap_or_else(|| selected.recommendation_reason.trim());
            issues.push(compatibility_plan_issue(
                &project_id,
                version_id.as_deref(),
                if reason.is_empty() {
                    "兼容性待验证，暂不能直接安装该版本。".to_string()
                } else if reason.starts_with("兼容性待验证") {
                    reason.to_string()
                } else {
                    format!("兼容性待验证，暂不能直接安装：{reason}")
                },
                Some("recommendation compatibility status: unverified".to_string()),
            ));
        }
        RecommendationCompatibilityStatus::Unavailable => {
            let reason = selected.recommendation_reason.trim();
            issues.push(compatibility_plan_issue(
                &project_id,
                version_id.as_deref(),
                if reason.is_empty() {
                    "候选版本当前不可用，不能安装。".to_string()
                } else {
                    format!("候选版本当前不可用，不能安装：{reason}")
                },
                None,
            ));
        }
        _ => {
            issues.push(compatibility_plan_issue(
                &project_id,
                version_id.as_deref(),
                "当前安装方案未通过兼容性验证，不能直接安装。",
                Some(format!(
                    "recommendation compatibility status: {}",
                    selected.compatibility_status.as_str()
                )),
            ));
        }
    }
    issues
}

fn compatibility_install_error(
    resolution: &ResolvedModInstallation,
    issues: Vec<ModrinthPlanIssue>,
) -> ModrinthInstallError {
    let issues = if issues.is_empty() {
        compatibility_gate_issues(resolution)
    } else {
        issues
    };
    let message = issues
        .iter()
        .map(|issue| issue.message.trim())
        .filter(|message| !message.is_empty())
        .collect::<Vec<_>>()
        .join("；");
    let message = if message.is_empty() {
        "无法生成可安装的 Modrinth 安装计划。".to_string()
    } else {
        message
    };
    let mut error = ModrinthInstallError::other(
        message,
        Some(format!(
            "projectId={}, requestedVersionId={:?}, installable={}",
            resolution.project_id, resolution.requested_version_id, resolution.installable
        )),
    );
    error.code = ModrinthErrorCode::CompatibilityConflict;
    error.plan = resolution.plan.clone().map(Box::new);
    error.conflicts = issues.into_boxed_slice();
    error
}

#[allow(clippy::too_many_arguments)]
fn resolve_modrinth_installation(
    instance: &crate::instances::ActiveInstance,
    cache_root: &Path,
    version_id: &str,
    include_beta: bool,
    include_alpha: bool,
    compatibility_context: ModCompatibilityContext,
    max_depth: usize,
    max_entries: usize,
    cancel: &CancelToken,
    progress: impl FnMut(ModRecommendationProgress),
) -> Result<ResolvedModInstallation, ModrinthInstallError> {
    let version_id = version_id.trim();
    if version_id.is_empty() {
        return Err(ModrinthInstallError::other(
            "Modrinth 版本 ID 为空，请选择要安装的模组版本。",
            Some("version_id is empty".to_string()),
        ));
    }
    let loader = instance
        .loader
        .as_ref()
        .map(|loader| loader.kind)
        .ok_or_else(|| {
            ModrinthInstallError::other(
                "实例没有安装模组加载器。请先安装 Fabric、Forge、NeoForge 或 Quilt",
                Some("instance has no mod loader".to_string()),
            )
        })?;
    modrinth_loader(loader).map_err(|message| {
        ModrinthInstallError::other(message, Some("unsupported mod loader".to_string()))
    })?;
    if instance
        .minecraft_version
        .as_deref()
        .is_none_or(|version| version.trim().is_empty())
    {
        return Err(ModrinthInstallError::other(
            "实例没有声明 Minecraft 版本，无法解析模组安装方案。",
            Some("instance has no Minecraft version".to_string()),
        ));
    }
    let client = ModrinthClient::official().map_err(ModrinthInstallError::from_modrinth_error)?;
    let version = client
        .version_with_cancel(version_id, cancel)
        .map_err(|error| modrinth_error("读取 Modrinth 版本信息失败", error.into_anyhow()))?;
    let environment = compatibility_environment(instance);
    let mut policy = ModrinthReleasePolicy::release_only();
    if include_beta {
        policy = policy.with_beta();
    }
    if include_alpha {
        policy = policy.with_prerelease();
    }
    let request = ModRecommendationRequest::new(
        instance.id.clone(),
        instance.game_root.clone(),
        cache_root.to_path_buf(),
        environment,
        version.project_id.clone(),
    )
    .version_id(Some(version.id.clone()))
    .release_policy(policy)
    .compatibility_context(compatibility_context)
    .limits(1, max_depth, max_entries);
    resolve_candidate_installation(&request, &client, cancel, progress)
        .map_err(|error| modrinth_error("解析 Modrinth 模组安装方案失败", error))
}

#[allow(clippy::too_many_arguments)]
fn load_modrinth_plan(
    instance: &crate::instances::ActiveInstance,
    cache_root: &Path,
    version_id: &str,
    include_beta: bool,
    include_alpha: bool,
    compatibility_context: ModCompatibilityContext,
    max_depth: usize,
    max_entries: usize,
    cancel: &CancelToken,
    progress: impl FnMut(ModRecommendationProgress),
) -> Result<ModrinthPlan, ModrinthInstallError> {
    let resolution = resolve_modrinth_installation(
        instance,
        cache_root,
        version_id,
        include_beta,
        include_alpha,
        compatibility_context,
        max_depth,
        max_entries,
        cancel,
        progress,
    )?;
    let Some(mut plan) = resolution.plan.clone() else {
        return Err(compatibility_install_error(&resolution, Vec::new()));
    };
    if !resolution.installable {
        if plan.primary.is_none() {
            return Err(compatibility_install_error(&resolution, Vec::new()));
        }
        if plan.is_installable() {
            let issues = compatibility_gate_issues(&resolution);
            if issues.is_empty() {
                return Err(compatibility_install_error(&resolution, Vec::new()));
            }
            plan.conflicts.extend(issues);
            let environment = compatibility_environment(instance);
            let mut policy = ModrinthReleasePolicy::release_only();
            if include_beta {
                policy = policy.with_beta();
            }
            if include_alpha {
                policy = policy.with_prerelease();
            }
            let options = recommendation_plan_options(&environment, policy, max_depth, max_entries);
            launcher_core::modrinth::refresh_plan_token(&mut plan, &options).map_err(|error| {
                modrinth_error("刷新 Modrinth 安装计划校验信息失败", error.into_anyhow())
            })?;
        }
        if plan.is_installable() {
            return Err(compatibility_install_error(&resolution, Vec::new()));
        }
    }
    Ok(plan)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn plan_modrinth_install(
    state: State<'_, AppState>,
    instance_id: String,
    version_id: String,
    include_beta: Option<bool>,
    include_alpha: Option<bool>,
    max_depth: Option<usize>,
    max_entries: Option<usize>,
    context: Option<ModCompatibilityContext>,
) -> Result<ModrinthPlan, ModrinthInstallError> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let instance = state.instance_by_id(&instance_id).map_err(|error| {
            ModrinthInstallError::other(
                "读取实例失败，请刷新实例列表后重试。",
                Some(format!("{error:#}")),
            )
        })?;
        let cache_root = mod_cache_dir(&state).map_err(|error| {
            ModrinthInstallError::other(
                format!("准备模组缓存目录失败：{error:#}"),
                Some(format!("{error:#}")),
            )
        })?;
        let cancel = CancelToken::new();
        load_modrinth_plan(
            &instance,
            &cache_root,
            &version_id,
            include_beta.unwrap_or(false),
            include_alpha.unwrap_or(false),
            context.unwrap_or_default(),
            max_depth.unwrap_or(6),
            max_entries.unwrap_or(32),
            &cancel,
            |_| {},
        )
    })
    .await
    .map_err(|error| {
        ModrinthInstallError::other(
            "Modrinth 安装计划任务异常退出，请重试。",
            Some(format!("{error}")),
        )
    })?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn install_modrinth(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    version_id: String,
    include_beta: Option<bool>,
    include_alpha: Option<bool>,
    plan_token: Option<String>,
    replacement_confirmations: Option<Vec<ModrinthReplacementConfirmation>>,
    max_depth: Option<usize>,
    max_entries: Option<usize>,
    context: Option<ModCompatibilityContext>,
) -> Result<ModrinthInstallReport, ModrinthInstallError> {
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "modrinth-install").map_err(|error| {
        ModrinthInstallError::other(
            "无法开始 Modrinth 安装任务，请稍后重试。",
            Some(format!("{error:#}")),
        )
    })?;
    let task_id = task.id();
    let task_context = task.context();
    let app_for_task = app.clone();
    let state_for_task = state.clone();
    let context_for_task = task_context.clone();
    let authorization = ModrinthInstallAuthorization {
        plan_token,
        replacement_confirmations: replacement_confirmations.unwrap_or_default(),
    };
    let joined = tauri::async_runtime::spawn_blocking(
        move || -> (AppTask, Result<ModrinthInstallReport, ModrinthInstallError>) {
            let result = (|| -> Result<ModrinthInstallReport, ModrinthInstallError> {
                context_for_task.set_phase("checking");
                emit_task_stage(
                    &app_for_task,
                    &context_for_task,
                    "checking",
                    "正在解析 Modrinth 依赖与兼容性",
                    "info",
                );
                let instance = state_for_task
                    .instance_by_id(&instance_id)
                    .map_err(|error| {
                        ModrinthInstallError::other(
                            "读取实例失败，请刷新实例列表后重试。",
                            Some(format!("{error:#}")),
                        )
                    })?;
                let cache_root = mod_cache_dir(&state_for_task).map_err(|error| {
                    ModrinthInstallError::other(
                        format!("准备模组缓存目录失败：{error:#}"),
                        Some(format!("{error:#}")),
                    )
                })?;
                let cancel = context_for_task.cancel_token();
                let resolve_progress_app = app_for_task.clone();
                let resolve_progress_context = context_for_task.clone();
                let plan = load_modrinth_plan(
                    &instance,
                    &cache_root,
                    &version_id,
                    include_beta.unwrap_or(false),
                    include_alpha.unwrap_or(false),
                    context.unwrap_or_default(),
                    max_depth.unwrap_or(6),
                    max_entries.unwrap_or(32),
                    &cancel,
                    move |update| {
                        resolve_progress_context.set_phase(update.phase.clone());
                        resolve_progress_context.set_steps(update.completed, update.total.max(1));
                        emit_task_stage(
                            &resolve_progress_app,
                            &resolve_progress_context,
                            &update.phase,
                            update.message,
                            "info",
                        );
                    },
                )?;
                ModrinthClient::authorize_install(&plan, &authorization)?;
                if plan
                    .replacements
                    .iter()
                    .any(|r| r.installed_relative_path.starts_with("mods/"))
                    || plan
                        .download_items
                        .iter()
                        .any(|d| d.relative_path.starts_with("mods/"))
                {
                    context_for_task.set_phase("backup");
                    crate::backups::before_mod_update(&state_for_task, &instance, &cancel)
                        .map_err(|error| {
                            ModrinthInstallError::other(
                                "创建模组回退点失败，更新已停止。",
                                Some(format!("{error:#}")),
                            )
                        })?;
                }
                context_for_task.set_phase("downloading");
                context_for_task.set_steps(
                    plan.download_items.len() as u64,
                    plan.download_items.len() as u64,
                );
                context_for_task.set_bytes(0, plan.total_bytes);
                let client = ModrinthClient::official()
                    .map_err(ModrinthInstallError::from_modrinth_error)?;
                let progress_context = context_for_task.clone();
                let progress_app = app_for_task.clone();
                let report = client
                    .install_authorized(
                        &instance.game_root,
                        &plan,
                        &authorization,
                        &cancel,
                        |progress| {
                            progress_context.set_steps(
                                progress.completed_files as u64,
                                progress.total_files as u64,
                            );
                            progress_context
                                .set_bytes(progress.completed_bytes, progress.total_bytes);
                            emit_task_stage(
                                &progress_app,
                                &progress_context,
                                match progress.phase {
                                    launcher_core::modrinth::ModrinthInstallPhase::Commit => {
                                        "committing"
                                    }
                                    launcher_core::modrinth::ModrinthInstallPhase::Download => {
                                        "downloading"
                                    }
                                },
                                progress.message,
                                "info",
                            );
                        },
                    )
                    .map_err(|error| error.with_plan(&plan))?;
                context_for_task.set_phase("completed");
                emit_task_stage(
                    &app_for_task,
                    &context_for_task,
                    "completed",
                    format!(
                        "已安装 {} 个模组文件（{} 字节）",
                        report.installed.len(),
                        report.bytes
                    ),
                    "success",
                );
                Ok(report)
            })();
            (task, result)
        },
    )
    .await;

    match joined {
        Ok((task, Ok(report))) => {
            emit_stage_with_task(
                &app,
                &task_id,
                "ready",
                format!("Modrinth 安装完成：{} 个文件", report.installed.len()),
                "success",
            );
            let snapshot = task.complete();
            emit_task_snapshot(&app, &snapshot);
            Ok(report)
        }
        Ok((task, Err(error))) => {
            let message = error.message.clone();
            log::warn!(
                "Modrinth installation failed: code={:?}, details={:?}",
                error.code,
                error.technical_details
            );
            let snapshot = if error.code == ModrinthErrorCode::Cancelled {
                task.cancel()
            } else {
                let failure =
                    anyhow::Error::new(TaskFailure::new(error.task_error_code(), message.clone()));
                task.fail_from_error(&failure)
            };
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &snapshot);
            Err(error)
        }
        Err(error) => Err(ModrinthInstallError::other(
            "Modrinth 安装任务异常退出，请重试。",
            Some(format!("{error}")),
        )),
    }
}

fn offline_compatibility_java_major(instance: &crate::instances::ActiveInstance) -> Option<u32> {
    if let Some(major) = instance.java.major.filter(|major| *major > 0) {
        return Some(major);
    }
    let version = instance.minecraft_version.as_deref()?.trim();
    if version.is_empty() {
        return None;
    }
    let loader_id = instance.loader.as_ref().map_or_else(
        || version.to_string(),
        |loader| match loader.kind {
            LoaderKind::Vanilla => version.to_string(),
            LoaderKind::Fabric | LoaderKind::Quilt => {
                let prefix = if loader.kind == LoaderKind::Fabric {
                    "fabric-loader"
                } else {
                    "quilt-loader"
                };
                format!("{prefix}-{}-{version}", loader.version)
            }
            LoaderKind::NeoForge => format!("neoforge-{}", loader.version),
            LoaderKind::Forge => format!("forge-{version}-{}", loader.version),
        },
    );
    let paths = GamePaths::with_runtime_root(&instance.game_root, &instance.runtime_root);
    version_catalog::read_java_major_with_inherits(&paths.versions_dir(), &loader_id)
        .ok()
        .flatten()
        .or_else(|| {
            (loader_id != version)
                .then(|| {
                    version_catalog::read_java_major_with_inherits(&paths.versions_dir(), version)
                        .ok()
                        .flatten()
                })
                .flatten()
        })
        .or_else(|| launcher_core::java::default_java_major_for_minecraft(version))
}

pub(crate) fn compatibility_environment(
    instance: &crate::instances::ActiveInstance,
) -> ModRuntimeEnvironment {
    ModRuntimeEnvironment::new(
        instance.id.clone(),
        instance.minecraft_version.clone(),
        instance.loader.clone(),
    )
    .with_java_major(offline_compatibility_java_major(instance))
    .with_side(launcher_core::mod_dependencies::ModEnvironment::Client)
}

#[tauri::command]
pub async fn analyze_instance_mods(
    state: State<'_, AppState>,
    instance_id: String,
    context: Option<ModCompatibilityContext>,
) -> Result<ModCompatibilityReport, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let instance = state
            .instance_by_id(&instance_id)
            .map_err(|error| format!("读取实例失败：{error:#}"))?;
        let environment = compatibility_environment(&instance);
        analyze_instance_mod_compatibility(
            &instance.game_root,
            &environment,
            &context.unwrap_or_default(),
        )
        .map_err(|error| format!("分析模组兼容性失败：{error:#}"))
    })
    .await
    .map_err(|error| format!("模组兼容性分析任务异常退出：{error}"))?
}

#[tauri::command]
pub async fn preview_mod_changes(
    state: State<'_, AppState>,
    instance_id: String,
    operations: Vec<ModChangeOperation>,
    context: Option<ModCompatibilityContext>,
) -> Result<ModChangePreview, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let instance = state
            .instance_by_id(&instance_id)
            .map_err(|error| format!("读取实例失败：{error:#}"))?;
        let environment = compatibility_environment(&instance);
        preview_instance_mod_changes(
            &instance.game_root,
            &environment,
            &operations,
            &context.unwrap_or_default(),
        )
        .map_err(|error| format!("模拟模组变更失败：{error:#}"))
    })
    .await
    .map_err(|error| format!("模组变更模拟任务异常退出：{error}"))?
}

#[cfg(test)]
mod tests {
    use super::GameInstallMarkerGuard;
    use launcher_core::{CancelToken, GameInstallStatus, read_game_install_status};
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn game_install_guard_records_cancellation_failure_and_completion_independently() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let parent = std::env::temp_dir().join(format!(
            "mossbridge-install-guard-{}-{unique}",
            std::process::id()
        ));
        let cancelled_root = parent.join("cancelled");
        let failed_root = parent.join("failed");
        let completed_root = parent.join("completed");
        for root in [&cancelled_root, &failed_root, &completed_root] {
            fs::create_dir_all(root).expect("create state root");
        }

        let cancelled = CancelToken::new();
        cancelled.cancel();
        {
            let _guard = GameInstallMarkerGuard::begin(
                cancelled_root.clone(),
                "instance-cancelled".to_string(),
                cancelled,
            )
            .expect("begin cancelled install");
        }
        assert_eq!(
            read_game_install_status(&cancelled_root, "instance-cancelled").unwrap(),
            Some(GameInstallStatus::Interrupted)
        );

        {
            let _guard = GameInstallMarkerGuard::begin(
                failed_root.clone(),
                "instance-failed".to_string(),
                CancelToken::new(),
            )
            .expect("begin failing install");
        }
        assert_eq!(
            read_game_install_status(&failed_root, "instance-failed").unwrap(),
            Some(GameInstallStatus::Failed)
        );

        {
            let mut guard = GameInstallMarkerGuard::begin(
                completed_root.clone(),
                "instance-completed".to_string(),
                CancelToken::new(),
            )
            .expect("begin completed install");
            guard.finish().expect("finish install");
        }
        assert_eq!(
            read_game_install_status(&completed_root, "instance-completed").unwrap(),
            None
        );

        fs::remove_dir_all(parent).expect("remove test roots");
    }
}
