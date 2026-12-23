use crate::packs::PackPackage;
use crate::{game_sources, http, modrinth, task::CancelToken};
use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::header::HeaderValue;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration;

const CURSEFORGE_API: &str = "https://api.curseforge.com/v1";
const MCIM: &str = "https://mod.mcimirror.top";
const API_KEY_HEADER: &str = "x-api-key";
const BATCH_SIZE: usize = 50;
const MOD_CLASS_ID: u32 = 6;
const MAX_METADATA_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct ResolvedCurseForgeFile {
    pub project_id: u64,
    pub file_id: u64,
    pub relative_path: String,
    pub download_url: Option<String>,
    pub local_path: Option<PathBuf>,
    pub file_page: String,
    pub requires_api_key: bool,
    pub size: u64,
    pub sha1: String,
}

#[derive(Debug, Deserialize)]
struct Envelope<T> {
    data: Vec<T>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileMetadata {
    id: u64,
    mod_id: u64,
    file_name: String,
    file_length: u64,
    download_url: Option<String>,
    #[serde(default)]
    hashes: Vec<FileHash>,
    #[serde(default)]
    is_available: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ModMetadata {
    id: u64,
    class_id: Option<u32>,
    allow_mod_distribution: Option<bool>,
    slug: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FileHash {
    value: String,
    algo: u32,
}

#[derive(Serialize)]
struct FileIdsRequest<'a> {
    #[serde(rename = "fileIds")]
    file_ids: &'a [u64],
}

#[derive(Serialize)]
struct ModIdsRequest<'a> {
    #[serde(rename = "modIds")]
    mod_ids: &'a [u64],
}

pub fn resolve_packages<F>(
    client: &Client,
    packages: &[PackPackage],
    api_key: &str,
    progress: F,
) -> Result<Vec<ResolvedCurseForgeFile>>
where
    F: FnMut(usize, usize, u64, u64),
{
    resolve_packages_at(client, packages, Some(api_key), CURSEFORGE_API, progress)
}

fn resolve_packages_at<F>(
    client: &Client,
    packages: &[PackPackage],
    api_key: Option<&str>,
    api_base: &str,
    mut progress: F,
) -> Result<Vec<ResolvedCurseForgeFile>>
where
    F: FnMut(usize, usize, u64, u64),
{
    let api_key = api_key.map(validate_api_key).transpose()?;
    if packages.len() > 20_000 {
        bail!("CurseForge 文件引用数量超过上限");
    }
    let required = packages
        .iter()
        .filter(|package| package.required)
        .collect::<Vec<_>>();
    if required.is_empty() {
        return Ok(Vec::new());
    }

    let file_ids = required
        .iter()
        .map(|package| package.file_id)
        .collect::<Vec<_>>();
    let mut files = Vec::with_capacity(required.len());
    for (batch_index, batch) in file_ids.chunks(BATCH_SIZE).enumerate() {
        for (offset, package) in required
            .iter()
            .skip(batch_index * BATCH_SIZE)
            .take(batch.len())
            .enumerate()
        {
            progress(
                batch_index * BATCH_SIZE + offset + 1,
                required.len(),
                package.project_id,
                package.file_id,
            );
        }
        let response: Envelope<FileMetadata> = post_json(
            client,
            &format!("{api_base}/mods/files"),
            api_key.as_deref(),
            &FileIdsRequest { file_ids: batch },
        )?;
        files.extend(response.data);
    }

    let file_by_id = files
        .into_iter()
        .map(|file| (file.id, file))
        .collect::<HashMap<_, _>>();
    let project_ids = required
        .iter()
        .map(|package| package.project_id)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut mods = HashMap::new();
    for batch in project_ids.chunks(BATCH_SIZE) {
        let response: Envelope<ModMetadata> = post_json(
            client,
            &format!("{api_base}/mods"),
            api_key.as_deref(),
            &ModIdsRequest { mod_ids: batch },
        )?;
        for metadata in response.data {
            mods.insert(metadata.id, metadata);
        }
    }

    let mut resolved = Vec::with_capacity(required.len());
    let mut names = HashMap::<String, (u64, u64)>::new();
    for package in required {
        let file = file_by_id.get(&package.file_id).with_context(|| {
            format!(
                "CurseForge 没有返回文件 {}/{}",
                package.project_id, package.file_id
            )
        })?;
        if file.mod_id != package.project_id {
            bail!(
                "CurseForge 返回的 modId 不匹配：请求 {}, 返回 {}",
                package.project_id,
                file.mod_id
            );
        }
        if file.is_available == Some(false) {
            bail!(
                "CurseForge 文件 {}/{} 当前不可下载",
                package.project_id,
                package.file_id
            );
        }
        if file.file_length == 0 {
            bail!(
                "CurseForge 文件 {}/{} 大小无效",
                package.project_id,
                package.file_id
            );
        }
        let project = mods
            .get(&package.project_id)
            .with_context(|| format!("CurseForge 没有返回项目 {}", package.project_id))?;
        let (directory, category, extension) = match project.class_id {
            Some(MOD_CLASS_ID) => ("mods", "mc-mods", ".jar"),
            Some(12) => ("resourcepacks", "texture-packs", ".zip"),
            Some(class_id) => bail!(
                "CurseForge 项目 {} 的类型 classId={} 暂不支持；当前支持模组和资源包",
                package.project_id,
                class_id
            ),
            None => bail!("CurseForge 项目 {} 缺少 classId", package.project_id),
        };

        let file_name = validate_file_name(&file.file_name)?;
        if !file_name.to_ascii_lowercase().ends_with(extension) {
            bail!("CurseForge 文件类型与项目不符：{file_name}");
        }
        let relative_path = format!("{directory}/{file_name}");
        let normalized = relative_path.to_lowercase();
        if let Some((other_project, other_file)) =
            names.insert(normalized, (package.project_id, package.file_id))
        {
            bail!(
                "CurseForge 文件路径冲突：{relative_path} 同时来自 {other_project}/{other_file} 和 {}/{}",
                package.project_id,
                package.file_id
            );
        }

        let download_url = authorized_url(file, project, api_key.is_none())?;
        let requires_api_key = api_key.is_some() && download_url.is_some();
        let file_page = match project.slug.as_deref() {
            Some(slug)
                if !slug.is_empty()
                    && slug
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') =>
            {
                format!(
                    "https://www.curseforge.com/minecraft/{category}/{slug}/files/{}",
                    file.id
                )
            }
            _ => format!(
                "https://www.curseforge.com/projects/{} (fileID {})",
                project.id, file.id
            ),
        };
        let sha1 = file
            .hashes
            .iter()
            .find(|hash| hash.algo == 1)
            .map(|hash| validate_sha1(&hash.value))
            .transpose()?
            .with_context(|| {
                format!(
                    "CurseForge 文件 {}/{} 缺少 SHA-1",
                    package.project_id, package.file_id
                )
            })?;

        resolved.push(ResolvedCurseForgeFile {
            project_id: package.project_id,
            file_id: package.file_id,
            relative_path,
            download_url,
            file_page,
            local_path: None,
            requires_api_key,
            size: file.file_length,
            sha1,
        });
    }

    Ok(resolved)
}

fn authorized_url(
    file: &FileMetadata,
    project: &ModMetadata,
    mirror: bool,
) -> Result<Option<String>> {
    if project.allow_mod_distribution == Some(false) {
        return Ok(None);
    }
    let Some(value) = file
        .download_url
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return Ok(None);
    };
    let url = validate_download_url(value)?;
    if url.port().is_some() || !url.path().starts_with("/files/") {
        return Ok(None);
    }
    match (mirror, url.host_str()) {
        (true, Some("edge.forgecdn.net")) if url.query().is_none() => {
            Ok(Some(format!("{MCIM}{}", url.path())))
        }
        (false, Some("edge.forgecdn.net" | "mediafilez.forgecdn.net")) => Ok(Some(url.to_string())),
        _ => Ok(None),
    }
}

pub(crate) fn plan_install(
    packages: &[PackPackage],
    key: Option<&str>,
    wait: Option<&crate::task::TaskContext>,
    pack_path: &Path,
    cancel: &CancelToken,
) -> Result<Vec<ResolvedCurseForgeFile>> {
    if !packages.iter().any(|p| p.required) {
        return Ok(Vec::new());
    }
    let base = match key {
        Some(_) => CURSEFORGE_API,
        None if game_sources::policy() == game_sources::GameSource::Official => bail!(
            "当前设置为仅官方源。请在下载设置中改为自动以使用 MCIM，或保存 CurseForge API key。"
        ),
        None => "https://mod.mcimirror.top/curseforge/v1",
    };
    let client = http::client_with_timeout_and_redirects(
        Duration::from_secs(45),
        reqwest::redirect::Policy::none(),
    )?;
    let mut files = resolve_packages_at(&client, packages, key, base, |_, _, _, _| {})
        .with_context(|| {
            if key.is_some() {
                "CurseForge 文件解析失败"
            } else {
                "MCIM 文件解析失败，请检查网络或配置官方 CurseForge API key"
            }
        })?;
    cancel.check()?;
    let downloads = dirs::download_dir();
    let roots = [pack_path.parent(), downloads.as_deref()];
    for file in &mut files {
        cancel.check()?;
        let name = Path::new(&file.relative_path)
            .file_name()
            .context("缺少文件名")?;
        if file.size > mossbridge_protocol::MAX_CLIENT_FILE_BYTES {
            bail!("CurseForge 文件超过安装上限：{}", file.relative_path);
        }
        for root in roots.iter().flatten() {
            let candidate = root.join(name);
            if candidate.symlink_metadata().is_ok_and(|m| {
                m.is_file() && !crate::paths::is_link_or_reparse(&m) && m.len() == file.size
            }) && http::sha1_file_with_cancel(&candidate, cancel)
                .is_ok_and(|hash| hash == file.sha1)
            {
                file.local_path = Some(candidate);
                break;
            }
        }
    }
    cancel.check()?;
    // Only use an independently published, byte-identical Modrinth file.
    let mut missing = files
        .iter_mut()
        .filter(|f| f.local_path.is_none() && f.download_url.is_none())
        .collect::<Vec<_>>();
    if !missing.is_empty() {
        let mr = modrinth::ModrinthClient::with_timeout(
            modrinth::MODRINTH_API_BASE,
            Duration::from_secs(12),
        )?
        .with_retry_policy(0, Duration::ZERO);
        for batch in missing.chunks_mut(50) {
            let hashes = batch.iter().map(|f| f.sha1.clone()).collect::<Vec<_>>();
            let Ok(matches) = mr.version_files_by_sha1_with_cancel(&hashes, cancel) else {
                cancel.check()?;
                break;
            };
            for file in batch {
                if let Some(version) = matches.get(&file.sha1) {
                    file.download_url = modrinth_match(&version.files, &file.sha1, file.size);
                }
            }
        }
    }
    if let Some(task) = wait {
        wait_for_files(&mut files, &roots, task, cancel)?;
    }
    require_complete(&files)?;
    Ok(files)
}

fn modrinth_match(files: &[modrinth::ModrinthFile], sha1: &str, size: u64) -> Option<String> {
    files
        .iter()
        .find(|f| {
            f.size == size
                && f.hashes
                    .sha1
                    .as_deref()
                    .is_some_and(|s| s.eq_ignore_ascii_case(sha1))
                && validate_download_url(&f.url).is_ok_and(|url| {
                    url.host_str() == Some("cdn.modrinth.com")
                        && url.port().is_none()
                        && url.path().starts_with("/data/")
                })
        })
        .map(|f| f.url.clone())
}

fn wait_for_files(
    files: &mut [ResolvedCurseForgeFile],
    roots: &[Option<&Path>],
    task: &crate::task::TaskContext,
    cancel: &CancelToken,
) -> Result<()> {
    use crate::task::PendingPackFile;
    let mut rejected = HashMap::new();
    let mut waiting = false;
    loop {
        cancel.check()?;
        let mut pending = Vec::new();
        for file in files
            .iter_mut()
            .filter(|f| f.local_path.is_none() && f.download_url.is_none())
        {
            let name = Path::new(&file.relative_path)
                .file_name()
                .context("无效文件名")?;
            let mut mismatch = false;
            for dir in roots.iter().flatten() {
                let path = dir.join(name);
                let Ok(meta) = path.symlink_metadata() else {
                    continue;
                };
                if !meta.is_file()
                    || crate::paths::is_link_or_reparse(&meta)
                    || meta.len() != file.size
                {
                    mismatch = true;
                    continue;
                }
                let stamp = meta.modified().ok();
                if stamp.is_some() && rejected.get(&path) == Some(&stamp) {
                    mismatch = true;
                    continue;
                }
                match http::sha1_file_with_cancel(&path, cancel) {
                    Ok(hash) if hash == file.sha1 => {
                        file.local_path = Some(path);
                        break;
                    }
                    Ok(_) => {
                        mismatch = true;
                        rejected.insert(path, stamp);
                    }
                    Err(_) => cancel.check()?,
                }
            }
            if file.local_path.is_none() {
                pending.push(PendingPackFile {
                    name: name.to_string_lossy().into_owned(),
                    page: file.file_page.clone(),
                    size: file.size,
                    mismatch,
                });
            }
        }
        if pending.is_empty() {
            if waiting {
                task.set_pending_files(Vec::new());
            }
            return Ok(());
        }
        waiting = true;
        task.set_pending_files(pending);
        for _ in 0..10 {
            cancel.check()?;
            thread::sleep(Duration::from_millis(150));
        }
    }
}

fn require_complete(files: &[ResolvedCurseForgeFile]) -> Result<()> {
    let needed = files
        .iter()
        .filter(|f| f.local_path.is_none() && f.download_url.is_none())
        .map(|f| format!("{}  {}", f.relative_path, f.file_page))
        .collect::<Vec<_>>();
    if !needed.is_empty() {
        bail!(
            "有 {} 个文件需手动补齐。请从官方页面下载指定版本，保留原文件名，放在系统下载文件夹或整合包旁，再重试。已有同名文件时请核对版本。\n{}",
            needed.len(),
            needed.join("\n")
        );
    }
    Ok(())
}

fn post_json<T: DeserializeOwned, B: Serialize + ?Sized>(
    client: &Client,
    url: &str,
    api_key: Option<&str>,
    body: &B,
) -> Result<T> {
    let mut last_status = None;
    for attempt in 1..=5 {
        let mut request = client.post(url);
        if let Some(key) = api_key {
            let mut header =
                HeaderValue::from_str(key).context("CurseForge API key 包含非法字符")?;
            header.set_sensitive(true);
            request = request.header(API_KEY_HEADER, header);
        }
        let response = request
            .json(body)
            .timeout(Duration::from_secs(45))
            .send()
            .with_context(|| format!("请求 CurseForge {url} 失败"))?;
        let status = response.status();
        if status.is_success() {
            let mut bytes = Vec::new();
            response
                .take(MAX_METADATA_BYTES + 1)
                .read_to_end(&mut bytes)
                .context("读取 CurseForge 响应失败")?;
            if bytes.len() as u64 > MAX_METADATA_BYTES {
                bail!("CurseForge 响应超过大小上限");
            }
            return serde_json::from_slice(&bytes).context("解析 CurseForge 响应失败");
        }
        last_status = Some(status);
        if status != StatusCode::TOO_MANY_REQUESTS || attempt == 5 {
            break;
        }
        let wait = response
            .headers()
            .get(reqwest::header::RETRY_AFTER)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(attempt as u64)
            .clamp(1, 15);
        thread::sleep(Duration::from_secs(wait));
    }

    match last_status {
        Some(StatusCode::TOO_MANY_REQUESTS) => {
            bail!("CurseForge API 请求过于频繁，请稍后重试")
        }
        Some(StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN) => {
            if api_key.is_none() {
                bail!("MCIM 拒绝访问，请稍后重试或配置官方 CurseForge API key")
            }
            bail!("CurseForge API key 无效或无权访问")
        }
        Some(status) => bail!("CurseForge API 返回 HTTP {status}"),
        None => bail!("CurseForge API 请求失败"),
    }
}

fn validate_api_key(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        bail!("尚未配置 CurseForge API key，无法下载整合包文件");
    }
    if value.len() > 256 || value.chars().any(char::is_control) {
        bail!("CurseForge API key 格式无效");
    }
    Ok(value.to_string())
}

fn validate_file_name(value: &str) -> Result<String> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 255
        || value == "."
        || value == ".."
        || value.contains('/')
        || value.contains('\\')
        || value.chars().any(char::is_control)
    {
        bail!("CurseForge 文件名不安全：{value}");
    }
    mossbridge_protocol::validate_relative_path(
        &format!("mods/{value}"),
        "CurseForge 文件路径",
        false,
    )?;
    Ok(value.to_string())
}

fn validate_sha1(value: &str) -> Result<String> {
    let value = value.trim().to_ascii_lowercase();
    if value.len() != 40 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("CurseForge 返回的 SHA-1 格式无效");
    }
    Ok(value)
}

fn validate_download_url(value: &str) -> Result<reqwest::Url> {
    let url = reqwest::Url::parse(value).context("CurseForge 下载地址无效")?;
    if url.scheme() != "https" || url.host_str().is_none() {
        bail!("CurseForge 下载地址必须使用 HTTPS");
    }
    let authority_has_credentials = url
        .as_str()
        .split('/')
        .nth(2)
        .is_some_and(|authority| authority.contains('@'));
    if !url.username().is_empty() || authority_has_credentials {
        bail!("CurseForge 下载地址不能包含账号信息");
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::{resolve_packages_at, validate_api_key, validate_download_url, validate_file_name};
    use crate::packs::PackPackage;
    use reqwest::blocking::Client;
    use serde_json::{Value, json};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::thread;
    use std::time::Duration;

    #[test]
    fn pending_files_reject_wrong_bytes_resume_and_allow_cancellation() {
        use sha1::{Digest, Sha1};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("one.jar");
        let mut files = [super::ResolvedCurseForgeFile {
            project_id: 1,
            file_id: 2,
            relative_path: "mods/one.jar".into(),
            download_url: None,
            local_path: None,
            file_page: "https://www.curseforge.com/minecraft/mc-mods/one/files/2".into(),
            requires_api_key: false,
            size: 4,
            sha1: hex::encode(Sha1::digest(b"good")),
        }];
        for abort in [false, true] {
            let run = crate::task::TaskRegistry::default().start("pack-install");
            let ctx = run.context();
            let token = ctx.cancel_token();
            files[0].local_path = None;
            std::fs::write(&path, b"fake").unwrap();
            thread::scope(|scope| {
                let worker = scope
                    .spawn(|| super::wait_for_files(&mut files, &[Some(dir.path())], &ctx, &token));
                let mut rejected = false;
                for _ in 0..200 {
                    if ctx
                        .handle()
                        .snapshot()
                        .pending_files
                        .first()
                        .is_some_and(|f| f.mismatch)
                    {
                        rejected = true;
                        break;
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                if !abort && rejected {
                    std::fs::write(&path, b"good").unwrap();
                    for _ in 0..250 {
                        if worker.is_finished() {
                            break;
                        }
                        thread::sleep(Duration::from_millis(20));
                    }
                }
                if !worker.is_finished() {
                    token.cancel();
                }
                assert!(rejected);
                assert_eq!(worker.join().unwrap().is_err(), abort);
            });
            if !abort {
                assert_eq!(files[0].local_path.as_ref(), Some(&path));
                assert!(ctx.handle().snapshot().pending_files.is_empty());
            }
        }
    }

    #[test]
    fn rejects_unsafe_curseforge_names_and_urls() {
        assert!(validate_file_name("example-1.0.jar").is_ok());
        assert!(validate_file_name("../example.jar").is_err());
        assert!(validate_file_name("folder/example.jar").is_err());
        assert!(validate_download_url("https://edge.forgecdn.net/files/1/2/a.jar").is_ok());
        assert!(validate_download_url("file:///C:/a.jar").is_err());
        assert!(validate_download_url("http://edge.forgecdn.net/files/1/2/a.jar").is_err());
    }

    #[test]
    fn requires_nonempty_api_key() {
        assert!(validate_api_key("").is_err());
        assert!(validate_api_key("test-key").is_ok());
    }

    #[test]
    fn mirror_resolves_resource_pack_without_credentials_and_respects_opt_out() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = thread::spawn(move || {
            for data in [
                json!([
                    {"id":101,"modId":1,"fileName":"ui.zip","fileLength":17,"downloadUrl":"https://edge.forgecdn.net/files/1/2/ui.zip","hashes":[{"algo":1,"value":"a".repeat(40)}]},
                    {"id":102,"modId":2,"fileName":"custom.jar","fileLength":101,"downloadUrl":"https://edge.forgecdn.net/files/1/3/custom.jar","hashes":[{"algo":1,"value":"b".repeat(40)}]}
                ]),
                json!([{"id":1,"classId":12,"slug":"ui","allowModDistribution":true},
                    {"id":2,"classId":6,"slug":"custom","allowModDistribution":false}]),
            ] {
                let (mut stream, _) = listener.accept().unwrap();
                let request = read_request(&mut stream);
                assert!(!request.to_lowercase().contains("x-api-key"));
                let body = json!({"data":data}).to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .unwrap();
            }
        });
        let packages = [1, 2].map(|id| PackPackage {
            project_id: id,
            file_id: id + 100,
            required: true,
        });
        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let result = resolve_packages_at(
            &client,
            &packages,
            None,
            &format!("http://{address}"),
            |_, _, _, _| {},
        )
        .unwrap();
        server.join().unwrap();
        assert_eq!(result[0].relative_path, "resourcepacks/ui.zip");
        assert_eq!(
            result[0].download_url.as_deref(),
            Some("https://mod.mcimirror.top/files/1/2/ui.zip")
        );
        assert!(result.iter().all(|f| !f.requires_api_key));
        assert!(result[1].download_url.is_none());
        let error = super::require_complete(&result).unwrap_err().to_string();
        assert!(error.contains("custom/files/102"));
        assert!(!error.contains("ui.zip"));
    }

    #[test]
    fn independent_download_requires_matching_digest_size_and_origin() {
        let hash = "a".repeat(40);
        let mut file: crate::modrinth::ModrinthFile = serde_json::from_value(json!({
            "url":"https://cdn.modrinth.com/data/p/a.jar","size":42,"hashes":{"sha1":hash}
        }))
        .unwrap();
        let lookup = |f| super::modrinth_match(&[f], &hash, 42);
        assert!(lookup(file.clone()).is_some());
        file.size = 41;
        assert!(lookup(file.clone()).is_none());
        file.size = 42;
        file.hashes.sha1 = Some("b".repeat(40));
        assert!(lookup(file.clone()).is_none());
        file.hashes.sha1 = Some(hash.clone());
        file.url = "https://cdn.modrinth.com.invalid/data/p/a.jar".into();
        assert!(lookup(file).is_none());
    }

    #[test]
    fn resolves_curseforge_files_in_batches_with_identity_checks() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
        let address = listener.local_addr().expect("server address");
        let server = thread::spawn(move || {
            let mut requests = Vec::new();
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().expect("accept request");
                let request = read_request(&mut stream);
                let (path, body) = request_parts(&request);
                let response = if path.ends_with("/mods/files") {
                    let ids = body["fileIds"]
                        .as_array()
                        .expect("fileIds")
                        .iter()
                        .map(|value| value.as_u64().expect("file id"))
                        .collect::<Vec<_>>();
                    let files = ids
                        .iter()
                        .map(|file_id| {
                            let project_id = *file_id - 1000;
                            json!({
                                "id": file_id,
                                "modId": project_id,
                                "fileName": format!("mod-{project_id}.jar"),
                                "fileLength": 128,
                                "downloadUrl": format!(
                                    "https://edge.forgecdn.net/files/{project_id}/{file_id}/mod.jar"
                                ),
                                "hashes": [{
                                    "algo": 1,
                                    "value": format!("{project_id:040x}")
                                }],
                                "isAvailable": true
                            })
                        })
                        .collect::<Vec<_>>();
                    json!({"data": files})
                } else {
                    let ids = body["modIds"]
                        .as_array()
                        .expect("modIds")
                        .iter()
                        .map(|value| value.as_u64().expect("mod id"))
                        .collect::<Vec<_>>();
                    let mods = ids
                        .iter()
                        .map(|id| json!({"id": id, "classId": 6}))
                        .collect::<Vec<_>>();
                    json!({"data": mods})
                };
                let body = response.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                )
                .expect("write response");
                requests.push((path, request.to_ascii_lowercase()));
            }
            requests
        });

        let client = Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(10))
            .build()
            .expect("build client");
        let packages = (1..=51)
            .map(|project_id| PackPackage {
                project_id,
                file_id: 1000 + project_id,
                required: true,
            })
            .collect::<Vec<_>>();
        let mut progressed = 0;
        let resolved = resolve_packages_at(
            &client,
            &packages,
            Some("test-key"),
            &format!("http://{address}/v1"),
            |_, _, _, _| {
                progressed += 1;
            },
        )
        .expect("resolve CurseForge files");
        let requests = server.join().expect("join test server");

        assert_eq!(resolved.len(), 51);
        assert_eq!(progressed, 51);
        assert_eq!(resolved[0].relative_path, "mods/mod-1.jar");
        assert_eq!(resolved[50].relative_path, "mods/mod-51.jar");
        assert!(resolved.iter().all(|file| file.requires_api_key));
        assert_eq!(
            requests
                .iter()
                .filter(|(path, _)| path.ends_with("/mods/files"))
                .count(),
            2
        );
        assert_eq!(
            requests
                .iter()
                .filter(|(path, _)| path.ends_with("/mods"))
                .count(),
            2
        );
        assert!(
            requests
                .iter()
                .all(|(_, request)| { request.contains("x-api-key: test-key") })
        );
    }

    fn read_request(stream: &mut std::net::TcpStream) -> String {
        let mut bytes = Vec::new();
        let mut buffer = [0_u8; 4096];
        let header_end = loop {
            let read = stream.read(&mut buffer).expect("read request");
            assert!(read > 0, "client closed before headers");
            bytes.extend_from_slice(&buffer[..read]);
            if let Some(index) = find_bytes(&bytes, b"\r\n\r\n") {
                break index + 4;
            }
        };
        let header = std::str::from_utf8(&bytes[..header_end]).expect("utf-8 headers");
        let content_length = header
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        while bytes.len() < header_end + content_length {
            let read = stream.read(&mut buffer).expect("read request body");
            assert!(read > 0, "client closed before body");
            bytes.extend_from_slice(&buffer[..read]);
        }
        String::from_utf8(bytes).expect("utf-8 request")
    }

    fn request_parts(request: &str) -> (String, Value) {
        let (header, body) = request.split_once("\r\n\r\n").expect("request parts");
        let path = header
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .expect("request path")
            .to_string();
        (path, serde_json::from_str(body).expect("request JSON"))
    }

    fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
        haystack
            .windows(needle.len())
            .position(|window| window == needle)
    }
}
