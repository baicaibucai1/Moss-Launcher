//! The inputs are tiny synthetic counters. Nothing in this module reads an instance root.
use super::*;
use crate::auth::access::{Entry, Permission, Session};
use serde::de::{DeserializeOwned, IntoDeserializer};

#[derive(Clone, Copy, Deserialize, Serialize)]
enum Channel {
    #[serde(rename = "sandbox")]
    Sandbox,
}
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "kebab-case")]
enum Candidate {
    DemoA,
    DemoB,
}

// JSON unit enums also accept a one-key map by default. The wire contract
// admits only literal string references on both the device and the disk.
fn string_reference<'de, D: serde::Deserializer<'de>, T: DeserializeOwned>(
    d: D,
) -> std::result::Result<T, D::Error> {
    T::deserialize(String::deserialize(d)?.into_deserializer())
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Request {
    service_id: String,
    pub(super) device_id: String,
    pub(super) instance: String,
    #[serde(deserialize_with = "string_reference")]
    channel: Channel,
    #[serde(deserialize_with = "string_reference")]
    candidate: Candidate,
    pub(super) expires_at: u64,
    pub(super) idempotency_key: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Sample {
    schema: u8,
    revision: u16,
    rules: u16,
    assets: u16,
}

const BASE: &str = "baseline.json";
const A: &str = "demo-a.json";
const B: &str = "demo-b.json";

pub(super) fn seed(tx: &Transaction<'_>) -> Result<()> {
    for (name, revision, rules, assets) in [(BASE, 1, 1, 1), (A, 2, 2, 1), (B, 3, 2, 2)] {
        let data = Sample {
            schema: 1,
            revision,
            rules,
            assets,
        };
        tx.replace_private(name, &serde_json::to_vec(&data).map_err(|_| INVALID)?)?;
    }
    Ok(())
}

fn read(tx: &Transaction<'_>, name: &'static str) -> Result<Sample> {
    let bytes = tx
        .read_private(name, 256)
        .map_err(|_| "sample_unavailable")?;
    let x: Sample = serde_json::from_slice(&bytes).map_err(|_| "invalid_sample")?;
    // Only the exact encoding emitted by init is accepted, so the digest of the
    // typed sample is also the digest of the entire input file.
    if x.schema != 1
        || x.revision == 0
        || x.rules == 0
        || x.assets == 0
        || serde_json::to_vec(&x).map_err(|_| INVALID)? != bytes
    {
        return Err("invalid_sample");
    }
    Ok(x)
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Plan {
    purpose: String,
    action: Permission,
    pub request: Request,
    pub uid: u32,
    pub principal_id: String,
    principal_revision: u64,
    device_revision: u64,
    fingerprint: String,
    mapping: String,
    baseline: Sample,
    baseline_sha256: String,
    candidate: Sample,
    candidate_sha256: String,
    changes: Vec<String>,
    risk: String,
    downtime_seconds: u32,
    rollback: String,
}

const PURPOSE: &str = "moss-local-update-drill-v1";
const ROLLBACK: &str = "discard_on_mismatch_keep_synthetic_baseline";
const RISK: &str = "simulated_restart_required";

fn changes(before: &Sample, after: &Sample) -> Result<Vec<String>> {
    let mut diff = vec![];
    if before.rules != after.rules {
        diff.push("rules".into());
    }
    if before.assets != after.assets {
        diff.push("assets".into());
    }
    if diff.is_empty() || after.revision <= before.revision {
        return Err("invalid_sample");
    }
    Ok(diff)
}

impl Plan {
    // ServiceLink can independently verify the displayed plan. All values are
    // ASCII strings, integers and arrays. Object order is recursive and fixed
    // even if serde_json's preserve_order feature is enabled elsewhere.
    pub fn digest(&self) -> Result<String> {
        let mut value = serde_json::to_value(self).map_err(|_| INVALID)?;
        value.sort_all_objects();
        hash(&value)
    }

    pub fn build(ctx: &Context<'_>, uid: u32, request: Request) -> Result<Self> {
        ctx.allow_uid(uid)?;
        let state = ctx.identity;
        if request.service_id != state.service_id {
            return Err("service_mismatch");
        }
        if !lower_hex(&request.idempotency_key, 32) {
            return Err("invalid_key");
        }
        if !id_ok(&request.instance) {
            return Err("invalid_target");
        }
        let target = ctx
            .cfg
            .instances
            .iter()
            .find(|i| i.id == request.instance)
            .ok_or("unknown_instance")?;
        let d = state.device(&request.device_id)?;
        let p = state.principal(&d.principal_id)?;
        if request.expires_at <= ctx.now
            || request.expires_at > ctx.now.saturating_add(TTL)
            || request.expires_at > p.grant.expires_at.min(d.grant.expires_at)
        {
            return Err("invalid_expiry");
        }
        let session = Session {
            session_id: String::new(),
            entry: Entry::LocalDrill,
            service_id: state.service_id.clone(),
            principal_id: p.principal_id.clone(),
            principal_revision: p.revision,
            device_id: d.device_id.clone(),
            device_revision: d.revision,
            starts_at: ctx.now,
            expires_at: request.expires_at,
            revoked_at: None,
        };
        state.authorize_session(
            &session,
            Permission::Request,
            Some(&request.instance),
            ctx.now,
        )?;
        let baseline = read(ctx.tx, BASE)?;
        let candidate = read(
            ctx.tx,
            match request.candidate {
                Candidate::DemoA => A,
                Candidate::DemoB => B,
            },
        )?;
        Ok(Self {
            purpose: PURPOSE.into(),
            action: Permission::Request,
            uid,
            request,
            principal_id: session.principal_id,
            principal_revision: p.revision,
            device_revision: d.revision,
            fingerprint: d.fingerprint.clone(),
            mapping: hash(target)?,
            changes: changes(&baseline, &candidate)?,
            baseline_sha256: hash(&baseline)?,
            candidate_sha256: hash(&candidate)?,
            baseline,
            candidate,
            risk: RISK.into(),
            downtime_seconds: 0,
            rollback: ROLLBACK.into(),
        })
    }

    pub fn valid(&self, service: &str) -> bool {
        let r = &self.request;
        self.purpose == PURPOSE
            && self.action == Permission::Request
            && ssh_uid(self.uid)
            && r.service_id == service
            && is_id(&r.device_id, "dev")
            && id_ok(&r.instance)
            && lower_hex(&r.idempotency_key, 32)
            && id_ok(&self.principal_id)
            && self.principal_id != "owner"
            && self.principal_revision > 0
            && self.device_revision > 0
            && lower_hex(&self.fingerprint, 64)
            && lower_hex(&self.mapping, 64)
            && [&self.baseline, &self.candidate]
                .iter()
                .all(|s| s.schema == 1 && s.revision > 0 && s.rules > 0 && s.assets > 0)
            && hash(&self.baseline).is_ok_and(|s| s == self.baseline_sha256)
            && hash(&self.candidate).is_ok_and(|s| s == self.candidate_sha256)
            && changes(&self.baseline, &self.candidate).is_ok_and(|c| c == self.changes)
            && self.risk == RISK
            && self.downtime_seconds == 0
            && self.rollback == ROLLBACK
    }

    pub fn verify(&self, ctx: &Context<'_>, digest: &str) -> Result<()> {
        let d = ctx.identity.device(&self.request.device_id)?;
        let p = ctx.identity.principal(&self.principal_id)?;
        if d.revoked_at.is_some() {
            return Err("device_revoked");
        }
        if p.disabled_at.is_some() {
            return Err("principal_disabled");
        }
        if p.revision != self.principal_revision || d.revision != self.device_revision {
            return Err("stale_grant");
        }
        let current = Self::build(ctx, self.uid, self.request.clone())?;
        if current.digest()? != digest {
            return Err("stale_plan");
        }
        Ok(())
    }
}

// An in-memory, move-only proof attempt. Neither this value nor a signature
// can be restored from the ledger or submitted as an owner command.
pub(crate) struct Challenge {
    pub(super) plan: Plan,
    digest: String,
    message: Vec<u8>,
    until: u64,
}
impl Challenge {
    pub(super) fn new(ctx: &Context<'_>, uid: u32, r: Request) -> Result<Self> {
        let plan = Plan::build(ctx, uid, r)?;
        let digest = plan.digest()?;
        let until = plan.request.expires_at.min(ctx.now.saturating_add(15));
        let mut random = [0; 32];
        getrandom::fill(&mut random).map_err(|_| "random_unavailable")?;
        let r = &plan.request;
        let candidate = match r.candidate {
            Candidate::DemoA => "demo-a",
            Candidate::DemoB => "demo-b",
        };
        let message = [
            PURPOSE,
            &r.service_id,
            &plan.principal_id,
            &r.device_id,
            &plan.fingerprint,
            &plan.principal_revision.to_string(),
            &plan.device_revision.to_string(),
            &uid.to_string(),
            "update.request",
            &r.instance,
            "sandbox",
            candidate,
            &r.idempotency_key,
            &r.expires_at.to_string(),
            &digest,
            &ctx.now.to_string(),
            &until.to_string(),
            &hex::encode(random),
        ]
        .join("\n")
        .into_bytes();
        Ok(Self {
            plan,
            digest,
            message,
            until,
        })
    }

    pub(super) fn response(&self) -> Value {
        json!({"stage":"challenge","messageHex":hex::encode(&self.message),"proofUntil":self.until})
    }

    pub(super) fn prove(self, ctx: &Context<'_>, signature: &str) -> Result<(Plan, String)> {
        if ctx.now >= self.until {
            return Err("challenge_expired");
        }
        ctx.identity
            .verify_device_proof(&self.plan.request.device_id, &self.message, signature)?;
        self.plan.verify(ctx, &self.digest)?;
        Ok((self.plan, self.digest))
    }
}
