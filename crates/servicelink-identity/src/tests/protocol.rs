//! Only this test target supplies synthetic nonblocking streams. Signatures
//! still come from the real Windows vault and the unmodified core verifier.
use super::*;
use ed25519_dalek::{Signature, VerifyingKey};
use serde_json::{Value, json};
use servicelink_core::{Error as Core, Update};
use std::{cell::RefCell, io, rc::Rc};

const REQUEST: &str = "req-12345678123456781234567812345678";
#[derive(Default)]
struct Queues {
    input: Vec<u8>,
    output: Vec<u8>,
    closed: bool,
}
#[derive(Clone)]
struct PeerStream(Peer, Rc<RefCell<Queues>>);
impl VerifiedTransport for PeerStream {
    fn peer(&self) -> Peer {
        self.0
    }
    fn try_read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let mut wire = self.1.borrow_mut();
        assert!(!wire.closed);
        if wire.input.is_empty() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let n = dst.len().min(wire.input.len());
        dst[..n].copy_from_slice(&wire.input[..n]);
        wire.input.drain(..n);
        Ok(n)
    }
    fn try_write(&mut self, src: &[u8]) -> io::Result<usize> {
        let mut wire = self.1.borrow_mut();
        assert!(!wire.closed);
        wire.output.extend_from_slice(src);
        Ok(src.len())
    }
    fn close(&mut self) {
        self.1.borrow_mut().closed = true;
    }
}
type Link = Session<PeerStream>;
impl PeerStream {
    fn receive(&self) -> Value {
        serde_json::from_slice(&std::mem::take(&mut self.1.borrow_mut().output)).unwrap()
    }
    fn send(&self, data: Value) {
        self.1.borrow_mut().input = format!("{}\n", json!({"ok":true,"data":data})).into_bytes();
    }
    fn quiet(&self) {
        assert!(self.1.borrow().output.is_empty());
    }
    fn challenge(&self, p: &Pairing, bad: bool) -> (u64, String) {
        let t = p.target();
        let at = now().unwrap();
        let host = if bad { [1; 32] } else { t.peer.host_key_sha256 };
        let msg = format!(
            "moss-ssh-read-v1\n{}\n{}\n{}\n{}\n1\n1\nconn-{}\n{REQUEST}\nsurvival\n{}\nmonitor.read,logs.read\n120\n{at}\n{}\n{}\n{}\n{}\n{}",
            t.service_id,
            t.principal_id,
            t.device_id,
            hex::encode(t.device_fingerprint),
            "1".repeat(32),
            hex::encode(t.mapping),
            at + 15,
            at + 60,
            at + 120,
            "2".repeat(64),
            hex::encode(host)
        );
        self.send(json!({"stage":"challenge","messageHex":hex::encode(&msg),"proofUntil":at+15}));
        (at, msg)
    }
}
fn hello(id: &mut Identity, p: &Pairing) -> (Link, PeerStream) {
    let stream = PeerStream(p.target().peer, Rc::default());
    let mut link = id.client(p, stream.clone()).unwrap();
    stream.quiet();
    assert!(link.poll(id).unwrap().is_none());
    assert_eq!(stream.receive()["op"], "hello");
    (link, stream)
}
fn approved(id: &mut Identity, p: &Pairing) -> (Link, PeerStream) {
    let (mut link, wire) = hello(id, p);
    let (at, msg) = wire.challenge(p, false);
    assert!(link.poll(id).unwrap().is_none());
    wire.quiet();
    assert!(link.poll(id).unwrap().is_none());
    let proof = wire.receive();
    assert_eq!(proof["op"], "proof");
    let sig = hex::decode(proof["signature"].as_str().unwrap()).unwrap();
    VerifyingKey::from_bytes(&p.0.registration.public_key())
        .unwrap()
        .verify_strict(msg.as_bytes(), &Signature::from_slice(&sig).unwrap())
        .unwrap();
    wire.send(json!({"stage":"pending","requestId":REQUEST,"reviewUntil":at+60}));
    let delivery = link.poll(id).unwrap().unwrap();
    assert_eq!(link.accept(id, delivery), Ok(Update::Pending));
    assert_eq!(link.status(id), Err(Error::Protocol(Core::Denied)));
    wire.send(json!({"stage":"active","requestId":REQUEST,"instance":"survival","sessionId":format!("ses-{}","3".repeat(32)),"actions":"monitor.read","entry":"sshReadOnly","expiresAt":at+90,"hostKeySha256":hex::encode(wire.0.host_key_sha256)}));
    let delivery = link.poll(id).unwrap().unwrap();
    assert_eq!(
        link.accept(id, delivery),
        Ok(Update::Approved {
            actions: Reads::Monitor,
            expires_at: at + 90
        })
    );
    assert_eq!(link.events(id, 1), Err(Error::Protocol(Core::Denied)));
    link.status(id).unwrap();
    link.poll(id).unwrap();
    assert_eq!(
        wire.receive(),
        json!({"op":"status","instance":"survival","seq":1})
    );
    (link, wire)
}
fn observation(wire: &PeerStream) {
    wire.send(json!({"seq":1,"observation":{"instance":"survival","mode":"observe",
        "game":{"reachable":false,"online":null,"max":null,"protocol":null,"latencyMs":null},
        "playerHttp":{"healthy":false,"status":null},"gameUnit":{"active":"active","restarts":0,"memoryBytes":null},
        "updateUnit":{"active":"unknown","restarts":null,"memoryBytes":null}}}));
}
#[test]
fn verified_read_is_usable_only_by_the_owning_identity() {
    let (_ws, mut id, _, p) = paired();
    let (mut link, wire) = approved(&mut id, &p);
    observation(&wire);
    let queued = link.poll(&mut id).unwrap().unwrap();
    assert!(matches!(
        link.accept(&mut id, queued),
        Ok(Update::Status(_))
    ));
    let (_other, mut other, _, other_p) = paired();
    assert_eq!(link.status(&mut other), Err(Error::Locked));
    other.recheck(&other_p).unwrap();
    wire.quiet();
}
#[test]
fn real_proof_and_owner_reduction_then_local_revoke_discards_queued_result() {
    let (_ws, mut id, reg, p) = paired();
    let (mut link, wire) = approved(&mut id, &p);
    observation(&wire);
    let queued = link.poll(&mut id).unwrap().unwrap();
    id.revoke(&reg).unwrap();
    assert_eq!(link.accept(&mut id, queued), Err(Error::Locked));
    assert_eq!(id.load(&p), Err(Error::Revoked));
    wire.quiet();
}
#[test]
fn remote_revocation_ends_grant_and_locks_key() {
    let (_ws, mut id, _reg, p) = paired();
    let (mut link, wire) = approved(&mut id, &p);
    wire.1.borrow_mut().input =
        b"{\"ok\":false,\"error\":{\"code\":\"device_revoked\"}}\n".to_vec();
    assert_eq!(
        link.poll(&mut id).err(),
        Some(Error::Protocol(Core::Revoked))
    );
    assert_eq!(id.recheck(&p), Err(Error::Locked));
    assert_eq!(link.status(&mut id), Err(Error::Locked));
    wire.quiet();
}
#[test]
fn stale_signer_or_queued_proof_cannot_be_sent() {
    for sign_first in [false, true] {
        for event in 0..6 {
            let (_ws, mut id, reg, p) = paired();
            let (mut link, wire) = hello(&mut id, &p);
            wire.challenge(&p, false);
            if sign_first {
                link.poll(&mut id).unwrap();
            }
            match event {
                0 => id.lock(),
                1 => id.revoke(&reg).unwrap(),
                2 => {
                    id.rotate(&reg).unwrap();
                }
                3 => id.replace_pairing(&p, &replacement(&reg, &p)).unwrap(),
                4 => {
                    let _ = hello(&mut id, &p);
                }
                _ => {
                    assert_eq!(id.load(&replacement(&reg, &p)), Err(Error::Mismatch));
                }
            }
            assert_eq!(link.poll(&mut id).err(), Some(Error::Locked));
            assert!(wire.1.borrow().closed);
            wire.quiet();
        }
    }
}
#[test]
fn peer_and_challenge_mismatch_never_emit_proof() {
    let (_ws, mut id, _reg, p) = paired();
    for alter_uid in [true, false] {
        id.load(&p).unwrap();
        let mut bad = PeerStream(p.target().peer, Rc::default());
        if alter_uid {
            bad.0.uid += 1;
        } else {
            bad.0.host_key_sha256[0] ^= 1;
        }
        assert_eq!(id.client(&p, bad.clone()).err(), Some(Error::Mismatch));
        assert!(bad.1.borrow().closed);
        bad.quiet();
    }
    id.load(&p).unwrap();
    let (mut link, wire) = hello(&mut id, &p);
    wire.challenge(&p, true);
    assert_eq!(
        link.poll(&mut id).err(),
        Some(Error::Protocol(Core::Binding))
    );
    wire.quiet();
}
#[test]
fn verified_challenge_cannot_outlast_local_pairing() {
    let ws = Workspace::temporary().unwrap();
    let mut id = ws.open().unwrap();
    let reg = id.create(SERVICE, SUBJECT).unwrap();
    let mut p = example(&reg);
    p.0.until = now().unwrap() + 60;
    id.record_pairing(&p).unwrap();
    id.load(&p).unwrap();
    let (mut link, wire) = hello(&mut id, &p);
    wire.challenge(&p, false);
    assert_eq!(
        link.poll(&mut id).err(),
        Some(Error::Protocol(Core::Signing))
    );
    assert_eq!(id.recheck(&p), Err(Error::Locked));
    wire.quiet();
}
