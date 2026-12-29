#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]
mod channel;
#[cfg(all(test, target_os = "linux"))]
#[path = "../examples/isolated/mod.rs"]
mod isolated;
mod pipe;
mod ssh;
#[cfg(test)]
mod tests;

use channel::{Channel, TICK};
use pipe::Pipes;
use servicelink_core::{Cancellation, Client, Delivery, Peer, SignError, VerifiedChallenge};
pub use servicelink_core::{DeviceSigner, Error as ProtocolError, Reads, Target, Update};
use sha2::{Digest, Sha256};
use std::{
    net::Ipv4Addr,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Binding,
    Unavailable,
    Authentication,
    Timeout,
    Cancelled,
    Closed,
    Busy,
    Denied,
    Backpressure,
    Stale,
    Protocol(ProtocolError),
}
impl From<ProtocolError> for Error {
    fn from(e: ProtocolError) -> Self {
        Self::Protocol(e)
    }
}

/// Supplied out of band by the native enrollment authority. The public key is
/// the complete 51-byte Ed25519 SSH blob, not the device verifying key.
pub struct Enrollment {
    pub login: String,
    pub uid: u32,
    pub host_key: [u8; 51],
}
impl Enrollment {
    fn peer(&self) -> Peer {
        Peer {
            host_key_sha256: Sha256::digest(self.host_key).into(),
            uid: self.uid,
        }
    }
}
/// Validated selection. No executable, path, command or SSH option fields.
pub struct Config {
    address: Ipv4Addr,
    port: u16,
    enrollment: Enrollment,
    target: Target,
}
fn name(s: &str) -> bool {
    (1..=48).contains(&s.len())
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}
fn id(s: &str, prefix: &str) -> bool {
    s.strip_prefix(prefix).is_some_and(|tail| {
        tail.len() == 32
            && tail
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}
impl Config {
    pub fn new(
        address: Ipv4Addr,
        port: u16,
        account: &str,
        enrollment: Enrollment,
        target: Target,
    ) -> Result<Self, Error> {
        let host = enrollment.host_key;
        if address != Ipv4Addr::LOCALHOST
            || port == 0
            || !name(account)
            || account.len() > 32
            || account.strip_prefix("moss-read-").is_none_or(str::is_empty)
            || account != enrollment.login
            || !(1000..=59999).contains(&enrollment.uid)
            || !host.starts_with(b"\0\0\0\x0bssh-ed25519\0\0\0\x20")
            || host[19..] == [0; 32]
            || enrollment.peer() != target.peer
            || !id(&target.service_id, "svc-")
            || !id(&target.device_id, "dev-")
            || !name(&target.principal_id)
            || target.principal_id == "owner"
            || !name(&target.instance)
            || target.device_revision == 0
            || target.principal_revision == 0
            || !(1..=300).contains(&target.ttl)
            || target.mapping == [0; 32]
            || target.device_fingerprint == [0; 32]
        {
            return Err(Error::Binding);
        }
        Ok(Self {
            address,
            port,
            enrollment,
            target,
        })
    }
    fn hello(&self) -> Vec<u8> {
        // All substituted fields have closed ASCII alphabets checked above.
        let t = &self.target;
        let actions = match t.actions {
            Reads::Monitor => "monitor.read",
            Reads::Logs => "logs.read",
            Reads::Both => "monitor.read,logs.read",
        };
        format!("{{\"op\":\"hello\",\"serviceId\":\"{}\",\"deviceId\":\"{}\",\"instance\":\"{}\",\"actions\":\"{}\",\"ttl\":{}}}\n",
            t.service_id,t.device_id,t.instance,actions,t.ttl).into_bytes()
    }
}

#[derive(Clone, Copy)]
pub enum Query {
    Status,
    Events(u16),
}

#[derive(Default)]
struct Inbox {
    // Only the newest delivery can pass Client::accept. Never unpack an
    // update while it is still waiting for the native consumer.
    latest: Option<Delivery>,
    redeem: Option<Delivery>,
    reply: Option<Result<Update, Error>>,
    terminal: Option<Error>,
    approved: Option<(Reads, u64, Instant)>,
    request: Option<Query>,
    busy: bool,
}
#[derive(Default)]
struct Shared {
    cancelled: AtomicBool,
    inbox: Mutex<Inbox>,
    changed: Condvar,
    core: Mutex<Option<Cancellation>>,
}
#[derive(Clone, Default)]
struct Stop(Arc<Shared>);
impl Stop {
    fn check(&self) -> Result<(), Error> {
        if self.0.cancelled.load(Ordering::Acquire) {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    }
    fn finish(&self, reason: Error) {
        let mut inbox = self.0.inbox.lock().unwrap();
        inbox.latest = None;
        inbox.redeem = None;
        inbox.reply = None;
        inbox.request = None;
        inbox.approved = None;
        inbox.terminal.get_or_insert(reason);
        self.0.changed.notify_all();
    }
    fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Release);
        if let Some(token) = self.0.core.lock().unwrap().as_ref() {
            token.cancel();
        }
        self.finish(Error::Cancelled);
    }
}

/// Each handle belongs only to its original generation. Safe to signal from
/// another thread, including during authentication or a blocked pipe write.
#[derive(Clone)]
pub struct Cancel {
    stop: Stop,
    worker: thread::Thread,
}
impl Cancel {
    pub fn cancel(&self) {
        self.stop.cancel();
        self.worker.unpark();
    }
}
struct Task {
    cancel: Cancel,
    worker: JoinHandle<()>,
}

/// Bounded, opaque result. Redeem on the selected native view immediately
/// before use. A queued item cannot move between sessions, even for one host.
pub struct Notice {
    generation: Stop,
    delivery: Delivery,
}

#[derive(Default)]
pub struct Driver {
    task: Option<Task>,
}
impl Drop for Driver {
    fn drop(&mut self) {
        self.close();
    }
}
impl Driver {
    /// Explicit selection change. Even a failed replacement ends the old task.
    /// Success means scheduled, never authenticated or approved.
    pub fn start<S: DeviceSigner + Send + 'static>(
        &mut self,
        config: Config,
        signer: S,
    ) -> Result<Cancel, Error> {
        self.close();
        let command = ssh::prepare(&config)?;
        self.launch(
            config,
            signer,
            move |stop| Pipes::spawn(command, stop),
            Duration::from_secs(12),
        )
    }
    fn launch<S: DeviceSigner + Send + 'static>(
        &mut self,
        config: Config,
        signer: S,
        connect: impl FnOnce(&Stop) -> Result<Pipes, Error> + Send + 'static,
        timeout: Duration,
    ) -> Result<Cancel, Error> {
        self.close();
        let stop = Stop::default();
        let shared = stop.clone();
        let worker = thread::Builder::new()
            .name("link-session".into())
            .spawn(move || {
                let mut process = None;
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut pipes = connect(&shared)?;
                    process = pipes.process.take();
                    drive(config, signer, pipes, timeout, &shared)
                }));
                shared.finish(
                    result
                        .unwrap_or(Err(Error::Closed))
                        .err()
                        .unwrap_or(Error::Closed),
                );
                shared.0.cancelled.store(true, Ordering::Release);
                drop(process);
            })
            .map_err(|_| Error::Unavailable)?;
        let cancel = Cancel {
            stop,
            worker: worker.thread().clone(),
        };
        self.task = Some(Task {
            cancel: cancel.clone(),
            worker,
        });
        Ok(cancel)
    }
    pub fn close(&mut self) {
        if let Some(task) = self.task.take() {
            task.cancel.cancel();
            let _ = task.worker.join();
        }
    }
    pub fn request(&self, query: Query) -> Result<(), Error> {
        let task = self.task.as_ref().ok_or(Error::Closed)?;
        let mut inbox = task.cancel.stop.0.inbox.lock().unwrap();
        if let Some(reason) = inbox.terminal {
            return Err(reason);
        }
        task.cancel.stop.check()?;
        let Some((scope, wall, mono)) = inbox.approved else {
            return Err(Error::Denied);
        };
        current(wall, mono)?;
        let action = match query {
            Query::Status => Reads::Monitor,
            Query::Events(1..=50) => Reads::Logs,
            Query::Events(_) => return Err(ProtocolError::Limit.into()),
        };
        if !scope.covers(action) {
            return Err(Error::Denied);
        }
        if inbox.busy {
            return Err(Error::Busy);
        }
        inbox.request = Some(query);
        inbox.busy = true;
        task.cancel.worker.unpark();
        Ok(())
    }
    /// A zero timeout is a nonblocking poll. No connection work runs here.
    pub fn next(&self, timeout: Duration) -> Result<Option<Notice>, Error> {
        let task = self.task.as_ref().ok_or(Error::Closed)?;
        let generation = &task.cancel.stop;
        let shared = &generation.0;
        let (mut inbox, _) = shared
            .changed
            .wait_timeout_while(shared.inbox.lock().unwrap(), timeout, |inbox| {
                inbox.terminal.is_none() && inbox.latest.is_none()
            })
            .unwrap();
        if let Some(reason) = inbox.terminal {
            return Err(reason);
        }
        Ok(inbox.latest.take().map(|delivery| Notice {
            generation: generation.clone(),
            delivery,
        }))
    }
    /// Redeem synchronously on the exclusive client task, with no network
    /// wait. The bounded local handoff must complete before applying a view.
    pub fn accept(&mut self, notice: Notice) -> Result<Update, Error> {
        let task = self.task.as_ref().ok_or(Error::Closed)?;
        if !Arc::ptr_eq(&task.cancel.stop.0, &notice.generation.0) {
            return Err(Error::Stale);
        }
        let mut inbox = notice.generation.0.inbox.lock().unwrap();
        if let Some(reason) = inbox.terminal {
            return Err(reason);
        }
        notice.generation.check()?;
        inbox.redeem = Some(notice.delivery);
        task.cancel.worker.unpark();
        let (mut inbox, _) = notice
            .generation
            .0
            .changed
            .wait_timeout_while(inbox, Duration::from_secs(2), |i| {
                i.reply.is_none() && i.terminal.is_none()
            })
            .unwrap();
        if let Some(reason) = inbox.terminal {
            return Err(reason);
        }
        notice.generation.check()?;
        let Some(reply) = inbox.reply.take() else {
            drop(inbox);
            task.cancel.cancel();
            return Err(Error::Timeout);
        };
        let update = reply?;
        if inbox.latest.is_some() {
            return Err(Error::Stale);
        }
        if let Update::Approved {
            actions,
            expires_at,
        } = update
        {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| ProtocolError::Clock)?
                .as_secs();
            let left = expires_at.checked_sub(now).ok_or(ProtocolError::Expired)?;
            inbox.approved = Some((
                actions,
                expires_at,
                Instant::now() + Duration::from_secs(left),
            ));
        }
        if let Some((_, wall, mono)) = inbox.approved {
            current(wall, mono)?;
        }
        if matches!(update, Update::Events(_) | Update::Status(_)) {
            inbox.busy = false;
        }
        Ok(update)
    }
}
fn current(wall: u64, mono: Instant) -> Result<(), Error> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| ProtocolError::Clock)?
        .as_secs();
    if now >= wall || Instant::now() >= mono {
        return Err(ProtocolError::Expired.into());
    }
    Ok(())
}

struct Guard<S>(S, Stop);
impl<S: DeviceSigner> DeviceSigner for Guard<S> {
    fn public_key(&self) -> [u8; 32] {
        self.0.public_key()
    }
    fn sign_once(self, input: VerifiedChallenge) -> Result<[u8; 64], SignError> {
        self.1.check().map_err(|_| SignError)?;
        self.0.sign_once(input)
    }
}
fn drive<S: DeviceSigner>(
    config: Config,
    signer: S,
    pipes: Pipes,
    timeout: Duration,
    stop: &Stop,
) -> Result<(), Error> {
    let channel = Channel::authenticate(pipes, &config, stop.clone(), timeout)?;
    stop.check()?;
    let mut client = Client::new(channel, Guard(signer, stop.clone()), config.target)?;
    *stop.0.core.lock().unwrap() = Some(client.cancellation());
    loop {
        stop.check()?;
        let (request, redeem) = {
            let mut inbox = stop.0.inbox.lock().unwrap();
            (inbox.request.take(), inbox.redeem.take())
        };
        if let Some(delivery) = redeem {
            let reply = match client.accept(delivery) {
                Ok(update) => Ok(update),
                Err(ProtocolError::Stale) => Err(Error::Stale),
                Err(e) => return Err(e.into()),
            };
            let mut inbox = stop.0.inbox.lock().unwrap();
            stop.check()?;
            inbox.reply = Some(reply);
            stop.0.changed.notify_all();
        }
        match request {
            Some(Query::Status) => client.status()?,
            Some(Query::Events(last)) => client.events(last)?,
            None => (),
        }
        if let Some(delivery) = client.poll()? {
            let mut inbox = stop.0.inbox.lock().unwrap();
            stop.check()?;
            inbox.latest = Some(delivery);
            stop.0.changed.notify_all();
        }
        thread::park_timeout(TICK);
    }
}

#[cfg(any(windows, test))]
fn station_host(dns: &str) -> bool {
    (1..=253).contains(&dns.len())
        && dns.split('.').all(|l| {
            (1..=63).contains(&l.len())
                && !l.starts_with('-')
                && !l.ends_with('-')
                && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
}
#[cfg(test)]
#[test]
fn strict_station_address() {
    assert!(station_host("read.example.test"));
    for bad in [
        "",
        "-proxy",
        "a@b",
        "b:443",
        "a/b",
        "a. .b",
        "a..b",
        "a\nb",
        "127.0.0.1 -p 5",
    ] {
        assert!(!station_host(bad))
    }
}
/// Trusted native caller only. The station directory, login and command are fixed.
/// The normal Driver and unauthenticated Config still only support loopback.
#[cfg(windows)]
pub fn station(
    dns: &str,
    port: u16,
    enrollment: Enrollment,
    target: Target,
) -> Result<impl servicelink_core::VerifiedTransport + use<>, Error> {
    if !station_host(dns) {
        return Err(Error::Binding);
    }
    let c = Config::new(
        Ipv4Addr::LOCALHOST,
        port,
        "moss-read-link",
        enrollment,
        target,
    )?;
    let stop = Stop::default();
    let pipes = Pipes::spawn(ssh::station(&c, dns)?, &stop)?;
    Channel::authenticate(pipes, &c, stop, Duration::from_secs(12))
}
