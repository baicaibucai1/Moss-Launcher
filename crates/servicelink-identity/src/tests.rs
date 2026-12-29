use super::*;
use servicelink_core::{Peer, Reads, Target};
use servicelink_transport::Enrollment;
mod protocol;
pub(crate) const SERVICE: &str = "svc-abcdef0123456789abcdef0123456789";
pub(crate) const SUBJECT: &str = "qa";
pub(crate) fn example(reg: &Registration) -> Pairing {
    example_at(reg, now().unwrap())
}
pub(crate) fn example_at(reg: &Registration, time: u64) -> Pairing {
    let mut blob = [0; 51];
    blob[..19].copy_from_slice(b"\0\0\0\x0bssh-ed25519\0\0\0\x20");
    blob[19..].copy_from_slice(&SigningKey::from_bytes(&[3; 32]).verifying_key().to_bytes());
    let enrollment = Enrollment {
        login: "moss-read-1".into(),
        uid: 52001,
        host_key: blob,
    };
    let target = Target {
        peer: Peer {
            uid: 52001,
            host_key_sha256: Sha256::digest(blob).into(),
        },
        service_id: SERVICE.into(),
        principal_id: SUBJECT.into(),
        device_id: format!("dev-{}", "b".repeat(32)),
        principal_revision: 1,
        device_revision: 1,
        device_fingerprint: reg.fingerprint(),
        instance: "survival".into(),
        mapping: [9; 32],
        actions: Reads::Both,
        ttl: 120,
    };
    Pairing::new(reg, &enrollment, &target, time - 5, time + 900).unwrap()
}
#[test]
fn windows_dpapi_lifecycle() {
    assert_eq!(Identity::production().err(), Some(Error::Unavailable));
    let ws = Workspace::temporary().unwrap();
    let mut first = ws.open().unwrap();
    assert_eq!(first.pending(SERVICE, SUBJECT).err(), Some(Error::Missing));
    let reg = first.create(SERVICE, SUBJECT).unwrap();
    assert_eq!(first.create(SERVICE, SUBJECT).err(), Some(Error::Exists));
    let pairing = example(&reg);
    assert_eq!(first.load(&pairing), Err(Error::Unpaired));
    drop(first);
    let mut second = ws.open().unwrap();
    assert!(second.pending(SERVICE, SUBJECT).unwrap() == reg);
    second.record_pairing(&pairing).unwrap();
    assert_eq!(second.recheck(&pairing), Err(Error::Locked));
    drop(second);
    let mut third = ws.open().unwrap();
    third.load(&pairing).unwrap();
    third.recheck(&pairing).unwrap();
    third.lock();
    assert_eq!(third.recheck(&pairing), Err(Error::Locked));
    let rotated = third.rotate(&reg).unwrap();
    assert!(rotated != reg);
    assert_eq!(third.record_pairing(&pairing), Err(Error::Mismatch));
    assert_eq!(third.load(&pairing), Err(Error::Unpaired));
    third.revoke(&rotated).unwrap();
    drop(third);
    let mut last = ws.open().unwrap();
    assert_eq!(last.load(&pairing), Err(Error::Revoked));
    assert_eq!(last.rotate(&rotated).err(), Some(Error::Revoked));
    assert_eq!(last.create(SERVICE, SUBJECT).err(), Some(Error::Exists));
}

fn paired() -> (Workspace, Identity, Registration, Pairing) {
    let ws = Workspace::temporary().unwrap();
    let mut id = ws.open().unwrap();
    let reg = id.create(SERVICE, SUBJECT).unwrap();
    let p = example(&reg);
    id.record_pairing(&p).unwrap();
    id.load(&p).unwrap();
    (ws, id, reg, p)
}

#[test]
fn missing_inconsistent_and_ambiguous_enrollment_is_refused() {
    let ws = Workspace::temporary().unwrap();
    let mut id = ws.open().unwrap();
    for (service, subject) in [
        ("", SUBJECT),
        (SERVICE, ""),
        (SERVICE, "owner"),
        (SERVICE, "qa\n"),
        (SERVICE, "QA"),
    ] {
        assert_eq!(id.create(service, subject).err(), Some(Error::Invalid));
    }
    let reg = id.create(SERVICE, SUBJECT).unwrap();
    assert_eq!(id.pending(SERVICE, "other").err(), Some(Error::Mismatch));
    let pair = example(&reg);
    for i in 0..19 {
        let mut e = pair.enrollment();
        let mut t = pair.target();
        match i {
            0 => t.device_fingerprint[0] ^= 1,
            1 => t.device_id.clear(),
            2 => t.service_id.clear(),
            3 => t.principal_id = "owner".into(),
            4 => t.principal_revision = 0,
            5 => t.device_revision = 0,
            6 => e.login = "moss-agent".into(),
            7 => e.uid += 1,
            8 => {
                e.uid = 0;
                t.peer.uid = 0;
            }
            9 => t.peer.host_key_sha256[2] ^= 1,
            10 => e.host_key[0] ^= 1,
            11 => e.host_key[32] ^= 1,
            12 => {
                e.host_key[19..].copy_from_slice(&reg.public_key());
                t.peer.host_key_sha256 = Sha256::digest(e.host_key).into();
            }
            13 => {
                e.host_key[19..].fill(0);
                t.peer.host_key_sha256 = Sha256::digest(e.host_key).into();
            }
            14 => t.mapping = [0; 32],
            15 => t.instance.clear(),
            16 => t.ttl = 301,
            17 => e.login.clear(),
            _ => t.device_id = "dev-INVALID".into(),
        }
        assert!(Pairing::new(&reg, &e, &t, pair.0.from, pair.0.until).is_err());
    }
    assert_eq!(id.load(&pair), Err(Error::Unpaired));
}

#[test]
fn every_bound_field_is_checked_on_reload() {
    let (_ws, mut id, reg, p) = paired();
    for i in 0..14 {
        let mut e = p.enrollment();
        let mut t = p.target();
        let mut r = reg.clone();
        let (mut from, mut until) = (p.0.from, p.0.until);
        match i {
            0 => {
                r.service = format!("svc-{}", "f".repeat(32));
                t.service_id = r.service.clone();
            }
            1 => {
                r.principal = "another".into();
                t.principal_id = r.principal.clone();
            }
            2 => t.device_id = format!("dev-{}", "c".repeat(32)),
            3 => {
                r.public = SigningKey::from_bytes(&[8; 32]).verifying_key().to_bytes();
                t.device_fingerprint = r.fingerprint();
            }
            4 => t.principal_revision += 1,
            5 => t.device_revision += 1,
            6 => e.login = "moss-read-2".into(),
            7 => {
                e.uid += 1;
                t.peer.uid += 1;
            }
            8 => {
                e.host_key[19..]
                    .copy_from_slice(&SigningKey::from_bytes(&[5; 32]).verifying_key().to_bytes());
                t.peer.host_key_sha256 = Sha256::digest(e.host_key).into();
            }
            9 => t.mapping[0] ^= 1,
            10 => t.instance = "other".into(),
            11 => t.ttl -= 1,
            12 => t.actions = Reads::Monitor,
            _ => {
                from -= 1;
                until += 1;
            }
        }
        let other = Pairing::new(&r, &e, &t, from, until).unwrap();
        assert_eq!(id.recheck(&other), Err(Error::Mismatch));
        assert_eq!(id.recheck(&p), Err(Error::Locked));
        assert_eq!(id.load(&other), Err(Error::Mismatch));
        id.load(&p).unwrap();
    }
}

fn replacement(reg: &Registration, p: &Pairing) -> Pairing {
    let mut next = p.target();
    next.device_revision += 1;
    next.mapping[0] ^= 1;
    Pairing::new(reg, &p.enrollment(), &next, p.0.from, p.0.until).unwrap()
}
#[test]
fn replacement_requires_the_prior_record_and_progress() {
    let (ws, mut id, reg, p) = paired();
    let mut t = p.target();
    t.instance = "other".into();
    let same = Pairing::new(&reg, &p.enrollment(), &t, p.0.from, p.0.until).unwrap();
    assert_eq!(id.replace_pairing(&p, &same), Err(Error::Mismatch));
    let next = replacement(&reg, &p);
    assert_eq!(id.replace_pairing(&same, &next), Err(Error::Mismatch));
    id.replace_pairing(&p, &next).unwrap();
    assert_eq!(id.recheck(&next), Err(Error::Locked));
    drop(id);
    let mut id = ws.open().unwrap();
    assert_eq!(id.load(&p), Err(Error::Mismatch));
    assert_eq!(id.replace_pairing(&next, &p), Err(Error::Mismatch));
    assert_eq!(id.record_pairing(&p), Err(Error::Mismatch));
    id.load(&next).unwrap();
    let another = id.rotate(&reg).unwrap();
    assert_eq!(id.revoke(&reg), Err(Error::Mismatch));
    let paired = example(&another);
    id.record_pairing(&paired).unwrap();
    assert_eq!(id.load(&next), Err(Error::Mismatch));
    id.load(&paired).unwrap();
}

#[test]
fn expired_future_and_monotonic_limits() {
    let (_ws, mut id, reg, p) = paired();
    let construct = |a, b| Pairing::new(&reg, &p.enrollment(), &p.target(), a, b).err();
    let at = now().unwrap();
    assert_eq!(construct(at - 50, at), Some(Error::Expired));
    assert_eq!(construct(at + 50, at + 100), Some(Error::NotYetValid));
    assert_eq!(construct(at, at), Some(Error::Invalid));
    Arc::get_mut(id.gate.as_mut().unwrap()).unwrap().opened =
        SystemTime::now() + Duration::from_secs(10);
    assert_eq!(id.recheck(&p), Err(Error::Clock));
    id.load(&p).unwrap();
    Arc::get_mut(id.gate.as_mut().unwrap()).unwrap().deadline = Instant::now();
    assert_eq!(id.recheck(&p), Err(Error::Expired));
    assert_eq!(id.recheck(&p), Err(Error::Locked));
}
