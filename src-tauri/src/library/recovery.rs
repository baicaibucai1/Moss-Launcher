use super::*;
use launcher_core::{TaskErrorCode, classify_task_error};
use std::time::Duration;

fn can_retry(error: &anyhow::Error) -> bool {
    if is_cancelled_error(error) {
        return false;
    }
    if let Some(download) = error.downcast_ref::<launcher_core::download::DownloadError>() {
        // Neither a forbidden request nor a missing release is transient.
        if !download.report().attempts.is_empty()
            && download.report().attempts.iter().all(|a| {
                a.error.as_deref().is_some_and(|s| {
                    ["HTTP 400 ", "HTTP 401 ", "HTTP 403 ", "HTTP 404 "]
                        .iter()
                        .any(|prefix| s.starts_with(prefix))
                })
            })
        {
            return false;
        }
    }
    if error
        .downcast_ref::<reqwest::Error>()
        .and_then(|e| e.status())
        .is_some_and(|s| s.is_client_error() && !matches!(s.as_u16(), 408 | 429))
    {
        return false;
    }
    matches!(
        classify_task_error(error),
        TaskErrorCode::Network
            | TaskErrorCode::Timeout
            | TaskErrorCode::HashMismatch
            | TaskErrorCode::SizeMismatch
    )
}

pub(super) fn with_retry<T>(
    cancel: &CancelToken,
    mut run: impl FnMut() -> anyhow::Result<T>,
    notify: impl FnOnce(&str),
) -> anyhow::Result<T> {
    cancel.check()?;
    let error = match run() {
        Ok(value) => return Ok(value),
        Err(e) => e,
    };
    cancel.check()?;
    if !can_retry(&error) {
        return Err(error);
    }
    let reason = match classify_task_error(&error) {
        TaskErrorCode::HashMismatch | TaskErrorCode::SizeMismatch => {
            "文件校验不通过，正在重新获取损坏的文件"
        }
        _ => "网络暂时不可用，即将重试并复用已校验文件",
    };
    notify(reason);
    for _ in 0..10 {
        cancel.check()?;
        std::thread::sleep(Duration::from_millis(100));
    }
    cancel.check()?;
    run().context("已自动重试一次，安装仍未完成")
}

pub(super) fn installer_java(
    state: &AppState,
    instance: &crate::instances::ActiveInstance,
    cancel: &CancelToken,
    mut emit: impl FnMut(&str, String),
    progress: impl FnMut(u64, u64),
) -> anyhow::Result<Option<PathBuf>> {
    if !matches!(
        instance.loader.as_ref().map(|l| l.kind),
        Some(LoaderKind::NeoForge | LoaderKind::Forge)
    ) {
        return Ok(None);
    }
    let needed = crate::commands::selected_instance_java_major(state, instance).or_else(|err| {
        // A damaged local profile is exactly what this repair will replace.
        instance
            .minecraft_version
            .as_deref()
            .and_then(launcher_core::java::default_java_major_for_minecraft)
            .ok_or(err)
    })?;
    let err = match crate::commands::resolve_instance_java_for_major(state, instance, needed) {
        Ok(runtime) => return Ok(Some(runtime.path)),
        Err(err) => err,
    };
    cancel.check()?;
    if instance.java.path.is_some() || instance.java.major.is_some_and(|v| v != 0 && v != needed) {
        return Err(err.context(format!(
            "请在实例管理中检查手动配置的 Java，目标版本需要 Java {needed}"
        )));
    }
    if !cfg!(all(windows, target_arch = "x86_64")) || !(8..=25).contains(&needed) {
        return Err(err.context(format!("请先在运行环境中配置 Java {needed}")));
    }
    emit(
        "java-runtime",
        format!("未找到兼容环境，正在准备便携 Java {needed}"),
    );
    let runtime =
        launcher_core::install_temurin_jre_with_control(&state.java_root, needed, cancel, progress)
            .with_context(|| format!("便携 Java {needed} 未就绪，可在设置中检查运行环境"))?;
    anyhow::ensure!(runtime.major == needed, "下载的 Java 版本不匹配");
    emit("checking", format!("已匹配 Java {needed}，继续安装游戏"));
    Ok(Some(runtime.path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use launcher_core::task_failure;
    #[test]
    fn retries_only_recoverable_failures_and_stops_on_cancellation() {
        for code in [
            TaskErrorCode::Network,
            TaskErrorCode::Timeout,
            TaskErrorCode::HashMismatch,
            TaskErrorCode::SizeMismatch,
        ] {
            assert!(can_retry(&task_failure(code, "temporary")));
        }
        for code in [
            TaskErrorCode::Io,
            TaskErrorCode::Security,
            TaskErrorCode::Cancelled,
            TaskErrorCode::InvalidPlan,
        ] {
            assert!(!can_retry(&task_failure(code, "stop")));
        }
        let cancel = CancelToken::new();
        let mut calls = 0;
        let result: anyhow::Result<()> = with_retry(
            &cancel,
            || {
                calls += 1;
                Err(task_failure(TaskErrorCode::Network, "offline"))
            },
            |_| cancel.cancel(),
        );
        assert_eq!(calls, 1);
        assert!(is_cancelled_error(&result.unwrap_err()));
    }

    #[test]
    fn one_repair_pass_per_installation() {
        let mut calls = 0;
        let result: anyhow::Result<()> = with_retry(
            &CancelToken::new(),
            || {
                calls += 1;
                Err(task_failure(TaskErrorCode::HashMismatch, "invalid"))
            },
            |_| {},
        );
        assert_eq!(calls, 2);
        assert_eq!(
            classify_task_error(&result.unwrap_err()),
            TaskErrorCode::HashMismatch
        );
    }
}
