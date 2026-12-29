#![doc = include_str!("../README.md")]
#![forbid(unsafe_code)]

mod observation;
#[cfg(test)]
mod tests;
mod wire;

pub use observation::{Event, Game, Kind, Level, PlayerHttp, Status, Unit, UnitState};
use sha2::{Digest, Sha256};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
pub use wire::VerifiedChallenge;
use wire::{Challenge, Proposal, Request, reply};
use zeroize::{Zeroize, Zeroizing};

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Peer {
    /// SHA-256 of the SSH host public key blob, verified outside P2T.
    pub host_key_sha256: [u8; 32],
    pub uid: u32,
}

/// Trusted native adapter for one authenticated, unbuffered byte stream. Never
/// derive peer() from JSON. WouldBlock means retry, Ok(0) means disconnected.
/// close must discard pending writes, release the stream and never reconnect.
pub trait VerifiedTransport {
    fn peer(&self) -> Peer;
    /// Only for adapters that already sent and byte-matched this exact hello
    /// while establishing the channel. Never derive this mark from peer data.
    fn take_hello_start(&mut self) -> Option<HelloStart> {
        None
    }
    fn try_read(&mut self, dst: &mut [u8]) -> io::Result<usize>;
    fn try_write(&mut self, src: &[u8]) -> io::Result<usize>;
    fn close(&mut self);
}

pub struct SignError;
/// A trusted, ready-to-use, nonblocking native signer. No prompts or I/O here.
pub trait DeviceSigner {
    fn public_key(&self) -> [u8; 32];
    fn sign_once(self, proof: VerifiedChallenge) -> Result<[u8; 64], SignError>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reads {
    Monitor,
    Logs,
    Both,
}
impl Reads {
    pub fn covers(self, action: Self) -> bool {
        self == Self::Both || self == action
    }
}

/// Provisioned out of band. Moved into the connection and immutable thereafter.
pub struct Target {
    pub peer: Peer,
    pub service_id: String,
    pub principal_id: String,
    pub principal_revision: u64,
    pub device_id: String,
    pub device_revision: u64,
    /// SHA-256 of the device's raw Ed25519 verifying key.
    pub device_fingerprint: [u8; 32],
    pub instance: String,
    /// P2T hash of the owner-provisioned instance mapping.
    pub mapping: [u8; 32],
    pub actions: Reads,
    pub ttl: u64,
}

/// No transport strings, remote diagnostics, credentials or arbitrary log text.
#[derive(Debug, PartialEq, Eq)]
pub enum Update {
    Pending,
    Approved { actions: Reads, expires_at: u64 },
    Status(Status),
    Events(Vec<Event>),
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Binding,
    Signing,
    Timeout,
    Expired,
    Clock,
    Rejected,
    Revoked,
    Denied,
    Disconnected,
    Malformed,
    Cancelled,
    Closed,
    Busy,
    Limit,
    Stale,
}

/// Call cancel on disconnect or selection change. Wake the native driver too.
#[derive(Clone)]
pub struct Cancellation(Arc<AtomicBool>);
impl Cancellation {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
    fn cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Opaque until checked against the current selection immediately before use.
pub struct Delivery {
    connection: Cancellation,
    generation: u64,
    update: Update,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    Challenge,
    Pending,
    Decision,
    Status,
    Events(u16),
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Sending(Expect),
    Waiting(Expect),
    Idle,
    Closed,
}

#[derive(Clone, Copy)]
struct Now {
    wall: u64,
    nanos: u32,
    mono: Instant,
}
impl Now {
    fn read() -> Result<Self, Error> {
        let wall = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Clock)?;
        Ok(Self {
            wall: wall.as_secs(),
            nanos: wall.subsec_nanos(),
            mono: Instant::now(),
        })
    }
    fn after(self, seconds: u64) -> Instant {
        self.mono + Duration::from_secs(seconds)
    }
}

const MAX_RESPONSE: usize = 16384;
const MAX_REQUEST: usize = 2048;
/// One-use local timestamp captured just before queuing the bootstrap hello.
pub struct HelloStart(Now);
impl HelloStart {
    pub fn capture() -> Result<Self, Error> {
        Now::read().map(Self)
    }
}

const FRAME_SECONDS: u64 = 2;

pub struct Client<T: VerifiedTransport, S: DeviceSigner> {
    stream: T,
    signer: Option<S>,
    target: Target,
    connection: Cancellation,
    phase: Phase,
    proposal: Option<Proposal>,
    granted: Option<Reads>,
    seq: u32,
    generation: u64,
    sent: Now,
    last: Now,
    // Absolute expiration is independently capped by elapsed monotonic time.
    expires: Option<(u64, Instant)>,
    io_deadline: Option<Instant>,
    output: Zeroizing<Vec<u8>>,
    offset: usize,
    input: Zeroizing<Vec<u8>>,
    #[cfg(test)]
    clock: Option<Now>,
}

impl<T: VerifiedTransport, S: DeviceSigner> Drop for Client<T, S> {
    fn drop(&mut self) {
        self.close();
    }
}

impl<T: VerifiedTransport, S: DeviceSigner> Client<T, S> {
    pub fn new(mut stream: T, signer: S, target: Target) -> Result<Self, Error> {
        let now = Now::read().inspect_err(|_| stream.close())?;
        if !target.valid()
            || stream.peer() != target.peer
            || <[u8; 32]>::from(Sha256::digest(signer.public_key())) != target.device_fingerprint
        {
            stream.close();
            return Err(Error::Binding);
        }
        let hello = Request::Hello {
            service_id: &target.service_id,
            device_id: &target.device_id,
            instance: &target.instance,
            actions: target.actions.wire(),
            ttl: target.ttl,
        };
        let output = encode(hello).inspect_err(|_| stream.close())?;
        Ok(Self {
            stream,
            signer: Some(signer),
            target,
            connection: Cancellation(Arc::new(AtomicBool::new(false))),
            phase: Phase::Sending(Expect::Challenge),
            proposal: None,
            granted: None,
            seq: 0,
            generation: 0,
            sent: now,
            last: now,
            expires: None,
            io_deadline: Some(now.after(FRAME_SECONDS)),
            output,
            offset: 0,
            input: Zeroizing::new(Vec::with_capacity(MAX_RESPONSE)),
            #[cfg(test)]
            clock: None,
        })
    }
    pub fn cancellation(&self) -> Cancellation {
        self.connection.clone()
    }
    pub fn close(&mut self) {
        if self.phase != Phase::Closed {
            self.phase = Phase::Closed;
            self.connection.cancel();
            self.stream.close();
            self.signer = None;
            self.proposal = None;
            self.granted = None;
            self.input.zeroize();
            self.output.zeroize();
        }
    }
    fn check(&mut self) -> Result<Now, Error> {
        if self.phase == Phase::Closed {
            return Err(Error::Closed);
        }
        if self.connection.cancelled() {
            return Err(Error::Cancelled);
        }
        if self.stream.peer() != self.target.peer {
            return Err(Error::Binding);
        }
        #[cfg(test)]
        let now = self.clock.map_or_else(Now::read, Ok)?;
        #[cfg(not(test))]
        let now = Now::read()?;
        if (now.wall, now.nanos) < (self.last.wall, self.last.nanos) || now.mono < self.last.mono {
            return Err(Error::Clock);
        }
        self.last = now;
        if self
            .expires
            .is_some_and(|(wall, mono)| now.wall >= wall || now.mono >= mono)
        {
            return Err(Error::Expired);
        }
        if self.io_deadline.is_some_and(|d| now.mono >= d) {
            return Err(Error::Timeout);
        }
        Ok(now)
    }
    fn expire_at(&mut self, until: u64) -> Result<(), Error> {
        // Recheck the old deadline before moving to the next phase. A wall
        // clock jump followed by a stall must not add time to the grant.
        let now = self.check()?;
        let remaining = until.checked_sub(now.wall).ok_or(Error::Expired)?;
        let cap = self
            .sent
            .after((until - self.sent.wall).min(self.target.ttl));
        self.expires = Some((until, cap.min(now.after(remaining))));
        self.check().map(|_| ())
    }
    fn ensure_quiet(&mut self) -> Result<(), Error> {
        if !self.input.is_empty() || progress(self.stream.try_read(&mut [0]), 1)?.is_some() {
            return Err(Error::Malformed);
        }
        Ok(())
    }
    fn checked<R>(&mut self, f: impl FnOnce(&mut Self) -> Result<R, Error>) -> Result<R, Error> {
        let result = self
            .check()
            .and_then(|_| f(self))
            .and_then(|r| self.check().map(|_| r));
        if result.is_err() {
            self.close();
        }
        result
    }
    /// Do one bounded I/O step. Keep polling while waiting for the owner and
    /// while idle. Any error is terminal. No implicit retries or reconnection.
    pub fn poll(&mut self) -> Result<Option<Delivery>, Error> {
        self.checked(|s| {
            let update = match s.phase {
                Phase::Sending(next) => {
                    s.write(next)?;
                    None
                }
                Phase::Waiting(next) => s.read(next)?,
                Phase::Idle => {
                    s.ensure_quiet()?;
                    None
                }
                Phase::Closed => return Err(Error::Closed),
            };
            Ok(update.map(|update| {
                s.generation += 1;
                Delivery {
                    connection: s.connection.clone(),
                    generation: s.generation,
                    update,
                }
            }))
        })
    }
    /// Redeem on the native owner task, immediately before applying a UI update.
    /// A queued reply from an old selection or request cannot pass this check.
    pub fn accept(&mut self, delivery: Delivery) -> Result<Update, Error> {
        if !Arc::ptr_eq(&self.connection.0, &delivery.connection.0)
            || delivery.generation != self.generation
        {
            return Err(Error::Stale);
        }
        self.checked(|s| {
            if s.phase == Phase::Idle {
                s.ensure_quiet()?;
            } else if s.phase == Phase::Waiting(Expect::Decision) && s.input.is_empty() {
                // Detect EOF before presenting a queued Pending. A decision may
                // already be available, so retain its bytes for the next poll.
                s.read_chunk()?;
            }
            Ok(delivery.update)
        })
    }
    pub fn status(&mut self) -> Result<(), Error> {
        self.query(None)
    }
    pub fn events(&mut self, last: u16) -> Result<(), Error> {
        self.query(Some(last))
    }
    fn query(&mut self, last: Option<u16>) -> Result<(), Error> {
        self.checked(|s| {
            if s.phase == Phase::Idle {
                s.ensure_quiet()
            } else {
                Ok(())
            }
        })?;
        let allowed = self.granted.ok_or(Error::Denied)?;
        if self.phase != Phase::Idle {
            return Err(Error::Busy);
        }
        if self.seq >= 64 {
            return Err(Error::Limit);
        }
        let seq = self.seq + 1;
        let instance = &self.target.instance;
        let (request, next) = match last {
            None if allowed.covers(Reads::Monitor) => {
                (Request::Status { instance, seq }, Expect::Status)
            }
            Some(last) if allowed.covers(Reads::Logs) => {
                if !(1..=50).contains(&last) {
                    return Err(Error::Limit);
                }
                (
                    Request::Logs {
                        instance,
                        seq,
                        last,
                    },
                    Expect::Events(last),
                )
            }
            _ => return Err(Error::Denied),
        };
        let output = encode(request)?;
        self.seq = seq;
        self.generation += 1;
        self.send(output, next);
        Ok(())
    }
    fn send(&mut self, output: Zeroizing<Vec<u8>>, next: Expect) {
        self.output = output;
        self.offset = 0;
        self.phase = Phase::Sending(next);
        self.io_deadline = Some(self.last.after(FRAME_SECONDS));
    }
    fn write(&mut self, next: Expect) -> Result<(), Error> {
        self.ensure_quiet()?;
        let before_write = self.check()?;
        let tail = &self.output[self.offset..];
        let Some(n) = progress(self.stream.try_write(tail), tail.len())? else {
            return Ok(());
        };
        self.offset += n;
        if self.offset == self.output.len() {
            self.output.zeroize();
            self.check()?;
            if next == Expect::Challenge {
                // The peer can already have processed the LF when write returns.
                self.sent = match self.stream.take_hello_start() {
                    Some(HelloStart(mark)) => {
                        if mark.mono > before_write.mono
                            || (mark.wall, mark.nanos) > (before_write.wall, before_write.nanos)
                        {
                            return Err(Error::Clock);
                        }
                        if self.last.mono >= mark.after(15) {
                            return Err(Error::Expired);
                        }
                        mark
                    }
                    None => before_write,
                };
            }
            self.phase = Phase::Waiting(next);
            self.io_deadline = Some(match next {
                Expect::Challenge => self.sent.after(15),
                Expect::Status | Expect::Events(_) => self.last.after(16),
                _ => self.last.after(15),
            });
        }
        Ok(())
    }
    fn read_chunk(&mut self) -> Result<(), Error> {
        let mut chunk = Zeroizing::new([0; 4096]);
        let size = chunk.len().min(MAX_RESPONSE - self.input.len());
        let Some(n) = progress(self.stream.try_read(&mut chunk[..size]), size)? else {
            return Ok(());
        };
        self.check()?;
        if self.input.is_empty() {
            self.bound_frame();
        }
        self.input.extend_from_slice(&chunk[..n]);
        Ok(())
    }
    fn read(&mut self, next: Expect) -> Result<Option<Update>, Error> {
        if !self.input.contains(&b'\n') {
            self.read_chunk()?;
        }
        let Some(end) = self.input.iter().position(|&b| b == b'\n') else {
            if self.input.len() == MAX_RESPONSE {
                return Err(Error::Limit);
            }
            return Ok(None);
        };
        // Only pending + decision can arrive together. Do not retain any
        // unsolicited frames for use as the response to a future request.
        let line = Zeroizing::new(self.input.drain(..=end).collect::<Vec<_>>());
        if next != Expect::Pending && !self.input.is_empty() {
            return Err(Error::Malformed);
        }
        let update = self.receive(next, &line)?;
        if self.phase == Phase::Idle {
            self.ensure_quiet()?;
        }
        Ok(update)
    }
    fn bound_frame(&mut self) {
        let end = self.last.after(FRAME_SECONDS);
        self.io_deadline = Some(self.io_deadline.map_or(end, |d| d.min(end)));
    }
    fn receive(&mut self, next: Expect, line: &[u8]) -> Result<Option<Update>, Error> {
        let now = self.check()?;
        let update = match next {
            Expect::Challenge => {
                let challenge: Challenge = reply(line)?;
                let (proposal, input) = challenge.verify(&self.target, self.sent.wall, now.wall)?;
                self.expire_at(proposal.proof_until)?;
                self.ensure_quiet()?;
                self.check()?;
                let signer = self.signer.take().ok_or(Error::Signing)?;
                let signature =
                    Zeroizing::new(signer.sign_once(input).map_err(|_| Error::Signing)?);
                self.check()?;
                let hex = Zeroizing::new(hex::encode(signature.as_slice()));
                self.proposal = Some(proposal);
                self.send(encode(Request::Proof { signature: &hex })?, Expect::Pending);
                return Ok(None);
            }
            Expect::Pending => {
                let proposal = self.proposal.as_ref().ok_or(Error::Binding)?;
                proposal.pending(reply(line)?)?;
                self.expire_at(proposal.review_until)?;
                self.phase = Phase::Waiting(Expect::Decision);
                self.io_deadline = None;
                if !self.input.is_empty() {
                    self.bound_frame();
                }
                return Ok(Some(Update::Pending));
            }
            Expect::Decision => {
                let proposal = self.proposal.take().ok_or(Error::Binding)?;
                let (actions, expires_at) =
                    proposal.approved(reply(line)?, &self.target, now.wall)?;
                self.granted = Some(actions);
                self.expire_at(expires_at)?;
                Update::Approved {
                    actions,
                    expires_at,
                }
            }
            Expect::Status => {
                Update::Status(observation::status(line, self.seq, &self.target.instance)?)
            }
            Expect::Events(last) => Update::Events(observation::events(
                line,
                self.seq,
                &self.target.instance,
                last,
            )?),
        };
        self.check()?;
        self.phase = Phase::Idle;
        self.io_deadline = None;
        Ok(Some(update))
    }
}

fn encode(request: Request<'_>) -> Result<Zeroizing<Vec<u8>>, Error> {
    let mut bytes = Zeroizing::new(Vec::with_capacity(MAX_REQUEST));
    serde_json::to_writer(&mut *bytes, &request).map_err(|_| Error::Malformed)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_REQUEST {
        return Err(Error::Limit);
    }
    Ok(bytes)
}
fn progress(result: io::Result<usize>, limit: usize) -> Result<Option<usize>, Error> {
    match result {
        Ok(n) if n > 0 && n <= limit => Ok(Some(n)),
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(None),
        _ => Err(Error::Disconnected),
    }
}
