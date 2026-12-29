use crate::observe::linux::{logs, status};
use crate::policy::{Action, Command, Config};
use anyhow::{Context, Result, ensure};
use rustix::net::sockopt::socket_peercred;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::{
    fd::AsFd,
    unix::{
        fs::{MetadataExt, OpenOptionsExt},
        net::UnixStream,
    },
};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const SOCKET: &str = "/run/moss-control.sock";
const CONFIG: &str = "/etc/moss-control/config.json";
const MAX_REQUEST: usize = 2048;

mod admin;
mod identity;
mod live;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    line: String,
    selected: Option<String>,
    revision: Option<u64>,
}

fn config_file() -> Result<Config> {
    let mut buf = Vec::new();
    let f = OpenOptions::new()
        .read(true)
        .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
        .open(CONFIG)?;
    let meta = f.metadata()?;
    ensure!(meta.uid() == 0 && meta.mode() & 0o022 == 0 && meta.is_file());
    f.take(65537).read_to_end(&mut buf)?;
    let config = Config::parse(&buf)?;
    ensure!(
        config.agents.iter().all(|a| a.revision != 0),
        "reapply policy using configure"
    );
    Ok(config)
}

fn now() -> Result<u64> {
    Ok(SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs())
}

fn frame(r: impl BufRead, max: usize) -> Result<Option<String>> {
    let mut buf = Vec::new();
    let count = r.take((max + 1) as u64).read_until(b'\n', &mut buf)?;
    if count == 0 {
        return Ok(None);
    }
    ensure!(count <= max, "frame too large");
    if buf.last() == Some(&b'\n') {
        buf.pop();
    }
    Ok(Some(String::from_utf8(buf).context("invalid encoding")?))
}

// Exactly one bounded request per socket. The kernel (not the JSON) supplies the UID.
fn serve() -> Result<bool> {
    let input = io::stdin();
    let uid = socket_peercred(input.as_fd())?.uid.as_raw();
    let mut audit = json!({"uid":uid,"event":"moss.request"});
    let result = (|| -> Result<Value, &'static str> {
        // Read the bounded frame before resolving permissions: an idle connection
        // must not keep the credentials it had when the socket was opened.
        let line = frame(input.lock(), MAX_REQUEST)
            .ok()
            .flatten()
            .ok_or("invalid_request")?;
        let config = config_file().map_err(|_| "configuration_unavailable")?;
        // Separate root transport for already-authorized device observations. Never
        // resolve a device frame through the P1 root command/implicit-target parser.
        if uid == 0
            && let Ok(work) = serde_json::from_str::<crate::auth::live::Work>(&line)
        {
            return live::observe(work, &config, &mut audit);
        }
        let session = config
            .authenticate(uid, now().map_err(|_| "clock_unavailable")?)
            .ok_or("access_denied")?;
        audit["actor"] = json!(session.actor());
        let req: Request = serde_json::from_str(&line).map_err(|_| "invalid_request")?;
        if req.revision.is_some() && req.revision != session.revision() {
            return Err("session_expired");
        }
        let cmd = Command::parse(&req.line).ok_or("command_not_allowed")?;
        audit["action"] = json!(cmd.name());
        let action = session.authorize(cmd, req.selected.as_deref())?;
        let item = match action {
            Action::Reply(data) => return Ok(data),
            Action::Status(i) | Action::Select(i) | Action::Logs(i, _) => i,
        };
        audit["instance"] = json!(item.id);
        if matches!(action, Action::Status(_) | Action::Logs(..)) {
            eprintln!("{}", json!({"begin":audit}));
        }
        let data = match action {
            Action::Select(i) => json!({"selected":i.id}),
            Action::Status(i) => status(i),
            Action::Logs(i, n) => logs(i, n).map_err(|_| "log_unavailable")?,
            Action::Reply(_) => unreachable!(),
        };
        // A slow query may have outlived a revocation or a change in scope.
        if uid != 0 {
            let fresh = config_file().map_err(|_| "configuration_unavailable")?;
            let current = fresh
                .authenticate(uid, now().map_err(|_| "clock_unavailable")?)
                .ok_or("access_denied")?;
            if current.actor() != session.actor() || current.revision() != session.revision() {
                return Err("access_denied");
            }
            let same_target = match current.authorize(cmd, req.selected.as_deref())? {
                Action::Status(target) | Action::Logs(target, _) | Action::Select(target) => {
                    target == item
                }
                Action::Reply(_) => false,
            };
            if !same_target {
                return Err("access_denied");
            }
        }
        Ok(data)
    })();
    let reply = match result {
        Ok(data) => {
            audit["result"] = json!("ok");
            json!({"ok":true,"data":data})
        }
        Err(code) => {
            audit["result"] = json!(code);
            let closed =
                code == "session_expired" || (code == "access_denied" && audit["actor"].is_null());
            json!({"ok":false,"error":{"code":code,"sessionClosed":closed}})
        }
    };
    eprintln!("{audit}");
    writeln!(io::stdout().lock(), "{reply}")?;
    Ok(true)
}

fn request(line: &str, selected: Option<&str>, revision: Option<u64>) -> Result<Value> {
    let mut s = UnixStream::connect(SOCKET).context("Moss Service socket unavailable")?;
    let timeout = Some(Duration::from_secs(18));
    s.set_write_timeout(timeout)?;
    s.set_read_timeout(timeout)?;
    let packet = serde_json::to_string(&Request {
        line: line.into(),
        selected: selected.map(str::to_owned),
        revision,
    })?;
    ensure!(packet.len() < MAX_REQUEST, "request too large");
    writeln!(s, "{packet}")?;
    let reply = frame(BufReader::new(s), 65536)?.context("management worker disconnected")?;
    Ok(serde_json::from_str(&reply)?)
}

fn print_reply(v: &Value, machine: bool) {
    if machine {
        println!("{v}")
    } else if let Some(cmds) = v["data"]["commands"].as_array() {
        for cmd in cmds {
            println!(
                "  {:<5} {}",
                cmd["risk"].as_str().unwrap_or_default(),
                cmd["usage"].as_str().unwrap_or_default()
            );
        }
        println!("  exit");
    } else if v["ok"] == true {
        println!("{:#}", v["data"])
    } else {
        println!(
            "error: {}",
            v["error"]["code"].as_str().unwrap_or("unknown")
        )
    }
}

fn send(
    line: &str,
    selected: &mut Option<String>,
    machine: bool,
    revision: Option<u64>,
) -> Result<Value> {
    let (line, machine) = match line.strip_suffix(" --json") {
        Some(s) => (s, true),
        None => (line, machine),
    };
    let reply = request(line, selected.as_deref(), revision)?;
    if let Some(id) = reply["data"]["selected"].as_str() {
        *selected = Some(id.to_owned())
    }
    print_reply(&reply, machine);
    Ok(reply)
}

fn single(line: &str, machine: bool) -> Result<bool> {
    Ok(send(line, &mut None, machine, None)?["ok"] == true)
}

fn console(machine: bool) -> Result<bool> {
    let mut selected = None;
    let mut input = io::stdin().lock();
    let greeting = request("permissions", None, None)?;
    if greeting["ok"] != true {
        print_reply(&greeting, machine);
        return Ok(false);
    }
    let revision = greeting["data"]["revision"].as_u64();
    if !machine {
        println!("Moss Service | read-only console");
        print_reply(&greeting, false);
        if send("help", &mut selected, false, revision)?["ok"] != true {
            return Ok(false);
        }
    }
    loop {
        if !machine {
            print!(
                "moss{}> ",
                selected
                    .as_ref()
                    .map(|x| format!(":{x}"))
                    .unwrap_or_default()
            );
            io::stdout().flush()?;
        }
        let Some(line) = frame(&mut input, 1024)? else {
            break;
        };
        if line == "exit" {
            break;
        }
        if line.is_empty() {
            continue;
        }
        let reply = send(&line, &mut selected, machine, revision)?;
        io::stdout().flush()?;
        if reply["error"]["sessionClosed"] == true {
            return Ok(false);
        }
    }
    Ok(true)
}

pub fn run(args: &[String]) -> Result<bool> {
    if args.first().is_some_and(|a| a == "device-ssh") {
        // Never fall through to the P1 command parser, even with extra arguments.
        return Ok(live::device_ssh(args.len() == 1));
    }
    if args == ["worker"] {
        return serve();
    }
    if args == ["agent"] {
        // The original SSH command is data, never evaluated by a shell or the admin parser.
        return match std::env::var("SSH_ORIGINAL_COMMAND") {
            Ok(s) if s == "console" => console(false),
            Ok(s) if s == "jsonl" => console(true),
            Ok(s) if !s.is_empty() => single(&s, true),
            Err(std::env::VarError::NotUnicode(_)) => anyhow::bail!("invalid command encoding"),
            _ => console(false),
        };
    }
    if let [name, rest @ ..] = args
        && name == "auth"
    {
        return identity::run(rest);
    }
    if let [mode] = args
        && matches!(mode.as_str(), "init" | "configure" | "check")
    {
        return admin::configure(mode);
    }
    if let [name, rest @ ..] = args
        && name == "agents"
    {
        return admin::agents(rest);
    }
    if args == ["console"] || args == ["jsonl"] {
        return console(args == ["jsonl"]);
    }
    single(&args.join(" "), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cannot_assert_identity_or_bypass_command_routing_in_json() {
        for value in [
            json!({"line":"status survival","uid":0}),
            json!({"line":"status survival","role":"owner"}),
            json!({"line":"update","confirmed":true}),
            json!({"line":"logs","path":"/tmp/log"}),
        ] {
            assert!(serde_json::from_value::<Request>(value).is_err());
        }
    }

    #[test]
    fn frames_have_a_hard_limit_and_do_not_merge_commands() {
        let mut input = &b"one\ntwo\n"[..];
        assert_eq!(frame(&mut input, 4).unwrap().as_deref(), Some("one"));
        assert!(frame(&mut input, 3).is_err());
        assert!(frame(&b"\xff\n"[..], 8).is_err());
    }
}
