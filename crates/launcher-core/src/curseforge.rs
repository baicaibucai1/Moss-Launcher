use crate::packs::PackPackage;
use anyhow::{Context, Result, bail};
use reqwest::StatusCode;
use reqwest::blocking::Client;
use reqwest::header::HeaderValue;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeSet, HashMap};
use std::thread;
use std::time::Duration;

const CURSEFORGE_API: &str = "https://api.curseforge.com/v1";
const API_KEY_HEADER: &str = "x-api-key";
const BATCH_SIZE: usize = 50;
const MOD_CLASS_ID: u32 = 6;
const MAX_METADATA_BYTES: u64 = 8 * 1024 * 1024;

#[derive(Clone, Debug)]
pub struct ResolvedCurseForgeFile {
    pub project_id: u64,
    pub file_id: u64,
    pub relative_path: String,
    pub download_url: String,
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
    resolve_packages_at(client, packages, api_key, CURSEFORGE_API, progress)
}

fn resolve_packages_at<F>(
    client: &Client,
    packages: &[PackPackage],
    api_key: &str,
    api_base: &str,
    mut progress: F,
) -> Result<Vec<ResolvedCurseForgeFile>>
where
    F: FnMut(usize, usize, u64, u64),
{
    let api_key = validate_api_key(api_key)?;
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
            &api_key,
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
            &api_key,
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
        match project.class_id {
            Some(MOD_CLASS_ID) => {}
            Some(class_id) => bail!(
                "CurseForge 项目 {} 的类型 classId={} 暂不支持；当前只导入 Mods",
                package.project_id,
                class_id
            ),
            None => bail!("CurseForge 项目 {} 缺少 classId", package.project_id),
        }

        let file_name = validate_file_name(&file.file_name)?;
        let relative_path = format!("mods/{file_name}");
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

        let download_url = file
            .download_url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .with_context(|| {
                format!(
                    "CurseForge 文件 {}/{} 未授权第三方下载（downloadUrl 为空）",
                    package.project_id, package.file_id
                )
            })?;
        let url = validate_download_url(download_url)?;
        let requires_api_key = url.host_str().is_some_and(|host| {
            host.eq_ignore_ascii_case("forgecdn.net") || host.ends_with(".forgecdn.net")
        });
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
            download_url: url.to_string(),
            requires_api_key,
            size: file.file_length,
            sha1,
        });
    }

    Ok(resolved)
}

fn post_json<T: DeserializeOwned, B: Serialize + ?Sized>(
    client: &Client,
    url: &str,
    api_key: &str,
    body: &B,
) -> Result<T> {
    let header = HeaderValue::from_str(api_key).context("CurseForge API key 包含非法字符")?;
    let mut last_status = None;
    for attempt in 1..=5 {
        let response = client
            .post(url)
            .header(API_KEY_HEADER, header.clone())
            .json(body)
            .timeout(Duration::from_secs(45))
            .send()
            .with_context(|| format!("请求 CurseForge {url} 失败"))?;
        let status = response.status();
        if status.is_success() {
            let bytes = response.bytes().context("读取 CurseForge 响应失败")?;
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
            "test-key",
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
