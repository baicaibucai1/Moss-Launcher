use crate::AppState;
use crate::commands::{emit_stage_with_task, emit_task_snapshot, emit_task_stage};
use crate::tasks::AppTask;
use launcher_core::mod_compatibility::ModCompatibilityContext;
pub use launcher_core::mod_recommendation::ModBatchItem;
use launcher_core::mod_recommendation::resolve_mod_batch_installation;
use launcher_core::modrinth::{
    ModrinthClient, ModrinthErrorCode, ModrinthInstallAuthorization, ModrinthInstallError,
    ModrinthInstallPhase, ModrinthInstallReport, ModrinthPlan, ModrinthReplacementConfirmation,
};
use launcher_core::{CancelToken, TaskContext, TaskFailure};
use tauri::{AppHandle, State};

fn batch_error(
    code: ModrinthErrorCode,
    message: impl Into<String>,
    technical_details: Option<String>,
) -> ModrinthInstallError {
    let mut error = ModrinthInstallError::other(message, technical_details);
    error.code = code;
    error
}

fn stale_batch_plan_error(plan: &ModrinthPlan) -> ModrinthInstallError {
    let mut error = batch_error(
        ModrinthErrorCode::ReplacementConfirmationStale,
        "批量安装计划已过期或与当前实例状态不一致，请重新生成批量计划并重新确认。",
        Some("batch plan token mismatch".to_string()),
    );
    error.rejected_replacements = plan.replacements.clone().into_boxed_slice();
    error.with_plan(plan)
}

fn build_batch_plan(
    app: &AppHandle,
    context: &TaskContext,
    state: &AppState,
    instance_id: &str,
    items: &[ModBatchItem],
    cancel: &CancelToken,
    client: &ModrinthClient,
) -> Result<ModrinthPlan, ModrinthInstallError> {
    let instance = state.instance_by_id(instance_id).map_err(|error| {
        batch_error(
            ModrinthErrorCode::InvalidPlan,
            "读取实例失败，请刷新实例列表后重试。",
            Some(format!("{error:#}")),
        )
    })?;
    let cache_root = crate::library::mod_cache_dir(state).map_err(|error| {
        batch_error(
            ModrinthErrorCode::Io,
            format!("准备模组缓存目录失败：{error:#}"),
            Some(format!("{error:#}")),
        )
    })?;
    let environment = crate::library::compatibility_environment(&instance);
    resolve_mod_batch_installation(
        &instance.id,
        &instance.game_root,
        &cache_root,
        &environment,
        &ModCompatibilityContext::default(),
        items,
        client,
        cancel,
        |update| {
            context.set_phase(update.phase.clone());
            context.set_steps(update.completed, update.total.max(1));
            emit_task_stage(app, context, &update.phase, update.message, "info");
        },
    )
}

#[tauri::command]
pub async fn plan_mod_batch(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    items: Vec<ModBatchItem>,
) -> Result<ModrinthPlan, ModrinthInstallError> {
    let instance_id = instance_id.trim().to_string();
    if instance_id.is_empty() {
        return Err(batch_error(
            ModrinthErrorCode::InvalidPlan,
            "实例 ID 为空。",
            Some("instance id is empty".to_string()),
        ));
    }
    if items.is_empty() {
        return Err(batch_error(
            ModrinthErrorCode::InvalidPlan,
            "请至少选择一个要批量安装的模组。",
            Some("batch items are empty".to_string()),
        ));
    }
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "mod-batch-plan").map_err(|error| {
        batch_error(
            ModrinthErrorCode::Other,
            format!("无法开始批量安装计划任务：{error}"),
            Some(error),
        )
    })?;
    let task_id = task.id();
    let context = task.context();
    context.set_phase("checking");
    context.set_steps(0, items.len().max(1) as u64);
    emit_task_stage(&app, &context, "checking", "正在生成批量安装计划", "info");
    let app_for_task = app.clone();
    let state_for_task = state.clone();
    let context_for_task = context.clone();
    let joined = tauri::async_runtime::spawn_blocking(
        move || -> (AppTask, Result<ModrinthPlan, ModrinthInstallError>) {
            let result = (|| {
                let client = ModrinthClient::official()
                    .map_err(ModrinthInstallError::from_modrinth_error)?;
                let cancel = context_for_task.cancel_token();
                build_batch_plan(
                    &app_for_task,
                    &context_for_task,
                    &state_for_task,
                    &instance_id,
                    &items,
                    &cancel,
                    &client,
                )
            })();
            (task, result)
        },
    )
    .await;

    match joined {
        Ok((task, Ok(plan))) => {
            context.set_phase("completed");
            emit_stage_with_task(
                &app,
                &task_id,
                "ready",
                format!(
                    "批量安装计划已生成：{} 个待下载文件{}",
                    plan.download_items.len(),
                    if plan.blocking_issues().next().is_some() {
                        "，仍有阻断问题待处理"
                    } else {
                        ""
                    }
                ),
                if plan.blocking_issues().next().is_some() {
                    "info"
                } else {
                    "success"
                },
            );
            let snapshot = task.complete();
            emit_task_snapshot(&app, &snapshot);
            Ok(plan)
        }
        Ok((task, Err(error))) => {
            let message = error.message.clone();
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
        Err(error) => Err(batch_error(
            ModrinthErrorCode::Other,
            "批量安装计划任务异常退出，请重试。",
            Some(format!("{error}")),
        )),
    }
}

fn emit_install_progress(app: &AppHandle, context: &TaskContext, message: String, phase: &str) {
    emit_task_stage(app, context, phase, message, "info");
}

fn install_batch_with_plan(
    app: &AppHandle,
    context: &TaskContext,
    state: &AppState,
    instance_id: &str,
    items: &[ModBatchItem],
    authorization: ModrinthInstallAuthorization,
    client: &ModrinthClient,
) -> Result<ModrinthInstallReport, ModrinthInstallError> {
    let cancel = context.cancel_token();
    let plan = build_batch_plan(app, context, state, instance_id, items, &cancel, client)?;
    let provided_token = authorization.plan_token.as_deref().unwrap_or_default();
    if provided_token.is_empty() || provided_token != plan.plan_token {
        return Err(stale_batch_plan_error(&plan));
    }
    let instance = state.instance_by_id(instance_id).map_err(|error| {
        batch_error(
            ModrinthErrorCode::InvalidPlan,
            "读取实例失败，请刷新实例列表后重试。",
            Some(format!("{error:#}")),
        )
    })?;
    ModrinthClient::authorize_install(&plan, &authorization)
        .map_err(|error| error.with_plan(&plan))?;
    if plan
        .replacements
        .iter()
        .any(|r| r.installed_relative_path.starts_with("mods/"))
        || plan
            .download_items
            .iter()
            .any(|d| d.relative_path.starts_with("mods/"))
    {
        context.set_phase("backup");
        crate::backups::before_mod_update(state, &instance, &cancel).map_err(|error| {
            ModrinthInstallError::other(
                "创建模组回退点失败，更新已停止。",
                Some(format!("{error:#}")),
            )
        })?;
    }
    context.set_phase("downloading");
    context.set_steps(0, plan.download_items.len().max(1) as u64);
    context.set_bytes(0, plan.total_bytes);
    client
        .install_authorized(
            &instance.game_root,
            &plan,
            &authorization,
            &cancel,
            |progress| {
                context.set_steps(
                    progress.completed_files as u64,
                    progress.total_files.max(1) as u64,
                );
                context.set_bytes(progress.completed_bytes, progress.total_bytes);
                let phase = match progress.phase {
                    ModrinthInstallPhase::Download => "downloading",
                    ModrinthInstallPhase::Commit => "committing",
                };
                emit_install_progress(app, context, progress.message, phase);
            },
        )
        .map_err(|error| error.with_plan(&plan))
}

#[tauri::command]
pub async fn install_mod_batch(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    items: Vec<ModBatchItem>,
    plan_token: String,
    replacement_confirmations: Option<Vec<ModrinthReplacementConfirmation>>,
) -> Result<ModrinthInstallReport, ModrinthInstallError> {
    let instance_id = instance_id.trim().to_string();
    if instance_id.is_empty() {
        return Err(batch_error(
            ModrinthErrorCode::InvalidPlan,
            "实例 ID 为空。",
            Some("instance id is empty".to_string()),
        ));
    }
    if items.is_empty() {
        return Err(batch_error(
            ModrinthErrorCode::InvalidPlan,
            "请至少选择一个要批量安装的模组。",
            Some("batch items are empty".to_string()),
        ));
    }
    if plan_token.trim().is_empty() {
        return Err(batch_error(
            ModrinthErrorCode::ReplacementConfirmationStale,
            "批量安装计划缺少有效确认令牌，请重新生成安装计划后再安装。",
            Some("batch plan token is empty".to_string()),
        ));
    }
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "mod-batch-install").map_err(|error| {
        batch_error(
            ModrinthErrorCode::Other,
            format!("无法开始批量安装任务：{error}"),
            Some(error),
        )
    })?;
    let task_id = task.id();
    let context = task.context();
    context.set_phase("checking");
    context.set_steps(0, items.len().max(1) as u64);
    emit_task_stage(
        &app,
        &context,
        "checking",
        "正在重新核对批量安装计划",
        "info",
    );
    let app_for_task = app.clone();
    let state_for_task = state.clone();
    let context_for_task = context.clone();
    let confirmations = replacement_confirmations.unwrap_or_default();
    let joined = tauri::async_runtime::spawn_blocking(
        move || -> (AppTask, Result<ModrinthInstallReport, ModrinthInstallError>) {
            let result = (|| {
                let client = ModrinthClient::official()
                    .map_err(ModrinthInstallError::from_modrinth_error)?;
                install_batch_with_plan(
                    &app_for_task,
                    &context_for_task,
                    &state_for_task,
                    &instance_id,
                    &items,
                    ModrinthInstallAuthorization {
                        plan_token: Some(plan_token.trim().to_owned()),
                        replacement_confirmations: confirmations,
                    },
                    &client,
                )
            })();
            (task, result)
        },
    )
    .await;

    match joined {
        Ok((task, Ok(report))) => {
            context.set_phase("completed");
            emit_stage_with_task(
                &app,
                &task_id,
                "ready",
                format!(
                    "批量安装完成：{} 个文件（{} 字节）",
                    report.installed.len(),
                    report.bytes
                ),
                "success",
            );
            let snapshot = task.complete();
            emit_task_snapshot(&app, &snapshot);
            Ok(report)
        }
        Ok((task, Err(error))) => {
            let message = error.message.clone();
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
        Err(error) => Err(batch_error(
            ModrinthErrorCode::Other,
            "批量安装任务异常退出，请重试。",
            Some(format!("{error}")),
        )),
    }
}
