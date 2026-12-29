use super::*;
use crate::pipe::Bytes;
use serde_json::{Value, json};
use std::sync::{
    atomic::AtomicUsize,
    mpsc::{self, Receiver, SyncSender},
};
use zeroize::Zeroizing;

const WAIT: Duration = Duration::from_secs(4);
const REQ: &str = "req-abcdef0123456789abcdef0123456789";
const BOTH: &str = "monitor.read,logs.read";

// This injection point is absent from normal builds and from native_fixture.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires test-link-core.sh --driver-pipes and disposable namespaces"]
fn isolated_driver() {
    let case = std::env::var("MOSS_DRIVER_CASE").unwrap();
    isolated::run(case, 34567, |d, mut c, s| {
        ssh::provisioned(&c)?;
        c.enrollment.host_key[35] ^= 1;
        assert_eq!(ssh::provisioned(&c), Err(Error::Binding));
        c.enrollment.host_key[35] ^= 1;
        c.enrollment.uid += 1;
        assert_eq!(ssh::provisioned(&c), Err(Error::Binding));
        c.enrollment.uid -= 1;
        d.launch(c, s, Pipes::fixture_socket, WAIT)
    });
}
fn enrollment() -> Enrollment {
    let mut host_key = [42; 51];
    host_key[..19].copy_from_slice(b"\0\0\0\x0bssh-ed25519\0\0\0\x20");
    Enrollment {
        login: "moss-read-1".into(),
        uid: 52001,
        host_key,
    }
}
fn target() -> Target {
    Target {
        peer: Peer {
            host_key_sha256: Sha256::digest(enrollment().host_key).into(),
            uid: 52001,
        },
        service_id: format!("svc-{}", "a".repeat(32)),
        principal_id: "qa".into(),
        principal_revision: 1,
        device_id: format!("dev-{}", "b".repeat(32)),
        device_revision: 1,
        device_fingerprint: Sha256::digest([7; 32]).into(),
        instance: "survival".into(),
        mapping: [23; 32],
        actions: Reads::Both,
        ttl: 180,
    }
}
pub(super) fn config() -> Config {
    Config::new(
        Ipv4Addr::LOCALHOST,
        34567,
        "moss-read-1",
        enrollment(),
        target(),
    )
    .unwrap()
}
struct Counter(Arc<AtomicUsize>);
impl DeviceSigner for Counter {
    fn public_key(&self) -> [u8; 32] {
        [7; 32]
    }
    fn sign_once(self, _: VerifiedChallenge) -> Result<[u8; 64], SignError> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok([4; 64]) // opaque test response, no signing key in unit tests
    }
}
struct Remote {
    incoming: SyncSender<Bytes>,
    outgoing: Receiver<Bytes>,
    ack: SyncSender<usize>,
    cancel: Cancel,
    calls: Arc<AtomicUsize>,
    start: u64,
}
fn attach(driver: &mut Driver, timeout: Duration) -> Remote {
    let (incoming, rx) = mpsc::sync_channel(4);
    let (tx, outgoing) = mpsc::sync_channel(1);
    let (ack, done) = mpsc::sync_channel(1);
    let calls = Arc::new(AtomicUsize::new(0));
    let cancel = driver
        .launch(
            config(),
            Counter(calls.clone()),
            move |_| Ok(Pipes::simulated(rx, tx, done)),
            timeout,
        )
        .unwrap();
    Remote {
        incoming,
        outgoing,
        ack,
        cancel,
        calls,
        start: 0,
    }
}
fn notice(d: &Driver) -> Notice {
    d.next(WAIT).unwrap().unwrap()
}
fn take(d: &mut Driver) -> Update {
    let n = notice(d);
    d.accept(n).unwrap()
}
impl Remote {
    fn recv(&self) -> Value {
        let bytes = self.outgoing.recv_timeout(WAIT).unwrap();
        self.ack.send(bytes.len()).unwrap();
        self.cancel.worker.unpark();
        serde_json::from_slice(&bytes).unwrap()
    }
    fn send(&self, data: Value) {
        self.incoming
            .send(Zeroizing::new(format!("{data}\n").into_bytes()))
            .unwrap();
        self.cancel.worker.unpark();
    }
    fn ok(&self, data: Value) {
        self.send(json!({"ok":true,"data":data}));
    }
    fn challenge(&mut self, wrong: bool) {
        self.delayed_challenge(wrong, Duration::ZERO);
    }
    fn delayed_challenge(&mut self, wrong: bool, delay: Duration) {
        let t = target();
        assert_eq!(
            self.recv(),
            json!({"op":"hello","serviceId":t.service_id,"deviceId":t.device_id,"actions":BOTH,"instance":"survival","ttl":180})
        );
        let start = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        thread::sleep(delay);
        self.start = start;
        let host = if wrong {
            [1; 32]
        } else {
            t.peer.host_key_sha256
        };
        let msg = format!(
            "moss-ssh-read-v1\n{}\nqa\n{}\n{}\n1\n1\nconn-{}\n{REQ}\nsurvival\n{}\n{BOTH}\n180\n{start}\n{}\n{}\n{}\n{}\n{}",
            t.service_id,
            t.device_id,
            hex::encode(t.device_fingerprint),
            "1".repeat(32),
            hex::encode(t.mapping),
            start + 15,
            start + 60,
            start + 180,
            "2".repeat(64),
            hex::encode(host)
        );
        self.ok(json!({"stage":"challenge","messageHex":hex::encode(msg),"proofUntil":start+15}));
    }
    fn pending(&mut self) {
        self.challenge(false);
        assert_eq!(self.recv()["op"], "proof");
        assert_eq!(self.calls.load(Ordering::SeqCst), 1);
        self.ok(json!({"stage":"pending","requestId":REQ,"reviewUntil":self.start+60}));
    }
    fn approve(&self, scope: &str, ttl: u64) {
        self.ok(
            json!({"stage":"active","requestId":REQ,"sessionId":format!("ses-{}","3".repeat(32)),
            "instance":"survival","actions":scope,"entry":"sshReadOnly","expiresAt":self.start+ttl,
            "hostKeySha256":hex::encode(target().peer.host_key_sha256)}),
        );
    }
    fn active(&mut self, d: &mut Driver, scope: &str) {
        self.pending();
        assert_eq!(take(d), Update::Pending);
        self.approve(scope, 90);
        assert!(matches!(take(d), Update::Approved { .. }));
    }
    fn observe(&self) {
        assert_eq!(
            self.recv(),
            json!({"op":"status","instance":"survival","seq":1})
        );
        self.ok(json!({"seq":1,"observation":{"instance":"survival","mode":"observe",
            "game":{"reachable":false,"online":null,"max":null,"protocol":null,"latencyMs":null},
            "playerHttp":{"healthy":false,"status":null},"gameUnit":{"active":"active","restarts":0,"memoryBytes":null},
            "updateUnit":{"active":"unknown","restarts":null,"memoryBytes":null}}}));
    }
}

#[test]
fn invalid_or_ambiguous_binding_is_rejected_before_launch() {
    for n in 0..15 {
        let mut e = enrollment();
        let mut t = target();
        let mut address = Ipv4Addr::LOCALHOST;
        let mut port = 34567;
        match n {
            0 => e.uid += 1,
            1 => e.login = "moss-read-2".into(),
            2 => e.host_key[3] = 1,
            3 => e.host_key[35] = 0,
            4 => t.instance = "test\nread".into(),
            5 => t.service_id = "bad".into(),
            6 => t.device_id = "-ooption".into(),
            7 => t.device_revision = 0,
            8 => t.principal_id = "owner".into(),
            9 => t.ttl = 301,
            10 => t.mapping = [0; 32],
            11 => address = Ipv4Addr::UNSPECIFIED,
            12 => port = 0,
            13 => {
                t.peer.uid = 0;
                e.uid = 0;
            }
            _ => t.peer.host_key_sha256 = [0; 32],
        }
        assert_eq!(
            Config::new(address, port, "moss-read-1", e, t).err(),
            Some(Error::Binding)
        );
    }
    for account in [
        "-oProxyCommand=other",
        "moss-read-1 x",
        "root",
        "moss-read-1%h",
        "moss-read-1@host",
        "moss-read-1\n",
        "moss-read-../1",
    ] {
        let mut e = enrollment();
        e.login = account.into();
        assert_eq!(
            Config::new(Ipv4Addr::LOCALHOST, 22, account, e, target()).err(),
            Some(Error::Binding)
        );
    }
}
#[test]
fn default_off_and_no_host_profile_fallback() {
    let mut d = Driver::default();
    assert_eq!(d.next(Duration::ZERO).err(), Some(Error::Closed));
    assert_eq!(d.request(Query::Status), Err(Error::Closed));
    #[cfg(windows)]
    assert_eq!(
        d.start(config(), Counter(Arc::default())).err(),
        Some(Error::Unavailable)
    );
    d.close();
}
#[test]
fn no_authenticated_channel_or_mismatched_challenge_never_signs() {
    let mut d = Driver::default();
    let r = attach(&mut d, WAIT);
    let calls = r.calls.clone();
    drop(r);
    assert_eq!(d.next(WAIT).err(), Some(Error::Authentication));
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    let mut r = attach(&mut d, WAIT);
    r.challenge(true);
    assert_eq!(
        d.next(WAIT).err(),
        Some(Error::Protocol(ProtocolError::Binding))
    );
    assert_eq!(r.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn real_failed_process_with_only_stderr_is_not_authentication() {
    use std::process::{Command, Stdio};
    let mut command = Command::new(std::env::current_exe().unwrap());
    crate::ssh::hide(&mut command);
    command
        .arg("--invalid-local-test-option")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let calls = Arc::new(AtomicUsize::new(0));
    let mut d = Driver::default();
    d.launch(
        config(),
        Counter(calls.clone()),
        move |stop| Pipes::spawn(command, stop),
        WAIT,
    )
    .unwrap();
    assert_eq!(d.next(WAIT).err(), Some(Error::Authentication));
    d.close();
    assert_eq!(calls.load(Ordering::SeqCst), 0);
}

#[test]
fn challenge_sent_after_hello_remains_valid_across_second_boundary() {
    let mut d = Driver::default();
    let mut remote = attach(&mut d, WAIT);
    remote.delayed_challenge(false, Duration::from_millis(1050));
    assert_eq!(remote.recv()["op"], "proof");
    assert_eq!(remote.calls.load(Ordering::SeqCst), 1);
    d.close();
}

#[test]
fn unsolicited_session_bytes_and_changed_hello_cannot_be_reused() {
    use servicelink_core::VerifiedTransport;
    let (incoming, rx) = mpsc::sync_channel(1);
    let (tx, outgoing) = mpsc::sync_channel(1);
    let (ack, done) = mpsc::sync_channel(1);
    incoming.send(Zeroizing::new(vec![b'{'])).unwrap();
    let pipes = Pipes::simulated(rx, tx, done);
    assert_eq!(
        Channel::authenticate(pipes, &config(), Stop::default(), WAIT).err(),
        Some(Error::Authentication)
    );
    assert!(outgoing.try_recv().is_err());
    drop(ack);
    let (incoming, rx) = mpsc::sync_channel(1);
    let (tx, outgoing) = mpsc::sync_channel::<Bytes>(1);
    let (ack, done) = mpsc::sync_channel(1);
    let worker = thread::spawn(move || {
        let frame = outgoing.recv_timeout(WAIT).unwrap();
        ack.send(frame.len()).unwrap();
        incoming.send(Zeroizing::new(vec![b'{'])).unwrap();
        assert!(outgoing.recv_timeout(WAIT).is_err());
    });
    let mut channel = Channel::authenticate(
        Pipes::simulated(rx, tx, done),
        &config(),
        Stop::default(),
        WAIT,
    )
    .unwrap();
    assert!(channel.try_write(b"{}\n").is_err());
    channel.close();
    worker.join().unwrap();
}
#[test]
fn auth_timeout_and_stalled_writer_are_bounded() {
    for drain in [false, true] {
        let mut d = Driver::default();
        let r = attach(&mut d, Duration::from_millis(150));
        if drain {
            r.recv();
        }
        assert_eq!(d.next(WAIT).err(), Some(Error::Timeout));
        assert_eq!(r.calls.load(Ordering::SeqCst), 0);
        assert!(r.outgoing.try_recv().is_err() || !drain);
    }
}
#[test]
fn pending_cancel_wakes_waiter_and_invalidates_queued_notice() {
    let mut d = Driver::default();
    let mut r = attach(&mut d, WAIT);
    r.pending();
    let n = notice(&d);
    assert_eq!(d.request(Query::Status), Err(Error::Denied));
    let cancel = r.cancel.clone();
    let thread = thread::spawn(move || cancel.cancel());
    assert_eq!(d.next(WAIT).err(), Some(Error::Cancelled));
    thread.join().unwrap();
    assert_eq!(d.accept(n), Err(Error::Cancelled));
    d.close();
    assert!(r.outgoing.try_recv().is_err());
}
#[test]
fn monitor_shrink_and_single_flight() {
    let mut d = Driver::default();
    let mut r = attach(&mut d, WAIT);
    r.active(&mut d, "monitor.read");
    assert_eq!(d.request(Query::Events(1)), Err(Error::Denied));
    d.request(Query::Status).unwrap();
    assert_eq!(d.request(Query::Status), Err(Error::Busy));
    r.observe();
    assert!(matches!(take(&mut d), Update::Status(_)));
    assert!(r.outgoing.try_recv().is_err());
}

#[test]
fn grant_is_not_usable_until_redeemed_and_supersedes_pending() {
    let mut d = Driver::default();
    let mut r = attach(&mut d, WAIT);
    r.pending();
    let pending = notice(&d);
    r.approve("logs.read", 90);
    let approved = notice(&d);
    assert_eq!(d.request(Query::Events(5)), Err(Error::Denied));
    assert_eq!(d.accept(pending), Err(Error::Stale));
    assert!(matches!(
        d.accept(approved),
        Ok(Update::Approved {
            actions: Reads::Logs,
            ..
        })
    ));
    assert_eq!(d.request(Query::Status), Err(Error::Denied));
    assert!(r.outgoing.try_recv().is_err());
    d.request(Query::Events(5)).unwrap();
    assert_eq!(r.recv()["op"], "logs");
}

#[test]
fn cancel_during_bootstrap_or_a_blocked_query_stops_the_driver() {
    for bootstrap in [true, false] {
        let mut d = Driver::default();
        let mut r = attach(&mut d, WAIT);
        if !bootstrap {
            r.active(&mut d, BOTH);
            d.request(Query::Status).unwrap();
        }
        let _unacknowledged = r.outgoing.recv_timeout(WAIT).unwrap();
        r.cancel.cancel();
        assert_eq!(d.next(WAIT).err(), Some(Error::Cancelled));
        d.close();
        assert_eq!(r.calls.load(Ordering::SeqCst), usize::from(!bootstrap));
        assert!(r.outgoing.try_recv().is_err());
    }
}
#[test]
fn events_then_revocation_stop_all_output() {
    let mut d = Driver::default();
    let mut r = attach(&mut d, WAIT);
    r.active(&mut d, BOTH);
    assert_eq!(
        d.request(Query::Events(51)),
        Err(ProtocolError::Limit.into())
    );
    d.request(Query::Events(2)).unwrap();
    assert_eq!(
        r.recv(),
        json!({"op":"logs","last":2,"seq":1,"instance":"survival"})
    );
    r.ok(json!({"seq":1,"observation":{"instance":"survival","mode":"events-only","events":[{"kind":"join","level":"info"}]}}));
    assert!(matches!(take(&mut d),Update::Events(v) if v.len()==1));
    d.request(Query::Status).unwrap();
    assert_eq!(r.recv()["seq"], 2);
    r.send(json!({"ok":false,"error":{"code":"device_revoked"}}));
    assert_eq!(d.next(WAIT).err(), Some(ProtocolError::Revoked.into()));
    assert_eq!(d.request(Query::Status), Err(ProtocolError::Revoked.into()));
}
#[test]
fn replacement_discards_old_observation_and_old_cancel_handle() {
    let mut d = Driver::default();
    let mut old = attach(&mut d, WAIT);
    old.active(&mut d, BOTH);
    d.request(Query::Status).unwrap();
    old.observe();
    let queued = notice(&d);
    let mut fresh = attach(&mut d, WAIT);
    old.cancel.cancel();
    assert_eq!(d.accept(queued), Err(Error::Stale));
    assert_eq!(d.request(Query::Status), Err(Error::Denied));
    fresh.pending();
    assert_eq!(take(&mut d), Update::Pending);
    assert_eq!(fresh.calls.load(Ordering::SeqCst), 1);
}
#[test]
fn disconnect_discards_already_queued_observation() {
    let mut d = Driver::default();
    let mut r = attach(&mut d, WAIT);
    r.active(&mut d, BOTH);
    d.request(Query::Status).unwrap();
    r.observe();
    let queued = notice(&d);
    drop(r);
    assert_eq!(d.next(WAIT).err(), Some(ProtocolError::Disconnected.into()));
    assert_eq!(d.accept(queued), Err(ProtocolError::Disconnected.into()));
}
#[test]
fn earlier_notice_cannot_overwrite_later_or_expired_state() {
    let mut d = Driver::default();
    let mut r = attach(&mut d, WAIT);
    r.pending();
    let pending = notice(&d);
    r.approve(BOTH, 1);
    let approved = notice(&d);
    d.accept(approved).unwrap();
    assert_eq!(d.accept(pending), Err(Error::Stale));
    assert_eq!(d.next(WAIT).err(), Some(ProtocolError::Expired.into()));
}
#[test]
fn partial_reply_and_write_backpressure_have_deadlines() {
    for write in [true, false] {
        let mut d = Driver::default();
        let mut r = attach(&mut d, WAIT);
        r.active(&mut d, BOTH);
        d.request(Query::Status).unwrap();
        if !write {
            r.recv();
            r.incoming.send(Zeroizing::new(vec![b'{'])).unwrap();
        }
        assert_eq!(d.next(WAIT).err(), Some(ProtocolError::Timeout.into()));
    }
}
