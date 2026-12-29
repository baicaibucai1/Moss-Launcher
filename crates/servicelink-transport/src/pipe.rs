//! Only the two pipe pumps may block in OS I/O. They hold no client or signer.
use crate::{Error, Stop};
use std::{
    io::{self, Read, Write},
    process::{Child, Command},
    sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use zeroize::Zeroizing;

pub(super) type Bytes = Zeroizing<Vec<u8>>;
const CHUNK: usize = 4096;
const WRITE_LIMIT: usize = 2048;

enum Endpoint {
    Child(Child),
    #[cfg(all(test, target_os = "linux"))]
    Socket(std::os::unix::net::UnixStream),
}
pub(super) struct OwnedChild {
    endpoint: Endpoint,
    pumps: Vec<JoinHandle<()>>,
    #[cfg(test)]
    reaped: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl Drop for OwnedChild {
    fn drop(&mut self) {
        // The queue endpoints have already been dropped. Closing stdin lets a
        // normal OpenSSH client send EOF and disconnect before forced teardown.
        match &mut self.endpoint {
            Endpoint::Child(child) => {
                let deadline = Instant::now() + Duration::from_millis(250);
                while matches!(child.try_wait(), Ok(None)) && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(5));
                }
                if !matches!(child.try_wait(), Ok(Some(_))) {
                    let _ = child.kill();
                }
                let _waited = child.wait();
                #[cfg(test)]
                self.reaped
                    .store(_waited.is_ok(), std::sync::atomic::Ordering::Release);
            }
            #[cfg(all(test, target_os = "linux"))]
            Endpoint::Socket(socket) => {
                let _ = socket.shutdown(std::net::Shutdown::Both);
            }
        }
        for pump in self.pumps.drain(..) {
            let _ = pump.join();
        }
    }
}

pub(super) struct Pipes {
    input: Receiver<Bytes>,
    output: SyncSender<Bytes>,
    ack: Receiver<usize>,
    chunk: Bytes,
    at: usize,
    writing: bool,
    // Keep last. Drop all endpoints before joining the pumps, even on panic.
    pub process: Option<OwnedChild>,
}
impl Pipes {
    pub fn spawn(mut command: Command, stop: &Stop) -> Result<Self, Error> {
        stop.check()?;
        let mut child = command.spawn().map_err(|_| Error::Unavailable)?;
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        Self::pump(Endpoint::Child(child), stdin, stdout, stop)
    }
    #[cfg(all(test, target_os = "linux"))]
    pub fn fixture_socket(stop: &Stop) -> Result<Self, Error> {
        use std::os::{fd::AsFd, unix::net::UnixStream};
        let sock = UnixStream::from(
            io::stdin()
                .as_fd()
                .try_clone_to_owned()
                .map_err(|_| Error::Unavailable)?,
        );
        let tx = sock.try_clone().ok();
        let rx = sock.try_clone().ok();
        Self::pump(Endpoint::Socket(sock), tx, rx, stop)
    }
    fn pump(
        endpoint: Endpoint,
        stdin: Option<impl Write + Send + 'static>,
        stdout: Option<impl Read + Send + 'static>,
        stop: &Stop,
    ) -> Result<Self, Error> {
        let mut process = OwnedChild {
            endpoint,
            pumps: Vec::new(),
            #[cfg(test)]
            reaped: Default::default(),
        };
        let mut stdin = stdin.ok_or(Error::Unavailable)?;
        let mut stdout = stdout.ok_or(Error::Unavailable)?;
        let (in_tx, input) = mpsc::sync_channel(8);
        let (output, out_rx) = mpsc::sync_channel::<Bytes>(1);
        let (ack_tx, ack) = mpsc::sync_channel(1);
        let reader = thread::current();
        let overflow = stop.clone();
        process.pumps.push(
            thread::Builder::new()
                .name("link-read".into())
                .spawn(move || {
                    loop {
                        let mut bytes = Zeroizing::new(vec![0; CHUNK]);
                        let n = match stdout.read(&mut bytes) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => n,
                        };
                        bytes.truncate(n);
                        match in_tx.try_send(bytes) {
                            Ok(()) => reader.unpark(),
                            Err(TrySendError::Disconnected(_)) => break,
                            Err(TrySendError::Full(_)) => {
                                overflow.finish(Error::Backpressure);
                                overflow.cancel();
                                break;
                            }
                        }
                    }
                    drop(in_tx);
                    reader.unpark();
                })
                .map_err(|_| Error::Unavailable)?,
        );
        let writer = thread::current();
        let cancel = stop.clone();
        process.pumps.push(
            thread::Builder::new()
                .name("link-write".into())
                .spawn(move || {
                    while let Ok(bytes) = out_rx.recv() {
                        if cancel.check().is_err()
                            || stdin.write_all(&bytes).is_err()
                            || stdin.flush().is_err()
                            || ack_tx.try_send(bytes.len()).is_err()
                        {
                            break;
                        }
                        writer.unpark();
                    }
                    drop(ack_tx);
                    writer.unpark();
                })
                .map_err(|_| Error::Unavailable)?,
        );
        Ok(Self {
            input,
            output,
            ack,
            chunk: Zeroizing::new(Vec::new()),
            at: 0,
            writing: false,
            process: Some(process),
        })
    }
    #[cfg(test)]
    pub fn simulated(
        input: Receiver<Bytes>,
        output: SyncSender<Bytes>,
        ack: Receiver<usize>,
    ) -> Self {
        Self {
            input,
            output,
            ack,
            chunk: Zeroizing::new(Vec::new()),
            at: 0,
            writing: false,
            process: None,
        }
    }
    pub fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        if self.at == self.chunk.len() {
            self.chunk = match self.input.try_recv() {
                Ok(bytes) => bytes,
                Err(TryRecvError::Disconnected) => return Ok(0),
                Err(TryRecvError::Empty) => return Err(io::ErrorKind::WouldBlock.into()),
            };
            self.at = 0;
        }
        let n = dst.len().min(self.chunk.len() - self.at);
        dst[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
    // Report progress only when the writer actually completed the frame. The
    // core's two-second deadline therefore covers a blocked child stdin too.
    pub fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        if !self.writing {
            if src.is_empty() || src.len() > WRITE_LIMIT {
                return Err(io::ErrorKind::InvalidInput.into());
            }
            self.output
                .try_send(Zeroizing::new(src.to_vec()))
                .map_err(|e| match e {
                    TrySendError::Full(_) => io::ErrorKind::WouldBlock,
                    TrySendError::Disconnected(_) => io::ErrorKind::BrokenPipe,
                })?;
            self.writing = true;
        }
        let n = self.ack.try_recv().map_err(channel_error)?;
        self.writing = false;
        if n != src.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(n)
    }
    pub fn writing(&self) -> bool {
        self.writing
    }
}
fn channel_error(e: TryRecvError) -> io::Error {
    match e {
        TryRecvError::Empty => io::ErrorKind::WouldBlock,
        TryRecvError::Disconnected => io::ErrorKind::BrokenPipe,
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{process::Stdio, sync::atomic::Ordering};

    // Only the current test executable, with a fixed filter. No SSH or shell.
    #[test]
    fn fixture_child() {
        match std::env::var("MOSS_TEST_PIPE").as_deref() {
            Ok("blocked") => thread::sleep(Duration::from_secs(10)),
            Ok("full") => {
                let mut out = io::stdout().lock();
                for _ in 0..512 {
                    if out.write_all(&[b'x'; CHUNK]).is_err() {
                        break;
                    }
                }
            }
            Ok("echo") => {
                let mut buf = [0; 8];
                io::stdin().read_exact(&mut buf).unwrap();
                io::stdout().write_all(&buf).unwrap();
                io::stdout().flush().unwrap();
            }
            _ => (),
        }
    }
    fn child(case: &str, stop: &Stop) -> Pipes {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        crate::ssh::hide(&mut cmd);
        cmd.args([
            "--exact",
            "pipe::tests::fixture_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("MOSS_TEST_PIPE", case)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
        Pipes::spawn(cmd, stop).unwrap()
    }
    #[test]
    fn real_child_pipe_round_trip_and_reap() {
        let mut pipes = child("echo", &Stop::default());
        let reaped = pipes.process.as_ref().unwrap().reaped.clone();
        let deadline = Instant::now() + Duration::from_secs(3);
        let mut written = false;
        let mut buf = [0; 256];
        let mut seen = Vec::new();
        while Instant::now() < deadline {
            if !written {
                written = pipes.write(b"12345678").is_ok();
            }
            if let Ok(n) = pipes.read(&mut buf) {
                seen.extend_from_slice(&buf[..n]);
            }
            if written && seen.windows(8).any(|w| w == b"12345678") {
                break;
            }
            thread::park_timeout(Duration::from_millis(5));
        }
        assert!(written && seen.windows(8).any(|w| w == b"12345678"));
        drop(pipes);
        assert!(reaped.load(Ordering::Acquire));
    }
    #[test]
    fn full_and_unresponsive_children_cannot_hold_shutdown_open() {
        for case in ["full", "blocked"] {
            let stop = Stop::default();
            let mut pipes = child(case, &stop);
            let reaped = pipes.process.as_ref().unwrap().reaped.clone();
            assert_eq!(
                pipes.write(&[1; WRITE_LIMIT + 1]).unwrap_err().kind(),
                io::ErrorKind::InvalidInput
            );
            if case == "blocked" {
                let mut sent = 0;
                let deadline = Instant::now() + Duration::from_millis(300);
                while Instant::now() < deadline {
                    if pipes.write(&[1; WRITE_LIMIT]).is_ok() {
                        sent += 1;
                    } else {
                        thread::park_timeout(Duration::from_millis(5));
                    }
                }
                assert!(pipes.writing() && sent < 1024);
            } else {
                let (inbox, _) = stop
                    .0
                    .changed
                    .wait_timeout_while(stop.0.inbox.lock().unwrap(), Duration::from_secs(3), |i| {
                        i.terminal.is_none()
                    })
                    .unwrap();
                assert_eq!(inbox.terminal, Some(Error::Backpressure));
            }
            let start = Instant::now();
            drop(pipes);
            assert!(start.elapsed() < Duration::from_secs(3));
            assert!(reaped.load(Ordering::Acquire));
        }
    }
}
