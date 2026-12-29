//! One device stream owns one Link. No deserialization of Link or restoration by ID.
use super::{
    Audit, Result, State,
    access::{Entry, Permission, Session},
    id, lower_hex, pairing,
    store::Store,
};
use crate::policy::{Config, Instance};
use ed25519_dalek::Signature;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

mod observation;

pub(crate) const MAX_TTL: u64 = 300;
const PROOF_SECONDS: u64 = 15;
const REVIEW_SECONDS: u64 = 60;
const MAX_LOGS: u16 = 50;

// Fixed by the local owner. Never deserialize an origin from a device frame.
pub(crate) enum Origin {
    Local,
    Ssh { host_key_sha256: String },
}

impl Origin {
    pub(crate) fn ssh(pin: &str) -> Result<Self> {
        if !lower_hex(pin, 64) || pin.bytes().all(|c| c == b'0') {
            return Err("invalid_host_key");
        }
        Ok(Self::Ssh {
            host_key_sha256: pin.into(),
        })
    }
    fn entry(&self) -> Entry {
        match self {
            Self::Local => Entry::ReadOnly,
            Self::Ssh { .. } => Entry::SshReadOnly,
        }
    }
    fn describe(&self, mut v: Value) -> Value {
        if let Self::Ssh { host_key_sha256 } = self {
            v["entry"] = json!(self.entry());
            v["hostKeySha256"] = json!(host_key_sha256);
        }
        v
    }
}

// Restrict this experiment to regular accounts, excluding system/dynamic UIDs.
pub(crate) fn ssh_uid(uid: u32) -> bool {
    (1000..=59999).contains(&uid)
}

#[derive(Clone, Copy, Deserialize, Serialize, PartialEq, Eq)]
pub(crate) enum Reads {
    #[serde(rename = "monitor.read")]
    Monitor,
    #[serde(rename = "logs.read")]
    Logs,
    #[serde(rename = "monitor.read,logs.read")]
    Both,
}

impl Reads {
    fn covers(self, requested: Self) -> bool {
        self == Self::Both || self == requested
    }
}

// Keep the device, owner and worker grammars separate. No free-form command or role.
#[derive(Deserialize, Serialize)]
#[serde(
    tag = "op",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub(crate) enum Frame {
    Hello {
        service_id: String,
        device_id: String,
        instance: String,
        actions: Reads,
        ttl: u64,
    },
    Proof {
        signature: String,
    },
    Status {
        seq: u32,
        instance: String,
    },
    Logs {
        seq: u32,
        instance: String,
        last: u16,
    },
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum Owner {
    List {},
    Show {
        request: String,
    },
    Approve {
        request: String,
        digest: String,
        actions: Reads,
        ttl: u64,
    },
    Reject {
        request: String,
    },
    Revoke {
        session: String,
    },
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "read", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum Query {
    Status {},
    Logs { last: u16 },
}

impl Query {
    fn actions(self) -> Reads {
        match self {
            Self::Status {} => Reads::Monitor,
            Self::Logs { .. } => Reads::Logs,
        }
    }
    pub(crate) fn action(self) -> &'static str {
        match self {
            Self::Status {} => "monitor.read",
            Self::Logs { .. } => "logs.read",
        }
    }
    fn valid(self) -> bool {
        matches!(self, Self::Status {} | Self::Logs { last: 1..=MAX_LOGS })
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Work {
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ssh: bool,
    pub instance: String,
    pub mapping: String,
    pub query: Query,
}

fn hash(data: &impl Serialize) -> Result<String> {
    Ok(hex::encode(Sha256::digest(
        serde_json::to_vec(data).map_err(|_| "state_invalid")?,
    )))
}

impl Work {
    pub(crate) fn resolve<'a>(&self, cfg: &'a Config) -> Result<&'a Instance> {
        if !self.query.valid() {
            return Err("invalid_request");
        }
        target(cfg, &self.instance, &self.mapping)
    }
}

fn target<'a>(cfg: &'a Config, name: &str, mapping: &str) -> Result<&'a Instance> {
    let i = cfg
        .instances
        .iter()
        .find(|i| i.id == name)
        .ok_or("stale_target")?;
    if hash(i)? != mapping {
        return Err("stale_target");
    }
    Ok(i)
}

pub(crate) enum Input {
    Device(Frame),
    Admin(Owner),
    // Internal transition only, never constructed by parsing a client frame.
    Complete(Result<Value>),
    End(&'static str),
}

impl Input {
    fn action(&self) -> &'static str {
        match self {
            Self::Device(Frame::Hello { .. }) => "challenge",
            Self::Device(Frame::Proof { .. }) => "proof",
            Self::Device(Frame::Status { .. }) => "monitor.read",
            Self::Device(Frame::Logs { .. }) => "logs.read",
            Self::Admin(Owner::List {}) => "list",
            Self::Admin(Owner::Show { .. }) => "show",
            Self::Admin(Owner::Approve { .. }) => "approve",
            Self::Admin(Owner::Reject { .. }) => "reject",
            Self::Admin(Owner::Revoke { .. }) => "revoke",
            Self::Complete(_) => "result",
            Self::End(_) => "closed",
        }
    }
}

pub(crate) enum Effect {
    Reply(Value),
    Dispatch(Work),
}

#[derive(PartialEq, Eq)]
enum Phase {
    New,
    Challenge,
    Pending,
    Active,
    Revoked,
    Closed,
}

struct Binding {
    request: String,
    fingerprint: String,
    instance: String,
    mapping: String,
    ceiling: Reads,
    ttl: u64,
    session: Session,
    proof_until: u64,
    review_until: u64,
    viewed: bool,
}

impl Binding {
    fn check(&self, state: &State, cfg: &Config, actions: Reads, now: u64) -> Result<()> {
        let s = &self.session;
        let d = state.device(&s.device_id)?;
        if d.fingerprint != self.fingerprint
            || !matches!(s.entry, Entry::ReadOnly | Entry::SshReadOnly)
        {
            return Err("access_denied");
        }
        target(cfg, &self.instance, &self.mapping)?;
        for (op, permission) in [
            (Reads::Monitor, Permission::Monitor),
            (Reads::Logs, Permission::Logs),
        ] {
            if actions.covers(op) {
                state.authorize_session(s, permission, Some(&self.instance), now)?;
            }
        }
        Ok(())
    }

    fn view(&self, origin: &Origin) -> Value {
        let s = &self.session;
        origin.describe(
            json!({"requestId":self.request,"serviceId":s.service_id,"principalId":s.principal_id,
            "deviceId":s.device_id,"fingerprint":self.fingerprint,"instance":self.instance,
            "mapping":self.mapping,"actions":self.ceiling,"entry":s.entry,
            "principalRevision":s.principal_revision,"deviceRevision":s.device_revision,
            "requestedAt":s.starts_at,"maxSeconds":self.ttl,"expiresAt":s.expires_at,
            "reviewUntil":self.review_until}),
        )
    }

    fn message(&self, origin: &Origin, connection: &str, nonce: &str) -> Vec<u8> {
        let s = &self.session;
        // ASCII fields with constrained alphabets. No input may contain a line break.
        let actions = match self.ceiling {
            Reads::Monitor => "monitor.read",
            Reads::Logs => "logs.read",
            Reads::Both => "monitor.read,logs.read",
        };
        let purpose = match origin {
            Origin::Local => "moss-local-read-v1",
            Origin::Ssh { .. } => "moss-ssh-read-v1",
        };
        let mut message = [
            purpose,
            &s.service_id,
            &s.principal_id,
            &s.device_id,
            &self.fingerprint,
            &s.principal_revision.to_string(),
            &s.device_revision.to_string(),
            connection,
            &self.request,
            &self.instance,
            &self.mapping,
            actions,
            &self.ttl.to_string(),
            &s.starts_at.to_string(),
            &self.proof_until.to_string(),
            &self.review_until.to_string(),
            &s.expires_at.to_string(),
            nonce,
        ]
        .join("\n");
        if let Origin::Ssh { host_key_sha256 } = origin {
            message.push('\n');
            message.push_str(host_key_sha256);
        }
        message.into_bytes()
    }
}

pub(crate) struct Link {
    origin: Origin,
    uid: u32,
    connection: String,
    phase: Phase,
    binding: Option<Binding>,
    challenge: Option<Vec<u8>>,
    approved: Option<Reads>,
    flight: Option<Query>,
    seq: u32,
    deadline: Instant,
}

impl Link {
    #[cfg(test)]
    pub(crate) fn new(uid: u32) -> Result<Self> {
        Self::open(uid, Origin::Local)
    }

    pub(crate) fn open(uid: u32, origin: Origin) -> Result<Self> {
        if matches!(uid, 0 | 65534 | u32::MAX)
            || (matches!(origin, Origin::Ssh { .. }) && !ssh_uid(uid))
        {
            return Err("access_denied");
        }
        Ok(Self {
            origin,
            uid,
            connection: id("conn")?,
            phase: Phase::New,
            binding: None,
            challenge: None,
            approved: None,
            flight: None,
            seq: 0,
            deadline: Instant::now() + Duration::from_secs(15),
        })
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }
    pub(crate) fn closed(&self) -> bool {
        self.phase == Phase::Closed
    }
    pub(crate) fn pending(&self) -> bool {
        self.phase == Phase::Pending
    }
    pub(crate) fn active(&self) -> bool {
        self.phase == Phase::Active
    }

    fn start(&mut self, state: &State, cfg: &Config, now: u64, frame: Frame) -> Result<Value> {
        let Frame::Hello {
            service_id,
            device_id,
            instance,
            actions,
            ttl,
        } = frame
        else {
            return Err("invalid_stage");
        };
        if service_id != state.service_id {
            return Err("service_mismatch");
        }
        if !(1..=MAX_TTL).contains(&ttl) {
            return Err("invalid_ttl");
        }
        let d = state.device(&device_id)?;
        let p = state.principal(&d.principal_id)?;
        let i = cfg
            .instances
            .iter()
            .find(|i| i.id == instance)
            .ok_or("unknown_instance")?;
        let expires_at = now
            .checked_add(ttl)
            .ok_or("invalid_ttl")?
            .min(d.grant.expires_at)
            .min(p.grant.expires_at);
        let b = Binding {
            request: id("req")?,
            fingerprint: d.fingerprint.clone(),
            instance: i.id.clone(),
            mapping: hash(i)?,
            ceiling: actions,
            ttl,
            proof_until: expires_at.min(now.saturating_add(PROOF_SECONDS)),
            review_until: expires_at.min(now.saturating_add(REVIEW_SECONDS)),
            viewed: false,
            session: Session {
                session_id: id("ses")?,
                entry: self.origin.entry(),
                service_id: state.service_id.clone(),
                principal_id: p.principal_id.clone(),
                device_id: d.device_id.clone(),
                principal_revision: p.revision,
                device_revision: d.revision,
                starts_at: now,
                expires_at,
                revoked_at: None,
            },
        };
        // Keep the resolved identifiers for a denial audit, never the supplied
        // strings for an unknown service, device or target.
        self.binding = Some(b);
        let b = self.binding.as_ref().ok_or("invalid_stage")?;
        b.check(state, cfg, actions, now)?;
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(|_| "random_unavailable")?;
        let msg = b.message(&self.origin, &self.connection, &hex::encode(random));
        let reply =
            json!({"stage":"challenge","messageHex":hex::encode(&msg),"proofUntil":b.proof_until});
        self.deadline = Instant::now() + Duration::from_secs(b.proof_until - now);
        self.challenge = Some(msg);
        self.phase = Phase::Challenge;
        Ok(reply)
    }

    fn proof(&mut self, state: &State, cfg: &Config, now: u64, signature: &str) -> Result<Value> {
        // Consume before validation. Both successful and failed attempts burn this challenge.
        let msg = self.challenge.take().ok_or("invalid_stage")?;
        let b = self.binding.as_ref().ok_or("invalid_stage")?;
        if now >= b.proof_until {
            return Err("challenge_expired");
        }
        b.check(state, cfg, b.ceiling, now)?;
        let d = state.device(&b.session.device_id)?;
        let applicant = state
            .invite(&d.invite_id)?
            .applicant
            .as_ref()
            .ok_or("state_invalid")?;
        if !lower_hex(signature, 128) {
            return Err("invalid_proof");
        }
        let mut bytes = [0; 64];
        hex::decode_to_slice(signature, &mut bytes).map_err(|_| "invalid_proof")?;
        pairing::public_key(&applicant.public_key)?
            .verify_strict(&msg, &Signature::from_bytes(&bytes))
            .map_err(|_| "invalid_proof")?;
        self.phase = Phase::Pending;
        self.deadline = Instant::now() + Duration::from_secs(b.review_until - now);
        Ok(json!({"stage":"pending","requestId":b.request,"reviewUntil":b.review_until}))
    }
}

impl Link {
    fn admin(&mut self, state: &State, cfg: &Config, now: u64, owner: Owner) -> Result<Value> {
        let pending = self.pending();
        let active = self.active();
        let Some(b) = self.binding.as_mut().filter(|_| pending || active) else {
            return match owner {
                Owner::List {} => Ok(json!([])),
                _ => Err("invalid_stage"),
            };
        };
        match owner {
            Owner::List {} => {
                if pending {
                    Ok(json!([{"stage":"pending","proposal":b.view(&self.origin)}]))
                } else {
                    Ok(
                        json!([self.origin.describe(json!({"stage":"active","session":b.session,"instance":b.instance,"actions":self.approved}))]),
                    )
                }
            }
            Owner::Show { request } if pending && b.request == request => {
                let view = b.view(&self.origin);
                let digest = hash(&view)?;
                b.viewed = true;
                Ok(json!({"proposal":view,"digest":digest}))
            }
            Owner::Approve {
                request,
                digest,
                actions,
                ttl,
            } if pending && b.request == request => {
                if !b.viewed || hash(&b.view(&self.origin))? != digest {
                    return Err("review_required");
                }
                if !b.ceiling.covers(actions) || ttl == 0 || ttl > b.ttl {
                    return Err("scope_exceeded");
                }
                b.check(state, cfg, actions, now)?;
                b.session.expires_at = b.session.expires_at.min(now.saturating_add(ttl));
                b.session.starts_at = now;
                self.approved = Some(actions);
                self.phase = Phase::Active;
                self.deadline = Instant::now() + Duration::from_secs(b.session.expires_at - now);
                Ok(self.origin.describe(
                    json!({"stage":"active","sessionId":b.session.session_id,"requestId":b.request,
                    "instance":b.instance,"actions":actions,"expiresAt":b.session.expires_at}),
                ))
            }
            Owner::Reject { request } if pending && b.request == request => {
                self.phase = Phase::Closed;
                Ok(self
                    .origin
                    .describe(json!({"stage":"rejected","requestId":request})))
            }
            Owner::Revoke { session } if active && b.session.session_id == session => {
                self.phase = Phase::Revoked;
                b.session.revoked_at = Some(now);
                Ok(self
                    .origin
                    .describe(json!({"stage":"revoked","sessionId":session})))
            }
            _ => Err("invalid_stage"),
        }
    }

    fn read(&mut self, state: &State, cfg: &Config, now: u64, frame: Frame) -> Result<Effect> {
        let (seq, instance, query) = match frame {
            Frame::Status { seq, instance } => (seq, instance, Query::Status {}),
            Frame::Logs {
                seq,
                instance,
                last,
            } => (seq, instance, Query::Logs { last }),
            _ => return Err("invalid_stage"),
        };
        if self.flight.is_some() || seq != self.seq + 1 || seq > 64 {
            return Err("invalid_sequence");
        }
        self.seq = seq;
        let b = self.binding.as_ref().ok_or("session_expired")?;
        if instance != b.instance || !self.approved.is_some_and(|a| a.covers(query.actions())) {
            return Err("scope_exceeded");
        }
        if !query.valid() {
            return Err("invalid_limit");
        }
        b.check(state, cfg, query.actions(), now)?;
        self.flight = Some(query);
        Ok(Effect::Dispatch(Work {
            ssh: b.session.entry == Entry::SshReadOnly,
            instance: b.instance.clone(),
            mapping: b.mapping.clone(),
            query,
        }))
    }

    fn step(&mut self, state: &State, cfg: &Config, now: u64, input: Input) -> Result<Effect> {
        if let Input::End(code) = input {
            return Err(code);
        }
        if self.closed() || self.phase == Phase::Revoked {
            return Err("session_expired");
        }
        if cfg.agents.iter().any(|a| a.uid == self.uid) {
            return Err("agent_restricted");
        }
        if Instant::now() >= self.deadline {
            return Err("deadline_expired");
        }
        if let Some(b) = &self.binding {
            if b.session.entry != self.origin.entry() {
                return Err("entry_denied");
            }
            if self.pending() && now >= b.review_until {
                return Err("approval_expired");
            }
            if self.active() || self.pending() {
                b.check(state, cfg, self.approved.unwrap_or(b.ceiling), now)?;
            }
        }
        let reply = match input {
            Input::Admin(op) => self.admin(state, cfg, now, op)?,
            Input::Device(frame) if self.phase == Phase::New => {
                self.start(state, cfg, now, frame)?
            }
            Input::Device(Frame::Proof { signature }) if self.phase == Phase::Challenge => {
                self.proof(state, cfg, now, &signature)?
            }
            Input::Device(frame) if self.active() => return self.read(state, cfg, now, frame),
            Input::Complete(result) if self.active() => {
                let q = self.flight.take().ok_or("invalid_stage")?;
                let b = self.binding.as_ref().ok_or("invalid_stage")?;
                b.check(state, cfg, q.actions(), now)?;
                let data = observation::project(q, &b.instance, result?)?;
                json!({"seq":self.seq,"observation":data})
            }
            _ => return Err("invalid_stage"),
        };
        Ok(Effect::Reply(reply))
    }

    // Only server-derived fields may enter audit. Encode context in the existing string
    // target for full compatibility with the strict schema-1 snapshot and its checksum.
    #[cfg(target_os = "linux")]
    pub(crate) fn failure(&self, now: u64, input: &Input, code: &'static str) -> Value {
        json!(self.audit(now, matches!(input, Input::Admin(_)), input.action(), code))
    }

    fn audit(&self, now: u64, owner: bool, action: &str, reason: &str) -> Audit {
        let mut context = self.origin.describe(json!({"connectionId":self.connection,"uid":self.uid,"seq":self.seq,"entry":self.origin.entry()}));
        if let Some(b) = &self.binding {
            context["requestId"] = json!(b.request);
            context["principalId"] = json!(b.session.principal_id);
            context["deviceId"] = json!(b.session.device_id);
            context["instance"] = json!(b.instance);
            context["actions"] = json!(self.approved.unwrap_or(b.ceiling));
            if self.approved.is_some() {
                context["sessionId"] = json!(b.session.session_id)
            }
        }
        let mut a = Audit::new(&format!("live.{action}"), now, &context.to_string(), reason);
        if !owner {
            a.source = match self.origin {
                Origin::Local => "local.device",
                Origin::Ssh { .. } => "ssh.device",
            }
            .into();
            a.actor = if matches!(self.phase, Phase::New | Phase::Challenge) {
                format!("uid-{}", self.uid)
            } else {
                self.binding
                    .as_ref()
                    .map(|b| b.session.principal_id.clone())
                    .unwrap_or_else(|| "unverified".into())
            };
        }
        a
    }

    // The commit and a single nonblocking enqueue share the same authorization boundary.
    // All blocking IPC (owner, device, worker) takes place outside this transaction.
    pub(crate) fn handle<T>(
        &mut self,
        store: &Store,
        cfg: &Config,
        input: Input,
        clock: impl Fn() -> Result<u64>,
        emit: impl FnOnce(Effect) -> Result<T>,
        mut audit: impl FnMut(Value),
    ) -> Result<T> {
        let owner = matches!(input, Input::Admin(_));
        let action = if matches!(input, Input::Complete(_)) {
            self.flight.map(Query::action).unwrap_or("result")
        } else {
            input.action()
        };
        let mut event = None;
        let mut retryable = false;
        let result = (|| {
            let tx = store.acquire(false, true)?;
            let mut state = tx.read(clock()?)?;
            let now = clock()?;
            let mut events = Vec::new();
            state.advance(now, &mut events)?;
            for e in events {
                state.remember(e)
            }
            // Both the original phase and the destination must still be valid
            // after fsync. A slow proof/approval cannot extend its own deadline.
            let previous_deadline = self.deadline;
            let previous_until = self.binding.as_ref().map(|b| self.until(b));
            let effect = self.step(&state, cfg, now, input);
            let reason = match &effect {
                Ok(_) => "ok",
                Err(e) => *e,
            };
            let name = if matches!(effect, Ok(Effect::Dispatch(_))) {
                format!("{action}.begin")
            } else {
                action.into()
            };
            let entry = self.audit(now, owner, &name, reason);
            state.remember(entry.clone());
            tx.commit_locked(state, false)?;
            event = Some(entry);
            let effect = effect.inspect_err(|&code| {
                retryable = matches!(code, "scope_exceeded" | "invalid_limit" | "review_required")
                    || (owner && code == "invalid_stage");
            })?;
            let fresh = clock()?;
            if fresh < now
                || Instant::now() >= self.deadline.min(previous_deadline)
                || previous_until.is_some_and(|until| fresh >= until)
                || self
                    .binding
                    .as_ref()
                    .is_some_and(|b| fresh >= self.until(b))
            {
                return Err("deadline_expired");
            }
            emit(effect)
        })();
        if let Err(code) = result.as_ref() {
            if event.as_ref().is_none_or(|e| e.reason != *code) {
                event = Some(self.audit(clock().unwrap_or(0), owner, action, code));
            }
            if !retryable {
                self.phase = Phase::Closed;
                self.challenge = None;
                self.flight = None;
            }
        }
        if let Some(entry) = event {
            audit(json!(entry))
        }
        result
    }

    fn until(&self, b: &Binding) -> u64 {
        match self.phase {
            Phase::Challenge => b.proof_until,
            Phase::Pending => b.review_until,
            _ => b.session.expires_at,
        }
    }
}
