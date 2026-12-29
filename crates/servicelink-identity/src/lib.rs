#![doc = include_str!("../README.md")]
#![deny(unsafe_code)]
mod pairing;
mod session;
pub use session::Session;
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows;
#[cfg(windows)]
use windows::Store;
#[cfg(windows)]
pub use windows::{Workspace, station};
#[cfg(not(windows))]
mod unavailable;
#[cfg(not(windows))]
use unavailable::Store;
#[cfg(not(windows))]
pub use unavailable::Workspace;
#[cfg(all(test, windows))]
mod tests;

use ed25519_dalek::{Signer as _, SigningKey};
use pairing::Binding;
pub use pairing::Pairing;
use serde::{Deserialize, Serialize};
use servicelink_core::{
    Cancellation, Client, DeviceSigner, SignError, VerifiedChallenge, VerifiedTransport,
};
use sha2::{Digest, Sha256};
use std::{
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use zeroize::Zeroizing;

/// Deliberately omits paths, system diagnostics, identities and wire bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
    Unavailable,
    UnsafeStorage,
    Busy,
    Missing,
    Exists,
    Invalid,
    Mismatch,
    Unpaired,
    Locked,
    Revoked,
    NotYetValid,
    Expired,
    Clock,
    Interrupted,
    Protection,
    Connection,
    Corrupt,
    Storage,
    CommitUncertain,
    Protocol(servicelink_core::Error),
}
pub type Result<T> = std::result::Result<T, Error>;
fn now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Clock)?
        .as_secs())
}

/// Public enrollment material. Possession does not confer authority.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Registration {
    service: String,
    principal: String,
    public: [u8; 32],
}
impl Registration {
    pub fn public_key(&self) -> [u8; 32] {
        self.public
    }
    pub fn fingerprint(&self) -> [u8; 32] {
        Sha256::digest(self.public).into()
    }
    pub fn service_id(&self) -> &str {
        &self.service
    }
    pub fn principal_id(&self) -> &str {
        &self.principal
    }
    fn validate(&self) -> Result<()> {
        let id = self.service.strip_prefix("svc-").ok_or(Error::Invalid)?;
        if id.len() != 32
            || !id
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || !(1..=48).contains(&self.principal.len())
            || self.principal == "owner"
            || !self.principal.as_bytes()[0].is_ascii_lowercase()
            || !self
                .principal
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
            || ed25519_dalek::VerifyingKey::from_bytes(&self.public).map_or(true, |k| k.is_weak())
        {
            return Err(Error::Invalid);
        }
        Ok(())
    }
}

// Only these public attributes have a serde representation. Key bytes are
// passed directly to the platform protector in a zeroizing allocation.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Metadata {
    schema: u8,
    written: u64,
    stage: Stage,
}
#[derive(Serialize, Deserialize)]
enum Stage {
    Pending(Registration),
    Paired(Box<Binding>),
    Revoked,
}
struct Record {
    meta: Metadata,
    key: Option<SigningKey>,
}
impl Record {
    fn generate(service: &str, principal: &str) -> Result<Self> {
        if service.len() != 36 || principal.len() > 48 {
            return Err(Error::Invalid);
        }
        let mut seed = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *seed).map_err(|_| Error::Unavailable)?;
        let key = SigningKey::from_bytes(&seed);
        let reg = Registration {
            service: service.into(),
            principal: principal.into(),
            public: key.verifying_key().to_bytes(),
        };
        reg.validate()?;
        Ok(Self {
            meta: Metadata {
                schema: 1,
                written: now()?,
                stage: Stage::Pending(reg),
            },
            key: Some(key),
        })
    }
    fn revoked() -> Result<Self> {
        Ok(Self {
            meta: Metadata {
                schema: 1,
                written: now()?,
                stage: Stage::Revoked,
            },
            key: None,
        })
    }
    fn registration(&self) -> Result<&Registration> {
        match &self.meta.stage {
            Stage::Pending(reg) => Ok(reg),
            Stage::Paired(b) => Ok(&b.registration),
            Stage::Revoked => Err(Error::Revoked),
        }
    }
    fn matches(&self, expected: &Pairing) -> Result<()> {
        match &self.meta.stage {
            Stage::Pending(_) => Err(Error::Unpaired),
            Stage::Revoked => Err(Error::Revoked),
            Stage::Paired(b) if **b != expected.0 => Err(Error::Mismatch),
            Stage::Paired(_) => Ok(()),
        }
    }
    #[cfg(windows)]
    fn validate(&self) -> Result<()> {
        if self.meta.schema != 1 || self.meta.written == 0 {
            return Err(Error::Corrupt);
        }
        if self.meta.written > now()? {
            return Err(Error::Clock);
        }
        if matches!(self.meta.stage, Stage::Revoked) {
            return if self.key.is_none() {
                Ok(())
            } else {
                Err(Error::Corrupt)
            };
        }
        let reg = self.registration()?;
        reg.validate().map_err(|_| Error::Corrupt)?;
        if self
            .key
            .as_ref()
            .ok_or(Error::Corrupt)?
            .verifying_key()
            .to_bytes()
            != reg.public
        {
            return Err(Error::Corrupt);
        }
        if let Stage::Paired(b) = &self.meta.stage {
            b.validate().map_err(|_| Error::Corrupt)?;
            b.current(self.meta.written).map_err(|_| Error::Corrupt)?;
        }
        Ok(())
    }
}

struct Gate {
    key: SigningKey,
    binding: Binding,
    valid: AtomicBool,
    opened: SystemTime,
    deadline: Instant,
}
impl Gate {
    fn check(&self) -> Result<u64> {
        if !self.valid.load(Ordering::Acquire) {
            return Err(Error::Locked);
        }
        let time = SystemTime::now();
        if time < self.opened {
            return Err(Error::Clock);
        }
        let at = time
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Clock)?
            .as_secs();
        self.binding.current(at)?;
        if Instant::now() >= self.deadline {
            return Err(Error::Expired);
        }
        Ok(at)
    }
}

/// Can only be acquired inside a Client. No key, generic sign or export method.
struct ReadySigner {
    gate: Weak<Gate>,
    ticket: Weak<()>,
    public: [u8; 32],
}
impl DeviceSigner for ReadySigner {
    fn public_key(&self) -> [u8; 32] {
        self.public
    }
    fn sign_once(self, challenge: VerifiedChallenge) -> std::result::Result<[u8; 64], SignError> {
        let gate = self.gate.upgrade().ok_or(SignError)?;
        let check = || {
            self.ticket.upgrade().ok_or(SignError)?;
            let at = gate.check().map_err(|_| SignError)?;
            gate.binding
                .permits(&challenge, at)
                .then_some(())
                .ok_or(SignError)
        };
        check()?;
        let signature = Zeroizing::new(gate.key.sign(challenge.as_bytes()).to_bytes());
        check()?;
        Ok(*signature)
    }
}

/// Exclusive local device slot. A lock, failed revalidation or selection
/// change invalidates both the pending signer and any already signed client.
pub struct Identity {
    store: Store,
    gate: Option<Arc<Gate>>,
    session: Option<(Arc<()>, Cancellation)>,
}
impl Drop for Identity {
    fn drop(&mut self) {
        self.lock()
    }
}
impl Identity {
    /// Production custody remains disabled until enrollment and platform
    /// policies have been independently approved.
    pub fn production() -> Result<Self> {
        Err(Error::Unavailable)
    }
    #[cfg(windows)]
    fn new(store: Store) -> Self {
        Self {
            store,
            gate: None,
            session: None,
        }
    }
    pub fn lock(&mut self) {
        if let Some(gate) = self.gate.take() {
            gate.valid.store(false, Ordering::Release);
        }
        if let Some((_, c)) = self.session.take() {
            c.cancel()
        }
        self.store.unpin();
    }
    pub fn create(&mut self, service: &str, principal: &str) -> Result<Registration> {
        self.lock();
        match self.store.read() {
            Err(Error::Missing) => (),
            Err(e) => return Err(e),
            Ok(_) => return Err(Error::Exists),
        }
        let record = Record::generate(service, principal)?;
        self.store.write(&record, Write::Create)?;
        Ok(record.registration()?.clone())
    }
    /// Restore only pending enrollment material, never a signing capability.
    pub fn pending(&mut self, service: &str, principal: &str) -> Result<Registration> {
        self.lock();
        let record = self.store.read()?;
        let reg = record.registration()?;
        if !matches!(record.meta.stage, Stage::Pending(_))
            || reg.service != service
            || reg.principal != principal
        {
            return Err(Error::Mismatch);
        }
        Ok(reg.clone())
    }
    /// Record the independently verified owner's result. This grants no
    /// session and does not redeem, issue or approve an invitation.
    pub fn record_pairing(&mut self, approved: &Pairing) -> Result<()> {
        self.lock();
        let mut record = self.store.read()?;
        if record.registration()? != &approved.0.registration
            || !matches!(record.meta.stage, Stage::Pending(_))
        {
            return Err(Error::Mismatch);
        }
        self.save_pairing(&mut record, approved)
    }
    pub fn replace_pairing(&mut self, previous: &Pairing, verified: &Pairing) -> Result<()> {
        self.lock();
        let mut record = self.store.read()?;
        record.matches(previous)?;
        if !verified.0.replaces(&previous.0) {
            return Err(Error::Mismatch);
        }
        self.save_pairing(&mut record, verified)
    }
    fn save_pairing(&mut self, record: &mut Record, verified: &Pairing) -> Result<()> {
        verified.0.validate()?;
        record.meta.written = now()?;
        verified.0.current(record.meta.written)?;
        record.meta.stage = Stage::Paired(Box::new(verified.0.clone()));
        self.store.write(record, Write::Replace)
    }
    /// Explicit unlock. A wrong expectation also ends the preceding session.
    pub fn load(&mut self, expected: &Pairing) -> Result<()> {
        self.lock();
        let result = self.unlock(expected);
        if result.is_err() {
            self.lock();
        }
        result
    }
    fn unlock(&mut self, expected: &Pairing) -> Result<()> {
        let record = self.store.read()?;
        record.matches(expected)?;
        let opened = SystemTime::now();
        let at = opened
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Clock)?;
        expected.0.current(at.as_secs())?;
        let left = Duration::from_secs(expected.0.until)
            .checked_sub(at)
            .ok_or(Error::Expired)?;
        let deadline = Instant::now().checked_add(left).ok_or(Error::Clock)?;
        self.gate = Some(Arc::new(Gate {
            key: record.key.ok_or(Error::Corrupt)?,
            binding: expected.0.clone(),
            valid: AtomicBool::new(true),
            opened,
            deadline,
        }));
        Ok(())
    }
    /// Check local conditions before use. No claim about remote revocation.
    pub fn recheck(&mut self, expected: &Pairing) -> Result<()> {
        if self
            .gate
            .as_ref()
            .is_some_and(|gate| gate.binding != expected.0)
        {
            self.lock();
            return Err(Error::Mismatch);
        }
        self.check_open()
    }
    fn check_open(&mut self) -> Result<()> {
        let result = (|| {
            let gate = self.gate.as_ref().ok_or(Error::Locked)?;
            self.store.check()?;
            gate.check()?;
            Ok(())
        })();
        if result.is_err() {
            self.lock()
        }
        result
    }
    /// Only trusted native code may supply an already verified transport.
    /// No I/O is initiated here. All subsequent core operations are cancellable.
    pub fn client<T: VerifiedTransport>(
        &mut self,
        expected: &Pairing,
        mut stream: T,
    ) -> Result<Session<T>> {
        if let Err(e) = self.recheck(expected) {
            stream.close();
            return Err(e);
        }
        if let Some((_, c)) = self.session.take() {
            c.cancel()
        }
        let gate = self.gate.as_ref().ok_or(Error::Locked)?;
        let ticket = Arc::new(());
        let signer = ReadySigner {
            gate: Arc::downgrade(gate),
            ticket: Arc::downgrade(&ticket),
            public: gate.binding.registration.public,
        };
        let client = Client::new(stream, signer, expected.target()).map_err(|_| {
            self.lock();
            Error::Mismatch
        })?;
        let session = Session {
            client,
            ticket: Arc::downgrade(&ticket),
        };
        self.session = Some((ticket, session.client.cancellation()));
        Ok(session)
    }
    /// Replace the key, drop all pairing metadata and require new enrollment.
    pub fn rotate(&mut self, expected: &Registration) -> Result<Registration> {
        self.lock();
        let old = self.store.read()?;
        if old.registration()? != expected {
            return Err(Error::Mismatch);
        }
        let next = Record::generate(&expected.service, &expected.principal)?;
        self.store.write(&next, Write::Replace)?;
        Ok(next.registration()?.clone())
    }
    pub fn revoke(&mut self, expected: &Registration) -> Result<()> {
        self.lock();
        if self.store.read()?.registration()? != expected {
            return Err(Error::Mismatch);
        }
        self.store.write(&Record::revoked()?, Write::Replace)
    }
    /// The sole recovery from an interrupted transaction is local retirement.
    pub fn retire_interrupted(&mut self) -> Result<()> {
        self.lock();
        match self.store.read() {
            Err(Error::Interrupted) => self.store.write(&Record::revoked()?, Write::Retire),
            Err(e) => Err(e),
            Ok(_) => Err(Error::Invalid),
        }
    }
}
#[derive(PartialEq, Eq)]
enum Write {
    Create,
    Replace,
    Retire,
}
