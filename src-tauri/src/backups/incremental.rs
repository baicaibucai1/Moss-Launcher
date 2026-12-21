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
pub(super) struct Pool {
    paths: HashMap<[u8; 32], PathBuf>,
    sizes: HashSet<u64>,
}
impl Pool {
    pub(super) fn load(dir: &Path, i: &ActiveInstance, cancel: &CancelToken) -> Result<Self> {
        let mut pool = Self::default();
        let (backups, _) = list(dir, i)?;
        // Limit the cost of discovering reusable files, even with years of manual backups.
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
                if digest.is_empty()
                    || !scoped(&path, &roots)
                    || path.split('/').any(|v| component(v).is_err())
                {
                    continue;
                }
                let mut key = [0; 32];
                if hex::decode_to_slice(digest, &mut key).is_err() || pool.paths.contains_key(&key)
                {
                    continue;
                }
                let Ok(path) = inspect(dir, &format!("{}/{path}", b.id)) else {
                    continue;
                };
                if let Ok(Some(m)) = metadata(&path)
                    && m.is_file()
                {
                    pool.remember(key, m.len(), path);
                }
            }
        }
        Ok(pool)
    }

    pub(super) fn remember(&mut self, key: [u8; 32], size: u64, path: PathBuf) {
        self.sizes.insert(size);
        self.paths.insert(key, path);
    }

    pub(super) fn link(
        &self,
        from: &Path,
        dest: &Path,
        relative: &str,
        size: u64,
        cancel: &CancelToken,
    ) -> Result<Option<[u8; 32]>> {
        if !self.sizes.contains(&size) {
            return Ok(None);
        }
        let mut live = Tree::default();
        live.visit(from, None, relative, cancel)?;
        ensure!(live.files == 1 && live.bytes == size, "快照期间文件已变化");
        let Some(previous) = self.paths.get(&live.last_digest) else {
            return Ok(None);
        };
        let target = safe_destination(dest, relative)?;
        if fs::hard_link(previous, &target).is_err() {
            // Filesystems without hard links fall back to an independent copy.
            return Ok(None);
        }
        // Always verify the linked bytes, even if the index itself was intact.
        let mut check = Tree::default();
        check.visit(dest, None, relative, cancel)?;
        if check.files == 1 && check.last_digest == live.last_digest {
            return Ok(Some(live.last_digest));
        }
        fs::remove_file(target)?;
        Ok(None)
    }
}

pub(super) fn verified(dir: &Path, b: &Backup, cancel: &CancelToken) -> Result<Index> {
    let src = dir.join(&b.id);
    let mut tree = Tree {
        index: (b.kind != Kind::World).then(Index::new),
        ..Default::default()
    };
    for root in roots(&b.kind, b.world.as_deref())? {
        tree.visit(&src, None, &root, cancel)?;
    }
    if b.kind != Kind::World {
        tree.visit(&src, None, "ownership.json", cancel)?;
    }
    let index = tree.index.take().unwrap_or_default();
    ensure!(tree.digest() == b.digest, "备份已损坏，未改动当前实例");
    if b.index.is_some() {
        ensure!(read_index(dir, b)? == index, "快照目录与文件不符");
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
    language: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mouse_sensitivity: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    master_volume: Option<f64>,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Part {
    All,
    Mods,
    Config,
    Graphics,
    Resources,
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
        Part::Launch => {
            ensure!(
                b.preferences.is_some() && r.preferences.is_some(),
                "此快照未记录启动偏好"
            );
            Vec::new()
        }
    })
}
fn current(i: &ActiveInstance, scope: &[String], cancel: &CancelToken) -> Result<Index> {
    let mut tree = Tree {
        index: Some(Index::new()),
        ..Default::default()
    };
    for root in scope {
        tree.visit(&i.game_root, None, root, cancel)?;
    }
    let mut files = tree.index.take().unwrap_or_default();
    let mut store = ManagedFileStore::snapshot(&i.game_root)?;
    store.files.retain(|r| scoped(&r.relative_path, scope));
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
    let index = current(i, &roots(&b.kind, None)?, cancel)?;
    ensure!(
        request.token == token(b, &index, request.preferences.as_ref())?,
        "实例或启动偏好已变化，请重新预览差异"
    );
    Ok(())
}

fn part(path: &str) -> Part {
    match path.split('/').next().unwrap_or_default() {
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
        (
            current(i, &roots(&b.kind, None)?, cancel)?,
            i.game_root.clone(),
            prefs,
        )
    };
    let stamp = if compare.is_none() {
        Some(token(&b, &existing, prefs)?)
    } else {
        None
    };
    let mut groups = Vec::new();
    for group in [Part::Mods, Part::Config, Part::Resources, Part::Graphics] {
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
                examples.push(format!("{label} · {path}"));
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
            ("language", "显示语言"),
            ("masterVolume", "音量"),
            ("mouseSensitivity", "鼠标灵敏度"),
        ] {
            let show = |v: &serde_json::Value| match v.as_str() {
                Some("manual") => "手动".into(),
                Some("auto") => "自动".into(),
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
