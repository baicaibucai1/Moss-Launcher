use super::{
    Cancel, Config, Driver, Enrollment, Error, ProtocolError, Query, Reads, Target, Update,
};
use ed25519_dalek::{Signer, SigningKey};
use rustix::process::{geteuid, getuid};
use servicelink_core::{
    DeviceSigner, Event, Game, Kind, Level, Peer, SignError, VerifiedChallenge,
};
#[cfg(not(test))]
use std::io::{self, Write};
use std::{
    fs,
    io::Read,
    net::Ipv4Addr,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use zeroize::Zeroizing;

pub(super) struct Device(SigningKey, Arc<AtomicUsize>);
impl DeviceSigner for Device {
    fn public_key(&self) -> [u8; 32] {
        self.0.verifying_key().to_bytes()
    }
    fn sign_once(self, challenge: VerifiedChallenge) -> Result<[u8; 64], SignError> {
        self.1.fetch_add(1, Ordering::SeqCst);
        Ok(self.0.sign(challenge.as_bytes()).to_bytes())
    }
}
fn mark(message: &str) {
    #[cfg(not(test))]
    {
        println!("{message}");
        io::stdout().flush().unwrap();
    }
    #[cfg(test)]
    eprintln!("{message}");
}
fn digest(s: &str) -> [u8; 32] {
    hex::decode(s).unwrap().try_into().unwrap()
}
fn next(driver: &mut Driver) -> Result<Update, Error> {
    let notice = driver
        .next(Duration::from_secs(20))?
        .ok_or(Error::Timeout)?;
    driver.accept(notice)
}
fn wait_for_owner(driver: &Driver, file: &str) {
    for _ in 0..500 {
        if Path::new(file).exists() {
            return;
        }
        assert!(driver.next(Duration::from_millis(10)).unwrap().is_none());
    }
    panic!()
}
pub(super) fn run(
    case: String,
    port: u16,
    start: impl FnOnce(&mut Driver, Config, Device) -> Result<Cancel, Error>,
) {
    assert!(matches!(
        case.as_str(),
        "wrong-host" | "cancel" | "reject" | "monitor" | "inflight" | "both"
    ));
    assert!(getuid().as_raw() == 51001 && getuid() == geteuid());
    assert_eq!(
        std::env::current_exe().unwrap(),
        Path::new("/run/link_fixture")
    );
    let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
    for dir in [
        "/run", "/etc", "/tmp", "/var/lib", "/var/log", "/home", "/root",
    ] {
        assert!(
            mounts
                .lines()
                .any(|line| line.split_whitespace().nth(4) == Some(dir)
                    && line.contains(" - tmpfs "))
        );
    }
    let data = fs::read_to_string("/run/target").unwrap();
    let mut fields = data.lines();
    let target = Target {
        service_id: fields.next().unwrap().into(),
        device_id: fields.next().unwrap().into(),
        principal_id: "qa".into(),
        principal_revision: 1,
        device_revision: 1,
        device_fingerprint: digest(fields.next().unwrap()),
        peer: Peer {
            host_key_sha256: digest(fields.next().unwrap()),
            uid: 52001,
        },
        instance: "survival".into(),
        mapping: digest(fields.next().unwrap()),
        actions: Reads::Both,
        ttl: 180,
    };
    assert!(fields.next().is_none());
    let enrollment = Enrollment {
        login: "moss-read-1".into(),
        uid: 52001,
        host_key: fs::read("/run/transport-host.blob")
            .unwrap()
            .try_into()
            .unwrap(),
    };
    let config = Config::new(Ipv4Addr::LOCALHOST, port, "moss-read-1", enrollment, target).unwrap();
    let mut der = Zeroizing::new([0u8; 48]);
    let mut file = fs::File::open("/run/client-1/device.der").unwrap();
    assert_eq!(file.metadata().unwrap().len(), 48);
    file.read_exact(&mut *der).unwrap();
    drop(file);
    assert_eq!(hex::encode(&der[..16]), "302e020100300506032b657004220420");
    let calls = Arc::new(AtomicUsize::new(0));
    let signer = Device(
        SigningKey::from_bytes(der[16..].try_into().unwrap()),
        calls.clone(),
    );
    drop(der);
    let mut driver = Driver::default();
    let cancel = start(&mut driver, config, signer).unwrap();
    let first = next(&mut driver);
    if case == "wrong-host" {
        assert_eq!(first, Err(Error::Authentication));
        driver.close();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        mark("REFUSED");
        return;
    }
    assert_eq!(first, Ok(Update::Pending));
    assert_eq!(driver.request(Query::Status), Err(Error::Denied));
    mark("PENDING");
    match case.as_str() {
        "cancel" => {
            wait_for_owner(&driver, "/run/cancel");
            cancel.cancel();
            assert_eq!(next(&mut driver), Err(Error::Cancelled));
        }
        "reject" => assert_eq!(next(&mut driver), Err(ProtocolError::Rejected.into())),
        _ => {
            let scope = if case == "both" {
                Reads::Both
            } else {
                Reads::Monitor
            };
            assert!(matches!(next(&mut driver),Ok(Update::Approved{actions,..}) if actions==scope));
            if scope == Reads::Monitor {
                assert_eq!(driver.request(Query::Events(2)), Err(Error::Denied));
            }
            driver.request(Query::Status).unwrap();
            let result = next(&mut driver);
            if case == "inflight" {
                assert_eq!(result, Err(ProtocolError::Expired.into()));
            } else {
                let Ok(Update::Status(s)) = result else {
                    panic!()
                };
                assert_eq!(s.game, Game::Unreachable);
                assert!(!s.player_http.healthy);
                if case == "both" {
                    driver.request(Query::Events(2)).unwrap();
                    assert_eq!(
                        next(&mut driver),
                        Ok(Update::Events(vec![
                            Event {
                                kind: Kind::Join,
                                level: Level::Info
                            },
                            Event {
                                kind: Kind::TickLag,
                                level: Level::Warn
                            }
                        ]))
                    );
                    mark("OBSERVED");
                    wait_for_owner(&driver, "/run/revoked");
                    driver.request(Query::Status).unwrap();
                    assert_eq!(next(&mut driver), Err(ProtocolError::Revoked.into()));
                }
            }
        }
    }
    driver.close();
    assert_eq!(driver.request(Query::Status), Err(Error::Closed));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    mark("CLOSED");
}
