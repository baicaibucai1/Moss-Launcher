use crate::auth::access::{Permission, agent_allows};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema: u8,
    pub instances: Vec<Instance>,
    #[serde(default)]
    pub agents: Vec<Agent>,
}

#[derive(Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Instance {
    pub id: String,
    // Optional player distribution reference. It never identifies a management principal.
    #[serde(rename = "serverId", default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    pub game_unit: String,
    pub update_unit: String,
    pub game_port: u16,
    pub update_port: u16,
    pub root: String,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Agent {
    pub id: String,
    pub uid: u32,
    pub instances: Vec<String>,
    pub expires_at: u64,
    // A correlation value, never an authentication credential. Replaced on re-grant.
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub logs: bool,
}

pub fn id_ok(id: &str) -> bool {
    (1..=48).contains(&id.len())
        && id.as_bytes()[0].is_ascii_lowercase()
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn unit_ok(unit: &str) -> bool {
    unit.len() <= 128
        && unit.ends_with(".service")
        && unit.as_bytes()[0].is_ascii_alphanumeric()
        && unit
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._@-".contains(&b))
}

impl Config {
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= 65536, "config too large");
        let data: Self = serde_json::from_slice(bytes)?;
        ensure!(
            data.schema == 1 && (1..=32).contains(&data.instances.len()),
            "invalid schema or instance count"
        );
        let mut ids = HashSet::new();
        let mut ports = HashSet::new();
        let mut units = HashSet::new();
        let mut roots = HashSet::new();
        for i in &data.instances {
            if let Some(player_server) = &i.server_id {
                mossbridge_protocol::v2::validate_server_id(player_server)?;
            }
            ensure!(
                id_ok(&i.id) && ids.insert(&i.id),
                "invalid or duplicate instance id"
            );
            for unit in [&i.game_unit, &i.update_unit] {
                ensure!(
                    unit_ok(unit) && units.insert(unit),
                    "invalid or duplicate unit"
                );
            }
            for port in [i.game_port, i.update_port] {
                ensure!(
                    port >= 1024 && ports.insert(port),
                    "invalid or duplicate loopback port"
                );
            }
            ensure!(
                i.root.starts_with('/')
                    && i.root.len() <= 512
                    && i.root[1..].split('/').all(|x| !matches!(x, "" | "." | "..")
                        && x.bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)))
                    && roots.insert(&i.root),
                "invalid or duplicate instance root"
            );
        }
        let mut names = HashSet::new();
        let mut users = HashSet::new();
        for a in &data.agents {
            let scope: HashSet<_> = a.instances.iter().collect();
            ensure!(
                id_ok(&a.id)
                    && a.id != "owner"
                    && names.insert(&a.id)
                    && a.uid != 0
                    && a.uid != 65534
                    && a.uid != u32::MAX
                    && users.insert(a.uid)
                    && a.expires_at > 0
                    && !a.instances.is_empty()
                    && scope.len() == a.instances.len()
                    && a.instances.iter().all(|id| ids.contains(id)),
                "invalid agent or scope"
            );
        }
        Ok(data)
    }

    pub fn authenticate(&self, uid: u32, now: u64) -> Option<Session<'_>> {
        let agent = if uid == 0 {
            None
        } else {
            Some(
                self.agents
                    .iter()
                    .find(|a| a.uid == uid && now < a.expires_at)?,
            )
        };
        Some(Session {
            config: self,
            agent,
        })
    }
}

pub struct Session<'a> {
    config: &'a Config,
    agent: Option<&'a Agent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command<'a> {
    Help(Option<&'a str>),
    Capabilities,
    Permissions,
    List,
    Select(&'a str),
    Status(Option<&'a str>),
    Logs(Option<&'a str>, usize),
}

const COMMANDS: &[(&str, &str, &str)] = &[
    ("help", "help [command]", "R0"),
    ("describe", "describe [command]", "R0"),
    ("capabilities", "capabilities", "R0"),
    ("permissions", "permissions", "R0"),
    ("instance", "instance list", "R0"),
    ("use", "use <instance>", "R0"),
    ("status", "status [instance]", "R0"),
    ("logs", "logs [instance] [--last 1..100]", "R1"),
];

impl<'a> Command<'a> {
    pub fn parse(line: &'a str) -> Option<Self> {
        if line.len() > 512 || !line.bytes().all(|b| b.is_ascii_graphic() || b == b' ') {
            return None;
        }
        let tokens: Vec<_> = line.split_ascii_whitespace().collect();
        match tokens.as_slice() {
            ["help" | "describe"] => Some(Self::Help(None)),
            ["help" | "describe", name] if id_ok(name) => Some(Self::Help(Some(name))),
            ["capabilities"] => Some(Self::Capabilities),
            ["permissions"] => Some(Self::Permissions),
            ["instance", "list"] => Some(Self::List),
            ["use", id] if id_ok(id) => Some(Self::Select(id)),
            ["status"] => Some(Self::Status(None)),
            ["status", id] if id_ok(id) => Some(Self::Status(Some(id))),
            ["logs", args @ ..] => {
                let (ids, n) = match args {
                    [ids @ .., "--last", n] if n.bytes().all(|b| b.is_ascii_digit()) => {
                        (ids, n.parse::<usize>().ok()?)
                    }
                    _ => (args, 20),
                };
                if !(1..=100).contains(&n) {
                    return None;
                }
                match ids {
                    [] => Some(Self::Logs(None, n)),
                    [id] if id_ok(id) => Some(Self::Logs(Some(id), n)),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Help(_) => "help",
            Self::Capabilities => "capabilities",
            Self::Permissions => "permissions",
            Self::List => "instance.list",
            Self::Select(_) => "use",
            Self::Status(_) => "status",
            Self::Logs(..) => "logs",
        }
    }
}

pub enum Action<'a> {
    Reply(Value),
    Select(&'a Instance),
    Status(&'a Instance),
    Logs(&'a Instance, usize),
}

impl<'a> Session<'a> {
    pub fn revision(&self) -> Option<u64> {
        self.agent.map(|a| a.revision)
    }

    pub fn actor(&self) -> &'a str {
        self.agent.map_or("owner", |a| &a.id)
    }

    fn allowed(&self, i: &Instance) -> bool {
        self.agent
            .is_none_or(|a| agent_allows(a, Permission::Monitor, &i.id))
    }
    fn scope(&self) -> Vec<&str> {
        self.config
            .instances
            .iter()
            .filter(|i| self.allowed(i))
            .map(|i| i.id.as_str())
            .collect()
    }

    pub fn authorize(
        &self,
        c: Command<'_>,
        selected: Option<&str>,
    ) -> Result<Action<'a>, &'static str> {
        let logs = self.agent.is_none_or(|a| a.logs);
        let resolve = |id: Option<&str>| {
            let id = id.or(selected).ok_or("instance_required")?;
            self.config
                .instances
                .iter()
                .find(|i| i.id == id && self.allowed(i))
                .ok_or("access_denied")
        };
        let data = match c {
            Command::Select(id) => return Ok(Action::Select(resolve(Some(id))?)),
            Command::Status(id) => return Ok(Action::Status(resolve(id)?)),
            Command::Logs(id, n) if logs => {
                let item = resolve(id)?;
                if self
                    .agent
                    .is_some_and(|a| !agent_allows(a, Permission::Logs, &item.id))
                {
                    return Err("access_denied");
                }
                return Ok(Action::Logs(item, n));
            }
            Command::Logs(..) => return Err("access_denied"),
            Command::List => json!({"instances":self.scope()}),
            Command::Permissions => {
                json!({"actor":self.actor(),"instances":self.scope(),"logs":logs,"readOnly":true,
                    "revision":self.revision(),"expiresAt":self.agent.map(|a|a.expires_at)})
            }
            Command::Capabilities => {
                json!({"protocol":1,"mode":"observe","transport":"unix","write":false,"logs":"events-only","shell":false})
            }
            Command::Help(filter) => {
                let cmds: Vec<_> = COMMANDS
                    .iter()
                    .filter(|(name, _, _)| {
                        (*name != "logs" || logs) && filter.is_none_or(|v| v == *name)
                    })
                    .map(|(_, usage, risk)| json!({"usage":usage,"risk":risk}))
                    .collect();
                if cmds.is_empty() {
                    return Err("command_not_allowed");
                }
                json!({"commands":cmds,"exit":"exit"})
            }
        };
        Ok(Action::Reply(data))
    }
}
