use super::*;
use serde_json::{Value, json};
use std::{
    net::{Shutdown, TcpStream},
    thread,
};
const ID: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
fn registry() -> Value {
    json!({"serverId":ID,"reservedNames":["Alice"],"restrictedNames":["Blocked"]})
}
fn setup() -> (tempfile::TempDir, Service) {
    let dir = tempfile::Builder::new()
        .prefix("moss-guest-")
        .tempdir()
        .unwrap();
    fs::write(dir.path().join(FILE), registry().to_string()).unwrap();
    let service = Service::load(dir.path().into(), ID).unwrap();
    (dir, service)
}
#[test]
fn experiment_requires_explicit_options_without_v1() {
    let args = [
        FLAG,
        "fixture",
        "--bind",
        "127.0.0.1",
        "--server-id",
        ID,
        "--port",
        "0",
    ]
    .map(str::to_string);
    assert!(parse(&args).is_ok());
    for (i, s) in [
        (0, "--root"),
        (0, "--dir"),
        (0, "--accounts-dir"),
        (2, "--port"),
        (3, "0.0.0.0"),
        (3, "localhost"),
        (3, "::"),
        (5, "invalid"),
    ] {
        let mut bad = args.clone();
        bad[i] = s.into();
        assert!(parse(&bad).is_err());
    }
    assert!(parse(&args[..6]).is_err());
    let mut bad = args.to_vec();
    bad.extend(["--access-key".into(), "unused".into()]);
    assert!(parse(&bad).is_err());
}
#[test]
fn missing_corrupt_changed_or_mixed_registry_fails_closed() {
    let (dir, service) = setup();
    let path = dir.path().join(FILE);
    assert_eq!(service.policy.ttl_seconds, 600);
    assert!(Policy::read(dir.path(), "wrong").is_none());
    fs::remove_file(&path).unwrap();
    assert_eq!(service.available(), Err(Error::Unavailable));
    for input in [
        "{".into(),
        "{}".into(),
        " ".repeat(16385),
        json!({"serverId":ID,"reservedNames":[]}).to_string(),
    ] {
        fs::write(&path, input).unwrap();
        assert!(Policy::read(dir.path(), ID).is_none());
    }
    for (key, value) in [
        ("reservedNames", json!(["valid", "VALID"])),
        ("restrictedNames", json!([" bad "])),
        ("ttlSeconds", json!(0)),
        ("ttlSeconds", json!(601)),
        ("verified", json!(true)),
    ] {
        let mut policy = registry();
        policy[key] = value;
        fs::write(&path, policy.to_string()).unwrap();
        assert!(Policy::read(dir.path(), ID).is_none());
    }
    let mut changed = registry();
    changed["reservedNames"] = json!([]);
    fs::write(&path, changed.to_string()).unwrap();
    assert!(matches!(service.login("Guest"), Err(Error::Unavailable)));
    fs::write(&path, registry().to_string()).unwrap();
    let accounts = dir.path().join("accounts.json");
    fs::write(&accounts, b"synthetic").unwrap();
    assert!(Service::load(dir.path().into(), ID).is_err());
    assert!(matches!(service.login("Guest"), Err(Error::Unavailable)));
    exchange(&service, "GET", "/v2/server", "", "", 503);
    assert_eq!(fs::read(accounts).unwrap(), b"synthetic");
}
#[test]
fn guest_limits_and_expiry_reclaim_names_and_capacity() {
    let (_dir, service) = setup();
    for name in ["aLICE", "blocked"] {
        assert!(matches!(service.login(name), Err(Error::Denied)));
    }
    for name in ["x", " Alice", "Guest!", "a1234567890123456"] {
        assert!(matches!(service.login(name), Err(Error::Invalid)));
    }
    let issued = service.login("First").unwrap();
    assert!(matches!(service.login("FIRST"), Err(Error::Conflict)));
    for n in 1..MAX_ACTIVE {
        assert!(service.login(&format!("Guest_{n}")).is_ok());
    }
    assert!(matches!(service.login("Last"), Err(Error::Limited)));
    service.sessions.lock().unwrap()[0].deadline = Instant::now();
    assert_eq!(
        service.logout(&issued.session_token),
        Err(Error::Unauthorized)
    );
    let next = service.login("FIRST").unwrap();
    assert!(next.session_token != issued.session_token && next.subject_id != issued.subject_id);
    service
        .sessions
        .lock()
        .unwrap()
        .last_mut()
        .unwrap()
        .expires_at = 0;
    assert!(service.login("First").is_ok());
    for _ in 0..RATE_LIMIT {
        service.rate().unwrap();
    }
    assert_eq!(service.rate(), Err(Error::Limited));
    *service.requests.lock().unwrap().front_mut().unwrap() = Instant::now() - WINDOW;
    assert_eq!(service.rate(), Ok(()));
}

// Exercise the real decoder and writer with a single bounded connection.
fn exchange(service: &Service, method: &str, path: &str, headers: &str, body: &str, status: u16) {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let mut client = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(4)))
        .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (stream, _) = listener.accept().unwrap();
    write!(
        client,
        "{method} {path} HTTP/1.1\r\nHost: {address}\r\n{headers}\r\n{body}"
    )
    .unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    http::handle(stream, service).unwrap();
    let mut response = String::new();
    client.read_to_string(&mut response).unwrap();
    assert!(response.starts_with(&format!("HTTP/1.1 {status} ")));
    assert!(response.contains("Cache-Control: no-store"));
    let (_, bytes) = response.split_once("\r\n\r\n").unwrap();
    if method == "HEAD" || status == 204 {
        assert!(bytes.is_empty());
    } else if status >= 400 {
        let error: mossbridge_protocol::v2::ErrorResponse = serde_json::from_str(bytes).unwrap();
        assert!(!error.error.code.is_empty() && !bytes.contains("Guest_7"));
    }
}
#[test]
fn strict_http_framing_targets_and_guest_schema() {
    let (_dir, s) = setup();
    let login = "/v2/sessions";
    let logout = "/v2/sessions/current";
    for (method, path, status) in [
        ("GET", login, 405),
        ("HEAD", login, 405),
        ("POST", logout, 405),
        ("DELETE", logout, 401),
        ("GET", "/v2/server", 200),
        ("HEAD", "/v2/server", 200),
        ("GET", "/v1/accounts/me", 404),
        ("DELETE", "/v2/sessions/current?token=x", 400),
        ("POST", "/v2/%73essions", 400),
        ("POST", "http://example.invalid/v2/sessions", 400),
    ] {
        exchange(&s, method, path, "", "", status);
    }
    for header in [
        "Host: wrong",
        "Forwarded: for=local",
        "X-Forwarded-For: local",
        "Origin: https://example.invalid",
        "Transfer-Encoding: chunked",
        "Content-Length: 0\r\ncontent-length: 0",
        "Authorization: Bearer x\r\nAuthorization: Bearer y",
        "Cookie: synthetic",
        "Content-Type: text/plain\r\nContent-Type: application/json",
    ] {
        exchange(&s, "DELETE", logout, &format!("{header}\r\n"), "", 400);
    }
    exchange(&s, "POST", login, "Content-Length: 1025\r\n", "", 413);
    exchange(
        &s,
        "POST",
        login,
        "Content-Length: 4\r\nContent-Type: text/plain\r\n",
        "null",
        400,
    );
    for body in [
        r#"["guest","Guest_7"]"#,
        r#"{"method":"guest","method":"guest","playerName":"Guest_7"}"#,
        r#"{"method":"official","playerName":"Guest_7"}"#,
        r#"{"method":"guest","playerName":"Guest_7","verified":true}"#,
        r#"{"method":"guest","playerName":"Guest_7","scopes":["join"]}"#,
        r#"{"method":"guest","playerName":"Guest_7","scopes":["presentation:read"]}"#,
        r#"{"method":"guest","playerName":"Guest_7","subjectId":"fake"}"#,
    ] {
        exchange(
            &s,
            "POST",
            login,
            &format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                body.len()
            ),
            body,
            400,
        );
    }
    assert!(s.sessions.lock().unwrap().is_empty());
}

#[test]
fn limited_requests_have_no_side_effects_and_head_has_no_body() {
    let (_dir, service) = setup();
    for _ in 0..RATE_LIMIT {
        service.rate().unwrap();
    }
    exchange(&service, "HEAD", "/v2/server", "", "", 429);
    let body = r#"{"method":"guest","playerName":"Guest_7"}"#;
    exchange(
        &service,
        "POST",
        "/v2/sessions",
        &format!(
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        ),
        body,
        429,
    );
    assert!(service.sessions.lock().unwrap().is_empty());
}

#[test]
fn unfinished_body_times_out_without_creating_a_session() {
    let (_dir, service) = setup();
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let mut client = TcpStream::connect_timeout(&address, Duration::from_secs(2)).unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(6)))
        .unwrap();
    client
        .set_write_timeout(Some(Duration::from_secs(2)))
        .unwrap();
    let (stream, _) = listener.accept().unwrap();
    write!(client, "POST /v2/sessions HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: 42\r\n\r\n{{").unwrap();
    thread::scope(|scope| {
        scope.spawn(|| http::handle(stream, &service).unwrap());
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 400 "));
    });
    assert!(service.sessions.lock().unwrap().is_empty());
}

#[test]
fn concurrent_case_variants_share_one_slot_and_logout_is_atomic() {
    let (_dir, s) = setup();
    let results = thread::scope(|scope| {
        let a = scope.spawn(|| s.login("Shared"));
        let b = scope.spawn(|| s.login("SHARED"));
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Err(Error::Conflict)))
            .count(),
        1
    );
    let issued = results.into_iter().find_map(Result::ok).unwrap();
    let results = thread::scope(|scope| {
        let a = scope.spawn(|| s.logout(&issued.session_token));
        let b = scope.spawn(|| s.logout(&issued.session_token));
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert!(results.contains(&Err(Error::Unauthorized)));
    assert!(s.login("shared").is_ok());
}

fn enable(dir: &Path) {
    let mut policy = registry();
    policy["presentation"] = json!(true);
    fs::write(dir.join(FILE), policy.to_string()).unwrap();
    fs::write(
        dir.join(CONTENT),
        json!({"displayName":"Synthetic","announcements":[]}).to_string(),
    )
    .unwrap();
}

#[test]
fn presentation_is_bound_to_policy_owner_and_live_grant() {
    let (dir, default) = setup();
    let old = default.login("Guest").unwrap();
    assert!(
        old.scopes.is_empty()
            && !default
                .descriptor
                .capabilities
                .iter()
                .any(|c| c == "presentation")
    );
    assert!(matches!(
        default.presentation(&old.session_token),
        Err(Error::Denied)
    ));
    enable(dir.path());
    let start = || Service::load(dir.path().into(), ID).unwrap();
    let service = start();
    assert!(
        service
            .descriptor
            .capabilities
            .iter()
            .any(|c| c == "presentation")
    );
    let first = service.login("Guest").unwrap();
    assert_eq!(first.scopes, [READ]);
    let key = &first.session_token;
    assert!(parse_presentation(&service.presentation(key).unwrap()).is_ok());
    assert!(matches!(
        start().presentation(key),
        Err(Error::Unauthorized)
    ));
    service.sessions.lock().unwrap()[0].presentation_owner = Some("other".into());
    assert!(matches!(service.presentation(key), Err(Error::Denied)));
    service.logout(key).unwrap();
    assert!(matches!(
        service.presentation(key),
        Err(Error::Unauthorized)
    ));
    let next = service.login("Guest").unwrap();
    service.sessions.lock().unwrap()[0].deadline = Instant::now();
    assert!(matches!(
        service.presentation(&next.session_token),
        Err(Error::Unauthorized)
    ));
    let last = service.login("Guest").unwrap();
    let mut changed = registry();
    changed["presentation"] = json!(true);
    changed["restrictedNames"] = json!(["Guest"]);
    fs::write(dir.path().join(FILE), changed.to_string()).unwrap();
    assert!(matches!(
        service.presentation(&last.session_token),
        Err(Error::Unavailable)
    ));
    enable(dir.path());
    fs::write(
        dir.path().join(CONTENT),
        json!({"displayName":"Changed","announcements":[]}).to_string(),
    )
    .unwrap();
    assert!(matches!(
        service.presentation(&last.session_token),
        Err(Error::Unavailable)
    ));
    for invalid in [
        "{}".into(),
        " ".repeat(MAX_PRESENTATION_BYTES + 1),
        r#"{"displayName":"One","displayName":"Two","announcements":[]}"#.into(),
    ] {
        fs::write(dir.path().join(CONTENT), invalid).unwrap();
        assert!(Service::load(dir.path().into(), ID).is_err());
    }
    fs::remove_file(dir.path().join(CONTENT)).unwrap();
    assert!(Service::load(dir.path().into(), ID).is_err());
}

#[test]
fn presentation_requires_exact_get_and_current_bearer() {
    let (dir, _) = setup();
    enable(dir.path());
    let s = Service::load(dir.path().into(), ID).unwrap();
    let path = "/v2/presentation";
    for method in ["HEAD", "POST", "PUT", "DELETE"] {
        exchange(&s, method, path, "", "", 405);
    }
    exchange(&s, "GET", path, "", "", 401);
    exchange(
        &s,
        "GET",
        path,
        "Authorization: Bearer invalid\r\n",
        "",
        401,
    );
    exchange(&s, "GET", "/v2/presentation?x=y", "", "", 400);
    exchange(&s, "GET", path, "Content-Length: 1\r\n", "x", 400);
    exchange(
        &s,
        "GET",
        path,
        "Content-Type: application/json\r\n",
        "",
        400,
    );
}

#[test]
fn releases_require_explicit_visible_grants_and_exact_active_bytes() {
    use releases::Resource::*;
    let (dir, default) = setup();
    exchange(&default, "GET", "/v2/channels/stable", "", "", 404);
    exchange(
        &default,
        "GET",
        &format!("/v2/releases/{}", "a".repeat(64)),
        "",
        "",
        404,
    );
    let token = default.login("Guest").unwrap().session_token;
    assert!(matches!(
        default.release(&token, Channel("stable".into())),
        Err(Error::Denied)
    ));
    let mut policy = registry();
    policy["releases"] = json!([{"channel":"stable","guestVisible":true,"maintenance":true},{"channel":"beta","guestVisible":false,"maintenance":false}]);
    fs::write(dir.path().join(FILE), policy.to_string()).unwrap();
    let start = || Service::load(dir.path().into(), ID);
    assert!(start().is_err());
    let manifest = |channel: &str| {
        json!({"protocolVersion":2,"serverId":ID,"channel":channel,"packVersion":"A","minecraft":"1.21.1","files":[]}).to_string()+"\n"
    };
    let active = manifest("stable");
    let hidden = manifest("beta");
    let file = dir.path().join("release.json");
    fs::write(&file, &hidden).unwrap();
    fs::write(dir.path().join("release-alt.json"), &hidden).unwrap();
    assert!(start().is_err());
    fs::write(&file, &active).unwrap();
    let service = start().unwrap();
    let issued = service.login("Guest").unwrap();
    assert_eq!(issued.scopes, ["release:read"]);
    let get = |target| service.release(&issued.session_token, target);
    let rev = |data: &str| hex::encode(Sha256::digest(data.as_bytes()));
    assert!(get(Manifest(rev(&active))).is_ok_and(|v| v == active.as_bytes()));
    assert!(matches!(get(Manifest(rev(&hidden))), Err(Error::Missing)));
    assert!(matches!(get(Channel("beta".into())), Err(Error::Missing)));
    let updated = active.clone() + " ";
    fs::write(&file, &updated).unwrap();
    assert!(matches!(get(Manifest(rev(&active))), Err(Error::Missing)));
    assert!(get(Manifest(rev(&updated))).is_ok());
    for path in [
        "/v2/channels/Stable",
        "/v2/channels/stable/",
        "/v2/channels/../beta",
        "/v2/releases/abc",
        "/v2/channels/stable?x=1",
        "/v2/channels/%73table",
    ] {
        exchange(&service, "GET", path, "", "", 400);
    }
    for path in [
        "/v2/channels/stable",
        &format!("/v2/releases/{}", rev(&active)),
    ] {
        for method in ["HEAD", "POST", "DELETE"] {
            exchange(&service, method, path, "", "", 405);
        }
        exchange(&service, "GET", path, "", "", 401);
        exchange(&service, "GET", path, "Content-Length: 1\r\n", "x", 400);
    }
    fs::write(dir.path().join(FILE), registry().to_string()).unwrap();
    assert!(matches!(
        get(Channel("stable".into())),
        Err(Error::Unavailable)
    ));
    fs::write(dir.path().join(FILE), policy.to_string()).unwrap();
    service.sessions.lock().unwrap()[0].release_grants[0].0 = "other".into();
    assert!(get(Channel("stable".into())).is_err());
    service.logout(&issued.session_token).unwrap();
    assert!(matches!(
        get(Manifest(rev(&updated))),
        Err(Error::Unauthorized)
    ));
}
