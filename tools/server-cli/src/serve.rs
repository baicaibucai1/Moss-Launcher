use crate::accounts::{AccountError, Accounts};
use crate::args::ServeOptions;
use anyhow::{Context, Result};
use mossbridge_protocol::v2::{DISCOVERY_PATH, ErrorResponse, ServerDescriptor};
use mossbridge_protocol::{
    AccountMode, EnrollAccountRequest, MAX_PACK_BYTES, MAX_PACK_CATALOG_ENTRIES, MAX_SKIN_BYTES,
    PACK_CATALOG_SCHEMA_VERSION, PackCatalog, PackCatalogEntry, RebindAccountRequest,
    RenameAccountRequest, ServerManifest, VerifySessionRequest, validate_pack_catalog,
    validate_skin_model,
};
use mossbridge_server_core::discovery;
use serde::Serialize;
use serde::de::DeserializeOwned;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

const MANIFEST_NAME: &str = "manifest.json";
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_JSON_BYTES: usize = 64 * 1024;
const MAX_SKIN_BODY_BYTES: usize = MAX_SKIN_BYTES as usize;
const MAX_TARGET_BYTES: usize = 4 * 1024;
const SERVER_VERSION: &str = "MossbridgeUpdate/0.2";
const PACK_CATALOG_PATH: &str = "/v1/packs";
const MAX_CONNECTIONS: usize = 64;
static ACTIVE_CONNECTIONS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone)]
struct ServeState {
    root: PathBuf,
    discovery: Option<Arc<ServerDescriptor>>,
    catalog: Arc<PackCatalog>,
    pack_paths: Arc<HashMap<String, PathBuf>>,
    pack_root: Option<PathBuf>,
    access_key: Option<Arc<str>>,
    accounts: Arc<Accounts>,
}

pub fn serve(options: &ServeOptions) -> Result<()> {
    let root = fs::canonicalize(&options.root).with_context(|| {
        format!(
            "publish directory does not exist: {}",
            options.root.display()
        )
    })?;
    let manifest_text = fs::read_to_string(root.join(MANIFEST_NAME))
        .with_context(|| format!("manifest not found in {}", root.display()))?;
    let manifest: ServerManifest =
        serde_json::from_str(&manifest_text).context("parse publish manifest")?;
    let descriptor = load_discovery(options.server_id.as_deref(), &manifest)?;
    let listener = TcpListener::bind((options.bind.as_str(), options.port))
        .with_context(|| format!("bind {}:{}", options.bind, options.port))?;
    let address = listener.local_addr().context("read server address")?;
    let state = load_state(
        root,
        options.packs_dir.as_deref(),
        options.access_key.clone(),
        manifest.server.clone(),
        &options.accounts_dir,
        options.account_mode,
        descriptor,
    )?;
    println!(
        "serving {} {} on http://{address}",
        manifest.name, manifest.pack_version
    );
    println!("revision: {}", manifest.revision);
    println!("root: {}", state.root.display());
    if let Some(descriptor) = &state.discovery {
        println!("discovery: {DISCOVERY_PATH} ({})", descriptor.server_id);
    }
    println!("packs: {}", state.catalog.packs.len());
    println!(
        "pack auth: {}",
        if state.access_key.is_some() {
            "bearer"
        } else {
            "disabled"
        }
    );
    println!(
        "accounts: {} ({} mode, {} registered)",
        state.accounts.dir().display(),
        account_mode_name(state.accounts.config().mode),
        state.accounts.account_count()
    );

    let stop = Arc::new(AtomicBool::new(false));
    serve_listener(listener, state, stop)
}

fn load_discovery(
    server_id: Option<&str>,
    manifest: &ServerManifest,
) -> Result<Option<ServerDescriptor>> {
    let Some(server_id) = server_id else {
        return Ok(None);
    };
    let address = manifest
        .server
        .as_deref()
        .context("--server-id requires a game server address in manifest.json")?;
    let descriptor = discovery::descriptor(server_id, &manifest.name, address)
        .context("invalid public server descriptor")?;
    Ok(Some(descriptor))
}

fn load_state(
    root: PathBuf,
    packs_dir: Option<&Path>,
    access_key: Option<String>,
    server: Option<String>,
    accounts_dir: &Path,
    account_mode: AccountMode,
    discovery: Option<ServerDescriptor>,
) -> Result<ServeState> {
    let root = fs::canonicalize(&root)
        .with_context(|| format!("resolve publish directory {}", root.display()))?;
    let packs_dir = packs_dir
        .map(|directory| {
            fs::canonicalize(directory)
                .with_context(|| format!("resolve pack directory {}", directory.display()))
        })
        .transpose()?;
    if let Some(directory) = &packs_dir
        && directory.starts_with(&root)
    {
        anyhow::bail!(
            "pack directory must be outside the publish directory to keep authenticated packs private"
        );
    }
    let (catalog, pack_paths) = build_pack_catalog(packs_dir.as_deref(), server)?;
    let accounts = Accounts::open(
        accounts_dir,
        Some(&root),
        account_mode,
        catalog.server.clone(),
        access_key.is_some(),
    )
    .context("initialize server accounts")?;
    Ok(ServeState {
        root,
        discovery: discovery.map(Arc::new),
        catalog: Arc::new(catalog),
        pack_paths: Arc::new(pack_paths),
        pack_root: packs_dir,
        access_key: access_key.map(Arc::from),
        accounts: Arc::new(accounts),
    })
}

fn serve_listener(listener: TcpListener, state: ServeState, stop: Arc<AtomicBool>) -> Result<()> {
    listener
        .set_nonblocking(true)
        .context("configure publish listener")?;
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if ACTIVE_CONNECTIONS.fetch_add(1, Ordering::AcqRel) >= MAX_CONNECTIONS {
                    ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::AcqRel);
                    drop(stream);
                    continue;
                }
                let state = state.clone();
                let spawned = thread::Builder::new()
                    .name("mossbridge-http".to_string())
                    .spawn(move || {
                        let _active = ConnectionGuard;
                        if let Err(error) = handle_connection(stream, &state) {
                            eprintln!("request error: {error:#}");
                        }
                    });
                if let Err(error) = spawned {
                    ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::AcqRel);
                    eprintln!("could not start request worker: {error}");
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(error) => return Err(error).context("accept publish request"),
        }
    }
    Ok(())
}

struct ConnectionGuard;

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: Option<String>,
    header: String,
    body: Vec<u8>,
}

impl HttpRequest {
    fn include_body(&self) -> bool {
        self.method != "HEAD"
    }

    fn is_read(&self) -> bool {
        matches!(self.method.as_str(), "GET" | "HEAD")
    }
}

fn handle_connection(mut stream: TcpStream, state: &ServeState) -> Result<()> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .context("set request timeout")?;
    stream
        .set_write_timeout(Some(Duration::from_secs(60)))
        .context("set response timeout")?;

    let Some(request) = read_request(&mut stream)? else {
        return Ok(());
    };
    handle_request(&mut stream, state, request)
}

fn read_request(stream: &mut TcpStream) -> Result<Option<HttpRequest>> {
    let mut buffer = Vec::new();
    let mut chunk = [0_u8; 4096];
    let header_end = loop {
        if let Some(position) = find_header_end(&buffer) {
            break position;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            send_error(stream, 431, "request headers too large", true)?;
            return Ok(None);
        }
        let read = stream.read(&mut chunk).context("read request")?;
        if read == 0 {
            if buffer.is_empty() {
                return Ok(None);
            }
            send_error(stream, 400, "invalid HTTP request", true)?;
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
    };
    if header_end > MAX_HEADER_BYTES {
        send_error(stream, 431, "request headers too large", true)?;
        return Ok(None);
    }

    let header = String::from_utf8_lossy(&buffer[..header_end]).into_owned();
    let Some(request_line) = header.lines().next() else {
        send_error(stream, 400, "missing request line", true)?;
        return Ok(None);
    };
    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        send_error(stream, 400, "missing request method", true)?;
        return Ok(None);
    };
    let Some(target) = parts.next() else {
        send_error(stream, 400, "missing request target", true)?;
        return Ok(None);
    };
    let Some(version) = parts.next() else {
        send_error(stream, 400, "missing HTTP version", true)?;
        return Ok(None);
    };
    if parts.next().is_some() || !version.starts_with("HTTP/1.") {
        send_error(stream, 400, "invalid HTTP request line", true)?;
        return Ok(None);
    }
    if !matches!(method, "GET" | "HEAD" | "POST" | "PATCH" | "PUT" | "DELETE") {
        send_error(stream, 405, "method not allowed", method != "HEAD")?;
        return Ok(None);
    }
    if !target.starts_with('/') || target.len() > MAX_TARGET_BYTES {
        send_error(stream, 400, "invalid request target", method != "HEAD")?;
        return Ok(None);
    }

    let mut declared_length = None;
    let mut transfer_encoding = false;
    for line in header.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        let name = name.trim();
        let value = value.trim();
        if name.eq_ignore_ascii_case("content-length") {
            let Ok(length) = value.parse::<u64>() else {
                send_error(stream, 400, "invalid Content-Length", method != "HEAD")?;
                return Ok(None);
            };
            if let Some(previous) = declared_length
                && previous != length
            {
                send_error(
                    stream,
                    400,
                    "conflicting Content-Length headers",
                    method != "HEAD",
                )?;
                return Ok(None);
            }
            declared_length = Some(length);
        } else if name.eq_ignore_ascii_case("transfer-encoding") && !value.is_empty() {
            transfer_encoding = true;
        }
    }
    if transfer_encoding {
        send_error(
            stream,
            400,
            "Transfer-Encoding is not supported",
            method != "HEAD",
        )?;
        return Ok(None);
    }

    let (raw_path, query) = match target.split_once('?') {
        Some((path, query)) => (path, Some(query.to_string())),
        None => (target, None),
    };
    let Some(path) = percent_decode(raw_path) else {
        send_error(stream, 400, "invalid request path", method != "HEAD")?;
        return Ok(None);
    };

    let body_limit = if method == "PUT" && path == "/v1/accounts/me/skin" {
        MAX_SKIN_BODY_BYTES
    } else {
        MAX_JSON_BYTES
    };
    let length = declared_length.unwrap_or(0);
    if matches!(method, "POST" | "PATCH" | "PUT") && declared_length.is_none() {
        send_error(stream, 411, "Content-Length is required", true)?;
        return Ok(None);
    }
    if matches!(method, "GET" | "HEAD") && length != 0 {
        send_error(stream, 400, "request body not allowed", method != "HEAD")?;
        return Ok(None);
    }
    if length > body_limit as u64 {
        send_error(stream, 413, "request body too large", method != "HEAD")?;
        return Ok(None);
    }
    let length = usize::try_from(length).context("request body size overflow")?;

    let body_prefix = &buffer[header_end + 4..];
    if body_prefix.len() > length {
        send_error(
            stream,
            400,
            "request body exceeds Content-Length",
            method != "HEAD",
        )?;
        return Ok(None);
    }
    let mut body = body_prefix.to_vec();
    while body.len() < length {
        let read = stream.read(&mut chunk).context("read request body")?;
        if read == 0 {
            send_error(stream, 400, "incomplete request body", true)?;
            return Ok(None);
        }
        body.extend_from_slice(&chunk[..read]);
        if body.len() > length {
            send_error(
                stream,
                400,
                "request body exceeds Content-Length",
                method != "HEAD",
            )?;
            return Ok(None);
        }
    }

    Ok(Some(HttpRequest {
        method: method.to_string(),
        path,
        query,
        header,
        body,
    }))
}

fn find_header_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

fn handle_request(stream: &mut TcpStream, state: &ServeState, request: HttpRequest) -> Result<()> {
    let include_body = request.include_body();
    let peer = stream
        .peer_addr()
        .map(|address| address.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let method = request.method.as_str();
    let path = request.path.as_str();

    if path == DISCOVERY_PATH {
        let Some(descriptor) = state.discovery.as_deref() else {
            return send_json(
                stream,
                404,
                &ErrorResponse::new("not_found", "not found"),
                "no-store",
                include_body,
            );
        };
        if !request.is_read() {
            let body = serde_json::to_vec(&ErrorResponse::new(
                "method_not_allowed",
                "method not allowed",
            ))?;
            return send_response_extra(
                stream,
                405,
                reason(405),
                "application/json; charset=utf-8",
                &body,
                "no-store",
                &[("Allow".into(), "GET, HEAD".into())],
                include_body,
            );
        }
        return send_json(stream, 200, descriptor, "no-store", include_body);
    }

    if path == mossbridge_protocol::HOME_PATH {
        if !request.is_read() {
            return send_method_not_allowed(stream, include_body);
        }
        return send_home(stream, &state.root, include_body);
    }

    if path == "/healthz" {
        if !request.is_read() {
            return send_method_not_allowed(stream, include_body);
        }
        return send_response(
            stream,
            200,
            "OK",
            "application/json; charset=utf-8",
            b"{\"ok\":true}\n",
            "no-store",
            include_body,
        );
    }

    if path == "/v1/accounts/config" {
        if !request.is_read() {
            return send_method_not_allowed(stream, include_body);
        }
        return send_json(
            stream,
            200,
            &state.accounts.config(),
            "no-store",
            include_body,
        );
    }

    if path == "/v1/accounts/enroll" {
        if method != "POST" {
            return send_method_not_allowed(stream, include_body);
        }
        let invite = if is_authorized(&request.header, state.access_key.as_deref()) {
            None
        } else if let Some(token) =
            bearer_token(&request.header).filter(|t| t.starts_with("mbi_") && t.len() == 68)
        {
            Some(token)
        } else {
            return send_unauthorized(stream, include_body);
        };
        let Some(enroll) = parse_json::<EnrollAccountRequest>(&request.body) else {
            return send_error(stream, 400, "invalid JSON body", include_body);
        };
        return match state.accounts.enroll_with_invite(&enroll, invite) {
            Ok(response) => send_json(stream, 200, &response, "no-store", include_body),
            Err(error) => send_account_error(stream, error, include_body),
        };
    }

    if path == "/v1/accounts/rebind" {
        if method != "POST" {
            return send_method_not_allowed(stream, include_body);
        }
        let Some(rebind) = parse_json::<RebindAccountRequest>(&request.body) else {
            return send_error(stream, 400, "invalid JSON body", include_body);
        };
        return match state.accounts.rebind(peer, &rebind) {
            Ok(response) => send_json(stream, 200, &response, "no-store", include_body),
            Err(error) => send_account_error(stream, error, include_body),
        };
    }

    if path == "/v1/accounts/me" {
        if !request.is_read() && method != "PATCH" {
            return send_method_not_allowed(stream, include_body);
        }
        let Some(token) = bearer_token(&request.header) else {
            return send_unauthorized(stream, include_body);
        };
        if method == "PATCH" {
            let Some(rename) = parse_json::<RenameAccountRequest>(&request.body) else {
                return send_error(stream, 400, "invalid JSON body", include_body);
            };
            return match state.accounts.rename(token, &rename.player_name) {
                Ok(identity) => send_json(stream, 200, &identity, "no-store", include_body),
                Err(error) => send_account_error(stream, error, include_body),
            };
        }
        return match state.accounts.me(token) {
            Ok(identity) => send_json(stream, 200, &identity, "no-store", include_body),
            Err(error) => send_account_error(stream, error, include_body),
        };
    }

    if path == "/v1/accounts/me/skin" {
        if method != "PUT" && method != "DELETE" {
            return send_method_not_allowed(stream, include_body);
        }
        let Some(token) = bearer_token(&request.header) else {
            return send_unauthorized(stream, include_body);
        };
        if method == "PUT" {
            let model = query_param(request.query.as_deref(), "model").unwrap_or_default();
            let model = match validate_skin_model(&model) {
                Ok(model) => model,
                Err(error) => return send_error(stream, 400, &error.to_string(), include_body),
            };
            return match state.accounts.update_skin(token, &request.body, model) {
                Ok(identity) => send_json(stream, 200, &identity, "no-store", include_body),
                Err(error) => send_account_error(stream, error, include_body),
            };
        }
        return match state.accounts.delete_skin(token) {
            Ok(identity) => send_json(stream, 200, &identity, "no-store", include_body),
            Err(error) => send_account_error(stream, error, include_body),
        };
    }

    if path == "/v1/session/verify" {
        if method != "POST" {
            return send_method_not_allowed(stream, include_body);
        }
        let Some(verify) = parse_json::<VerifySessionRequest>(&request.body) else {
            return send_error(stream, 400, "invalid JSON body", include_body);
        };
        return send_json(
            stream,
            200,
            &state.accounts.verify(&verify),
            "no-store",
            include_body,
        );
    }

    if let Some(name) = path.strip_prefix("/v1/profiles/") {
        if !request.is_read() {
            return send_method_not_allowed(stream, include_body);
        }
        if name.is_empty() || name.contains('/') {
            return send_error(stream, 404, "not found", include_body);
        }
        return match state.accounts.profile(name) {
            Some(identity) => send_json(stream, 200, &identity, "no-store", include_body),
            None => send_error(stream, 404, "not found", include_body),
        };
    }

    if let Some(file_name) = path.strip_prefix("/v1/skins/") {
        if !request.is_read() {
            return send_method_not_allowed(stream, include_body);
        }
        let Some(hash) = file_name.strip_suffix(".png") else {
            return send_error(stream, 404, "not found", include_body);
        };
        let Some(skin_path) = state.accounts.skin_path(hash) else {
            return send_error(stream, 404, "not found", include_body);
        };
        return send_file(
            stream,
            &skin_path,
            "image/png",
            "public, max-age=31536000, immutable",
            include_body,
        );
    }

    if path == PACK_CATALOG_PATH {
        if !request.is_read() {
            return send_method_not_allowed(stream, include_body);
        }
        if !is_authorized(&request.header, state.access_key.as_deref()) {
            return send_unauthorized(stream, include_body);
        }
        return send_json(stream, 200, &*state.catalog, "no-store", include_body);
    }

    if let Some(pack_id) = path
        .strip_prefix("/v1/packs/")
        .and_then(|rest| rest.strip_suffix("/download"))
    {
        if !request.is_read() {
            return send_method_not_allowed(stream, include_body);
        }
        if !is_authorized(&request.header, state.access_key.as_deref()) {
            return send_unauthorized(stream, include_body);
        }
        if !is_pack_id(pack_id) {
            return send_error(stream, 404, "not found", include_body);
        }
        let Some(pack_path) = state.pack_paths.get(pack_id) else {
            return send_error(stream, 404, "not found", include_body);
        };
        let Some(pack_path) = resolve_pack_file(state, pack_path) else {
            return send_error(stream, 404, "not found", include_body);
        };
        return send_file(
            stream,
            &pack_path,
            "application/zip",
            "no-store",
            include_body,
        );
    }

    if !request.is_read() {
        return send_method_not_allowed(stream, include_body);
    }
    let Some(relative) = path.strip_prefix('/') else {
        return send_error(stream, 400, "invalid request path", include_body);
    };
    if relative.is_empty() || is_unsafe_relative(relative) {
        return send_error(stream, 404, "not found", include_body);
    }
    if !is_public_file(relative) {
        return send_error(stream, 404, "not found", include_body);
    }
    let Some(file_path) = resolve_file(&state.root, relative) else {
        return send_error(stream, 404, "not found", include_body);
    };

    let cache_control = if relative == MANIFEST_NAME {
        "no-cache"
    } else if relative.starts_with("files/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-store"
    };
    send_file(
        stream,
        &file_path,
        content_type(&file_path),
        cache_control,
        include_body,
    )
}

fn send_account_error(
    stream: &mut TcpStream,
    error: AccountError,
    include_body: bool,
) -> Result<()> {
    match error {
        AccountError::BadRequest(message) => send_error(stream, 400, &message, include_body),
        AccountError::Unauthorized => send_unauthorized(stream, include_body),
        AccountError::Conflict(message) => send_error(stream, 409, &message, include_body),
        AccountError::PayloadTooLarge => {
            send_error(stream, 413, "request body too large", include_body)
        }
        AccountError::RateLimited {
            retry_after_seconds,
        } => send_response_extra(
            stream,
            429,
            "Too Many Requests",
            "application/json; charset=utf-8",
            b"{\"error\":\"too many rebind attempts\"}\n",
            "no-store",
            &[("Retry-After".to_string(), retry_after_seconds.to_string())],
            include_body,
        ),
        AccountError::Internal(error) => {
            eprintln!("account store error: {error:#}");
            send_error(stream, 500, "internal server error", include_body)
        }
    }
}

fn parse_json<T: DeserializeOwned>(body: &[u8]) -> Option<T> {
    serde_json::from_slice(body).ok()
}

fn query_param(query: Option<&str>, name: &str) -> Option<String> {
    for pair in query?.split('&') {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let Some(key) = percent_decode(key) else {
            continue;
        };
        if key == name {
            return percent_decode(value).or_else(|| Some(value.to_string()));
        }
    }
    None
}

fn send_method_not_allowed(stream: &mut TcpStream, include_body: bool) -> Result<()> {
    send_error(stream, 405, "method not allowed", include_body)
}

fn build_pack_catalog(
    packs_dir: Option<&Path>,
    server: Option<String>,
) -> Result<(PackCatalog, HashMap<String, PathBuf>)> {
    let mut packs = Vec::new();
    let mut paths = HashMap::new();
    let mut file_names = std::collections::HashSet::new();

    if let Some(directory) = packs_dir {
        let mut entries = fs::read_dir(directory)
            .with_context(|| format!("read pack directory {}", directory.display()))?
            .collect::<std::io::Result<Vec<_>>>()
            .with_context(|| format!("read pack directory {}", directory.display()))?;
        entries.sort_by_key(|entry| entry.file_name());

        for entry in entries {
            let file_type = entry
                .file_type()
                .with_context(|| format!("inspect pack {}", entry.path().display()))?;
            if file_type.is_symlink() {
                eprintln!(
                    "skipping symbolic link in pack directory: {}",
                    entry.path().display()
                );
                continue;
            }
            if !file_type.is_file() {
                continue;
            }

            let path = entry.path();
            let is_pack = path
                .extension()
                .and_then(|extension| extension.to_str())
                .is_some_and(|extension| extension.eq_ignore_ascii_case("mrpack"));
            if !is_pack {
                continue;
            }
            if packs.len() >= MAX_PACK_CATALOG_ENTRIES {
                eprintln!(
                    "skipping remaining packs: catalog limit is {MAX_PACK_CATALOG_ENTRIES} entries"
                );
                break;
            }

            let file_name = path
                .file_name()
                .and_then(|value| value.to_str())
                .with_context(|| format!("pack file name is not valid UTF-8: {}", path.display()))?
                .to_string();
            mossbridge_protocol::validate_relative_path(&file_name, "pack fileName", false)?;

            let name = path
                .file_stem()
                .and_then(|value| value.to_str())
                .unwrap_or(&file_name)
                .to_string();
            let metadata = entry
                .metadata()
                .with_context(|| format!("inspect pack {}", path.display()))?;
            if metadata.len() == 0 || metadata.len() > MAX_PACK_BYTES {
                eprintln!(
                    "skipping invalid pack size {} for {}",
                    metadata.len(),
                    path.display()
                );
                continue;
            }
            if name.trim().is_empty() || name.len() > 200 {
                eprintln!(
                    "skipping pack with an invalid display name: {}",
                    path.display()
                );
                continue;
            }
            if !file_names.insert(file_name.to_ascii_lowercase()) {
                eprintln!(
                    "skipping pack with a duplicate case-insensitive file name: {}",
                    path.display()
                );
                continue;
            }
            let sha256 = sha256_file(&path)?;
            let id = hex::encode(Sha256::digest(file_name.as_bytes()));
            let id = id[..16].to_string();

            if paths.insert(id.clone(), path.clone()).is_some() {
                anyhow::bail!("duplicate pack id generated for {file_name}");
            }
            packs.push(PackCatalogEntry {
                download_url: format!("/v1/packs/{id}/download"),
                id,
                name,
                file_name,
                size: metadata.len(),
                sha256,
            });
        }
    }

    packs.sort_by(|left, right| left.file_name.cmp(&right.file_name));
    let catalog = PackCatalog {
        schema_version: PACK_CATALOG_SCHEMA_VERSION,
        server,
        packs,
    };
    validate_pack_catalog(&catalog, "http://127.0.0.1/v1/packs")
        .context("generated pack catalog is invalid")?;
    Ok((catalog, paths))
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hex::encode(hasher.finalize()))
}

fn is_authorized(header: &str, expected: Option<&str>) -> bool {
    let Some(expected) = expected else {
        return true;
    };
    let Some(token) = bearer_token(header) else {
        return false;
    };
    constant_time_eq(token.as_bytes(), expected.as_bytes())
}

fn bearer_token(header: &str) -> Option<&str> {
    for line in header.lines().skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("authorization") {
            continue;
        }
        let mut parts = value.trim().splitn(2, char::is_whitespace);
        let scheme = parts.next()?;
        let token = parts.next()?.trim();
        if scheme.eq_ignore_ascii_case("bearer") && !token.is_empty() {
            return Some(token);
        }
    }
    None
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut difference = 0_u8;
    for (left, right) in left.iter().zip(right) {
        difference |= left ^ right;
    }
    difference == 0
}

fn is_pack_id(value: &str) -> bool {
    (16..=64).contains(&value.len()) && value.bytes().all(|byte| byte.is_ascii_hexdigit())
}

fn send_unauthorized(stream: &mut TcpStream, include_body: bool) -> Result<()> {
    send_response_extra(
        stream,
        401,
        "Unauthorized",
        "application/json; charset=utf-8",
        b"{\"error\":\"unauthorized\"}\n",
        "no-store",
        &[("WWW-Authenticate".to_string(), "Bearer".to_string())],
        include_body,
    )
}

fn resolve_file(root: &Path, relative: &str) -> Option<PathBuf> {
    let candidate = root.join(Path::new(relative));
    let canonical = fs::canonicalize(candidate).ok()?;
    if !canonical.starts_with(root) {
        return None;
    }
    canonical.is_file().then_some(canonical)
}

fn is_public_file(relative: &str) -> bool {
    relative == MANIFEST_NAME
        || relative == ".well-known/mossbridge.json"
        || relative.starts_with("files/")
}

fn resolve_pack_file(state: &ServeState, configured: &Path) -> Option<PathBuf> {
    let root = state.pack_root.as_deref()?;
    let metadata = fs::symlink_metadata(configured).ok()?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return None;
    }
    let canonical = fs::canonicalize(configured).ok()?;
    (canonical.starts_with(root) && canonical.is_file()).then_some(canonical)
}

fn is_unsafe_relative(relative: &str) -> bool {
    relative.split('/').any(|segment| {
        segment.is_empty()
            || matches!(segment, "." | "..")
            || segment.contains('\\')
            || segment.chars().any(char::is_control)
    })
}

fn send_file(
    stream: &mut TcpStream,
    path: &Path,
    content_type: &str,
    cache_control: &str,
    include_body: bool,
) -> Result<()> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let length = file
        .metadata()
        .with_context(|| format!("inspect {}", path.display()))?
        .len();
    write_headers(stream, 200, "OK", content_type, length, cache_control, &[])?;
    if include_body {
        std::io::copy(&mut file, stream).context("stream response body")?;
    }
    Ok(())
}

fn send_json<T: Serialize>(
    stream: &mut TcpStream,
    status: u16,
    value: &T,
    cache_control: &str,
    include_body: bool,
) -> Result<()> {
    let body = match serde_json::to_vec(value) {
        Ok(body) => body,
        Err(error) => {
            eprintln!("serialize response: {error:#}");
            return send_error(stream, 500, "internal server error", include_body);
        }
    };
    send_response(
        stream,
        status,
        reason(status),
        "application/json; charset=utf-8",
        &body,
        cache_control,
        include_body,
    )
}

fn send_home(stream: &mut TcpStream, root: &Path, include_body: bool) -> Result<()> {
    let path = root.join("home.html");
    if !path.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
        return send_error(stream, 404, "not found", include_body);
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(mossbridge_protocol::MAX_HOME_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > mossbridge_protocol::MAX_HOME_BYTES {
        return send_error(stream, 413, "homepage too large", include_body);
    }
    if !std::str::from_utf8(&bytes).is_ok_and(|text| !text.trim().is_empty()) {
        return send_error(stream, 415, "expected UTF-8 HTML", include_body);
    }
    send_response_extra(
        stream,
        200,
        "OK",
        "text/html; charset=utf-8",
        &bytes,
        "no-store",
        &[(
            "Content-Security-Policy".into(),
            "sandbox; default-src 'none'; style-src 'unsafe-inline'; img-src data:; base-uri 'none'; form-action 'none'".into(),
        )],
        include_body,
    )
}

fn send_error(
    stream: &mut TcpStream,
    status: u16,
    message: &str,
    include_body: bool,
) -> Result<()> {
    let mut body = serde_json::to_vec(&serde_json::json!({ "error": message }))
        .context("serialize error response")?;
    body.push(b'\n');
    send_response(
        stream,
        status,
        reason(status),
        "application/json; charset=utf-8",
        &body,
        "no-store",
        include_body,
    )
}

fn send_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    cache_control: &str,
    include_body: bool,
) -> Result<()> {
    send_response_extra(
        stream,
        status,
        reason,
        content_type,
        body,
        cache_control,
        &[],
        include_body,
    )
}

#[allow(clippy::too_many_arguments)]
fn send_response_extra(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    cache_control: &str,
    extra_headers: &[(String, String)],
    include_body: bool,
) -> Result<()> {
    write_headers(
        stream,
        status,
        reason,
        content_type,
        body.len() as u64,
        cache_control,
        extra_headers,
    )?;
    if include_body {
        stream.write_all(body).context("write response body")?;
    }
    Ok(())
}

fn write_headers(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    length: u64,
    cache_control: &str,
    extra_headers: &[(String, String)],
) -> Result<()> {
    let mut response = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Server: {SERVER_VERSION}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {length}\r\n\
         Cache-Control: {cache_control}\r\n\
         X-Content-Type-Options: nosniff\r\n"
    );
    for (name, value) in extra_headers {
        response.push_str(name);
        response.push_str(": ");
        response.push_str(value);
        response.push_str("\r\n");
    }
    response.push_str("Connection: close\r\n\r\n");
    stream
        .write_all(response.as_bytes())
        .context("write response headers")
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        411 => "Length Required",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        _ => "Error",
    }
}

fn content_type(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
        .as_deref()
    {
        Some("json") => "application/json; charset=utf-8",
        Some("jar") => "application/java-archive",
        Some("zip") => "application/zip",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("toml" | "txt" | "cfg" | "conf" | "properties") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn account_mode_name(mode: AccountMode) -> &'static str {
    match mode {
        AccountMode::Offline => "offline",
        AccountMode::Managed => "managed",
        AccountMode::Mixed => "mixed",
    }
}

fn percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return None;
            }
            let high = hex_digit(bytes[index + 1])?;
            let low = hex_digit(bytes[index + 2])?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).ok()
}

fn hex_digit(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::{ServeState, load_discovery, load_state, percent_decode, serve_listener};
    use mossbridge_protocol::v2::{DISCOVERY_PATH, ErrorResponse, parse_descriptor};
    use mossbridge_protocol::{AccountMode, AccountServerConfig, EnrollAccountResponse};
    use serde_json::json;
    use std::fs;
    use std::io::{Read, Write};
    use std::net::{SocketAddr, TcpListener, TcpStream};
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread;
    use std::time::Duration;

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mossbridge-server-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_manifest(root: &Path) {
        fs::create_dir_all(root).unwrap();
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&json!({
                "schemaVersion": 1,
                "name": "Test",
                "packVersion": "1.0.0",
                "revision": "b".repeat(64),
                "server": "play.example.com:25565",
                "files": []
            }))
            .unwrap(),
        )
        .unwrap();
    }

    fn start_server(
        state: ServeState,
    ) -> (
        SocketAddr,
        Arc<AtomicBool>,
        thread::JoinHandle<anyhow::Result<()>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || serve_listener(listener, state, server_stop));
        (address, stop, handle)
    }

    fn stop_server(stop: Arc<AtomicBool>, handle: thread::JoinHandle<anyhow::Result<()>>) {
        stop.store(true, Ordering::Relaxed);
        handle.join().unwrap().unwrap();
    }

    #[test]
    fn decodes_percent_encoded_paths() {
        assert_eq!(
            percent_decode("/mods/%E7%A4%BA%E4%BE%8B.jar").as_deref(),
            Some("/mods/示例.jar")
        );
        assert!(percent_decode("/mods/%ZZ.jar").is_none());
    }

    #[test]
    fn discovery_requires_explicit_valid_identity_and_game_address() {
        let id = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
        let mut manifest: super::ServerManifest = serde_json::from_value(json!({
            "schemaVersion": 1,
            "name": "Test",
            "packVersion": "1.0.0",
            "revision": "b".repeat(64),
            "files": []
        }))
        .unwrap();
        assert!(load_discovery(None, &manifest).unwrap().is_none());
        assert!(load_discovery(Some(id), &manifest).is_err());
        manifest.server = Some("play.example.com:25565".into());
        assert!(load_discovery(Some("play.example.com"), &manifest).is_err());
        manifest.server = Some("https://not-a-game-address".into());
        assert!(load_discovery(Some(id), &manifest).is_err());
    }

    #[test]
    fn serves_only_public_discovery_metadata_even_with_managed_v1_accounts() {
        let temporary = TemporaryDirectory::new("discovery");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let manifest: super::ServerManifest =
            serde_json::from_slice(&fs::read(root.join("manifest.json")).unwrap()).unwrap();
        let id = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
        let descriptor = load_discovery(Some(id), &manifest).unwrap();
        let state = load_state(
            root,
            None,
            Some("private-v1-access-key".into()),
            manifest.server,
            &temporary.path().join("state"),
            AccountMode::Managed,
            descriptor,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);
        let public = request(address, DISCOVERY_PATH);
        assert_eq!(public.status, 200);
        assert_eq!(public.header("cache-control"), Some("no-store"));
        assert_eq!(
            public.header("content-type"),
            Some("application/json; charset=utf-8")
        );
        let parsed = parse_descriptor(&public.body).unwrap();
        assert_eq!(parsed.server_id, id);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&public.body).unwrap(),
            json!({
                "protocolVersion": 2,
                "serverId": id,
                "name": "Test",
                "gameAddress": "play.example.com:25565",
                "capabilities": []
            })
        );
        let head = request_empty(address, "HEAD", DISCOVERY_PATH, "");
        assert_eq!(head.status, 200);
        assert!(head.body.is_empty());
        assert_eq!(
            head.header("content-length"),
            Some(public.body.len().to_string().as_str())
        );
        assert_eq!(head.header("cache-control"), Some("no-store"));
        for method in ["POST", "PATCH", "PUT", "DELETE"] {
            let response = request_empty(address, method, DISCOVERY_PATH, "");
            assert_eq!(response.status, 405);
            assert_eq!(response.header("allow"), Some("GET, HEAD"));
            let error: ErrorResponse = serde_json::from_slice(&response.body).unwrap();
            assert_eq!(error.error.code, "method_not_allowed");
        }
        assert_eq!(request(address, "/v1/packs").status, 401);
        assert_eq!(request(address, "/v1/accounts/config").status, 200);
        stop_server(stop, handle);
    }

    #[test]
    fn serves_manifest_and_content_with_cache_headers() {
        let temporary = TemporaryDirectory::new("http");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let digest = "a".repeat(64);
        let content = b"example";
        let content_path = root.join("files").join(&digest).join("mods/example.jar");
        fs::create_dir_all(content_path.parent().unwrap()).unwrap();
        fs::write(&content_path, content).unwrap();
        let manifest = json!({
            "schemaVersion": 1,
            "name": "Test",
            "packVersion": "1.0.0",
            "revision": "b".repeat(64),
            "server": "play.example.com:25565",
            "fileCount": 1,
            "totalBytes": content.len(),
            "files": [{
                "path": "mods/example.jar",
                "sha256": digest,
                "size": content.len(),
                "url": format!("files/{digest}/mods/example.jar"),
                "side": "client"
            }]
        });
        fs::write(
            root.join("manifest.json"),
            serde_json::to_vec(&manifest).unwrap(),
        )
        .unwrap();

        let state = load_state(
            root.to_path_buf(),
            None,
            None,
            None,
            &temporary.path().join("state"),
            AccountMode::Offline,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);

        let health = request(address, "/healthz");
        assert_eq!(health.status, 200);

        let unavailable = request(address, DISCOVERY_PATH);
        assert_eq!(unavailable.status, 404);
        let error: ErrorResponse = serde_json::from_slice(&unavailable.body).unwrap();
        assert_eq!(error.error.code, "not_found");
        let head = request_empty(address, "HEAD", DISCOVERY_PATH, "");
        assert_eq!(head.status, 404);
        assert!(head.body.is_empty());
        assert_eq!(
            head.header("content-length"),
            unavailable.header("content-length")
        );

        let manifest = request(address, "/manifest.json");
        assert_eq!(manifest.status, 200);
        assert_eq!(manifest.header("cache-control"), Some("no-cache"));

        let content_response = request(address, &format!("/files/{digest}/mods/example.jar"));
        assert_eq!(content_response.status, 200);
        assert_eq!(content_response.body, content);
        assert!(
            content_response
                .header("cache-control")
                .unwrap()
                .contains("immutable")
        );

        let missing = request(address, "/missing");
        assert_eq!(missing.status, 404);
        assert_eq!(missing.header("cache-control"), Some("no-store"));

        let root_response = request(address, "/");
        assert_eq!(root_response.status, 404);

        stop_server(stop, handle);
    }

    #[test]
    fn serves_authenticated_pack_catalog_and_downloads() {
        let temporary = TemporaryDirectory::new("packs");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let packs = temporary.path().join("packs");
        fs::create_dir_all(&packs).unwrap();
        fs::write(packs.join("Rhyme.mrpack"), b"pack contents").unwrap();
        fs::write(packs.join("ignore.zip"), b"not a pack").unwrap();
        let anonymous_static_pack = root.join("packs/Rhyme.mrpack");
        fs::create_dir_all(anonymous_static_pack.parent().unwrap()).unwrap();
        fs::write(&anonymous_static_pack, b"must not be public").unwrap();

        let state = load_state(
            root.to_path_buf(),
            Some(&packs),
            Some("0123456789abcdef".to_string()),
            Some("play.example.com:25565".to_string()),
            &temporary.path().join("state"),
            AccountMode::Offline,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);

        let unauthorized = request(address, "/v1/packs");
        assert_eq!(unauthorized.status, 401);
        assert_eq!(unauthorized.header("www-authenticate"), Some("Bearer"));
        let static_bypass = request(address, "/packs/Rhyme.mrpack");
        assert_eq!(static_bypass.status, 404);

        let wrong_key = request_with_auth(address, "/v1/packs", "wrong-key-123456");
        assert_eq!(wrong_key.status, 401);

        let catalog_response = request_with_auth(address, "/v1/packs", "0123456789abcdef");
        assert_eq!(catalog_response.status, 200);
        let catalog: mossbridge_protocol::PackCatalog =
            serde_json::from_slice(&catalog_response.body).unwrap();
        assert_eq!(catalog.server.as_deref(), Some("play.example.com:25565"));
        assert_eq!(catalog.packs.len(), 1);
        let pack = &catalog.packs[0];
        assert_eq!(pack.name, "Rhyme");
        assert_eq!(pack.file_name, "Rhyme.mrpack");
        assert_eq!(pack.size, b"pack contents".len() as u64);
        assert_eq!(pack.sha256.len(), 64);

        let download_path = pack.download_url.clone();
        let download = request_with_auth(address, &download_path, "0123456789abcdef");
        assert_eq!(download.status, 200);
        assert_eq!(download.body, b"pack contents");
        assert_eq!(download.header("content-type"), Some("application/zip"));
        assert_eq!(download.header("cache-control"), Some("no-store"));

        let missing = request_with_auth(
            address,
            "/v1/packs/ffffffffffffffff/download",
            "0123456789abcdef",
        );
        assert_eq!(missing.status, 404);
        let unsafe_path =
            request_with_auth(address, "/v1/packs/%2e%2e/download", "0123456789abcdef");
        assert_eq!(unsafe_path.status, 404);

        let head =
            request_with_auth_and_method(address, "HEAD", &download_path, "0123456789abcdef");
        assert_eq!(head.status, 200);
        assert!(head.body.is_empty());

        stop_server(stop, handle);
    }

    #[test]
    fn homepage_is_optional_bounded_and_reloadable() {
        let temporary = TemporaryDirectory::new("home");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let state = load_state(
            root.clone(),
            None,
            None,
            None,
            &temporary.path().join("state"),
            AccountMode::Offline,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);
        let home = root.join("home.html");
        let fetch = || request(address, "/v1/home");
        assert_eq!(fetch().status, 404);
        fs::write(&home, "<h1>松林</h1>").unwrap();
        assert_eq!(fetch().body, "<h1>松林</h1>".as_bytes());
        fs::write(&home, [255]).unwrap();
        assert_eq!(fetch().status, 415);
        fs::write(&home, vec![0; mossbridge_protocol::MAX_HOME_BYTES + 1]).unwrap();
        assert_eq!(fetch().status, 413);
        stop_server(stop, handle);
    }

    #[test]
    fn serves_an_empty_pack_catalog_when_directory_is_not_configured() {
        let temporary = TemporaryDirectory::new("empty-packs");
        let root = temporary.path().join("public");
        write_manifest(&root);

        let state = load_state(
            root.to_path_buf(),
            None,
            None,
            None,
            &temporary.path().join("state"),
            AccountMode::Offline,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);

        let response = request(address, "/v1/packs");
        assert_eq!(response.status, 200);
        let catalog: mossbridge_protocol::PackCatalog =
            serde_json::from_slice(&response.body).unwrap();
        assert!(catalog.packs.is_empty());

        stop_server(stop, handle);
    }

    #[test]
    fn rejects_a_pack_directory_inside_the_publish_root() {
        let temporary = TemporaryDirectory::new("packs-inside-root");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let packs = root.join("packs");
        fs::create_dir_all(&packs).unwrap();
        fs::write(packs.join("Rhyme.mrpack"), b"pack contents").unwrap();

        let error = load_state(
            root.to_path_buf(),
            Some(&packs),
            Some("0123456789abcdef".to_string()),
            None,
            &temporary.path().join("state"),
            AccountMode::Offline,
            None,
        )
        .err()
        .expect("reject authenticated packs inside the public root");

        assert!(format!("{error:#}").contains("outside the publish directory"));
    }

    #[test]
    fn rejects_an_accounts_directory_inside_the_publish_root() {
        let temporary = TemporaryDirectory::new("accounts-inside-root");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let accounts = root.join("accounts");

        let error = load_state(
            root.to_path_buf(),
            None,
            None,
            None,
            &accounts,
            AccountMode::Offline,
            None,
        )
        .err()
        .expect("reject accounts inside the public root");

        assert!(format!("{error:#}").contains("outside the publish directory"));
    }

    #[test]
    fn serves_account_api_and_rotates_rebind_tokens() {
        let temporary = TemporaryDirectory::new("accounts-api");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let state = load_state(
            root.to_path_buf(),
            None,
            Some("0123456789abcdef".to_string()),
            Some("play.example.com:25565".to_string()),
            &temporary.path().join("state"),
            AccountMode::Mixed,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);

        let config = request(address, "/v1/accounts/config");
        assert_eq!(config.status, 200);
        let config: AccountServerConfig = serde_json::from_slice(&config.body).unwrap();
        assert_eq!(config.mode, AccountMode::Mixed);
        assert!(config.enrollment_requires_key);
        assert_eq!(config.server.as_deref(), Some("play.example.com:25565"));

        let me_without_token = request(address, "/v1/accounts/me");
        assert_eq!(me_without_token.status, 401);
        let enroll_without_key = request_json(
            address,
            "POST",
            "/v1/accounts/enroll",
            "",
            &json!({"playerName": "Alice", "deviceName": "Laptop"}).to_string(),
        );
        assert_eq!(enroll_without_key.status, 401);

        let enrolled = request_json(
            address,
            "POST",
            "/v1/accounts/enroll",
            "0123456789abcdef",
            &json!({"playerName": "Alice", "deviceName": "Laptop"}).to_string(),
        );
        assert_eq!(enrolled.status, 200);
        let enrolled: EnrollAccountResponse = serde_json::from_slice(&enrolled.body).unwrap();
        assert_eq!(enrolled.account.player_name, "Alice");
        assert_eq!(enrolled.account.account_id, enrolled.account.player_uuid);
        assert_eq!(enrolled.recovery_code.len(), 6);
        assert_eq!(enrolled.device_token.len(), 64);

        let duplicate = request_json(
            address,
            "POST",
            "/v1/accounts/enroll",
            "0123456789abcdef",
            &json!({"playerName": "ALICE", "deviceName": "Other"}).to_string(),
        );
        assert_eq!(duplicate.status, 409);

        let me = request_with_auth(address, "/v1/accounts/me", &enrolled.device_token);
        assert_eq!(me.status, 200);

        let profile = request(address, "/v1/profiles/alice");
        assert_eq!(profile.status, 200);

        let png = test_png(64, 64);
        let skin = request_bytes(
            address,
            "PUT",
            "/v1/accounts/me/skin?model=slim",
            &enrolled.device_token,
            Some("image/png"),
            &png,
        );
        assert_eq!(skin.status, 200);
        let identity: mossbridge_protocol::ServerAccountIdentity =
            serde_json::from_slice(&skin.body).unwrap();
        let skin = identity.skin.unwrap();
        assert_eq!(skin.model, mossbridge_protocol::SkinModel::Slim);

        let skin_download = request(address, &skin.url);
        assert_eq!(skin_download.status, 200);
        assert_eq!(skin_download.body, png);
        assert_eq!(skin_download.header("content-type"), Some("image/png"));
        assert!(
            skin_download
                .header("cache-control")
                .unwrap()
                .contains("immutable")
        );

        let verify = request_json(
            address,
            "POST",
            "/v1/session/verify",
            "",
            &json!({
                "deviceToken": enrolled.device_token,
                "playerName": "alice"
            })
            .to_string(),
        );
        assert_eq!(verify.status, 200);
        let verify: mossbridge_protocol::VerifySessionResponse =
            serde_json::from_slice(&verify.body).unwrap();
        assert!(verify.allowed);
        assert!(verify.account.is_some());

        let wrong_name = request_json(
            address,
            "POST",
            "/v1/session/verify",
            "",
            &json!({
                "deviceToken": enrolled.device_token,
                "playerName": "Bob"
            })
            .to_string(),
        );
        let wrong_name: mossbridge_protocol::VerifySessionResponse =
            serde_json::from_slice(&wrong_name.body).unwrap();
        assert!(!wrong_name.allowed);

        let guest = request_json(
            address,
            "POST",
            "/v1/session/verify",
            "",
            &json!({"deviceToken": ""}).to_string(),
        );
        let guest: mossbridge_protocol::VerifySessionResponse =
            serde_json::from_slice(&guest.body).unwrap();
        assert!(guest.allowed);
        assert!(guest.account.is_none());

        let rebound = request_json(
            address,
            "POST",
            "/v1/accounts/rebind",
            "",
            &json!({
                "recoveryCode": enrolled.recovery_code,
                "deviceName": "Desktop"
            })
            .to_string(),
        );
        assert_eq!(rebound.status, 200);
        let rebound: mossbridge_protocol::RebindAccountResponse =
            serde_json::from_slice(&rebound.body).unwrap();
        assert_ne!(rebound.device_token, enrolled.device_token);
        let old_token = request_with_auth(address, "/v1/accounts/me", &enrolled.device_token);
        assert_eq!(old_token.status, 401);
        let new_token = request_with_auth(address, "/v1/accounts/me", &rebound.device_token);
        assert_eq!(new_token.status, 200);

        let deleted = request_empty(
            address,
            "DELETE",
            "/v1/accounts/me/skin",
            &rebound.device_token,
        );
        assert_eq!(deleted.status, 200);
        let identity: mossbridge_protocol::ServerAccountIdentity =
            serde_json::from_slice(&deleted.body).unwrap();
        assert!(identity.skin.is_none());
        let deleted_skin = request(address, &skin.url);
        assert_eq!(deleted_skin.status, 404);

        stop_server(stop, handle);
    }

    #[test]
    fn managed_mode_rejects_guests_over_http() {
        let temporary = TemporaryDirectory::new("managed-http");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let state = load_state(
            root.to_path_buf(),
            None,
            Some("0123456789abcdef".to_string()),
            None,
            &temporary.path().join("state"),
            AccountMode::Managed,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);

        let response = request_json(
            address,
            "POST",
            "/v1/session/verify",
            "",
            &json!({"deviceToken": ""}).to_string(),
        );
        assert_eq!(response.status, 200);
        let response: mossbridge_protocol::VerifySessionResponse =
            serde_json::from_slice(&response.body).unwrap();
        assert!(!response.allowed);

        stop_server(stop, handle);
    }

    #[test]
    fn rejects_bodies_above_route_limits() {
        let temporary = TemporaryDirectory::new("body-limits");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let state = load_state(
            root.to_path_buf(),
            None,
            None,
            None,
            &temporary.path().join("state"),
            AccountMode::Offline,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);

        let json_too_large =
            request_declared_length(address, "POST", "/v1/accounts/enroll", "", 64 * 1024 + 1);
        assert_eq!(json_too_large.status, 413);

        let skin_too_large = request_declared_length(
            address,
            "PUT",
            "/v1/accounts/me/skin?model=classic",
            "",
            256 * 1024 + 1,
        );
        assert_eq!(skin_too_large.status, 413);

        stop_server(stop, handle);
    }

    fn test_png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes.extend_from_slice(&13_u32.to_be_bytes());
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&width.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
        bytes.extend_from_slice(&[0, 0, 0, 0]);
        bytes
    }

    struct Response {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    }

    impl Response {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(header, _)| header.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }
    }

    fn request(address: SocketAddr, path: &str) -> Response {
        request_with_auth_and_method(address, "GET", path, "")
    }

    fn request_with_auth(address: SocketAddr, path: &str, token: &str) -> Response {
        request_with_auth_and_method(address, "GET", path, token)
    }

    fn request_with_auth_and_method(
        address: SocketAddr,
        method: &str,
        path: &str,
        token: &str,
    ) -> Response {
        request_bytes(address, method, path, token, None, &[])
    }

    fn request_json(
        address: SocketAddr,
        method: &str,
        path: &str,
        token: &str,
        body: &str,
    ) -> Response {
        request_bytes(
            address,
            method,
            path,
            token,
            Some("application/json"),
            body.as_bytes(),
        )
    }

    fn request_empty(address: SocketAddr, method: &str, path: &str, token: &str) -> Response {
        request_bytes(address, method, path, token, None, &[])
    }

    fn request_declared_length(
        address: SocketAddr,
        method: &str,
        path: &str,
        token: &str,
        declared_length: usize,
    ) -> Response {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let authorization = if token.is_empty() {
            String::new()
        } else {
            format!("Authorization: Bearer {token}\r\n")
        };
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{authorization}Content-Length: {declared_length}\r\n\r\n"
        )
        .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        parse_response(&response)
    }

    fn request_bytes(
        address: SocketAddr,
        method: &str,
        path: &str,
        token: &str,
        content_type: Option<&str>,
        body: &[u8],
    ) -> Response {
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let authorization = if token.is_empty() {
            String::new()
        } else {
            format!("Authorization: Bearer {token}\r\n")
        };
        let content_type = content_type
            .map(|value| format!("Content-Type: {value}\r\n"))
            .unwrap_or_default();
        let content_length = if matches!(method, "POST" | "PATCH" | "PUT") || !body.is_empty() {
            format!("Content-Length: {}\r\n", body.len())
        } else {
            String::new()
        };
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: localhost\r\n{authorization}{content_type}{content_length}\r\n"
        )
        .unwrap();
        stream.write_all(body).unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).unwrap();
        parse_response(&response)
    }

    fn parse_response(response: &[u8]) -> Response {
        let split = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap();
        let header = String::from_utf8_lossy(&response[..split]);
        let mut lines = header.lines();
        let status = lines
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let headers = lines
            .filter_map(|line| line.split_once(':'))
            .map(|(name, value)| (name.to_string(), value.trim().to_string()))
            .collect();
        Response {
            status,
            headers,
            body: response[split + 4..].to_vec(),
        }
    }
}
