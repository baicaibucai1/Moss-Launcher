use super::*;
use launcher_core::{
    PackInstallOptions, TaskRegistry,
    packs::{install_pack_planned, update_pack_planned},
};
use zip::{ZipWriter, write::SimpleFileOptions};

const BOOK: &str = "patchouli_books/demo/book.json";
const OLD: &str = "patchouli_books/demo/old.json";
const NEW: &str = "patchouli_books/demo/new.json";
const SCRIPT: &str = "kubejs/data/0.json";

fn update(root: &Path) -> Result<(ActiveInstance, PathBuf, Backup)> {
    let i = fixture(root, "restore-pack");
    let dir = storage(&i.game_root, &i)?;
    let cancel = CancelToken::new();
    let registry = TaskRegistry::new(8);
    let path = root.join("test.mrpack");
    for rev in 0..=1 {
        let mut zip = ZipWriter::new(fs::File::create(&path)?);
        let opts =
            SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
        zip.start_file("modrinth.index.json", opts)?;
        serde_json::to_writer(
            &mut zip,
            &serde_json::json!({"formatVersion":1,"game":"minecraft","name":"Example","versionId":format!("1.{rev}"),"files":[],"dependencies":{"minecraft":"1.21.1"}}),
        )?;
        for name in [
            BOOK,
            SCRIPT,
            if rev == 0 { OLD } else { NEW },
            "ownership.json",
            "config/user.txt",
        ] {
            zip.start_file(format!("overrides/{name}"), opts)?;
            write!(zip, "{name}-{rev}")?;
        }
        zip.finish()?;
        let job = registry.start("instance-files");
        let mut options = PackInstallOptions::default();
        if rev == 0 {
            install_pack_planned(
                &path,
                &i.game_root,
                &options,
                &job.context(),
                |_| Ok(()),
                |_| {},
            )?;
            fs::write(i.game_root.join("config/user.txt"), "edited")?;
            fs::write(i.game_root.join("patchouli_books/demo/player.json"), "mine")?;
        } else {
            options.update_owner = Some(installed_pack(&i)?.unwrap().0);
            let instance = i.clone();
            let dest = dir.clone();
            let token = cancel.clone();
            let report =
                update_pack_planned(&path, &i.game_root, &options, &job.context(), move || {
                    capture(&dest, &instance, Kind::Snapshot, None, "update", &token)
                })?;
            assert!(report.snapshot_ready);
        }
    }
    let backup = list(&dir, &i)?.0.remove(0);
    assert!(backup.pack_files);
    assert_eq!(
        fs::read_to_string(i.game_root.join(BOOK))?,
        format!("{BOOK}-1")
    );
    Ok((i, dir, backup))
}

#[test]
fn full_restore_reverts_added_changed_and_removed_files_and_their_ownership() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (i, dir, b) = update(tmp.path())?;
    let cancel = CancelToken::new();
    let root = &i.game_root;
    let preview = incremental::preview(&dir, &i, &b.id, None, None, &cancel)?;
    let g = preview["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["part"] == "pack")
        .unwrap();
    assert_eq!(g["change"], 2);
    assert_eq!(g["add"], 1);
    assert_eq!(g["remove"], 1);
    restore(&dir, &i, &b.id, &cancel)?;
    for name in [BOOK, OLD, SCRIPT, "ownership.json"] {
        assert_eq!(fs::read_to_string(root.join(name))?, format!("{name}-0"));
    }
    assert!(!root.join(NEW).exists());
    assert_eq!(fs::read_to_string(root.join("config/user.txt"))?, "edited");
    assert_eq!(
        fs::read_to_string(root.join("patchouli_books/demo/player.json"))?,
        "mine"
    );
    let store = ManagedFileStore::snapshot(root)?;
    assert!(store.files.iter().any(|r| r.relative_path == OLD));
    assert!(!store.files.iter().any(|r| r.relative_path == NEW));
    let undo = list(&dir, &i)?
        .0
        .into_iter()
        .find(|b| b.reason == "restore")
        .unwrap();
    restore(&dir, &i, &undo.id, &cancel)?;
    assert_eq!(fs::read_to_string(root.join(NEW))?, format!("{NEW}-1"));
    assert!(!root.join(OLD).exists());
    Ok(())
}

#[test]
fn pack_selection_guards_local_edits_and_preserves_other_groups() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (i, dir, b) = update(tmp.path())?;
    let cancel = CancelToken::new();
    let root = &i.game_root;
    let select = || -> Result<incremental::Selection> {
        let diff = incremental::preview(&dir, &i, &b.id, None, None, &cancel)?;
        Ok(serde_json::from_value(
            serde_json::json!({"part":"pack","token":diff["token"]}),
        )?)
    };
    let stale = select()?;
    fs::write(root.join(NEW), "player")?;
    assert!(restore_selected(&dir, &i, &b.id, &cancel, Some(&stale)).is_err());
    assert!(restore(&dir, &i, &b.id, &cancel).is_err());
    assert_eq!(fs::read_to_string(root.join(NEW))?, "player");
    assert_eq!(fs::read_to_string(root.join(BOOK))?, format!("{BOOK}-1"));
    assert_eq!(
        fs::read_to_string(root.join(SCRIPT))?,
        format!("{SCRIPT}-1")
    );
    fs::write(root.join(NEW), format!("{NEW}-1"))?;
    fs::write(root.join(OLD), "mine")?;
    assert!(restore(&dir, &i, &b.id, &cancel).is_err());
    assert_eq!(fs::read_to_string(root.join(OLD))?, "mine");
    fs::remove_file(root.join(OLD))?;
    restore_selected(&dir, &i, &b.id, &cancel, Some(&select()?))?;
    assert_eq!(fs::read_to_string(root.join(BOOK))?, format!("{BOOK}-0"));
    assert_eq!(
        fs::read_to_string(root.join(SCRIPT))?,
        format!("{SCRIPT}-1")
    );
    Ok(())
}

#[test]
fn damaged_extra_content_blocks_restore_before_writing() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let (i, dir, b) = update(tmp.path())?;
    fs::write(dir.join(&b.id).join("pack-files").join(BOOK), "changed")?;
    assert!(restore(&dir, &i, &b.id, &CancelToken::new()).is_err());
    assert_eq!(
        fs::read_to_string(i.game_root.join(SCRIPT))?,
        format!("{SCRIPT}-1")
    );
    Ok(())
}

#[test]
fn legacy_full_restore_never_removes_newly_tracked_pack_paths() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let i = fixture(tmp.path(), "legacy");
    let dir = storage(&i.game_root, &i)?;
    let cancel = CancelToken::new();
    let original = safe_destination(&i.game_root, SCRIPT)?;
    fs::write(&original, b"previous")?;
    capture(&dir, &i, Kind::Snapshot, None, "manual", &cancel)?;
    let mut b = list(&dir, &i)?.0.remove(0);
    let folder = dir.join(&b.id);
    b.id.clear();
    let mut old = serde_json::to_value(b)?;
    old.as_object_mut().unwrap().remove("packFiles");
    let bytes = serde_json::to_vec(&old)?;
    let id = hex::encode(Sha256::digest(&bytes));
    fs::write(folder.join("backup.json"), bytes)?;
    fs::rename(folder, dir.join(&id))?;
    let pack = tmp.path().join("legacy.mrpack");
    let mut zip = ZipWriter::new(fs::File::create(&pack)?);
    let opts = SimpleFileOptions::default();
    zip.start_file("modrinth.index.json", opts)?;
    serde_json::to_writer(
        &mut zip,
        &serde_json::json!({"formatVersion":1,"game":"minecraft","name":"Example","versionId":"1.0","files":[],"dependencies":{"minecraft":"1.21.1"}}),
    )?;
    zip.start_file(format!("overrides/{BOOK}"), opts)?;
    zip.write_all(b"new")?;
    zip.finish()?;
    let job = TaskRegistry::new(4).start("instance-files");
    install_pack_planned(
        &pack,
        &i.game_root,
        &PackInstallOptions::default(),
        &job.context(),
        |_| Ok(()),
        |_| {},
    )?;
    fs::write(&original, b"changed")?;
    restore(&dir, &i, &id, &cancel)?;
    assert_eq!(fs::read(&original)?, b"previous");
    assert_eq!(fs::read(i.game_root.join(BOOK))?, b"new");
    assert!(
        ManagedFileStore::snapshot(&i.game_root)?
            .files
            .iter()
            .any(|r| r.relative_path == BOOK)
    );
    Ok(())
}
