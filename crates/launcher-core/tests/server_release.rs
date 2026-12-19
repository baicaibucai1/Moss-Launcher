use launcher_core::server_release::{ServerReleasePlan, plan_server_release};
use launcher_core::{
    CancelToken, FileProtection, ManagedFileStore, UpdateChange, is_cancelled_error,
};
use mossbridge_protocol::v2::release::{ReleaseFile, ReleaseManifest};
use mossbridge_protocol::v2::{PROTOCOL_VERSION, ReleaseRef};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const SERVER: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";

struct Fixture {
    root: PathBuf,
    store: ManagedFileStore,
}

impl Fixture {
    fn new() -> Self {
        static NEXT_TEMP: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "mossbridge-release-{}-{stamp}-{id}",
            std::process::id()
        ));
        fs::create_dir(&root).unwrap();
        Self {
            root,
            store: ManagedFileStore::default(),
        }
    }

    fn write(&self, path: &str, body: &str) {
        let path = self.root.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }

    fn plan(&self, files: &[(&str, &str)]) -> ServerReleasePlan {
        let (reference, bytes) = release(files);
        plan_server_release(SERVER, &reference, &bytes, &self.root, &self.store, None).unwrap()
    }

    // Simulate a committed first install, without requiring a V2 downloader.
    fn seed(&mut self, files: &[(&str, &str)]) -> ServerReleasePlan {
        let plan = self.plan(files);
        assert_eq!(plan.update.count(UpdateChange::Added), files.len());
        assert_eq!(fs::read_dir(&self.root).unwrap().count(), 0);
        for &(path, body) in files {
            self.write(path, body);
        }
        self.store = plan
            .update
            .finalize_store(&self.root, &self.store, &plan.owner, &CancelToken::new())
            .unwrap();
        plan
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn release(files: &[(&str, &str)]) -> (ReleaseRef, Vec<u8>) {
    ReleaseManifest {
        protocol_version: PROTOCOL_VERSION,
        server_id: SERVER.to_owned(),
        channel: "stable".to_owned(),
        pack_version: "1".to_owned(),
        minecraft: "1.21.1".to_owned(),
        loader: None,
        files: files
            .iter()
            .map(|&(path, body)| ReleaseFile {
                path: path.to_owned(),
                sha256: hex::encode(Sha256::digest(body.as_bytes())),
                size: body.len() as u64,
            })
            .collect(),
    }
    .encode()
    .unwrap()
}

#[test]
fn first_install_and_update_share_an_owner_without_mutating_disk() {
    let mut f = Fixture::new();
    let first = f.seed(&[("mods/a.jar", "a"), ("mods/old.jar", "old")]);
    let next = f.plan(&[("mods/a.jar", "b"), ("mods/new/b.jar", "c")]);
    assert_eq!(first.owner, format!("server:v2:{SERVER}:stable"));
    assert_eq!(next.owner, first.owner);
    assert_ne!(next.reference, first.reference);
    assert!(next.has_changes());
    assert!(!next.needs_review());
    assert_eq!(next.update.count(UpdateChange::Added), 1);
    assert_eq!(next.update.count(UpdateChange::Changed), 1);
    assert_eq!(next.update.count(UpdateChange::Deleted), 1);
    assert_eq!(fs::read(f.root.join("mods/a.jar")).unwrap(), b"a");
    assert!(f.root.join("mods/old.jar").is_file());
    assert!(!f.root.join("mods/new").exists());
    assert!(!f.root.join(".mossbridge").exists());
    assert!(f.plan(&[("mods/a.jar", "a")]).has_changes());
}

#[test]
fn protected_differences_do_not_request_another_update() {
    let mut f = Fixture::new();
    f.seed(&[("config/a.toml", "a"), ("defaultconfigs/b.toml", "b")]);
    let config = f.plan(&[("config/a.toml", "changed")]);
    assert_eq!(config.update.count(UpdateChange::UserModified), 2);
    assert!(!config.has_changes());
    assert!(!config.needs_review());
    f.write("mods/custom.jar", "mine");
    let conflict = f.plan(&[("mods/custom.jar", "other")]);
    assert!(!conflict.has_changes());
    assert!(conflict.needs_review());
}

#[test]
fn modified_and_explicitly_protected_mods_require_review() {
    let mut f = Fixture::new();
    f.seed(&[("mods/a.jar", "a"), ("mods/b.jar", "b")]);
    f.write("mods/a.jar", "user edit");
    f.store.files[1].protection = FileProtection::UserData;
    let plan = f.plan(&[("mods/a.jar", "new")]);
    assert!(plan.needs_review());
    assert!(!plan.has_changes());
    assert_eq!(plan.update.count(UpdateChange::UserModified), 2);
}

#[test]
fn matching_bytes_do_not_transfer_old_or_unmanaged_files() {
    let mut f = Fixture::new();
    let files = [("mods/a.jar", "a"), ("mods/b.jar", "b")];
    f.seed(&files);
    f.store.files[0].owner = "server:play.example.com:25565".to_owned();
    f.store.files[1].owner = "pack:source:custom".to_owned();
    f.write("mods/c.jar", "c");
    let plan = f.plan(&[files[0], files[1], ("mods/c.jar", "c")]);
    assert_eq!(plan.update.count(UpdateChange::Conflict), 2);
    assert_eq!(plan.update.count(UpdateChange::Unchanged), 1);
    assert!(!plan.has_changes());
    assert!(plan.needs_review());
    let store = plan
        .update
        .finalize_store(&f.root, &f.store, &plan.owner, &CancelToken::new())
        .unwrap();
    assert_eq!(store.files, f.store.files);
}

#[test]
fn bad_bindings_invalid_digests_and_cancellation_leave_the_root_absent() {
    let f = Fixture::new();
    let root = f.root.join("absent");
    let (mut reference, bytes) = release(&[("mods/a.jar", "a")]);
    let inspect = |id: &str, target: &ReleaseRef, cancel: Option<&CancelToken>| {
        plan_server_release(id, target, &bytes, &root, &f.store, cancel)
    };
    assert!(inspect("7ce348fb-b8b9-4253-9e37-7a54f52f9131", &reference, None).is_err());
    let cancel = CancelToken::new();
    cancel.cancel();
    assert!(is_cancelled_error(
        &inspect(SERVER, &reference, Some(&cancel)).unwrap_err()
    ));
    assert!(inspect(SERVER, &reference, None).unwrap().has_changes());
    reference.revision = "0".repeat(64);
    assert!(inspect(SERVER, &reference, None).is_err());
    assert!(!root.exists());
}

#[test]
fn rejects_unexpected_prior_paths_and_unsafe_ancestors() {
    let mut f = Fixture::new();
    f.seed(&[("mods/a.jar", "a")]);
    f.store.files[0].relative_path = "personal/a.txt".to_owned();
    let (reference, bytes) = release(&[]);
    assert!(plan_server_release(SERVER, &reference, &bytes, &f.root, &f.store, None).is_err());
    f.store.files.clear();
    let (reference, bytes) = release(&[("mods/a.jar/inside", "b")]);
    assert!(plan_server_release(SERVER, &reference, &bytes, &f.root, &f.store, None).is_err());
}
