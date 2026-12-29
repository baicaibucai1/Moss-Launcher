//! Local synthetic update rehearsals. No worker, session issuance or execution queue.
use super::{
    Audit, HISTORY, Result, State,
    cli::Reply,
    id, is_id,
    live::{hash, ssh_uid},
    lower_hex,
    store::{Store, Transaction},
};
use crate::policy::{Config, id_ok};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

mod ledger;
mod plan;
#[cfg(test)]
mod tests;
use ledger::{Ledger, Task};
use plan::Plan;
pub(crate) use plan::{Challenge, Request};

const TTL: u64 = 900;
const INVALID: &str = "state_invalid";

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub(crate) enum Frame {
    Propose(Request),
    Prove { signature: String },
}

pub(crate) enum Input<'a> {
    Owner(&'a [&'a str]),
    Open(u32),
    Propose(u32, Request),
    Prove(Box<Challenge>, String),
}

struct Context<'a> {
    tx: &'a Transaction<'a>,
    cfg: &'a Config,
    identity: &'a State,
    now: u64,
}
impl Context<'_> {
    fn allow_uid(&self, uid: u32) -> Result<()> {
        if !ssh_uid(uid) {
            return Err("invalid_uid");
        }
        if self.cfg.agents.iter().any(|a| a.uid == uid) {
            return Err("agent_restricted");
        }
        Ok(())
    }
}

fn owner(args: &[&str], ledger: &mut Ledger, now: u64, event: &mut Audit) -> Result<Value> {
    match args {
        ["init"] => {
            event.event = "moss.auth.drill.initialized".into();
            return Ok(
                json!({"drillOnly":true,"enabledByDefault":false,"capacity":ledger::CAPACITY}),
            );
        }
        ["list"] => {
            event.event = "moss.auth.drill.list".into();
            return Ok(json!(
                ledger.tasks.iter().map(Task::summary).collect::<Vec<_>>()
            ));
        }
        _ => {}
    }
    let [op, task, rest @ ..] = args else {
        return Err("invalid_arguments");
    };
    let action = match (*op, rest) {
        ("status" | "show" | "cancel", []) | ("approve" | "reject" | "check", [_]) => *op,
        _ => return Err("invalid_arguments"),
    };
    event.event = format!("moss.auth.drill.{action}");
    let t = ledger.find(task)?;
    event.target = t.task_id.clone();
    match (action, rest) {
        ("show", []) => return Ok(t.show(now)),
        ("status", []) => {}
        ("cancel", []) => t.cancel(now)?,
        ("approve" | "reject", [digest]) => t.decide(now, digest, action == "approve")?,
        ("check", [digest]) => t.consume(now, digest)?,
        _ => return Err("invalid_arguments"),
    }
    Ok(t.summary())
}

// The caller pins the P1 configuration before this acquires identity then drill.
// No lock survives this call. In particular no CLI input, socket wait or journal
// delivery ever runs inside the transaction.
pub(crate) fn run(
    identity: &Store,
    tasks: &Store,
    cfg: &Config,
    input: Input<'_>,
    clock: impl Fn() -> Result<u64>,
) -> Result<(Reply, Option<Box<Challenge>>)> {
    let init = matches!(input, Input::Owner(["init"]));
    let auth = identity.acquire(false, true)?;
    let started = clock()?;
    let state = auth.read(started)?;
    if started < state.last_seen {
        return Err("clock_rollback");
    }
    let tx = tasks.acquire(init, true)?;
    let previous = if init {
        None
    } else {
        Some(Ledger::load(&tx, &state)?)
    };
    let now = clock()?;
    if now < started || previous.as_ref().is_some_and(|l| now < l.last_seen) {
        return Err("clock_rollback");
    }
    let mut ctx = Context {
        tx: &tx,
        cfg,
        identity: &state,
        now,
    };
    let mut ledger = match previous {
        Some(l) => l,
        None => Ledger::init(&ctx)?,
    };
    let mut events = vec![];
    ledger.advance(&ctx, &mut events);
    let mut event = Audit::new("drill.denied", now, &state.service_id, "ok");
    let mut next = None;
    let check = matches!(input, Input::Owner(["check", _, _]));
    let mut data = match input {
        Input::Owner(args) => owner(args, &mut ledger, now, &mut event),
        Input::Open(uid) => {
            event.event = "moss.auth.drill.open".into();
            ctx.allow_uid(uid).map(|_| json!({"stage":"ready"}))
        }
        Input::Propose(uid, request) => {
            event.event = "moss.auth.drill.challenge".into();
            event.actor = format!("uid-{uid}");
            event.source = "local.device".into();
            Challenge::new(&ctx, uid, request).map(|c| {
                let response = c.response();
                next = Some(Box::new(c));
                response
            })
        }
        Input::Prove(c, signature) => {
            event.event = "moss.auth.drill.submit".into();
            event.actor = format!("uid-{}", c.plan.uid);
            event.source = "local.device".into();
            c.prove(&ctx, &signature).and_then(|(plan, digest)| {
                event.actor = plan.request.device_id.clone();
                let t = ledger.submit(plan, digest, now)?;
                event.target = t.task_id.clone();
                Ok(json!({"taskId":t.task_id,"phase":t.phase,"drillOnly":true,"deployed":false}))
            })
        }
    };
    if check && data.is_ok() {
        // A crash from this point on leaves Checking (burned), never an
        // approval available for a second review. No external side effect.
        ledger.record(
            Audit::new("drill.consumed", now, &event.target, "ok"),
            &mut events,
        );
        ledger.save(&tx)?;
        ctx.now = clock()?;
        if ctx.now < now {
            return Err("clock_rollback");
        }
        event.time = ctx.now;
        let task = ledger.find(&event.target)?;
        data = task.verify(&ctx).map(|_| task.summary());
        // Also expire any other open tasks if fsync crossed a deadline.
        if ctx.now != now {
            ledger.advance(&ctx, &mut events);
        }
    }
    if let Err(code) = &data {
        event.reason = (*code).into();
        event.result = "denied".into();
    }
    ledger.record(event, &mut events);
    ledger.save(&tx)?;
    Ok((
        Reply {
            data,
            events,
            delivery: None,
        },
        next,
    ))
}
