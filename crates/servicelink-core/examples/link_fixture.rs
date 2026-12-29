//! Disposable Linux test adapter. SSH, when used, is owned by the isolated test harness.
#![forbid(unsafe_code)]
#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("Requires the isolated Linux test-link-core.sh wrapper");
    std::process::exit(2)
}

#[cfg(target_os = "linux")]
fn main() {
    // Failures identify only their location, never a key or wire value.
    std::panic::set_hook(Box::new(|info| {
        if let Some(location) = info.location() {
            eprintln!("fixture failure at {location}");
        }
    }));
    fixture::run();
}

#[cfg(target_os = "linux")]
mod fixture {
    use ed25519_dalek::{Signer, SigningKey};
    use rustix::process::{geteuid, getuid};
    use servicelink_core::{
        Client, DeviceSigner, Error, Event, Game, Kind, Level, Peer, Reads, SignError, Target,
        Update, VerifiedChallenge, VerifiedTransport,
    };
    use sha2::{Digest, Sha256};
    use std::{
        fs,
        io::{self, Read, Write},
        net::Shutdown,
        os::{fd::AsFd, unix::net::UnixStream},
        path::Path,
        thread::sleep,
        time::Duration,
    };
    use zeroize::Zeroizing;

    struct Device(SigningKey);
    impl DeviceSigner for Device {
        fn public_key(&self) -> [u8; 32] {
            self.0.verifying_key().to_bytes()
        }
        fn sign_once(self, proof: VerifiedChallenge) -> Result<[u8; 64], SignError> {
            Ok(self.0.sign(proof.as_bytes()).to_bytes())
        }
    }
    struct Pair {
        stream: UnixStream,
        transport_peer: Peer,
    }
    impl VerifiedTransport for Pair {
        fn peer(&self) -> Peer {
            self.transport_peer
        }
        fn try_read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
            self.stream.read(dst)
        }
        fn try_write(&mut self, src: &[u8]) -> io::Result<usize> {
            self.stream.write(src)
        }
        fn close(&mut self) {
            let _ = self.stream.shutdown(Shutdown::Both);
        }
    }
    type App = Client<Pair, Device>;
    fn next(app: &mut App) -> Result<Update, Error> {
        loop {
            if let Some(d) = app.poll()? {
                return app.accept(d);
            }
            sleep(Duration::from_millis(2));
        }
    }
    fn mark(stage: &str) {
        println!("{stage}");
        io::stdout().flush().unwrap();
    }
    fn digest(s: &str) -> [u8; 32] {
        hex::decode(s).unwrap().try_into().unwrap()
    }
    fn connect() -> App {
        assert!(getuid().as_raw() == 51001 && getuid() == geteuid());
        let mounts = fs::read_to_string("/proc/self/mountinfo").unwrap();
        for dir in ["/run", "/etc", "/tmp", "/var/lib", "/home", "/root"] {
            assert!(
                mounts
                    .lines()
                    .any(|line| line.split_whitespace().nth(4) == Some(dir)
                        && line.contains(" - tmpfs "))
            );
        }
        assert_eq!(
            std::env::current_exe().unwrap(),
            Path::new("/run/link_fixture")
        );
        // Only the wrapper's ephemeral Ed25519 PKCS#8 on private tmpfs.
        let mut der = Zeroizing::new([0u8; 48]);
        let mut file = fs::File::open("/run/client-1/device.der").unwrap();
        assert_eq!(file.metadata().unwrap().len(), 48);
        file.read_exact(&mut *der).unwrap();
        assert_eq!(hex::encode(&der[..16]), "302e020100300506032b657004220420");
        let signer = Device(SigningKey::from_bytes(der[16..].try_into().unwrap()));
        drop(der);
        let config = fs::read_to_string("/run/target").unwrap();
        let mut fields = config.lines();
        let target = Target {
            service_id: fields.next().unwrap().into(),
            principal_id: "qa".into(),
            principal_revision: 1,
            device_id: fields.next().unwrap().into(),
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
        // The harness provides the transport identity separately from
        // the pinned target. No key is learned from a server message.
        let blob = fs::read("/run/transport-host.blob").unwrap();
        assert_eq!(blob.len(), 51);
        let transport_peer = Peer {
            host_key_sha256: Sha256::digest(&blob).into(),
            uid: 52001,
        };
        let stream = UnixStream::from(io::stdin().as_fd().try_clone_to_owned().unwrap());
        stream.set_nonblocking(true).unwrap();
        Client::new(
            Pair {
                stream,
                transport_peer,
            },
            signer,
            target,
        )
        .unwrap()
    }
    pub fn run() {
        let case = std::env::args().nth(1).unwrap();
        assert!(matches!(
            case.as_str(),
            "reject" | "monitor" | "inflight" | "both"
        ));
        let mut app = connect();
        assert_eq!(app.status(), Err(Error::Denied));
        assert_eq!(next(&mut app), Ok(Update::Pending));
        assert_eq!(app.events(1), Err(Error::Denied));
        mark("PENDING");
        let decision = next(&mut app);
        if case == "reject" {
            assert_eq!(decision, Err(Error::Rejected));
        } else {
            let expected = if case == "both" {
                Reads::Both
            } else {
                Reads::Monitor
            };
            assert!(matches!(decision,Ok(Update::Approved {actions,..}) if actions == expected));
            if expected == Reads::Monitor {
                assert_eq!(app.events(2), Err(Error::Denied));
            }
            app.status().unwrap();
            let result = next(&mut app);
            if case == "inflight" {
                assert_eq!(result, Err(Error::Expired));
            } else {
                let Ok(Update::Status(s)) = result else {
                    panic!()
                };
                assert_eq!(s.game, Game::Unreachable);
                assert!(!s.player_http.healthy);
                if case == "both" {
                    app.events(2).unwrap();
                    let Update::Events(events) = next(&mut app).unwrap() else {
                        panic!()
                    };
                    assert_eq!(
                        events,
                        vec![
                            Event {
                                kind: Kind::Join,
                                level: Level::Info
                            },
                            Event {
                                kind: Kind::TickLag,
                                level: Level::Warn
                            }
                        ]
                    );
                    // Compare only the projection of accepted synthetic data. Never
                    // export the underlying frames or any session identifiers.
                    let expected: serde_json::Value =
                        serde_json::from_str(include_str!("observations.json")).unwrap();
                    assert_eq!(
                        serde_json::json!({"status":s, "events":events}),
                        expected["isolated"]
                    );
                    mark("OBSERVED");
                    while !Path::new("/run/revoked").exists() {
                        assert!(app.poll().unwrap().is_none());
                        sleep(Duration::from_millis(2));
                    }
                    app.status().unwrap();
                    assert_eq!(next(&mut app), Err(Error::Revoked));
                } else {
                    app.close();
                }
            }
        }
        assert_eq!(app.status(), Err(Error::Closed));
        mark("CLOSED");
    }
}
