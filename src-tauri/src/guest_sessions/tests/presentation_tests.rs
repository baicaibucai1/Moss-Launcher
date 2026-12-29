use super::*;

fn setup(capability: bool, scope: bool) -> (tempfile::TempDir, AppState, Mock, String) {
    let root = tempfile::tempdir().unwrap();
    let state = fresh(root.path());
    let server = Mock::start();
    if capability {
        server.config().descriptor["capabilities"] = json!(["sessions", "presentation"]);
    }
    if scope {
        let mut body = session();
        body["scopes"] = json!(["presentation:read"]);
        server.config().body = body.to_string();
    }
    server.trust(&state);
    let Summary::SignedIn {
        presentation_generation,
        ..
    } = server.call(&state, login()).unwrap()
    else {
        panic!("guest login")
    };
    assert_eq!(presentation_generation.is_some(), capability && scope);
    (
        root,
        state,
        server,
        presentation_generation.unwrap_or_default(),
    )
}
fn read(state: &AppState, server: &Mock, generation: &str) -> Result<Value, Failure> {
    presentation::read(state, &server.source, generation, "read-a".into())
        .map(|data| serde_json::to_value(data).unwrap())
}

#[test]
fn requires_both_grants_and_current_identity_before_private_get() {
    for (capability, scope) in [(false, true), (true, false), (false, false)] {
        let (_root, state, server, generation) = setup(capability, scope);
        let before = server.wire.gets.load(SeqCst);
        assert_eq!(
            read(&state, &server, &generation).err(),
            Some(Failure::Unauthorized)
        );
        assert_eq!(server.wire.gets.load(SeqCst), before);
        assert_eq!(server.wire.reads.load(SeqCst), 0);
    }
    for failure in [Failure::Unauthorized, Failure::Identity, Failure::Policy] {
        let (_root, state, server, generation) = setup(true, true);
        match failure {
            Failure::Unauthorized => server.config().descriptor = descriptor(),
            Failure::Identity => server.config().descriptor["serverId"] = json!(OTHER),
            _ => server.config().descriptor["admission"]["offline"] = json!("disabled"),
        }
        assert_eq!(read(&state, &server, &generation).err(), Some(failure));
        let before = server.wire.gets.load(SeqCst);
        assert!(read(&state, &server, &generation).is_err());
        assert_eq!(server.wire.gets.load(SeqCst), before);
        assert_eq!(server.wire.reads.load(SeqCst), 0);
    }
}

#[test]
fn only_valid_text_reaches_ipc_and_denial_ends_permission() {
    install_audit();
    let old = log::max_level();
    log::set_max_level(log::LevelFilter::Debug);
    for denied in [401, 403] {
        let (_root, state, server, generation) = setup(true, true);
        let get = || read(&state, &server, &generation);
        let body = json!({
            "displayName":"Synthetic",
            "icon":{"sha256":"a".repeat(64),"mime":"image/png","size":8,"width":1,"height":1},
            "announcements":[]
        })
        .to_string();
        let at_limit = body.clone() + &" ".repeat(65536 - body.len());
        server.config().presentation = at_limit.clone();
        assert!(get().is_ok_and(|v| v == json!({"displayName":"Synthetic","announcements":[]})));
        server.config().mime = "text/html";
        assert_eq!(get().err(), Some(Failure::Invalid));
        server.config().mime = "application/json";
        for body in [
            at_limit + " ",
            "{}".into(),
            json!({"displayName":FIXTURE,"announcements":[]}).to_string(),
            json!({"displayName":"Synthetic","announcements":[],"url":"invalid"}).to_string(),
        ] {
            server.config().presentation = body;
            assert_eq!(get().err(), Some(Failure::Invalid));
        }
        for (status, failure) in [
            (0, Failure::Network),
            (503, Failure::Network),
            (307, Failure::Invalid),
            (
                denied,
                if denied == 401 {
                    Failure::SessionExpired
                } else {
                    Failure::Unauthorized
                },
            ),
        ] {
            let before = server.wire.reads.load(SeqCst);
            server.config().presentation_status = status;
            server.config().presentation = FIXTURE.into();
            let error = get().err().unwrap();
            assert_eq!(error, failure);
            assert!(!serde_json::to_string(&error).unwrap().contains(FIXTURE));
            assert_eq!(server.wire.reads.load(SeqCst), before + 1);
        }
        let current = server.call(&state, Action::Status).unwrap();
        if denied == 401 {
            assert!(matches!(current, Summary::Expired));
        } else {
            assert!(matches!(
                current,
                Summary::SignedIn {
                    presentation_generation: None,
                    ..
                }
            ));
        }
        let before = server.wire.gets.load(SeqCst);
        assert_eq!(get().err(), Some(Failure::Unauthorized));
        assert_eq!(server.wire.gets.load(SeqCst), before);
    }
    log::set_max_level(old);
    assert!(!LEAK.load(SeqCst));
}

#[test]
fn cancel_can_precede_dispatch_and_cannot_cancel_other_reads() {
    let (_root, state, server, generation) = setup(true, true);
    let before = server.wire.gets.load(SeqCst);
    server
        .call(
            &state,
            Action::CancelRead {
                request_id: "read-a".into(),
            },
        )
        .unwrap();
    assert_eq!(
        read(&state, &server, &generation).err(),
        Some(Failure::Cancelled)
    );
    assert_eq!(server.wire.gets.load(SeqCst), before);
    assert!(presentation::read(&state, &server.source, &generation, "read-b".into()).is_ok());
    assert_eq!(server.wire.reads.load(SeqCst), 1);
}

#[test]
fn delayed_read_cannot_outlive_revocation_expiry_logout_or_view() {
    for event in [
        "revoke",
        "expire",
        "logout",
        "cancel",
        "cancel-discovery",
        "cancel-denied",
        "cancel-expired",
    ] {
        let (_root, state, server, generation) = setup(true, true);
        let during_discovery = event == "cancel-discovery";
        server.config().pause = if during_discovery { "GET" } else { "READ" };
        if event == "cancel-denied" {
            server.config().presentation_status = 403;
        } else if event == "cancel-expired" {
            server.config().presentation_status = 401;
        }
        thread::scope(|scope| {
            let pending = scope.spawn(|| read(&state, &server, &generation));
            wait_for(|| server.wire.paused.load(SeqCst));
            assert_eq!(
                read(&state, &server, &generation).err(),
                Some(Failure::Busy)
            );
            match event {
                "revoke" => {
                    assert!(revoke_with_state(&state, server.source.origin.clone()).unwrap())
                }
                "expire" => {
                    let mut entries = state.guest_sessions.lock().unwrap();
                    let Phase::Active { credential, .. } =
                        &mut entries.get_mut(&server.source.origin).unwrap().phase
                    else {
                        panic!("active")
                    };
                    credential.deadline = Instant::now();
                }
                "logout" => {
                    scope.spawn(|| {
                        assert!(matches!(
                            server.call(&state, Action::Logout),
                            Ok(Summary::LoggedOut)
                        ))
                    });
                    wait_for(|| {
                        matches!(server.call(&state, Action::Status), Ok(Summary::SigningOut))
                    });
                }
                _ => {
                    server
                        .call(
                            &state,
                            Action::CancelRead {
                                request_id: "read-a".into(),
                            },
                        )
                        .unwrap();
                }
            }
            server.config().pause = "";
            assert!(pending.join().unwrap().is_err());
        });
        if event == "cancel-expired" {
            assert!(matches!(
                server.call(&state, Action::Status),
                Ok(Summary::Expired)
            ));
        }
        if event == "cancel-denied" {
            assert_eq!(
                presentation::read(&state, &server.source, &generation, "read-b".into()).err(),
                Some(Failure::Unauthorized)
            );
        }
        assert_eq!(
            server.wire.reads.load(SeqCst),
            usize::from(!during_discovery)
        );
    }
}

#[test]
fn late_announcement_401_expires_login_after_presentation_grant_disappears() {
    let dir = tempfile::tempdir().unwrap();
    let state = fresh(dir.path());
    let server = Mock::start();
    let mut body = session();
    body["scopes"] = json!(["presentation:read", "release:read"]);
    {
        let mut cfg = server.config();
        cfg.descriptor["capabilities"] = json!(["sessions", "presentation", "releases"]);
        cfg.body = body.to_string();
        cfg.presentation_status = 401;
        cfg.pause = "READ";
    }
    server.trust(&state);
    let Summary::SignedIn {
        presentation_generation: Some(generation),
        release_generation: Some(_),
        ..
    } = server.call(&state, login()).unwrap()
    else {
        panic!("expected both grants")
    };
    thread::scope(|scope| {
        let pending = scope.spawn(|| read(&state, &server, &generation));
        wait_for(|| server.wire.paused.load(SeqCst));
        {
            // Simulate discovery removing only the announcement grant in flight.
            let mut entries = state.guest_sessions.lock().unwrap();
            let Phase::Active { credential, .. } =
                &mut entries.get_mut(&server.source.origin).unwrap().phase
            else {
                panic!("expected login")
            };
            credential.presentation_generation = None;
        }
        server.config().pause = "";
        assert_eq!(pending.join().unwrap().err(), Some(Failure::SessionExpired));
    });
    assert!(matches!(
        server.call(&state, Action::Status),
        Ok(Summary::Expired)
    ));
}

#[test]
fn announcement_requires_private_no_store_and_late_401_cannot_expire_relogin() {
    let (_dir, state, server, generation) = setup(true, true);
    server.config().presentation_cache = "public";
    assert_eq!(
        read(&state, &server, &generation).err(),
        Some(Failure::Invalid)
    );
    server.config().presentation_cache = "no-store, private";
    assert!(read(&state, &server, &generation).is_ok());
    let old = {
        let entries = state.guest_sessions.lock().unwrap();
        let Phase::Active { credential, .. } = &entries[&server.source.origin].phase else {
            panic!("expected login")
        };
        credential.login.clone()
    };
    server.call(&state, Action::Logout).unwrap();
    server.call(&state, login()).unwrap();
    let mut entries = state.guest_sessions.lock().unwrap();
    assert_eq!(
        expire_login(&mut entries, &server.source.origin, &old),
        Failure::Cancelled
    );
    assert!(matches!(
        entries[&server.source.origin].phase,
        Phase::Active { .. }
    ));
}
