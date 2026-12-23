use crate::{AppState, commands::emit_task_snapshot, tasks::AppTask};
use anyhow::{Context, Result, bail, ensure};
use launcher_core::{
    TaskContext,
    download::{DownloadItem, DownloadResourceKind, DownloadSource, DownloadSourceKind, download},
    http,
    packs::LoaderKind,
    paths::safe_absolute_directory,
};
use reqwest::{Url, blocking::Client, redirect::Policy};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};
use tauri::{AppHandle, State};

const MIRROR: &str = "https://mod.mcimirror.top";
const MAX_FILE: u64 = 1024 * 1024 * 1024;
#[derive(Debug, Deserialize, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Modpack,
    Mod,
    Shader,
    Resourcepack,
}
impl Kind {
    fn class(self) -> u64 {
        match self {
            Self::Modpack => 4471,
            Self::Mod => 6,
            Self::Shader => 6552,
            Self::Resourcepack => 12,
        }
    }
    fn slug(self) -> &'static str {
        match self {
            Self::Modpack => "modpack",
            Self::Mod => "mod",
            Self::Shader => "shader",
            Self::Resourcepack => "resourcepack",
        }
    }
}
#[derive(Deserialize, Copy, Clone, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Platform {
    Curseforge,
    Modrinth,
}
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Query {
    #[serde(default)]
    instance_id: String,
    platform: Platform,
    kind: Kind,
    mirror: bool,
    #[serde(default)]
    term: String,
    #[serde(default)]
    sort: String,
    #[serde(default)]
    offset: u32,
    #[serde(default)]
    project: String,
    #[serde(default)]
    version: String,
}
struct Catalog {
    client: Client,
    game: String,
    loader: Option<(&'static str, &'static str)>,
    q: Query,
}
#[derive(Serialize)]
pub struct Project {
    id: String,
    title: String,
    description: String,
    icon: String,
    downloads: u64,
    slug: String,
    restricted: bool,
}
#[derive(Serialize)]
pub struct ReleasePage {
    versions: Vec<File>,
    more: bool,
}

#[derive(Serialize)]
pub struct File {
    id: String,
    name: String,
    filename: String,
    size: u64,
    channel: String,
    compatibility: String,
    date: String,
    dependencies: usize,
    #[serde(skip)]
    url: String,
    #[serde(skip)]
    sha1: String,
}
fn string(v: &Value, key: &str) -> String {
    v[key].as_str().unwrap_or_default().to_owned()
}
fn compatibility(fields: &[&Value]) -> String {
    fields
        .iter()
        .filter_map(|field| field.as_array())
        .map(|items| {
            let mut values = items
                .iter()
                .filter_map(Value::as_str)
                .take(4)
                .collect::<Vec<_>>()
                .join(", ");
            if items.len() > 4 {
                values.push('…');
            }
            values
        })
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}
fn contains(v: &Value, expected: &str) -> bool {
    v.as_array().is_some_and(|list| {
        list.iter()
            .any(|x| x.as_str().is_some_and(|s| s.eq_ignore_ascii_case(expected)))
    })
}
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}
impl Catalog {
    fn new(q: Query, game: String, kind: Option<LoaderKind>) -> Result<Self> {
        ensure!(
            q.kind == Kind::Modpack || !game.is_empty(),
            "请先设置实例的 Minecraft 版本"
        );
        let loader = if q.kind == Kind::Mod {
            ensure!(
                q.platform == Platform::Curseforge,
                "请使用 Modrinth 模组浏览器"
            );
            Some(match kind {
                Some(LoaderKind::NeoForge) => ("NeoForge", "6"),
                Some(LoaderKind::Forge) => ("Forge", "1"),
                Some(LoaderKind::Fabric) => ("Fabric", "4"),
                _ => bail!("请先为实例安装 NeoForge、Forge 或 Fabric"),
            })
        } else {
            None
        };
        ensure!(q.term.len() <= 512 && q.offset <= 10000, "搜索参数超出限制");
        Ok(Self {
            q,
            game,
            loader,
            client: http::client_with_timeout_and_redirects(
                Duration::from_secs(12),
                Policy::none(),
            )?,
        })
    }
    fn cf(&self) -> bool {
        self.q.platform == Platform::Curseforge
    }
    fn request(&self, path: &str, args: &[(&str, &str)], mirror: bool) -> Result<Value> {
        let host = match (self.cf(), mirror) {
            (true, true) => "https://mod.mcimirror.top/curseforge/v1",
            (true, false) => "https://api.curseforge.com/v1",
            (false, true) => "https://mod.mcimirror.top/modrinth/v2",
            (false, false) => "https://api.modrinth.com/v2",
        };
        let mut request = self.client.get(format!("{host}/{path}")).query(args);
        if self.cf() && !mirror {
            let key = launcher_core::configured_curseforge_api_key()?
                .context("请在设置中配置 CurseForge API key，或选择国内镜像")?;
            let mut header = reqwest::header::HeaderValue::from_str(&key)?;
            header.set_sensitive(true);
            request = request.header("x-api-key", header);
        }
        let response = request.send()?;
        ensure!(
            response.status().is_success(),
            "服务返回 {}",
            response.status()
        );
        let mut bytes = Vec::new();
        const MAX: u64 = 12 * 1024 * 1024;
        response.take(MAX + 1).read_to_end(&mut bytes)?;
        ensure!(bytes.len() as u64 <= MAX, "返回数据过大");
        let v: Value = serde_json::from_slice(&bytes)?;
        if self.cf() {
            Ok(v.get("data").context("CurseForge 返回格式异常")?.clone())
        } else {
            Ok(v)
        }
    }
    fn get(&self, path: &str, args: &[(&str, &str)]) -> Result<Value> {
        if self.q.mirror {
            match self.request(path, args, true) {
                Ok(v) => return Ok(v),
                Err(first) => {
                    return self
                        .request(path, args, false)
                        .with_context(|| format!("国内镜像不可用（{first}），官方源请求失败"));
                }
            }
        }
        self.request(path, args, false)
    }
    fn search(&self) -> Result<Vec<Project>> {
        let offset = self.q.offset.to_string();
        let raw = if self.cf() {
            let class = self.q.kind.class().to_string();
            let mut args = vec![
                ("gameId", "432"),
                ("classId", &class),
                ("pageSize", "24"),
                ("index", &offset),
                (
                    "sortField",
                    match self.q.sort.as_str() {
                        "updated" => "3",
                        "newest" => "11",
                        "relevance" if !self.q.term.is_empty() => "2",
                        _ => "6",
                    },
                ),
                ("sortOrder", "desc"),
            ];
            if !self.game.is_empty() {
                args.push(("gameVersion", &self.game));
            }
            if !self.q.term.is_empty() {
                args.push(("searchFilter", &self.q.term));
            }
            if let Some((_, loader)) = self.loader {
                args.push(("modLoaderType", loader));
            }
            self.get("mods/search", &args)?
        } else {
            let mut filters = vec![vec![format!("project_type:{}", self.q.kind.slug())]];
            if !self.game.is_empty() {
                filters.push(vec![format!("versions:{}", self.game)]);
            }
            let facets = json!(filters).to_string();
            self.get(
                "search",
                &[
                    ("facets", &facets),
                    ("query", &self.q.term),
                    ("offset", &offset),
                    ("limit", "24"),
                    (
                        "index",
                        match self.q.sort.as_str() {
                            "updated" => "updated",
                            "relevance" if !self.q.term.is_empty() => "relevance",
                            _ => "downloads",
                        },
                    ),
                ],
            )?["hits"]
                .take()
        };
        Ok(raw
            .as_array()
            .context("搜索结果格式异常")?
            .iter()
            .filter_map(|v| {
                let mut project = if self.cf() {
                    if v["classId"] != self.q.kind.class() {
                        return None;
                    }
                    Project {
                        id: v["id"].as_u64()?.to_string(),
                        title: string(v, "name"),
                        description: string(v, "summary"),
                        icon: string(&v["logo"], "thumbnailUrl"),
                        slug: string(v, "slug"),
                        downloads: v["downloadCount"].as_f64().unwrap_or_default() as u64,
                        restricted: v["allowModDistribution"] == false,
                    }
                } else {
                    if v["project_type"] != self.q.kind.slug() {
                        return None;
                    }
                    Project {
                        id: string(v, "project_id"),
                        title: string(v, "title"),
                        description: string(v, "description"),
                        icon: string(v, "icon_url"),
                        slug: string(v, "slug"),
                        downloads: v["downloads"].as_u64().unwrap_or_default(),
                        restricted: false,
                    }
                };
                if ![
                    "https://media.forgecdn.net/",
                    "https://mediafilez.forgecdn.net/",
                    "https://cdn.modrinth.com/",
                ]
                .iter()
                .any(|prefix| project.icon.starts_with(prefix))
                {
                    project.icon.clear();
                }
                valid_id(&project.id).then_some(project)
            })
            .collect())
    }
    fn files(&self) -> Result<ReleasePage> {
        const PAGE: usize = 24;
        let offset = self.q.offset as usize;
        let mut more = false;
        let id = &self.q.project;
        ensure!(valid_id(id), "无效的项目编号");
        let raw = if self.cf() {
            let number = id.parse::<u64>()?;
            let project = self.get(&format!("mods/{number}"), &[])?;
            ensure!(
                project["id"] == number
                    && project["gameId"] == 432
                    && project["classId"] == self.q.kind.class(),
                "项目与请求类型不一致"
            );
            ensure!(
                project["allowModDistribution"] != false,
                "作者限制了第三方下载，请前往 CurseForge 项目页"
            );
            let index = offset.to_string();
            let mut args = if self.q.kind == Kind::Modpack {
                // Ask for one extra result, including entries that cannot be redistributed.
                vec![("pageSize", "25"), ("index", index.as_str())]
            } else {
                vec![("pageSize", "50")]
            };
            if !self.game.is_empty() {
                args.push(("gameVersion", self.game.as_str()));
            }
            if let Some((_, loader)) = self.loader {
                args.push(("modLoaderType", loader));
            }
            let mut raw = self.get(&format!("mods/{number}/files"), &args)?;
            if self.q.kind == Kind::Modpack
                && let Some(rows) = raw.as_array_mut()
            {
                more = rows.len() > PAGE;
                rows.truncate(PAGE);
            }
            raw
        } else {
            let project = self.get(&format!("project/{id}"), &[])?;
            ensure!(
                project["id"] == *id && project["project_type"] == self.q.kind.slug(),
                "项目与请求类型不一致"
            );
            // Large modpacks may have hundreds of releases. Recheck the selected
            // version and its project instead of downloading the entire list twice.
            if self.q.kind == Kind::Modpack && !self.q.version.is_empty() {
                let version = &self.q.version;
                ensure!(valid_id(version), "无效的整合包版本编号");
                let value = self.get(&format!("version/{version}"), &[])?;
                ensure!(value["id"] == *version, "整合包版本编号不匹配");
                Value::Array(vec![value])
            } else if self.q.kind == Kind::Modpack {
                // The full /project/.../version response contains every changelog.
                // Fetch only the newest page of IDs and sort that page by release date.
                let releases = project["versions"].as_array().context("项目缺少版本索引")?;
                more = releases.len() > offset + PAGE;
                let ids = releases
                    .iter()
                    .rev()
                    .skip(offset)
                    .take(PAGE)
                    .map(|v| v.as_str().filter(|s| valid_id(s)).context("无效的版本编号"))
                    .collect::<Result<Vec<_>>>()?;
                if ids.is_empty() {
                    Value::Array(vec![])
                } else {
                    let raw = self.get("versions", &[("ids", &json!(ids).to_string())])?;
                    ensure!(
                        raw.as_array().is_some_and(|rows| rows
                            .iter()
                            .all(|row| row["id"].as_str().is_some_and(|id| ids.contains(&id)))),
                        "版本列表与项目索引不一致"
                    );
                    raw
                }
            } else if self.game.is_empty() {
                self.get(&format!("project/{id}/version"), &[])?
            } else {
                self.get(
                    &format!("project/{id}/version"),
                    &[("game_versions", &json!([self.game]).to_string())],
                )?
            }
        };
        let mut files = raw
            .as_array()
            .context("版本列表格式异常")?
            .iter()
            .filter_map(|v| self.file(v))
            .collect::<Vec<_>>();
        files.sort_by(|a, b| b.date.cmp(&a.date));
        Ok(ReleasePage {
            versions: files,
            more,
        })
    }
    fn file(&self, v: &Value) -> Option<File> {
        let row = if self.cf() {
            if v["modId"].as_u64()?.to_string() != self.q.project
                || v["isAvailable"] == false
                || (!self.game.is_empty() && !contains(&v["gameVersions"], &self.game))
                || self
                    .loader
                    .is_some_and(|(name, _)| !contains(&v["gameVersions"], name))
            {
                return None;
            }
            File {
                id: v["id"].as_u64()?.to_string(),
                name: string(v, "displayName"),
                filename: string(v, "fileName"),
                size: v["fileLength"].as_u64()?,
                url: string(v, "downloadUrl"),
                sha1: string(
                    v["hashes"].as_array()?.iter().find(|h| h["algo"] == 1)?,
                    "value",
                ),
                compatibility: compatibility(&[&v["gameVersions"]]),
                date: string(v, "fileDate"),
                channel: match v["releaseType"].as_u64() {
                    Some(1) => "正式版",
                    Some(2) => "Beta",
                    _ => "Alpha",
                }
                .into(),
                dependencies: v["dependencies"].as_array().map_or(0, |list| {
                    list.iter().filter(|d| d["relationType"] == 3).count()
                }),
            }
        } else {
            if v["project_id"] != self.q.project
                || (!self.game.is_empty() && !contains(&v["game_versions"], &self.game))
            {
                return None;
            }
            let files = v["files"].as_array()?;
            let f = files
                .iter()
                .find(|f| f["primary"] == true)
                .or_else(|| files.first())?;
            File {
                id: string(v, "id"),
                name: string(v, "version_number"),
                filename: string(f, "filename"),
                size: f["size"].as_u64()?,
                url: string(f, "url"),
                sha1: string(&f["hashes"], "sha1"),
                compatibility: compatibility(&[&v["game_versions"], &v["loaders"]]),
                date: string(v, "date_published"),
                channel: match v["version_type"].as_str() {
                    Some("release") => "正式版",
                    Some("beta") => "Beta",
                    _ => "Alpha",
                }
                .into(),
                dependencies: 0,
            }
        };
        let ext = if self.q.kind == Kind::Modpack && !self.cf() {
            ".mrpack"
        } else if self.q.kind == Kind::Mod {
            ".jar"
        } else {
            ".zip"
        };
        if !row.filename.to_ascii_lowercase().ends_with(ext)
            || launcher_core::modrinth::sanitize_filename(&row.filename).ok()? != row.filename
            || !valid_id(&row.id)
            || !(1..=if self.q.kind == Kind::Modpack {
                8 * MAX_FILE
            } else {
                MAX_FILE
            })
                .contains(&row.size)
            || row.sha1.len() != 40
            || !row.sha1.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return None;
        }
        let url = Url::parse(&row.url).ok()?;
        if url.scheme() != "https"
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        let valid = if self.cf() {
            matches!(
                url.host_str(),
                Some("edge.forgecdn.net" | "mediafilez.forgecdn.net" | "media.forgecdn.net")
            ) && url.path().starts_with("/files/")
        } else {
            url.host_str() == Some("cdn.modrinth.com")
                && url
                    .path()
                    .starts_with(&format!("/data/{}/versions/{}/", self.q.project, row.id))
        };
        valid.then_some(row)
    }
}

fn catalog(state: &AppState, mut q: Query) -> Result<(Catalog, PathBuf)> {
    if q.kind == Kind::Modpack {
        if launcher_core::game_sources::policy()
            == launcher_core::game_sources::GameSource::Official
        {
            q.mirror = false;
        }
        return Ok((Catalog::new(q, String::new(), None)?, PathBuf::new()));
    }
    let instance = state.instance_by_id(&q.instance_id)?;
    let c = Catalog::new(
        q,
        instance.minecraft_version.context("实例未设置游戏版本")?,
        instance.loader.map(|v| v.kind),
    )?;
    Ok((c, instance.game_root))
}
async fn worker<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T, String> {
    tauri::async_runtime::spawn_blocking(work)
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("{e:#}"))
}
#[tauri::command]
pub async fn search_content(
    state: State<'_, AppState>,
    query: Query,
) -> Result<Vec<Project>, String> {
    let state = state.inner().clone();
    worker(move || catalog(&state, query)?.0.search()).await
}
#[tauri::command]
pub async fn content_versions(state: State<'_, AppState>, query: Query) -> Result<Value, String> {
    let state = state.inner().clone();
    worker(move || {
        let c = catalog(&state, query)?.0;
        let page = c.files()?;
        // Existing add-on browsers consume a flat array.
        Ok(if c.q.kind == Kind::Modpack {
            serde_json::to_value(page)?
        } else {
            serde_json::to_value(page.versions)?
        })
    })
    .await
}
#[derive(Serialize)]
pub struct Outcome {
    pack: Option<String>,
    installed: bool,
    jar: Option<String>,
}
fn fetch(c: &Catalog, game: &Path, cache: &Path, ctx: &TaskContext) -> Result<Outcome> {
    let cancel = ctx.cancel_token();
    ctx.set_phase("checking");
    let file = c
        .files()?
        .versions
        .into_iter()
        .find(|f| f.id == c.q.version)
        .context("文件已失效或不匹配当前实例，请刷新版本")?;
    cancel.check()?;
    let root = safe_absolute_directory(&cache.join("content").join(&file.sha1))?;
    let mut item = DownloadItem::new(&root, &file.filename, DownloadResourceKind::PackFile)
        .with_size(file.size)
        .with_max_bytes(file.size)
        .with_sha1(&file.sha1)
        .with_retries(0);
    if c.q.kind == Kind::Modpack && file.size > 32 * 1024 * 1024 {
        item = item.with_timeout(std::time::Duration::from_secs(30 * 60));
    }
    let url = Url::parse(&file.url)?;
    if c.q.mirror && (!c.cf() || url.host_str() == Some("edge.forgecdn.net")) {
        item = item.with_source(DownloadSource::new(
            format!("{MIRROR}{}", url.path()),
            DownloadSourceKind::Mirror,
        ));
    }
    let mut official = DownloadSource::new(&file.url, DownloadSourceKind::Official);
    if c.cf() && url.host_str() == Some("edge.forgecdn.net") {
        if let Some(key) = launcher_core::configured_curseforge_api_key()? {
            official = official
                .with_header("x-api-key", key)
                .with_origin(url.origin().ascii_serialization());
            item = item.with_source(official);
        } else if !c.q.mirror {
            bail!("仅官方源下载需要 CurseForge API key");
        }
    } else {
        item = item.with_source(official);
    }
    ctx.set_phase("downloading");
    ctx.set_bytes(0, file.size);
    let report = download(&http::client()?, &item, &cancel, |p| {
        ctx.set_bytes(p.completed_bytes, p.total_bytes)
    })?;
    cancel.check()?;
    ctx.set_phase("verifying");
    #[cfg(test)]
    println!(
        "download source: {:?}",
        report.attempts.last().map(|a| a.source)
    );
    let path = Path::new(&report.path);
    if c.q.kind == Kind::Modpack {
        let descriptor = launcher_core::inspect_pack(path)?;
        let expected = if c.cf() {
            launcher_core::PackFormat::CurseForge
        } else {
            launcher_core::PackFormat::Modrinth
        };
        ensure!(
            descriptor.format == expected,
            "下载的文件不是所选平台的整合包"
        );
        return Ok(Outcome {
            installed: false,
            jar: None,
            pack: Some(report.path),
        });
    }
    if c.q.kind == Kind::Mod {
        return Ok(Outcome {
            pack: None,
            installed: false,
            jar: Some(report.path),
        });
    }
    let installed = launcher_core::visual_pack::install(
        game,
        path,
        &file.filename,
        c.q.kind == Kind::Shader,
        &file.sha1,
        &cancel,
    )?;
    Ok(Outcome {
        pack: None,
        installed,
        jar: None,
    })
}
#[tauri::command]
pub async fn download_content(
    app: AppHandle,
    state: State<'_, AppState>,
    query: Query,
) -> Result<Outcome, String> {
    let state = state.inner().clone();
    let task = AppTask::begin(&state, "content-download")?;
    emit_task_snapshot(&app, &task.handle().snapshot());
    worker(move || {
        let ctx = task.context();
        let result = (|| {
            let (c, game) = catalog(&state, query)?;
            fetch(&c, &game, &crate::library::mod_cache_dir(&state)?, &ctx)
        })();
        let snapshot = match &result {
            Ok(_) => task.complete(),
            Err(_) if ctx.cancel_requested() => task.cancel(),
            Err(e) => task.fail_from_error(e),
        };
        emit_task_snapshot(&app, &snapshot);
        result
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample(platform: Platform, kind: Kind, project: &str) -> Catalog {
        Catalog::new(
            Query {
                instance_id: "test".into(),
                platform,
                kind,
                mirror: true,
                term: String::new(),
                sort: String::new(),
                offset: 0,
                project: project.into(),
                version: String::new(),
            },
            "1.21.1".into(),
            Some(LoaderKind::NeoForge),
        )
        .unwrap()
    }
    #[test]
    fn pack_versions_require_matching_project_format_and_public_download() {
        let mut cf = sample(Platform::Curseforge, Kind::Modpack, "123");
        cf.game.clear();
        let mut f = json!({"modId":123,"id":555,"fileName":"example.zip","fileLength":22,"gameVersions":["1.20.1","Forge"],"downloadUrl":"https://edge.forgecdn.net/files/1/2/example.zip","hashes":[{"algo":1,"value":"a".repeat(40)}]});
        assert_eq!(cf.file(&f).unwrap().compatibility, "1.20.1, Forge");
        f["downloadUrl"] = Value::Null;
        assert!(cf.file(&f).is_none());
        let mut mr = sample(Platform::Modrinth, Kind::Modpack, "abc");
        mr.game.clear();
        let mut f = json!({"id":"xyz","project_id":"abc","game_versions":["1.20.1"],"loaders":["fabric"],"files":[{"filename":"example.mrpack","size":45,"hashes":{"sha1":"b".repeat(40)},"url":"https://cdn.modrinth.com/data/abc/versions/xyz/example.mrpack"}]});
        assert_eq!(mr.file(&f).unwrap().compatibility, "1.20.1 · fabric");
        f["files"][0]["filename"] = json!("example.jar");
        assert!(mr.file(&f).is_none());
        f["files"][0]["filename"] = json!("example.mrpack");
        f["project_id"] = json!("mismatch");
        assert!(mr.file(&f).is_none());
    }

    #[test]
    fn filters_loader_origin_game_and_file() {
        let c = sample(Platform::Curseforge, Kind::Mod, "123");
        let f = json!({"modId":123,"id":555,"fileName":"test.jar","fileLength":20,"gameVersions":["NeoForge","1.21.1"],"downloadUrl":"https://edge.forgecdn.net/files/1/2/test.jar","hashes":[{"algo":1,"value":"a".repeat(40)}]});
        assert!(c.file(&f).is_some());
        for (field, bad) in [
            ("modId", json!(234)),
            ("downloadUrl", Value::Null),
            ("downloadUrl", json!("https://example.com/files/t.jar")),
            ("fileName", json!("../test.jar")),
            ("gameVersions", json!(["Forge", "1.21.1"])),
            ("gameVersions", json!(["NeoForge", "1.21"])),
            ("isAvailable", json!(false)),
        ] {
            let mut changed = f.clone();
            changed[field] = bad;
            assert!(c.file(&changed).is_none(), "{field}");
        }
    }
    #[test]
    #[ignore = "queries public metadata and previews one small Modrinth archive"]
    fn live_modpack_preview() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut catalog = sample(Platform::Modrinth, Kind::Modpack, "");
        catalog.game.clear();
        catalog.q.term = "Fabulously Optimized".into();
        let started = std::time::Instant::now();
        let hit = catalog
            .search()?
            .into_iter()
            .find(|p| p.slug == "fabulously-optimized")
            .context("missing sample pack")?;
        println!("search {:?}", started.elapsed());
        catalog.q.project = hit.id;
        let version = catalog
            .files()?
            .versions
            .into_iter()
            .find(|v| v.size <= 2 * 1024 * 1024)
            .context("no small release")?;
        println!("through list {:?}", started.elapsed());
        catalog.q.version = version.id;
        let run = launcher_core::TaskRegistry::new(2).start("content-download");
        let target = dir.path().join("untouched");
        let result = fetch(&catalog, &target, &dir.path().join("cache"), &run.context())?;
        assert!(!target.exists() && !result.installed);
        let path = result.pack.context("no local archive")?;
        assert_eq!(std::fs::metadata(path)?.len(), version.size);
        println!("{} {} bytes, preview only", version.filename, version.size);
        run.complete();
        Ok(())
    }

    #[test]
    #[ignore = "real MCIM and platform endpoints"]
    fn live_downloads() -> Result<()> {
        let dir = std::env::temp_dir().join(format!(
            "moss-content-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir)?;
        let registry = launcher_core::TaskRegistry::new(10);
        for (platform, kind, id) in [
            (Platform::Curseforge, Kind::Shader, "627557"),
            (Platform::Modrinth, Kind::Resourcepack, "uvpymuxq"),
            (Platform::Modrinth, Kind::Shader, "HVnmMxH1"),
            (Platform::Curseforge, Kind::Resourcepack, "664719"),
            (Platform::Curseforge, Kind::Mod, "238222"),
        ] {
            let mut c = sample(platform, kind, id);
            let hits = c.search()?;
            ensure!(!hits.is_empty(), "empty search");
            let files = c.files()?.versions;
            let f = files.first().context("no file")?;
            println!("{kind:?} {} {}", c.q.project, f.filename);
            c.q.version = f.id.clone();
            let run = registry.start("content-download");
            let game = dir.join(id);
            std::fs::create_dir_all(&game)?;
            let result = fetch(&c, &game, &dir.join("cache"), &run.context())?;
            if kind == Kind::Mod {
                let jar = result.jar.unwrap();
                let mut cache = launcher_core::mod_cache::ModCache::new(dir.join("inspect"));
                let inspected =
                    launcher_core::mod_import::inspect_local_mods(&game, &mut cache, &[jar])?;
                assert!(inspected.items[0].can_import);
            } else {
                assert!(result.installed);
            }
            run.complete();
        }
        std::fs::remove_dir_all(dir)?;
        Ok(())
    }
}
