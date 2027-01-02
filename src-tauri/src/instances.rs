use anyhow::{Context, Result, bail};
use launcher_core::transaction::FileTransaction;
use launcher_core::{
    INSTANCE_MANIFEST_RELATIVE_PATH, INSTANCE_MANIFEST_SCHEMA_VERSION, InstanceJavaConfig,
    InstanceManifest, IsolationMode, LoaderKind, LoaderRef, ManagedFileStore,
    backup_corrupt_instance_manifest, instance_manifest_schema_version, is_link_or_reparse,
    parse_server_address, read_instance_manifest, safe_absolute_directory, safe_directory,
    write_instance_manifest,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const DEFAULT_SERVER_ADDRESS: &str = "play.example.com:25565";

const LEGACY_STORE_VERSION: u32 = 1;
const STORE_VERSION: u32 = 2;
const DEFAULT_INSTANCE_ID: &str = "default";
const MAX_INSTANCE_NAME_CHARS: usize = 40;
const MAX_INSTANCES: usize = 32;
const PACK_INSTALL_STATE_DIR: &str = ".mossbridge";
const PACK_INSTALL_PENDING_FILE: &str = "pack-install.pending";
const PACK_INSTALL_COMPLETE_FILE: &str = "pack-install.complete";
const TRANSACTION_STATE_DIR: &str = ".mossbridge-tx";
const TRANSACTION_ROOT_LOCK_FILE: &str = "root.lock";

fn default_auto_join() -> bool {
    true
}

fn default_instance(default_server: &str) -> InstanceRecord {
    InstanceRecord {
        id: DEFAULT_INSTANCE_ID.to_string(),
        name: "好友服务器".to_string(),
        server: default_server.to_string(),
        auto_join: true,
        minecraft_version: Some("1.21.1".to_string()),
        loader: Some(LoaderRef {
            kind: LoaderKind::NeoForge,
            version: "21.1.268".to_string(),
        }),
        directory: None,
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct InstanceRecord {
    id: String,
    name: String,
    #[serde(default)]
    server: String,
    #[serde(default = "default_auto_join")]
    auto_join: bool,
    #[serde(default)]
    minecraft_version: Option<String>,
    #[serde(default)]
    loader: Option<LoaderRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    directory: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct InstanceStore {
    version: u32,
    active_id: String,
    instances: Vec<InstanceRecord>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pending_deletions: Vec<PendingInstanceDeletion>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingInstanceDeletion {
    id: String,
    directory: String,
}

#[derive(Clone, Debug)]
struct ScannedInstanceManifest {
    directory: String,
    manifest: InstanceManifest,
}

#[derive(Clone, Debug)]
struct GameRecordPaths {
    instance_dir: PathBuf,
    game_root: PathBuf,
}

#[derive(Clone, Debug)]
pub struct ActiveInstance {
    pub id: String,
    pub name: String,
    pub server: String,
    pub auto_join: bool,
    pub game_root: PathBuf,
    pub runtime_root: PathBuf,
    pub state_root: PathBuf,
    pub minecraft_version: Option<String>,
    pub loader: Option<LoaderRef>,
    pub account: Option<String>,
    pub java: InstanceJavaConfig,
    pub memory_mb: u32,
    pub jvm_args: Vec<String>,
    pub game_args: Vec<String>,
    pub isolation: IsolationMode,
    pub managed_files_version: u64,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum InstanceInstallState {
    Missing,
    Installing,
    Ready,
    NeedsRepair,
    Failed,
    Interrupted,
    Unknown,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceView {
    pub id: String,
    pub name: String,
    pub server: String,
    pub auto_join: bool,
    pub game_root: String,
    pub runtime_root: String,
    pub minecraft_version: Option<String>,
    pub loader: Option<LoaderRef>,
    pub active: bool,
    pub account: Option<String>,
    pub java: InstanceJavaConfig,
    pub memory_mb: u32,
    pub jvm_args: Vec<String>,
    pub game_args: Vec<String>,
    pub isolation: IsolationMode,
    pub isolation_options: Vec<IsolationMode>,
    pub managed_files_version: u64,
    pub install_state: InstanceInstallState,
    pub installed_version_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub manifest_error: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceRecoveryIssue {
    pub id: String,
    pub directory: String,
    pub message: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InstanceList {
    pub active_id: String,
    pub install_root: String,
    pub instances: Vec<InstanceView>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recovery_issues: Vec<InstanceRecoveryIssue>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateInstanceRequest {
    pub name: String,
    #[serde(default)]
    pub server: String,
    #[serde(default = "default_auto_join")]
    pub auto_join: bool,
    #[serde(default)]
    pub minecraft_version: Option<String>,
    #[serde(default)]
    pub loader: Option<LoaderRef>,
    #[serde(default)]
    pub account: Option<String>,
    #[serde(default)]
    pub java: InstanceJavaConfig,
    #[serde(default)]
    pub memory_mb: Option<u32>,
    #[serde(default)]
    pub jvm_args: Vec<String>,
    #[serde(default)]
    pub game_args: Vec<String>,
    #[serde(default)]
    pub isolation: IsolationMode,
}

pub struct InstanceManager {
    store_path: PathBuf,
    instances_root: PathBuf,
    install_root: PathBuf,
    store: InstanceStore,
    manifests: BTreeMap<String, InstanceManifest>,
    manifest_errors: BTreeMap<String, String>,
    immutable_manifests: HashSet<String>,
    recovery_issues: Vec<InstanceRecoveryIssue>,
}

// Older builds seeded a shared profile on first launch. Keep real legacy game roots,
// including unindexed ones, but do not invent a profile for an empty installation.
fn has_legacy_data(root: &Path) -> bool {
    let entries = match fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) => return error.kind() != std::io::ErrorKind::NotFound,
    };
    for entry in entries {
        let Ok(entry) = entry else { return true };
        let allowed = match entry.file_name().to_str() {
            Some(".mossbridge") => "instance.json",
            Some(".mossbridge-tx") => "root.lock",
            _ => return true,
        };
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            return true;
        }
        let Ok(mut children) = fs::read_dir(entry.path()) else {
            return true;
        };
        if children.any(|child| {
            !child.is_ok_and(|c| {
                c.file_name() == allowed && c.file_type().is_ok_and(|kind| kind.is_file())
            })
        }) {
            return true;
        }
    }
    false
}

fn untouched_seed(root: &Path, indexed: Option<&InstanceRecord>) -> bool {
    // The old UI immediately copied the saved address into its generated profile.
    // Compare every field, including the timestamps, before dropping the index entry.
    let Ok(manifest) = read_instance_manifest(root) else {
        return false;
    };
    let record = default_instance(&manifest.server);
    if manifest.server.is_empty() || indexed.is_some_and(|item| item != &record) {
        return false;
    }
    let mut seed = manifest_from_record(&record, &record.server);
    seed.created_at = manifest.created_at;
    seed.updated_at = manifest.created_at;
    manifest == seed
}

fn legacy_records(root: &Path, default_server: &str) -> Vec<InstanceRecord> {
    if has_legacy_data(root)
        || (root.join(INSTANCE_MANIFEST_RELATIVE_PATH).exists() && !untouched_seed(root, None))
    {
        vec![default_instance(default_server)]
    } else {
        Vec::new()
    }
}

impl InstanceManager {
    pub fn load(install_root: PathBuf, default_server: &str) -> Result<Self> {
        let install_root = std::path::absolute(&install_root)
            .with_context(|| format!("resolve install root {}", install_root.display()))?;
        let base = install_root
            .parent()
            .context("install root has no parent directory")?;
        let store_path = base.join("instances.json");
        let instances_root = base.join("instances");
        safe_absolute_directory(&instances_root)
            .with_context(|| format!("create instances directory {}", instances_root.display()))?;

        let (mut store, recover_unindexed_manifests) = match read_store(&store_path) {
            Ok(Some(store)) => (store, false),
            Ok(None) => (
                InstanceStore {
                    version: STORE_VERSION,
                    active_id: DEFAULT_INSTANCE_ID.to_string(),
                    instances: legacy_records(&install_root, default_server),
                    pending_deletions: Vec::new(),
                },
                true,
            ),
            Err(error) => {
                let backup = backup_corrupt_store(&store_path)?;
                let mut instances = legacy_records(&install_root, default_server);
                instances.extend(recover_instance_records(&instances_root, default_server));
                log::warn!(
                    "instance store {} is unreadable: {error:#}; backed up to {} and recovered {} instance directory record(s)",
                    store_path.display(),
                    backup.display(),
                    instances.len()
                );
                (
                    InstanceStore {
                        version: STORE_VERSION,
                        active_id: DEFAULT_INSTANCE_ID.to_string(),
                        instances,
                        pending_deletions: Vec::new(),
                    },
                    true,
                )
            }
        };

        if store.version == LEGACY_STORE_VERSION
            && store.pending_deletions.is_empty()
            && let [record] = store.instances.as_slice()
            && record.id == DEFAULT_INSTANCE_ID
            && !has_legacy_data(&install_root)
            && untouched_seed(&install_root, Some(record))
        {
            store.instances.clear();
        }
        let mut manager = Self {
            store_path,
            instances_root,
            install_root,
            store,
            manifests: BTreeMap::new(),
            manifest_errors: BTreeMap::new(),
            immutable_manifests: HashSet::new(),
            recovery_issues: Vec::new(),
        };
        if !matches!(manager.store.version, LEGACY_STORE_VERSION | STORE_VERSION) {
            bail!(
                "unsupported instance store version {}; expected {STORE_VERSION}",
                manager.store.version
            );
        }
        manager.finish_pending_deletions()?;
        manager.normalize(default_server)?;
        manager.reconcile_manifests(default_server, recover_unindexed_manifests)?;
        manager.repair_active_id();
        manager.ensure_roots()?;
        let recovery_failures = manager.recover_interrupted_transactions();
        manager.recover_pack_installs(&recovery_failures)?;
        manager.cleanup_pack_install_trash();
        manager.persist()?;
        Ok(manager)
    }

    fn finish_pending_deletions(&mut self) -> Result<()> {
        if self.store.pending_deletions.is_empty() {
            return Ok(());
        }
        let mut remaining = Vec::new();
        let mut changed = false;
        for deletion in std::mem::take(&mut self.store.pending_deletions) {
            if deletion.id == DEFAULT_INSTANCE_ID
                || validate_id(&deletion.id).is_err()
                || validate_directory_name(&deletion.directory).is_err()
            {
                log::warn!(
                    "discarding invalid pending instance deletion {} ({})",
                    deletion.id,
                    deletion.directory
                );
                changed = true;
                continue;
            }
            let root = self.instances_root.join(&deletion.directory);
            if !root.starts_with(&self.instances_root) || root == self.install_root {
                log::warn!(
                    "discarding pending instance deletion outside the instances root: {}",
                    root.display()
                );
                changed = true;
                continue;
            }
            match fs::symlink_metadata(&root) {
                Ok(metadata) if is_link_or_reparse(&metadata) => {
                    log::warn!(
                        "not following a reparse point while deleting instance {} at {}",
                        deletion.id,
                        root.display()
                    );
                    changed = true;
                }
                Ok(metadata) if metadata.is_dir() => {
                    match quarantine_and_remove_instance_dir(
                        &self.instances_root,
                        &deletion.id,
                        &root,
                    ) {
                        Ok(()) => changed = true,
                        Err(error) => {
                            log::warn!(
                                "could not finish deleting instance {} at {}: {error:#}; retrying on the next startup",
                                deletion.id,
                                root.display()
                            );
                            remaining.push(deletion);
                        }
                    }
                }
                Ok(_) => {
                    log::warn!(
                        "pending instance deletion target is not a directory: {}",
                        root.display()
                    );
                    changed = true;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    changed = true;
                }
                Err(error) => {
                    log::warn!(
                        "could not inspect pending instance deletion {}: {error:#}; retrying on the next startup",
                        root.display()
                    );
                    remaining.push(deletion);
                }
            }
        }
        self.store.pending_deletions = remaining;
        if changed {
            self.persist()?;
        }
        Ok(())
    }

    pub fn list(&self) -> InstanceList {
        InstanceList {
            active_id: self.store.active_id.clone(),
            install_root: self.install_root.to_string_lossy().into_owned(),
            instances: self
                .store
                .instances
                .iter()
                .map(|instance| self.view(instance))
                .collect(),
            recovery_issues: self.recovery_issues.clone(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.store.instances.is_empty()
    }
    fn repair_active_id(&mut self) {
        if !self
            .store
            .instances
            .iter()
            .any(|item| item.id == self.store.active_id)
        {
            self.store.active_id = self
                .store
                .instances
                .first()
                .map(|item| item.id.clone())
                .unwrap_or_default();
        }
    }

    pub fn active(&self) -> Result<ActiveInstance> {
        let record = self.active_record()?;
        Ok(self.active_instance_for(record))
    }

    pub fn instance(&self, id: &str) -> Result<ActiveInstance> {
        let record = self
            .store
            .instances
            .iter()
            .find(|instance| instance.id == id)
            .with_context(|| format!("实例不存在：{id}"))?;
        Ok(self.active_instance_for(record))
    }

    fn active_instance_for(&self, record: &InstanceRecord) -> ActiveInstance {
        let manifest = self.manifest_for(record);
        ActiveInstance {
            id: record.id.clone(),
            name: manifest.name.clone(),
            server: manifest.server.clone(),
            auto_join: manifest.auto_join,
            game_root: self.game_root_for(record),
            runtime_root: self.runtime_root_for(record),
            state_root: self.instance_dir_for(record),
            minecraft_version: Some(manifest.minecraft_version.clone()),
            loader: manifest.loader.clone(),
            account: manifest.account.clone(),
            java: manifest.java.clone(),
            memory_mb: manifest.memory_mb,
            jvm_args: manifest.jvm_args.clone(),
            game_args: manifest.game_args.clone(),
            isolation: manifest.isolation,
            managed_files_version: manifest.managed_files_version,
        }
    }

    pub fn active_view(&self) -> Result<InstanceView> {
        let record = self.active_record()?;
        Ok(self.view(record))
    }

    pub fn switch(&mut self, id: &str) -> Result<InstanceView> {
        let id = id.trim();
        if !self
            .store
            .instances
            .iter()
            .any(|instance| instance.id == id)
        {
            bail!("实例不存在：{id}");
        }
        let previous_active = self.store.active_id.clone();
        let instance = self
            .store
            .instances
            .iter()
            .find(|instance| instance.id == id)
            .context("实例不存在")?;
        let root = self.instance_dir_for(instance);
        safe_absolute_directory(&root)
            .with_context(|| format!("create instance directory {}", root.display()))?;
        self.store.active_id = id.to_string();
        if let Err(error) = self.persist() {
            self.store.active_id = previous_active;
            return Err(error);
        }
        self.active_view()
    }

    pub fn create(&mut self, request: &CreateInstanceRequest) -> Result<InstanceView> {
        self.create_internal(request, false)
    }

    pub fn create_pending_pack_install(
        &mut self,
        request: &CreateInstanceRequest,
    ) -> Result<InstanceView> {
        if request.isolation == IsolationMode::Shared {
            bail!(
                "共享实例会与默认实例共用游戏目录，不能执行整合包安装；请使用 modded 或 full 隔离"
            );
        }
        self.create_internal(request, true)
    }

    pub fn rename(&mut self, id: &str, name: &str) -> Result<InstanceView> {
        self.ensure_manifest_mutable(id)?;
        let name = validate_name(name)?;
        let index = self
            .store
            .instances
            .iter()
            .position(|instance| instance.id == id)
            .with_context(|| format!("实例不存在：{id}"))?;
        let previous_record = self.store.instances[index].clone();
        let previous_manifest = self.manifests.get(id).cloned();
        let root = self.instance_dir_for(&self.store.instances[index]);
        let mut manifest = self.manifest_for(&self.store.instances[index]);
        manifest.name = name.clone();
        manifest.touch();
        if let Err(error) = write_instance_manifest(&root, &manifest) {
            self.store.instances[index] = previous_record;
            return Err(error);
        }
        self.store.instances[index].name = name;
        if let Err(error) = self.persist() {
            self.store.instances[index] = previous_record;
            if let Some(previous_manifest) = previous_manifest {
                let _ = write_instance_manifest(&root, &previous_manifest);
            }
            return Err(error);
        }
        self.manifests.insert(id.to_string(), manifest);
        Ok(self.view(&self.store.instances[index]))
    }

    pub fn copy(&mut self, id: &str, name: &str) -> Result<InstanceView> {
        self.ensure_manifest_mutable(id)?;
        if self.store.instances.len() >= MAX_INSTANCES {
            bail!("最多只能创建 {MAX_INSTANCES} 个实例");
        }
        let name = validate_name(name)?;
        let source = self
            .store
            .instances
            .iter()
            .find(|instance| instance.id == id)
            .cloned()
            .with_context(|| format!("实例不存在：{id}"))?;
        if source.id == DEFAULT_INSTANCE_ID {
            bail!("默认实例共享安装根目录，不能直接复制；请先创建隔离实例");
        }
        // Shared instances keep game data in the install root. Copying the
        // whole shared root would clone every instance's data, so copy only
        // the instance metadata and let the new record keep the Shared policy.
        let source_root = if self
            .manifests
            .get(&source.id)
            .is_some_and(|manifest| manifest.isolation == IsolationMode::Shared)
        {
            self.instance_dir_for(&source)
        } else {
            self.game_root_for(&source)
        };
        if !source_root.is_dir() {
            bail!("源实例目录不存在：{}", source_root.display());
        }
        let new_id = self.next_instance_id();
        let target_root = self.instances_root.join(&new_id);
        safe_absolute_directory(&target_root).with_context(|| {
            format!("create copied instance directory {}", target_root.display())
        })?;
        if let Err(error) = copy_instance_tree(&source_root, &target_root) {
            let _ = quarantine_and_remove_instance_dir(&self.instances_root, &new_id, &target_root);
            return Err(error);
        }
        let mut manifest = self.manifest_for(&source);
        manifest.id = new_id.clone();
        manifest.name = name.clone();
        manifest.created_at = unix_seconds();
        manifest.updated_at = manifest.created_at;
        if let Err(error) = write_instance_manifest(&target_root, &manifest) {
            let _ = quarantine_and_remove_instance_dir(&self.instances_root, &new_id, &target_root);
            return Err(error);
        }
        for marker in [
            PACK_INSTALL_STATE_DIR.to_string() + "/" + PACK_INSTALL_PENDING_FILE,
            PACK_INSTALL_STATE_DIR.to_string() + "/" + PACK_INSTALL_COMPLETE_FILE,
            launcher_core::GAME_INSTALL_STATE_RELATIVE_PATH.to_string(),
        ] {
            let marker = target_root.join(marker);
            if marker.is_file() {
                let _ = fs::remove_file(marker);
            }
        }
        let record = InstanceRecord {
            id: new_id.clone(),
            name,
            server: manifest.server.clone(),
            auto_join: manifest.auto_join,
            minecraft_version: Some(manifest.minecraft_version.clone()),
            loader: manifest.loader.clone(),
            directory: None,
        };
        self.store.instances.push(record);
        self.manifests.insert(new_id.clone(), manifest);
        if let Err(error) = self.persist() {
            self.store.instances.pop();
            self.manifests.remove(&new_id);
            let _ = quarantine_and_remove_instance_dir(&self.instances_root, &new_id, &target_root);
            return Err(error);
        }
        let record = self
            .store
            .instances
            .iter()
            .find(|record| record.id == new_id)
            .context("copied instance disappeared")?;
        Ok(self.view(record))
    }

    pub fn complete_pack_install(&mut self, id: &str) -> Result<()> {
        let id = id.trim();
        if !self
            .store
            .instances
            .iter()
            .any(|instance| instance.id == id)
        {
            bail!("实例不存在：{id}");
        }
        let root = self.marker_root_for_id(id);
        let state_dir = safe_directory(&root, PACK_INSTALL_STATE_DIR)?;
        let pending = state_dir.join(PACK_INSTALL_PENDING_FILE);
        let complete = state_dir.join(PACK_INSTALL_COMPLETE_FILE);

        // Mark success before removing the pending marker. If the process dies
        // between these operations, startup recovery keeps the instance.
        let complete_result = if regular_file_exists(&complete) {
            Ok(())
        } else {
            atomic_write_file(&complete, id.as_bytes())
        };
        let pending_result = match fs::remove_file(&pending) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error).with_context(|| format!("remove {}", pending.display())),
        };
        if pending_result.is_ok() {
            let _ = fs::remove_file(&complete);
        }
        complete_result.and(pending_result)?;
        if self.legacy_index_compatible()
            && let Err(error) = self.persist()
        {
            log::warn!("could not refresh legacy index after pack install: {error:#}");
        }
        Ok(())
    }

    pub fn prepare_pack_install_commit(
        &self,
        id: &str,
        transaction: &mut FileTransaction,
    ) -> Result<()> {
        let id = id.trim();
        if !self
            .store
            .instances
            .iter()
            .any(|instance| instance.id == id)
        {
            bail!("实例不存在：{id}");
        }
        let root = self.marker_root_for_id(id);
        let state_dir = safe_directory(&root, PACK_INSTALL_STATE_DIR)?;
        let complete = state_dir.join(PACK_INSTALL_COMPLETE_FILE);
        transaction.prepare_path(&complete)?;
        atomic_write_file(&complete, id.as_bytes())
    }

    fn create_internal(
        &mut self,
        request: &CreateInstanceRequest,
        pending_pack_install: bool,
    ) -> Result<InstanceView> {
        if self.store.instances.len() >= MAX_INSTANCES {
            bail!("最多只能创建 {MAX_INSTANCES} 个实例");
        }
        let name = validate_name(&request.name)?;
        let server = validate_server_for_instance(&request.server, request.auto_join)?;
        let minecraft_version = Some(validate_minecraft_version(
            request.minecraft_version.as_deref().unwrap_or("1.21.1"),
        )?);
        let loader = validate_loader(request.loader.clone())?;
        let id = self.next_instance_id();
        let root = self.instances_root.join(&id);
        safe_absolute_directory(&root)
            .with_context(|| format!("create instance directory {}", root.display()))?;
        let record = InstanceRecord {
            id: id.clone(),
            name,
            server,
            auto_join: request.auto_join,
            minecraft_version,
            loader,
            directory: None,
        };
        let manifest = manifest_from_new_request(&record, request);
        if let Err(error) = write_instance_manifest(&root, &manifest) {
            self.cleanup_uncommitted_instance_dir(&id, &root);
            return Err(error);
        }
        if pending_pack_install && let Err(error) = self.write_pack_install_marker(&root, &id) {
            self.cleanup_uncommitted_instance_dir(&id, &root);
            return Err(error);
        }

        let previous_active = self.store.active_id.clone();
        self.store.instances.push(record);
        self.store.active_id = id.clone();
        self.manifests.insert(id.clone(), manifest);
        if let Err(error) = self.persist() {
            self.store.instances.pop();
            self.store.active_id = previous_active;
            self.manifests.remove(&id);
            self.cleanup_uncommitted_instance_dir(&id, &root);
            return Err(error);
        }
        self.active_view()
    }

    fn cleanup_uncommitted_instance_dir(&mut self, id: &str, root: &Path) {
        if let Err(error) = quarantine_and_remove_instance_dir(&self.instances_root, id, root) {
            log::warn!(
                "could not remove uncommitted instance directory {}: {error:#}",
                root.display()
            );
            self.record_recovery_issue(
                id,
                root.to_string_lossy(),
                format!(
                    "实例创建失败后无法清理目录：{error:#}；目录已保留，请检查后手动清理，避免后续启动误识别。"
                ),
            );
        }
    }

    pub fn apply_server_sync_metadata(
        &mut self,
        id: &str,
        expected_server: &str,
        minecraft_version: Option<&str>,
        loader: Option<LoaderRef>,
        auto_join: Option<bool>,
    ) -> Result<bool> {
        let expected_server = expected_server.trim();
        let minecraft_version = minecraft_version
            .map(validate_minecraft_version)
            .transpose()?;
        let loader = validate_loader(loader)?;
        let Some(index) = self
            .store
            .instances
            .iter()
            .position(|instance| instance.id == id)
        else {
            return Ok(false);
        };
        self.ensure_manifest_mutable(id)?;
        if self.store.instances[index].server.trim() != expected_server {
            return Ok(false);
        }

        let previous = self.store.instances[index].clone();
        let record = &mut self.store.instances[index];
        if let Some(minecraft_version) = minecraft_version {
            record.minecraft_version = Some(minecraft_version);
        }
        record.loader = loader;
        if let Some(auto_join) = auto_join {
            record.auto_join = auto_join;
        }
        if *record == previous {
            return Ok(true);
        }
        let root = self.instance_dir_for(&self.store.instances[index]);
        let previous_manifest = self.manifests.get(id).cloned();
        let mut manifest = self.manifest_for(&self.store.instances[index]);
        manifest.name = self.store.instances[index].name.clone();
        manifest.server = self.store.instances[index].server.clone();
        manifest.auto_join = self.store.instances[index].auto_join;
        manifest.minecraft_version = self.store.instances[index]
            .minecraft_version
            .clone()
            .unwrap_or_else(|| "1.21.1".to_string());
        manifest.loader = self.store.instances[index].loader.clone();
        manifest.touch();
        if let Err(error) = write_instance_manifest(&root, &manifest) {
            self.store.instances[index] = previous;
            return Err(error);
        }
        if let Err(error) = self.persist() {
            self.store.instances[index] = previous;
            if let Some(previous_manifest) = previous_manifest {
                let _ = write_instance_manifest(&root, &previous_manifest);
            }
            return Err(error);
        }
        self.manifests.insert(id.to_string(), manifest);
        Ok(true)
    }

    #[cfg(test)]
    pub fn update_server_for(&mut self, id: &str, server: &str) -> Result<InstanceView> {
        self.update_server_for_with_auto_join(id, server, None)
    }

    pub fn update_server_for_with_auto_join(
        &mut self,
        id: &str,
        server: &str,
        requested_auto_join: Option<bool>,
    ) -> Result<InstanceView> {
        self.ensure_manifest_mutable(id)?;
        let index = self
            .store
            .instances
            .iter()
            .position(|instance| instance.id == id)
            .with_context(|| format!("实例不存在：{id}"))?;
        let server = server.trim();
        let auto_join = if server.is_empty() {
            false
        } else {
            requested_auto_join.unwrap_or(self.store.instances[index].auto_join)
        };
        let server = validate_server_for_instance(server, auto_join)?;
        let previous = self.store.instances[index].clone();
        self.store.instances[index].server = server;
        self.store.instances[index].auto_join = auto_join;
        let root = self.instance_dir_for(&self.store.instances[index]);
        let previous_manifest = self.manifests.get(id).cloned();
        let mut manifest = self.manifest_for(&self.store.instances[index]);
        manifest.server = self.store.instances[index].server.clone();
        manifest.auto_join = self.store.instances[index].auto_join;
        manifest.touch();
        if let Err(error) = write_instance_manifest(&root, &manifest) {
            self.store.instances[index] = previous;
            return Err(error);
        }
        if let Err(error) = self.persist() {
            self.store.instances[index] = previous;
            if let Some(previous_manifest) = previous_manifest {
                let _ = write_instance_manifest(&root, &previous_manifest);
            }
            return Err(error);
        }
        self.manifests.insert(id.to_string(), manifest);
        Ok(self.view(&self.store.instances[index]))
    }

    pub(crate) fn update_active_java(
        &mut self,
        id: &str,
        expected: &InstanceJavaConfig,
        next: InstanceJavaConfig,
    ) -> Result<()> {
        if self.store.active_id != id {
            bail!("实例已切换，请重新选择 Java");
        }
        self.ensure_manifest_mutable(id)?;
        let record = self.active_record()?;
        let root = self.instance_dir_for(record);
        ensure_safe_directory_path(&root, true)?;
        let mut manifest = self.manifest_for(record);
        if &manifest.java != expected || read_instance_manifest(&root)? != manifest {
            bail!("实例清单或 Java 设置已变化，请刷新后重试");
        }
        if manifest.java != next {
            manifest.java = next;
            manifest.touch();
            // Java is stored only in the per-instance manifest.
            write_instance_manifest(&root, &manifest)?;
            self.manifests.insert(id.into(), manifest);
        }
        Ok(())
    }

    pub fn update_isolation(
        &mut self,
        instance_id: &str,
        expected_isolation: IsolationMode,
        isolation: IsolationMode,
    ) -> Result<InstanceView> {
        let id = instance_id.trim();
        if id.is_empty() {
            bail!("实例 ID 为空");
        }
        if id == DEFAULT_INSTANCE_ID {
            bail!("默认实例固定使用 shared 隔离模式，不能切换");
        }
        let Some(index) = self
            .store
            .instances
            .iter()
            .position(|instance| instance.id == id)
        else {
            bail!("实例不存在：{id}");
        };
        if self.store.active_id != id {
            bail!("只能切换当前实例的隔离模式；实例 {id} 已不是当前实例，请刷新后重试");
        }
        let record = self.store.instances[index].clone();
        let current_manifest = self.manifest_for(&record);
        if current_manifest.isolation != expected_isolation {
            bail!(
                "实例隔离模式已变化：期望 {}，当前为 {}，请刷新后重试",
                isolation_name(expected_isolation),
                isolation_name(current_manifest.isolation)
            );
        }
        if current_manifest.isolation == IsolationMode::Shared || isolation == IsolationMode::Shared
        {
            bail!("当前版本不支持在 shared 与独立隔离模式之间切换，以免改变游戏根目录或混用存档");
        }
        if current_manifest.isolation == isolation {
            bail!(
                "实例已经处于 {} 隔离模式，无需重复切换",
                isolation_name(isolation)
            );
        }
        let Some(target) = isolation_target(current_manifest.isolation) else {
            bail!("仅支持非默认独立实例在 modded 与 full 之间切换");
        };
        if isolation != target {
            bail!("仅支持非默认独立实例在 modded 与 full 之间切换");
        }
        self.ensure_manifest_mutable(id)?;

        let instance_root = self.instance_dir_for(&record);
        ensure_safe_directory_path(&instance_root, true).with_context(|| {
            format!(
                "实例目录不安全，无法切换隔离模式：{}",
                instance_root.display()
            )
        })?;
        let disk_manifest = read_instance_manifest(&instance_root).with_context(|| {
            format!("无法安全读取实例清单，可能已损坏或包含重解析点（实例：{id}）")
        })?;
        if disk_manifest != current_manifest {
            bail!("实例清单已发生变化，请刷新实例状态后重试（实例：{id}）");
        }
        self.inspect_isolation_transition(&record, &disk_manifest, isolation)?;

        let mut manifest = disk_manifest;
        manifest.isolation = isolation;
        manifest.touch();
        write_instance_manifest(&instance_root, &manifest)
            .with_context(|| format!("写入实例清单失败（实例：{id}）"))?;
        self.manifests.insert(id.to_string(), manifest);
        if let Err(index_error) = self.persist() {
            return self.rollback_isolation_after_index_failure(
                id,
                &instance_root,
                &current_manifest,
                isolation,
                index_error,
            );
        }
        Ok(self.view(&self.store.instances[index]))
    }

    fn rollback_isolation_after_index_failure(
        &mut self,
        id: &str,
        instance_root: &Path,
        previous_manifest: &InstanceManifest,
        attempted_isolation: IsolationMode,
        index_error: anyhow::Error,
    ) -> Result<InstanceView> {
        match write_instance_manifest(instance_root, previous_manifest) {
            Ok(()) => {
                self.manifests
                    .insert(id.to_string(), previous_manifest.clone());
                Err(index_error.context("保存实例索引失败，已回滚实例清单隔离模式"))
            }
            Err(rollback_error) => {
                log::error!(
                    "could not roll back instance manifest for {id} after index write failure: {rollback_error:#}"
                );
                match read_instance_manifest(instance_root) {
                    Ok(actual_manifest) if actual_manifest.id == id => {
                        let actual_isolation = actual_manifest.isolation;
                        let state_note = if actual_isolation == previous_manifest.isolation {
                            "磁盘已保留原隔离模式"
                        } else if actual_isolation == attempted_isolation {
                            "磁盘已生效新隔离模式"
                        } else {
                            "磁盘清单已发生变化"
                        };
                        self.manifests.insert(id.to_string(), actual_manifest);
                        Err(index_error.context(format!(
                            "保存实例索引失败，且回滚实例清单失败：{rollback_error:#}；已按磁盘清单同步内存状态（{state_note}：{}）",
                            isolation_name(actual_isolation)
                        )))
                    }
                    Ok(_) => {
                        let message = format!(
                            "保存实例索引失败，且回滚实例清单失败：{rollback_error:#}；磁盘清单中的实例 ID 已变化，已阻止后续修改，请刷新实例列表检查"
                        );
                        self.immutable_manifests.insert(id.to_string());
                        self.manifest_errors.insert(id.to_string(), message.clone());
                        Err(index_error.context(message))
                    }
                    Err(read_error) => {
                        let message = format!(
                            "保存实例索引失败，且回滚实例清单失败：{rollback_error:#}；无法重新读取实例清单核验状态：{read_error:#}。已保留最后成功写入的隔离模式（{}）并阻止后续修改，请刷新实例列表检查",
                            isolation_name(attempted_isolation)
                        );
                        self.immutable_manifests.insert(id.to_string());
                        self.manifest_errors.insert(id.to_string(), message.clone());
                        Err(index_error.context(message))
                    }
                }
            }
        }
    }

    pub fn remove(&mut self, id: &str, fallback_active: &str) -> Result<()> {
        let id = id.trim();
        if id == DEFAULT_INSTANCE_ID {
            bail!("默认实例不能删除");
        }
        let index = self
            .store
            .instances
            .iter()
            .position(|instance| instance.id == id)
            .with_context(|| format!("实例不存在：{id}"))?;
        let root = self.instance_dir_for(&self.store.instances[index]);
        let directory = root
            .file_name()
            .and_then(|name| name.to_str())
            .context("实例目录名无效")?
            .to_string();
        let cleanup_root = root != self.install_root && root.starts_with(&self.instances_root);
        if cleanup_root {
            validate_directory_name(&directory)?;
        }
        let removed = self.store.instances.remove(index);
        let previous_active = self.store.active_id.clone();
        if previous_active == id {
            self.store.active_id = self
                .store
                .instances
                .iter()
                .find(|instance| instance.id == fallback_active)
                .or_else(|| self.store.instances.first())
                .map(|instance| instance.id.clone())
                .unwrap_or_default();
        }
        if cleanup_root {
            self.store.pending_deletions.push(PendingInstanceDeletion {
                id: id.to_string(),
                directory,
            });
        }

        if let Err(error) = self.persist() {
            self.store.instances.insert(index, removed);
            self.store.active_id = previous_active;
            self.store.pending_deletions.retain(|entry| entry.id != id);
            return Err(error);
        }
        self.manifests.remove(id);
        self.manifest_errors.remove(id);

        if cleanup_root {
            match quarantine_and_remove_instance_dir(&self.instances_root, id, &root) {
                Ok(()) => {
                    self.store.pending_deletions.retain(|entry| entry.id != id);
                    if let Err(error) = self.persist() {
                        log::warn!(
                            "could not persist completed instance deletion {}: {error:#}",
                            id
                        );
                    }
                }
                Err(error) => {
                    log::warn!(
                        "could not remove instance directory {}: {error:#}; deletion will be retried on the next startup",
                        root.display()
                    );
                }
            }
        }
        Ok(())
    }

    fn normalize(&mut self, default_server: &str) -> Result<()> {
        let migrating_from_v1 = self.store.version == LEGACY_STORE_VERSION;

        let mut seen = HashSet::with_capacity(self.store.instances.len());
        for instance in &mut self.store.instances {
            validate_id(&instance.id)?;
            if !seen.insert(instance.id.clone()) {
                bail!("duplicate instance id: {}", instance.id);
            }
            if instance
                .directory
                .as_deref()
                .is_some_and(|directory| validate_directory_name(directory).is_err())
            {
                log::warn!(
                    "instance {} has an unsafe directory override; falling back to its id",
                    instance.id
                );
                instance.directory = None;
            }
            instance.name =
                validate_name(&instance.name).unwrap_or_else(|_| format!("服务器 {}", instance.id));
            if instance.server.trim().is_empty() {
                if instance.auto_join {
                    instance.server = default_server.to_string();
                }
            } else {
                instance.server = validate_server(&instance.server)
                    .unwrap_or_else(|_| default_server.to_string());
            }
            instance.minecraft_version = Some(
                instance
                    .minecraft_version
                    .as_deref()
                    .and_then(|value| validate_minecraft_version(value).ok())
                    .unwrap_or_else(|| "1.21.1".to_string()),
            );
            instance.loader = instance
                .loader
                .clone()
                .and_then(|loader| validate_loader(Some(loader)).ok().flatten());
            if migrating_from_v1
                && instance.id == DEFAULT_INSTANCE_ID
                && instance.server == default_server
                && instance.loader.is_none()
            {
                instance.loader = Some(LoaderRef {
                    kind: LoaderKind::NeoForge,
                    version: "21.1.268".to_string(),
                });
            }
        }

        // A directory override must never be able to point another instance at
        // an unrelated directory. Reserve the record id itself and reject
        // duplicate or cross-instance overrides deterministically.
        let ids = self
            .store
            .instances
            .iter()
            .map(|instance| instance.id.to_ascii_lowercase())
            .collect::<HashSet<_>>();
        let mut explicit_directories = HashSet::new();
        for instance in &mut self.store.instances {
            let Some(directory) = instance.directory.as_deref() else {
                continue;
            };
            let key = directory.to_ascii_lowercase();
            let conflicts_with_other_id =
                key != instance.id.to_ascii_lowercase() && ids.contains(&key);
            if conflicts_with_other_id || !explicit_directories.insert(key) {
                log::warn!(
                    "instance {} has a conflicting directory override {}; falling back to its id",
                    instance.id,
                    directory
                );
                instance.directory = None;
            }
        }
        self.enforce_unique_instance_directories();

        self.store.version = STORE_VERSION;
        self.repair_active_id();
        Ok(())
    }

    /// Removes index entries that resolve to a directory already owned by
    /// another record. The record whose ID matches the directory name wins;
    /// otherwise the first record wins deterministically. This repairs
    /// aliases left by an earlier recovery instead of failing every launch.
    fn enforce_unique_instance_directories(&mut self) {
        let mut kept_by_directory: BTreeMap<String, usize> = BTreeMap::new();
        let mut removed = Vec::new();
        for index in 0..self.store.instances.len() {
            if self.store.instances[index].id == DEFAULT_INSTANCE_ID {
                continue;
            }
            let resolved = self.store.instances[index]
                .directory
                .as_deref()
                .unwrap_or(&self.store.instances[index].id)
                .to_ascii_lowercase();
            match kept_by_directory.get(&resolved).copied() {
                None => {
                    kept_by_directory.insert(resolved, index);
                }
                Some(kept_index) => {
                    let current_matches = self.store.instances[index]
                        .id
                        .eq_ignore_ascii_case(&resolved);
                    let kept_matches = self.store.instances[kept_index]
                        .id
                        .eq_ignore_ascii_case(&resolved);
                    if current_matches && !kept_matches {
                        removed.push(kept_index);
                        kept_by_directory.insert(resolved, index);
                        log::warn!(
                            "instance {} claims a directory already used by {}; keeping the directory owner",
                            self.store.instances[kept_index].id,
                            self.store.instances[index].id
                        );
                    } else {
                        removed.push(index);
                        log::warn!(
                            "instance {} resolves to the same directory as {}; removing the alias",
                            self.store.instances[index].id,
                            self.store.instances[kept_index].id
                        );
                    }
                }
            }
        }
        if removed.is_empty() {
            return;
        }
        removed.sort_unstable();
        removed.dedup();
        for index in removed.into_iter().rev() {
            let record = self.store.instances.remove(index);
            self.manifests.remove(&record.id);
            self.manifest_errors.remove(&record.id);
        }
        self.repair_active_id();
    }

    fn reconcile_manifests(
        &mut self,
        default_server: &str,
        recover_unindexed_manifests: bool,
    ) -> Result<()> {
        let scanned = self.scan_manifest_directories();
        let mut by_id: BTreeMap<String, Vec<ScannedInstanceManifest>> = BTreeMap::new();
        for item in scanned {
            by_id
                .entry(item.manifest.id.clone())
                .or_default()
                .push(item);
        }
        for candidates in by_id.values_mut() {
            candidates.sort_by(|left, right| left.directory.cmp(&right.directory));
        }

        let known_ids = self
            .store
            .instances
            .iter()
            .map(|record| record.id.clone())
            .collect::<HashSet<_>>();
        let mut used_directories = self
            .store
            .instances
            .iter()
            .filter(|record| record.id != DEFAULT_INSTANCE_ID)
            .map(|record| {
                record
                    .directory
                    .as_deref()
                    .unwrap_or(&record.id)
                    .to_ascii_lowercase()
            })
            .collect::<HashSet<_>>();
        let mut adopted = Vec::new();
        if recover_unindexed_manifests {
            for (id, candidates) in &by_id {
                if known_ids.contains(id) {
                    continue;
                }
                let Some(candidate) = candidates.first() else {
                    continue;
                };
                if candidates.len() > 1 {
                    self.manifest_errors.insert(
                        id.clone(),
                        format!(
                            "多个目录声明了同一实例 ID：{}；采用 {}",
                            candidates
                                .iter()
                                .map(|candidate| candidate.directory.as_str())
                                .collect::<Vec<_>>()
                                .join(", "),
                            candidate.directory
                        ),
                    );
                }
                let directory_key = candidate.directory.to_ascii_lowercase();
                if !used_directories.insert(directory_key) {
                    log::warn!(
                        "not adopting instance manifest {} from {} because its directory is already used",
                        id,
                        candidate.directory
                    );
                    continue;
                }
                adopted.push(candidate.clone());
            }
        }
        for candidate in adopted {
            let mut record = record_from_manifest(&candidate.manifest, default_server);
            record.directory = Some(candidate.directory.clone());
            if self
                .store
                .instances
                .iter()
                .any(|record| record.id == candidate.manifest.id)
            {
                continue;
            }
            self.manifests
                .insert(record.id.clone(), candidate.manifest.clone());
            self.store.instances.push(record);
        }

        for index in 0..self.store.instances.len() {
            let record_id = self.store.instances[index].id.clone();
            if record_id == DEFAULT_INSTANCE_ID {
                self.store.instances[index].directory = None;
            } else {
                let expected = self.store.instances[index]
                    .directory
                    .clone()
                    .unwrap_or_else(|| record_id.clone());
                let expected_root = self.instances_root.join(&expected);
                let expected_matches = fs::symlink_metadata(&expected_root)
                    .is_ok_and(|metadata| metadata.is_dir() && !is_link_or_reparse(&metadata))
                    && read_instance_manifest(&expected_root)
                        .map(|manifest| manifest.id == record_id)
                        .unwrap_or(false);
                if !expected_matches && let Some(candidates) = by_id.get(&record_id) {
                    let expected_key = expected.to_ascii_lowercase();
                    let mut available = candidates.iter().filter(|candidate| {
                        let key = candidate.directory.to_ascii_lowercase();
                        key == expected_key || !used_directories.contains(&key)
                    });
                    let first = available.next();
                    if available.next().is_none()
                        && let Some(candidate) = first
                    {
                        used_directories.remove(&expected_key);
                        used_directories.insert(candidate.directory.to_ascii_lowercase());
                        self.store.instances[index].directory = Some(candidate.directory.clone());
                    }
                }
            }

            let root = self.instance_dir_for(&self.store.instances[index]);
            safe_absolute_directory(&root)
                .with_context(|| format!("create instance directory {}", root.display()))?;
            let record = self.store.instances[index].clone();
            let mut manifest_immutable = false;
            match read_instance_manifest(&root) {
                Ok(mut manifest) if manifest.id == record_id => {
                    self.sanitize_manifest(&mut manifest, default_server);
                    let repair_default_isolation = record_id == DEFAULT_INSTANCE_ID
                        && manifest.isolation != IsolationMode::Shared;
                    if repair_default_isolation {
                        manifest.isolation = IsolationMode::Shared;
                    }
                    self.mirror_record_from_manifest(index, &manifest);
                    if repair_default_isolation {
                        write_instance_manifest(&root, &manifest).with_context(|| {
                            format!(
                                "repair default instance isolation manifest {}",
                                root.join(INSTANCE_MANIFEST_RELATIVE_PATH).display()
                            )
                        })?;
                    }
                    self.manifests.insert(record_id.clone(), manifest);
                }
                Ok(manifest) => {
                    let manifest_path = root.join(INSTANCE_MANIFEST_RELATIVE_PATH);
                    let backup = match backup_corrupt_instance_manifest(&root) {
                        Ok(backup) => Some(backup),
                        Err(error) => {
                            log::warn!(
                                "could not back up mismatched instance manifest {}: {error:#}",
                                manifest_path.display()
                            );
                            None
                        }
                    };
                    let message = match backup.as_ref() {
                        Some(backup) => format!(
                            "实例目录中的 manifest ID 为 {}，期望 {}；已备份到 {} 并根据索引重建",
                            manifest.id,
                            record_id,
                            backup.display()
                        ),
                        None => format!(
                            "实例目录中的 manifest ID 为 {}，期望 {}；未使用该 manifest 并根据索引重建",
                            manifest.id, record_id
                        ),
                    };
                    self.manifest_errors.insert(record_id.clone(), message);
                    let manifest = manifest_from_record(&record, default_server);
                    if backup.is_some() {
                        write_instance_manifest(&root, &manifest).with_context(|| {
                            format!(
                                "rebuild mismatched instance manifest {}",
                                manifest_path.display()
                            )
                        })?;
                    }
                    self.manifests.insert(record_id.clone(), manifest);
                }
                Err(error) => {
                    let manifest_path = root.join(INSTANCE_MANIFEST_RELATIVE_PATH);
                    let unsupported_schema = instance_manifest_schema_version(&root)
                        .ok()
                        .flatten()
                        .filter(|version| *version != INSTANCE_MANIFEST_SCHEMA_VERSION);
                    if let Some(version) = unsupported_schema {
                        manifest_immutable = true;
                        self.immutable_manifests.insert(record_id.clone());
                        self.manifest_errors.insert(
                            record_id.clone(),
                            format!(
                                "实例 manifest schemaVersion={version} 不是当前支持的 {INSTANCE_MANIFEST_SCHEMA_VERSION}；已保留原文件，并从索引读取实例"
                            ),
                        );
                        self.manifests.insert(
                            record_id.clone(),
                            manifest_from_record(&record, default_server),
                        );
                    } else {
                        let manifest_exists = manifest_path.is_file();
                        let backup = if manifest_exists {
                            match backup_corrupt_instance_manifest(&root) {
                                Ok(backup) => Some(backup),
                                Err(backup_error) => {
                                    log::warn!(
                                        "could not back up corrupt instance manifest {}: {backup_error:#}",
                                        manifest_path.display()
                                    );
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        if manifest_exists && backup.is_none() {
                            manifest_immutable = true;
                            self.immutable_manifests.insert(record_id.clone());
                            self.manifest_errors.insert(
                                record_id.clone(),
                                format!(
                                    "实例 manifest 损坏且无法备份（{error:#}）；已保留原文件并从索引读取实例"
                                ),
                            );
                            self.manifests.insert(
                                record_id.clone(),
                                manifest_from_record(&record, default_server),
                            );
                        } else if let Some(backup) = backup {
                            self.manifest_errors.insert(
                                record_id.clone(),
                                format!(
                                    "实例 manifest 损坏（{error:#}），已备份到 {}，并根据索引重建",
                                    backup.display()
                                ),
                            );
                            let manifest = manifest_from_record(&record, default_server);
                            write_instance_manifest(&root, &manifest).with_context(|| {
                                format!("rebuild instance manifest {}", manifest_path.display())
                            })?;
                            self.manifests.insert(record_id.clone(), manifest);
                        } else {
                            let manifest = manifest_from_record(&record, default_server);
                            write_instance_manifest(&root, &manifest).with_context(|| {
                                format!("rebuild instance manifest {}", manifest_path.display())
                            })?;
                            self.manifests.insert(record_id.clone(), manifest);
                        }
                    }
                }
            }
            if !manifest_immutable {
                self.immutable_manifests.remove(&record_id);
            }
            let GameRecordPaths {
                instance_dir,
                game_root,
            } = {
                let record = &self.store.instances[index];
                GameRecordPaths {
                    instance_dir: self.instance_dir_for(record),
                    game_root: self.game_root_for(record),
                }
            };
            if !manifest_immutable
                && let (Some(mut manifest), Ok(managed)) = (
                    self.manifests.get(&record_id).cloned(),
                    ManagedFileStore::load(&game_root),
                )
                && manifest.managed_files_version != managed.revision
            {
                manifest.managed_files_version = managed.revision;
                if let Err(error) = write_instance_manifest(&instance_dir, &manifest) {
                    log::warn!(
                        "could not record managed-file revision for instance {}: {error:#}",
                        manifest.id
                    );
                } else {
                    self.manifests.insert(record_id.clone(), manifest);
                }
            }
        }
        self.enforce_unique_instance_directories();
        Ok(())
    }

    fn scan_manifest_directories(&self) -> Vec<ScannedInstanceManifest> {
        let entries = match fs::read_dir(&self.instances_root) {
            Ok(entries) => entries,
            Err(error) => {
                log::warn!(
                    "could not scan instance manifests in {}: {error}",
                    self.instances_root.display()
                );
                return Vec::new();
            }
        };
        let mut manifests = Vec::new();
        for entry in entries.flatten() {
            let metadata = match fs::symlink_metadata(entry.path()) {
                Ok(metadata) => metadata,
                Err(error) => {
                    log::warn!(
                        "could not inspect instance directory {}: {error}",
                        entry.path().display()
                    );
                    continue;
                }
            };
            if !metadata.is_dir() || is_link_or_reparse(&metadata) {
                continue;
            }
            let Some(directory) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if directory.starts_with(".mossbridge-trash-")
                || validate_directory_name(&directory).is_err()
            {
                continue;
            }
            let root = entry.path();
            match read_instance_manifest(&root) {
                Ok(manifest) => manifests.push(ScannedInstanceManifest {
                    directory,
                    manifest,
                }),
                Err(error) => {
                    if root
                        .join(INSTANCE_MANIFEST_RELATIVE_PATH)
                        .symlink_metadata()
                        .is_ok()
                    {
                        log::warn!(
                            "could not read instance manifest in {}: {error:#}",
                            root.display()
                        );
                    }
                }
            }
        }
        manifests
    }

    fn sanitize_manifest(&self, manifest: &mut InstanceManifest, default_server: &str) {
        manifest.name =
            validate_name(&manifest.name).unwrap_or_else(|_| format!("服务器 {}", manifest.id));
        manifest.server = validate_server_for_instance(&manifest.server, manifest.auto_join)
            .unwrap_or_else(|_| {
                if manifest.auto_join {
                    default_server.to_string()
                } else {
                    String::new()
                }
            });
        manifest.minecraft_version = validate_minecraft_version(&manifest.minecraft_version)
            .unwrap_or_else(|_| "1.21.1".to_string());
        manifest.loader = manifest
            .loader
            .clone()
            .and_then(|loader| validate_loader(Some(loader)).ok().flatten());
    }

    fn mirror_record_from_manifest(&mut self, index: usize, manifest: &InstanceManifest) {
        let record = &mut self.store.instances[index];
        record.name = manifest.name.clone();
        record.server = manifest.server.clone();
        record.auto_join = manifest.auto_join;
        record.minecraft_version = Some(manifest.minecraft_version.clone());
        record.loader = manifest.loader.clone();
    }

    fn manifest_for(&self, record: &InstanceRecord) -> InstanceManifest {
        self.manifests
            .get(&record.id)
            .cloned()
            .unwrap_or_else(|| manifest_from_record(record, &record.server))
    }

    fn ensure_manifest_mutable(&self, id: &str) -> Result<()> {
        if self.immutable_manifests.contains(id) {
            bail!(
                "实例 manifest 使用了当前不支持或无法安全备份的格式；已保留原文件，请先修复或升级 manifest 后再修改实例设置（实例：{id}）"
            );
        }
        Ok(())
    }

    fn ensure_roots(&self) -> Result<()> {
        safe_absolute_directory(&self.install_root)
            .with_context(|| format!("create install root {}", self.install_root.display()))?;
        safe_absolute_directory(&self.instances_root).with_context(|| {
            format!(
                "create instances directory {}",
                self.instances_root.display()
            )
        })?;
        for instance in &self.store.instances {
            let root = self.instance_dir_for(instance);
            safe_absolute_directory(&root)
                .with_context(|| format!("create instance directory {}", root.display()))?;
            let runtime_root = self.runtime_root_for(instance);
            safe_absolute_directory(&runtime_root).with_context(|| {
                format!(
                    "create instance runtime directory {}",
                    runtime_root.display()
                )
            })?;
        }
        Ok(())
    }

    fn recover_interrupted_transactions(&mut self) -> HashSet<String> {
        let mut failures = HashSet::new();
        let mut root_results = BTreeMap::new();
        let mut root_errors = BTreeMap::new();
        let instance_paths = self
            .store
            .instances
            .iter()
            .map(|instance| {
                (
                    instance.id.clone(),
                    self.instance_dir_for(instance),
                    self.game_root_for(instance),
                    self.runtime_root_for(instance),
                )
            })
            .collect::<Vec<_>>();
        for (_, _, game_root, runtime_root) in &instance_paths {
            for root in [game_root.clone(), runtime_root.clone()] {
                root_results.entry(root).or_insert_with(|| {
                    // Recovery of a shared root is idempotent; run it once and
                    // let every referencing instance observe the same result.
                    true
                });
            }
        }
        for root in root_results.keys().cloned().collect::<Vec<_>>() {
            match FileTransaction::recover(&root) {
                Ok(0) => {}
                Ok(recovered) => log::warn!(
                    "recovered {recovered} interrupted transaction(s) in {}",
                    root.display()
                ),
                Err(error) => {
                    root_results.insert(root.clone(), false);
                    root_errors.insert(root.clone(), format!("{error:#}"));
                    log::warn!(
                        "could not recover interrupted transactions in {}: {error:#}",
                        root.display()
                    );
                }
            }
        }
        let mut issues = Vec::new();
        for (id, instance_dir, game_root, runtime_root) in instance_paths {
            let failed_root = [&game_root, &runtime_root]
                .into_iter()
                .find(|root| root_results.get(*root) == Some(&false));
            if let Some(root) = failed_root {
                failures.insert(id.clone());
                let detail = root_errors
                    .get(root)
                    .map(String::as_str)
                    .unwrap_or("未知事务恢复错误");
                issues.push((
                    id,
                    instance_dir,
                    format!("实例运行时目录 {} 中存在无法恢复的中断事务：{detail}。已保留目录和事务证据，请检查后重试。", root.display()),
                ));
            }
        }
        for (id, directory, message) in issues {
            self.record_recovery_issue(&id, directory.to_string_lossy(), message);
        }
        failures
    }

    fn record_recovery_issue(
        &mut self,
        id: &str,
        directory: impl Into<String>,
        message: impl Into<String>,
    ) {
        let directory = directory.into();
        let message = message.into();
        if let Some(issue) = self
            .recovery_issues
            .iter_mut()
            .find(|issue| issue.id == id && issue.directory.eq_ignore_ascii_case(&directory))
        {
            if !issue.message.contains(&message) {
                issue.message.push('；');
                issue.message.push_str(&message);
            }
            return;
        }
        self.recovery_issues.push(InstanceRecoveryIssue {
            id: id.to_string(),
            directory,
            message,
        });
    }

    fn active_record(&self) -> Result<&InstanceRecord> {
        self.store
            .instances
            .iter()
            .find(|instance| instance.id == self.store.active_id)
            .context("无实例，请先创建或导入实例")
    }

    fn write_pack_install_marker(&self, root: &Path, id: &str) -> Result<()> {
        let state_dir = safe_directory(root, PACK_INSTALL_STATE_DIR)?;
        atomic_write_file(
            &state_dir.join(PACK_INSTALL_PENDING_FILE),
            format!("{id}\n").as_bytes(),
        )
    }

    fn clear_completed_pack_install_markers(pending: &Path, complete: &Path) {
        let pending_removed = match fs::remove_file(pending) {
            Ok(()) => true,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
            Err(error) => {
                log::warn!(
                    "could not clear pending pack install marker {}: {error}; keeping the completion marker so a committed instance is not discarded",
                    pending.display()
                );
                false
            }
        };
        if pending_removed
            && let Err(error) = fs::remove_file(complete)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!(
                "could not clear completed pack install marker {}: {error}",
                complete.display()
            );
        }
    }

    fn recover_pack_installs(&mut self, recovery_failures: &HashSet<String>) -> Result<()> {
        let entries = match fs::read_dir(&self.instances_root) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| {
                    format!(
                        "could not scan instance directory {} for pending pack installs",
                        self.instances_root.display()
                    )
                });
            }
        };
        let mut hidden = HashSet::new();
        let mut deletable = Vec::new();
        for entry in entries.flatten() {
            let metadata = match fs::symlink_metadata(entry.path()) {
                Ok(metadata) => metadata,
                Err(error) => {
                    log::warn!(
                        "could not inspect instance directory entry {}: {error}",
                        entry.path().display()
                    );
                    continue;
                }
            };
            if !metadata.is_dir() || is_link_or_reparse(&metadata) {
                continue;
            }
            let root = entry.path();
            // Directory names are not authoritative: users may rename an
            // instance directory externally. Prefer the validated record that
            // currently points at this directory, then fall back to the
            // directory name only for legacy unindexed entries.
            let id = self
                .store
                .instances
                .iter()
                .find(|record| {
                    record.id != DEFAULT_INSTANCE_ID && self.instance_dir_for(record) == root
                })
                .map(|record| record.id.clone())
                .or_else(|| {
                    entry
                        .file_name()
                        .to_str()
                        .filter(|id| validate_id(id).is_ok())
                        .map(str::to_string)
                });
            let Some(id) = id else {
                continue;
            };
            if id == DEFAULT_INSTANCE_ID {
                continue;
            }

            let state_dir = root.join(PACK_INSTALL_STATE_DIR);
            match fs::symlink_metadata(&state_dir) {
                Ok(metadata) if is_link_or_reparse(&metadata) || !metadata.is_dir() => continue,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    log::warn!(
                        "could not inspect pack install state {}: {error}",
                        state_dir.display()
                    );
                    continue;
                }
            }

            let pending = state_dir.join(PACK_INSTALL_PENDING_FILE);
            let complete = state_dir.join(PACK_INSTALL_COMPLETE_FILE);
            let pending_exists = regular_file_exists(&pending);
            let complete_exists = regular_file_exists(&complete);
            if pending_exists && complete_exists && recovery_failures.contains(&id) {
                log::warn!(
                    "instance {id} has both pack install markers but its interrupted transaction could not be recovered; preserving its directory and hiding it from the instance list"
                );
                self.record_recovery_issue(
                    &id,
                    root.to_string_lossy(),
                    "整合包安装同时存在 pending/complete 标记，但中断事务无法恢复；实例已从列表隐藏，目录和事务证据已保留。",
                );
                hidden.insert(id.clone());
                continue;
            }
            if !pending_exists {
                if complete_exists {
                    let _ = fs::remove_file(&complete);
                }
                continue;
            }
            if complete_exists {
                Self::clear_completed_pack_install_markers(&pending, &complete);
                continue;
            }

            match FileTransaction::recover(&root) {
                Ok(0) => {}
                Ok(recovered) => log::warn!(
                    "recovered {recovered} interrupted transaction(s) before discarding pending pack install instance {id}"
                ),
                Err(error) => {
                    log::warn!(
                        "could not recover interrupted transactions for pending pack install {}: {error:#}; preserving its directory and hiding it from the instance list",
                        root.display()
                    );
                    self.record_recovery_issue(
                        &id,
                        root.to_string_lossy(),
                        format!(
                            "整合包 pending 安装的中断事务无法恢复：{error:#}；实例已从列表隐藏，目录和事务证据已保留。"
                        ),
                    );
                    hidden.insert(id);
                    continue;
                }
            }

            // Recovery can roll back the complete marker together with the rest of
            // the install transaction, so classify the markers again afterwards.
            let pending_exists = regular_file_exists(&pending);
            let complete_exists = regular_file_exists(&complete);
            if !pending_exists {
                if complete_exists {
                    let _ = fs::remove_file(&complete);
                }
                continue;
            }
            if complete_exists {
                Self::clear_completed_pack_install_markers(&pending, &complete);
                continue;
            }

            hidden.insert(id.clone());
            deletable.push((id, root));
        }
        if hidden.is_empty() {
            return Ok(());
        }
        self.store
            .instances
            .retain(|instance| !hidden.contains(&instance.id));
        if hidden.contains(&self.store.active_id) {
            self.store.active_id = self
                .store
                .instances
                .iter()
                .find(|instance| instance.id == DEFAULT_INSTANCE_ID)
                .or_else(|| self.store.instances.first())
                .map(|instance| instance.id.clone())
                .unwrap_or_default();
        }

        // Hide interrupted installs from the index before touching their
        // directories. If the process dies after this point, the stale index can
        // never resurrect a half-installed instance.
        self.persist()
            .context("persist the instance index before deleting interrupted pack installs")?;

        for (id, root) in deletable {
            match quarantine_and_remove_instance_dir(&self.instances_root, &id, &root) {
                Ok(()) => log::warn!("removed interrupted pack install instance {id}"),
                Err(error) => {
                    log::warn!(
                        "could not remove interrupted pack install instance {}: {error}; it is already hidden from the instance list",
                        root.display()
                    );
                    self.record_recovery_issue(
                        &id,
                        root.to_string_lossy(),
                        format!(
                            "中断实例已从列表隐藏，但目录清理失败：{error}；目录被保留，后续启动会继续重试。"
                        ),
                    );
                }
            }
        }
        Ok(())
    }

    fn cleanup_pack_install_trash(&self) {
        let entries = match fs::read_dir(&self.instances_root) {
            Ok(entries) => entries,
            Err(error) => {
                log::warn!(
                    "could not scan instance trash directory {}: {error}",
                    self.instances_root.display()
                );
                return;
            }
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with(".mossbridge-trash-") {
                continue;
            }
            let metadata = match fs::symlink_metadata(entry.path()) {
                Ok(metadata) => metadata,
                Err(error) => {
                    log::warn!(
                        "could not inspect quarantined instance {}: {error}",
                        entry.path().display()
                    );
                    continue;
                }
            };
            if is_link_or_reparse(&metadata) || !metadata.is_dir() {
                continue;
            }
            match fs::remove_dir_all(entry.path()) {
                Ok(()) => log::warn!("removed quarantined instance {}", entry.path().display()),
                Err(error) => log::warn!(
                    "could not remove quarantined instance {}: {error}",
                    entry.path().display()
                ),
            }
        }
    }

    fn view(&self, instance: &InstanceRecord) -> InstanceView {
        let manifest = self.manifest_for(instance);
        let (install_state, installed_version_id) = game_profile_state(
            instance.id.clone(),
            self.instance_dir_for(instance),
            self.game_root_for(instance),
            self.runtime_root_for(instance),
            &manifest,
        );
        InstanceView {
            id: instance.id.clone(),
            name: manifest.name.clone(),
            server: manifest.server.clone(),
            auto_join: manifest.auto_join,
            game_root: self.game_root_for(instance).to_string_lossy().into_owned(),
            runtime_root: self
                .runtime_root_for(instance)
                .to_string_lossy()
                .into_owned(),
            minecraft_version: Some(manifest.minecraft_version.clone()),
            loader: manifest.loader.clone(),
            active: instance.id == self.store.active_id,
            account: manifest.account.clone(),
            java: manifest.java.clone(),
            memory_mb: manifest.memory_mb,
            jvm_args: manifest.jvm_args.clone(),
            game_args: manifest.game_args.clone(),
            isolation: manifest.isolation,
            isolation_options: self.isolation_options_for(instance, &manifest),
            managed_files_version: manifest.managed_files_version,
            install_state,
            installed_version_id,
            manifest_error: self.manifest_errors.get(&instance.id).cloned(),
        }
    }

    fn instance_dir_for(&self, record: &InstanceRecord) -> PathBuf {
        if record.id == DEFAULT_INSTANCE_ID {
            self.install_root.clone()
        } else {
            let directory = record
                .directory
                .as_deref()
                .filter(|directory| validate_directory_name(directory).is_ok())
                .unwrap_or(&record.id);
            self.instances_root.join(directory)
        }
    }

    fn game_root_for(&self, record: &InstanceRecord) -> PathBuf {
        if record.id == DEFAULT_INSTANCE_ID
            || self
                .manifests
                .get(&record.id)
                .is_some_and(|manifest| manifest.isolation == IsolationMode::Shared)
        {
            self.install_root.clone()
        } else {
            self.instance_dir_for(record)
        }
    }

    fn runtime_root_for(&self, record: &InstanceRecord) -> PathBuf {
        let isolation = self
            .manifests
            .get(&record.id)
            .map_or(IsolationMode::Modded, |manifest| manifest.isolation);
        self.runtime_root_for_isolation(record, isolation)
    }

    fn runtime_root_for_isolation(
        &self,
        record: &InstanceRecord,
        isolation: IsolationMode,
    ) -> PathBuf {
        if isolation == IsolationMode::Full {
            self.instance_dir_for(record).join(".runtime")
        } else {
            self.install_root.clone()
        }
    }

    fn isolation_options_for(
        &self,
        record: &InstanceRecord,
        manifest: &InstanceManifest,
    ) -> Vec<IsolationMode> {
        if record.id == DEFAULT_INSTANCE_ID || self.immutable_manifests.contains(&record.id) {
            return Vec::new();
        }
        let Some(target) = isolation_target(manifest.isolation) else {
            return Vec::new();
        };
        let instance_root = self.instance_dir_for(record);
        if ensure_safe_directory_path(&instance_root, true).is_err() {
            return Vec::new();
        }
        match read_instance_manifest(&instance_root) {
            Ok(live_manifest) if live_manifest == *manifest => {}
            _ => return Vec::new(),
        }
        if self
            .inspect_isolation_transition(record, manifest, target)
            .is_err()
        {
            return Vec::new();
        }
        vec![target]
    }

    fn inspect_isolation_transition(
        &self,
        record: &InstanceRecord,
        manifest: &InstanceManifest,
        target_isolation: IsolationMode,
    ) -> Result<()> {
        if let Some(issue) = self
            .recovery_issues
            .iter()
            .find(|issue| issue.id == record.id)
        {
            bail!(
                "实例仍存在未解决的恢复问题，拒绝切换隔离模式：{}",
                issue.message
            );
        }
        let instance_root = self.instance_dir_for(record);
        ensure_safe_directory_path(&instance_root, true)
            .with_context(|| format!("实例目录不安全：{}", instance_root.display()))?;
        let current_runtime_root = self.runtime_root_for_isolation(record, manifest.isolation);
        let target_runtime_root = self.runtime_root_for_isolation(record, target_isolation);
        ensure_safe_directory_path(&current_runtime_root, false)
            .with_context(|| format!("当前运行目录不安全：{}", current_runtime_root.display()))?;
        ensure_safe_directory_path(&target_runtime_root, false)
            .with_context(|| format!("目标运行目录不安全：{}", target_runtime_root.display()))?;

        let mut roots = vec![instance_root];
        for root in [current_runtime_root, target_runtime_root] {
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
        for root in roots {
            ensure_no_pending_transactions(&root)?;
        }
        Ok(())
    }

    fn marker_root_for_id(&self, id: &str) -> PathBuf {
        self.store
            .instances
            .iter()
            .find(|record| record.id == id)
            .map(|record| self.instance_dir_for(record))
            .unwrap_or_else(|| {
                if id == DEFAULT_INSTANCE_ID {
                    self.install_root.clone()
                } else {
                    self.instances_root.join(id)
                }
            })
    }

    fn next_instance_id(&self) -> String {
        let started = unix_nanos();
        let mut attempt = 0_u128;
        loop {
            let id = format!("instance-{:x}", started.saturating_add(attempt));
            if self
                .store
                .instances
                .iter()
                .any(|instance| instance.id == id)
            {
                attempt = attempt.saturating_add(1);
                continue;
            }
            match fs::symlink_metadata(self.instances_root.join(&id)) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return id,
                _ => {}
            }
            attempt = attempt.saturating_add(1);
        }
    }

    fn legacy_index_compatible(&self) -> bool {
        !self.is_empty()
            && self.store.pending_deletions.is_empty()
            && self.manifest_errors.is_empty()
            && self.recovery_issues.is_empty()
            && self.store.instances.iter().all(|record| {
                record.directory.is_none()
                    && !record.server.is_empty()
                    && (record.id != DEFAULT_INSTANCE_ID || record.loader.is_some())
                    && self.manifests.get(&record.id).is_some_and(|manifest| {
                        let expected_isolation = if record.id == DEFAULT_INSTANCE_ID {
                            IsolationMode::Shared
                        } else {
                            IsolationMode::Modded
                        };
                        manifest.isolation == expected_isolation
                            && manifest.account.is_none()
                            && manifest.java == InstanceJavaConfig::default()
                            && manifest.memory_mb == 4096
                            && manifest.jvm_args.is_empty()
                            && manifest.game_args.is_empty()
                            && manifest.managed_files_version == 0
                    })
                    && !self
                        .instance_dir_for(record)
                        .join(PACK_INSTALL_STATE_DIR)
                        .join(PACK_INSTALL_PENDING_FILE)
                        .try_exists()
                        .unwrap_or(true)
            })
    }

    fn persist(&self) -> Result<()> {
        let mut index = self.store.clone();
        if self.legacy_index_compatible() {
            index.version = LEGACY_STORE_VERSION;
        }
        let bytes = serde_json::to_vec_pretty(&index).context("serialize instance store")?;
        let temporary = self.store_path.with_extension(format!(
            "json.tmp-{}-{}",
            std::process::id(),
            unix_nanos()
        ));
        let result = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temporary)
                .with_context(|| format!("create {}", temporary.display()))?;
            file.write_all(&bytes)
                .with_context(|| format!("write {}", temporary.display()))?;
            file.write_all(b"\n")
                .with_context(|| format!("write {}", temporary.display()))?;
            file.sync_all()
                .with_context(|| format!("sync {}", temporary.display()))?;
            fs::rename(&temporary, &self.store_path).with_context(|| {
                format!(
                    "move {} to {}",
                    temporary.display(),
                    self.store_path.display()
                )
            })?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result
    }
}

fn regular_file_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_file())
}

fn isolation_name(isolation: IsolationMode) -> &'static str {
    match isolation {
        IsolationMode::Shared => "shared",
        IsolationMode::Modded => "modded",
        IsolationMode::Full => "full",
    }
}

fn isolation_target(isolation: IsolationMode) -> Option<IsolationMode> {
    match isolation {
        IsolationMode::Modded => Some(IsolationMode::Full),
        IsolationMode::Full => Some(IsolationMode::Modded),
        IsolationMode::Shared => None,
    }
}

fn ensure_safe_directory_path(path: &Path, require_exists: bool) -> Result<()> {
    if !path.is_absolute() {
        bail!("目录必须是绝对路径：{}", path.display());
    }
    let mut current = PathBuf::new();
    let mut missing = false;
    for component in path.components() {
        match component {
            std::path::Component::Prefix(_) | std::path::Component::RootDir => {
                current.push(component.as_os_str());
            }
            std::path::Component::Normal(_) => {
                current.push(component.as_os_str());
                if missing {
                    continue;
                }
                match fs::symlink_metadata(&current) {
                    Ok(metadata) if is_link_or_reparse(&metadata) => {
                        bail!("目录路径包含符号链接或重解析点：{}", current.display());
                    }
                    Ok(metadata) if !metadata.is_dir() => {
                        bail!("目录路径中的组件不是目录：{}", current.display());
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        missing = true;
                    }
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("检查目录 {} 失败", current.display()));
                    }
                }
            }
            std::path::Component::CurDir | std::path::Component::ParentDir => {
                bail!("目录路径包含非法组件：{}", path.display());
            }
        }
    }
    if require_exists && missing {
        bail!("目录不存在：{}", path.display());
    }
    Ok(())
}

fn ensure_no_pending_transactions(root: &Path) -> Result<()> {
    let transactions = root.join(TRANSACTION_STATE_DIR);
    let metadata = match fs::symlink_metadata(&transactions) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("检查事务目录 {} 失败", transactions.display()));
        }
    };
    if is_link_or_reparse(&metadata) {
        bail!(
            "事务目录包含符号链接或重解析点，拒绝切换隔离模式：{}",
            transactions.display()
        );
    }
    if !metadata.is_dir() {
        bail!("事务目录不是普通目录：{}", transactions.display());
    }
    let entries = fs::read_dir(&transactions)
        .with_context(|| format!("读取事务目录 {} 失败", transactions.display()))?;
    for entry in entries {
        let entry =
            entry.with_context(|| format!("读取事务条目 {} 失败", transactions.display()))?;
        let path = entry.path();
        let metadata = fs::symlink_metadata(&path)
            .with_context(|| format!("检查事务条目 {} 失败", path.display()))?;
        if is_link_or_reparse(&metadata) {
            bail!(
                "事务目录包含符号链接或重解析点，拒绝切换隔离模式：{}",
                path.display()
            );
        }
        if entry.file_name().to_str() == Some(TRANSACTION_ROOT_LOCK_FILE) && metadata.is_file() {
            continue;
        }
        if metadata.is_dir() {
            bail!(
                "实例目录存在未完成事务，拒绝切换隔离模式：{}",
                path.display()
            );
        }
        bail!(
            "实例事务目录存在未识别残留，拒绝切换隔离模式：{}",
            path.display()
        );
    }
    Ok(())
}

fn record_from_manifest(manifest: &InstanceManifest, default_server: &str) -> InstanceRecord {
    InstanceRecord {
        id: manifest.id.clone(),
        name: validate_name(&manifest.name).unwrap_or_else(|_| format!("服务器 {}", manifest.id)),
        server: validate_server_for_instance(&manifest.server, manifest.auto_join).unwrap_or_else(
            |_| {
                if manifest.auto_join {
                    default_server.to_string()
                } else {
                    String::new()
                }
            },
        ),
        auto_join: manifest.auto_join,
        minecraft_version: Some(
            validate_minecraft_version(&manifest.minecraft_version)
                .unwrap_or_else(|_| "1.21.1".to_string()),
        ),
        loader: validate_loader(manifest.loader.clone()).ok().flatten(),
        directory: None,
    }
}

fn manifest_from_record(record: &InstanceRecord, _default_server: &str) -> InstanceManifest {
    let mut manifest = InstanceManifest::new(
        record.id.clone(),
        record.name.clone(),
        record
            .minecraft_version
            .clone()
            .unwrap_or_else(|| "1.21.1".to_string()),
        record.server.clone(),
    );
    manifest.loader = record.loader.clone();
    manifest.auto_join = record.auto_join;
    manifest.isolation = if record.id == DEFAULT_INSTANCE_ID {
        IsolationMode::Shared
    } else {
        IsolationMode::Modded
    };
    manifest
}

fn game_profile_state(
    instance_id: String,
    state_root: PathBuf,
    game_root: PathBuf,
    runtime_root: PathBuf,
    manifest: &InstanceManifest,
) -> (InstanceInstallState, Option<String>) {
    match launcher_core::version::read_game_install_status(&state_root, &instance_id) {
        Ok(Some(launcher_core::version::GameInstallStatus::Installing)) => {
            return (InstanceInstallState::Installing, None);
        }
        Ok(Some(launcher_core::version::GameInstallStatus::Failed)) => {
            return (InstanceInstallState::Failed, None);
        }
        Ok(Some(launcher_core::version::GameInstallStatus::Interrupted)) => {
            return (InstanceInstallState::Interrupted, None);
        }
        Ok(None) => {}
        Err(_) => return (InstanceInstallState::Unknown, None),
    }

    let paths = launcher_core::GamePaths::with_runtime_root(game_root, runtime_root);
    let version = &manifest.minecraft_version;
    match manifest.loader.as_ref() {
        None
        | Some(LoaderRef {
            kind: LoaderKind::Vanilla,
            ..
        }) => match launcher_core::version::local_version_installation_state(&paths, version) {
            Ok(launcher_core::version::LocalVersionState::Ready) => {
                (InstanceInstallState::Ready, Some(version.clone()))
            }
            Ok(launcher_core::version::LocalVersionState::Missing) => {
                (InstanceInstallState::Missing, None)
            }
            Ok(launcher_core::version::LocalVersionState::Incomplete) => {
                (InstanceInstallState::NeedsRepair, None)
            }
            Err(_) => (InstanceInstallState::Unknown, None),
        },
        Some(loader) => {
            let loader_id = match launcher_core::loader::installed_loader_version_id(
                &paths,
                version,
                loader.kind,
                &loader.version,
            ) {
                Ok(Some(loader_id)) => loader_id,
                Ok(None) => return (InstanceInstallState::Missing, None),
                Err(_) => return (InstanceInstallState::Unknown, None),
            };
            match launcher_core::version::local_version_installation_state(&paths, version) {
                Ok(launcher_core::version::LocalVersionState::Ready) => {}
                Ok(
                    launcher_core::version::LocalVersionState::Missing
                    | launcher_core::version::LocalVersionState::Incomplete,
                ) => return (InstanceInstallState::NeedsRepair, None),
                Err(_) => return (InstanceInstallState::Unknown, None),
            }
            let loader_json = paths.version_json(&loader_id);
            let loader_json_ready = std::fs::symlink_metadata(&loader_json).is_ok_and(|metadata| {
                metadata.is_file() && !launcher_core::paths::is_link_or_reparse(&metadata)
            });
            if !loader_json_ready {
                return (InstanceInstallState::NeedsRepair, None);
            }
            if !launcher_core::loader::installed_loader_complete(
                &paths,
                &loader_id,
                loader.kind,
                &loader.version,
            ) {
                return (InstanceInstallState::NeedsRepair, None);
            }
            (InstanceInstallState::Ready, Some(loader_id))
        }
    }
}

fn manifest_from_new_request(
    record: &InstanceRecord,
    request: &CreateInstanceRequest,
) -> InstanceManifest {
    let mut manifest = manifest_from_record(record, &record.server);
    manifest.account = request.account.clone();
    manifest.java = request.java.clone();
    if let Some(memory_mb) = request.memory_mb {
        manifest.memory_mb = memory_mb;
    }
    manifest.jvm_args = request.jvm_args.clone();
    manifest.game_args = request.game_args.clone();
    manifest.isolation = request.isolation;
    manifest
}

fn validate_directory_name(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 128
        || matches!(value, "." | "..")
        || value.starts_with('.')
        || value.ends_with(' ')
        || value.ends_with('.')
        || value
            .chars()
            .any(|character| character.is_control() || matches!(character, '/' | '\\' | ':'))
    {
        bail!("invalid instance directory name: {value}");
    }
    Ok(())
}

fn copy_instance_tree(source: &Path, target: &Path) -> Result<()> {
    for entry in fs::read_dir(source)
        .with_context(|| format!("read instance directory {}", source.display()))?
    {
        let entry = entry.with_context(|| format!("read entry in {}", source.display()))?;
        let name = entry.file_name();
        let name_text = name.to_string_lossy();
        if name_text == ".mossbridge-tx" || name_text.starts_with(".mossbridge-trash-") {
            continue;
        }
        let source_path = entry.path();
        let target_path = target.join(&name);
        let metadata = fs::symlink_metadata(&source_path)
            .with_context(|| format!("inspect {}", source_path.display()))?;
        if is_link_or_reparse(&metadata) {
            bail!("实例目录包含符号链接或重解析点：{}", source_path.display());
        }
        if metadata.is_dir() {
            safe_absolute_directory(&target_path)?;
            copy_instance_tree(&source_path, &target_path)?;
        } else if metadata.is_file() {
            fs::copy(&source_path, &target_path).with_context(|| {
                format!(
                    "copy instance file {} to {}",
                    source_path.display(),
                    target_path.display()
                )
            })?;
        } else {
            bail!("实例目录包含不支持的文件类型：{}", source_path.display());
        }
    }
    Ok(())
}

fn quarantine_and_remove_instance_dir(instances_root: &Path, id: &str, root: &Path) -> Result<()> {
    if root == instances_root || !root.starts_with(instances_root) {
        bail!("拒绝删除实例根目录之外的路径：{}", root.display());
    }
    match fs::symlink_metadata(root) {
        Ok(metadata) if is_link_or_reparse(&metadata) => {
            bail!("拒绝删除符号链接或重解析点实例目录：{}", root.display());
        }
        Ok(metadata) if !metadata.is_dir() => {
            bail!("实例目录不是普通目录：{}", root.display());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| format!("检查实例目录 {}", root.display()));
        }
    }
    let quarantine = instances_root.join(format!(
        ".mossbridge-trash-{}-{}",
        quarantine_label(id),
        unix_nanos()
    ));
    match fs::rename(root, &quarantine) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error).with_context(|| {
                format!(
                    "move interrupted instance {} to quarantine {}",
                    root.display(),
                    quarantine.display()
                )
            });
        }
    }
    match fs::remove_dir_all(&quarantine) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| {
            format!(
                "remove quarantined interrupted instance {}",
                quarantine.display()
            )
        }),
    }
}

fn quarantine_label(id: &str) -> String {
    let label = id
        .chars()
        .filter(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
        .take(64)
        .collect::<String>();
    if label.is_empty() {
        "instance".to_string()
    } else {
        label
    }
}

pub(crate) fn atomic_write_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let temporary = path.with_extension(format!("tmp-{}-{}", std::process::id(), unix_nanos()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| format!("create {}", temporary.display()))?;
        file.write_all(bytes)
            .with_context(|| format!("write {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("sync {}", temporary.display()))?;
        fs::rename(&temporary, path)
            .with_context(|| format!("move {} to {}", temporary.display(), path.display()))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn read_store(path: &Path) -> Result<Option<InstanceStore>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("inspect {}", path.display()));
        }
    };
    if is_link_or_reparse(&metadata) || !metadata.is_file() {
        bail!("instance store is not a regular file: {}", path.display());
    }
    if metadata.len() > 4 * 1024 * 1024 {
        bail!("instance store is too large: {}", path.display());
    }
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let store =
        serde_json::from_slice(&bytes).with_context(|| format!("parse {}", path.display()))?;
    Ok(Some(store))
}

fn backup_corrupt_store(path: &Path) -> Result<PathBuf> {
    let backup = corrupt_backup_path(path);
    match fs::rename(path, &backup) {
        Ok(()) => Ok(backup),
        Err(rename_error) => {
            fs::copy(path, &backup).with_context(|| {
                format!(
                    "back up corrupt instance store {} to {} after rename failed: {rename_error}",
                    path.display(),
                    backup.display()
                )
            })?;
            fs::remove_file(path).with_context(|| {
                format!(
                    "remove corrupt instance store {} after backing it up to {}",
                    path.display(),
                    backup.display()
                )
            })?;
            Ok(backup)
        }
    }
}

fn recover_instance_records(instances_root: &Path, default_server: &str) -> Vec<InstanceRecord> {
    let Ok(entries) = fs::read_dir(instances_root) else {
        return Vec::new();
    };
    let mut directories = entries
        .flatten()
        .filter_map(|entry| {
            let metadata = fs::symlink_metadata(entry.path()).ok()?;
            if !metadata.is_dir() || is_link_or_reparse(&metadata) {
                return None;
            }
            let directory = entry.file_name().to_str()?.to_string();
            if directory == DEFAULT_INSTANCE_ID || validate_id(&directory).is_err() {
                return None;
            }
            Some((directory, entry.path()))
        })
        .collect::<Vec<_>>();
    directories.sort();
    let mut seen_ids = HashSet::new();
    directories
        .into_iter()
        .take(MAX_INSTANCES.saturating_sub(1))
        .filter_map(|(directory, root)| {
            let manifest = read_instance_manifest(&root)
                .ok()
                .filter(|manifest| manifest.id != DEFAULT_INSTANCE_ID)
                .filter(|manifest| validate_id(&manifest.id).is_ok());
            let (id, name) = match &manifest {
                Some(manifest) => (manifest.id.clone(), manifest.name.clone()),
                None => (directory.clone(), format!("恢复实例 {directory}")),
            };
            if !seen_ids.insert(id.to_ascii_lowercase()) {
                log::warn!(
                    "skipping instance directory {} because manifest ID {} is already covered by another directory",
                    directory,
                    id
                );
                return None;
            }
            let mut record = match manifest {
                Some(manifest) => record_from_manifest(&manifest, default_server),
                None => InstanceRecord {
                    name,
                    id,
                    server: default_server.to_string(),
                    auto_join: false,
                    minecraft_version: Some("1.21.1".to_string()),
                    loader: None,
                    directory: None,
                },
            };
            if !record.id.eq_ignore_ascii_case(&directory) {
                record.directory = Some(directory);
            }
            Some(record)
        })
        .collect()
}

fn validate_id(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    {
        bail!("invalid instance id: {value}");
    }
    Ok(())
}

fn validate_name(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        bail!("实例名称不能为空");
    }
    if value.chars().count() > MAX_INSTANCE_NAME_CHARS {
        bail!("实例名称不能超过 {MAX_INSTANCE_NAME_CHARS} 个字符");
    }
    if value.chars().any(char::is_control) {
        bail!("实例名称包含不可用字符");
    }
    Ok(value.to_string())
}

fn validate_server(value: &str) -> Result<String> {
    let value = value.trim();
    parse_server_address(value).with_context(|| format!("服务器地址无效：{value}"))?;
    if value.len() > 255 {
        bail!("服务器地址过长");
    }
    Ok(value.to_string())
}

fn validate_server_for_instance(value: &str, auto_join: bool) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        if auto_join {
            bail!("启用自动加入时必须提供服务器地址");
        }
        return Ok(String::new());
    }
    validate_server(value)
}

fn validate_minecraft_version(value: &str) -> Result<String> {
    launcher_core::version_catalog::validate_version_id(value.trim())?;
    if value.trim().len() > 64 {
        bail!("Minecraft 版本过长");
    }
    Ok(value.trim().to_string())
}

fn validate_loader(loader: Option<LoaderRef>) -> Result<Option<LoaderRef>> {
    let Some(mut loader) = loader else {
        return Ok(None);
    };
    if loader.kind == LoaderKind::Vanilla {
        return Ok(None);
    }
    let version = loader.version.trim().to_string();
    validate_version_component(&version, "加载器版本")?;
    loader.version = version;
    Ok(Some(loader))
}

fn validate_version_component(value: &str, label: &str) -> Result<()> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 64
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
    {
        bail!("{label}格式无效：{value}");
    }
    Ok(())
}

fn corrupt_backup_path(path: &Path) -> PathBuf {
    path.with_extension(format!("json.corrupt-{}", unix_nanos()))
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        CreateInstanceRequest, DEFAULT_SERVER_ADDRESS, InstanceInstallState, InstanceManager,
        InstanceStore, PACK_INSTALL_COMPLETE_FILE, PACK_INSTALL_PENDING_FILE,
        PACK_INSTALL_STATE_DIR, STORE_VERSION, default_instance, game_profile_state, read_store,
    };
    use launcher_core::transaction::FileTransaction;
    use launcher_core::{
        INSTANCE_MANIFEST_RELATIVE_PATH, INSTANCE_MANIFEST_SCHEMA_VERSION, InstanceJavaConfig,
        InstanceManifest, IsolationMode, LoaderKind, LoaderRef, read_instance_manifest,
        write_instance_manifest,
    };
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mossbridge-instances-{label}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn install_root(&self) -> PathBuf {
            self.0.join("minecraft")
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn request(name: &str, server: &str) -> CreateInstanceRequest {
        CreateInstanceRequest {
            name: name.to_string(),
            server: server.to_string(),
            auto_join: true,
            minecraft_version: None,
            loader: None,
            account: None,
            java: InstanceJavaConfig::default(),
            memory_mb: None,
            jvm_args: Vec::new(),
            game_args: Vec::new(),
            isolation: IsolationMode::Modded,
        }
    }

    fn initialize_used_legacy_default(install_root: &Path) {
        fs::create_dir_all(install_root).unwrap();
        fs::write(install_root.join("options.txt"), b"version:3953\n").unwrap();
        let store = InstanceStore {
            version: STORE_VERSION,
            active_id: "default".to_string(),
            instances: vec![default_instance(DEFAULT_SERVER_ADDRESS)],
            pending_deletions: Vec::new(),
        };
        fs::write(
            install_root.parent().unwrap().join("instances.json"),
            serde_json::to_vec(&store).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn empty_library_survives_restart_and_last_instance_removal() {
        let temp = TemporaryDirectory::new("empty-library");
        let root = temp.install_root();
        let load = || InstanceManager::load(root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let check_empty = |manager: &InstanceManager| {
            assert!(manager.list().instances.is_empty());
            assert!(manager.list().active_id.is_empty());
            assert!(manager.active().is_err());
            assert!(!root.join(INSTANCE_MANIFEST_RELATIVE_PATH).exists());
        };
        check_empty(&load());
        let mut manager = load();
        check_empty(&manager);
        let first = manager
            .create(&request("首个实例", "play.example.org:25565"))
            .unwrap();
        assert_eq!(manager.active().unwrap().id, first.id);
        manager.remove(&first.id, &first.id).unwrap();
        check_empty(&manager);
        check_empty(&load());
    }

    fn write_legacy_seed(temp: &TemporaryDirectory) {
        let root = temp.install_root();
        let record = default_instance("saved.example.org:25565");
        fs::create_dir_all(root.join(".mossbridge-tx")).unwrap();
        fs::write(root.join(".mossbridge-tx/root.lock"), []).unwrap();
        let manifest = super::manifest_from_record(&record, DEFAULT_SERVER_ADDRESS);
        write_instance_manifest(&root, &manifest).unwrap();
        let store = InstanceStore {
            version: super::LEGACY_STORE_VERSION,
            active_id: record.id.clone(),
            instances: vec![record],
            pending_deletions: Vec::new(),
        };
        fs::write(
            temp.0.join("instances.json"),
            serde_json::to_vec(&store).unwrap(),
        )
        .unwrap();
    }

    #[test]
    fn legacy_seed_is_not_an_instance_even_after_index_recovery() {
        let temp = TemporaryDirectory::new("seed-only");
        write_legacy_seed(&temp);
        let load = || InstanceManager::load(temp.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let before = read_instance_manifest(&temp.install_root()).unwrap();
        assert!(load().is_empty());
        assert!(load().is_empty());
        fs::remove_file(temp.0.join("instances.json")).unwrap();
        assert!(load().is_empty());
        assert_eq!(
            read_instance_manifest(&temp.install_root()).unwrap(),
            before
        );
    }

    #[test]
    fn legacy_library_preserves_used_or_customized_profiles() {
        for change in ["game", "preferences", "address", "name"] {
            let temp = TemporaryDirectory::new(change);
            write_legacy_seed(&temp);
            let root = temp.install_root();
            let mut manifest = read_instance_manifest(&root).unwrap();
            match change {
                "game" => fs::write(root.join("options.txt"), b"fov:0.5").unwrap(),
                "preferences" => manifest.memory_mb = 6144,
                "address" => manifest.updated_at += 1,
                "name" => manifest.name = "自定义实例".into(),
                _ => unreachable!(),
            }
            write_instance_manifest(&root, &manifest).unwrap();
            let manager = InstanceManager::load(root, DEFAULT_SERVER_ADDRESS).unwrap();
            assert_eq!(manager.active().unwrap().id, "default", "{change}");
        }
    }

    #[test]
    fn lightweight_instance_state_detects_partial_and_loader_installs() {
        let temporary = TemporaryDirectory::new("install-state");
        let root = temporary.0.join("game");
        fs::create_dir_all(&root).unwrap();
        let paths = launcher_core::GamePaths::new(root.clone());
        paths.ensure().unwrap();
        let manifest = InstanceManifest::new("instance-1", "Test", "1.21.1", "");
        let state_root = temporary.0.join("instances").join("instance-1");
        fs::create_dir_all(&state_root).unwrap();
        let state_for = |manifest: &InstanceManifest| {
            game_profile_state(
                "instance-1".into(),
                state_root.clone(),
                root.clone(),
                root.clone(),
                manifest,
            )
        };

        fs::create_dir_all(paths.version_dir("1.21.1")).unwrap();
        fs::write(paths.version_json("1.21.1"), b"{}").unwrap();
        assert_eq!(state_for(&manifest).0, InstanceInstallState::NeedsRepair);
        fs::write(paths.version_jar("1.21.1"), b"jar").unwrap();
        assert_eq!(state_for(&manifest).0, InstanceInstallState::NeedsRepair);
        fs::write(paths.version_json("1.21.1"), br#"{"id":"1.21.1"}"#).unwrap();
        assert_eq!(state_for(&manifest).0, InstanceInstallState::Ready);
        launcher_core::fail_game_install(&state_root, "instance-1").unwrap();
        assert_eq!(state_for(&manifest).0, InstanceInstallState::Failed);
        launcher_core::finish_game_install(&state_root, "instance-1").unwrap();

        let base = InstanceManifest::new("instance-1", "Test", "1.21.1", "");
        let mut loader_manifest = base.clone();
        loader_manifest.loader = Some(LoaderRef {
            kind: LoaderKind::Fabric,
            version: "0.16.14".into(),
        });
        let loader_id = "fabric-loader-0.16.14-1.21.1";
        fs::create_dir_all(paths.version_dir(loader_id)).unwrap();
        fs::write(
            paths.version_json(loader_id),
            serde_json::to_vec(&serde_json::json!({
                "id": loader_id,
                "inheritsFrom": "1.21.1",
                "libraries": [{"name": "net.fabricmc:fabric-loader:0.16.14"}]
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(paths.version_jar(loader_id), b"loader").unwrap();
        assert_eq!(
            state_for(&loader_manifest).0,
            InstanceInstallState::NeedsRepair
        );
        fs::write(
            paths.version_dir(loader_id).join(".mossbridge-complete"),
            b"Fabric\n0.16.14\n",
        )
        .unwrap();
        let (state, installed) = state_for(&loader_manifest);
        assert_eq!(state, InstanceInstallState::Ready);
        assert_eq!(installed.as_deref(), Some(loader_id));
    }

    #[test]
    fn corrupted_client_jar_does_not_affect_other_instance_scan() {
        let temporary = TemporaryDirectory::new("corrupt-client-jar");
        let install_root = temporary.install_root();
        let mut manager = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let mut request = request("Broken", "play.example.com:25566");
        request.minecraft_version = Some("1.21.1".into());
        request.isolation = IsolationMode::Full;
        let broken = manager.create(&request).unwrap();
        request.name = "Healthy".into();
        let healthy = manager.create(&request).unwrap();

        for (instance, jar) in [(&broken, b"x".as_slice()), (&healthy, b"jar!".as_slice())] {
            let paths = launcher_core::GamePaths::with_runtime_root(
                PathBuf::from(&instance.game_root),
                PathBuf::from(&instance.runtime_root),
            );
            paths.ensure().unwrap();
            fs::create_dir_all(paths.version_dir("1.21.1")).unwrap();
            fs::write(
                paths.version_json("1.21.1"),
                serde_json::to_vec(&serde_json::json!({
                    "id": "1.21.1",
                    "downloads": {"client": {"size": 4}}
                }))
                .unwrap(),
            )
            .unwrap();
            fs::write(paths.version_jar("1.21.1"), jar).unwrap();
        }

        let list = manager.list();
        let state = |id: &str| {
            list.instances
                .iter()
                .find(|instance| instance.id == id)
                .unwrap()
                .install_state
                .clone()
        };
        assert_eq!(state(&broken.id), InstanceInstallState::NeedsRepair);
        assert_eq!(state(&healthy.id), InstanceInstallState::Ready);
    }

    #[test]
    fn shared_instances_keep_independent_install_state_across_restart_and_copy() {
        let temporary = TemporaryDirectory::new("shared-install-state");
        let install_root = temporary.install_root();
        initialize_used_legacy_default(&install_root);
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let paths = launcher_core::GamePaths::new(install_root.clone());
        paths.ensure().unwrap();
        fs::create_dir_all(paths.version_dir("1.21.1")).unwrap();
        fs::write(
            paths.version_json("1.21.1"),
            serde_json::to_vec(&serde_json::json!({"id": "1.21.1"})).unwrap(),
        )
        .unwrap();
        fs::write(paths.version_jar("1.21.1"), b"jar").unwrap();

        let mut shared_request = request("Shared A", "play.example.com:25566");
        shared_request.isolation = IsolationMode::Shared;
        let shared_a = manager.create(&shared_request).unwrap();
        shared_request.name = "Shared B".into();
        let shared_b = manager.create(&shared_request).unwrap();
        assert_eq!(shared_a.game_root, install_root.to_string_lossy());
        assert_eq!(shared_b.game_root, install_root.to_string_lossy());
        let state_of = |manager: &InstanceManager, id: &str| {
            manager
                .list()
                .instances
                .into_iter()
                .find(|instance| instance.id == id)
                .unwrap()
                .install_state
        };
        assert_eq!(
            state_of(&manager, &shared_a.id),
            InstanceInstallState::Ready
        );
        let default_state = state_of(&manager, "default");

        launcher_core::fail_game_install(&instance_dir(&manager, &shared_a.id), &shared_a.id)
            .unwrap();
        assert_eq!(
            state_of(&manager, &shared_a.id),
            InstanceInstallState::Failed
        );
        assert_eq!(
            state_of(&manager, &shared_b.id),
            InstanceInstallState::Ready
        );
        assert_eq!(state_of(&manager, "default"), default_state);

        launcher_core::begin_game_install(&instance_dir(&manager, &shared_b.id), &shared_b.id)
            .unwrap();
        launcher_core::finish_game_install(&instance_dir(&manager, &shared_b.id), &shared_b.id)
            .unwrap();
        assert_eq!(
            state_of(&manager, &shared_b.id),
            InstanceInstallState::Ready
        );
        assert_eq!(
            state_of(&manager, &shared_a.id),
            InstanceInstallState::Failed
        );

        fs::write(
            instance_dir(&manager, &shared_b.id)
                .join(launcher_core::GAME_INSTALL_STATE_RELATIVE_PATH),
            format!(
                "mossbridge-game-install-v2\n{}\ninstalling\n0\n",
                shared_b.id
            ),
        )
        .unwrap();
        assert_eq!(
            state_of(&manager, &shared_b.id),
            InstanceInstallState::Interrupted
        );

        let copied = manager.copy(&shared_a.id, "Shared A Copy").unwrap();
        assert_eq!(
            state_of(&manager, &shared_a.id),
            InstanceInstallState::Failed
        );
        assert_eq!(state_of(&manager, &copied.id), InstanceInstallState::Ready);

        drop(manager);
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        assert_eq!(
            state_of(&manager, &shared_a.id),
            InstanceInstallState::Failed
        );
        assert_eq!(
            state_of(&manager, &shared_b.id),
            InstanceInstallState::Interrupted
        );
        let renamed = manager.rename(&shared_b.id, "Shared B Renamed").unwrap();
        assert_eq!(renamed.install_state, InstanceInstallState::Interrupted);
        let shared_a_state_root = instance_dir(&manager, &shared_a.id);

        manager
            .remove(&shared_a.id, &shared_b.id)
            .expect("delete shared A");
        assert_eq!(
            state_of(&manager, &shared_b.id),
            InstanceInstallState::Interrupted
        );
        assert_eq!(state_of(&manager, "default"), default_state);
        assert!(!shared_a_state_root.exists());
    }

    fn manifest_path(manager: &InstanceManager, id: &str) -> PathBuf {
        let record = manager
            .store
            .instances
            .iter()
            .find(|instance| instance.id == id)
            .expect("instance record");
        manager
            .instance_dir_for(record)
            .join(INSTANCE_MANIFEST_RELATIVE_PATH)
    }

    fn instance_dir(manager: &InstanceManager, id: &str) -> PathBuf {
        let record = manager
            .store
            .instances
            .iter()
            .find(|instance| instance.id == id)
            .expect("instance record");
        manager.instance_dir_for(record)
    }

    fn write_complete_runtime(root: &Path, version: &str) {
        let paths = launcher_core::GamePaths::new(root.to_path_buf());
        paths.ensure().unwrap();
        fs::create_dir_all(paths.version_dir(version)).unwrap();
        fs::write(
            paths.version_json(version),
            serde_json::to_vec(&serde_json::json!({"id": version})).unwrap(),
        )
        .unwrap();
        fs::write(paths.version_jar(version), b"runtime-jar").unwrap();
    }

    #[test]
    fn creates_switches_and_persists_instances() {
        let temporary = TemporaryDirectory::new("persist");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();

        let initial = manager.list();
        assert!(initial.instances.is_empty());

        let first = manager
            .create(&request("第一服务器", "play.example.com:25565"))
            .unwrap();
        assert!(first.active);
        let created = manager
            .create(&request("第二服务器", "play.example.com:25566"))
            .unwrap();
        assert!(created.active);
        assert_eq!(created.name, "第二服务器");
        let created_root = PathBuf::from(&created.game_root);
        assert!(created_root.is_dir());
        assert!(!created_root.starts_with(&install_root));
        assert_eq!(
            created_root
                .parent()
                .and_then(|parent| parent.file_name())
                .and_then(|name| name.to_str()),
            Some("instances")
        );

        manager.switch(&first.id).unwrap();
        assert_eq!(manager.active().unwrap().id, first.id);

        let mut reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        assert_eq!(reloaded.list().instances.len(), 2);
        assert_eq!(reloaded.active().unwrap().id, first.id);
        reloaded
            .update_server_for(&first.id, "new.example.com:25567")
            .unwrap();
        assert_eq!(reloaded.active().unwrap().server, "new.example.com:25567");
    }

    #[test]
    fn clearing_the_server_disables_auto_join() {
        let temporary = TemporaryDirectory::new("clear-server");
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("常规实例", "play.example.com:25565"))
            .unwrap();
        assert!(created.auto_join);

        let cleared = manager.update_server_for(&created.id, "   ").unwrap();
        assert_eq!(cleared.server, "");
        assert!(!cleared.auto_join);

        let reloaded =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let active = reloaded.active().unwrap();
        assert_eq!(active.id, created.id);
        assert_eq!(active.server, "");
        assert!(!active.auto_join);
    }

    #[test]
    fn java_selection_survives_reload_and_rejects_stale_or_corrupt_manifests() {
        let temp = TemporaryDirectory::new("selected-java");
        let load = || InstanceManager::load(temp.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let mut manager = load();
        let created = manager
            .create(&request("单机", "play.example.com"))
            .unwrap();
        let original = created.java;
        let pinned = InstanceJavaConfig {
            path: Some(r"C:\Java\bin\java.exe".into()),
            major: Some(21),
        };
        assert!(
            manager
                .update_active_java("stale", &original, pinned.clone())
                .is_err()
        );
        manager
            .update_active_java(&created.id, &original, pinned.clone())
            .unwrap();
        let mut manager = load();
        assert_eq!(manager.active().unwrap().java, pinned);
        assert!(
            manager
                .update_active_java(&created.id, &original, original.clone())
                .is_err()
        );
        manager
            .update_active_java(&created.id, &pinned, original.clone())
            .unwrap();
        assert_eq!(load().active().unwrap().java, original);
        let path = manifest_path(&manager, &created.id);
        fs::write(&path, b"changed").unwrap();
        assert!(
            manager
                .update_active_java(&created.id, &original, pinned)
                .is_err()
        );
        assert_eq!(fs::read(path).unwrap(), b"changed");
    }

    #[test]
    fn auto_join_can_be_enabled_independently_of_the_server_binding() {
        let temporary = TemporaryDirectory::new("toggle-auto-join");
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let mut request = request("绑定服务器", "play.example.com:25565");
        request.auto_join = false;
        let created = manager.create(&request).unwrap();
        assert!(!created.auto_join);

        let updated = manager
            .update_server_for_with_auto_join(&created.id, "play.example.com:25565", Some(true))
            .unwrap();
        assert!(updated.auto_join);
        assert_eq!(updated.server, "play.example.com:25565");

        let disabled = manager
            .update_server_for_with_auto_join(&created.id, "play.example.com:25565", Some(false))
            .unwrap();
        assert!(!disabled.auto_join);
        assert_eq!(disabled.server, "play.example.com:25565");
    }

    #[test]
    fn rejects_invalid_servers_and_names() {
        let temporary = TemporaryDirectory::new("validation");
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();

        assert!(manager.create(&request("", "play.example.com")).is_err());
        assert!(manager.create(&request("服务器", "")).is_err());
        assert!(manager.create(&request("服务器", "bad host")).is_err());
    }

    #[test]
    fn creates_a_regular_instance_without_a_server_when_auto_join_is_disabled() {
        let temporary = TemporaryDirectory::new("no-server");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let mut request = request("普通实例", "");
        request.auto_join = false;

        let created = manager.create(&request).unwrap();

        assert!(created.server.is_empty());
        assert!(!created.auto_join);
        let root = instance_dir(&manager, &created.id);
        let manifest = read_instance_manifest(&root).unwrap();
        assert!(manifest.server.is_empty());
        assert!(!manifest.auto_join);
        drop(manager);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let view = reloaded
            .list()
            .instances
            .into_iter()
            .find(|instance| instance.id == created.id)
            .unwrap();
        assert!(view.server.is_empty());
        assert!(!view.auto_join);
    }

    #[test]
    fn corrupt_store_is_backed_up_and_instance_directories_are_recovered() {
        let temporary = TemporaryDirectory::new("corrupt");
        let instance_root = temporary.0.join("instances").join("instance-recovered");
        fs::create_dir_all(&instance_root).unwrap();
        fs::write(
            temporary.0.join("instances.json"),
            b"{ this is not valid json",
        )
        .unwrap();

        let manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let list = manager.list();
        assert!(list.instances.iter().any(|instance| {
            instance.id == "instance-recovered"
                && instance.game_root == instance_root.to_string_lossy()
        }));
        let backups = fs::read_dir(&temporary.0)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("instances.json.corrupt-")
            })
            .count();
        assert_eq!(backups, 1);
        assert!(temporary.0.join("instances.json").is_file());
    }

    #[test]
    fn corrupt_index_with_renamed_manifest_directory_does_not_alias_two_ids() {
        let temporary = TemporaryDirectory::new("corrupt-renamed");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("外部队列", "play.example.com:25566"))
            .unwrap();
        let old_root = instance_dir(&manager, &created.id);
        drop(manager);
        let renamed_root = temporary.0.join("instances").join("renamed-directory");
        fs::rename(&old_root, &renamed_root).unwrap();
        fs::write(
            temporary.0.join("instances.json"),
            b"{ this is not valid json",
        )
        .unwrap();

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let instances = reloaded
            .list()
            .instances
            .into_iter()
            .filter(|instance| instance.id != "default")
            .collect::<Vec<_>>();

        assert_eq!(
            instances.len(),
            1,
            "one manifest directory must yield one instance"
        );
        assert_eq!(instances[0].id, created.id);
        assert_eq!(
            instances[0].game_root,
            renamed_root.to_string_lossy(),
            "the recovered record must point at the real manifest directory"
        );
    }

    #[test]
    fn an_empty_directory_at_the_old_path_does_not_block_rename_recovery() {
        let temporary = TemporaryDirectory::new("stale-old-directory");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("外部队列", "play.example.com:25566"))
            .unwrap();
        let old_root = instance_dir(&manager, &created.id);
        drop(manager);
        let renamed_root = temporary.0.join("instances").join("renamed-directory");
        fs::rename(&old_root, &renamed_root).unwrap();
        fs::create_dir_all(&old_root).unwrap();

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let view = reloaded
            .list()
            .instances
            .into_iter()
            .find(|instance| instance.id == created.id)
            .unwrap();

        assert_eq!(view.game_root, renamed_root.to_string_lossy());
        assert!(!old_root.join(INSTANCE_MANIFEST_RELATIVE_PATH).exists());
    }

    #[test]
    fn unsupported_manifest_schema_is_preserved_instead_of_overwritten() {
        let temporary = TemporaryDirectory::new("manifest-future-schema");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("未来格式", "play.example.com:25566"))
            .unwrap();
        let root = instance_dir(&manager, &created.id);
        drop(manager);
        let path = root.join(INSTANCE_MANIFEST_RELATIVE_PATH);
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        value["schemaVersion"] = serde_json::json!(99);
        value["account"] = serde_json::json!("future-account-reference");
        let expected = serde_json::to_vec_pretty(&value).unwrap();
        fs::write(&path, &expected).unwrap();

        let mut reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let view = reloaded
            .list()
            .instances
            .into_iter()
            .find(|instance| instance.id == created.id)
            .expect("the instance must remain visible");

        assert!(view.manifest_error.unwrap().contains("schemaVersion=99"));
        assert!(
            reloaded
                .rename(&created.id, "不能覆盖未来 manifest")
                .is_err()
        );
        assert!(
            reloaded
                .update_server_for_with_auto_join(
                    &created.id,
                    "other.example.com:25565",
                    Some(true),
                )
                .is_err()
        );
        assert!(
            reloaded
                .update_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full,)
                .is_err()
        );
        assert!(
            reloaded
                .list()
                .instances
                .into_iter()
                .find(|instance| instance.id == created.id)
                .unwrap()
                .isolation_options
                .is_empty()
        );
        assert_eq!(fs::read(&path).unwrap(), expected);
    }

    #[test]
    fn shared_instances_cannot_start_a_pending_pack_install() {
        let temporary = TemporaryDirectory::new("shared-pending-pack");
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let mut request = request("共享实例", "shared.example.com:25565");
        request.isolation = IsolationMode::Shared;

        let error = manager
            .create_pending_pack_install(&request)
            .expect_err("shared instances must not share pack install markers");
        assert!(format!("{error:#}").contains("共享实例"));
        assert!(manager.list().instances.is_empty());
    }

    #[test]
    fn persists_runtime_metadata() {
        let temporary = TemporaryDirectory::new("runtime");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&CreateInstanceRequest {
                name: "NeoForge 服务器".to_string(),
                server: "play.example.com:25566".to_string(),
                auto_join: false,
                minecraft_version: Some("1.21.1".to_string()),
                loader: Some(LoaderRef {
                    kind: LoaderKind::NeoForge,
                    version: "21.1.268".to_string(),
                }),
                account: None,
                java: InstanceJavaConfig::default(),
                memory_mb: None,
                jvm_args: Vec::new(),
                game_args: Vec::new(),
                isolation: IsolationMode::Modded,
            })
            .unwrap();
        assert_eq!(created.minecraft_version.as_deref(), Some("1.21.1"));
        assert!(!created.auto_join);
        assert_eq!(
            created
                .loader
                .as_ref()
                .map(|loader| loader.version.as_str()),
            Some("21.1.268")
        );

        manager
            .apply_server_sync_metadata(
                &created.id,
                "play.example.com:25566",
                Some("1.21.1"),
                Some(LoaderRef {
                    kind: LoaderKind::NeoForge,
                    version: "21.1.300".to_string(),
                }),
                Some(true),
            )
            .unwrap();

        let mut reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let active = reloaded.active().unwrap();
        assert_eq!(active.minecraft_version.as_deref(), Some("1.21.1"));
        assert!(active.auto_join);
        assert_eq!(
            active.loader.as_ref().map(|loader| loader.version.as_str()),
            Some("21.1.300")
        );

        assert!(
            reloaded
                .apply_server_sync_metadata(
                    &active.id,
                    "play.example.com:25566",
                    Some("1.21.1"),
                    None,
                    None,
                )
                .unwrap()
        );
        assert!(reloaded.active().unwrap().loader.is_none());
    }

    #[test]
    fn updates_auto_join_for_the_requested_instance() {
        let temporary = TemporaryDirectory::new("auto-join-target");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let first = manager
            .create(&request("第一个服务器", "play.example.com:25566"))
            .unwrap();
        let second = manager
            .create(&request("第二个服务器", "play.example.com:25567"))
            .unwrap();

        manager.switch(&first.id).unwrap();
        assert!(
            manager
                .apply_server_sync_metadata(
                    &second.id,
                    "play.example.com:25567",
                    None,
                    None,
                    Some(false),
                )
                .unwrap()
        );

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let instances = reloaded.list().instances;
        assert!(
            instances
                .iter()
                .find(|item| item.id == first.id)
                .unwrap()
                .auto_join
        );
        assert!(
            !instances
                .iter()
                .find(|item| item.id == second.id)
                .unwrap()
                .auto_join
        );
    }

    #[test]
    fn interrupted_pack_install_instance_is_removed_on_reload() {
        let temporary = TemporaryDirectory::new("pending-pack-install");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create_pending_pack_install(&request("待安装", "play.example.com:25566"))
            .unwrap();
        let root = PathBuf::from(&created.game_root);
        let pending = root
            .join(PACK_INSTALL_STATE_DIR)
            .join(PACK_INSTALL_PENDING_FILE);
        assert!(pending.is_file());
        drop(manager);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();

        assert!(!root.exists());
        assert!(reloaded.list().instances.is_empty());
        assert!(reloaded.active().is_err());
    }

    #[test]
    fn completed_pack_install_survives_reload_and_cleans_markers() {
        let temporary = TemporaryDirectory::new("completed-pack-install");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create_pending_pack_install(&request("已安装", "play.example.com:25566"))
            .unwrap();
        let root = PathBuf::from(&created.game_root);
        manager.complete_pack_install(&created.id).unwrap();
        assert!(
            !root
                .join(PACK_INSTALL_STATE_DIR)
                .join(PACK_INSTALL_PENDING_FILE)
                .exists()
        );
        assert!(
            !root
                .join(PACK_INSTALL_STATE_DIR)
                .join(PACK_INSTALL_COMPLETE_FILE)
                .exists()
        );
        drop(manager);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        assert!(
            reloaded
                .list()
                .instances
                .iter()
                .any(|instance| instance.id == created.id)
        );
        assert!(root.is_dir());
    }

    #[test]
    fn committed_pack_install_marker_survives_a_crash_before_index_cleanup() {
        let temporary = TemporaryDirectory::new("committed-pack-install");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create_pending_pack_install(&request("已提交", "play.example.com:25566"))
            .unwrap();
        let root = PathBuf::from(&created.game_root);
        let state = root.join(PACK_INSTALL_STATE_DIR);
        fs::write(
            state.join(PACK_INSTALL_COMPLETE_FILE),
            created.id.as_bytes(),
        )
        .unwrap();
        assert!(state.join(PACK_INSTALL_PENDING_FILE).is_file());
        drop(manager);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        assert!(
            reloaded
                .list()
                .instances
                .iter()
                .any(|instance| instance.id == created.id)
        );
        assert!(root.is_dir());
        assert!(!state.join(PACK_INSTALL_PENDING_FILE).exists());
        assert!(!state.join(PACK_INSTALL_COMPLETE_FILE).exists());
    }

    #[test]
    fn unrecoverable_transaction_does_not_promote_a_pending_pack_install() {
        let temporary = TemporaryDirectory::new("poisoned-pack-install");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create_pending_pack_install(&request("不可恢复", "play.example.com:25566"))
            .unwrap();
        let root = PathBuf::from(&created.game_root);
        let state = root.join(PACK_INSTALL_STATE_DIR);
        fs::write(
            state.join(PACK_INSTALL_COMPLETE_FILE),
            created.id.as_bytes(),
        )
        .unwrap();
        let workspace = root.join(".mossbridge-tx").join("poisoned");
        fs::create_dir_all(&workspace).unwrap();
        fs::write(workspace.join("journal.json"), b"{not-json").unwrap();
        drop(manager);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();

        assert!(
            reloaded
                .list()
                .instances
                .iter()
                .all(|instance| instance.id != created.id)
        );
        assert!(root.is_dir());
        assert!(state.join(PACK_INSTALL_PENDING_FILE).is_file());
        assert!(state.join(PACK_INSTALL_COMPLETE_FILE).is_file());
    }

    #[test]
    fn a_blocked_pending_cleanup_keeps_the_completion_marker() {
        let temporary = TemporaryDirectory::new("pack-marker-order");
        let pending = temporary.0.join(PACK_INSTALL_PENDING_FILE);
        let complete = temporary.0.join(PACK_INSTALL_COMPLETE_FILE);
        fs::create_dir(&pending).unwrap();
        fs::write(&complete, b"instance").unwrap();

        InstanceManager::clear_completed_pack_install_markers(&pending, &complete);

        assert!(pending.is_dir());
        assert!(complete.is_file());

        fs::remove_dir(&pending).unwrap();
        InstanceManager::clear_completed_pack_install_markers(&pending, &complete);

        assert!(!pending.exists());
        assert!(!complete.exists());
    }

    #[test]
    fn pack_install_completion_marker_is_transactional() {
        let temporary = TemporaryDirectory::new("transactional-complete-marker");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create_pending_pack_install(&request("事务标记", "play.example.com:25566"))
            .unwrap();
        let root = PathBuf::from(&created.game_root);
        let complete = root
            .join(PACK_INSTALL_STATE_DIR)
            .join(PACK_INSTALL_COMPLETE_FILE);

        {
            let mut transaction = FileTransaction::new(&root, "marker").unwrap();
            manager
                .prepare_pack_install_commit(&created.id, &mut transaction)
                .unwrap();
            assert!(complete.is_file());
        }

        assert!(!complete.exists());
    }

    #[test]
    fn orphaned_pending_pack_install_directory_is_removed() {
        let temporary = TemporaryDirectory::new("orphaned-pack-install");
        let install_root = temporary.install_root();
        let orphan = temporary.0.join("instances").join("instance-orphan");
        let state = orphan.join(PACK_INSTALL_STATE_DIR);
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join(PACK_INSTALL_PENDING_FILE), b"instance-orphan\n").unwrap();

        let _manager = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();

        assert!(!orphan.exists());
    }

    #[test]
    fn pending_pack_recovery_uses_the_indexed_id_after_an_external_directory_rename() {
        let temporary = TemporaryDirectory::new("renamed-pending-pack-install");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create_pending_pack_install(&request("改名中的安装", "play.example.com:25566"))
            .unwrap();
        let original = PathBuf::from(&created.game_root);
        drop(manager);

        let renamed = temporary.0.join("instances").join("Renamed Pending 01");
        fs::rename(&original, &renamed).unwrap();

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        assert!(
            reloaded
                .list()
                .instances
                .iter()
                .all(|instance| instance.id != created.id)
        );
        assert!(
            !renamed.exists(),
            "the renamed interrupted install must be removed as one instance"
        );
    }

    #[test]
    fn quarantined_pack_install_directories_are_cleaned_on_load() {
        let temporary = TemporaryDirectory::new("pack-install-trash");
        let install_root = temporary.install_root();
        let trash = temporary
            .0
            .join("instances")
            .join(".mossbridge-trash-instance-old-1");
        fs::create_dir_all(&trash).unwrap();
        fs::write(trash.join("leftover.bin"), b"old").unwrap();

        let _manager = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();

        assert!(!trash.exists());
    }

    #[test]
    fn unrecoverable_pending_pack_install_is_hidden_and_preserved() {
        let temporary = TemporaryDirectory::new("unrecoverable-pack-install");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create_pending_pack_install(&request("无法恢复", "play.example.com:25566"))
            .unwrap();
        let root = PathBuf::from(&created.game_root);
        let broken = root.join(".mossbridge-tx").join("broken");
        fs::create_dir_all(&broken).unwrap();
        fs::write(broken.join("journal.json"), b"{not valid journal").unwrap();
        drop(manager);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let list = reloaded.list();

        assert!(root.is_dir());
        assert!(list.instances.is_empty());
        assert!(reloaded.active().is_err());
        let issue = list
            .recovery_issues
            .iter()
            .find(|issue| issue.id == created.id)
            .expect("unrecoverable install must be visible as a recovery issue");
        assert_eq!(issue.directory, root.to_string_lossy());
        assert!(issue.message.contains("无法恢复"));
    }

    #[cfg(windows)]
    #[test]
    fn pending_pack_install_stays_hidden_when_directory_removal_is_blocked() {
        use std::os::windows::fs::OpenOptionsExt;

        let temporary = TemporaryDirectory::new("blocked-pack-install-removal");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create_pending_pack_install(&request("删除受阻", "play.example.com:25566"))
            .unwrap();
        let root = PathBuf::from(&created.game_root);
        let blocker = root.join("blocker.bin");
        fs::write(&blocker, b"blocked").unwrap();
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&blocker)
            .unwrap();
        drop(manager);

        let reloaded = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        assert!(
            reloaded
                .list()
                .instances
                .iter()
                .all(|instance| instance.id != created.id)
        );
        assert!(
            root.exists(),
            "blocked removal must not expose the instance"
        );

        drop(handle);
        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        assert!(
            reloaded
                .list()
                .instances
                .iter()
                .all(|instance| instance.id != created.id)
        );
        assert!(
            !root.exists(),
            "a later startup must retry and finish the retained cleanup"
        );
    }

    #[test]
    fn applies_server_sync_metadata_only_to_the_expected_server() {
        let temporary = TemporaryDirectory::new("stale-server-sync");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let instance = manager
            .create(&request("同步目标", "sync.example.com:25565"))
            .unwrap();

        let applied = manager
            .apply_server_sync_metadata(
                &instance.id,
                "stale.example.com:25565",
                Some("1.20.1"),
                Some(LoaderRef {
                    kind: LoaderKind::Fabric,
                    version: "0.15.0".to_string(),
                }),
                Some(false),
            )
            .unwrap();
        assert!(!applied);
        assert_eq!(
            manager.active().unwrap().minecraft_version.as_deref(),
            Some("1.21.1")
        );
        assert!(manager.active().unwrap().auto_join);

        let applied = manager
            .apply_server_sync_metadata(
                &instance.id,
                "sync.example.com:25565",
                Some("1.21.1"),
                Some(LoaderRef {
                    kind: LoaderKind::NeoForge,
                    version: "21.1.300".to_string(),
                }),
                Some(false),
            )
            .unwrap();
        assert!(applied);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let active = reloaded.active().unwrap();
        assert_eq!(active.minecraft_version.as_deref(), Some("1.21.1"));
        assert!(!active.auto_join);
        assert_eq!(
            active.loader.as_ref().map(|loader| loader.version.as_str()),
            Some("21.1.300")
        );
    }

    #[test]
    fn ordinary_instances_round_trip_through_the_legacy_index() {
        let temporary = TemporaryDirectory::new("legacy-compatible");
        let root = temporary.install_root();
        let path = temporary.0.join("instances.json");
        let mut manager = InstanceManager::load(root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("松林", "pine.example.com:25565"))
            .unwrap();
        assert_eq!(read_store(&path).unwrap().unwrap().version, 1);
        let copied = manager.copy(&created.id, "副本").unwrap();
        assert_eq!(read_store(&path).unwrap().unwrap().version, 1);
        let mut modern = manager.store.clone();
        modern.version = STORE_VERSION;
        fs::write(&path, serde_json::to_vec(&modern).unwrap()).unwrap();
        let mut manager = InstanceManager::load(root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let index = read_store(&path).unwrap().unwrap();
        assert_eq!(index.version, super::LEGACY_STORE_VERSION);
        assert_eq!(index.instances, modern.instances);
        assert_eq!(index.active_id, created.id);
        manager.switch(&copied.id).unwrap();
        assert_eq!(read_store(&path).unwrap().unwrap().version, 1);
        let reloaded = InstanceManager::load(root, DEFAULT_SERVER_ADDRESS).unwrap();
        assert_eq!(reloaded.active().unwrap().id, copied.id);
        assert_eq!(reloaded.store.instances, modern.instances);
    }

    #[test]
    fn legacy_index_excludes_newer_features_and_incomplete_installs() {
        let temporary = TemporaryDirectory::new("legacy-incompatible");
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        manager
            .create(&request("旧索引实例", "legacy.example.com:25565"))
            .unwrap();
        assert!(manager.legacy_index_compatible());
        manager
            .store
            .pending_deletions
            .push(super::PendingInstanceDeletion {
                id: "deleted".into(),
                directory: "deleted".into(),
            });
        assert!(!manager.legacy_index_compatible());
        manager.store.pending_deletions.clear();
        let created = manager
            .create_pending_pack_install(&request("安装中", "pack.example.com"))
            .unwrap();
        assert!(!manager.legacy_index_compatible());
        let index = read_store(&manager.store_path).unwrap().unwrap();
        assert_eq!(index.version, STORE_VERSION);
        manager.complete_pack_install(&created.id).unwrap();
        assert!(manager.legacy_index_compatible());
        let index = read_store(&manager.store_path).unwrap().unwrap();
        assert_eq!(index.version, super::LEGACY_STORE_VERSION);
        manager
            .store
            .instances
            .iter_mut()
            .find(|instance| instance.id == created.id)
            .unwrap()
            .directory = Some("renamed".into());
        assert!(!manager.legacy_index_compatible());
        manager
            .store
            .instances
            .iter_mut()
            .find(|instance| instance.id == created.id)
            .unwrap()
            .directory = None;
        for isolation in [IsolationMode::Shared, IsolationMode::Full] {
            manager.manifests.get_mut(&created.id).unwrap().isolation = isolation;
            manager.persist().unwrap();
            let index = read_store(&manager.store_path).unwrap().unwrap();
            assert_eq!(index.version, STORE_VERSION);
        }
    }

    #[test]
    fn migrates_legacy_store_once_and_preserves_explicit_vanilla() {
        let temporary = TemporaryDirectory::new("legacy-loader-migration");
        let install_root = temporary.install_root();
        fs::create_dir_all(&install_root).unwrap();
        fs::create_dir_all(install_root.parent().unwrap().join("instances")).unwrap();
        fs::write(install_root.join("options.txt"), b"version:3953\n").unwrap();
        let store_path = install_root.parent().unwrap().join("instances.json");
        fs::write(
            &store_path,
            format!(
                r#"{{
  "version": 1,
  "activeId": "default",
  "instances": [
    {{
      "id": "default",
      "name": "好友服务器",
      "server": "{DEFAULT_SERVER_ADDRESS}",
      "autoJoin": true,
      "minecraftVersion": "1.21.1"
    }}
  ]
}}"#
            ),
        )
        .unwrap();

        let mut migrated =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        assert_eq!(
            migrated.active().unwrap().loader.map(|loader| loader.kind),
            Some(LoaderKind::NeoForge)
        );

        let current = migrated.active().unwrap();
        assert!(
            migrated
                .apply_server_sync_metadata(
                    &current.id,
                    DEFAULT_SERVER_ADDRESS,
                    Some("1.21.1"),
                    None,
                    None,
                )
                .unwrap()
        );
        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        assert!(reloaded.active().unwrap().loader.is_none());
        assert_eq!(
            read_store(&store_path).unwrap().unwrap().version,
            STORE_VERSION
        );
    }

    #[test]
    fn legacy_index_is_lazily_migrated_to_a_per_instance_manifest() {
        let temporary = TemporaryDirectory::new("manifest-migration");
        let install_root = temporary.install_root();
        fs::create_dir_all(&install_root).unwrap();
        fs::create_dir_all(temporary.0.join("instances")).unwrap();
        fs::write(
            temporary.0.join("instances.json"),
            r#"{
  "version": 2,
  "activeId": "legacy",
  "instances": [
    {
      "id": "legacy",
      "name": "Legacy Instance",
      "server": "legacy.example.com:25565",
      "autoJoin": false,
      "minecraftVersion": "1.20.1",
      "loader": {"kind": "fabric", "version": "0.15.0"}
    }
  ]
}"#,
        )
        .unwrap();

        let manager = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let view = manager
            .list()
            .instances
            .into_iter()
            .find(|instance| instance.id == "legacy")
            .expect("legacy instance");

        assert_eq!(view.name, "Legacy Instance");
        assert!(!view.auto_join);
        let root = temporary.0.join("instances").join("legacy");
        let manifest = read_instance_manifest(&root).unwrap();
        assert_eq!(manifest.schema_version, INSTANCE_MANIFEST_SCHEMA_VERSION);
        assert_eq!(manifest.id, "legacy");
        assert_eq!(manifest.minecraft_version, "1.20.1");
        assert!(!manifest.auto_join);
        assert_eq!(manifest.loader.as_ref().unwrap().kind, LoaderKind::Fabric);
        assert_eq!(manifest.loader.as_ref().unwrap().version, "0.15.0");
        assert!(root.join(INSTANCE_MANIFEST_RELATIVE_PATH).is_file());
    }

    #[test]
    fn corrupt_manifest_is_backed_up_and_rebuilt_without_hiding_the_instance() {
        let temporary = TemporaryDirectory::new("manifest-corrupt");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("损坏清单", "play.example.com:25566"))
            .unwrap();
        let root = instance_dir(&manager, &created.id);
        let path = manifest_path(&manager, &created.id);
        fs::write(&path, b"{not valid manifest").unwrap();
        drop(manager);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let view = reloaded
            .list()
            .instances
            .into_iter()
            .find(|instance| instance.id == created.id)
            .expect("instance must remain visible");
        let message = view.manifest_error.expect("diagnostic manifest error");
        assert!(message.contains("manifest"));
        assert!(message.contains(".corrupt-"));
        let repaired = read_instance_manifest(&root).unwrap();
        assert_eq!(repaired.id, created.id);
        assert_eq!(repaired.schema_version, INSTANCE_MANIFEST_SCHEMA_VERSION);
        let backups = fs::read_dir(root.join(".mossbridge"))
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("instance.json.corrupt-")
            })
            .count();
        assert_eq!(backups, 1);
    }

    #[test]
    fn mismatched_manifest_id_is_backed_up_and_rebuilt_from_the_index() {
        let temporary = TemporaryDirectory::new("manifest-mismatch");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("ID 冲突", "play.example.com:25566"))
            .unwrap();
        let root = instance_dir(&manager, &created.id);
        let mut manifest = read_instance_manifest(&root).unwrap();
        manifest.id = "other-instance".to_string();
        write_instance_manifest(&root, &manifest).unwrap();
        drop(manager);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let view = reloaded
            .list()
            .instances
            .into_iter()
            .find(|instance| instance.id == created.id)
            .expect("index instance must remain visible");
        let message = view.manifest_error.expect("mismatched manifest error");
        assert!(message.contains("other-instance"));
        assert!(message.contains(".corrupt-"));
        assert_eq!(read_instance_manifest(&root).unwrap().id, created.id);
    }

    #[test]
    fn rename_updates_the_manifest_and_survives_reload() {
        let temporary = TemporaryDirectory::new("manifest-rename");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("旧名字", "play.example.com:25566"))
            .unwrap();
        let root = instance_dir(&manager, &created.id);
        let renamed = manager.rename(&created.id, "新名字").unwrap();

        assert_eq!(renamed.id, created.id);
        assert_eq!(renamed.name, "新名字");
        assert_eq!(read_instance_manifest(&root).unwrap().name, "新名字");
        drop(manager);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        assert!(
            reloaded
                .list()
                .instances
                .iter()
                .any(|instance| instance.id == created.id && instance.name == "新名字")
        );
    }

    #[test]
    fn rename_preserves_interrupted_install_marker_and_resumes_after_reload() {
        let temporary = TemporaryDirectory::new("rename-interrupted-install");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("原名称", "play.example.com:25566"))
            .unwrap();
        let root = instance_dir(&manager, &created.id);
        launcher_core::begin_game_install(&root, &created.id).unwrap();
        let marker = root.join(launcher_core::GAME_INSTALL_STATE_RELATIVE_PATH);
        let marker_text = fs::read_to_string(&marker).unwrap();
        let lines = marker_text.lines().collect::<Vec<_>>();
        fs::write(
            &marker,
            format!("{}\n{}\n{}\n0\n", lines[0], lines[1], lines[2]),
        )
        .unwrap();
        drop(manager);
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        assert!(!manager.immutable_manifests.contains(&created.id));
        assert_eq!(
            manager.rename(&created.id, "新名称").unwrap().name,
            "新名称"
        );
        drop(manager);
        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let renamed = reloaded
            .list()
            .instances
            .into_iter()
            .find(|i| i.id == created.id)
            .unwrap();
        assert_eq!(renamed.name, "新名称");
        assert_eq!(renamed.install_state, InstanceInstallState::Interrupted);
    }

    #[test]
    fn copy_assigns_a_new_id_copies_files_and_clears_install_markers() {
        let temporary = TemporaryDirectory::new("manifest-copy");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let source = manager
            .create(&request("源实例", "play.example.com:25566"))
            .unwrap();
        let source_root = instance_dir(&manager, &source.id);
        fs::create_dir_all(source_root.join("mods")).unwrap();
        fs::write(source_root.join("mods/example.jar"), b"mod").unwrap();
        fs::create_dir_all(source_root.join(".mossbridge-tx/old")).unwrap();
        fs::write(source_root.join(".mossbridge-tx/old/journal.json"), b"{}").unwrap();
        fs::write(
            source_root
                .join(PACK_INSTALL_STATE_DIR)
                .join(PACK_INSTALL_PENDING_FILE),
            source.id.as_bytes(),
        )
        .unwrap();
        fs::write(
            source_root
                .join(PACK_INSTALL_STATE_DIR)
                .join(PACK_INSTALL_COMPLETE_FILE),
            source.id.as_bytes(),
        )
        .unwrap();
        launcher_core::fail_game_install(&source_root, &source.id).unwrap();

        let copied = manager.copy(&source.id, "复制实例").unwrap();

        assert_ne!(copied.id, source.id);
        assert_eq!(copied.name, "复制实例");
        let copied_root = instance_dir(&manager, &copied.id);
        assert_eq!(
            fs::read(copied_root.join("mods/example.jar")).unwrap(),
            b"mod"
        );
        assert!(!copied_root.join(".mossbridge-tx").exists());
        assert!(
            !copied_root
                .join(PACK_INSTALL_STATE_DIR)
                .join(PACK_INSTALL_PENDING_FILE)
                .exists()
        );
        assert!(
            !copied_root
                .join(PACK_INSTALL_STATE_DIR)
                .join(PACK_INSTALL_COMPLETE_FILE)
                .exists()
        );
        assert!(
            !copied_root
                .join(launcher_core::GAME_INSTALL_STATE_RELATIVE_PATH)
                .exists()
        );
        let manifest = read_instance_manifest(&copied_root).unwrap();
        assert_eq!(manifest.id, copied.id);
        assert_eq!(manifest.name, "复制实例");
        assert!(source_root.join("mods/example.jar").is_file());
    }

    #[test]
    fn copying_a_shared_instance_does_not_clone_the_shared_install_root() {
        let temporary = TemporaryDirectory::new("manifest-copy-shared");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let mut source_request = request("共享实例", "shared.example.com:25566");
        source_request.isolation = IsolationMode::Shared;
        let source = manager.create(&source_request).unwrap();
        let shared_file = install_root.join("shared-data.txt");
        fs::write(&shared_file, b"shared").unwrap();

        let copied = manager.copy(&source.id, "共享副本").unwrap();

        let copied_root = instance_dir(&manager, &copied.id);
        assert_eq!(copied.game_root, install_root.to_string_lossy());
        assert!(!copied_root.join("shared-data.txt").exists());
        let manifest = read_instance_manifest(&copied_root).unwrap();
        assert_eq!(manifest.id, copied.id);
        assert_eq!(manifest.isolation, IsolationMode::Shared);
        assert!(shared_file.is_file());
    }

    #[test]
    fn delete_removes_only_the_instance_directory_and_keeps_shared_files() {
        let temporary = TemporaryDirectory::new("manifest-delete");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("删除实例", "play.example.com:25566"))
            .unwrap();
        let root = instance_dir(&manager, &created.id);
        fs::write(root.join("instance-only.txt"), b"instance").unwrap();
        let outside = temporary.0.join("outside.txt");
        fs::write(&outside, b"outside").unwrap();

        manager.remove(&created.id, "default").unwrap();

        assert!(!root.exists());
        assert!(outside.is_file());
        assert!(
            manager
                .list()
                .instances
                .iter()
                .all(|instance| instance.id != created.id)
        );
        assert!(manager.remove("default", "default").is_err());
    }

    #[test]
    fn quarantine_names_do_not_embed_untrusted_instance_ids() {
        let temporary = TemporaryDirectory::new("quarantine-label");
        let instances_root = temporary.0.join("instances");
        let root = instances_root.join("instance-to-delete");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("data.txt"), b"data").unwrap();
        let outside = temporary.0.join("outside.txt");
        fs::write(&outside, b"outside").unwrap();

        super::quarantine_and_remove_instance_dir(&instances_root, "..\\..\\outside", &root)
            .unwrap();

        assert!(!root.exists());
        assert!(outside.is_file());
        assert!(
            fs::read_dir(&instances_root).unwrap().all(|entry| !entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .contains(".."))
        );
    }

    #[test]
    fn malformed_pending_deletions_are_discarded_instead_of_joined_to_paths() {
        let temporary = TemporaryDirectory::new("pending-deletion-id");
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        manager
            .store
            .pending_deletions
            .push(super::PendingInstanceDeletion {
                id: "..\\..\\outside".to_string(),
                directory: "instance-to-delete".to_string(),
            });

        manager.finish_pending_deletions().unwrap();

        assert!(manager.store.pending_deletions.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn delete_retries_directory_cleanup_after_a_blocked_rename() {
        use std::os::windows::fs::OpenOptionsExt;

        let temporary = TemporaryDirectory::new("manifest-delete-blocked");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("删除受阻", "play.example.com:25566"))
            .unwrap();
        let root = instance_dir(&manager, &created.id);
        let blocker = root.join("blocker.bin");
        fs::write(&blocker, b"blocked").unwrap();
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&blocker)
            .unwrap();

        manager.remove(&created.id, "default").unwrap();
        assert!(root.exists(), "the blocked directory is kept for a retry");
        drop(manager);

        let reloaded = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        assert!(
            reloaded
                .list()
                .instances
                .iter()
                .all(|instance| instance.id != created.id)
        );
        assert!(root.exists());

        drop(handle);
        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        assert!(
            reloaded
                .list()
                .instances
                .iter()
                .all(|instance| instance.id != created.id)
        );
        assert!(!root.exists(), "the pending deletion must be retried");
        assert!(
            reloaded.store.pending_deletions.is_empty(),
            "the tombstone must be cleared after cleanup"
        );
    }

    #[test]
    fn external_directory_rename_is_recovered_only_for_known_manifest_ids() {
        let temporary = TemporaryDirectory::new("manifest-external-rename");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("外部队列", "play.example.com:25566"))
            .unwrap();
        let old_root = instance_dir(&manager, &created.id);
        drop(manager);
        let renamed_root = temporary.0.join("instances").join("renamed-directory");
        fs::rename(&old_root, &renamed_root).unwrap();

        let foreign_root = temporary.0.join("instances").join("foreign-directory");
        fs::create_dir_all(&foreign_root).unwrap();
        write_instance_manifest(
            &foreign_root,
            &InstanceManifest::new(
                "foreign-instance",
                "不接管的目录",
                "1.21.1",
                "foreign.example.com:25565",
            ),
        )
        .unwrap();

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let instances = reloaded.list().instances;
        assert!(instances.iter().any(|instance| {
            instance.id == created.id && instance.game_root == renamed_root.to_string_lossy()
        }));
        assert!(
            instances
                .iter()
                .all(|instance| instance.id != "foreign-instance")
        );
    }

    #[test]
    fn unsafe_index_directory_override_is_ignored_without_writing_outside_instances() {
        let temporary = TemporaryDirectory::new("manifest-traversal");
        let install_root = temporary.install_root();
        fs::create_dir_all(&install_root).unwrap();
        fs::create_dir_all(temporary.0.join("instances")).unwrap();
        fs::write(
            temporary.0.join("instances.json"),
            r#"{
  "version": 2,
  "activeId": "evil",
  "instances": [
    {"id": "default", "name": "Default", "server": "play.example.com:25565", "autoJoin": true},
    {"id": "evil", "name": "Evil", "server": "play.example.com:25566", "autoJoin": true, "directory": "../outside"}
  ]
}"#,
        )
        .unwrap();

        let manager = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let view = manager
            .list()
            .instances
            .into_iter()
            .find(|instance| instance.id == "evil")
            .expect("evil instance");
        assert_eq!(
            view.game_root,
            temporary.0.join("instances").join("evil").to_string_lossy()
        );
        assert!(!temporary.0.join("outside").exists());
    }

    #[test]
    fn isolation_modes_select_shared_or_isolated_game_roots() {
        let temporary = TemporaryDirectory::new("manifest-isolation");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let mut shared_request = request("共享", "shared.example.com:25565");
        shared_request.isolation = IsolationMode::Shared;
        let shared = manager.create(&shared_request).unwrap();
        let mut modded_request = request("模组隔离", "modded.example.com:25565");
        modded_request.isolation = IsolationMode::Modded;
        let modded = manager.create(&modded_request).unwrap();
        let mut full_request = request("完全隔离", "full.example.com:25565");
        full_request.isolation = IsolationMode::Full;
        let full = manager.create(&full_request).unwrap();

        assert_eq!(shared.game_root, install_root.to_string_lossy());
        assert_eq!(shared.runtime_root, install_root.to_string_lossy());
        assert!(PathBuf::from(&modded.game_root).starts_with(temporary.0.join("instances")));
        assert!(PathBuf::from(&full.game_root).starts_with(temporary.0.join("instances")));
        assert_ne!(modded.game_root, full.game_root);
        assert_eq!(modded.runtime_root, install_root.to_string_lossy());
        assert_eq!(
            full.runtime_root,
            PathBuf::from(&full.game_root)
                .join(".runtime")
                .to_string_lossy()
        );
        assert!(manifest_path(&manager, &shared.id).is_file());
        assert!(manifest_path(&manager, &modded.id).is_file());
        assert!(manifest_path(&manager, &full.id).is_file());

        drop(manager);
        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let instances = reloaded.list().instances;
        assert_eq!(
            instances
                .iter()
                .find(|instance| instance.id == shared.id)
                .unwrap()
                .isolation,
            IsolationMode::Shared
        );
        assert_eq!(
            instances
                .iter()
                .find(|instance| instance.id == modded.id)
                .unwrap()
                .isolation,
            IsolationMode::Modded
        );
        assert_eq!(
            instances
                .iter()
                .find(|instance| instance.id == full.id)
                .unwrap()
                .isolation,
            IsolationMode::Full
        );
        assert_eq!(
            instances
                .iter()
                .find(|instance| instance.id == full.id)
                .unwrap()
                .runtime_root,
            PathBuf::from(&full.game_root)
                .join(".runtime")
                .to_string_lossy()
        );
    }

    #[test]
    fn isolation_options_are_computed_for_each_view_and_serialized() {
        let temporary = TemporaryDirectory::new("isolation-options");
        let install_root = temporary.install_root();
        let mut manager = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();

        let mut shared_request = request("共享", "shared.example.com:25565");
        shared_request.isolation = IsolationMode::Shared;
        let shared_view = manager.create(&shared_request).unwrap();
        assert!(shared_view.isolation_options.is_empty());

        let mut modded_request = request("可切换", "switch.example.com:25565");
        modded_request.isolation = IsolationMode::Modded;
        let modded_view = manager.create(&modded_request).unwrap();
        assert_eq!(modded_view.isolation_options, vec![IsolationMode::Full]);
        assert_eq!(
            serde_json::to_value(&modded_view).unwrap()["isolationOptions"],
            serde_json::json!(["full"])
        );

        manager.switch(&shared_view.id).unwrap();
        let listed_modded = manager
            .list()
            .instances
            .into_iter()
            .find(|instance| instance.id == modded_view.id)
            .unwrap();
        assert_eq!(listed_modded.isolation_options, vec![IsolationMode::Full]);

        let switched_view = manager.switch(&modded_view.id).unwrap();
        assert_eq!(switched_view.isolation_options, vec![IsolationMode::Full]);

        let full_view = manager
            .update_isolation(&modded_view.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap();
        assert_eq!(full_view.isolation_options, vec![IsolationMode::Modded]);
        assert_eq!(
            serde_json::to_value(&full_view).unwrap()["isolationOptions"],
            serde_json::json!(["modded"])
        );

        let renamed = manager.rename(&modded_view.id, "已切换").unwrap();
        assert_eq!(renamed.isolation_options, vec![IsolationMode::Modded]);
        let updated_server = manager
            .update_server_for(&modded_view.id, "updated.example.com:25565")
            .unwrap();
        assert_eq!(
            updated_server.isolation_options,
            vec![IsolationMode::Modded]
        );
        let reloaded =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        assert_eq!(
            reloaded.active_view().unwrap().isolation_options,
            vec![IsolationMode::Modded]
        );
    }

    #[test]
    fn modded_and_full_switching_preserves_data_caches_and_reloads_state() {
        let temporary = TemporaryDirectory::new("isolation-round-trip");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let mut create_request = request("往返切换", "roundtrip.example.com:25565");
        create_request.isolation = IsolationMode::Modded;
        create_request.account = Some("server:https://accounts.example.com".to_string());
        create_request.java = InstanceJavaConfig {
            path: Some("C:\\Java\\bin\\java.exe".to_string()),
            major: Some(21),
        };
        create_request.memory_mb = Some(6144);
        create_request.jvm_args = vec!["-XX:+UseG1GC".to_string()];
        create_request.game_args = vec!["--demo".to_string()];
        let created = manager.create(&create_request).unwrap();
        let game_root = PathBuf::from(&created.game_root);
        let initial_manifest = read_instance_manifest(&game_root).unwrap();
        let user_files = [
            ("saves/world/level.dat", b"world-save".as_slice()),
            ("config/client.toml", b"client-config".as_slice()),
            ("mods/example.jar", b"mod-jar".as_slice()),
        ];
        for (relative, bytes) in user_files {
            let path = game_root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, bytes).unwrap();
        }
        write_complete_runtime(&install_root, "1.21.1");
        let shared_cache = install_root.join("libraries/shared-cache.jar");
        fs::write(&shared_cache, b"shared-cache").unwrap();

        let modded = manager.active_view().unwrap();
        assert_eq!(modded.isolation, IsolationMode::Modded);
        assert_eq!(modded.install_state, InstanceInstallState::Ready);
        assert_eq!(modded.isolation_options, vec![IsolationMode::Full]);

        let full = manager
            .update_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap();
        let private_runtime = game_root.join(".runtime");
        assert_eq!(full.isolation, IsolationMode::Full);
        assert_eq!(full.game_root, created.game_root);
        assert_eq!(full.runtime_root, private_runtime.to_string_lossy());
        assert_eq!(full.install_state, InstanceInstallState::Missing);
        assert_eq!(full.isolation_options, vec![IsolationMode::Modded]);
        assert_eq!(fs::read(&shared_cache).unwrap(), b"shared-cache");
        for (relative, bytes) in user_files {
            assert_eq!(fs::read(game_root.join(relative)).unwrap(), bytes);
        }
        let full_manifest = read_instance_manifest(&game_root).unwrap();
        assert_eq!(full_manifest.isolation, IsolationMode::Full);
        assert_eq!(full_manifest.created_at, initial_manifest.created_at);
        assert_eq!(
            full_manifest.managed_files_version,
            initial_manifest.managed_files_version
        );
        assert_eq!(full_manifest.account, initial_manifest.account);
        assert_eq!(full_manifest.java, initial_manifest.java);
        assert_eq!(full_manifest.memory_mb, 6144);
        assert_eq!(full_manifest.jvm_args, vec!["-XX:+UseG1GC"]);
        assert_eq!(full_manifest.game_args, vec!["--demo"]);

        write_complete_runtime(&private_runtime, "1.21.1");
        let private_cache = private_runtime.join("libraries/private-cache.jar");
        fs::write(&private_cache, b"private-cache").unwrap();
        assert_eq!(
            manager.active_view().unwrap().install_state,
            InstanceInstallState::Ready
        );

        drop(manager);
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let reloaded_full = manager.active_view().unwrap();
        assert_eq!(reloaded_full.isolation, IsolationMode::Full);
        assert_eq!(reloaded_full.game_root, created.game_root);
        assert_eq!(
            reloaded_full.runtime_root,
            private_runtime.to_string_lossy()
        );
        assert_eq!(reloaded_full.install_state, InstanceInstallState::Ready);
        assert_eq!(reloaded_full.isolation_options, vec![IsolationMode::Modded]);

        let switched_back = manager
            .update_isolation(&created.id, IsolationMode::Full, IsolationMode::Modded)
            .unwrap();
        assert_eq!(switched_back.isolation, IsolationMode::Modded);
        assert_eq!(switched_back.game_root, created.game_root);
        assert_eq!(switched_back.runtime_root, install_root.to_string_lossy());
        assert_eq!(switched_back.install_state, InstanceInstallState::Ready);
        assert_eq!(switched_back.isolation_options, vec![IsolationMode::Full]);
        for (relative, bytes) in user_files {
            assert_eq!(fs::read(game_root.join(relative)).unwrap(), bytes);
        }
        assert_eq!(fs::read(&shared_cache).unwrap(), b"shared-cache");
        assert_eq!(fs::read(&private_cache).unwrap(), b"private-cache");
        assert!(private_runtime.join("versions/1.21.1/1.21.1.jar").is_file());

        drop(manager);
        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let view = reloaded.active_view().unwrap();
        assert_eq!(view.isolation, IsolationMode::Modded);
        assert_eq!(
            view.runtime_root,
            temporary.install_root().to_string_lossy()
        );
        assert_eq!(view.isolation_options, vec![IsolationMode::Full]);
    }

    #[test]
    fn switching_to_a_missing_runtime_reports_missing_until_files_exist() {
        let temporary = TemporaryDirectory::new("isolation-missing-runtime");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let mut create_request = request("缺少运行库", "missing.example.com:25565");
        create_request.isolation = IsolationMode::Full;
        let created = manager.create(&create_request).unwrap();
        let private_runtime = PathBuf::from(&created.runtime_root);
        write_complete_runtime(&private_runtime, "1.21.1");
        assert_eq!(
            manager.active_view().unwrap().install_state,
            InstanceInstallState::Ready
        );

        let modded = manager
            .update_isolation(&created.id, IsolationMode::Full, IsolationMode::Modded)
            .unwrap();
        assert_eq!(modded.runtime_root, install_root.to_string_lossy());
        assert_eq!(modded.install_state, InstanceInstallState::Missing);
        assert!(modded.installed_version_id.is_none());
        assert!(private_runtime.join("versions/1.21.1/1.21.1.jar").is_file());

        let shared_paths = launcher_core::GamePaths::new(install_root.clone());
        shared_paths.ensure().unwrap();
        fs::create_dir_all(shared_paths.version_dir("1.21.1")).unwrap();
        fs::write(
            shared_paths.version_json("1.21.1"),
            serde_json::to_vec(&serde_json::json!({"id": "1.21.1"})).unwrap(),
        )
        .unwrap();
        assert_eq!(
            manager.active_view().unwrap().install_state,
            InstanceInstallState::NeedsRepair
        );

        write_complete_runtime(&install_root, "1.21.1");
        assert_eq!(
            manager.active_view().unwrap().install_state,
            InstanceInstallState::Ready
        );
        let full = manager
            .update_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap();
        assert_eq!(full.install_state, InstanceInstallState::Ready);
        assert_eq!(full.runtime_root, private_runtime.to_string_lossy());
    }

    #[test]
    fn isolation_updates_reject_default_shared_stale_and_inactive_requests() {
        let temporary = TemporaryDirectory::new("isolation-rejections");
        let install_root = temporary.install_root();
        initialize_used_legacy_default(&install_root);
        let mut manager = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();

        let error = manager
            .update_isolation("default", IsolationMode::Shared, IsolationMode::Full)
            .unwrap_err();
        assert!(format!("{error:#}").contains("默认实例"));
        manager.switch("default").unwrap();

        let mut shared_request = request("共享实例", "shared.example.com:25565");
        shared_request.isolation = IsolationMode::Shared;
        let shared = manager.create(&shared_request).unwrap();
        assert!(shared.isolation_options.is_empty());
        let error = manager
            .update_isolation(&shared.id, IsolationMode::Shared, IsolationMode::Modded)
            .unwrap_err();
        assert!(format!("{error:#}").contains("shared"));

        let mut modded_request = request("独立实例", "modded.example.com:25565");
        modded_request.isolation = IsolationMode::Modded;
        let modded = manager.create(&modded_request).unwrap();
        let error = manager
            .update_isolation(&modded.id, IsolationMode::Modded, IsolationMode::Shared)
            .unwrap_err();
        assert!(format!("{error:#}").contains("shared"));

        let stale = manager
            .update_isolation(&modded.id, IsolationMode::Full, IsolationMode::Full)
            .unwrap_err();
        assert!(format!("{stale:#}").contains("已变化"));
        let same = manager
            .update_isolation(&modded.id, IsolationMode::Modded, IsolationMode::Modded)
            .unwrap_err();
        assert!(format!("{same:#}").contains("已经处于"));

        manager.switch("default").unwrap();
        let inactive = manager
            .update_isolation(&modded.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap_err();
        let inactive_message = format!("{inactive:#}");
        assert!(inactive_message.contains("当前实例"));
        assert!(inactive_message.contains("不是当前实例"));
        assert_eq!(
            read_instance_manifest(&instance_dir(&manager, &modded.id))
                .unwrap()
                .isolation,
            IsolationMode::Modded
        );
        assert_eq!(
            manager
                .list()
                .instances
                .into_iter()
                .find(|instance| instance.id == shared.id)
                .unwrap()
                .isolation,
            IsolationMode::Shared
        );
    }

    #[test]
    fn isolation_update_rolls_back_manifest_and_memory_when_index_write_fails() {
        let temporary = TemporaryDirectory::new("isolation-rollback");
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let mut create_request = request("写入失败", "rollback.example.com:25565");
        create_request.isolation = IsolationMode::Modded;
        create_request.memory_mb = Some(5120);
        let created = manager.create(&create_request).unwrap();
        let instance_root = instance_dir(&manager, &created.id);
        let manifest_path = instance_root.join(INSTANCE_MANIFEST_RELATIVE_PATH);
        let previous_manifest = read_instance_manifest(&instance_root).unwrap();
        let store_path = temporary.0.join("instances.json");
        let previous_index = fs::read(&store_path).unwrap();
        fs::remove_file(&store_path).unwrap();
        fs::create_dir(&store_path).unwrap();

        let error = manager
            .update_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("保存实例索引失败"));
        assert!(message.contains("已回滚"));
        assert_eq!(
            manager.active_view().unwrap().isolation,
            IsolationMode::Modded
        );
        assert_eq!(
            manager.active_view().unwrap().isolation_options,
            vec![IsolationMode::Full]
        );
        assert_eq!(
            read_instance_manifest(&instance_root).unwrap(),
            previous_manifest
        );
        assert!(manifest_path.is_file());
        assert!(!instance_root.join(".runtime").exists());

        fs::remove_dir(&store_path).unwrap();
        fs::write(&store_path, previous_index).unwrap();
        drop(manager);
        let reloaded =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let view = reloaded.active_view().unwrap();
        assert_eq!(view.isolation, IsolationMode::Modded);
        assert_eq!(view.memory_mb, 5120);
        assert_eq!(view.isolation_options, vec![IsolationMode::Full]);
    }

    #[test]
    fn isolation_failed_rollback_keeps_last_written_state_and_blocks_further_changes() {
        let temporary = TemporaryDirectory::new("isolation-rollback-failure");
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("回滚失败", "rollback-failure.example.com:25565"))
            .unwrap();
        let instance_root = instance_dir(&manager, &created.id);
        let previous_manifest = read_instance_manifest(&instance_root).unwrap();
        let mut attempted_manifest = previous_manifest.clone();
        attempted_manifest.isolation = IsolationMode::Full;
        attempted_manifest.touch();
        write_instance_manifest(&instance_root, &attempted_manifest).unwrap();
        manager
            .manifests
            .insert(created.id.clone(), attempted_manifest.clone());

        let manifest_dir = instance_root.join(".mossbridge");
        fs::rename(&manifest_dir, instance_root.join(".mossbridge-saved")).unwrap();
        fs::write(&manifest_dir, b"blocked").unwrap();

        let error = manager
            .rollback_isolation_after_index_failure(
                &created.id,
                &instance_root,
                &previous_manifest,
                IsolationMode::Full,
                anyhow::anyhow!("模拟索引写入失败"),
            )
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("索引写入失败"));
        assert!(message.contains("回滚实例清单失败"));
        assert!(message.contains("阻止后续修改"));

        let view = manager.active_view().unwrap();
        assert_eq!(view.isolation, IsolationMode::Full);
        assert!(view.isolation_options.is_empty());
        assert!(view.manifest_error.is_some());
        assert_eq!(
            manager.manifests.get(&created.id).unwrap(),
            &attempted_manifest
        );
        assert!(manager.immutable_manifests.contains(&created.id));
    }

    #[test]
    fn isolation_switch_preserves_interrupted_install_marker() {
        let temporary = TemporaryDirectory::new("isolation-interrupted-install");
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("中断安装", "interrupted.example.com:25565"))
            .unwrap();
        let instance_root = instance_dir(&manager, &created.id);
        launcher_core::interrupt_game_install(&instance_root, &created.id).unwrap();
        let marker = instance_root.join(launcher_core::GAME_INSTALL_STATE_RELATIVE_PATH);
        let marker_bytes = fs::read(&marker).unwrap();
        assert_eq!(
            manager.active_view().unwrap().install_state,
            InstanceInstallState::Interrupted
        );

        let full = manager
            .update_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap();
        assert_eq!(full.install_state, InstanceInstallState::Interrupted);
        assert_eq!(fs::read(&marker).unwrap(), marker_bytes);
        assert_eq!(full.isolation_options, vec![IsolationMode::Modded]);

        drop(manager);
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let reloaded = manager.active_view().unwrap();
        assert_eq!(reloaded.isolation, IsolationMode::Full);
        assert_eq!(reloaded.install_state, InstanceInstallState::Interrupted);
        assert_eq!(fs::read(&marker).unwrap(), marker_bytes);

        let modded = manager
            .update_isolation(&created.id, IsolationMode::Full, IsolationMode::Modded)
            .unwrap();
        assert_eq!(modded.install_state, InstanceInstallState::Interrupted);
        assert_eq!(fs::read(&marker).unwrap(), marker_bytes);
    }

    #[test]
    fn isolation_switch_rejects_pending_transactions_and_preserves_evidence() {
        let temporary = TemporaryDirectory::new("isolation-pending-transaction");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("未完成事务", "transaction.example.com:25565"))
            .unwrap();
        let instance_root = instance_dir(&manager, &created.id);

        let shared_workspace = install_root.join(".mossbridge-tx/crashed-shared");
        fs::create_dir_all(&shared_workspace).unwrap();
        fs::write(shared_workspace.join("journal.json"), b"{broken").unwrap();
        assert!(manager.active_view().unwrap().isolation_options.is_empty());
        let error = manager
            .update_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap_err();
        assert!(format!("{error:#}").contains("未完成事务"));
        assert!(shared_workspace.join("journal.json").is_file());
        assert_eq!(
            read_instance_manifest(&instance_root).unwrap().isolation,
            IsolationMode::Modded
        );
        fs::remove_dir_all(&shared_workspace).unwrap();

        let private_workspace = instance_root.join(".runtime/.mossbridge-tx/crashed-private");
        fs::create_dir_all(&private_workspace).unwrap();
        fs::write(private_workspace.join("journal.json"), b"{broken").unwrap();
        assert!(manager.active_view().unwrap().isolation_options.is_empty());
        let error = manager
            .update_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap_err();
        assert!(format!("{error:#}").contains("未完成事务"));
        assert!(private_workspace.join("journal.json").is_file());
        fs::remove_dir_all(&private_workspace).unwrap();

        let full = manager
            .update_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap();
        assert_eq!(full.isolation, IsolationMode::Full);
    }

    #[test]
    fn isolation_switch_rejects_corrupted_manifest_without_overwriting_it() {
        let temporary = TemporaryDirectory::new("isolation-corrupt-manifest");
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("损坏清单", "corrupt.example.com:25565"))
            .unwrap();
        let instance_root = instance_dir(&manager, &created.id);
        let manifest_path = instance_root.join(INSTANCE_MANIFEST_RELATIVE_PATH);
        let corrupted = b"{not valid manifest".as_slice();
        fs::write(&manifest_path, corrupted).unwrap();

        assert!(manager.active_view().unwrap().isolation_options.is_empty());
        let error = manager
            .update_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("实例清单"));
        assert!(message.contains("损坏"));
        assert_eq!(fs::read(&manifest_path).unwrap(), corrupted);
        assert_eq!(
            manager.active_view().unwrap().isolation,
            IsolationMode::Modded
        );
    }

    #[test]
    fn default_instance_manifest_is_repaired_to_shared() {
        let temporary = TemporaryDirectory::new("default-shared-manifest");
        let install_root = temporary.install_root();
        initialize_used_legacy_default(&install_root);
        let manager = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        drop(manager);
        let manifest_path = install_root.join(INSTANCE_MANIFEST_RELATIVE_PATH);
        let mut manifest = read_instance_manifest(&install_root).unwrap();
        manifest.isolation = IsolationMode::Modded;
        write_instance_manifest(&install_root, &manifest).unwrap();

        let reloaded = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let default = reloaded
            .list()
            .instances
            .into_iter()
            .find(|instance| instance.id == "default")
            .expect("default instance");
        assert_eq!(default.isolation, IsolationMode::Shared);
        assert_eq!(
            read_instance_manifest(&install_root).unwrap().isolation,
            IsolationMode::Shared
        );
        assert!(manifest_path.is_file());
    }

    #[test]
    fn manifest_settings_are_authoritative_over_stale_index_fields() {
        let temporary = TemporaryDirectory::new("manifest-authority");
        let install_root = temporary.install_root();
        let mut manager =
            InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("索引旧名字", "index.example.com:25565"))
            .unwrap();
        let root = instance_dir(&manager, &created.id);
        let index = manager
            .store
            .instances
            .iter_mut()
            .find(|instance| instance.id == created.id)
            .unwrap();
        index.name = "索引旧名字".to_string();
        index.server = "index.example.com:25565".to_string();
        index.auto_join = true;
        manager.persist().unwrap();

        let mut manifest = read_instance_manifest(&root).unwrap();
        manifest.name = "Manifest 名字".to_string();
        manifest.server = "manifest.example.com:25566".to_string();
        manifest.auto_join = false;
        manifest.memory_mb = 6144;
        manifest.jvm_args = vec!["-XX:+UseG1GC".to_string()];
        manifest.game_args = vec!["--demo".to_string()];
        manifest.isolation = IsolationMode::Full;
        manifest.account = Some("server:https://accounts.example.com".to_string());
        manifest.java = InstanceJavaConfig {
            path: Some("C:\\Java\\bin\\java.exe".to_string()),
            major: Some(21),
        };
        write_instance_manifest(&root, &manifest).unwrap();
        drop(manager);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        let view = reloaded
            .list()
            .instances
            .into_iter()
            .find(|instance| instance.id == created.id)
            .unwrap();
        assert_eq!(view.name, "Manifest 名字");
        assert_eq!(view.server, "manifest.example.com:25566");
        assert!(!view.auto_join);
        assert_eq!(view.memory_mb, 6144);
        assert_eq!(view.jvm_args, vec!["-XX:+UseG1GC"]);
        assert_eq!(view.game_args, vec!["--demo"]);
        assert_eq!(view.isolation, IsolationMode::Full);
        assert_eq!(
            view.account.as_deref(),
            Some("server:https://accounts.example.com")
        );
        assert_eq!(view.java.major, Some(21));
        let index = read_store(&temporary.0.join("instances.json"))
            .unwrap()
            .unwrap()
            .instances
            .into_iter()
            .find(|instance| instance.id == created.id)
            .unwrap();
        assert_eq!(index.name, "Manifest 名字");
        assert_eq!(index.server, "manifest.example.com:25566");
        assert!(!index.auto_join);
    }

    #[cfg(windows)]
    fn create_directory_junction(link: &Path, target: &Path) -> bool {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .status()
            .is_ok_and(|status| status.success())
    }

    #[cfg(windows)]
    #[test]
    fn linked_instance_directories_are_not_scanned_or_deleted() {
        let temporary = TemporaryDirectory::new("manifest-junction");
        let install_root = temporary.install_root();
        let manager = InstanceManager::load(install_root.clone(), DEFAULT_SERVER_ADDRESS).unwrap();
        let instances_root = temporary.0.join("instances");
        let outside = temporary.0.join("outside-target");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("sentinel.txt"), b"keep").unwrap();
        fs::create_dir_all(outside.join(PACK_INSTALL_STATE_DIR)).unwrap();
        fs::write(
            outside
                .join(PACK_INSTALL_STATE_DIR)
                .join(PACK_INSTALL_PENDING_FILE),
            b"linked-instance",
        )
        .unwrap();
        write_instance_manifest(
            &outside,
            &InstanceManifest::new(
                "linked-instance",
                "不应接管",
                "1.21.1",
                "linked.example.com:25565",
            ),
        )
        .unwrap();
        let link = instances_root.join("linked-directory");
        if !create_directory_junction(&link, &outside) {
            eprintln!("skipping junction test: could not create a directory junction");
            return;
        }
        drop(manager);

        let reloaded = InstanceManager::load(install_root, DEFAULT_SERVER_ADDRESS).unwrap();
        assert!(
            reloaded
                .list()
                .instances
                .iter()
                .all(|instance| instance.id != "linked-instance")
        );
        let error =
            super::quarantine_and_remove_instance_dir(&instances_root, "linked-instance", &link)
                .expect_err("a junction must not be quarantined");
        assert!(
            format!("{error:#}").contains("重解析点"),
            "unexpected error: {error:#}"
        );
        assert!(outside.join("sentinel.txt").is_file());
        assert!(
            outside
                .join(PACK_INSTALL_STATE_DIR)
                .join(PACK_INSTALL_PENDING_FILE)
                .is_file(),
            "recovery must not follow a junction into its target"
        );
    }

    #[cfg(windows)]
    #[test]
    fn isolation_switch_rejects_reparse_point_runtime_directory() {
        let temporary = TemporaryDirectory::new("isolation-runtime-junction");
        let mut manager =
            InstanceManager::load(temporary.install_root(), DEFAULT_SERVER_ADDRESS).unwrap();
        let created = manager
            .create(&request("重解析点", "junction.example.com:25565"))
            .unwrap();
        let instance_root = instance_dir(&manager, &created.id);
        let outside = temporary.0.join("outside-runtime");
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("sentinel.txt"), b"keep").unwrap();
        let runtime_link = instance_root.join(".runtime");
        if !create_directory_junction(&runtime_link, &outside) {
            eprintln!("skipping isolation junction test: could not create a directory junction");
            return;
        }

        assert!(manager.active_view().unwrap().isolation_options.is_empty());
        let error = manager
            .update_isolation(&created.id, IsolationMode::Modded, IsolationMode::Full)
            .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("重解析点") || message.contains("符号链接"));
        assert_eq!(
            read_instance_manifest(&instance_root).unwrap().isolation,
            IsolationMode::Modded
        );
        assert_eq!(fs::read(outside.join("sentinel.txt")).unwrap(), b"keep");
        fs::remove_dir(&runtime_link).unwrap();
    }
}
