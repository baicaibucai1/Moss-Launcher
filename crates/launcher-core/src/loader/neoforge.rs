use super::*;
use crate::version::{download_artifact, maven_relative_path};

// Immutable releases previously validated against the upstream SHA-256.
// In particular BMCLAPI serves the installer but not its .sha256 sidecar.
pub(super) fn installer_hash(
    client: &Client,
    loader: &str,
    url: &str,
    cancel: &CancelToken,
) -> Result<String> {
    cancel.check()?;
    match loader {
        "21.10.64" => Ok("6adb1f063358b22b050834323a4f68df47c93d082bc49a8a0a97aec22b789427".into()),
        "21.1.268" => Ok("6e9da1f350ab34b303ebdec2d446389bd176632d84b61f7ba52eb5a80086c8ff".into()),
        _ => fetch_sha256(client, url, cancel)
            .context("无法获取 NeoForge 官方 SHA-256。请检查 maven.neoforged.net 连接后重试，不会运行未校验的安装器"),
    }
}

pub(super) fn profile(installer: &Path, game: &str, loader: &str) -> Result<Value> {
    let mut archive = zip::ZipArchive::new(File::open(installer)?)?;
    let file = archive
        .by_name("install_profile.json")
        .context("NeoForge 安装器缺少安装清单")?;
    const MAX: u64 = 4 * 1024 * 1024;
    anyhow::ensure!(file.size() <= MAX, "NeoForge 安装清单过大");
    let mut doc: Value = serde_json::from_reader(file.take(MAX + 1))?;
    anyhow::ensure!(
        doc["minecraft"] == game && doc["version"] == format!("neoforge-{loader}"),
        "NeoForge 安装器与所选版本不匹配，请检查游戏和加载器版本"
    );
    // Java also downloads game libraries from the embedded launch profile.
    // Resolve both sets through Moss so the same mirror and hash policy applies.
    let launch = archive
        .by_name("version.json")
        .context("NeoForge 安装器缺少启动清单")?;
    anyhow::ensure!(launch.size() <= MAX, "NeoForge 启动清单过大");
    let version: Value = serde_json::from_reader(launch.take(MAX + 1))?;
    anyhow::ensure!(
        version["id"] == doc["version"] && version["inheritsFrom"] == game,
        "NeoForge 启动清单与所选版本不匹配"
    );
    let libraries = doc["libraries"]
        .as_array_mut()
        .context("NeoForge 安装清单缺少依赖")?;
    for lib in version["libraries"]
        .as_array()
        .context("NeoForge 启动清单缺少依赖")?
    {
        let artifact = &lib["downloads"]["artifact"];
        if artifact["sha1"].is_string()
            && !libraries
                .iter()
                .any(|l| l["downloads"]["artifact"] == *artifact)
        {
            libraries.push(lib.clone());
        }
    }
    Ok(doc)
}

pub(super) fn client_path(paths: &GamePaths, loader: &str, coordinate: &str) -> Result<PathBuf> {
    anyhow::ensure!(
        coordinate == format!("[net.neoforged:minecraft-client-patched:{loader}]")
            || coordinate == format!("[net.neoforged:neoforge:{loader}:client]"),
        "无法识别 NeoForge {loader} 安装清单中的客户端产物 {coordinate}，请核对加载器版本"
    );
    let relative = maven_relative_path(&coordinate[1..coordinate.len() - 1])?
        .context("NeoForge 客户端产物坐标无效")?;
    paths::safe_destination(&paths.runtime_root, &format!("libraries/{relative}"))
}

// Some installers use the NeoForm timestamp in the local Maven coordinate,
// even though the mapping content is still from the base game manifest.
pub(super) fn mapping_version<'a>(profile: &'a Value, game: &str) -> Option<&'a str> {
    let version = profile
        .pointer("/data/MOJMAPS/client")?
        .as_str()?
        .strip_prefix("[net.minecraft:client:")?
        .strip_suffix(":mappings@txt]")?;
    if version == game {
        return Some(version);
    }
    let stamp = version.strip_prefix(game)?.strip_prefix('-')?;
    let (date, time) = stamp.split_once('.')?;
    (date.len() == 8
        && time.len() == 6
        && date.bytes().chain(time.bytes()).all(|c| c.is_ascii_digit()))
    .then_some(version)
}

// LegacyInstaller's PostProcessors only skips DOWNLOAD_MOJMAPS on a hit
// under /maven on its classpath. The processor deletes a pre-existing target
// before fetching the manifest again. Supply one verified data resource and
// leave the signed installer and processor instructions untouched.
pub(super) fn mapping_cache(game: &str, verified: &Path) -> Result<tempfile::TempPath> {
    validate_version_component(game, "Minecraft 版本")?;
    let temp = tempfile::Builder::new()
        .prefix("moss-mappings-")
        .suffix(".zip")
        .tempfile()?;
    let mut zip = zip::ZipWriter::new(temp);
    zip.start_file(
        format!("maven/minecraft/{game}/client_mappings.txt"),
        zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored),
    )?;
    std::io::copy(&mut File::open(verified)?, &mut zip)?;
    Ok(zip.finish()?.into_temp_path())
}

pub(super) fn valid_client(file: &Path) -> bool {
    File::open(file)
        .ok()
        .and_then(|f| zip::ZipArchive::new(f).ok())
        .is_some_and(|mut zip| {
            zip.by_name("net/minecraft/client/main/Main.class")
                .is_ok_and(|main| main.size() > 0)
        })
}

pub(super) fn reusable(paths: &GamePaths, version_dir: &Path, loader: &str) -> bool {
    if !complete_marker_matches(version_dir, LoaderKind::NeoForge, loader) {
        return false;
    }
    let Ok(marker) = fs::read_to_string(version_dir.join(COMPLETE_MARKER)) else {
        return false;
    };
    let legacy = format!("[net.neoforged:neoforge:{loader}:client]");
    let coordinate = marker.lines().nth(2).unwrap_or(&legacy);
    client_path(paths, loader, coordinate).is_ok_and(|path| valid_client(&path))
}

// Resolve installer dependencies before invoking Java. The official installer
// reuses matching files but cannot participate in Moss's mirror selection.
pub(super) fn prepare_libraries(
    client: &Client,
    paths: &GamePaths,
    profile: &Value,
    progress: &mut impl FnMut(LoaderInstallProgress),
    cancel: &CancelToken,
) -> Result<()> {
    let libs = profile["libraries"]
        .as_array()
        .context("NeoForge 安装清单缺少运行库列表")?;
    let mut seen = std::collections::HashSet::new();
    let mut pending = Vec::new();
    for lib in libs {
        cancel.check()?;
        let artifact = &lib["downloads"]["artifact"];
        let Some(url) = artifact["url"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let path = artifact["path"].as_str().context("NeoForge 依赖缺少路径")?;
        if ![
            "https://maven.neoforged.net/releases/",
            "https://libraries.minecraft.net/",
            "https://maven.minecraftforge.net/",
        ]
        .iter()
        .any(|prefix| url.strip_prefix(prefix) == Some(path))
        {
            continue;
        }
        if seen.insert(path.to_ascii_lowercase()) {
            pending.push((path.rsplit('/').next().unwrap_or(path), artifact));
        }
    }
    // Keep writes to a single destination serialized. Join the entire batch
    // before allowing the Java installer or a recovery pass to reuse the files.
    const WORKERS: usize = 4;
    for (index, batch) in pending.chunks(WORKERS).enumerate() {
        cancel.check()?;
        let start = index * WORKERS;
        progress(LoaderInstallProgress {
            stage: "downloading",
            message: format!(
                "正在校验 NeoForge 依赖 {}–{}/{}",
                start + 1,
                start + batch.len(),
                pending.len()
            ),
        });
        thread::scope(|scope| -> Result<()> {
            let workers = batch
                .iter()
                .map(|&(name, artifact)| {
                    scope.spawn(move || {
                        download_artifact(client, paths, artifact, cancel).with_context(|| {
                    format!("NeoForge 依赖 {name} 未就绪，请检查下载设置后重试。已校验文件将复用")
                })
                    })
                })
                .collect::<Vec<_>>();
            for worker in workers {
                worker
                    .join()
                    .map_err(|_| anyhow::anyhow!("NeoForge 依赖校验线程异常退出"))??;
            }
            Ok(())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_mapping_cache_contains_only_the_expected_resource() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let source = temp.path().join("verified.txt");
        fs::write(&source, b"verified")?;
        let path = mapping_cache("1.21.10", &source)?;
        let mut zip = zip::ZipArchive::new(File::open(&path)?)?;
        assert_eq!(zip.len(), 1);
        let mut text = String::new();
        zip.by_name("maven/minecraft/1.21.10/client_mappings.txt")?
            .read_to_string(&mut text)?;
        assert_eq!(text, "verified");
        assert!(mapping_cache("../escape", &source).is_err());
        Ok(())
    }

    #[test]
    fn mapping_cache_follows_the_installer_without_crossing_game_versions() {
        for (game, version, expected) in [
            ("1.21.1", "1.21.1-20240808.144430", true),
            ("1.21.10", "1.21.10", true),
            ("1.21.1", "1.21.10", false),
            ("1.21.1", "1.21.1-../../other", false),
        ] {
            let doc = json!({"data":{"MOJMAPS":{"client":format!("[net.minecraft:client:{version}:mappings@txt]")}}});
            assert_eq!(mapping_version(&doc, game), expected.then_some(version));
        }
    }

    // Does not launch Minecraft, download game assets or use the user's runtime.
    #[test]
    #[ignore = "requires JAVA_HOME (21), network and a headless NeoForge installer"]
    fn headless_211064() -> Result<()> {
        let root = std::env::temp_dir().join(format!("moss-neo-{}", unix_nanos()));
        fs::create_dir(&root)?;
        let result = run(&GamePaths::new(root.clone()));
        if result.is_err()
            && let Ok(tail) = read_log_tail(
                &loader_log_path(&GamePaths::new(root.clone()), "test"),
                16384,
            )
        {
            for line in tail
                .lines()
                .filter(|s| !s.trim_start().starts_with("at "))
                .rev()
                .take(16)
            {
                eprintln!("{line}");
            }
        }
        fs::remove_dir_all(root)?;
        result
    }

    #[test]
    #[ignore = "checks the pinned releases with the NeoForge Maven repository"]
    fn upstream_hashes() -> Result<()> {
        let client = http::client()?;
        for loader in ["21.10.64", "21.1.268"] {
            let url = format!(
                "{NEOFORGE_MAVEN}/net/neoforged/neoforge/{loader}/neoforge-{loader}-installer.jar"
            );
            let cancel = CancelToken::new();
            assert_eq!(
                installer_hash(&client, loader, &url, &cancel)?,
                fetch_sha256(&client, &url, &cancel)?
            );
        }
        Ok(())
    }

    fn run(paths: &GamePaths) -> Result<()> {
        let java = PathBuf::from(std::env::var_os("JAVA_HOME").context("JAVA_HOME")?).join(
            if cfg!(windows) {
                "bin/java.exe"
            } else {
                "bin/java"
            },
        );
        // Refuse the upstream Maven host for this one test client. Other
        // requests keep the normal proxy and HTTPS verification.
        let mut builder = Client::builder()
            .user_agent(format!(
                "{}/{}",
                crate::LAUNCHER_NAME,
                crate::LAUNCHER_VERSION
            ))
            .redirect(http::safe_redirect_policy(10))
            .connect_timeout(Duration::from_secs(10))
            .proxy(reqwest::Proxy::custom(|url| {
                (url.host_str() == Some("maven.neoforged.net")).then_some("http://127.0.0.1:0")
            }));
        if let Some(proxy) = http::configured_proxy() {
            builder = builder.proxy(reqwest::Proxy::all(proxy)?);
        }
        let client = builder.build()?;
        let cancel = CancelToken::new();
        let game = "1.21.10";
        let loader = "21.10.64";
        let url = format!(
            "{NEOFORGE_MAVEN}/net/neoforged/neoforge/{loader}/neoforge-{loader}-installer.jar"
        );
        let hash = installer_hash(&client, loader, &url, &cancel)?;
        let report =
            download_loader_installer(&client, paths, "installer.jar", &url, Some(&hash), &cancel)?;
        use download::DownloadSourceKind::{Mirror, Official};
        assert_eq!(
            report.attempts.iter().map(|a| a.source).collect::<Vec<_>>(),
            [Official, Mirror]
        );
        assert!(report.attempts[0].failure_kind.is_some());
        let installer = paths.runtime_root.join("installer.jar");
        let doc = profile(&installer, game, loader)?;
        let coordinate = doc["data"]["PATCHED"]["client"].as_str().unwrap();
        let patched = client_path(paths, loader, coordinate)?;
        let meta = crate::version::download_verified(
            &client,
            paths,
            "versions/1.21.10/1.21.10.json",
            "https://piston-meta.mojang.com/v1/packages/880d8898ca486746e727c46b49f596efe63eb62f/1.21.10.json",
            Some("880d8898ca486746e727c46b49f596efe63eb62f"),
            None,
            DownloadResourceKind::MinecraftMetadata,
            &cancel,
        )?;
        let vanilla: Value = serde_json::from_reader(File::open(meta)?)?;
        let jar = &vanilla["downloads"]["client"];
        crate::version::download_verified(
            &client,
            paths,
            "versions/1.21.10/1.21.10.jar",
            jar["url"].as_str().unwrap(),
            jar["sha1"].as_str(),
            jar["size"].as_u64(),
            DownloadResourceKind::Other,
            &cancel,
        )?;
        let verified = prepare_client_mappings(
            &client,
            paths,
            game,
            &vanilla["downloads"]["client_mappings"],
            &cancel,
        )?;
        let mut progress = |p: LoaderInstallProgress| eprintln!("{}", p.message);
        prepare_libraries(&client, paths, &doc, &mut progress, &cancel)?;
        ensure_launcher_profiles(&paths.runtime_root)?;
        let log = loader_log_path(paths, "test");
        let cache = mapping_cache(game, &verified)?;
        run_installer(
            &java,
            &installer,
            Some(&cache),
            &paths.runtime_root,
            &log,
            "NeoForge",
            &mut progress,
            &cancel,
        )?;
        let id = "neoforge-21.10.64";
        anyhow::ensure!(
            fs::read_to_string(&log)?.contains("Skipping mojmaps download due to local cache hit"),
            "installer did not reuse the verified mappings"
        );
        anyhow::ensure!(
            usable_profile(&paths.version_json(id), game, id) && valid_client(&patched),
            "client incomplete"
        );
        let dir = paths.version_dir(id);
        fs::write(
            dir.join(COMPLETE_MARKER),
            format!("NeoForge\n{loader}\n{coordinate}\n"),
        )?;
        anyhow::ensure!(
            reusable(paths, &dir, loader),
            "cannot reuse installer output"
        );
        Ok(())
    }
}
