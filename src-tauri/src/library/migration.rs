//! A runtime change is published as a new, isolated instance. The source is
//! never a destination, including when it uses the legacy shared directory.
use super::{analyze_instance_mod_compatibility, compatibility_environment};
use crate::{
    AppState, backups,
    instances::{ActiveInstance, CreateInstanceRequest, InstanceView},
    pack_portal::InstanceRollback,
};
use anyhow::{Context, Result, ensure};
use launcher_core::{
    CancelToken, IsolationMode, LoaderKind, LoaderRef, loader_catalog,
    mod_compatibility::ModCompatibilityReport,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, path::Path};
use tauri::State;

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Selection {
    source_id: String,
    game: String,
    loader: Option<LoaderRef>,
    mods: bool,
    config: bool,
    resources: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Approval {
    selection: Selection,
    fingerprint: String,
    disable_mods: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Preview {
    fingerprint: String,
    files: u64,
    bytes: u64,
    enabled: usize,
    force_disabled: bool,
    java_major: Option<u32>,
    report: Option<ModCompatibilityReport>,
}

fn validate(source: &ActiveInstance, target: &Selection) -> Result<()> {
    loader_catalog::validate_game_version(&target.game)?;
    if let Some(loader) = &target.loader {
        ensure!(loader.kind != LoaderKind::Vanilla, "原版不需要指定加载器");
        loader_catalog::validate_loader_version(&loader.version)?;
        if loader.kind == LoaderKind::NeoForge {
            ensure!(
                loader_catalog::is_neoforge_version_compatible(&target.game, &loader.version),
                "NeoForge 与目标游戏版本不匹配"
            );
        }
    }
    ensure!(
        source.minecraft_version.as_ref() != Some(&target.game) || source.loader != target.loader,
        "请选择不同的 Minecraft 或加载器版本"
    );
    ensure!(source.game_root.is_dir(), "原实例目录不可用");
    Ok(())
}

fn inspect(
    source: &ActiveInstance,
    selection: &Selection,
    destination: Option<&Path>,
    cancel: &CancelToken,
) -> Result<(Preview, Vec<String>)> {
    validate(source, selection)?;
    let (hash, files, bytes, jars) = backups::migration_tree(
        &source.game_root,
        destination,
        selection.mods,
        selection.config,
        selection.resources,
        cancel,
    )?;
    cancel.check()?;
    let mut target = source.clone();
    target.minecraft_version = Some(selection.game.clone());
    target.loader = selection.loader.clone();
    target.java = Default::default();
    let environment = compatibility_environment(&target);
    let report = if selection.mods && !jars.is_empty() {
        Some(analyze_instance_mod_compatibility(
            destination.unwrap_or(&source.game_root),
            &environment,
            &Default::default(),
        )?)
    } else {
        None
    };
    let force_disabled = report.as_ref().is_some_and(|report| {
        selection.loader.is_none()
            || report.enabled_mods != jars.len()
            || report.error_count > 0
            || report.unknown_count > 0
            || report.issues.iter().any(|issue| issue.blocking)
    });
    let fingerprint = hex::encode(Sha256::digest(serde_json::to_vec(&(
        selection,
        &source.minecraft_version,
        &source.loader,
        source.isolation,
        source.memory_mb,
        hash,
    ))?));
    Ok((
        Preview {
            fingerprint,
            files,
            bytes,
            enabled: jars.len(),
            force_disabled,
            java_major: environment.java_major,
            report,
        },
        jars,
    ))
}

#[tauri::command]
pub(crate) async fn preview_runtime_change(
    app: tauri::AppHandle,
    state: State<'_, AppState>,
    selection: Selection,
) -> Result<Preview, String> {
    let state = state.inner().clone();
    let task = crate::tasks::AppTask::begin(&state, "runtime-preview")?;
    task.context().set_phase("checking");
    crate::commands::emit_task_snapshot(&app, &task.handle().snapshot());
    tauri::async_runtime::spawn_blocking(move || {
        let cancel = task.context().cancel_token();
        let result = state
            .instance_by_id(&selection.source_id)
            .and_then(|source| {
                let (preview, _) = inspect(&source, &selection, None, &cancel)?;
                cancel.check()?;
                Ok(preview)
            });
        let snapshot = match &result {
            Ok(_) => task.complete(),
            Err(e) if launcher_core::is_cancelled_error(e) => task.cancel(),
            Err(e) => task.fail_from_error(e),
        };
        crate::commands::emit_task_snapshot(&app, &snapshot);
        result.map_err(|error| {
            if launcher_core::is_cancelled_error(&error) {
                "已取消检查，未创建副本".to_owned()
            } else {
                format!("检查目标环境失败：{error:#}")
            }
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

pub(super) fn apply(
    state: &AppState,
    request: CreateInstanceRequest,
    approval: Approval,
    cancel: &CancelToken,
    install: impl FnOnce(String) -> Result<InstanceView>,
) -> Result<InstanceView> {
    let selection = &approval.selection;
    let source = state.instance_by_id(&selection.source_id)?;
    validate(&source, selection)?;
    ensure!(
        request.minecraft_version.as_ref() == Some(&selection.game)
            && request.loader == selection.loader,
        "目标环境已变化，请重新检查"
    );
    cancel.check()?;
    let previous = state.list_instances()?.active_id;
    // Only carry the memory budget across. Paths, login, JVM flags and server
    // auto-join may be specific to the old environment.
    let created = state.create_pending_pack_install(&CreateInstanceRequest {
        name: request.name,
        minecraft_version: Some(selection.game.clone()),
        loader: selection.loader.clone(),
        isolation: IsolationMode::Modded,
        server: String::new(),
        auto_join: false,
        account: None,
        java: Default::default(),
        memory_mb: Some(source.memory_mb),
        jvm_args: Vec::new(),
        game_args: Vec::new(),
    })?;
    let mut rollback = InstanceRollback::new(state, &created.id, previous);
    let result = (|| {
        let dest = Path::new(&created.game_root);
        ensure!(
            dest != source.game_root && dest != state.install_root,
            "目标目录未隔离"
        );
        let (preview, jars) = inspect(&source, selection, Some(dest), cancel)?;
        ensure!(
            approval.fingerprint == preview.fingerprint,
            "原实例文件或选择已变化，请重新检查"
        );
        ensure!(
            !preview.force_disabled || approval.disable_mods,
            "存在兼容风险，请先禁用副本中的模组或取消迁移模组"
        );
        if approval.disable_mods {
            for path in jars {
                cancel.check()?;
                let disabled = dest.join(format!("{path}.disabled"));
                ensure!(
                    !disabled.try_exists()?,
                    "存在同名已禁用文件：{path}，请取消迁移模组后重试"
                );
                fs::rename(dest.join(&path), disabled)
                    .with_context(|| format!("禁用副本模组失败：{path}"))?;
            }
        }
        cancel.check()?;
        let view = install(created.id.clone())?;
        cancel.check()?;
        state.complete_pack_install(&created.id)?;
        rollback.disarm();
        Ok(view)
    })();
    if let Err(error) = rollback.rollback() {
        return Err(error.context("未能回退未完成的副本，重新打开启动器后请检查实例列表"));
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instances::InstanceManager;
    use launcher_core::ServerAccountStore;
    fn request(name: &str, game: &str) -> CreateInstanceRequest {
        CreateInstanceRequest {
            name: name.into(),
            minecraft_version: Some(game.into()),
            loader: None,
            isolation: IsolationMode::Modded,
            server: "test.invalid".into(),
            auto_join: true,
            account: None,
            java: Default::default(),
            memory_mb: Some(6144),
            jvm_args: vec![],
            game_args: vec![],
        }
    }
    fn fixture(root: &Path) -> Result<(AppState, ActiveInstance, Selection)> {
        let install = root.join("minecraft");
        fs::create_dir_all(&install)?;
        let manager = InstanceManager::load(install.clone(), "")?;
        let state = AppState::new(
            install,
            root.join("java"),
            manager,
            ServerAccountStore::load(root.join("accounts.json"))?,
        );
        let created = state.create_instance(&request("source", "1.20.1"))?;
        let source = state.instance_by_id(&created.id)?;
        for file in [
            "config/example.toml",
            "defaultconfigs/server.toml",
            "resourcepacks/test.zip",
            "shaderpacks/shader.zip",
            "saves/test/level.dat",
            "options.txt",
            "scripts/test.js",
        ] {
            let path = source.game_root.join(file);
            fs::create_dir_all(path.parent().unwrap())?;
            fs::write(path, b"original")?;
        }
        let selection = Selection {
            source_id: source.id.clone(),
            game: "1.21.1".into(),
            loader: None,
            mods: true,
            config: true,
            resources: false,
        };
        Ok((state, source, selection))
    }
    fn approve(source: &ActiveInstance, selection: &Selection) -> Result<Approval> {
        let (plan, _) = inspect(source, selection, None, &CancelToken::new())?;
        Ok(Approval {
            selection: selection.clone(),
            fingerprint: plan.fingerprint,
            disable_mods: plan.force_disabled,
        })
    }

    #[test]
    fn change_preserves_source_and_isolates_incompatible_mods() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (state, source, selection) = fixture(root.path())?;
        fs::create_dir_all(source.game_root.join("mods"))?;
        fs::write(source.game_root.join("mods/test.jar"), b"unknown")?;
        let approval = approve(&source, &selection)?;
        assert!(approval.disable_mods);
        let mut bypass = approve(&source, &selection)?;
        bypass.disable_mods = false;
        assert!(
            apply(
                &state,
                request("target", "1.21.1"),
                bypass,
                &CancelToken::new(),
                |_| panic!()
            )
            .is_err()
        );
        let next = apply(
            &state,
            request("target", "1.21.1"),
            approval,
            &CancelToken::new(),
            |id| {
                assert_eq!(state.active_instance()?.id, id);
                state
                    .list_instances()?
                    .instances
                    .into_iter()
                    .find(|v| v.id == id)
                    .context("missing target")
            },
        )?;
        let target = state.instance_by_id(&next.id)?;
        assert_ne!(source.game_root, target.game_root);
        assert_eq!(target.memory_mb, 6144);
        assert!(target.server.is_empty() && !target.auto_join);
        assert_eq!(
            fs::read(target.game_root.join("mods/test.jar.disabled"))?,
            b"unknown"
        );
        assert!(source.game_root.join("mods/test.jar").is_file());
        for relative in [
            "saves",
            "options.txt",
            "resourcepacks",
            "shaderpacks",
            "scripts",
            "mods/test.jar",
        ] {
            assert!(!target.game_root.join(relative).exists());
            assert!(source.game_root.join(relative).exists());
        }
        fs::write(target.game_root.join("config/example.toml"), b"new")?;
        assert_eq!(
            fs::read(source.game_root.join("config/example.toml"))?,
            b"original"
        );
        state.switch_instance(&source.id)?;
        assert_eq!(
            state.active_instance()?.minecraft_version.as_deref(),
            Some("1.20.1")
        );
        Ok(())
    }

    #[test]
    fn stale_files_failed_install_and_cancel_restore_previous_active() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (state, source, mut selection) = fixture(root.path())?;
        selection.resources = true;
        let previous = state.create_instance(&request("other", "1.20.1"))?;
        let count = state.list_instances()?.instances.len();
        for mode in 0..3 {
            let approval = approve(&source, &selection)?;
            if mode == 0 {
                fs::write(source.game_root.join("resourcepacks/test.zip"), b"changed")?;
            }
            let token = CancelToken::new();
            let error = apply(&state, request("new", "1.21.1"), approval, &token, |id| {
                assert_ne!(mode, 0);
                assert!(
                    state
                        .instance_by_id(&id)?
                        .game_root
                        .join("resourcepacks/test.zip")
                        .is_file()
                );
                if mode == 1 {
                    anyhow::bail!("network unavailable");
                }
                token.cancel();
                state
                    .list_instances()?
                    .instances
                    .into_iter()
                    .find(|v| v.id == id)
                    .context("missing target")
            })
            .unwrap_err();
            match mode {
                0 => assert!(error.to_string().contains("重新检查")),
                1 => assert!(error.to_string().contains("network unavailable")),
                _ => assert!(launcher_core::is_cancelled_error(&error)),
            }
            assert_eq!(state.list_instances()?.instances.len(), count);
            assert_eq!(state.active_instance()?.id, previous.id);
        }
        Ok(())
    }

    #[test]
    fn fabric_metadata_respects_target_version_and_loader() -> Result<()> {
        use std::io::Write;
        let root = tempfile::tempdir()?;
        let (_state, source, mut target) = fixture(root.path())?;
        fs::create_dir_all(source.game_root.join("mods"))?;
        let mut zip =
            zip::ZipWriter::new(fs::File::create(source.game_root.join("mods/demo.jar"))?);
        zip.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())?;
        zip.write_all(br#"{"schemaVersion":1,"id":"example","version":"1.2.3","depends":{"minecraft":"1.21.1"}}"#)?;
        drop(zip.finish()?);
        target.loader = Some(LoaderRef {
            kind: LoaderKind::Fabric,
            version: "0.16.10".into(),
        });
        let (preview, _) = inspect(&source, &target, None, &CancelToken::new())?;
        assert_eq!(preview.enabled, 1);
        assert!(!preview.force_disabled, "{:?}", preview.report);
        target.game = "1.20.1".into();
        assert!(approve(&source, &target)?.disable_mods);
        target.loader = Some(LoaderRef {
            kind: LoaderKind::Forge,
            version: "47.4.22".into(),
        });
        assert!(approve(&source, &target)?.disable_mods);
        Ok(())
    }

    #[test]
    fn shared_source_never_copies_the_installation_root() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (state, _, mut target) = fixture(root.path())?;
        let mut base = request("shared", "1.20.1");
        base.isolation = IsolationMode::Shared;
        let shared = state.create_instance(&base)?;
        let source = state.instance_by_id(&shared.id)?;
        assert_eq!(source.game_root, state.install_root);
        fs::write(source.game_root.join("private.txt"), b"untouched")?;
        target.source_id = source.id.clone();
        let approval = approve(&source, &target)?;
        let view = apply(
            &state,
            request("copy", "1.21.1"),
            approval,
            &CancelToken::new(),
            |id| {
                state
                    .list_instances()?
                    .instances
                    .into_iter()
                    .find(|v| v.id == id)
                    .context("missing target")
            },
        )?;
        let new_root = state.instance_by_id(&view.id)?.game_root;
        assert_ne!(new_root, source.game_root);
        assert!(!new_root.join("private.txt").exists());
        assert!(source.game_root.join("private.txt").exists());
        Ok(())
    }

    #[test]
    fn rejects_unchanged_and_inconsistent_targets() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (_, source, mut selection) = fixture(root.path())?;
        selection.game = "1.20.1".into();
        assert!(validate(&source, &selection).is_err());
        selection.loader = Some(LoaderRef {
            kind: LoaderKind::NeoForge,
            version: "21.1.268".into(),
        });
        assert!(validate(&source, &selection).is_err());
        selection.game = "1.21.1".into();
        validate(&source, &selection)?;
        selection.game = "../bad".into();
        assert!(validate(&source, &selection).is_err());
        Ok(())
    }
}
