pub(crate) mod incremental;
pub(crate) mod level;
mod pack_files;
mod world;
use crate::{
    AppState,
    commands::{emit_task_snapshot, pack_install_blocker},
    instances::{ActiveInstance, atomic_write_file},
    tasks::AppTask,
};
use anyhow::{Context, Result, ensure};
use incremental::{Index, Preferences};
use launcher_core::{
    CancelToken, IsolationMode,
    ownership::ManagedFileStore,
    paths::{
        is_link_or_reparse, safe_destination, safe_destination_for_inspection as inspect,
        safe_directory,
    },
    transaction::{ExpectedPath, FileTransaction},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tauri::{AppHandle, State};

const CONFIG: &[&str] = &["config", "defaultconfigs", "kubejs", "scripts"];
const SNAPSHOT: &[&str] = &[
    "mods",
    "config",
    "defaultconfigs",
    "kubejs",
    "scripts",
    "resourcepacks",
    "shaderpacks",
    "options.txt",
];
const KEEP: usize = 5;

#[derive(Clone, Serialize, Deserialize, PartialEq, Debug)]
#[serde(rename_all = "camelCase")]
enum Kind {
    World,
    Snapshot,
    Mods,
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "camelCase")]
struct Backup {
    id: String,
    instance: String,
    kind: Kind,
    world: Option<String>,
    reason: String,
    created: u64,
    bytes: u64,
    files: u64,
    environment: serde_json::Value,
    digest: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    index: Option<String>,
    #[serde(default)]
    reused: u64,
    #[serde(default)]
    pack_files: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preferences: Option<Preferences>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Library {
    warnings: Vec<String>,
    worlds: Vec<String>,
    backups: Vec<Backup>,
    automatic: bool,
    pack: Option<String>,
    invalid: usize,
}

fn component(name: &str) -> Result<()> {
    let base = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    ensure!(
        !name.is_empty()
            && !name.ends_with([' ', '.'])
            && !name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|'])
            && !name.chars().any(char::is_control)
            && !matches!(
                base.as_str(),
                "CON" | "AUX" | "PRN" | "NUL" | "CONIN$" | "CONOUT$"
            )
            && !((base.starts_with("COM") || base.starts_with("LPT"))
                && base.chars().count() == 4
                && base.ends_with([
                    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', '¹', '²', '³'
                ])),
        "文件名不安全：{name}"
    );
    Ok(())
}
fn metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            ensure!(
                !is_link_or_reparse(&m) && (m.is_file() || m.is_dir()),
                "不支持链接或特殊文件：{}",
                path.display()
            );
            Ok(Some(m))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn names(dir: &Path) -> Result<Vec<String>> {
    let mut items = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?
            .file_name()
            .into_string()
            .map_err(|_| anyhow::anyhow!("文件名编码无效"))?;
        component(&name)?;
        items.push(name);
    }
    items.sort();
    Ok(items)
}
pub(crate) fn check_launch_world(root: &Path, world: &str) -> Result<()> {
    component(world)?;
    ensure!(
        !world.starts_with('-') && !world.contains('$'),
        "此存档名称无法安全地用于快速启动，请在游戏内选择"
    );
    let dir = inspect(root, "saves")?;
    ensure!(
        metadata(&dir)?.is_some_and(|m| m.is_dir())
            && names(&dir)?.iter().any(|name| name == world)
            && metadata(&dir.join(world))?.is_some_and(|m| m.is_dir())
            && metadata(&dir.join(world).join("level.dat"))?.is_some_and(|m| m.is_file()),
        "存档已移动或缺少 level.dat，请刷新世界列表"
    );
    Ok(())
}

fn worlds(root: &Path) -> Result<Vec<String>> {
    let dir = inspect(root, "saves")?;
    if metadata(&dir)?.is_none() {
        return Ok(vec![]);
    }
    let mut result = Vec::new();
    for name in names(&dir)? {
        let path = dir.join(&name);
        if metadata(&path)?.is_some_and(|m| m.is_dir())
            && metadata(&path.join("level.dat"))?.is_some_and(|m| m.is_file())
        {
            result.push(name);
        }
    }
    Ok(result)
}

fn storage(install: &Path, i: &ActiveInstance) -> Result<PathBuf> {
    component(&i.id)?;
    safe_directory(
        install.parent().context("找不到数据目录")?,
        &format!("backups/{}", i.id),
    )
}
fn environment(i: &ActiveInstance) -> serde_json::Value {
    serde_json::json!([i.minecraft_version, i.loader, i.isolation])
}

fn roots(kind: &Kind, world: Option<&str>) -> Result<Vec<String>> {
    if *kind == Kind::World {
        let name = world.context("未选择存档")?;
        component(name)?;
        return Ok(vec![format!("saves/{name}")]);
    }
    ensure!(world.is_none(), "快照范围错误");
    Ok(if *kind == Kind::Mods {
        &["mods"][..]
    } else {
        SNAPSHOT
    }
    .iter()
    .map(|s| s.to_string())
    .collect())
}

fn copy_digest(
    path: &Path,
    meta: &fs::Metadata,
    output: Option<&Path>,
    buffer: &mut Vec<u8>,
    cancel: &CancelToken,
) -> Result<[u8; 32]> {
    let mut source =
        fs::File::open(path).with_context(|| format!("读取 {} 失败", path.display()))?;
    let mut output = output.map(fs::File::create_new).transpose()?;
    let mut hash = Sha256::new();
    buffer.resize(128 * 1024, 0);
    let mut size = 0;
    loop {
        cancel.check()?;
        let n = source.read(buffer)?;
        if n == 0 {
            break;
        }
        if let Some(file) = &mut output {
            file.write_all(&buffer[..n])?;
        }
        hash.update(&buffer[..n]);
        size += n as u64;
    }
    ensure!(
        size == meta.len() && source.metadata()?.modified()? == meta.modified()?,
        "备份期间文件发生变化：{}",
        path.display()
    );
    Ok(hash.finalize().into())
}

// Hash a deterministic sequence of typed, length-delimited paths and file hashes.
// Traversal always starts at hard-coded roots, never paths provided by a manifest.
#[derive(Default)]
struct Tree {
    index: Option<Index>,
    buffer: Vec<u8>,
    reused: u64,
    last_digest: [u8; 32],
    hash: Sha256,
    files: u64,
    bytes: u64,
}
impl Tree {
    fn visit(
        &mut self,
        from: &Path,
        to: Option<&Path>,
        relative: &str,
        cancel: &CancelToken,
    ) -> Result<()> {
        cancel.check()?;
        ensure!(relative.split('/').count() <= 96, "目录层级过深");
        let path = inspect(from, relative)?;
        let Some(meta) = metadata(&path)? else {
            return Ok(());
        };
        if meta.is_dir() {
            self.record(relative, None);
            if let Some(dest) = to {
                safe_directory(dest, relative)?;
            }
            for child in names(&path)? {
                self.visit(from, to, &format!("{relative}/{child}"), cancel)?;
            }
        } else {
            let output = to
                .map(|dest| safe_destination(dest, relative))
                .transpose()?;
            let digest = copy_digest(&path, &meta, output.as_deref(), &mut self.buffer, cancel)?;
            self.record(relative, Some((digest, meta.len(), false)));
        }
        Ok(())
    }

    fn record(&mut self, relative: &str, file: Option<([u8; 32], u64, bool)>) {
        self.hash.update((relative.len() as u64).to_le_bytes());
        self.hash.update(relative.as_bytes());
        self.hash.update([file.is_none() as u8]);
        if let Some((digest, size, reused)) = file {
            self.last_digest = digest;
            self.hash.update(digest);
            self.bytes += size;
            self.files += 1;
            if reused {
                self.reused += size;
            }
        }
        if let Some(index) = &mut self.index {
            index.insert(
                relative.to_owned(),
                file.map_or_else(String::new, |(digest, _, _)| hex::encode(digest)),
            );
        }
    }
    fn digest(self) -> String {
        hex::encode(self.hash.finalize())
    }
}

/// Read exactly the same file set for preview and for the isolated copy.
/// Exclude launch metadata, saves, scripts and old runtime files.
pub(crate) fn migration_tree(
    source: &Path,
    dest: Option<&Path>,
    mods: bool,
    config: bool,
    resources: bool,
    cancel: &CancelToken,
) -> Result<(String, u64, u64, Vec<String>)> {
    let mut tree = Tree::default();
    let mut jars = Vec::new();
    if mods {
        let root = inspect(source, "mods")?;
        if metadata(&root)?.is_some() {
            for name in names(&root)? {
                let lower = name.to_ascii_lowercase();
                if !lower.ends_with(".jar") && !lower.ends_with(".jar.disabled") {
                    continue;
                }
                let relative = format!("mods/{name}");
                ensure!(
                    metadata(&root.join(&name))?.is_some_and(|m| m.is_file()),
                    "模组文件不可用：{name}"
                );
                tree.visit(source, dest, &relative, cancel)?;
                if lower.ends_with(".jar") {
                    jars.push(relative);
                }
            }
        }
    }
    for (include, path) in [
        (config, "config"),
        (config, "defaultconfigs"),
        (resources, "resourcepacks"),
        (resources, "shaderpacks"),
    ] {
        if include {
            ensure!(
                metadata(&inspect(source, path)?)?.is_none_or(|m| m.is_dir()),
                "目录格式异常：{path}"
            );
            tree.visit(source, dest, path, cancel)?;
        }
    }
    Ok((
        hex::encode(tree.hash.finalize()),
        tree.files,
        tree.bytes,
        jars,
    ))
}

pub(crate) fn copy_trial_files(
    source: &Path,
    dest: &Path,
    mods: impl Iterator<Item = (String, String)>,
    cancel: &CancelToken,
) -> Result<()> {
    let mut tree = Tree::default();
    for path in CONFIG.iter().copied().chain(["options.txt"]) {
        tree.visit(source, Some(dest), path, cancel)?;
    }
    for (path, digest) in mods {
        let name = path
            .strip_prefix("mods/")
            .context("排查文件不在模组目录中")?;
        component(name)?;
        ensure!(
            name.to_ascii_lowercase().ends_with(".jar"),
            "排查文件必须为 JAR"
        );
        ensure!(
            metadata(&inspect(source, &path)?)?.is_some_and(|m| m.is_file()),
            "模组文件已变化，请重新检查"
        );
        tree.visit(source, Some(dest), &path, cancel)?;
        ensure!(
            hex::encode(tree.last_digest) == digest,
            "模组在检查后发生变化：{name}"
        );
    }
    Ok(())
}

fn read_backup(dir: &Path, id: &str, i: &ActiveInstance) -> Result<Backup> {
    ensure!(
        id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit()),
        "备份编号无效"
    );
    let path = inspect(dir, &format!("{id}/backup.json"))?;
    ensure!(
        metadata(&path)?.is_some_and(|m| m.is_file() && m.len() < 65536),
        "无效的备份记录"
    );
    let data = fs::read(path)?;
    ensure!(hex::encode(Sha256::digest(&data)) == id, "备份记录校验失败");
    let mut b: Backup = serde_json::from_slice(&data)?;
    ensure!(b.instance == i.id, "备份所属实例不匹配");
    roots(&b.kind, b.world.as_deref())?;
    ensure!(
        !b.pack_files || (b.kind == Kind::Snapshot && b.index.is_some()),
        "扩展文件快照缺少有效索引"
    );
    b.id = id.into();
    Ok(b)
}
fn list(dir: &Path, i: &ActiveInstance) -> Result<(Vec<Backup>, usize)> {
    let mut items = Vec::new();
    let mut invalid = 0;
    for id in names(dir)? {
        if id.len() != 64 {
            continue;
        }
        match read_backup(dir, &id, i) {
            Ok(item) => items.push(item),
            Err(_) => invalid += 1,
        }
    }
    items.sort_by_key(|b| std::cmp::Reverse(b.created));
    Ok((items, invalid))
}
fn scoped(path: &str, roots: &[String]) -> bool {
    roots.iter().any(|r| {
        path.eq_ignore_ascii_case(r)
            || path
                .get(..r.len())
                .is_some_and(|p| p.eq_ignore_ascii_case(r))
                && path.as_bytes().get(r.len()) == Some(&b'/')
    })
}
fn capture(
    dir: &Path,
    i: &ActiveInstance,
    kind: Kind,
    world: Option<&str>,
    reason: &str,
    cancel: &CancelToken,
) -> Result<()> {
    capture_with(dir, i, kind, world, reason, cancel, None)
}
fn capture_with(
    dir: &Path,
    i: &ActiveInstance,
    kind: Kind,
    world: Option<&str>,
    reason: &str,
    cancel: &CancelToken,
    preferences: Option<Preferences>,
) -> Result<()> {
    let scope = roots(&kind, world)?;
    cancel.check()?;

    let tmp;
    let pack_files = kind == Kind::Snapshot;
    let mut tree = if kind != Kind::World {
        let backups = list(dir, i)?.0;
        let store = pack_files::ledger(i, &scope, pack_files)?;
        let ownership = serde_json::to_vec(&store)?;
        // Detect verified retries before creating any temporary backup files.
        if reason == "update"
            && let Some(last) = backups
                .iter()
                .find(|v| v.kind == kind && v.reason == reason)
            && last.environment == environment(i)
            && last.preferences == preferences
            && last.pack_files == pack_files
            && incremental::matches_last(dir, i, &scope, last, &store, cancel)?
        {
            return cancel.check();
        }
        cancel.check()?;
        tmp = tempfile::tempdir_in(dir)?;
        let dest = tmp.path();
        let mut tree = incremental::capture_tree(dir, dest, i, &scope, &backups, &store, cancel)?;
        fs::write(dest.join("ownership.json"), &ownership)?;
        tree.visit(dest, None, "ownership.json", cancel)?;
        tree
    } else {
        tmp = tempfile::tempdir_in(dir)?;
        let dest = tmp.path();
        let mut tree = Tree::default();
        for root in &scope {
            tree.visit(&i.game_root, Some(dest), root, cancel)?;
        }
        tree
    };
    let dest = tmp.path();
    if kind == Kind::World && reason != "restore" {
        ensure!(
            metadata(&dest.join(&scope[0]).join("level.dat"))?.is_some_and(|m| m.is_file()),
            "找不到存档数据"
        );
    }
    let index = tree
        .index
        .take()
        .map(|entries| incremental::save_index(dest, &entries))
        .transpose()?;
    let backup = Backup {
        pack_files,
        index,
        reused: tree.reused,
        preferences,
        id: String::new(),
        instance: i.id.clone(),
        kind,
        world: world.map(str::to_owned),
        reason: reason.into(),
        created: SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis() as u64,
        bytes: tree.bytes,
        files: tree.files,
        environment: environment(i),
        digest: tree.digest(),
    };
    cancel.check()?;
    let data = serde_json::to_vec(&backup)?;
    ensure!(data.len() < 65536, "备份记录过大，未继续修改实例");
    let id = hex::encode(Sha256::digest(&data));
    atomic_write_file(&dest.join("backup.json"), &data)?;
    cancel.check()?;
    if !dir.join(&id).exists() {
        fs::rename(dest, dir.join(&id))?;
    } else {
        // Identical captures within the same millisecond can share one record.
        let existing = read_backup(dir, &id, i)?;
        incremental::verified(dir, &existing, cancel)?;
    }
    if matches!(reason, "auto" | "update") {
        let (all, _) = list(dir, i)?;
        for old in all
            .iter()
            .filter(|b| {
                b.reason == reason && b.world == backup.world && b.kind == backup.kind && b.id != id
            })
            .skip(KEEP - 1)
        {
            fs::remove_dir_all(dir.join(&old.id))?;
        }
    }
    Ok(())
}

#[cfg(test)]
fn restore(dir: &Path, i: &ActiveInstance, id: &str, cancel: &CancelToken) -> Result<()> {
    restore_selected(dir, i, id, cancel, None)
}
fn restore_selected(
    dir: &Path,
    i: &ActiveInstance,
    id: &str,
    cancel: &CancelToken,
    request: Option<&incremental::Selection>,
) -> Result<()> {
    let b = read_backup(dir, id, i)?;
    ensure!(
        b.environment == environment(i),
        "游戏版本、加载器或隔离方式已变化，不能恢复此备份"
    );
    let all = roots(&b.kind, b.world.as_deref())?;
    let scope = incremental::selected(&b, request)?;
    let src = dir.join(id);
    let source = incremental::verified(dir, &b, cancel)?;
    let mut store = None;
    if b.kind != Kind::World {
        let bytes = fs::read(src.join("ownership.json"))?;
        ensure!(
            source.get("ownership.json") == Some(&hex::encode(Sha256::digest(&bytes))),
            "备份管理记录发生变化"
        );
        let old: ManagedFileStore = serde_json::from_slice(&bytes)?;
        old.validate()?;
        ensure!(
            old.files
                .iter()
                .all(|r| scoped(&r.relative_path, &all) || (b.pack_files && pack_files::extra(r))),
            "备份范围不一致"
        );
        store = Some(old);
    } else {
        ensure!(
            metadata(&src.join(&scope[0]))?.is_some_and(|m| m.is_dir()),
            "缺少存档目录"
        );
    }
    let mut tx = FileTransaction::new(&i.game_root, "restore")?;
    if let Some(request) = request {
        incremental::check_current(i, &b, request, cancel)?;
    }
    if b.kind != Kind::World || metadata(&inspect(&i.game_root, &scope[0])?)?.is_some() {
        capture_with(
            dir,
            i,
            b.kind.clone(),
            b.world.as_deref(),
            "restore",
            cancel,
            request.and_then(|r| r.preferences.clone()),
        )?;
    }
    if request.is_some_and(|r| r.part == incremental::Part::Launch) {
        return tx.commit();
    }
    let include_pack = b.pack_files
        && request
            .is_none_or(|r| matches!(r.part, incremental::Part::All | incremental::Part::Pack));
    let mut copied = Tree {
        index: (b.kind != Kind::World).then(Index::new),
        ..Default::default()
    };
    for root in &scope {
        cancel.check()?;
        let target = inspect(&i.game_root, root)?;
        if request.is_some_and(|r| r.part == incremental::Part::Graphics) {
            incremental::graphics(&i.game_root, &src, &source, &mut tx)?;
            cancel.check()?;
            return tx.commit();
        }
        tx.prepare_path(&target)?;
        copied.visit(&src, Some(&i.game_root), root, cancel)?;
    }
    if let Some(old) = store {
        copied.visit(&src, None, "ownership.json", cancel)?;
        let mut current = ManagedFileStore::snapshot(&i.game_root)?;
        if include_pack {
            pack_files::Restore {
                root: &i.game_root,
                archive: &src,
                index: &source,
                previous: &old,
                current: &current,
            }
            .apply(&mut tx, &mut copied, cancel)?;
        }
        let selected = |r: &launcher_core::ownership::ManagedFileRecord| {
            scoped(&r.relative_path, &scope) || (include_pack && pack_files::extra(r))
        };
        current.files.retain(|r| !selected(r));
        current.files.extend(old.files.into_iter().filter(selected));
        current.validate()?;
        current.persist_in_transaction(&i.game_root, &mut tx)?;
    }
    let mut expected = source;
    expected.retain(|p, _| {
        p == "ownership.json"
            || scoped(p, &scope)
            || (include_pack && p.starts_with(pack_files::PREFIX))
    });
    if b.kind == Kind::World {
        ensure!(copied.digest() == b.digest, "恢复期间存档发生变化，已撤销");
    } else {
        ensure!(
            copied.index.as_ref() == Some(&expected),
            "恢复期间备份发生变化，已撤销"
        );
    }
    cancel.check()?;
    tx.commit()
}
fn automatic(dir: &Path) -> Result<bool> {
    Ok(metadata(&dir.join("auto"))?.is_some_and(|m| m.is_file()))
}
pub(crate) fn auto_enabled(state: &AppState, i: &ActiveInstance) -> Result<bool> {
    component(&i.id)?;
    let flag = inspect(
        state.install_root.parent().context("找不到数据目录")?,
        &format!("backups/{}/auto", i.id),
    )?;
    Ok(metadata(&flag)?.is_some_and(|m| m.is_file()))
}
pub(crate) fn before_launch(
    state: &AppState,
    i: &ActiveInstance,
    cancel: &CancelToken,
) -> Result<()> {
    let dir = storage(&state.install_root, i)?;
    for world in worlds(&i.game_root)? {
        capture(&dir, i, Kind::World, Some(&world), "auto", cancel)?;
    }
    Ok(())
}
pub(crate) fn before_mod_update(
    state: &AppState,
    i: &ActiveInstance,
    cancel: &CancelToken,
) -> Result<()> {
    capture(
        &storage(&state.install_root, i)?,
        i,
        Kind::Mods,
        None,
        "update",
        cancel,
    )
}

fn collect_config(
    root: &Path,
    path: &str,
    out: &mut Vec<String>,
    cancel: &CancelToken,
) -> Result<()> {
    cancel.check()?;
    ensure!(path.split('/').count() <= 96, "配置目录层级过深");
    let file = inspect(root, path)?;
    if let Some(m) = metadata(&file)? {
        if m.is_file() {
            out.push(path.to_owned());
        } else {
            for child in names(&file)? {
                collect_config(root, &format!("{path}/{child}"), out, cancel)?;
            }
        }
    }
    Ok(())
}
fn copy_between(
    source: &ActiveInstance,
    target: &ActiveInstance,
    mods: bool,
    config: bool,
    cancel: &CancelToken,
) -> Result<String> {
    ensure!(mods || config, "请选择复制内容");
    ensure!(
        source.game_root != target.game_root && target.isolation != IsolationMode::Shared,
        "请选择独立的目标实例"
    );
    ensure!(
        source.minecraft_version.is_some()
            && source.minecraft_version == target.minecraft_version
            && source.loader.as_ref().map(|l| l.kind) == target.loader.as_ref().map(|l| l.kind),
        "请使用相同游戏版本和加载器类型的实例"
    );
    let mut tx = FileTransaction::new(&target.game_root, "copy")?;
    let mut files = Vec::new();
    let mut skipped = 0;
    if mods {
        use launcher_core::mods::scan_instance_mods;
        let src = scan_instance_mods(&source.game_root)?;
        let dst = scan_instance_mods(&target.game_root)?;
        ensure!(
            !src.truncated && !dst.truncated,
            "模组过多，无法安全检查重复项"
        );
        let mut ids = HashSet::new();
        let mut filenames = HashSet::new();
        let key = |name: &str| {
            name.to_lowercase()
                .trim_end_matches(".disabled")
                .trim_end_matches(".jar")
                .to_owned()
        };
        for m in dst.mods {
            filenames.insert(key(&m.file_name));
            ids.extend(m.mod_ids);
            ids.insert(m.mod_id);
        }
        skipped += src.skipped_entries;
        for m in src.mods {
            component(&m.file_name)?;
            if m.parse_error.is_some()
                || filenames.contains(&key(&m.file_name))
                || ids.contains(&m.mod_id)
                || m.mod_ids.iter().any(|v| ids.contains(v))
            {
                skipped += 1;
                continue;
            }
            filenames.insert(key(&m.file_name));
            ids.extend(m.mod_ids);
            ids.insert(m.mod_id);
            files.push(format!("mods/{}", m.file_name));
        }
    }
    if config {
        for folder in CONFIG {
            collect_config(&source.game_root, folder, &mut files, cancel)?;
        }
    }
    let mut copied = Tree::default();
    let managed = ManagedFileStore::snapshot(&target.game_root)?;
    for relative in files {
        cancel.check()?;
        let dest = inspect(&target.game_root, &relative)?;
        if metadata(&dest)?.is_some()
            || managed
                .files
                .iter()
                .any(|r| r.relative_path.eq_ignore_ascii_case(&relative))
        {
            skipped += 1;
            continue;
        }
        tx.prepare_path_verified(&dest, ExpectedPath::Absent)?;
        copied.visit(
            &source.game_root,
            Some(&target.game_root),
            &relative,
            cancel,
        )?;
    }
    cancel.check()?;
    tx.commit()?;
    Ok(format!(
        "已复制 {} 个文件到 {}，跳过 {skipped} 项",
        copied.files, target.name
    ))
}

fn installed_pack(i: &ActiveInstance) -> Result<Option<(String, String)>> {
    let store = ManagedFileStore::snapshot(&i.game_root)?;
    let mut records = store.files.iter().filter(|r| r.owner.starts_with("pack:"));
    let Some(first) = records.next() else {
        return Ok(None);
    };
    if records.any(|r| r.owner != first.owner) {
        return Ok(None);
    }
    Ok(Some((first.owner.clone(), first.source.clone())))
}

#[tauri::command]
pub async fn instance_library(
    state: State<'_, AppState>,
    instance_id: String,
) -> Result<Library, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<Library> {
        let i = state.instance_by_id(&instance_id)?;
        let dir = storage(&state.install_root, &i)?;
        let (backups, invalid) = list(&dir, &i)?;
        let mut warnings = Vec::new();
        let worlds = worlds(&i.game_root).unwrap_or_else(|e| {
            warnings.push(format!(
                "存档列表读取失败。请检查存档目录，或先关闭自动备份。{e:#}"
            ));
            Vec::new()
        });
        let pack = installed_pack(&i).unwrap_or_else(|e| {
            warnings.push(format!("无法读取整合包记录。{e:#}"));
            None
        });
        Ok(Library {
            warnings,
            worlds,
            backups,
            invalid,
            automatic: automatic(&dir)?,
            pack: pack.map(|p| p.1),
        })
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Operation {
    DuplicateWorld {
        world: String,
        name: String,
    },
    ImportWorld {
        path: PathBuf,
        name: String,
    },
    ExportWorld {
        world: String,
        path: PathBuf,
    },
    Backup {
        world: String,
    },
    Snapshot {
        preferences: Option<Preferences>,
    },
    Automatic {
        enabled: bool,
    },
    Restore {
        id: String,
        selection: Option<incremental::Selection>,
    },
    Delete {
        id: String,
    },
    Copy {
        target: String,
        mods: bool,
        config: bool,
    },
    Update {
        path: PathBuf,
        preferences: Option<Preferences>,
    },
}

fn execute(
    state: &AppState,
    i: &ActiveInstance,
    operation: Operation,
    context: &launcher_core::TaskContext,
) -> Result<String> {
    let dir = storage(&state.install_root, i)?;
    let cancel = context.cancel_token();
    cancel.check()?;
    match operation {
        Operation::DuplicateWorld { world, name } => {
            ensure!(state.active_launch()?.is_none(), "请先退出游戏");
            world::duplicate(&i.game_root, &world, &name, &cancel)?;
            Ok(format!(
                "已复制到存档目录「{name}」。游戏内的世界名称保持不变。"
            ))
        }
        Operation::ImportWorld { path, name } => {
            ensure!(state.active_launch()?.is_none(), "请先退出游戏");
            world::import(&i.game_root, &path, &name, &cancel)?;
            Ok(format!(
                "已导入到存档目录「{name}」。游戏内的世界名称保持不变。"
            ))
        }
        Operation::ExportWorld { world, path } => {
            ensure!(state.active_launch()?.is_none(), "请先退出游戏");
            world::export(&i.game_root, &world, &path, &cancel)?;
            Ok("已导出世界 ZIP。分享前请检查玩家数据和数据包。".into())
        }
        Operation::Automatic { enabled } => {
            if enabled {
                atomic_write_file(&dir.join("auto"), b"1")?;
            } else if automatic(&dir)? {
                fs::remove_file(dir.join("auto"))?;
            }
            Ok(if enabled {
                "已开启自动备份"
            } else {
                "已关闭自动备份"
            }
            .into())
        }
        Operation::Backup { world } => {
            capture(&dir, i, Kind::World, Some(&world), "manual", &cancel)?;
            Ok("已备份世界存档".into())
        }
        Operation::Snapshot { preferences } => {
            capture_with(
                &dir,
                i,
                Kind::Snapshot,
                None,
                "manual",
                &cancel,
                preferences,
            )?;
            Ok("已创建实例快照".into())
        }
        Operation::Delete { id } => {
            read_backup(&dir, &id, i)?;
            fs::remove_dir_all(dir.join(id))?;
            Ok("已删除所选备份".into())
        }
        Operation::Restore { id, selection } => {
            context.set_phase("restoring");
            ensure!(
                selection.is_some() || read_backup(&dir, &id, i)?.kind == Kind::World,
                "恢复快照前请预览差异"
            );
            restore_selected(&dir, i, &id, &cancel, selection.as_ref())?;
            Ok("恢复完成".into())
        }
        Operation::Copy {
            target,
            mods,
            config,
        } => {
            context.set_phase("copying");
            let target = state.instance_by_id(&target)?;
            if mods {
                before_mod_update(state, &target, &cancel)?;
            }
            copy_between(i, &target, mods, config, &cancel)
        }
        Operation::Update { path, preferences } => {
            ensure!(
                i.isolation != IsolationMode::Shared && i.game_root != state.install_root,
                "共享目录不支持增量更新"
            );
            let owner = installed_pack(i)?.context("找不到唯一的原整合包记录")?.0;
            ensure!(
                path.is_absolute() && metadata(&path)?.is_some_and(|m| m.is_file()),
                "请选择本地整合包文件"
            );
            let descriptor = launcher_core::inspect_pack(&path)?;
            if let Some(reason) = pack_install_blocker(&descriptor) {
                anyhow::bail!(reason)
            }
            ensure!(
                i.minecraft_version == descriptor.game_version && i.loader == descriptor.loader,
                "游戏或加载器版本不匹配，请导入为新实例"
            );
            let options = launcher_core::PackInstallOptions {
                update_owner: Some(owner),
                wait_for_downloads: Some(context.clone()),
                ..Default::default()
            };
            let instance = i.clone();
            context.set_phase("pack-upgrade");
            let r = launcher_core::packs::update_pack_planned(
                &path,
                &i.game_root,
                &options,
                context,
                move || {
                    capture_with(
                        &dir,
                        &instance,
                        Kind::Snapshot,
                        None,
                        "update",
                        &cancel,
                        preferences,
                    )
                },
            )?;
            if !r.snapshot_ready {
                return Ok(format!(
                    "没有可应用的变更，跳过 {}，保护 {}，冲突 {}。未创建新快照",
                    r.skipped_files, r.protected_files, r.conflict_files
                ));
            }
            Ok(format!(
                "增量更新完成，安装 {}，覆盖文件 {}，跳过 {}，移除 {}，保护 {}，冲突 {}",
                r.installed_files,
                r.override_files,
                r.skipped_files,
                r.deleted_files,
                r.protected_files,
                r.conflict_files
            ))
        }
    }
}

#[tauri::command]
pub async fn manage_instance_files(
    app: AppHandle,
    state: State<'_, AppState>,
    instance_id: String,
    operation: Operation,
) -> Result<String, String> {
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "instance-files")?;
    tauri::async_runtime::spawn_blocking(move || {
        let context = task.context();
        context.set_phase("backup");
        emit_task_snapshot(&app, &task.handle().snapshot());
        let result = state
            .instance_by_id(&instance_id)
            .and_then(|i| execute(&state, &i, operation, &context));
        let snapshot = match &result {
            Ok(_) => task.complete(),
            Err(e) if launcher_core::is_cancelled_error(e) => task.cancel(),
            Err(e) => task.fail_from_error(e),
        };
        emit_task_snapshot(&app, &snapshot);
        result.map_err(|e| format!("{e:#}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    mod bench;
    mod pack_restore;
    fn fixture(root: &Path, id: &str) -> ActiveInstance {
        let game_root = root.join(id);
        fs::create_dir_all(&game_root).unwrap();
        ActiveInstance {
            id: id.into(),
            name: id.into(),
            server: String::new(),
            auto_join: false,
            runtime_root: game_root.clone(),
            state_root: game_root.clone(),
            game_root,
            minecraft_version: Some("1.21.1".into()),
            loader: None,
            account: None,
            java: Default::default(),
            memory_mb: 4096,
            jvm_args: vec![],
            game_args: vec![],
            isolation: IsolationMode::Modded,
            managed_files_version: 0,
        }
    }
    #[test]
    fn parallel_snapshot_preserves_tree_format_and_checks_retry_contents() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let i = fixture(temp.path(), "large");
        let dir = storage(&i.game_root, &i)?;
        let cancel = CancelToken::new();
        let files = safe_directory(&i.game_root, "mods/中文")?;
        safe_directory(&i.game_root, "config/empty")?;
        for n in 0..260u32 {
            fs::write(files.join(format!("{n}.jar")), n.to_le_bytes())?;
        }
        let jar = files.join("0.jar");
        capture(&dir, &i, Kind::Snapshot, None, "update", &cancel)?;
        let first = list(&dir, &i)?.0.remove(0);
        let mut serial = Tree::default();
        for root in roots(&Kind::Snapshot, None)? {
            serial.visit(&i.game_root, None, &root, &cancel)?;
        }
        serial.visit(&dir.join(&first.id), None, "ownership.json", &cancel)?;
        assert_eq!(serial.digest(), first.digest);
        let old = dir.join(&first.id).join("mods/中文/0.jar");
        fs::write(&old, b"oops")?;
        capture(&dir, &i, Kind::Snapshot, None, "update", &cancel)?;
        let next = list(&dir, &i)?.0.remove(0);
        assert_ne!(first.id, next.id);
        incremental::verified(&dir, &next, &cancel)?;
        let time = fs::metadata(&jar)?.modified()?;
        fs::write(&jar, b"edit")?;
        fs::OpenOptions::new()
            .write(true)
            .open(&jar)?
            .set_modified(time)?;
        capture(&dir, &i, Kind::Snapshot, None, "update", &cancel)?;
        let latest = list(&dir, &i)?.0.remove(0);
        assert_ne!(latest.digest, next.digest);
        assert_eq!(
            fs::read(dir.join(&latest.id).join("mods/中文/0.jar"))?,
            b"edit"
        );
        assert!(dir.join(&latest.id).join("config/empty").is_dir());
        Ok(())
    }

    #[test]
    fn incremental_storage_reuses_content_across_names_and_survives_rotation() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let i = fixture(temp.path(), "one");
        let dir = storage(&i.game_root, &i)?;
        let cancel = CancelToken::new();
        let path = safe_directory(&i.game_root, "mods")?.join("a.jar");
        fs::write(&path, b"old bytes")?;
        capture(&dir, &i, Kind::Mods, None, "update", &cancel)?;
        let first = list(&dir, &i)?.0.remove(0);
        capture(&dir, &i, Kind::Mods, None, "update", &cancel)?;
        assert_eq!(list(&dir, &i)?.0.len(), 1);
        let other = path.with_file_name("b.jar");
        fs::rename(&path, &other)?;
        capture(&dir, &i, Kind::Snapshot, None, "manual", &cancel)?;
        let next = list(&dir, &i)?
            .0
            .into_iter()
            .find(|b| b.kind == Kind::Snapshot)
            .unwrap();
        if fs::hard_link(&other, temp.path().join("probe")).is_ok() {
            assert_eq!(next.reused, 9);
        }
        fs::remove_dir_all(dir.join(first.id))?;
        fs::write(&other, b"new bytes")?;
        assert_eq!(
            fs::read(dir.join(&next.id).join("mods/b.jar"))?,
            b"old bytes"
        );
        restore(&dir, &i, &next.id, &cancel)?;
        fs::write(&other, b"changed")?;
        assert_eq!(
            fs::read(dir.join(&next.id).join("mods/b.jar"))?,
            b"old bytes"
        );
        Ok(())
    }

    #[test]
    fn old_snapshot_without_index_and_damaged_reuse_candidate_are_safe() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let i = fixture(tmp.path(), "legacy");
        let dir = storage(&i.game_root, &i)?;
        let cancel = CancelToken::new();
        let jar = safe_directory(&i.game_root, "mods")?.join("original.jar");
        fs::write(&jar, b"correct")?;
        capture(&dir, &i, Kind::Snapshot, None, "manual", &cancel)?;
        let record = list(&dir, &i)?.0.remove(0);
        fs::write(dir.join(&record.id).join("mods/original.jar"), b"damaged")?;
        capture(&dir, &i, Kind::Mods, None, "update", &cancel)?;
        let mut next = list(&dir, &i)?
            .0
            .into_iter()
            .find(|v| v.kind == Kind::Mods)
            .unwrap();
        let folder = dir.join(&next.id);
        assert_eq!(next.reused, 0);
        assert_eq!(fs::read(folder.join("mods/original.jar"))?, b"correct");
        fs::remove_file(folder.join("tree.json"))?;
        next.id.clear();
        let mut old = serde_json::to_value(&next)?;
        for key in ["reused", "index", "preferences"] {
            old.as_object_mut().unwrap().remove(key);
        }
        let data = serde_json::to_vec(&old)?;
        let legacy_id = hex::encode(Sha256::digest(&data));
        fs::write(folder.join("backup.json"), data)?;
        fs::rename(folder, dir.join(&legacy_id))?;
        fs::write(&jar, b"user changed")?;
        let compared = incremental::preview(&dir, &i, &legacy_id, None, None, &cancel)?;
        assert_eq!(compared["groups"][0]["change"], 1);
        restore(&dir, &i, &legacy_id, &cancel)?;
        assert_eq!(fs::read(&jar)?, b"correct");
        Ok(())
    }

    #[test]
    fn preview_binds_current_state_and_partial_restore_preserves_other_groups() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let i = fixture(temp.path(), "one");
        let dir = storage(&i.game_root, &i)?;
        let cancel = CancelToken::new();
        let path = safe_directory(&i.game_root, "mods")?.join("a.jar");
        let config = safe_directory(&i.game_root, "config")?.join("test.toml");
        let options = i.game_root.join("options.txt");
        fs::write(&path, b"a")?;
        fs::write(&config, b"config")?;
        fs::write(&options, "renderDistance:8\nkey_jump:A\n")?;
        let prefs = serde_json::from_str(r#"{"memoryMode":"manual","memoryMb":4096}"#)?;
        capture_with(
            &dir,
            &i,
            Kind::Snapshot,
            None,
            "manual",
            &cancel,
            Some(prefs),
        )?;
        let b = list(&dir, &i)?.0.remove(0);
        fs::write(&path, b"b")?;
        fs::write(&config, b"config-new")?;
        fs::write(&options, "renderDistance:16\nkey_jump:B\n")?;
        let now: Preferences = serde_json::from_str("{}")?;
        let inspect = || incremental::preview(&dir, &i, &b.id, None, Some(&now), &cancel);
        let plan = |part: &str| -> Result<incremental::Selection> {
            Ok(serde_json::from_value(
                serde_json::json!({"part":part,"token":inspect()?["token"],"preferences":now}),
            )?)
        };
        let apply =
            |p: &incremental::Selection| restore_selected(&dir, &i, &b.id, &cancel, Some(p));
        assert_eq!(inspect()?["groups"][0]["change"], 1);
        assert_eq!(inspect()?["launch"].as_array().unwrap().len(), 2);
        let stale = plan("mods")?;
        fs::write(&path, b"c")?;
        assert!(apply(&stale).is_err());
        assert_eq!(fs::read(&path)?, b"c");
        apply(&plan("graphics")?)?;
        assert_eq!(
            fs::read_to_string(&options)?,
            "renderDistance:8\nkey_jump:B\n"
        );
        assert_eq!(fs::read(&path)?, b"c");
        apply(&plan("mods")?)?;
        assert_eq!(fs::read(&path)?, b"a");
        assert_eq!(fs::read(&config)?, b"config-new");
        let undo = list(&dir, &i)?
            .0
            .into_iter()
            .find(|v| v.reason == "restore")
            .unwrap();
        let diff = incremental::preview(&dir, &i, &b.id, Some(&undo.id), None, &cancel)?;
        assert!(diff["token"].is_null());
        assert_eq!(diff["groups"][0]["change"], 1);
        apply(&plan("config")?)?;
        assert_eq!(fs::read(&config)?, b"config");
        apply(&plan("launch")?)?;
        assert_eq!(
            fs::read_to_string(&options)?,
            "renderDistance:8\nkey_jump:B\n"
        );
        fs::write(dir.join(&b.id).join("tree.json"), "{}")?;
        assert!(inspect().is_err());
        assert_eq!(fs::read(&path)?, b"a");
        Ok(())
    }
    #[test]
    fn snapshot_restores_exact_tree_and_keeps_world_progress() {
        let temp = tempfile::tempdir().unwrap();
        let i = fixture(temp.path(), "one");
        let dir = storage(&i.game_root, &i).unwrap();
        let cancel = CancelToken::new();
        let world = safe_directory(&i.game_root, "saves/小屋")
            .unwrap()
            .join("level.dat");
        let jar = safe_directory(&i.game_root, "mods")
            .unwrap()
            .join("old.jar");
        fs::write(&world, b"first").unwrap();
        fs::write(&jar, b"old").unwrap();
        capture(&dir, &i, Kind::Snapshot, None, "manual", &cancel).unwrap();
        let id = list(&dir, &i).unwrap().0.remove(0).id;
        fs::write(&world, b"progress").unwrap();
        fs::remove_file(&jar).unwrap();
        let extra = jar.with_file_name("extra.jar");
        fs::write(&extra, b"new").unwrap();
        restore(&dir, &i, &id, &cancel).unwrap();
        assert_eq!(fs::read(&jar).unwrap(), b"old");
        assert!(!extra.exists());
        assert_eq!(fs::read(&world).unwrap(), b"progress");
        let undo = list(&dir, &i)
            .unwrap()
            .0
            .into_iter()
            .find(|b| b.reason == "restore")
            .unwrap();
        restore(&dir, &i, &undo.id, &cancel).unwrap();
        assert!(extra.exists() && !jar.exists());
        fs::write(dir.join(&id).join("mods/old.jar"), "damaged").unwrap();
        assert!(restore(&dir, &i, &id, &cancel).is_err());
        assert!(extra.exists() && !jar.exists());
    }
    #[test]
    fn world_rotation_does_not_remove_manual_backup() {
        let temp = tempfile::tempdir().unwrap();
        let i = fixture(temp.path(), "one");
        let dir = storage(&i.game_root, &i).unwrap();
        let cancel = CancelToken::new();
        let world = safe_directory(&i.game_root, "saves/A")
            .unwrap()
            .join("level.dat");
        fs::write(&world, [0]).unwrap();
        assert_eq!(worlds(&i.game_root).unwrap(), ["A"]);
        capture(&dir, &i, Kind::World, Some("A"), "manual", &cancel).unwrap();
        for n in 1..=7 {
            fs::write(&world, [n]).unwrap();
            capture(&dir, &i, Kind::World, Some("A"), "auto", &cancel).unwrap();
        }
        let (items, invalid) = list(&dir, &i).unwrap();
        assert_eq!((items.len(), invalid), (KEEP + 1, 0));
        restore(
            &dir,
            &i,
            &items.iter().find(|b| b.reason == "manual").unwrap().id,
            &cancel,
        )
        .unwrap();
        assert_eq!(fs::read(&world).unwrap(), [0]);
        for bad in [
            "../mods",
            "..",
            "CON",
            "world:ads",
            "a\\b",
            "NUL.dat",
            "foo.",
        ] {
            assert!(capture(&dir, &i, Kind::World, Some(bad), "manual", &cancel).is_err());
        }
        cancel.cancel();
        assert!(capture(&dir, &i, Kind::Snapshot, None, "manual", &cancel).is_err());
    }
    #[test]
    fn copy_jar_keeps_disabled_state_and_rollback_preserves_config() {
        let temp = tempfile::tempdir().unwrap();
        let source = fixture(temp.path(), "src");
        let target = fixture(temp.path(), "dst");
        let dir = storage(&target.game_root, &target).unwrap();
        let cancel = CancelToken::new();
        let jar = |i: &ActiveInstance, name: &str, id: &str| {
            let path = safe_directory(&i.game_root, "mods").unwrap().join(name);
            let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
            zip.start_file("fabric.mod.json", zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(
                serde_json::json!({"schemaVersion":1,"id":id,"name":id,"version":"1.0"})
                    .to_string()
                    .as_bytes(),
            )
            .unwrap();
            zip.finish().unwrap();
        };
        jar(&source, "duplicate.jar", "example");
        jar(&source, "fresh.jar.disabled", "another");
        jar(&target, "local.jar", "example");
        capture(&dir, &target, Kind::Mods, None, "update", &cancel).unwrap();
        let id = list(&dir, &target).unwrap().0.remove(0).id;
        copy_between(&source, &target, true, false, &cancel).unwrap();
        assert!(!target.game_root.join("mods/duplicate.jar").exists());
        let added = target.game_root.join("mods/fresh.jar.disabled");
        assert!(added.is_file());
        let config = safe_directory(&target.game_root, "config")
            .unwrap()
            .join("local");
        fs::write(&config, "user").unwrap();
        restore(&dir, &target, &id, &cancel).unwrap();
        assert!(!added.exists());
        assert!(target.game_root.join("mods/local.jar").exists());
        assert_eq!(fs::read(config).unwrap(), b"user");
    }

    #[test]
    fn copy_only_missing_files_and_refuse_wrong_versions() {
        let temp = tempfile::tempdir().unwrap();
        let source = fixture(temp.path(), "one");
        let mut dest = fixture(temp.path(), "two");
        let cancel = CancelToken::new();
        let src = safe_directory(&source.game_root, "config/sub").unwrap();
        let dst = safe_directory(&dest.game_root, "config/sub").unwrap();
        fs::write(src.join("new"), "new").unwrap();
        fs::write(src.join("existing"), "old").unwrap();
        fs::write(dst.join("existing"), "user").unwrap();
        copy_between(&source, &dest, false, true, &cancel).unwrap();
        assert_eq!(fs::read(dst.join("existing")).unwrap(), b"user");
        assert_eq!(fs::read(dst.join("new")).unwrap(), b"new");
        dest.minecraft_version = Some("1.16".into());
        assert!(copy_between(&source, &dest, true, true, &cancel).is_err());
    }
}
