use super::*;
use std::collections::{HashSet, VecDeque};

const FILE: &str = "tasks.json";
const MAX: u64 = 1024 * 1024;
pub(super) const CAPACITY: usize = 128;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    sha256: String,
    ledger: Ledger,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Ledger {
    schema: u8,
    service_id: String,
    pub last_seen: u64,
    pub tasks: Vec<Task>,
    audit: VecDeque<Audit>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Phase {
    AwaitingApproval,
    Approved,
    Checking,
    Completed,
    Denied,
    Cancelled,
    Expired,
    Invalidated,
    Interrupted,
}
use Phase::*;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Decision {
    at: u64,
    digest: String,
    approved: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct Task {
    pub task_id: String,
    pub plan: Plan,
    digest: String,
    created_at: u64,
    updated_at: u64,
    reviewed_at: Option<u64>,
    reviewed_digest: Option<String>,
    decision: Option<Decision>,
    consumed_at: Option<u64>,
    pub phase: Phase,
}

impl Task {
    fn valid(&self, service: &str, now: u64) -> bool {
        let expiry = self.plan.request.expires_at;
        let window = self.created_at..=self.updated_at;
        let approved = self.decision.as_ref().map(|d| d.approved);
        let consumed = self.consumed_at.is_some();
        is_id(&self.task_id, "drill")
            && self.plan.valid(service)
            && self.plan.digest().is_ok_and(|s| s == self.digest)
            && self.created_at <= self.updated_at
            && self.updated_at <= now
            && self.created_at < expiry
            && expiry - self.created_at <= TTL
            && self.reviewed_digest.as_ref() == self.reviewed_at.map(|_| &self.digest)
            && self
                .reviewed_at
                .is_none_or(|t| window.contains(&t) && t < expiry)
            && self.decision.as_ref().is_none_or(|d| {
                d.digest == self.digest
                    && window.contains(&d.at)
                    && d.at < expiry
                    && self.reviewed_at.is_some_and(|t| t <= d.at)
            })
            && self.consumed_at.is_none_or(|t| {
                window.contains(&t)
                    && t < expiry
                    && self
                        .decision
                        .as_ref()
                        .is_some_and(|d| d.approved && d.at <= t)
            })
            && match self.phase {
                AwaitingApproval => approved.is_none() && now < expiry,
                Approved => approved == Some(true) && !consumed && now < expiry,
                Checking => self.consumed_at == Some(self.updated_at),
                Completed => consumed && self.updated_at < expiry,
                Denied => approved == Some(false) && self.updated_at < expiry,
                Cancelled => approved != Some(false) && !consumed && self.updated_at < expiry,
                Expired => approved != Some(false) && self.updated_at >= expiry,
                Invalidated => approved != Some(false) && self.updated_at < expiry,
                Interrupted => consumed,
            }
    }
    pub fn summary(&self) -> Value {
        json!({"taskId":self.task_id,"phase":self.phase,"instance":self.plan.request.instance,
            "createdAt":self.created_at,"updatedAt":self.updated_at,"expiresAt":self.plan.request.expires_at,
            "reviewedAt":self.reviewed_at,"decidedAt":self.decision.as_ref().map(|d|d.at),
            "consumedAt":self.consumed_at,"drillOnly":true,"deployed":false,
            "result":(self.phase==Completed).then_some("演练完成，未部署")})
    }
    pub fn show(&mut self, now: u64) -> Value {
        if self.phase == AwaitingApproval {
            self.reviewed_at = Some(now);
            self.reviewed_digest = Some(self.digest.clone());
            self.updated_at = now;
        }
        json!({"task":self.summary(),"plan":self.plan,"digest":self.digest,"decision":self.decision})
    }
    fn move_to(&mut self, phase: Phase, now: u64) {
        self.phase = phase;
        self.updated_at = now;
    }
    fn require(&self, expected: Phase) -> Result<()> {
        if self.phase == expected {
            return Ok(());
        }
        Err(match self.phase {
            Expired => "task_expired",
            Invalidated => "task_invalidated",
            Interrupted | Completed | Checking => "already_consumed",
            _ => "invalid_stage",
        })
    }
    pub fn cancel(&mut self, now: u64) -> Result<()> {
        if self.phase != Approved {
            self.require(AwaitingApproval)?;
        }
        self.move_to(Cancelled, now);
        Ok(())
    }
    pub fn decide(&mut self, now: u64, digest: &str, approved: bool) -> Result<()> {
        self.require(AwaitingApproval)?;
        if self.reviewed_digest.as_deref() != Some(digest) || digest != self.digest {
            return Err("review_required");
        }
        self.decision = Some(Decision {
            at: now,
            digest: self.digest.clone(),
            approved,
        });
        self.move_to(if approved { Approved } else { Denied }, now);
        Ok(())
    }
    pub fn consume(&mut self, now: u64, digest: &str) -> Result<()> {
        self.require(Approved)?;
        if self.digest != digest {
            return Err("review_required");
        }
        self.consumed_at = Some(now);
        self.move_to(Checking, now);
        Ok(())
    }
    // Recompute the whole plan from pinned identity/config and freshly read
    // samples. A failed comparison is terminal, even if inputs later revert.
    pub fn verify(&mut self, ctx: &Context<'_>) -> Result<()> {
        if ctx.now >= self.plan.request.expires_at {
            self.move_to(Expired, ctx.now);
            return Err("task_expired");
        }
        if let Err(code) = self.plan.verify(ctx, &self.digest) {
            self.move_to(Invalidated, ctx.now);
            return Err(code);
        }
        if self.phase == Checking {
            self.move_to(Completed, ctx.now);
        }
        Ok(())
    }
}

impl Ledger {
    pub fn init(ctx: &Context<'_>) -> Result<Self> {
        plan::seed(ctx.tx)?;
        Ok(Self {
            schema: 1,
            service_id: ctx.identity.service_id.clone(),
            last_seen: ctx.now,
            tasks: vec![],
            audit: VecDeque::new(),
        })
    }
    fn validate(&self) -> Result<()> {
        if self.schema != 1 {
            return Err("schema_unsupported");
        }
        let mut ids = HashSet::new();
        let mut keys = HashSet::new();
        if !is_id(&self.service_id, "svc")
            || self.tasks.len() > CAPACITY
            || self.audit.len() > HISTORY
            || !self.tasks.iter().all(|t| {
                ids.insert(&t.task_id)
                    && keys.insert(&t.plan.request.idempotency_key)
                    && t.valid(&self.service_id, self.last_seen)
            })
            || self
                .audit
                .iter()
                .any(|a| a.time > self.last_seen || !a.event.starts_with("moss.auth.drill."))
        {
            return Err(INVALID);
        }
        Ok(())
    }
    pub fn load(tx: &Transaction<'_>, identity: &State) -> Result<Self> {
        let bytes = tx.read_private(FILE, MAX)?;
        let snapshot: Snapshot = serde_json::from_slice(&bytes).map_err(|_| INVALID)?;
        let ledger = snapshot.ledger;
        if hash(&ledger)? != snapshot.sha256 {
            return Err(INVALID);
        }
        ledger.validate()?;
        if ledger.service_id != identity.service_id {
            return Err("service_mismatch");
        }
        Ok(ledger)
    }
    pub fn save(&self, tx: &Transaction<'_>) -> Result<()> {
        self.validate()?;
        let bytes = serde_json::to_vec(&json!({"sha256":hash(self)?,"ledger":self}))
            .map_err(|_| INVALID)?;
        if bytes.len() as u64 > MAX {
            return Err("state_too_large");
        }
        tx.replace_private(FILE, &bytes)
    }
    pub fn record(&mut self, event: Audit, events: &mut Vec<Value>) {
        if self.audit.len() == HISTORY {
            self.audit.pop_front();
        }
        events.push(json!(event));
        self.audit.push_back(event);
    }
    pub fn advance(&mut self, ctx: &Context<'_>, events: &mut Vec<Value>) {
        self.last_seen = ctx.now;
        let mut changes = vec![];
        for t in &mut self.tasks {
            let reason = match t.phase {
                Checking => {
                    t.move_to(Interrupted, ctx.now);
                    "check_interrupted"
                }
                Approved | AwaitingApproval => match t.verify(ctx) {
                    Ok(()) => continue,
                    Err(code) => code,
                },
                _ => continue,
            };
            let op = match reason {
                "task_expired" => "drill.expired",
                "check_interrupted" => "drill.interrupted",
                "stale_grant" | "principal_disabled" | "device_revoked" | "agent_restricted" => {
                    "drill.revoked"
                }
                _ => "drill.invalidated",
            };
            let mut event = Audit::new(op, ctx.now, &t.task_id, reason);
            event.actor = "service".into();
            changes.push(event);
        }
        for e in changes {
            self.record(e, events);
        }
    }
    pub fn submit(&mut self, plan: Plan, digest: String, now: u64) -> Result<&Task> {
        if let Some(i) = self
            .tasks
            .iter()
            .position(|t| t.plan.request.idempotency_key == plan.request.idempotency_key)
        {
            let task = &self.tasks[i];
            return if task.digest == digest {
                Ok(task)
            } else {
                Err("idempotency_conflict")
            };
        }
        if self.tasks.len() >= CAPACITY {
            return Err("task_capacity");
        }
        self.tasks.push(Task {
            task_id: id("drill")?,
            plan,
            digest,
            created_at: now,
            updated_at: now,
            reviewed_at: None,
            reviewed_digest: None,
            decision: None,
            consumed_at: None,
            phase: AwaitingApproval,
        });
        self.tasks.last().ok_or(INVALID)
    }
    pub fn find(&mut self, task: &str) -> Result<&mut Task> {
        self.tasks
            .iter_mut()
            .find(|t| t.task_id == task)
            .ok_or("task_not_found")
    }
}
