use crate::{
    accounts, ops,
    serve::{self, is_link_or_reparse, sha256_file},
    verify,
};
use anyhow::{Context, Result, bail, ensure};
use mossbridge_protocol::{Announcement, server_status::ping_server};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

pub struct Project {
    pub dir: PathBuf,
    pub name: String,
    pub server: String,
    pub version: String,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "camelCase", deny_unknown_fields)]
pub enum Action {
    Dashboard,
    Overview,
    Inventory,
    Announce {
        text: Option<String>,
    },
    Update {
        name: String,
        source: String,
        stopped: bool,
        current: String,
        digest: String,
    },
    Rollback {
        name: String,
        digest: String,
        stopped: bool,
        current: String,
    },
    Account {
        id: String,
        disabled: bool,
    },
    Verify,
}

pub(crate) fn regular(path: &Path) -> Result<Option<u64>> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            ensure!(
                !is_link_or_reparse(&m) && m.is_file(),
                "需要普通文件 {}",
                path.display()
            );
            Ok(Some(m.len()))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
pub(crate) fn folder(root: &Path, part: &str) -> Result<PathBuf> {
    let path = root.join(part);
    match fs::create_dir(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e.into()),
    }
    let meta = fs::symlink_metadata(&path)?;
    ensure!(
        meta.is_dir() && !is_link_or_reparse(&meta),
        "目录不可为链接 {}",
        path.display()
    );
    Ok(path)
}
pub(crate) fn locked(root: &Path) -> Result<File> {
    let path = folder(root, ".admin")?.join("writer.lock");
    regular(&path)?;
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.try_lock().context("另一项管理操作正在执行")?;
    Ok(file)
}
pub(crate) fn atomic(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    regular(path)?;
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce).map_err(|e| anyhow::anyhow!("{e}"))?;
    let tmp = path.with_file_name(format!(".moss-{}.tmp", hex::encode(nonce)));
    let mut file = File::create_new(&tmp)?;
    let result = (|| {
        write(&mut file)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    result
}
pub fn read_announcement(public: &Path) -> Result<Option<Announcement>> {
    let path = public.join("announcement.json");
    let Some(size) = regular(&path)? else {
        return Ok(None);
    };
    ensure!(size <= 16384, "公告文件过大");
    let value: Announcement = serde_json::from_slice(&fs::read(path)?)?;
    value.validate()?;
    Ok(Some(value))
}

fn announce(root: &Path, text: Option<String>) -> Result<Value> {
    let _lock = locked(root)?;
    let public = folder(root, "public")?;
    let path = public.join("announcement.json");
    if let Some(text) = text {
        let value = Announcement {
            text: text.trim().to_owned(),
            updated_at: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        };
        value.validate()?;
        atomic(&path, |file| {
            serde_json::to_writer(file, &value)?;
            Ok(())
        })?;
    } else if regular(&path)?.is_some() {
        fs::remove_file(path)?;
    }
    Ok(json!({"ok":true,"announcement":read_announcement(&public)?}))
}

fn jar_name(name: &str) -> Result<()> {
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_uppercase();
    ensure!(
        name.len() <= 220
            && !base.is_empty()
            && name.to_ascii_lowercase().ends_with(".jar")
            && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            && !name.chars().any(char::is_control)
            && !matches!(
                base.as_str(),
                "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
            )
            && !((base.starts_with("COM") || base.starts_with("LPT"))
                && base.chars().count() == 4
                && base.ends_with([
                    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³'
                ])),
        "请选择单个 JAR 文件名"
    );
    Ok(())
}
fn digest_name(name: &str) -> bool {
    name.len() == 64
        && name
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}
fn identities(name: &str, bytes: &[u8]) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    if name.ends_with(".toml") {
        let manifest: toml::Value = toml::from_str(std::str::from_utf8(bytes)?)?;
        for item in manifest
            .get("mods")
            .and_then(|v| v.as_array())
            .context("缺少 mods 元数据")?
        {
            if let Some(id) = item.get("modId").and_then(|v| v.as_str()) {
                let loader = if name.ends_with("neoforge.mods.toml") {
                    "neoforge"
                } else {
                    "forge"
                };
                keys.push(format!("{loader}:{id}"));
            }
        }
    } else {
        let value: Value = serde_json::from_slice(bytes)?;
        match name {
            "fabric.mod.json" => keys.push(format!(
                "fabric:{}",
                value["id"].as_str().context("缺少 Fabric ID")?
            )),
            "quilt.mod.json" => keys.push(format!(
                "quilt:{}",
                value["quilt_loader"]["id"]
                    .as_str()
                    .context("缺少 Quilt ID")?
            )),
            "mcmod.info" => {
                for entry in value
                    .as_array()
                    .or_else(|| value["modList"].as_array())
                    .context("无法识别旧版元数据")?
                {
                    if let Some(id) = entry["modid"].as_str() {
                        keys.push(format!("legacy:{id}"));
                    }
                }
            }
            _ => bail!("不支持的模组声明"),
        }
    }
    ensure!(keys.iter().all(|id| !id.ends_with(':')), "模组编号为空");
    Ok(keys)
}
fn jar_ids(path: &Path, validate_all: bool) -> Result<Vec<String>> {
    let size = regular(path)?.context("找不到指定模组文件")?;
    ensure!(size > 0 && size <= 512 * 1024 * 1024, "JAR 大小超出限制");
    let mut archive = zip::ZipArchive::new(File::open(path)?).context("JAR 文件损坏")?;
    ensure!(archive.len() <= 100_000, "JAR 条目过多");
    let mut budget = 2 * 1024 * 1024 * 1024_u64;
    let mut ids = Vec::new();
    let mut metadata_bytes = 0_u64;
    for n in 0..archive.len() {
        let entry = archive.by_index(n)?;
        ensure!(
            entry.enclosed_name().is_some() && entry.size() <= budget,
            "JAR 包含异常条目"
        );
        let marker = matches!(
            entry.name(),
            "fabric.mod.json"
                | "quilt.mod.json"
                | "META-INF/mods.toml"
                | "META-INF/neoforge.mods.toml"
                | "mcmod.info"
        );
        let expected = entry.size();
        let actual = if marker {
            metadata_bytes += expected;
            ensure!(
                metadata_bytes <= 4 * 1024 * 1024 && expected <= 1024 * 1024,
                "模组元数据过大"
            );
            let name = entry.name().to_string();
            let mut bytes = Vec::new();
            entry.take(expected + 1).read_to_end(&mut bytes)?;
            ids.extend(identities(&name, &bytes)?);
            bytes.len() as u64
        } else if validate_all {
            io::copy(&mut entry.take(expected + 1), &mut io::sink())?
        } else {
            expected
        };
        ensure!(expected == actual, "JAR 条目不完整");
        budget -= actual;
    }
    ensure!(!ids.is_empty(), "没有发现支持的模组元数据");
    ids.sort();
    ids.dedup();
    Ok(ids)
}
fn checked_jar(path: &Path) -> Result<(String, Vec<String>)> {
    regular(path)?.context("找不到指定模组文件")?;
    let digest = sha256_file(path)?;
    let ids = jar_ids(path, true)?;
    ensure!(sha256_file(path)? == digest, "验证期间文件已变化");
    Ok((digest, ids))
}
fn mods(root: &Path) -> Result<PathBuf> {
    folder(&folder(root, "server")?, "mods")
}
fn history(root: &Path, name: &str) -> Result<PathBuf> {
    jar_name(name)?;
    folder(&folder(&folder(root, ".admin")?, "versions")?, name)
}
fn jar_paths(dir: PathBuf) -> Result<Vec<(String, PathBuf)>> {
    let mut files = vec![];
    for item in fs::read_dir(dir)? {
        let entry = item?;
        let name = entry
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("文件名必须为 UTF-8"))?;
        if !name.to_ascii_lowercase().ends_with(".jar") {
            continue;
        }
        if jar_name(&name).is_err()
            || is_link_or_reparse(&entry.metadata()?)
            || !entry.file_type()?.is_file()
        {
            continue;
        }
        files.push((name, entry.path()));
    }
    Ok(files)
}

fn inventory(root: &Path) -> Result<Value> {
    let mut installed = vec![];
    let mut incoming = vec![];
    for (dir, current) in [(mods(root)?, true), (folder(root, "incoming")?, false)] {
        for (name, path) in jar_paths(dir)? {
            let bytes = regular(&path)?.context("文件已变化")?;
            let ids = jar_ids(&path, false).ok();
            let digest = sha256_file(&path)?;
            if current {
                let mut versions = vec![];
                for item in fs::read_dir(history(root, &name)?)? {
                    let entry = item?;
                    let hash = entry.file_name().to_string_lossy().into_owned();
                    if digest_name(&hash) && hash != digest && regular(&entry.path())?.is_some() {
                        let time = entry
                            .metadata()?
                            .modified()?
                            .duration_since(UNIX_EPOCH)?
                            .as_secs();
                        versions.push(json!({"digest":hash,"savedAt":time}));
                    }
                }
                versions.sort_by_key(|v| std::cmp::Reverse(v["savedAt"].as_u64()));
                installed
                    .push(json!({"name":name,"bytes":bytes,"digest":digest,"versions":versions,"ids":ids}));
            } else {
                incoming.push(json!({"name":name,"bytes":bytes,"digest":digest,"ids":ids}));
            }
        }
    }
    for group in [&mut installed, &mut incoming] {
        group.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    }
    Ok(json!({"installed":installed,"incoming":incoming}))
}

fn copy_verified(src: &Path, dest: &Path, digest: &str) -> Result<()> {
    use sha2::{Digest, Sha256};
    atomic(dest, |file| {
        let mut hash = Sha256::new();
        let mut input = File::open(src)?;
        let mut buf = [0; 65536];
        loop {
            let n = input.read(&mut buf)?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])?;
            hash.update(&buf[..n]);
        }
        ensure!(
            hex::encode(hash.finalize()) == digest,
            "复制期间文件发生变化"
        );
        Ok(())
    })
}

fn replace(
    root: &Path,
    name: &str,
    source: Option<&str>,
    expected: &str,
    current: Option<&str>,
    stopped: bool,
) -> Result<Value> {
    ensure!(stopped, "请先停止游戏服务器并明确确认 --stopped");
    jar_name(name)?;
    let _lock = locked(root)?;
    let path = mods(root)?.join(name);
    let (old, old_ids) = checked_jar(&path)?;
    ensure!(current.is_none_or(|c| c == old), "当前模组已变化，请刷新");
    let versions = history(root, name)?;
    let candidate = if let Some(filename) = source {
        jar_name(filename)?;
        folder(root, "incoming")?.join(filename)
    } else {
        ensure!(digest_name(expected), "无效的历史版本编号");
        versions.join(expected)
    };
    let (digest, new_ids) = checked_jar(&candidate)?;
    ensure!(old_ids == new_ids, "模组 ID 或加载器不匹配，已停止替换");
    ensure!(
        (source.is_some() && current.is_none()) || digest == expected,
        "待安装文件与记录不一致"
    );
    ensure!(digest != old, "当前已是该版本");
    let saved = versions.join(&old);
    if regular(&saved)?.is_none() {
        copy_verified(&path, &saved, &old)?;
    }
    ensure!(
        sha256_file(&saved)? == old && sha256_file(&path)? == old,
        "原版备份校验失败或文件已变化"
    );
    copy_verified(&candidate, &path, &digest)?;
    Ok(json!({"ok":true,"name":name,"previous":old,"digest":digest}))
}

#[derive(Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Sample {
    updated_at: u64,
    interval_ms: u64,
    tps: f64,
    mspt: f64,
    heap_mb: u64,
    max_heap_mb: u64,
    gc_ms: u64,
    entities: u32,
    chunks: u32,
    truncated: bool,
    #[serde(default)]
    detailed: Option<bool>,
    #[serde(default)]
    peak_ms: Option<f64>,
    #[serde(default)]
    slow_ticks: Option<u32>,
    #[serde(default)]
    entity_level: String,
    #[serde(default)]
    level_entities: u32,
    #[serde(default)]
    chunk_level: String,
    #[serde(default)]
    level_chunks: u32,
}

fn performance(root: &Path, now: u64) -> Option<Sample> {
    let dir = root.join("server");
    let meta = fs::symlink_metadata(&dir).ok()?;
    if !meta.is_dir() || is_link_or_reparse(&meta) {
        return None;
    }
    let path = dir.join("moss-performance.json");
    if regular(&path).ok()?? > 4096 {
        return None;
    }
    let mut bytes = Vec::new();
    File::open(path)
        .ok()?
        .take(4097)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() > 4096 {
        return None;
    }
    let s: Sample = serde_json::from_slice(&bytes).ok()?;
    (now.checked_sub(s.updated_at)? <= 30
        && s.interval_ms > 0
        && s.heap_mb <= s.max_heap_mb
        && s.max_heap_mb > 0
        && (0.0..=1000.0).contains(&s.tps)
        && s.mspt >= 0.0
        && s.peak_ms.is_none_or(|v| v >= 0.0)
        && s.level_entities <= s.entities
        && s.level_chunks <= s.chunks
        && [&s.entity_level, &s.chunk_level]
            .iter()
            .all(|name| name.len() <= 256 && !name.chars().any(char::is_control)))
    .then_some(s)
}

impl Project {
    pub fn execute(&self, op: Action) -> Result<Value> {
        let root = &self.dir;
        match op {
            Action::Inventory => inventory(root),
            Action::Overview | Action::Dashboard => {
                let status = ping_server(&self.server);
                let (game, error) = match status {
                    Ok(s) => (Some(s), None),
                    Err(e) => (None, Some(e.to_string())),
                };
                let accounts = accounts::manage(
                    &folder(root, "accounts")?,
                    &["account".into(), "list".into()],
                )?;
                let mut data = json!({"name":self.name,"server":self.server,"version":self.version,
                    "performance":performance(root, SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs()),
                    "game":game,"error":error,"accounts":accounts,
                    "announcement":read_announcement(&folder(root,"public")?)?});
                if matches!(op, Action::Dashboard) {
                    data["mods"] = inventory(root)?;
                }
                Ok(data)
            }
            Action::Announce { text } => announce(root, text),
            Action::Update {
                name,
                source,
                stopped,
                current,
                digest,
            } => replace(root, &name, Some(&source), &digest, Some(&current), stopped),
            Action::Rollback {
                name,
                digest,
                stopped,
                current,
            } => replace(root, &name, None, &digest, Some(&current), stopped),
            Action::Account { id, disabled } => accounts::manage(
                &folder(root, "accounts")?,
                &[
                    "account".into(),
                    if disabled { "disable" } else { "enable" }.into(),
                    id,
                ],
            ),
            Action::Verify => {
                Ok(json!({"ok":true,"verifiedLocalFiles":verify::check(&folder(root,"public")?)?}))
            }
        }
    }
}
pub fn run(project: Project, command: &str, mut args: Vec<String>) -> Result<()> {
    if command == "diagnose" {
        ensure!(args.is_empty(), "diagnose --dir <dir>");
        let path = project.dir.join("server");
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            meta.is_dir() && !is_link_or_reparse(&meta),
            "server 必须是普通目录"
        );
        atomic(&path.join(".moss-diagnose"), |_| Ok(()))?;
        println!(
            "已请求 60 秒详细采样。需要 Moss Performance 1.3.0，约 20 秒后请刷新面板或运行 dashboard。"
        );
        return Ok(());
    }
    if command == "panel" {
        let port = ops::take(&mut args, "--port")?
            .unwrap_or_else(|| "38481".into())
            .parse::<u16>()?;
        ensure!(args.is_empty() && port != 0, "panel [--port <1..65535>]");
        return serve::panel::run(project, port);
    }
    let json = args.last().is_some_and(|v| v == "--json");
    if json {
        args.pop();
    }
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let root = &project.dir;
    let output = match (command, args.as_slice()) {
        ("dashboard", []) => project.execute(if json {
            Action::Dashboard
        } else {
            Action::Overview
        })?,
        ("announcement", ["show"]) => {
            json!({"announcement":read_announcement(&folder(root,"public")?)?})
        }
        ("announcement", ["set", text]) => announce(root, Some(text.to_string()))?,
        ("announcement", ["clear"]) => announce(root, None)?,
        ("mods", ["list"]) => inventory(root)?,
        ("mods", ["update", name, source, "--stopped"]) => {
            replace(root, name, Some(source), "", None, true)?
        }
        ("mods", ["rollback", name, digest, "--stopped"]) => {
            replace(root, name, None, digest, None, true)?
        }
        _ => bail!("参数不正确，使用 {command} --help 查看用法"),
    };
    if json {
        println!("{output}");
    } else if command == "dashboard" {
        if let Some(s) = output["performance"].as_object() {
            println!(
                "TPS {:.1} · MSPT {:.1} ms · 堆 {} / {} MiB · GC {} ms · 实体 {} · 区块 {}",
                s["tps"].as_f64().unwrap_or_default(),
                s["mspt"].as_f64().unwrap_or_default(),
                s["heapMb"],
                s["maxHeapMb"],
                s["gcMs"],
                if s["detailed"] == false {
                    "未采样".into()
                } else {
                    format!(
                        "{}{}",
                        s["entities"],
                        if s["truncated"] == true { "+" } else { "" }
                    )
                },
                s["chunks"]
            );
            if let Some(peak) = s["peakMs"].as_f64() {
                println!("慢刻 (>50ms) {} 次 · 峰值 {peak:.1} ms", s["slowTicks"]);
                if s["detailed"] == true {
                    println!(
                        "样本中实体最多 {} ({}) · 区块最多 {} ({})",
                        s["entityLevel"], s["levelEntities"], s["chunkLevel"], s["levelChunks"]
                    );
                }
            }
        }
        println!(
            "{} · {} · 客户端 {}",
            project.name, project.server, project.version
        );
        let game = &output["game"];
        if game.is_null() {
            println!("状态未知 · {}", output["error"]);
        } else {
            println!(
                "在线 {} / {} · {} ms · {}",
                game["onlinePlayers"], game["maxPlayers"], game["latencyMs"], game["versionName"]
            );
            println!("玩家样本 {}", game["playerNames"]);
        }
        println!(
            "公告 {}",
            output["announcement"]["text"].as_str().unwrap_or("暂无")
        );
        println!(
            "账户 {} · 服务端模组 {} · 待更新文件 {}",
            output["accounts"].as_array().map_or(0, Vec::len),
            jar_paths(mods(root)?)?.len(),
            jar_paths(folder(root, "incoming")?)?.len()
        );
    } else {
        println!("{}", serde_json::to_string_pretty(&output)?);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    struct Temp(PathBuf);
    impl Temp {
        fn new() -> Self {
            let root = std::env::temp_dir().join(format!(
                "moss-admin-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir(&root).unwrap();
            Self(root)
        }
    }
    impl Drop for Temp {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
    fn jar(path: &Path, id: &str, version: &str) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        zip.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
            .unwrap();
        serde_json::to_writer(&mut zip, &json!({"id":id,"version":version})).unwrap();
        zip.finish().unwrap();
    }
    #[test]
    fn performance_is_optional_bounded_and_expires() {
        let dir = std::env::temp_dir().join(format!("moss-sample-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let server = folder(&dir, "server").unwrap();
        let file = server.join("moss-performance.json");
        assert!(performance(&dir, 100).is_none());
        let sample = json!({"updatedAt":100,"intervalMs":10000,"tps":19.8,"mspt":27.5,
            "heapMb":1200,"maxHeapMb":4096,"gcMs":40,"entities":200,"chunks":30,"truncated":false});
        fs::write(&file, sample.to_string()).unwrap();
        assert_eq!(performance(&dir, 110).unwrap().entities, 200);
        assert!(performance(&dir, 110).unwrap().detailed.is_none());
        let mut diagnostic = sample.clone();
        diagnostic["detailed"] = json!(true);
        diagnostic["levelEntities"] = json!(150);
        diagnostic["slowTicks"] = json!(4);
        diagnostic["peakMs"] = json!(72);
        fs::write(&file, diagnostic.to_string()).unwrap();
        assert_eq!(performance(&dir, 110).unwrap().slow_ticks, Some(4));
        diagnostic["levelEntities"] = json!(201);
        fs::write(&file, diagnostic.to_string()).unwrap();
        assert!(performance(&dir, 110).is_none());
        fs::write(&file, sample.to_string()).unwrap();
        assert!(performance(&dir, 99).is_none() && performance(&dir, 131).is_none());
        fs::write(&file, format!("{sample}{}", " ".repeat(4096))).unwrap();
        assert!(performance(&dir, 110).is_none());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn upgrade_rollback_and_corrupt_history_are_safe() {
        let temp = Temp::new();
        let root = &temp.0;
        let name = "clock.jar";
        let installed = mods(root).unwrap().join(name);
        let source = folder(root, "incoming").unwrap().join("new.jar");
        jar(&installed, "clock", "1.0");
        let old = sha256_file(&installed).unwrap();
        jar(&source, "other", "2.0");
        let apply = |stopped| replace(root, name, Some("new.jar"), "", None, stopped);
        assert!(apply(true).is_err());
        assert_eq!(sha256_file(&installed).unwrap(), old);
        jar(&source, "clock", "2.0");
        assert!(apply(false).is_err());
        assert!(replace(root, name, Some("new.jar"), "stale", Some(&old), true).is_err());
        let new = sha256_file(&source).unwrap();
        apply(true).unwrap();
        assert_eq!(sha256_file(&installed).unwrap(), new);
        assert_eq!(
            inventory(root).unwrap()["installed"][0]["versions"][0]["digest"],
            old
        );
        replace(root, name, None, &old, Some(&new), true).unwrap();
        assert_eq!(sha256_file(&installed).unwrap(), old);
        fs::write(history(root, name).unwrap().join(&new), "broken").unwrap();
        assert!(replace(root, name, None, &new, Some(&old), true).is_err());
        assert_eq!(sha256_file(&installed).unwrap(), old);
        for bad in [
            "../bad.jar",
            "C:bad.jar",
            "CON.jar",
            "foo.jar/evil.jar",
            "a\\b.jar",
            "bad.zip",
        ] {
            assert!(jar_name(bad).is_err());
        }
    }
    #[test]
    fn mod_identity_formats() {
        assert_eq!(
            identities("META-INF/neoforge.mods.toml", b"[[mods]]\nmodId='clock'").unwrap(),
            ["neoforge:clock"]
        );
        assert_eq!(
            identities("quilt.mod.json", br#"{"quilt_loader":{"id":"example"}}"#).unwrap(),
            ["quilt:example"]
        );
        assert!(identities("fabric.mod.json", b"{}").is_err());
    }
    #[test]
    fn announcement_is_atomic_and_mutations_exclusive() {
        let temp = Temp::new();
        let root = &temp.0;
        announce(root, Some("维护中".into())).unwrap();
        assert!(announce(root, Some("a".repeat(1201))).is_err());
        let public = root.join("public");
        assert_eq!(read_announcement(&public).unwrap().unwrap().text, "维护中");
        let guard = locked(root).unwrap();
        assert!(announce(root, None).is_err());
        drop(guard);
        announce(root, None).unwrap();
        assert!(read_announcement(&public).unwrap().is_none());
    }
}
