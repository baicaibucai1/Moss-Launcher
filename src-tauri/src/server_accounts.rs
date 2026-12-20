use crate::AppState;
use launcher_core::{
    ServerAccountRecord, download_account_skin, enroll_account, fetch_account_config,
    fetch_current_account, load_server_account_token, load_server_cli_access_key,
    normalize_cli_url, parse_skin_model, rebind_account, rename_account, save_server_account_token,
    save_server_cli_access_key, upload_account_skin, validate_skin_bytes,
};
use mossbridge_protocol::{
    AccountMode, AccountServerConfig, ServerAccountIdentity, validate_device_name,
    validate_player_name,
};
use serde::Serialize;
use tauri::State;

const DEFAULT_DEVICE_NAME: &str = "Moss Windows";

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerAccountView {
    cli_url: String,
    server: Option<String>,
    mode: AccountMode,
    account: ServerAccountIdentity,
    device_name: String,
    last_used_at: u64,
    active: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerAccountList {
    active_cli_url: Option<String>,
    accounts: Vec<ServerAccountView>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerAccountConnection {
    cli_url: String,
    config: AccountServerConfig,
    access_key_configured: bool,
    existing_account: Option<ServerAccountView>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollServerAccountView {
    account: ServerAccountView,
    recovery_code: String,
}

#[derive(Clone, Debug)]
pub(crate) struct LaunchServerAccount {
    pub cli_url: String,
    pub device_token: String,
    pub account: ServerAccountIdentity,
}

#[tauri::command]
pub fn list_server_accounts(state: State<'_, AppState>) -> Result<ServerAccountList, String> {
    let store = state
        .server_accounts
        .read()
        .map_err(|_| "服务器账户状态锁已损坏".to_string())?;
    let active = store.active_cli_url().map(str::to_string);
    Ok(ServerAccountList {
        active_cli_url: active.clone(),
        accounts: store
            .accounts()
            .iter()
            .map(|record| view(record, active.as_deref() == Some(record.cli_url.as_str())))
            .collect(),
    })
}

#[tauri::command]
pub async fn connect_server_account(
    state: State<'_, AppState>,
    cli_url: String,
    access_key: Option<String>,
) -> Result<ServerAccountConnection, String> {
    let (cli_url, config, access_key_configured) = tauri::async_runtime::spawn_blocking(
        move || -> anyhow::Result<(String, AccountServerConfig, bool)> {
            let (cli_url, config) =
                launcher_core::server_account::resolve_account_service(&cli_url)?;
            if let Some(access_key) = access_key {
                if access_key.trim().starts_with("mbi_") {
                    anyhow::bail!("请在创建账户时填写一次性邀请码")
                }
                save_server_cli_access_key(&cli_url, &access_key)
                    .map_err(|error| anyhow::anyhow!("保存服务器 CLI 访问密钥失败: {error:#}"))?;
            }
            let access_key_configured = load_server_cli_access_key(&cli_url)
                .map_err(|error| anyhow::anyhow!("读取服务器 CLI 访问密钥失败: {error:#}"))?
                .is_some();
            Ok((cli_url, config, access_key_configured))
        },
    )
    .await
    .map_err(|error| format!("服务器账户连接任务失败: {error}"))?
    .map_err(|error: anyhow::Error| format!("{error:#}"))?;

    let existing = {
        let store = state
            .server_accounts
            .read()
            .map_err(|_| "服务器账户状态锁已损坏".to_string())?;
        store
            .find(&cli_url)
            .map(|record| view(record, store.active_cli_url() == Some(cli_url.as_str())))
    };
    Ok(ServerAccountConnection {
        cli_url,
        config,
        access_key_configured,
        existing_account: existing,
    })
}

#[tauri::command]
pub async fn enroll_server_account(
    state: State<'_, AppState>,
    cli_url: String,
    player_name: String,
    invite_code: Option<String>,
    device_name: Option<String>,
) -> Result<EnrollServerAccountView, String> {
    let state = state.inner().clone();
    let device_name = device_name
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_DEVICE_NAME.to_string());
    validate_device_name(&device_name).map_err(|error| format!("{error:#}"))?;
    validate_player_name(&player_name).map_err(|error| format!("{error:#}"))?;
    let cli_url = normalize_cli_url(&cli_url).map_err(|error| format!("{error:#}"))?;

    tauri::async_runtime::spawn_blocking(move || {
        let config = fetch_account_config(&cli_url)?;
        let invite = invite_code
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if let Some(code) = invite {
            if !config.enrollment_requires_key {
                anyhow::bail!("此服务器未启用邀请注册，请清空邀请码后重试")
            }
            if !code
                .strip_prefix("mbi_")
                .is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit()))
            {
                anyhow::bail!("邀请码格式不正确，请复制完整邀请码")
            }
        }
        let stored = if invite.is_none() && config.enrollment_requires_key {
            load_server_cli_access_key(&cli_url)?
        } else {
            None
        };
        let access_key = invite.or(stored.as_deref());
        if config.enrollment_requires_key && access_key.is_none() {
            anyhow::bail!("请填写服主提供的一次性邀请码")
        }
        let enrolled = enroll_account(&cli_url, access_key, &player_name, &device_name)?;
        save_server_account_token(&cli_url, &enrolled.device_token)
            .map_err(|error| anyhow::anyhow!("保存设备令牌失败: {error:#}"))?;
        let recovery_code = enrolled.recovery_code;
        let record = ServerAccountRecord {
            cli_url: cli_url.clone(),
            server: config.server,
            mode: config.mode,
            identity: enrolled.account,
            device_name,
            last_used_at: 0,
        };
        {
            let mut store = state
                .server_accounts
                .write()
                .map_err(|_| anyhow::anyhow!("服务器账户状态锁已损坏"))?;
            store.upsert(record.clone())?;
        }
        Ok::<_, anyhow::Error>((record, recovery_code))
    })
    .await
    .map_err(|error| format!("服务器账户登记任务失败: {error}"))?
    .map(|(record, recovery_code)| EnrollServerAccountView {
        account: view(&record, true),
        recovery_code,
    })
    .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn rebind_server_account(
    state: State<'_, AppState>,
    cli_url: String,
    recovery_code: String,
    device_name: Option<String>,
) -> Result<ServerAccountView, String> {
    let state = state.inner().clone();
    let device_name = device_name
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| DEFAULT_DEVICE_NAME.to_string());
    let cli_url = normalize_cli_url(&cli_url).map_err(|error| format!("{error:#}"))?;
    tauri::async_runtime::spawn_blocking(move || {
        let config = fetch_account_config(&cli_url)?;
        let rebound = rebind_account(&cli_url, &recovery_code, &device_name)?;
        save_server_account_token(&cli_url, &rebound.device_token)
            .map_err(|error| anyhow::anyhow!("保存设备令牌失败: {error:#}"))?;
        let record = ServerAccountRecord {
            cli_url: cli_url.clone(),
            server: config.server,
            mode: config.mode,
            identity: rebound.account,
            device_name,
            last_used_at: 0,
        };
        {
            let mut store = state
                .server_accounts
                .write()
                .map_err(|_| anyhow::anyhow!("服务器账户状态锁已损坏"))?;
            store.upsert(record.clone())?;
        }
        Ok::<_, anyhow::Error>(record)
    })
    .await
    .map_err(|error| format!("服务器账户换绑任务失败: {error}"))?
    .map(|record| view(&record, true))
    .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn refresh_server_account(
    state: State<'_, AppState>,
    cli_url: String,
) -> Result<ServerAccountView, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let account = fetch_identity(&cli_url)?;
        update_identity(&state, &cli_url, account)
    })
    .await
    .map_err(|error| format!("服务器账户刷新任务失败: {error}"))?
    .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn rename_server_account(
    state: State<'_, AppState>,
    cli_url: String,
    player_name: String,
) -> Result<ServerAccountView, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let token = require_token(&cli_url)?;
        let identity = rename_account(&cli_url, &token, &player_name)?;
        update_identity(&state, &cli_url, identity)
    })
    .await
    .map_err(|error| format!("修改服务器账户游戏名任务失败: {error}"))?
    .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn upload_server_account_skin(
    state: State<'_, AppState>,
    cli_url: String,
    bytes: Vec<u8>,
    model: String,
) -> Result<ServerAccountView, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        validate_skin_bytes(&bytes)?;
        let model = parse_skin_model(&model)?;
        let token = require_token(&cli_url)?;
        let identity = upload_account_skin(&cli_url, &token, model, &bytes)?;
        update_identity(&state, &cli_url, identity)
    })
    .await
    .map_err(|error| format!("上传服务器账户皮肤任务失败: {error}"))?
    .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn delete_server_account_skin(
    state: State<'_, AppState>,
    cli_url: String,
) -> Result<ServerAccountView, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let token = require_token(&cli_url)?;
        let identity = launcher_core::delete_account_skin(&cli_url, &token)?;
        update_identity(&state, &cli_url, identity)
    })
    .await
    .map_err(|error| format!("删除服务器账户皮肤任务失败: {error}"))?
    .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub fn delete_server_account(state: State<'_, AppState>, cli_url: String) -> Result<(), String> {
    let cli_url = normalize_cli_url(&cli_url).map_err(|error| format!("{error:#}"))?;
    launcher_core::clear_server_account_token(&cli_url)
        .map_err(|error| format!("删除设备令牌失败: {error:#}"))?;
    launcher_core::clear_server_cli_access_key(&cli_url)
        .map_err(|error| format!("删除 CLI 访问密钥失败: {error:#}"))?;
    state
        .server_accounts
        .write()
        .map_err(|_| "服务器账户状态锁已损坏".to_string())?
        .remove(&cli_url)
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub fn set_active_server_account(
    state: State<'_, AppState>,
    cli_url: String,
) -> Result<(), String> {
    let cli_url = normalize_cli_url(&cli_url).map_err(|error| format!("{error:#}"))?;
    state
        .server_accounts
        .write()
        .map_err(|_| "服务器账户状态锁已损坏".to_string())?
        .set_active(&cli_url)
        .map_err(|error| format!("{error:#}"))
}

#[tauri::command]
pub async fn get_server_account_skin(
    state: State<'_, AppState>,
    cli_url: String,
) -> Result<Vec<u8>, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cli_url = normalize_cli_url(&cli_url)?;
        let skin = {
            let store = state
                .server_accounts
                .read()
                .map_err(|_| anyhow::anyhow!("服务器账户状态锁已损坏"))?;
            store
                .find(&cli_url)
                .and_then(|record| record.identity.skin.clone())
                .ok_or_else(|| anyhow::anyhow!("当前服务器账户没有设置皮肤"))?
        };
        download_account_skin(&cli_url, &skin)
    })
    .await
    .map_err(|error| format!("下载服务器账户皮肤任务失败: {error}"))?
    .map_err(|error| format!("{error:#}"))
}

fn public_cli_url(
    state: &AppState,
    address: &str,
    manifest_url: Option<&str>,
) -> Result<Option<String>, String> {
    let instance = state.active_instance().map_err(|error| error.to_string())?;
    if address.is_empty() || !instance.server.trim().eq_ignore_ascii_case(address.trim()) {
        return Ok(None);
    }
    let bound = {
        let store = state
            .server_accounts
            .read()
            .map_err(|_| "服务器账户状态锁已损坏".to_string())?;
        instance
            .account
            .as_deref()
            .and_then(|value| normalize_cli_url(value).ok())
            .and_then(|url| store.find(&url))
            .filter(|record| {
                record
                    .server
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(&instance.server))
            })
            .or_else(|| store.account_for_server(&instance.server))
            .map(|record| record.cli_url.clone())
    };
    Ok(bound.or_else(|| {
        launcher_core::server_sync::account_origin_for_manifest(address, manifest_url?)
    }))
}

fn home_account_url(
    state: &AppState,
    instance_id: &str,
    account_id: &str,
    address: &str,
) -> anyhow::Result<String> {
    let instance = state.active_instance()?;
    if instance.id != instance_id
        || address.is_empty()
        || !instance.server.eq_ignore_ascii_case(address)
    {
        anyhow::bail!("实例或服务器已切换，请刷新首页");
    }
    // Resolve the credential destination from trusted local records only.
    let url = {
        let accounts = state
            .server_accounts
            .read()
            .map_err(|_| anyhow::anyhow!("无法读取服务器账户"))?;
        let account = instance
            .account
            .as_deref()
            .and_then(|value| normalize_cli_url(value).ok())
            .and_then(|url| accounts.find(&url))
            .or_else(|| accounts.account_for_server(&instance.server))
            .filter(|a| {
                a.server
                    .as_deref()
                    .is_some_and(|server| server.eq_ignore_ascii_case(&instance.server))
            })
            .filter(|a| a.identity.account_id == account_id)
            .ok_or_else(|| anyhow::anyhow!("请先绑定当前服务器账户"))?;
        account.cli_url.clone()
    };
    Ok(url)
}

#[tauri::command]
pub async fn server_check_in(
    state: State<'_, AppState>,
    instance_id: String,
    account_id: String,
    address: String,
) -> Result<launcher_core::server_account::CheckInStatus, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<_> {
        let url = home_account_url(&state, &instance_id, &account_id, &address)?;
        launcher_core::server_account::server_check_in(&url, &require_token(&url)?, false)
    })
    .await
    .map_err(|_| "签到任务未完成".to_string())?
    .map_err(|err| err.to_string())
}

#[tauri::command]
pub async fn server_home_click(
    state: State<'_, AppState>,
    instance_id: String,
    address: String,
    manifest_url: Option<String>,
    account_id: Option<String>,
    action: String,
) -> Result<launcher_core::server_account::HomeFeedback, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> anyhow::Result<_> {
        if state.active_instance()?.id != instance_id {
            anyhow::bail!("实例已切换，请刷新首页");
        }
        let url = public_cli_url(&state, &address, manifest_url.as_deref())
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("首页来源不可用"))?;
        let token = if action == "check-in" {
            let bound = home_account_url(
                &state,
                &instance_id,
                account_id.as_deref().unwrap_or_default(),
                &address,
            )?;
            if url != bound {
                anyhow::bail!("当前首页与绑定账户来源不一致");
            }
            Some(require_token(&bound)?)
        } else {
            None
        };
        launcher_core::server_account::home_click(&url, &action, token.as_deref())
    })
    .await
    .map_err(|_| "首页互动任务未完成".to_string())?
    .map_err(|err| err.to_string())
}

#[tauri::command]
pub async fn get_server_account_logo(
    state: State<'_, AppState>,
    cli_url: String,
) -> Result<Option<String>, String> {
    let cli_url = normalize_cli_url(&cli_url).map_err(|error| error.to_string())?;
    if state
        .server_accounts
        .read()
        .map_err(|_| "服务器账户状态锁已损坏")?
        .find(&cli_url)
        .is_none()
    {
        return Ok(None);
    }
    tauri::async_runtime::spawn_blocking(move || {
        launcher_core::server_account::public_logo(&cli_url)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn get_server_announcement(
    state: State<'_, AppState>,
    address: String,
    manifest_url: Option<String>,
) -> Result<Option<mossbridge_protocol::Announcement>, String> {
    let Some(cli_url) = public_cli_url(&state, &address, manifest_url.as_deref())? else {
        return Ok(None);
    };
    tauri::async_runtime::spawn_blocking(move || {
        launcher_core::server_account::public_announcement(&cli_url)
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_server_homepage(
    state: State<'_, AppState>,
    address: String,
    manifest_url: Option<String>,
) -> Result<Option<String>, String> {
    let Some(cli_url) = public_cli_url(&state, &address, manifest_url.as_deref())? else {
        return Ok(None);
    };
    tauri::async_runtime::spawn_blocking(move || {
        launcher_core::server_account::public_homepage(&cli_url)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

#[tauri::command]
pub async fn get_online_player_skin(
    state: State<'_, AppState>,
    address: String,
    manifest_url: Option<String>,
    player_name: String,
) -> Result<Option<Vec<u8>>, String> {
    let Some(cli_url) = public_cli_url(&state, &address, manifest_url.as_deref())? else {
        return Ok(None);
    };
    tauri::async_runtime::spawn_blocking(move || {
        launcher_core::server_account::public_player_skin(&cli_url, &player_name)
    })
    .await
    .map_err(|error| error.to_string())?
    .map_err(|error| error.to_string())
}

pub(crate) fn resolve_launch_account(
    state: &AppState,
    server: &str,
    account_ref: Option<&str>,
) -> anyhow::Result<Option<LaunchServerAccount>> {
    let record = {
        let store = state
            .server_accounts
            .read()
            .map_err(|_| anyhow::anyhow!("服务器账户状态锁已损坏"))?;
        account_ref
            .and_then(|value| normalize_cli_url(value).ok())
            .and_then(|cli_url| store.find(&cli_url).cloned())
            .or_else(|| store.account_for_server(server).cloned())
    };
    let Some(record) = record else {
        return Ok(None);
    };
    let token = load_server_account_token(&record.cli_url)?
        .ok_or_else(|| anyhow::anyhow!("服务器账户缺少设备令牌，请重新换绑"))?;
    Ok(Some(LaunchServerAccount {
        cli_url: record.cli_url,
        device_token: token,
        account: record.identity,
    }))
}

fn require_token(cli_url: &str) -> anyhow::Result<String> {
    let cli_url = normalize_cli_url(cli_url)?;
    load_server_account_token(&cli_url)?
        .ok_or_else(|| anyhow::anyhow!("服务器账户缺少设备令牌，请重新换绑"))
}

fn fetch_identity(cli_url: &str) -> anyhow::Result<ServerAccountIdentity> {
    let cli_url = normalize_cli_url(cli_url)?;
    let token = require_token(&cli_url)?;
    fetch_current_account(&cli_url, &token)
}

fn update_identity(
    state: &AppState,
    cli_url: &str,
    identity: ServerAccountIdentity,
) -> anyhow::Result<ServerAccountView> {
    let cli_url = normalize_cli_url(cli_url)?;
    let (record, active) = {
        let mut store = state
            .server_accounts
            .write()
            .map_err(|_| anyhow::anyhow!("服务器账户状态锁已损坏"))?;
        store.update_identity(&cli_url, identity)?;
        let record = store
            .find(&cli_url)
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("服务器账户不存在"))?;
        let active = store.active_cli_url() == Some(cli_url.as_str());
        (record, active)
    };
    Ok(view(&record, active))
}

fn view(record: &ServerAccountRecord, active: bool) -> ServerAccountView {
    ServerAccountView {
        cli_url: record.cli_url.clone(),
        server: record.server.clone(),
        mode: record.mode,
        account: record.identity.clone(),
        device_name: record.device_name.clone(),
        last_used_at: record.last_used_at,
        active,
    }
}
