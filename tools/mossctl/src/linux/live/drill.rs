//! Single-use local device endpoint. Owner operations go straight to the
//! private task ledger, never through a device socket or the read-only broker.
use super::{
    Endpoints, IO, LIMIT, ROOT, Reply, Result, Store, acquire_config, after, clock, device_ready,
    error, listen, peer, receive, runtime, send, ssh_uid, success, wait,
};
use crate::auth::drill::{self, Challenge, Frame, Input};
use rustix::{
    event::{PollFd, PollFlags},
    net,
    process::Uid,
};
use serde_json::{Value, json};
use std::{
    fs::{self, Permissions},
    os::unix::{
        fs::{DirBuilderExt, PermissionsExt},
        net::UnixStream,
    },
};

const TASKS: &str = "/var/lib/moss-control-drill";

fn run(input: Input<'_>) -> Result<(Reply, Option<Box<Challenge>>)> {
    let (_lock, cfg) = acquire_config()?;
    drill::run(
        &Store(ROOT.into()),
        &Store(TASKS.into()),
        &cfg,
        input,
        clock,
    )
}

fn exchange(device: &UnixStream, uid: u32, events: &mut Vec<Value>) -> Result<Value> {
    let Frame::Propose(request) = receive(device, after(15), LIMIT)? else {
        return Err("invalid_stage");
    };
    device_ready(device, true)?;
    let end = after(15);
    let (reply, c) = run(Input::Propose(uid, request))?;
    events.extend(reply.events);
    send(device, &success(reply.data?))?;
    let Frame::Prove { signature } = receive(device, end, LIMIT)? else {
        return Err("invalid_stage");
    };
    device_ready(device, true)?;
    let (reply, _) = run(Input::Prove(c.ok_or("invalid_stage")?, signature))?;
    events.extend(reply.events);
    reply.data
}

fn serve(uid: u32, events: &mut Vec<Value>) -> Result<Value> {
    let dir = runtime(uid, "moss-drill")?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&dir)
        .map_err(|_| "runtime_busy")?;
    let _cleanup = Endpoints(dir.clone());
    let path = dir.join("device");
    let listener = listen(&path)?;
    net::listen(&listener, 0).map_err(|_| IO)?;
    rustix::fs::chown(&path, Some(Uid::from_raw(uid)), None).map_err(|_| IO)?;
    fs::set_permissions(&dir, Permissions::from_mode(0o711)).map_err(|_| IO)?;
    wait(&mut [PollFd::new(&listener, PollFlags::IN)], after(30))?;
    let (device, _) = listener.accept().map_err(|_| IO)?;
    drop(listener);
    fs::remove_file(&path).map_err(|_| IO)?;
    peer(&device, uid)?;
    match exchange(&device, uid, events) {
        Ok(receipt) => {
            // The commit precedes delivery. A lost receipt is recovered with
            // a fresh challenge and the original idempotency key.
            let delivered = send(&device, &success(receipt.clone())).is_ok();
            Ok(json!({"stage":"closed","receipt":receipt,"delivered":delivered}))
        }
        Err(code) => {
            let _ = send(&device, &error(code));
            Err(code)
        }
    }
}

pub(in crate::linux) fn command(args: &[&str]) -> Result<Reply> {
    let ["serve", raw] = args else {
        return run(Input::Owner(args)).map(|(reply, _)| reply);
    };
    let uid = raw.parse::<u32>().map_err(|_| "invalid_uid")?;
    if !ssh_uid(uid) || uid.to_string() != *raw {
        return Err("invalid_uid");
    }
    let (mut reply, _) = run(Input::Open(uid))?;
    if reply.data.is_ok() {
        reply.data = serve(uid, &mut reply.events);
        if let Err(code) = reply.data {
            reply.events.push(json!({"event":"moss.auth.drill.closed","time":clock().unwrap_or(0),
                "actor":format!("uid-{uid}"),"source":"local.device","target":"drill","result":"denied","reason":code}));
        }
    }
    Ok(reply)
}
