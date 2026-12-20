use crate::http;
use anyhow::{Context, Result, bail};
use mossbridge_protocol::{
    AccountServerConfig, AccountSkin, EnrollAccountRequest, EnrollAccountResponse,
    RebindAccountRequest, RebindAccountResponse, RenameAccountRequest, ServerAccountIdentity,
    SkinModel, VerifySessionRequest, VerifySessionResponse, normalize_recovery_code,
    validate_device_name, validate_device_token, validate_player_name, validate_skin_hash,
    validate_skin_model,
};
use reqwest::StatusCode;
use reqwest::blocking::{Client, Response};
use reqwest::redirect::Policy;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use url::Url;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_JSON_BYTES: usize = 64 * 1024;
const MAX_SKIN_BYTES: usize = mossbridge_protocol::MAX_SKIN_BYTES as usize;
const STORE_VERSION: u32 = 1;
const KEYRING_SERVICE: &str = "com.mossbridge.launcher";

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerAccountRecord {
    pub cli_url: String,
    #[serde(default)]
    pub server: Option<String>,
    pub mode: mossbridge_protocol::AccountMode,
    pub identity: ServerAccountIdentity,
    pub device_name: String,
    pub last_used_at: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerAccountFile {
    version: u32,
    #[serde(default)]
    active_cli_url: Option<String>,
    #[serde(default)]
    accounts: Vec<ServerAccountRecord>,
}

impl Default for ServerAccountFile {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            active_cli_url: None,
            accounts: Vec::new(),
        }
    }
}

pub struct ServerAccountStore {
    path: PathBuf,
    data: ServerAccountFile,
}

impl ServerAccountStore {
    pub fn load(path: PathBuf) -> Result<Self> {
        let data = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice::<ServerAccountFile>(&bytes)
                .with_context(|| format!("解析服务器账户存储 {} 失败", path.display()))?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                ServerAccountFile::default()
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("读取服务器账户存储 {} 失败", path.display()));
            }
        };
        if data.version != STORE_VERSION {
            bail!("不支持的服务器账户存储版本 {}", data.version);
        }
        Ok(Self { path, data })
    }

    pub fn accounts(&self) -> &[ServerAccountRecord] {
        &self.data.accounts
    }

    pub fn active_cli_url(&self) -> Option<&str> {
        self.data.active_cli_url.as_deref()
    }

    pub fn find(&self, cli_url: &str) -> Option<&ServerAccountRecord> {
        self.data
            .accounts
            .iter()
            .find(|account| account.cli_url == cli_url)
    }

    pub fn account_for_server(&self, server: &str) -> Option<&ServerAccountRecord> {
        let matches = |account: &&ServerAccountRecord| {
            account
                .server
                .as_deref()
                .is_some_and(|value| value == server)
        };
        self.data
            .accounts
            .iter()
            .find(|account| {
                self.data.active_cli_url.as_deref() == Some(account.cli_url.as_str())
                    && matches(account)
            })
            .or_else(|| self.data.accounts.iter().find(matches))
    }

    pub fn set_active(&mut self, cli_url: &str) -> Result<()> {
        if self.find(cli_url).is_none() {
            bail!("服务器账户不存在：{cli_url}");
        }
        self.data.active_cli_url = Some(cli_url.to_string());
        self.persist()
    }

    pub fn upsert(&mut self, mut record: ServerAccountRecord) -> Result<()> {
        record.last_used_at = unix_now()?;
        let cli_url = record.cli_url.clone();
        if let Some(existing) = self
            .data
            .accounts
            .iter_mut()
            .find(|account| account.cli_url == record.cli_url)
        {
            *existing = record;
        } else {
            self.data.accounts.push(record);
        }
        self.data.active_cli_url = Some(cli_url);
        self.persist()
    }

    pub fn update_identity(
        &mut self,
        cli_url: &str,
        identity: ServerAccountIdentity,
    ) -> Result<()> {
        let account = self
            .data
            .accounts
            .iter_mut()
            .find(|account| account.cli_url == cli_url)
            .with_context(|| format!("服务器账户不存在：{cli_url}"))?;
        account.identity = identity;
        account.last_used_at = unix_now()?;
        self.data.active_cli_url = Some(cli_url.to_string());
        self.persist()
    }

    pub fn remove(&mut self, cli_url: &str) -> Result<()> {
        self.data
            .accounts
            .retain(|account| account.cli_url != cli_url);
        if self.data.active_cli_url.as_deref() == Some(cli_url) {
            self.data.active_cli_url = self
                .data
                .accounts
                .first()
                .map(|account| account.cli_url.clone());
        }
        self.persist()
    }

    fn persist(&self) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("创建服务器账户目录 {} 失败", parent.display()))?;
        }
        let bytes = serde_json::to_vec_pretty(&self.data).context("序列化服务器账户存储失败")?;
        let temp =
            self.path
                .with_extension(format!("json.part-{}-{}", std::process::id(), unix_now()?));
        fs::write(&temp, bytes)
            .with_context(|| format!("写入临时服务器账户文件 {} 失败", temp.display()))?;
        if let Err(error) = fs::rename(&temp, &self.path) {
            let _ = fs::remove_file(&temp);
            return Err(error)
                .with_context(|| format!("替换服务器账户存储 {} 失败", self.path.display()));
        }
        Ok(())
    }
}

pub fn normalize_cli_url(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        bail!("服务器 CLI 地址不能为空");
    }
    let mut url = Url::parse(value).with_context(|| format!("服务器 CLI 地址无效：{value}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        bail!("服务器 CLI 只支持 HTTP 或 HTTPS 地址");
    }
    if !url.username().is_empty() || url.password().is_some() || url.query().is_some() {
        bail!("服务器 CLI 地址不能包含账户信息或查询参数");
    }
    if !crate::server_sync::manifest_url_allowed(&url) {
        bail!("公网账户服务必须使用 HTTPS，HTTP 仅可用于本机回环地址")
    }
    url.set_fragment(None);
    if !url.path().ends_with('/') {
        let path = format!("{}/", url.path());
        url.set_path(&path);
    }
    Ok(url.to_string())
}

/// Resolve a game address using the same origins as manifest discovery.
/// Only the public configuration is requested before the player confirms registration.
pub fn resolve_account_service(input: &str) -> Result<(String, AccountServerConfig)> {
    resolve_with(input, fetch_account_config)
}

fn resolve_with(
    input: &str,
    fetch: impl Fn(&str) -> Result<AccountServerConfig>,
) -> Result<(String, AccountServerConfig)> {
    let input = input.trim();
    if input.contains("://") {
        let url = normalize_cli_url(input)?;
        let config = fetch(&url)?;
        return Ok((url, config));
    }
    mossbridge_protocol::validate_server_address(input)?;
    let (host, port) = crate::parse_server_address(input)?;
    for candidate in crate::server_sync::manifest_candidates(&host, port, None) {
        let Some(origin) = crate::server_sync::account_origin_for_manifest(input, &candidate)
        else {
            continue;
        };
        let url = normalize_cli_url(&origin)?;
        if let Ok(config) = fetch(&url)
            && let Some(target) = config.server.as_deref()
            && let Ok((advertised, advertised_port)) = crate::parse_server_address(target)
            && advertised.eq_ignore_ascii_case(&host)
            && advertised_port == port
        {
            return Ok((url, config));
        }
    }
    bail!(
        "未找到与游戏地址匹配的账户服务。请检查服务器端口和 HTTPS 配置，或直接填写服主提供的 HTTPS 地址。"
    )
}

pub fn fetch_account_config(cli_url: &str) -> Result<AccountServerConfig> {
    let base = normalized_url(cli_url)?;
    let client = account_client(&base)?;
    let response = client
        .get(endpoint(&base, "v1/accounts/config")?)
        .send()
        .context("请求服务器账户配置失败")?;
    let config: AccountServerConfig = parse_json_response(response)?;
    if config.schema_version != mossbridge_protocol::ACCOUNT_API_SCHEMA_VERSION {
        bail!("不支持的服务器账户协议版本")
    }
    Ok(config)
}

pub fn enroll_account(
    cli_url: &str,
    access_key: Option<&str>,
    player_name: &str,
    device_name: &str,
) -> Result<EnrollAccountResponse> {
    validate_player_name(player_name)?;
    validate_device_name(device_name)?;
    let base = normalized_url(cli_url)?;
    let client = account_client(&base)?;
    let mut request =
        client
            .post(endpoint(&base, "v1/accounts/enroll")?)
            .json(&EnrollAccountRequest {
                player_name: player_name.trim().to_string(),
                device_name: device_name.trim().to_string(),
            });
    if let Some(access_key) = access_key.map(str::trim).filter(|value| !value.is_empty()) {
        request = request.bearer_auth(access_key);
    }
    let response = request.send().context("登记服务器账户失败")?;
    if response.status() == StatusCode::UNAUTHORIZED
        && access_key.is_some_and(|v| v.starts_with("mbi_"))
    {
        bail!("邀请码无效、已过期或已使用，请向服主申请新邀请码。")
    }
    let enrolled: EnrollAccountResponse = parse_json_response(response)?;
    validate_device_token(&enrolled.device_token)?;
    Ok(enrolled)
}

pub fn rebind_account(
    cli_url: &str,
    recovery_code: &str,
    device_name: &str,
) -> Result<RebindAccountResponse> {
    let code = normalize_recovery_code(recovery_code)?;
    validate_device_name(device_name)?;
    let base = normalized_url(cli_url)?;
    let client = account_client(&base)?;
    let response = client
        .post(endpoint(&base, "v1/accounts/rebind")?)
        .json(&RebindAccountRequest {
            recovery_code: code,
            device_name: device_name.trim().to_string(),
        })
        .send()
        .context("换绑服务器账户失败")?;
    let rebound: RebindAccountResponse = parse_json_response(response)?;
    validate_device_token(&rebound.device_token)?;
    Ok(rebound)
}

pub fn fetch_current_account(cli_url: &str, device_token: &str) -> Result<ServerAccountIdentity> {
    validate_device_token(device_token)?;
    let base = normalized_url(cli_url)?;
    let client = account_client(&base)?;
    let response = client
        .get(endpoint(&base, "v1/accounts/me")?)
        .bearer_auth(device_token)
        .send()
        .context("读取服务器账户失败")?;
    parse_json_response(response)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckInStatus {
    pub checked_in: bool,
    pub streak: u32,
    pub total_days: u32,
    pub next_reset_at: u64,
}

pub fn server_check_in(cli_url: &str, device_token: &str, submit: bool) -> Result<CheckInStatus> {
    validate_device_token(device_token)?;
    let url = endpoint(&normalized_url(cli_url)?, "v1/accounts/check-in")?;
    let client = http::server_client(&url, REQUEST_TIMEOUT, Policy::none())?;
    let request = if submit {
        client.post(url).header(reqwest::header::CONTENT_LENGTH, 0)
    } else {
        client.get(url)
    };
    let response = request
        .bearer_auth(device_token)
        .send()
        .context("签到服务连接失败")?;
    match response.status() {
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => bail!("请重新绑定服务器账户"),
        StatusCode::NOT_FOUND | StatusCode::METHOD_NOT_ALLOWED => bail!("此服务器暂不支持签到"),
        status if !status.is_success() => bail!("签到服务暂不可用（HTTP {}）", status.as_u16()),
        _ => {}
    }
    let status: CheckInStatus = parse_json_response(response)?;
    if status.streak > status.total_days
        || (status.checked_in && status.streak == 0)
        || (submit && !status.checked_in)
        || status.next_reset_at == 0
    {
        bail!("服务器返回的签到状态无效");
    }
    Ok(status)
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HomeFeedback {
    pub label: Option<String>,
    pub message: Option<String>,
    pub disabled: Option<bool>,
}

pub fn home_click(cli_url: &str, action: &str, token: Option<&str>) -> Result<HomeFeedback> {
    if !(1..=48).contains(&action.len())
        || !action.as_bytes()[0].is_ascii_lowercase()
        || !action
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
    {
        bail!("无效的首页按钮标识");
    }
    let url = endpoint(&normalized_url(cli_url)?, "v1/home/click")?;
    let client = http::server_client(&url, Duration::from_secs(5), Policy::none())?;
    let mut request = client.post(url).json(&serde_json::json!({"action":action}));
    if action == "check-in" {
        let token = token.context("请先绑定当前服务器账户")?;
        validate_device_token(token)?;
        request = request.bearer_auth(token);
    }
    let response = request.send().context("首页互动请求失败")?;
    match response.status() {
        StatusCode::OK => {}
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => bail!("请重新绑定服务器账户"),
        _ => bail!("服务器暂时无法处理这次点击"),
    }
    let reply: HomeFeedback =
        serde_json::from_slice(&read_limited(response, 2048)?).context("无效的首页反馈")?;
    if reply.label.as_ref().is_some_and(|s| s.chars().count() > 32)
        || reply
            .message
            .as_ref()
            .is_some_and(|s| s.chars().count() > 160)
    {
        bail!("首页反馈过长");
    }
    Ok(reply)
}

pub fn rename_account(
    cli_url: &str,
    device_token: &str,
    player_name: &str,
) -> Result<ServerAccountIdentity> {
    validate_device_token(device_token)?;
    validate_player_name(player_name)?;
    let base = normalized_url(cli_url)?;
    let client = account_client(&base)?;
    let response = client
        .patch(endpoint(&base, "v1/accounts/me")?)
        .bearer_auth(device_token)
        .json(&RenameAccountRequest {
            player_name: player_name.trim().to_string(),
        })
        .send()
        .context("修改服务器账户游戏名失败")?;
    parse_json_response(response)
}

pub fn upload_account_skin(
    cli_url: &str,
    device_token: &str,
    model: SkinModel,
    bytes: &[u8],
) -> Result<ServerAccountIdentity> {
    validate_device_token(device_token)?;
    if bytes.is_empty() || bytes.len() > MAX_SKIN_BYTES {
        bail!("皮肤文件必须小于 {} KiB", MAX_SKIN_BYTES / 1024);
    }
    let base = normalized_url(cli_url)?;
    let model = match model {
        SkinModel::Classic => "classic",
        SkinModel::Slim => "slim",
    };
    let mut url = endpoint(&base, "v1/accounts/me/skin")?;
    url.query_pairs_mut().append_pair("model", model);
    let client = account_client(&base)?;
    let response = client
        .put(url)
        .bearer_auth(device_token)
        .header("content-type", "image/png")
        .body(bytes.to_vec())
        .send()
        .context("上传服务器账户皮肤失败")?;
    parse_json_response(response)
}

pub fn delete_account_skin(cli_url: &str, device_token: &str) -> Result<ServerAccountIdentity> {
    validate_device_token(device_token)?;
    let base = normalized_url(cli_url)?;
    let client = account_client(&base)?;
    let response = client
        .delete(endpoint(&base, "v1/accounts/me/skin")?)
        .bearer_auth(device_token)
        .send()
        .context("删除服务器账户皮肤失败")?;
    parse_json_response(response)
}

pub fn verify_account_session(
    cli_url: &str,
    device_token: &str,
    player_name: Option<&str>,
) -> Result<VerifySessionResponse> {
    validate_device_token(device_token)?;
    let base = normalized_url(cli_url)?;
    let client = account_client(&base)?;
    let response = client
        .post(endpoint(&base, "v1/session/verify")?)
        .json(&VerifySessionRequest {
            device_token: device_token.to_string(),
            device_proof: None,
            player_name: player_name.map(str::to_string),
        })
        .send()
        .context("验证服务器账户会话失败")?;
    parse_json_response(response)
}

pub fn download_account_skin(cli_url: &str, skin: &AccountSkin) -> Result<Vec<u8>> {
    let base = normalized_url(cli_url)?;
    fetch_skin_bytes(&account_client(&base)?, &base, skin)
}

pub fn public_announcement(cli_url: &str) -> Result<Option<mossbridge_protocol::Announcement>> {
    let Some(text) = public_text(cli_url, "v1/announcement", "application/json", 16384)? else {
        return Ok(None);
    };
    let value: mossbridge_protocol::Announcement = serde_json::from_str(&text)?;
    value.validate()?;
    Ok(Some(value))
}

pub fn public_homepage(cli_url: &str) -> Result<Option<String>> {
    public_text(
        cli_url,
        mossbridge_protocol::HOME_PATH.trim_start_matches('/'),
        "text/html",
        mossbridge_protocol::MAX_HOME_BYTES,
    )
}

pub fn public_logo(cli_url: &str) -> Result<Option<String>> {
    public_text(cli_url, "v1/logo.svg", "image/svg+xml", 64 * 1024)
}

fn public_text(cli_url: &str, path: &str, mime_type: &str, limit: usize) -> Result<Option<String>> {
    let base = normalized_url(cli_url)?;
    let url = endpoint(&base, path)?;
    let client = http::server_client(&url, Duration::from_secs(3), Policy::none())?;
    let response = client.get(url).send()?;
    let expected_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|header| header.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case(mime_type));
    if response.status() != StatusCode::OK || !expected_type {
        return Ok(None);
    }
    let bytes = read_limited(response, limit)?;
    let page = String::from_utf8(bytes).context("服务器资源需要使用 UTF-8 编码")?;
    Ok((!page.trim().is_empty()).then_some(page))
}

pub fn public_player_skin(cli_url: &str, player_name: &str) -> Result<Option<Vec<u8>>> {
    let player_name = player_name.trim();
    validate_player_name(player_name)?;
    let base = normalized_url(cli_url)?;
    let client = http::server_client(&base, Duration::from_secs(3), Policy::none())?;
    let profile = endpoint(&base, &format!("v1/profiles/{player_name}"))?;
    let response = client.get(profile).send()?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    let identity: ServerAccountIdentity = parse_json_response(response)?;
    if !identity.player_name.eq_ignore_ascii_case(player_name) {
        bail!("玩家资料与请求的名称不符");
    }
    let Some(skin) = identity.skin else {
        return Ok(None);
    };
    let bytes = fetch_skin_bytes(&client, &base, &skin)?;
    validate_skin_bytes(&bytes)?;
    Ok(Some(bytes))
}

fn fetch_skin_bytes(client: &Client, base: &Url, skin: &AccountSkin) -> Result<Vec<u8>> {
    validate_skin_hash(&skin.hash)?;
    let url = base
        .join(&skin.url)
        .with_context(|| format!("皮肤地址无效：{}", skin.url))?;
    if url.origin() != base.origin() {
        bail!("皮肤地址指向了其他站点，已拒绝");
    }
    let response = client.get(url).send().context("下载账户皮肤失败")?;
    let response = response
        .error_for_status()
        .context("服务器拒绝了皮肤下载")?;
    let bytes = read_limited(response, MAX_SKIN_BYTES)?;
    if hex::encode(Sha256::digest(&bytes)) != skin.hash.to_ascii_lowercase() {
        bail!("下载的皮肤哈希与账户资料不一致");
    }
    Ok(bytes)
}

pub fn validate_skin_bytes(bytes: &[u8]) -> Result<(u32, u32)> {
    if bytes.len() < 24 || bytes.len() > MAX_SKIN_BYTES {
        bail!("皮肤文件大小无效");
    }
    if &bytes[..8] != b"\x89PNG\r\n\x1a\n" || &bytes[12..16] != b"IHDR" {
        bail!("皮肤必须是 PNG 图片");
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
    let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
    if width != 64 || !matches!(height, 32 | 64) {
        bail!("皮肤尺寸必须是 64x64 或 64x32");
    }
    Ok((width, height))
}

pub fn parse_skin_model(value: &str) -> Result<SkinModel> {
    validate_skin_model(value)
}

fn account_client(base: &Url) -> Result<Client> {
    let redirects = Policy::custom(|attempt| {
        if attempt.previous().len() >= 3 {
            return attempt.error("too many account API redirects");
        }
        let Some(previous) = attempt.previous().last() else {
            return attempt.error("account redirect chain is empty");
        };
        let current = attempt.url();
        if previous.origin() != current.origin() {
            return attempt.error("cross-origin account redirect blocked");
        }
        if previous.scheme() == "https" && current.scheme() != "https" {
            return attempt.error("HTTPS account downgrade blocked");
        }
        attempt.follow()
    });
    http::server_client(base, REQUEST_TIMEOUT, redirects)
}

fn normalized_url(value: &str) -> Result<Url> {
    Url::parse(&normalize_cli_url(value)?).context("解析服务器 CLI 地址失败")
}

fn endpoint(base: &Url, path: &str) -> Result<Url> {
    let url = base
        .join(path)
        .with_context(|| format!("构造服务器 CLI 地址失败：{path}"))?;
    if url.origin() != base.origin() {
        bail!("服务器 CLI 地址不能指向其他站点");
    }
    Ok(url)
}

fn parse_json_response<T>(response: Response) -> Result<T>
where
    T: serde::de::DeserializeOwned,
{
    let status = response.status();
    let bytes = read_limited(response, MAX_JSON_BYTES)?;
    if !status.is_success() {
        return Err(api_error(status, &bytes));
    }
    serde_json::from_slice(&bytes).context("解析服务器账户响应失败")
}

fn api_error(status: StatusCode, bytes: &[u8]) -> anyhow::Error {
    #[derive(Deserialize)]
    struct ErrorBody {
        error: Option<String>,
    }
    let message = serde_json::from_slice::<ErrorBody>(bytes)
        .ok()
        .and_then(|body| body.error)
        .filter(|message| !message.trim().is_empty())
        .unwrap_or_else(|| format!("HTTP {status}"));
    anyhow::anyhow!("服务器 CLI 返回错误：{message}")
}

fn read_limited(response: Response, limit: usize) -> Result<Vec<u8>> {
    use std::io::Read;
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        bail!("服务器响应超过大小限制");
    }
    let mut bytes = Vec::new();
    response
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .context("读取服务器响应失败")?;
    if bytes.len() > limit {
        bail!("服务器响应超过大小限制");
    }
    Ok(bytes)
}

pub fn server_account_token_key(cli_url: &str) -> Result<String> {
    let normalized = normalize_cli_url(cli_url)?;
    let digest = Sha256::digest(normalized.as_bytes());
    Ok(format!(
        "server-account-token-{}",
        &hex::encode(digest)[..32]
    ))
}

pub fn save_server_account_token(cli_url: &str, token: &str) -> Result<()> {
    validate_device_token(token)?;
    save_secret(&server_account_token_key(cli_url)?, token)
}

pub fn load_server_account_token(cli_url: &str) -> Result<Option<String>> {
    load_secret(&server_account_token_key(cli_url)?)
}

pub fn clear_server_account_token(cli_url: &str) -> Result<()> {
    clear_secret(&server_account_token_key(cli_url)?)
}

pub fn save_server_cli_access_key(cli_url: &str, access_key: &str) -> Result<()> {
    let value = access_key.trim();
    if value.is_empty() {
        return clear_server_cli_access_key(cli_url);
    }
    if value.len() > 512 || value.bytes().any(|byte| !byte.is_ascii_graphic()) {
        bail!("CLI 访问密钥格式无效");
    }
    save_secret(&server_cli_access_key_key(cli_url)?, value)
}

pub fn load_server_cli_access_key(cli_url: &str) -> Result<Option<String>> {
    load_secret(&server_cli_access_key_key(cli_url)?)
}

pub fn clear_server_cli_access_key(cli_url: &str) -> Result<()> {
    clear_secret(&server_cli_access_key_key(cli_url)?)
}

fn server_cli_access_key_key(cli_url: &str) -> Result<String> {
    let normalized = normalize_cli_url(cli_url)?;
    let digest = Sha256::digest(normalized.as_bytes());
    Ok(format!("server-cli-access-{}", &hex::encode(digest)[..32]))
}

#[cfg(windows)]
fn save_secret(label: &str, value: &str) -> Result<()> {
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, label).context("打开 Windows 凭据管理器失败")?;
    entry
        .set_secret(value.as_bytes())
        .context("保存服务器账户凭据失败")
}

#[cfg(not(windows))]
fn save_secret(_label: &str, _value: &str) -> Result<()> {
    bail!("当前平台尚未实现服务器账户凭据安全存储")
}

#[cfg(windows)]
fn load_secret(label: &str) -> Result<Option<String>> {
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, label).context("打开 Windows 凭据管理器失败")?;
    match entry.get_secret() {
        Ok(secret) => Ok(Some(
            String::from_utf8(secret).context("已保存的服务器账户凭据不是 UTF-8")?,
        )),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(error) => Err(error).context("读取服务器账户凭据失败"),
    }
}

#[cfg(not(windows))]
fn load_secret(_label: &str) -> Result<Option<String>> {
    Ok(None)
}

#[cfg(windows)]
fn clear_secret(label: &str) -> Result<()> {
    let entry =
        keyring::Entry::new(KEYRING_SERVICE, label).context("打开 Windows 凭据管理器失败")?;
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(error) => Err(error).context("删除服务器账户凭据失败"),
    }
}

#[cfg(not(windows))]
fn clear_secret(_label: &str) -> Result<()> {
    Ok(())
}

pub fn unique_account_names<'a>(
    accounts: impl IntoIterator<Item = &'a ServerAccountRecord>,
) -> Result<()> {
    let mut seen = HashSet::new();
    for account in accounts {
        let normalized = account.identity.player_name.to_ascii_lowercase();
        if !seen.insert(normalized) {
            bail!("本地服务器账户存在重复游戏名");
        }
    }
    Ok(())
}

fn unix_now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("系统时间早于 Unix 纪元")?
        .as_secs())
}

#[cfg(test)]
mod tests {
    use super::{ServerAccountStore, normalize_cli_url, validate_skin_bytes};
    use mossbridge_protocol::{AccountMode, ServerAccountIdentity};
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn public_logo_is_anonymous_bounded_and_never_follows_redirects() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;

        let mime = "image/svg+xml; charset=utf-8";
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'/>";
        let fetch = |status: u16, content_type: &str, body: &[u8]| {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/workshop/", listener.local_addr().unwrap());
            let response = format!(
                "HTTP/1.1 {status} Test\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nLocation: /other\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let body = body.to_vec();
            let server = std::thread::spawn(move || {
                let (mut stream, _) = listener.accept().unwrap();
                let mut lines = BufReader::new(&stream).lines().map_while(Result::ok);
                assert_eq!(lines.next().unwrap(), "GET /workshop/v1/logo.svg HTTP/1.1");
                for header in lines.take_while(|s| !s.is_empty()) {
                    assert!(!header.to_ascii_lowercase().starts_with("authorization:"));
                }
                stream.write_all(response.as_bytes()).unwrap();
                // The client may close early for an oversized response.
                let _ = stream.write_all(&body);
            });
            let result = super::public_logo(&url);
            server.join().unwrap();
            result
        };
        assert_eq!(fetch(200, mime, svg).unwrap().unwrap().as_bytes(), svg);
        assert!(fetch(302, mime, svg).unwrap().is_none());
        assert!(fetch(404, mime, svg).unwrap().is_none());
        assert!(fetch(200, "text/html", svg).unwrap().is_none());
        assert!(fetch(200, mime, &[0xff]).is_err());
        assert!(fetch(200, mime, &vec![b'x'; 65537]).is_err());
    }

    #[test]
    fn check_in_reads_without_posting_and_validates_confirmation() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for (method, checked) in [("GET", false), ("POST", true), ("POST", false)] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                assert!(first.starts_with(&format!("{method} /v1/accounts/check-in ")));
                let headers: Vec<_> = reader
                    .lines()
                    .map_while(Result::ok)
                    .take_while(|s| !s.is_empty())
                    .collect();
                assert!(headers.iter().any(|s| {
                    s.eq_ignore_ascii_case(&format!("authorization: Bearer {}", "a".repeat(64)))
                }));
                if method == "POST" {
                    assert!(
                        headers
                            .iter()
                            .any(|s| s.eq_ignore_ascii_case("content-length: 0"))
                    );
                }
                let body = serde_json::json!({"checkedIn":checked,"streak":1,"totalDays":2,"nextResetAt":1800000000}).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let token = "a".repeat(64);
        assert!(
            !super::server_check_in(&url, &token, false)
                .unwrap()
                .checked_in
        );
        assert!(
            super::server_check_in(&url, &token, true)
                .unwrap()
                .checked_in
        );
        assert!(super::server_check_in(&url, &token, true).is_err());
        server.join().unwrap();
    }

    #[test]
    fn home_click_sends_only_the_action_and_scopes_auth_to_check_in() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            for action in ["rank-2", "check-in"] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(&stream);
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                assert!(first.starts_with("POST /v1/home/click "));
                let headers: Vec<_> = reader
                    .by_ref()
                    .lines()
                    .map_while(Result::ok)
                    .take_while(|s| !s.is_empty())
                    .map(|s| s.to_ascii_lowercase())
                    .collect();
                assert_eq!(
                    headers
                        .iter()
                        .any(|h| h.starts_with("authorization: bearer ")),
                    action == "check-in"
                );
                let len: usize = headers
                    .iter()
                    .find_map(|s| s.strip_prefix("content-length: "))
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    serde_json::json!({"action":action})
                );
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
                )
                .unwrap();
            }
        });
        let token = "a".repeat(64);
        for action in ["rank-2", "check-in"] {
            super::home_click(&url, action, Some(&token)).unwrap();
        }
        server.join().unwrap();
    }

    fn temporary_path(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mossbridge-server-account-{label}-{}-{unique}.json",
            std::process::id()
        ))
    }

    fn record(cli_url: &str, server: &str, name: &str) -> super::ServerAccountRecord {
        super::ServerAccountRecord {
            cli_url: cli_url.to_string(),
            server: Some(server.to_string()),
            mode: AccountMode::Mixed,
            identity: ServerAccountIdentity {
                account_id: "account".to_string(),
                player_name: name.to_string(),
                player_uuid: "player".to_string(),
                skin: None,
                created_at: 1,
                updated_at: 1,
            },
            device_name: "desktop".to_string(),
            last_used_at: 1,
        }
    }

    #[test]
    fn normalizes_cli_urls_and_rejects_credentials() {
        assert_eq!(
            normalize_cli_url("http://127.0.0.1:35384").unwrap(),
            "http://127.0.0.1:35384/"
        );
        assert_eq!(
            normalize_cli_url("https://example.com/mossbridge").unwrap(),
            "https://example.com/mossbridge/"
        );
        assert!(normalize_cli_url("http://example.com").is_err());
        assert!(normalize_cli_url("ftp://example.com").is_err());
        assert!(normalize_cli_url("http://user:pass@example.com").is_err());
    }

    #[test]
    fn game_address_only_accepts_matching_service_and_default_port() {
        let config = |server: &str| mossbridge_protocol::AccountServerConfig {
            schema_version: 1,
            mode: AccountMode::Managed,
            server: Some(server.into()),
            enrollment_requires_key: true,
            skin_max_bytes: 1024,
        };
        let (url, _) = super::resolve_with("play.example.org", |url| {
            assert!(url.starts_with("https://"));
            Ok(config(if url.contains(":25566/") {
                "other.example.org"
            } else {
                "play.example.org:25565"
            }))
        })
        .unwrap();
        assert_eq!(url, "https://play.example.org/");
        assert!(
            super::resolve_with("play.example.org:35383", |_| Ok(config("play.example.org")))
                .is_err()
        );
        let (url, _) = super::resolve_with("[::1]:35383", |url| {
            if url != "http://[::1]:35384/" {
                anyhow::bail!("not configured")
            }
            Ok(config("[::1]:35383"))
        })
        .unwrap();
        assert_eq!(url, "http://[::1]:35384/");
    }

    #[test]
    fn persists_and_finds_accounts_by_server() {
        let path = temporary_path("persist");
        let mut store = ServerAccountStore::load(path.clone()).unwrap();
        store
            .upsert(record(
                "http://127.0.0.1:1/",
                "play.example.com:25565",
                "Player",
            ))
            .unwrap();

        let reloaded = ServerAccountStore::load(path.clone()).unwrap();
        assert_eq!(
            reloaded
                .account_for_server("play.example.com:25565")
                .unwrap()
                .identity
                .player_name,
            "Player"
        );
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn validates_png_dimensions() {
        let mut png = Vec::new();
        png.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        png.extend_from_slice(&[0, 0, 0, 13]);
        png.extend_from_slice(b"IHDR");
        png.extend_from_slice(&64_u32.to_be_bytes());
        png.extend_from_slice(&64_u32.to_be_bytes());
        assert_eq!(validate_skin_bytes(&png).unwrap(), (64, 64));
        png[20..24].copy_from_slice(&128_u32.to_be_bytes());
        assert!(validate_skin_bytes(&png).is_err());
    }
}
