//! Fixed OpenSSH command. No account lookup, owner/worker calls, or path options.
use super::*;
use rustix::{
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    io::{read, write},
    process::{DumpableBehavior, geteuid, getuid, set_dumpable_behavior},
};
use std::{
    io::{self, IsTerminal},
    os::fd::AsFd,
    os::unix::fs::FileTypeExt,
};

fn allowed(real: u32, effective: u32, no_args: bool) -> Result<u32> {
    if real != effective || !ssh_uid(real) || !no_args {
        return Err("access_denied");
    }
    Ok(real)
}

fn open_device(no_args: bool) -> Result<UnixStream> {
    let uid = allowed(getuid().as_raw(), geteuid().as_raw(), no_args)?;
    if std::env::var_os("SSH_ORIGINAL_COMMAND").is_some()
        || std::env::var_os("SSH_TTY").is_some()
        || io::stdin().is_terminal()
        || io::stdout().is_terminal()
    {
        return Err("access_denied");
    }
    set_dumpable_behavior(DumpableBehavior::NotDumpable).map_err(|_| IO)?;
    let dir = directory(uid, true)?;
    let d = fs::symlink_metadata(&dir).map_err(|_| IO)?;
    let path = dir.join("device");
    let s = fs::symlink_metadata(&path).map_err(|_| IO)?;
    if !d.is_dir()
        || d.uid() != 0
        || d.mode() & 0o777 != 0o711
        || !s.file_type().is_socket()
        || s.uid() != uid
        || s.mode() & 0o777 != 0o600
    {
        return Err("unsafe_runtime");
    }
    connect(&path) // Also require uid 0 from SO_PEERCRED, before sending any bytes.
}

fn nonblocking(f: &impl AsFd) -> Result<()> {
    let flags = fcntl_getfl(f).map_err(|_| IO)?;
    fcntl_setfl(f, flags | OFlags::NONBLOCK).map_err(|_| IO)
}

fn output(f: &impl AsFd, value: &Value) -> Result<()> {
    let mut bytes = serde_json::to_vec(value).map_err(|_| IO)?;
    bytes.push(b'\n');
    if bytes.len() > RESPONSE || write(f, &bytes).ok() != Some(bytes.len()) {
        return Err("output_closed");
    }
    Ok(())
}

// At most one request or result in flight. While awaiting review or work, poll
// stdin too: EOF, half-close and early frames must invalidate the broker socket.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Hello,
    Challenge,
    Proof,
    Pending,
    Decision,
    Read,
    Result,
}
impl Stage {
    fn expects_device(self) -> bool {
        matches!(self, Self::Hello | Self::Proof | Self::Read)
    }
    fn request(self, bytes: &[u8], broker: &UnixStream) -> Result<Self> {
        let frame: Frame = serde_json::from_slice(bytes).map_err(|_| "invalid_request")?;
        let next = match (self, &frame) {
            (Self::Hello, Frame::Hello { .. }) => Self::Challenge,
            (Self::Proof, Frame::Proof { .. }) => Self::Pending,
            (Self::Read, Frame::Status { .. } | Frame::Logs { .. }) => Self::Result,
            _ => return Err("invalid_stage"),
        };
        // A canonicalized frame must also fit P2B's device input limit.
        let mut line = serde_json::to_vec(&frame).map_err(|_| "invalid_request")?;
        line.push(b'\n');
        if line.len() > LIMIT {
            return Err("frame_too_large");
        }
        if write(broker, &line).ok() != Some(line.len()) {
            return Err(IO);
        }
        Ok(next)
    }
    fn response(self, v: &Value) -> Result<Option<Self>> {
        if v["ok"] == false && v["error"]["code"].is_string() {
            return Ok(match (self, v["error"]["code"].as_str()) {
                (Self::Result, Some("scope_exceeded" | "invalid_limit")) => Some(Self::Read),
                _ => None,
            });
        }
        if v["ok"] != true {
            return Err(IO);
        }
        let d = &v["data"];
        Ok(Some(match (self, d["stage"].as_str()) {
            (Self::Challenge, Some("challenge")) => Self::Proof,
            (Self::Pending, Some("pending")) => Self::Decision,
            (Self::Decision, Some("active")) if d["entry"] == "sshReadOnly" => Self::Read,
            (Self::Result, None) if d["seq"].is_u64() && d["observation"].is_object() => Self::Read,
            _ => return Err(IO),
        }))
    }
}

fn relay(input: &impl AsFd, out: &impl AsFd, broker: UnixStream) -> Result<bool> {
    let end = after(15 + crate::auth::live::MAX_TTL);
    let mut stage = Stage::Hello;
    let mut buf = Vec::new();
    let mut until = end;
    // Read one byte beyond the limit so a full frame cannot hide a queued byte.
    let mut chunk = [0; LIMIT + 1];
    loop {
        let mut fds = [
            PollFd::new(input, PollFlags::IN | PollFlags::RDHUP),
            PollFd::new(&broker, PollFlags::IN | PollFlags::RDHUP),
            PollFd::new(out, PollFlags::empty()),
        ];
        wait(&mut fds, until)?;
        let client = fds[0].revents();
        let server = fds[1].revents();
        if !fds[2].revents().is_empty()
            || client
                .intersects(PollFlags::HUP | PollFlags::RDHUP | PollFlags::ERR | PollFlags::NVAL)
        {
            return Ok(stage == Stage::Read && buf.is_empty());
        }
        if !client.is_empty() {
            if !stage.expects_device() || !server.is_empty() {
                return Err("invalid_sequence");
            }
            let n = read(input, &mut chunk).map_err(|_| IO)?;
            if n == 0 {
                return Ok(stage == Stage::Read && buf.is_empty());
            }
            if buf.is_empty() {
                until = end.min(after(2));
            }
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > LIMIT {
                return Err("frame_too_large");
            }
            if let Some(at) = buf.iter().position(|&c| c == b'\n') {
                if at + 1 != buf.len() {
                    return Err("invalid_sequence");
                }
                device_ready(input, true)?;
                stage = stage.request(&buf, &broker)?;
                buf.clear();
                until = end;
            }
        } else {
            if stage.expects_device() && !buf.is_empty() {
                return Err("disconnected");
            }
            let n = read(&broker, &mut chunk).map_err(|_| IO)?;
            if n == 0 {
                return Err("disconnected");
            }
            // Pending and the owner's decision may share a single kernel read.
            for part in chunk[..n].split_inclusive(|&c| c == b'\n') {
                if buf.is_empty() {
                    until = end.min(after(2));
                }
                buf.extend_from_slice(part);
                if buf.len() > RESPONSE {
                    return Err(IO);
                }
                if buf.ends_with(b"\n") {
                    let v: Value = serde_json::from_slice(&buf).map_err(|_| IO)?;
                    let next = stage.response(&v)?;
                    device_ready(input, true)?;
                    output(out, &v)?;
                    let Some(s) = next else { return Ok(false) };
                    stage = s;
                    buf.clear();
                    until = end;
                }
            }
        }
    }
}

pub(in crate::linux) fn device_ssh(no_args: bool) -> bool {
    let input = io::stdin();
    let out = io::stdout();
    if out.is_terminal() || nonblocking(&out).is_err() {
        return false;
    }
    let run = || {
        let broker = open_device(no_args)?;
        nonblocking(&input)?;
        relay(&input, &out, broker)
    };
    match run() {
        Ok(ok) => ok,
        Err("output_closed") => false, // never append an error to a partial write
        Err(code) => {
            let _ = output(&out, &error(code));
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Shutdown;

    #[test]
    fn ssh_route_requires_a_dedicated_uid_and_separate_explicit_owner_mode() {
        let pin = "de".repeat(32);
        for uid in [0, 1, 999, 60000, 65534, 65535, u32::MAX] {
            assert!(allowed(uid, uid, true).is_err());
            assert!(parse(&["serve", &uid.to_string(), &pin], true).is_err());
        }
        assert!(allowed(1001, 1002, true).is_err());
        assert!(allowed(1001, 1001, false).is_err());
        assert_eq!(allowed(1001, 1001, true), Ok(1001));
        assert!(parse(&["serve", "1001"], true).is_err());
        assert!(parse(&["serve", "1001", &pin], false).is_err());
        assert!(parse(&["serve", "1001", &pin], true).is_ok());
        assert_ne!(
            directory(1001, true).unwrap(),
            directory(1001, false).unwrap()
        );
    }

    #[test]
    fn invalid_frames_and_half_close_do_not_reach_the_broker() {
        for (msg, closed) in [
            ("{\"op\":\"approve\"}\n".into(), false),
            ("{\"op\":\"proof\",\"signature\":\"x\"}\n".into(), false),
            ("{}\n{}\n".into(), false),
            ("x".repeat(LIMIT) + "\n", false),
            ("{\"op\":\"hello\"}\n".into(), true),
        ] {
            let (mut client, input) = UnixStream::pair().unwrap();
            let (mut root, broker) = UnixStream::pair().unwrap();
            client.write_all(msg.as_bytes()).unwrap();
            if closed {
                client.shutdown(Shutdown::Write).unwrap();
            }
            assert_ne!(relay(&input, &input, broker), Ok(true));
            assert_eq!(root.read(&mut [0]).unwrap(), 0);
        }
    }

    #[test]
    fn full_output_queue_fails_immediately_and_local_activation_is_never_forwarded() {
        let (tx, _rx) = UnixStream::pair().unwrap();
        nonblocking(&tx).unwrap();
        while write(&tx, &[0; 4096]).is_ok() {}
        assert_eq!(output(&tx, &json!({"ok":true})), Err("output_closed"));
        assert!(
            Stage::Decision
                .response(&success(json!({"stage":"active","entry":"readOnly"})))
                .is_err()
        );
    }
}
