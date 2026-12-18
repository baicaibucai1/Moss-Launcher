use crate::AppState;
use crate::commands::{emit_stage_with_task, emit_task_stage};
use crate::tasks::AppTask;
use launcher_core::mod_compatibility::{ModChangePreview, ModCompatibilityContext};
use launcher_core::mod_recommendation::{
    ModRecommendationProgress, ModRecommendationReport, ModRecommendationRequest,
    ResolvedModInstallation, recommend_mod_versions as recommend_modrinth_versions,
    resolve_mod_installation as resolve_modrinth_installation,
};
use launcher_core::mod_updates::{
    CompatibleModVersionsReport, CompatibleVersionsOptions, MOD_UPDATES_CACHE_FILE, ModEnvironment,
    ModIdentificationReport, ModUpdateCheckReport, ModUpdateContext, ModUpdateOptions,
    ModUpdateProgress,
};
use launcher_core::modrinth::{
    ModrinthClient, ModrinthError, ModrinthInstallError, ModrinthReleasePolicy,
};
use launcher_core::{
    LoaderKind, TaskContext, TaskFailure, classify_task_error, is_cancelled_error,
};
use std::path::{Path, PathBuf};
use tauri::{AppHandle, State};

fn data_root(state: &AppState) -> PathBuf {
    state
        .install_root
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| state.install_root.clone())
}

fn loader_name(kind: Option<LoaderKind>) -> Option<String> {
    match kind {
        None | Some(LoaderKind::Vanilla) => None,
        Some(LoaderKind::Fabric) => Some("fabric".to_string()),
        Some(LoaderKind::Forge) => Some("forge".to_string()),
        Some(LoaderKind::NeoForge) => Some("neoforge".to_string()),
        Some(LoaderKind::Quilt) => Some("quilt".to_string()),
    }
}

fn query_context(state: &AppState, instance_id: &str) -> anyhow::Result<ModUpdateContext> {
    let instance = state.instance_by_id(instance_id)?;
    let game_version = instance.minecraft_version.clone().unwrap_or_default();
    let loader = loader_name(instance.loader.as_ref().map(|loader| loader.kind));
    let runtime_environment = crate::library::compatibility_environment(&instance);
    let cache_root = crate::library::mod_cache_dir(state)?;
    Ok(ModUpdateContext::new(
        instance.id,
        instance.game_root,
        ModEnvironment::new(game_version, loader),
        data_root(state).join(MOD_UPDATES_CACHE_FILE),
    )
    .with_runtime_environment(runtime_environment)
    .with_cache_root(cache_root))
}

fn emit_progress(app: &AppHandle, context: &TaskContext, update: ModUpdateProgress) {
    context.set_phase(update.phase.clone());
    context.set_steps(update.completed, update.total.max(1));
    emit_task_stage(app, context, &update.phase, update.message, "info");
}

fn emit_recommendation_progress(
    app: &AppHandle,
    context: &TaskContext,
    update: ModRecommendationProgress,
) {
    context.set_phase(update.phase.clone());
    context.set_steps(update.completed, update.total.max(1));
    emit_task_stage(app, context, &update.phase, update.message, "info");
}

fn recommendation_error(context: &str, error: &anyhow::Error) -> String {
    if let Some(error) = error.downcast_ref::<ModrinthError>() {
        let structured = ModrinthInstallError::from_modrinth_ref(error);
        if !structured.message.trim().is_empty() {
            return format!("{context}：{}", structured.message);
        }
    }
    format!("{context}：{error:#}")
}

#[allow(clippy::too_many_arguments)]
async fn run_recommendation_task<T, F>(
    app: AppHandle,
    state: State<'_, AppState>,
    kind: &'static str,
    initial_message: &'static str,
    completed_message: &'static str,
    error_label: &'static str,
    cancelled_message: &'static str,
    work: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&AppHandle, &AppState, &TaskContext) -> anyhow::Result<T> + Send + 'static,
{
    let state = state.inner().clone();
    let task = AppTask::begin(&state, kind)?;
    let task_id = task.id();
    let context = task.context();
    context.set_phase("checking");
    context.set_steps(0, 1);
    emit_task_stage(&app, &context, "checking", initial_message, "info");
    let app_for_task = app.clone();
    let state_for_task = state.clone();
    let context_for_task = context.clone();
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let result = work(&app_for_task, &state_for_task, &context_for_task);
        (task, result)
    })
    .await;

    match joined {
        Ok((task, Ok(value))) => {
            context.set_phase("completed");
            emit_stage_with_task(&app, &task_id, "ready", completed_message, "success");
            let snapshot = task.complete();
            crate::commands::emit_task_snapshot(&app, &snapshot);
            Ok(value)
        }
        Ok((task, Err(error))) => {
            let message = if is_cancelled_error(&error) {
                cancelled_message.to_string()
            } else {
                recommendation_error(error_label, &error)
            };
            let snapshot = if is_cancelled_error(&error) {
                task.cancel()
            } else {
                let failure = anyhow::Error::new(TaskFailure::new(
                    classify_task_error(&error),
                    message.clone(),
                ));
                task.fail_from_error(&failure)
            };
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            crate::commands::emit_task_snapshot(&app, &snapshot);
            Err(message)
        }
        Err(error) => Err(format!("{error_label}：后台任务异常退出（{error}）")),
    }
}

#[allow(clippy::too_many_arguments)]
fn recommendation_request(
    state: &AppState,
    instance_id: &str,
    project_id: &str,
    version_id: Option<String>,
    include_beta: bool,
    include_alpha: bool,
    refresh: bool,
    max_candidates: Option<usize>,
    max_depth: Option<usize>,
    max_entries: Option<usize>,
    compatibility_context: Option<ModCompatibilityContext>,
) -> anyhow::Result<ModRecommendationRequest> {
    let instance = state.instance_by_id(instance_id)?;
    let cache_root = crate::library::mod_cache_dir(state)?;
    let environment = crate::library::compatibility_environment(&instance);
    let mut policy = ModrinthReleasePolicy::release_only();
    if include_beta {
        policy = policy.with_beta();
    }
    if include_alpha {
        policy = policy.with_prerelease();
    }
    let version_id = version_id
        .map(|version| version.trim().to_string())
        .filter(|version| !version.is_empty());
    Ok(ModRecommendationRequest::new(
        instance.id,
        instance.game_root,
        cache_root,
        environment,
        project_id.trim(),
    )
    .version_id(version_id)
    .release_policy(policy)
    .compatibility_context(compatibility_context.unwrap_or_default())
    .refresh(refresh)
    .limits(
        max_candidates.unwrap_or(10),
        max_depth.unwrap_or(6),
        max_entries.unwrap_or(32),
    ))
}

async fn run_query_task<T, F>(
    app: AppHandle,
    state: State<'_, AppState>,
    kind: &'static str,
    initial_message: &'static str,
    error_label: &'static str,
    cancelled_message: &'static str,
    work: F,
) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce(&AppHandle, &AppState, &TaskContext) -> anyhow::Result<T> + Send + 'static,
{
    let state = state.inner().clone();
    let task = AppTask::begin(&state, kind)?;
    let task_id = task.id();
    let context = task.context();
    context.set_phase("checking");
    emit_task_stage(&app, &context, "checking", initial_message, "info");
    let app_for_task = app.clone();
    let state_for_task = state.clone();
    let context_for_task = context.clone();
    let joined = tauri::async_runtime::spawn_blocking(move || {
        let result = work(&app_for_task, &state_for_task, &context_for_task);
        (task, result)
    })
    .await;

    match joined {
        Ok((task, Ok(value))) => {
            context.set_phase("completed");
            emit_stage_with_task(&app, &task_id, "ready", "模组版本查询已完成", "success");
            let snapshot = task.complete();
            crate::commands::emit_task_snapshot(&app, &snapshot);
            Ok(value)
        }
        Ok((task, Err(error))) => {
            let message = if is_cancelled_error(&error) {
                cancelled_message.to_string()
            } else {
                format!("{error_label}：{error:#}")
            };
            let snapshot = if is_cancelled_error(&error) {
                task.cancel()
            } else {
                task.fail_from_error(&error)
            };
            emit_stage_with_task(&app, &task_id, "error", &message, "error");
            crate::commands::emit_task_snapshot(&app, &snapshot);
            Err(message)
        }
        Err(error) => Err(format!("{error_label}：后台任务异常退出（{error}）")),
    }
}

#[tauri::command]
pub async fn identify_instance_mods(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    refresh: Option<bool>,
) -> Result<ModIdentificationReport, String> {
    let instance_id = instance_id.trim().to_string();
    if instance_id.is_empty() {
        return Err("实例 ID 为空".to_string());
    }
    let refresh = refresh.unwrap_or(false);
    run_query_task(
        app,
        state,
        "mod-identify",
        "正在识别实例模组",
        "识别实例模组失败",
        "模组识别已取消",
        move |app, state, context| {
            let query = query_context(state, &instance_id)?;
            let client = ModrinthClient::official().map_err(|error| error.into_anyhow())?;
            let cancel = context.cancel_token();
            let progress_app = app.clone();
            let progress_context = context.clone();
            launcher_core::mod_updates::identify_instance_mods(
                &query,
                &client,
                refresh,
                &cancel,
                move |update| emit_progress(&progress_app, &progress_context, update),
            )
        },
    )
    .await
}

#[tauri::command]
pub async fn check_mod_updates(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    relative_path: Option<String>,
    include_beta: Option<bool>,
    include_alpha: Option<bool>,
    refresh: Option<bool>,
) -> Result<ModUpdateCheckReport, String> {
    let instance_id = instance_id.trim().to_string();
    if instance_id.is_empty() {
        return Err("实例 ID 为空".to_string());
    }
    let options = ModUpdateOptions {
        relative_path,
        include_beta: include_beta.unwrap_or(false),
        include_alpha: include_alpha.unwrap_or(false),
        refresh: refresh.unwrap_or(false),
    };
    run_query_task(
        app,
        state,
        "mod-update-check",
        "正在检查模组更新",
        "检查模组更新失败",
        "模组更新检查已取消",
        move |app, state, context| {
            let query = query_context(state, &instance_id)?;
            let client = ModrinthClient::official().map_err(|error| error.into_anyhow())?;
            let cancel = context.cancel_token();
            let progress_app = app.clone();
            let progress_context = context.clone();
            launcher_core::mod_updates::check_mod_updates(
                &query,
                &client,
                &options,
                &cancel,
                move |update| emit_progress(&progress_app, &progress_context, update),
            )
        },
    )
    .await
}

#[tauri::command]
pub async fn list_compatible_mod_versions(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    relative_path: String,
    include_beta: Option<bool>,
    include_alpha: Option<bool>,
    refresh: Option<bool>,
) -> Result<CompatibleModVersionsReport, String> {
    let instance_id = instance_id.trim().to_string();
    if instance_id.is_empty() {
        return Err("实例 ID 为空".to_string());
    }
    if relative_path.trim().is_empty() {
        return Err("模组相对路径为空".to_string());
    }
    let options = CompatibleVersionsOptions {
        include_beta: include_beta.unwrap_or(true),
        include_alpha: include_alpha.unwrap_or(true),
        refresh: refresh.unwrap_or(false),
    };
    run_query_task(
        app,
        state,
        "mod-version-list",
        "正在查询兼容的历史版本",
        "查询模组兼容版本失败",
        "模组版本查询已取消",
        move |app, state, context| {
            let query = query_context(state, &instance_id)?;
            let client = ModrinthClient::official().map_err(|error| error.into_anyhow())?;
            let cancel = context.cancel_token();
            let progress_app = app.clone();
            let progress_context = context.clone();
            launcher_core::mod_updates::list_compatible_mod_versions(
                &query,
                &client,
                &relative_path,
                &options,
                &cancel,
                move |update| emit_progress(&progress_app, &progress_context, update),
            )
        },
    )
    .await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn recommend_mod_versions(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    project_id: String,
    version_id: Option<String>,
    include_beta: Option<bool>,
    include_alpha: Option<bool>,
    refresh: Option<bool>,
    max_candidates: Option<usize>,
    max_depth: Option<usize>,
    max_entries: Option<usize>,
    context: Option<ModCompatibilityContext>,
) -> Result<ModRecommendationReport, String> {
    let instance_id = instance_id.trim().to_string();
    if instance_id.is_empty() {
        return Err("实例 ID 为空".to_string());
    }
    let project_id = project_id.trim().to_string();
    if project_id.is_empty() {
        return Err("Modrinth 项目 ID 为空".to_string());
    }
    run_recommendation_task(
        app,
        state,
        "mod-recommendation",
        "正在分析适合当前实例的模组版本",
        "模组版本推荐已完成",
        "分析模组版本推荐失败",
        "模组版本推荐已取消",
        move |app, state, task_context| {
            let request = recommendation_request(
                state,
                &instance_id,
                &project_id,
                version_id,
                include_beta.unwrap_or(false),
                include_alpha.unwrap_or(false),
                refresh.unwrap_or(false),
                max_candidates,
                max_depth,
                max_entries,
                context,
            )?;
            let client = ModrinthClient::official().map_err(|error| error.into_anyhow())?;
            let cancel = task_context.cancel_token();
            let progress_app = app.clone();
            let progress_context = task_context.clone();
            recommend_modrinth_versions(&request, &client, &cancel, move |update| {
                emit_recommendation_progress(&progress_app, &progress_context, update)
            })
        },
    )
    .await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn resolve_mod_installation(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    project_id: String,
    version_id: Option<String>,
    include_beta: Option<bool>,
    include_alpha: Option<bool>,
    refresh: Option<bool>,
    max_candidates: Option<usize>,
    max_depth: Option<usize>,
    max_entries: Option<usize>,
    context: Option<ModCompatibilityContext>,
) -> Result<ResolvedModInstallation, String> {
    let instance_id = instance_id.trim().to_string();
    if instance_id.is_empty() {
        return Err("实例 ID 为空".to_string());
    }
    let project_id = project_id.trim().to_string();
    if project_id.is_empty() {
        return Err("Modrinth 项目 ID 为空".to_string());
    }
    run_recommendation_task(
        app,
        state,
        "mod-install-resolve",
        "正在解析模组安装方案与兼容性",
        "模组安装方案解析已完成",
        "解析模组安装方案失败",
        "模组安装方案解析已取消",
        move |app, state, task_context| {
            let request = recommendation_request(
                state,
                &instance_id,
                &project_id,
                version_id,
                include_beta.unwrap_or(false),
                include_alpha.unwrap_or(false),
                refresh.unwrap_or(false),
                max_candidates,
                max_depth,
                max_entries,
                context,
            )?;
            let client = ModrinthClient::official().map_err(|error| error.into_anyhow())?;
            let cancel = task_context.cancel_token();
            let progress_app = app.clone();
            let progress_context = task_context.clone();
            resolve_modrinth_installation(&request, &client, &cancel, move |update| {
                emit_recommendation_progress(&progress_app, &progress_context, update)
            })
        },
    )
    .await
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn preview_mod_recommendation(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    project_id: String,
    version_id: Option<String>,
    include_beta: Option<bool>,
    include_alpha: Option<bool>,
    refresh: Option<bool>,
    max_candidates: Option<usize>,
    max_depth: Option<usize>,
    max_entries: Option<usize>,
    context: Option<ModCompatibilityContext>,
) -> Result<Option<ModChangePreview>, String> {
    let instance_id = instance_id.trim().to_string();
    if instance_id.is_empty() {
        return Err("实例 ID 为空".to_string());
    }
    let project_id = project_id.trim().to_string();
    if project_id.is_empty() {
        return Err("Modrinth 项目 ID 为空".to_string());
    }
    run_recommendation_task(
        app,
        state,
        "mod-recommendation-preview",
        "正在生成推荐版本的兼容性预览",
        "推荐版本兼容性预览已生成",
        "生成推荐版本兼容性预览失败",
        "生成推荐版本兼容性预览已取消",
        move |app, state, task_context| {
            let request = recommendation_request(
                state,
                &instance_id,
                &project_id,
                version_id,
                include_beta.unwrap_or(false),
                include_alpha.unwrap_or(false),
                refresh.unwrap_or(false),
                max_candidates,
                max_depth,
                max_entries,
                context,
            )?;
            let client = ModrinthClient::official().map_err(|error| error.into_anyhow())?;
            let cancel = task_context.cancel_token();
            let progress_app = app.clone();
            let progress_context = task_context.clone();
            let resolution =
                resolve_modrinth_installation(&request, &client, &cancel, move |update| {
                    emit_recommendation_progress(&progress_app, &progress_context, update)
                })?;
            Ok(resolution
                .selected
                .and_then(|selected| selected.compatibility_preview))
        },
    )
    .await
}
