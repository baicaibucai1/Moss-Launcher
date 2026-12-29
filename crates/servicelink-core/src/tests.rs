use super::*;
use ed25519_dalek::{Signature, Signer, SigningKey};
use serde_json::{Value, json};
use std::{cell::Cell, collections::VecDeque, rc::Rc};

struct Device {
    key: SigningKey,
    calls: Rc<Cell<u32>>,
    refuse: bool,
    cancel: Option<Cancellation>,
}
impl Device {
    fn new() -> Self {
        let mut seed = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *seed).unwrap();
        Self {
            key: SigningKey::from_bytes(&seed),
            calls: Rc::default(),
            refuse: false,
            cancel: None,
        }
    }
}
impl DeviceSigner for Device {
    fn public_key(&self) -> [u8; 32] {
        self.key.verifying_key().to_bytes()
    }
    fn sign_once(self, proof: VerifiedChallenge) -> Result<[u8; 64], SignError> {
        self.calls.set(self.calls.get() + 1);
        if let Some(token) = self.cancel {
            token.cancel();
        }
        if self.refuse {
            return Err(SignError);
        }
        Ok(self.key.sign(proof.as_bytes()).to_bytes())
    }
}
struct Stream {
    bootstrap: Option<HelloStart>,
    peer: Peer,
    inbound: VecDeque<u8>,
    outbound: Vec<u8>,
    eof: bool,
    closed: Rc<Cell<bool>>,
    chunk: usize,
    cancel_on_read: Option<Cancellation>,
}
impl VerifiedTransport for Stream {
    fn take_hello_start(&mut self) -> Option<HelloStart> {
        self.bootstrap.take()
    }
    fn peer(&self) -> Peer {
        self.peer
    }
    fn try_read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        assert!(!self.closed.get());
        if self.inbound.is_empty() {
            return if self.eof {
                Ok(0)
            } else {
                Err(io::ErrorKind::WouldBlock.into())
            };
        }
        let n = self.chunk.min(dst.len()).min(self.inbound.len());
        for b in &mut dst[..n] {
            *b = self.inbound.pop_front().unwrap();
        }
        if let Some(token) = self.cancel_on_read.take() {
            token.cancel();
        }
        Ok(n)
    }
    fn try_write(&mut self, src: &[u8]) -> io::Result<usize> {
        assert!(!self.closed.get());
        if self.chunk == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let n = self.chunk.min(src.len());
        self.outbound.extend_from_slice(&src[..n]);
        Ok(n)
    }
    fn close(&mut self) {
        assert!(!self.closed.replace(true));
    }
}
const START: u64 = 1_800_000_000;
const REQ: &str = "req-12345678123456781234567812345678";
const BOTH: &str = "monitor.read,logs.read";
type App = Client<Stream, Device>;
fn setup() -> (Stream, Device, Target) {
    let signer = Device::new();
    let peer = Peer {
        uid: 52001,
        host_key_sha256: [0x9a; 32],
    };
    let stream = Stream {
        bootstrap: None,
        peer,
        inbound: VecDeque::new(),
        outbound: Vec::new(),
        eof: false,
        closed: Rc::default(),
        chunk: usize::MAX,
        cancel_on_read: None,
    };
    let target = Target {
        peer,
        service_id: format!("svc-{}", "ab".repeat(16)),
        principal_id: "qa".into(),
        principal_revision: 2,
        device_id: format!("dev-{}", "cd".repeat(16)),
        device_revision: 3,
        device_fingerprint: Sha256::digest(signer.public_key()).into(),
        instance: "survival".into(),
        mapping: [0x45; 32],
        actions: Reads::Both,
        ttl: 180,
    };
    (stream, signer, target)
}
fn client(actions: Reads) -> App {
    let (stream, signer, mut target) = setup();
    target.actions = actions;
    let mut c = Client::new(stream, signer, target).unwrap();
    c.last.wall = START;
    c.clock = Some(c.last);
    c
}
fn message(c: &App) -> String {
    let t = &c.target;
    format!(
        "moss-ssh-read-v1\n{}\nqa\n{}\n{}\n2\n3\nconn-{}\n{REQ}\nsurvival\n{}\n{}\n180\n1800000000\n1800000015\n1800000060\n1800000180\n{}\n{}",
        t.service_id,
        t.device_id,
        hex::encode(t.device_fingerprint),
        "1".repeat(32),
        "45".repeat(32),
        t.actions.wire(),
        "cd".repeat(32),
        "9a".repeat(32)
    )
}
fn challenge(msg: &str) -> Value {
    json!({"stage":"challenge","messageHex":hex::encode(msg),"proofUntil":START+15})
}
fn pending() -> Value {
    json!({"stage":"pending","requestId":REQ,"reviewUntil":START+60})
}
fn approval(actions: &str) -> Value {
    json!({"stage":"active","entry":"sshReadOnly","hostKeySha256":"9a".repeat(32),"requestId":REQ,
        "sessionId":format!("ses-{}","03".repeat(16)),"instance":"survival","actions":actions,"expiresAt":START+90})
}
fn monitor() -> Value {
    json!({"seq":1,"observation":{"mode":"observe","instance":"survival",
        "game":{"reachable":true,"online":0,"max":15,"protocol":null,"latencyMs":0},
        "playerHttp":{"healthy":false,"status":null},
        "gameUnit":{"active":"active","restarts":0,"memoryBytes":null},
        "updateUnit":{"active":"unknown","restarts":null,"memoryBytes":0}}})
}
fn events(seq: u32) -> Value {
    json!({"seq":seq,"observation":{"mode":"events-only","instance":"survival",
        "events":[{"kind":"join","level":"info"},{"kind":"tick_lag","level":"warn"}]}})
}
fn ok(data: Value) -> String {
    format!("{}\n", json!({"ok":true,"data":data}))
}
impl App {
    fn feed(&mut self, raw: &str) {
        self.stream.inbound.extend(raw.bytes());
    }
    fn respond(&mut self, data: Value) {
        self.feed(&ok(data));
    }
    fn write_frame(&mut self) -> Value {
        for _ in 0..MAX_REQUEST {
            assert!(self.poll().unwrap().is_none());
            if self.stream.outbound.ends_with(b"\n") {
                return serde_json::from_slice(&std::mem::take(&mut self.stream.outbound)).unwrap();
            }
        }
        panic!("no complete request")
    }
    fn deliver(&mut self) -> Delivery {
        for _ in 0..MAX_RESPONSE {
            if let Some(d) = self.poll().unwrap() {
                return d;
            }
        }
        panic!("no complete reply")
    }
    fn update(&mut self) -> Update {
        let d = self.deliver();
        self.accept(d).unwrap()
    }
    fn prove(&mut self) {
        let hello = self.write_frame();
        assert_eq!(
            hello,
            json!({"op":"hello","serviceId":self.target.service_id,"deviceId":self.target.device_id,
            "instance":"survival","actions":self.target.actions.wire(),"ttl":180})
        );
        let signer = self.signer.as_ref().unwrap();
        let key = signer.key.verifying_key();
        let calls = signer.calls.clone();
        let msg = message(self);
        self.respond(challenge(&msg));
        let proof = self.write_frame();
        assert_eq!(proof["op"], "proof");
        assert_eq!(proof.as_object().unwrap().len(), 2);
        let signature = hex::decode(proof["signature"].as_str().unwrap()).unwrap();
        key.verify_strict(msg.as_bytes(), &Signature::from_slice(&signature).unwrap())
            .unwrap();
        assert_eq!(calls.get(), 1);
        assert!(self.signer.is_none());
    }
    fn wait_owner(&mut self) {
        self.prove();
        self.respond(pending());
        assert_eq!(self.update(), Update::Pending);
    }
    fn approve(&mut self, actions: Reads) {
        self.wait_owner();
        self.respond(approval(actions.wire()));
        assert_eq!(
            self.update(),
            Update::Approved {
                actions,
                expires_at: START + 90
            }
        );
    }
    fn fail(&mut self, error: Error) {
        assert_eq!(self.poll().err(), Some(error));
        assert!(self.stream.closed.get());
        assert!(self.signer.is_none() && self.input.is_empty() && self.output.is_empty());
        assert_eq!(self.poll().err(), Some(Error::Closed));
        assert_eq!(self.status(), Err(Error::Closed));
    }
}

#[test]
fn bootstrap_marker_rejects_future_stale_and_pre_hello_challenges() {
    for case in 0..3 {
        let mut c = client(Reads::Both);
        let calls = c.signer.as_ref().unwrap().calls.clone();
        let mut mark = c.last;
        match case {
            0 => mark.wall += 1,
            1 => mark.mono -= Duration::from_secs(15),
            _ => {
                c.last.wall += 2;
                c.clock = Some(c.last);
                mark.wall += 1;
                mark.mono -= Duration::from_secs(1);
            }
        }
        c.stream.bootstrap = Some(HelloStart(mark));
        if case == 2 {
            c.write_frame();
            c.respond(challenge(&message(&c)));
        }
        c.fail(if case == 0 {
            Error::Clock
        } else {
            Error::Expired
        });
        assert_eq!(calls.get(), 0);
    }
}

#[test]
fn transport_and_pairing_are_independent_prerequisites() {
    for n in 0..14 {
        let (mut s, key, mut t) = setup();
        match n {
            0 => s.peer.uid += 1,
            1 => s.peer.host_key_sha256 = [1; 32],
            2 => t.device_fingerprint = [0; 32],
            3 => t.principal_id = "owner".into(),
            4 => t.service_id.make_ascii_uppercase(),
            5 => t.device_id.truncate(12),
            6 => t.instance = "qa\nlogs".into(),
            7 => t.ttl = 301,
            8 => t.ttl = 0,
            9 => t.device_revision = 0,
            10 => t.principal_revision = 0,
            11 => {
                t.peer.uid = 0;
                s.peer = t.peer;
            }
            12 => {
                t.peer.uid = 60000;
                s.peer = t.peer;
            }
            _ => {
                t.peer.host_key_sha256 = [0; 32];
                s.peer = t.peer;
            }
        }
        let calls = key.calls.clone();
        let closed = s.closed.clone();
        assert_eq!(Client::new(s, key, t).err(), Some(Error::Binding));
        assert!(closed.get());
        assert_eq!(calls.get(), 0);
    }
}
#[test]
fn every_challenge_field_is_checked_before_any_signature() {
    for (i, replacement) in [
        "moss-local-read-v1",
        "svc-00000000000000000000000000000000",
        "other",
        "dev-00000000000000000000000000000000",
        &"ff".repeat(32),
        "02",
        "4",
        "conn-1",
        "req-deadbeef",
        "creative",
        &"10".repeat(32),
        "monitor.read",
        "181",
        "1799999999",
        "1800000016",
        "1800000061",
        "1800000181",
        &"FF".repeat(32),
        &"12".repeat(32),
    ]
    .into_iter()
    .enumerate()
    {
        let mut c = client(Reads::Both);
        c.write_frame();
        let calls = c.signer.as_ref().unwrap().calls.clone();
        let msg = message(&c);
        let mut fields: Vec<_> = msg.split('\n').collect();
        fields[i] = replacement;
        c.respond(challenge(&fields.join("\n")));
        assert!(c.poll().is_err(), "field {i}");
        assert!(c.stream.closed.get() && c.stream.outbound.is_empty());
        assert_eq!(calls.get(), 0);
    }
}
#[test]
fn noncanonical_expired_or_repeated_challenge_never_reaches_signer() {
    for case in 0..12 {
        let mut c = client(Reads::Both);
        c.write_frame();
        let calls = c.signer.as_ref().unwrap().calls.clone();
        let msg = message(&c);
        let mut data = challenge(&msg);
        match case {
            0 => data["stage"] = json!("pending"),
            1 => data["proofUntil"] = json!(START + 14),
            2 => data["messageHex"] = json!(hex::encode_upper(msg)),
            3 => data["messageHex"] = json!("a"),
            4 => data = challenge(&(msg + "\n")),
            5 => data = challenge(&msg.replace('\n', "\r\n")),
            6 => data = challenge(&msg.replace("1800000000", "01800000000")),
            7 => data = challenge(&msg.replace("1800000000", "1800000001")),
            8 => c.clock.as_mut().unwrap().wall += 15,
            9 => data["arbitrary"] = json!(1),
            10 => c.respond(data.clone()),
            _ => c.stream.peer.uid += 1,
        }
        c.respond(data);
        assert!(c.poll().is_err());
        assert_eq!(calls.get(), 0);
        assert!(c.stream.outbound.is_empty());
    }
}
#[test]
fn signing_failure_and_cancel_during_sign_never_send_proof() {
    for cancel in [false, true] {
        let mut c = client(Reads::Both);
        c.write_frame();
        let token = c.cancellation();
        let signer = c.signer.as_mut().unwrap();
        signer.refuse = !cancel;
        signer.cancel = cancel.then_some(token);
        c.respond(challenge(&message(&c)));
        c.fail(if cancel {
            Error::Cancelled
        } else {
            Error::Signing
        });
        assert!(c.stream.outbound.is_empty());
    }
}
#[test]
fn pending_never_dispatches_and_rejection_is_terminal() {
    let mut c = client(Reads::Both);
    assert_eq!(c.status(), Err(Error::Denied));
    c.wait_owner();
    assert_eq!(c.events(1), Err(Error::Denied));
    assert_eq!(c.status(), Err(Error::Denied));
    assert!(c.poll().unwrap().is_none() && c.stream.outbound.is_empty());
    c.feed("{\"ok\":false,\"error\":{\"code\":\"rejected\"}}\n");
    c.fail(Error::Rejected);
}

#[test]
fn queued_pending_observes_disconnect_or_preserves_an_early_decision() {
    for eof in [true, false] {
        let mut c = client(Reads::Both);
        c.prove();
        c.respond(pending());
        let queued = c.deliver();
        if eof {
            c.stream.eof = true;
            assert_eq!(c.accept(queued), Err(Error::Disconnected));
        } else {
            c.respond(approval(BOTH));
            assert_eq!(c.accept(queued), Ok(Update::Pending));
            assert!(matches!(
                c.update(),
                Update::Approved {
                    actions: Reads::Both,
                    ..
                }
            ));
        }
    }
}
#[test]
fn mismatched_pending_or_decision_and_wider_grants_fail_closed() {
    for (name, value) in [
        ("stage", json!("approved")),
        ("entry", json!("readOnly")),
        ("hostKeySha256", json!("00".repeat(32))),
        ("requestId", json!("req-other")),
        ("instance", json!("creative")),
        ("sessionId", json!("ses-bad")),
        ("actions", json!(BOTH)),
        ("actions", json!("logs.read")),
        ("actions", json!("update.deploy")),
        ("expiresAt", json!(START)),
        ("expiresAt", json!(START + 181)),
        ("uid", json!(0)),
    ] {
        let mut c = client(Reads::Monitor);
        c.wait_owner();
        let mut data = approval("monitor.read");
        data[name] = value;
        c.respond(data);
        assert!(c.poll().is_err());
        assert_eq!(c.status(), Err(Error::Closed));
        assert!(c.stream.outbound.is_empty());
    }
    for data in [
        approval(BOTH),
        json!({"stage":"pending","requestId":"x","reviewUntil":START+60}),
        json!({"stage":"pending","requestId":REQ,"reviewUntil":START+61}),
    ] {
        let mut c = client(Reads::Both);
        c.prove();
        c.respond(data);
        assert!(c.poll().is_err());
    }
}
#[test]
fn monitor_only_and_coalesced_decision_never_send_logs() {
    let mut c = client(Reads::Both);
    c.prove();
    c.respond(pending());
    c.respond(approval("monitor.read"));
    assert_eq!(c.update(), Update::Pending);
    assert_eq!(c.status(), Err(Error::Denied));
    assert!(matches!(
        c.update(),
        Update::Approved {
            actions: Reads::Monitor,
            ..
        }
    ));
    assert_eq!(c.events(1), Err(Error::Denied));
    assert!(c.stream.outbound.is_empty());
    c.status().unwrap();
    assert_eq!(c.status(), Err(Error::Busy));
    assert_eq!(
        c.write_frame(),
        json!({"op":"status","instance":"survival","seq":1})
    );
    assert_eq!(c.status(), Err(Error::Busy));
    c.respond(monitor());
    let Update::Status(s) = c.update() else {
        panic!()
    };
    assert_eq!(
        s.game,
        Game::Reachable {
            online: 0,
            max: 15,
            protocol: None,
            game_probe_latency_ms: 0
        }
    );
    assert_eq!(s.game_unit.restarts, Some(0));
    assert_eq!(s.game_unit.memory_bytes, None);
    assert_eq!(s.player_http.status, None);
    assert_eq!(s.update_unit.active, UnitState::Unknown);
}
#[test]
fn fragmented_io_unreachable_and_event_projection() {
    let mut c = client(Reads::Both);
    c.stream.chunk = 3;
    c.approve(Reads::Both);
    c.status().unwrap();
    c.write_frame();
    let mut data = monitor();
    data["observation"]["game"] =
        json!({"reachable":false,"online":null,"max":null,"protocol":null,"latencyMs":null});
    c.respond(data);
    assert!(matches!(
        c.update(),
        Update::Status(Status {
            game: Game::Unreachable,
            ..
        })
    ));
    for n in [0, 51] {
        assert_eq!(c.events(n), Err(Error::Limit));
    }
    c.events(2).unwrap();
    assert_eq!(
        c.write_frame(),
        json!({"op":"logs","instance":"survival","seq":2,"last":2})
    );
    c.respond(events(2));
    assert_eq!(
        c.update(),
        Update::Events(vec![
            Event {
                kind: Kind::Join,
                level: Level::Info
            },
            Event {
                kind: Kind::TickLag,
                level: Level::Warn
            }
        ])
    );
}
#[test]
fn logs_only_and_sequence_limit() {
    let mut c = client(Reads::Logs);
    c.approve(Reads::Logs);
    assert_eq!(c.status(), Err(Error::Denied));
    for n in 1..=64 {
        c.events(50).unwrap();
        assert_eq!(c.write_frame()["seq"], n);
        c.respond(events(n));
        c.update();
    }
    assert_eq!(c.events(2), Err(Error::Limit));
    assert!(c.stream.outbound.is_empty());
}
#[test]
fn strict_observation_grammar_rejects_extra_text_arrays_and_missing_fields() {
    let line = ok(monitor());
    for bad in [
        line.replace("\"ok\":true", "\"ok\":true,\"ok\":true"),
        line.replace("\"ok\":true", "\"ok\":true,\"extra\":1"),
        line.replace("\"online\":0,", ""),
        line.replace("\"protocol\":null,", ""),
        line.replace("\"status\":null", "\"status\":null,\"body\":\"canary\""),
        line.replace("\"restarts\":0", "\"restarts\":0,\"restarts\":3"),
        line.replace("\"reachable\":true", "\"reachable\":false"),
        line.replace("\"healthy\":false", "\"healthy\":true"),
        line.replace("\"active\":\"active\"", "\"active\":\"canary\""),
        line.replace("\"active\":\"active\"", "\"active\":{\"active\":null}"),
        line.replace("{\"healthy\":false,\"status\":null}", "[false,null]"),
        line.replace("observe", "events-only"),
        line.replace("survival", "creative"),
        line.replace("\"seq\":1", "\"seq\":2"),
        ok(events(1)),
    ] {
        assert_ne!(bad, line);
        assert!(observation::status(bad.as_bytes(), 1, "survival").is_err());
    }
    let line = ok(events(1));
    for bad in [
        line.replace("join", "raw data"),
        line.replace("info", "fatal"),
        line.replace("\"kind\":\"join\"", "\"kind\":\"join\",\"timestamp\":1"),
        line.replace(
            "\"level\":\"warn\"",
            "\"level\":\"warn\",\"line\":\"canary\"",
        ),
        line.replace("survival", "other"),
        line.replace("events-only", "observe"),
        ok(monitor()),
    ] {
        assert!(observation::events(bad.as_bytes(), 1, "survival", 2).is_err());
    }
    assert_eq!(
        observation::events(line.as_bytes(), 1, "survival", 1),
        Err(Error::Limit)
    );
}
#[test]
fn wrong_sequence_wrong_type_and_unsolicited_data_end_stream() {
    for case in 0..4 {
        let mut c = client(Reads::Both);
        c.approve(Reads::Both);
        c.status().unwrap();
        c.write_frame();
        let mut data = monitor();
        match case {
            0 => data["seq"] = json!(2),
            1 => data = events(1),
            2 => c.respond(data.clone()),
            _ => data["observation"]["extra"] = json!(true),
        }
        c.respond(data);
        assert!(c.poll().is_err());
        assert_eq!(c.events(1), Err(Error::Closed));
    }
    let mut c = client(Reads::Both);
    c.approve(Reads::Both);
    c.respond(monitor());
    assert_eq!(c.status(), Err(Error::Malformed));
    assert!(c.stream.outbound.is_empty());
}
#[test]
fn revocation_and_untrusted_error_strings_cannot_reach_ui() {
    for (code, error) in [
        ("device_revoked", Error::Revoked),
        ("stale_grant", Error::Revoked),
        ("session_expired", Error::Expired),
        ("deadline_expired", Error::Timeout),
        ("private-canary", Error::Denied),
    ] {
        let mut c = client(Reads::Both);
        c.approve(Reads::Both);
        c.status().unwrap();
        c.write_frame();
        c.feed(&format!("{}\n", json!({"ok":false,"error":{"code":code}})));
        c.fail(error);
    }
}
#[test]
fn both_clocks_and_all_deadlines_are_enforced() {
    let mut c = client(Reads::Both);
    c.wait_owner();
    c.clock.as_mut().unwrap().wall += 60;
    c.respond(approval(BOTH));
    c.fail(Error::Expired);
    let mut c = client(Reads::Both);
    c.approve(Reads::Both);
    c.clock.as_mut().unwrap().mono += Duration::from_secs(90);
    assert_eq!(c.status(), Err(Error::Expired));
    assert!(c.stream.outbound.is_empty());
    let mut c = client(Reads::Both);
    c.approve(Reads::Both);
    c.clock.as_mut().unwrap().wall -= 1;
    c.fail(Error::Clock);
    let mut c = client(Reads::Both);
    c.approve(Reads::Both);
    c.status().unwrap();
    c.write_frame();
    c.clock.as_mut().unwrap().mono += Duration::from_secs(16);
    c.respond(monitor());
    c.fail(Error::Timeout);
    let mut c = client(Reads::Both);
    c.write_frame();
    c.clock.as_mut().unwrap().mono += Duration::from_secs(15);
    c.fail(Error::Timeout);
    let mut c = client(Reads::Both);
    c.approve(Reads::Both);
    c.status().unwrap();
    c.write_frame();
    c.respond(monitor());
    let d = c.deliver();
    c.clock.as_mut().unwrap().wall += 90;
    assert_eq!(c.accept(d), Err(Error::Expired));
}
#[test]
fn stalled_input_backpressure_and_size_bound() {
    let mut c = client(Reads::Both);
    c.stream.chunk = 0;
    assert!(c.poll().unwrap().is_none());
    c.clock.as_mut().unwrap().mono += Duration::from_secs(2);
    c.fail(Error::Timeout);
    let mut c = client(Reads::Both);
    c.wait_owner();
    c.feed("{");
    assert!(c.poll().unwrap().is_none());
    c.clock.as_mut().unwrap().mono += Duration::from_secs(2);
    c.fail(Error::Timeout);
    let mut c = client(Reads::Both);
    c.write_frame();
    c.feed(&"x".repeat(MAX_RESPONSE + 1));
    for _ in 0..3 {
        assert!(c.poll().unwrap().is_none());
    }
    c.fail(Error::Limit);
}
#[test]
fn eof_cancel_and_late_replies_invalidate_queued_results() {
    for case in 0..4 {
        let mut c = client(Reads::Both);
        c.approve(Reads::Both);
        c.status().unwrap();
        c.write_frame();
        c.respond(monitor());
        match case {
            0 => {
                c.stream.eof = true;
                c.fail(Error::Disconnected);
            }
            1 => {
                c.stream.cancel_on_read = Some(c.cancellation());
                c.fail(Error::Cancelled);
            }
            2 => {
                let d = c.deliver();
                c.cancellation().cancel();
                assert_eq!(c.accept(d), Err(Error::Cancelled));
            }
            _ => {
                let d = c.deliver();
                c.stream.eof = true;
                assert_eq!(c.accept(d), Err(Error::Disconnected));
            }
        }
        c.respond(monitor());
        assert_eq!(c.poll().err(), Some(Error::Closed));
    }
}
#[test]
fn reconnect_and_selection_changes_require_fresh_proof_and_review() {
    let mut old = client(Reads::Both);
    old.approve(Reads::Both);
    old.status().unwrap();
    old.write_frame();
    old.respond(monitor());
    let delivery = old.deliver();
    let token = old.cancellation();
    drop(old);
    assert!(token.cancelled());
    let mut current = client(Reads::Both);
    assert_eq!(current.accept(delivery), Err(Error::Stale));
    assert_eq!(current.status(), Err(Error::Denied));
    current.wait_owner();
    assert_eq!(current.status(), Err(Error::Denied));
    current.respond(approval(BOTH));
    let old_approval = current.deliver();
    current.status().unwrap();
    assert_eq!(current.accept(old_approval), Err(Error::Stale));
    assert_eq!(current.write_frame()["seq"], 1);
}

#[test]
fn shortened_grant_bounds_proof_review_and_active_session() {
    let mut c = client(Reads::Both);
    c.write_frame();
    let msg = message(&c)
        .replace("1800000015", "1800000009")
        .replace("1800000060", "1800000009")
        .replace("1800000180", "1800000009");
    let mut frame = challenge(&msg);
    frame["proofUntil"] = json!(START + 9);
    c.respond(frame);
    assert_eq!(c.write_frame()["op"], "proof");
    let mut review = pending();
    review["reviewUntil"] = json!(START + 9);
    c.respond(review);
    assert_eq!(c.update(), Update::Pending);
    let mut decision = approval("logs.read");
    decision["expiresAt"] = json!(START + 5);
    c.respond(decision);
    assert_eq!(
        c.update(),
        Update::Approved {
            actions: Reads::Logs,
            expires_at: START + 5
        }
    );
    c.clock.as_mut().unwrap().wall += 5;
    assert_eq!(c.events(1), Err(Error::Expired));
    assert!(c.stream.outbound.is_empty());
}

#[test]
fn repeated_challenge_while_waiting_for_pending_cannot_sign_again() {
    let mut c = client(Reads::Both);
    let calls = c.signer.as_ref().unwrap().calls.clone();
    c.prove();
    c.respond(challenge(&message(&c)));
    c.fail(Error::Malformed);
    assert_eq!(calls.get(), 1);
    assert!(c.stream.outbound.is_empty());
}

#[test]
fn subsecond_rollback_and_cancelled_partial_write_are_terminal() {
    let mut c = client(Reads::Both);
    c.wait_owner();
    c.last.nanos = 10;
    c.clock.as_mut().unwrap().nanos = 9;
    c.fail(Error::Clock);
    let mut c = client(Reads::Both);
    c.approve(Reads::Both);
    c.stream.chunk = 2;
    c.status().unwrap();
    assert!(c.poll().unwrap().is_none());
    c.cancellation().cancel();
    c.fail(Error::Cancelled);
    assert_eq!(c.stream.outbound.len(), 2);
}

#[test]
fn limit_includes_lf_and_partial_decision_has_its_own_deadline() {
    let mut c = client(Reads::Both);
    c.approve(Reads::Both);
    c.status().unwrap();
    c.write_frame();
    let data = ok(monitor());
    c.feed(&" ".repeat(MAX_RESPONSE - data.len()));
    c.feed(&data);
    assert!(matches!(c.update(), Update::Status(_)));
    let mut c = client(Reads::Both);
    c.prove();
    c.respond(pending());
    c.feed("{");
    assert_eq!(c.update(), Update::Pending);
    c.clock.as_mut().unwrap().mono += Duration::from_secs(2);
    c.fail(Error::Timeout);
}

#[test]
fn ui_projection_preserves_zero_measurements_and_missing_data() {
    let mut c = client(Reads::Monitor);
    c.approve(Reads::Monitor);
    c.status().unwrap();
    c.write_frame();
    c.respond(monitor());
    let Update::Status(s) = c.update() else {
        panic!()
    };
    let fixture: Value =
        serde_json::from_str(include_str!("../examples/observations.json")).unwrap();
    assert_eq!(json!({"status":s,"events":null}), fixture["zero"]);
}
