use crate::accounts::{AccountError, Accounts, CheckInRankingEntry};
use crate::args::{PackSource, ServeOptions};
use anyhow::{Context, Result};
use mossbridge_protocol::v2::{DISCOVERY_PATH, ErrorResponse, ServerDescriptor};
use mossbridge_protocol::{
    AccountMode, EnrollAccountRequest, MAX_PACK_BYTES, MAX_PACK_CATALOG_ENTRIES, MAX_SKIN_BYTES,
    PACK_CATALOG_SCHEMA_VERSION, PackCatalog, PackCatalogEntry, RebindAccountRequest,
    RenameAccountRequest, ServerManifest, VerifySessionRequest, validate_pack_catalog,
    validate_skin_model,
};
use mossbridge_server_core::discovery;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

pub(crate) mod guest;
pub(crate) mod panel;
pub(crate) mod traffic;

const MANIFEST_NAME: &str = "manifest.json";
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_JSON_BYTES: usize = 64 * 1024;
const MAX_SKIN_BODY_BYTES: usize = MAX_SKIN_BYTES as usize;
const MAX_TARGET_BYTES: usize = 4 * 1024;
const SERVER_VERSION: &str = "MossUpdate/0.2";
const PACK_CATALOG_PATH: &str = "/v1/packs";
const HOME_CLICK_PATH: &str = "/v1/home/click";
const LOGO_PATH: &str = "/v1/logo.svg";
const LOGO_NAME: &str = "logo.svg";
const MAX_LOGO_BYTES: usize = 64 * 1024;
const LOGO_CONTENT_TYPE: &str = "image/svg+xml; charset=utf-8";
const LOGO_CSP: &str = "sandbox; default-src 'none'; style-src 'unsafe-inline'";
const RANKING_MARKER: &str = "<!-- mossbridge:ranking -->";
const RANKING_PAGE_SIZE: usize = 3;
const MAX_RANKING_ENTRIES: usize = 30;
const SAMPLE_RANKING: [(&str, u32, u32); 6] = [
    ("示例玩家·松果", 28, 12),
    ("示例玩家·青苔", 21, 7),
    ("示例玩家·麋鹿", 16, 6),
    ("示例玩家·云杉", 12, 5),
    ("示例玩家·溪石", 8, 4),
    ("示例玩家·星火", 5, 2),
];
const MAX_CONNECTIONS: usize = 64;
const WORKER_IDLE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
struct ServeState {
    traffic: Arc<traffic::Traffic>,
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
    let mut state = load_state(
        root,
        options.packs.as_ref(),
        options.access_key.clone(),
        manifest.server.clone(),
        &options.accounts_dir,
        options.account_mode,
        descriptor,
    )?;
    state.traffic = Arc::new(traffic::Traffic::new(options.limits)?);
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
    source: Option<&PackSource>,
    access_key: Option<String>,
    server: Option<String>,
    accounts_dir: &Path,
    account_mode: AccountMode,
    discovery: Option<ServerDescriptor>,
) -> Result<ServeState> {
    let root = fs::canonicalize(&root)
        .with_context(|| format!("resolve publish directory {}", root.display()))?;
    let packs_dir = source
        .map(|source| {
            let directory = &source.directory;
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
    let release = source.and_then(|source| source.release.as_ref());
    let (catalog, pack_paths) = build_pack_catalog(packs_dir.as_deref(), server, release)?;
    let accounts = Accounts::open(
        accounts_dir,
        Some(&root),
        account_mode,
        catalog.server.clone(),
        access_key.is_some(),
    )
    .context("initialize server accounts")?;
    Ok(ServeState {
        traffic: Arc::new(traffic::Traffic::new(Default::default())?),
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
    dispatch_connections(listener, stop, MAX_CONNECTIONS, move |stream| {
        if let Err(error) = handle_connection(stream, &state) {
            eprintln!("request error: {error:#}");
        }
    })
}

fn dispatch_connections(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
    max_connections: usize,
    handle: impl Fn(TcpStream) + Send + Sync + 'static,
) -> Result<()> {
    // No accept polling and no request backlog. Hand a socket directly to a
    // waiting worker, growing only when all workers are busy (e.g. large packs).
    let handle = Arc::new(handle);
    let workers = Arc::new(AtomicUsize::new(0));
    let (dispatch, incoming) = crossbeam_channel::bounded::<TcpStream>(0);
    loop {
        let (stream, _) = match listener.accept() {
            Ok(pair) => pair,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e).context("accept publish request"),
        };
        if stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let mut stream = match dispatch.try_send(stream) {
            Ok(()) => continue,
            Err(e) => e.into_inner(),
        };
        if workers.load(Ordering::Relaxed) >= max_connections {
            // A worker may still be returning from the previous request.
            let _ = dispatch.send_timeout(stream, Duration::from_millis(1));
            continue;
        }
        workers.fetch_add(1, Ordering::Relaxed);
        let guard = WorkerGuard(Arc::clone(&workers));
        let handle = Arc::clone(&handle);
        let incoming = incoming.clone();
        let spawned = thread::Builder::new()
            .name("mossbridge-http".into())
            .spawn(move || {
                let _guard = guard;
                loop {
                    handle(stream);
                    match incoming.recv_timeout(WORKER_IDLE_TIMEOUT) {
                        Ok(next) => stream = next,
                        Err(_) => break,
                    }
                }
            });
        if let Err(error) = spawned {
            eprintln!("could not start request worker: {error}");
        }
    }
}

// Also released when spawning fails or a worker unwinds.
struct WorkerGuard(Arc<AtomicUsize>);

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct HttpRequest {
    method: String,
    path: String,
    query: Option<String>,
    header: String,
    body: Vec<u8>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HomeClickRequest {
    action: String,
}

#[derive(Serialize)]
struct HomeClickCheckInResponse {
    message: String,
    label: &'static str,
    disabled: bool,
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

    if path == "/v1/announcement" {
        if !request.is_read() {
            return send_method_not_allowed(stream, include_body);
        }
        return match crate::admin::read_announcement(&state.root) {
            Ok(Some(value)) => send_json(stream, 200, &value, "no-store", include_body),
            Ok(None) => send_error(stream, 404, "no announcement", include_body),
            Err(_) => send_error(stream, 500, "invalid announcement", include_body),
        };
    }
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
        return send_home(stream, &state.root, &state.accounts, include_body);
    }

    if path == LOGO_PATH {
        if !request.is_read() {
            return send_method_not_allowed(stream, include_body);
        }
        return send_logo(stream, &state.root, include_body);
    }

    if path == HOME_CLICK_PATH {
        if method != "POST" {
            return send_method_not_allowed(stream, include_body);
        }
        let Some(click) = parse_json::<HomeClickRequest>(&request.body) else {
            return send_error(stream, 400, "invalid JSON body", include_body);
        };
        if !is_safe_action(&click.action) {
            return send_error(stream, 400, "invalid action", include_body);
        }
        if click.action == "check-in" {
            let Some(token) = bearer_token(&request.header) else {
                return send_unauthorized(stream, include_body);
            };
            return match state.accounts.check_in(token) {
                Ok(status) => {
                    let response = HomeClickCheckInResponse {
                        message: format!(
                            "连续 {} 天 · 累计 {} 天",
                            status.streak, status.total_days
                        ),
                        label: "今日已签",
                        disabled: true,
                    };
                    send_json(stream, 200, &response, "no-store", include_body)
                }
                Err(error) => send_account_error(stream, error, include_body),
            };
        }
        eprintln!("home click action: {}", click.action);
        return send_json(
            stream,
            200,
            &serde_json::json!({}),
            "no-store",
            include_body,
        );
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

    if path == "/v1/accounts/check-in" {
        if !request.is_read() && method != "POST" {
            return send_method_not_allowed(stream, include_body);
        }
        let Some(token) = bearer_token(&request.header) else {
            return send_unauthorized(stream, include_body);
        };
        if method == "POST" {
            if !request.body.is_empty() {
                return send_error(stream, 400, "request body not allowed", include_body);
            }
            return match state.accounts.check_in(token) {
                Ok(status) => send_json(stream, 200, &status, "no-store", include_body),
                Err(error) => send_account_error(stream, error, include_body),
            };
        }
        return match state.accounts.check_in_status(token) {
            Ok(status) => send_json(stream, 200, &status, "no-store", include_body),
            Err(error) => send_account_error(stream, error, include_body),
        };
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
        if !is_pack_authorized(&request.header, state) {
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
        if !is_pack_authorized(&request.header, state) {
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
        return state.traffic.download(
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

    if relative == MANIFEST_NAME {
        return state
            .traffic
            .manifest(stream, &file_path, &request.header, include_body);
    }
    if relative.starts_with("files/") {
        return state.traffic.download(
            stream,
            &file_path,
            content_type(&file_path),
            "public, max-age=31536000, immutable",
            include_body,
        );
    }
    send_file(
        stream,
        &file_path,
        content_type(&file_path),
        "no-store",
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

fn is_safe_action(action: &str) -> bool {
    let mut bytes = action.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    action.len() <= 48
        && first.is_ascii_lowercase()
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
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

fn matches_release(path: &Path, name: &str, version: &str) -> bool {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct PackIndex {
        name: String,
        version_id: String,
    }
    let read_index = || -> Result<PackIndex> {
        let mut archive = zip::ZipArchive::new(File::open(path)?)?;
        let index = archive.by_name("modrinth.index.json")?;
        Ok(serde_json::from_reader(index.take(MAX_JSON_BYTES as u64))?)
    };
    read_index().is_ok_and(|index| index.name == name && index.version_id == version)
}

fn build_pack_catalog(
    packs_dir: Option<&Path>,
    server: Option<String>,
    release: Option<&(String, String)>,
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

        // Select before hashing, applying the catalog limit, or registering download IDs.
        // Unpublished builds and old releases must never become an implicit fallback.
        if let Some((name, version)) = release {
            let expected = crate::pack::pack_file_name(name, version);
            entries.retain(|entry| entry.file_name() == expected.as_str());
            if entries.is_empty() {
                eprintln!("current pack {expected} missing; publish it to refresh the catalog");
            }
        }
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
            if let Some((project_name, version)) = release
                && !matches_release(&path, project_name, version)
            {
                eprintln!("skipping pack with invalid or mismatched release metadata: {file_name}");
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

pub(crate) fn sha256_file(path: &Path) -> Result<String> {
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

fn is_pack_authorized(header: &str, state: &ServeState) -> bool {
    if is_authorized(header, state.access_key.as_deref()) {
        return true;
    }
    bearer_token(header).is_some_and(|token| state.accounts.me(token).is_ok())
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

struct RankingItem {
    player_name: String,
    total_days: u32,
    streak: u32,
}

fn render_ranking_html(entries: &[CheckInRankingEntry]) -> String {
    let (items, is_sample) = if entries.is_empty() {
        (
            SAMPLE_RANKING
                .iter()
                .map(|(player_name, total_days, streak)| RankingItem {
                    player_name: (*player_name).to_string(),
                    total_days: *total_days,
                    streak: *streak,
                })
                .collect::<Vec<_>>(),
            true,
        )
    } else {
        (
            entries
                .iter()
                .take(MAX_RANKING_ENTRIES)
                .map(|entry| RankingItem {
                    player_name: entry.player_name.clone(),
                    total_days: entry.total_days,
                    streak: entry.streak,
                })
                .collect::<Vec<_>>(),
            false,
        )
    };
    let page_count = items.len().div_ceil(RANKING_PAGE_SIZE);
    let label = if is_sample { "示例" } else { "榜单" };
    let mut html = String::new();

    for (page_index, rows) in items.chunks(RANKING_PAGE_SIZE).enumerate() {
        let page = page_index + 1;
        write!(
            &mut html,
            "<section data-view=\"rank-{page}\" class=\"rank-page\"{}>",
            if page == 1 { "" } else { " hidden" }
        )
        .expect("write ranking page");
        html.push_str("<div class=\"rank-rows\">");
        for (row_index, item) in rows.iter().enumerate() {
            let rank = page_index * RANKING_PAGE_SIZE + row_index + 1;
            let player_name = escape_html(&item.player_name);
            write!(
                &mut html,
                "<button data-show=\"player-{rank}\" data-action=\"player-{rank}\"><b>{rank:02}</b><span>{player_name}</span><strong>{} 天</strong></button>",
                item.total_days
            )
            .expect("write ranking row");
        }
        html.push_str("</div>");
        let previous = if page == 1 { page_count } else { page - 1 };
        let next = if page == page_count { 1 } else { page + 1 };
        let disabled = if page_count == 1 { " disabled" } else { "" };
        write!(
            &mut html,
            "<nav><button data-show=\"rank-{previous}\" data-action=\"rank-{previous}\" aria-label=\"上一页\"{disabled}>‹</button><span>{label} · {page} / {page_count}</span><button data-show=\"rank-{next}\" data-action=\"rank-{next}\" aria-label=\"下一页\"{disabled}>›</button></nav></section>"
        )
        .expect("write ranking navigation");
    }

    for (index, item) in items.iter().enumerate() {
        let rank = index + 1;
        let page = index / RANKING_PAGE_SIZE + 1;
        let player_name = escape_html(&item.player_name);
        let sample_note = if is_sample {
            "<span>示例数据 · 非真实排名</span>"
        } else {
            ""
        };
        write!(
            &mut html,
            "<section data-view=\"player-{rank}\" class=\"rank-detail\" hidden><strong>{player_name}</strong><span>第 {rank} 名 · 累计 {} 天</span><span>连续签到 {} 天</span>{sample_note}<button data-show=\"rank-{page}\" data-action=\"rank-{page}\">返回榜单</button></section>",
            item.total_days, item.streak
        )
        .expect("write ranking detail");
    }

    html
}

fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for character in value.chars() {
        match character {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(character),
        }
    }
    escaped
}

fn render_home_html(template: &str, ranking_html: &str) -> Option<Vec<u8>> {
    if !template.contains(RANKING_MARKER) {
        return (template.len() <= mossbridge_protocol::MAX_HOME_BYTES)
            .then(|| template.as_bytes().to_vec());
    }

    let mut output = String::new();
    let mut remaining = template;
    loop {
        let Some(index) = remaining.find(RANKING_MARKER) else {
            let total = output.len().checked_add(remaining.len())?;
            if total > mossbridge_protocol::MAX_HOME_BYTES {
                return None;
            }
            output.push_str(remaining);
            break;
        };
        let prefix = &remaining[..index];
        let total = output
            .len()
            .checked_add(prefix.len())?
            .checked_add(ranking_html.len())?;
        if total > mossbridge_protocol::MAX_HOME_BYTES {
            return None;
        }
        output.push_str(prefix);
        output.push_str(ranking_html);
        remaining = &remaining[index + RANKING_MARKER.len()..];
    }
    Some(output.into_bytes())
}

fn send_home(
    stream: &mut TcpStream,
    root: &Path,
    accounts: &Accounts,
    include_body: bool,
) -> Result<()> {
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
    let Ok(text) = String::from_utf8(bytes) else {
        return send_error(stream, 415, "expected UTF-8 HTML", include_body);
    };
    if text.trim().is_empty() {
        return send_error(stream, 415, "expected UTF-8 HTML", include_body);
    }
    let bytes = if text.contains(RANKING_MARKER) {
        let entries = match accounts.check_in_ranking() {
            Ok(entries) => entries,
            Err(error) => {
                if let AccountError::Internal(error) = error {
                    eprintln!("ranking account store error: {error:#}");
                } else {
                    eprintln!("ranking account store error");
                }
                return send_error(stream, 500, "internal server error", include_body);
            }
        };
        let ranking_html = render_ranking_html(&entries);
        let Some(bytes) = render_home_html(&text, &ranking_html) else {
            return send_error(stream, 413, "homepage too large", include_body);
        };
        bytes
    } else {
        text.into_bytes()
    };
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

fn open_no_follow(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;

        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;

        const O_NOFOLLOW: i32 = 0o400000;
        options.custom_flags(O_NOFOLLOW);
    }
    options.open(path)
}

pub(crate) fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

fn send_logo(stream: &mut TcpStream, root: &Path, include_body: bool) -> Result<()> {
    let path = root.join(LOGO_NAME);
    let Ok(metadata) = fs::symlink_metadata(&path) else {
        return send_error(stream, 404, "not found", include_body);
    };
    if is_link_or_reparse(&metadata) || !metadata.is_file() {
        return send_error(stream, 404, "not found", include_body);
    }
    let Ok(file) = open_no_follow(&path) else {
        return send_error(stream, 404, "not found", include_body);
    };
    let Ok(metadata) = file.metadata() else {
        return send_error(stream, 404, "not found", include_body);
    };
    if is_link_or_reparse(&metadata) || !metadata.is_file() {
        return send_error(stream, 404, "not found", include_body);
    }

    let mut bytes = Vec::new();
    file.take(MAX_LOGO_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .context("read logo")?;
    if bytes.len() > MAX_LOGO_BYTES {
        return send_error(stream, 413, "logo too large", include_body);
    }
    let Ok(text) = String::from_utf8(bytes) else {
        return send_error(stream, 415, "expected UTF-8 SVG", include_body);
    };
    if text.trim().is_empty() {
        return send_error(stream, 415, "expected UTF-8 SVG", include_body);
    }
    let bytes = text.into_bytes();
    send_response_extra(
        stream,
        200,
        "OK",
        LOGO_CONTENT_TYPE,
        &bytes,
        "no-store",
        &[("Content-Security-Policy".into(), LOGO_CSP.into())],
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
        403 => "Forbidden",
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
    use super::{
        LOGO_CONTENT_TYPE, LOGO_CSP, LOGO_PATH, MAX_LOGO_BYTES, ServeState, load_discovery,
        load_state, percent_decode, serve_listener,
    };
    use crate::accounts::CheckInRankingEntry;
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

    fn stop_server(
        address: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: thread::JoinHandle<anyhow::Result<()>>,
    ) {
        stop.store(true, Ordering::Release);
        // Wake blocking accept without a polling timer.
        drop(TcpStream::connect(address).unwrap());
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
        stop_server(address, stop, handle);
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
        let tag = manifest.header("etag").unwrap();
        let mut stream = TcpStream::connect(address).unwrap();
        write!(
            stream,
            "GET /manifest.json HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {tag}\r\n\r\n"
        )
        .unwrap();
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).unwrap();
        let again = parse_response(&bytes);
        assert_eq!(again.status, 304);
        assert!(again.body.is_empty());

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

        stop_server(address, stop, handle);
    }

    #[test]
    fn project_advertises_only_the_published_release_and_never_falls_back() {
        let temporary = TemporaryDirectory::new("current-release");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let source = super::PackSource {
            directory: temporary.path().join("packs"),
            release: Some(("Test".into(), "1.0.0".into())),
        };
        fs::create_dir_all(&source.directory).unwrap();
        let write = |file_version: &str, embedded_version: &str| {
            let path = source
                .directory
                .join(crate::pack::pack_file_name("Test", file_version));
            let mut archive = zip::ZipWriter::new(fs::File::create(path).unwrap());
            archive
                .start_file(
                    "modrinth.index.json",
                    zip::write::SimpleFileOptions::default(),
                )
                .unwrap();
            archive
                .write_all(
                    json!({"name": "Test", "versionId": embedded_version})
                        .to_string()
                        .as_bytes(),
                )
                .unwrap();
            archive.finish().unwrap();
        };
        let load = || {
            load_state(
                root.clone(),
                Some(&source),
                None,
                None,
                &temporary.path().join("state"),
                AccountMode::Offline,
                None,
            )
            .unwrap()
        };
        write("0.9.0", "0.9.0");
        write("1.1.0", "1.1.0");
        assert!(load().catalog.packs.is_empty());
        write("1.0.0", "0.9.0");
        assert!(load().pack_paths.is_empty());
        write("1.0.0", "1.0.0");
        let state = load();
        assert_eq!(state.catalog.packs.len(), 1);
        assert_eq!(
            state.catalog.packs[0].file_name,
            "mossbridge-Test-1.0.0.mrpack"
        );
        assert_eq!(state.pack_paths.len(), 1);
        assert!(state.pack_paths.contains_key(&state.catalog.packs[0].id));
        assert_eq!(fs::read_dir(&source.directory).unwrap().count(), 3);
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
            Some(&super::PackSource {
                directory: packs.clone(),
                release: None,
            }),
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

        stop_server(address, stop, handle);
    }

    #[test]
    fn pack_access_accepts_only_enabled_account_device_tokens() {
        let temporary = TemporaryDirectory::new("pack-account-auth");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let packs = temporary.path().join("packs");
        fs::create_dir_all(&packs).unwrap();
        fs::write(packs.join("Rhyme.mrpack"), b"pack contents").unwrap();
        let state_dir = temporary.path().join("state");
        let state = load_state(
            root,
            Some(&super::PackSource {
                directory: packs.clone(),
                release: None,
            }),
            Some("0123456789abcdef".to_string()),
            Some("play.example.com:25565".to_string()),
            &state_dir,
            AccountMode::Mixed,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);
        let admin = |action: &[&str]| {
            let action = action
                .iter()
                .map(|value| (*value).to_string())
                .collect::<Vec<_>>();
            crate::accounts::manage(&state_dir, &action).unwrap()
        };

        assert_eq!(
            request_with_auth(address, "/v1/packs", "0123456789abcdef").status,
            200
        );
        let invite = admin(&["invite", "create"]);
        let invite_code = invite["code"].as_str().unwrap();
        assert_eq!(
            request_with_auth(address, "/v1/packs", invite_code).status,
            401
        );

        let enrolled = request_json(
            address,
            "POST",
            "/v1/accounts/enroll",
            "0123456789abcdef",
            &json!({"playerName": "Alice", "deviceName": "Laptop"}).to_string(),
        );
        assert_eq!(enrolled.status, 200);
        let enrolled: EnrollAccountResponse = serde_json::from_slice(&enrolled.body).unwrap();

        let catalog = request_with_auth(address, "/v1/packs", &enrolled.device_token);
        assert_eq!(catalog.status, 200);
        let catalog: mossbridge_protocol::PackCatalog =
            serde_json::from_slice(&catalog.body).unwrap();
        let download_path = catalog.packs[0].download_url.clone();
        assert_eq!(
            request_with_auth(address, &download_path, &enrolled.device_token).status,
            200
        );
        assert_eq!(
            request_with_auth(address, &download_path, invite_code).status,
            401
        );
        let head =
            request_with_auth_and_method(address, "HEAD", &download_path, &enrolled.device_token);
        assert_eq!(head.status, 200);
        assert!(head.body.is_empty());

        admin(&["account", "disable", &enrolled.account.account_id]);
        let disabled = request_with_auth(address, "/v1/packs", &enrolled.device_token);
        assert_eq!(disabled.status, 401);
        assert_eq!(disabled.header("www-authenticate"), Some("Bearer"));
        assert_eq!(
            request_with_auth(address, &download_path, &enrolled.device_token).status,
            401
        );

        admin(&["account", "enable", &enrolled.account.account_id]);
        assert_eq!(
            request_with_auth(address, "/v1/packs", &enrolled.device_token).status,
            200
        );
        let rebound = request_json(
            address,
            "POST",
            "/v1/accounts/rebind",
            "",
            &json!({
                "recoveryCode": &enrolled.recovery_code,
                "deviceName": "Desktop"
            })
            .to_string(),
        );
        assert_eq!(rebound.status, 200);
        let rebound: mossbridge_protocol::RebindAccountResponse =
            serde_json::from_slice(&rebound.body).unwrap();
        assert_ne!(rebound.device_token, enrolled.device_token);
        assert_eq!(
            request_with_auth(address, "/v1/packs", &enrolled.device_token).status,
            401
        );
        assert_eq!(
            request_with_auth(address, &download_path, &enrolled.device_token).status,
            401
        );
        assert_eq!(
            request_with_auth(address, "/v1/packs", &rebound.device_token).status,
            200
        );
        assert_eq!(
            request_with_auth(address, &download_path, &rebound.device_token).status,
            200
        );
        assert_eq!(
            request_with_auth(address, "/v1/packs", "0123456789abcdef").status,
            200
        );

        stop_server(address, stop, handle);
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
        stop_server(address, stop, handle);
    }

    fn padded_svg(total_bytes: usize) -> Vec<u8> {
        let prefix = r#"<svg xmlns="http://www.w3.org/2000/svg"><title>"#;
        let suffix = "</title></svg>";
        let mut svg = String::with_capacity(total_bytes);
        svg.push_str(prefix);
        svg.push_str(&"x".repeat(total_bytes - prefix.len() - suffix.len()));
        svg.push_str(suffix);
        svg.into_bytes()
    }

    #[test]
    fn waits_for_headers_on_a_preconnected_socket() {
        let temp = TemporaryDirectory::new("late-headers");
        let root = temp.path().join("public");
        write_manifest(&root);
        let state = load_state(
            root,
            None,
            None,
            None,
            &temp.path().join("state"),
            AccountMode::Offline,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);
        let mut stream = TcpStream::connect(address).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        stream.write_all(b"GET /healthz HTTP/1.1\r\n").unwrap();
        // A preconnected client must not monopolize the listener.
        assert_eq!(request(address, "/healthz").status, 200);
        thread::sleep(Duration::from_millis(120));
        stream
            .write_all(b"Host: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        let mut result = String::new();
        stream.read_to_string(&mut result).unwrap();
        stop_server(address, stop, handle);
        assert!(result.starts_with("HTTP/1.1 200 "));
    }

    #[test]
    fn announcement_is_live_read_only_and_optional() {
        let temp = TemporaryDirectory::new("announcement");
        let root = temp.path().join("public");
        write_manifest(&root);
        let state = load_state(
            root.clone(),
            None,
            None,
            None,
            &temp.path().join("state"),
            AccountMode::Offline,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);
        let fetch = || request(address, "/v1/announcement");
        assert_eq!(fetch().status, 404);
        let path = root.join("announcement.json");
        fs::write(&path, br#"{"text":"maintenance","updatedAt":5}"#).unwrap();
        let response = fetch();
        assert_eq!(response.status, 200);
        assert_eq!(response.header("cache-control"), Some("no-store"));
        assert_eq!(
            request_empty(address, "POST", "/v1/announcement", "").status,
            405
        );
        assert_eq!(request(address, "/admin").status, 404);
        fs::write(path, b"broken").unwrap();
        assert_eq!(fetch().status, 500);
        stop_server(address, stop, handle);
    }

    #[test]
    fn logo_is_optional_bounded_raw_utf8_and_reloadable() {
        let temporary = TemporaryDirectory::new("logo");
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
        let logo = root.join("logo.svg");
        let fetch = || request(address, "/v1/logo.svg");

        let missing = fetch();
        assert_eq!(missing.status, 404);
        assert_eq!(missing.header("cache-control"), Some("no-store"));

        let first = "<svg xmlns=\"http://www.w3.org/2000/svg\"><title>松林</title></svg>";
        fs::write(&logo, first).unwrap();
        let response = fetch();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, first.as_bytes());
        assert_eq!(response.header("content-type"), Some(LOGO_CONTENT_TYPE));
        assert_eq!(response.header("cache-control"), Some("no-store"));
        assert_eq!(response.header("content-security-policy"), Some(LOGO_CSP));
        assert_eq!(response.header("x-content-type-options"), Some("nosniff"));
        assert_eq!(
            response.header("content-length"),
            Some(first.len().to_string().as_str())
        );

        let head = request_empty(address, "HEAD", LOGO_PATH, "");
        assert_eq!(head.status, 200);
        assert!(head.body.is_empty());
        assert_eq!(
            head.header("content-length"),
            Some(first.len().to_string().as_str())
        );
        assert_eq!(head.header("content-type"), Some(LOGO_CONTENT_TYPE));
        assert_eq!(head.header("content-security-policy"), Some(LOGO_CSP));
        assert_eq!(head.header("x-content-type-options"), Some("nosniff"));

        let updated = "<svg xmlns=\"http://www.w3.org/2000/svg\"><title>更新</title></svg>";
        fs::write(&logo, updated).unwrap();
        assert_eq!(fetch().body, updated.as_bytes());

        let exact_limit = padded_svg(MAX_LOGO_BYTES);
        fs::write(&logo, &exact_limit).unwrap();
        let response = fetch();
        assert_eq!(response.status, 200);
        assert_eq!(response.body, exact_limit);

        fs::write(&logo, padded_svg(MAX_LOGO_BYTES + 1)).unwrap();
        assert_eq!(fetch().status, 413);

        fs::write(&logo, []).unwrap();
        assert_eq!(fetch().status, 415);
        fs::write(&logo, b" \r\n\t").unwrap();
        assert_eq!(fetch().status, 415);
        fs::write(&logo, [255]).unwrap();
        assert_eq!(fetch().status, 415);

        fs::write(&logo, first).unwrap();
        assert_eq!(request_json(address, "PUT", LOGO_PATH, "", "").status, 405);
        assert_eq!(request_json(address, "POST", LOGO_PATH, "", "").status, 405);
        assert_eq!(request(address, "/logo.svg").status, 404);

        stop_server(address, stop, handle);
    }

    #[test]
    fn logo_rejects_symbolic_links() {
        let temporary = TemporaryDirectory::new("logo-link");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let outside = temporary.path().join("outside.svg");
        fs::write(
            &outside,
            r#"<svg xmlns="http://www.w3.org/2000/svg"><title>outside</title></svg>"#,
        )
        .unwrap();
        let logo = root.join("logo.svg");
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &logo).is_ok();
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside, &logo).is_ok();
        #[cfg(not(any(unix, windows)))]
        let linked = false;
        if !linked {
            return;
        }

        let state = load_state(
            root,
            None,
            None,
            None,
            &temporary.path().join("state"),
            AccountMode::Offline,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);
        let response = request(address, LOGO_PATH);
        assert_eq!(response.status, 404);
        assert_ne!(response.body, fs::read(&outside).unwrap());

        stop_server(address, stop, handle);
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

        stop_server(address, stop, handle);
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
            Some(&super::PackSource {
                directory: packs.clone(),
                release: None,
            }),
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

        stop_server(address, stop, handle);
    }

    #[test]
    fn serves_check_in_status_and_idempotent_post() {
        let temporary = TemporaryDirectory::new("check-in");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let state_dir = temporary.path().join("state");
        let state = load_state(
            root.to_path_buf(),
            None,
            Some("0123456789abcdef".to_string()),
            Some("play.example.com:25565".to_string()),
            &state_dir,
            AccountMode::Mixed,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);

        let unauthenticated = request(address, "/v1/accounts/check-in");
        assert_eq!(unauthenticated.status, 401);
        assert_eq!(unauthenticated.header("www-authenticate"), Some("Bearer"));
        let invalid_post = request_empty(address, "POST", "/v1/accounts/check-in", &"0".repeat(64));
        assert_eq!(invalid_post.status, 401);

        let enrolled = request_json(
            address,
            "POST",
            "/v1/accounts/enroll",
            "0123456789abcdef",
            &json!({"playerName": "Alice", "deviceName": "Laptop"}).to_string(),
        );
        assert_eq!(enrolled.status, 200);
        let enrolled: EnrollAccountResponse = serde_json::from_slice(&enrolled.body).unwrap();
        let account_id = enrolled.account.account_id.clone();
        let token = enrolled.device_token.as_str();

        let before = request_with_auth(address, "/v1/accounts/check-in", token);
        assert_eq!(before.status, 200);
        let before: serde_json::Value = serde_json::from_slice(&before.body).unwrap();
        assert_eq!(before["checkedIn"], false);
        assert_eq!(before["streak"], 0);
        assert_eq!(before["totalDays"], 0);
        let before_reset = before["nextResetAt"].as_u64().unwrap();
        assert!(before_reset > 0);
        assert_eq!(before_reset % (24 * 60 * 60), 16 * 60 * 60);

        let signed = request_empty(address, "POST", "/v1/accounts/check-in", token);
        assert_eq!(signed.status, 200);
        let signed_value: serde_json::Value = serde_json::from_slice(&signed.body).unwrap();
        assert_eq!(signed_value["checkedIn"], true);
        assert_eq!(signed_value["streak"], 1);
        assert_eq!(signed_value["totalDays"], 1);
        assert_eq!(
            signed_value["nextResetAt"].as_u64().unwrap() % (24 * 60 * 60),
            16 * 60 * 60
        );

        let duplicate = request_empty(address, "POST", "/v1/accounts/check-in", token);
        assert_eq!(duplicate.status, 200);
        let duplicate: serde_json::Value = serde_json::from_slice(&duplicate.body).unwrap();
        assert_eq!(duplicate["checkedIn"], true);
        assert_eq!(duplicate["streak"], 1);
        assert_eq!(duplicate["totalDays"], 1);

        let after = request_with_auth(address, "/v1/accounts/check-in", token);
        assert_eq!(after.status, 200);
        let after: serde_json::Value = serde_json::from_slice(&after.body).unwrap();
        assert_eq!(after["checkedIn"], true);
        assert_eq!(after["streak"], 1);
        assert_eq!(after["totalDays"], 1);

        let nonempty = request_json(
            address,
            "POST",
            "/v1/accounts/check-in",
            token,
            &json!({}).to_string(),
        );
        assert_eq!(nonempty.status, 400);

        crate::accounts::manage(
            &state_dir,
            &["account".to_string(), "disable".to_string(), account_id],
        )
        .unwrap();
        let disabled_status = request_with_auth(address, "/v1/accounts/check-in", token);
        assert_eq!(disabled_status.status, 401);
        let disabled_post = request_empty(address, "POST", "/v1/accounts/check-in", token);
        assert_eq!(disabled_post.status, 401);

        stop_server(address, stop, handle);
    }

    #[test]
    fn home_click_enforces_strict_schema_and_checks_in_for_real() {
        let temporary = TemporaryDirectory::new("home-click");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let state_dir = temporary.path().join("state");
        let state = load_state(
            root,
            None,
            Some("0123456789abcdef".to_string()),
            Some("play.example.com:25565".to_string()),
            &state_dir,
            AccountMode::Mixed,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);

        assert_eq!(request(address, "/v1/home/click").status, 405);
        let invalid_bodies = vec![
            String::new(),
            "{".to_string(),
            "[]".to_string(),
            "{}".to_string(),
            r#"{"action":null}"#.to_string(),
            r#"{"action":""}"#.to_string(),
            r#"{"action":"Refresh"}"#.to_string(),
            r#"{"action":"1refresh"}"#.to_string(),
            r#"{"action":"refresh.extra"}"#.to_string(),
            r#"{"action":"refresh","extra":true}"#.to_string(),
            r#"{"action":"refresh","action":"check-in"}"#.to_string(),
            format!(r#"{{"action":"{}"}}"#, "a".repeat(49)),
        ];
        for body in invalid_bodies {
            let response = request_json(address, "POST", "/v1/home/click", "", &body);
            assert_eq!(response.status, 400, "body should be rejected: {body}");
        }

        let longest_valid = format!(r#"{{"action":"{}"}}"#, "a".repeat(48));
        let generic = request_json(address, "POST", "/v1/home/click", "", &longest_valid);
        assert_eq!(generic.status, 200);
        assert_eq!(generic.body, b"{}");

        let no_auth = request_json(
            address,
            "POST",
            "/v1/home/click",
            "",
            r#"{"action":"check-in"}"#,
        );
        assert_eq!(no_auth.status, 401);
        assert_eq!(no_auth.header("www-authenticate"), Some("Bearer"));
        let bad_token = request_json(
            address,
            "POST",
            "/v1/home/click",
            &"0".repeat(64),
            r#"{"action":"check-in"}"#,
        );
        assert_eq!(bad_token.status, 401);

        let enrolled = request_json(
            address,
            "POST",
            "/v1/accounts/enroll",
            "0123456789abcdef",
            &json!({"playerName": "Alice", "deviceName": "Laptop"}).to_string(),
        );
        assert_eq!(enrolled.status, 200);
        let enrolled: EnrollAccountResponse = serde_json::from_slice(&enrolled.body).unwrap();
        let token = enrolled.device_token.as_str();
        let account_id = enrolled.account.account_id.clone();

        let signed = request_json(
            address,
            "POST",
            "/v1/home/click",
            token,
            r#"{"action":"check-in"}"#,
        );
        assert_eq!(signed.status, 200);
        assert_eq!(
            signed.body,
            "{\"message\":\"连续 1 天 · 累计 1 天\",\"label\":\"今日已签\",\"disabled\":true}"
                .as_bytes()
        );

        let duplicate = request_json(
            address,
            "POST",
            "/v1/home/click",
            token,
            r#"{"action":"check-in"}"#,
        );
        assert_eq!(duplicate.status, 200);
        assert_eq!(duplicate.body, signed.body);

        let generic_authenticated = request_json(
            address,
            "POST",
            "/v1/home/click",
            token,
            r#"{"action":"refresh"}"#,
        );
        assert_eq!(generic_authenticated.status, 200);
        assert_eq!(generic_authenticated.body, b"{}");

        let status = request_with_auth(address, "/v1/accounts/check-in", token);
        assert_eq!(status.status, 200);
        let status: serde_json::Value = serde_json::from_slice(&status.body).unwrap();
        assert_eq!(status["checkedIn"], true);
        assert_eq!(status["streak"], 1);
        assert_eq!(status["totalDays"], 1);

        crate::accounts::manage(
            &state_dir,
            &["account".to_string(), "disable".to_string(), account_id],
        )
        .unwrap();
        let disabled = request_json(
            address,
            "POST",
            "/v1/home/click",
            token,
            r#"{"action":"check-in"}"#,
        );
        assert_eq!(disabled.status, 401);

        stop_server(address, stop, handle);
    }

    #[test]
    fn homepage_ranking_falls_back_to_six_labelled_examples_and_is_bounded() {
        let temporary = TemporaryDirectory::new("ranking-examples");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let home = root.join("home.html");
        fs::write(&home, "<main>before<!-- mossbridge:ranking -->after</main>").unwrap();
        let state = load_state(
            root,
            None,
            None,
            None,
            &temporary.path().join("state"),
            AccountMode::Offline,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);

        let response = request(address, "/v1/home");
        assert_eq!(response.status, 200);
        let html = String::from_utf8(response.body.clone()).unwrap();
        assert!(html.starts_with("<main>before<section data-view=\"rank-1\" class=\"rank-page\">"));
        assert!(html.ends_with("</main>"));
        assert!(!html.contains(super::RANKING_MARKER));
        assert_eq!(html.matches("class=\"rank-page\"").count(), 2);
        assert_eq!(html.matches("class=\"rank-detail\"").count(), 6);
        assert!(html.contains("<section data-view=\"rank-2\" class=\"rank-page\" hidden>"));
        assert!(html.contains(
            "<button data-show=\"player-1\" data-action=\"player-1\"><b>01</b><span>示例玩家·松果</span><strong>28 天</strong></button>"
        ));
        assert!(html.contains(
            "<button data-show=\"player-4\" data-action=\"player-4\"><b>04</b><span>示例玩家·云杉</span><strong>12 天</strong></button>"
        ));
        assert!(html.contains(
            "<nav><button data-show=\"rank-2\" data-action=\"rank-2\" aria-label=\"上一页\">‹</button><span>示例 · 1 / 2</span><button data-show=\"rank-2\" data-action=\"rank-2\" aria-label=\"下一页\">›</button></nav>"
        ));
        assert!(html.contains(
            "<nav><button data-show=\"rank-1\" data-action=\"rank-1\" aria-label=\"上一页\">‹</button><span>示例 · 2 / 2</span><button data-show=\"rank-1\" data-action=\"rank-1\" aria-label=\"下一页\">›</button></nav>"
        ));
        assert!(html.contains(
            "<section data-view=\"player-1\" class=\"rank-detail\" hidden><strong>示例玩家·松果</strong><span>第 1 名 · 累计 28 天</span><span>连续签到 12 天</span><span>示例数据 · 非真实排名</span><button data-show=\"rank-1\" data-action=\"rank-1\">返回榜单</button></section>"
        ));

        let head = request_empty(address, "HEAD", "/v1/home", "");
        assert_eq!(head.status, 200);
        assert!(head.body.is_empty());
        assert_eq!(
            head.header("content-length"),
            Some(response.body.len().to_string().as_str())
        );

        let oversized_template = format!(
            "{}{}",
            super::RANKING_MARKER,
            "x".repeat(mossbridge_protocol::MAX_HOME_BYTES - super::RANKING_MARKER.len())
        );
        fs::write(&home, oversized_template).unwrap();
        assert_eq!(request(address, "/v1/home").status, 413);

        stop_server(address, stop, handle);
    }

    #[test]
    fn homepage_ranking_shows_only_enabled_checked_in_players() {
        let temporary = TemporaryDirectory::new("ranking-real");
        let root = temporary.path().join("public");
        write_manifest(&root);
        let state_dir = temporary.path().join("state");
        let state = load_state(
            root.clone(),
            None,
            Some("0123456789abcdef".to_string()),
            Some("play.example.com:25565".to_string()),
            &state_dir,
            AccountMode::Mixed,
            None,
        )
        .unwrap();
        let (address, stop, handle) = start_server(state);

        let enrolled = request_json(
            address,
            "POST",
            "/v1/accounts/enroll",
            "0123456789abcdef",
            &json!({"playerName": "BaseUser", "deviceName": "HiddenMachine"}).to_string(),
        );
        assert_eq!(enrolled.status, 200);
        let accounts_path = state_dir.join("accounts.json");
        let mut value: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&accounts_path).unwrap()).unwrap();
        let base = value["accounts"][0].as_object().unwrap().clone();
        let today = (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + 8 * 60 * 60)
            / (24 * 60 * 60);
        let specs = [
            ("TopAce", 50_u32, 12_u32, Some(today), false),
            ("Runner", 40, 8, Some(today), false),
            ("Third", 30, 4, Some(today), false),
            ("Fourth", 20, 3, Some(today), false),
            ("Fifth", 15, 2, Some(today), false),
            ("Sixth", 10, 1, Some(today), false),
            ("Seventh", 5, 9, Some(today - 2), false),
            ("DisabledAce", 999, 99, Some(today), true),
            ("NoCheckin", 0, 0, None, false),
        ];
        let mut records = Vec::new();
        for (index, (name, total_days, streak, last_day, disabled)) in specs.into_iter().enumerate()
        {
            let mut record = base.clone();
            record.insert("accountId".into(), format!("acct-{index:02}").into());
            record.insert("playerUuid".into(), format!("acct-{index:02}").into());
            record.insert("playerName".into(), name.into());
            record.insert("deviceName".into(), "PrivateDevice".into());
            record.insert("disabled".into(), disabled.into());
            record.insert(
                "deviceTokenHash".into(),
                format!("{:064x}", index * 2 + 1).into(),
            );
            record.insert(
                "deviceProofHash".into(),
                format!("{:064x}", index * 2 + 2).into(),
            );
            record.insert("checkInTotalDays".into(), total_days.into());
            record.insert("checkInStreak".into(), streak.into());
            record.insert(
                "checkInLastDay".into(),
                last_day.map_or(serde_json::Value::Null, serde_json::Value::from),
            );
            records.push(serde_json::Value::Object(record));
        }
        value["accounts"] = serde_json::Value::Array(records);
        fs::write(&accounts_path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
        fs::write(
            root.join("home.html"),
            "<header>outer</header><!-- mossbridge:ranking --><footer>end</footer>",
        )
        .unwrap();

        let response = request(address, "/v1/home");
        assert_eq!(response.status, 200);
        let html = String::from_utf8(response.body).unwrap();
        assert!(!html.contains("示例"));
        assert!(!html.contains(super::RANKING_MARKER));
        assert_eq!(html.matches("class=\"rank-page\"").count(), 3);
        assert_eq!(html.matches("class=\"rank-detail\"").count(), 7);
        assert!(html.contains(
            "<section data-view=\"rank-2\" class=\"rank-page\" hidden><div class=\"rank-rows\"><button data-show=\"player-4\""
        ));
        assert!(html.contains(
            "<section data-view=\"rank-3\" class=\"rank-page\" hidden><div class=\"rank-rows\"><button data-show=\"player-7\""
        ));
        assert!(html.contains(
            "<nav><button data-show=\"rank-3\" data-action=\"rank-3\" aria-label=\"上一页\">‹</button><span>榜单 · 1 / 3</span><button data-show=\"rank-2\" data-action=\"rank-2\" aria-label=\"下一页\">›</button></nav>"
        ));
        assert!(html.contains(
            "<nav><button data-show=\"rank-1\" data-action=\"rank-1\" aria-label=\"上一页\">‹</button><span>榜单 · 2 / 3</span><button data-show=\"rank-3\" data-action=\"rank-3\" aria-label=\"下一页\">›</button></nav>"
        ));
        assert!(html.contains(
            "<nav><button data-show=\"rank-2\" data-action=\"rank-2\" aria-label=\"上一页\">‹</button><span>榜单 · 3 / 3</span><button data-show=\"rank-1\" data-action=\"rank-1\" aria-label=\"下一页\">›</button></nav>"
        ));

        let mut offset = 0;
        for name in [
            "TopAce", "Runner", "Third", "Fourth", "Fifth", "Sixth", "Seventh",
        ] {
            let relative = html[offset..]
                .find(name)
                .unwrap_or_else(|| panic!("missing ranked player {name}"));
            offset += relative + name.len();
        }
        assert!(!html.contains("DisabledAce"));
        assert!(!html.contains("NoCheckin"));
        assert!(!html.contains("acct-00"));
        assert!(!html.contains("PrivateDevice"));
        assert!(!html.contains("$argon2id$"));
        assert!(!html.contains(&format!("{:064x}", 1)));
        assert!(html.contains(
            "<section data-view=\"player-7\" class=\"rank-detail\" hidden><strong>Seventh</strong><span>第 7 名 · 累计 5 天</span><span>连续签到 0 天</span><button data-show=\"rank-3\" data-action=\"rank-3\">返回榜单</button></section>"
        ));

        stop_server(address, stop, handle);
    }

    #[test]
    fn ranking_html_escapes_text_and_disables_single_page_arrows() {
        let html = super::render_ranking_html(&[CheckInRankingEntry {
            player_name: "<script>&\"'</script>".to_string(),
            total_days: 12,
            streak: 3,
        }]);
        assert!(!html.contains("<script>"));
        assert!(html.contains("<span>&lt;script&gt;&amp;&quot;&#39;&lt;/script&gt;</span>"));
        assert!(html.contains(
            "<button data-show=\"rank-1\" data-action=\"rank-1\" aria-label=\"上一页\" disabled>‹</button><span>榜单 · 1 / 1</span><button data-show=\"rank-1\" data-action=\"rank-1\" aria-label=\"下一页\" disabled>›</button>"
        ));
        assert!(html.contains(
            "<section data-view=\"player-1\" class=\"rank-detail\" hidden><strong>&lt;script&gt;&amp;&quot;&#39;&lt;/script&gt;</strong><span>第 1 名 · 累计 12 天</span><span>连续签到 3 天</span><button data-show=\"rank-1\" data-action=\"rank-1\">返回榜单</button></section>"
        ));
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

        stop_server(address, stop, handle);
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

        stop_server(address, stop, handle);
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
