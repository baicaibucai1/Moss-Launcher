use crate::download;
use crate::paths;
use crate::task::CancelToken;
use crate::transaction::FileTransaction;
use anyhow::{Context, Result, bail};
use mossbridge_protocol::validate_relative_path;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const MANAGED_FILES_SCHEMA_VERSION: u32 = 2;
const LEGACY_MANAGED_FILES_SCHEMA_VERSION: u32 = 1;
pub const MANAGED_FILES_DIR: &str = ".mossbridge";
pub const MANAGED_FILES_FILE: &str = "managed-files.json";
pub const MANAGED_FILES_RELATIVE_PATH: &str = ".mossbridge/managed-files.json";
pub const DEFAULT_PROTECTED_PREFIXES: &[&str] = &[
    "config",
    "defaultconfigs",
    "resourcepacks",
    "screenshots",
    "logs",
    "saves",
];

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum FileProtection {
    #[default]
    Managed,
    UserData,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedFileRecord {
    pub relative_path: String,
    pub source: String,
    pub owner: String,
    pub expected_sha256: String,
    pub applied_sha256: String,
    pub updated_at: u64,
    #[serde(default)]
    pub protection: FileProtection,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManagedFileStore {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub updated_at: u64,
    #[serde(default)]
    pub files: Vec<ManagedFileRecord>,
}

impl Default for ManagedFileStore {
    fn default() -> Self {
        Self {
            schema_version: MANAGED_FILES_SCHEMA_VERSION,
            revision: 0,
            updated_at: 0,
            files: Vec::new(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ManagedFileLoad {
    pub store: ManagedFileStore,
    pub recovered_from: Option<PathBuf>,
    pub warning: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DesiredManagedFile {
    pub relative_path: String,
    pub source: String,
    pub owner: String,
    pub sha256: Option<String>,
    pub protection: FileProtection,
}

impl DesiredManagedFile {
    pub fn new(
        relative_path: impl Into<String>,
        source: impl Into<String>,
        owner: impl Into<String>,
        sha256: Option<String>,
    ) -> Self {
        Self {
            relative_path: relative_path.into(),
            source: source.into(),
            owner: owner.into(),
            sha256,
            protection: FileProtection::Managed,
        }
    }

    pub fn protected(mut self) -> Self {
        self.protection = FileProtection::UserData;
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum UpdateChange {
    Added,
    Changed,
    Deleted,
    UserModified,
    Extra,
    Conflict,
    Unchanged,
}

#[derive(Clone, Debug)]
pub struct UpdatePlanEntry {
    pub relative_path: String,
    pub change: UpdateChange,
    pub desired: Option<DesiredManagedFile>,
    pub existing: Option<ManagedFileRecord>,
    pub reason: String,
}

#[derive(Clone, Debug, Default)]
pub struct UpdatePlan {
    pub entries: Vec<UpdatePlanEntry>,
}

impl UpdatePlan {
    pub fn should_write(&self, relative_path: &str) -> bool {
        self.entries_for(relative_path).is_some_and(|entry| {
            matches!(entry.change, UpdateChange::Added | UpdateChange::Changed)
        })
    }

    pub fn entries_for(&self, relative_path: &str) -> Option<&UpdatePlanEntry> {
        // build_update_plan sorts once by the ASCII-folded path. Avoid scanning
        // thousands of entries for each archive member and again on validation.
        let index = self
            .entries
            .binary_search_by(|entry| {
                entry
                    .relative_path
                    .bytes()
                    .map(|b| b.to_ascii_lowercase())
                    .cmp(relative_path.bytes().map(|b| b.to_ascii_lowercase()))
            })
            .ok()?;
        self.entries.get(index)
    }

    pub fn count(&self, change: UpdateChange) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.change == change)
            .count()
    }

    pub fn deletions(&self) -> impl Iterator<Item = &UpdatePlanEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.change == UpdateChange::Deleted)
    }

    pub fn protected_or_modified(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| {
                matches!(
                    entry.change,
                    UpdateChange::UserModified | UpdateChange::Extra | UpdateChange::Conflict
                )
            })
            .count()
    }

    /// Revalidate a write against the snapshot used to build the plan.
    ///
    /// Downloads can take a long time. Rechecking the current file immediately
    /// before handing it to the transaction prevents a user edit made after
    /// planning from being silently overwritten or deleted.
    pub fn validate_write(
        &self,
        relative_path: &str,
        root: &Path,
        cancel: &CancelToken,
    ) -> Result<()> {
        let entry = self
            .entries_for(relative_path)
            .with_context(|| format!("file is missing from the update plan: {relative_path}"))?;
        if !matches!(entry.change, UpdateChange::Added | UpdateChange::Changed) {
            bail!("refusing to write {relative_path}: it is no longer an add/change operation");
        }
        validate_mutation_anchor(root, entry, cancel)
    }

    pub fn validate_deletion(
        &self,
        entry: &UpdatePlanEntry,
        root: &Path,
        cancel: &CancelToken,
    ) -> Result<()> {
        if entry.change != UpdateChange::Deleted {
            bail!(
                "refusing to delete {}: it is not a deletion operation",
                entry.relative_path
            );
        }
        validate_mutation_anchor(root, entry, cancel)
    }

    pub fn finalize_store(
        &self,
        root: &Path,
        previous: &ManagedFileStore,
        owner: &str,
        cancel: &CancelToken,
    ) -> Result<ManagedFileStore> {
        self.finalize_with_cache(root, previous, owner, cancel, None)
    }

    pub(crate) fn finalize_with_cache(
        &self,
        root: &Path,
        previous: &ManagedFileStore,
        owner: &str,
        cancel: &CancelToken,
        mut cache: Option<&mut crate::integrity::IntegrityCache>,
    ) -> Result<ManagedFileStore> {
        let mut files = previous
            .files
            .iter()
            .map(|record| (record.relative_path.to_ascii_lowercase(), record.clone()))
            .collect::<BTreeMap<_, _>>();

        // Even a comparison cache hit needs a fresh digest before commit.
        // Workers only inspect files. Ledger and cache mutations stay serial.
        let verify = |_: &mut (), entry: &UpdatePlanEntry| {
            cancel.check()?;
            if !matches!(
                entry.change,
                UpdateChange::Added | UpdateChange::Changed | UpdateChange::Unchanged
            ) || (entry.change == UpdateChange::Unchanged && entry.existing.is_none())
            {
                return Ok(None);
            }
            let desired = entry
                .desired
                .as_ref()
                .context("update plan entry is missing its desired file")?;
            if !desired.owner.eq_ignore_ascii_case(owner) {
                return Ok(None);
            }
            let destination = paths::safe_destination_for_inspection(root, &entry.relative_path)?;
            let metadata = fs::symlink_metadata(&destination)
                .with_context(|| format!("inspect managed file {}", destination.display()))?;
            if !metadata.is_file() || paths::is_link_or_reparse(&metadata) {
                bail!(
                    "managed file is not a regular file: {}",
                    destination.display()
                );
            }
            let actual = download::hash_file_sha256_with_cancel(&destination, cancel)?;
            if let Some(expected) = desired.sha256.as_deref()
                && !actual.eq_ignore_ascii_case(expected)
            {
                bail!(
                    "managed file digest mismatch for {}: expected {}, got {}",
                    destination.display(),
                    expected,
                    actual
                );
            }
            Ok(Some((metadata, actual)))
        };
        let checks = if cache.is_some() {
            crate::integrity::ordered_file_checks(&self.entries, || (), verify)?
        } else {
            self.entries
                .iter()
                .map(|entry| verify(&mut (), entry))
                .collect::<Result<Vec<_>>>()?
        };
        for (entry, checked) in self.entries.iter().zip(checks) {
            if let Some((metadata, actual)) = checked {
                let desired = entry.desired.as_ref().context("missing desired file")?;
                if let Some(cache) = cache.as_deref_mut() {
                    cache.remember(&entry.relative_path, &metadata, &actual);
                }
                files.insert(
                    entry.relative_path.to_ascii_lowercase(),
                    ManagedFileRecord {
                        relative_path: entry.relative_path.clone(),
                        source: desired.source.clone(),
                        owner: desired.owner.clone(),
                        expected_sha256: desired.sha256.clone().unwrap_or_else(|| actual.clone()),
                        applied_sha256: actual,
                        updated_at: unix_seconds(),
                        protection: desired.protection,
                    },
                );
            } else if entry.change == UpdateChange::Deleted
                && entry
                    .existing
                    .as_ref()
                    .is_some_and(|existing| existing.owner.eq_ignore_ascii_case(owner))
            {
                files.remove(&entry.relative_path.to_ascii_lowercase());
            }
        }

        let mut files = files.into_values().collect::<Vec<_>>();
        files.sort_by_key(|record| record.relative_path.to_ascii_lowercase());
        Ok(ManagedFileStore {
            schema_version: MANAGED_FILES_SCHEMA_VERSION,
            revision: previous.revision,
            updated_at: previous.updated_at,
            files,
        })
    }
}

fn validate_mutation_anchor(
    root: &Path,
    entry: &UpdatePlanEntry,
    cancel: &CancelToken,
) -> Result<()> {
    let destination = paths::safe_destination_for_inspection(root, &entry.relative_path)?;
    let metadata = match fs::symlink_metadata(&destination) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("inspect managed file {}", destination.display()));
        }
    };

    match entry.change {
        UpdateChange::Added => {
            if metadata.is_some() {
                bail!(
                    "managed file appeared after the update plan was created: {}",
                    destination.display()
                );
            }
        }
        UpdateChange::Changed => {
            let existing = entry.existing.as_ref().with_context(|| {
                format!(
                    "changed file has no previous ownership snapshot: {}",
                    entry.relative_path
                )
            })?;
            let metadata = metadata.with_context(|| {
                format!(
                    "managed file disappeared after the update plan was created: {}",
                    destination.display()
                )
            })?;
            if !metadata.is_file() || paths::is_link_or_reparse(&metadata) {
                bail!(
                    "managed file is no longer a regular file: {}",
                    destination.display()
                );
            }
            let actual = download::hash_file_sha256_with_cancel(&destination, cancel)?;
            if !actual.eq_ignore_ascii_case(&existing.applied_sha256) {
                bail!(
                    "managed file changed after the update plan was created: {}",
                    destination.display()
                );
            }
        }
        UpdateChange::Deleted => {
            let Some(metadata) = metadata else {
                return Ok(());
            };
            let existing = entry.existing.as_ref().with_context(|| {
                format!(
                    "deleted file has no previous ownership snapshot: {}",
                    entry.relative_path
                )
            })?;
            if !metadata.is_file() || paths::is_link_or_reparse(&metadata) {
                bail!(
                    "managed file is no longer a regular file: {}",
                    destination.display()
                );
            }
            let actual = download::hash_file_sha256_with_cancel(&destination, cancel)?;
            if !actual.eq_ignore_ascii_case(&existing.applied_sha256) {
                bail!(
                    "managed file changed after the update plan was created: {}",
                    destination.display()
                );
            }
        }
        UpdateChange::UserModified
        | UpdateChange::Extra
        | UpdateChange::Conflict
        | UpdateChange::Unchanged => {
            bail!(
                "refusing to mutate {}: plan state does not permit a write or deletion",
                entry.relative_path
            );
        }
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct UpdateOptions {
    pub protect_user_data: bool,
    pub protected_prefixes: Vec<String>,
    pub allow_unowned_overwrite: bool,
}

impl Default for UpdateOptions {
    fn default() -> Self {
        Self {
            protect_user_data: true,
            protected_prefixes: DEFAULT_PROTECTED_PREFIXES
                .iter()
                .map(|prefix| (*prefix).to_string())
                .collect(),
            allow_unowned_overwrite: false,
        }
    }
}

impl ManagedFileStore {
    pub fn load(root: &Path) -> Result<Self> {
        Self::read_store(root, true)
    }

    /// For previews. Interpret legacy owners in memory without persisting a
    /// migration, repairing a damaged file or creating missing directories.
    pub fn snapshot(root: &Path) -> Result<Self> {
        paths::safe_destination_for_inspection(root, MANAGED_FILES_RELATIVE_PATH)?;
        Self::read_store(root, false)
    }

    fn read_store(root: &Path, persist_migration: bool) -> Result<Self> {
        let path = managed_files_path(root)?;
        let metadata = match fs::symlink_metadata(&path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect managed file store {}", path.display()));
            }
        };
        if paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
            bail!(
                "managed file store is not a regular file: {}",
                path.display()
            );
        }
        let bytes = fs::read(&path)
            .with_context(|| format!("read managed file store {}", path.display()))?;
        let mut store: Self = serde_json::from_slice(&bytes)
            .with_context(|| format!("parse managed file store {}", path.display()))?;
        let migrated = store.migrate_legacy_owners();
        store.validate()?;
        if migrated && persist_migration {
            write_store(root, &store).with_context(|| {
                format!("persist migrated managed file store {}", path.display())
            })?;
        }
        Ok(store)
    }

    pub fn load_or_recover(root: &Path) -> Result<ManagedFileLoad> {
        match Self::load(root) {
            Ok(store) => Ok(ManagedFileLoad {
                store,
                recovered_from: None,
                warning: None,
            }),
            Err(error) => {
                let path = managed_files_path(root)?;
                let metadata = match fs::symlink_metadata(&path) {
                    Ok(metadata) => Some(metadata),
                    Err(metadata_error)
                        if metadata_error.kind() == std::io::ErrorKind::NotFound =>
                    {
                        None
                    }
                    Err(metadata_error) => {
                        return Err(metadata_error)
                            .with_context(|| format!("inspect {}", path.display()));
                    }
                };
                let Some(metadata) = metadata else {
                    return Err(error);
                };
                if paths::is_link_or_reparse(&metadata) || !metadata.is_file() {
                    return Err(error);
                }
                let backup = path.with_extension(format!("json.corrupt-{}", unix_nanos()));
                match fs::rename(&path, &backup) {
                    Ok(()) => {}
                    Err(rename_error) => {
                        fs::copy(&path, &backup).with_context(|| {
                            format!(
                                "back up corrupt managed file store {} to {} after rename failed: {rename_error}",
                                path.display(),
                                backup.display()
                            )
                        })?;
                        fs::remove_file(&path).with_context(|| {
                            format!("remove corrupt managed file store {}", path.display())
                        })?;
                    }
                }
                Ok(ManagedFileLoad {
                    store: Self::default(),
                    recovered_from: Some(backup.clone()),
                    warning: Some(format!(
                        "managed file store was unreadable ({error:#}); backed up to {} and treated as empty",
                        backup.display()
                    )),
                })
            }
        }
    }

    pub fn persist(&mut self, root: &Path) -> Result<u64> {
        self.schema_version = MANAGED_FILES_SCHEMA_VERSION;
        self.revision = self.revision.saturating_add(1);
        self.updated_at = unix_seconds();
        write_store(root, self)?;
        Ok(self.revision)
    }

    pub fn persist_in_transaction(
        &mut self,
        root: &Path,
        transaction: &mut FileTransaction,
    ) -> Result<u64> {
        self.schema_version = MANAGED_FILES_SCHEMA_VERSION;
        self.revision = self.revision.saturating_add(1);
        self.updated_at = unix_seconds();
        let destination = paths::safe_destination(root, MANAGED_FILES_RELATIVE_PATH)?;
        transaction.prepare_path(&destination)?;
        write_store_to(root, self, &destination)?;
        Ok(self.revision)
    }

    pub fn validate(&self) -> Result<()> {
        if self.schema_version != MANAGED_FILES_SCHEMA_VERSION {
            bail!(
                "unsupported managed file schema version {}; expected {}",
                self.schema_version,
                MANAGED_FILES_SCHEMA_VERSION
            );
        }
        let mut seen = HashSet::new();
        for record in &self.files {
            validate_relative_path(&record.relative_path, "受管理文件", false)?;
            paths::ensure_managed_path_allowed(&record.relative_path, "受管理文件")?;
            if !seen.insert(record.relative_path.to_ascii_lowercase()) {
                bail!(
                    "managed file store contains a case-insensitive duplicate: {}",
                    record.relative_path
                );
            }
            if record.source.trim().is_empty() || record.owner.trim().is_empty() {
                bail!(
                    "managed file record has no source or owner: {}",
                    record.relative_path
                );
            }
            if !is_sha256(&record.expected_sha256) || !is_sha256(&record.applied_sha256) {
                bail!(
                    "managed file record has an invalid SHA-256: {}",
                    record.relative_path
                );
            }
        }
        Ok(())
    }

    /// Converts the pre-stable `pack:<display name>` owner format into a
    /// protected legacy namespace. This is deliberately one-way and
    /// idempotent: an old record can never be silently transferred to a new
    /// source just because its display name happens to match.
    pub fn migrate_legacy_owners(&mut self) -> bool {
        if self.schema_version != LEGACY_MANAGED_FILES_SCHEMA_VERSION {
            return false;
        }
        for record in &mut self.files {
            let owner = record.owner.trim();
            if !owner.starts_with("pack:") || owner.starts_with("pack:legacy:") {
                continue;
            }
            let suffix = owner.trim_start_matches("pack:").trim();
            if suffix.is_empty() {
                continue;
            }
            let token = if suffix.len() <= 96
                && suffix.bytes().all(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b':')
                }) {
                suffix.to_ascii_lowercase()
            } else {
                hex::encode(Sha256::digest(suffix.as_bytes()))
            };
            let migrated_owner = format!("pack:legacy:{token}");
            if record.owner != migrated_owner {
                record.owner = migrated_owner;
            }
        }
        self.schema_version = MANAGED_FILES_SCHEMA_VERSION;
        true
    }
}

pub fn build_update_plan(
    root: &Path,
    store: &ManagedFileStore,
    desired: &[DesiredManagedFile],
    options: &UpdateOptions,
    owner: &str,
    cancel: &CancelToken,
) -> Result<UpdatePlan> {
    build_update_plan_cached(root, store, desired, options, owner, cancel, None)
}

pub(crate) fn build_update_plan_cached(
    root: &Path,
    store: &ManagedFileStore,
    desired: &[DesiredManagedFile],
    options: &UpdateOptions,
    owner: &str,
    cancel: &CancelToken,
    mut cache: Option<(&crate::integrity::IntegrityCache, &mut u64)>,
) -> Result<UpdatePlan> {
    store.validate()?;
    validate_desired(desired)?;

    let existing = store
        .files
        .iter()
        .map(|record| (record.relative_path.to_ascii_lowercase(), record))
        .collect::<BTreeMap<_, _>>();
    let desired_paths = desired
        .iter()
        .map(|file| file.relative_path.to_ascii_lowercase())
        .collect::<HashSet<_>>();
    let mut entries = Vec::with_capacity(desired.len() + store.files.len());

    for file in desired {
        cancel.check()?;
        validate_relative_path(&file.relative_path, "受管理文件", false)?;
        paths::ensure_managed_path_allowed(&file.relative_path, "受管理文件")?;
        if !file.owner.eq_ignore_ascii_case(owner) {
            bail!(
                "受管理文件所有者不匹配：{}（期望 {}，实际 {}）",
                file.relative_path,
                owner,
                file.owner
            );
        }
        if let Some(expected) = file.sha256.as_deref()
            && !is_sha256(expected)
        {
            bail!(
                "managed file has an invalid SHA-256: {}",
                file.relative_path
            );
        }
        let destination = paths::safe_destination_for_inspection(root, &file.relative_path)?;
        let metadata = match fs::symlink_metadata(&destination) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect managed file {}", destination.display()));
            }
        };
        let record = existing
            .get(&file.relative_path.to_ascii_lowercase())
            .copied()
            .cloned();
        let protected = file.protection == FileProtection::UserData
            || (options.protect_user_data
                && is_protected_path(&file.relative_path, &options.protected_prefixes));
        let owned_by_another = record
            .as_ref()
            .is_some_and(|existing| !existing.owner.eq_ignore_ascii_case(&file.owner));

        let (change, reason) = if owned_by_another {
            (
                UpdateChange::Conflict,
                "file is already managed by another owner".to_string(),
            )
        } else {
            match metadata {
                None => (UpdateChange::Added, "file is missing".to_string()),
                Some(metadata) if paths::is_link_or_reparse(&metadata) || !metadata.is_file() => (
                    UpdateChange::Conflict,
                    "destination is not a regular file".to_string(),
                ),
                Some(metadata) => {
                    // A cache hit may only skip the comparison of an unchanged
                    // owned file. Never use it to authorize replacement or deletion.
                    let actual = if let Some((cache, hits)) = cache.as_mut()
                        && let Some(old) = record.as_ref()
                        && let Some(expected) = file.sha256.as_deref()
                        && old.applied_sha256.eq_ignore_ascii_case(expected)
                        && old.expected_sha256.eq_ignore_ascii_case(expected)
                        && cache
                            .matching_record(&file.relative_path, &metadata)
                            .is_some_and(|r| r.sha256.eq_ignore_ascii_case(expected))
                    {
                        **hits += 1;
                        expected.to_owned()
                    } else {
                        download::hash_file_sha256_with_cancel(&destination, cancel)?
                    };
                    let matches_desired = file
                        .sha256
                        .as_deref()
                        .is_some_and(|expected| actual.eq_ignore_ascii_case(expected));
                    if matches_desired && record.is_none() {
                        (
                            UpdateChange::Unchanged,
                            "existing unowned file already matches the requested content"
                                .to_string(),
                        )
                    } else if protected && !matches_desired {
                        (
                            UpdateChange::UserModified,
                            "existing user-data file is protected".to_string(),
                        )
                    } else {
                        match record.as_ref() {
                        Some(record) => {
                            let unchanged = actual.eq_ignore_ascii_case(&record.applied_sha256)
                                && file.sha256.as_deref().is_some_and(|expected| {
                                    expected.eq_ignore_ascii_case(&record.expected_sha256)
                                });
                            if unchanged {
                                (UpdateChange::Unchanged, "file already matches".to_string())
                            } else if actual.eq_ignore_ascii_case(&record.applied_sha256) {
                                (UpdateChange::Changed, "file is launcher-managed and unchanged since the last application".to_string())
                            } else if file
                                .sha256
                                .as_deref()
                                .is_some_and(|expected| actual.eq_ignore_ascii_case(expected))
                            {
                                (UpdateChange::Unchanged, "file content already matches".to_string())
                            } else {
                                (
                                    UpdateChange::UserModified,
                                    "file differs from the last launcher-applied digest".to_string(),
                                )
                            }
                        }
                        None if options.allow_unowned_overwrite => (
                            UpdateChange::Changed,
                            "existing file is requested by the authoritative source and will be adopted".to_string(),
                        ),
                        None => (
                            UpdateChange::Conflict,
                            "unknown existing file would be replaced".to_string(),
                        ),
                    }
                    }
                }
            }
        };
        entries.push(UpdatePlanEntry {
            relative_path: file.relative_path.clone(),
            change,
            desired: Some(file.clone()),
            existing: record,
            reason,
        });
    }

    for record in &store.files {
        cancel.check()?;
        if desired_paths.contains(&record.relative_path.to_ascii_lowercase()) {
            continue;
        }
        if !record.owner.eq_ignore_ascii_case(owner) {
            entries.push(UpdatePlanEntry {
                relative_path: record.relative_path.clone(),
                change: UpdateChange::Extra,
                desired: None,
                existing: Some(record.clone()),
                reason: "file belongs to another owner".to_string(),
            });
            continue;
        }
        let destination = paths::safe_destination_for_inspection(root, &record.relative_path)?;
        let metadata = match fs::symlink_metadata(&destination) {
            Ok(metadata) => Some(metadata),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect managed file {}", destination.display()));
            }
        };
        let (change, reason) = match metadata {
            None => (UpdateChange::Deleted, "file is already missing".to_string()),
            Some(metadata) if paths::is_link_or_reparse(&metadata) || !metadata.is_file() => (
                UpdateChange::Conflict,
                "managed path is no longer a regular file".to_string(),
            ),
            Some(_)
                if options.protect_user_data
                    && is_protected_path(&record.relative_path, &options.protected_prefixes) =>
            {
                (
                    UpdateChange::UserModified,
                    "file is in a protected user-data directory".to_string(),
                )
            }
            Some(_) => {
                let actual = download::hash_file_sha256_with_cancel(&destination, cancel)?;
                if actual.eq_ignore_ascii_case(&record.applied_sha256) {
                    (
                        UpdateChange::Deleted,
                        "managed file was removed from the desired set".to_string(),
                    )
                } else {
                    (
                        UpdateChange::UserModified,
                        "file changed since the launcher last applied it".to_string(),
                    )
                }
            }
        };
        entries.push(UpdatePlanEntry {
            relative_path: record.relative_path.clone(),
            change,
            desired: None,
            existing: Some(record.clone()),
            reason,
        });
    }

    entries.sort_by_cached_key(|entry| entry.relative_path.to_ascii_lowercase());
    Ok(UpdatePlan { entries })
}

fn validate_desired(desired: &[DesiredManagedFile]) -> Result<()> {
    let mut paths = HashSet::new();
    for file in desired {
        validate_relative_path(&file.relative_path, "受管理文件", false)?;
        paths::ensure_managed_path_allowed(&file.relative_path, "受管理文件")?;
        if file.source.trim().is_empty() || file.owner.trim().is_empty() {
            bail!("受管理文件缺少来源或所有者：{}", file.relative_path);
        }
        if let Some(expected) = file.sha256.as_deref()
            && !is_sha256(expected)
        {
            bail!("受管理文件 SHA-256 无效：{}", file.relative_path);
        }
        if !paths.insert(file.relative_path.to_ascii_lowercase()) {
            bail!("受管理文件路径重复：{}", file.relative_path);
        }
    }
    for path in &paths {
        for (index, _) in path.match_indices('/') {
            if paths.contains(&path[..index]) {
                bail!("受管理文件路径同时作为文件和目录：{path}");
            }
        }
    }
    Ok(())
}

fn is_protected_path(relative_path: &str, prefixes: &[String]) -> bool {
    let normalized = relative_path.replace('\\', "/").to_ascii_lowercase();
    prefixes.iter().any(|prefix| {
        let prefix = prefix
            .trim_matches('/')
            .replace('\\', "/")
            .to_ascii_lowercase();
        normalized == prefix || normalized.starts_with(&format!("{prefix}/"))
    })
}

pub fn is_sha256(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn managed_files_path(root: &Path) -> Result<PathBuf> {
    if !root.is_absolute() {
        bail!("managed file root must be absolute: {}", root.display());
    }
    let mut current = root.to_path_buf();
    for segment in MANAGED_FILES_RELATIVE_PATH.split('/') {
        current.push(segment);
        match fs::symlink_metadata(&current) {
            Ok(metadata) if paths::is_link_or_reparse(&metadata) => {
                bail!(
                    "managed file path contains a link or reparse point: {}",
                    current.display()
                );
            }
            Ok(metadata)
                if current.file_name().and_then(|name| name.to_str())
                    == Some(MANAGED_FILES_FILE)
                    && !metadata.is_file() =>
            {
                bail!(
                    "managed file store is not a regular file: {}",
                    current.display()
                );
            }
            Ok(metadata)
                if !metadata.is_dir()
                    && current.file_name().and_then(|name| name.to_str())
                        != Some(MANAGED_FILES_FILE) =>
            {
                bail!(
                    "managed file path parent is not a directory: {}",
                    current.display()
                );
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("inspect managed file path {}", current.display()));
            }
        }
    }
    Ok(current)
}

fn write_store(root: &Path, store: &ManagedFileStore) -> Result<()> {
    let destination = paths::safe_destination(root, MANAGED_FILES_RELATIVE_PATH)?;
    write_store_to(root, store, &destination)
}

fn write_store_to(root: &Path, store: &ManagedFileStore, destination: &Path) -> Result<()> {
    if !destination.starts_with(root) {
        bail!(
            "managed file store escapes its root: {}",
            destination.display()
        );
    }
    let bytes = serde_json::to_vec_pretty(store).context("serialize managed file store")?;
    let parent = destination
        .parent()
        .context("managed file store has no parent")?;
    let temporary = parent.join(format!(
        ".{MANAGED_FILES_FILE}.tmp-{}-{}",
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
        fs::rename(&temporary, destination).with_context(|| {
            format!("move {} to {}", temporary.display(), destination.display())
        })?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn default_schema_version() -> u32 {
    MANAGED_FILES_SCHEMA_VERSION
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        DesiredManagedFile, FileProtection, LEGACY_MANAGED_FILES_SCHEMA_VERSION,
        MANAGED_FILES_RELATIVE_PATH, MANAGED_FILES_SCHEMA_VERSION, ManagedFileStore, UpdateChange,
        UpdateOptions, build_update_plan, write_store,
    };
    use crate::download;
    use crate::task::CancelToken;
    use crate::transaction::FileTransaction;
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mossbridge-ownership-{label}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write(root: &std::path::Path, relative: &str, bytes: &[u8]) -> String {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, bytes).unwrap();
        download::hash_file_sha256(&path).unwrap()
    }

    fn record(relative: &str, source: &str, owner: &str, hash: &str) -> super::ManagedFileRecord {
        super::ManagedFileRecord {
            relative_path: relative.to_string(),
            source: source.to_string(),
            owner: owner.to_string(),
            expected_sha256: hash.to_string(),
            applied_sha256: hash.to_string(),
            updated_at: 1,
            protection: FileProtection::Managed,
        }
    }

    #[test]
    fn added_and_changed_files_follow_the_plan() {
        let temp = TemporaryDirectory::new("add-change");
        let root = &temp.0;
        let old_hash = write(root, "mods/example.jar", b"old");
        let store = ManagedFileStore {
            files: vec![record("mods/example.jar", "pack:test", "pack", &old_hash)],
            ..ManagedFileStore::default()
        };
        let new_hash = download::hash_file_sha256(&{
            let path = root.join("desired.jar");
            fs::write(&path, b"new").unwrap();
            path
        })
        .unwrap();
        let desired = vec![
            DesiredManagedFile::new(
                "mods/example.jar",
                "pack:test",
                "pack",
                Some(new_hash.clone()),
            ),
            DesiredManagedFile::new("mods/added.jar", "pack:test", "pack", Some(new_hash)),
        ];

        let plan = build_update_plan(
            root,
            &store,
            &desired,
            &UpdateOptions::default(),
            "pack",
            &CancelToken::new(),
        )
        .unwrap();

        assert_eq!(
            plan.entries_for("mods/example.jar").unwrap().change,
            UpdateChange::Changed
        );
        assert_eq!(
            plan.entries_for("mods/added.jar").unwrap().change,
            UpdateChange::Added
        );
    }

    #[test]
    fn changing_a_file_after_planning_blocks_the_overwrite() {
        let temp = TemporaryDirectory::new("write-toctou");
        let root = &temp.0;
        let old_hash = write(root, "mods/example.jar", b"old");
        let store = ManagedFileStore {
            files: vec![record("mods/example.jar", "pack:test", "pack", &old_hash)],
            ..ManagedFileStore::default()
        };
        let desired = vec![DesiredManagedFile::new(
            "mods/example.jar",
            "pack:test",
            "pack",
            Some("0".repeat(64)),
        )];
        let plan = build_update_plan(
            root,
            &store,
            &desired,
            &UpdateOptions::default(),
            "pack",
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(
            plan.entries_for("mods/example.jar").unwrap().change,
            UpdateChange::Changed
        );

        fs::write(root.join("mods/example.jar"), b"edited during download").unwrap();
        let error = plan
            .validate_write("mods/example.jar", root, &CancelToken::new())
            .expect_err("concurrent edit must block the write");
        assert!(format!("{error:#}").contains("changed after the update plan"));
        assert_eq!(
            fs::read(root.join("mods/example.jar")).unwrap(),
            b"edited during download"
        );
    }

    #[test]
    fn a_file_that_appears_after_planning_blocks_the_add() {
        let temp = TemporaryDirectory::new("add-toctou");
        let root = &temp.0;
        let desired = vec![DesiredManagedFile::new(
            "mods/new.jar",
            "pack:test",
            "pack",
            Some("0".repeat(64)),
        )];
        let plan = build_update_plan(
            root,
            &ManagedFileStore::default(),
            &desired,
            &UpdateOptions::default(),
            "pack",
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(
            plan.entries_for("mods/new.jar").unwrap().change,
            UpdateChange::Added
        );

        fs::create_dir_all(root.join("mods")).unwrap();
        fs::write(root.join("mods/new.jar"), b"user file").unwrap();
        let error = plan
            .validate_write("mods/new.jar", root, &CancelToken::new())
            .expect_err("new user file must block the add");
        assert!(format!("{error:#}").contains("appeared after the update plan"));
        assert_eq!(fs::read(root.join("mods/new.jar")).unwrap(), b"user file");
    }

    #[test]
    fn changing_a_file_after_planning_blocks_the_deletion() {
        let temp = TemporaryDirectory::new("delete-toctou");
        let root = &temp.0;
        let applied = write(root, "mods/removed.jar", b"managed");
        let store = ManagedFileStore {
            files: vec![record("mods/removed.jar", "pack:test", "pack", &applied)],
            ..ManagedFileStore::default()
        };
        let plan = build_update_plan(
            root,
            &store,
            &[],
            &UpdateOptions::default(),
            "pack",
            &CancelToken::new(),
        )
        .unwrap();
        let entry = plan.entries_for("mods/removed.jar").unwrap().clone();
        assert_eq!(entry.change, UpdateChange::Deleted);

        fs::write(root.join("mods/removed.jar"), b"edited after plan").unwrap();
        let error = plan
            .validate_deletion(&entry, root, &CancelToken::new())
            .expect_err("concurrent edit must block the deletion");
        assert!(format!("{error:#}").contains("changed after the update plan"));
        assert_eq!(
            fs::read(root.join("mods/removed.jar")).unwrap(),
            b"edited after plan"
        );
    }

    #[test]
    fn user_modified_and_unknown_files_are_preserved() {
        let temp = TemporaryDirectory::new("preserve");
        let root = &temp.0;
        let applied = write(root, "mods/managed.jar", b"managed");
        write(root, "mods/managed.jar", b"user changed");
        write(root, "config/example.toml", b"user config");
        write(root, "shaderpacks/extra.zip", b"extra");
        let store = ManagedFileStore {
            files: vec![record("mods/managed.jar", "pack:test", "pack", &applied)],
            ..ManagedFileStore::default()
        };
        let desired = vec![DesiredManagedFile::new(
            "mods/managed.jar",
            "pack:test",
            "pack",
            Some("0".repeat(64)),
        )];

        let plan = build_update_plan(
            root,
            &store,
            &desired,
            &UpdateOptions::default(),
            "pack",
            &CancelToken::new(),
        )
        .unwrap();

        assert_eq!(
            plan.entries_for("mods/managed.jar").unwrap().change,
            UpdateChange::UserModified
        );
        assert!(plan.entries_for("config/example.toml").is_none());
        assert!(plan.entries_for("shaderpacks/extra.zip").is_none());
        assert_eq!(
            fs::read(root.join("mods/managed.jar")).unwrap(),
            b"user changed"
        );
    }

    #[test]
    fn protected_directories_are_kept_and_only_matching_owned_files_are_deleted() {
        let temp = TemporaryDirectory::new("delete");
        let root = &temp.0;
        let managed = write(root, "mods/remove.jar", b"managed");
        let changed = write(root, "mods/keep.jar", b"managed");
        write(root, "mods/keep.jar", b"user change");
        write(root, "config/user.toml", b"config");
        let store = ManagedFileStore {
            files: vec![
                record("mods/remove.jar", "pack:test", "pack", &managed),
                record("mods/keep.jar", "pack:test", "pack", &changed),
                record("config/user.toml", "pack:test", "pack", &changed),
            ],
            ..ManagedFileStore::default()
        };
        let plan = build_update_plan(
            root,
            &store,
            &[],
            &UpdateOptions::default(),
            "pack",
            &CancelToken::new(),
        )
        .unwrap();

        assert_eq!(
            plan.entries_for("mods/remove.jar").unwrap().change,
            UpdateChange::Deleted
        );
        assert_eq!(
            plan.entries_for("mods/keep.jar").unwrap().change,
            UpdateChange::UserModified
        );
        assert_eq!(
            plan.entries_for("config/user.toml").unwrap().change,
            UpdateChange::UserModified
        );
    }

    #[test]
    fn unowned_existing_content_is_a_conflict() {
        let temp = TemporaryDirectory::new("conflict");
        let root = &temp.0;
        write(root, "mods/example.jar", b"unknown");
        let desired = vec![DesiredManagedFile::new(
            "mods/example.jar",
            "pack:test",
            "pack",
            Some("0".repeat(64)),
        )];
        let plan = build_update_plan(
            root,
            &ManagedFileStore::default(),
            &desired,
            &UpdateOptions::default(),
            "pack",
            &CancelToken::new(),
        )
        .unwrap();

        assert_eq!(
            plan.entries_for("mods/example.jar").unwrap().change,
            UpdateChange::Conflict
        );
    }

    #[test]
    fn snapshot_never_writes_migrations_or_recovers_corrupt_metadata() {
        let temp = TemporaryDirectory::new("read-only-snapshot");
        let root = &temp.0;
        assert!(ManagedFileStore::snapshot(root).unwrap().files.is_empty());
        assert!(!root.join(super::MANAGED_FILES_DIR).exists());
        let hash = write(root, "mods/example.jar", b"managed");
        let store = ManagedFileStore {
            schema_version: LEGACY_MANAGED_FILES_SCHEMA_VERSION,
            files: vec![record("mods/example.jar", "old", "pack:Example", &hash)],
            ..ManagedFileStore::default()
        };
        write_store(root, &store).unwrap();
        let path = root.join(MANAGED_FILES_RELATIVE_PATH);
        let original = fs::read(&path).unwrap();
        let snapshot = ManagedFileStore::snapshot(root).unwrap();
        assert_eq!(snapshot.files[0].owner, "pack:legacy:example");
        assert_eq!(fs::read(&path).unwrap(), original);
        fs::write(&path, b"damaged").unwrap();
        assert!(ManagedFileStore::snapshot(root).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"damaged");
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
    }

    #[test]
    fn legacy_pack_owners_are_migrated_once_and_remain_protected() {
        let temp = TemporaryDirectory::new("legacy-migration");
        let root = &temp.0;
        let hash = write(root, "mods/example.jar", b"managed");
        let store = ManagedFileStore {
            schema_version: LEGACY_MANAGED_FILES_SCHEMA_VERSION,
            files: vec![record(
                "mods/example.jar",
                "Modrinth 1.0.0",
                "pack:SharedPack",
                &hash,
            )],
            ..ManagedFileStore::default()
        };
        write_store(root, &store).unwrap();

        let first = ManagedFileStore::load(root).unwrap();
        let second = ManagedFileStore::load(root).unwrap();

        assert_eq!(first.files[0].owner, "pack:legacy:sharedpack");
        assert_eq!(first.files[0].owner, second.files[0].owner);
        assert_eq!(first.files[0].relative_path, "mods/example.jar");
    }

    #[test]
    fn prefix_shaped_legacy_display_owner_is_not_treated_as_a_stable_identity() {
        let temp = TemporaryDirectory::new("legacy-prefix");
        let root = &temp.0;
        let hash = write(root, "mods/example.jar", b"managed");
        let store = ManagedFileStore {
            schema_version: LEGACY_MANAGED_FILES_SCHEMA_VERSION,
            files: vec![record(
                "mods/example.jar",
                "old pack",
                "pack:source:abc",
                &hash,
            )],
            ..ManagedFileStore::default()
        };
        write_store(root, &store).unwrap();

        let migrated = ManagedFileStore::load(root).unwrap();
        assert_eq!(migrated.files[0].owner, "pack:legacy:source:abc");
        assert_eq!(migrated.schema_version, MANAGED_FILES_SCHEMA_VERSION);

        let desired = vec![DesiredManagedFile::new(
            "mods/example.jar",
            "new pack",
            "pack:source:abc",
            Some(hash),
        )];
        let plan = build_update_plan(
            root,
            &migrated,
            &desired,
            &UpdateOptions::default(),
            "pack:source:abc",
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(
            plan.entries_for("mods/example.jar").unwrap().change,
            UpdateChange::Conflict
        );
        let finalized = plan
            .finalize_store(root, &migrated, "pack:source:abc", &CancelToken::new())
            .unwrap();
        assert_eq!(finalized.files[0].owner, "pack:legacy:source:abc");
        assert_eq!(fs::read(root.join("mods/example.jar")).unwrap(), b"managed");
    }

    #[test]
    fn ambiguous_legacy_owner_is_not_transferred_to_a_new_source() {
        let temp = TemporaryDirectory::new("legacy-conflict");
        let root = &temp.0;
        let hash = write(root, "mods/example.jar", b"managed");
        let store = ManagedFileStore {
            files: vec![record(
                "mods/example.jar",
                "Modrinth 1.0.0",
                "pack:legacy:sharedpack",
                &hash,
            )],
            ..ManagedFileStore::default()
        };
        let desired = vec![DesiredManagedFile::new(
            "mods/example.jar",
            "Modrinth 1.0.1",
            "pack:modrinth:project-alpha",
            Some(hash),
        )];

        let plan = build_update_plan(
            root,
            &store,
            &desired,
            &UpdateOptions::default(),
            "pack:modrinth:project-alpha",
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(
            plan.entries_for("mods/example.jar").unwrap().change,
            UpdateChange::Conflict
        );
        let finalized = plan
            .finalize_store(
                root,
                &store,
                "pack:modrinth:project-alpha",
                &CancelToken::new(),
            )
            .unwrap();
        assert_eq!(finalized.files[0].owner, "pack:legacy:sharedpack");
        assert_eq!(fs::read(root.join("mods/example.jar")).unwrap(), b"managed");
    }

    #[test]
    fn another_owners_file_is_not_overwritten_or_taken_over() {
        let temp = TemporaryDirectory::new("other-owner-takeover");
        let root = &temp.0;
        let shared_hash = write(root, "mods/shared.jar", b"same content");
        let store = ManagedFileStore {
            files: vec![record(
                "mods/shared.jar",
                "pack:other",
                "pack:other",
                &shared_hash,
            )],
            ..ManagedFileStore::default()
        };
        let desired = vec![DesiredManagedFile::new(
            "mods/shared.jar",
            "pack:test",
            "pack:test",
            Some(shared_hash.clone()),
        )];

        let plan = build_update_plan(
            root,
            &store,
            &desired,
            &UpdateOptions::default(),
            "pack:test",
            &CancelToken::new(),
        )
        .unwrap();

        assert_eq!(
            plan.entries_for("mods/shared.jar").unwrap().change,
            UpdateChange::Conflict
        );
        let finalized = plan
            .finalize_store(root, &store, "pack:test", &CancelToken::new())
            .unwrap();
        assert_eq!(finalized.files.len(), 1);
        assert_eq!(finalized.files[0].owner, "pack:other");

        fs::write(root.join("mods/shared.jar"), b"different content").unwrap();
        let plan = build_update_plan(
            root,
            &store,
            &desired,
            &UpdateOptions::default(),
            "pack:test",
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(
            plan.entries_for("mods/shared.jar").unwrap().change,
            UpdateChange::Conflict
        );
        assert_eq!(
            fs::read(root.join("mods/shared.jar")).unwrap(),
            b"different content"
        );
    }

    #[test]
    fn matching_unowned_files_are_not_claimed_automatically() {
        let temp = TemporaryDirectory::new("unowned-match");
        let root = &temp.0;
        let hash = write(root, "mods/already-there.jar", b"same content");
        let desired = vec![DesiredManagedFile::new(
            "mods/already-there.jar",
            "pack:test",
            "pack:test",
            Some(hash),
        )];

        let plan = build_update_plan(
            root,
            &ManagedFileStore::default(),
            &desired,
            &UpdateOptions::default(),
            "pack:test",
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(
            plan.entries_for("mods/already-there.jar").unwrap().change,
            UpdateChange::Unchanged
        );

        let finalized = plan
            .finalize_store(
                root,
                &ManagedFileStore::default(),
                "pack:test",
                &CancelToken::new(),
            )
            .unwrap();
        assert!(finalized.files.is_empty());

        let later = build_update_plan(
            root,
            &finalized,
            &[],
            &UpdateOptions::default(),
            "pack:test",
            &CancelToken::new(),
        )
        .unwrap();
        assert!(later.entries_for("mods/already-there.jar").is_none());
        assert!(root.join("mods/already-there.jar").is_file());
    }

    #[test]
    fn ownership_sidecar_is_restored_when_the_transaction_rolls_back() {
        let temp = TemporaryDirectory::new("rollback");
        let root = &temp.0;
        let mut store = ManagedFileStore::default();
        store.persist(root).unwrap();
        let before = fs::read(root.join(MANAGED_FILES_RELATIVE_PATH)).unwrap();

        {
            let mut transaction = FileTransaction::new(root, "ownership-test").unwrap();
            store.revision = 99;
            store
                .persist_in_transaction(root, &mut transaction)
                .unwrap();
            assert_ne!(
                fs::read(root.join(MANAGED_FILES_RELATIVE_PATH)).unwrap(),
                before
            );
        }

        assert_eq!(
            fs::read(root.join(MANAGED_FILES_RELATIVE_PATH)).unwrap(),
            before
        );
    }

    #[test]
    fn corrupt_store_is_backed_up_and_rebuilt_conservatively() {
        let temp = TemporaryDirectory::new("corrupt");
        let root = &temp.0;
        fs::create_dir_all(root.join(".mossbridge")).unwrap();
        fs::write(root.join(MANAGED_FILES_RELATIVE_PATH), b"{broken").unwrap();

        let loaded = ManagedFileStore::load_or_recover(root).unwrap();

        assert!(loaded.store.files.is_empty());
        assert!(loaded.recovered_from.is_some());
        assert!(!root.join(MANAGED_FILES_RELATIVE_PATH).exists());
    }

    #[test]
    fn same_size_content_change_is_treated_as_a_user_modification() {
        let temp = TemporaryDirectory::new("same-size");
        let root = &temp.0;
        let applied = write(root, "mods/example.jar", b"aaaa");
        fs::write(root.join("mods/example.jar"), b"bbbb").unwrap();
        let store = ManagedFileStore {
            files: vec![record("mods/example.jar", "pack:test", "pack", &applied)],
            ..ManagedFileStore::default()
        };
        let desired = vec![DesiredManagedFile::new(
            "mods/example.jar",
            "pack:test",
            "pack",
            Some("0".repeat(64)),
        )];

        let plan = build_update_plan(
            root,
            &store,
            &desired,
            &UpdateOptions::default(),
            "pack",
            &CancelToken::new(),
        )
        .unwrap();

        assert_eq!(
            plan.entries_for("mods/example.jar").unwrap().change,
            UpdateChange::UserModified
        );
        assert_eq!(fs::read(root.join("mods/example.jar")).unwrap(), b"bbbb");
    }

    #[test]
    fn missing_owned_files_are_deleted_from_the_store() {
        let temp = TemporaryDirectory::new("missing-owned");
        let root = &temp.0;
        let store = ManagedFileStore {
            files: vec![record(
                "mods/missing.jar",
                "pack:test",
                "pack",
                &"a".repeat(64),
            )],
            ..ManagedFileStore::default()
        };
        let plan = build_update_plan(
            root,
            &store,
            &[],
            &UpdateOptions::default(),
            "pack",
            &CancelToken::new(),
        )
        .unwrap();

        assert_eq!(
            plan.entries_for("mods/missing.jar").unwrap().change,
            UpdateChange::Deleted
        );
        let finalized = plan
            .finalize_store(root, &store, "pack", &CancelToken::new())
            .unwrap();
        assert!(finalized.files.is_empty());
    }

    #[test]
    fn records_owned_by_another_pack_are_extra_and_preserved() {
        let temp = TemporaryDirectory::new("other-owner");
        let root = &temp.0;
        let hash = write(root, "mods/other.jar", b"other");
        let store = ManagedFileStore {
            files: vec![record("mods/other.jar", "pack:other", "pack:other", &hash)],
            ..ManagedFileStore::default()
        };
        let plan = build_update_plan(
            root,
            &store,
            &[],
            &UpdateOptions::default(),
            "pack:test",
            &CancelToken::new(),
        )
        .unwrap();

        assert_eq!(
            plan.entries_for("mods/other.jar").unwrap().change,
            UpdateChange::Extra
        );
        let finalized = plan
            .finalize_store(root, &store, "pack:test", &CancelToken::new())
            .unwrap();
        assert_eq!(finalized.files.len(), 1);
        assert_eq!(finalized.files[0].owner, "pack:other");
        assert!(root.join("mods/other.jar").is_file());
    }

    #[test]
    fn traversal_and_owner_mismatch_are_rejected_before_any_write() {
        let temp = TemporaryDirectory::new("reject-paths");
        let root = &temp.0;
        let desired = vec![DesiredManagedFile::new(
            "../outside.jar",
            "pack:test",
            "pack",
            None,
        )];
        assert!(
            build_update_plan(
                root,
                &ManagedFileStore::default(),
                &desired,
                &UpdateOptions::default(),
                "pack",
                &CancelToken::new(),
            )
            .is_err()
        );

        let desired = vec![DesiredManagedFile::new(
            "mods/example.jar",
            "pack:test",
            "other-owner",
            None,
        )];
        let error = build_update_plan(
            root,
            &ManagedFileStore::default(),
            &desired,
            &UpdateOptions::default(),
            "pack",
            &CancelToken::new(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("所有者不匹配"));

        let mut store = ManagedFileStore::default();
        store.files.push(record(
            "../outside.jar",
            "pack:test",
            "pack",
            &"a".repeat(64),
        ));
        assert!(store.validate().is_err());
    }

    #[test]
    fn a_directory_at_the_desired_file_path_is_a_conflict() {
        let temp = TemporaryDirectory::new("directory-conflict");
        let root = &temp.0;
        fs::create_dir_all(root.join("mods/example.jar")).unwrap();
        let desired = vec![DesiredManagedFile::new(
            "mods/example.jar",
            "pack:test",
            "pack",
            Some("0".repeat(64)),
        )];
        let plan = build_update_plan(
            root,
            &ManagedFileStore::default(),
            &desired,
            &UpdateOptions::default(),
            "pack",
            &CancelToken::new(),
        )
        .unwrap();
        assert_eq!(
            plan.entries_for("mods/example.jar").unwrap().change,
            UpdateChange::Conflict
        );
    }
}
