use launcher_core::{FileProtection, ManagedFileRecord, ManagedFileStore, hash_file_sha256};
use mossbridge_protocol::v2::release::{MAX_RELEASE_BYTES, ReleaseFile, ReleaseManifest};
use mossbridge_protocol::v2::{PROTOCOL_VERSION, ReleaseRef};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const SERVER: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
const OTHER_SERVER: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9131";

static SEQUENCE: AtomicUsize = AtomicUsize::new(0);

struct Fixture {
    base: PathBuf,
    game: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let base = std::env::temp_dir().join(format!(
            "mossbridge-cli-release-{}-{}-{}",
            std::process::id(),
            stamp,
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        let game = base.join("game");
        fs::create_dir_all(&game).unwrap();
        Self { base, game }
    }

    fn write(&self, relative: &str, bytes: &[u8]) {
        let path = self.game.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, bytes).unwrap();
    }

    fn read(&self, relative: &str) -> Vec<u8> {
        fs::read(self.game.join(relative)).unwrap()
    }

    fn sha256(&self, bytes: &[u8]) -> String {
        let path = self.base.join(format!(
            "hash-{}.bin",
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, bytes).unwrap();
        let hash = hash_file_sha256(&path).unwrap();
        fs::remove_file(path).unwrap();
        hash
    }

    fn manifest(
        &self,
        files: &[(&str, &[u8])],
        channel: &str,
        server_id: &str,
    ) -> (ReleaseRef, PathBuf, Vec<u8>) {
        let manifest = ReleaseManifest {
            protocol_version: PROTOCOL_VERSION,
            server_id: server_id.to_owned(),
            channel: channel.to_owned(),
            pack_version: "1".to_owned(),
            minecraft: "1.21.1".to_owned(),
            loader: None,
            files: files
                .iter()
                .map(|(path, bytes)| ReleaseFile {
                    path: (*path).to_owned(),
                    sha256: self.sha256(bytes),
                    size: bytes.len() as u64,
                })
                .collect(),
        };
        let (reference, bytes) = manifest.encode().unwrap();
        let path = self.base.join(format!(
            "manifest-{}.json",
            SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        fs::write(&path, &bytes).unwrap();
        (reference, path, bytes)
    }

    fn record(&self, relative: &str, owner: &str, applied: &[u8]) -> ManagedFileRecord {
        let digest = self.sha256(applied);
        ManagedFileRecord {
            relative_path: relative.to_owned(),
            source: "test".to_owned(),
            owner: owner.to_owned(),
            expected_sha256: digest.clone(),
            applied_sha256: digest,
            updated_at: 1,
            protection: FileProtection::Managed,
        }
    }

    fn write_store(&self, store: &ManagedFileStore) {
        let dir = self.game.join(".mossbridge");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("managed-files.json"),
            serde_json::to_vec_pretty(store).unwrap(),
        )
        .unwrap();
    }

    fn before(&self) -> Vec<TreeEntry> {
        tree(&self.base)
    }

    fn assert_unchanged(&self, before: &[TreeEntry]) {
        assert_eq!(tree(&self.base), before);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd)]
struct TreeEntry {
    relative: String,
    kind: &'static str,
    bytes: Option<Vec<u8>>,
}

fn tree(root: &Path) -> Vec<TreeEntry> {
    let mut entries = Vec::new();
    if root.exists() {
        collect_tree(root, root, &mut entries);
    }
    entries.sort();
    entries
}

fn collect_tree(root: &Path, current: &Path, entries: &mut Vec<TreeEntry>) {
    let mut children = fs::read_dir(current)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .collect::<Vec<_>>();
    children.sort();
    for path in children {
        let relative = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        let metadata = fs::symlink_metadata(&path).unwrap();
        if metadata.is_dir() && !metadata.file_type().is_symlink() {
            entries.push(TreeEntry {
                relative,
                kind: "dir",
                bytes: None,
            });
            collect_tree(root, &path, entries);
        } else if metadata.is_file() && !metadata.file_type().is_symlink() {
            entries.push(TreeEntry {
                relative,
                kind: "file",
                bytes: Some(fs::read(&path).unwrap()),
            });
        } else {
            entries.push(TreeEntry {
                relative,
                kind: "other",
                bytes: None,
            });
        }
    }
}

fn command(
    manifest: &Path,
    root: &Path,
    server_id: &str,
    channel: &str,
    revision: &str,
    json: bool,
) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_launcher-cli"));
    command
        .arg("server")
        .arg("release-plan")
        .arg("--manifest")
        .arg(manifest)
        .arg("--root")
        .arg(root)
        .arg("--expect-server-id")
        .arg(server_id)
        .arg("--channel")
        .arg(channel)
        .arg("--revision")
        .arg(revision);
    if json {
        command.arg("--json");
    }
    command
}

fn run_plan(fixture: &Fixture, manifest: &Path, reference: &ReleaseRef) -> Output {
    command(
        manifest,
        &fixture.game,
        SERVER,
        &reference.channel,
        &reference.revision,
        true,
    )
    .output()
    .unwrap()
}

fn success_json(output: Output) -> Value {
    assert!(
        output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn failure_json(output: Output) -> Value {
    assert!(
        !output.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn first_install_is_a_read_only_added_preview() {
    let fixture = Fixture::new();
    let (reference, manifest, _) = fixture.manifest(
        &[("mods/a.jar", b"a"), ("config/example.toml", b"config")],
        "stable",
        SERVER,
    );
    let before = fixture.before();
    let payload = success_json(run_plan(&fixture, &manifest, &reference));
    let result = &payload["result"];

    assert_eq!(payload["ok"], true);
    assert_eq!(result["owner"], format!("server:v2:{SERVER}:stable"));
    assert_eq!(result["channel"], "stable");
    assert_eq!(result["revision"], reference.revision);
    assert_eq!(result["hasChanges"], true);
    assert_eq!(result["needsReview"], false);
    assert_eq!(result["counts"]["added"], 2);
    assert_eq!(result["counts"]["unchanged"], 0);
    assert!(!fixture.game.join(".mossbridge").exists());
    fixture.assert_unchanged(&before);
}

#[test]
fn deletion_only_plan_still_has_changes() {
    let fixture = Fixture::new();
    fixture.write("mods/old.jar", b"old");
    let mut store = ManagedFileStore::default();
    store.files.push(fixture.record(
        "mods/old.jar",
        &format!("server:v2:{SERVER}:stable"),
        b"old",
    ));
    fixture.write_store(&store);
    let (reference, manifest, _) = fixture.manifest(&[], "stable", SERVER);
    let before = fixture.before();

    let result = success_json(run_plan(&fixture, &manifest, &reference))["result"].clone();
    assert_eq!(result["hasChanges"], true);
    assert_eq!(result["needsReview"], false);
    assert_eq!(result["counts"]["deleted"], 1);
    assert_eq!(fixture.read("mods/old.jar"), b"old");
    fixture.assert_unchanged(&before);
}

#[test]
fn protected_config_differences_are_reported_without_requesting_an_update() {
    let fixture = Fixture::new();
    fixture.write("config/example.toml", b"local");
    let mut store = ManagedFileStore::default();
    store.files.push(fixture.record(
        "config/example.toml",
        &format!("server:v2:{SERVER}:stable"),
        b"local",
    ));
    fixture.write_store(&store);
    let (reference, manifest, _) =
        fixture.manifest(&[("config/example.toml", b"server")], "stable", SERVER);
    let before = fixture.before();

    let result = success_json(run_plan(&fixture, &manifest, &reference))["result"].clone();
    assert_eq!(result["hasChanges"], false);
    assert_eq!(result["needsReview"], false);
    assert_eq!(result["counts"]["userModified"], 1);
    fixture.assert_unchanged(&before);
}

#[test]
fn user_modified_mod_requires_review() {
    let fixture = Fixture::new();
    fixture.write("mods/example.jar", b"user edit");
    let mut store = ManagedFileStore::default();
    store.files.push(fixture.record(
        "mods/example.jar",
        &format!("server:v2:{SERVER}:stable"),
        b"original",
    ));
    fixture.write_store(&store);
    let (reference, manifest, _) =
        fixture.manifest(&[("mods/example.jar", b"server")], "stable", SERVER);
    let before = fixture.before();

    let result = success_json(run_plan(&fixture, &manifest, &reference))["result"].clone();
    assert_eq!(result["hasChanges"], false);
    assert_eq!(result["needsReview"], true);
    assert_eq!(result["counts"]["userModified"], 1);
    fixture.assert_unchanged(&before);
}

#[test]
fn same_name_user_mod_and_other_owner_are_conflicts() {
    let fixture = Fixture::new();
    fixture.write("mods/custom.jar", b"mine");
    fixture.write("mods/shared.jar", b"shared");
    fixture.write("mods/other.jar", b"other");
    let mut store = ManagedFileStore::default();
    store.files.push(fixture.record(
        "mods/shared.jar",
        &format!("server:v2:{OTHER_SERVER}:stable"),
        b"shared",
    ));
    store
        .files
        .push(fixture.record("mods/other.jar", "pack:other", b"other"));
    fixture.write_store(&store);
    let (reference, manifest, _) = fixture.manifest(
        &[
            ("mods/custom.jar", b"other"),
            ("mods/shared.jar", b"shared"),
        ],
        "stable",
        SERVER,
    );
    let before = fixture.before();

    let result = success_json(run_plan(&fixture, &manifest, &reference))["result"].clone();
    assert_eq!(result["hasChanges"], false);
    assert_eq!(result["needsReview"], true);
    assert_eq!(result["counts"]["conflict"], 2);
    assert_eq!(result["counts"]["extra"], 1);
    fixture.assert_unchanged(&before);
}

#[test]
fn synchronized_release_has_no_changes() {
    let fixture = Fixture::new();
    fixture.write("mods/example.jar", b"same");
    let mut store = ManagedFileStore::default();
    store.files.push(fixture.record(
        "mods/example.jar",
        &format!("server:v2:{SERVER}:stable"),
        b"same",
    ));
    fixture.write_store(&store);
    let (reference, manifest, _) =
        fixture.manifest(&[("mods/example.jar", b"same")], "stable", SERVER);
    let before = fixture.before();

    let result = success_json(run_plan(&fixture, &manifest, &reference))["result"].clone();
    assert_eq!(result["hasChanges"], false);
    assert_eq!(result["needsReview"], false);
    assert_eq!(result["counts"]["unchanged"], 1);
    fixture.assert_unchanged(&before);
}

#[test]
fn wrong_server_channel_revision_and_extra_newline_fail() {
    let fixture = Fixture::new();
    let (reference, manifest, bytes) =
        fixture.manifest(&[("mods/example.jar", b"a")], "stable", SERVER);
    let with_newline = fixture.base.join("manifest-extra-newline.json");
    let mut changed = bytes;
    changed.push(b'\n');
    fs::write(&with_newline, changed).unwrap();
    let before = fixture.before();

    failure_json(
        command(
            &manifest,
            &fixture.game,
            OTHER_SERVER,
            "stable",
            &reference.revision,
            true,
        )
        .output()
        .unwrap(),
    );
    failure_json(
        command(
            &manifest,
            &fixture.game,
            SERVER,
            "beta",
            &reference.revision,
            true,
        )
        .output()
        .unwrap(),
    );
    failure_json(
        command(
            &manifest,
            &fixture.game,
            SERVER,
            "stable",
            &"0".repeat(64),
            true,
        )
        .output()
        .unwrap(),
    );

    failure_json(
        command(
            &with_newline,
            &fixture.game,
            SERVER,
            "stable",
            &reference.revision,
            true,
        )
        .output()
        .unwrap(),
    );
    fixture.assert_unchanged(&before);
}

#[test]
fn strict_argument_parsing_rejects_duplicates_unknowns_and_urls() {
    let fixture = Fixture::new();
    let (reference, manifest, _) = fixture.manifest(&[], "stable", SERVER);
    let base = [
        "server",
        "release-plan",
        "--manifest",
        manifest.to_str().unwrap(),
        "--root",
        fixture.game.to_str().unwrap(),
        "--expect-server-id",
        SERVER,
        "--channel",
        "stable",
        "--revision",
        &reference.revision,
        "--json",
    ];
    let assert_fails = |extra: &[&str]| {
        let mut args = base
            .iter()
            .map(|value| value.to_string())
            .collect::<Vec<_>>();
        args.extend(extra.iter().map(|value| value.to_string()));
        failure_json(
            Command::new(env!("CARGO_BIN_EXE_launcher-cli"))
                .args(args)
                .output()
                .unwrap(),
        );
    };

    assert_fails(&["--root", fixture.game.to_str().unwrap()]);
    assert_fails(&["--json"]);
    assert_fails(&["--unknown", "value"]);
    assert_fails(&["extra-positional"]);

    let url_manifest = Command::new(env!("CARGO_BIN_EXE_launcher-cli"))
        .args([
            "server",
            "release-plan",
            "--manifest",
            "https://example.com/manifest.json",
            "--root",
            fixture.game.to_str().unwrap(),
            "--expect-server-id",
            SERVER,
            "--channel",
            "stable",
            "--revision",
            &reference.revision,
            "--json",
        ])
        .output()
        .unwrap();
    failure_json(url_manifest);

    let missing_value = Command::new(env!("CARGO_BIN_EXE_launcher-cli"))
        .args([
            "server",
            "release-plan",
            "--manifest",
            manifest.to_str().unwrap(),
            "--root",
            fixture.game.to_str().unwrap(),
            "--expect-server-id",
            SERVER,
            "--channel",
            "stable",
            "--json",
            "--revision",
        ])
        .output()
        .unwrap();
    failure_json(missing_value);

    let empty_value = Command::new(env!("CARGO_BIN_EXE_launcher-cli"))
        .args([
            "server",
            "release-plan",
            "--manifest",
            manifest.to_str().unwrap(),
            "--root",
            fixture.game.to_str().unwrap(),
            "--expect-server-id",
            SERVER,
            "--channel=",
            "--revision",
            &reference.revision,
            "--json",
        ])
        .output()
        .unwrap();
    failure_json(empty_value);
}

#[test]
fn oversized_manifest_is_rejected_without_reading_it_into_the_plan() {
    let fixture = Fixture::new();
    let path = fixture.base.join("oversized.json");
    fs::write(&path, vec![b'A'; MAX_RELEASE_BYTES + 1]).unwrap();
    let before = fixture.before();
    let output = command(
        &path,
        &fixture.game,
        SERVER,
        "stable",
        &"0".repeat(64),
        true,
    )
    .output()
    .unwrap();
    let payload = failure_json(output);
    assert!(
        !String::from_utf8_lossy(&serde_json::to_vec(&payload).unwrap()).contains(&"A".repeat(64))
    );
    fixture.assert_unchanged(&before);
}

#[test]
fn corrupt_store_is_not_recovered_or_backed_up() {
    let fixture = Fixture::new();
    let sidecar = fixture.game.join(".mossbridge/managed-files.json");
    fs::create_dir_all(sidecar.parent().unwrap()).unwrap();
    fs::write(&sidecar, b"{broken").unwrap();
    let (reference, manifest, _) = fixture.manifest(&[], "stable", SERVER);
    let before = fixture.before();

    let payload = failure_json(run_plan(&fixture, &manifest, &reference));
    assert!(
        !serde_json::to_string(&payload)
            .unwrap()
            .contains(fixture.base.to_str().unwrap())
    );
    assert_eq!(fs::read(&sidecar).unwrap(), b"{broken");
    fixture.assert_unchanged(&before);
}

#[test]
fn legacy_store_is_migrated_only_in_memory() {
    let fixture = Fixture::new();
    fixture.write("mods/example.jar", b"old");
    let mut store = ManagedFileStore {
        schema_version: 1,
        ..ManagedFileStore::default()
    };
    store
        .files
        .push(fixture.record("mods/example.jar", "pack:ExamplePack", b"old"));
    fixture.write_store(&store);
    let (reference, manifest, _) = fixture.manifest(&[], "stable", SERVER);
    let sidecar = fixture.game.join(".mossbridge/managed-files.json");
    let original = fs::read(&sidecar).unwrap();
    let before = fixture.before();

    let result = success_json(run_plan(&fixture, &manifest, &reference))["result"].clone();
    assert_eq!(result["counts"]["extra"], 1);
    assert_eq!(fs::read(&sidecar).unwrap(), original);
    fixture.assert_unchanged(&before);
}

#[test]
fn missing_root_is_not_created() {
    let fixture = Fixture::new();
    let missing = fixture.base.join("missing-game");
    let (reference, manifest, _) = fixture.manifest(&[], "stable", SERVER);
    let before = fixture.before();
    let output = command(
        &manifest,
        &missing,
        SERVER,
        "stable",
        &reference.revision,
        true,
    )
    .output()
    .unwrap();
    failure_json(output);
    assert!(!missing.exists());
    fixture.assert_unchanged(&before);
}

#[cfg(windows)]
#[test]
fn network_share_root_is_rejected_without_access() {
    let fixture = Fixture::new();
    let (reference, manifest, _) = fixture.manifest(&[], "stable", SERVER);
    let before = fixture.before();
    let output = command(
        &manifest,
        Path::new(r"\\example.invalid\share"),
        SERVER,
        "stable",
        &reference.revision,
        true,
    )
    .output()
    .unwrap();
    failure_json(output);
    fixture.assert_unchanged(&before);
}
