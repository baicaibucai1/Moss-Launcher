use super::*;
use crate::auth::{access::Entry, live, tests::Fixture};
use ed25519_dalek::{Signer, SigningKey};
use std::{cell::Cell, fs, sync::Barrier, thread};

const UID: u32 = 51001;
const GRANT: &[&str] = &[
    "principals",
    "reauthorize",
    "alice",
    "survival",
    "monitor.read,update.request",
    "1000",
];
struct Lab {
    f: Fixture,
    cfg: Config,
    tasks: Store,
    proposal: Value,
}
fn signature(message: &[u8]) -> String {
    hex::encode(SigningKey::from_bytes(&[33; 32]).sign(message).to_bytes())
}
fn proposal(v: Value) -> Input<'static> {
    let Frame::Propose(r) = serde_json::from_value(v).unwrap() else {
        panic!()
    };
    Input::Propose(UID, r)
}
impl Lab {
    fn new() -> Self {
        let f = Fixture::new();
        f.ok(GRANT);
        let device = f.pair_with(33, "update.request");
        let tasks = Store(f.store.0.with_file_name("drill"));
        let cfg = Config::parse(include_bytes!("../../../deploy/example.json")).unwrap();
        let proposal = json!({"op":"propose","serviceId":f.ok(&["status"])["serviceId"],"deviceId":device,
            "channel":"sandbox","candidate":"demo-a","instance":"survival","expiresAt":400,"idempotencyKey":"a".repeat(32)});
        let lab = Self {
            f,
            cfg,
            tasks,
            proposal,
        };
        assert_eq!(lab.owner(&["list"]), Err("state_unavailable"));
        lab.owner(&["init"]).unwrap();
        assert_eq!(lab.owner(&["init"]), Err("already_initialized"));
        lab
    }
    fn apply(&self, input: Input<'_>, now: u64) -> Result<Value> {
        run(&self.f.store, &self.tasks, &self.cfg, input, || Ok(now))?
            .0
            .data
    }
    fn owner(&self, args: &[&str]) -> Result<Value> {
        self.apply(Input::Owner(args), 100)
    }
    fn challenge(&self, v: Value) -> (Box<Challenge>, Vec<u8>) {
        let (reply, c) = run(&self.f.store, &self.tasks, &self.cfg, proposal(v), || {
            Ok(100)
        })
        .unwrap();
        let bytes = hex::decode(reply.data.unwrap()["messageHex"].as_str().unwrap()).unwrap();
        (c.unwrap(), bytes)
    }
    fn submit(&self, v: Value) -> Result<Value> {
        let (c, msg) = self.challenge(v);
        let Frame::Prove { signature } =
            serde_json::from_value(json!({"op":"prove","signature":signature(&msg)})).unwrap()
        else {
            panic!()
        };
        self.apply(Input::Prove(c, signature), 100)
    }
    fn pending(&self) -> (String, String) {
        let receipt = self.submit(self.proposal.clone()).unwrap();
        let id = receipt["taskId"].as_str().unwrap();
        let view = self.owner(&["show", id]).unwrap();
        (id.into(), view["digest"].as_str().unwrap().into())
    }
    fn approved(&self) -> (String, String) {
        let (id, d) = self.pending();
        self.owner(&["approve", &id, &d]).unwrap();
        (id, d)
    }
    fn ledger(&self) -> Value {
        let bytes = fs::read(self.tasks.0.join("tasks.json")).unwrap();
        serde_json::from_slice::<Value>(&bytes).unwrap()["ledger"].take()
    }
    fn write_ledger(&self, v: Value) {
        let ledger: Ledger = serde_json::from_value(v).unwrap();
        let snapshot = json!({"ledger":ledger,"sha256":hash(&ledger).unwrap()});
        fs::write(
            self.tasks.0.join("tasks.json"),
            serde_json::to_vec(&snapshot).unwrap(),
        )
        .unwrap();
    }
}

#[test]
fn device_grammar_has_no_owner_session_path_or_command_fields() {
    let lab = Lab::new();
    for (key, value) in [
        ("op", "approve"),
        ("op", "check"),
        ("op", "hello"),
        ("sessionId", "ses-1"),
        ("channel", "release"),
        ("candidate", "../package"),
        ("candidate", "https://invalid.invalid"),
        ("candidate", "demo-a;echo"),
        ("digest", "forged"),
        ("uid", "0"),
        ("command", "update"),
        ("role", "owner"),
    ] {
        let mut v = lab.proposal.clone();
        v[key] = json!(value);
        assert!(serde_json::from_value::<Frame>(v).is_err());
    }
    let mut v = lab.proposal.clone();
    v.as_object_mut().unwrap().remove("instance");
    assert!(serde_json::from_value::<Frame>(v).is_err());
    assert!(serde_json::from_value::<live::Frame>(lab.proposal.clone()).is_err());
    for line in [
        "auth drill serve 51001",
        "drill list",
        "drill approve task digest",
        "drill check task digest",
    ] {
        assert!(crate::policy::Command::parse(line).is_none());
    }
    assert!(serde_json::from_value::<live::Work>(lab.proposal.clone()).is_err());
    assert!(serde_json::from_str::<Entry>(r#""localDrill""#).is_err());
    assert_eq!(
        lab.owner(&["approve", "req-1", "digest"]),
        Err("task_not_found")
    );
}

#[test]
fn fixed_references_only_accept_json_strings_and_commands_are_unique() {
    let lab = Lab::new();
    for (name, value) in [
        ("candidate", json!({"demo-a":null})),
        ("channel", json!({"sandbox":null})),
        ("instance", json!(["survival"])),
    ] {
        let mut v = lab.proposal.clone();
        v[name] = value;
        assert!(
            serde_json::from_slice::<Frame>(&serde_json::to_vec(&v).unwrap()).is_err(),
            "{name}"
        );
    }
    let text = lab.proposal.to_string();
    for field in [r#""candidate":"demo-b""#, r#""op":"prove""#] {
        let duplicate = format!("{{{field},{}", &text[1..]);
        assert!(serde_json::from_str::<Frame>(&duplicate).is_err());
    }
}

#[test]
fn two_devices_and_explicit_denial_do_not_inherit_authority() {
    let mut lab = Lab::new();
    let mut v = lab.proposal.clone();
    v["deviceId"] = json!(lab.f.pair_with(34, "monitor.read"));
    assert_eq!(lab.apply(proposal(v), 100), Err("access_denied"));
    for (key, value, err) in [
        ("instance", json!("@service"), "invalid_target"),
        ("instance", json!("creative"), "unknown_instance"),
        ("idempotencyKey", json!("malformed"), "invalid_key"),
        ("serviceId", json!("wrong"), "service_mismatch"),
        ("expiresAt", json!(501), "invalid_expiry"),
        ("expiresAt", json!(100), "invalid_expiry"),
    ] {
        let mut v = lab.proposal.clone();
        v[key] = value;
        assert_eq!(lab.apply(proposal(v), 100), Err(err));
    }
    for uid in [0, 999, 60000, 65534] {
        assert_eq!(lab.apply(Input::Open(uid), 100), Err("invalid_uid"));
    }
    lab.cfg.agents.push(crate::policy::Agent {
        id: "agent".into(),
        uid: UID,
        instances: vec!["survival".into()],
        logs: false,
        revision: 1,
        expires_at: 999,
    });
    assert_eq!(lab.apply(Input::Open(UID), 100), Err("agent_restricted"));
    lab.cfg.agents.clear();
    let mut args = GRANT.to_vec();
    args.push("update.request");
    lab.f.ok(&args);
    assert_eq!(
        lab.apply(proposal(lab.proposal.clone()), 100),
        Err("explicit_deny")
    );
    assert_eq!(lab.owner(&["list"]), Ok(json!([])));
}

#[test]
fn nonce_purpose_and_proposal_are_bound_before_submission() {
    let lab = Lab::new();
    let (old, msg) = lab.challenge(lab.proposal.clone());
    drop(old);
    let (new, _) = lab.challenge(lab.proposal.clone());
    assert_eq!(
        lab.apply(Input::Prove(new, signature(&msg)), 100),
        Err("invalid_proof")
    );
    for purpose in ["moss-local-read-v1", "moss-ssh-read-v1"] {
        let (c, msg) = lab.challenge(lab.proposal.clone());
        let wrong = String::from_utf8(msg)
            .unwrap()
            .replace("moss-local-update-drill-v1", purpose);
        assert_eq!(
            lab.apply(Input::Prove(c, signature(wrong.as_bytes())), 100),
            Err("invalid_proof")
        );
    }
    let (c, msg) = lab.challenge(lab.proposal.clone());
    fs::copy(
        lab.tasks.0.join("demo-b.json"),
        lab.tasks.0.join("demo-a.json"),
    )
    .unwrap();
    assert_eq!(
        lab.apply(Input::Prove(c, signature(&msg)), 100),
        Err("stale_plan")
    );
    let (c, msg) = lab.challenge(lab.proposal.clone());
    assert_eq!(
        lab.apply(Input::Prove(c, signature(&msg)), 115),
        Err("challenge_expired")
    );
    assert_eq!(lab.apply(Input::Owner(&["list"]), 115), Ok(json!([])));
}

#[test]
fn idempotent_reconnect_requires_proof_and_explicit_review() {
    let lab = Lab::new();
    let before = fs::read(lab.f.store.0.join("state.json")).unwrap();
    let (c, msg) = lab.challenge(lab.proposal.clone());
    let text = String::from_utf8(msg).unwrap();
    let lines: Vec<_> = text.split('\n').collect();
    assert_eq!(lines.len(), 18);
    assert_eq!(lines[0], "moss-local-update-drill-v1");
    let digest = lines[14];
    let sig = signature(text.as_bytes());
    let receipt = lab.apply(Input::Prove(c, sig.clone()), 100).unwrap();
    assert_eq!(lab.submit(lab.proposal.clone()), Ok(receipt.clone()));
    let id = receipt["taskId"].as_str().unwrap();
    let mut changed = lab.proposal.clone();
    changed["candidate"] = json!("demo-b");
    assert_eq!(lab.submit(changed), Err("idempotency_conflict"));
    assert_eq!(lab.owner(&["list"]).unwrap().as_array().unwrap().len(), 1);
    for op in ["approve", "reject"] {
        assert_eq!(lab.owner(&[op, id, digest]), Err("review_required"));
    }
    let view = lab.owner(&["show", id]).unwrap();
    assert_eq!(view["digest"], digest);
    let mut displayed = view["plan"].clone();
    displayed.sort_all_objects();
    assert_eq!(hash(&displayed).unwrap(), digest);
    assert_eq!(view["plan"]["changes"], json!(["rules"]));
    assert_eq!(lab.owner(&["approve", id, "wrong"]), Err("review_required"));
    lab.owner(&["approve", id, digest]).unwrap();
    assert_eq!(lab.owner(&["check", id, "wrong"]), Err("review_required"));
    let completed = lab.owner(&["check", id, digest]).unwrap();
    assert_eq!(completed["result"], "演练完成，未部署");
    assert_eq!(completed["deployed"], false);
    assert_eq!(lab.owner(&["check", id, digest]), Err("already_consumed"));
    assert_eq!(
        lab.submit(lab.proposal.clone()).unwrap()["phase"],
        "completed"
    );
    let ledger = lab.ledger().to_string();
    for secret in [
        &sig[..],
        lines[17],
        "messageHex",
        "/srv/",
        "publicKey",
        "secret",
    ] {
        assert!(!ledger.contains(secret));
    }
    assert_eq!(before, fs::read(lab.f.store.0.join("state.json")).unwrap());
}

#[test]
fn concurrent_owner_decisions_and_checks_each_have_one_winner() {
    let lab = Lab::new();
    let (id, d) = lab.pending();
    for (op, err) in [("approve", "invalid_stage"), ("check", "already_consumed")] {
        let gate = Barrier::new(2);
        let worker = || {
            gate.wait();
            lab.owner(&[op, &id, &d])
        };
        thread::scope(|s| {
            let a = s.spawn(worker);
            let b = s.spawn(worker);
            let replies = [a.join().unwrap(), b.join().unwrap()];
            assert_eq!(replies.iter().filter(|v| v.is_ok()).count(), 1);
            assert!(replies.contains(&Err(err)));
        });
    }
}

#[test]
fn rejected_cancelled_expired_and_clock_rollback_are_terminal_or_fail_closed() {
    for op in ["reject", "cancel", "expire"] {
        let lab = Lab::new();
        let (id, d) = lab.pending();
        if op == "reject" {
            lab.owner(&[op, &id, &d]).unwrap();
        } else {
            lab.owner(&["approve", &id, &d]).unwrap();
            if op == "cancel" {
                lab.owner(&[op, &id]).unwrap();
            }
        }
        let now = if op == "expire" { 400 } else { 100 };
        let err = if op == "expire" {
            "task_expired"
        } else {
            "invalid_stage"
        };
        assert_eq!(lab.apply(Input::Owner(&["check", &id, &d]), now), Err(err));
        assert_eq!(
            lab.apply(Input::Owner(&["approve", &id, &d]), now - 1),
            Err("clock_rollback")
        );
        assert_eq!(
            lab.apply(Input::Owner(&["approve", &id, &d]), now),
            Err(err)
        );
    }
}

#[test]
fn immediate_regrant_and_device_revocation_invalidate_frozen_revisions() {
    for device in [false, true] {
        let lab = Lab::new();
        let (id, d) = lab.approved();
        if device {
            lab.f.ok(&[
                "devices",
                "revoke",
                lab.proposal["deviceId"].as_str().unwrap(),
            ]);
        } else {
            lab.f.ok(&["principals", "disable", "alice"]);
            lab.f.ok(GRANT);
        }
        assert_eq!(lab.owner(&["check", &id, &d]), Err("task_invalidated"));
        assert!(lab.ledger()["audit"].to_string().contains("drill.revoked"));
        if !device {
            assert_eq!(
                lab.submit(lab.proposal.clone()),
                Err("idempotency_conflict")
            );
        }
    }
}

#[test]
fn changed_inputs_cannot_be_restored_to_resurrect_a_task() {
    for name in ["baseline.json", "demo-a.json", "mapping"] {
        let mut lab = Lab::new();
        let (id, d) = lab.pending();
        let path = lab.tasks.0.join(name);
        let old = if name == "mapping" {
            lab.cfg.instances[0].game_port += 1;
            vec![]
        } else {
            let old = fs::read(&path).unwrap();
            let changed = String::from_utf8(old.clone())
                .unwrap()
                .replace("\"assets\":1", "\"assets\":3");
            fs::write(&path, changed).unwrap();
            old
        };
        assert_eq!(lab.owner(&["approve", &id, &d]), Err("task_invalidated"));
        if name == "mapping" {
            lab.cfg.instances[0].game_port -= 1;
        } else {
            fs::write(path, old).unwrap();
        }
        assert_eq!(lab.owner(&["approve", &id, &d]), Err("task_invalidated"));
    }
}

#[test]
fn recovery_after_consumption_never_retries_or_releases_a_failed_check() {
    for fail in [true, false] {
        let lab = Lab::new();
        let (id, d) = lab.approved();
        let clocks = Cell::new(0);
        let result = run(
            &lab.f.store,
            &lab.tasks,
            &lab.cfg,
            Input::Owner(&["check", &id, &d]),
            || {
                clocks.set(clocks.get() + 1);
                if clocks.get() != 3 {
                    return Ok(100);
                }
                if fail {
                    return Err("clock_unavailable");
                }
                fs::write(lab.tasks.0.join("demo-a.json"), b"not a sample").unwrap();
                Ok(101)
            },
        );
        if fail {
            assert_eq!(result.err(), Some("clock_unavailable"));
        } else {
            assert_eq!(result.unwrap().0.data, Err("invalid_sample"));
        }
        let status = lab.apply(Input::Owner(&["status", &id]), 101).unwrap();
        assert_eq!(
            status["phase"],
            if fail { "interrupted" } else { "invalidated" }
        );
        assert_eq!(status["consumedAt"], 100);
        assert!(lab.apply(Input::Owner(&["check", &id, &d]), 101).is_err());
    }
}

#[test]
fn deadline_crossed_while_persisting_consumption_stops_the_final_check() {
    let lab = Lab::new();
    let (id, digest) = lab.approved();
    let calls = Cell::new(0);
    let (reply, _) = run(
        &lab.f.store,
        &lab.tasks,
        &lab.cfg,
        Input::Owner(&["check", &id, &digest]),
        || {
            calls.set(calls.get() + 1);
            Ok(if calls.get() == 3 { 400 } else { 399 })
        },
    )
    .unwrap();
    assert_eq!(reply.data, Err("task_expired"));
    let status = lab.apply(Input::Owner(&["status", &id]), 400).unwrap();
    assert_eq!(status["phase"], "expired");
    assert_eq!(status["consumedAt"], 399);
    assert_eq!(status["deployed"], false);
    assert_eq!(
        lab.apply(Input::Owner(&["check", &id, &digest]), 401),
        Err("task_expired")
    );
}

#[test]
fn checksummed_malformed_plans_and_duplicate_indexes_fail_closed() {
    let lab = Lab::new();
    lab.approved();
    let original = lab.ledger();
    for damage in ["id", "key", "plan", "review", "phase", "version"] {
        let mut altered = original.clone();
        let t = &mut altered["tasks"][0];
        match damage {
            "id" | "key" => {
                let mut duplicate = t.clone();
                if damage == "key" {
                    duplicate["taskId"] = json!(id("drill").unwrap());
                } else {
                    duplicate["plan"]["request"]["idempotencyKey"] = json!("b".repeat(32));
                    let plan: Plan = serde_json::from_value(duplicate["plan"].clone()).unwrap();
                    duplicate["digest"] = json!(plan.digest().unwrap());
                    duplicate["reviewedDigest"] = duplicate["digest"].clone();
                    duplicate["decision"]["digest"] = duplicate["digest"].clone();
                }
                altered["tasks"].as_array_mut().unwrap().push(duplicate);
            }
            "plan" => t["plan"]["mapping"] = json!("0".repeat(64)),
            "review" => t["reviewedAt"] = Value::Null,
            "phase" => t["phase"] = json!("completed"),
            _ => altered["schema"] = json!(2),
        }
        lab.write_ledger(altered);
        assert_eq!(
            lab.owner(&["list"]),
            Err(if damage == "version" {
                "schema_unsupported"
            } else {
                "state_invalid"
            })
        );
    }
}

#[test]
fn capacity_preserves_idempotency_history_and_room_for_decisions() {
    let lab = Lab::new();
    let (id, d) = lab.pending();
    let mut v = lab.ledger();
    for n in 1..ledger::CAPACITY {
        let mut t = v["tasks"][0].clone();
        t["taskId"] = json!(format!("drill-{n:032x}"));
        t["plan"]["request"]["idempotencyKey"] = json!(format!("{n:032x}"));
        let plan: Plan = serde_json::from_value(t["plan"].clone()).unwrap();
        t["digest"] = json!(plan.digest().unwrap());
        t["reviewedDigest"] = t["digest"].clone();
        v["tasks"].as_array_mut().unwrap().push(t);
    }
    lab.write_ledger(v);
    let mut other = lab.proposal.clone();
    other["idempotencyKey"] = json!("b".repeat(32));
    assert_eq!(lab.submit(other), Err("task_capacity"));
    assert_eq!(lab.submit(lab.proposal.clone()).unwrap()["taskId"], id);
    lab.owner(&["approve", &id, &d]).unwrap();
    lab.owner(&["check", &id, &d]).unwrap();
    assert_eq!(
        lab.owner(&["list"]).unwrap().as_array().unwrap().len(),
        ledger::CAPACITY
    );
}
