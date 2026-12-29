//! Only allowlisted values and measurement data cross the presentation boundary.
use crate::{
    Error,
    wire::{Object, reply},
};
use serde::{Deserialize, Deserializer, Serialize};

macro_rules! labels {
    ($ty:ident { $($name:ident => $wire:literal),+ }) => {
        #[derive(Debug, PartialEq, Eq, Clone, Copy, Serialize)]
        #[serde(rename_all = "snake_case")]
        pub enum $ty { $($name),+ }
        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
                match String::deserialize(de)?.as_str() {
                    $($wire => Ok(Self::$name),)+
                    _ => Err(serde::de::Error::custom("unknown label")),
                }
            }
        }
    };
}
labels!(UnitState {
    Active => "active", Inactive => "inactive", Failed => "failed", Activating => "activating",
    Deactivating => "deactivating", Reloading => "reloading", Maintenance => "maintenance",
    Refreshing => "refreshing", Unknown => "unknown"
});
labels!(Kind {
    Join => "join", Leave => "leave", Disconnect => "disconnect", Ready => "ready",
    Stopping => "stopping", TickLag => "tick_lag", Other => "other"
});
labels!(Level { Info => "info", Warn => "warn", Error => "error", Other => "other" });

// A present null is a valid absent measurement. An omitted wire field is not.
fn nullable<'de, D: Deserializer<'de>, T: Deserialize<'de>>(de: D) -> Result<Option<T>, D::Error> {
    Option::deserialize(de)
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub kind: Kind,
    pub level: Level,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Unit {
    pub active: UnitState,
    #[serde(deserialize_with = "nullable")]
    pub restarts: Option<u64>,
    #[serde(deserialize_with = "nullable")]
    pub memory_bytes: Option<u64>,
}

#[derive(Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PlayerHttp {
    pub healthy: bool,
    #[serde(deserialize_with = "nullable")]
    pub status: Option<u16>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(
    tag = "state",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Game {
    Unreachable,
    Reachable {
        online: u32,
        max: u32,
        protocol: Option<i32>,
        game_probe_latency_ms: u64,
    },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub game: Game,
    pub player_http: PlayerHttp,
    pub game_unit: Unit,
    pub update_unit: Unit,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Probe {
    reachable: bool,
    #[serde(deserialize_with = "nullable")]
    online: Option<u32>,
    #[serde(deserialize_with = "nullable")]
    max: Option<u32>,
    #[serde(deserialize_with = "nullable")]
    protocol: Option<i32>,
    #[serde(deserialize_with = "nullable")]
    latency_ms: Option<u64>,
}
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Monitor {
    instance: String,
    mode: String,
    game: Object<Probe>,
    player_http: Object<PlayerHttp>,
    game_unit: Object<Unit>,
    update_unit: Object<Unit>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Logs {
    instance: String,
    mode: String,
    events: Vec<Object<Event>>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ResultFrame<T> {
    seq: u32,
    observation: Object<T>,
}

pub(super) fn status(line: &[u8], seq: u32, instance: &str) -> Result<Status, Error> {
    let frame: ResultFrame<Monitor> = reply(line)?;
    let s = frame.observation.0;
    if frame.seq != seq || s.instance != instance || s.mode != "observe" {
        return Err(Error::Binding);
    }
    let player_http = s.player_http.0;
    if player_http.healthy != (player_http.status == Some(200)) {
        return Err(Error::Malformed);
    }
    let g = s.game.0;
    let game = match (g.reachable, g.online, g.max, g.protocol, g.latency_ms) {
        (false, None, None, None, None) => Game::Unreachable,
        (true, Some(online), Some(max), protocol, Some(game_probe_latency_ms)) => Game::Reachable {
            online,
            max,
            protocol,
            game_probe_latency_ms,
        },
        _ => return Err(Error::Malformed),
    };
    Ok(Status {
        game,
        player_http,
        game_unit: s.game_unit.0,
        update_unit: s.update_unit.0,
    })
}

pub(super) fn events(
    line: &[u8],
    seq: u32,
    instance: &str,
    last: u16,
) -> Result<Vec<Event>, Error> {
    let frame: ResultFrame<Logs> = reply(line)?;
    let s = frame.observation.0;
    if frame.seq != seq || s.instance != instance || s.mode != "events-only" {
        return Err(Error::Binding);
    }
    if s.events.len() > usize::from(last) {
        return Err(Error::Limit);
    }
    Ok(s.events.into_iter().map(|e| e.0).collect())
}
