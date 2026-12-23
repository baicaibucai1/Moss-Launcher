use crate::{CancelToken, TaskErrorCode, classify_task_error, is_cancelled_error};
use anyhow::Context;
use std::time::Duration;

fn can_retry(error: &anyhow::Error) -> bool {
    if is_cancelled_error(error) {
        return false;
    }
    if let Some(download) = error.downcast_ref::<crate::download::DownloadError>() {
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

/// Retry the entire operation once, after the failed transaction has unwound.
pub fn with_retry<T>(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task_failure;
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
