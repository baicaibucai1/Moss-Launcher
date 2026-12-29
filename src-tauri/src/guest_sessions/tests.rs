mod https;
mod presentation_tests;
mod real_service;
mod release_tests;

use super::*;
use crate::{
    server_discovery::discover_with_state,
    server_sources::{remember_with_state, revoke_with_state},
};
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    thread,
    time::{Duration, Instant},
};

const ID: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
const OTHER: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9131";
const FIXTURE: &str = "fictitious-ml-l3-bearer-49d5";
const LIMIT: Duration = Duration::from_secs(8);
fn descriptor() -> Value {
    json!({"protocolVersion":2,"serverId":ID,"name":"Loopback","gameAddress":"game.invalid:25565","capabilities":["sessions"],"admission":{"offline":"open","official":"open"}})
}
fn session() -> Value {
    json!({"sessionToken":FIXTURE,"subjectId":"guest:123","scopes":["join"],"expiresAt":now()+300})
}
fn login() -> Action {
    Action::Login {
        player_name: "Guest_7".into(),
        request_id: "scope-a".into(),
    }
}
fn fresh(root: &std::path::Path) -> AppState {
    let install = root.join("minecraft");
    let manager = crate::instances::InstanceManager::load(install.clone(), "localhost").unwrap();
    let accounts = launcher_core::ServerAccountStore::load(root.join("accounts.json")).unwrap();
    AppState::new(install, root.join("java"), manager, accounts)
}

struct Config {
    descriptor: Value,
    body: String,
    mime: &'static str,
    presentation: String,
    presentation_status: u16,
    presentation_cache: &'static str,
    post: u16,
    delete: u16,
    pause: &'static str,
}
struct Wire {
    config: Mutex<Config>,
    gets: AtomicUsize,
    reads: AtomicUsize,
    posts: AtomicUsize,
    deletes: AtomicUsize,
    paused: AtomicBool,
    stop: AtomicBool,
}
struct Mock {
    source: TrustedServerSource,
    wire: Arc<Wire>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Drop for Mock {
    fn drop(&mut self) {
        self.wire.stop.store(true, SeqCst);
        let result = self.worker.take().unwrap().join();
        if !thread::panicking() {
            result.unwrap();
        }
    }
}
fn wait_for(mut condition: impl FnMut() -> bool) {
    let until = Instant::now() + LIMIT;
    while !condition() {
        assert!(Instant::now() < until, "loopback test deadline");
        thread::sleep(Duration::from_millis(5));
    }
}
impl Mock {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let source = TrustedServerSource {
            origin: format!("http://{}", listener.local_addr().unwrap()),
            server_id: ID.into(),
        };
        let wire = Arc::new(Wire {
            config: Mutex::new(Config {
                descriptor: descriptor(),
                body: session().to_string(),
                mime: "application/json; charset=utf-8",
                presentation: json!({"displayName":"Synthetic","announcements":[]}).to_string(),
                presentation_status: 200,
                presentation_cache: "private, no-store",
                post: 200,
                delete: 204,
                pause: "",
            }),
            gets: 0.into(),
            reads: 0.into(),
            posts: 0.into(),
            deletes: 0.into(),
            paused: false.into(),
            stop: false.into(),
        });
        let w = wire.clone();
        let worker = thread::spawn(move || {
            let end = Instant::now() + Duration::from_secs(60);
            while !w.stop.load(SeqCst) {
                assert!(Instant::now() < end);
                match listener.accept() {
                    Ok((socket, _)) => w.respond(socket),
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(2))
                    }
                    Err(_) => panic!("loopback accept failed"),
                }
            }
        });
        Self {
            source,
            wire,
            worker: Some(worker),
        }
    }
    fn config(&self) -> MutexGuard<'_, Config> {
        self.wire.config.lock().unwrap()
    }
    fn detect(&self, state: &AppState) -> Value {
        serde_json::to_value(
            tauri::async_runtime::block_on(discover_with_state(
                state.clone(),
                self.source.origin.clone(),
                None,
            ))
            .unwrap(),
        )
        .unwrap()
    }
    fn trust(&self, state: &AppState) {
        let wire = self.detect(state);
        let confirmed = tauri::async_runtime::block_on(remember_with_state(
            state.clone(),
            self.source.origin.clone(),
            ID.into(),
            wire["confirmationToken"].as_str().unwrap().into(),
        ))
        .unwrap();
        assert_eq!(confirmed, self.source);
    }
    fn call(&self, state: &AppState, action: Action) -> Reply {
        execute(state, self.source.clone(), action)
    }
    fn posts(&self) -> usize {
        self.wire.posts.load(SeqCst)
    }
    fn deletes(&self) -> usize {
        self.wire.deletes.load(SeqCst)
    }
    fn pause(
        &self,
        state: &AppState,
        method: &'static str,
        action: Action,
    ) -> thread::JoinHandle<Reply> {
        self.config().pause = method;
        let state = state.clone();
        let source = self.source.clone();
        let worker = thread::spawn(move || execute(&state, source, action));
        wait_for(|| self.wire.paused.load(SeqCst));
        worker
    }
    fn resume(&self, worker: thread::JoinHandle<Reply>) -> Reply {
        self.config().pause = "";
        wait_for(|| worker.is_finished());
        worker.join().unwrap()
    }
}
impl Wire {
    fn respond(&self, mut socket: TcpStream) {
        // Windows inherits the listener's nonblocking mode on accept.
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(&socket);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let method = if line.starts_with("GET /v2/presentation ") {
            "READ"
        } else {
            line.split_whitespace().next().unwrap()
        };
        let mut length = 0;
        let mut auth = false;
        for line in reader.by_ref().lines() {
            let line = line.unwrap();
            if line.is_empty() {
                break;
            }
            let (name, v) = line.split_once(':').unwrap();
            if name.eq_ignore_ascii_case("authorization") {
                assert!(!auth && v.trim() == format!("Bearer {FIXTURE}"));
                auth = true;
            }
            if name.eq_ignore_ascii_case("content-length") {
                length = v.trim().parse().unwrap();
            }
            assert!(!name.eq_ignore_ascii_case("cookie"));
        }
        assert_eq!(auth, matches!(method, "DELETE" | "READ"));
        let (status, mime, body, paused, cache) = {
            let cfg = self.config.lock().unwrap();
            let (status, mime, body) = match method {
                "GET" => {
                    self.gets.fetch_add(1, SeqCst);
                    assert!(line.starts_with("GET /v2/server "));
                    (200, "application/json", cfg.descriptor.to_string())
                }
                "READ" => {
                    self.reads.fetch_add(1, SeqCst);
                    assert_eq!(length, 0);
                    (cfg.presentation_status, cfg.mime, cfg.presentation.clone())
                }
                "POST" => {
                    self.posts.fetch_add(1, SeqCst);
                    assert!(line.starts_with("POST /v2/sessions "));
                    assert!(length < 128);
                    let mut data = vec![0; length];
                    reader.read_exact(&mut data).unwrap();
                    assert!(
                        serde_json::from_slice::<Value>(&data).unwrap()
                            == json!({"method":"guest","playerName":"Guest_7"})
                    );
                    (cfg.post, cfg.mime, cfg.body.clone())
                }
                "DELETE" => {
                    self.deletes.fetch_add(1, SeqCst);
                    assert!(line.starts_with("DELETE /v2/sessions/current "));
                    assert_eq!(length, 0);
                    (
                        cfg.delete,
                        "application/json",
                        if cfg.delete == 204 {
                            String::new()
                        } else {
                            FIXTURE.to_owned()
                        },
                    )
                }
                _ => panic!("unexpected method"),
            };
            let cache = if method == "READ" {
                cfg.presentation_cache
            } else {
                "no-store"
            };
            (status, mime, body, cfg.pause == method, cache)
        };
        if paused {
            self.paused.store(true, SeqCst);
            wait_for(|| self.stop.load(SeqCst) || self.config.lock().unwrap().pause.is_empty());
            self.paused.store(false, SeqCst);
        }
        if status == 0 {
            return;
        }
        let _ = write!(
            socket,
            "HTTP/1.1 {status} Test\r\nLocation: /forbidden\r\nCache-Control: {cache}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
    }
}

fn install_audit() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| log::set_logger(&Audit).unwrap());
}
struct Audit;
static LEAK: AtomicBool = AtomicBool::new(false);
static LOGS: AtomicUsize = AtomicUsize::new(0);
impl log::Log for Audit {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        LOGS.fetch_add(1, SeqCst);
        if record.args().to_string().contains(FIXTURE) {
            LEAK.store(true, SeqCst);
        }
    }
    fn flush(&self) {}
}

#[test]
fn real_command_json_restart_and_log_redaction() {
    use tauri::test::{INVOKE_KEY, get_ipc_response, mock_builder, mock_context, noop_assets};
    let dir = tempfile::tempdir().unwrap();
    let server = Mock::start();
    server.trust(&fresh(dir.path()));
    let state = fresh(dir.path());
    let app = mock_builder()
        .manage(state)
        .invoke_handler(tauri::generate_handler![guest_session])
        .build(mock_context(noop_assets()))
        .unwrap();
    let view = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
        .build()
        .unwrap();
    let invoke = |request: Value| {
        let response = get_ipc_response(
            &view,
            tauri::webview::InvokeRequest {
                cmd: "guest_session".into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: "http://tauri.localhost".parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(
                    json!({"source":server.source,"request":request}),
                ),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.to_owned(),
            },
        )
        .map(|r| r.deserialize::<Value>().unwrap());
        assert!(!format!("{response:?}").contains(FIXTURE));
        response
    };
    let before = crate::server_sources::tests::tree_snapshot(dir.path());
    install_audit();
    let old = log::max_level();
    log::set_max_level(log::LevelFilter::Debug);
    let request = json!({"action":"login","playerName":"Guest_7","requestId":"scope-a"});
    let expires = now() + 120;
    let mut body = session();
    body["expiresAt"] = json!(expires);
    body["subjectId"] = json!(FIXTURE);
    body["scopes"] = json!([FIXTURE]);
    server.config().body = body.to_string();
    let expected = json!({"status":"signedIn","playerName":"Guest_7","expiresAt":expires});
    assert_eq!(invoke(request.clone()).unwrap(), expected);
    assert_eq!(invoke(json!({"action":"status"})).unwrap(), expected);
    assert!(matches!(
        server.call(&fresh(dir.path()), Action::Status),
        Ok(Summary::SignedOut)
    ));
    assert_eq!(
        invoke(json!({"action":"logout"})).unwrap(),
        json!({"status":"loggedOut"})
    );
    server.config().post = 403;
    assert_eq!(invoke(request).unwrap_err(), json!("rejected"));
    log::set_max_level(old);
    assert!(LOGS.load(SeqCst) > 0 && !LEAK.load(SeqCst));
    assert_eq!(server.posts(), 2);
    assert_eq!(server.deletes(), 1);
    assert!(before == crate::server_sources::tests::tree_snapshot(dir.path()));
}

#[test]
fn unconfirmed_mismatched_policy_and_corrupt_store_send_zero_logins() {
    let dir = tempfile::tempdir().unwrap();
    let state = fresh(dir.path());
    let server = Mock::start();
    assert_eq!(server.call(&state, login()).unwrap_err(), Failure::Source);
    assert_eq!(server.wire.gets.load(SeqCst), 0);
    server.trust(&state);
    let mut wrong = server.source.clone();
    wrong.server_id = OTHER.into();
    assert_eq!(
        execute(&state, wrong, login()).unwrap_err(),
        Failure::Identity
    );
    for origin in [
        "http://outside.invalid",
        "http://localhost",
        "https://host.invalid/x",
        "https://user@host.invalid",
    ] {
        let source = TrustedServerSource {
            origin: origin.into(),
            server_id: ID.into(),
        };
        assert_eq!(
            execute(&state, source, login()).unwrap_err(),
            Failure::Source
        );
    }
    let bad_name = Action::Login {
        player_name: " Bad ".into(),
        request_id: "scope-a".into(),
    };
    assert_eq!(server.call(&state, bad_name).unwrap_err(), Failure::Name);
    for offline in ["invite", "allowlist", "disabled"] {
        server.config().descriptor["admission"]["offline"] = json!(offline);
        assert_eq!(server.call(&state, login()).unwrap_err(), Failure::Policy);
    }
    server
        .config()
        .descriptor
        .as_object_mut()
        .unwrap()
        .remove("admission");
    assert!(server.call(&state, login()).is_err());
    server.config().descriptor["capabilities"] = json!([]);
    assert_eq!(
        server.call(&state, login()).unwrap_err(),
        Failure::Unavailable
    );
    server.config().descriptor = descriptor();
    server.config().descriptor["serverId"] = json!(OTHER);
    assert_eq!(server.call(&state, login()).unwrap_err(), Failure::Identity);
    server.config().descriptor = descriptor();
    let path = dir.path().join("trusted-server-sources.json");
    std::fs::write(&path, b"{").unwrap();
    assert_eq!(server.call(&state, login()).unwrap_err(), Failure::Source);
    assert_eq!(std::fs::read(path).unwrap(), b"{");
    assert_eq!(server.posts(), 0);
}

#[test]
fn same_id_isolated_replacement_and_capability_loss_never_receive_bearer() {
    let dir = tempfile::tempdir().unwrap();
    let state = fresh(dir.path());
    let a = Mock::start();
    let b = Mock::start();
    a.trust(&state);
    b.trust(&state);
    a.call(&state, login()).unwrap();
    assert!(matches!(
        b.call(&state, Action::Logout),
        Ok(Summary::SignedOut)
    ));
    b.call(&state, login()).unwrap();
    a.config().descriptor["serverId"] = json!(OTHER);
    assert!(matches!(
        a.call(&state, Action::Logout),
        Ok(Summary::LogoutUnconfirmed)
    ));
    assert!(matches!(
        b.call(&state, Action::Status),
        Ok(Summary::SignedIn { .. })
    ));
    b.config().descriptor["admission"]["offline"] = json!("invite");
    assert!(matches!(
        b.call(&state, Action::Logout),
        Ok(Summary::LogoutUnconfirmed)
    ));
    a.config().descriptor = descriptor();
    a.call(&state, login()).unwrap();
    a.config().descriptor["serverId"] = json!(OTHER);
    assert_eq!(a.detect(&state)["error"]["code"], "identityMismatch");
    assert!(matches!(
        a.call(&state, Action::Status),
        Ok(Summary::SignedOut)
    ));
    b.config().descriptor = descriptor();
    b.call(&state, login()).unwrap();
    b.config()
        .descriptor
        .as_object_mut()
        .unwrap()
        .remove("admission");
    b.config().descriptor["capabilities"] = json!([]);
    assert_eq!(b.detect(&state)["status"], "found");
    assert!(matches!(
        b.call(&state, Action::Status),
        Ok(Summary::SignedOut)
    ));
    assert_eq!(a.deletes() + b.deletes(), 0);
}

#[test]
fn rejects_malformed_expired_oversized_redirected_or_dropped_responses() {
    let dir = tempfile::tempdir().unwrap();
    let state = fresh(dir.path());
    let server = Mock::start();
    server.trust(&state);
    let mut bodies = vec![" ".repeat(16385), "[]".into(), format!("{{bad-{FIXTURE}")];
    for key in ["sessionToken", "subjectId", "scopes", "expiresAt"] {
        let mut v = session();
        v.as_object_mut().unwrap().remove(key);
        bodies.push(v.to_string());
    }
    for (key, value) in [
        ("sessionToken", json!("")),
        ("sessionToken", json!("x\r\ny")),
        ("sessionToken", json!("a".repeat(2049))),
        ("subjectId", json!("   ")),
        ("subjectId", json!("x".repeat(129))),
        ("scopes", json!("join")),
        ("scopes", json!(["join", "join"])),
        ("scopes", json!([" "])),
        ("expiresAt", json!(now())),
        ("expiresAt", json!(now() + 3600)),
        ("expiresAt", json!(-1)),
    ] {
        let mut v = session();
        v[key] = value;
        bodies.push(v.to_string());
    }
    for body in bodies {
        server.config().body = body;
        assert_eq!(server.call(&state, login()).unwrap_err(), Failure::Invalid);
    }
    server.config().body = session().to_string();
    server.config().mime = "text/html";
    assert_eq!(server.call(&state, login()).unwrap_err(), Failure::Invalid);
    server.config().mime = "application/json";
    for (status, err) in [
        (307, Failure::Invalid),
        (403, Failure::Rejected),
        (0, Failure::Network),
    ] {
        server.config().post = status;
        let before = server.posts();
        assert_eq!(server.call(&state, login()).unwrap_err(), err);
        assert_eq!(server.posts(), before + 1);
    }
    assert!(matches!(
        server.call(&state, Action::Status),
        Ok(Summary::SignedOut)
    ));
}

#[test]
fn logout_immediately_clears_and_only_204_confirms() {
    let dir = tempfile::tempdir().unwrap();
    let state = fresh(dir.path());
    let server = Mock::start();
    server.trust(&state);
    server.config().post = 201;
    for status in [200, 307, 403, 0] {
        server.call(&state, login()).unwrap();
        server.config().delete = status;
        let pending = server.pause(&state, "DELETE", Action::Logout);
        assert!(matches!(
            server.call(&state, Action::Status),
            Ok(Summary::SigningOut)
        ));
        assert!(matches!(
            server.call(&state, Action::Logout),
            Ok(Summary::SigningOut)
        ));
        assert!(matches!(
            server.resume(pending),
            Ok(Summary::LogoutUnconfirmed)
        ));
        assert!(matches!(
            server.call(&state, Action::Status),
            Ok(Summary::LogoutUnconfirmed)
        ));
    }
    assert_eq!(server.deletes(), 4);
    server.call(&state, login()).unwrap();
    let source = server.source.clone();
    drop(server);
    assert!(matches!(
        execute(&state, source, Action::Logout),
        Ok(Summary::LogoutUnconfirmed)
    ));
}

#[test]
fn elapsed_monotonic_lifetime_cannot_be_extended_by_a_wall_clock_rollback() {
    let dir = tempfile::tempdir().unwrap();
    let state = fresh(dir.path());
    let server = Mock::start();
    server.trust(&state);
    server.call(&state, login()).unwrap();
    {
        let mut entries = state.guest_sessions.lock().unwrap();
        let entry = entries.get_mut(&server.source.origin).unwrap();
        let Phase::Active { credential, .. } = &mut entry.phase else {
            panic!("missing test credential");
        };
        assert!(credential.expires_at > now());
        credential.deadline = Instant::now();
    }
    assert!(matches!(
        server.call(&state, Action::Logout),
        Ok(Summary::Expired)
    ));
    assert_eq!(server.deletes(), 0);
}

#[test]
fn expiry_at_unix_boundary_drops_local_access_without_delete() {
    let dir = tempfile::tempdir().unwrap();
    let state = fresh(dir.path());
    let server = Mock::start();
    server.trust(&state);
    let mut body = session();
    let end = now() + 2;
    body["expiresAt"] = json!(end);
    server.config().body = body.to_string();
    server.call(&state, login()).unwrap();
    wait_for(|| {
        matches!(
            state
                .guest_sessions
                .lock()
                .unwrap()
                .get(&server.source.origin)
                .map(|e| &e.phase),
            Some(Phase::Expired)
        )
    });
    assert!(now() >= end);
    assert!(matches!(
        server.call(&state, Action::Status),
        Ok(Summary::Expired)
    ));
    assert!(matches!(
        server.call(&state, Action::Logout),
        Ok(Summary::Expired)
    ));
    assert_eq!(server.deletes(), 0);
}

#[test]
fn revoke_during_discovery_or_post_prevents_late_activation() {
    let dir = tempfile::tempdir().unwrap();
    let state = fresh(dir.path());
    let server = Mock::start();
    for method in ["GET", "POST"] {
        server.trust(&state);
        let pending = server.pause(&state, method, login());
        assert!(matches!(
            server.call(&state, Action::Status),
            Ok(Summary::SigningIn)
        ));
        assert_eq!(server.call(&state, login()).unwrap_err(), Failure::Busy);
        assert!(revoke_with_state(&state, server.source.origin.clone()).unwrap());
        assert!(server.resume(pending).is_err());
        assert_eq!(server.posts(), usize::from(method == "POST"));
        assert_eq!(
            server.call(&state, Action::Status).unwrap_err(),
            Failure::Source
        );
    }
    server.trust(&state);
    assert!(matches!(
        server.call(&state, Action::Status),
        Ok(Summary::SignedOut)
    ));
}

#[test]
fn scope_cancellation_and_network_slots_are_independent() {
    let dir = tempfile::tempdir().unwrap();
    let state = fresh(dir.path());
    let server = Mock::start();
    server.trust(&state);
    let pending = server.pause(&state, "POST", login());
    let cancel = |s: &str| {
        server.call(
            &state,
            Action::Cancel {
                request_id: s.into(),
            },
        )
    };
    assert!(matches!(cancel("old"), Ok(Summary::SigningIn)));
    assert!(matches!(cancel("scope-a"), Ok(Summary::SignedOut)));
    assert_eq!(
        server.call(&state, login()).unwrap_err(),
        Failure::Cancelled
    );
    assert!(matches!(cancel("early"), Ok(Summary::SignedOut)));
    let another = |id: &str| Action::Login {
        player_name: "Guest_7".into(),
        request_id: id.into(),
    };
    assert_eq!(
        server.call(&state, another("early")).unwrap_err(),
        Failure::Cancelled
    );
    let held = state
        .guest_sessions
        .permits
        .try_acquire_many((transport::MAX_IN_FLIGHT - 1) as u32)
        .unwrap();
    assert_eq!(
        server.call(&state, another("new")).unwrap_err(),
        Failure::Busy
    );
    drop(held);
    assert_eq!(server.resume(pending).unwrap_err(), Failure::Cancelled);
    assert!(matches!(
        server.call(&state, Action::Status),
        Ok(Summary::SignedOut)
    ));
    assert_eq!(server.posts(), 1);
}

#[test]
fn timeout_drops_late_body_and_releases_slot() {
    let dir = tempfile::tempdir().unwrap();
    let state = fresh(dir.path());
    let server = Mock::start();
    server.trust(&state);
    let pending = server.pause(&state, "POST", login());
    wait_for(|| pending.is_finished());
    assert_eq!(server.resume(pending).unwrap_err(), Failure::Network);
    assert_eq!(
        state.guest_sessions.permits.available_permits(),
        transport::MAX_IN_FLIGHT
    );
    assert!(matches!(
        server.call(&state, Action::Status),
        Ok(Summary::SignedOut)
    ));
    assert_eq!(server.posts(), 1);
}

#[test]
fn cancel_during_delivery_and_revoke_after_success_clear_only_their_source() {
    let dir = tempfile::tempdir().unwrap();
    let state = fresh(dir.path());
    let a = Mock::start();
    let b = Mock::start();
    a.trust(&state);
    b.trust(&state);
    a.call(&state, login()).unwrap();
    b.call(&state, login()).unwrap();
    assert!(matches!(
        a.call(
            &state,
            Action::Cancel {
                request_id: "scope-a".into()
            }
        ),
        Ok(Summary::SignedOut)
    ));
    assert!(matches!(
        b.call(&state, Action::Status),
        Ok(Summary::SignedIn { .. })
    ));
    assert!(revoke_with_state(&state, b.source.origin.clone()).unwrap());
    b.trust(&state);
    assert!(matches!(
        b.call(&state, Action::Status),
        Ok(Summary::SignedOut)
    ));
    assert_eq!(a.deletes() + b.deletes(), 0);
}
