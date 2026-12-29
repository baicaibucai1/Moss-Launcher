//! Run explicitly with the command in tools/player-https-test/README.md.
mod fixture;
use super::real_service::{Process, bounded, fixture as policy};
use super::*;
use crate::server_sources::tests::tree_snapshot;
use fixture::{Control, Front};
use std::{fs, path::Path};
use tauri::test::{
    INVOKE_KEY, MockRuntime, get_ipc_response, mock_builder, mock_context, noop_assets,
};

struct Ipc {
    view: tauri::WebviewWindow<MockRuntime>,
    _app: tauri::App<MockRuntime>,
}
impl Ipc {
    fn new(state: AppState) -> Self {
        let app = mock_builder()
            .manage(state)
            .invoke_handler(tauri::generate_handler![
                crate::server_discovery::discover_moss_server,
                crate::server_sources::remember_trusted_server_source,
                guest_session,
                crate::guest_sessions::presentation::guest_presentation,
                crate::guest_sessions::releases::preview_guest_release,
                crate::guest_sessions::releases::release_targets
            ])
            .build(mock_context(noop_assets()))
            .unwrap();
        let view = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        Self { view, _app: app }
    }
    fn call(&self, cmd: &str, body: Value) -> Result<Value, Value> {
        get_ipc_response(
            &self.view,
            tauri::webview::InvokeRequest {
                cmd: cmd.into(),
                callback: tauri::ipc::CallbackFn(0),
                error: tauri::ipc::CallbackFn(1),
                url: "http://tauri.localhost".parse().unwrap(),
                body: tauri::ipc::InvokeBody::Json(body),
                headers: Default::default(),
                invoke_key: INVOKE_KEY.into(),
            },
        )
        .map(|body| body.deserialize::<Value>().unwrap())
    }
    fn discover(&self, origin: &str) -> Value {
        self.call(
            "discover_moss_server",
            json!({"origin":origin,"expectedServerId":null}),
        )
        .unwrap_or_else(|_| panic!("discovery IPC failed"))
    }
    fn confirm(&self, origin: &str) {
        self.confirm_capabilities(origin, json!(["sessions"]));
    }
    fn confirm_capabilities(&self, origin: &str, capabilities: Value) {
        let result = self.discover(origin);
        assert!(
            result["status"] == "found" && result["origin"] == origin,
            "expected HTTPS descriptor"
        );
        assert!(
            result["descriptor"]["serverId"] == ID
                && result["descriptor"]["capabilities"] == capabilities
        );
        let saved=self.call("remember_trusted_server_source",json!({"origin":origin,"expectedServerId":ID,"confirmationToken":result["confirmationToken"]}));
        assert!(
            saved.is_ok_and(|v| v == json!({"origin":origin,"serverId":ID})),
            "explicit source confirmation"
        );
    }
    fn session(&self, origin: &str, action: &str) -> Result<Value, Value> {
        let request = match action {
            "login" | "blocked" => {
                json!({"action":"login","requestId":"https-test","playerName":if action=="blocked"{"Blocked"}else{"Guest_7"}})
            }
            other => json!({"action":other}),
        };
        self.call(
            "guest_session",
            json!({"source":{"origin":origin,"serverId":ID},"request":request}),
        )
    }
    fn presentation(&self, origin: &str, generation: &str) -> Result<Value, Value> {
        self.call(
            "guest_presentation",
            json!({
                "source":{"origin":origin,"serverId":ID},
                "generation": generation,
                "requestId": "read-test"
            }),
        )
    }
    fn preview(
        &self,
        origin: &str,
        generation: &str,
        id: &str,
        channel: &str,
    ) -> Result<Value, Value> {
        self.call(
            "preview_guest_release",
            json!({"source":{"origin":origin,"serverId":ID},"selection":{
                "generation":generation,"requestId":"compare","instanceId":id,"channel":channel
            }}),
        )
    }
    fn signed_in(&self, origin: &str, action: &str) {
        let result = self
            .session(origin, action)
            .unwrap_or_else(|_| panic!("expected signed-in IPC summary"));
        let end = result["expiresAt"].as_u64().unwrap();
        assert!(end > now() && end <= now() + 600);
        // Check the entire IPC object, without printing its contents on failure.
        assert!(result == json!({"status":"signedIn","playerName":"Guest_7","expiresAt":end}));
    }
    fn logout(&self, origin: &str, status: &str) {
        assert!(
            self.session(origin, "logout")
                .is_ok_and(|v| v == json!({"status":status}))
        );
    }
}

fn setup(path: &Path, https: transport::TestHttps) -> AppState {
    let mut state = fresh(path);
    Arc::get_mut(&mut state.guest_sessions).unwrap().https = Some(https);
    state
}

#[test]
#[ignore = "requires explicit ML-L5 HTTPS opt-in, player binary, OpenSSL and Python"]
fn https_ipc_roundtrip_and_redirects() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let dir = policy(ID, 600);
    let backend = Process::start(dir.path(), ID, 0, true);
    let mut clients = transport::TestHttps::default();
    let (_front, mut ctl) = Front::start(backend.port(), &mut clients);
    let state = setup(path, clients);
    fs::create_dir_all(path.join("minecraft/saves/demo")).unwrap();
    fs::write(
        path.join("minecraft/saves/demo/level.dat"),
        b"synthetic world",
    )
    .unwrap();
    fs::write(path.join("minecraft/options.txt"), b"synthetic settings").unwrap();
    fs::create_dir_all(path.join("v1/skins")).unwrap();
    fs::write(
        path.join("v1/accounts.json"),
        br#"{"schemaVersion":2,"accounts":[],"invites":[]}"#,
    )
    .unwrap();
    fs::write(path.join("v1/accounts.lock"), b"").unwrap();
    let before = tree_snapshot(path);
    let registry = tree_snapshot(dir.path());
    let origin = ctl.origin.clone();
    let expected = json!({"version":1,"sources":[{"origin":origin,"serverId":ID}]});
    bounded(move || {
        let ipc = Ipc::new(state);
        assert!(ipc.session(&origin, "login").is_err_and(|e| e == "source"));
        assert_eq!(ctl.stats().connections, 0);
        ctl.mode("redirect_get");
        assert!(ipc.discover(&origin)["error"]["code"] == "security");
        ctl.mode("valid");
        ipc.confirm(&origin);
        assert!(
            ipc.session(&origin, "blocked")
                .is_err_and(|e| e == "rejected")
        );
        assert_eq!(ctl.stats().denied, 1);
        ctl.mode("redirect_post");
        assert!(ipc.session(&origin, "login").is_err_and(|e| e == "invalid"));
        ctl.mode("valid");
        ipc.signed_in(&origin, "login");
        ipc.signed_in(&origin, "status");
        let before = ctl.stats();
        assert!(
            ipc.presentation(&origin, "1")
                .is_err_and(|e| e == "unauthorized")
        );
        assert_eq!(ctl.stats(), before);
        assert_eq!(before.presentation, 0);
        assert!(
            ipc.preview(&origin, "1", "missing", "stable")
                .is_err_and(|e| e == "unauthorized")
        );
        assert_eq!(ctl.stats(), before);
        ipc.logout(&origin, "loggedOut");
        ipc.signed_in(&origin, "login");
        ctl.mode("redirect_delete");
        ipc.logout(&origin, "logoutUnconfirmed");
        let counts = ctl.stats();
        assert_eq!(
            (counts.get, counts.post, counts.delete, counts.redirects),
            (9, 4, 2, 3)
        );
        assert_eq!(
            (counts.connections, counts.http, counts.invalid),
            (15, 15, 0)
        );
    });
    let mut after = tree_snapshot(path);
    let store = after
        .remove(Path::new("trusted-server-sources.json"))
        .unwrap();
    assert!(serde_json::from_slice::<Value>(&store).is_ok_and(|v| v == expected));
    assert!(before == after && registry == tree_snapshot(dir.path()));
}

#[test]
#[ignore = "requires explicit ML-L5 HTTPS opt-in, player binary, OpenSSL and Python"]
fn trust_is_local_and_front_only_accepts_launcher_requests() {
    let dir = policy(ID, 600);
    let backend = Process::start(dir.path(), ID, 0, true);
    let mut clients = transport::TestHttps::default();
    let (_front, mut ctl) = Front::start(backend.port(), &mut clients);
    bounded(move || {
        let origin = &ctl.origin;
        let client = clients.client(origin).unwrap();
        assert!(clients.client(&origin.replace("https:", "http:")).is_err());
        assert!(clients.client(&format!("https://127.0.0.1:{}", 1)).is_err());
        // While this CA is active, ordinary discovery must still fail before HTTP.
        let Err(error) = launcher_core::discover_server(origin, None) else {
            panic!("temporary CA escaped its test client")
        };
        assert_eq!(
            launcher_core::task_error_code(&error),
            Some(launcher_core::TaskErrorCode::Network)
        );
        let url = format!("{origin}/v2/server");
        for request in [
            client.get(&url).header("Host", "127.0.0.1:1"),
            client
                .get(&url)
                .header("Origin", "https://synthetic.invalid"),
            client
                .get(&url)
                .header("X-Forwarded-Host", "synthetic.invalid"),
            client.get(format!("{origin}/v1/accounts/me")),
            client.get(format!("{url}?q=synthetic")),
            client.post(&url),
            client
                .post(format!("{origin}/v2/sessions"))
                .json(&json!({"method":"guest","playerName":"Guest_7","verified":true})),
        ] {
            assert!(request.send().is_ok_and(|r| r.status() == 400));
        }
        assert!(clients.discover(origin, Some(ID)).is_ok());
        let counts = ctl.stats();
        assert_eq!((counts.connections, counts.http, counts.invalid), (9, 8, 7));
        assert_eq!((counts.get, counts.post, counts.delete), (1, 0, 0));
    });
}

// Only return a classification, never the request, certificate or error chain.
fn certificate_error(error: &reqwest::Error) -> &'static str {
    use std::error::Error;
    assert!(error.is_connect() && !error.is_timeout());
    let mut cause = error.source();
    while let Some(e) = cause {
        let msg = e.to_string().to_ascii_lowercase();
        let has = |code: u32| {
            msg.contains(&(code as i32).to_string()) || msg.contains(&format!("0x{code:x}"))
        };
        if has(0x800b0109)
            || has(0x800b010a)
            || has(0x80090325)
            || msg.contains("unable to get local issuer")
            || msg.contains("self-signed certificate")
        {
            return "unknown";
        }
        if has(0x800b010f)
            || has(0x80090322)
            || msg.contains("ip address mismatch")
            || msg.contains("hostname mismatch")
        {
            return "wrong";
        }
        cause = e.source();
    }
    "other"
}

fn assert_handshake_blocked(
    ctl: &mut Control,
    ipc: &Ipc,
    client: &reqwest::blocking::Client,
    mode: &str,
) {
    let before = ctl.mode(mode);
    let Err(error) = client.get(format!("{}/v2/server", ctl.origin)).send() else {
        panic!("invalid certificate was accepted")
    };
    assert_eq!(certificate_error(&error), mode);
    let response = ipc.discover(&ctl.origin);
    assert!(response["status"] == "failed" && response["error"]["code"] == "network");
    assert!(
        ipc.session(&ctl.origin, "login")
            .is_err_and(|e| e == "network")
    );
    let after = ctl.stats();
    assert_eq!(
        after,
        fixture::Counts {
            connections: before.connections + 3,
            ..before
        }
    );
}

#[test]
#[ignore = "requires explicit ML-L5 HTTPS opt-in, player binary, OpenSSL and Python"]
fn untrusted_ca_and_wrong_san_block_http_and_private_delivery() {
    let root = tempfile::tempdir().unwrap();
    let dir = policy(ID, 600);
    let backend = Process::start(dir.path(), ID, 0, true);
    let mut clients = transport::TestHttps::default();
    let (_front, mut ctl) = Front::start(backend.port(), &mut clients);
    let origin = ctl.origin.clone();
    let client = clients.client(&origin).unwrap().clone();
    let state = setup(root.path(), clients);
    bounded(move || {
        let ipc = Ipc::new(state);
        ipc.confirm(&origin);
        for mode in ["unknown", "wrong"] {
            assert_handshake_blocked(&mut ctl, &ipc, &client, mode);
        }
        // Force a new invalid chain only after successful re-discovery.
        let before = ctl.mode("after_get_unknown");
        assert!(ipc.session(&origin, "login").is_err_and(|e| e == "network"));
        assert_eq!(
            ctl.stats(),
            fixture::Counts {
                connections: before.connections + 2,
                http: before.http + 1,
                get: before.get + 1,
                ..before
            }
        );
        ctl.mode("valid");
        ipc.signed_in(&origin, "login");
        let before = ctl.mode("after_get_wrong");
        ipc.logout(&origin, "logoutUnconfirmed");
        assert_eq!(
            ctl.stats(),
            fixture::Counts {
                connections: before.connections + 2,
                http: before.http + 1,
                get: before.get + 1,
                ..before
            }
        );
    });
}

#[test]
#[ignore = "requires explicit ML-L5 HTTPS opt-in, player binary, OpenSSL and Python"]
fn independent_https_origins_and_replaced_server_id() {
    let root = tempfile::tempdir().unwrap();
    let a_dir = policy(ID, 600);
    let b_dir = policy(ID, 600);
    let other = policy(OTHER, 600);
    let backend = Process::start(a_dir.path(), ID, 0, true);
    let port = backend.port();
    let second = Process::start(b_dir.path(), ID, 0, true);
    let mut clients = transport::TestHttps::default();
    let (_first, mut a) = Front::start(port, &mut clients);
    let (_second, mut b) = Front::start(second.port(), &mut clients);
    let state = setup(root.path(), clients);
    let (state, mut a, mut b) = bounded(move || {
        let ipc = Ipc::new(state.clone());
        ipc.confirm(&a.origin);
        ipc.signed_in(&a.origin, "login");
        assert!(
            ipc.session(&b.origin, "login")
                .is_err_and(|e| e == "source")
        );
        assert_eq!(b.stats().connections, 0);
        ipc.confirm(&b.origin);
        ipc.signed_in(&b.origin, "login");
        assert_eq!(a.stats().post, 1);
        (state, a, b)
    });
    drop(backend);
    let _replacement = Process::start(other.path(), OTHER, port, true);
    bounded(move || {
        let ipc = Ipc::new(state.clone());
        let before = a.stats();
        let untouched = b.stats();
        ipc.logout(&a.origin, "logoutUnconfirmed");
        assert!(
            ipc.session(&a.origin, "login")
                .is_err_and(|e| e == "identity")
        );
        assert!(ipc.discover(&a.origin)["error"]["code"] == "identityMismatch");
        assert_eq!(
            a.stats(),
            fixture::Counts {
                connections: before.connections + 3,
                http: before.http + 3,
                get: before.get + 3,
                ..before
            }
        );
        assert_eq!(
            trusted_server_id(&state, &a.origin).unwrap().as_deref(),
            Some(ID)
        );
        assert_eq!(b.stats(), untouched);
        ipc.signed_in(&b.origin, "status");
        ipc.logout(&b.origin, "loggedOut");
        assert_eq!(b.stats().delete, 1);
    });
}

#[test]
#[ignore = "requires explicit ML-L6 HTTPS opt-in, player binary, OpenSSL and Python"]
fn authorized_presentation_is_explicit_private_and_bound_to_one_login() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path();
    let dir = policy(ID, 600);
    let file = dir.path().join("guest-policy.json");
    let mut config: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    config["presentation"] = json!(true);
    fs::write(file, config.to_string()).unwrap();
    let title = "<b>News</b>";
    let body = "<script>test</script> https://example.invalid/";
    let content = json!({"displayName":"Synthetic Hub","announcements":[
        {"id":"first","revision":1,"title":title,"body":body,"publishedAt":1},
        {"id":"old","revision":1,"title":"Expired","body":"Past","publishedAt":1,"expiresAt":2},
        {"id":"future","revision":1,"title":"Later","body":"Future","publishedAt":now()+3600}
    ]});
    fs::write(dir.path().join("presentation.json"), content.to_string()).unwrap();
    let registry = tree_snapshot(dir.path());
    let backend = Process::start(dir.path(), ID, 0, true);
    let mut clients = transport::TestHttps::default();
    let (_front, mut ctl) = Front::start(backend.port(), &mut clients);
    let state = setup(path, clients);
    fs::create_dir_all(path.join("minecraft/saves/demo")).unwrap();
    fs::write(path.join("minecraft/saves/demo/level.dat"), b"world").unwrap();
    fs::create_dir_all(path.join("v1")).unwrap();
    fs::write(path.join("v1/accounts.json"), b"synthetic").unwrap();
    let before = tree_snapshot(path);
    let origin = ctl.origin.clone();
    let expected = json!({"version":1,"sources":[{"origin":origin,"serverId":ID}]});
    bounded(move || {
        let ipc = Ipc::new(state);
        ipc.confirm_capabilities(&origin, json!(["sessions", "presentation"]));
        assert!(
            ipc.presentation(&origin, "1")
                .is_err_and(|e| e == "unauthorized")
        );
        let login = ipc
            .session(&origin, "login")
            .unwrap_or_else(|_| panic!("login"));
        let gen_id = login["presentationGeneration"].as_str().unwrap();
        assert!(gen_id.parse::<u64>().is_ok());
        assert!(
            login
                == json!({"status":"signedIn","playerName":"Guest_7","expiresAt":login["expiresAt"],"presentationGeneration":gen_id})
        );
        let before = ctl.stats();
        assert_eq!(before.presentation, 0);
        assert!(
            ipc.preview(&origin, gen_id, "missing", "stable")
                .is_err_and(|e| e == "unauthorized")
        );
        assert_eq!(ctl.stats(), before);
        let result = ipc.presentation(&origin, gen_id);
        let text = json!({
            "displayName":"Synthetic Hub",
            "announcements":[{"title":title,"body":body,"expiresAt":null}]
        });
        assert!(result.is_ok_and(|v| v == text));
        assert_eq!(ctl.stats().presentation, 1);
        ctl.mode("redirect_presentation");
        assert!(
            ipc.presentation(&origin, gen_id)
                .is_err_and(|e| e == "invalid")
        );
        let counts = ctl.mode("after_get_wrong");
        assert_eq!((counts.presentation, counts.redirects), (2, 1));
        assert!(
            ipc.presentation(&origin, gen_id)
                .is_err_and(|e| e == "network")
        );
        let next = ctl.mode("valid");
        assert_eq!(
            next,
            fixture::Counts {
                get: counts.get + 1,
                http: counts.http + 1,
                connections: counts.connections + 2,
                ..counts
            }
        );
        ipc.logout(&origin, "loggedOut");
        assert!(
            ipc.presentation(&origin, gen_id)
                .is_err_and(|e| e == "unauthorized")
        );
        let second = ipc
            .session(&origin, "login")
            .unwrap_or_else(|_| panic!("second login"));
        assert!(second["presentationGeneration"] != gen_id);
        assert!(
            ipc.presentation(&origin, gen_id)
                .is_err_and(|e| e == "unauthorized")
        );
        assert_eq!(ctl.stats().presentation, 2);
        ipc.logout(&origin, "loggedOut");
    });
    let mut after = tree_snapshot(path);
    let store = after
        .remove(Path::new("trusted-server-sources.json"))
        .unwrap();
    assert!(serde_json::from_slice::<Value>(&store).is_ok_and(|v| v == expected));
    assert!(before == after && registry == tree_snapshot(dir.path()));
}

#[test]
#[ignore = "requires explicit ML-L7 HTTPS opt-in, player binary, OpenSSL and Python"]
fn active_release_requires_current_reference_session_and_selection() {
    let dir = policy(ID, 600);
    release_tests::data(dir.path(), true);
    let registry = tree_snapshot(dir.path());
    let backend = Process::start(dir.path(), ID, 0, true);
    let mut clients = transport::TestHttps::default();
    let (_front, mut ctl) = Front::start(backend.port(), &mut clients);
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_path_buf();
    let state = setup(&path, clients);
    let id = release_tests::target(&state);
    let origin = ctl.origin.clone();
    bounded(move || {
        let ipc = Ipc::new(state.clone());
        ipc.confirm_capabilities(&origin, json!(["sessions", "presentation", "releases"]));
        let before = tree_snapshot(&path);
        let targets = ipc.call("release_targets", json!({})).unwrap();
        assert!(targets == json!([{"id":id,"name":"Demo"}]));
        let login = || {
            ipc.session(&origin, "login")
                .unwrap_or_else(|_| panic!("login"))
        };
        let first = login();
        let generation = first["releaseGeneration"].as_str().unwrap();
        let run = || ipc.preview(&origin, generation, &id, "stable");
        let zero = ctl.stats();
        assert_eq!((zero.channel, zero.manifest), (0, 0));
        for (instance, channel) in [("missing", "stable"), (&id, "../beta"), (&id, "Stable")] {
            assert!(ipc.preview(&origin, generation, instance, channel).is_err());
        }
        assert_eq!(ctl.stats(), zero);
        release_tests::check(run().unwrap_or_else(|_| panic!("HTTPS preview")));
        let c = ctl.stats();
        assert_eq!((c.channel, c.manifest, c.invalid), (2, 1, 0));
        assert!(
            ipc.preview(&origin, generation, &id, "beta")
                .is_err_and(|e| e == "noRelease")
        );
        assert_eq!(ctl.stats().manifest, 1);
        for (mode, reason) in [
            ("redirect_channel", "invalid"),
            ("redirect_manifest", "invalid"),
            ("drift", "staleRelease"),
            ("tamper", "invalid"),
            ("bad_cache", "invalid"),
            ("oversize", "invalid"),
            ("after_get_wrong", "network"),
        ] {
            ctl.mode(mode);
            assert!(run().is_err_and(|e| e == reason), "{mode}");
        }
        let source = TrustedServerSource {
            origin: origin.clone(),
            server_id: ID.into(),
        };
        let selection = release_tests::selection(&id, generation);
        let prior = ctl.mode("pause_manifest");
        thread::scope(|scope| {
            let pending = scope.spawn(|| releases::preview(&state, &source, &selection));
            assert_eq!(ctl.paused().manifest, prior.manifest + 1);
            assert!(run().is_err_and(|e| e == "busy"));
            let cancel = json!({"source":source,"request":{
                "action":"cancelRelease","requestId":"compare","generation":generation
            }});
            assert!(ipc.call("guest_session", cancel).is_ok());
            ctl.mode("valid");
            assert!(matches!(pending.join().unwrap(), Err(Failure::Cancelled)));
        });
        assert_eq!(ctl.stats().channel, prior.channel + 1);
        ctl.mode("deny_manifest");
        let other = release_tests::selection(&id, generation);
        let other = releases::Selection {
            request_id: "other".into(),
            ..other
        };
        assert!(matches!(
            releases::preview(&state, &source, &other),
            Err(Failure::Unauthorized)
        ));
        let denied = ctl.stats();
        assert!(run().is_err());
        assert_eq!(denied, ctl.stats());
        assert!(
            ipc.presentation(&origin, first["presentationGeneration"].as_str().unwrap())
                .is_ok()
        );
        ipc.logout(&origin, "loggedOut");
        let second = login();
        let next = second["releaseGeneration"].as_str().unwrap();
        assert_ne!(generation, next);
        assert!(run().is_err());
        ctl.mode("expire_manifest");
        assert!(
            ipc.preview(&origin, next, &id, "stable")
                .is_err_and(|e| e == "sessionExpired")
        );
        assert!(
            ipc.session(&origin, "status")
                .is_ok_and(|v| v["status"] == "expired")
        );
        let last = ctl.stats();
        assert_eq!(last.invalid, 0);
        assert!(ipc.preview(&origin, next, &id, "stable").is_err());
        assert_eq!(last, ctl.stats());
        assert!(before == tree_snapshot(&path));
    });
    assert!(registry == tree_snapshot(dir.path()));
}

#[test]
#[ignore = "requires explicit ML-L7 HTTPS opt-in, player binary, OpenSSL and Python"]
fn revocation_during_manifest_read_discards_the_response() {
    let dir = policy(ID, 600);
    release_tests::data(dir.path(), true);
    let registry = tree_snapshot(dir.path());
    let backend = Process::start(dir.path(), ID, 0, true);
    let mut clients = transport::TestHttps::default();
    let (_front, mut ctl) = Front::start(backend.port(), &mut clients);
    let root = tempfile::tempdir().unwrap();
    let path = root.path().to_path_buf();
    let state = setup(&path, clients);
    let id = release_tests::target(&state);
    let origin = ctl.origin.clone();
    bounded(move || {
        let ipc = Ipc::new(state.clone());
        ipc.confirm_capabilities(&origin, json!(["sessions", "presentation", "releases"]));
        let before = tree_snapshot(&path);
        let source = TrustedServerSource {
            origin: origin.clone(),
            server_id: ID.into(),
        };
        let fresh = ipc.session(&origin, "login").unwrap();
        let new_selection =
            release_tests::selection(&id, fresh["releaseGeneration"].as_str().unwrap());
        let prior = ctl.mode("pause_manifest");
        thread::scope(|scope| {
            let pending = scope.spawn(|| releases::preview(&state, &source, &new_selection));
            assert_eq!(ctl.paused().manifest, prior.manifest + 1);
            assert!(revoke_with_state(&state, origin.clone()).unwrap());
            ctl.mode("valid");
            assert!(matches!(pending.join().unwrap(), Err(Failure::Source)));
        });
        assert_eq!(ctl.stats().channel, prior.channel + 1);
        ipc.confirm_capabilities(&origin, json!(["sessions", "presentation", "releases"]));
        assert!(
            ipc.session(&origin, "status")
                .is_ok_and(|v| v["status"] == "signedOut")
        );
        assert!(before == tree_snapshot(&path));
    });
    assert!(registry == tree_snapshot(dir.path()));
}
