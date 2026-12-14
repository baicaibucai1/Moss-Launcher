use crate::commands::{
    emit_stage_with_task, emit_task_snapshot, emit_task_stage, prepare_instance_runtime,
    resolve_instance_java,
};
use crate::instances::{CreateInstanceRequest, InstanceView};
use crate::tasks::AppTask;
use crate::{AppState, BusyGuard};
use anyhow::Context;
use launcher_core::paths::GamePaths;
use launcher_core::{
    InstalledVersion, LoaderKind, ManagedFileStore, http, is_cancelled_error, loader_catalog,
    modrinth::{
        ModrinthClient, ModrinthInstallReport, ModrinthInstalledMods, ModrinthPlan,
        ModrinthPlanOptions, ModrinthReleasePolicy, ModrinthSearchIndex, ModrinthSearchQuery,
        ModrinthSearchResults, ModrinthSide, ModrinthVersion, ModrinthVersionFilter,
    },
    mods::{
        ModScanReport, add_local_mod, delete_mod_with_options, scan_instance_mods, set_mod_enabled,
    },
    safe_absolute_directory, version_catalog,
};
use serde::Serialize;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, State};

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
    let java = resolve_instance_java(state, &instance)
        .map(|runtime| runtime.path)
        .ok();
    let client = http::client()?;
    let installed: InstalledVersion = prepare_instance_runtime(
        &client,
        &paths,
        &instance,
        java.as_deref(),
        |stage, message| {
            context.set_phase(stage);
            emit_task_stage(app, &context, stage, message, "info");
        },
        &cancel,
    )?;
    install_marker.finish()?;
    context.set_phase("completed");
    let instance = state.instance_by_id(&instance_id)?;
    context.set_steps(1, 1);
    emit_task_stage(
        app,
        &context,
        "completed",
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
        scan_instance_mods(&instance.game_root)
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
        add_local_mod(&instance.game_root, PathBuf::from(source_path).as_path())
            .map_err(|error| format!("添加本地模组失败: {error:#}"))?;
        scan_instance_mods(&instance.game_root)
            .map_err(|error| format!("扫描实例模组失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("模组操作任务异常退出: {error}"))?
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

fn load_modrinth_plan(
    instance: &crate::instances::ActiveInstance,
    version_id: &str,
    include_beta: bool,
    include_alpha: bool,
) -> anyhow::Result<ModrinthPlan> {
    let loader = modrinth_loader(instance.loader.as_ref().map(|l| l.kind).ok_or_else(|| {
        anyhow::anyhow!("实例没有安装模组加载器。请先安装 Fabric、Forge、NeoForge 或 Quilt")
    })?)
    .map_err(anyhow::Error::msg)?;
    let client = ModrinthClient::official().map_err(|error| error.into_anyhow())?;
    let store = ManagedFileStore::load(&instance.game_root)
        .map_err(|error| anyhow::anyhow!("读取实例文件所有权失败: {error:#}"))?;
    let installed = ModrinthInstalledMods::from_managed_store(&store);
    let mut policy = ModrinthReleasePolicy::release_only();
    if include_beta {
        policy = policy.with_beta();
    }
    if include_alpha {
        policy = policy.with_prerelease();
    }
    let options = ModrinthPlanOptions::new(
        instance
            .minecraft_version
            .clone()
            .ok_or_else(|| anyhow::anyhow!("实例没有声明 Minecraft 版本"))?,
        loader,
    )
    .release_policy(policy);
    client
        .plan(version_id, &options, Some(&installed))
        .map_err(|error| error.into_anyhow())
}

#[tauri::command]
pub async fn plan_modrinth_install(
    state: State<'_, AppState>,
    instance_id: String,
    version_id: String,
    include_beta: Option<bool>,
    include_alpha: Option<bool>,
) -> Result<ModrinthPlan, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let instance = state
            .instance_by_id(&instance_id)
            .map_err(|error| format!("读取实例失败: {error:#}"))?;
        load_modrinth_plan(
            &instance,
            &version_id,
            include_beta.unwrap_or(false),
            include_alpha.unwrap_or(false),
        )
        .map_err(|error| format!("生成 Modrinth 安装计划失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("Modrinth 安装计划任务异常退出: {error}"))?
}

#[tauri::command]
pub async fn install_modrinth(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    version_id: String,
    include_beta: Option<bool>,
    include_alpha: Option<bool>,
) -> Result<ModrinthInstallReport, String> {
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "modrinth-install")?;
    let task_id = task.id();
    let context = task.context();
    let app_for_task = app.clone();
    let state_for_task = state.clone();
    let context_for_task = context.clone();
    let joined = tauri::async_runtime::spawn_blocking(
        move || -> (AppTask, anyhow::Result<ModrinthInstallReport>) {
            let result = (|| -> anyhow::Result<ModrinthInstallReport> {
                context_for_task.set_phase("checking");
                emit_task_stage(
                    &app_for_task,
                    &context_for_task,
                    "checking",
                    "正在解析 Modrinth 依赖与兼容性",
                    "info",
                );
                let instance = state_for_task.instance_by_id(&instance_id)?;
                let plan = load_modrinth_plan(
                    &instance,
                    &version_id,
                    include_beta.unwrap_or(false),
                    include_alpha.unwrap_or(false),
                )?;
                if !plan.is_installable() {
                    let issues = plan
                        .blocking_issues()
                        .map(|issue| issue.message.clone())
                        .collect::<Vec<_>>()
                        .join("；");
                    anyhow::bail!(
                        "Modrinth 安装计划存在阻断问题：{}",
                        if issues.is_empty() {
                            "未知依赖冲突"
                        } else {
                            &issues
                        }
                    );
                }
                let cancel = context_for_task.cancel_token();
                context_for_task.set_phase("downloading");
                context_for_task.set_steps(
                    plan.download_items.len() as u64,
                    plan.download_items.len() as u64,
                );
                context_for_task.set_bytes(0, plan.total_bytes);
                let client = ModrinthClient::official().map_err(|error| error.into_anyhow())?;
                let progress_context = context_for_task.clone();
                let progress_app = app_for_task.clone();
                let report = client
                    .install(&instance.game_root, &plan, &cancel, |progress| {
                        progress_context.set_steps(
                            progress.completed_files as u64,
                            progress.total_files as u64,
                        );
                        progress_context.set_bytes(progress.completed_bytes, progress.total_bytes);
                        emit_task_stage(
                            &progress_app,
                            &progress_context,
                            match progress.phase {
                                launcher_core::modrinth::ModrinthInstallPhase::Commit => {
                                    "installing"
                                }
                                launcher_core::modrinth::ModrinthInstallPhase::Download => {
                                    "downloading"
                                }
                            },
                            progress.message,
                            "info",
                        );
                    })
                    .map_err(|error| error.into_anyhow())?;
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
            let message = if is_cancelled_error(&error) {
                "Modrinth 安装已取消".to_string()
            } else {
                format!("Modrinth 安装失败: {error:#}")
            };
            let snapshot = if is_cancelled_error(&error) {
                task.cancel()
            } else {
                task.fail_from_error(&error)
            };
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &snapshot);
            Err(message)
        }
        Err(error) => Err(format!("Modrinth 安装任务异常退出: {error}")),
    }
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
