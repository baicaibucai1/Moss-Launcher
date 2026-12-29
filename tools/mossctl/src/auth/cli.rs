use super::{
    Audit, Result, State,
    access::{Grant, Permission, Scope},
    pairing::{Delivery, Invite, Proof, Stage},
    store::Store,
};
use serde_json::{Value, json};
use std::collections::BTreeSet;

pub(crate) struct Reply {
    pub data: Result<Value>,
    pub events: Vec<Value>,
    pub delivery: Option<Delivery>,
}

impl Reply {
    pub fn error(code: &'static str, uid: u32, now: u64) -> Self {
        let mut event = Audit::new("denied", now, "auth", code);
        event.actor = format!("uid-{uid}");
        Self {
            data: Err(code),
            events: vec![json!(event)],
            delivery: None,
        }
    }

    pub fn render(&self) -> Value {
        match &self.data {
            Ok(data) => json!({"ok":true,"data":data}),
            Err(code) => json!({"ok":false,"error":{"code":code}}),
        }
    }
}

fn permissions(csv: &str) -> Result<BTreeSet<Permission>> {
    csv.split(',').map(Permission::parse).collect()
}

fn grant(args: &[&str], instances: &[String], now: u64) -> Result<Grant> {
    let [scope, allow, until, deny @ ..] = args else {
        return Err("invalid_arguments");
    };
    let scope = match *scope {
        "@service" => Scope::Service,
        ids => {
            let ids: BTreeSet<_> = ids.split(',').map(str::to_owned).collect();
            if !ids.iter().all(|i| instances.contains(i)) {
                return Err("unknown_instance");
            }
            Scope::Instances(ids)
        }
    };
    let grant = Grant {
        scope,
        allow: permissions(allow)?,
        deny: match deny {
            [] => BTreeSet::new(),
            [s] => permissions(s)?,
            _ => return Err("invalid_arguments"),
        },
        starts_at: now,
        expires_at: until.parse().map_err(|_| "invalid_grant")?,
    };
    if !grant.valid() {
        return Err("invalid_grant");
    }
    Ok(grant)
}

struct Command<'a> {
    now: u64,
    instances: &'a [String],
    events: Vec<Audit>,
    delivery: Option<Delivery>,
    event: &'static str,
    target: String,
}

impl Command<'_> {
    fn execute(&mut self, state: &mut State, args: &[&str], input: &[u8]) -> Result<Value> {
        let now = self.now;
        let instances = self.instances;
        match args {
            ["init"] | ["status"] => {
                self.event = if args == ["init"] {
                    "initialized"
                } else {
                    "status"
                };
                Ok(
                    json!({"schema":state.schema,"serviceId":state.service_id,"owner":state.owner,"now":now,
                    "principals":state.principals.len(),"devices":state.devices.len(),"sessions":state.sessions.len(),
                    "pending":state.invites.iter().filter(|i| i.stage == Stage::Pending).count(),
                    "localReadOnly":{"supported":cfg!(target_os="linux"),"enabledByDefault":false,
                    "scope":"oneConnection","requiresOwnerApproval":true,"maxSeconds":super::live::MAX_TTL,
                    "inspect":"auth live list UID"},
                    "sshReadOnly":{"supported":cfg!(target_os="linux"),"enabledByDefault":false,
                    "experimental":true,"requiresOwnerApproval":true,"scope":"oneConnection",
                    "maxSeconds":super::live::MAX_TTL,"inspect":"auth ssh-read list UID"},
                    "remoteLogin":false,"credentialIssuance":false}),
                )
            }
            ["principals", "list"] => {
                self.event = "principal.list";
                Ok(json!(state.principals))
            }
            [
                "principals",
                action @ ("create" | "reauthorize"),
                name,
                parts @ ..,
            ] => {
                let create = *action == "create";
                self.event = if create {
                    "principal.created"
                } else {
                    "principal.reauthorized"
                };
                let g = grant(parts, instances, now)?;
                let data = state.change_principal(name, create, Some(g), now, &mut self.events)?;
                self.target = state.principal(name)?.principal_id.clone();
                Ok(data)
            }
            ["principals", "disable", name] => {
                self.event = "principal.disabled";
                self.target = state.principal(name)?.principal_id.clone();
                state.change_principal(name, false, None, now, &mut self.events)
            }
            ["invite", "create", name, ttl, parts @ ..] => {
                self.event = "invite.created";
                self.target = state.principal(name)?.principal_id.clone();
                let (data, secret) = state.create(
                    name,
                    ttl.parse().map_err(|_| "invalid_ttl")?,
                    grant(parts, instances, now)?,
                    now,
                )?;
                self.target = data["inviteId"].as_str().ok_or("state_invalid")?.into();
                self.delivery = Some(secret);
                Ok(data)
            }
            ["invite", "list"] | ["requests", "list"] => {
                let pending = args[0] == "requests";
                self.event = if pending {
                    "request.list"
                } else {
                    "invite.list"
                };
                Ok(Value::Array(
                    state
                        .invites
                        .iter()
                        .filter(|i| !pending || i.stage == Stage::Pending)
                        .map(Invite::view)
                        .collect(),
                ))
            }
            ["invite", "revoke", id] | ["requests", "reject", id] => {
                let reject = args[0] == "requests";
                self.event = if reject {
                    "request.rejected"
                } else {
                    "invite.revoked"
                };
                self.target = state.invite(id)?.invite_id.clone();
                state.cancel(id, reject)
            }
            ["redeem"] => {
                self.event = "invite.redeemed";
                if input.len() > 4096 {
                    return Err("invalid_request");
                }
                let proof: Proof = serde_json::from_slice(input).map_err(|_| "invalid_request")?;
                let i = state.invite(&proof.invite_id)?;
                let open = i.open();
                self.target = i.invite_id.clone();
                let result = state.redeem(&proof, now);
                if open && state.invite(&self.target)?.stage == Stage::Revoked {
                    self.events
                        .push(Audit::new("invite.revoked", now, &self.target, "ok"));
                }
                result
            }
            ["requests", "show", id] => {
                self.event = "request.show";
                let i = state.invite(id)?;
                self.target = i.invite_id.clone();
                Ok(i.view())
            }
            ["requests", "approve", id, fp, parts @ ..] => {
                self.event = "request.approved";
                self.target = state.invite(id)?.invite_id.clone();
                state.approve(id, fp, grant(parts, instances, now)?, now)
            }
            ["devices", "list"] => {
                self.event = "device.list";
                state
                    .devices
                    .iter()
                    .map(|d| state.device_view(&d.device_id, now))
                    .collect::<Result<Vec<_>>>()
                    .map(Value::Array)
            }
            ["devices", action @ ("show" | "revoke"), id] => {
                self.event = if *action == "show" {
                    "device.show"
                } else {
                    "device.revoked"
                };
                self.target = state.device(id)?.device_id.clone();
                if *action == "show" {
                    state.device_view(id, now)
                } else {
                    state.revoke_device(id, now, &mut self.events)
                }
            }
            ["sessions", "list"] => {
                self.event = "session.list";
                Ok(Value::Array(state.sessions.iter().map(|s| json!({"session":s,"status":state.session_grants(s,now).err().unwrap_or("active")})).collect()))
            }
            ["sessions", "revoke", id] => {
                self.event = "session.revoked";
                let s = state
                    .sessions
                    .iter_mut()
                    .find(|s| s.session_id == *id)
                    .ok_or("session_not_found")?;
                self.target = s.session_id.clone();
                if s.revoked_at.is_some() {
                    return Err("session_expired");
                }
                s.revoked_at = Some(now);
                Ok(json!(s))
            }
            ["sessions", "check", id, permission, target] => {
                self.event = "authorization";
                let session = state
                    .sessions
                    .iter()
                    .find(|s| s.session_id == *id)
                    .ok_or("session_not_found")?;
                self.target = session.session_id.clone();
                let instance = match *target {
                    "@service" => None,
                    i if instances.iter().any(|s| s == i) => Some(i),
                    _ => return Err("unknown_instance"),
                };
                let permission = Permission::parse(permission)?;
                state.assess(id, permission, instance, now)?;
                Ok(
                    json!({"sessionId":id,"permission":permission,"target":target,"assessmentOnly":true}),
                )
            }
            _ => Err("invalid_arguments"),
        }
    }
}

// No caller-supplied identity, paths, timestamps or decisions in the CLI grammar.
// Read the clock *after* waiting for the exclusive lock. Persist denials too: failed
// proof attempts and expiry transitions must survive a process restart.
pub(crate) fn run(
    store: &Store,
    args: &[&str],
    input: &[u8],
    instances: &[String],
    clock: impl Fn() -> Result<u64>,
) -> Reply {
    let mut now = 0;
    let result = (|| -> Result<Reply> {
        let txn = store.lock(args == ["init"])?;
        let mut state = txn.read(clock()?)?;
        now = clock()?;
        let mut cmd = Command {
            now,
            instances,
            events: vec![],
            delivery: None,
            event: "denied",
            target: state.service_id.clone(),
        };
        state.advance(now, &mut cmd.events)?;
        let data = cmd.execute(&mut state, args, input);
        let reason = data.as_ref().err().copied().unwrap_or("ok");
        cmd.events
            .push(Audit::new(cmd.event, now, &cmd.target, reason));
        for entry in &cmd.events {
            state.remember(entry.clone());
        }
        let growing = data.is_ok()
            && matches!(
                args,
                ["principals", "create" | "reauthorize", ..]
                    | ["invite", "create", ..]
                    | ["redeem"]
                    | ["requests", "approve", ..]
            );
        txn.commit(state, growing)?;
        Ok(Reply {
            data,
            delivery: cmd.delivery,
            events: cmd.events.iter().map(|e| json!(e)).collect(),
        })
    })();
    result.unwrap_or_else(|code| {
        Reply::error(code, 0, if now == 0 { clock().unwrap_or(0) } else { now })
    })
}
