use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashSet;
use url::Url;

pub mod server_status;
pub mod v2;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Announcement {
    pub text: String,
    pub updated_at: u64,
}

impl Announcement {
    pub fn validate(&self) -> Result<()> {
        if self.text.trim().is_empty()
            || self.text.chars().count() > 1200
            || self
                .text
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
        {
            bail!("公告应包含 1 至 1200 个可显示字符");
        }
        Ok(())
    }
}

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
pub const PACK_CATALOG_SCHEMA_VERSION: u32 = 1;
pub const MAX_MANIFEST_FILES: usize = 20_000;
pub const MAX_PACK_CATALOG_ENTRIES: usize = 64;
pub const MAX_PATH_BYTES: usize = 1024;
pub const MAX_PATH_SEGMENTS: usize = 64;
pub const MAX_URL_BYTES: usize = 8 * 1024;
pub const MAX_CLIENT_FILE_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const MAX_CLIENT_TOTAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
pub const MAX_PACK_BYTES: u64 = 8 * 1024 * 1024 * 1024;
pub const PACK_METADATA_SCHEMA_VERSION: u32 = 1;
pub const PACK_METADATA_PATH: &str = ".mossbridge/server.json";
pub const MAX_PACK_METADATA_BYTES: u64 = 64 * 1024;
pub const ACCOUNT_API_SCHEMA_VERSION: u32 = 1;
pub const RECOVERY_CODE_LENGTH: usize = 6;
pub const MAX_SKIN_BYTES: u64 = 256 * 1024;
pub const HOME_PATH: &str = "/v1/home";
pub const MAX_HOME_BYTES: usize = 1024 * 1024;
pub const RECOVERY_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
pub const DEVICE_PROOF_HEX_LENGTH: usize = 32;
const DEVICE_PROOF_DOMAIN: &[u8] = b"mossbridge-device-proof-v1\0";

fn default_auto_join() -> bool {
    true
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LoaderKind {
    Vanilla,
    Fabric,
    Quilt,
    Forge,
    #[serde(alias = "neoforge")]
    NeoForge,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct LoaderRef {
    pub kind: LoaderKind,
    pub version: String,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ManifestSide {
    #[default]
    Client,
    Server,
    Both,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerFile {
    pub path: String,
    pub sha256: String,
    pub size: u64,
    pub url: String,
    #[serde(default)]
    pub side: ManifestSide,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerManifest {
    pub schema_version: u32,
    pub name: String,
    pub pack_version: String,
    pub revision: String,
    #[serde(default)]
    pub minecraft: Option<String>,
    #[serde(default)]
    pub loader: Option<LoaderRef>,
    #[serde(default)]
    pub server: Option<String>,
    #[serde(default)]
    pub auto_join: Option<bool>,
    #[serde(default)]
    pub generated_at: Option<String>,
    #[serde(default)]
    pub file_count: Option<usize>,
    #[serde(default)]
    pub total_bytes: Option<u64>,
    #[serde(default)]
    pub files: Vec<ServerFile>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackCatalog {
    pub schema_version: u32,
    #[serde(default)]
    pub server: Option<String>,
    pub packs: Vec<PackCatalogEntry>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackCatalogEntry {
    pub id: String,
    pub name: String,
    pub file_name: String,
    pub size: u64,
    pub sha256: String,
    pub download_url: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PackServerMetadata {
    pub schema_version: u32,
    pub server: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default = "default_auto_join")]
    pub auto_join: bool,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum AccountMode {
    #[default]
    Offline,
    Managed,
    Mixed,
}

impl AccountMode {
    pub fn allows_offline_players(self) -> bool {
        matches!(self, Self::Offline | Self::Mixed)
    }

    pub fn requires_managed_account(self) -> bool {
        self == Self::Managed
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum SkinModel {
    #[default]
    Classic,
    Slim,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSkin {
    pub hash: String,
    pub model: SkinModel,
    pub url: String,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerAccountIdentity {
    pub account_id: String,
    pub player_name: String,
    pub player_uuid: String,
    #[serde(default)]
    pub skin: Option<AccountSkin>,
    pub created_at: u64,
    pub updated_at: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountServerConfig {
    pub schema_version: u32,
    pub mode: AccountMode,
    #[serde(default)]
    pub server: Option<String>,
    pub enrollment_requires_key: bool,
    pub skin_max_bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollAccountRequest {
    pub player_name: String,
    pub device_name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollAccountResponse {
    pub account: ServerAccountIdentity,
    pub recovery_code: String,
    pub device_token: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RebindAccountRequest {
    pub recovery_code: String,
    pub device_name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RebindAccountResponse {
    pub account: ServerAccountIdentity,
    pub device_token: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RenameAccountRequest {
    pub player_name: String,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifySessionRequest {
    #[serde(default)]
    pub device_token: String,
    #[serde(default)]
    pub device_proof: Option<String>,
    #[serde(default)]
    pub player_name: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VerifySessionResponse {
    pub allowed: bool,
    pub mode: AccountMode,
    #[serde(default)]
    pub account: Option<ServerAccountIdentity>,
    #[serde(default)]
    pub reason: Option<String>,
}

pub fn validate_player_name(value: &str) -> Result<()> {
    let value = value.trim();
    if !(3..=16).contains(&value.len())
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
    {
        bail!("player name must be 3-16 ASCII letters, digits, or underscores");
    }
    Ok(())
}

pub fn validate_device_name(value: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > 80 {
        bail!("device name must be 1-80 characters");
    }
    if value.chars().any(char::is_control) {
        bail!("device name contains control characters");
    }
    Ok(())
}

pub fn normalize_recovery_code(value: &str) -> Result<String> {
    let normalized = value
        .chars()
        .filter(|character| !character.is_whitespace() && *character != '-')
        .collect::<String>()
        .to_ascii_uppercase();
    if normalized.len() != RECOVERY_CODE_LENGTH
        || !normalized.bytes().all(|byte| byte.is_ascii_alphanumeric())
    {
        bail!("recovery code must contain {RECOVERY_CODE_LENGTH} letters or digits");
    }
    Ok(normalized)
}

pub fn validate_device_token(value: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("device token must be a 64-character hexadecimal value");
    }
    Ok(())
}

pub fn device_proof_from_token(value: &str) -> Result<String> {
    validate_device_token(value)?;
    let mut hasher = Sha256::new();
    hasher.update(DEVICE_PROOF_DOMAIN);
    hasher.update(value.trim().to_ascii_lowercase().as_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0_u8; 16];
    bytes.copy_from_slice(&digest[..16]);
    bytes[6] = (bytes[6] & 0x0f) | 0x80;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = hex::encode(bytes);
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    ))
}

pub fn normalize_device_proof(value: &str) -> Result<String> {
    let normalized = value
        .chars()
        .filter(|character| *character != '-')
        .collect::<String>()
        .to_ascii_lowercase();
    if normalized.len() != DEVICE_PROOF_HEX_LENGTH
        || !normalized.bytes().all(|byte| byte.is_ascii_hexdigit())
        || normalized.as_bytes()[12] != b'8'
        || !matches!(normalized.as_bytes()[16], b'8' | b'9' | b'a' | b'b')
    {
        bail!("device proof must be a version-8 UUID");
    }
    Ok(normalized)
}

pub fn validate_skin_hash(value: &str) -> Result<()> {
    if value.len() != 64 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("skin hash must be a 64-character hexadecimal value");
    }
    Ok(())
}

pub fn validate_skin_model(value: &str) -> Result<SkinModel> {
    match value.trim().to_ascii_lowercase().as_str() {
        "" | "classic" => Ok(SkinModel::Classic),
        "slim" => Ok(SkinModel::Slim),
        _ => bail!("unsupported skin model {value:?}"),
    }
}

pub fn validate_pack_server_metadata(metadata: &PackServerMetadata) -> Result<()> {
    if metadata.schema_version != PACK_METADATA_SCHEMA_VERSION {
        bail!(
            "unsupported pack server metadata schema version {}",
            metadata.schema_version
        );
    }
    validate_server_address(&metadata.server)?;
    if let Some(name) = &metadata.name {
        if name.trim().is_empty() {
            bail!("pack server name is empty");
        }
        if name.len() > 200 {
            bail!("pack server name is too long");
        }
        if name
            .chars()
            .any(|character| character.is_control() || character == '\u{7f}')
        {
            bail!("pack server name contains control characters");
        }
    }
    Ok(())
}

pub fn validate_server_address(value: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty() || value.chars().any(char::is_control) {
        bail!("server address is empty or contains control characters");
    }
    if value.len() > 255 {
        bail!("server address is too long");
    }
    if value.chars().any(char::is_whitespace) || value.contains('@') {
        bail!("invalid server address: {value}");
    }
    let url = Url::parse(&format!("tcp://{value}"))
        .with_context(|| format!("invalid server address: {value}"))?;
    if url.host_str().is_none()
        || url.query().is_some()
        || url.fragment().is_some()
        || !matches!(url.path(), "" | "/")
    {
        bail!("invalid server address: {value}");
    }
    if url.port() == Some(0) {
        bail!("server port must not be 0");
    }
    Ok(())
}

pub fn validate_manifest(manifest: &ServerManifest, manifest_url: &str) -> Result<()> {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        bail!(
            "unsupported manifest schema version {}",
            manifest.schema_version
        );
    }
    if manifest.name.trim().is_empty() {
        bail!("manifest name is empty");
    }
    if manifest.name.len() > 200 {
        bail!("manifest name is too long");
    }
    if manifest.pack_version.trim().is_empty() {
        bail!("manifest packVersion is empty");
    }
    if manifest.pack_version.len() > 128 {
        bail!("manifest packVersion is too long");
    }
    if manifest
        .file_count
        .is_some_and(|count| count != manifest.files.len())
    {
        bail!("manifest fileCount does not match files");
    }
    if manifest.revision.len() != 64
        || !manifest
            .revision
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        bail!("manifest revision is not a SHA-256 digest");
    }

    let total_bytes = validate_file_entries(&manifest.files)?;
    if manifest
        .total_bytes
        .is_some_and(|declared| declared != total_bytes)
    {
        bail!("manifest totalBytes does not match files");
    }

    for file in &manifest.files {
        validate_download_url(manifest_url, &file.url, &file.path)?;
    }
    Ok(())
}

pub fn validate_pack_catalog(catalog: &PackCatalog, catalog_url: &str) -> Result<()> {
    if catalog.schema_version != PACK_CATALOG_SCHEMA_VERSION {
        bail!(
            "unsupported pack catalog schema version {}",
            catalog.schema_version
        );
    }
    if catalog.packs.len() > MAX_PACK_CATALOG_ENTRIES {
        bail!(
            "pack catalog contains too many entries: {} (max {MAX_PACK_CATALOG_ENTRIES})",
            catalog.packs.len()
        );
    }
    if let Some(server) = &catalog.server {
        if server.trim().is_empty() || server.len() > 255 {
            bail!("pack catalog server address is invalid");
        }
        if server.chars().any(char::is_control) {
            bail!("pack catalog server address contains control characters");
        }
    }

    let base = Url::parse(catalog_url).context("invalid pack catalog URL")?;
    validate_http_url(&base, "pack catalog")?;

    let mut ids = HashSet::with_capacity(catalog.packs.len());
    let mut file_names = HashSet::with_capacity(catalog.packs.len());
    for pack in &catalog.packs {
        if pack.id.len() < 16
            || pack.id.len() > 64
            || !pack.id.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            bail!("invalid pack catalog id {:?}", pack.id);
        }
        if !ids.insert(pack.id.to_ascii_lowercase()) {
            bail!("duplicate pack catalog id {:?}", pack.id);
        }

        if pack.name.trim().is_empty() || pack.name.len() > 200 {
            bail!("invalid pack name for {:?}", pack.id);
        }
        if pack.name.chars().any(|character| character.is_control()) {
            bail!("pack name contains control characters for {:?}", pack.id);
        }

        validate_relative_path(&pack.file_name, "pack fileName", false)
            .with_context(|| format!("invalid fileName for {:?}", pack.id))?;
        if pack.file_name.len() > 255 || !pack.file_name.to_ascii_lowercase().ends_with(".mrpack") {
            bail!("pack fileName must end with .mrpack: {:?}", pack.file_name);
        }
        if !file_names.insert(pack.file_name.to_ascii_lowercase()) {
            bail!("duplicate pack fileName {:?}", pack.file_name);
        }

        if pack.size == 0 || pack.size > MAX_PACK_BYTES {
            bail!("invalid pack size for {:?}", pack.id);
        }
        if pack.sha256.len() != 64 || !pack.sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("invalid SHA-256 for pack {:?}", pack.id);
        }

        validate_same_origin_url(&base, &pack.download_url, &pack.id)?;
    }

    Ok(())
}

pub fn validate_file_entries(files: &[ServerFile]) -> Result<u64> {
    validate_file_records(
        files
            .iter()
            .map(|file| (file.path.as_str(), file.sha256.as_str(), file.size)),
    )
}

fn validate_file_records<'a>(
    files: impl ExactSizeIterator<Item = (&'a str, &'a str, u64)>,
) -> Result<u64> {
    if files.len() > MAX_MANIFEST_FILES {
        bail!("manifest contains too many files");
    }

    let mut normalized_paths = Vec::with_capacity(files.len());
    let mut seen_paths = HashSet::with_capacity(files.len());
    let mut total_bytes = 0_u64;
    for (path, sha256, size) in files {
        validate_relative_path(path, "update file path", false)?;
        if path.len() > MAX_PATH_BYTES {
            bail!("update path exceeds {MAX_PATH_BYTES} bytes: {path}");
        }
        if path.split('/').count() > MAX_PATH_SEGMENTS {
            bail!("update path exceeds {MAX_PATH_SEGMENTS} segments: {path}");
        }
        let normalized = path.to_lowercase();
        if !seen_paths.insert(normalized.clone()) {
            bail!("duplicate update path: {path}");
        }
        if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            bail!("invalid SHA-256 for {path}");
        }
        if size > MAX_CLIENT_FILE_BYTES {
            bail!("update file exceeds {MAX_CLIENT_FILE_BYTES} bytes: {path}");
        }
        total_bytes = total_bytes
            .checked_add(size)
            .context("manifest total size overflow")?;
        if total_bytes > MAX_CLIENT_TOTAL_BYTES {
            bail!("manifest total size exceeds {MAX_CLIENT_TOTAL_BYTES} bytes");
        }
        normalized_paths.push(normalized);
    }

    let files = normalized_paths
        .iter()
        .map(String::as_str)
        .collect::<HashSet<_>>();
    for path in &normalized_paths {
        for (index, _) in path.match_indices('/') {
            if files.contains(&path[..index]) {
                bail!("update path is both a file and a directory: {path}");
            }
        }
    }
    Ok(total_bytes)
}

pub fn validate_download_url(manifest_url: &str, raw_url: &str, path: &str) -> Result<()> {
    validate_url_text(raw_url, path)?;
    let base = Url::parse(manifest_url).context("invalid manifest URL")?;
    let url = base
        .join(raw_url)
        .with_context(|| format!("invalid download URL for {path}"))?;
    validate_http_url(&url, path)
}

pub fn validate_external_download_url(raw_url: &str, path: &str) -> Result<()> {
    validate_url_text(raw_url, path)?;
    let url = Url::parse(raw_url).with_context(|| format!("invalid download URL for {path}"))?;
    validate_http_url(&url, path)
}

fn validate_url_text(raw_url: &str, path: &str) -> Result<()> {
    if raw_url.is_empty() || raw_url.trim() != raw_url {
        bail!("invalid download URL for {path}");
    }
    if raw_url.len() > MAX_URL_BYTES {
        bail!("download URL is too long for {path}");
    }
    if raw_url
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        bail!("download URL contains whitespace or control characters for {path}");
    }
    Ok(())
}

fn validate_http_url(url: &Url, path: &str) -> Result<()> {
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        bail!("unsupported download URL scheme for {path}");
    }
    let authority_has_credentials = url
        .as_str()
        .split('/')
        .nth(2)
        .is_some_and(|authority| authority.contains('@'));
    if !url.username().is_empty() || authority_has_credentials {
        bail!("download URL for {path} must not contain credentials");
    }
    Ok(())
}

fn validate_same_origin_url(base: &Url, raw_url: &str, pack_id: &str) -> Result<()> {
    validate_url_text(raw_url, pack_id)?;
    let url = base
        .join(raw_url)
        .with_context(|| format!("invalid download URL for pack {pack_id}"))?;
    validate_http_url(&url, pack_id)?;
    if url.scheme() != base.scheme()
        || url.host_str() != base.host_str()
        || url.port_or_known_default() != base.port_or_known_default()
    {
        bail!("pack download URL must use the catalog origin for {pack_id}");
    }
    Ok(())
}

pub fn compute_revision(
    name: &str,
    pack_version: &str,
    minecraft: &str,
    loader: Option<&LoaderRef>,
    server: &str,
    auto_join: Option<bool>,
    files: &[ServerFile],
) -> Result<String> {
    let revision_input = serde_json::json!({
        "name": name,
        "packVersion": pack_version,
        "minecraft": minecraft,
        "loader": loader,
        "server": server,
        "autoJoin": auto_join,
        "files": files,
    });
    let bytes = serde_json::to_vec(&revision_input).context("serialize manifest revision")?;
    Ok(hex::encode(Sha256::digest(bytes)))
}

pub fn validate_relative_path(
    value: &str,
    label: &str,
    allow_directory_suffix: bool,
) -> Result<()> {
    if value.ends_with('/') && !allow_directory_suffix {
        bail!("{label}不能以斜杠结尾：{value}");
    }
    let path = value.trim_end_matches('/');
    if path.is_empty() {
        bail!("{label}为空");
    }
    if path.starts_with('/') || path.contains('\\') {
        bail!("{label}必须是相对路径：{value}");
    }
    if path.chars().any(char::is_control) {
        bail!("{label}包含控制字符：{value}");
    }

    for segment in path.split('/') {
        if segment.is_empty() || matches!(segment, "." | "..") {
            bail!("{label}包含非法路径段：{value}");
        }
        if segment.ends_with(' ')
            || segment.ends_with('.')
            || segment.contains(':')
            || segment
                .chars()
                .any(|character| matches!(character, '<' | '>' | '"' | '|' | '?' | '*'))
        {
            bail!("{label}包含 Windows 不兼容路径段：{value}");
        }

        let stem = segment
            .split('.')
            .next()
            .unwrap_or(segment)
            .trim_end_matches([' ', '.'])
            .to_ascii_uppercase();
        let reserved = matches!(
            stem.as_str(),
            "CON"
                | "PRN"
                | "AUX"
                | "NUL"
                | "CLOCK$"
                | "CONIN$"
                | "CONOUT$"
                | "COM¹"
                | "COM²"
                | "COM³"
                | "LPT¹"
                | "LPT²"
                | "LPT³"
        ) || is_reserved_numbered_device(&stem, "COM")
            || is_reserved_numbered_device(&stem, "LPT");
        if reserved {
            bail!("{label}包含 Windows 保留设备名：{value}");
        }
    }
    Ok(())
}

fn is_reserved_numbered_device(stem: &str, prefix: &str) -> bool {
    stem.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == 1 && suffix.as_bytes()[0].is_ascii_digit() && suffix != "0"
    })
}
