//! The device contract is smaller than P1. Never forward an untyped worker body.
use super::{Query, Result};
use serde::Deserialize;
use serde_json::{Value, json};

const INVALID: &str = "invalid_observation";

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Status {
    instance: String,
    mode: String,
    game: Game,
    player_http: Http,
    game_unit: Unit,
    update_unit: Unit,
    admission: String,
    running_version: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Game {
    reachable: bool,
    online: Option<u32>,
    max: Option<u32>,
    protocol: Option<i32>,
    latency_ms: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Http {
    healthy: bool,
    status: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Unit {
    active: String,
    sub: Option<String>,
    restarts: Option<u64>,
    memory_bytes: Option<u64>,
}

impl Unit {
    fn view(&self) -> Result<Value> {
        let active = match self.active.as_str() {
            v @ ("active" | "inactive" | "failed" | "activating" | "deactivating" | "reloading"
            | "maintenance" | "refreshing" | "unknown") => v,
            _ => return Err(INVALID),
        };
        if self.sub.as_ref().is_some_and(|s| s.len() > 32) {
            return Err(INVALID);
        }
        Ok(json!({"active":active,"restarts":self.restarts,"memoryBytes":self.memory_bytes}))
    }
}

pub(super) fn project(query: Query, instance: &str, data: Value) -> Result<Value> {
    if data["instance"] != instance {
        return Err("stale_target");
    }
    match query {
        Query::Status {} => {
            let s: Status = serde_json::from_value(data).map_err(|_| INVALID)?;
            let g = s.game;
            let h = s.player_http;
            if s.mode != "observe"
                || s.admission != "unknown"
                || s.running_version != "unknown"
                || h.healthy != (h.status == Some(200))
                || g.reachable != g.online.is_some()
                || g.reachable != g.max.is_some()
                || g.reachable != g.latency_ms.is_some()
                || (!g.reachable && g.protocol.is_some())
            {
                return Err(INVALID);
            }
            Ok(json!({"instance":s.instance,"mode":"observe",
                "game":{"reachable":g.reachable,"online":g.online,"max":g.max,"protocol":g.protocol,"latencyMs":g.latency_ms},
                "playerHttp":{"healthy":h.healthy,"status":h.status},
                "gameUnit":s.game_unit.view()?,"updateUnit":s.update_unit.view()?}))
        }
        Query::Logs { last } => {
            let events = data["events"].as_array().ok_or(INVALID)?;
            if data["mode"] != "events-only"
                || data.as_object().is_none_or(|v| v.len() != 3)
                || events.len() > usize::from(last)
                || events.iter().any(|e| {
                    e.as_object().is_none_or(|v| v.len() != 2)
                        || !matches!(
                            e["level"].as_str(),
                            Some("info" | "warn" | "error" | "other")
                        )
                        || !matches!(
                            e["kind"].as_str(),
                            Some(
                                "join"
                                    | "leave"
                                    | "disconnect"
                                    | "ready"
                                    | "stopping"
                                    | "tick_lag"
                                    | "other"
                            )
                        )
                })
            {
                return Err(INVALID);
            }
            Ok(json!({"instance":instance,"mode":"events-only","events":events}))
        }
    }
}
