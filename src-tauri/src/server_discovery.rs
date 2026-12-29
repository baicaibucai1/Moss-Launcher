use launcher_core::{TaskErrorCode, server_discovery::ServerIdentityMismatch, task_error_code};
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
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum ServerDiscoveryResult {
    Found {
        origin: String,
        confirmation_token: String,
        descriptor: ServerDescriptor,
    },
    Failed {
        error: ServerDiscoveryError,
    },
}

/// Read the public V2 descriptor without loading or changing any player account or instance state.
#[tauri::command]
pub async fn discover_moss_server(
    state: tauri::State<'_, crate::AppState>,
    origin: String,
    expected_server_id: Option<String>,
) -> Result<ServerDiscoveryResult, String> {
    let state = state.inner().clone();
    discover_with_state(state, origin, expected_server_id).await
}

pub(crate) async fn discover_with_state(
    state: crate::AppState,
    origin: String,
    expected_server_id: Option<String>,
) -> Result<ServerDiscoveryResult, String> {
    let response_origin = match launcher_core::normalize_discovery_origin(&origin) {
        Ok(canonical) => canonical,
        Err(error) => {
            return Ok(ServerDiscoveryResult::Failed {
                error: discovery_error(&error),
            });
        }
    };
    let saved = match crate::server_sources::trusted_server_id(&state, &origin) {
        Ok(saved) => saved,
        Err(_) => {
            return Ok(ServerDiscoveryResult::Failed {
                error: ServerDiscoveryError {
                    code: ServerDiscoveryErrorCode::Security,
                    message: "本机来源记录不可用，已停止检测且未改写记录。",
                },
            });
        }
    };
    let expected_server_id =
        match crate::server_sources::bind_discovery_identity(saved, expected_server_id) {
            Ok(expected) => expected,
            Err(_) => {
                return Ok(ServerDiscoveryResult::Failed {
                    error: ServerDiscoveryError {
                        code: ServerDiscoveryErrorCode::IdentityMismatch,
                        message: "该来源已记住另一服务器身份。请先核实身份或明确撤销旧记录。",
                    },
                });
            }
        };
    let mut token_bytes = [0u8; 32];
    if getrandom::fill(&mut token_bytes).is_err() {
        return Ok(ServerDiscoveryResult::Failed {
            error: ServerDiscoveryError {
                code: ServerDiscoveryErrorCode::Security,
                message: "无法安全生成来源确认凭证，请重试。",
            },
        });
    }
    let token = hex::encode(token_bytes);
    let token_for_task = token.clone();
    if crate::server_sources::begin_confirmation(&state, token.clone(), response_origin.clone())
        .is_err()
    {
        return Ok(ServerDiscoveryResult::Failed {
            error: ServerDiscoveryError {
                code: ServerDiscoveryErrorCode::Security,
                message: "本机确认状态不可用，请重试。",
            },
        });
    }
    let state_for_task = state.clone();
    let canonical = response_origin.clone();
    Ok(
        match tauri::async_runtime::spawn_blocking(move || {
            let result = crate::guest_sessions::discover(
                &state_for_task,
                &canonical,
                expected_server_id.as_deref(),
            );
            if let Ok(ref descriptor) = result {
                crate::server_sources::complete_confirmation(
                    &state_for_task,
                    &token_for_task,
                    descriptor.server_id.clone(),
                );
            } else {
                crate::server_sources::cancel_confirmation(&state_for_task, &token_for_task);
            }
            result
        })
        .await
        {
            Ok(Ok(descriptor)) => ServerDiscoveryResult::Found {
                origin: response_origin,
                confirmation_token: token,
                descriptor,
            },
            Ok(Err(error)) => ServerDiscoveryResult::Failed {
                error: discovery_error(&error),
            },
            Err(_) => ServerDiscoveryResult::Failed {
                error: ServerDiscoveryError {
                    code: ServerDiscoveryErrorCode::Network,
                    message: "服务器检测任务未能完成，请重试。",
                },
            },
        },
    )
}

fn discovery_error(error: &anyhow::Error) -> ServerDiscoveryError {
    let code = task_error_code(error);
    if code == Some(TaskErrorCode::Security) && error.is::<ServerIdentityMismatch>() {
        return ServerDiscoveryError {
            code: ServerDiscoveryErrorCode::IdentityMismatch,
            message: "服务器身份与先前检测或记住的身份不一致。请先向服主核实地址和身份。",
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
    fn discovery_confirmation_uses_the_frontend_wire_name() {
        let descriptor = serde_json::from_value(serde_json::json!({
            "protocolVersion": 2, "serverId": "7ce348fb-b8b9-4253-9e37-7a54f52f9130",
            "name": "Local", "gameAddress": "play.example.test:25565", "capabilities": []
        }))
        .unwrap();
        let response = serde_json::to_value(ServerDiscoveryResult::Found {
            origin: "https://hub.example.test".into(),
            confirmation_token: "fixture".into(),
            descriptor,
        })
        .unwrap();
        assert_eq!(response["status"], "found");
        assert_eq!(response["confirmationToken"], "fixture");
        assert!(response.get("confirmation_token").is_none());
    }

    #[test]
    fn loopback_confirmation_survives_restart_blocks_replacement_and_can_be_revoked() {
        use crate::server_sources::{remember_with_state, revoke_with_state, trusted_server_id};
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
            time::{Duration, Instant},
        };
        let root =
            std::env::temp_dir().join(format!("moss-confirm-restart-{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let fresh = || {
            let install = root.join("minecraft");
            let manager =
                crate::instances::InstanceManager::load(install.clone(), "localhost").unwrap();
            let accounts =
                launcher_core::ServerAccountStore::load(root.join("accounts.json")).unwrap();
            crate::AppState::new(install, root.join("java"), manager, accounts)
        };
        let first = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
        let replacement = "7ce348fb-b8b9-4253-9e37-7a54f52f9131";
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let peer = std::thread::spawn(move || {
            for id in [first, first, replacement, replacement, replacement] {
                let deadline = Instant::now() + Duration::from_secs(8);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((s, _)) => break s,
                        Err(e)
                            if e.kind() == std::io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(5))
                        }
                        Err(e) => panic!("local discovery fixture failed: {e}"),
                    }
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut lines = BufReader::new(&stream).lines();
                assert!(
                    lines
                        .next()
                        .unwrap()
                        .unwrap()
                        .starts_with("GET /v2/server ")
                );
                for line in lines {
                    let line = line.unwrap().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    assert!(!line.starts_with("authorization:") && !line.starts_with("cookie:"));
                }
                let body = serde_json::json!({"protocolVersion":2,"serverId":id,"name":"Loopback","gameAddress":"play.example.test","capabilities":[]}).to_string();
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
            }
        });
        tauri::async_runtime::block_on(async {
            let mut state = fresh();
            for id in [first, replacement] {
                let result = discover_with_state(state.clone(), origin.clone(), None)
                    .await
                    .unwrap();
                let wire = serde_json::to_value(result).unwrap();
                let token = wire["confirmationToken"]
                    .as_str()
                    .expect("frontend token")
                    .to_owned();
                assert_eq!(wire["descriptor"]["serverId"], id);
                assert!(trusted_server_id(&state, &origin).unwrap().is_none());
                let saved =
                    remember_with_state(state.clone(), origin.clone(), id.into(), token.clone())
                        .await
                        .unwrap();
                assert_eq!(saved.server_id, id);
                assert!(
                    remember_with_state(state.clone(), origin.clone(), id.into(), token)
                        .await
                        .is_err()
                );
                state = fresh();
                assert_eq!(
                    trusted_server_id(&state, &origin).unwrap().as_deref(),
                    Some(id)
                );
                if id == first {
                    let rejected = discover_with_state(state.clone(), origin.clone(), None)
                        .await
                        .unwrap();
                    assert_eq!(
                        serde_json::to_value(rejected).unwrap()["error"]["code"],
                        "identityMismatch"
                    );
                    assert_eq!(
                        trusted_server_id(&state, &origin).unwrap().as_deref(),
                        Some(first)
                    );
                }
                assert!(revoke_with_state(&state, origin.clone()).unwrap());
            }
        });
        peer.join().unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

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
