use crate::AppState;
use launcher_core::mod_icons::{
    MAX_ICON_BYTES, MAX_INLINE_ICON_CHARS, encode_icon_data_url, extract_inline_icon, validate_icon,
};
use reqwest::blocking::{Client, Response};
use reqwest::header::{ACCEPT, CONTENT_TYPE};
use reqwest::redirect::Policy;
use reqwest::{StatusCode, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::State;

const OFFICIAL_API_BASE: &str = "https://api.modrinth.com/v2";
const OFFICIAL_CDN_ORIGIN: &str = "https://cdn.modrinth.com";
const PROJECT_ICON_REQUEST_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_PROJECT_API_BYTES: u64 = 256 * 1024;
const MAX_PROJECT_ID_BYTES: usize = 64;
const PROJECT_ICON_CACHE_DIR: &str = "project-icons-v1";
const PROJECT_ICON_CACHE_SCHEMA_VERSION: u32 = 1;
const PROJECT_ICON_CACHE_TTL_SECS: u64 = 7 * 24 * 60 * 60;
const PROJECT_ICON_CACHE_MAX_ENTRIES: usize = 128;
const PROJECT_ICON_CACHE_MAX_BYTES: u64 = 16 * 1024 * 1024;
const MAX_PROJECT_ICON_CACHE_FILE_BYTES: u64 = MAX_INLINE_ICON_CHARS as u64 + 4096;
static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
struct IconEndpoints {
    api_base: String,
    cdn_origin: Url,
}

impl IconEndpoints {
    fn official() -> Self {
        Self {
            api_base: OFFICIAL_API_BASE.to_string(),
            cdn_origin: Url::parse(OFFICIAL_CDN_ORIGIN).expect("official Modrinth CDN URL"),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ModrinthProjectMetadata {
    id: String,
    #[serde(default)]
    icon_url: Option<String>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct CachedProjectIcon {
    schema_version: u32,
    project_id: String,
    fetched_at: u64,
    data_url: String,
}

#[tauri::command]
pub async fn mod_project_icon(
    state: State<'_, AppState>,
    project_id: String,
) -> Result<Option<String>, String> {
    let project_id = validate_project_id(&project_id)?;
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let cache_root = crate::library::mod_cache_dir(&state)
            .map_err(|error| format!("读取模组缓存目录失败: {error:#}"))?;
        let client = launcher_core::http::client_with_timeout_and_redirects(
            PROJECT_ICON_REQUEST_TIMEOUT,
            Policy::none(),
        )
        .map_err(|error| format!("创建 Modrinth 图标请求客户端失败: {error:#}"))?;
        resolve_project_icon(
            &project_id,
            &cache_root,
            &IconEndpoints::official(),
            &client,
            unix_seconds(),
        )
    })
    .await
    .map_err(|error| format!("Modrinth 项目图标任务异常退出: {error}"))?
}

fn resolve_project_icon(
    project_id: &str,
    cache_root: &Path,
    endpoints: &IconEndpoints,
    client: &Client,
    now: u64,
) -> Result<Option<String>, String> {
    let project_id = validate_project_id(project_id)?;
    let cache_dir = project_icon_cache_dir(cache_root).ok();
    if let Some(cache_dir) = cache_dir.as_deref()
        && let Ok(Some(data_url)) = read_cached_project_icon(cache_dir, &project_id, now)
    {
        return Ok(Some(data_url));
    }

    let Some(icon_url) = resolve_official_icon_url(&project_id, endpoints, client)? else {
        return Ok(None);
    };
    let Some(data_url) = download_verified_icon(&icon_url, client)? else {
        return Ok(None);
    };

    if let Some(cache_dir) = cache_dir.as_deref()
        && let Err(error) = write_cached_project_icon(cache_dir, &project_id, &data_url, now)
    {
        log::warn!("缓存 Modrinth 项目图标失败: {error}");
    }
    Ok(Some(data_url))
}

fn resolve_official_icon_url(
    project_id: &str,
    endpoints: &IconEndpoints,
    client: &Client,
) -> Result<Option<Url>, String> {
    let endpoint = format!(
        "{}/project/{}",
        endpoints.api_base.trim_end_matches('/'),
        project_id
    );
    let response = client
        .get(&endpoint)
        .header(ACCEPT, "application/json")
        .send()
        .map_err(|error| format!("请求 Modrinth 项目信息失败: {error}"))?;
    match response.status() {
        StatusCode::NOT_FOUND => return Ok(None),
        status if !status.is_success() => {
            return Err(format!("Modrinth 项目信息请求返回 HTTP {status}"));
        }
        _ => {}
    }
    ensure_response_media_type(&response, "application/json", "Modrinth 项目信息")?;
    let body = read_bounded_response(response, MAX_PROJECT_API_BYTES, "Modrinth 项目信息")?;
    parse_project_icon_url(&body, &endpoints.cdn_origin)
}

fn parse_project_icon_url(body: &[u8], cdn_origin: &Url) -> Result<Option<Url>, String> {
    let project: ModrinthProjectMetadata = serde_json::from_slice(body)
        .map_err(|error| format!("解析 Modrinth 项目信息失败: {error}"))?;
    let project_id = validate_project_id(&project.id)?;
    let Some(raw_url) = project.icon_url.as_deref().map(str::trim) else {
        return Ok(None);
    };
    if raw_url.is_empty() {
        return Ok(None);
    }
    validate_cdn_icon_url(raw_url, &project_id, cdn_origin).map(Some)
}

fn download_verified_icon(url: &Url, client: &Client) -> Result<Option<String>, String> {
    let response = client
        .get(url.clone())
        .send()
        .map_err(|error| format!("下载 Modrinth CDN 图标失败: {error}"))?;
    match response.status() {
        StatusCode::NOT_FOUND => return Ok(None),
        status if !status.is_success() => {
            return Err(format!("Modrinth CDN 图标请求返回 HTTP {status}"));
        }
        _ => {}
    }
    let content_type = response_media_type(&response)?;
    let content_length = response.content_length();
    let bytes = read_bounded_response(response, MAX_ICON_BYTES, "Modrinth CDN 图标")?;
    validate_icon_response(content_type.as_deref(), content_length, &bytes).map(Some)
}

fn validate_icon_response(
    content_type: Option<&str>,
    content_length: Option<u64>,
    bytes: &[u8],
) -> Result<String, String> {
    if bytes.len() as u64 > MAX_ICON_BYTES {
        return Err(format!("Modrinth 图标超过 {MAX_ICON_BYTES} 字节限制"));
    }
    if let Some(expected) = content_length
        && expected != bytes.len() as u64
    {
        return Err("Modrinth 图标响应长度与声明不一致".to_string());
    }
    let declared = content_type.ok_or_else(|| "Modrinth 图标缺少 Content-Type".to_string())?;
    if !matches!(declared, "image/png" | "image/jpeg" | "image/webp") {
        return Err(format!("不支持的 Modrinth 图标类型: {declared}"));
    }
    let info = validate_icon(bytes).map_err(|error| format!("无效的 Modrinth 图标: {error:#}"))?;
    if declared != info.mime_type {
        return Err(format!(
            "Modrinth 图标声明类型 {declared} 与实际类型 {} 不一致",
            info.mime_type
        ));
    }
    encode_icon_data_url(bytes).map_err(|error| format!("编码 Modrinth 图标失败: {error:#}"))
}

fn validate_project_id(value: &str) -> Result<String, String> {
    let value = value.trim();
    if value.is_empty() {
        return Err("Modrinth 项目 ID 为空".to_string());
    }
    if value.len() > MAX_PROJECT_ID_BYTES {
        return Err("Modrinth 项目 ID 过长".to_string());
    }
    if !value
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err("Modrinth 项目 ID 包含不支持的字符".to_string());
    }
    Ok(value.to_string())
}

fn validate_cdn_icon_url(
    raw_url: &str,
    project_id: &str,
    expected_origin: &Url,
) -> Result<Url, String> {
    let url = Url::parse(raw_url).map_err(|error| format!("Modrinth 图标 URL 无效: {error}"))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Modrinth 图标 URL 不能包含凭据".to_string());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("Modrinth 图标 URL 不能包含查询参数或片段".to_string());
    }
    if url.scheme() != expected_origin.scheme()
        || url.host_str() != expected_origin.host_str()
        || url.port_or_known_default() != expected_origin.port_or_known_default()
    {
        return Err("Modrinth 图标 URL 不是官方 CDN 来源".to_string());
    }
    let segments = url
        .path_segments()
        .map(|segments| segments.collect::<Vec<_>>())
        .unwrap_or_default();
    if segments.len() < 3 || segments[0] != "data" || segments[1] != project_id {
        return Err("Modrinth 图标 URL 路径不属于对应项目".to_string());
    }
    if segments.iter().any(|segment| {
        segment.is_empty()
            || matches!(*segment, "." | "..")
            || !segment
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
    }) {
        return Err("Modrinth 图标 URL 路径包含不支持的字符".to_string());
    }
    Ok(url)
}

fn ensure_response_media_type(
    response: &Response,
    expected: &str,
    label: &str,
) -> Result<(), String> {
    let actual =
        response_media_type(response)?.ok_or_else(|| format!("{label}响应缺少 Content-Type"))?;
    if actual != expected {
        return Err(format!("{label}响应类型无效: {actual}"));
    }
    Ok(())
}

fn response_media_type(response: &Response) -> Result<Option<String>, String> {
    let Some(value) = response.headers().get(CONTENT_TYPE) else {
        return Ok(None);
    };
    let value = value
        .to_str()
        .map_err(|_| "响应 Content-Type 不是有效文本".to_string())?;
    Ok(Some(
        value
            .split(';')
            .next()
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase(),
    ))
}

fn read_bounded_response(
    response: Response,
    max_bytes: u64,
    label: &str,
) -> Result<Vec<u8>, String> {
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes)
    {
        return Err(format!("{label}超过 {max_bytes} 字节限制"));
    }
    let mut bytes = Vec::new();
    response
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("读取{label}响应失败: {error}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("{label}超过 {max_bytes} 字节限制"));
    }
    Ok(bytes)
}

fn project_icon_cache_dir(cache_root: &Path) -> Result<PathBuf, String> {
    launcher_core::safe_absolute_directory(&cache_root.join(PROJECT_ICON_CACHE_DIR))
        .map_err(|error| format!("创建 Modrinth 项目图标缓存目录失败: {error:#}"))
}

fn cache_file_path(cache_dir: &Path, project_id: &str) -> PathBuf {
    let digest = hex::encode(Sha256::digest(project_id.as_bytes()));
    cache_dir.join(format!("{digest}.json"))
}

fn read_cached_project_icon(
    cache_dir: &Path,
    project_id: &str,
    now: u64,
) -> Result<Option<String>, String> {
    let path = cache_file_path(cache_dir, project_id);
    let metadata = match fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("检查项目图标缓存失败: {error}")),
    };
    if launcher_core::is_link_or_reparse(&metadata)
        || !metadata.is_file()
        || metadata.len() > MAX_PROJECT_ICON_CACHE_FILE_BYTES
    {
        let _ = fs::remove_file(&path);
        return Ok(None);
    }
    let bytes = match fs::read(&path) {
        Ok(bytes) if bytes.len() as u64 <= MAX_PROJECT_ICON_CACHE_FILE_BYTES => bytes,
        Ok(_) => {
            let _ = fs::remove_file(&path);
            return Ok(None);
        }
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("读取项目图标缓存失败: {error}")),
    };
    let record = match serde_json::from_slice::<CachedProjectIcon>(&bytes) {
        Ok(record) => record,
        Err(_) => {
            let _ = fs::remove_file(&path);
            return Ok(None);
        }
    };
    let fresh = record.schema_version == PROJECT_ICON_CACHE_SCHEMA_VERSION
        && record.project_id == project_id
        && now
            .checked_sub(record.fetched_at)
            .is_some_and(|age| age <= PROJECT_ICON_CACHE_TTL_SECS);
    if !fresh {
        let _ = fs::remove_file(&path);
        return Ok(None);
    }
    let Some(icon) = extract_inline_icon(&record.data_url) else {
        let _ = fs::remove_file(&path);
        return Ok(None);
    };
    Ok(Some(icon.data_url()))
}

fn write_cached_project_icon(
    cache_dir: &Path,
    project_id: &str,
    data_url: &str,
    now: u64,
) -> Result<(), String> {
    let record = CachedProjectIcon {
        schema_version: PROJECT_ICON_CACHE_SCHEMA_VERSION,
        project_id: project_id.to_string(),
        fetched_at: now,
        data_url: data_url.to_string(),
    };
    let bytes =
        serde_json::to_vec(&record).map_err(|error| format!("序列化项目图标缓存失败: {error}"))?;
    if bytes.len() as u64 > MAX_PROJECT_ICON_CACHE_FILE_BYTES {
        return Err("项目图标缓存记录超过大小限制".to_string());
    }
    let path = cache_file_path(cache_dir, project_id);
    atomic_write_file(&path, &bytes).map_err(|error| format!("写入项目图标缓存失败: {error}"))?;
    let _ = prune_project_icon_cache(cache_dir);
    Ok(())
}

fn atomic_write_file(destination: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let directory = destination
        .parent()
        .ok_or_else(|| std::io::Error::other("cache file has no parent"))?;
    let file_name = destination
        .file_name()
        .and_then(|value| value.to_str())
        .ok_or_else(|| std::io::Error::other("cache file has no valid name"))?;
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = directory.join(format!(
        ".{file_name}.tmp-{}-{unique}-{counter}",
        std::process::id()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        if fs::symlink_metadata(destination).is_ok_and(|metadata| {
            launcher_core::is_link_or_reparse(&metadata) || !metadata.is_file()
        }) {
            return Err(std::io::Error::other(
                "refusing to replace unsafe icon cache file",
            ));
        }
        match fs::rename(&temporary, destination) {
            Ok(()) => Ok(()),
            Err(_) if destination.exists() => {
                let backup = directory.join(format!(
                    ".{file_name}.previous-{}-{unique}-{counter}",
                    std::process::id()
                ));
                fs::rename(destination, &backup)?;
                match fs::rename(&temporary, destination) {
                    Ok(()) => {
                        let _ = fs::remove_file(backup);
                        Ok(())
                    }
                    Err(error) => {
                        let _ = fs::rename(&backup, destination);
                        Err(error)
                    }
                }
            }
            Err(error) => Err(error),
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn prune_project_icon_cache(cache_dir: &Path) -> std::io::Result<()> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(cache_dir)? {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if launcher_core::is_link_or_reparse(&metadata)
            || !metadata.is_file()
            || path.extension().and_then(|value| value.to_str()) != Some("json")
        {
            continue;
        }
        entries.push((
            metadata.modified().unwrap_or(UNIX_EPOCH),
            metadata.len(),
            path,
        ));
    }
    entries.sort_by(|left, right| left.0.cmp(&right.0).then_with(|| left.2.cmp(&right.2)));
    let mut total_bytes = entries
        .iter()
        .fold(0_u64, |total, entry| total.saturating_add(entry.1));
    let mut count = entries.len();
    for (_, size, path) in entries {
        if count <= PROJECT_ICON_CACHE_MAX_ENTRIES && total_bytes <= PROJECT_ICON_CACHE_MAX_BYTES {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            count = count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(size);
        }
    }
    Ok(())
}

fn unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PNG_DATA_URL: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=";

    fn temp_dir(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mossbridge-presentation-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create temp directory");
        path
    }

    #[test]
    #[ignore = "requires the live Modrinth API and CDN"]
    fn live_project_icons() {
        let dir = temp_dir("live");
        let client = launcher_core::http::client_with_timeout_and_redirects(
            PROJECT_ICON_REQUEST_TIMEOUT,
            Policy::none(),
        )
        .unwrap();
        for id in ["AANobbMI", "YL57xq9U"] {
            let data = resolve_project_icon(
                id,
                &dir,
                &IconEndpoints::official(),
                &client,
                unix_seconds(),
            )
            .unwrap()
            .unwrap();
            assert!(data.starts_with("data:image/"));
            assert_eq!(
                read_cached_project_icon(
                    &project_icon_cache_dir(&dir).unwrap(),
                    id,
                    unix_seconds()
                )
                .unwrap(),
                Some(data)
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn validates_project_ids_and_official_cdn_urls_strictly() {
        assert_eq!(validate_project_id(" AANobbMI ").unwrap(), "AANobbMI");
        for invalid in ["", "../project", "project/id", "https://example.com", "a.b"] {
            assert!(validate_project_id(invalid).is_err(), "accepted {invalid}");
        }

        let official = Url::parse(OFFICIAL_CDN_ORIGIN).unwrap();
        assert!(
            validate_cdn_icon_url(
                "https://cdn.modrinth.com/data/AANobbMI/295862f4_96.webp",
                "AANobbMI",
                &official
            )
            .is_ok()
        );
        for invalid in [
            "http://cdn.modrinth.com/data/AANobbMI/icon.png",
            "https://cdn.modrinth.com.evil.test/data/AANobbMI/icon.png",
            "https://user@cdn.modrinth.com/data/AANobbMI/icon.png",
            "https://cdn.modrinth.com/data/OTHER/icon.png",
            "https://cdn.modrinth.com/data/AANobbMI/../OTHER/icon.png",
            "https://cdn.modrinth.com/data/AANobbMI/icon.png?redirect=1",
        ] {
            assert!(
                validate_cdn_icon_url(invalid, "AANobbMI", &official).is_err(),
                "accepted {invalid}"
            );
        }
    }

    #[test]
    fn project_metadata_must_supply_a_matching_official_icon_url() {
        let official = Url::parse(OFFICIAL_CDN_ORIGIN).unwrap();
        let valid =
            br#"{"id":"AANobbMI","icon_url":"https://cdn.modrinth.com/data/AANobbMI/icon.webp"}"#;
        assert!(parse_project_icon_url(valid, &official).unwrap().is_some());
        let missing = br#"{"id":"AANobbMI","icon_url":null}"#;
        assert!(
            parse_project_icon_url(missing, &official)
                .unwrap()
                .is_none()
        );
        let untrusted = br#"{"id":"AANobbMI","icon_url":"https://evil.example/icon.png"}"#;
        assert!(parse_project_icon_url(untrusted, &official).is_err());
    }

    #[test]
    fn validates_icon_response_type_size_and_format() {
        let icon = extract_inline_icon(TEST_PNG_DATA_URL).expect("valid PNG fixture");
        let data_url = validate_icon_response(
            Some("image/png"),
            Some(icon.bytes.len() as u64),
            &icon.bytes,
        )
        .unwrap();
        assert_eq!(data_url, TEST_PNG_DATA_URL);
        assert!(validate_icon_response(Some("image/svg+xml"), None, &icon.bytes).is_err());
        assert!(validate_icon_response(Some("image/webp"), None, &icon.bytes).is_err());
        assert!(
            validate_icon_response(Some("image/png"), Some(MAX_ICON_BYTES + 1), &icon.bytes)
                .is_err()
        );
        assert!(
            validate_icon_response(
                Some("image/png"),
                None,
                &vec![0_u8; MAX_ICON_BYTES as usize + 1]
            )
            .is_err()
        );
    }

    #[test]
    fn project_icon_cache_roundtrips_expires_and_rejects_corruption() {
        let root = temp_dir("cache");
        let cache_dir = project_icon_cache_dir(&root).unwrap();
        write_cached_project_icon(&cache_dir, "AANobbMI", TEST_PNG_DATA_URL, 100).unwrap();
        assert_eq!(
            read_cached_project_icon(&cache_dir, "AANobbMI", 100 + 60).unwrap(),
            Some(TEST_PNG_DATA_URL.to_string())
        );
        assert!(
            read_cached_project_icon(
                &cache_dir,
                "AANobbMI",
                100 + PROJECT_ICON_CACHE_TTL_SECS + 1
            )
            .unwrap()
            .is_none()
        );

        write_cached_project_icon(&cache_dir, "AANobbMI", TEST_PNG_DATA_URL, 100).unwrap();
        fs::write(cache_file_path(&cache_dir, "AANobbMI"), b"{ corrupt").unwrap();
        assert!(
            read_cached_project_icon(&cache_dir, "AANobbMI", 100)
                .unwrap()
                .is_none()
        );
        let _ = fs::remove_dir_all(root);
    }
}
