//! Read-only V2 release inspection, shared by first installs and updates.

use crate::{
    CancelToken, DesiredManagedFile, FileProtection, ManagedFileStore, UpdateChange, UpdateOptions,
    UpdatePlan, build_update_plan,
};
use anyhow::{Result, ensure};
use mossbridge_protocol::v2::{ReleaseRef, release::ReleaseManifest, release_owner};
use std::path::Path;

#[derive(Clone, Debug)]
pub struct ServerReleasePlan {
    pub owner: String,
    pub reference: ReleaseRef,
    pub manifest: ReleaseManifest,
    pub update: UpdatePlan,
}

impl ServerReleasePlan {
    /// Includes deletion-only updates and cleanup of already missing managed files.
    /// A protected difference alone must not trigger repeated automatic updates.
    pub fn has_changes(&self) -> bool {
        self.update.entries.iter().any(|entry| {
            matches!(
                entry.change,
                UpdateChange::Added | UpdateChange::Changed | UpdateChange::Deleted
            )
        })
    }

    /// Check independently of has_changes: a new file and a conflict may coexist.
    pub fn needs_review(&self) -> bool {
        self.update.entries.iter().any(|entry| {
            entry.change == UpdateChange::Conflict
                || (entry.change == UpdateChange::UserModified
                    && entry.relative_path.starts_with("mods/"))
        })
    }
}

/// The caller supplies an already trusted server binding, its authenticated
/// release reference and a snapshot for this instance. Neither the manifest
/// nor the server UUID can establish that trust. No sidecar is loaded, migrated
/// or repaired here. The result is a preview, not permission to mutate files.
pub fn plan_server_release(
    expected_server_id: &str,
    expected: &ReleaseRef,
    bytes: &[u8],
    root: &Path,
    store: &ManagedFileStore,
    cancel: Option<&CancelToken>,
) -> Result<ServerReleasePlan> {
    let cancel = cancel.cloned().unwrap_or_default();
    cancel.check()?;
    let manifest = ReleaseManifest::verify(bytes, expected_server_id, expected)?;
    let owner = release_owner(expected_server_id, &expected.channel)?;
    // Removed files are absent from the new manifest. Check the local snapshot
    // too, before letting the generic ownership planner inspect old paths.
    for record in &store.files {
        if record.owner.eq_ignore_ascii_case(&owner) {
            ensure!(
                record.owner == owner
                    && matches!(
                        record.relative_path.split_once('/'),
                        Some(("mods" | "config" | "defaultconfigs" | "resourcepacks", _))
                    ),
                "invalid previous V2 release ownership record"
            );
        }
    }
    let source = format!("v2:{}", expected.revision);
    let desired: Vec<_> = manifest
        .files
        .iter()
        .map(|file| {
            DesiredManagedFile::new(&file.path, &source, &owner, Some(file.sha256.clone()))
        })
        .collect();
    let mut update = build_update_plan(
        root,
        store,
        &desired,
        &UpdateOptions::default(),
        &owner,
        &cancel,
    )?;
    // Retain explicit per-file protection even outside the default protected
    // directories. A change of release must never reset it to Managed.
    for entry in &mut update.entries {
        if entry.existing.as_ref().is_some_and(|old| {
            old.owner == owner && old.protection == FileProtection::UserData
        }) {
            if let Some(file) = &mut entry.desired {
                file.protection = FileProtection::UserData;
            }
            if matches!(
                entry.change,
                UpdateChange::Added | UpdateChange::Changed | UpdateChange::Deleted
            ) {
                entry.change = UpdateChange::UserModified;
                entry.reason = "previously marked as user data".to_owned();
            }
        }
    }
    cancel.check()?;
    Ok(ServerReleasePlan {
        owner,
        reference: expected.clone(),
        manifest,
        update,
    })
}
