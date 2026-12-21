use crate::LoaderRef;
use crate::download::{
    self, DownloadItem, DownloadResourceKind, DownloadSource, DownloadSourceKind,
    classify_task_error,
};
use crate::http;
use crate::integrity::{IntegrityCache, IntegrityCheck, IntegrityMode};
use crate::ownership::{
    DesiredManagedFile, ManagedFileStore, UpdateChange, UpdateOptions, UpdatePlan,
    build_update_plan,
};
use crate::plan::{InstallPlan, InstallStep, InstallStepKind, PlanError};
use crate::server_status::parse_server_address;
use crate::task::{
    CancelToken, TaskContext, TaskErrorCode, TaskRegistry, is_cancelled_error, task_failure,
};
use crate::transaction::{ExpectedPath, FileTransaction};
use anyhow::{Context, Result, bail};
use mossbridge_protocol::{
    ManifestSide as SyncFileSide, ServerFile as UpdateFile, ServerManifest as UpdateManifest,
};
use reqwest::{Url, redirect::Policy};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use std::time::{Duration, Instant};

const MAX_MANIFEST_BYTES: usize = 2 * 1024 * 1024;
const MANIFEST_REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const MANIFEST_PROBE_BUDGET: Duration = Duration::from_secs(5);
const UPDATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(30 * 60);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSyncStatus {
    pub supported: bool,
    pub game_root: Option<String>,
    pub manifest_url: Option<String>,
    pub insecure_transport: bool,
    pub name: Option<String>,
    pub pack_version: Option<String>,
    pub revision: Option<String>,
    pub minecraft: Option<String>,
    pub loader: Option<LoaderRef>,
    pub auto_join: Option<bool>,
    pub file_count: usize,
    pub missing_files: usize,
    pub mismatched_files: usize,
    pub update_bytes: u64,
}

impl ServerSyncStatus {
    fn unsupported(game_root: &Path) -> Self {
        Self {
            supported: false,
            game_root: Some(game_root.to_string_lossy().into_owned()),
            manifest_url: None,
            insecure_transport: false,
            name: None,
            pack_version: None,
            revision: None,
            minecraft: None,
            loader: None,
            auto_join: None,
            file_count: 0,
            missing_files: 0,
            mismatched_files: 0,
            update_bytes: 0,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSyncApplied {
    pub repaired_files: usize,
    pub recovered_transactions: usize,
    pub revision: String,
    pub updated_files: usize,
    pub skipped_files: usize,
    pub downloaded_bytes: u64,
    pub deleted_files: usize,
    pub protected_files: usize,
    pub conflict_files: usize,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSyncProgress {
    pub current: usize,
    pub total: usize,
    pub path: String,
    pub completed_bytes: u64,
    pub total_bytes: u64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSyncOperation {
    pub relative_path: String,
    pub change: UpdateChange,
    pub reason: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerSyncPlan {
    pub supported: bool,
    pub game_root: String,
    pub manifest_url: Option<String>,
    pub revision: Option<String>,
    pub additions: usize,
    pub changes: usize,
    pub deletions: usize,
    pub protected_files: usize,
    pub conflict_files: usize,
    pub extra_files: usize,
    pub download_bytes: u64,
    pub operations: Vec<ServerSyncOperation>,
}

impl ServerSyncPlan {
    fn unsupported(game_root: &Path) -> Self {
        Self {
            supported: false,
            game_root: game_root.to_string_lossy().into_owned(),
            manifest_url: None,
            revision: None,
            additions: 0,
            changes: 0,
            deletions: 0,
            protected_files: 0,
            conflict_files: 0,
            extra_files: 0,
            download_bytes: 0,
            operations: Vec::new(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct FileCheck {
    missing: usize,
    mismatched: usize,
    update_bytes: u64,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LocalFileState {
    Missing,
    Mismatched,
    Current,
}

pub fn check_server_sync(server: &str, game_root: &Path) -> Result<ServerSyncStatus> {
    check_server_sync_with_manifest(server, game_root, None)
}

pub fn check_server_sync_with_manifest(
    server: &str,
    game_root: &Path,
    manifest_override: Option<&str>,
) -> Result<ServerSyncStatus> {
    let Some((manifest, url)) = resolve_manifest(server, manifest_override)? else {
        return Ok(ServerSyncStatus::unsupported(game_root));
    };
    let check = inspect_local_files(&manifest.files, game_root)?;
    Ok(ServerSyncStatus {
        supported: true,
        game_root: Some(game_root.to_string_lossy().into_owned()),
        insecure_transport: Url::parse(&url).is_ok_and(|url| url.scheme() == "http"),
        manifest_url: Some(url),
        name: Some(manifest.name),
        pack_version: Some(manifest.pack_version),
        revision: Some(manifest.revision),
        minecraft: manifest.minecraft,
        loader: manifest.loader,
        auto_join: manifest.auto_join,
        file_count: manifest.files.len(),
        missing_files: check.missing,
        mismatched_files: check.mismatched,
        update_bytes: check.update_bytes,
    })
}

/// Resolves the server manifest and computes the same ownership-aware update
/// plan used by the writer, without creating files or opening a transaction.
/// This is intentionally separate from `check_server_sync`: the regular
/// periodic status check must not hash every managed file twice.
pub fn plan_server_sync(
    server: &str,
    game_root: &Path,
    manifest_override: Option<&str>,
) -> Result<ServerSyncPlan> {
    plan_server_sync_with_cancel(server, game_root, manifest_override, &CancelToken::new())
}

pub fn plan_server_sync_with_cancel(
    server: &str,
    game_root: &Path,
    manifest_override: Option<&str>,
    cancel: &CancelToken,
) -> Result<ServerSyncPlan> {
    let Some((manifest, manifest_url)) = resolve_manifest(server, manifest_override)? else {
        return Ok(ServerSyncPlan::unsupported(game_root));
    };
    let game_root = std::path::absolute(game_root)
        .with_context(|| format!("resolve game directory {}", game_root.display()))?;
    let client_files = manifest
        .files
        .iter()
        .filter(|file| file.side != SyncFileSide::Server)
        .cloned()
        .collect::<Vec<_>>();
    let SyncInputs { update_plan, .. } =
        build_server_sync_update_plan(server, &game_root, &manifest_url, &client_files, cancel)?;

    let file_sizes = client_files
        .iter()
        .map(|file| (file.path.to_ascii_lowercase(), file.size))
        .collect::<std::collections::BTreeMap<_, _>>();
    let mut download_bytes = 0_u64;
    for entry in &update_plan.entries {
        if matches!(entry.change, UpdateChange::Added | UpdateChange::Changed) {
            download_bytes = download_bytes.saturating_add(
                file_sizes
                    .get(&entry.relative_path.to_ascii_lowercase())
                    .copied()
                    .unwrap_or_default(),
            );
        }
    }
    let operations = update_plan
        .entries
        .iter()
        .filter(|entry| entry.change != UpdateChange::Unchanged)
        .map(|entry| ServerSyncOperation {
            relative_path: entry.relative_path.clone(),
            change: entry.change,
            reason: entry.reason.clone(),
        })
        .collect::<Vec<_>>();

    Ok(ServerSyncPlan {
        supported: true,
        game_root: game_root.to_string_lossy().into_owned(),
        manifest_url: Some(manifest_url),
        revision: Some(manifest.revision),
        additions: update_plan.count(UpdateChange::Added),
        changes: update_plan.count(UpdateChange::Changed),
        deletions: update_plan.count(UpdateChange::Deleted),
        protected_files: update_plan.count(UpdateChange::UserModified)
            + update_plan.count(UpdateChange::Extra),
        conflict_files: update_plan.count(UpdateChange::Conflict),
        extra_files: update_plan.count(UpdateChange::Extra),
        download_bytes,
        operations,
    })
}

pub fn apply_server_sync(
    server: &str,
    game_root: &Path,
    manifest_override: Option<&str>,
) -> Result<ServerSyncApplied> {
    let registry = TaskRegistry::new(1);
    let run = registry.start("server-sync");
    let context = run.context();
    let result =
        apply_server_sync_with_context(server, game_root, manifest_override, &context, |_| {});
    match &result {
        Ok(_) => run.complete(),
        Err(error) if is_cancelled_error(error) => run.cancelled(),
        Err(error) => run.fail(classify_task_error(error), format!("{error:#}")),
    }
    result
}

pub fn apply_server_sync_with_context<F>(
    server: &str,
    game_root: &Path,
    manifest_override: Option<&str>,
    context: &TaskContext,
    progress: F,
) -> Result<ServerSyncApplied>
where
    F: FnMut(ServerSyncProgress) + Send + 'static,
{
    apply_with_checkpoint(
        server,
        game_root,
        manifest_override,
        context,
        || Ok(()),
        progress,
    )
}

/// Run the checkpoint after recovery and planning, before any mod is replaced.
pub fn apply_with_checkpoint<F>(
    server: &str,
    game_root: &Path,
    manifest_override: Option<&str>,
    context: &TaskContext,
    before_mod_change: impl FnOnce() -> Result<()>,
    progress: F,
) -> Result<ServerSyncApplied>
where
    F: FnMut(ServerSyncProgress) + Send + 'static,
{
    let Some((manifest, manifest_url)) = resolve_manifest(server, manifest_override)? else {
        bail!("server does not advertise a Moss update manifest");
    };
    context.check_cancelled()?;
    context.set_phase("detect");

    let base_url = Url::parse(&manifest_url).context("invalid manifest URL")?;
    let client = http::server_client(
        &base_url,
        UPDATE_REQUEST_TIMEOUT,
        http::safe_redirect_policy(10),
    )?;
    crate::paths::safe_absolute_directory(game_root)
        .with_context(|| format!("create game directory {}", game_root.display()))?;
    let game_root = dunce::canonicalize(game_root)
        .with_context(|| format!("resolve game directory {}", game_root.display()))?;
    let recovered =
        FileTransaction::recover(&game_root).context("recover interrupted server sync")?;
    if recovered > 0 {
        eprintln!("recovered {recovered} interrupted server sync transaction(s)");
    }
    let client_files = manifest
        .files
        .iter()
        .filter(|file| file.side != SyncFileSide::Server)
        .cloned()
        .collect::<Vec<_>>();
    let client_file_count = client_files.len();
    let SyncInputs {
        update_plan,
        managed_store,
        managed_owner,
        repairs,
    } = build_server_sync_update_plan(
        server,
        &game_root,
        &manifest_url,
        &client_files,
        &context.cancel_token(),
    )?;
    let repaired_files = repairs.len();
    let protected_files =
        update_plan.count(UpdateChange::UserModified) + update_plan.count(UpdateChange::Extra);
    let conflict_files = update_plan.count(UpdateChange::Conflict);
    let mut updates = Vec::new();
    for file in client_files {
        context.check_cancelled()?;
        let Some(entry) = update_plan.entries_for(&file.path) else {
            bail!(
                "server manifest file is missing from the update plan: {}",
                file.path
            );
        };
        if !matches!(entry.change, UpdateChange::Added | UpdateChange::Changed) {
            continue;
        }
        let download_url = base_url
            .join(&file.url)
            .with_context(|| format!("invalid download URL for {}", file.path))?;
        let destination = crate::paths::safe_destination(&game_root, &file.path)?;
        updates.push((file, download_url, destination));
    }

    let total_bytes = updates
        .iter()
        .try_fold(0_u64, |total, (file, _, _)| total.checked_add(file.size))
        .context("server sync byte count overflow")?;
    context.set_bytes(0, total_bytes);

    if update_plan.entries.iter().any(|e| {
        matches!(
            e.change,
            UpdateChange::Added | UpdateChange::Changed | UpdateChange::Deleted
        ) && e
            .relative_path
            .split('/')
            .next()
            .is_some_and(|p| p.eq_ignore_ascii_case("mods"))
    }) {
        before_mod_change()?;
        context.check_cancelled()?;
    }

    let transaction = Arc::new(Mutex::new(Some(FileTransaction::new(
        &game_root,
        "server-sync",
    )?)));
    let update_plan = Arc::new(update_plan);
    let aggregate_bytes = Arc::new(AtomicU64::new(0));
    let progress = Arc::new(Mutex::new(progress));
    let total_steps = updates.len() as u64 + 4;
    let update_count = updates.len();
    context.set_steps(0, total_steps);
    context.set_phase("preparing");

    let mut plan = InstallPlan::new("server-sync").add_step(InstallStep::new(
        "detect",
        InstallStepKind::Detect,
        std::iter::empty::<String>(),
        {
            let context = context.clone();
            move |_| {
                context.check_cancelled()?;
                context.set_steps(1, total_steps);
                context.set_phase("downloading");
                Ok(())
            }
        },
    ));

    let mut dependency = "detect".to_string();
    let mut verified_files = Vec::with_capacity(updates.len());
    for (index, (file, download_url, destination)) in updates.into_iter().enumerate() {
        let step_id = format!("download-{index:05}");
        verified_files.push((
            file.path.clone(),
            destination.clone(),
            file.size,
            file.sha256.clone(),
        ));
        let step_context = context.clone();
        let step_progress = Arc::clone(&progress);
        let step_transaction = Arc::clone(&transaction);
        let step_plan = Arc::clone(&update_plan);
        let step_bytes = Arc::clone(&aggregate_bytes);
        let step_root = game_root.clone();
        let step_client = if download_url.origin() == base_url.origin() {
            client.clone()
        } else {
            http::client_with_timeout(UPDATE_REQUEST_TIMEOUT)?
        };
        let step_file_count = client_file_count;
        let step_path = file.path.clone();
        let previous_dependency = dependency.clone();
        dependency = step_id.clone();
        let item = DownloadItem::new(&step_root, &file.path, DownloadResourceKind::ServerFile)
            .with_size(file.size)
            .with_sha256(file.sha256.clone())
            .with_timeout(UPDATE_REQUEST_TIMEOUT)
            .with_max_bytes(file.size)
            .with_retries(2)
            .with_source(DownloadSource::new(
                download_url.as_str(),
                DownloadSourceKind::Server,
            ));
        plan = plan.add_step(InstallStep::new(
            &step_id,
            InstallStepKind::Download,
            [previous_dependency],
            move |step| {
                step.check_cancelled()?;
                step_plan
                    .validate_write(&step_path, &step_root, &step.task().cancel_token())
                    .map_err(|error| {
                        task_failure(
                            TaskErrorCode::Security,
                            format!("server file changed before download commit: {error:#}"),
                        )
                    })?;
                {
                    let mut transaction = step_transaction
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let expected = step_plan
                        .entries_for(&step_path)
                        .and_then(|entry| {
                            entry
                                .existing
                                .as_ref()
                                .filter(|_| entry.change == UpdateChange::Changed)
                        })
                        .map_or(ExpectedPath::Absent, |record| {
                            ExpectedPath::FileSha256(record.applied_sha256.clone())
                        });
                    transaction
                        .as_mut()
                        .context("server sync transaction is closed")?
                        .prepare_path_verified(&destination, expected)?;
                }
                let cancel = step.task().cancel_token();
                let attempt_bytes = Arc::new(AtomicU64::new(0));
                let progress_context = step_context.clone();
                let progress_bytes = Arc::clone(&step_bytes);
                let progress_attempt = Arc::clone(&attempt_bytes);
                let progress_sink = Arc::clone(&step_progress);
                download::download(&step_client, &item, &cancel, |update| {
                    let previous = progress_attempt.swap(update.completed_bytes, Ordering::SeqCst);
                    if update.completed_bytes >= previous {
                        progress_bytes
                            .fetch_add(update.completed_bytes - previous, Ordering::SeqCst);
                    } else {
                        progress_bytes
                            .fetch_sub(previous - update.completed_bytes, Ordering::SeqCst);
                    }
                    let completed = progress_bytes.load(Ordering::SeqCst);
                    progress_context.set_bytes(completed, total_bytes);
                    if let Ok(mut sink) = progress_sink.lock() {
                        sink(ServerSyncProgress {
                            current: index,
                            total: step_file_count,
                            path: step_path.clone(),
                            completed_bytes: completed,
                            total_bytes,
                        });
                    }
                })
                .map_err(|error| {
                    let code = error.code();
                    let message = if code == TaskErrorCode::Cancelled {
                        "server sync was cancelled".to_string()
                    } else {
                        format!("{error}")
                    };
                    task_failure(code, message)
                })?;
                step_context.set_steps((index + 2) as u64, total_steps);
                if let Ok(mut sink) = step_progress.lock() {
                    sink(ServerSyncProgress {
                        current: index + 1,
                        total: step_file_count,
                        path: step_path.clone(),
                        completed_bytes: step_bytes.load(Ordering::SeqCst),
                        total_bytes,
                    });
                }
                step.set_progress((index + 1) as u64, step_file_count as u64);
                Ok(())
            },
        ));
    }

    let deleted_files = Arc::new(AtomicU64::new(0));
    let delete_context = context.clone();
    let delete_transaction = Arc::clone(&transaction);
    let delete_plan = Arc::clone(&update_plan);
    let delete_count = Arc::clone(&deleted_files);
    let delete_dependency = dependency.clone();
    let delete_root = game_root.clone();
    plan = plan.add_step(InstallStep::new(
        "apply-deletions",
        InstallStepKind::Apply,
        [delete_dependency],
        move |step| {
            step.check_cancelled()?;
            delete_context.set_phase("applying");
            let mut transaction = delete_transaction
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let transaction = transaction
                .as_mut()
                .context("server sync transaction is closed")?;
            for entry in delete_plan.deletions() {
                step.check_cancelled()?;
                delete_plan
                    .validate_deletion(entry, &delete_root, &step.task().cancel_token())
                    .map_err(|error| {
                        task_failure(
                            TaskErrorCode::Security,
                            format!("server file changed before deletion: {error:#}"),
                        )
                    })?;
                let destination =
                    crate::paths::safe_destination(&delete_root, &entry.relative_path)?;
                match fs::symlink_metadata(&destination) {
                    Ok(metadata)
                        if metadata.is_file() && !crate::paths::is_link_or_reparse(&metadata) =>
                    {
                        transaction.prepare_path(&destination)?;
                        delete_count.fetch_add(1, Ordering::SeqCst);
                    }
                    Ok(_) => {
                        return Err(task_failure(
                            TaskErrorCode::Io,
                            format!(
                                "managed server path is not a regular file: {}",
                                destination.display()
                            ),
                        ));
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).with_context(|| {
                            format!("inspect managed server file {}", destination.display())
                        });
                    }
                }
            }
            delete_context.set_steps((update_count + 2) as u64, total_steps);
            Ok(())
        },
    ));

    let verified_files = Arc::new(verified_files);
    let verify_dependency = "apply-deletions".to_string();
    let verify_context = context.clone();
    let verify_files = Arc::clone(&verified_files);
    plan = plan.add_step(InstallStep::new(
        "verify",
        InstallStepKind::Verify,
        [verify_dependency],
        move |step| {
            step.check_cancelled()?;
            verify_context.set_phase("verifying");
            for (index, (relative, path, size, expected)) in verify_files.iter().enumerate() {
                step.check_cancelled()?;
                let metadata = fs::symlink_metadata(path)
                    .with_context(|| format!("inspect {}", path.display()))?;
                if !metadata.file_type().is_file() || metadata.len() != *size {
                    return Err(task_failure(
                        TaskErrorCode::HashMismatch,
                        format!("verified file has an unexpected size: {}", path.display()),
                    ));
                }
                let actual =
                    download::hash_file_sha256_with_cancel(path, &step.task().cancel_token())?;
                if !actual.eq_ignore_ascii_case(expected) {
                    return Err(task_failure(
                        TaskErrorCode::HashMismatch,
                        format!("verified file has an unexpected digest: {}", path.display()),
                    ));
                }
                // Only accept a truncated copy of the very same artifact. A mismatch
                // aborts the transaction, restoring the original local bytes.
                if let Some((length, old_hash)) = repairs.get(relative) {
                    let mut input = fs::File::open(path)?.take(*length);
                    let mut hash = Sha256::new();
                    let mut buffer = [0; 65536];
                    loop {
                        step.check_cancelled()?;
                        let n = input.read(&mut buffer)?;
                        if n == 0 {
                            break;
                        }
                        hash.update(&buffer[..n]);
                    }
                    if hex::encode(hash.finalize()) != *old_hash {
                        bail!("本地模组 {relative} 与原版内容不同，已撤销修复并保留本地文件");
                    }
                }
                step.set_progress((index + 1) as u64, verify_files.len() as u64);
            }
            verify_context.set_steps((verify_files.len() as u64) + 3, total_steps);
            Ok(())
        },
    ));

    let commit_transaction = Arc::clone(&transaction);
    let commit_context = context.clone();
    let commit_plan = Arc::clone(&update_plan);
    let commit_store = managed_store.clone();
    let commit_owner = managed_owner.clone();
    let commit_root = game_root.clone();
    plan = plan.add_step(InstallStep::new(
        "commit",
        InstallStepKind::Commit,
        ["verify"],
        move |step| {
            step.check_cancelled()?;
            commit_context.set_phase("committing");
            let transaction = commit_transaction
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .context("server sync transaction is closed")?;
            let mut transaction = transaction;
            let mut next_store = commit_plan.finalize_store(
                &commit_root,
                &commit_store,
                &commit_owner,
                &step.task().cancel_token(),
            )?;
            next_store.persist_in_transaction(&commit_root, &mut transaction)?;
            transaction.commit()?;
            commit_context.set_steps(total_steps, total_steps);
            commit_context.set_phase("completed");
            Ok(())
        },
    ));

    match plan.run(context) {
        Ok(_) => {}
        Err(PlanError::Cancelled(_)) => {
            return Err(task_failure(
                TaskErrorCode::Cancelled,
                "server sync was cancelled",
            ));
        }
        Err(PlanError::Execution(failure)) if failure.code == TaskErrorCode::Cancelled => {
            return Err(task_failure(
                TaskErrorCode::Cancelled,
                "server sync was cancelled",
            ));
        }
        Err(PlanError::Execution(failure)) => {
            return Err(task_failure(failure.code, failure.message));
        }
        Err(error) => return Err(anyhow::Error::new(error)),
    }

    let updated_files = update_count;
    let downloaded_bytes = aggregate_bytes.load(Ordering::SeqCst);
    let mut integrity_cache = IntegrityCache::load(&game_root);
    for (relative_path, _, _, sha256) in verified_files.iter() {
        if let Err(error) = integrity_cache.record_verified(relative_path, sha256) {
            eprintln!("could not update integrity cache for {relative_path}: {error:#}");
        }
    }
    if let Err(error) = integrity_cache.save() {
        eprintln!("could not save integrity cache: {error:#}");
    }

    Ok(ServerSyncApplied {
        repaired_files,
        recovered_transactions: recovered,
        revision: manifest.revision,
        updated_files,
        skipped_files: client_file_count.saturating_sub(updated_files),
        downloaded_bytes,
        deleted_files: deleted_files.load(Ordering::SeqCst) as usize,
        protected_files,
        conflict_files,
    })
}

struct SyncInputs {
    update_plan: UpdatePlan,
    managed_store: ManagedFileStore,
    managed_owner: String,
    repairs: HashMap<String, (u64, String)>,
}

fn build_server_sync_update_plan(
    server: &str,
    game_root: &Path,
    manifest_url: &str,
    client_files: &[UpdateFile],
    cancel: &CancelToken,
) -> Result<SyncInputs> {
    let managed_owner = server_sync_owner(server)?;
    let managed_load =
        ManagedFileStore::load_or_recover(game_root).context("load managed file records")?;
    if let Some(warning) = managed_load.warning.as_deref() {
        eprintln!("{warning}");
    }
    let desired = client_files
        .iter()
        .map(|file| {
            DesiredManagedFile::new(
                &file.path,
                manifest_url,
                &managed_owner,
                Some(file.sha256.clone()),
            )
        })
        .collect::<Vec<_>>();
    let mut update_plan = build_update_plan(
        game_root,
        &managed_load.store,
        &desired,
        &UpdateOptions::default(),
        &managed_owner,
        cancel,
    )?;
    let sizes: HashMap<_, _> = client_files
        .iter()
        .map(|f| (f.path.as_str(), f.size))
        .collect();
    let mut repairs = HashMap::new();
    for entry in &mut update_plan.entries {
        let path = &entry.relative_path;
        if entry.change != UpdateChange::UserModified
            || !path.starts_with("mods/")
            || !path.ends_with(".jar")
            || path.matches('/').count() != 1
        {
            continue;
        }
        let Some(record) = entry.existing.as_mut() else {
            continue;
        };
        if record.owner != managed_owner
            || record.protection != crate::ownership::FileProtection::Managed
            || record.expected_sha256 != record.applied_sha256
            || entry.desired.as_ref().and_then(|d| d.sha256.as_ref())
                != Some(&record.expected_sha256)
        {
            continue;
        }
        let local = crate::paths::safe_destination_for_inspection(game_root, path)?;
        let meta = fs::symlink_metadata(&local)?;
        if !meta.is_file()
            || crate::paths::is_link_or_reparse(&meta)
            || meta.len() >= sizes.get(path.as_str()).copied().unwrap_or_default()
        {
            continue;
        }
        if meta.len() > 0 {
            let mut header = [0; 4];
            if fs::File::open(&local)?.read_exact(&mut header).is_err()
                || header != *b"PK\x03\x04"
                || zip::ZipArchive::new(fs::File::open(&local)?).is_ok()
            {
                continue;
            }
        }
        // This is the in-memory mutation anchor only. The persisted record stays
        // unchanged until both the complete file and its prefix are verified.
        let digest = download::hash_file_sha256_with_cancel(&local, cancel)?;
        repairs.insert(path.clone(), (meta.len(), digest.clone()));
        record.applied_sha256 = digest;
        entry.change = UpdateChange::Changed;
        entry.reason = "修复截断的受管模组，校验原有内容后提交".into();
    }
    Ok(SyncInputs {
        update_plan,
        managed_store: managed_load.store,
        managed_owner,
        repairs,
    })
}

fn server_sync_owner(server: &str) -> Result<String> {
    let (host, port) = parse_server_address(server).context("invalid server address")?;
    Ok(format!("server:{}:{port}", host.to_ascii_lowercase()))
}

fn resolve_manifest(
    server: &str,
    manifest_override: Option<&str>,
) -> Result<Option<(UpdateManifest, String)>> {
    let (host, port) = parse_server_address(server)?;
    let started = Instant::now();
    if let Some(override_url) = manifest_override
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        let url = Url::parse(override_url)
            .with_context(|| format!("invalid manifest override: {override_url}"))?;
        if !manifest_url_allowed(&url) {
            bail!(
                "服务器清单必须使用 HTTPS；仅本机回环地址允许 HTTP：{}",
                url.as_str()
            );
        }
    }

    for url in manifest_candidates(&host, port, manifest_override) {
        let remaining = MANIFEST_PROBE_BUDGET.saturating_sub(started.elapsed());
        if remaining < Duration::from_millis(100) {
            break;
        }
        let client = manifest_client(&Url::parse(&url)?, MANIFEST_REQUEST_TIMEOUT.min(remaining))?;
        let Ok(manifest) = fetch_manifest(&client, &url) else {
            continue;
        };
        if !manifest_matches_server(&manifest, &host, port) {
            continue;
        }

        validate_manifest(&manifest, &url)?;
        return Ok(Some((manifest, url)));
    }

    Ok(None)
}

fn manifest_client(url: &Url, timeout: Duration) -> Result<reqwest::blocking::Client> {
    let redirects = Policy::custom(|attempt| {
        if attempt.previous().len() >= 3 {
            return attempt.error("too many manifest redirects");
        }
        let Some(previous) = attempt.previous().last() else {
            return attempt.error("manifest redirect chain is empty");
        };
        let current = attempt.url();
        if previous.host_str() != current.host_str() {
            return attempt.error("cross-host manifest redirect blocked");
        }
        if previous.scheme() == "https" && current.scheme() != "https" {
            return attempt.error("HTTPS manifest downgrade blocked");
        }
        if !matches!(current.scheme(), "http" | "https") {
            return attempt.error("unsupported manifest redirect scheme");
        }
        if !manifest_url_allowed(current) {
            return attempt.error("insecure manifest redirect blocked");
        }
        attempt.follow()
    });

    http::server_client(url, timeout, redirects)
}

pub fn account_origin_for_manifest(server: &str, manifest: &str) -> Option<String> {
    let (host, port) = parse_server_address(server).ok()?;
    let url = Url::parse(manifest).ok()?;
    let matches = manifest_candidates(&host, port, None)
        .iter()
        .any(|candidate| Url::parse(candidate).is_ok_and(|expected| expected == url));
    matches.then(|| url.origin().ascii_serialization())
}

pub(crate) fn manifest_candidates(
    host: &str,
    port: u16,
    override_url: Option<&str>,
) -> Vec<String> {
    let mut candidates = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |candidate: String| {
        if seen.insert(candidate.clone()) {
            candidates.push(candidate);
        }
    };

    if let Some(url) = override_url.map(str::trim).filter(|url| !url.is_empty())
        && let Ok(url) = Url::parse(url)
        && manifest_url_allowed(&url)
        && url.host_str().is_some()
        && !url_contains_credentials(&url)
    {
        push(url.to_string());
    }

    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    if let Some(next_port) = port.checked_add(1) {
        push(format!("https://{host}:{next_port}/manifest.json"));
        if is_loopback_host(&host) {
            push(format!("http://{host}:{next_port}/manifest.json"));
        }
    }
    push(format!("https://{host}/.well-known/mossbridge.json"));
    if is_loopback_host(&host) {
        push(format!("http://{host}/.well-known/mossbridge.json"));
    }
    candidates
}

pub(crate) fn manifest_url_allowed(url: &Url) -> bool {
    match url.scheme() {
        "https" => true,
        "http" => url.host_str().is_some_and(is_loopback_host),
        _ => false,
    }
}

fn is_loopback_host(host: &str) -> bool {
    let host = host
        .trim_matches(|character| character == '[' || character == ']')
        .trim_end_matches('.');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
}

fn url_contains_credentials(url: &Url) -> bool {
    !url.username().is_empty()
        || url
            .as_str()
            .split('/')
            .nth(2)
            .is_some_and(|authority| authority.contains('@'))
}

fn fetch_manifest(client: &reqwest::blocking::Client, url: &str) -> Result<UpdateManifest> {
    use reqwest::header::{CACHE_CONTROL, ETAG, IF_NONE_MATCH};
    // Keep at most four public Moss manifests in memory. Always revalidate;
    // never treat network failures or an unrelated 304 as a cache hit.
    struct Cached {
        url: String,
        tag: String,
        bytes: Arc<[u8]>,
    }
    static CACHE: Mutex<Vec<Cached>> = Mutex::new(Vec::new());
    let cached = CACHE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find(|e| e.url == url)
        .map(|e| (e.tag.clone(), e.bytes.clone()));
    let mut request = client.get(url);
    if let Some((tag, _)) = &cached {
        request = request.header(IF_NONE_MATCH, tag);
    }
    let response = request
        .send()
        .with_context(|| format!("GET {url}"))?
        .error_for_status()
        .with_context(|| format!("HTTP error for {url}"))?;
    if !manifest_url_allowed(response.url()) {
        bail!("manifest resolved to an insecure URL: {}", response.url());
    }
    let direct = response.url().as_str() == url
        && response.url().query().is_none()
        && !url_contains_credentials(response.url());
    let etag = response
        .headers()
        .get(ETAG)
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned);
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        if direct
            && let Some((tag, bytes)) = cached
            && Some(tag) == etag
        {
            return Ok(serde_json::from_slice(&bytes)?);
        }
        bail!("unexpected manifest revalidation response");
    }
    let storable = direct
        && !response
            .headers()
            .get_all(CACHE_CONTROL)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .any(|v| v.trim().eq_ignore_ascii_case("no-store"));
    if response
        .content_length()
        .is_some_and(|length| length > MAX_MANIFEST_BYTES as u64)
    {
        bail!("manifest exceeds {MAX_MANIFEST_BYTES} bytes");
    }

    let mut body = Vec::new();
    response
        .take(MAX_MANIFEST_BYTES as u64 + 1)
        .read_to_end(&mut body)?;
    if body.len() > MAX_MANIFEST_BYTES {
        bail!("manifest exceeds {MAX_MANIFEST_BYTES} bytes");
    }

    let parsed =
        serde_json::from_slice(&body).with_context(|| format!("parse manifest from {url}"))?;
    if direct {
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|e| e.url != url);
        if storable
            && let Some(tag) = etag
            && tag == format!("\"{:x}\"", Sha256::digest(&body))
        {
            if cache.len() >= 4 {
                cache.remove(0);
            }
            cache.push(Cached {
                url: url.to_owned(),
                tag,
                bytes: body.into(),
            });
        }
    }
    Ok(parsed)
}

fn manifest_matches_server(manifest: &UpdateManifest, host: &str, port: u16) -> bool {
    let Some(advertised) = manifest.server.as_deref() else {
        return false;
    };
    let Ok((advertised_host, advertised_port)) = parse_server_address(advertised) else {
        return false;
    };
    advertised_host.eq_ignore_ascii_case(host) && advertised_port == port
}

fn validate_manifest(manifest: &UpdateManifest, manifest_url: &str) -> Result<()> {
    mossbridge_protocol::validate_manifest(manifest, manifest_url)?;
    let base_url = Url::parse(manifest_url).context("invalid manifest URL")?;
    for file in &manifest.files {
        crate::paths::ensure_managed_path_allowed(&file.path, "服务器清单文件")?;
        let download_url = base_url
            .join(&file.url)
            .with_context(|| format!("invalid download URL for {}", file.path))?;
        if !manifest_url_allowed(&download_url) {
            bail!(
                "服务器文件必须使用 HTTPS；仅本机回环地址允许 HTTP：{}",
                download_url
            );
        }
    }
    Ok(())
}

fn inspect_local_files(files: &[UpdateFile], game_root: &Path) -> Result<FileCheck> {
    let mut check = FileCheck::default();
    let mut cache = IntegrityCache::load(game_root);

    for file in files {
        if file.side == SyncFileSide::Server {
            continue;
        }

        match inspect_local_file_cached(file, &mut cache)? {
            LocalFileState::Current => {}
            LocalFileState::Missing => {
                check.missing += 1;
                check.update_bytes = check.update_bytes.saturating_add(file.size);
            }
            LocalFileState::Mismatched => {
                check.mismatched += 1;
                check.update_bytes = check.update_bytes.saturating_add(file.size);
            }
        }
    }

    if let Err(error) = cache.save() {
        eprintln!("could not save integrity cache: {error:#}");
    }
    Ok(check)
}

fn inspect_local_file_cached(
    file: &UpdateFile,
    cache: &mut IntegrityCache,
) -> Result<LocalFileState> {
    let check = cache.verify(
        &file.path,
        Some(file.size),
        Some(&file.sha256),
        IntegrityMode::RequireRehash,
    )?;
    Ok(match check {
        IntegrityCheck::Match { .. } => LocalFileState::Current,
        IntegrityCheck::Missing { .. } => LocalFileState::Missing,
        IntegrityCheck::SizeMismatch { .. }
        | IntegrityCheck::HashMismatch { .. }
        | IntegrityCheck::NotAFile { .. } => LocalFileState::Mismatched,
    })
}

#[cfg(test)]
mod tests {
    use super::{
        SyncFileSide, UpdateFile, UpdateManifest, apply_server_sync_with_context,
        inspect_local_files, manifest_candidates, manifest_matches_server, plan_server_sync,
        resolve_manifest, validate_manifest,
    };
    use crate::http;
    use crate::ownership::{FileProtection, ManagedFileRecord, ManagedFileStore};
    use crate::task::TaskRegistry;
    use crate::transaction::FileTransaction;
    use sha2::{Digest, Sha256};
    use std::collections::HashMap;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    use std::thread;
    use std::time::{Duration, UNIX_EPOCH};

    struct TestServer {
        base_url: String,
        address: String,
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl TestServer {
        fn start_with<F>(build_routes: F) -> Self
        where
            F: FnOnce(&str) -> HashMap<String, Vec<u8>>,
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let port = listener.local_addr().unwrap().port();
            let address = format!("127.0.0.1:{port}");
            let base_url = format!("http://{address}");
            let routes = build_routes(&address);
            let stop = Arc::new(AtomicBool::new(false));
            let stop_for_thread = Arc::clone(&stop);
            let handle = thread::spawn(move || {
                while !stop_for_thread.load(Ordering::Acquire) {
                    match listener.accept() {
                        Ok((mut stream, _)) => serve(&mut stream, &routes),
                        Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                            thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
            });
            Self {
                base_url,
                address,
                stop,
                handle: Some(handle),
            }
        }

        fn manifest_url(&self) -> String {
            format!("{}/manifest.json", self.base_url)
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Release);
            let _ = TcpStream::connect(&self.address);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn serve(stream: &mut TcpStream, routes: &HashMap<String, Vec<u8>>) {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let mut request = [0_u8; 4096];
        let Ok(read) = stream.read(&mut request) else {
            return;
        };
        let request = String::from_utf8_lossy(&request[..read]);
        let path = request
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("/");
        let (status, body) = routes
            .get(path)
            .map(|body| ("200 OK", body.as_slice()))
            .unwrap_or(("404 Not Found", b"not found".as_slice()));
        let content_type = if path == "/v1/home" {
            "Content-Type: text/html; charset=utf-8\r\n"
        } else {
            ""
        };
        let response = format!(
            "HTTP/1.1 {status}\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(response.as_bytes());
        let _ = stream.write_all(body);
    }

    fn sync_manifest(server: &str, payload: &[u8]) -> UpdateManifest {
        UpdateManifest {
            schema_version: 1,
            name: "Integration".to_string(),
            pack_version: "1.0.0".to_string(),
            revision: "a".repeat(64),
            minecraft: Some("1.21.1".to_string()),
            loader: None,
            server: Some(server.to_string()),
            auto_join: Some(true),
            generated_at: None,
            file_count: Some(1),
            total_bytes: Some(payload.len() as u64),
            files: vec![UpdateFile {
                path: "mods/example.jar".to_string(),
                sha256: hex::encode(Sha256::digest(payload)),
                size: payload.len() as u64,
                url: "files/mods/example.jar".to_string(),
                side: SyncFileSide::Client,
            }],
        }
    }

    fn temporary_root(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "mossbridge-sync-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    fn assert_no_transaction_workspaces(root: &Path) {
        let entries = match root.join(".mossbridge-tx").read_dir() {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return,
            Err(error) => panic!("read transaction directory: {error}"),
        };
        for entry in entries {
            let entry = entry.expect("read transaction entry");
            assert!(
                !entry.file_type().expect("transaction entry type").is_dir(),
                "unexpected transaction workspace {}",
                entry.path().display()
            );
        }
    }

    #[test]
    fn revalidates_cached_manifest_and_rejects_unrelated_304() {
        let socket = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/manifest.json", socket.local_addr().unwrap());
        let body = serde_json::to_string(&manifest("localhost:25565")).unwrap();
        let tag = format!("\"{:x}\"", Sha256::digest(body.as_bytes()));
        let worker = std::thread::spawn(move || {
            for i in 0..3 {
                let (mut conn, _) = socket.accept().unwrap();
                let mut data = Vec::new();
                let mut buf = [0; 1024];
                while !data.ends_with(b"\r\n\r\n") {
                    let n = conn.read(&mut buf).unwrap();
                    assert!(n > 0);
                    data.extend_from_slice(&buf[..n]);
                }
                if i == 0 {
                    write!(conn,"HTTP/1.1 200 OK\r\nContent-Length: {}\r\nETag: {tag}\r\nConnection: close\r\n\r\n{body}",body.len()).unwrap();
                } else {
                    assert!(
                        String::from_utf8(data)
                            .unwrap()
                            .to_ascii_lowercase()
                            .contains(&format!("if-none-match: {tag}"))
                    );
                    write!(
                        conn,
                        "HTTP/1.1 304 Not Modified\r\nETag: {}\r\nConnection: close\r\n\r\n",
                        if i == 1 { &tag } else { "bad" }
                    )
                    .unwrap();
                }
            }
        });
        let client = reqwest::blocking::Client::builder()
            .no_proxy()
            .build()
            .unwrap();
        for _ in 0..2 {
            assert_eq!(super::fetch_manifest(&client, &url).unwrap().name, "Test");
        }
        assert!(super::fetch_manifest(&client, &url).is_err());
        worker.join().unwrap();
    }

    fn manifest(server: &str) -> UpdateManifest {
        UpdateManifest {
            schema_version: 1,
            name: "Test".to_string(),
            pack_version: "1.0.0".to_string(),
            revision: "a".repeat(64),
            minecraft: Some("1.21.1".to_string()),
            loader: None,
            server: Some(server.to_string()),
            auto_join: Some(true),
            generated_at: None,
            file_count: Some(1),
            total_bytes: None,
            files: vec![UpdateFile {
                path: "mods/example.jar".to_string(),
                sha256: "b".repeat(64),
                size: 5,
                url: "files/mods/example.jar".to_string(),
                side: SyncFileSide::Client,
            }],
        }
    }

    #[test]
    fn homepage_reads_optional_bounded_utf8() {
        let fetch = |body: Option<Vec<u8>>| {
            let server = TestServer::start_with(|_| {
                body.into_iter()
                    .map(|page| ("/v1/home".into(), page))
                    .collect()
            });
            crate::server_account::public_homepage(&server.base_url)
        };
        let html = "<h1>松林</h1>";
        assert_eq!(
            fetch(Some(html.as_bytes().to_vec())).unwrap().as_deref(),
            Some(html)
        );
        assert_eq!(fetch(None).unwrap(), None);
        assert!(fetch(Some(vec![255])).is_err());
        assert!(fetch(Some(vec![32; mossbridge_protocol::MAX_HOME_BYTES + 1])).is_err());
    }

    #[test]
    fn public_player_skin_uses_matching_cli_profile_and_verified_png() {
        let png = include_bytes!("../../../src-tauri/icons/64x64.png");
        let hash = hex::encode(Sha256::digest(png));
        let server = TestServer::start_with(|_| {
            let skin_path = format!("/v1/skins/{hash}.png");
            let profile = serde_json::json!({
                "accountId": "test-id", "playerUuid": "test-id", "playerName": "Rowan",
                "createdAt": 0, "updatedAt": 0,
                "skin": { "hash": hash, "url": skin_path, "model": "classic", "updatedAt": 0 }
            });
            let mut no_skin = profile.clone();
            no_skin["playerName"] = serde_json::json!("Mika");
            no_skin["skin"] = serde_json::Value::Null;
            let mut wrong_hash = profile.clone();
            wrong_hash["playerName"] = serde_json::json!("Yuki");
            wrong_hash["skin"]["hash"] = serde_json::json!("0".repeat(64));
            HashMap::from([
                (
                    "/v1/profiles/rowan".into(),
                    profile.to_string().into_bytes(),
                ),
                ("/v1/profiles/Mika".into(), no_skin.to_string().into_bytes()),
                (
                    "/v1/profiles/Yuki".into(),
                    wrong_hash.to_string().into_bytes(),
                ),
                (skin_path, png.to_vec()),
            ])
        });
        let fetch = |name| crate::server_account::public_player_skin(&server.base_url, name);
        assert_eq!(fetch("rowan").unwrap().as_deref(), Some(png.as_slice()));
        assert!(fetch("Mika").unwrap().is_none());
        assert!(fetch("Absent").unwrap().is_none());
        assert!(fetch("Yuki").is_err());
    }

    #[test]
    fn player_profiles_use_only_the_current_server_manifest_origin() {
        let server = "play.example.com:25565";
        assert_eq!(
            super::account_origin_for_manifest(
                server,
                "https://play.example.com:25566/manifest.json"
            ),
            Some("https://play.example.com:25566".into())
        );
        for url in [
            "https://other.example.com:25566/manifest.json",
            "https://play.example.com:30000/manifest.json",
            "http://play.example.com:25566/manifest.json",
        ] {
            assert!(super::account_origin_for_manifest(server, url).is_none());
        }
    }

    #[test]
    fn candidates_include_next_port_and_well_known() {
        let candidates = manifest_candidates("play.example.com", 25565, None);
        assert!(!candidates.contains(&"http://play.example.com:25566/manifest.json".to_string()));
        assert!(candidates.contains(&"https://play.example.com:25566/manifest.json".to_string()));
        assert!(
            candidates
                .contains(&"https://play.example.com/.well-known/mossbridge.json".to_string())
        );

        let loopback = manifest_candidates("127.0.0.1", 25565, None);
        assert!(loopback.contains(&"http://127.0.0.1:25566/manifest.json".to_string()));
    }

    #[test]
    fn rejects_plaintext_manifest_overrides_for_remote_servers() {
        let error = resolve_manifest(
            "play.example.com:25565",
            Some("http://play.example.com/manifest.json"),
        )
        .expect_err("remote plaintext manifests must be rejected");
        assert!(format!("{error:#}").contains("HTTPS"));
    }

    #[test]
    fn server_field_must_match_the_requested_server() {
        assert!(manifest_matches_server(
            &manifest("play.example.com"),
            "play.example.com",
            25565
        ));
        assert!(!manifest_matches_server(
            &manifest("other.example.com"),
            "play.example.com",
            25565
        ));
    }

    #[test]
    fn detects_missing_and_matching_files() {
        let root = temporary_root("files");
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::write(root.join("mods/example.jar"), [1_u8, 2, 3, 4, 5]).unwrap();
        let digest = http::sha256_file(&root.join("mods/example.jar")).unwrap();
        let files = vec![
            UpdateFile {
                path: "mods/example.jar".to_string(),
                sha256: digest,
                size: 5,
                url: "files/mods/example.jar".to_string(),
                side: SyncFileSide::Client,
            },
            UpdateFile {
                path: "config/missing.toml".to_string(),
                sha256: "c".repeat(64),
                size: 12,
                url: "https://cdn.example.com/config/missing.toml".to_string(),
                side: SyncFileSide::Client,
            },
        ];

        let check = inspect_local_files(&files, &root).unwrap();
        assert_eq!(check.missing, 1);
        assert_eq!(check.mismatched, 0);
        assert_eq!(check.update_bytes, 12);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn plan_reports_additions_deletions_and_conflicts_without_writing() {
        let root = temporary_root("plan");
        fs::create_dir_all(root.join("mods")).unwrap();
        let old_bytes = b"old managed file";
        fs::write(root.join("mods/old.jar"), old_bytes).unwrap();
        fs::write(root.join("mods/conflict.jar"), b"user content").unwrap();

        let server = TestServer::start_with(|address| {
            let mut manifest = sync_manifest(address, b"new content");
            manifest.files[0].path = "mods/conflict.jar".to_string();
            manifest.files.push(UpdateFile {
                path: "mods/new.jar".to_string(),
                sha256: hex::encode(Sha256::digest(b"new file")),
                size: 8,
                url: "files/mods/new.jar".to_string(),
                side: SyncFileSide::Client,
            });
            manifest.file_count = Some(2);
            manifest.total_bytes = Some(19);
            HashMap::from([(
                "/manifest.json".to_string(),
                serde_json::to_vec(&manifest).unwrap(),
            )])
        });
        let port = server.address.rsplit_once(':').unwrap().1;
        let owner = format!("server:127.0.0.1:{port}");
        let old_hash = hex::encode(Sha256::digest(old_bytes));
        let mut store = ManagedFileStore {
            files: vec![ManagedFileRecord {
                relative_path: "mods/old.jar".to_string(),
                source: "previous manifest".to_string(),
                owner,
                expected_sha256: old_hash.clone(),
                applied_sha256: old_hash,
                updated_at: 1,
                protection: FileProtection::Managed,
            }],
            ..ManagedFileStore::default()
        };
        store.persist(&root).unwrap();

        let plan = plan_server_sync(&server.address, &root, Some(&server.manifest_url())).unwrap();

        assert!(plan.supported);
        assert_eq!(plan.additions, 1);
        assert_eq!(plan.deletions, 1);
        assert_eq!(plan.conflict_files, 1);
        assert_eq!(plan.download_bytes, 8);
        assert!(root.join("mods/old.jar").is_file());
        assert!(!root.join("mods/new.jar").exists());
        assert_eq!(
            fs::read(root.join("mods/conflict.jar")).unwrap(),
            b"user content"
        );

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn server_checks_do_not_trust_a_forged_integrity_cache() {
        let root = temporary_root("forged-cache");
        fs::create_dir_all(root.join("mods")).unwrap();
        let path = root.join("mods/example.jar");
        fs::write(&path, b"evil").unwrap();
        let expected = "a".repeat(64);
        let metadata = fs::symlink_metadata(&path).unwrap();
        let modified_at_ms = metadata
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        #[cfg(windows)]
        let file_id = {
            use std::os::windows::fs::MetadataExt;
            Some(metadata.creation_time())
        };
        #[cfg(not(windows))]
        let file_id: Option<u64> = None;
        let cache_dir = root.join(crate::integrity::INTEGRITY_CACHE_DIR);
        fs::create_dir_all(&cache_dir).unwrap();
        fs::write(
            cache_dir.join(crate::integrity::INTEGRITY_CACHE_FILE),
            serde_json::to_vec_pretty(&serde_json::json!({
                "schemaVersion": crate::integrity::INTEGRITY_CACHE_SCHEMA_VERSION,
                "records": {
                    "mods/example.jar": {
                        "relativePath": "mods/example.jar",
                        "size": 4,
                        "modifiedAtMs": modified_at_ms,
                        "fileId": file_id,
                        "sha256": expected.clone(),
                        "updatedAtMs": modified_at_ms
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let files = vec![UpdateFile {
            path: "mods/example.jar".to_string(),
            sha256: expected,
            size: 4,
            url: "files/mods/example.jar".to_string(),
            side: SyncFileSide::Client,
        }];

        let check = inspect_local_files(&files, &root).unwrap();
        assert_eq!(check.missing, 0);
        assert_eq!(check.mismatched, 1);

        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rejects_unsafe_or_duplicate_manifest_paths() {
        let mut value = manifest("play.example.com");
        value.files[0].path = "../outside.jar".to_string();
        assert!(validate_manifest(&value, "https://play.example.com/manifest.json").is_err());

        let mut value = manifest("play.example.com");
        value.files[0].path = ".mossbridge-tx/crashed/journal.json".to_string();
        assert!(validate_manifest(&value, "https://play.example.com/manifest.json").is_err());

        let mut value = manifest("play.example.com");
        value.files[0].path = "versions/1.21.1/1.21.1.json".to_string();
        assert!(validate_manifest(&value, "https://play.example.com/manifest.json").is_err());

        let mut value = manifest("play.example.com");
        value.files.push(UpdateFile {
            path: "MODS/EXAMPLE.JAR".to_string(),
            sha256: "d".repeat(64),
            size: 5,
            url: "files/mods/example.jar".to_string(),
            side: SyncFileSide::Client,
        });
        value.file_count = Some(2);
        assert!(validate_manifest(&value, "https://play.example.com/manifest.json").is_err());
    }

    #[test]
    fn rejects_file_directory_conflicts_and_bad_download_urls() {
        let mut value = manifest("play.example.com");
        value.files.push(UpdateFile {
            path: "mods/example.jar/nested.txt".to_string(),
            sha256: "d".repeat(64),
            size: 5,
            url: "files/mods/nested.txt".to_string(),
            side: SyncFileSide::Client,
        });
        value.file_count = Some(2);
        assert!(validate_manifest(&value, "https://play.example.com/manifest.json").is_err());

        let mut value = manifest("play.example.com");
        value.files[0].url = "file:///etc/passwd".to_string();
        assert!(validate_manifest(&value, "https://play.example.com/manifest.json").is_err());

        let mut value = manifest("play.example.com");
        value.files[0].url = "files/caf%C3%A9.jar".to_string();
        assert!(validate_manifest(&value, "https://play.example.com/manifest.json").is_ok());

        let mut value = manifest("play.example.com");
        value.files[0].url = "http://cdn.example.com/mods/example.jar".to_string();
        let error = validate_manifest(&value, "https://play.example.com/manifest.json")
            .expect_err("HTTPS manifests must not reference remote plaintext downloads");
        assert!(format!("{error:#}").contains("HTTPS"));
    }

    #[test]
    fn detects_file_directory_conflicts_even_when_other_names_sort_between() {
        let mut value = manifest("play.example.com");
        value.files[0].path = "mods".to_string();
        value.files.push(UpdateFile {
            path: "mods-extra.jar".to_string(),
            sha256: "c".repeat(64),
            size: 5,
            url: "files/mods-extra.jar".to_string(),
            side: SyncFileSide::Client,
        });
        value.files.push(UpdateFile {
            path: "mods/example.jar".to_string(),
            sha256: "d".repeat(64),
            size: 5,
            url: "files/mods/example.jar".to_string(),
            side: SyncFileSide::Client,
        });
        value.file_count = Some(3);

        assert!(validate_manifest(&value, "https://play.example.com/manifest.json").is_err());
    }

    #[test]
    fn repairs_only_verified_prefixes_and_preserves_modified_jars() {
        let root = temporary_root("repair");
        fs::create_dir_all(&root).unwrap();
        let payload = b"PK\x03\x04original server jar bytes";
        let server = TestServer::start_with(|address| {
            HashMap::from([
                (
                    "/manifest.json".into(),
                    serde_json::to_vec(&sync_manifest(address, payload)).unwrap(),
                ),
                ("/files/mods/example.jar".into(), payload.to_vec()),
            ])
        });
        let apply = || {
            let registry = TaskRegistry::new(8);
            let run = registry.start("server-sync");
            apply_server_sync_with_context(
                &server.address,
                &root,
                Some(&server.manifest_url()),
                &run.context(),
                |_| {},
            )
        };
        let path = root.join("mods/example.jar");
        assert_eq!(apply().unwrap().repaired_files, 0);
        for length in [0, 9] {
            fs::write(&path, &payload[..length]).unwrap();
            assert_eq!(apply().unwrap().repaired_files, 1);
            assert_eq!(fs::read(&path).unwrap(), payload);
        }
        fs::write(&path, b"PK\x03\x04edited").unwrap();
        assert!(apply().is_err());
        assert_eq!(fs::read(&path).unwrap(), b"PK\x03\x04edited");
        fs::write(&path, b"user").unwrap();
        assert_eq!(apply().unwrap().protected_files, 1);
        assert_eq!(fs::read(&path).unwrap(), b"user");
        assert_no_transaction_workspaces(&root);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn checkpoint_failure_blocks_sync_before_writing_mods() {
        let root = temporary_root("sync-checkpoint");
        fs::create_dir_all(&root).unwrap();
        let server = TestServer::start_with(|address| {
            HashMap::from([(
                "/manifest.json".into(),
                serde_json::to_vec(&sync_manifest(address, b"new jar")).unwrap(),
            )])
        });
        let registry = TaskRegistry::new(8);
        let task = registry.start("server-sync");
        let result = super::apply_with_checkpoint(
            &server.address,
            &root,
            Some(&server.manifest_url()),
            &task.context(),
            || anyhow::bail!("checkpoint failed"),
            |_| {},
        );
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("checkpoint failed")
        );
        assert!(!root.join("mods/example.jar").exists());
        assert_no_transaction_workspaces(&root);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn applies_manifest_through_install_plan_and_task() {
        let root = temporary_root("apply");
        fs::create_dir_all(&root).unwrap();
        let payload = b"server payload";
        let server = TestServer::start_with(|address| {
            let manifest = sync_manifest(address, payload);
            HashMap::from([
                (
                    "/manifest.json".to_string(),
                    serde_json::to_vec(&manifest).unwrap(),
                ),
                ("/files/mods/example.jar".to_string(), payload.to_vec()),
            ])
        });

        let registry = TaskRegistry::new(8);
        let run = registry.start("server-sync");
        let context = run.context();
        let applied = apply_server_sync_with_context(
            &server.address,
            &root,
            Some(&server.manifest_url()),
            &context,
            |_| {},
        )
        .unwrap();

        assert_eq!(applied.updated_files, 1);
        assert_eq!(applied.downloaded_bytes, payload.len() as u64);
        assert_eq!(fs::read(root.join("mods/example.jar")).unwrap(), payload);
        assert_no_transaction_workspaces(&root);
        run.complete();
        assert_eq!(
            registry.snapshot(&context.id()).unwrap().status,
            crate::task::TaskStatus::Completed
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn recovers_an_interrupted_transaction_before_reporting_no_updates() {
        let root = temporary_root("recover-empty");
        fs::create_dir_all(root.join("mods")).unwrap();
        let payload = b"already current";
        fs::write(root.join("mods/example.jar"), payload).unwrap();

        let mut transaction = FileTransaction::new(&root, "interrupted").unwrap();
        transaction
            .prepare_path(&root.join("mods/example.jar"))
            .unwrap();
        transaction.abandon_for_test();
        assert!(!root.join("mods/example.jar").exists());

        let server = TestServer::start_with(|address| {
            let manifest = sync_manifest(address, payload);
            HashMap::from([(
                "/manifest.json".to_string(),
                serde_json::to_vec(&manifest).unwrap(),
            )])
        });

        let registry = TaskRegistry::new(8);
        let run = registry.start("server-sync");
        let context = run.context();
        let applied = apply_server_sync_with_context(
            &server.address,
            &root,
            Some(&server.manifest_url()),
            &context,
            |_| {},
        )
        .unwrap();

        assert_eq!(applied.updated_files, 0);
        assert_eq!(applied.skipped_files, 1);
        assert_eq!(fs::read(root.join("mods/example.jar")).unwrap(), payload);
        assert_no_transaction_workspaces(&root);
        run.complete();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_download_rolls_back_the_whole_server_sync() {
        let root = temporary_root("rollback");
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::write(root.join("mods/example.jar"), b"old").unwrap();
        let expected = b"new";
        let server = TestServer::start_with(|address| {
            let manifest = sync_manifest(address, expected);
            HashMap::from([
                (
                    "/manifest.json".to_string(),
                    serde_json::to_vec(&manifest).unwrap(),
                ),
                ("/files/mods/example.jar".to_string(), b"bad".to_vec()),
            ])
        });
        let old_hash = hex::encode(Sha256::digest(b"old"));
        let (host, port) = crate::server_status::parse_server_address(&server.address).unwrap();
        let mut managed = ManagedFileStore::default();
        managed.files.push(ManagedFileRecord {
            relative_path: "mods/example.jar".to_string(),
            source: "previous server manifest".to_string(),
            owner: format!("server:{}:{port}", host.to_ascii_lowercase()),
            expected_sha256: old_hash.clone(),
            applied_sha256: old_hash,
            updated_at: 0,
            protection: FileProtection::Managed,
        });
        managed.persist(&root).unwrap();

        let registry = TaskRegistry::new(8);
        let run = registry.start("server-sync");
        let context = run.context();
        let error = apply_server_sync_with_context(
            &server.address,
            &root,
            Some(&server.manifest_url()),
            &context,
            |_| {},
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("SHA-256") || error.to_string().contains("digest"),
            "unexpected error: {error:#}"
        );
        assert_eq!(fs::read(root.join("mods/example.jar")).unwrap(), b"old");
        assert_no_transaction_workspaces(&root);
        run.fail(crate::task::TaskErrorCode::HashMismatch, error.to_string());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn unowned_server_files_are_preserved_as_conflicts() {
        let root = temporary_root("unowned-conflict");
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::write(root.join("mods/example.jar"), b"user file").unwrap();
        let server = TestServer::start_with(|address| {
            let manifest = sync_manifest(address, b"new server file");
            HashMap::from([(
                "/manifest.json".to_string(),
                serde_json::to_vec(&manifest).unwrap(),
            )])
        });

        let registry = TaskRegistry::new(8);
        let run = registry.start("server-sync");
        let context = run.context();
        let applied = apply_server_sync_with_context(
            &server.address,
            &root,
            Some(&server.manifest_url()),
            &context,
            |_| {},
        )
        .unwrap();

        assert_eq!(applied.updated_files, 0);
        assert_eq!(applied.conflict_files, 1);
        assert_eq!(
            fs::read(root.join("mods/example.jar")).unwrap(),
            b"user file"
        );
        let managed = ManagedFileStore::load(&root).unwrap();
        assert!(managed.files.is_empty());
        run.complete();
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn server_sync_deletes_only_unchanged_managed_files() {
        let root = temporary_root("delete-managed");
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::write(root.join("mods/old.jar"), b"old server file").unwrap();
        let server = TestServer::start_with(|address| {
            let mut manifest = sync_manifest(address, b"unused");
            manifest.file_count = Some(0);
            manifest.total_bytes = Some(0);
            manifest.files.clear();
            HashMap::from([(
                "/manifest.json".to_string(),
                serde_json::to_vec(&manifest).unwrap(),
            )])
        });
        let old_hash = hex::encode(Sha256::digest(b"old server file"));
        let (host, port) = crate::server_status::parse_server_address(&server.address).unwrap();
        let mut managed = ManagedFileStore::default();
        managed.files.push(ManagedFileRecord {
            relative_path: "mods/old.jar".to_string(),
            source: "previous server manifest".to_string(),
            owner: format!("server:{}:{port}", host.to_ascii_lowercase()),
            expected_sha256: old_hash.clone(),
            applied_sha256: old_hash,
            updated_at: 0,
            protection: FileProtection::Managed,
        });
        managed.persist(&root).unwrap();

        let registry = TaskRegistry::new(8);
        let run = registry.start("server-sync");
        let context = run.context();
        let applied = apply_server_sync_with_context(
            &server.address,
            &root,
            Some(&server.manifest_url()),
            &context,
            |_| {},
        )
        .unwrap();

        assert_eq!(applied.deleted_files, 1);
        assert!(!root.join("mods/old.jar").exists());
        assert!(ManagedFileStore::load(&root).unwrap().files.is_empty());
        assert_no_transaction_workspaces(&root);
        run.complete();
        fs::remove_dir_all(root).unwrap();
    }
}
