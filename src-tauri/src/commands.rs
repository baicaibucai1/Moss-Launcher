use crate::ActiveLaunch;
use crate::instances::{CreateInstanceRequest, InstanceList, InstanceView};
use crate::tasks::AppTask;
use crate::{AppState, BusyGuard};
use anyhow::Context;
use launcher_core::{
    GamePaths, InstalledVersion, IsolationMode, LaunchConfig, LoaderKind, LoaderRef,
    MinecraftProfile, PackContent, PackDescriptor, PackExportOptions, PackExportReport, PackFormat,
    TaskId, TaskSnapshot, authenticate_with_device_code, find_java, http, inspect_java,
    inspect_pack, microsoft_client_id, ping_server, refresh_saved_account, saved_profile, sign_out,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use tauri::{AppHandle, Emitter, Manager, State};

const GAME_VERSION: &str = "1.21.1";
pub(crate) const REQUIRED_JAVA_MAJOR: u32 = 21;
const COMPILED_MICROSOFT_CLIENT_ID: Option<&str> = option_env!("MOSSBRIDGE_MS_CLIENT_ID");

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LauncherStatus {
    launcher_version: String,
    data_root: String,
    install_root: String,
    instance_id: String,
    instance_name: String,
    instance_server: String,
    instance_auto_join: bool,
    java_path: Option<String>,
    java_version: Option<String>,
    java_error: Option<String>,
    java_required_major: Option<u32>,
    java_install_supported: bool,
    game_version: String,
    curseforge_key_configured: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemMemoryStatus {
    installed_mb: Option<u64>,
    total_mb: u64,
    available_mb: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaMatchStatus {
    required_major: u32,
    found: bool,
    path: Option<String>,
    version: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreparedGame {
    installed: bool,
    version: String,
    data_root: String,
    install_root: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct JavaInstallResult {
    path: String,
    version: String,
    major: u32,
    task_id: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) enum LauncherVisibility {
    #[default]
    Keep,
    Minimize,
    Tray,
    TrayAndRestore,
}

impl LauncherVisibility {
    fn on_game_started(self, app: &AppHandle) -> bool {
        if self == Self::Keep {
            return false;
        }
        let Some(window) = app.get_webview_window("main") else {
            return false;
        };
        if !window.is_visible().unwrap_or(false) || window.is_minimized().unwrap_or(true) {
            return false;
        }
        let result = match self {
            Self::Keep => return false,
            Self::Minimize => window.minimize(),
            Self::Tray | Self::TrayAndRestore if app.tray_by_id("main").is_some() => window.hide(),
            Self::Tray | Self::TrayAndRestore => {
                log::warn!("系统托盘不可用，保留启动器窗口");
                return false;
            }
        };
        if let Err(error) = result {
            log::warn!("无法调整启动器窗口状态: {error}");
            return false;
        }
        self == Self::TrayAndRestore
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchRequest {
    instance_id: String,
    #[serde(default)]
    launcher_visibility: LauncherVisibility,
    world: Option<String>,
    #[serde(default)]
    fullscreen: Option<bool>,
    #[serde(default)]
    priority: launcher_core::launch::GamePriority,
    username: String,
    memory_mb: u32,
    server: Option<String>,
    #[serde(default)]
    friend_room_id: Option<u32>,
    #[serde(default)]
    friend_instance_id: Option<String>,
    #[serde(default)]
    mod_selection: Option<crate::diagnosis::Selection>,
    width: u32,
    height: u32,
    #[serde(default)]
    language: Option<String>,
    #[serde(default)]
    mouse_sensitivity: Option<f32>,
    #[serde(default)]
    master_volume: Option<f32>,
    #[serde(default)]
    client_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LaunchStarted {
    pid: u32,
    started_at: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountStatus {
    configured: bool,
    profile: Option<MinecraftProfile>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CurseForgeKeyStatus {
    configured: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportInstanceRequest {
    destination: String,
    include_user_files: bool,
    #[serde(default)]
    instance_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackInspection {
    recommended_memory_mb: Option<u32>,
    path: String,
    file_name: String,
    format: PackFormat,
    name: String,
    version: String,
    game_version: Option<String>,
    loader: Option<LoaderRef>,
    pub(crate) server: Option<String>,
    pub(crate) server_name: Option<String>,
    auto_join: bool,
    file_count: usize,
    client_file_count: usize,
    hashed_file_count: usize,
    total_download_bytes: u64,
    override_count: usize,
    download_hosts: Vec<String>,
    package_count: usize,
    embedded_file_count: usize,
    embedded_bytes: u64,
    content: Vec<PackContent>,
    install_supported: bool,
    install_blocked_reason: Option<String>,
    confidence: f32,
    missing: Vec<String>,
    warnings: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct StagePayload {
    stage: String,
    message: String,
    level: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ExitedPayload {
    #[serde(skip_serializing_if = "Option::is_none")]
    trial_folder: Option<PathBuf>,
    instance_id: String,
    instance_name: String,
    crash: Option<crate::crash::CrashReport>,
    pid: u32,
    started_at: u64,
    code: Option<i32>,
    success: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct JavaInstallPayload {
    major: u32,
    phase: String,
    message: String,
    downloaded_bytes: Option<u64>,
    total_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    task_id: Option<String>,
}

#[tauri::command]
pub async fn get_launcher_status(state: State<'_, AppState>) -> Result<LauncherStatus, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || build_launcher_status(&state))
        .await
        .map_err(|error| format!("运行环境检查任务失败: {error}"))?
}

#[tauri::command]
pub fn get_system_memory() -> Result<SystemMemoryStatus, String> {
    let memory = crate::system_memory::read_system_memory()
        .ok_or_else(|| "无法读取系统内存信息".to_string())?;
    Ok(SystemMemoryStatus {
        installed_mb: memory.installed_mb,
        total_mb: memory.total_mb,
        available_mb: memory.available_mb,
    })
}

#[tauri::command]
pub fn list_tasks(state: State<'_, AppState>) -> Vec<TaskSnapshot> {
    state.tasks.list()
}

#[tauri::command]
pub fn get_task(task_id: String, state: State<'_, AppState>) -> Result<TaskSnapshot, String> {
    let task_id = TaskId::parse(&task_id).map_err(|error| format!("任务 ID 无效: {error}"))?;
    state
        .tasks
        .snapshot(&task_id)
        .ok_or_else(|| "任务不存在或已过期".to_string())
}

#[tauri::command]
pub fn cancel_task(
    app: AppHandle,
    task_id: String,
    state: State<'_, AppState>,
) -> Result<TaskSnapshot, String> {
    let task_id = TaskId::parse(&task_id).map_err(|error| format!("任务 ID 无效: {error}"))?;
    let snapshot = state
        .tasks
        .cancel(&task_id)
        .ok_or_else(|| "任务不存在或已过期".to_string())?;
    let _ = app.emit("launcher://task", snapshot.clone());
    Ok(snapshot)
}

#[tauri::command]
pub fn get_launch_status(state: State<'_, AppState>) -> Result<Option<ActiveLaunch>, String> {
    state
        .active_launch()
        .map_err(|error| format!("读取启动状态失败: {error:#}"))
}

#[tauri::command]
pub async fn latest_game_crash(
    state: State<'_, AppState>,
    instance_id: String,
) -> Result<Option<crate::crash::CrashReport>, String> {
    let instance = state
        .instance_by_id(&instance_id)
        .map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || crate::crash::latest(&instance.game_root))
        .await
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub(crate) fn pending_game_crash(state: State<'_, AppState>) -> Option<ExitedPayload> {
    state
        .pending_crash
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

#[tauri::command]
pub(crate) fn dismiss_game_crash(state: State<'_, AppState>, pid: u32, started_at: u64) {
    let mut pending = state
        .pending_crash
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if pending
        .as_ref()
        .is_some_and(|p| p.pid == pid && p.started_at == started_at)
    {
        *pending = None;
    }
}

fn report_exit(app: &AppHandle, mut payload: ExitedPayload) {
    if payload.crash.is_some() {
        payload.success = false;
    }
    if !payload.success {
        // The webview may still be subscribing when a restored process exits.
        *app.state::<AppState>()
            .pending_crash
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(payload.clone());
        crate::show_main_window(app);
    }
    let _ = app.emit("launcher://exited", payload);
}

pub(crate) fn monitor_restored_launch(app: AppHandle, state: AppState, pid: u32, started_at: u64) {
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(500));
            let launch = match state.active_launch() {
                Ok(Some(launch)) => launch,
                _ => return,
            };
            if launch.pid != pid || launch.started_at != started_at {
                return;
            }
            if crate::process_is_alive(launch.pid, launch.process_created_at_100ns) {
                continue;
            }

            let crash = state
                .instance_by_id(&launch.instance_id)
                .ok()
                .and_then(|instance| {
                    crate::crash::analyze(&instance.game_root, started_at, pid, None)
                });
            // A recovered process has no wait handle. Only report a crash with evidence.
            report_exit(
                &app,
                ExitedPayload {
                    pid,
                    started_at,
                    trial_folder: None,
                    instance_id: launch.instance_id,
                    instance_name: launch.instance_name,
                    code: None,
                    success: crash.is_none(),
                    crash,
                },
            );
            if let Err(error) = state.clear_active_launch(pid) {
                log::error!("could not clear restored launch state for PID {pid}: {error:#}");
                return;
            }
            crate::mark_idle(&state);
            return;
        }
    });
}

fn build_launcher_status(state: &AppState) -> Result<LauncherStatus, String> {
    let instance = {
        let manager = state
            .instances
            .read()
            .map_err(|_| "实例列表不可用".to_string())?;
        if manager.is_empty() {
            return Ok(LauncherStatus {
                launcher_version: env!("CARGO_PKG_VERSION").to_owned(),
                data_root: state.install_root.to_string_lossy().into_owned(),
                install_root: state.install_root.to_string_lossy().into_owned(),
                instance_id: String::new(),
                instance_name: String::new(),
                instance_server: String::new(),
                instance_auto_join: false,
                java_path: None,
                java_version: None,
                java_error: None,
                java_required_major: None,
                java_install_supported: cfg!(all(windows, target_arch = "x86_64")),
                game_version: String::new(),
                curseforge_key_configured: launcher_core::configured_curseforge_api_key()
                    .ok()
                    .flatten()
                    .is_some(),
            });
        }
        manager
            .active()
            .map_err(|error| format!("读取当前实例失败: {error:#}"))?
    };
    let required_java_major = selected_instance_java_major(state, &instance);
    let mut java = None;
    let java_error = match &required_java_major {
        Err(error) => Some(format!("无法确认 Minecraft Java 要求: {error:#}")),
        Ok(major) => match resolve_instance_java_for_major(state, &instance, *major) {
            Ok(runtime) => {
                java = Some(runtime);
                None
            }
            Err(error) => Some(format!(
                "Minecraft {} 需要 Java {major}: {error:#}",
                instance.minecraft_version.as_deref().unwrap_or("—"),
            )),
        },
    };
    log::info!(
        "launcher status requested: java={}",
        java.as_ref()
            .map(|runtime| runtime.path.display().to_string())
            .unwrap_or_else(|| "missing".to_string())
    );
    let game_version = instance
        .minecraft_version
        .clone()
        .unwrap_or_else(|| GAME_VERSION.to_string());

    Ok(LauncherStatus {
        launcher_version: env!("CARGO_PKG_VERSION").to_string(),
        data_root: instance.game_root.to_string_lossy().into_owned(),
        install_root: state.install_root.to_string_lossy().into_owned(),
        instance_id: instance.id,
        instance_name: instance.name,
        instance_server: instance.server,
        instance_auto_join: instance.auto_join,
        java_path: java
            .as_ref()
            .map(|runtime| runtime.path.to_string_lossy().into_owned()),
        java_version: java.map(|runtime| runtime.version),
        java_error,
        java_required_major: required_java_major.ok(),
        java_install_supported: cfg!(all(windows, target_arch = "x86_64")),
        game_version,
        curseforge_key_configured: launcher_core::configured_curseforge_api_key()
            .ok()
            .flatten()
            .is_some(),
    })
}

#[tauri::command]
pub async fn get_java_match(
    state: State<'_, AppState>,
    major: u32,
) -> Result<JavaMatchStatus, String> {
    if !(1..=100).contains(&major) {
        return Err("Java 主版本超出支持范围".to_string());
    }
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let runtime = find_java(&java_roots(&state), Some(major));
        JavaMatchStatus {
            required_major: major,
            found: runtime.is_some(),
            path: runtime
                .as_ref()
                .map(|runtime| runtime.path.to_string_lossy().into_owned()),
            version: runtime.map(|runtime| runtime.version),
        }
    })
    .await
    .map_err(|error| format!("Java 匹配检查任务失败: {error}"))
}

#[tauri::command]
pub fn get_instances(state: State<'_, AppState>) -> Result<InstanceList, String> {
    state
        .list_instances()
        .map_err(|error| format!("读取实例列表失败: {error:#}"))
}

#[tauri::command]
pub fn switch_instance(id: String, state: State<'_, AppState>) -> Result<InstanceView, String> {
    if id.trim().is_empty() {
        return Err("实例 ID 为空".to_string());
    }

    let state = state.inner().clone();
    let _busy = BusyGuard::acquire(&state)
        .ok_or_else(|| "已有任务正在进行，请等待游戏退出或当前操作结束".to_string())?;
    let result = state.switch_instance(id.trim());
    result.map_err(|error| format!("切换实例失败: {error:#}"))
}

#[tauri::command]
pub fn create_instance(
    request: CreateInstanceRequest,
    state: State<'_, AppState>,
) -> Result<InstanceView, String> {
    let state = state.inner().clone();
    let _busy = BusyGuard::acquire(&state)
        .ok_or_else(|| "已有任务正在进行，请等待游戏退出或当前操作结束".to_string())?;
    let result = state.create_instance(&request);
    result.map_err(|error| format!("创建实例失败: {error:#}"))
}

#[tauri::command]
pub fn update_instance_server(
    instance_id: String,
    server: String,
    auto_join: Option<bool>,
    state: State<'_, AppState>,
) -> Result<InstanceView, String> {
    let _busy = BusyGuard::acquire(&state)
        .ok_or_else(|| "已有任务正在进行，请等待当前操作结束".to_string())?;
    state
        .update_instance_server(&instance_id, &server, auto_join)
        .map_err(|error| format!("保存服务器地址失败: {error:#}"))
}

#[tauri::command]
pub fn update_instance_isolation(
    instance_id: String,
    expected_isolation: String,
    isolation: String,
    state: State<'_, AppState>,
) -> Result<InstanceView, String> {
    let expected_isolation = parse_isolation_mode(&expected_isolation)?;
    let isolation = parse_isolation_mode(&isolation)?;
    state
        .update_instance_isolation(instance_id.trim(), expected_isolation, isolation)
        .map_err(|error| format!("切换实例隔离模式失败：{error:#}"))
}

fn parse_isolation_mode(value: &str) -> Result<IsolationMode, String> {
    match value.trim() {
        "shared" => Ok(IsolationMode::Shared),
        "modded" => Ok(IsolationMode::Modded),
        "full" => Ok(IsolationMode::Full),
        _ => Err(format!("无效的隔离模式：{value}")),
    }
}

#[tauri::command]
pub fn rename_instance(
    id: String,
    name: String,
    state: State<'_, AppState>,
) -> Result<InstanceView, String> {
    state
        .rename_instance(id.trim(), name.trim())
        .map_err(|error| format!("重命名实例失败: {error:#}"))
}

#[tauri::command]
pub async fn copy_instance(
    id: String,
    name: String,
    state: State<'_, AppState>,
) -> Result<InstanceView, String> {
    let state = state.inner().clone();
    let busy = BusyGuard::acquire(&state)
        .ok_or_else(|| "已有任务正在进行，请等待当前操作结束".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _busy = busy;
        state
            .copy_instance(id.trim(), name.trim())
            .map_err(|error| format!("复制实例失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("复制实例任务失败: {error}"))?
}

#[tauri::command]
pub async fn delete_instance(id: String, state: State<'_, AppState>) -> Result<(), String> {
    let state = state.inner().clone();
    let busy = BusyGuard::acquire(&state)
        .ok_or_else(|| "已有任务正在进行，请等待当前操作结束".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _busy = busy;
        let fallback = state
            .list_instances()
            .map_err(|error| format!("读取当前实例失败: {error:#}"))?
            .active_id;
        state
            .remove_instance(id.trim(), &fallback)
            .map_err(|error| format!("删除实例失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("删除实例任务失败: {error}"))?
}

#[tauri::command]
pub async fn inspect_pack_file(path: String) -> Result<PackInspection, String> {
    let path = PathBuf::from(path);
    if path.as_os_str().is_empty() {
        return Err("整合包路径为空".to_string());
    }

    tauri::async_runtime::spawn_blocking(move || inspect_pack_for_display(&path))
        .await
        .map_err(|error| format!("整合包识别任务失败: {error}"))?
        .map_err(|error| format!("整合包识别失败: {error:#}"))
}

#[tauri::command]
pub async fn export_instance_pack(
    app: AppHandle,
    state: State<'_, AppState>,
    request: ExportInstanceRequest,
) -> Result<PackExportReport, String> {
    let destination = request.destination.trim();
    if destination.is_empty() {
        return Err("导出路径为空".to_string());
    }
    let state = state.inner().clone();
    let busy = BusyGuard::acquire(&state)
        .ok_or_else(|| "已有任务正在进行，请等待当前操作结束".to_string())?;
    let instance = match request
        .instance_id
        .as_deref()
        .map(|id| state.instance_by_id(id))
        .unwrap_or_else(|| state.active_instance())
    {
        Ok(instance) => instance,
        Err(error) => {
            return Err(format!("读取实例失败: {error:#}"));
        }
    };
    let game_version = instance
        .minecraft_version
        .clone()
        .unwrap_or_else(|| GAME_VERSION.to_string());
    let version = format!(
        "export-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or_default()
    );
    let options = PackExportOptions {
        server_name: Some(instance.name.clone()),
        name: instance.name,
        version,
        game_version,
        loader: instance.loader,
        server: (!instance.server.trim().is_empty()).then_some(instance.server.clone()),
        auto_join: instance.auto_join && !instance.server.trim().is_empty(),
        include_user_files: request.include_user_files,
    };
    let app_for_task = app.clone();
    let destination = PathBuf::from(destination);
    let game_root = instance.game_root;
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let _busy = busy;
        emit_stage(&app_for_task, "preparing", "正在整理实例文件", "info");
        launcher_core::export_instance_mrpack(&game_root, &destination, &options, |progress| {
            emit_stage(
                &app_for_task,
                "preparing",
                format!(
                    "正在导出整合包 {}/{}：{}",
                    progress.current, progress.total, progress.path
                ),
                "info",
            );
        })
    })
    .await;
    match joined {
        Ok(Ok(report)) => {
            emit_stage(
                &app,
                "ready",
                format!(
                    "整合包导出完成：{} 个文件，{} 字节",
                    report.file_count, report.bytes
                ),
                "success",
            );
            Ok(report)
        }
        Ok(Err(error)) => {
            let message = format!("整合包导出失败: {error:#}");
            emit_stage(&app, "error", &message, "error");
            Err(message)
        }
        Err(error) => {
            let message = format!("整合包导出任务异常退出: {error}");
            emit_stage(&app, "error", &message, "error");
            Err(message)
        }
    }
}

#[tauri::command]
pub async fn install_java(
    app: AppHandle,
    state: State<'_, AppState>,
    major: Option<u32>,
) -> Result<JavaInstallResult, String> {
    let required_major = major.unwrap_or(REQUIRED_JAVA_MAJOR);
    if !(8..=25).contains(&required_major) {
        return Err("Java 版本必须介于 8 和 25 之间".to_string());
    }
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "java-install")?;
    let task_id = task.id();
    let context = task.context();
    context.set_phase("metadata");
    context.set_steps(0, 2);
    emit_task_stage(
        &app,
        &context,
        "metadata",
        format!("正在获取 Temurin Java {required_major} 运行时信息"),
        "info",
    );
    emit_java_install(
        &app,
        required_major,
        "metadata",
        &format!("正在获取 Temurin Java {required_major} 运行时信息"),
        None,
        None,
        Some(&task_id),
    );
    let java_root = state.java_root.clone();
    let required_major_for_task = required_major;
    let app_for_task = app.clone();
    let context_for_task = context.clone();
    let task_id_for_task = task_id.clone();
    let task_handle = task.handle();
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let result = (|| -> anyhow::Result<launcher_core::JavaRuntime> {
            let cancel = context_for_task.cancel_token();
            let mut last_percent = u64::MAX;
            let runtime = launcher_core::install_temurin_jre_with_control(
                &java_root,
                required_major_for_task,
                &cancel,
                |downloaded, total| {
                    context_for_task.set_phase("downloading");
                    context_for_task.set_steps(1, 2);
                    context_for_task.set_bytes(downloaded, total);
                    let percent = downloaded
                        .saturating_mul(100)
                        .checked_div(total)
                        .unwrap_or(0);
                    if percent != last_percent {
                        last_percent = percent;
                        let message = format!(
                            "正在下载 Java {required_major_for_task}：{}%（{} / {} MiB）",
                            percent,
                            downloaded / (1024 * 1024),
                            total / (1024 * 1024)
                        );
                        emit_task_stage(
                            &app_for_task,
                            &context_for_task,
                            "downloading",
                            &message,
                            "info",
                        );
                        emit_java_install(
                            &app_for_task,
                            required_major_for_task,
                            "downloading",
                            &message,
                            Some(downloaded),
                            Some(total),
                            Some(&task_id_for_task),
                        );
                    }
                },
            )?;
            context_for_task.set_phase("verifying");
            context_for_task.set_steps(2, 2);
            emit_task_stage(
                &app_for_task,
                &context_for_task,
                "checking",
                "正在校验并安装 Java 运行时",
                "info",
            );
            emit_java_install(
                &app_for_task,
                required_major_for_task,
                "complete",
                &format!("Java {} 已安装并完成校验", runtime.version),
                None,
                None,
                Some(&task_id_for_task),
            );
            Ok(runtime)
        })();
        (task, result)
    })
    .await;

    match joined {
        Ok((task, Ok(runtime))) => {
            context.set_phase("completed");
            context.set_steps(2, 2);
            emit_stage_with_task(
                &app,
                &task_id,
                "ready",
                format!("Java {} 已安装并完成校验", runtime.version),
                "success",
            );
            let snapshot = task.complete();
            emit_task_snapshot(&app, &snapshot);
            Ok(JavaInstallResult {
                path: runtime.path.to_string_lossy().into_owned(),
                version: runtime.version,
                major: runtime.major,
                task_id: task_id.to_string(),
            })
        }
        Ok((task, Err(error))) => {
            let (snapshot, message) = if launcher_core::is_cancelled_error(&error) {
                let message = "Java 安装已取消".to_string();
                (task.cancel(), message)
            } else {
                let message = format!("Java 安装失败: {error:#}");
                (task.fail_from_error(&error), message)
            };
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &snapshot);
            Err(message)
        }
        Err(error) => {
            let message = format!("Java 安装任务异常退出: {error}");
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &task_handle.snapshot());
            Err(message)
        }
    }
}

pub(crate) fn inspect_pack_for_display(path: &std::path::Path) -> anyhow::Result<PackInspection> {
    let display_path = path.to_string_lossy().into_owned();
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("未命名整合包")
        .to_string();
    let descriptor = inspect_pack(path)?;

    log::info!(
        "inspected modpack {}: format={:?}, files={}, overrides={}",
        display_path,
        descriptor.format,
        descriptor.files.len(),
        descriptor.overrides.len()
    );

    let file_count = descriptor.files.len();
    let client_file_count = descriptor.client_file_count();
    let hashed_file_count = descriptor.hashed_file_count();
    let total_download_bytes = descriptor.total_download_bytes();
    let override_count = descriptor.overrides.len();
    let download_hosts = descriptor.download_hosts();
    let package_count = descriptor.packages.len();
    let embedded_file_count = descriptor.embedded_file_count;
    let embedded_bytes = descriptor.embedded_bytes;
    let install_blocked_reason = pack_install_blocker(&descriptor);
    let install_supported = install_blocked_reason.is_none();

    Ok(PackInspection {
        recommended_memory_mb: descriptor.recommended_memory_mb,
        path: display_path,
        file_name,
        format: descriptor.format,
        name: descriptor.name,
        version: descriptor.version,
        game_version: descriptor.game_version,
        loader: descriptor.loader,
        server: descriptor.server,
        server_name: descriptor.server_name,
        auto_join: descriptor.auto_join,
        file_count,
        client_file_count,
        hashed_file_count,
        total_download_bytes,
        override_count,
        download_hosts,
        package_count,
        embedded_file_count,
        embedded_bytes,
        content: descriptor.content,
        install_supported,
        install_blocked_reason,
        confidence: descriptor.confidence,
        missing: descriptor.missing,
        warnings: descriptor.warnings,
    })
}

pub(crate) fn pack_install_blocker(descriptor: &PackDescriptor) -> Option<String> {
    if descriptor.game_version.is_none() {
        return Some("整合包未声明 Minecraft 版本，无法安全创建实例。".to_string());
    }
    match descriptor.format {
        PackFormat::Modrinth | PackFormat::CurseForge => None,
        PackFormat::MultiMc | PackFormat::CompleteZip => {
            if descriptor
                .missing
                .iter()
                .any(|v| matches!(v.as_str(), "gameDirectory" | "unsupportedComponent"))
            {
                return Some("MultiMC 缺少明确游戏目录或包含不支持的必要组件。".into());
            }
            let contains_mods = descriptor
                .content
                .iter()
                .any(|content| content.path.eq_ignore_ascii_case("mods"));
            if descriptor.loader.is_none() && contains_mods {
                return Some(
                    "完整实例 ZIP 包含 mods，但无法确定加载器版本，已阻止安装。".to_string(),
                );
            }
            None
        }
    }
}

#[tauri::command]
pub async fn get_server_status(address: String) -> Result<launcher_core::ServerStatus, String> {
    if address.trim().is_empty() {
        return Err("服务器地址为空".to_string());
    }

    tauri::async_runtime::spawn_blocking(move || ping_server(&address))
        .await
        .map_err(|error| format!("服务器状态任务失败: {error}"))?
        .map_err(|error| format!("服务器状态查询失败: {error:#}"))
}

#[tauri::command]
pub async fn check_server_sync(
    address: String,
    state: State<'_, AppState>,
) -> Result<launcher_core::ServerSyncStatus, String> {
    if address.trim().is_empty() {
        return Err("服务器地址为空".to_string());
    }

    let state = state.inner().clone();
    let instance = state
        .active_instance()
        .map_err(|error| format!("读取当前实例失败: {error:#}"))?;
    let instance_id = instance.id;
    let game_root = instance.game_root;
    let expected_server = address.clone();
    let address_for_check = address.clone();
    let status = tauri::async_runtime::spawn_blocking(move || {
        launcher_core::check_server_sync(&address_for_check, &game_root)
    })
    .await
    .map_err(|error| format!("同步检查任务失败: {error}"))?;
    let status = status.map_err(|error| format!("同步检查失败: {error:#}"))?;

    if status.supported {
        let metadata_state = state.clone();
        let metadata_instance = instance_id.clone();
        let metadata_server = expected_server.clone();
        let minecraft = status.minecraft.clone();
        let loader = status.loader.clone();
        let auto_join = status.auto_join;
        let persisted = tauri::async_runtime::spawn_blocking(move || {
            metadata_state.apply_server_sync_metadata(
                &metadata_instance,
                &metadata_server,
                minecraft.as_deref(),
                loader,
                auto_join,
            )
        })
        .await;
        match persisted {
            Ok(Err(error)) => {
                log::warn!("could not persist server sync metadata: {error:#}");
            }
            Err(error) => {
                log::warn!("server sync metadata task failed: {error}");
            }
            Ok(Ok(_)) => {}
        }
    }
    Ok(status)
}

#[tauri::command]
pub async fn plan_server_sync(
    address: String,
    state: State<'_, AppState>,
) -> Result<launcher_core::ServerSyncPlan, String> {
    if address.trim().is_empty() {
        return Err("服务器地址为空".to_string());
    }

    let instance = state
        .active_instance()
        .map_err(|error| format!("读取当前实例失败: {error:#}"))?;
    let game_root = instance.game_root;
    tauri::async_runtime::spawn_blocking(move || {
        launcher_core::plan_server_sync(&address, &game_root, None)
    })
    .await
    .map_err(|error| format!("同步计划任务失败: {error}"))?
    .map_err(|error| format!("生成同步计划失败: {error:#}"))
}

#[tauri::command]
pub async fn apply_server_sync(
    app: AppHandle,
    address: String,
    state: State<'_, AppState>,
) -> Result<launcher_core::ServerSyncApplied, String> {
    if address.trim().is_empty() {
        return Err("服务器地址为空".to_string());
    }

    let state = state.inner().clone();
    let task = AppTask::begin(&state, "server-sync")?;
    let task_id = task.id();
    let context = task.context();
    let instance = match state.active_instance() {
        Ok(instance) => instance,
        Err(error) => {
            let message = format!("读取当前实例失败: {error:#}");
            let snapshot = task.fail_from_error(&error);
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &snapshot);
            return Err(message);
        }
    };
    if let Err(message) = validate_server_sync_write_target(&instance, &state.install_root) {
        let snapshot = task.fail_from_error(&anyhow::anyhow!(message.clone()));
        emit_stage_with_task(&app, &task_id, "error", &message, "error");
        emit_task_snapshot(&app, &snapshot);
        return Err(message);
    }
    let game_root = instance.game_root.clone();
    context.set_phase("checking");
    emit_task_stage(
        &app,
        &context,
        "checking",
        "正在检查服务器客户端文件",
        "info",
    );
    let address_for_task = address.clone();
    let context_for_task = context.clone();
    let callback_context = context.clone();
    let app_for_task = app.clone();
    let task_handle = task.handle();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let result = launcher_core::server_sync::apply_with_checkpoint(
            &address_for_task,
            &game_root,
            None,
            &context_for_task,
            || {
                context_for_task.set_phase("backup");
                crate::backups::before_mod_update(
                    &state,
                    &instance,
                    &context_for_task.cancel_token(),
                )
                .context("同步前保留模组回退点失败")
            },
            move |progress| {
                emit_task_stage(
                    &app_for_task,
                    &callback_context,
                    "downloading",
                    format!(
                        "正在更新服务器客户端文件 {}/{}：{}",
                        progress.current, progress.total, progress.path
                    ),
                    "info",
                );
            },
        );
        (task, result)
    })
    .await;

    match result {
        Ok((task, Ok(applied))) => {
            context.set_phase("completed");
            emit_stage_with_task(
                &app,
                &task_id,
                "ready",
                "服务器客户端文件已更新完成",
                "success",
            );
            let snapshot = task.complete();
            emit_task_snapshot(&app, &snapshot);
            Ok(applied)
        }
        Ok((task, Err(error))) => {
            let cancelled = context.cancel_requested() || launcher_core::is_cancelled_error(&error);
            let message = if cancelled {
                "客户端更新已取消".to_string()
            } else {
                format!("客户端更新失败: {error:#}")
            };
            let snapshot = if cancelled {
                task.cancel()
            } else {
                task.fail_from_error(&error)
            };
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &snapshot);
            Err(message)
        }
        Err(error) => {
            let message = format!("客户端更新任务异常退出: {error}");
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &task_handle.snapshot());
            Err(message)
        }
    }
}

fn validate_server_sync_write_target(
    instance: &crate::instances::ActiveInstance,
    install_root: &std::path::Path,
) -> Result<(), String> {
    if instance.isolation == launcher_core::IsolationMode::Shared
        || instance.game_root == install_root
    {
        return Err(format!(
            "实例「{}」使用共享游戏根（{}）。服务器同步会写入共享目录并影响其他实例；请改用 modded 或 full 隔离实例。只读检查仍会显示该共享根。",
            instance.name,
            instance.game_root.display()
        ));
    }
    Ok(())
}

#[tauri::command]
pub fn get_account_status() -> Result<AccountStatus, String> {
    let profile = saved_profile().map_err(|error| format!("读取微软账号失败: {error:#}"))?;
    Ok(AccountStatus {
        configured: resolve_microsoft_client_id(None).is_ok(),
        profile,
    })
}

#[tauri::command]
pub fn get_curseforge_key_status() -> Result<CurseForgeKeyStatus, String> {
    let configured = launcher_core::configured_curseforge_api_key()
        .map_err(|error| format!("读取 CurseForge API key 失败: {error:#}"))?
        .is_some();
    Ok(CurseForgeKeyStatus { configured })
}

#[tauri::command]
pub async fn set_curseforge_api_key(key: String) -> Result<CurseForgeKeyStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        launcher_core::save_curseforge_api_key(&key)
            .map_err(|error| format!("保存 CurseForge API key 失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("CurseForge API key 保存任务失败: {error}"))??;
    Ok(CurseForgeKeyStatus { configured: true })
}

#[tauri::command]
pub async fn clear_curseforge_api_key() -> Result<CurseForgeKeyStatus, String> {
    tauri::async_runtime::spawn_blocking(move || {
        launcher_core::clear_curseforge_api_key()
            .map_err(|error| format!("清除 CurseForge API key 失败: {error:#}"))
    })
    .await
    .map_err(|error| format!("CurseForge API key 清除任务失败: {error}"))??;
    Ok(CurseForgeKeyStatus { configured: false })
}

#[tauri::command]
pub async fn sign_in_microsoft(
    app: AppHandle,
    client_id: Option<String>,
) -> Result<MinecraftProfile, String> {
    let client_id = resolve_microsoft_client_id(client_id.as_deref())?;
    let app_for_task = app.clone();
    let joined =
        tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<MinecraftProfile> {
            let client = http::client()?;
            let account = authenticate_with_device_code(&client, &client_id, |prompt| {
                let _ = app_for_task.emit("launcher://auth-device-code", prompt.clone());
            })?;
            account.save()?;
            let profile = account.profile();
            let _ = app.emit("launcher://account-changed", profile.clone());
            Ok(profile)
        })
        .await
        .map_err(|error| format!("微软登录任务失败: {error}"))?;
    joined.map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn refresh_microsoft_account() -> Result<MinecraftProfile, String> {
    let client_id = resolve_microsoft_client_id(None)?;
    let joined =
        tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<MinecraftProfile> {
            let client = http::client()?;
            let account = refresh_saved_account(&client, &client_id)?;
            Ok(account.profile())
        })
        .await
        .map_err(|error| format!("刷新微软账号任务失败: {error}"))?;
    joined.map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub fn sign_out_microsoft() -> Result<(), String> {
    sign_out().map_err(|error| format!("退出微软账号失败: {error:#}"))
}

fn resolve_microsoft_client_id(explicit: Option<&str>) -> Result<String, String> {
    let runtime = std::env::var(launcher_core::MICROSOFT_CLIENT_ID_ENV).ok();
    let candidate = explicit
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .or_else(|| {
            runtime
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
        })
        .or(COMPILED_MICROSOFT_CLIENT_ID);
    microsoft_client_id(candidate).map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn prepare_game(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<PreparedGame, String> {
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "prepare-game")?;
    let task_id = task.id();
    let context = task.context();
    context.set_phase("checking");
    emit_task_stage(&app, &context, "checking", "正在检查实例运行环境", "info");
    log::info!("preparing active instance runtime");

    let app_for_task = app.clone();
    let context_for_task = context.clone();
    let task_handle = task.handle();
    let joined =
        tauri::async_runtime::spawn_blocking(move || -> (AppTask, anyhow::Result<PreparedGame>) {
            let result = (|| -> anyhow::Result<PreparedGame> {
                let instance = state.active_instance()?;
                let java_path = resolve_instance_java(&state, &instance)
                    .map(|runtime| runtime.path)
                    .ok();
                context_for_task.set_phase("downloading");
                let instance_root = instance.game_root.clone();
                let paths = GamePaths::with_runtime_root(
                    instance_root.clone(),
                    instance.runtime_root.clone(),
                );
                let client = http::client()?;
                let installed = prepare_instance_runtime(
                    &client,
                    &paths,
                    &instance,
                    java_path.as_deref(),
                    &app_for_task,
                    &context_for_task,
                )?;
                context_for_task.set_phase("preparing");
                emit_task_stage(
                    &app_for_task,
                    &context_for_task,
                    "preparing",
                    "客户端依赖已准备完成",
                    "success",
                );
                Ok(PreparedGame {
                    installed: true,
                    version: installed.id,
                    data_root: instance_root.to_string_lossy().into_owned(),
                    install_root: state.install_root.to_string_lossy().into_owned(),
                })
            })();
            (task, result)
        })
        .await;

    match joined {
        Ok((task, Ok(prepared))) => {
            context.set_phase("completed");
            emit_stage_with_task(&app, &task_id, "ready", "客户端依赖已准备完成", "success");
            let snapshot = task.complete();
            emit_task_snapshot(&app, &snapshot);
            Ok(prepared)
        }
        Ok((task, Err(error))) => {
            let (snapshot, message) = if launcher_core::is_cancelled_error(&error) {
                let message = "客户端准备已取消".to_string();
                (task.cancel(), message)
            } else {
                let message = format!("客户端准备失败: {error:#}");
                (task.fail_from_error(&error), message)
            };
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &snapshot);
            Err(message)
        }
        Err(error) => {
            let message = format!("后台准备任务异常退出: {error}");
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            emit_task_snapshot(&app, &task_handle.snapshot());
            Err(message)
        }
    }
}

#[tauri::command]
pub async fn launch_game(
    app: AppHandle,
    state: State<'_, AppState>,
    request: LaunchRequest,
) -> Result<LaunchStarted, String> {
    let request = normalize_launch_request(request)?;
    let mut task = AppTask::begin(&state, "game-launch")?;
    let handle = task.handle();
    let context = task.context();
    context.set_phase("checking");
    emit_task_snapshot(&app, &handle.snapshot());
    let app_for_task = app.clone();
    let launch_state = state.inner().clone();
    let launch = move |task: &mut AppTask| -> anyhow::Result<(u32, u64)> {
        let cancel = context.cancel_token();
        let report = |phase: &str, stage: &str, message: &str| {
            context.set_phase(phase);
            emit_task_stage(&app_for_task, &context, stage, message, "info");
        };
        cancel.check()?;
        let mut instance = launch_state.active_instance()?;
        validate_launch_target(&request, &instance.id, &instance.game_root)?;
        let diagnosis = if let Some(selection) = &request.mod_selection {
            report("checking", "checking", "正在核对模组和排查范围");
            Some(crate::diagnosis::Run::prepare(
                &launch_state,
                &mut instance,
                selection,
                &cancel,
            )?)
        } else {
            None
        };
        let trial = diagnosis
            .as_ref()
            .is_some_and(crate::diagnosis::Run::is_trial);
        let launch_account = if trial {
            anyhow::ensure!(
                request.friend_room_id.is_none()
                    && request.server.is_none()
                    && request.world.is_none(),
                "排查副本仅支持本地测试"
            );
            None
        } else if request.world.is_some() {
            // A server account must never supply the identity of a local world.
            None
        } else if let Some(id) = request.friend_room_id {
            anyhow::ensure!(
                launch_state.active_launch()?.is_none(),
                "游戏已运行，请使用多人游戏中的直接连接"
            );
            anyhow::ensure!(
                request.friend_instance_id.as_deref() == Some(instance.id.as_str()),
                "实例已切换，请重新检查模组"
            );
            // A room uses the player's ordinary game identity. Server-account
            // proofs are scoped to the instance's configured private server.
            launch_state
                .friends
                .game_address(id)
                .map_err(anyhow::Error::msg)?;
            None
        } else {
            crate::server_accounts::resolve_launch_account(
                &launch_state,
                &instance.server,
                instance.account.as_deref(),
            )
            .map_err(|error| anyhow::anyhow!("读取当前实例服务器账户失败: {error:#}"))?
        };
        report("checking", "checking", "正在检查客户端文件与 Java 运行时");
        let java = resolve_instance_java(&launch_state, &instance)?;
        cancel.check()?;
        log::info!("launch requested with {}", java.path.display());
        log::info!(
            "instance isolation={:?}, manifest memory={} MiB, managed files revision={}",
            instance.isolation,
            instance.memory_mb,
            instance.managed_files_version
        );
        let runtime_root = instance.runtime_root.clone();
        let instance_root = instance.game_root.clone();
        let instance_id = instance.id.clone();
        let instance_name = instance.name.clone();
        let auto_join = instance.auto_join;
        let java_path = java.path;
        let paths = GamePaths::with_runtime_root(instance_root.clone(), runtime_root);
        let client = http::client()?;
        let mut auth = if launch_account.is_none() && saved_profile()?.is_some() {
            report("authenticating", "checking", "正在刷新微软账号令牌");
            let client_id = resolve_microsoft_client_id(request.client_id.as_deref())
                .map_err(|error| anyhow::anyhow!("{error}"))?;
            let account = refresh_saved_account(&client, &client_id)?;
            Some(account.session().clone())
        } else {
            None
        };
        let mut launch_uuid = None;
        let environment = Vec::new();
        let username = if let Some(account) = &launch_account {
            report("authenticating", "checking", "正在验证 Moss 服务器账户");
            let verification = launcher_core::verify_account_session(
                &account.cli_url,
                &account.device_token,
                Some(&account.account.player_name),
            )?;
            if !verification.allowed {
                anyhow::bail!(
                    "服务器账户验证失败：{}",
                    verification
                        .reason
                        .unwrap_or_else(|| "服务器拒绝了当前账户".to_string())
                );
            }
            auth = None;
            let device_proof = mossbridge_protocol::device_proof_from_token(&account.device_token)
                .map_err(|error| anyhow::anyhow!("生成服务器账户登录证明失败: {error:#}"))?;
            launch_uuid = Some(device_proof);
            account.account.player_name.clone()
        } else {
            auth.as_ref()
                .map(|session| session.username().to_string())
                .unwrap_or(request.username)
        };
        let game_options = launcher_core::GameOptions {
            language: request
                .language
                .as_deref()
                .unwrap_or(launcher_core::DEFAULT_GAME_LANGUAGE)
                .to_string(),
            mouse_sensitivity: request
                .mouse_sensitivity
                .unwrap_or(launcher_core::DEFAULT_MOUSE_SENSITIVITY),
            master_volume: request
                .master_volume
                .unwrap_or(launcher_core::DEFAULT_MASTER_VOLUME),
        };
        cancel.check()?;
        let installed = prepare_instance_runtime(
            &client,
            &paths,
            &instance,
            Some(&java_path),
            &app_for_task,
            &context,
        )?;
        cancel.check()?;
        report("arguments", "preparing", "正在生成启动参数");

        let server = match request.friend_room_id {
            Some(id) => Some(
                launch_state
                    .friends
                    .game_address(id)
                    .map_err(anyhow::Error::msg)?,
            ),
            None if auto_join => request.server,
            None => None,
        };
        let config = LaunchConfig {
            java: java_path,
            username,
            uuid: launch_uuid,
            memory_mb: request.memory_mb,
            width: request.width,
            height: request.height,
            game_dir: instance_root,
            server,
            auth,
            environment,
            extra_jvm_args: instance.jvm_args.clone(),
            extra_game_args: instance.game_args.clone(),
        };
        let started_at = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_millis() as u64)
            .unwrap_or_default();
        let mut prepared = launcher_core::launch::prepare_launch_with_options(
            &installed,
            &paths,
            &config,
            launcher_core::launch::GameOptionsOverride {
                fullscreen: request.fullscreen.unwrap_or_default(),
                world: request.world.as_deref(),
            },
        )?;
        report("preferences", "preparing", "正在同步 Minecraft 游戏偏好");
        launcher_core::game_options::configure_window_options(
            &instance.game_root,
            &game_options,
            request.fullscreen,
        )?;
        let tuning = crate::performance::tune(&instance, java.major, &mut prepared.jvm_args);
        if let Some(note) = &tuning.note {
            report("arguments", "preparing", note);
        }
        if let Some(id) = request.friend_room_id {
            let address = launch_state
                .friends
                .game_address(id)
                .map_err(anyhow::Error::msg)?;
            friend_join_args(&mut prepared.game_args, &address)?;
        }
        if !trial && crate::backups::auto_enabled(&launch_state, &instance)? {
            report("backup", "preparing", "正在自动备份世界存档");
            crate::backups::before_launch(&launch_state, &instance, &cancel)
                .context("存档自动备份失败，请检查空间和文件占用，或在实例管理中关闭自动备份")?;
        }
        report("launching", "launching", "正在创建 Minecraft 进程");
        cancel.check()?;
        if let Some(world) = &request.world {
            crate::backups::check_launch_world(&instance.game_root, world)?;
        }
        let mut child = prepared.spawn_with_priority(request.priority)?;
        let game_clock = std::time::Instant::now();
        let pid = child.id();
        if let Err(error) = launch_state.set_active_launch(ActiveLaunch {
            pid,
            instance_id: instance_id.clone(),
            instance_name: instance_name.clone(),
            started_at,
            process_created_at_100ns: None,
        }) {
            let _ = child.kill();
            return Err(error.context("记录 Minecraft 启动状态失败"));
        }
        if let Some(run) = &diagnosis {
            run.release_cache(&launch_state);
        }

        emit_stage_with_task(
            &app_for_task,
            &context.id(),
            "running",
            format!("Minecraft 已启动，进程 PID {pid}"),
            "success",
        );

        let busy = task.take_launch_guard();
        let restore_window = request.launcher_visibility.on_game_started(&app_for_task);
        std::thread::spawn(move || {
            let _busy = busy;
            let result = child.wait();
            let code = result.as_ref().ok().and_then(|status| status.code());
            let success = result.as_ref().is_ok_and(|status| status.success());
            let crash = crate::crash::analyze(&config.game_dir, started_at, pid, code);
            if tuning.record && !trial {
                crate::performance::finish(
                    &instance,
                    &child,
                    game_clock.elapsed(),
                    started_at,
                    &tuning,
                    success && crash.is_none(),
                );
            }
            if let Err(error) = &result {
                log::warn!("Minecraft wait failed: {error}");
            }
            let trial_folder = diagnosis.and_then(|run| {
                run.finish(&instance, started_at, success && crash.is_none())
                    .unwrap_or_else(|e| {
                        log::warn!("结束模组诊断失败：{e:#}");
                        None
                    })
            });
            // report_exit already restores the window on crashes.
            if restore_window
                && success
                && crash.is_none()
                && !launch_state
                    .exit_requested
                    .load(std::sync::atomic::Ordering::Acquire)
                && let Some(window) = app_for_task.get_webview_window("main")
                && !window.is_visible().unwrap_or(true)
            {
                let _ = window.show();
            }
            report_exit(
                &app_for_task,
                ExitedPayload {
                    pid,
                    started_at,
                    trial_folder,
                    instance_id,
                    instance_name,
                    code,
                    success,
                    crash,
                },
            );
            if let Err(error) = launch_state.clear_active_launch(pid) {
                log::error!("could not clear launch state for PID {pid}: {error:#}");
            }
        });

        Ok((pid, started_at))
    };
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let result = launch(&mut task);
        (task, result)
    })
    .await;

    let (snapshot, result) = match joined {
        Ok((task, Ok((pid, started_at)))) => {
            task.context().set_phase("completed");
            (task.complete(), Ok(LaunchStarted { pid, started_at }))
        }
        Ok((task, Err(error))) => {
            if task.context().cancel_requested() || launcher_core::is_cancelled_error(&error) {
                (task.cancel(), Err("已取消启动游戏".to_string()))
            } else {
                (task.fail_from_error(&error), Err(format!("{error:#}")))
            }
        }
        Err(error) => (handle.snapshot(), Err(format!("后台启动任务失败: {error}"))),
    };
    emit_task_snapshot(&app, &snapshot);
    result
}

pub(crate) fn emit_stage(app: &AppHandle, stage: &str, message: impl Into<String>, level: &str) {
    let _ = app.emit(
        "launcher://stage",
        StagePayload {
            stage: stage.to_string(),
            message: message.into(),
            level: level.to_string(),
            task_id: None,
        },
    );
}

pub(crate) fn emit_stage_with_task(
    app: &AppHandle,
    task_id: &TaskId,
    stage: &str,
    message: impl Into<String>,
    level: &str,
) {
    // Query snapshots still reach the activity list. Their stages must not
    // change the global game launch phase or present unrelated errors.
    if app
        .state::<AppState>()
        .tasks
        .snapshot(task_id)
        .is_some_and(|task| crate::tasks::is_background_query(&task.kind))
    {
        return;
    }
    let _ = app.emit(
        "launcher://stage",
        StagePayload {
            stage: stage.to_string(),
            message: message.into(),
            level: level.to_string(),
            task_id: Some(task_id.to_string()),
        },
    );
}

pub(crate) fn emit_task_stage(
    app: &AppHandle,
    context: &launcher_core::TaskContext,
    stage: &str,
    message: impl Into<String>,
    level: &str,
) {
    let task_id = context.id();
    emit_stage_with_task(app, &task_id, stage, message, level);
    emit_task_snapshot(app, &context.handle().snapshot());
}

pub(crate) fn emit_task_snapshot(app: &AppHandle, snapshot: &TaskSnapshot) {
    let _ = app.emit("launcher://task", snapshot.clone());
}

fn emit_java_install(
    app: &AppHandle,
    major: u32,
    phase: &str,
    message: &str,
    downloaded_bytes: Option<u64>,
    total_bytes: Option<u64>,
    task_id: Option<&TaskId>,
) {
    let _ = app.emit(
        "launcher://java-install",
        JavaInstallPayload {
            major,
            phase: phase.to_string(),
            message: message.to_string(),
            downloaded_bytes,
            total_bytes,
            task_id: task_id.map(ToString::to_string),
        },
    );
}

pub(crate) fn java_roots(state: &AppState) -> Vec<PathBuf> {
    let mut roots = launcher_core::java::managed_java_search_roots(&state.java_root);

    if cfg!(debug_assertions) {
        let workspace = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."));
        roots.push(workspace.join(".tools"));
    }

    roots
}

pub(crate) fn selected_instance_java_major(
    state: &AppState,
    instance: &crate::instances::ActiveInstance,
) -> anyhow::Result<u32> {
    let version = instance
        .minecraft_version
        .as_deref()
        .context("实例缺少 Minecraft 版本")?;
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
    if let Some(major) = launcher_core::version_catalog::read_java_major_with_inherits(
        &paths.versions_dir(),
        &loader_id,
    )? {
        return Ok(major);
    }
    if loader_id != version
        && let Some(major) = launcher_core::version_catalog::read_java_major_with_inherits(
            &paths.versions_dir(),
            version,
        )?
    {
        return Ok(major);
    }
    let cache_dir = state
        .install_root
        .parent()
        .unwrap_or(&state.install_root)
        .join("catalog-cache");
    let cached_json_path = cache_dir
        .join("versions")
        .join(version)
        .join(format!("{version}.json"));
    if let Some(major) = launcher_core::version_catalog::read_java_major(&cached_json_path)? {
        return Ok(major);
    }
    if let Some(major) = launcher_core::java::default_java_major_for_minecraft(version) {
        return Ok(major);
    }

    launcher_core::safe_absolute_directory(&cache_dir)?;
    let cache_path = cache_dir.join(launcher_core::game_sources::catalog_file());
    let client = http::client_with_timeout(std::time::Duration::from_secs(20))?;
    let catalog = launcher_core::version_catalog::load_version_catalog_in(
        &cache_dir,
        &client,
        &cache_path,
        false,
    )?;
    let summary = catalog
        .find_version(version)
        .with_context(|| format!("Minecraft 版本 {version} 不在官方清单中"))?;
    let json_path = cache_dir
        .join("versions")
        .join(version)
        .join(format!("{version}.json"));
    if !json_path.is_file() {
        let parent = json_path
            .parent()
            .context("invalid version metadata path")?;
        launcher_core::safe_absolute_directory(parent)?;
        launcher_core::game_sources::download_metadata(&client, summary, &json_path)?;
    }
    let declared = launcher_core::version_catalog::read_java_major(&json_path)?;
    launcher_core::java::resolve_java_major(version, declared)
        .ok_or_else(|| anyhow::anyhow!("Minecraft {version} 未声明 Java 运行时要求"))
}

pub(crate) fn resolve_instance_java(
    state: &AppState,
    instance: &crate::instances::ActiveInstance,
) -> anyhow::Result<launcher_core::JavaRuntime> {
    let required = selected_instance_java_major(state, instance)?;
    resolve_instance_java_for_major(state, instance, required)
}

pub(crate) fn resolve_instance_java_for_major(
    state: &AppState,
    instance: &crate::instances::ActiveInstance,
    required: u32,
) -> anyhow::Result<launcher_core::JavaRuntime> {
    if let Some(configured) = instance.java.major.filter(|major| *major > 0)
        && configured != required
    {
        anyhow::bail!("实例手动配置的 Java {configured} 与目标要求 Java {required} 不匹配");
    }
    if let Some(path) = instance.java.path.as_deref() {
        let runtime = inspect_java(std::path::Path::new(path))
            .with_context(|| format!("检查实例配置的 Java 失败（{path}）"))?;
        if runtime.major != required {
            anyhow::bail!(
                "实例配置的 Java {} 与目标要求 Java {} 不匹配",
                runtime.version,
                required
            );
        }
        return Ok(runtime);
    }
    find_java(&java_roots(state), Some(required)).ok_or_else(|| {
        anyhow::anyhow!("未找到此版本需要的 Java {required}；可在设置中安装对应 Java")
    })
}

pub(crate) fn prepare_instance_runtime(
    client: &reqwest::blocking::Client,
    paths: &GamePaths,
    instance: &crate::instances::ActiveInstance,
    java: Option<&std::path::Path>,
    app: &AppHandle,
    task: &launcher_core::TaskContext,
) -> anyhow::Result<InstalledVersion> {
    use launcher_core::runtime_install::{RuntimeTarget, install_runtime};
    task.check_cancelled()?;
    if paths.runtime_root != instance.game_root {
        recover_instance_before_launch(&instance.game_root)?;
    }
    let target = RuntimeTarget::Official {
        game: instance
            .minecraft_version
            .as_deref()
            .unwrap_or(GAME_VERSION)
            .into(),
        loader: instance
            .loader
            .clone()
            .filter(|l| l.kind != LoaderKind::Vanilla),
        java: java.map(std::path::Path::to_path_buf),
    };
    let app = app.clone();
    let context = task.clone();
    let result = install_runtime(client, paths, target, task, move |event| {
        emit_task_stage(&app, &context, event.stage, event.message, "info");
    })?;
    Ok(result.version)
}

fn friend_join_args(args: &mut Vec<String>, address: &str) -> anyhow::Result<()> {
    // Version metadata provides Quick Play on recent Minecraft versions.
    // Older versions take a separate host and port. Remove stale instance
    // overrides so they cannot redirect this launch to a different server.
    let quick = args
        .iter()
        .any(|arg| arg == "--quickPlayMultiplayer" || arg == "--quickPlayPath");
    let mut filtered = Vec::with_capacity(args.len() + 4);
    let mut iter = args.drain(..).peekable();
    while let Some(arg) = iter.next() {
        let key = arg.split('=').next().unwrap_or_default();
        if matches!(
            key,
            "--server"
                | "--port"
                | "--quickPlayMultiplayer"
                | "--quickPlaySingleplayer"
                | "--quickPlayRealms"
        ) {
            if !arg.contains('=') && iter.peek().is_some_and(|item| !item.starts_with("--")) {
                iter.next();
            }
        } else {
            filtered.push(arg);
        }
    }
    drop(iter);
    if quick {
        filtered.extend(["--quickPlayMultiplayer".into(), address.into()]);
    } else {
        let (host, port) = launcher_core::parse_server_address(address)?;
        filtered.extend(["--server".into(), host, "--port".into(), port.to_string()]);
    }
    *args = filtered;
    Ok(())
}

fn recover_instance_before_launch(root: &std::path::Path) -> anyhow::Result<()> {
    launcher_core::transaction::FileTransaction::recover(root).context("恢复实例中断事务失败")?;
    Ok(())
}

fn validate_launch_target(
    request: &LaunchRequest,
    active_id: &str,
    root: &std::path::Path,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        request.instance_id == active_id,
        "当前实例已切换，请重新启动"
    );
    if let Some(world) = &request.world {
        anyhow::ensure!(
            request.server.is_none()
                && request.friend_room_id.is_none()
                && request.friend_instance_id.is_none()
                && !request
                    .mod_selection
                    .as_ref()
                    .is_some_and(crate::diagnosis::Selection::is_trial),
            "单人存档不能与联机目标或排查副本同时启动"
        );
        crate::backups::check_launch_world(root, world)?;
    }
    Ok(())
}

fn normalize_launch_request(mut request: LaunchRequest) -> Result<LaunchRequest, String> {
    request.username = request.username.trim().to_string();
    if request.username.is_empty() || request.username.chars().count() > 16 {
        return Err("游戏用户名长度必须为 1 到 16 个字符".to_string());
    }
    if request
        .username
        .chars()
        .any(|character| character.is_control())
    {
        return Err("游戏用户名包含不可用字符".to_string());
    }

    request.memory_mb = request.memory_mb.clamp(512, 16_384);
    request.width = request.width.clamp(854, 7_680);
    request.height = request.height.clamp(480, 4_320);
    request.server = request
        .server
        .map(|server| server.trim().to_string())
        .filter(|server| !server.is_empty());
    let game_options = launcher_core::GameOptions {
        language: request
            .language
            .as_deref()
            .unwrap_or(launcher_core::DEFAULT_GAME_LANGUAGE)
            .to_string(),
        mouse_sensitivity: request
            .mouse_sensitivity
            .unwrap_or(launcher_core::DEFAULT_MOUSE_SENSITIVITY),
        master_volume: request
            .master_volume
            .unwrap_or(launcher_core::DEFAULT_MASTER_VOLUME),
    }
    .normalized()
    .map_err(|error| format!("{error:#}"))?;
    request.language = Some(game_options.language);
    request.mouse_sensitivity = Some(game_options.mouse_sensitivity);
    request.master_volume = Some(game_options.master_volume);
    request.client_id = request
        .client_id
        .map(|client_id| client_id.trim().to_string())
        .filter(|client_id| !client_id.is_empty());

    Ok(request)
}

#[cfg(test)]
mod tests {
    use super::{
        ExitedPayload, JavaInstallPayload, LaunchRequest, LaunchStarted, StagePayload,
        normalize_launch_request, parse_isolation_mode, recover_instance_before_launch,
        validate_server_sync_write_target,
    };

    #[test]
    fn launch_contract_rejects_stale_instances_and_mixed_world_targets() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let world_dir = root.join("saves/我的 世界");
        std::fs::create_dir_all(&world_dir).unwrap();
        let mut req: LaunchRequest = serde_json::from_value(serde_json::json!({
            "instanceId":"active","world":"我的 世界","username":"Player","memoryMb":2048,
            "width":1366, "height":768, "priority":"aboveNormal","fullscreen":true,
        }))
        .unwrap();
        assert_eq!(
            req.priority,
            launcher_core::launch::GamePriority::AboveNormal
        );
        assert_eq!(req.fullscreen, Some(true));
        assert_eq!(req.launcher_visibility, super::LauncherVisibility::Keep);
        let valid =
            |req: &LaunchRequest| super::validate_launch_target(req, "active", root).is_ok();
        assert!(!valid(&req));
        std::fs::write(world_dir.join("level.dat"), b"data").unwrap();
        assert!(valid(&req));
        assert!(super::validate_launch_target(&req, "previous", root).is_err());
        req.server = Some("localhost".into());
        assert!(!valid(&req));
        req.server = None;
        req.friend_room_id = Some(12);
        assert!(!valid(&req));
        req.friend_room_id = None;
        req.mod_selection =
            Some(serde_json::from_value(serde_json::json!({"key":"id","disabled":[]})).unwrap());
        assert!(!valid(&req));
        req.mod_selection = None;
        for name in ["../x", r"..\x", ".", "CON", "-server", "", "我的 世界."] {
            req.world = Some(name.into());
            assert!(!valid(&req));
        }
    }

    fn request(username: &str) -> LaunchRequest {
        LaunchRequest {
            instance_id: "local".into(),
            launcher_visibility: Default::default(),
            world: None,
            fullscreen: None,
            priority: Default::default(),
            username: username.to_string(),
            memory_mb: 2048,
            server: Some("  ".to_string()),
            friend_room_id: None,
            friend_instance_id: None,
            mod_selection: None,
            width: 1280,
            height: 720,
            language: None,
            mouse_sensitivity: None,
            master_volume: None,
            client_id: None,
        }
    }

    #[test]
    fn friend_join_replaces_stale_targets_for_quick_play_and_legacy_clients() {
        let mut modern = vec![
            "--quickPlayPath".into(),
            "log".into(),
            "--quickPlayMultiplayer".into(),
            "old".into(),
            "--server=stale".into(),
        ];
        super::friend_join_args(&mut modern, "127.0.0.1:45678").unwrap();
        assert_eq!(
            modern,
            [
                "--quickPlayPath",
                "log",
                "--quickPlayMultiplayer",
                "127.0.0.1:45678"
            ]
        );
        let mut legacy = vec!["--port".into(), "25565".into(), "--fullscreen".into()];
        super::friend_join_args(&mut legacy, "127.0.0.1:45678").unwrap();
        assert_eq!(
            legacy,
            ["--fullscreen", "--server", "127.0.0.1", "--port", "45678"]
        );
    }

    #[test]
    fn isolation_mode_arguments_are_parsed_with_chinese_errors() {
        assert_eq!(
            parse_isolation_mode(" shared ").unwrap(),
            launcher_core::IsolationMode::Shared
        );
        assert_eq!(
            parse_isolation_mode("modded").unwrap(),
            launcher_core::IsolationMode::Modded
        );
        assert_eq!(
            parse_isolation_mode("full").unwrap(),
            launcher_core::IsolationMode::Full
        );
        let error = parse_isolation_mode("unknown").unwrap_err();
        assert!(error.contains("无效的隔离模式"));
    }

    #[test]
    fn rejects_empty_and_overlong_usernames() {
        assert!(normalize_launch_request(request("")).is_err());
        assert!(normalize_launch_request(request("12345678901234567")).is_err());
    }

    #[test]
    fn clamps_runtime_values_and_clears_blank_server() {
        let mut value = request("Player");
        value.memory_mb = 32;
        value.width = 100;
        value.height = 100;
        value.language = Some("EN_US".to_string());
        value.mouse_sensitivity = Some(2.0);
        value.master_volume = Some(-0.5);
        value.client_id = Some("  azure-app-id  ".to_string());

        let normalized = normalize_launch_request(value).unwrap();
        assert_eq!(normalized.memory_mb, 512);
        assert_eq!(normalized.width, 854);
        assert_eq!(normalized.height, 480);
        assert!(normalized.server.is_none());
        assert_eq!(normalized.language.as_deref(), Some("en_us"));
        assert_eq!(normalized.mouse_sensitivity, Some(1.0));
        assert_eq!(normalized.master_volume, Some(0.0));
        assert_eq!(normalized.client_id.as_deref(), Some("azure-app-id"));
    }

    #[test]
    fn applies_uniform_game_preference_defaults() {
        let normalized = normalize_launch_request(request("Player")).unwrap();

        assert_eq!(normalized.language.as_deref(), Some("zh_cn"));
        assert_eq!(normalized.mouse_sensitivity, Some(0.5));
        assert_eq!(normalized.master_volume, Some(1.0));
    }

    #[test]
    fn launch_events_serialize_their_start_time_for_correlation() {
        let started = serde_json::to_value(LaunchStarted {
            pid: 42,
            started_at: 1_700_000_000_123,
        })
        .unwrap();
        assert_eq!(started["pid"], 42);
        assert_eq!(started["startedAt"], 1_700_000_000_123_u64);

        let exited = serde_json::to_value(ExitedPayload {
            trial_folder: None,
            instance_id: "test".into(),
            instance_name: "Test".into(),
            crash: None,
            pid: 42,
            started_at: 1_700_000_000_123,
            code: Some(0),
            success: true,
        })
        .unwrap();
        assert_eq!(exited["startedAt"], 1_700_000_000_123_u64);
    }

    #[test]
    fn stage_payload_serializes_task_id_for_the_frontend() {
        let payload = StagePayload {
            stage: "downloading".to_string(),
            message: "working".to_string(),
            level: "info".to_string(),
            task_id: Some("java-install-123".to_string()),
        };
        let value = serde_json::to_value(payload).unwrap();

        assert_eq!(value["taskId"], "java-install-123");
        assert!(value.get("task_id").is_none());
    }

    #[test]
    fn java_install_payload_reports_the_requested_major() {
        let payload = JavaInstallPayload {
            major: 17,
            phase: "downloading".to_string(),
            message: "downloading".to_string(),
            downloaded_bytes: Some(512),
            total_bytes: Some(1024),
            task_id: Some("java-install-17".to_string()),
        };
        let value = serde_json::to_value(payload).unwrap();

        assert_eq!(value["major"], 17);
        assert_eq!(value["taskId"], "java-install-17");
    }

    #[test]
    fn a_poisoned_instance_transaction_blocks_launch_recovery() {
        let root = std::env::temp_dir().join(format!(
            "mossbridge-launch-recovery-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let workspace = root.join(".mossbridge-tx").join("poisoned");
        std::fs::create_dir_all(&workspace).unwrap();
        std::fs::write(workspace.join("journal.json"), b"{not-json").unwrap();

        assert!(recover_instance_before_launch(&root).is_err());

        let _ = std::fs::remove_dir_all(&root);
    }

    fn active_instance(
        root: std::path::PathBuf,
        isolation: launcher_core::IsolationMode,
    ) -> crate::instances::ActiveInstance {
        crate::instances::ActiveInstance {
            id: "instance-test".to_string(),
            name: "Test".to_string(),
            server: "play.example.com:25565".to_string(),
            auto_join: true,
            runtime_root: root.join(".runtime"),
            state_root: root.join(".state"),
            game_root: root,
            minecraft_version: Some("1.21.1".to_string()),
            loader: None,
            account: None,
            java: launcher_core::InstanceJavaConfig::default(),
            memory_mb: 4096,
            jvm_args: Vec::new(),
            game_args: Vec::new(),
            isolation,
            managed_files_version: 0,
        }
    }

    #[test]
    fn shared_or_root_backed_instances_cannot_apply_server_sync() {
        let install_root = std::path::PathBuf::from("C:\\Mossbridge\\minecraft");
        let shared = active_instance(
            install_root.join("instances\\shared"),
            launcher_core::IsolationMode::Shared,
        );
        assert!(
            validate_server_sync_write_target(&shared, &install_root)
                .unwrap_err()
                .contains("共享游戏根")
        );

        let root_backed =
            active_instance(install_root.clone(), launcher_core::IsolationMode::Modded);
        assert!(validate_server_sync_write_target(&root_backed, &install_root).is_err());
    }

    #[test]
    fn modded_and_full_instances_can_apply_server_sync_to_their_own_root() {
        let install_root = std::path::PathBuf::from("C:\\Mossbridge\\minecraft");
        for isolation in [
            launcher_core::IsolationMode::Modded,
            launcher_core::IsolationMode::Full,
        ] {
            let instance = active_instance(install_root.join("instances\\isolated"), isolation);
            assert!(validate_server_sync_write_target(&instance, &install_root).is_ok());
        }
    }
}
