//! Build mossbridge-server offline, set MOSS_PLAYER_SERVICE_BIN to the binary,
//! then run cargo test --offline --locked -p mossbridge-app --lib
//! guest_sessions::tests::real_service:: -- --ignored --test-threads=1
use super::*;
use crate::server_sources::tests::tree_snapshot;
use reqwest::blocking::Client;
use std::{
    fs,
    path::Path,
    process::{Child, Command, Stdio},
    sync::mpsc,
};

// The test thread owns all temporary directories and child guards; a stuck
// operation cannot stop it from dropping them on a hard deadline.
pub(super) fn bounded<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    let (tx, rx) = mpsc::channel();
    let worker = thread::spawn(move || {
        let _ = tx.send(work());
    });
    let result = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("loopback operation failed or exceeded its deadline");
    worker.join().unwrap();
    result
}

pub(super) struct Process {
    child: Child,
    origin: String,
    output: Option<thread::JoinHandle<bool>>,
}
impl Drop for Process {
    fn drop(&mut self) {
        let running = matches!(self.child.try_wait(), Ok(None));
        if running {
            let _ = self.child.kill();
        }
        let reaped = self.child.wait().is_ok();
        let clean = self.output.take().is_none_or(|t| t.join().unwrap_or(false));
        let mut errors = Vec::new();
        let quiet = self
            .child
            .stderr
            .take()
            .is_some_and(|s| s.take(1).read_to_end(&mut errors).is_ok() && errors.is_empty());
        if !thread::panicking() {
            assert!(
                running && reaped && clean && quiet,
                "unexpected player service output or exit"
            );
        }
    }
}
impl Process {
    pub(super) fn start(dir: &Path, id: &str, port: u16, guest: bool) -> Self {
        let exe = std::env::var_os("MOSS_PLAYER_SERVICE_BIN")
            .expect("set MOSS_PLAYER_SERVICE_BIN to the offline build");
        let mut cmd = Command::new(fs::canonicalize(exe).expect("missing player service build"));
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000);
        }
        cmd.current_dir(dir)
            .env_remove("MOSSBRIDGE_ACCESS_KEY")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .args([
                "serve",
                "--bind",
                "127.0.0.1",
                "--port",
                &port.to_string(),
                "--server-id",
                id,
            ]);
        if guest {
            cmd.arg("--experimental-guest-sessions").arg(dir);
        } else {
            cmd.args(["--root", "publish", "--accounts-dir", "v1"]);
        }
        let mut service = Self {
            child: cmd.spawn().expect("start player service"),
            origin: String::new(),
            output: None,
        };
        let stdout = service.child.stdout.take().unwrap();
        let (ready, rx) = mpsc::channel();
        service.output = Some(thread::spawn(move || {
            let mut reader = BufReader::new(stdout.take(16 * 1024));
            let mut line = String::new();
            if reader.read_line(&mut line).is_err() {
                return false;
            }
            let prefix = if guest {
                "guest loopback "
            } else {
                "serving Synthetic 1 on "
            };
            let Some(url) = line.trim().strip_prefix(prefix) else {
                return false;
            };
            let Some(port) = url
                .strip_prefix("http://127.0.0.1:")
                .and_then(|s| s.parse::<u16>().ok())
                .filter(|p| *p > 0)
            else {
                return false;
            };
            let _ = ready.send(port);
            let mut tail = Vec::new();
            reader.read_to_end(&mut tail).is_ok()
                && (!guest || tail.is_empty())
                && reader.get_ref().limit() > 0
        }));
        let actual = rx
            .recv_timeout(LIMIT)
            .expect("player service did not announce a loopback port");
        assert!(port == 0 || actual == port);
        service.origin = format!("http://127.0.0.1:{actual}");
        service
    }
    fn source(&self) -> TrustedServerSource {
        TrustedServerSource {
            origin: self.origin.clone(),
            server_id: ID.into(),
        }
    }
    pub(super) fn port(&self) -> u16 {
        self.origin.rsplit(':').next().unwrap().parse().unwrap()
    }
}
pub(super) fn fixture(id: &str, ttl: u64) -> tempfile::TempDir {
    let dir = tempfile::Builder::new()
        .prefix("moss-guest-")
        .tempdir()
        .unwrap();
    let policy = json!({
        "serverId": id, "reservedNames": ["Registered"],
        "restrictedNames": ["Blocked"], "ttlSeconds": ttl,
    });
    fs::write(dir.path().join("guest-policy.json"), policy.to_string()).unwrap();
    dir
}
fn trust(state: &AppState, source: &TrustedServerSource, enabled: bool) {
    tauri::async_runtime::block_on(async {
        let result = discover_with_state(state.clone(), source.origin.clone(), None)
            .await
            .unwrap();
        let wire = serde_json::to_value(result).unwrap();
        assert_eq!(wire["status"], "found");
        assert_eq!(wire["origin"], source.origin);
        let descriptor = &wire["descriptor"];
        assert_eq!(descriptor["serverId"], source.server_id);
        if enabled {
            assert_eq!(descriptor["capabilities"], json!(["sessions"]));
            assert_eq!(
                descriptor["admission"],
                json!({"offline":"open","official":"disabled"})
            );
        } else {
            assert_eq!(descriptor["capabilities"], json!([]));
            assert!(descriptor.get("admission").is_none());
        }
        let saved = remember_with_state(
            state.clone(),
            source.origin.clone(),
            source.server_id.clone(),
            wire["confirmationToken"].as_str().unwrap().into(),
        )
        .await
        .unwrap();
        assert_eq!(&saved, source);
    });
}
fn client() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .timeout(Duration::from_secs(4))
        .build()
        .unwrap()
}
fn post(origin: &str, name: &str, expected: u16) -> Value {
    let response = client()
        .post(format!("{origin}/v2/sessions"))
        .json(&json!({"method":"guest","playerName":name}))
        .send()
        .unwrap();
    assert_eq!(response.status().as_u16(), expected);
    assert_eq!(response.headers()["cache-control"], "no-store");
    let value: Value = response.json().unwrap();
    if expected == 200 {
        assert_eq!(value.as_object().unwrap().len(), 4);
        let hex = |s: &str| {
            s.bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        };
        let token = value["sessionToken"].as_str().unwrap();
        let subject = value["subjectId"]
            .as_str()
            .unwrap()
            .strip_prefix("guest:")
            .unwrap();
        assert!(token.len() == 64 && hex(token) && subject.len() == 32 && hex(subject));
        assert!(value["scopes"] == json!([]));
    } else {
        let code = match expected {
            403 => "access_denied",
            409 => "name_conflict",
            429 => "rate_limited",
            503 => "unavailable",
            _ => panic!("unexpected status"),
        };
        assert!(value["error"]["code"] == code && !value.to_string().contains(name));
    }
    value
}
fn delete(origin: &str, token: Option<&str>, expected: u16) {
    let mut request = client().delete(format!("{origin}/v2/sessions/current"));
    if let Some(value) = token {
        request = request.bearer_auth(value);
    }
    let response = request.send().unwrap();
    assert_eq!(response.status().as_u16(), expected);
    assert_eq!(response.headers()["cache-control"], "no-store");
    if expected == 204 {
        assert!(response.bytes().unwrap().is_empty());
    } else {
        let body: Value = response.json().unwrap();
        assert!(body["error"]["code"] == "session_required");
    }
}

#[test]
#[ignore = "requires MOSS_PLAYER_SERVICE_BIN and explicit real loopback opt-in"]
fn launcher_ipc_and_v1_isolation() {
    use tauri::test::{INVOKE_KEY, get_ipc_response, mock_builder, mock_context, noop_assets};
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    fs::create_dir_all(path.join("publish")).unwrap();
    fs::create_dir_all(path.join("v1/skins")).unwrap();
    let manifest = json!({
        "schemaVersion": 1, "name": "Synthetic", "packVersion": "1",
        "revision": "b".repeat(64), "server": "game.invalid:25565", "files": [],
    });
    fs::write(path.join("publish/manifest.json"), manifest.to_string()).unwrap();
    fs::write(
        path.join("v1/accounts.json"),
        br#"{"schemaVersion":2,"accounts":[],"invites":[]}"#,
    )
    .unwrap();
    fs::write(path.join("v1/accounts.lock"), b"").unwrap();
    let state = fresh(path);
    fs::create_dir_all(path.join("minecraft/saves/sample")).unwrap();
    fs::write(
        path.join("minecraft/saves/sample/level.dat"),
        b"synthetic world",
    )
    .unwrap();
    fs::write(path.join("minecraft/options.txt"), b"fixture").unwrap();
    let before = tree_snapshot(path);
    let dir = fixture(ID, 600);
    let policy_before = tree_snapshot(dir.path());
    let legacy = Process::start(path, ID, 0, false);
    let server = Process::start(dir.path(), ID, 0, true);
    let (old, source) = (legacy.source(), server.source());
    let expected_store = json!({"version":1,"sources":[old,source]});
    bounded(move || {
        trust(&state, &old, false);
        let count = transport::LOGIN_SENDS.get();
        assert_eq!(
            execute(&state, old.clone(), login()).unwrap_err(),
            Failure::Unavailable
        );
        assert_eq!(transport::LOGIN_SENDS.get(), count);
        assert_eq!(
            client()
                .get(format!("{}/v1/accounts/me", old.origin))
                .send()
                .unwrap()
                .status()
                .as_u16(),
            401
        );
        assert_eq!(
            execute(&state, source.clone(), login()).unwrap_err(),
            Failure::Source
        );
        assert_eq!(transport::LOGIN_SENDS.get(), count);
        trust(&state, &source, true);
        let app = mock_builder()
            .manage(state.clone())
            .invoke_handler(tauri::generate_handler![guest_session])
            .build(mock_context(noop_assets()))
            .unwrap();
        let view = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let invoke = |request: Value| {
            get_ipc_response(
                &view,
                tauri::webview::InvokeRequest {
                    cmd: "guest_session".into(),
                    callback: tauri::ipc::CallbackFn(0),
                    error: tauri::ipc::CallbackFn(1),
                    url: "http://tauri.localhost".parse().unwrap(),
                    body: tauri::ipc::InvokeBody::Json(json!({"source":source,"request":request})),
                    headers: Default::default(),
                    invoke_key: INVOKE_KEY.into(),
                },
            )
            .map(|r| r.deserialize::<Value>().unwrap())
        };
        for id in ["first", "second"] {
            let result = invoke(json!({"action":"login","requestId":id,"playerName":"Guest_7"}))
                .unwrap_or_else(|_| panic!("real guest login failed"));
            let end = result["expiresAt"].as_u64().unwrap();
            assert!(end > now() && end <= now() + 600);
            assert!(result == json!({"status":"signedIn","playerName":"Guest_7","expiresAt":end}));
            assert!(invoke(json!({"action":"status"})).is_ok_and(|v| v == result));
            if id == "first" {
                assert!(
                    invoke(json!({"action":"logout"}))
                        .is_ok_and(|v| v == json!({"status":"loggedOut"}))
                );
            }
        }
        assert!(revoke_with_state(&state, source.origin.clone()).unwrap());
        assert!(invoke(json!({"action":"status"})).is_err_and(|v| v == "source"));
        trust(&state, &source, true);
        assert!(
            invoke(json!({"action":"status"})).is_ok_and(|v| v == json!({"status":"signedOut"}))
        );
        post(&source.origin, "gUEST_7", 409); // local revocation did not silently call DELETE
    });
    drop(server);
    drop(legacy);
    let mut after = tree_snapshot(path);
    let store = after
        .remove(Path::new("trusted-server-sources.json"))
        .unwrap();
    assert!(serde_json::from_slice::<Value>(&store).is_ok_and(|v| v == expected_store));
    assert!(before == after && policy_before == tree_snapshot(dir.path()));
}

#[test]
#[ignore = "requires MOSS_PLAYER_SERVICE_BIN and explicit real loopback opt-in"]
fn concurrent_names_capacity_and_expiry() {
    let dir = fixture(ID, 600);
    let server = Process::start(dir.path(), ID, 0, true);
    let origin = server.origin.clone();
    bounded(move || {
        delete(&origin, None, 401);
        delete(&origin, Some(&"0".repeat(64)), 401);
        post(&origin, "REGISTERED", 403);
        post(&origin, "blocked", 403);
        let race = |name: &str| {
            client()
                .post(format!("{origin}/v2/sessions"))
                .json(&json!({"method":"guest","playerName":name}))
                .send()
                .unwrap()
                .status()
                .as_u16()
        };
        let mut results = thread::scope(|scope| {
            let a = scope.spawn(|| race("Same_Name"));
            let b = scope.spawn(|| race("same_name"));
            [a.join().unwrap(), b.join().unwrap()]
        });
        results.sort();
        assert_eq!(results, [200, 409]);
        let issued = post(&origin, "Second", 200);
        let key = issued["sessionToken"].as_str().unwrap();
        for n in 2..32 {
            post(&origin, &format!("Fill_{n}"), 200);
        }
        post(&origin, "AtCapacity", 429);
        delete(&origin, Some(key), 204);
        delete(&origin, Some(key), 401);
        post(&origin, "SECOND", 200);
        post(&origin, "Same_Name", 409);
        assert_eq!(
            client()
                .get(format!("{origin}/v1/accounts/me"))
                .send()
                .unwrap()
                .status()
                .as_u16(),
            404
        );
        assert_eq!(
            client()
                .get(format!("{origin}/v1/packs"))
                .send()
                .unwrap()
                .status()
                .as_u16(),
            404
        );
    });
    let short = fixture(ID, 2);
    let service = Process::start(short.path(), ID, 0, true);
    let origin = service.origin.clone();
    bounded(move || {
        let issue = post(&origin, "Ephemeral", 200);
        let end = issue["expiresAt"].as_u64().unwrap();
        wait_for(|| now() >= end);
        delete(&origin, issue["sessionToken"].as_str(), 401);
        post(&origin, "EPHEMERAL", 200);
    });
}

#[test]
#[ignore = "requires MOSS_PLAYER_SERVICE_BIN and explicit real loopback opt-in"]
fn restart_multiple_origins_and_replacement_identity() {
    let root = tempfile::tempdir().unwrap();
    let state = fresh(root.path());
    let dir = fixture(ID, 600);
    let other = fixture(ID, 600);
    let replacement = fixture(OTHER, 600);
    let first = Process::start(dir.path(), ID, 0, true);
    let second = Process::start(other.path(), ID, 0, true);
    let port = first.port();
    let a = first.source();
    let b = second.source();
    let (state, a, b, issue) = bounded(move || {
        trust(&state, &a, true);
        trust(&state, &b, true);
        assert!(matches!(
            execute(&state, a.clone(), login()),
            Ok(Summary::SignedIn { .. })
        ));
        assert!(matches!(
            execute(&state, b.clone(), login()),
            Ok(Summary::SignedIn { .. })
        ));
        let issue = post(&a.origin, "Restart", 200);
        (state, a, b, issue)
    });
    drop(first);
    let restarted = Process::start(dir.path(), ID, port, true);
    let (state, a, b) = bounded(move || {
        delete(&a.origin, issue["sessionToken"].as_str(), 401);
        assert!(matches!(
            execute(&state, a.clone(), Action::Logout),
            Ok(Summary::LogoutUnconfirmed)
        ));
        assert!(matches!(
            execute(&state, a.clone(), login()),
            Ok(Summary::SignedIn { .. })
        ));
        assert!(matches!(
            execute(&state, b.clone(), Action::Status),
            Ok(Summary::SignedIn { .. })
        ));
        (state, a, b)
    });
    drop(restarted);
    let _new = Process::start(replacement.path(), OTHER, port, true);
    bounded(move || {
        let deletes = transport::LOGOUT_SENDS.get();
        assert!(matches!(
            execute(&state, a.clone(), Action::Logout),
            Ok(Summary::LogoutUnconfirmed)
        ));
        assert_eq!(transport::LOGOUT_SENDS.get(), deletes);
        let sends = transport::LOGIN_SENDS.get();
        assert_eq!(
            execute(&state, a.clone(), login()).unwrap_err(),
            Failure::Identity
        );
        assert_eq!(transport::LOGIN_SENDS.get(), sends);
        assert_eq!(
            trusted_server_id(&state, &a.origin).unwrap().as_deref(),
            Some(ID)
        );
        assert!(matches!(
            execute(&state, b, Action::Logout),
            Ok(Summary::LoggedOut)
        ));
        assert_eq!(transport::LOGOUT_SENDS.get(), deletes + 1);
    });
}

#[test]
#[ignore = "requires explicit ML-L7 isolated loopback process"]
fn release_bytes_channel_isolation_logout_and_read_only_plan() {
    use sha2::{Digest, Sha256};
    let dir = fixture(ID, 600);
    let bytes = release_tests::data(dir.path(), false);
    let secret = fs::read(dir.path().join("release-alt.json")).unwrap();
    let registry = tree_snapshot(dir.path());
    let backend = Process::start(dir.path(), ID, 0, true);
    let root = tempfile::tempdir().unwrap();
    let state = fresh(root.path());
    let id = release_tests::target(&state);
    let source = TrustedServerSource {
        origin: backend.origin.clone(),
        server_id: ID.into(),
    };
    let path = root.path().to_path_buf();
    bounded(move || {
        let origin = &source.origin;
        let wire = serde_json::to_value(
            tauri::async_runtime::block_on(discover_with_state(
                state.clone(),
                origin.clone(),
                None,
            ))
            .unwrap(),
        )
        .unwrap();
        assert!(wire["descriptor"]["capabilities"] == json!(["sessions", "releases"]));
        tauri::async_runtime::block_on(remember_with_state(
            state.clone(),
            origin.clone(),
            ID.into(),
            wire["confirmationToken"].as_str().unwrap().into(),
        ))
        .unwrap();
        let before = tree_snapshot(&path);
        let call = |action| execute(&state, source.clone(), action);
        let summary = serde_json::to_value(call(login()).unwrap()).unwrap();
        assert!(summary.get("presentationGeneration").is_none());
        let sel = release_tests::selection(&id, summary["releaseGeneration"].as_str().unwrap());
        assert!(presentation::read(&state, &source, &sel.generation, "old".into()).is_err());
        let result = releases::preview(&state, &source, &sel)
            .unwrap_or_else(|_| panic!("HTTP release preview"));
        release_tests::check(serde_json::to_value(result).unwrap());
        assert!(matches!(call(Action::Logout), Ok(Summary::LoggedOut)));
        assert!(releases::preview(&state, &source, &sel).is_err());
        let session: Value = client()
            .post(format!("{origin}/v2/sessions"))
            .json(&json!({"method":"guest","playerName":"Other"}))
            .send()
            .unwrap()
            .json()
            .unwrap();
        assert!(session["scopes"] == json!(["release:read"]));
        let key = session["sessionToken"].as_str().unwrap();
        let get = |path: &str| {
            client()
                .get(format!("{origin}/v2/{path}"))
                .bearer_auth(key)
                .send()
                .unwrap()
        };
        let revision = hex::encode(Sha256::digest(&bytes));
        let route = format!("releases/{revision}");
        let channel = get("channels/stable");
        assert_eq!(channel.headers()["cache-control"], "private, no-store");
        assert!(
            channel.json::<Value>().unwrap()
                == json!({"active":{"channel":"stable","revision":revision},"staged":null,"running":null,"maintenance":true,"observedAt":null})
        );
        let response = get(&route);
        assert_eq!(response.headers()["cache-control"], "private, no-store");
        assert!(response.bytes().unwrap().as_ref() == bytes);
        assert_eq!(get("channels/beta").status(), 404);
        assert_eq!(
            get(&format!("releases/{}", hex::encode(Sha256::digest(secret)))).status(),
            404
        );
        delete(origin, Some(key), 204);
        assert_eq!(get(&route).status(), 401);
        assert!(before == tree_snapshot(&path));
    });
    assert!(registry == tree_snapshot(dir.path()));
}
