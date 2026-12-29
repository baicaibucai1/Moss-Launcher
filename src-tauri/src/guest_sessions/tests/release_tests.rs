use super::*;
use crate::guest_sessions::releases::Selection;
use sha2::{Digest, Sha256};
use std::{fs, path::Path};

pub(super) fn data(dir: &Path, announcements: bool) -> Vec<u8> {
    let file = dir.join("guest-policy.json");
    let mut p: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
    p["releases"] = json!([{"channel":"stable","guestVisible":true,"maintenance":true},{"channel":"beta","guestVisible":false,"maintenance":false}]);
    if announcements {
        p["presentation"] = json!(true);
        fs::write(
            dir.join("presentation.json"),
            json!({"displayName":"Synthetic","announcements":[]}).to_string(),
        )
        .unwrap();
    }
    fs::write(file, p.to_string()).unwrap();
    let mut doc = json!({"protocolVersion":2,"serverId":ID,"channel":"stable","packVersion":"Spring","minecraft":"1.21.1","files":[
        {"path":"mods/add.jar","size":3,"sha256":"b".repeat(64)},
        {"path":"mods/change.jar","size":3,"sha256":"c".repeat(64)},
        {"path":"mods/conflict.jar","size":3,"sha256":"d".repeat(64)}
    ]});
    let bytes = serde_json::to_vec_pretty(&doc).unwrap();
    fs::write(dir.join("release.json"), &bytes).unwrap();
    doc["channel"] = json!("beta");
    fs::write(dir.join("release-alt.json"), doc.to_string()).unwrap();
    bytes
}

pub(super) fn target(state: &AppState) -> String {
    use launcher_core::{
        FileProtection, MANAGED_FILES_RELATIVE_PATH, ManagedFileRecord, ManagedFileStore,
    };
    let request = serde_json::from_value(
        json!({"name":"Demo","autoJoin":false,"minecraftVersion":"1.21.1","isolation":"modded"}),
    )
    .unwrap();
    let id = state
        .instances
        .write()
        .unwrap()
        .create(&request)
        .unwrap()
        .id;
    let item = state.instance_by_id(&id).unwrap();
    let version = item.runtime_root.join("versions/1.21.1");
    fs::create_dir_all(&version).unwrap();
    fs::write(version.join("1.21.1.json"), b"{").unwrap();
    let root = item.game_root;
    for sub in ["mods", "config", "saves/demo"] {
        fs::create_dir_all(root.join(sub)).unwrap();
    }
    for file in [
        "mods/change.jar",
        "mods/delete.jar",
        "mods/conflict.jar",
        "config/local.txt",
        "saves/demo/level.dat",
        "options.txt",
    ] {
        fs::write(root.join(file), b"old").unwrap();
    }
    let hash = hex::encode(Sha256::digest(b"old"));
    let store = ManagedFileStore {
        files: ["mods/change.jar", "mods/delete.jar"]
            .into_iter()
            .map(|path| ManagedFileRecord {
                relative_path: path.into(),
                source: "v2:old".into(),
                owner: format!("server:v2:{ID}:stable"),
                expected_sha256: hash.clone(),
                applied_sha256: hash.clone(),
                updated_at: 1,
                protection: FileProtection::Managed,
            })
            .collect(),
        ..Default::default()
    };
    let path = root.join(MANAGED_FILES_RELATIVE_PATH);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, serde_json::to_vec_pretty(&store).unwrap()).unwrap();
    id
}
pub(super) fn check(v: Value) {
    assert!(
        v["channel"] == "stable"
            && v["maintenance"] == true
            && v["packVersion"] == "Spring"
            && v["minecraft"] == "1.21.1"
    );
    for category in ["added", "changed", "deleted", "conflict"] {
        assert!(v["counts"][category] == 1, "unexpected {category} count");
    }
    assert!(v["needsReview"] == true && v["entriesTruncated"] == false);
    let text = v.to_string();
    for private in [
        "sessionToken",
        "subjectId",
        "sha256",
        "Bearer ",
        "protocolVersion",
        "serverId",
        ":\\",
        "../",
        "revision",
        "b".repeat(64).as_str(),
    ] {
        assert!(!text.contains(private));
    }
}
pub(super) fn selection(id: &str, generation: &str) -> Selection {
    Selection {
        generation: generation.into(),
        request_id: "compare".into(),
        channel: "stable".into(),
        instance_id: id.into(),
    }
}

#[test]
fn channel_requires_exact_envelope_and_bound_references() {
    let reference = json!({"channel":"stable","revision":"a".repeat(64)});
    let doc = json!({"active":reference,"staged":null,"running":null,"observedAt":null,"maintenance":true});
    let parse = |v: &Value| releases::parse(&serde_json::to_vec(v).unwrap(), "stable");
    assert!(parse(&doc).unwrap().1);
    for key in doc.as_object().unwrap().keys() {
        let mut v = doc.clone();
        v.as_object_mut().unwrap().remove(key);
        assert_eq!(parse(&v).err(), Some(Failure::Invalid));
    }
    for (field, value) in [
        (
            "active",
            json!({"channel":"beta","revision":"a".repeat(64)}),
        ),
        ("active", json!(["stable", "a".repeat(64)])),
        (
            "running",
            json!({"channel":"stable","revision":"a".repeat(64),"other":true}),
        ),
        (
            "staged",
            json!({"channel":"stable","revision":"B".repeat(64)}),
        ),
        ("observedAt", json!(-1)),
        ("maintenance", Value::Null),
    ] {
        let mut v = doc.clone();
        v[field] = value;
        assert_eq!(parse(&v).err(), Some(Failure::Invalid));
    }
    let mut empty = doc;
    empty["active"] = Value::Null;
    assert_eq!(parse(&empty).err(), Some(Failure::NoRelease));
}

fn setup(capability: bool, scope: bool) -> (tempfile::TempDir, AppState, Mock, Selection) {
    let root = tempfile::tempdir().unwrap();
    let state = fresh(root.path());
    let id = target(&state);
    let server = Mock::start();
    if capability {
        server.config().descriptor["capabilities"] = json!(["sessions", "releases"]);
    }
    if scope {
        let mut body = session();
        body["scopes"] = json!(["release:read"]);
        server.config().body = body.to_string();
    }
    server.trust(&state);
    let Summary::SignedIn {
        release_generation, ..
    } = server.call(&state, login()).unwrap()
    else {
        panic!("login")
    };
    assert_eq!(release_generation.is_some(), capability && scope);
    (
        root,
        state,
        server,
        selection(&id, release_generation.as_deref().unwrap_or("forged")),
    )
}

#[test]
fn release_requires_two_grants_and_cannot_reuse_a_revoked_grant() {
    for (capability, scope) in [(true, false), (false, true), (false, false)] {
        let (_root, state, server, sel) = setup(capability, scope);
        let before = server.wire.gets.load(SeqCst);
        assert_eq!(
            releases::preview(&state, &server.source, &sel).err(),
            Some(Failure::Unauthorized)
        );
        assert_eq!(server.wire.gets.load(SeqCst), before);
    }
    for failure in [Failure::Unauthorized, Failure::Identity, Failure::Policy] {
        let (_root, state, server, sel) = setup(true, true);
        match failure {
            Failure::Unauthorized => server.config().descriptor = descriptor(),
            Failure::Identity => server.config().descriptor["serverId"] = json!(OTHER),
            _ => server.config().descriptor["admission"]["offline"] = json!("disabled"),
        }
        assert_eq!(
            releases::preview(&state, &server.source, &sel).err(),
            Some(failure)
        );
        let before = server.wire.gets.load(SeqCst);
        assert!(releases::preview(&state, &server.source, &sel).is_err());
        assert_eq!(server.wire.gets.load(SeqCst), before);
    }
}

#[test]
fn stopping_during_discovery_prevents_the_first_private_request() {
    // Mock accepts discovery only. Any unexpected private GET fails the worker.
    for event in ["early", "revoke", "expire", "logout", "cancel", "instance"] {
        let (_root, state, server, sel) = setup(true, true);
        let cancel = || {
            server
                .call(
                    &state,
                    Action::CancelRelease {
                        generation: sel.generation.clone(),
                        request_id: sel.request_id.clone(),
                    },
                )
                .unwrap()
        };
        let run = || releases::preview(&state, &server.source, &sel);
        if event == "early" {
            let before = server.wire.gets.load(SeqCst);
            cancel();
            assert_eq!(run().err(), Some(Failure::Cancelled));
            assert_eq!(server.wire.gets.load(SeqCst), before);
            continue;
        }
        server.config().pause = "GET";
        thread::scope(|scope| {
            let pending = scope.spawn(run);
            wait_for(|| server.wire.paused.load(SeqCst));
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
                "instance" => {
                    let request = serde_json::from_value(json!({
                        "name":"Other", "autoJoin":false,
                        "minecraftVersion":"1.21.1", "isolation":"modded"
                    }))
                    .unwrap();
                    let mut manager = state.instances.write().unwrap();
                    let id = manager.create(&request).unwrap().id;
                    manager.switch(&id).unwrap();
                }
                _ => {
                    cancel();
                }
            }
            server.config().pause = "";
            let error = pending.join().unwrap().err().unwrap();
            if event == "instance" {
                assert_eq!(error, Failure::Instance);
            }
        });
    }
}
