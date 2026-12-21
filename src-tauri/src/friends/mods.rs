use super::Friends;
use crate::{AppState, BusyGuard, instances::ActiveInstance};
use launcher_core::{
    CancelToken, hash_file_sha256,
    http::sha1_file,
    mod_cache::ModCache,
    mod_import::{
        LocalModImportOptions, MAX_LOCAL_IMPORT_BATCH_FILES, import_local_mods, inspect_local_mods,
    },
    modrinth::{ModrinthClient, ModrinthFile, ModrinthVersion, sanitize_filename},
    mods::{
        MAX_LOCAL_MOD_BYTES, MAX_MODS_ENTRIES, MAX_SCAN_MOD_BYTES, ModScanReport,
        scan_instance_mods_with_cache,
    },
    paths::safe_destination_for_inspection,
};
use mossbridge_protocol::{LoaderKind, LoaderRef};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    fs,
    sync::Arc,
};
use tauri::State;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Mod {
    name: String,
    version: String,
    sha1: String,
    sha256: String,
    size: u64,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Manifest {
    game: String,
    loader: Option<LoaderRef>,
    mods: Vec<Mod>,
}

fn safe_text(s: &str) -> bool {
    s.len() <= 256
        && !s.chars().any(|c| {
            c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

fn loader(instance: &ActiveInstance) -> Option<LoaderRef> {
    instance
        .loader
        .clone()
        .filter(|l| l.kind != LoaderKind::Vanilla)
}

fn scan(instance: &ActiveInstance, cache: &mut ModCache) -> anyhow::Result<ModScanReport> {
    let report = scan_instance_mods_with_cache(&instance.game_root, cache)?;
    anyhow::ensure!(!report.truncated, "实例模组清单不完整，请检查 Mod 列表");
    Ok(report)
}

impl Manifest {
    pub(super) fn validate(&self) -> anyhow::Result<()> {
        anyhow::ensure!(
            safe_text(&self.game) && !self.game.is_empty() && self.mods.len() <= MAX_MODS_ENTRIES
        );
        anyhow::ensure!(self.loader.is_some() || self.mods.is_empty());
        if let Some(loader) = &self.loader {
            anyhow::ensure!(loader.kind != LoaderKind::Vanilla);
            anyhow::ensure!(safe_text(&loader.version));
        }
        let mut seen = HashSet::new();
        for item in &self.mods {
            anyhow::ensure!(safe_text(&item.name) && safe_text(&item.version));
            anyhow::ensure!(
                item.sha1.len() == 40
                    && item.sha256.len() == 64
                    && item
                        .sha1
                        .bytes()
                        .chain(item.sha256.bytes())
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            );
            anyhow::ensure!(
                seen.insert(&item.sha256) && (1..=MAX_SCAN_MOD_BYTES).contains(&item.size)
            );
        }
        Ok(())
    }

    pub(super) fn from_instance(
        state: &AppState,
        instance: &ActiveInstance,
    ) -> anyhow::Result<Self> {
        let mut cache = ModCache::new(crate::library::mod_cache_dir(state)?);
        let mut list = Self {
            game: instance
                .minecraft_version
                .clone()
                .ok_or_else(|| anyhow::anyhow!("无法确定运行中的游戏版本"))?,
            loader: loader(instance),
            mods: Vec::new(),
        };
        let mut seen = HashSet::new();
        if list.loader.is_some() {
            for item in scan(instance, &mut cache)?.mods {
                // Local telemetry is optional on each end of a connection.
                if !item.enabled
                    || item.mod_id == "moss_performance"
                    || !seen.insert(item.sha256.clone())
                {
                    continue;
                }
                let path =
                    safe_destination_for_inspection(&instance.game_root, &item.relative_path)?;
                let meta = fs::symlink_metadata(&path)?;
                anyhow::ensure!(
                    meta.is_file()
                        && !launcher_core::is_link_or_reparse(&meta)
                        && meta.len() == item.size
                );
                list.mods.push(Mod {
                    name: item.name,
                    version: item.version,
                    sha1: sha1_file(&path)?,
                    sha256: item.sha256,
                    size: item.size,
                });
            }
        }
        list.validate()
            .map_err(|_| anyhow::anyhow!("模组清单格式或大小异常，请检查 Mod 列表"))?;
        Ok(list)
    }

    fn compatible(&self, instance: &ActiveInstance) -> bool {
        instance.minecraft_version.as_deref() == Some(&self.game) && self.loader == loader(instance)
    }

    fn missing(&self, report: &ModScanReport) -> Vec<Mod> {
        let installed: HashSet<_> = report
            .mods
            .iter()
            .filter(|m| m.enabled)
            .map(|m| &m.sha256)
            .collect();
        self.mods
            .iter()
            .filter(|m| !installed.contains(&m.sha256))
            .cloned()
            .collect()
    }

    fn extras(&self, report: &ModScanReport) -> Vec<String> {
        let expected: HashSet<_> = self.mods.iter().map(|m| &m.sha256).collect();
        report
            .mods
            .iter()
            .filter(|m| {
                m.enabled && m.mod_id != "moss_performance" && !expected.contains(&m.sha256)
            })
            .map(|m| format!("{} {}", m.name, m.version))
            .collect()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Plan {
    game: String,
    loader: Option<LoaderRef>,
    compatible: bool,
    total: usize,
    missing: Vec<Mod>,
    extras: Vec<String>,
}

fn environment(friends: &Friends, id: u32) -> anyhow::Result<Option<Arc<Manifest>>> {
    let room = friends
        .snapshot()
        .filter(|r| r.id == id && !r.host && r.phase == "ready")
        .ok_or_else(|| anyhow::anyhow!("联机已结束，请重新加入"))?;
    Ok(room.manifest)
}

fn target(state: &AppState, instance_id: &str) -> anyhow::Result<ActiveInstance> {
    let instance = state.active_instance()?;
    anyhow::ensure!(instance.id == instance_id, "当前实例已切换，请重新检查");
    Ok(instance)
}

#[tauri::command]
pub(crate) async fn friend_mod_plan(
    state: State<'_, AppState>,
    id: u32,
    instance_id: String,
) -> Result<Option<Plan>, String> {
    let state = state.inner().clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
        let Some(manifest) = environment(&state.friends, id)? else {
            return Ok(None);
        };
        let instance = target(&state, &instance_id)?;
        let mut cache = ModCache::new(crate::library::mod_cache_dir(&state)?);
        let (missing, extras) = if manifest.loader.is_none() || !manifest.compatible(&instance) {
            (manifest.mods.clone(), vec![])
        } else {
            let report = scan(&instance, &mut cache)?;
            (manifest.missing(&report), manifest.extras(&report))
        };
        environment(&state.friends, id)?;
        Ok(Some(Plan {
            game: manifest.game.clone(),
            loader: manifest.loader.clone(),
            compatible: manifest.compatible(&instance),
            total: manifest.mods.len(),
            missing,
            extras,
        }))
    })
    .await
    .map_err(|_| "无法检查联机环境")?
    .map_err(|e| e.to_string())
}

fn lookup_file<'a>(version: &'a ModrinthVersion, item: &Mod) -> Option<&'a ModrinthFile> {
    version.files.iter().find(|f| {
        f.hashes.sha1.as_ref() == Some(&item.sha1)
            && f.size == item.size
            && f.filename.to_ascii_lowercase().ends_with(".jar")
            && sanitize_filename(&f.filename).is_ok_and(|name| name == f.filename)
            && f.url.starts_with("https://cdn.modrinth.com/")
    })
}

fn install(
    state: &AppState,
    id: u32,
    instance_id: &str,
    approved: Vec<String>,
    cancel: CancelToken,
) -> anyhow::Result<usize> {
    let _busy = BusyGuard::acquire(state).ok_or_else(|| anyhow::anyhow!("请等待其他任务结束"))?;
    anyhow::ensure!(state.active_launch()?.is_none(), "请先退出游戏再安装模组");
    let manifest =
        environment(&state.friends, id)?.ok_or_else(|| anyhow::anyhow!("房间没有提供模组清单"))?;
    let instance = target(state, instance_id)?;
    anyhow::ensure!(manifest.compatible(&instance), "请先切换到与房主匹配的实例");
    let cache_root = crate::library::mod_cache_dir(state)?;
    let mut cache = ModCache::new(cache_root.clone());
    let missing = manifest.missing(&scan(&instance, &mut cache)?);
    anyhow::ensure!(
        !missing.is_empty() && missing.iter().map(|m| &m.sha256).eq(&approved),
        "模组列表已变化，请重新检查"
    );
    let client = ModrinthClient::official()?;
    anyhow::ensure!(
        missing.iter().map(|m| m.size).sum::<u64>() <= MAX_SCAN_MOD_BYTES,
        "本次缺少的模组总大小超过 2 GiB，请先通过整合包安装，再重新检查"
    );
    let mut found = BTreeMap::new();
    for batch in missing.chunks(100) {
        cancel.check()?;
        let hashes = batch.iter().map(|m| m.sha1.clone()).collect::<Vec<_>>();
        found.extend(client.version_files_by_sha1_with_cancel(&hashes, &cancel)?);
    }
    // Neither paths nor download URLs come from the peer. Prepare verified
    // files in isolation, then use the same non-replacing importer as local JARs.
    let staging = tempfile::tempdir()?;
    let mut files = vec![];
    for item in &missing {
        cancel.check()?;
        if item.size > MAX_LOCAL_MOD_BYTES {
            continue;
        }
        let Some(version) = found.get(&item.sha1) else {
            continue;
        };
        let Some(file) = lookup_file(version, item) else {
            continue;
        };
        let cached = client.cache_version_file(
            &cache_root.join("friends"),
            version,
            file,
            &cancel,
            |_| {},
        )?;
        let path = staging.path().join(&file.filename);
        anyhow::ensure!(!path.exists(), "待下载的模组存在同名文件，请手动核对");
        fs::copy(cached, &path)?;
        anyhow::ensure!(
            hash_file_sha256(&path)? == item.sha256,
            "下载文件与房主清单不一致，已停止安装"
        );
        files.push(path.to_string_lossy().into_owned());
    }
    if !files.is_empty() {
        crate::backups::before_mod_update(state, &instance, &cancel)?;
    }
    import_verified(&instance, &mut cache, &missing, &files, &cancel, || {
        environment(&state.friends, id)?;
        target(state, instance_id)?;
        Ok(())
    })
}

fn import_verified(
    instance: &ActiveInstance,
    cache: &mut ModCache,
    missing: &[Mod],
    files: &[String],
    cancel: &CancelToken,
    check_room: impl Fn() -> anyhow::Result<()>,
) -> anyhow::Result<usize> {
    let mut imported = 0;
    for batch in files.chunks(MAX_LOCAL_IMPORT_BATCH_FILES) {
        cancel.check()?;
        check_room()?;
        // Match the archive metadata against the labels shown at confirmation.
        // A peer must not be able to describe a different JAR as a familiar mod.
        let preview = inspect_local_mods(&instance.game_root, cache, batch)?;
        for item in preview.items.iter().filter(|i| i.safe_to_import) {
            anyhow::ensure!(
                missing.iter().any(|m| m.sha256 == item.sha256
                    && m.name == item.name
                    && m.version == item.version),
                "模组信息与下载确认页不符，请手动核对文件"
            );
        }
        cancel.check()?;
        check_room()?;
        let safe: Vec<_> = preview
            .items
            .into_iter()
            .filter(|i| i.safe_to_import && i.can_import && !i.requires_confirmation)
            .map(|i| i.source_path)
            .collect();
        if safe.is_empty() {
            continue;
        }
        let result = import_local_mods(
            &instance.game_root,
            cache,
            &safe,
            &LocalModImportOptions::default(),
            cancel,
        )?;
        imported += result.imported;
    }
    Ok(imported)
}

#[tauri::command]
pub(crate) async fn install_friend_mods(
    state: State<'_, AppState>,
    id: u32,
    instance_id: String,
    approved: Vec<String>,
) -> Result<usize, String> {
    let state = state.inner().clone();
    let cancel = state
        .friends
        .snapshot()
        .filter(|v| v.id == id)
        .ok_or("联机已结束")?
        .downloads;
    tokio::task::spawn_blocking(move || install(&state, id, &instance_id, approved, cancel))
        .await
        .map_err(|_| "模组下载任务异常退出")?
        .map_err(|e| format!("未能完成模组安装，请重新检查。{e}"))
}

#[cfg(test)]
pub(super) fn fixture() -> Manifest {
    Manifest {
        game: "1.21.1".into(),
        loader: Some(LoaderRef {
            kind: LoaderKind::Fabric,
            version: "0.16.0".into(),
        }),
        mods: vec![Mod {
            name: "Example".into(),
            version: "1.0".into(),
            sha1: "a".repeat(40),
            sha256: "b".repeat(64),
            size: 50,
        }],
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instances::InstanceManager;
    use launcher_core::ServerAccountStore;

    fn setup(tmp: &tempfile::TempDir) -> (AppState, ActiveInstance) {
        let root = tmp.path().join("minecraft");
        fs::create_dir_all(&root).unwrap();
        let manager = InstanceManager::load(root.clone(), "").unwrap();
        let accounts = ServerAccountStore::load(tmp.path().join("accounts.json")).unwrap();
        let state = AppState::new(root, tmp.path().join("java"), manager, accounts);
        let created = state
            .create_instance(&crate::instances::CreateInstanceRequest {
                name: "Test".into(),
                server: String::new(),
                auto_join: false,
                minecraft_version: Some("1.21.1".into()),
                loader: fixture().loader,
                account: None,
                java: Default::default(),
                memory_mb: None,
                jvm_args: vec![],
                game_args: vec![],
                isolation: launcher_core::IsolationMode::Modded,
            })
            .unwrap();
        let instance = state.instance_by_id(&created.id).unwrap();
        (state, instance)
    }

    #[test]
    fn imports_verified_jars_only_into_the_confirmed_instance() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let (state, instance) = setup(&tmp);
        let source = tmp.path().join("example.jar");
        let mut jar = zip::ZipWriter::new(fs::File::create(&source).unwrap());
        jar.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        jar.write_all(br#"{"schemaVersion":1,"id":"example","name":"Example","version":"1.0"}"#)
            .unwrap();
        jar.finish().unwrap();
        let mut expected = fixture().mods;
        let paths = [source.to_string_lossy().into_owned()];
        let mut cache = ModCache::new(tmp.path().join("cache"));
        let cancel = CancelToken::new();
        let dest = instance.game_root.join("mods").join("example.jar");
        assert!(
            import_verified(&instance, &mut cache, &expected, &paths, &cancel, || Ok(())).is_err()
        );
        expected[0].sha256 = hash_file_sha256(&source).unwrap();
        assert!(
            import_verified(
                &instance,
                &mut cache,
                &expected,
                &paths,
                &cancel,
                || anyhow::bail!("left")
            )
            .is_err()
        );
        assert!(!dest.exists());
        assert_eq!(
            import_verified(&instance, &mut cache, &expected, &paths, &cancel, || Ok(())).unwrap(),
            1
        );
        let list = Manifest::from_instance(&state, &instance).unwrap();
        assert_eq!(list.mods[0].sha256, expected[0].sha256);
        fs::write(&dest, b"player file").unwrap();
        assert_eq!(
            import_verified(&instance, &mut cache, &expected, &paths, &cancel, || Ok(())).unwrap(),
            0
        );
        assert_eq!(fs::read(dest).unwrap(), b"player file");
    }

    #[test]
    fn does_not_require_the_hosts_performance_helper() {
        use std::io::Write;
        let tmp = tempfile::tempdir().unwrap();
        let (state, instance) = setup(&tmp);
        let dir = instance.game_root.join("mods");
        fs::create_dir_all(&dir).unwrap();
        let mut jar = zip::ZipWriter::new(fs::File::create(dir.join("helper.jar")).unwrap());
        jar.start_file(
            "META-INF/neoforge.mods.toml",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
        jar.write_all(include_bytes!(
            "../../../server-bridge/src/performance/resources/META-INF/neoforge.mods.toml"
        ))
        .unwrap();
        jar.finish().unwrap();
        assert!(
            Manifest::from_instance(&state, &instance)
                .unwrap()
                .mods
                .is_empty()
        );
    }

    #[test]
    fn only_shares_enabled_files_and_matches_content_instead_of_names() {
        let tmp = tempfile::tempdir().unwrap();
        let (state, mut instance) = setup(&tmp);
        let dir = instance.game_root.join("mods");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("one.jar"), b"first").unwrap();
        fs::write(dir.join("two.jar.disabled"), b"second").unwrap();
        let list = Manifest::from_instance(&state, &instance).unwrap();
        assert!(list.compatible(&instance));
        assert_eq!(list.mods.len(), 1);
        let json = serde_json::to_string(&list).unwrap();
        assert!(
            !json.contains("gameRoot")
                && !json.contains("relativePath")
                && !json.contains("two.jar")
        );
        fs::rename(dir.join("one.jar"), dir.join("renamed.jar")).unwrap();
        let mut cache = ModCache::new(tmp.path().join("cache"));
        assert!(
            list.missing(&scan(&instance, &mut cache).unwrap())
                .is_empty()
        );
        fs::write(dir.join("renamed.jar"), b"changed").unwrap();
        assert_eq!(list.extras(&scan(&instance, &mut cache).unwrap()).len(), 1);
        assert_eq!(list.missing(&scan(&instance, &mut cache).unwrap()).len(), 1);
        instance.minecraft_version = Some("1.20.4".into());
        assert!(!list.compatible(&instance));
        instance.loader = None;
        assert!(
            Manifest::from_instance(&state, &instance)
                .unwrap()
                .mods
                .is_empty()
        );
    }

    #[test]
    fn rejects_unsafe_or_ambiguous_manifest_entries() {
        let mut list = fixture();
        list.validate().unwrap();
        list.mods.push(list.mods[0].clone());
        assert!(list.validate().is_err());
        list.mods.pop();
        list.mods[0].sha1 = "../mods/evil.jar".into();
        assert!(list.validate().is_err());
        let mut data = serde_json::to_value(fixture()).unwrap();
        data["mods"][0]["url"] = "https://example.invalid/mod.jar".into();
        assert!(serde_json::from_value::<Manifest>(data).is_err());
    }

    #[test]
    fn only_accepts_exact_modrinth_jars() {
        let item = fixture().mods.remove(0);
        let mut file = ModrinthFile {
            filename: "mod.jar".into(),
            url: "https://cdn.modrinth.com/data/abc/mod.jar".into(),
            size: item.size,
            ..Default::default()
        };
        file.hashes.sha1 = Some(item.sha1.clone());
        let mut version = ModrinthVersion {
            files: vec![file],
            ..Default::default()
        };
        assert!(lookup_file(&version, &item).is_some());
        version.files[0].filename = "../mod.jar".into();
        assert!(lookup_file(&version, &item).is_none());
        version.files[0].filename = "mod.jar".into();
        version.files[0].url = "https://example.invalid/mod.jar".into();
        assert!(lookup_file(&version, &item).is_none());
    }
}
