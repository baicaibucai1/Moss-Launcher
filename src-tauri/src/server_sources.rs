use crate::{AppState, instances::InstanceInstallState};
use anyhow::{Context, Result, anyhow, ensure};
use launcher_core::{ManagedFileStore, UpdateChange, normalize_discovery_origin};
use mossbridge_protocol::v2::{ReleaseRef, validate_server_id};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::MutexGuard,
    time::{Duration, Instant},
};
use tauri::State;

const STORE_FILE: &str = "trusted-server-sources.json";
const STORE_VERSION: u32 = 1;
const MAX_MANIFEST_BYTES: u64 = 2 * 1024 * 1024;
const CONFIRMATION_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Debug)]
pub(crate) struct PendingConfirmation {
    token: String,
    origin: String,
    server_id: Option<String>,
    expires_at: Instant,
}

pub(crate) fn begin_confirmation(state: &AppState, token: String, origin: String) -> Result<()> {
    let mut pending = state
        .pending_source_confirmations
        .lock()
        .map_err(|_| anyhow!("confirmation state is unavailable"))?;
    pending.retain(|item| item.expires_at > Instant::now());
    // Only the most recent completed check for an origin can be confirmed.
    pending.retain(|item| item.origin != origin);
    pending.push(PendingConfirmation {
        token,
        origin,
        server_id: None,
        expires_at: Instant::now() + CONFIRMATION_TTL,
    });
    if pending.len() > 64 {
        pending.remove(0);
    }
    Ok(())
}

pub(crate) fn complete_confirmation(state: &AppState, token: &str, server_id: String) {
    let Ok(mut pending) = state.pending_source_confirmations.lock() else {
        return;
    };
    if let Some(item) = pending.iter_mut().find(|item| item.token == token) {
        item.server_id = Some(server_id);
    }
}

pub(crate) fn cancel_confirmation(state: &AppState, token: &str) {
    if let Ok(mut pending) = state.pending_source_confirmations.lock() {
        pending.retain(|item| item.token != token);
    }
}

fn consume_confirmation(
    state: &AppState,
    token: &str,
    origin: &str,
    server_id: &str,
) -> Result<()> {
    let mut pending = state
        .pending_source_confirmations
        .lock()
        .map_err(|_| anyhow!("confirmation state is unavailable"))?;
    let now = Instant::now();
    pending.retain(|item| item.expires_at > now);
    let position = pending
        .iter()
        .position(|item| item.token == token)
        .ok_or_else(|| anyhow!("检测确认已过期或已使用，请重新检测。"))?;
    let item = pending.remove(position);
    ensure!(
        item.origin == origin && item.server_id.as_deref() == Some(server_id),
        "确认与本次服务器检测不匹配，请重新检测。"
    );
    Ok(())
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TrustedServerSource {
    pub origin: String,
    pub server_id: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SourceStore {
    version: u32,
    sources: Vec<TrustedServerSource>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReleasePreview {
    origin: String,
    server_id: String,
    channel: String,
    revision: String,
    manifest_sha256: String,
    #[serde(flatten)]
    diff: ReleaseDiff,
    note: &'static str,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ReleaseDiff {
    counts: ReleaseCounts,
    needs_review: bool,
    entries_truncated: bool,
    entries: Vec<ReleasePreviewEntry>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReleaseCounts {
    added: usize,
    changed: usize,
    deleted: usize,
    user_modified: usize,
    extra: usize,
    conflict: usize,
    unchanged: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReleasePreviewEntry {
    relative_path: String,
    change: UpdateChange,
    reason: String,
}

fn source_path(state: &AppState) -> Result<PathBuf> {
    Ok(state
        .install_root
        .parent()
        .context("missing launcher data root")?
        .join(STORE_FILE))
}

fn source_lock(state: &AppState) -> Result<MutexGuard<'_, ()>> {
    state
        .trusted_source_lock
        .lock()
        .map_err(|_| anyhow!("trusted source lock is poisoned"))
}

fn read_store(path: &Path) -> Result<SourceStore> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SourceStore {
                version: STORE_VERSION,
                sources: Vec::new(),
            });
        }
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect trusted source store {}", path.display()));
        }
    };
    ensure!(
        !launcher_core::is_link_or_reparse(&metadata) && metadata.is_file(),
        "trusted source store is not a regular file"
    );
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() <= 1024 * 1024,
        "trusted source store exceeds 1 MiB"
    );
    let store: SourceStore = serde_json::from_slice(&bytes).with_context(|| {
        format!(
            "trusted source store is damaged and was preserved at {}",
            path.display()
        )
    })?;
    ensure!(
        store.version == STORE_VERSION,
        "unsupported trusted source store version"
    );
    let mut origins = std::collections::HashSet::new();
    for source in &store.sources {
        let normalized =
            normalize_discovery_origin(&source.origin).context("invalid saved service origin")?;
        ensure!(
            normalized == source.origin,
            "trusted source origin is not canonical"
        );
        validate_server_id(&source.server_id).context("invalid saved server identity")?;
        ensure!(
            origins.insert(source.origin.to_ascii_lowercase()),
            "duplicate trusted source origin"
        );
    }
    Ok(store)
}

pub(crate) fn trusted_server_id(state: &AppState, origin: &str) -> Result<Option<String>> {
    let _guard = source_lock(state)?;
    let canonical = normalize_discovery_origin(origin)?;
    let store = read_store(&source_path(state)?)?;
    Ok(store
        .sources
        .iter()
        .find(|source| source.origin == canonical)
        .map(|source| source.server_id.clone()))
}

pub(crate) fn bind_discovery_identity(
    saved: Option<String>,
    requested: Option<String>,
) -> Result<Option<String>> {
    if saved
        .as_ref()
        .is_some_and(|saved| requested.as_ref().is_some_and(|value| value != saved))
    {
        anyhow::bail!("该来源已记住另一服务器身份。请先核实身份或明确撤销旧记录。");
    }
    Ok(saved.or(requested))
}

fn write_store(path: &Path, store: &SourceStore) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(store)?;
    ensure!(bytes.len() <= 1024 * 1024, "来源记录已达到 1 MiB 上限");
    super::atomic_write(path, &bytes).context("atomically replace trusted source store")
}

#[tauri::command]
pub fn list_trusted_server_sources(
    state: State<'_, AppState>,
) -> Result<Vec<TrustedServerSource>, String> {
    let _guard = source_lock(&state).map_err(|e| e.to_string())?;
    read_store(&source_path(&state).map_err(|e| e.to_string())?)
        .map(|s| s.sources)
        .map_err(|e| {
            log::warn!("could not read trusted server sources: {e:#}");
            format!("来源记录不可用，文件已保留。{e}")
        })
}

#[tauri::command]
pub async fn remember_trusted_server_source(
    state: State<'_, AppState>,
    origin: String,
    expected_server_id: String,
    confirmation_token: String,
) -> Result<TrustedServerSource, String> {
    remember_with_state(
        state.inner().clone(),
        origin,
        expected_server_id,
        confirmation_token,
    )
    .await
}

pub(crate) async fn remember_with_state(
    state: AppState,
    origin: String,
    expected_server_id: String,
    confirmation_token: String,
) -> Result<TrustedServerSource, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let canonical = normalize_discovery_origin(&origin)
            .map_err(|_| "服务地址无效，请使用 HTTPS 来源地址。".to_owned())?;
        validate_server_id(&expected_server_id).map_err(|_| "服务器身份无效。".to_owned())?;
        // Leave a marker while the network is busy. Revoke and newer discoveries
        // can invalidate it without waiting on an HTTP request.
        {
            let mut pending = state
                .pending_source_confirmations
                .lock()
                .map_err(|_| "确认状态不可用。".to_owned())?;
            let entry = pending
                .iter_mut()
                .find(|p| {
                    p.token == confirmation_token
                        && p.expires_at > Instant::now()
                        && p.origin == canonical
                        && p.server_id.as_deref() == Some(&expected_server_id)
                })
                .ok_or_else(|| "检测确认已过期或已使用，请重新检测。".to_owned())?;
            entry.server_id = None;
        }
        let descriptor =
            crate::guest_sessions::discover(&state, &canonical, Some(&expected_server_id))
                .map_err(|e| {
                    cancel_confirmation(&state, &confirmation_token);
                    format!("再次检测失败，来源未保存：{e}")
                })?;
        let _guard = source_lock(&state).map_err(|e| e.to_string())?;
        complete_confirmation(&state, &confirmation_token, descriptor.server_id.clone());
        consume_confirmation(&state, &confirmation_token, &canonical, &expected_server_id)
            .map_err(|e| e.to_string())?;
        let path = source_path(&state).map_err(|e| e.to_string())?;
        let mut store =
            read_store(&path).map_err(|e| format!("来源记录无法读取，未覆盖原文件：{e}"))?;
        let record = TrustedServerSource {
            origin: canonical,
            server_id: descriptor.server_id,
        };
        if let Some(existing) = store.sources.iter().find(|s| s.origin == record.origin) {
            if existing.server_id != record.server_id {
                return Err(
                    "该来源的服务器身份已变化。旧记录保留，请撤销后再重新检测并确认。".to_owned(),
                );
            }
            return Ok(existing.clone());
        }
        store.sources.push(record.clone());
        write_store(&path, &store).map_err(|e| format!("无法保存来源记录：{e}"))?;
        Ok(record)
    })
    .await
    .map_err(|_| "保存来源任务未能完成。".to_owned())?
}

#[tauri::command]
pub fn revoke_trusted_server_source(
    state: State<'_, AppState>,
    origin: String,
) -> Result<bool, String> {
    revoke_with_state(&state, origin)
}

pub(crate) fn revoke_with_state(state: &AppState, origin: String) -> Result<bool, String> {
    let _guard = source_lock(state).map_err(|e| e.to_string())?;
    let canonical = normalize_discovery_origin(&origin).map_err(|_| "服务地址无效。".to_owned())?;
    state.guest_sessions.invalidate(&canonical);
    if let Ok(mut pending) = state.pending_source_confirmations.lock() {
        pending.retain(|item| item.origin != canonical);
    }
    let path = source_path(state).map_err(|e| e.to_string())?;
    let mut store = read_store(&path).map_err(|e| format!("来源记录无法读取，未做更改：{e}"))?;
    let old = store.sources.len();
    store.sources.retain(|source| source.origin != canonical);
    if old == store.sources.len() {
        return Ok(false);
    }
    write_store(&path, &store).map_err(|e| format!("无法更新来源记录：{e}"))?;
    Ok(true)
}

#[tauri::command]
pub async fn preview_local_server_release(
    state: State<'_, AppState>,
    origin: String,
    instance_id: String,
    manifest_path: String,
    channel: String,
    expected_revision: String,
) -> Result<ReleasePreview, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        preview_local_server_release_inner(
            &state,
            origin,
            instance_id,
            manifest_path,
            channel,
            expected_revision,
        )
    })
    .await
    .map_err(|_| "生成预览任务未能完成。".to_owned())?
    .map_err(|error| error.to_string())
}

fn preview_local_server_release_inner(
    state: &AppState,
    origin: String,
    instance_id: String,
    manifest_path: String,
    channel: String,
    expected_revision: String,
) -> Result<ReleasePreview> {
    let canonical = normalize_discovery_origin(&origin)?;
    let store = {
        let _guard = source_lock(state)?;
        read_store(&source_path(state)?)?
    };
    let trusted = store
        .sources
        .iter()
        .find(|item| item.origin == canonical)
        .ok_or_else(|| anyhow!("请先记住这个来源。"))?;
    let reference = ReleaseRef {
        channel,
        revision: expected_revision,
    };
    reference
        .validate()
        .context("渠道或预期 revision 格式无效")?;
    let path = PathBuf::from(manifest_path);
    reject_network_share(&path)?;
    let metadata = fs::symlink_metadata(&path).context("读取清单失败")?;
    anyhow::ensure!(
        !launcher_core::is_link_or_reparse(&metadata) && metadata.is_file(),
        "清单必须是普通本地文件"
    );
    anyhow::ensure!(metadata.len() <= MAX_MANIFEST_BYTES, "清单超过 2 MiB");
    let file = fs::File::open(&path)?;
    let opened_metadata = file.metadata()?;
    ensure!(
        opened_metadata.is_file() && !launcher_core::is_link_or_reparse(&opened_metadata),
        "manifest must be a regular file"
    );
    ensure!(
        opened_metadata.len() <= MAX_MANIFEST_BYTES,
        "清单超过 2 MiB"
    );
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_MANIFEST_BYTES + 1).read_to_end(&mut bytes)?;
    anyhow::ensure!(bytes.len() as u64 <= MAX_MANIFEST_BYTES, "清单超过 2 MiB");
    let root = preview_root(state, &instance_id)?;
    let managed = ManagedFileStore::snapshot(&root).context("无法只读读取归属记录")?;
    let plan = launcher_core::server_release::plan_server_release(
        &trusted.server_id,
        &reference,
        &bytes,
        &root,
        &managed,
        None,
    )
    .context("本地清单验证或预览失败")?;
    ensure!(
        trusted_server_id(state, &canonical)?.as_ref() == Some(&trusted.server_id),
        "预览期间来源已变化，请重新检测。"
    );
    ensure!(
        state.instance_by_id(&instance_id)?.game_root == root,
        "预览期间实例已变化，请重新选择。"
    );
    Ok(ReleasePreview {
        origin: canonical,
        server_id: trusted.server_id.clone(),
        channel: reference.channel.clone(),
        revision: reference.revision.clone(),
        // ReleaseManifest::verify binds the supplied bytes to this expected digest.
        manifest_sha256: reference.revision.clone(),
        diff: release_diff(plan, false),
        note: "本地预览，未验证远程发布",
    })
}

pub(crate) fn preview_root(state: &AppState, instance_id: &str) -> Result<PathBuf> {
    let root = {
        let registry = state
            .instances
            .read()
            .map_err(|_| anyhow!("实例列表暂不可用。"))?;
        let instance = registry.instance(instance_id).context("所选实例不存在。")?;
        ensure!(
            matches!(
                registry
                    .list()
                    .instances
                    .iter()
                    .find(|i| i.id == instance_id)
                    .map(|i| &i.install_state),
                Some(InstanceInstallState::Ready | InstanceInstallState::NeedsRepair)
            ),
            "实例当前不可预览（需要可识别的本地游戏目录）"
        );
        instance.game_root
    };
    launcher_core::paths::safe_destination_for_inspection(&root, "mods/.moss-preview-check")
        .context("实例目录不安全")?;
    Ok(root)
}

pub(crate) fn release_diff(
    plan: launcher_core::server_release::ServerReleasePlan,
    online: bool,
) -> ReleaseDiff {
    let needs_review = plan.needs_review();
    let update = plan.update;
    let entries_truncated = update
        .entries
        .iter()
        .filter(|entry| entry.change != UpdateChange::Unchanged)
        .count()
        > 500;
    ReleaseDiff {
        counts: ReleaseCounts {
            added: update.count(UpdateChange::Added),
            changed: update.count(UpdateChange::Changed),
            deleted: update.count(UpdateChange::Deleted),
            user_modified: update.count(UpdateChange::UserModified),
            extra: update.count(UpdateChange::Extra),
            conflict: update.count(UpdateChange::Conflict),
            unchanged: update.count(UpdateChange::Unchanged),
        },
        needs_review,
        entries_truncated,
        entries: update
            .entries
            .into_iter()
            .filter(|e| e.change != UpdateChange::Unchanged)
            .take(500)
            .map(|e| ReleasePreviewEntry {
                relative_path: e.relative_path,
                change: e.change,
                reason: if online { String::new() } else { e.reason },
            })
            .collect(),
    }
}

fn reject_network_share(path: &Path) -> Result<()> {
    let text = path.to_string_lossy();
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        ensure!(
            !text.starts_with("\\\\") && !text.starts_with("//"),
            "不接受网络共享路径"
        );
        if let Some(std::path::Component::Prefix(prefix)) = path.components().next() {
            let drive_root = match prefix.kind() {
                std::path::Prefix::Disk(drive) | std::path::Prefix::VerbatimDisk(drive) => {
                    format!("{}:\\", drive as char)
                }
                _ => String::new(),
            };
            if !drive_root.is_empty() {
                let wide_root: Vec<u16> = std::ffi::OsStr::new(&drive_root)
                    .encode_wide()
                    .chain(Some(0))
                    .collect();
                let drive_type = unsafe {
                    windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(wide_root.as_ptr())
                };
                ensure!(
                    drive_type != windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE,
                    "不接受网络映射驱动器中的清单"
                );
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = text;
    }
    ensure!(path.is_absolute(), "清单路径必须是绝对路径");
    ensure!(
        !path
            .components()
            .any(|component| matches!(component, std::path::Component::ParentDir)),
        "清单路径不能包含上级目录组件"
    );
    for ancestor in path.ancestors() {
        let metadata = fs::symlink_metadata(ancestor)
            .with_context(|| format!("inspect manifest path {}", ancestor.display()))?;
        ensure!(
            !launcher_core::is_link_or_reparse(&metadata),
            "清单路径包含符号链接或重解析点"
        );
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn temp_path(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "moss-l2-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn corrupt_source_store_is_preserved_and_refuses_recreation() {
        let root = temp_path("corrupt-store");
        fs::create_dir_all(&root).unwrap();
        let path = root.join(STORE_FILE);
        fs::write(&path, b"{broken").unwrap();
        assert!(read_store(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{broken");
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn source_records_are_isolated_by_origin_and_revoke_only_one_record() {
        let root = temp_path("source-scopes");
        fs::create_dir_all(&root).unwrap();
        let path = root.join(STORE_FILE);
        let first = TrustedServerSource {
            origin: "https://example.test".into(),
            server_id: "7ce348fb-b8b9-4253-9e37-7a54f52f9130".into(),
        };
        let mut second = first.clone();
        second.origin = "https://example.test:444".into();
        let mut store = SourceStore {
            version: STORE_VERSION,
            sources: vec![first.clone(), second.clone()],
        };
        write_store(&path, &store).unwrap();
        let loaded = read_store(&path).unwrap();
        assert_eq!(loaded.sources.len(), 2);
        assert_ne!(loaded.sources[0].origin, loaded.sources[1].origin);
        store.sources.retain(|source| source.origin != first.origin);
        write_store(&path, &store).unwrap();
        let loaded = read_store(&path).unwrap();
        assert_eq!(loaded.sources, vec![second]);
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn release_preview_inputs_reject_invalid_channel_digest_and_traversal() {
        let root = temp_path("manifest-inputs");
        fs::create_dir_all(&root).unwrap();
        assert!(reject_network_share(Path::new("relative.json")).is_err());
        let outside = root.join("manifest.json");
        fs::write(&outside, b"{}").unwrap();
        assert!(reject_network_share(&outside).is_ok());
        #[cfg(windows)]
        assert!(reject_network_share(Path::new(r"\\localhost\share\manifest.json")).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = root.join("linked.json");
            symlink(&outside, &link).unwrap();
            assert!(reject_network_share(&link).is_err());
        }
        #[cfg(windows)]
        {
            let link = root.join("linked.json");
            if std::os::windows::fs::symlink_file(&outside, &link).is_ok() {
                assert!(reject_network_share(&link).is_err());
            }
        }
        let traversal = if cfg!(windows) {
            PathBuf::from("C:\\safe\\..\\escape.json")
        } else {
            PathBuf::from("/safe/../escape.json")
        };
        assert!(reject_network_share(&traversal).is_err());
        let reference = ReleaseRef {
            channel: "../stable".into(),
            revision: "a".repeat(64),
        };
        assert!(reference.validate().is_err());
        let reference = ReleaseRef {
            channel: "stable".into(),
            revision: "A".repeat(64),
        };
        assert!(reference.validate().is_err());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn saved_server_identity_is_used_when_requested_identity_is_missing_and_mismatch_is_blocked() {
        let saved = "7ce348fb-b8b9-4253-9e37-7a54f52f9130".to_owned();
        assert_eq!(
            bind_discovery_identity(Some(saved.clone()), None).unwrap(),
            Some(saved.clone())
        );
        assert!(
            bind_discovery_identity(
                Some(saved.clone()),
                Some("aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".into())
            )
            .is_err()
        );
        assert_eq!(
            bind_discovery_identity(None, Some(saved.clone())).unwrap(),
            Some(saved)
        );
    }

    #[test]
    fn confirmation_tokens_are_bound_single_use_and_expire() {
        let root = temp_path("confirmations");
        fs::create_dir_all(&root).unwrap();
        let install_root = root.join("minecraft");
        let manager =
            crate::instances::InstanceManager::load(install_root.clone(), "localhost").unwrap();
        let accounts =
            launcher_core::ServerAccountStore::load(root.join("server-accounts.json")).unwrap();
        let state = AppState::new(install_root, root.join("java"), manager, accounts);
        let id = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
        begin_confirmation(&state, "once".into(), "https://example.test".into()).unwrap();
        complete_confirmation(&state, "once", id.into());
        assert!(consume_confirmation(&state, "once", "https://example.test", id).is_ok());
        assert!(consume_confirmation(&state, "once", "https://example.test", id).is_err());
        begin_confirmation(
            &state,
            "older-request".into(),
            "https://example.test".into(),
        )
        .unwrap();
        begin_confirmation(
            &state,
            "newer-request".into(),
            "https://example.test".into(),
        )
        .unwrap();
        complete_confirmation(&state, "older-request", id.into());
        complete_confirmation(&state, "newer-request", id.into());
        assert!(consume_confirmation(&state, "older-request", "https://example.test", id).is_err());
        assert!(consume_confirmation(&state, "newer-request", "https://example.test", id).is_ok());
        begin_confirmation(&state, "wrong-origin".into(), "https://example.test".into()).unwrap();
        complete_confirmation(&state, "wrong-origin", id.into());
        assert!(
            consume_confirmation(&state, "wrong-origin", "https://example.test:444", id).is_err()
        );
        begin_confirmation(&state, "expired".into(), "https://example.test".into()).unwrap();
        complete_confirmation(&state, "expired", id.into());
        {
            let mut pending = state.pending_source_confirmations.lock().unwrap();
            pending.last_mut().unwrap().expires_at = Instant::now() - Duration::from_secs(1);
        }
        assert!(consume_confirmation(&state, "expired", "https://example.test", id).is_err());
        let _ = fs::remove_dir_all(root);
    }

    pub(crate) fn tree_snapshot(root: &Path) -> std::collections::BTreeMap<PathBuf, Vec<u8>> {
        fn visit(
            root: &Path,
            current: &Path,
            output: &mut std::collections::BTreeMap<PathBuf, Vec<u8>>,
        ) {
            let Ok(entries) = fs::read_dir(current) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let relative = path.strip_prefix(root).unwrap().to_path_buf();
                if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                    output.insert(relative, Vec::new());
                    visit(root, &path, output);
                } else if entry.file_type().is_ok_and(|kind| kind.is_file()) {
                    output.insert(relative, fs::read(path).unwrap());
                }
            }
        }
        let mut output = std::collections::BTreeMap::new();
        visit(root, root, &mut output);
        output
    }

    #[test]
    fn preview_planner_leaves_entire_instance_tree_and_ownership_bytes_untouched() {
        use mossbridge_protocol::v2::release::{ReleaseFile, ReleaseManifest};

        let root = temp_path("preview-zero-write");
        let install = root.join("minecraft");
        let mut manager =
            crate::instances::InstanceManager::load(install.clone(), "localhost").unwrap();
        let request = serde_json::from_value(serde_json::json!({
            "name":"Preview test", "autoJoin":false, "minecraftVersion":"1.21.1", "isolation":"modded"
        })).unwrap();
        let instance_id = manager.create(&request).unwrap().id;
        let accounts = launcher_core::ServerAccountStore::load(root.join("accounts.json")).unwrap();
        let state = AppState::new(install, root.join("java"), manager, accounts);
        let instance = state.instance_by_id(&instance_id).unwrap();
        let game_root = instance.game_root;
        let version = instance.runtime_root.join("versions/1.21.1");
        fs::create_dir_all(&version).unwrap();
        fs::write(version.join("1.21.1.json"), b"{").unwrap();
        fs::create_dir_all(game_root.join("mods")).unwrap();
        fs::write(game_root.join("mods/existing.jar"), b"user-edit").unwrap();
        fs::write(game_root.join("options.txt"), b"user options").unwrap();
        let id = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
        let owner = format!("server:v2:{id}:stable");
        let managed = ManagedFileStore {
            files: vec![launcher_core::ManagedFileRecord {
                relative_path: "mods/existing.jar".into(),
                source: "v2:old".into(),
                owner,
                expected_sha256: "a".repeat(64),
                applied_sha256: "a".repeat(64),
                updated_at: 1,
                protection: launcher_core::FileProtection::Managed,
            }],
            ..ManagedFileStore::default()
        };
        let sidecar = game_root.join(launcher_core::MANAGED_FILES_RELATIVE_PATH);
        fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        fs::write(&sidecar, serde_json::to_vec_pretty(&managed).unwrap()).unwrap();
        let manifest = ReleaseManifest {
            protocol_version: 2,
            server_id: id.into(),
            channel: "stable".into(),
            pack_version: "2".into(),
            minecraft: "1.21.1".into(),
            loader: None,
            files: vec![ReleaseFile {
                path: "mods/new.jar".into(),
                sha256: "b".repeat(64),
                size: 7,
            }],
        };
        let (reference, bytes) = manifest.encode().unwrap();
        let file = root.join("fixture.json");
        fs::write(&file, &bytes).unwrap();
        let origin = "https://preview.example.test";
        write_store(
            &source_path(&state).unwrap(),
            &SourceStore {
                version: STORE_VERSION,
                sources: vec![TrustedServerSource {
                    origin: origin.into(),
                    server_id: id.into(),
                }],
            },
        )
        .unwrap();
        let before = tree_snapshot(&root);
        let sidecar_before = fs::read(&sidecar).unwrap();
        let snapshot = ManagedFileStore::snapshot(&game_root).unwrap();
        let preview = launcher_core::server_release::plan_server_release(
            id, &reference, &bytes, &game_root, &snapshot, None,
        )
        .unwrap();
        assert!(preview.needs_review());
        let run = |instance: &str, digest: &str| {
            preview_local_server_release_inner(
                &state,
                origin.into(),
                instance.into(),
                file.to_string_lossy().into_owned(),
                "stable".into(),
                digest.into(),
            )
        };
        assert!(run("missing", &reference.revision).is_err());
        assert!(run(&instance_id, &"0".repeat(64)).is_err());
        let actual = run(&instance_id, &reference.revision).unwrap();
        assert!(actual.diff.needs_review);
        assert_eq!(actual.diff.counts.added, 1);
        assert_eq!(actual.server_id, id);
        assert_eq!(tree_snapshot(&root), before);
        assert_eq!(fs::read(sidecar).unwrap(), sidecar_before);
        let _ = fs::remove_dir_all(root);
    }
}
