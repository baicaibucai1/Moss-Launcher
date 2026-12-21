use super::*;
use launcher_core::{IsolationMode, LoaderKind, LoaderRef, ServerAccountStore};
use serde_json::json;
use std::{io::Write, path::Path};

fn fixture(root: &Path) -> Result<ActiveInstance> {
    let dir = root.join("original");
    fs::create_dir_all(dir.join("mods"))?;
    Ok(ActiveInstance {
        id: "demo".into(),
        name: "Demo".into(),
        server: "example.invalid".into(),
        auto_join: true,
        game_root: dir.clone(),
        state_root: dir,
        runtime_root: root.join("runtime"),
        minecraft_version: Some("1.21.1".into()),
        loader: Some(LoaderRef {
            kind: LoaderKind::Fabric,
            version: "0.16.10".into(),
        }),
        account: Some("private".into()),
        java: Default::default(),
        memory_mb: 4096,
        jvm_args: vec!["-Xmx4G".into()],
        game_args: vec!["--server".into(), "example.invalid".into()],
        isolation: IsolationMode::Modded,
        managed_files_version: 0,
    })
}
fn jar(i: &ActiveInstance, id: &str, version: &str, extra: serde_json::Value) -> Result<()> {
    let mut doc = json!({"schemaVersion":1,"id":id,"name":id,"version":version});
    doc.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    let mut zip = zip::ZipWriter::new(fs::File::create(
        i.game_root.join(format!("mods/{id}.jar")),
    )?);
    zip.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())?;
    zip.write_all(&serde_json::to_vec(&doc)?)?;
    zip.finish()?;
    Ok(())
}
fn index(i: &ActiveInstance) -> Result<Arc<Index>> {
    Ok(Arc::new(build(i, key(i)?)?))
}

#[test]
fn baseline_only_follows_a_clean_unchanged_original() -> Result<()> {
    let root = tempfile::tempdir()?;
    let i = fixture(root.path())?;
    jar(&i, "first", "1.0", json!({}))?;
    jar(&i, "gone", "1.0", json!({}))?;
    let normal = || -> Result<Run> { Ok(Run::from_index(index(&i)?.as_ref(), None)) };
    normal()?.finish(&i, 1, false)?;
    assert!(reference(&i).is_none());
    normal()?.finish(&i, 2, true)?;
    let in_flight = normal()?;
    jar(&i, "first", "2.0", json!({}))?;
    fs::rename(
        i.game_root.join("mods/gone.jar"),
        i.game_root.join("mods/gone.jar.disabled"),
    )?;
    jar(&i, "newmod", "1.0", json!({}))?;
    in_flight.finish(&i, 3, true)?;
    normal()?.finish(&i, 4, false)?;
    let report = index(&i)?.report(reference(&i));
    assert_eq!(report.baseline, Some(2));
    assert_eq!(report.added, ["mods/newmod.jar"]);
    assert_eq!(report.changed, ["mods/first.jar"]);
    assert_eq!(report.removed, ["mods/gone.jar"]);
    normal()?.finish(&i, 5, true)?;
    assert_eq!(reference(&i).unwrap().started, 5);
    let mut changed = i.clone();
    changed.minecraft_version = Some("1.21.2".into());
    assert!(reference(&changed).is_none());
    Ok(())
}

#[test]
fn warns_about_renderer_overlap_but_not_a_shader_and_its_renderer() -> Result<()> {
    let root = tempfile::tempdir()?;
    let i = fixture(root.path())?;
    for id in ["iris", "sodium"] {
        jar(&i, id, "1.0", json!({}))?;
    }
    assert!(index(&i)?.report(None).rendering.is_empty());
    jar(&i, "embeddium", "1.0", json!({}))?;
    jar(
        &i,
        "needs_other",
        "1.0",
        json!({"depends":{"missing_api":"*"}}),
    )?;
    jar(&i, "server_only", "1.0", json!({"environment":"server"}))?;
    jar(
        &i,
        "oldgame",
        "1.0",
        json!({"depends":{"minecraft":"<1.16"}}),
    )?;
    fs::copy(
        i.game_root.join("mods/iris.jar"),
        i.game_root.join("mods/copy.jar"),
    )?;
    let report = index(&i)?.report(None);
    assert!(
        report
            .rendering
            .iter()
            .any(|row| row.contains(&"mods/embeddium.jar".into()))
    );
    for code in [
        Code::MissingRequiredDependency,
        Code::IncompatibleMinecraftVersion,
        Code::ServerOnlyModOnClient,
        Code::DuplicateMod,
    ] {
        assert!(
            report.issues.iter().any(|issue| issue.code == code),
            "{code:?} missing"
        );
    }
    Ok(())
}

#[test]
fn trial_checks_dependencies_and_never_mutates_source() -> Result<()> {
    let root = tempfile::tempdir()?;
    let i = fixture(root.path())?;
    for relative in [
        "saves/demo/level.dat",
        "config/demo.toml",
        "options.txt",
        "servers.dat",
    ] {
        let path = i.game_root.join(relative);
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, "original")?;
    }
    jar(&i, "api_lib", "1.0", json!({}))?;
    jar(&i, "consumer", "1.0", json!({"depends":{"api_lib":"*"}}))?;
    let install = root.path().join("minecraft");
    let state = AppState::new(
        install.clone(),
        root.path().join("java"),
        crate::instances::InstanceManager::load(install, "")?,
        ServerAccountStore::load(root.path().join("accounts.json"))?,
    );
    let index = index(&i)?;
    *state.diagnosis.lock().unwrap() = Some(index.clone());
    let trial = |copy: &mut ActiveInstance, disabled: &str, cancel: &CancelToken| {
        Run::prepare(
            &state,
            copy,
            &Selection {
                key: index.key.clone(),
                disabled: Some(vec![disabled.into()]),
            },
            cancel,
        )
    };
    let cancel = CancelToken::new();
    for bad in [
        "../config/demo.toml",
        "mods/not_here.jar",
        "mods/api_lib.jar",
    ] {
        assert!(trial(&mut i.clone(), bad, &cancel).is_err(), "{bad}");
    }
    let mut copy = i.clone();
    let run = trial(&mut copy, "mods/consumer.jar", &cancel)?;
    assert!(run.is_trial());
    assert!(
        copy.server.is_empty()
            && !copy.auto_join
            && copy.account.is_none()
            && copy.game_args.is_empty()
    );
    assert_eq!(copy.runtime_root, i.runtime_root);
    assert_ne!(copy.game_root, i.game_root);
    for absent in ["saves", "servers.dat", "mods/consumer.jar"] {
        assert!(!copy.game_root.join(absent).exists());
    }
    assert!(copy.game_root.join("mods/api_lib.jar").is_file());
    fs::write(copy.game_root.join("config/demo.toml"), "trial")?;
    run.finish(&copy, 1, true)?;
    assert!(!copy.game_root.exists());
    assert!(i.game_root.join("mods/consumer.jar").is_file());
    assert!(reference(&i).is_none());
    assert_eq!(
        fs::read_to_string(i.game_root.join("config/demo.toml"))?,
        "original"
    );
    let mut saved = i.clone();
    let run = trial(&mut saved, "mods/consumer.jar", &cancel)?;
    let path = saved.game_root.join("saves/test");
    fs::create_dir_all(&path)?;
    fs::write(path.join("level.dat"), "new")?;
    let retained = run.finish(&saved, 2, false)?.unwrap();
    assert_eq!(retained, saved.game_root);
    assert_eq!(fs::read_to_string(path.join("level.dat"))?, "new");
    fs::remove_dir_all(retained)?;
    assert_eq!(
        fs::read_to_string(i.game_root.join("saves/demo/level.dat"))?,
        "original"
    );
    cancel.cancel();
    assert!(trial(&mut i.clone(), "mods/consumer.jar", &cancel).is_err());
    jar(&i, "newmod", "1.0", json!({}))?;
    assert!(trial(&mut i.clone(), "mods/consumer.jar", &CancelToken::new()).is_err());
    Ok(())
}

#[test]
fn refuses_a_replaced_mod_even_if_the_filename_is_unchanged() -> Result<()> {
    let root = tempfile::tempdir()?;
    let i = fixture(root.path())?;
    jar(&i, "alpha", "1.0", json!({}))?;
    let old = index(&i)?.files[0].clone();
    jar(&i, "alpha", "2.0", json!({}))?;
    let dest = tempfile::tempdir()?;
    let error = crate::backups::copy_trial_files(
        &i.game_root,
        dest.path(),
        std::iter::once((old.path, old.sha256)),
        &CancelToken::new(),
    )
    .unwrap_err();
    assert!(error.to_string().contains("模组在检查后发生变化"));
    Ok(())
}
