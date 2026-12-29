//! An opt-in, synthetic player service. No V1 state, file serving or project configuration.
mod http;
mod releases;
#[cfg(test)]
mod tests;

use super::{dispatch_connections, is_link_or_reparse, open_no_follow};
use anyhow::{Result, ensure};
use mossbridge_protocol::v2::presentation::{
    MAX_PRESENTATION_BYTES, Presentation, parse_presentation,
};
use mossbridge_protocol::{
    v2::{AdmissionPolicy, EntryPolicy, ServerDescriptor, validate_server_id},
    validate_player_name,
};
use mossbridge_server_core::{
    admission::{self, AdmissionFacts, Identity},
    discovery,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashSet, VecDeque},
    fs,
    io::{Read, Write},
    net::{Ipv4Addr, TcpListener},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

pub(crate) const FLAG: &str = "--experimental-guest-sessions";
const FILE: &str = "guest-policy.json";
const CONTENT: &str = "presentation.json";
const READ: &str = "presentation:read";
const MAX_CONNECTIONS: usize = 8;
const MAX_ACTIVE: usize = 32;
const RATE_LIMIT: usize = 128;
const WINDOW: Duration = Duration::from_secs(10);
const MAX_POLICY: u64 = 16 * 1024;
const ADMISSION: AdmissionPolicy = AdmissionPolicy {
    offline: EntryPolicy::Open,
    official: EntryPolicy::Disabled,
};

struct Options {
    dir: PathBuf,
    id: String,
    port: u16,
}
fn parse(args: &[String]) -> Result<Options> {
    ensure!(
        args.len() == 8,
        "guest experiment requires only a temporary directory, --server-id, --bind 127.0.0.1 and --port"
    );
    let (mut dir, mut id, mut port, mut local) = (None, None, None, false);
    for pair in args.as_chunks::<2>().0 {
        let value = &pair[1];
        match pair[0].as_str() {
            FLAG => dir = Some(PathBuf::from(value)),
            "--server-id" => {
                validate_server_id(value)?;
                id = Some(value.clone());
            }
            "--bind" if value == "127.0.0.1" => local = true,
            "--port" => port = Some(value.parse::<u16>()?),
            _ => anyhow::bail!("invalid guest experiment options"),
        }
    }
    match (dir, id, port, local) {
        (Some(dir), Some(id), Some(port), true) => Ok(Options { dir, id, port }),
        _ => anyhow::bail!("missing or repeated guest experiment option"),
    }
}

#[derive(Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Policy {
    #[serde(default)]
    releases: Vec<releases::Channel>,
    #[serde(default)]
    presentation: bool,
    #[serde(skip)]
    content: Option<Presentation>,
    server_id: String,
    reserved_names: Vec<String>,
    restricted_names: Vec<String>,
    #[serde(default = "default_ttl")]
    ttl_seconds: u64,
}
fn default_ttl() -> u64 {
    600
}

fn valid_name(name: &str) -> bool {
    name.trim() == name && validate_player_name(name).is_ok()
}

fn read_file(path: &Path, limit: u64) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if is_link_or_reparse(&meta) || !meta.is_file() || meta.len() > limit {
        return None;
    }
    let file = open_no_follow(path).ok()?;
    let meta = file.metadata().ok()?;
    if is_link_or_reparse(&meta) || !meta.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(limit + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= limit).then_some(bytes)
}

impl Policy {
    // The complete synthetic name registry is mandatory. A V1 store, an extra
    // file, a changed registry or an unreadable directory makes it unavailable.
    fn read(dir: &Path, id: &str) -> Option<Self> {
        if !dir.is_absolute()
            || dir.parent()? != std::env::temp_dir()
            || !dir.file_name()?.to_str()?.starts_with("moss-guest-")
            || is_link_or_reparse(&fs::symlink_metadata(dir).ok()?)
            || fs::canonicalize(dir).ok()?.parent()?
                != fs::canonicalize(std::env::temp_dir()).ok()?
        {
            return None;
        }
        let mut files = fs::read_dir(dir).ok()?;
        let mut names = HashSet::new();
        for entry in files.by_ref().take(4) {
            names.insert(entry.ok()?.file_name().into_string().ok()?);
        }
        if !names.remove(FILE) || files.next().is_some() {
            return None;
        }
        let bytes = read_file(&dir.join(FILE), MAX_POLICY)?;
        if bytes.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{') {
            return None;
        }
        let mut policy: Self = serde_json::from_slice(&bytes).ok()?;
        if policy.presentation {
            if !names.remove(CONTENT) {
                return None;
            }
            let data = read_file(&dir.join(CONTENT), MAX_PRESENTATION_BYTES as u64)?;
            policy.content = Some(parse_presentation(&data).ok()?);
        }
        releases::validate_slots(&policy, &mut names)?;
        if !names.is_empty() {
            return None;
        }
        let mut seen = HashSet::new();
        if policy.server_id != id
            || !(1..=600).contains(&policy.ttl_seconds)
            || !policy
                .reserved_names
                .iter()
                .chain(&policy.restricted_names)
                .all(|name| valid_name(name) && seen.insert(name.to_ascii_lowercase()))
        {
            return None;
        }
        Some(policy)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Error {
    Invalid,
    TooLarge,
    Unauthorized,
    Denied,
    Missing,
    Method(&'static str),
    Conflict,
    Limited,
    Unavailable,
}

struct Session {
    name: String,
    digest: [u8; 32],
    presentation_owner: Option<String>,
    release_grants: Vec<(String, String)>,
    expires_at: u64,
    deadline: Instant,
}

// Only the one outgoing response holds the plaintext token. No Debug impl.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Issued {
    session_token: String,
    subject_id: String,
    expires_at: u64,
    scopes: Vec<&'static str>,
}

struct Service {
    dir: PathBuf,
    descriptor: ServerDescriptor,
    policy: Policy,
    requests: Mutex<VecDeque<Instant>>,
    sessions: Mutex<Vec<Session>>,
}

impl Service {
    fn load(dir: PathBuf, id: &str) -> Result<Self> {
        let Some(policy) = Policy::read(&dir, id) else {
            anyhow::bail!("isolated guest policy unavailable");
        };
        getrandom::fill(&mut [0; 1]).map_err(|_| anyhow::anyhow!("random source unavailable"))?;
        let mut descriptor =
            discovery::descriptor(id, "Moss Guest Loopback", "game.invalid:25565")?;
        descriptor.capabilities.push("sessions".into());
        if policy.content.is_some() {
            descriptor.capabilities.push("presentation".into());
        }
        for (slot, channel) in policy.releases.iter().enumerate() {
            releases::load(&dir, id, slot, channel)
                .ok_or_else(|| anyhow::anyhow!("invalid synthetic release"))?;
        }
        if policy.releases.iter().any(|c| c.guest_visible) {
            descriptor.capabilities.push("releases".into());
        }
        descriptor.admission = Some(ADMISSION);
        descriptor.validate()?;
        Ok(Self {
            dir,
            descriptor,
            policy,
            requests: Mutex::default(),
            sessions: Mutex::default(),
        })
    }
    fn available(&self) -> Result<(), Error> {
        if self.sessions.is_poisoned()
            || Policy::read(&self.dir, &self.descriptor.server_id).as_ref() != Some(&self.policy)
        {
            return Err(Error::Unavailable);
        }
        Ok(())
    }
    fn ready(&self) -> Result<(), Error> {
        self.available()?;
        for (slot, channel) in self.policy.releases.iter().enumerate() {
            releases::load(&self.dir, &self.descriptor.server_id, slot, channel)
                .ok_or(Error::Unavailable)?;
        }
        Ok(())
    }
    fn rate(&self) -> Result<(), Error> {
        let mut requests = self.requests.lock().map_err(|_| Error::Unavailable)?;
        let now = Instant::now();
        while requests
            .front()
            .is_some_and(|t| now.duration_since(*t) >= WINDOW)
        {
            requests.pop_front();
        }
        if requests.len() >= RATE_LIMIT {
            return Err(Error::Limited);
        }
        requests.push_back(now);
        Ok(())
    }
    fn with_active<T>(
        &self,
        apply: impl FnOnce(&mut Vec<Session>, u64, Instant) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let mut sessions = self.sessions.lock().map_err(|_| Error::Unavailable)?;
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| Error::Unavailable)?
            .as_secs();
        let instant = Instant::now();
        sessions.retain(|s| s.expires_at > now && s.deadline > instant);
        apply(&mut sessions, now, instant)
    }
    fn login(&self, player: &str) -> Result<Issued, Error> {
        if !valid_name(player) {
            return Err(Error::Invalid);
        }
        self.ready()?;
        let matches = |n: &String| n.eq_ignore_ascii_case(player);
        admission::decide(
            ADMISSION,
            AdmissionFacts {
                identity: Identity::Guest,
                banned: self.policy.restricted_names.iter().any(matches),
                name_reserved_by_other: self.policy.reserved_names.iter().any(matches),
                invited: false,
                allowlisted: false,
            },
        )
        .map_err(|_| Error::Denied)?;
        let mut token = [0; 32];
        let mut subject = [0; 16];
        getrandom::fill(&mut token).map_err(|_| Error::Unavailable)?;
        getrandom::fill(&mut subject).map_err(|_| Error::Unavailable)?;
        let session_token = hex::encode(token);
        let digest = Sha256::digest(session_token.as_bytes()).into();
        self.with_active(|sessions, now, instant| {
            if sessions.iter().any(|s| s.name.eq_ignore_ascii_case(player)) {
                return Err(Error::Conflict);
            }
            if sessions.len() >= MAX_ACTIVE {
                return Err(Error::Limited);
            }
            let expires_at = now + self.policy.ttl_seconds;
            let release_grants: Vec<_> = self
                .policy
                .releases
                .iter()
                .filter(|c| c.guest_visible)
                .map(|c| (self.policy.server_id.clone(), c.channel.clone()))
                .collect();
            let mut scopes = Vec::new();
            if self.policy.content.is_some() {
                scopes.push(READ);
            }
            if !release_grants.is_empty() {
                scopes.push("release:read");
            }
            sessions.push(Session {
                release_grants,
                name: player.to_ascii_lowercase(),
                digest,
                presentation_owner: self
                    .policy
                    .content
                    .as_ref()
                    .map(|_| self.policy.server_id.clone()),
                expires_at,
                deadline: instant + Duration::from_secs(self.policy.ttl_seconds),
            });
            Ok(Issued {
                session_token,
                subject_id: format!("guest:{}", hex::encode(subject)),
                expires_at,
                scopes,
            })
        })
    }
    fn token_digest(token: &str) -> Result<[u8; 32], Error> {
        if token.len() != 64
            || !token
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
        {
            return Err(Error::Unauthorized);
        }
        Ok(Sha256::digest(token.as_bytes()).into())
    }
    fn presentation(&self, token: &str) -> Result<Vec<u8>, Error> {
        let digest = Self::token_digest(token)?;
        self.available()?;
        self.with_active(|sessions, now, _| {
            let session = sessions
                .iter()
                .find(|s| super::constant_time_eq(&s.digest, &digest))
                .ok_or(Error::Unauthorized)?;
            if session.presentation_owner.as_deref() != Some(&self.descriptor.server_id) {
                return Err(Error::Denied);
            }
            let mut content = self.policy.content.clone().ok_or(Error::Denied)?;
            content.announcements.retain(|a| a.is_visible_at(now));
            content.encode().map_err(|_| Error::Unavailable)
        })
    }
    fn logout(&self, token: &str) -> Result<(), Error> {
        let digest = Self::token_digest(token)?;
        self.with_active(|sessions, _, _| {
            let index = sessions
                .iter()
                .position(|s| super::constant_time_eq(&s.digest, &digest))
                .ok_or(Error::Unauthorized)?;
            sessions.swap_remove(index);
            Ok(())
        })
    }
}

pub(crate) fn run(args: &[String]) -> Result<()> {
    let options = parse(args)?;
    ensure!(
        std::env::var_os("MOSSBRIDGE_ACCESS_KEY").is_none(),
        "guest experiment excludes V1 configuration"
    );
    let service = Service::load(options.dir, &options.id)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, options.port))?;
    println!("guest loopback http://{}", listener.local_addr()?);
    std::io::stdout().flush()?;
    dispatch_connections(
        listener,
        Default::default(),
        MAX_CONNECTIONS,
        move |stream| {
            // Never print private request, serialization or socket errors.
            let _ = http::handle(stream, &service);
        },
    )
}
