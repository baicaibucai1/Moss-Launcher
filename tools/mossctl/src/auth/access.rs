//! Pure authorization checks. All identities and revisions come from trusted state.
use super::{Result, Stage, State};
use crate::policy::{Agent, id_ok};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
pub(crate) enum Permission {
    #[serde(rename = "monitor.read")]
    Monitor,
    #[serde(rename = "logs.read")]
    Logs,
    #[serde(rename = "diagnose.run")]
    Diagnose,
    #[serde(rename = "update.submit")]
    Submit,
    #[serde(rename = "update.request")]
    Request,
    #[serde(rename = "update.deploy")]
    Deploy,
    #[serde(rename = "release.publish")]
    Publish,
    #[serde(rename = "approval.decide")]
    Decide,
    #[serde(rename = "device.manage")]
    Devices,
    #[serde(rename = "identity.manage")]
    Identities,
    #[serde(rename = "audit.read")]
    Audit,
    #[serde(rename = "network.manage")]
    Network,
}

impl Permission {
    pub(super) fn parse(s: &str) -> Result<Self> {
        serde_json::from_value(s.into()).map_err(|_| "invalid_permission")
    }

    fn service_only(self) -> bool {
        matches!(
            self,
            Self::Devices | Self::Identities | Self::Audit | Self::Network
        )
    }
}

// The issuing adapter fixes the entry on the server. A device proof alone never
// creates a session. A read-only entry cannot inherit an administrator's write grants.
#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(super) enum Entry {
    ReadOnly,
    // Live only. No new entry can be restored from the offline session table.
    #[serde(skip_deserializing)]
    SshReadOnly,
    #[serde(skip_deserializing)]
    LocalDrill,
    Management,
}

impl Entry {
    fn permits(self, permission: Permission) -> bool {
        match self {
            Self::ReadOnly | Self::SshReadOnly => {
                matches!(permission, Permission::Monitor | Permission::Logs)
            }
            Self::LocalDrill => permission == Permission::Request,
            Self::Management => true,
        }
    }
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum Scope {
    Service,
    Instances(BTreeSet<String>),
}

impl Scope {
    fn contains(&self, instance: Option<&str>) -> bool {
        match self {
            Self::Service => true,
            Self::Instances(ids) => instance.is_some_and(|i| ids.contains(i)),
        }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Grant {
    pub scope: Scope,
    pub allow: BTreeSet<Permission>,
    pub deny: BTreeSet<Permission>,
    pub starts_at: u64,
    pub expires_at: u64,
}

impl Grant {
    pub fn valid(&self) -> bool {
        self.starts_at < self.expires_at
            && !self.allow.is_empty()
            && match &self.scope {
                Scope::Service => true,
                Scope::Instances(ids) => {
                    (1..=32).contains(&ids.len())
                        && ids.iter().all(|id| id_ok(id))
                        && !self.allow.iter().any(|p| p.service_only())
                }
            }
    }

    pub fn within(&self, ceiling: &Self) -> bool {
        self.valid()
            && self.starts_at >= ceiling.starts_at
            && self.expires_at <= ceiling.expires_at
            && self.allow.is_subset(&ceiling.allow)
            && ceiling.deny.is_subset(&self.deny)
            && match &self.scope {
                Scope::Service => ceiling.scope == Scope::Service,
                Scope::Instances(ids) => ids.iter().all(|id| ceiling.scope.contains(Some(id))),
            }
    }

    pub fn active(&self, now: u64) -> bool {
        (self.starts_at..self.expires_at).contains(&now)
    }
}

// The P1 dispatcher has already authenticated the kernel UID, checked expiry and pinned the
// SSH revision. Its command allowlist and per-UID delegation remain an independent ceiling.
pub(crate) fn agent_allows(agent: &Agent, permission: Permission, instance: &str) -> bool {
    Entry::ReadOnly.permits(permission)
        && agent.instances.iter().any(|i| i == instance)
        && (permission != Permission::Logs || agent.logs)
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Principal {
    pub principal_id: String,
    pub revision: u64,
    pub disabled_at: Option<u64>,
    pub grant: Grant,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Device {
    pub device_id: String,
    pub invite_id: String,
    pub principal_id: String,
    pub fingerprint: String,
    pub revision: u64,
    pub revoked_at: Option<u64>,
    pub grant: Grant,
}

// No bearer credential. Live read-only sessions stay in the connection process.
#[derive(Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Session {
    pub session_id: String,
    pub entry: Entry,
    pub service_id: String,
    pub principal_id: String,
    pub principal_revision: u64,
    pub device_id: String,
    pub device_revision: u64,
    pub starts_at: u64,
    pub expires_at: u64,
    pub revoked_at: Option<u64>,
}

impl State {
    pub fn principal(&self, id: &str) -> Result<&Principal> {
        self.principals
            .iter()
            .find(|p| p.principal_id == id)
            .ok_or("principal_not_found")
    }

    pub fn device(&self, id: &str) -> Result<&Device> {
        self.devices
            .iter()
            .find(|d| d.device_id == id)
            .ok_or("device_not_found")
    }

    pub(super) fn approved_device(&self, d: &Device) -> bool {
        self.invite(&d.invite_id).is_ok_and(|i| {
            i.stage == Stage::Approved
                && i.service_id == self.service_id
                && i.principal_id == d.principal_id
                && d.grant.starts_at < i.expires_at
                && d.grant.within(&i.ceiling)
                && i.applicant
                    .as_ref()
                    .is_some_and(|a| a.device_id == d.device_id && a.fingerprint == d.fingerprint)
        })
    }

    pub fn session_grants(&self, s: &Session, now: u64) -> Result<[&Grant; 2]> {
        let p = self.principal(&s.principal_id)?;
        let d = self.device(&s.device_id)?;
        if p.disabled_at.is_some() {
            return Err("principal_disabled");
        }
        if d.revoked_at.is_some() {
            return Err("device_revoked");
        }
        if s.service_id != self.service_id
            || d.principal_id != p.principal_id
            || !self.approved_device(d)
        {
            return Err("access_denied");
        }
        if p.revision != s.principal_revision || d.revision != s.device_revision {
            return Err("stale_grant");
        }
        if s.revoked_at.is_some() || !(s.starts_at..s.expires_at).contains(&now) {
            return Err("session_expired");
        }
        if !p.grant.active(now) || !d.grant.active(now) {
            return Err("grant_expired");
        }
        Ok([&p.grant, &d.grant])
    }

    // Owner-only offline assessment. Never return an executor or accept self-asserted roles.
    pub fn assess(
        &self,
        id: &str,
        permission: Permission,
        target: Option<&str>,
        now: u64,
    ) -> Result<()> {
        let session = self
            .sessions
            .iter()
            .find(|s| s.session_id == id)
            .ok_or("session_not_found")?;
        self.authorize_session(session, permission, target, now)
    }

    pub(super) fn authorize_session(
        &self,
        session: &Session,
        permission: Permission,
        target: Option<&str>,
        now: u64,
    ) -> Result<()> {
        let grants = self.session_grants(session, now)?;
        if grants.iter().any(|g| g.deny.contains(&permission)) {
            return Err("explicit_deny");
        }
        if !session.entry.permits(permission) {
            return Err("entry_denied");
        }
        // Service-wide grants can cover many instances, but actions on them
        // must name one concrete instance. Only monitoring supports both views.
        if (permission.service_only() && target.is_some())
            || (target.is_none() && !permission.service_only() && permission != Permission::Monitor)
        {
            return Err("invalid_target");
        }
        if grants
            .iter()
            .any(|g| !g.scope.contains(target) || !g.allow.contains(&permission))
        {
            return Err("access_denied");
        }
        Ok(())
    }
}
