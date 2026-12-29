//! MS-P2A local identity store. This module has no listener or remote credential issuer.
pub(crate) mod access;
mod cli;
pub(crate) mod drill;
pub(crate) mod live;
mod pairing;
mod store;
#[cfg(test)]
mod tests;

use crate::policy::id_ok;
use access::{Device, Grant, Principal, Session};
use pairing::{Invite, Stage};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{HashSet, VecDeque};

#[cfg(target_os = "linux")]
pub(crate) use cli::{Reply, run};
#[cfg(target_os = "linux")]
pub(crate) use store::Store;

type Result<T> = std::result::Result<T, &'static str>;
const SCHEMA: u32 = 1;
const HISTORY: usize = 256;

fn id(prefix: &str) -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| "random_unavailable")?;
    Ok(format!("{prefix}-{}", hex::encode(bytes)))
}

fn is_id(value: &str, prefix: &str) -> bool {
    value
        .strip_prefix(prefix)
        .and_then(|s| s.strip_prefix('-'))
        .is_some_and(|s| lower_hex(s, 32))
}

fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c))
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct State {
    schema: u32,
    service_id: String,
    owner: String,
    last_seen: u64,
    principals: Vec<Principal>,
    invites: Vec<Invite>,
    devices: Vec<Device>,
    sessions: Vec<Session>,
    audit: VecDeque<Audit>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Audit {
    event: String,
    time: u64,
    source: String,
    actor: String,
    target: String,
    result: String,
    reason: String,
}

impl Audit {
    fn new(event: &str, now: u64, target: &str, reason: &str) -> Self {
        Self {
            event: format!("moss.auth.{event}"),
            time: now,
            source: "local.uid".into(),
            actor: "owner".into(),
            target: target.into(),
            result: if reason == "ok" { "ok" } else { "denied" }.into(),
            reason: reason.into(),
        }
    }
}

impl State {
    fn remember(&mut self, entry: Audit) {
        if self.audit.len() == HISTORY {
            self.audit.pop_front();
        }
        self.audit.push_back(entry);
    }

    fn new(now: u64) -> Result<Self> {
        Ok(Self {
            schema: SCHEMA,
            service_id: id("svc")?,
            owner: "owner".into(),
            last_seen: now,
            principals: vec![],
            invites: vec![],
            devices: vec![],
            sessions: vec![],
            audit: VecDeque::new(),
        })
    }

    fn validate(&self) -> Result<()> {
        if self.schema != SCHEMA {
            return Err("schema_unsupported");
        }
        let mut principals = HashSet::new();
        let mut invites = HashSet::new();
        let mut applications = HashSet::new();
        let mut fingerprints = HashSet::new();
        let mut devices = HashSet::new();
        let mut sessions = HashSet::new();
        if !is_id(&self.service_id, "svc")
            || self.owner != "owner"
            || self.audit.len() > HISTORY
            || !self.principals.iter().all(|p| {
                id_ok(&p.principal_id)
                    && p.principal_id != "owner"
                    && principals.insert(&p.principal_id)
                    && p.grant.valid()
                    && p.revision > 0
            })
            || !self.invites.iter().all(|i| {
                invites.insert(&i.invite_id)
                    && i.valid(self)
                    && i.applicant.as_ref().is_none_or(|a| {
                        applications.insert(&a.device_id)
                            && (!matches!(i.stage, Stage::Pending | Stage::Approved)
                                || fingerprints.insert(&a.fingerprint))
                    })
            })
            || self
                .invites
                .iter()
                .filter(|i| i.stage == Stage::Approved)
                .count()
                != self.devices.len()
            || !self
                .devices
                .iter()
                .all(|d| devices.insert(&d.device_id) && d.revision > 0 && self.approved_device(d))
            || !self.sessions.iter().all(|s| {
                sessions.insert(&s.session_id)
                    && is_id(&s.session_id, "ses")
                    && s.service_id == self.service_id
                    && s.starts_at < s.expires_at
                    && self
                        .principal(&s.principal_id)
                        .is_ok_and(|p| (1..=p.revision).contains(&s.principal_revision))
                    && self.device(&s.device_id).is_ok_and(|d| {
                        d.principal_id == s.principal_id
                            && (1..=d.revision).contains(&s.device_revision)
                    })
            })
        {
            return Err("state_invalid");
        }
        Ok(())
    }

    fn advance(&mut self, now: u64, events: &mut Vec<Audit>) -> Result<()> {
        if now < self.last_seen {
            return Err("clock_rollback");
        }
        self.last_seen = now;
        for i in &mut self.invites {
            if i.open() && now >= i.expires_at {
                i.close(Stage::Expired);
                events.push(Audit::new("invite.expired", now, &i.invite_id, "ok"));
            }
        }
        for s in &mut self.sessions {
            if s.revoked_at.is_none() && now >= s.expires_at {
                s.revoked_at = Some(now);
                events.push(Audit::new("session.expired", now, &s.session_id, "ok"));
            }
        }
        Ok(())
    }

    fn change_principal(
        &mut self,
        name: &str,
        create: bool,
        grant: Option<Grant>,
        now: u64,
        events: &mut Vec<Audit>,
    ) -> Result<Value> {
        if !id_ok(name) || name == "owner" {
            return Err("invalid_principal");
        }
        if create {
            if self.principal(name).is_ok() {
                return Err("principal_exists");
            }
            self.principals.push(Principal {
                principal_id: name.into(),
                revision: 1,
                disabled_at: None,
                grant: grant.ok_or("invalid_grant")?,
            });
        } else {
            let p = self
                .principals
                .iter_mut()
                .find(|p| p.principal_id == name)
                .ok_or("principal_not_found")?;
            p.revision = p.revision.checked_add(1).ok_or("revision_exhausted")?;
            if let Some(grant) = grant {
                p.grant = grant;
                p.disabled_at = None;
            } else {
                p.disabled_at = Some(now);
            }
            for i in &mut self.invites {
                if i.principal_id == name && i.open() {
                    i.close(Stage::Revoked);
                    events.push(Audit::new("invite.revoked", now, &i.invite_id, "ok"));
                }
            }
            self.invalidate(now, |s| s.principal_id == name, events);
        }
        Ok(json!(self.principal(name)?))
    }

    fn invalidate(
        &mut self,
        now: u64,
        matches: impl Fn(&Session) -> bool,
        events: &mut Vec<Audit>,
    ) {
        for s in &mut self.sessions {
            if s.revoked_at.is_none() && matches(s) {
                s.revoked_at = Some(now);
                events.push(Audit::new("session.invalidated", now, &s.session_id, "ok"));
            }
        }
    }

    fn revoke_device(&mut self, id: &str, now: u64, events: &mut Vec<Audit>) -> Result<Value> {
        let d = self
            .devices
            .iter_mut()
            .find(|d| d.device_id == id)
            .ok_or("device_not_found")?;
        if d.revoked_at.is_some() {
            return Err("device_revoked");
        }
        d.revision = d.revision.checked_add(1).ok_or("revision_exhausted")?;
        d.revoked_at = Some(now);
        self.invalidate(now, |s| s.device_id == id, events);
        self.device_view(id, now)
    }

    fn device_view(&self, id: &str, now: u64) -> Result<Value> {
        let d = self.device(id)?;
        let p = self.principal(&d.principal_id)?;
        let mut effective = d.grant.clone();
        effective.allow.retain(|a| p.grant.allow.contains(a));
        effective.deny.extend(&p.grant.deny);
        effective.allow.retain(|a| !effective.deny.contains(a));
        effective.starts_at = effective.starts_at.max(p.grant.starts_at);
        effective.expires_at = effective.expires_at.min(p.grant.expires_at);
        if let access::Scope::Instances(ids) = &p.grant.scope {
            match &mut effective.scope {
                access::Scope::Service => effective.scope = p.grant.scope.clone(),
                access::Scope::Instances(scope) => scope.retain(|id| ids.contains(id)),
            }
        }
        let active = d.revoked_at.is_none()
            && p.disabled_at.is_none()
            && effective.valid()
            && effective.active(now);
        let mut view = json!(d);
        view["effectiveGrant"] = json!(active.then_some(effective));
        view["principalRevision"] = json!(p.revision);
        Ok(view)
    }
}
