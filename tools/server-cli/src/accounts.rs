use anyhow::{Context, Result, anyhow, bail};
use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
};
use mossbridge_protocol::{
    ACCOUNT_API_SCHEMA_VERSION, AccountMode, AccountServerConfig, AccountSkin,
    EnrollAccountRequest, EnrollAccountResponse, MAX_SKIN_BYTES, RECOVERY_CODE_ALPHABET,
    RECOVERY_CODE_LENGTH, RebindAccountRequest, RebindAccountResponse, ServerAccountIdentity,
    SkinModel, VerifySessionRequest, VerifySessionResponse, device_proof_from_token,
    normalize_device_proof, normalize_recovery_code, validate_device_name, validate_device_token,
    validate_player_name, validate_skin_hash,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const STORE_VERSION: u32 = 2;
const DEVICE_PROOF_HASH_DOMAIN: &[u8] = b"mossbridge-device-proof-store-v1\0";
const ACCOUNTS_FILE: &str = "accounts.json";
const SKINS_DIR: &str = "skins";
const REBIND_WINDOW: Duration = Duration::from_secs(15 * 60);
const REBIND_MAX_PER_IP: u32 = 5;
const REBIND_GLOBAL_MAX: u32 = 100;
const MAX_TRACKED_IPS: usize = 4096;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountRecord {
    #[serde(default)]
    disabled: bool,
    account_id: String,
    player_name: String,
    player_uuid: String,
    recovery_hash: String,
    device_token_hash: String,
    #[serde(default)]
    device_proof_hash: String,
    device_name: String,
    #[serde(default)]
    skin: Option<AccountSkin>,
    created_at: u64,
    updated_at: u64,
}

impl AccountRecord {
    fn identity(&self) -> ServerAccountIdentity {
        let skin = self.skin.as_ref().map(|skin| AccountSkin {
            hash: skin.hash.clone(),
            model: skin.model,
            url: skin_url(&skin.hash),
            updated_at: skin.updated_at,
        });
        ServerAccountIdentity {
            account_id: self.account_id.clone(),
            player_name: self.player_name.clone(),
            player_uuid: self.player_uuid.clone(),
            skin,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct AccountsFile {
    #[serde(default)]
    invites: Vec<Invite>,
    schema_version: u32,
    #[serde(default)]
    accounts: Vec<AccountRecord>,
}

impl Default for AccountsFile {
    fn default() -> Self {
        Self {
            schema_version: STORE_VERSION,
            accounts: Vec::new(),
            invites: Vec::new(),
        }
    }
}

#[derive(Debug)]
pub enum AccountError {
    BadRequest(String),
    Unauthorized,
    Conflict(String),
    PayloadTooLarge,
    RateLimited { retry_after_seconds: u64 },
    Internal(anyhow::Error),
}

impl AccountError {
    pub fn internal(error: impl Into<anyhow::Error>) -> Self {
        Self::Internal(error.into())
    }
}

pub struct Accounts {
    dir: PathBuf,
    skins_dir: PathBuf,
    mode: AccountMode,
    server: Option<String>,
    enrollment_requires_key: bool,

    rebind_limiter: Mutex<RebindLimiter>,
}

impl Accounts {
    pub fn open(
        accounts_dir: &Path,
        publish_root: Option<&Path>,
        mode: AccountMode,
        server: Option<String>,
        enrollment_requires_key: bool,
    ) -> Result<Self> {
        if mode == AccountMode::Managed && !enrollment_requires_key {
            bail!("managed account mode requires authenticated enrollment");
        }
        fs::create_dir_all(accounts_dir)
            .with_context(|| format!("create accounts directory {}", accounts_dir.display()))?;
        let dir = fs::canonicalize(accounts_dir)
            .with_context(|| format!("resolve accounts directory {}", accounts_dir.display()))?;
        if let Some(publish_root) = publish_root {
            let publish_root = fs::canonicalize(publish_root)
                .with_context(|| format!("resolve publish directory {}", publish_root.display()))?;
            if dir.starts_with(&publish_root) {
                bail!(
                    "accounts directory must be outside the publish directory to keep account data private"
                );
            }
        }

        let skins_dir = dir.join(SKINS_DIR);
        fs::create_dir_all(&skins_dir)
            .with_context(|| format!("create skin directory {}", skins_dir.display()))?;
        let skins_dir = fs::canonicalize(&skins_dir)
            .with_context(|| format!("resolve skin directory {}", skins_dir.display()))?;
        if !skins_dir.starts_with(&dir) {
            bail!("skin directory must be inside the accounts directory");
        }

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))
                .context("restrict accounts directory permissions")?;
            fs::set_permissions(&skins_dir, fs::Permissions::from_mode(0o700))
                .context("restrict skin directory permissions")?;
        }

        let _guard = writer(&dir)?;
        let accounts_path = dir.join(ACCOUNTS_FILE);
        if let Ok(metadata) = fs::symlink_metadata(&accounts_path)
            && metadata.file_type().is_symlink()
        {
            bail!("accounts file must not be a symbolic link");
        }
        let file = match fs::read(&accounts_path) {
            Ok(bytes) => {
                let file: AccountsFile = serde_json::from_slice(&bytes)
                    .with_context(|| format!("parse accounts file {}", accounts_path.display()))?;
                validate_accounts_file(&file)?;
                file
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => AccountsFile::default(),
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("read accounts file {}", accounts_path.display()));
            }
        };

        let accounts = Self {
            dir,
            skins_dir,
            mode,
            server,
            enrollment_requires_key,

            rebind_limiter: Mutex::new(RebindLimiter::new()),
        };
        if !accounts_path.exists() {
            accounts.persist(&file)?;
        }
        Ok(accounts)
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn config(&self) -> AccountServerConfig {
        AccountServerConfig {
            schema_version: ACCOUNT_API_SCHEMA_VERSION,
            mode: self.mode,
            server: self.server.clone(),
            enrollment_requires_key: self.enrollment_requires_key,
            skin_max_bytes: MAX_SKIN_BYTES,
        }
    }

    pub fn account_count(&self) -> usize {
        snapshot(&self.dir).map_or(0, |f| f.accounts.len())
    }

    #[cfg(test)]
    fn enroll(
        &self,
        request: &EnrollAccountRequest,
    ) -> std::result::Result<EnrollAccountResponse, AccountError> {
        self.enroll_with_invite(request, None)
    }
    pub fn enroll_with_invite(
        &self,
        request: &EnrollAccountRequest,
        invite: Option<&str>,
    ) -> std::result::Result<EnrollAccountResponse, AccountError> {
        let player_name = request.player_name.trim();
        let device_name = request.device_name.trim();
        validate_player_name(player_name)
            .map_err(|error| AccountError::BadRequest(error.to_string()))?;
        validate_device_name(device_name)
            .map_err(|error| AccountError::BadRequest(error.to_string()))?;

        let _guard = writer(&self.dir).map_err(AccountError::internal)?;
        let file = snapshot(&self.dir).map_err(AccountError::internal)?;
        let mut next = clone_file(&file);
        let invitation = if let Some(code) = invite {
            let now = unix_now()?;
            let digest = invite_digest(code);
            Some(
                next.invites
                    .iter_mut()
                    .find(|i| {
                        !i.revoked
                            && i.used_by.is_none()
                            && now < i.expires_at
                            && constant_time_eq(i.digest.as_bytes(), digest.as_bytes())
                    })
                    .ok_or(AccountError::Unauthorized)?,
            )
        } else {
            None
        };
        let normalized_name = player_name.to_ascii_lowercase();
        if file
            .accounts
            .iter()
            .any(|account| account.player_name.to_ascii_lowercase() == normalized_name)
        {
            return Err(AccountError::Conflict(
                "player name is already registered".to_string(),
            ));
        }

        let recovery_code = generate_recovery_code()?;
        let recovery_hash = hash_recovery_code(&recovery_code).map_err(AccountError::internal)?;
        let device_token = generate_device_token()?;
        let device_token_hash = hash_device_token(&device_token);
        let device_proof_hash =
            hash_device_proof_for_token(&device_token).map_err(AccountError::internal)?;
        let account_id = generate_account_id(&file.accounts)?;
        let now = unix_now()?;
        let record = AccountRecord {
            disabled: false,
            account_id: account_id.clone(),
            player_name: player_name.to_string(),
            player_uuid: account_id,
            recovery_hash,
            device_token_hash,
            device_proof_hash,
            device_name: device_name.to_string(),
            skin: None,
            created_at: now,
            updated_at: now,
        };

        if let Some(i) = invitation {
            i.used_by = Some(record.account_id.clone());
        }
        next.accounts.push(record.clone());
        self.persist(&next).map_err(AccountError::internal)?;

        Ok(EnrollAccountResponse {
            account: record.identity(),
            recovery_code,
            device_token,
        })
    }

    pub fn rebind(
        &self,
        peer: IpAddr,
        request: &RebindAccountRequest,
    ) -> std::result::Result<RebindAccountResponse, AccountError> {
        if let Err(retry_after_seconds) = lock(&self.rebind_limiter).check(peer) {
            return Err(AccountError::RateLimited {
                retry_after_seconds,
            });
        }

        let recovery_code = normalize_recovery_code(&request.recovery_code)
            .map_err(|error| AccountError::BadRequest(error.to_string()))?;
        let device_name = request.device_name.trim();
        validate_device_name(device_name)
            .map_err(|error| AccountError::BadRequest(error.to_string()))?;

        let _guard = writer(&self.dir).map_err(AccountError::internal)?;
        let file = snapshot(&self.dir).map_err(AccountError::internal)?;
        let mut matched = None;
        for (index, account) in file.accounts.iter().enumerate() {
            if !account.disabled && verify_recovery_code(&recovery_code, &account.recovery_hash)? {
                matched = Some(index);
                break;
            }
        }
        let Some(index) = matched else {
            return Err(AccountError::Unauthorized);
        };

        let device_token = generate_device_token()?;
        let device_proof_hash =
            hash_device_proof_for_token(&device_token).map_err(AccountError::internal)?;
        let now = unix_now()?;
        let mut next = clone_file(&file);
        let record = &mut next.accounts[index];
        record.device_token_hash = hash_device_token(&device_token);
        record.device_proof_hash = device_proof_hash;
        record.device_name = device_name.to_string();
        record.updated_at = now;
        let response = RebindAccountResponse {
            account: record.identity(),
            device_token,
        };
        self.persist(&next).map_err(AccountError::internal)?;

        Ok(response)
    }

    pub fn me(
        &self,
        device_token: &str,
    ) -> std::result::Result<ServerAccountIdentity, AccountError> {
        let file = snapshot(&self.dir).map_err(AccountError::internal)?;
        let index = authenticate(&file, device_token)?;
        Ok(file.accounts[index].identity())
    }

    pub fn rename(
        &self,
        device_token: &str,
        player_name: &str,
    ) -> std::result::Result<ServerAccountIdentity, AccountError> {
        let _guard = writer(&self.dir).map_err(AccountError::internal)?;
        let file = snapshot(&self.dir).map_err(AccountError::internal)?;
        let index = authenticate(&file, device_token)?;
        let player_name = player_name.trim();
        validate_player_name(player_name)
            .map_err(|error| AccountError::BadRequest(error.to_string()))?;
        let normalized_name = player_name.to_ascii_lowercase();
        if file.accounts.iter().enumerate().any(|(other, account)| {
            other != index && account.player_name.to_ascii_lowercase() == normalized_name
        }) {
            return Err(AccountError::Conflict(
                "player name is already registered".to_string(),
            ));
        }

        let now = unix_now()?;
        let mut next = clone_file(&file);
        let record = &mut next.accounts[index];
        record.player_name = player_name.to_string();
        record.updated_at = now;
        let identity = record.identity();
        self.persist(&next).map_err(AccountError::internal)?;

        Ok(identity)
    }

    pub fn update_skin(
        &self,
        device_token: &str,
        bytes: &[u8],
        model: SkinModel,
    ) -> std::result::Result<ServerAccountIdentity, AccountError> {
        let _guard = writer(&self.dir).map_err(AccountError::internal)?;
        let file = snapshot(&self.dir).map_err(AccountError::internal)?;
        let index = authenticate(&file, device_token)?;
        if bytes.len() as u64 > MAX_SKIN_BYTES {
            return Err(AccountError::PayloadTooLarge);
        }
        if bytes.is_empty() {
            return Err(AccountError::BadRequest(
                "skin must be a PNG image".to_string(),
            ));
        }
        validate_skin_png(bytes)
            .map_err(|message| AccountError::BadRequest(message.to_string()))?;
        let hash = hex::encode(Sha256::digest(bytes));

        self.store_skin(&hash, bytes)?;
        let now = unix_now()?;
        let mut next = clone_file(&file);
        let previous_hash = next.accounts[index]
            .skin
            .as_ref()
            .map(|skin| skin.hash.clone());
        let record = &mut next.accounts[index];
        record.skin = Some(AccountSkin {
            hash,
            model,
            url: String::new(),
            updated_at: now,
        });
        if let Some(skin) = &mut record.skin {
            skin.url = skin_url(&skin.hash);
        }
        record.updated_at = now;
        let identity = record.identity();
        self.persist(&next).map_err(AccountError::internal)?;

        if let Some(previous_hash) = previous_hash {
            remove_unreferenced_skin(&self.skins_dir, &next, &previous_hash);
        }
        Ok(identity)
    }

    pub fn delete_skin(
        &self,
        device_token: &str,
    ) -> std::result::Result<ServerAccountIdentity, AccountError> {
        let _guard = writer(&self.dir).map_err(AccountError::internal)?;
        let file = snapshot(&self.dir).map_err(AccountError::internal)?;
        let index = authenticate(&file, device_token)?;
        let now = unix_now()?;
        let mut next = clone_file(&file);
        let previous_hash = next.accounts[index]
            .skin
            .as_ref()
            .map(|skin| skin.hash.clone());
        let record = &mut next.accounts[index];
        record.skin = None;
        record.updated_at = now;
        let identity = record.identity();
        self.persist(&next).map_err(AccountError::internal)?;

        if let Some(previous_hash) = previous_hash {
            remove_unreferenced_skin(&self.skins_dir, &next, &previous_hash);
        }
        Ok(identity)
    }

    pub fn profile(&self, player_name: &str) -> Option<ServerAccountIdentity> {
        let player_name = player_name.trim();
        validate_player_name(player_name).ok()?;
        let normalized_name = player_name.to_ascii_lowercase();
        let file = snapshot(&self.dir).ok()?;
        file.accounts
            .iter()
            .find(|account| account.player_name.to_ascii_lowercase() == normalized_name)
            .map(AccountRecord::identity)
    }

    pub fn verify(&self, request: &VerifySessionRequest) -> VerifySessionResponse {
        let Ok(file) = snapshot(&self.dir) else {
            return VerifySessionResponse {
                allowed: false,
                mode: self.mode,
                account: None,
                reason: Some("account store unavailable".into()),
            };
        };
        let device_token = request.device_token.trim();
        let requested_name = request
            .player_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty());
        let mut account = None;
        if !device_token.is_empty() && validate_device_token(device_token).is_ok() {
            account = token_index(&file, device_token)
                .ok()
                .map(|index| file.accounts[index].identity());
        }
        if account.is_none()
            && let Some(proof) = request.device_proof.as_deref()
        {
            let normalized = normalize_device_proof(proof.trim());
            let Some(normalized) = normalized.ok() else {
                return VerifySessionResponse {
                    allowed: false,
                    mode: self.mode,
                    account: None,
                    reason: Some("invalid device proof".to_string()),
                };
            };
            account =
                authenticate_proof(&file, &normalized).map(|index| file.accounts[index].identity());
            if account.is_none() {
                return VerifySessionResponse {
                    allowed: false,
                    mode: self.mode,
                    account: None,
                    reason: Some("device proof does not match an account".to_string()),
                };
            }
        }

        if let Some(identity) = account {
            if file
                .accounts
                .iter()
                .any(|a| a.disabled && a.account_id == identity.account_id)
            {
                return VerifySessionResponse {
                    allowed: false,
                    mode: self.mode,
                    account: None,
                    reason: Some("account disabled".into()),
                };
            }
            if let Some(player_name) = requested_name
                && !player_name.eq_ignore_ascii_case(&identity.player_name)
            {
                return VerifySessionResponse {
                    allowed: false,
                    mode: self.mode,
                    account: Some(identity),
                    reason: Some("player name does not match account".to_string()),
                };
            }
            return VerifySessionResponse {
                allowed: true,
                mode: self.mode,
                account: Some(identity),
                reason: None,
            };
        }

        if self.mode.allows_offline_players() {
            if let Some(player_name) = requested_name {
                if validate_player_name(player_name).is_err() {
                    return VerifySessionResponse {
                        allowed: false,
                        mode: self.mode,
                        account: None,
                        reason: Some("invalid player name".to_string()),
                    };
                }
                if file
                    .accounts
                    .iter()
                    .any(|account| account.player_name.eq_ignore_ascii_case(player_name))
                {
                    return VerifySessionResponse {
                        allowed: false,
                        mode: self.mode,
                        account: None,
                        reason: Some("player name belongs to a registered account".to_string()),
                    };
                }
            }
            VerifySessionResponse {
                allowed: true,
                mode: self.mode,
                account: None,
                reason: None,
            }
        } else {
            VerifySessionResponse {
                allowed: false,
                mode: self.mode,
                account: None,
                reason: Some("managed account required".to_string()),
            }
        }
    }

    pub fn skin_path(&self, hash: &str) -> Option<PathBuf> {
        validate_skin_hash(hash).ok()?;
        let path = self
            .skins_dir
            .join(format!("{}.png", hash.to_ascii_lowercase()));
        let metadata = fs::symlink_metadata(&path).ok()?;
        if metadata.file_type().is_symlink() || !metadata.is_file() {
            return None;
        }
        let canonical = fs::canonicalize(path).ok()?;
        canonical.starts_with(&self.skins_dir).then_some(canonical)
    }

    fn store_skin(&self, hash: &str, bytes: &[u8]) -> std::result::Result<(), AccountError> {
        let path = self.skins_dir.join(format!("{hash}.png"));
        atomic_write(&path, bytes).map_err(AccountError::internal)
    }

    fn persist(&self, file: &AccountsFile) -> Result<()> {
        let bytes = serde_json::to_vec_pretty(file).context("serialize accounts file")?;
        atomic_write(&self.dir.join(ACCOUNTS_FILE), &bytes)
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Invite {
    id: String,
    digest: String,
    expires_at: u64,
    #[serde(default)]
    revoked: bool,
    used_by: Option<String>,
}

fn writer(dir: &Path) -> Result<fs::File> {
    let handle = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(dir.join("accounts.lock"))?;
    handle.lock()?;
    Ok(handle)
}

fn snapshot(dir: &Path) -> Result<AccountsFile> {
    let path = dir.join(ACCOUNTS_FILE);
    if fs::symlink_metadata(&path)?.file_type().is_symlink() {
        bail!("accounts file must not be a link")
    }
    let data = serde_json::from_slice(&fs::read(path)?)?;
    validate_accounts_file(&data)?;
    Ok(data)
}

fn invite_digest(code: &str) -> String {
    hex::encode(Sha256::digest(code.as_bytes()))
}

pub fn manage(dir: &Path, action: &[String]) -> Result<serde_json::Value> {
    use serde_json::json;
    // Atomic replacement by root would leave a private file unreadable by the service.
    #[cfg(target_os = "linux")]
    if action.get(1).is_some_and(|op| op != "list") {
        use std::os::unix::fs::MetadataExt;
        let owner = fs::metadata(dir.join(ACCOUNTS_FILE))?.uid();
        if fs::metadata("/proc/self")?.uid() != owner {
            bail!("run account administration as the service user (uid {owner})")
        }
    }
    let _guard = writer(dir)?;
    let mut data = snapshot(dir).context("read account store, run init or serve first")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let args: Vec<_> = action.iter().map(String::as_str).collect();
    let result = match args.as_slice() {
        ["account", "list"] => {
            let rows: Vec<_> = data
                .accounts
                .iter()
                .map(|a| {
                    json!({
                    "id":a.account_id,
                    "name":a.player_name,
                    "disabled":a.disabled,
                    "createdAt":a.created_at
                    })
                })
                .collect();
            return Ok(rows.into());
        }
        ["account", op @ ("disable" | "enable"), id] => {
            let a = data
                .accounts
                .iter_mut()
                .find(|a| a.account_id == *id)
                .context("unknown account ID")?;
            a.disabled = *op == "disable";
            a.updated_at = now;
            json!({"id":a.account_id,"disabled":a.disabled})
        }
        ["invite", "create"] | ["invite", "create", "--hours", _] => {
            let hours = args.get(3).unwrap_or(&"24").parse::<u64>()?;
            if !(1..=8760).contains(&hours) {
                bail!("hours must be 1..8760")
            }
            let id = hex::encode(random_bytes::<12>()?);
            let code = format!("mbi_{}", hex::encode(random_bytes::<32>()?));
            let expires_at = now + hours * 3600;
            data.invites.push(Invite {
                id: id.clone(),
                digest: invite_digest(&code),
                expires_at,
                revoked: false,
                used_by: None,
            });
            json!({"id":id,"code":code,"expiresAt":expires_at})
        }
        ["invite", "list"] => {
            let rows: Vec<_> = data
                .invites
                .iter()
                .map(|i| {
                    let status = if i.used_by.is_some() {
                        "used"
                    } else if i.revoked {
                        "revoked"
                    } else if i.expires_at <= now {
                        "expired"
                    } else {
                        "active"
                    };
                    json!({"id":i.id,"expiresAt":i.expires_at,"status":status})
                })
                .collect();
            return Ok(rows.into());
        }
        ["invite", "revoke", id] => {
            let invite = data
                .invites
                .iter_mut()
                .find(|i| i.id == *id)
                .context("unknown invitation ID")?;
            if invite.used_by.is_some() {
                bail!("already redeemed")
            }
            invite.revoked = true;
            json!({"id":id,"status":"revoked"})
        }
        _ => bail!("invalid administration command; see --help"),
    };
    atomic_write(&dir.join(ACCOUNTS_FILE), &serde_json::to_vec_pretty(&data)?)?;
    Ok(result)
}

fn validate_accounts_file(file: &AccountsFile) -> Result<()> {
    if file.schema_version != STORE_VERSION {
        bail!(
            "unsupported accounts file schema version {}",
            file.schema_version
        );
    }
    let mut account_ids = HashSet::new();
    let mut player_names = HashSet::new();
    let mut token_hashes = HashSet::new();
    for account in &file.accounts {
        if account.account_id.is_empty()
            || account.account_id.len() > 128
            || account.account_id.chars().any(char::is_control)
        {
            bail!("accounts file contains an invalid account id");
        }
        if account.player_uuid != account.account_id {
            bail!("account player uuid must equal account id");
        }
        if !account_ids.insert(account.account_id.clone()) {
            bail!("accounts file contains duplicate account ids");
        }
        validate_player_name(&account.player_name)
            .context("accounts file contains an invalid player name")?;
        if account.player_name.trim() != account.player_name {
            bail!("accounts file contains a player name with surrounding whitespace");
        }
        validate_device_name(&account.device_name)
            .context("accounts file contains an invalid device name")?;
        if !player_names.insert(account.player_name.to_ascii_lowercase()) {
            bail!("accounts file contains duplicate player names");
        }
        if !account.recovery_hash.starts_with("$argon2id$")
            || PasswordHash::new(&account.recovery_hash).is_err()
        {
            bail!("accounts file contains an invalid recovery hash");
        }
        if !is_sha256_hex(&account.device_token_hash) {
            bail!("accounts file contains an invalid device token hash");
        }
        if !is_sha256_hex(&account.device_proof_hash) {
            bail!("accounts file contains an invalid device proof hash");
        }
        if !token_hashes.insert(account.device_token_hash.to_ascii_lowercase()) {
            bail!("accounts file contains duplicate device token hashes");
        }
        if !token_hashes.insert(account.device_proof_hash.to_ascii_lowercase()) {
            bail!("accounts file contains duplicate device proof hashes");
        }
        if let Some(skin) = &account.skin {
            validate_skin_hash(&skin.hash)
                .context("accounts file contains an invalid skin hash")?;
        }
    }
    Ok(())
}

fn token_index(
    file: &AccountsFile,
    device_token: &str,
) -> std::result::Result<usize, AccountError> {
    validate_device_token(device_token).map_err(|_| AccountError::Unauthorized)?;
    let digest = hash_device_token(device_token);
    file.accounts
        .iter()
        .position(|account| {
            constant_time_eq(account.device_token_hash.as_bytes(), digest.as_bytes())
        })
        .ok_or(AccountError::Unauthorized)
}

fn authenticate(file: &AccountsFile, token: &str) -> std::result::Result<usize, AccountError> {
    let index = token_index(file, token)?;
    if file.accounts[index].disabled {
        return Err(AccountError::Unauthorized);
    }
    Ok(index)
}
fn authenticate_proof(file: &AccountsFile, normalized_proof: &str) -> Option<usize> {
    let digest = hash_device_proof(normalized_proof);
    file.accounts.iter().position(|account| {
        constant_time_eq(account.device_proof_hash.as_bytes(), digest.as_bytes())
    })
}

fn hash_recovery_code(code: &str) -> Result<String> {
    let salt_bytes = random_bytes::<16>()?;
    let salt = SaltString::encode_b64(&salt_bytes)
        .map_err(|error| anyhow!("encode recovery code salt: {error}"))?;
    Argon2::default()
        .hash_password(code.as_bytes(), &salt)
        .map(|hash| hash.to_string())
        .map_err(|error| anyhow!("hash recovery code: {error}"))
}

fn verify_recovery_code(code: &str, hash: &str) -> std::result::Result<bool, AccountError> {
    let parsed = PasswordHash::new(hash)
        .map_err(|error| AccountError::internal(anyhow!("parse recovery hash: {error}")))?;
    Ok(Argon2::default()
        .verify_password(code.as_bytes(), &parsed)
        .is_ok())
}

fn hash_device_token(token: &str) -> String {
    hex::encode(Sha256::digest(token.trim().to_ascii_lowercase().as_bytes()))
}

fn hash_device_proof_for_token(token: &str) -> anyhow::Result<String> {
    let proof = device_proof_from_token(token)?;
    Ok(hash_device_proof(&normalize_device_proof(&proof)?))
}

fn hash_device_proof(proof: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(DEVICE_PROOF_HASH_DOMAIN);
    hasher.update(proof.as_bytes());
    hex::encode(hasher.finalize())
}

fn generate_recovery_code() -> std::result::Result<String, AccountError> {
    let bytes = random_bytes::<RECOVERY_CODE_LENGTH>()
        .map_err(|error| AccountError::internal(anyhow!("generate recovery code: {error}")))?;
    Ok(bytes
        .iter()
        .map(|byte| {
            char::from(RECOVERY_CODE_ALPHABET[usize::from(*byte) % RECOVERY_CODE_ALPHABET.len()])
        })
        .collect())
}

fn generate_device_token() -> std::result::Result<String, AccountError> {
    let bytes = random_bytes::<32>()
        .map_err(|error| AccountError::internal(anyhow!("generate device token: {error}")))?;
    Ok(hex::encode(bytes))
}

fn generate_account_id(accounts: &[AccountRecord]) -> std::result::Result<String, AccountError> {
    for _ in 0..8 {
        let mut bytes = random_bytes::<16>()
            .map_err(|error| AccountError::internal(anyhow!("generate account id: {error}")))?;
        bytes[6] = (bytes[6] & 0x0f) | 0x40;
        bytes[8] = (bytes[8] & 0x3f) | 0x80;
        let candidate = format!(
            "{}-{}-{}-{}-{}",
            hex::encode(&bytes[0..4]),
            hex::encode(&bytes[4..6]),
            hex::encode(&bytes[6..8]),
            hex::encode(&bytes[8..10]),
            hex::encode(&bytes[10..16])
        );
        if accounts
            .iter()
            .all(|account| account.account_id != candidate)
        {
            return Ok(candidate);
        }
    }
    Err(AccountError::internal(anyhow!(
        "could not generate a unique account id"
    )))
}

fn random_bytes<const N: usize>() -> Result<[u8; N]> {
    let mut bytes = [0_u8; N];
    getrandom::fill(&mut bytes).map_err(|error| anyhow!("secure random source failed: {error}"))?;
    Ok(bytes)
}

fn validate_skin_png(bytes: &[u8]) -> Result<(u32, u32)> {
    if bytes.len() < 24 {
        bail!("skin must be a PNG image");
    }
    if &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        bail!("skin must be a PNG image");
    }
    let ihdr_length = u32::from_be_bytes(bytes[8..12].try_into().expect("fixed IHDR length"));
    if ihdr_length != 13 || &bytes[12..16] != b"IHDR" {
        bail!("skin PNG has an invalid IHDR chunk");
    }
    let width = u32::from_be_bytes(bytes[16..20].try_into().expect("fixed width"));
    let height = u32::from_be_bytes(bytes[20..24].try_into().expect("fixed height"));
    if width != 64 || !matches!(height, 32 | 64) {
        bail!("skin dimensions must be 64x64 or 64x32");
    }
    Ok((width, height))
}

fn skin_url(hash: &str) -> String {
    format!("/v1/skins/{}.png", hash.to_ascii_lowercase())
}

fn remove_unreferenced_skin(skins_dir: &Path, file: &AccountsFile, hash: &str) {
    if file
        .accounts
        .iter()
        .filter_map(|account| account.skin.as_ref())
        .any(|skin| skin.hash.eq_ignore_ascii_case(hash))
    {
        return;
    }
    let path = skins_dir.join(format!("{}.png", hash.to_ascii_lowercase()));
    match fs::remove_file(&path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => eprintln!(
            "could not remove unreferenced skin {}: {error}",
            path.display()
        ),
    }
}

fn atomic_write(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("resolve parent of {}", path.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("data");
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let temp = parent.join(format!(".{file_name}.{}-{unique}.tmp", std::process::id()));
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temp)
        .with_context(|| format!("create temporary file {}", temp.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("write temporary file {}", temp.display()))?;
    file.sync_all()
        .with_context(|| format!("flush temporary file {}", temp.display()))?;
    drop(file);
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error).with_context(|| format!("replace {}", path.display()));
    }
    Ok(())
}

fn is_sha256_hex(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

fn unix_now() -> std::result::Result<u64, AccountError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .map_err(|error| {
            AccountError::internal(anyhow!("system time is before Unix epoch: {error}"))
        })
}

fn clone_file(file: &AccountsFile) -> AccountsFile {
    file.clone()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[derive(Clone, Copy)]
struct RateCounter {
    started: Instant,
    count: u32,
}

impl RateCounter {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            count: 0,
        }
    }
}

struct RebindLimiter {
    window: Duration,
    per_ip: HashMap<IpAddr, RateCounter>,
    global: RateCounter,
}

impl RebindLimiter {
    fn new() -> Self {
        Self {
            window: REBIND_WINDOW,
            per_ip: HashMap::new(),
            global: RateCounter::new(Instant::now()),
        }
    }

    fn check(&mut self, peer: IpAddr) -> std::result::Result<(), u64> {
        let now = Instant::now();
        if now.duration_since(self.global.started) >= self.window {
            self.global = RateCounter::new(now);
        }
        if self.global.count >= REBIND_GLOBAL_MAX {
            return Err(retry_after(now, self.global.started, self.window));
        }

        if self.per_ip.len() >= MAX_TRACKED_IPS {
            self.per_ip
                .retain(|_, counter| now.duration_since(counter.started) < self.window);
            if self.per_ip.len() >= MAX_TRACKED_IPS && !self.per_ip.contains_key(&peer) {
                return Err(retry_after(now, self.global.started, self.window));
            }
        }

        let counter = self
            .per_ip
            .entry(peer)
            .or_insert_with(|| RateCounter::new(now));
        if now.duration_since(counter.started) >= self.window {
            *counter = RateCounter::new(now);
        }
        if counter.count >= REBIND_MAX_PER_IP {
            return Err(retry_after(now, counter.started, self.window));
        }
        counter.count += 1;
        self.global.count += 1;
        Ok(())
    }
}

fn retry_after(now: Instant, started: Instant, window: Duration) -> u64 {
    window
        .saturating_sub(now.duration_since(started))
        .as_secs()
        .max(1)
}

#[cfg(test)]
mod tests {
    use super::{
        AccountError, Accounts, hash_device_proof, validate_skin_png, verify_recovery_code,
    };
    use mossbridge_protocol::{
        AccountMode, EnrollAccountRequest, RebindAccountRequest, SkinModel, VerifySessionRequest,
        device_proof_from_token, normalize_device_proof,
    };
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::net::{IpAddr, Ipv4Addr};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new(label: &str) -> Self {
            let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "mossbridge-accounts-{label}-{}-{sequence}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn open_accounts(temporary: &TemporaryDirectory, mode: AccountMode) -> Accounts {
        let public = temporary.path().join("public");
        fs::create_dir_all(&public).unwrap();
        Accounts::open(
            &temporary.path().join("state"),
            Some(&public),
            mode,
            None,
            mode == AccountMode::Managed,
        )
        .unwrap()
    }

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes.extend_from_slice(&13_u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes
    }

    fn enroll(accounts: &Accounts, name: &str) -> (String, String) {
        let response = accounts
            .enroll(&EnrollAccountRequest {
                player_name: name.to_string(),
                device_name: "Test device".to_string(),
            })
            .unwrap();
        (response.recovery_code, response.device_token)
    }

    #[test]
    fn live_admin_and_single_use_invites() {
        let temporary = TemporaryDirectory::new("admin");
        let accounts = open_accounts(&temporary, AccountMode::Managed);
        let admin = |a: &[&str]| {
            super::manage(
                accounts.dir(),
                &a.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
            )
            .unwrap()
        };
        let created = admin(&["invite", "create"]);
        let code = created["code"].as_str().unwrap();
        let req = EnrollAccountRequest {
            player_name: "Tester".into(),
            device_name: "Test".into(),
        };
        let account = accounts.enroll_with_invite(&req, Some(code)).unwrap();
        assert!(accounts.enroll_with_invite(&req, Some(code)).is_err());
        assert!(
            !fs::read_to_string(accounts.dir().join("accounts.json"))
                .unwrap()
                .contains(code)
        );
        assert_eq!(admin(&["invite", "list"])[0]["status"], "used");
        let id = &account.account.account_id;
        let token = &account.device_token;
        admin(&["account", "disable", id]);
        assert!(accounts.me(token).is_err());
        assert!(
            !accounts
                .verify(&VerifySessionRequest {
                    device_token: String::new(),
                    device_proof: Some(device_proof_from_token(token).unwrap()),
                    player_name: None
                })
                .allowed
        );
        admin(&["account", "enable", id]);
        assert!(accounts.me(token).is_ok());
        let other = admin(&["invite", "create"]);
        admin(&["invite", "revoke", other["id"].as_str().unwrap()]);
        assert!(matches!(
            accounts.enroll_with_invite(&req, other["code"].as_str()),
            Err(super::AccountError::Unauthorized)
        ));
    }
    #[test]
    fn persists_only_hashed_secrets_and_stable_identity_fields() {
        let temporary = TemporaryDirectory::new("persist");
        let accounts = open_accounts(&temporary, AccountMode::Offline);
        let (recovery_code, device_token) = enroll(&accounts, "Alice");
        let device_proof = device_proof_from_token(&device_token).unwrap();
        let path = temporary.path().join("state").join("accounts.json");
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains(&recovery_code));
        assert!(!text.contains(&device_token));
        assert!(!text.contains(&device_proof));

        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        let record = &value["accounts"][0];
        assert_eq!(record["playerName"], "Alice");
        assert_eq!(record["playerUuid"], record["accountId"]);
        assert!(
            record["recoveryHash"]
                .as_str()
                .unwrap()
                .starts_with("$argon2id$")
        );
        assert!(
            verify_recovery_code(&recovery_code, record["recoveryHash"].as_str().unwrap()).unwrap()
        );
        let expected_token_hash = hex::encode(Sha256::digest(device_token.as_bytes()));
        assert_eq!(
            record["deviceTokenHash"].as_str(),
            Some(expected_token_hash.as_str())
        );
        let expected_proof_hash =
            hash_device_proof(&normalize_device_proof(&device_proof).unwrap());
        assert_eq!(
            record["deviceProofHash"].as_str(),
            Some(expected_proof_hash.as_str())
        );
        assert!(temporary.path().join("state").join("skins").is_dir());
    }

    #[test]
    fn guest_policy_follows_account_mode() {
        for (mode, expected) in [
            (AccountMode::Offline, true),
            (AccountMode::Mixed, true),
            (AccountMode::Managed, false),
        ] {
            let temporary = TemporaryDirectory::new("mode");
            let accounts = open_accounts(&temporary, mode);
            let response = accounts.verify(&VerifySessionRequest {
                device_token: String::new(),
                device_proof: None,
                player_name: None,
            });
            assert_eq!(response.mode, mode);
            assert_eq!(response.allowed, expected);
            assert!(response.account.is_none());
        }
    }

    #[test]
    fn guests_cannot_claim_registered_names() {
        let temporary = TemporaryDirectory::new("guest-name");
        let accounts = open_accounts(&temporary, AccountMode::Mixed);
        enroll(&accounts, "Alice");

        let reserved = accounts.verify(&VerifySessionRequest {
            device_token: String::new(),
            device_proof: None,
            player_name: Some("alice".to_string()),
        });
        assert!(!reserved.allowed);
        assert!(reserved.account.is_none());

        let available = accounts.verify(&VerifySessionRequest {
            device_token: String::new(),
            device_proof: None,
            player_name: Some("Bob".to_string()),
        });
        assert!(available.allowed);
    }

    #[test]
    fn device_proof_resolves_the_same_stable_account() {
        let temporary = TemporaryDirectory::new("proof");
        let accounts = open_accounts(&temporary, AccountMode::Managed);
        let (_recovery_code, device_token) = enroll(&accounts, "Alice");
        let proof = device_proof_from_token(&device_token).unwrap();

        let response = accounts.verify(&VerifySessionRequest {
            device_token: String::new(),
            device_proof: Some(proof),
            player_name: Some("Alice".to_string()),
        });
        assert!(response.allowed);
        assert_eq!(
            response
                .account
                .as_ref()
                .map(|account| account.player_name.as_str()),
            Some("Alice")
        );
    }

    #[test]
    fn enrollment_rejects_case_insensitive_duplicate_names() {
        let temporary = TemporaryDirectory::new("duplicate");
        let accounts = open_accounts(&temporary, AccountMode::Mixed);
        enroll(&accounts, "Alice");
        let error = accounts
            .enroll(&EnrollAccountRequest {
                player_name: "ALICE".to_string(),
                device_name: "Other".to_string(),
            })
            .unwrap_err();
        assert!(matches!(error, AccountError::Conflict(_)));
    }

    #[test]
    fn rebind_rotates_the_device_token() {
        let temporary = TemporaryDirectory::new("rebind");
        let accounts = open_accounts(&temporary, AccountMode::Managed);
        let (recovery_code, old_token) = enroll(&accounts, "Alice");
        assert!(accounts.me(&old_token).is_ok());

        let rebound = accounts
            .rebind(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                &RebindAccountRequest {
                    recovery_code: format!("{} - {}", &recovery_code[..3], &recovery_code[3..])
                        .to_ascii_lowercase(),
                    device_name: "New device".to_string(),
                },
            )
            .unwrap();
        assert_ne!(rebound.device_token, old_token);
        assert!(accounts.me(&old_token).is_err());
        assert!(accounts.me(&rebound.device_token).is_ok());

        let reloaded = Accounts::open(
            &temporary.path().join("state"),
            Some(&temporary.path().join("public")),
            AccountMode::Managed,
            None,
            true,
        )
        .unwrap();
        assert!(reloaded.me(&rebound.device_token).is_ok());
        assert!(reloaded.me(&old_token).is_err());
    }

    #[test]
    fn skins_are_validated_and_content_addressed() {
        let temporary = TemporaryDirectory::new("skin");
        let accounts = open_accounts(&temporary, AccountMode::Mixed);
        let (_recovery, token) = enroll(&accounts, "Alice");

        let identity = accounts
            .update_skin(&token, &png(64, 32), SkinModel::Slim)
            .unwrap();
        let skin = identity.skin.unwrap();
        assert_eq!(skin.model, SkinModel::Slim);
        assert_eq!(skin.hash.len(), 64);
        assert_eq!(skin.url, format!("/v1/skins/{}.png", skin.hash));
        assert!(accounts.skin_path(&skin.hash).unwrap().is_file());

        let error = accounts
            .update_skin(&token, &png(128, 64), SkinModel::Classic)
            .unwrap_err();
        assert!(matches!(error, AccountError::BadRequest(_)));
        let error = accounts
            .update_skin(&token, b"not a png", SkinModel::Classic)
            .unwrap_err();
        assert!(matches!(error, AccountError::BadRequest(_)));

        let identity = accounts.delete_skin(&token).unwrap();
        assert!(identity.skin.is_none());
        assert!(accounts.skin_path(&skin.hash).is_none());
    }

    #[test]
    fn rename_keeps_names_case_insensitively_unique() {
        let temporary = TemporaryDirectory::new("rename");
        let accounts = open_accounts(&temporary, AccountMode::Mixed);
        let (_alice_code, alice_token) = enroll(&accounts, "Alice");
        enroll(&accounts, "Bob");

        let error = accounts.rename(&alice_token, "bob").unwrap_err();
        assert!(matches!(error, AccountError::Conflict(_)));
        let identity = accounts.rename(&alice_token, "ALICE").unwrap();
        assert_eq!(identity.player_name, "ALICE");
    }

    #[test]
    fn rebind_is_rate_limited_per_ip() {
        let temporary = TemporaryDirectory::new("limit");
        let accounts = open_accounts(&temporary, AccountMode::Offline);
        let peer = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for _ in 0..5 {
            let result = accounts.rebind(
                peer,
                &RebindAccountRequest {
                    recovery_code: "AAAAAA".to_string(),
                    device_name: "Test".to_string(),
                },
            );
            assert!(matches!(result, Err(AccountError::Unauthorized)));
        }
        let error = accounts
            .rebind(
                peer,
                &RebindAccountRequest {
                    recovery_code: "AAAAAA".to_string(),
                    device_name: "Test".to_string(),
                },
            )
            .unwrap_err();
        assert!(matches!(error, AccountError::RateLimited { .. }));
    }

    #[test]
    fn rejects_skin_headers_with_wrong_dimensions() {
        assert_eq!(validate_skin_png(&png(64, 64)).unwrap(), (64, 64));
        assert!(validate_skin_png(&png(64, 16)).is_err());
    }
}
