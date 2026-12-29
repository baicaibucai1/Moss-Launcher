use crate::{Error, Registration, Result, now};
use ed25519_dalek::VerifyingKey;
use serde::{Deserialize, Serialize};
use servicelink_core::{Peer, Reads, Target, VerifiedChallenge};
use servicelink_transport::{Config, Enrollment};
use sha2::{Digest, Sha256};
use std::net::Ipv4Addr;

const PREFIX: &[u8; 19] = b"\0\0\0\x0bssh-ed25519\0\0\0\x20";

/// Independently checked native inputs. There is no trust-on-first-use path.
#[derive(Clone, PartialEq, Eq)]
pub struct Pairing(pub(crate) Binding);

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
enum Scope {
    Monitor,
    Logs,
    Both,
}

// This is public metadata only. Keep deserialization private to the sealed store.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    pub(crate) registration: Registration,
    device: String,
    principal_revision: u64,
    device_revision: u64,
    account: String,
    uid: u32,
    host: [u8; 32],
    host_digest: [u8; 32],
    instance: String,
    mapping: [u8; 32],
    scope: Scope,
    ttl: u64,
    pub(crate) from: u64,
    pub(crate) until: u64,
}

impl Pairing {
    /// Import a single independently approved P2T target, never an invitation.
    pub fn new(
        registration: &Registration,
        enrollment: &Enrollment,
        target: &Target,
        valid_from: u64,
        expires_at: u64,
    ) -> Result<Self> {
        if enrollment.host_key[..19] != *PREFIX
            || enrollment.uid != target.peer.uid
            || registration.service != target.service_id
            || registration.principal != target.principal_id
            || registration.fingerprint() != target.device_fingerprint
            || enrollment.login.len() > 32
            || target.instance.len() > 48
            || target.device_id.len() != 36
        {
            return Err(Error::Mismatch);
        }
        let binding = Binding {
            registration: registration.clone(),
            device: target.device_id.clone(),
            principal_revision: target.principal_revision,
            device_revision: target.device_revision,
            account: enrollment.login.clone(),
            uid: enrollment.uid,
            host: enrollment.host_key[19..]
                .try_into()
                .map_err(|_| Error::Mismatch)?,
            host_digest: target.peer.host_key_sha256,
            instance: target.instance.clone(),
            mapping: target.mapping,
            scope: match target.actions {
                Reads::Monitor => Scope::Monitor,
                Reads::Logs => Scope::Logs,
                Reads::Both => Scope::Both,
            },
            ttl: target.ttl,
            from: valid_from,
            until: expires_at,
        };
        binding.validate()?;
        binding.current(now()?)?;
        Ok(Self(binding))
    }
    pub fn target(&self) -> Target {
        self.0.target()
    }
    pub fn enrollment(&self) -> Enrollment {
        self.0.enrollment()
    }
}
impl Binding {
    fn enrollment(&self) -> Enrollment {
        let mut host_key = [0; 51];
        host_key[..19].copy_from_slice(PREFIX);
        host_key[19..].copy_from_slice(&self.host);
        Enrollment {
            login: self.account.clone(),
            uid: self.uid,
            host_key,
        }
    }
    fn target(&self) -> Target {
        Target {
            peer: Peer {
                host_key_sha256: self.host_digest,
                uid: self.uid,
            },
            service_id: self.registration.service.clone(),
            principal_id: self.registration.principal.clone(),
            device_id: self.device.clone(),
            principal_revision: self.principal_revision,
            device_revision: self.device_revision,
            device_fingerprint: self.registration.fingerprint(),
            instance: self.instance.clone(),
            mapping: self.mapping,
            actions: match self.scope {
                Scope::Monitor => Reads::Monitor,
                Scope::Logs => Reads::Logs,
                Scope::Both => Reads::Both,
            },
            ttl: self.ttl,
        }
    }
    pub(crate) fn validate(&self) -> Result<()> {
        self.registration.validate()?;
        let host = VerifyingKey::from_bytes(&self.host).map_err(|_| Error::Invalid)?;
        if host.is_weak()
            || self.host == self.registration.public
            || self.from == 0
            || self.until <= self.from
            || self.until > 99_999_999_999
            || self.host_digest != <[u8; 32]>::from(Sha256::digest(self.enrollment().host_key))
        {
            return Err(Error::Invalid);
        }
        // Reuse transport's closed login/UID, service, device, instance and scope
        // grammar. Constructing a Config does not open or schedule a connection.
        Config::new(
            Ipv4Addr::LOCALHOST,
            1,
            &self.account,
            self.enrollment(),
            self.target(),
        )
        .map_err(|_| Error::Invalid)?;
        Ok(())
    }
    pub(crate) fn current(&self, at: u64) -> Result<()> {
        if at < self.from {
            Err(Error::NotYetValid)
        } else if at >= self.until {
            Err(Error::Expired)
        } else {
            Ok(())
        }
    }
    pub(crate) fn replaces(&self, old: &Self) -> bool {
        self.registration == old.registration
            && self.device == old.device
            && self.principal_revision >= old.principal_revision
            && self.device_revision >= old.device_revision
            && (self.principal_revision > old.principal_revision
                || self.device_revision > old.device_revision)
    }
    // The core owns grammar, nonce, request and time validation. Also bind the
    // one-use callback to the exact local selection and its authorization cap.
    pub(crate) fn permits(&self, challenge: &VerifiedChallenge, at: u64) -> bool {
        let Ok(text) = std::str::from_utf8(challenge.as_bytes()) else {
            return false;
        };
        let mut f = text.split('\n');
        let mut take = || f.next().unwrap_or("");
        if take() != "moss-ssh-read-v1"
            || take() != self.registration.service
            || take() != self.registration.principal
            || take() != self.device
            || take() != hex::encode(self.registration.fingerprint())
            || take() != self.principal_revision.to_string()
            || take() != self.device_revision.to_string()
        {
            return false;
        }
        let (_connection, _request) = (take(), take());
        let scope = match self.scope {
            Scope::Monitor => "monitor.read",
            Scope::Logs => "logs.read",
            Scope::Both => "monitor.read,logs.read",
        };
        if take() != self.instance
            || take() != hex::encode(self.mapping)
            || take() != scope
            || take() != self.ttl.to_string()
        {
            return false;
        }
        let (start, proof, _review, end, _nonce) = (take(), take(), take(), take(), take());
        take() == hex::encode(self.host_digest)
            && f.next().is_none()
            && start
                .parse::<u64>()
                .is_ok_and(|s| s >= self.from && s <= at)
            && proof.parse::<u64>().is_ok_and(|p| p > at)
            && end.parse::<u64>().is_ok_and(|e| e <= self.until && e > at)
    }
}
