//! A snapshot is still a complete tree. Only files in immutable backups can
//! share storage. Live instances and restored files are always independent.
use super::*;
use std::collections::{BTreeMap, HashMap};

pub(super) type Index = BTreeMap<String, String>;
const LIMIT: usize = 32 * 1024 * 1024;
const OPTIONS: &str = "options.txt";
fn hash(data: &[u8]) -> String {
    hex::encode(Sha256::digest(data))
}

pub(super) fn save_index(root: &Path, index: &Index) -> Result<String> {
    let bytes = serde_json::to_vec(index)?;
    ensure!(bytes.len() <= LIMIT, "快照目录过大，请减少文件数量");
    fs::write(root.join("tree.json"), &bytes)?;
    Ok(hash(&bytes))
}
fn read_index(dir: &Path, b: &Backup) -> Result<Index> {
    let path = inspect(dir, &format!("{}/tree.json", b.id))?;
    ensure!(
        metadata(&path)?.is_some_and(|m| m.is_file() && m.len() <= LIMIT as u64),
        "快照目录缺失或过大"
    );
    let bytes = fs::read(path)?;
    ensure!(b.index.as_ref() == Some(&hash(&bytes)), "快照目录校验失败");
    Ok(serde_json::from_slice(&bytes)?)
}

#[derive(Default)]
struct Staged {
    paths: HashMap<[u8; 32], String>,
    sizes: HashSet<u64>,
}

pub(super) struct Pool<'a> {
    dir: &'a Path,
    dest: &'a Path,
    previous: HashMap<[u8; 32], String>,
    staged: std::sync::Mutex<Staged>,
}
impl<'a> Pool<'a> {
    fn load(
        dir: &'a Path,
        dest: &'a Path,
        backups: &[Backup],
        cancel: &CancelToken,
    ) -> Result<Self> {
        let mut previous = HashMap::new();
        for b in backups
            .iter()
            .filter(|b| b.kind != Kind::World && b.index.is_some())
            .take(KEEP)
        {
            cancel.check()?;
            let Ok(index) = read_index(dir, b) else {
                continue;
            };
            let roots = roots(&b.kind, None)?;
            for (path, digest) in index {
                cancel.check()?;
                let mut key = [0; 32];
                if hex::decode_to_slice(digest, &mut key).is_ok()
                    && (scoped(&path, &roots)
                        || (b.pack_files && path.starts_with(pack_files::PREFIX)))
                    && path.split('/').all(|v| component(v).is_ok())
                {
                    // Resolve and inspect only candidates actually requested.
                    previous
                        .entry(key)
                        .or_insert_with(|| format!("{}/{path}", b.id));
                }
            }
        }
        Ok(Self {
            dir,
            dest,
            previous,
            staged: Default::default(),
        })
    }

    pub(super) fn copy(
        &self,
        source: &Path,
        meta: &fs::Metadata,
        relative: &str,
        buffer: &mut Vec<u8>,
        cancel: &CancelToken,
    ) -> Result<([u8; 32], bool)> {
        let target = safe_destination(self.dest, relative)?;
        let staged = || {
            self.staged
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        };
        if !self.previous.is_empty() || staged().sizes.contains(&meta.len()) {
            let key = copy_digest(source, meta, None, buffer, cancel)?;
            let candidate = if let Some(name) = self.previous.get(&key) {
                inspect(self.dir, name).ok()
            } else {
                let name = staged().paths.get(&key).cloned();
                name.and_then(|s| inspect(self.dest, &s).ok())
            };
            if let Some(path) = candidate
                && let Ok(Some(m)) = metadata(&path)
                && m.is_file()
                && m.len() == meta.len()
                && fs::hard_link(path, &target).is_ok()
            {
                // Verify the actual linked file, never just the index or timestamp.
                let linked = metadata(&target)?.context("复用文件已消失")?;
                if linked.is_file() && copy_digest(&target, &linked, None, buffer, cancel)? == key {
                    return Ok((key, true));
                }
                fs::remove_file(&target)?;
            }
        }
        let digest = copy_digest(source, meta, Some(&target), buffer, cancel)?;
        let mut staged = staged();
        staged.sizes.insert(meta.len());
        staged.paths.insert(digest, relative.to_owned());
        Ok((digest, false))
    }
}

// Preserve depth-first order including empty directories. Check each source
// again in the worker before opening it. Only the private backup is writable.
fn collect(
    from: &Path,
    dest: Option<&Path>,
    relative: &str,
    entries: &mut Vec<(String, bool)>,
    cancel: &CancelToken,
) -> Result<()> {
    cancel.check()?;
    ensure!(relative.split('/').count() <= 96, "目录层级过深");
    let path = inspect(from, relative)?;
    let Some(meta) = metadata(&path)? else {
        return Ok(());
    };
    entries.push((relative.into(), meta.is_dir()));
    if meta.is_dir() {
        if let Some(dest) = dest {
            safe_directory(dest, relative)?;
        }
        let mut children = Vec::new();
        for child in fs::read_dir(&path)? {
            cancel.check()?;
            let child = child?;
            let name = child
                .file_name()
                .into_string()
                .map_err(|_| anyhow::anyhow!("文件名编码无效"))?;
            component(&name)?;
            children.push((name, child.file_type()?.is_file()));
        }
        children.sort_unstable();
        for (name, file) in children {
            let name = format!("{relative}/{name}");
            ensure!(name.split('/').count() <= 96, "目录层级过深");
            if file {
                entries.push((name, false));
            } else {
                collect(from, dest, &name, entries, cancel)?;
            }
        }
    }
    Ok(())
}

fn scan(
    from: &Path,
    scope: &[String],
    pool: Option<&Pool<'_>>,
    cancel: &CancelToken,
) -> Result<Tree> {
    let mut entries = Vec::new();
    for root in scope {
        collect(from, pool.map(|p| p.dest), root, &mut entries, cancel)?;
    }
    let checked = launcher_core::integrity::ordered_file_checks(
        &entries,
        Vec::new,
        |buffer, (relative, is_dir)| {
            cancel.check()?;
            if *is_dir {
                return Ok(None);
            }
            let path = inspect(from, relative)?;
            let meta = metadata(&path)?
                .filter(|m| m.is_file())
                .context("快照期间文件已变化")?;
            let (digest, reused) = match pool {
                Some(pool) => pool.copy(&path, &meta, relative, buffer, cancel)?,
                None => (copy_digest(&path, &meta, None, buffer, cancel)?, false),
            };
            Ok(Some((digest, meta.len(), reused)))
        },
    )?;
    let mut tree = Tree {
        index: Some(Index::new()),
        ..Default::default()
    };
    for ((relative, _), file) in entries.into_iter().zip(checked) {
        tree.record(&relative, file);
    }
    Ok(tree)
}

pub(super) fn capture_tree(
    dir: &Path,
    dest: &Path,
    i: &ActiveInstance,
    scope: &[String],
    backups: &[Backup],
    store: &ManagedFileStore,
    cancel: &CancelToken,
) -> Result<Tree> {
    let pool = Pool::load(dir, dest, backups, cancel)?;
    let mut tree = scan(&i.game_root, scope, Some(&pool), cancel)?;
    pack_files::scan(&mut tree, &i.game_root, store, false, Some(&pool), cancel)?;
    Ok(tree)
}

pub(super) fn matches_last(
    dir: &Path,
    i: &ActiveInstance,
    scope: &[String],
    last: &Backup,
    store: &ManagedFileStore,
    cancel: &CancelToken,
) -> Result<bool> {
    // A different ledger rules out a retry without reading the live tree twice.
    let Ok(index) = read_index(dir, last) else {
        return Ok(false);
    };
    let ownership = serde_json::to_vec(store)?;
    if index.get("ownership.json") != Some(&hash(&ownership)) {
        return Ok(false);
    }
    let mut tree = scan(&i.game_root, scope, None, cancel)?;
    pack_files::scan(&mut tree, &i.game_root, store, false, None, cancel)?;
    tree.record(
        "ownership.json",
        Some((
            Sha256::digest(&ownership).into(),
            ownership.len() as u64,
            false,
        )),
    );
    Ok(tree.digest() == last.digest && verified(dir, last, cancel).is_ok())
}

pub(super) fn verified(dir: &Path, b: &Backup, cancel: &CancelToken) -> Result<Index> {
    let src = dir.join(&b.id);
    let scope = roots(&b.kind, b.world.as_deref())?;
    let stored_index = b.index.as_ref().map(|_| read_index(dir, b)).transpose()?;
    let mut tree = if b.kind == Kind::World {
        let mut tree = Tree::default();
        for root in scope {
            tree.visit(&src, None, &root, cancel)?;
        }
        tree
    } else {
        let mut tree = scan(&src, &scope, None, cancel)?;
        if b.pack_files {
            let path = inspect(&src, "ownership.json")?;
            ensure!(
                metadata(&path)?.is_some_and(|m| m.is_file()),
                "快照缺少归属文件"
            );
            let bytes = fs::read(path)?;
            let index = stored_index.as_ref().context("扩展文件快照缺少索引")?;
            ensure!(
                index.get("ownership.json") == Some(&hash(&bytes)),
                "快照归属记录已损坏"
            );
            let store: ManagedFileStore = serde_json::from_slice(&bytes)?;
            store.validate()?;
            pack_files::scan(&mut tree, &src, &store, true, None, cancel)?;
        }
        tree
    };
    if b.kind != Kind::World {
        tree.visit(&src, None, "ownership.json", cancel)?;
    }
    let index = tree.index.take().unwrap_or_default();
    ensure!(tree.digest() == b.digest, "备份已损坏，未改动当前实例");
    if let Some(stored) = stored_index {
        ensure!(stored == index, "快照目录与文件不符");
    }
    Ok(index)
}

// Only launcher-editable instance preferences. No executable, JVM command,
// account, server address or authentication data is accepted from a snapshot.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Preferences {
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    memory_mb: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    window_size: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fullscreen: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    priority: Option<launcher_core::launch::GamePriority>,
    #[serde(skip_serializing_if = "Option::is_none")]
    launcher_visibility: Option<crate::commands::LauncherVisibility>,
    #[serde(skip_serializing_if = "Option::is_none")]
    language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mouse_sensitivity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    master_volume: Option<f64>,
}

#[cfg(test)]
#[test]
fn snapshots_roundtrip_launch_display_without_executable_settings() {
    use serde_json::json;
    for value in [
        json!({"windowSize":"1280×720"}),
        json!({"windowSize":"1366×768","priority":"aboveNormal","fullscreen":false,"launcherVisibility":"trayAndRestore"}),
    ] {
        let prefs: Preferences = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(serde_json::to_value(prefs).unwrap(), value);
    }
    for value in [
        json!({"priority":"realtime"}),
        json!({"javaPath":"bad"}),
        json!({"fullscreen":1}),
    ] {
        assert!(serde_json::from_value::<Preferences>(value).is_err());
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Part {
    All,
    Mods,
    Config,
    Graphics,
    Resources,
    Pack,
    Launch,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Selection {
    pub(super) part: Part,
    token: String,
    pub(super) preferences: Option<Preferences>,
}
pub(super) fn selected(b: &Backup, request: Option<&Selection>) -> Result<Vec<String>> {
    let all = roots(&b.kind, b.world.as_deref())?;
    let Some(r) = request else { return Ok(all) };
    ensure!(b.kind != Kind::World, "世界存档不支持部分恢复");
    ensure!(
        b.kind == Kind::Snapshot || r.part == Part::Mods || r.part == Part::All,
        "回退点仅包含模组"
    );
    Ok(match r.part {
        Part::All => all,
        Part::Mods => vec!["mods".into()],
        Part::Config => CONFIG.iter().map(|x| x.to_string()).collect(),
        Part::Graphics => vec![OPTIONS.into()],
        Part::Resources => vec!["resourcepacks".into(), "shaderpacks".into()],
        Part::Pack => {
            ensure!(b.pack_files, "此快照不包含扩展整合包文件");
            Vec::new()
        }
        Part::Launch => {
            ensure!(
                b.preferences.is_some() && r.preferences.is_some(),
                "此快照未记录启动偏好"
            );
            Vec::new()
        }
    })
}
fn current(i: &ActiveInstance, b: &Backup, cancel: &CancelToken) -> Result<Index> {
    let scope = &roots(&b.kind, None)?;
    let mut tree = scan(&i.game_root, scope, None, cancel)?;
    let store = pack_files::ledger(i, scope, b.pack_files)?;
    pack_files::scan(&mut tree, &i.game_root, &store, false, None, cancel)?;
    let mut files = tree.index.take().unwrap_or_default();
    files.insert("ownership.json".into(), hash(&serde_json::to_vec(&store)?));
    Ok(files)
}
fn token(b: &Backup, current: &Index, prefs: Option<&Preferences>) -> Result<String> {
    Ok(hash(&serde_json::to_vec(&(&b.id, current, prefs))?))
}
pub(super) fn check_current(
    i: &ActiveInstance,
    b: &Backup,
    request: &Selection,
    cancel: &CancelToken,
) -> Result<()> {
    let index = current(i, b, cancel)?;
    ensure!(
        request.token == token(b, &index, request.preferences.as_ref())?,
        "实例或启动偏好已变化，请重新预览差异"
    );
    Ok(())
}

fn part(path: &str) -> Part {
    match path.split('/').next().unwrap_or_default() {
        "pack-files" => Part::Pack,
        "mods" => Part::Mods,
        "resourcepacks" | "shaderpacks" => Part::Resources,
        OPTIONS => Part::Graphics,
        _ => Part::Config,
    }
}

pub(super) fn preview(
    dir: &Path,
    i: &ActiveInstance,
    id: &str,
    compare: Option<&str>,
    prefs: Option<&Preferences>,
    cancel: &CancelToken,
) -> Result<serde_json::Value> {
    use serde_json::json;
    let b = read_backup(dir, id, i)?;
    ensure!(
        b.kind != Kind::World && b.environment == environment(i),
        "仅能比较相同游戏版本、加载器与隔离方式的实例快照"
    );
    let target = verified(dir, &b, cancel)?;
    let comparison = compare.map(|key| read_backup(dir, key, i)).transpose()?;
    let (existing, root, baseline) = if let Some(other) = &comparison {
        ensure!(
            other.id != b.id && other.kind == b.kind && other.environment == b.environment,
            "请比较相同类型和运行环境的不同快照"
        );
        (
            verified(dir, other, cancel)?,
            dir.join(&other.id),
            other.preferences.as_ref(),
        )
    } else {
        (current(i, &b, cancel)?, i.game_root.clone(), prefs)
    };
    let stamp = if compare.is_none() {
        Some(token(&b, &existing, prefs)?)
    } else {
        None
    };
    let mut groups = Vec::new();
    for group in [
        Part::Mods,
        Part::Config,
        Part::Resources,
        Part::Graphics,
        Part::Pack,
    ] {
        if group == Part::Pack
            && (!b.pack_files || comparison.as_ref().is_some_and(|v| !v.pack_files))
        {
            continue;
        }
        if b.kind == Kind::Mods && group != Part::Mods {
            continue;
        }
        let (mut add, mut remove, mut change) = (0, 0, 0);
        let mut examples = vec![];
        for path in target
            .keys()
            .chain(existing.keys().filter(|p| !target.contains_key(*p)))
        {
            if path == "ownership.json" || part(path) != group {
                continue;
            }
            let label = match (existing.get(path), target.get(path)) {
                (Some(v), Some(w)) if v == w => continue,
                (Some(_), Some(_)) => {
                    change += 1;
                    "替换"
                }
                (Some(v), None) if !v.is_empty() => {
                    remove += 1;
                    "移除"
                }
                (None, Some(v)) if !v.is_empty() => {
                    add += 1;
                    "补回"
                }
                _ => continue,
            };
            if examples.len() < 60 {
                let display = path.strip_prefix(pack_files::PREFIX).unwrap_or(path);
                examples.push(format!("{label} · {display}"));
            }
        }
        let mut fields = vec![];
        if group == Part::Graphics {
            let before = options(&root)?;
            let after = options(&dir.join(id))?;
            let values = |bytes: &[u8]| crate::performance::values(std::str::from_utf8(bytes)?);
            if let (Ok(a), Ok(b)) = (values(&before), values(&after)) {
                for (n, label) in [
                    "渲染距离",
                    "模拟距离",
                    "帧率上限",
                    "图像品质",
                    "粒子效果",
                    "实体阴影",
                ]
                .iter()
                .enumerate()
                {
                    if a[n] != b[n] {
                        fields.push(format!(
                            "{label} · {} → {}",
                            a[n].as_deref().unwrap_or("默认"),
                            b[n].as_deref().unwrap_or("默认")
                        ));
                    }
                }
            }
        }
        if group == Part::Pack && add + remove + change == 0 {
            continue;
        }
        groups.push(json!({"part":group,"add":add,"remove":remove,"change":change,"examples":examples,"fields":fields}));
    }
    let mut launch = vec![];
    if let (Some(old), Some(next)) = (baseline, &b.preferences) {
        let a = serde_json::to_value(old)?;
        let b = serde_json::to_value(next)?;
        for (key, label) in [
            ("memoryMode", "内存分配"),
            ("memoryMb", "内存上限 MiB"),
            ("windowSize", "窗口大小"),
            ("fullscreen", "全屏启动"),
            ("priority", "游戏进程优先级"),
            ("launcherVisibility", "启动器窗口"),
            ("language", "显示语言"),
            ("masterVolume", "音量"),
            ("mouseSensitivity", "鼠标灵敏度"),
        ] {
            let show = |v: &serde_json::Value| match v.as_str() {
                Some("manual") => "手动".into(),
                Some("auto") => "自动".into(),
                Some("low") => "低".into(),
                Some("belowNormal") => "低于正常".into(),
                Some("normal") => "正常".into(),
                Some("aboveNormal") => "高于正常".into(),
                Some("high") => "高".into(),
                Some("keep") => "保持现状".into(),
                Some("minimize") => "最小化".into(),
                Some("tray") => "收至托盘".into(),
                Some("trayAndRestore") => "退出游戏后恢复".into(),
                None if v.is_boolean() => if v == true { "开启" } else { "关闭" }.into(),
                Some(s) => s.to_string(),
                None if v.is_null() => "跟随默认".into(),
                None => v.to_string(),
            };
            if a[key] != b[key] {
                launch.push(format!("{label} · {} → {}", show(&a[key]), show(&b[key])));
            }
        }
    }
    Ok(json!({"token":stamp,"groups":groups,"launch":launch,
        "ownership":existing.get("ownership.json")!=target.get("ownership.json")}))
}

#[tauri::command]
pub async fn preview_snapshot(
    state: State<'_, AppState>,
    instance_id: String,
    id: String,
    compare: Option<String>,
    preferences: Option<Preferences>,
) -> Result<serde_json::Value, String> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || -> Result<_> {
        let _guard = crate::BusyGuard::acquire(&state).context("请等待其他任务完成")?;
        let i = state.instance_by_id(&instance_id)?;
        preview(
            &storage(&state.install_root, &i)?,
            &i,
            &id,
            compare.as_deref(),
            preferences.as_ref(),
            &CancelToken::new(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| format!("{e:#}"))
}

fn options(root: &Path) -> Result<Vec<u8>> {
    let p = inspect(root, OPTIONS)?;
    if let Some(m) = metadata(&p)? {
        ensure!(
            m.is_file() && m.len() <= 4 * 1024 * 1024,
            "游戏选项文件异常"
        );
        return Ok(fs::read(p)?);
    }
    Ok(vec![])
}

pub(super) fn graphics(
    root: &Path,
    src: &Path,
    index: &Index,
    tx: &mut FileTransaction,
) -> Result<()> {
    let previous = options(src)?;
    ensure!(
        index.get(OPTIONS).is_some_and(|v| *v == hash(&previous))
            || (!index.contains_key(OPTIONS) && previous.is_empty()),
        "快照画质数据已变化"
    );
    let values = crate::performance::values(std::str::from_utf8(&previous)?)?;
    let now = options(root)?;
    let text = std::str::from_utf8(&now)?;
    crate::performance::values(text)?;
    let updated = crate::performance::replace_options(text, &values);
    if updated.as_bytes() != now {
        let path = inspect(root, OPTIONS)?;
        tx.prepare_path(&path)?;
        atomic_write_file(&path, updated.as_bytes())?;
    }
    Ok(())
}
