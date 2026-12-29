use super::{
    access::{Entry, Permission, Session, agent_allows},
    cli, id,
    store::Store,
};
use crate::policy::{Agent, Command};
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use std::{fs, sync::Barrier, thread};

mod live;

#[test]
fn initialization_is_explicit_and_exclusive() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store(dir.path().join("private"));
    let run = |cmd| cli::run(&store, &[cmd], &[], &[], || Ok(100));
    assert_eq!(run("status").data.unwrap_err(), "state_unavailable");
    let id = run("init").data.unwrap()["serviceId"].clone();
    assert_eq!(run("init").data.unwrap_err(), "already_initialized");
    assert_eq!(run("status").data.unwrap()["serviceId"], id);
}

const READ: &str = "monitor.read,logs.read";
const CREATE: &[&str] = &["invite", "create", "alice", "60", "survival", READ, "600"];

pub(super) struct Fixture {
    _dir: tempfile::TempDir,
    pub(super) store: Store,
}

impl Fixture {
    pub(super) fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let store = Store(dir.path().join("auth"));
        let f = Self { _dir: dir, store };
        f.ok(&["init"]);
        f.ok(&[
            "principals",
            "create",
            "alice",
            "@service",
            READ,
            "1000",
            "logs.read",
        ]);
        f
    }

    fn at(&self, args: &[&str], input: &[u8], now: u64) -> cli::Reply {
        cli::run(
            &self.store,
            args,
            input,
            &["survival".into(), "creative".into()],
            || Ok(now),
        )
    }

    pub(super) fn ok(&self, args: &[&str]) -> Value {
        self.at(args, &[], 100).data.unwrap()
    }

    fn issue(&self, key: u8) -> Value {
        self.issue_with(key, CREATE)
    }

    fn issue_with(&self, key: u8, args: &[&str]) -> Value {
        let result = self.at(args, &[], 100);
        let normal = format!("{} {:?}", result.render(), result.events);
        let mut envelope: Value = serde_json::from_str(&result.delivery.unwrap().0).unwrap();
        assert_eq!(result.data.unwrap()["inviteId"], envelope["inviteId"]);
        assert!(!normal.contains(envelope["secret"].as_str().unwrap()));
        assert!(!normal.contains("verifier"));
        let key = SigningKey::from_bytes(&[key; 32]);
        envelope["publicKey"] = json!(hex::encode(key.verifying_key().to_bytes()));
        let message = [
            "moss-pair-v1",
            field(&envelope, "serviceId"),
            field(&envelope, "inviteId"),
            field(&envelope, "secret"),
            field(&envelope, "publicKey"),
        ]
        .join("\n");
        envelope["signature"] = json!(hex::encode(key.sign(message.as_bytes()).to_bytes()));
        envelope
    }

    fn redeem(&self, proof: &Value, now: u64) -> cli::Reply {
        self.at(&["redeem"], &serde_json::to_vec(proof).unwrap(), now)
    }

    fn pair(&self, key: u8) -> String {
        self.pair_with(key, READ)
    }

    pub(super) fn pair_with(&self, key: u8, permissions: &str) -> String {
        let mut args = CREATE.to_vec();
        args[5] = permissions;
        let request = self.redeem(&self.issue_with(key, &args), 100).data.unwrap();
        let device = self.ok(&[
            "requests",
            "approve",
            field(&request, "inviteId"),
            field(&request["applicant"], "fingerprint"),
            "survival",
            permissions,
            "500",
        ]);
        field(&device, "deviceId").to_owned()
    }

    // Test-only insertion of a non-secret session reference, using the real persistence layer.
    fn session(&self, device: &str) -> String {
        let tx = self.store.lock(false).unwrap();
        let mut state = tx.read(100).unwrap();
        let d = state.device(device).unwrap();
        let p = state.principal(&d.principal_id).unwrap();
        let id = id("ses").unwrap();
        state.sessions.push(Session {
            session_id: id.clone(),
            service_id: state.service_id.clone(),
            entry: Entry::Management,
            principal_id: p.principal_id.clone(),
            principal_revision: p.revision,
            device_id: device.into(),
            device_revision: d.revision,
            starts_at: 100,
            expires_at: 400,
            revoked_at: None,
        });
        tx.commit(state, true).unwrap();
        id
    }

    fn check(&self, id: &str, time: u64) -> super::Result<Value> {
        self.at(
            &["sessions", "check", id, "monitor.read", "survival"],
            &[],
            time,
        )
        .data
    }

    fn snapshot(&self) -> String {
        fs::read_to_string(self.store.0.join("state.json")).unwrap()
    }
}

fn field<'a>(v: &'a Value, key: &str) -> &'a str {
    v[key].as_str().unwrap()
}

#[test]
fn redemption_is_once_only_and_pending_has_no_authority() {
    let f = Fixture::new();
    let proof = f.issue(1);
    assert_eq!(f.ok(&["invite", "list"])[0]["stage"], "created");
    let req = f.redeem(&proof, 100).data.unwrap();
    assert_eq!(req["stage"], "pending");
    assert_eq!(f.ok(&["requests", "list"]), json!([req]));
    assert_eq!(f.ok(&["devices", "list"]), json!([]));
    assert_eq!(
        f.check(field(&req["applicant"], "deviceId"), 100),
        Err("session_not_found")
    );
    assert_eq!(f.redeem(&proof, 100).data, Err("invalid_stage"));
    assert_eq!(f.redeem(&f.issue(1), 100).data, Err("device_known"));
}

#[test]
fn two_independent_transactions_cannot_consume_one_invitation() {
    let f = Fixture::new();
    let proof = f.issue(2);
    let barrier = Barrier::new(2);
    let mut results = thread::scope(|s| {
        let attempt = || {
            barrier.wait();
            f.redeem(&proof, 100).data
        };
        let first = s.spawn(attempt);
        let second = s.spawn(attempt);
        [first.join().unwrap(), second.join().unwrap()]
    });
    results.sort_by_key(|r| r.is_err());
    assert!(results[0].is_ok());
    assert_eq!(results[1], Err("invalid_stage"));
    assert_eq!(f.ok(&["requests", "list"]).as_array().unwrap().len(), 1);
}

#[test]
fn wrong_service_invalid_proof_and_attempt_budget_fail_closed() {
    let f = Fixture::new();
    let proof = f.issue(3);
    let mut bad = proof.clone();
    bad["serviceId"] = json!(id("svc").unwrap());
    assert_eq!(f.redeem(&bad, 100).data, Err("service_mismatch"));
    bad = proof.clone();
    bad["secret"] = json!("00".repeat(32));
    assert_eq!(f.redeem(&bad, 100).data, Err("invalid_invitation"));
    bad = proof.clone();
    bad["publicKey"] = json!("00".repeat(32));
    assert_eq!(f.redeem(&bad, 100).data, Err("invalid_proof"));
    bad = proof.clone();
    bad["signature"] = json!("00".repeat(64));
    for _ in 0..3 {
        assert_eq!(f.redeem(&bad, 100).data, Err("invalid_proof"));
    }
    assert_eq!(f.redeem(&proof, 100).data, Err("invalid_stage"));
    assert_eq!(f.ok(&["invite", "list"])[0]["stage"], "revoked");
}

#[test]
fn offline_request_requires_the_documented_encoding() {
    let f = Fixture::new();
    let proof = f.issue(21);
    for (field_name, size, error) in [
        ("secret", 32, "invalid_invitation"),
        ("publicKey", 32, "invalid_proof"),
        ("signature", 64, "invalid_proof"),
    ] {
        let mut bad = proof.clone();
        bad[field_name] = json!("AB".repeat(size));
        assert_eq!(f.redeem(&bad, 100).data, Err(error));
    }
    assert_eq!(f.redeem(&proof, 100).data.unwrap()["stage"], "pending");
}

#[test]
fn rejected_revoked_and_expired_are_terminal_even_for_pending_requests() {
    let f = Fixture::new();
    for (n, cmd, action, stage) in [
        (1, "invite", "revoke", "revoked"),
        (2, "requests", "reject", "rejected"),
        (3, "invite", "revoke", "revoked"),
    ] {
        let proof = f.issue(n);
        if n != 1 {
            f.redeem(&proof, 100).data.unwrap();
        }
        let i = field(&proof, "inviteId");
        assert_eq!(f.ok(&[cmd, action, i])["stage"], stage);
        assert_eq!(f.redeem(&proof, 100).data, Err("invalid_stage"));
        assert_eq!(
            f.at(
                &["requests", "approve", i, "fp", "survival", READ, "300"],
                &[],
                100
            )
            .data,
            Err("invalid_stage")
        );
    }
    let late = f.issue(4);
    let pending = f.redeem(&f.issue(5), 159).data.unwrap();
    assert_eq!(f.redeem(&late, 160).data, Err("invite_expired"));
    assert_eq!(
        f.at(
            &[
                "requests",
                "approve",
                field(&pending, "inviteId"),
                field(&pending["applicant"], "fingerprint"),
                "survival",
                READ,
                "300"
            ],
            &[],
            160
        )
        .data,
        Err("invite_expired")
    );
    assert_eq!(
        f.at(&["requests", "list"], &[], 160).data.unwrap(),
        json!([])
    );
    assert_eq!(f.redeem(&late, 150).data, Err("clock_rollback"));
}

#[test]
fn approval_checks_fingerprint_scope_permissions_time_and_fresh_revision() {
    let f = Fixture::new();
    let req = f.redeem(&f.issue(10), 100).data.unwrap();
    let i = field(&req, "inviteId");
    let fp = field(&req["applicant"], "fingerprint");
    assert_eq!(f.ok(&["requests", "show", i]), req);
    for (key, scope, allow, until, code) in [
        ("unknown", "survival", READ, "500", "fingerprint_mismatch"),
        (fp, "@service", READ, "500", "scope_exceeded"),
        (fp, "creative", READ, "500", "scope_exceeded"),
        (fp, "survival", "update.deploy", "500", "scope_exceeded"),
        (fp, "survival", READ, "601", "scope_exceeded"),
        (fp, "unknown", READ, "500", "unknown_instance"),
    ] {
        assert_eq!(
            f.at(
                &["requests", "approve", i, key, scope, allow, until],
                &[],
                100
            )
            .data,
            Err(code)
        );
    }
    f.ok(&[
        "principals",
        "reauthorize",
        "alice",
        "@service",
        READ,
        "2000",
    ]);
    assert_eq!(
        f.at(
            &["requests", "approve", i, fp, "survival", READ, "500"],
            &[],
            100
        )
        .data,
        Err("invalid_stage")
    );
    assert_eq!(f.ok(&["devices", "list"]), json!([]));
}

#[test]
fn authorization_intersects_instance_permission_denial_and_session_expiry() {
    let f = Fixture::new();
    let d = f.pair(10);
    let s = f.session(&d);
    assert_eq!(
        f.ok(&["devices", "show", &d])["effectiveGrant"]["allow"],
        json!(["monitor.read"])
    );
    for (permission, target, reason) in [
        ("logs.read", "survival", "explicit_deny"),
        ("monitor.read", "creative", "access_denied"),
        ("monitor.read", "@service", "access_denied"),
        ("diagnose.run", "survival", "access_denied"),
        ("shell", "survival", "invalid_permission"),
    ] {
        assert_eq!(
            f.at(&["sessions", "check", &s, permission, target], &[], 100)
                .data,
            Err(reason)
        );
    }
    assert!(f.check(&s, 399).is_ok());
    assert_eq!(f.check(&s, 400), Err("session_expired"));
    assert_eq!(f.check(&s, 399), Err("clock_rollback"));
    assert_eq!(f.check(&s, 401), Err("session_expired"));
}

#[test]
fn one_device_revocation_survives_restart_and_preserves_other_device() {
    let f = Fixture::new();
    let d1 = f.pair(1);
    let d2 = f.pair(2);
    let (s1, s2) = (f.session(&d1), f.session(&d2));
    assert!(f.check(&s1, 100).is_ok());
    assert_eq!(
        f.ok(&["devices", "revoke", &d1])["effectiveGrant"],
        Value::Null
    );
    let reopened = Store(f.store.0.clone());
    let state = reopened.lock(false).unwrap().read(100).unwrap();
    assert_eq!(
        state.assess(&s1, Permission::Monitor, Some("survival"), 100),
        Err("device_revoked")
    );
    assert_eq!(f.redeem(&f.issue(1), 100).data, Err("device_known"));
    assert!(f.check(&s2, 100).is_ok());
    f.ok(&["sessions", "revoke", &s2]);
    assert_eq!(f.check(&s2, 100), Err("session_expired"));
}

#[test]
fn disable_reaches_all_devices_and_regrant_does_not_revive_sessions() {
    let f = Fixture::new();
    let (a, b) = (f.pair(4), f.pair(5));
    let old = [f.session(&a), f.session(&b)];
    let disabled = f.at(&["principals", "disable", "alice"], &[], 100);
    assert_eq!(disabled.data.unwrap()["revision"], 2);
    assert_eq!(
        disabled
            .events
            .iter()
            .filter(|e| e["event"] == "moss.auth.session.invalidated")
            .count(),
        2
    );
    for s in &old {
        assert_eq!(f.check(s, 100), Err("principal_disabled"));
    }
    f.ok(&[
        "principals",
        "reauthorize",
        "alice",
        "survival",
        "monitor.read",
        "600",
    ]);
    for s in &old {
        assert_eq!(f.check(s, 100), Err("stale_grant"));
    }
    assert!(f.check(&f.session(&b), 100).is_ok());
}

#[test]
fn corruption_partial_writes_and_missing_state_cannot_grant_or_reinitialize() {
    let f = Fixture::new();
    let s = f.session(&f.pair(9));
    let path = f.store.0.join("state.json");
    let original = f.snapshot();
    fs::write(f.store.0.join(".tmp-aborted"), b"{").unwrap();
    assert!(f.check(&s, 100).is_ok());
    for (bytes, error) in [
        ("{".to_owned(), "state_invalid"),
        (
            original.replace("\"schema\":1", "\"schema\":2"),
            "schema_unsupported",
        ),
        (
            original.replace("\"lastSeen\":100", "\"lastSeen\":101"),
            "state_invalid",
        ),
        (
            original.replace("\"stage\":\"approved\"", "\"stage\":\"pending\""),
            "state_invalid",
        ),
    ] {
        fs::write(&path, &bytes).unwrap();
        assert_eq!(f.check(&s, 102), Err(error));
        assert_eq!(f.snapshot(), bytes);
    }
    fs::remove_file(&path).unwrap();
    assert_eq!(f.check(&s, 102), Err("state_unavailable"));
    assert_eq!(f.at(&["init"], &[], 103).data, Err("already_initialized"));
}

#[test]
fn no_secrets_untrusted_fields_or_raw_requests_in_audit_and_replies() {
    let f = Fixture::new();
    let proof = f.issue(11);
    let secret = field(&proof, "secret");
    assert!(!f.snapshot().contains(secret));
    let mut fake = proof.clone();
    fake["uid"] = json!(0);
    fake["role"] = json!("owner");
    fake["confirmed"] = json!(true);
    fake["extra"] = json!("private-test-canary");
    let rejected = f.redeem(&fake, 100);
    assert_eq!(rejected.render()["error"]["code"], "invalid_request");
    let accepted = f.redeem(&proof, 100);
    assert!(accepted.data.is_ok());
    let unknown = f.at(&["devices", "revoke", "private-test-canary"], &[], 100);
    let mut text = f.snapshot();
    for r in [rejected, accepted, unknown] {
        text.push_str(&r.render().to_string());
        text.push_str(&json!(r.events).to_string());
        assert!(r.delivery.is_none());
        for event in r.events {
            for name in [
                "event", "time", "source", "actor", "target", "result", "reason",
            ] {
                assert!(!event[name].is_null());
            }
        }
    }
    for sensitive in [
        secret,
        field(&proof, "signature"),
        "private-test-canary",
        &hex::encode([11u8; 32]),
    ] {
        assert!(!text.contains(sensitive));
    }
}

#[test]
fn ssh_agent_cannot_use_management_commands_or_template_privileges() {
    let agent = Agent {
        id: "reader".into(),
        uid: 1001,
        instances: vec!["survival".into()],
        expires_at: 200,
        revision: 12,
        logs: false,
    };
    assert!(agent_allows(&agent, Permission::Monitor, "survival"));
    assert!(!agent_allows(&agent, Permission::Monitor, "creative"));
    for s in [
        "logs.read",
        "diagnose.run",
        "update.submit",
        "update.request",
        "update.deploy",
        "release.publish",
        "approval.decide",
        "device.manage",
        "identity.manage",
        "audit.read",
        "network.manage",
    ] {
        assert!(!agent_allows(
            &agent,
            Permission::parse(s).unwrap(),
            "survival"
        ));
    }
    for s in [
        "auth init",
        "auth status",
        "auth invite create",
        "auth requests approve a",
        "auth devices list",
        "auth sessions list",
        "auth principals disable alice",
        "auth redeem",
        "auth sessions check s monitor.read survival",
        "auth live serve 1234",
        "device-ssh",
        "auth ssh-read serve 1234",
        "auth ssh-read approve 1234 request digest monitor.read 60",
        "auth live list 1234",
        "auth live approve 1234 req digest monitor.read 20",
        "auth live revoke 1234 session",
    ] {
        assert!(Command::parse(s).is_none());
    }
}

#[test]
fn service_is_a_valid_instance_and_player_uuid_is_not_a_management_id() {
    let f = Fixture::new();
    let with_instance = cli::run(
        &f.store,
        &[
            "principals",
            "create",
            "bob",
            "service",
            "monitor.read",
            "500",
        ],
        &[],
        &["service".into()],
        || Ok(100),
    );
    assert_eq!(
        with_instance.data.unwrap()["grant"]["scope"],
        json!({"instances":["service"]})
    );
    assert_eq!(
        f.at(
            &[
                "principals",
                "create",
                "charlie",
                "survival",
                "identity.manage",
                "500"
            ],
            &[],
            100
        )
        .data,
        Err("invalid_grant")
    );
    let player_id = "c500a5c2-43a0-4107-9150-2ff590795e0f";
    let mut config: Value =
        serde_json::from_str(include_str!("../../deploy/example.json")).unwrap();
    config["instances"][0]["serverId"] = json!(player_id);
    let parsed = crate::policy::Config::parse(&serde_json::to_vec(&config).unwrap()).unwrap();
    assert_eq!(parsed.instances[0].server_id.as_deref(), Some(player_id));
    assert!(parsed.authenticate(1221, 100).is_none());
    config["instances"][0]["serverId"] = f.ok(&["status"])["serviceId"].clone();
    assert!(crate::policy::Config::parse(&serde_json::to_vec(&config).unwrap()).is_err());
    assert_eq!(
        f.at(&["principals", "disable", "owner"], &[], 100).data,
        Err("principal_not_found")
    );
}

#[test]
fn entry_grant_windows_and_both_revisions_are_checked_independently() {
    let f = Fixture::new();
    let s = f.session(&f.pair(10));
    let mut state = f.store.lock(false).unwrap().read(100).unwrap();
    let target = Some("survival");
    state.sessions[0].entry = Entry::ReadOnly;
    state.devices[0].grant.allow.insert(Permission::Deploy);
    state.principals[0].grant.allow.insert(Permission::Deploy);
    assert_eq!(
        state.assess(&s, Permission::Monitor, target, 100),
        Err("access_denied")
    );
    state.invites[0].ceiling.allow.insert(Permission::Deploy);
    state.validate().unwrap();
    assert_eq!(
        state.assess(&s, Permission::Deploy, target, 100),
        Err("entry_denied")
    );
    state.sessions[0].entry = Entry::Management;
    assert!(state.assess(&s, Permission::Deploy, target, 100).is_ok());
    state.devices[0].grant.starts_at = 110;
    assert_eq!(
        state.assess(&s, Permission::Monitor, target, 109),
        Err("grant_expired")
    );
    state.devices[0].grant.expires_at = 150;
    assert_eq!(
        state.assess(&s, Permission::Monitor, target, 150),
        Err("grant_expired")
    );
    assert!(state.assess(&s, Permission::Monitor, target, 149).is_ok());
    state.devices[0].revision += 1;
    assert_eq!(
        state.assess(&s, Permission::Monitor, target, 120),
        Err("stale_grant")
    );
    state.sessions[0].device_revision += 1;
    state.principals[0].revision += 1;
    assert_eq!(
        state.assess(&s, Permission::Monitor, target, 120),
        Err("stale_grant")
    );
    state.sessions[0].service_id = id("svc").unwrap();
    assert_eq!(
        state.assess(&s, Permission::Monitor, target, 120),
        Err("access_denied")
    );
}

#[test]
fn service_scope_does_not_supply_an_implicit_instance_target() {
    let f = Fixture::new();
    let session = f.session(&f.pair(23));
    let mut state = f.store.lock(false).unwrap().read(100).unwrap();
    let targeted = [
        Permission::Submit,
        Permission::Request,
        Permission::Deploy,
        Permission::Publish,
        Permission::Decide,
        Permission::Diagnose,
        Permission::Logs,
    ];
    for grant in [
        &mut state.principals[0].grant,
        &mut state.invites[0].ceiling,
        &mut state.devices[0].grant,
    ] {
        grant.scope = super::access::Scope::Service;
        grant.allow.extend(targeted);
        grant.allow.insert(Permission::Devices);
        grant.deny.clear();
    }
    state.validate().unwrap();
    for permission in targeted {
        assert_eq!(
            state.assess(&session, permission, None, 100),
            Err("invalid_target")
        );
        assert_eq!(
            state.assess(&session, permission, Some("survival"), 100),
            Ok(())
        );
    }
    assert_eq!(
        state.assess(&session, Permission::Devices, None, 100),
        Ok(())
    );
    assert_eq!(
        state.assess(&session, Permission::Devices, Some("survival"), 100),
        Err("invalid_target")
    );
}

#[test]
fn failed_or_abandoned_transactions_leave_the_previous_snapshot_intact() {
    let f = Fixture::new();
    let original = f.snapshot();
    let tx = f.store.lock(false).unwrap();
    let mut state = tx.read(100).unwrap();
    state.principals[0].disabled_at = Some(100);
    drop(tx);
    assert_eq!(f.snapshot(), original);
    let tx = f.store.lock(false).unwrap();
    let mut state = tx.read(100).unwrap();
    state.principals[0].revision = 0;
    assert_eq!(tx.commit(state, false), Err("state_invalid"));
    assert_eq!(f.snapshot(), original);
    let tx = f.store.lock(false).unwrap();
    let mut state = tx.read(100).unwrap();
    state.audit.front_mut().unwrap().target = "x".repeat(6 * 1024 * 1024);
    assert_eq!(tx.commit(state, true), Err("state_too_large"));
    assert_eq!(f.snapshot(), original);
    assert_eq!(f.ok(&["status"])["principals"], 1);
}

#[test]
fn malformed_cli_input_and_out_of_bounds_invites_never_return_secret_material() {
    let f = Fixture::new();
    for cmd in [
        &["invite", "create", "alice", "3601", "survival", READ, "700"][..],
        &["invite", "create", "alice", "60", "survival", READ, "1001"],
        &[
            "invite",
            "create",
            "alice",
            "60",
            "survival",
            "update.deploy",
            "600",
        ],
        &[
            "invite",
            "create",
            "alice",
            "60",
            "survival",
            READ,
            "600",
            "logs.read",
            "--uid=0",
        ],
        &["redeem", "secret"],
        &["requests", "approve", "id", "--yes"],
        &["sessions", "issue"],
    ] {
        let r = f.at(cmd, &[], 100);
        assert!(r.data.is_err() && r.delivery.is_none());
    }
    assert_eq!(
        f.at(&["redeem"], &[b'a'; 4097], 100).data,
        Err("invalid_request")
    );
    assert_eq!(f.ok(&["invite", "list"]), json!([]));
}
