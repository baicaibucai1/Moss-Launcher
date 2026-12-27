//! Read-only V2 release inspection, shared by first installs and updates.

use crate::{
    CancelToken, DesiredManagedFile, FileProtection, ManagedFileStore, UpdateChange, UpdateOptions,
    UpdatePlan, build_update_plan,
};
use anyhow::{Result, ensure};
use mossbridge_protocol::v2::{
    ReleaseRef,
    release::{ReleaseManifest, in_release_directory},
    release_owner,
};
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
                record.owner == owner && in_release_directory(&record.relative_path),
                "invalid previous V2 release ownership record"
            );
        }
    }
    let source = format!("v2:{}", expected.revision);
    let desired: Vec<_> = manifest
        .files
        .iter()
        .map(|file| DesiredManagedFile::new(&file.path, &source, &owner, Some(file.sha256.clone())))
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
        if entry
            .existing
            .as_ref()
            .is_some_and(|old| old.owner == owner && old.protection == FileProtection::UserData)
        {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{UpdateChange, download::hash_file_sha256};
    use mossbridge_protocol::v2::release::{ReleaseFile, ReleaseManifest};
    use std::{
        fs,
        path::PathBuf,
        time::{SystemTime, UNIX_EPOCH},
    };

    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "server-release-preview-{}-{}",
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
    impl Drop for Temp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    const ID: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";

    fn fixture() -> (Temp, ReleaseRef, Vec<u8>) {
        let temp = Temp::new();
        let manifest = ReleaseManifest {
            protocol_version: 2,
            server_id: ID.into(),
            channel: "stable".into(),
            pack_version: "1".into(),
            minecraft: "1.21.1".into(),
            loader: None,
            files: vec![ReleaseFile {
                path: "mods/add.jar".into(),
                sha256: "a".repeat(64),
                size: 10,
            }],
        };
        let (reference, bytes) = manifest.encode().unwrap();
        (temp, reference, bytes)
    }

    #[test]
    fn validates_independent_revision_channel_and_server_identity() {
        let (_temp, reference, bytes) = fixture();
        let store = ManagedFileStore::default();
        assert!(plan_server_release(ID, &reference, &bytes, Path::new("."), &store, None).is_ok());
        let mut wrong = reference.clone();
        wrong.revision = "0".repeat(64);
        assert!(plan_server_release(ID, &wrong, &bytes, Path::new("."), &store, None).is_err());
        let mut wrong = reference.clone();
        wrong.channel = "preview".into();
        assert!(plan_server_release(ID, &wrong, &bytes, Path::new("."), &store, None).is_err());
        assert!(
            plan_server_release(
                "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
                &reference,
                &bytes,
                Path::new("."),
                &store,
                None
            )
            .is_err()
        );
    }

    #[test]
    fn classifies_additions_user_changes_conflicts_and_deletions_without_writes() {
        let (temp, reference, bytes) = fixture();
        let root = &temp.0;
        fs::create_dir_all(root.join("mods")).unwrap();
        fs::write(root.join("mods/add.jar"), b"unowned").unwrap();
        fs::write(root.join("mods/user.jar"), b"edited").unwrap();
        let deleted_path = root.join("mods/deleted.jar");
        fs::write(&deleted_path, b"old").unwrap();
        let deleted_hash = hash_file_sha256(&deleted_path).unwrap();
        let record = |path: &str, hash: String| crate::ManagedFileRecord {
            relative_path: path.into(),
            source: "v2:old".into(),
            owner: format!("server:v2:{ID}:stable"),
            expected_sha256: hash.clone(),
            applied_sha256: hash,
            updated_at: 1,
            protection: crate::FileProtection::Managed,
        };
        let store = ManagedFileStore {
            files: vec![
                record("mods/user.jar", "b".repeat(64)),
                record("mods/deleted.jar", deleted_hash),
            ],
            ..ManagedFileStore::default()
        };
        let sidecar = root.join(crate::MANAGED_FILES_RELATIVE_PATH);
        fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
        let sidecar_bytes = serde_json::to_vec_pretty(&store).unwrap();
        fs::write(&sidecar, &sidecar_bytes).unwrap();
        let store = ManagedFileStore::snapshot(root).unwrap();
        let before = fs::read(root.join("mods/add.jar")).unwrap();
        let plan = plan_server_release(ID, &reference, &bytes, root, &store, None).unwrap();
        assert_eq!(plan.update.count(UpdateChange::Conflict), 1);
        assert_eq!(plan.update.count(UpdateChange::UserModified), 1);
        assert_eq!(plan.update.count(UpdateChange::Deleted), 1);
        assert_eq!(fs::read(root.join("mods/add.jar")).unwrap(), before);
        assert!(deleted_path.exists());
        assert_eq!(fs::read(&sidecar).unwrap(), sidecar_bytes);
    }
}
