use launcher_core::{
    TaskErrorCode, discover_server, server_discovery::ServerIdentityMismatch, task_error_code,
};
use mossbridge_protocol::v2::ServerDescriptor;
use serde::Serialize;

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerDiscoveryError {
    code: ServerDiscoveryErrorCode,
    message: &'static str,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ServerDiscoveryErrorCode {
    InvalidAddress,
    V2Unavailable,
    Timeout,
    Network,
    Unsupported,
    IdentityMismatch,
    Security,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum ServerDiscoveryResult {
    Found { descriptor: ServerDescriptor },
    Failed { error: ServerDiscoveryError },
}

/// Read the public V2 descriptor without loading or changing any player account or instance state.
#[tauri::command]
pub async fn discover_moss_server(
    origin: String,
    expected_server_id: Option<String>,
) -> ServerDiscoveryResult {
    match tauri::async_runtime::spawn_blocking(move || {
        discover_server(&origin, expected_server_id.as_deref())
    })
    .await
    {
        Ok(Ok(descriptor)) => ServerDiscoveryResult::Found { descriptor },
        Ok(Err(error)) => ServerDiscoveryResult::Failed {
            error: discovery_error(&error),
        },
        Err(_) => ServerDiscoveryResult::Failed {
            error: ServerDiscoveryError {
                code: ServerDiscoveryErrorCode::Network,
                message: "服务器检测任务未能完成，请重试。",
            },
        },
    }
}

fn discovery_error(error: &anyhow::Error) -> ServerDiscoveryError {
    let code = task_error_code(error);
    if code == Some(TaskErrorCode::Security) && error.is::<ServerIdentityMismatch>() {
        return ServerDiscoveryError {
            code: ServerDiscoveryErrorCode::IdentityMismatch,
            message: "服务器身份与本次页面中先前检测的结果不一致。请先向服主核实地址和身份。",
        };
    }

    match code {
        Some(TaskErrorCode::InvalidPlan) => ServerDiscoveryError {
            code: ServerDiscoveryErrorCode::InvalidAddress,
            message: "服务地址格式不正确。请填写 https://主机名[:端口]，本机回环测试可使用 http。",
        },
        Some(TaskErrorCode::NotFound) => ServerDiscoveryError {
            code: ServerDiscoveryErrorCode::V2Unavailable,
            message: "此服务器没有提供 V2 检测信息，现有整合包连接功能仍可单独使用。",
        },
        Some(TaskErrorCode::Timeout) => ServerDiscoveryError {
            code: ServerDiscoveryErrorCode::Timeout,
            message: "连接服务器超时，请检查地址和网络后重试。",
        },
        Some(TaskErrorCode::Unsupported | TaskErrorCode::SizeMismatch) => ServerDiscoveryError {
            code: ServerDiscoveryErrorCode::Unsupported,
            message: "服务器返回的检测信息无效或使用了不支持的协议版本。",
        },
        Some(TaskErrorCode::Security) => ServerDiscoveryError {
            code: ServerDiscoveryErrorCode::Security,
            message: "服务器连接未通过安全校验，已停止检测。",
        },
        Some(TaskErrorCode::Network) => ServerDiscoveryError {
            code: ServerDiscoveryErrorCode::Network,
            message: "无法连接服务器，请检查网络和服务地址后重试。",
        },
        _ if error.chain().any(|cause| {
            cause
                .downcast_ref::<reqwest::Error>()
                .is_some_and(reqwest::Error::is_timeout)
        }) =>
        {
            ServerDiscoveryError {
                code: ServerDiscoveryErrorCode::Timeout,
                message: "连接服务器超时，请检查地址和网络后重试。",
            }
        }
        _ => ServerDiscoveryError {
            code: ServerDiscoveryErrorCode::Network,
            message: "无法完成服务器检测，请检查网络后重试。",
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_common_failures_to_safe_chinese_messages() {
        let invalid = discovery_error(&launcher_core::task_failure(
            TaskErrorCode::InvalidPlan,
            "sensitive-origin-value",
        ));
        assert!(matches!(
            invalid.code,
            ServerDiscoveryErrorCode::InvalidAddress
        ));
        assert!(!invalid.message.contains("sensitive-origin-value"));

        let missing = discovery_error(&launcher_core::task_failure(
            TaskErrorCode::NotFound,
            "server response content",
        ));
        assert!(matches!(
            missing.code,
            ServerDiscoveryErrorCode::V2Unavailable
        ));
        assert!(!missing.message.contains("server response content"));
    }

    #[test]
    fn keeps_identity_mismatch_distinct_from_other_security_failures() {
        let mismatch = discovery_error(
            &launcher_core::task_failure(TaskErrorCode::Security, "unrelated text")
                .context(ServerIdentityMismatch),
        );
        assert!(matches!(
            mismatch.code,
            ServerDiscoveryErrorCode::IdentityMismatch
        ));

        let redirect = discovery_error(&launcher_core::task_failure(
            TaskErrorCode::Security,
            "Server discovery redirected",
        ));
        assert!(matches!(redirect.code, ServerDiscoveryErrorCode::Security));
        let oversized = discovery_error(&launcher_core::task_failure(
            TaskErrorCode::SizeMismatch,
            "private",
        ));
        assert!(matches!(
            oversized.code,
            ServerDiscoveryErrorCode::Unsupported
        ));
    }
}
