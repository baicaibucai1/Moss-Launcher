//! Explicit single-use local broker. No new systemd unit, address option or forwarding API.
use super::{SOCKET, admin, config_file, identity::ROOT, now};
use crate::{
    auth::{
        Reply, Store,
        live::{Effect, Frame, Input, Link, Origin, Owner, Query, Work, ssh_uid},
    },
    policy::Config,
};
use rustix::{
    event::{PollFd, PollFlags, poll},
    net::{self, AddressFamily, SocketAddrUnix, SocketFlags, SocketType, sockopt::socket_peercred},
    process::Uid,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{
    fs::{self, File, Permissions},
    io::{Read, Write},
    os::unix::{
        fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(super) mod drill;
mod ssh;
pub(super) use ssh::device_ssh;

type Result<T> = std::result::Result<T, &'static str>;
const IO: &str = "ipc_unavailable";
const LIMIT: usize = 2048;
const RESPONSE: usize = 16384;
const TIMEOUT: &str = "deadline_expired";

fn after(seconds: u64) -> Instant {
    Instant::now() + Duration::from_secs(seconds)
}
fn clock() -> Result<u64> {
    now().map_err(|_| "clock_unavailable")
}

// The low privilege process uses the same observation functions as P1. It has
// no credential access. Even the root transport must pin a registered mapping.
pub(super) fn observe(work: Work, config: &Config, audit: &mut Value) -> Result<Value> {
    let i = work.resolve(config)?;
    audit["actor"] = json!(if work.ssh {
        "ssh.readOnly"
    } else {
        "local.readOnly"
    });
    audit["instance"] = json!(i.id);
    audit["action"] = json!(work.query.action());
    eprintln!("{}", json!({"begin":audit}));
    let data = match work.query {
        Query::Status {} => super::status(i),
        Query::Logs { last } => super::logs(i, last.into()).map_err(|_| "log_unavailable")?,
    };
    work.resolve(&config_file().map_err(|_| "configuration_unavailable")?)?;
    Ok(data)
}

fn directory(uid: u32, ssh: bool) -> Result<PathBuf> {
    runtime(uid, if ssh { "moss-ssh-read" } else { "moss-read" })
}
fn runtime(uid: u32, prefix: &'static str) -> Result<PathBuf> {
    let run = fs::symlink_metadata("/run").map_err(|_| IO)?;
    if !run.is_dir() || run.uid() != 0 || run.mode() & 0o022 != 0 {
        return Err("unsafe_runtime");
    }
    Ok(PathBuf::from(format!("/run/{prefix}-{uid}")))
}
struct Endpoints(PathBuf);
impl Drop for Endpoints {
    fn drop(&mut self) {
        for name in ["device", "owner"] {
            let _ = fs::remove_file(self.0.join(name));
        }
        let _ = fs::remove_dir(&self.0);
    }
}

fn socket() -> Result<std::os::fd::OwnedFd> {
    net::socket_with(
        AddressFamily::UNIX,
        SocketType::STREAM,
        SocketFlags::CLOEXEC | SocketFlags::NONBLOCK,
        None,
    )
    .map_err(|_| IO)
}
fn listen(path: &Path) -> Result<UnixListener> {
    let fd = socket()?;
    net::bind(&fd, &SocketAddrUnix::new(path).map_err(|_| IO)?).map_err(|_| IO)?;
    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(|_| IO)?;
    net::listen(&fd, 1).map_err(|_| IO)?;
    Ok(fd.into())
}
fn peer(s: &UnixStream, uid: u32) -> Result<()> {
    if socket_peercred(s).map_err(|_| IO)?.uid.as_raw() != uid {
        return Err("access_denied");
    }
    s.set_nonblocking(true).map_err(|_| IO)
}
fn connect(path: &Path) -> Result<UnixStream> {
    let fd = socket()?;
    net::connect(&fd, &SocketAddrUnix::new(path).map_err(|_| IO)?).map_err(|_| IO)?;
    let s = UnixStream::from(fd);
    peer(&s, 0)?;
    Ok(s)
}
fn wait(fds: &mut [PollFd<'_>], end: Instant) -> Result<()> {
    let left = end.checked_duration_since(Instant::now()).ok_or(TIMEOUT)?;
    if poll(fds, Some(&left.try_into().map_err(|_| TIMEOUT)?)).map_err(|_| IO)? == 0 {
        return Err(TIMEOUT);
    }
    Ok(())
}
fn send(mut s: &UnixStream, v: &impl Serialize) -> Result<()> {
    let mut data = serde_json::to_vec(v).map_err(|_| IO)?;
    data.push(b'\n');
    // No blocking writes under either lock. A partial frame terminates the connection.
    if data.len() > RESPONSE || s.write(&data).map_err(|_| IO)? != data.len() {
        return Err(IO);
    }
    Ok(())
}

fn device_ready(s: &impl std::os::fd::AsFd, require_idle: bool) -> Result<()> {
    let mut fd = [PollFd::new(s, PollFlags::IN | PollFlags::RDHUP)];
    poll(&mut fd, Some(&Duration::ZERO.try_into().map_err(|_| IO)?)).map_err(|_| IO)?;
    let flags = fd[0].revents();
    if flags.intersects(PollFlags::HUP | PollFlags::RDHUP | PollFlags::ERR | PollFlags::NVAL) {
        return Err("disconnected");
    }
    if require_idle && !flags.is_empty() {
        return Err("invalid_sequence");
    }
    Ok(())
}

// The snapshot carries the durable decision. Never let a full stderr pipe
// hold a connection open indefinitely or panic on a failed diagnostic write.
fn diagnostic(entry: &Value) {
    let stderr = std::io::stderr();
    let mut fd = [PollFd::new(&stderr, PollFlags::OUT)];
    if let Ok(timeout) = Duration::ZERO.try_into()
        && poll(&mut fd, Some(&timeout)).is_ok()
        && fd[0].revents().contains(PollFlags::OUT)
    {
        let _ = writeln!(stderr.lock(), "{entry}");
    }
}
fn receive<T: DeserializeOwned>(mut s: &UnixStream, end: Instant, max: usize) -> Result<T> {
    let mut data = Vec::new();
    loop {
        wait(&mut [PollFd::new(&s, PollFlags::IN)], end)?;
        let mut chunk = [0; 2048];
        let n = s.read(&mut chunk).map_err(|_| IO)?;
        if n == 0 {
            return Err("disconnected");
        }
        data.extend_from_slice(&chunk[..n]);
        if data.len() > max {
            return Err("frame_too_large");
        }
        if let Some(at) = data.iter().position(|b| *b == b'\n') {
            if at + 1 != data.len() {
                return Err("invalid_sequence");
            }
            return serde_json::from_slice(&data).map_err(|_| "invalid_request");
        }
    }
}
fn error(code: &str) -> Value {
    json!({"ok":false,"error":{"code":code}})
}
fn success(data: Value) -> Value {
    json!({"ok":true,"data":data})
}

enum Operation {
    Serve(Origin),
    Control(Owner),
}

fn parse(args: &[&str], ssh: bool) -> Result<(u32, Operation)> {
    let [op, uid, rest @ ..] = args else {
        return Err("invalid_arguments");
    };
    let uid = uid
        .parse::<u32>()
        .ok()
        .filter(|u| !matches!(*u, 0 | 65534 | u32::MAX))
        .filter(|u| !ssh || ssh_uid(*u))
        .ok_or("invalid_uid")?;
    if *op == "serve" {
        let origin = match (ssh, rest) {
            (true, [pin]) => Origin::ssh(pin)?,
            (false, []) => Origin::Local,
            _ => return Err("invalid_arguments"),
        };
        return Ok((uid, Operation::Serve(origin)));
    }
    let cmd = match (*op, rest) {
        ("list", []) => Owner::List {},
        ("show", [id]) => Owner::Show {
            request: id.to_string(),
        },
        ("approve", [id, digest, actions, ttl]) => Owner::Approve {
            request: id.to_string(),
            digest: digest.to_string(),
            actions: serde_json::from_value(json!(actions)).map_err(|_| "invalid_permission")?,
            ttl: ttl.parse().map_err(|_| "invalid_ttl")?,
        },
        ("reject", [id]) => Owner::Reject {
            request: id.to_string(),
        },
        ("revoke", [id]) => Owner::Revoke {
            session: id.to_string(),
        },
        _ => return Err("invalid_arguments"),
    };
    Ok((uid, Operation::Control(cmd)))
}

pub(super) fn command(args: &[&str], ssh: bool) -> Result<Reply> {
    let (uid, cmd) = parse(args, ssh)?;
    let dir = directory(uid, ssh)?;
    let data = match cmd {
        Operation::Control(op) => {
            let s = connect(&dir.join("owner"))?;
            send(&s, &op)?;
            let response: Value = receive(&s, after(4), RESPONSE)?;
            if response["ok"] != true {
                let code = response["error"]["code"].as_str().unwrap_or_default();
                return Err([
                    "invalid_stage",
                    "review_required",
                    "scope_exceeded",
                    "disconnected",
                    "approval_expired",
                    "stale_target",
                    "stale_grant",
                    "principal_disabled",
                    "device_revoked",
                    "session_expired",
                    "access_denied",
                    "state_invalid",
                    "state_unavailable",
                    "unsafe_state",
                    "commit_failed",
                    "commit_uncertain",
                    "lock_failed",
                    "deadline_expired",
                    "configuration_unavailable",
                    "agent_restricted",
                    "grant_expired",
                    "configuration_busy",
                    "explicit_deny",
                ]
                .into_iter()
                .find(|c| *c == code)
                .unwrap_or("owner_request_denied"));
            }
            response["data"].clone()
        }
        Operation::Serve(origin) => {
            serve(uid, dir, origin)?;
            json!({"stage":"closed"})
        }
    };
    Ok(Reply {
        data: Ok(data),
        delivery: None,
        events: vec![],
    })
}

fn acquire_config() -> Result<(File, Config)> {
    let dir = admin::config_dir().map_err(|_| "configuration_unavailable")?;
    // Independent brokers may read concurrently. P1 configure and agent changes
    // use an exclusive lock on the same directory throughout replacement.
    dir.try_lock_shared().map_err(|_| "configuration_busy")?;
    let config = config_file().map_err(|_| "configuration_unavailable")?;
    Ok((dir, config))
}

struct Broker {
    link: Link,
    device: UnixStream,
    owner: UnixListener,
    worker: Option<(UnixStream, Instant)>,
    store: Store,
}

impl Broker {
    fn transition(&mut self, input: Input, owner: Option<&UnixStream>) -> Result<()> {
        let (lock, cfg) = acquire_config().inspect_err(|code| {
            diagnostic(&self.link.failure(clock().unwrap_or(0), &input, code));
        })?;
        let pending = self.link.pending();
        let mut event = None;
        let result = self.link.handle(
            &self.store,
            &cfg,
            input,
            clock,
            |out| {
                // Recheck after locking and fsync, including a disconnect while
                // the owner was approving. A queued frame cannot preempt review.
                device_ready(&self.device, owner.is_none() || pending)?;
                match out {
                    Effect::Dispatch(work) => {
                        let worker =
                            connect(Path::new(SOCKET)).map_err(|_| "worker_unavailable")?;
                        send(&worker, &work)?;
                        self.worker = Some((worker, after(16)));
                    }
                    Effect::Reply(data) => {
                        if let Some(control) = owner {
                            if pending && data["stage"] == "active" {
                                send(&self.device, &success(data.clone()))?
                            }
                            if data["stage"] == "rejected" {
                                send(&self.device, &error("rejected"))?
                            }
                            send(control, &success(data))?;
                        } else {
                            send(&self.device, &success(data))?
                        }
                    }
                }
                Ok(())
            },
            |e| event = Some(e),
        );
        drop(lock);
        if let Some(e) = event {
            diagnostic(&e);
        }
        result
    }

    fn control(&mut self) -> Result<()> {
        let (s, _) = self.owner.accept().map_err(|_| IO)?;
        peer(&s, 0)?;
        let op = receive::<Owner>(&s, after(2).min(self.link.deadline()), LIMIT)?;
        // A connection that has exited, half-closed, or sent data before approval
        // is not eligible for an owner decision.
        if let Err(code) = device_ready(&self.device, self.link.pending()) {
            let _ = send(&s, &error(code));
            return Err(code);
        }
        if let Err(code) = self.transition(Input::Admin(op), Some(&s)) {
            let _ = send(&s, &error(code));
            if !matches!(code, "invalid_stage" | "review_required" | "scope_exceeded") {
                return Err(code);
            }
        }
        Ok(())
    }

    fn run(&mut self) -> Result<()> {
        for _ in 0..192 {
            if self.link.closed() {
                return Ok(());
            }
            let mut fds = vec![
                PollFd::new(&self.owner, PollFlags::IN),
                PollFd::new(&self.device, PollFlags::IN | PollFlags::RDHUP),
            ];
            let mut until = self.link.deadline();
            if let Some((worker, end)) = &self.worker {
                fds.push(PollFd::new(worker, PollFlags::IN));
                until = until.min(*end);
            }
            wait(&mut fds, until)?;
            let device = fds[1].revents();
            if device
                .intersects(PollFlags::HUP | PollFlags::RDHUP | PollFlags::ERR | PollFlags::NVAL)
            {
                return Err("disconnected");
            }
            if !fds[0].revents().is_empty() {
                self.control()?;
                continue;
            }
            let input = if !device.is_empty() {
                if self.worker.is_some() {
                    return Err("invalid_sequence");
                }
                Input::Device(receive::<Frame>(&self.device, after(2).min(until), LIMIT)?)
            } else {
                let (worker, _) = self.worker.take().ok_or(IO)?;
                let response: Value = receive(&worker, after(2).min(until), RESPONSE)
                    .map_err(|_| "worker_unavailable")?;
                let result = if response["ok"] == true {
                    Ok(response["data"].clone())
                } else if response["error"]["code"] == "stale_target" {
                    Err("stale_target")
                } else {
                    Err("worker_unavailable")
                };
                Input::Complete(result)
            };
            if let Err(code) = self.transition(input, None) {
                if self.link.closed() || !matches!(code, "scope_exceeded" | "invalid_limit") {
                    return Err(code);
                }
                send(&self.device, &error(code))?;
            }
        }
        Err("frame_budget_exceeded")
    }
}

fn serve(uid: u32, dir: PathBuf, origin: Origin) -> Result<()> {
    if acquire_config()?.1.agents.iter().any(|a| a.uid == uid) {
        return Err("agent_restricted");
    }
    let store = Store(ROOT.into());
    store.preflight(clock)?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|_| "runtime_busy")?;
    let _cleanup = Endpoints(dir.clone());
    let owner = listen(&dir.join("owner"))?;
    let device_path = dir.join("device");
    let listener = listen(&device_path)?;
    net::listen(&listener, 0).map_err(|_| IO)?;
    rustix::fs::chown(&device_path, Some(Uid::from_raw(uid)), None).map_err(|_| IO)?;
    fs::set_permissions(&dir, Permissions::from_mode(0o711)).map_err(|_| IO)?;
    let device = accept_device(&listener, &owner)?;
    peer(&device, uid)?;
    drop(listener);
    fs::remove_file(&device_path).map_err(|_| IO)?;
    let mut broker = Broker {
        link: Link::open(uid, origin)?,
        owner,
        device,
        worker: None,
        store,
    };
    if let Err(code) = broker.run() {
        if !broker.link.closed() {
            let _ = broker.transition(Input::End(code), None);
        }
        if code != "disconnected" {
            let _ = send(&broker.device, &error(code));
            return Err(code);
        }
    }
    Ok(())
}

// Complete early owner inspections without queuing a stale control operation
// until a device arrives. Keep one fixed accept deadline across all inspections.
fn accept_device(listener: &UnixListener, owner: &UnixListener) -> Result<UnixStream> {
    let until = after(30);
    for _ in 0..32 {
        let mut fds = [
            PollFd::new(listener, PollFlags::IN),
            PollFd::new(owner, PollFlags::IN),
        ];
        wait(&mut fds, until)?;
        if !fds[0].revents().is_empty() {
            return listener.accept().map(|(s, _)| s).map_err(|_| IO);
        }
        let (s, _) = owner.accept().map_err(|_| IO)?;
        peer(&s, 0)?;
        let reply = match receive::<Owner>(&s, after(2).min(until), LIMIT)? {
            Owner::List {} => success(json!([])),
            _ => error("invalid_stage"),
        };
        send(&s, &reply)?;
    }
    Err("frame_budget_exceeded")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_frames_are_bounded_and_cannot_batch_or_self_approve() {
        for (line, code) in [
            ("x".repeat(LIMIT) + "\n", "frame_too_large"),
            ("{}\n{}\n".into(), "invalid_sequence"),
            ("{\"op\":\"approve\"}\n".into(), "invalid_request"),
            (
                "{\"op\":\"status\",\"seq\":1,\"instance\":\"a\",\"role\":\"owner\"}\n".into(),
                "invalid_request",
            ),
        ] {
            let (mut tx, rx) = UnixStream::pair().unwrap();
            tx.write_all(line.as_bytes()).unwrap();
            assert_eq!(receive::<Frame>(&rx, after(1), LIMIT).err(), Some(code));
        }
        let (_tx, rx) = UnixStream::pair().unwrap();
        assert_eq!(
            receive::<Frame>(&rx, Instant::now(), LIMIT).err(),
            Some(TIMEOUT)
        );
        assert_eq!(
            peer(&rx, rustix::process::geteuid().as_raw() ^ 1),
            Err("access_denied")
        );
    }

    #[test]
    fn premature_input_and_half_close_are_detected_before_dispatch() {
        let (mut tx, rx) = UnixStream::pair().unwrap();
        assert_eq!(device_ready(&rx, true), Ok(()));
        tx.write_all(b"x").unwrap();
        assert_eq!(device_ready(&rx, true), Err("invalid_sequence"));
        assert_eq!(device_ready(&rx, false), Ok(()));
        tx.shutdown(std::net::Shutdown::Write).unwrap();
        assert_eq!(device_ready(&rx, false), Err("disconnected"));
    }

    #[test]
    fn owner_and_worker_grammars_are_not_command_transports() {
        for uid in ["0", "65534", "4294967295", "../1"] {
            assert!(parse(&["serve", uid], false).is_err());
        }
        assert!(parse(&["serve", "1001", "/tmp/socket"], false).is_err());
        assert!(
            parse(
                &["approve", "1001", "r", "d", "update.deploy", "100"],
                false
            )
            .is_err()
        );
        for v in [
            json!({"line":"status a","revision":1}),
            json!({"instance":"a","mapping":"x","query":{"read":"status","unit":"test.service"}}),
            json!({"instance":"a","mapping":"x","query":{"read":"logs","last":1},"uid":0}),
        ] {
            assert!(serde_json::from_value::<Work>(v).is_err());
        }
    }
}
