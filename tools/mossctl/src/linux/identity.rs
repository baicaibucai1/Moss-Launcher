//! Local owner adapter. No path, UID or issuer can be supplied over the worker socket.
use super::{admin, config_file, now};
use crate::auth::{self, Reply, Store};
use rustix::process::{DumpableBehavior, geteuid, getuid, set_dumpable_behavior};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use zeroize::Zeroizing;

pub(super) const ROOT: &str = "/var/lib/moss-control-auth";
type Result<T> = std::result::Result<T, &'static str>;

fn clock() -> Result<u64> {
    now().map_err(|_| "clock_unavailable")
}

fn pipe() -> Result<File> {
    // Reopen a pipe only. Never truncate a caller-selected path or print to a terminal.
    let path = "/proc/self/fd/3";
    let err = "private_pipe_required";
    if !fs::read_link(path).is_ok_and(|s| s.as_os_str().as_encoded_bytes().starts_with(b"pipe:[")) {
        return Err(err);
    }
    let meta = fs::metadata(path).map_err(|_| err)?;
    if !meta.file_type().is_fifo() || meta.uid() != 0 || meta.mode() & 0o077 != 0 {
        return Err(err);
    }
    for fd in [0, 1, 2] {
        if fs::metadata(format!("/proc/self/fd/{fd}"))
            .is_ok_and(|m| (m.dev(), m.ino()) == (meta.dev(), meta.ino()))
        {
            return Err(err);
        }
    }
    OpenOptions::new()
        .write(true)
        .custom_flags(rustix::fs::OFlags::NONBLOCK.bits() as i32)
        .open(path)
        .map_err(|_| err)
}

fn private_input() -> Result<Zeroizing<Vec<u8>>> {
    let path = "/proc/self/fd/0";
    let err = "private_input_required";
    let m = fs::metadata(path).map_err(|_| err)?;
    let anonymous = m.file_type().is_fifo()
        && fs::read_link(path)
            .is_ok_and(|p| p.as_os_str().as_encoded_bytes().starts_with(b"pipe:["));
    if m.uid() != 0 || m.mode() & 0o077 != 0 || !(anonymous || (m.is_file() && m.nlink() == 1)) {
        return Err(err);
    }
    let mut input = Zeroizing::new(Vec::new());
    io::stdin()
        .take(4097)
        .read_to_end(&mut input)
        .map_err(|_| "invalid_request")?;
    Ok(input)
}

fn execute(args: &[&str]) -> Result<Reply> {
    if !getuid().is_root() || !geteuid().is_root() {
        return Err("access_denied");
    }
    if args == ["redeem"] || args.starts_with(&["invite", "create"]) {
        set_dumpable_behavior(DumpableBehavior::NotDumpable)
            .map_err(|_| "private_io_unavailable")?;
    }
    for path in ["/var", "/var/lib"] {
        let m = fs::symlink_metadata(path).map_err(|_| "state_unavailable")?;
        if !m.is_dir() || m.uid() != 0 || m.mode() & 0o022 != 0 {
            return Err("unsafe_state");
        }
    }
    if let [mode @ ("live" | "ssh-read" | "drill"), rest @ ..] = args {
        set_dumpable_behavior(DumpableBehavior::NotDumpable)
            .map_err(|_| "private_io_unavailable")?;
        if *mode == "drill" {
            return super::live::drill::command(rest);
        }
        return super::live::command(rest, *mode == "ssh-read");
    }
    let input = if args == ["redeem"] {
        private_input()?
    } else {
        Zeroizing::default()
    };
    let channel = if args.starts_with(&["invite", "create"]) {
        Some(pipe()?)
    } else {
        None
    };
    // Block a concurrent P1 configure while resolving instance IDs. Revocations, recovery
    // and inspection must remain available even if config.json is unavailable.
    let needs_config = matches!(
        args,
        ["principals", "create" | "reauthorize", ..]
            | ["invite", "create", ..]
            | ["requests", "approve", ..]
            | ["sessions", "check", ..]
    );
    let _config_lock = needs_config
        .then(admin::lock_dir)
        .transpose()
        .map_err(|_| "configuration_unavailable")?;
    let instances = if needs_config {
        config_file()
            .map_err(|_| "configuration_unavailable")?
            .instances
            .into_iter()
            .map(|i| i.id)
            .collect::<Vec<_>>()
    } else {
        vec![]
    };
    let mut reply = auth::run(&Store(ROOT.into()), args, &input, &instances, clock);
    if let Some(secret) = reply.delivery.take() {
        let delivered = channel.is_some_and(|mut f| f.write_all(secret.0.as_bytes()).is_ok());
        if !delivered {
            // No re-display. Attempt immediate revocation in a separate transaction.
            let id = reply
                .data
                .as_ref()
                .ok()
                .and_then(|d| d["inviteId"].as_str())
                .ok_or("state_invalid")?;
            let revoked = auth::run(
                &Store(ROOT.into()),
                &["invite", "revoke", id],
                &[],
                &[],
                clock,
            );
            let code = if revoked.data.is_ok() {
                "delivery_failed_revoked"
            } else {
                "delivery_uncertain"
            };
            reply.events.extend(revoked.events);
            reply.events.push(
                serde_json::json!({"event":"moss.auth.invite.delivery","time":clock().unwrap_or(0),
                "source":"local.uid","actor":"owner","target":id,"result":"failed","reason":code}),
            );
            reply.data = Err(code);
        }
    }
    Ok(reply)
}

pub(super) fn run(args: &[String]) -> anyhow::Result<bool> {
    let mut args: Vec<_> = args.iter().map(String::as_str).collect();
    let machine = args.last() == Some(&"--json");
    if machine {
        args.pop();
    }
    let reply = execute(&args)
        .unwrap_or_else(|code| Reply::error(code, getuid().as_raw(), clock().unwrap_or(0)));
    let mut response = reply.render();
    if matches!(
        reply.data,
        Err("delivery_failed_revoked" | "delivery_uncertain")
    ) {
        response["error"]["inviteId"] = reply
            .events
            .last()
            .map(|e| e["target"].clone())
            .unwrap_or_default();
    }
    for event in &reply.events {
        if !admin::journal(event) {
            response["journalWarning"] = "audit_delivery_failed".into();
        }
    }
    let mut out = io::stdout().lock();
    if machine {
        writeln!(out, "{response}")?;
    } else {
        writeln!(out, "{response:#}")?;
    }
    Ok(reply.data.is_ok())
}
