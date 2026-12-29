use super::*;
use crate::auth::{
    Result,
    live::{Effect, Frame, Input, Link, Origin, Owner, Reads, Work},
};
use crate::policy::Config;
use std::time::Instant;

struct Rig {
    f: Fixture,
    cfg: Config,
    device: String,
    service: String,
    events: Vec<Value>,
    calls: Vec<Work>,
    time: u64,
}

fn hello(service: &str, device: &str, actions: Reads) -> Input {
    Input::Device(Frame::Hello {
        service_id: service.into(),
        device_id: device.into(),
        instance: "survival".into(),
        actions,
        ttl: 200,
    })
}
fn status(seq: u32, instance: &str) -> Input {
    Input::Device(Frame::Status {
        seq,
        instance: instance.into(),
    })
}
fn logs(seq: u32, last: u16) -> Input {
    Input::Device(Frame::Logs {
        seq,
        instance: "survival".into(),
        last,
    })
}
fn sign(challenge: &Value, n: u8) -> String {
    let msg = hex::decode(field(challenge, "messageHex")).unwrap();
    hex::encode(SigningKey::from_bytes(&[n; 32]).sign(&msg).to_bytes())
}
fn proof(signature: String) -> Input {
    Input::Device(Frame::Proof { signature })
}
fn approve(req: &str, digest: &str, actions: Reads, ttl: u64) -> Input {
    Input::Admin(Owner::Approve {
        request: req.into(),
        digest: digest.into(),
        actions,
        ttl,
    })
}
fn result() -> Input {
    Input::Complete(Ok(json!({"instance":"survival","mode":"observe",
        "game":{"reachable":false},"playerHttp":{"healthy":false,"status":null},
        "gameUnit":{"active":"unknown"},"updateUnit":{"active":"unknown"},
        "admission":"unknown","runningVersion":"unknown"})))
}
impl Rig {
    fn new() -> Self {
        let f = Fixture::new();
        f.ok(&[
            "principals",
            "reauthorize",
            "alice",
            "@service",
            READ,
            "1000",
        ]);
        let device = f.pair(31);
        let service = field(&f.ok(&["status"]), "serviceId").into();
        let cfg = Config::parse(include_bytes!("../../../deploy/example.json")).unwrap();
        Self {
            f,
            cfg,
            device,
            service,
            events: vec![],
            calls: vec![],
            time: 100,
        }
    }
    fn run(&mut self, l: &mut Link, input: Input) -> Result<Value> {
        l.handle(
            &self.f.store,
            &self.cfg,
            input,
            || Ok(self.time),
            |e| match e {
                Effect::Reply(v) => Ok(v),
                Effect::Dispatch(work) => {
                    work.resolve(&self.cfg)?;
                    self.calls.push(work);
                    Ok(json!("sent"))
                }
            },
            |v| self.events.push(v),
        )
    }
    fn challenge(&mut self, l: &mut Link) -> Value {
        self.run(l, hello(&self.service, &self.device, Reads::Both))
            .unwrap()
    }
    fn pending(&mut self, l: &mut Link) -> String {
        let c = self.challenge(l);
        let v = self.run(l, proof(sign(&c, 31))).unwrap();
        assert!(l.pending());
        field(&v, "requestId").into()
    }
    fn show(&mut self, l: &mut Link, r: &str) -> String {
        let v = self
            .run(l, Input::Admin(Owner::Show { request: r.into() }))
            .unwrap();
        assert_eq!(v["proposal"]["principalId"], "alice");
        assert_eq!(v["proposal"]["deviceId"], self.device);
        assert_eq!(field(&v["proposal"], "fingerprint").len(), 64);
        field(&v, "digest").into()
    }
    fn active(&mut self, actions: Reads) -> (Link, String) {
        let mut l = Link::new(1001).unwrap();
        let req = self.pending(&mut l);
        let digest = self.show(&mut l, &req);
        let v = self
            .run(&mut l, approve(&req, &digest, actions, 90))
            .unwrap();
        assert!(l.active() && l.deadline() > Instant::now());
        (l, field(&v, "sessionId").to_owned())
    }
}

#[test]
fn challenge_binds_service_device_key_connection_and_every_signed_field() {
    let mut t = Rig::new();
    assert!(Link::new(0).is_err());
    for (service, device, code) in [
        (id("svc").unwrap(), t.device.clone(), "service_mismatch"),
        (t.service.clone(), id("dev").unwrap(), "device_not_found"),
    ] {
        assert_eq!(
            t.run(
                &mut Link::new(1001).unwrap(),
                hello(&service, &device, Reads::Monitor)
            ),
            Err(code)
        );
    }
    let mut first = Link::new(1001).unwrap();
    let one = t.challenge(&mut first);
    let msg = String::from_utf8(hex::decode(field(&one, "messageHex")).unwrap()).unwrap();
    let lines: Vec<_> = msg.split('\n').collect();
    assert_eq!(lines.len(), 18);
    assert_eq!(lines[0], "moss-local-read-v1");
    assert_eq!(
        &lines[1..4],
        &[t.service.as_str(), "alice", t.device.as_str()]
    );
    assert_eq!(lines[9], "survival");
    assert_eq!(lines[11], READ);
    assert_eq!(lines[17].len(), 64);
    let signature = sign(&one, 31);
    for change in [
        "connection",
        "target",
        "wrong_key",
        "wrong_service",
        "invitation",
    ] {
        let mut second = Link::new(1001).unwrap();
        let other = t.challenge(&mut second);
        let mut bytes = hex::decode(field(&other, "messageHex")).unwrap();
        let altered = match change {
            "connection" => signature.clone(),
            "wrong_key" => sign(&other, 32),
            _ => {
                let index = match change {
                    "target" => 9,
                    "wrong_service" => 1,
                    _ => 0,
                };
                let offset = bytes
                    .split(|&c| c == b'\n')
                    .take(index)
                    .map(|s| s.len() + 1)
                    .sum::<usize>();
                bytes[offset] = b'X';
                hex::encode(SigningKey::from_bytes(&[31; 32]).sign(&bytes).to_bytes())
            }
        };
        assert_eq!(t.run(&mut second, proof(altered)), Err("invalid_proof"));
        assert!(second.closed());
        assert!(t.run(&mut second, proof(sign(&other, 31))).is_err());
    }
    assert!(t.run(&mut first, proof(signature.clone())).is_ok());
    assert_eq!(t.run(&mut first, proof(signature)), Err("invalid_stage"));
    assert!(t.calls.is_empty());
}

#[test]
fn ssh_proof_requires_the_exact_purpose_and_host_even_on_the_same_challenge() {
    let mut t = Rig::new();
    let pin = "ab".repeat(32);
    for value in [
        "0".repeat(64),
        pin.to_uppercase(),
        format!("{pin}\n"),
        "bad".into(),
    ] {
        assert!(Origin::ssh(&value).is_err());
    }
    for change in ["purpose", "host", "local", "replay"] {
        let mut l = Link::open(1001, Origin::ssh(&pin).unwrap()).unwrap();
        let c = t.challenge(&mut l);
        let message = String::from_utf8(hex::decode(field(&c, "messageHex")).unwrap()).unwrap();
        let mut lines = message.split('\n').collect::<Vec<_>>();
        assert_eq!(lines.len(), 19);
        assert_eq!(lines[0], "moss-ssh-read-v1");
        assert_eq!(lines[18], pin);
        let wrong_host = "cd".repeat(32);
        match change {
            "purpose" => lines[0] = "moss-local-read-v1",
            "host" => lines[18] = &wrong_host,
            "local" => {
                lines[0] = "moss-local-read-v1";
                lines.pop();
            }
            _ => {
                l = Link::open(1001, Origin::ssh(&pin).unwrap()).unwrap();
                t.challenge(&mut l);
            }
        }
        let sig = hex::encode(
            SigningKey::from_bytes(&[31; 32])
                .sign(lines.join("\n").as_bytes())
                .to_bytes(),
        );
        assert_eq!(t.run(&mut l, proof(sig)), Err("invalid_proof"));
        assert!(l.closed());
    }
    assert!(t.calls.is_empty());
}

#[test]
fn ssh_and_local_reviews_sessions_and_audits_are_disjoint() {
    use sha2::{Digest, Sha256};
    let mut t = Rig::new();
    let pin = "ba".repeat(32);
    let mut local = Link::new(1001).unwrap();
    let mut ssh = Link::open(1001, Origin::ssh(&pin).unwrap()).unwrap();
    let lr = t.pending(&mut local);
    let sr = t.pending(&mut ssh);
    let ld = t.show(&mut local, &lr);
    let sd = t.show(&mut ssh, &sr);
    let mut view = t.run(&mut ssh, Input::Admin(Owner::List {})).unwrap()[0]["proposal"].take();
    assert_eq!(view["hostKeySha256"], pin);
    assert_eq!(view["entry"], "sshReadOnly");
    for field in ["entry", "hostKeySha256"] {
        let saved = view[field].take();
        let forged = hex::encode(Sha256::digest(serde_json::to_vec(&view).unwrap()));
        assert_eq!(
            t.run(&mut ssh, approve(&sr, &forged, Reads::Monitor, 20)),
            Err("review_required")
        );
        view[field] = saved;
    }
    assert_eq!(
        t.run(&mut local, approve(&lr, &sd, Reads::Both, 10)),
        Err("review_required")
    );
    assert_eq!(
        t.run(&mut ssh, approve(&sr, &ld, Reads::Both, 10)),
        Err("review_required")
    );
    let la = t
        .run(&mut local, approve(&lr, &ld, Reads::Both, 10))
        .unwrap();
    let sa = t
        .run(&mut ssh, approve(&sr, &sd, Reads::Monitor, 10))
        .unwrap();
    let ls = field(&la, "sessionId");
    let ss = field(&sa, "sessionId");
    assert_ne!(ss, ls);
    assert_eq!(sa["hostKeySha256"], pin);
    let session = t.run(&mut ssh, Input::Admin(Owner::List {})).unwrap()[0]["session"].take();
    assert_eq!(session["entry"], "sshReadOnly");
    assert!(serde_json::from_value::<Session>(session).is_err());
    for (l, wrong) in [(&mut local, ss), (&mut ssh, ls)] {
        assert_eq!(
            t.run(
                l,
                Input::Admin(Owner::Revoke {
                    session: wrong.into()
                })
            ),
            Err("invalid_stage")
        );
    }
    assert_eq!(t.run(&mut ssh, logs(1, 1)), Err("scope_exceeded"));
    assert!(t.calls.is_empty());
    t.run(&mut ssh, status(2, "survival")).unwrap();
    assert!(t.calls[0].ssh);
    t.f.ok(&["devices", "revoke", &t.device]);
    assert_eq!(t.run(&mut ssh, result()), Err("device_revoked"));
    assert_eq!(t.events.last().unwrap()["source"], "ssh.device");
    let audit = t.f.snapshot();
    for word in [&pin, "sshReadOnly", "local.device", "ssh.device", ss, ls] {
        assert!(audit.contains(word));
    }
}

#[test]
fn concurrent_proofs_can_produce_only_one_pending_request() {
    let mut t = Rig::new();
    let mut l = Link::new(1001).unwrap();
    let sig = sign(&t.challenge(&mut l), 31);
    let start = Barrier::new(2);
    let shared = std::sync::Mutex::new((t, l));
    let results = thread::scope(|s| {
        let submit = || {
            start.wait();
            let mut locked = shared.lock().unwrap();
            let (t, l) = &mut *locked;
            t.run(l, proof(sig.clone()))
        };
        let a = s.spawn(submit);
        let b = s.spawn(submit);
        [a.join().unwrap(), b.join().unwrap()]
    });
    assert_eq!(results.iter().filter(|r| r.is_ok()).count(), 1);
    assert!(results.contains(&Err("invalid_stage")));
}

#[test]
fn pending_owner_decision_is_specific_narrow_and_single_use() {
    let mut t = Rig::new();
    let mut l = Link::new(1001).unwrap();
    let request = t.pending(&mut l);
    let list = t.run(&mut l, Input::Admin(Owner::List {})).unwrap();
    assert_eq!(list[0]["proposal"]["requestId"], request);
    assert_eq!(
        t.run(&mut l, approve(&request, "bad", Reads::Both, 80)),
        Err("review_required")
    );
    let digest = t.show(&mut l, &request);
    assert_eq!(
        t.run(&mut l, approve("wrong", &digest, Reads::Monitor, 30)),
        Err("invalid_stage")
    );
    assert_eq!(
        t.run(&mut l, approve(&request, "bad", Reads::Monitor, 30)),
        Err("review_required")
    );
    assert_eq!(
        t.run(&mut l, approve(&request, &digest, Reads::Both, 201)),
        Err("scope_exceeded")
    );
    let active = t
        .run(&mut l, approve(&request, &digest, Reads::Monitor, 40))
        .unwrap();
    assert_eq!(active["expiresAt"], 140);
    assert_eq!(
        t.run(&mut l, approve(&request, &digest, Reads::Both, 80)),
        Err("invalid_stage")
    );
    assert_eq!(t.run(&mut l, logs(1, 1)), Err("scope_exceeded"));
    assert_eq!(t.run(&mut l, status(2, "creative")), Err("scope_exceeded"));
    assert_eq!(t.run(&mut l, status(3, "@service")), Err("scope_exceeded"));
    assert!(t.calls.is_empty());
    t.run(&mut l, status(4, "survival")).unwrap();
    assert_eq!(t.calls[0].query.action(), "monitor.read");
    assert_eq!(t.run(&mut l, result()).unwrap()["seq"], 4);
    assert_eq!(
        t.run(&mut l, status(4, "survival")),
        Err("invalid_sequence")
    );
    assert_eq!(t.calls.len(), 1);
}

#[test]
fn expiry_rejection_disconnect_and_restart_never_restore_authority() {
    for mode in [
        "proof",
        "pending",
        "rejected",
        "closed",
        "premature",
        "approved",
    ] {
        let mut t = Rig::new();
        let mut l = Link::new(1001).unwrap();
        if mode == "proof" {
            let sig = sign(&t.challenge(&mut l), 31);
            t.time = 115;
            assert_eq!(t.run(&mut l, proof(sig)), Err("challenge_expired"));
        } else {
            let req = t.pending(&mut l);
            let digest = t.show(&mut l, &req);
            match mode {
                "pending" => {
                    t.time = 160;
                    assert_eq!(
                        t.run(&mut l, approve(&req, &digest, Reads::Both, 10)),
                        Err("approval_expired")
                    );
                }
                "rejected" => {
                    t.run(
                        &mut l,
                        Input::Admin(Owner::Reject {
                            request: req.clone(),
                        }),
                    )
                    .unwrap();
                }
                "closed" => {
                    assert!(t.run(&mut l, Input::End("disconnected")).is_err());
                }
                "premature" => {
                    assert_eq!(t.run(&mut l, status(1, "survival")), Err("invalid_stage"));
                }
                _ => {
                    t.run(&mut l, approve(&req, &digest, Reads::Both, 1))
                        .unwrap();
                    t.time = 101;
                    assert_eq!(t.run(&mut l, status(1, "survival")), Err("session_expired"));
                }
            }
            assert!(
                t.run(&mut l, approve(&req, &digest, Reads::Both, 10))
                    .is_err()
            );
            let mut restart = Link::new(1001).unwrap();
            assert!(
                t.run(&mut restart, approve(&req, &digest, Reads::Both, 10))
                    .is_err()
            );
            assert_eq!(
                t.run(&mut restart, status(1, "survival")),
                Err("invalid_stage")
            );
        }
        assert!(l.closed() && t.calls.is_empty());
    }
}

#[test]
fn blocked_before_query_or_while_in_flight_never_delivers_results() {
    for issue in [
        "disabled",
        "reauthorized",
        "revoked",
        "replaced",
        "corrupt",
        "owner",
        "wrong_reply",
    ] {
        for during in [true, false] {
            if issue == "wrong_reply" && !during {
                continue;
            }
            let mut t = Rig::new();
            let (mut l, sid) = t.active(Reads::Both);
            if during {
                t.run(&mut l, status(1, "survival")).unwrap();
            }
            match issue {
                "disabled" => {
                    t.f.ok(&["principals", "disable", "alice"]);
                }
                "reauthorized" => {
                    t.f.ok(&["principals", "disable", "alice"]);
                    t.f.ok(&[
                        "principals",
                        "reauthorize",
                        "alice",
                        "@service",
                        READ,
                        "1000",
                    ]);
                }
                "revoked" => {
                    t.f.ok(&["devices", "revoke", &t.device]);
                    assert_eq!(t.f.redeem(&t.f.issue(31), 100).data, Err("device_known"));
                }
                "replaced" => {
                    t.cfg.instances[0].root = "/srv/replaced".into();
                    if during {
                        assert!(t.calls[0].resolve(&t.cfg).is_err());
                    }
                }
                "corrupt" => fs::write(t.f.store.0.join("state.json"), b"{").unwrap(),
                "owner" => {
                    t.run(&mut l, Input::Admin(Owner::Revoke { session: sid }))
                        .unwrap();
                }
                _ => {}
            }
            let input = if issue == "wrong_reply" {
                Input::Complete(Ok(json!({"instance":"creative"})))
            } else if during {
                result()
            } else {
                status(1, "survival")
            };
            assert!(t.run(&mut l, input).is_err(), "{issue}");
            assert!(l.closed());
            assert_eq!(t.calls.len(), usize::from(during));
            assert!(t.run(&mut l, status(2, "survival")).is_err());
        }
    }
}

#[test]
fn audit_omits_proof_nonce_and_log_contents_and_no_session_is_persisted() {
    let mut t = Rig::new();
    let mut l = Link::new(1001).unwrap();
    let msg = t.challenge(&mut l);
    let sig = sign(&msg, 31);
    let req = t.run(&mut l, proof(sig.clone())).unwrap();
    let r = field(&req, "requestId");
    let d = t.show(&mut l, r);
    let v = t.run(&mut l, approve(r, &d, Reads::Logs, 40)).unwrap();
    let sid = field(&v, "sessionId");
    for (seq, n) in [(1, 0), (2, 51)] {
        assert_eq!(t.run(&mut l, logs(seq, n)), Err("invalid_limit"));
    }
    assert!(t.calls.is_empty());
    t.run(&mut l, logs(3, 50)).unwrap();
    assert_eq!(
        t.run(
            &mut l,
            Input::Complete(Ok(
                json!({"instance":"survival","mode":"events-only","events":["fixture-log-canary"]}),
            )),
        ),
        Err("invalid_observation")
    );
    assert_eq!(t.f.check(sid, 100), Err("session_not_found"));
    let audit = format!("{}{}", json!(t.events), t.f.snapshot());
    let message = String::from_utf8(hex::decode(field(&msg, "messageHex")).unwrap()).unwrap();
    for s in [
        field(&msg, "messageHex"),
        message.lines().last().unwrap(),
        &sig,
        "fixture-log-canary",
    ] {
        assert!(!audit.contains(s))
    }
    for s in [
        sid,
        r,
        &t.device,
        "alice",
        "survival",
        "local.device",
        "logs.read",
        "invalid_limit",
    ] {
        assert!(audit.contains(s))
    }
}

#[test]
fn no_owner_operations_session_ids_or_extra_fields_on_the_device_channel() {
    for frame in [
        r#"{"op":"approve","request":"r"}"#,
        r#"{"op":"status","seq":1,"instance":"a","role":"owner"}"#,
        r#"{"op":"proof","signature":"abc","instance":"creative"}"#,
        r#"{"op":"resume","sessionId":"s"}"#,
        r#"{"op":"logs","seq":1,"instance":"a","last":1,"path":"/tmp"}"#,
        r#"{"op":"status","seq":1,"seq":2,"instance":"a"}"#,
        r#"{"op":"status","seq":1,"instance":"a","uid":0}"#,
        r#"{"op":"status","seq":1,"instance":"a","sessionId":"s"}"#,
    ] {
        assert!(serde_json::from_str::<Frame>(frame).is_err());
    }
}

#[test]
fn pending_approval_checks_the_current_policy_and_both_revisions() {
    for (change, code) in [
        ("mapping", "stale_target"),
        ("disabled", "principal_disabled"),
        ("reauthorized", "stale_grant"),
        ("device", "device_revoked"),
        ("agent", "agent_restricted"),
    ] {
        let mut t = Rig::new();
        let mut l = Link::new(1001).unwrap();
        let r = t.pending(&mut l);
        let digest = t.show(&mut l, &r);
        match change {
            "mapping" => t.cfg.instances[0].game_port += 1,
            "disabled" => {
                t.f.ok(&["principals", "disable", "alice"]);
            }
            "reauthorized" => {
                t.f.ok(&[
                    "principals",
                    "reauthorize",
                    "alice",
                    "@service",
                    READ,
                    "1000",
                ]);
            }
            "device" => {
                t.f.ok(&["devices", "revoke", &t.device]);
            }
            _ => t.cfg.agents.push(Agent {
                id: "other".into(),
                uid: 1001,
                revision: 1,
                instances: vec!["survival".into()],
                expires_at: 300,
                logs: false,
            }),
        }
        assert_eq!(
            t.run(&mut l, approve(&r, &digest, Reads::Monitor, 30)),
            Err(code)
        );
        assert!(t.calls.is_empty() && l.closed());
    }
}

#[test]
fn a_slow_commit_cannot_extend_the_challenge_or_approval_window() {
    for approval in [false, true] {
        let mut t = Rig::new();
        let mut l = Link::new(1001).unwrap();
        let (input, deadline) = if approval {
            let r = t.pending(&mut l);
            let digest = t.show(&mut l, &r);
            (approve(&r, &digest, Reads::Monitor, 100), 160)
        } else {
            let c = t.challenge(&mut l);
            (proof(sign(&c, 31)), 115)
        };
        let ticks = std::cell::Cell::new(0);
        let answer: Result<()> = l.handle(
            &t.f.store,
            &t.cfg,
            input,
            || {
                ticks.set(ticks.get() + 1);
                Ok(if ticks.get() <= 2 {
                    deadline - 1
                } else {
                    deadline
                })
            },
            |_| panic!("late transition emitted"),
            |v| t.events.push(v),
        );
        assert_eq!(answer, Err("deadline_expired"));
        assert!(l.closed());
        assert_eq!(t.events.last().unwrap()["reason"], "deadline_expired");
    }
}

#[test]
fn denial_is_inherited_and_shortest_grant_caps_the_session() {
    let mut t = Rig::new();
    t.f.ok(&[
        "principals",
        "reauthorize",
        "alice",
        "survival",
        READ,
        "130",
        "logs.read",
    ]);
    let mut l = Link::new(1001).unwrap();
    assert_eq!(
        t.run(&mut l, hello(&t.service, &t.device, Reads::Both)),
        Err("explicit_deny")
    );
    let mut l = Link::new(1001).unwrap();
    let c = t
        .run(&mut l, hello(&t.service, &t.device, Reads::Monitor))
        .unwrap();
    let pending = t.run(&mut l, proof(sign(&c, 31))).unwrap();
    let r = field(&pending, "requestId");
    let d = t.show(&mut l, r);
    assert_eq!(
        t.run(&mut l, approve(r, &d, Reads::Both, 80)),
        Err("scope_exceeded")
    );
    let a = t.run(&mut l, approve(r, &d, Reads::Monitor, 80)).unwrap();
    assert_eq!(a["expiresAt"], 130);
    t.time = 130;
    assert_eq!(t.run(&mut l, status(1, "survival")), Err("session_expired"));
    assert!(l.closed() && t.calls.is_empty());
}

#[test]
fn worker_results_must_match_the_authorized_query_and_event_limit() {
    let event = json!({"kind":"ready", "level":"info"});
    for data in [
        json!({"instance":"survival", "mode":"events-only", "events":[event,event]}),
        json!({"instance":"survival", "mode":"events-only", "events":[event],"text":"raw"}),
        json!({"instance":"survival", "mode":"events-only", "events":[{"kind":"raw","level":"info"}]}),
        json!({"instance":"survival", "mode":"observe", "events":[]}),
    ] {
        let mut t = Rig::new();
        let (mut l, _) = t.active(Reads::Logs);
        t.run(&mut l, logs(1, 1)).unwrap();
        assert_eq!(
            t.run(&mut l, Input::Complete(Ok(data))),
            Err("invalid_observation")
        );
        assert!(l.closed());
    }
    let mut t = Rig::new();
    let (mut l, _) = t.active(Reads::Monitor);
    t.run(&mut l, status(1, "survival")).unwrap();
    let Input::Complete(Ok(mut bad)) = result() else {
        unreachable!()
    };
    bad["game"]["players"] = json!(["private-player-name"]);
    assert_eq!(
        t.run(&mut l, Input::Complete(Ok(bad))),
        Err("invalid_observation")
    );
    assert!(l.closed());
}
