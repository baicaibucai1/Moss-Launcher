//! Authentication bootstrap. OpenSSH exposes no portable authenticated-session
//! handle. Only stdout from a strict, pinned, no-PTY session can carry P2T.
use crate::{Config, Error, Stop, pipe::Pipes};
use servicelink_core::{HelloStart, Peer, VerifiedTransport};
use std::{
    io, thread,
    time::{Duration, Instant},
};

pub(super) const TICK: Duration = Duration::from_millis(10);

pub(super) struct Channel {
    peer: Peer,
    pipes: Option<Pipes>,
    hello: Option<Vec<u8>>,
    hello_start: Option<HelloStart>,
    first: Option<u8>,
    stop: Stop,
}
impl Channel {
    pub fn authenticate(
        mut pipes: Pipes,
        c: &Config,
        stop: Stop,
        timeout: Duration,
    ) -> Result<Self, Error> {
        let start = Instant::now();
        let hello = c.hello();
        // No P2T output is permitted before the first request. Never use a
        // diagnostic, local echo or unsolicited greeting as an auth signal.
        if !matches!(pipes.read(&mut [0]),Err(e) if e.kind()==io::ErrorKind::WouldBlock) {
            return Err(Error::Authentication);
        }
        let hello_start = HelloStart::capture()?;
        let mut written = false;
        loop {
            stop.check()?;
            if start.elapsed() >= timeout || (!written && start.elapsed() >= Duration::from_secs(2))
            {
                return Err(Error::Timeout);
            }
            if !written {
                match pipes.write(&hello) {
                    Ok(n) if n == hello.len() => written = true,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                    _ => return Err(Error::Authentication),
                }
            }
            if written {
                let mut byte = [0];
                match pipes.read(&mut byte) {
                    Ok(1) => {
                        stop.check()?;
                        // No identity data is taken from the byte. A pre-auth
                        // banner/diagnostic goes to stderr, which is discarded.
                        // Login UID comes from the trusted local mapping only.
                        return Ok(Self {
                            peer: c.enrollment.peer(),
                            pipes: Some(pipes),
                            hello: Some(hello),
                            hello_start: Some(hello_start),
                            first: Some(byte[0]),
                            stop,
                        });
                    }
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => (),
                    _ => return Err(Error::Authentication),
                }
            }
            thread::park_timeout(TICK);
        }
    }
    fn open(&mut self) -> io::Result<&mut Pipes> {
        if self.stop.check().is_err() {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        self.pipes.as_mut().ok_or(io::ErrorKind::BrokenPipe.into())
    }
}
impl VerifiedTransport for Channel {
    fn take_hello_start(&mut self) -> Option<HelloStart> {
        self.hello_start.take()
    }
    fn peer(&self) -> Peer {
        self.peer
    }
    fn try_read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        // A fast peer can answer before the pump's write acknowledgement.
        // Release that response only once the core has completed the write.
        if self.hello.is_some() || self.open()?.writing() {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        if let Some(byte) = self.first.take() {
            *dst.first_mut().ok_or(io::ErrorKind::InvalidInput)? = byte;
            return Ok(1);
        }
        self.open()?.read(dst)
    }
    fn try_write(&mut self, src: &[u8]) -> io::Result<usize> {
        self.open()?;
        if let Some(sent) = self.hello.take() {
            // Acknowledge the exact pre-sent hello once. No second hello and
            // no approximation if the core changes its canonical encoding.
            return if sent == src {
                Ok(src.len())
            } else {
                Err(io::ErrorKind::InvalidData.into())
            };
        }
        self.open()?.write(src)
    }
    fn close(&mut self) {
        self.pipes.take();
    }
}
