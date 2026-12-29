//! Only summaries cross IPC. Each network operation owns a unique marker so
//! revoke, cancellation and re-confirmation cannot make a late reply current.
pub(crate) mod presentation;
pub(crate) mod releases;
#[cfg(test)]
mod tests;
mod transport;

use crate::{
    AppState,
    server_sources::{TrustedServerSource, trusted_server_id},
};
use mossbridge_protocol::v2::{EntryPolicy, ServerDescriptor};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard},
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::Semaphore;
use transport::Credential;

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(u64::MAX, |d| d.as_secs())
}

#[derive(Deserialize)]
#[serde(
    tag = "action",
    rename_all = "camelCase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Action {
    Status,
    Login {
        player_name: String,
        request_id: String,
    },
    Cancel {
        request_id: String,
    },
    CancelRelease {
        generation: String,
        request_id: String,
    },
    CancelRead {
        request_id: String,
    },
    Logout,
}

#[derive(Debug, Serialize)]
#[serde(
    tag = "status",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub enum Summary {
    SignedOut,
    SigningIn,
    SignedIn {
        player_name: String,
        expires_at: u64,
        #[serde(skip_serializing_if = "Option::is_none")]
        presentation_generation: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        release_generation: Option<String>,
    },
    Expired,
    SigningOut,
    LoggedOut,
    LogoutUnconfirmed,
}

#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Failure {
    Source,
    Identity,
    Unavailable,
    Policy,
    Name,
    Busy,
    Cancelled,
    Network,
    Rejected,
    Unauthorized,
    SessionExpired,
    NoRelease,
    StaleRelease,
    Instance,
    Ownership,
    Inspection,
    Invalid,
}

type Reply = Result<Summary, Failure>;
struct Entry {
    id: String,
    phase: Phase,
}
enum Phase {
    Login(String, Arc<()>),
    Active {
        request_id: String,
        player: String,
        credential: Box<Credential>,
        read: presentation::ReadState,
        preview: releases::Pending,
    },
    Expired,
    Logout(Arc<()>),
    Unconfirmed,
}
impl Phase {
    fn expire(&mut self) {
        if matches!(self, Self::Active {credential, ..} if credential.expired()) {
            *self = Self::Expired;
        }
    }
    fn summary(&self) -> Summary {
        match self {
            Self::Login(..) => Summary::SigningIn,
            Self::Active {
                player, credential, ..
            } => Summary::SignedIn {
                player_name: player.clone(),
                expires_at: credential.expires_at,
                presentation_generation: credential.presentation_generation.clone(),
                release_generation: credential.release_generation.clone(),
            },
            Self::Expired => Summary::Expired,
            Self::Logout(_) => Summary::SigningOut,
            Self::Unconfirmed => Summary::LogoutUnconfirmed,
        }
    }
}

pub(crate) struct Sessions {
    #[cfg(test)]
    https: Option<transport::TestHttps>,
    entries: Mutex<HashMap<String, Entry>>,
    // IPC tasks can start in a different order than they were sent. Keep a
    // bounded list of cancelled UI request IDs, including early cancellation.
    cancelled: Mutex<VecDeque<(TrustedServerSource, String)>>,
    permits: Semaphore,
}
impl Default for Sessions {
    fn default() -> Self {
        Self {
            #[cfg(test)]
            https: None,
            entries: Mutex::default(),
            cancelled: Mutex::default(),
            permits: Semaphore::new(transport::MAX_IN_FLIGHT),
        }
    }
}
impl Sessions {
    fn lock(&self) -> Result<MutexGuard<'_, HashMap<String, Entry>>, Failure> {
        self.entries.lock().map_err(|_| Failure::Source)
    }
    pub(crate) fn invalidate(&self, origin: &str) {
        if let Ok(mut entries) = self.lock() {
            entries.remove(origin);
        }
    }

    fn expire_at(self: &Arc<Self>, origin: String, deadline: Instant) {
        let sessions = Arc::downgrade(self);
        tauri::async_runtime::spawn(async move {
            tokio::time::sleep_until(deadline.into()).await;
            if let Some(sessions) = sessions.upgrade()
                && let Ok(mut entries) = sessions.lock()
                && let Some(entry) = entries.get_mut(&origin)
            {
                // A newer login at the same origin has its own expiry.
                entry.phase.expire();
            }
        });
    }
}

// A 401 belongs to the bearer, even if its original capability was withdrawn
// while the request was in flight. Never expire a subsequent login.
fn expire_login(entries: &mut HashMap<String, Entry>, origin: &str, login: &Arc<()>) -> Failure {
    if let Some(entry) = entries.get_mut(origin)
        && matches!(&entry.phase, Phase::Active { credential, .. } if Arc::ptr_eq(login, &credential.login))
    {
        entry.phase = Phase::Expired;
        Failure::SessionExpired
    } else {
        Failure::Cancelled
    }
}

fn policy(d: &ServerDescriptor) -> Result<(), Failure> {
    if !d.capabilities.iter().any(|c| c == "sessions") {
        return Err(Failure::Unavailable);
    }
    if !d.admission.is_some_and(|p| p.offline == EntryPolicy::Open) {
        return Err(Failure::Policy);
    }
    Ok(())
}

fn fetch_descriptor(
    _state: &AppState,
    origin: &str,
    expected: Option<&str>,
) -> anyhow::Result<ServerDescriptor> {
    #[cfg(test)]
    if let Some(https) = &_state.guest_sessions.https {
        return https.discover(origin, expected);
    }
    launcher_core::discover_server(origin, expected)
}

// Explicit detection and re-confirmation can also observe a revoked capability.
pub(crate) fn discover(
    state: &AppState,
    origin: &str,
    expected: Option<&str>,
) -> anyhow::Result<ServerDescriptor> {
    let result = fetch_descriptor(state, origin, expected);
    let invalidate = match &result {
        Ok(d) => policy(d).is_err(),
        Err(e) => !matches!(
            launcher_core::task_error_code(e),
            Some(launcher_core::TaskErrorCode::Network | launcher_core::TaskErrorCode::Timeout)
        ),
    };
    if let Ok(d) = &result
        && let Ok(mut entries) = state.guest_sessions.lock()
        && let Some(Entry {
            phase:
                Phase::Active {
                    credential,
                    preview,
                    ..
                },
            ..
        }) = entries.get_mut(origin)
    {
        if !presentation::advertised(d) {
            credential.presentation_generation = None;
        }
        if !releases::advertised(d) {
            credential.release_generation = None;
            preview.stop();
        }
    }
    if invalidate {
        state.guest_sessions.invalidate(origin);
    }
    result
}

fn trusted(state: &AppState, source: &TrustedServerSource) -> Result<(), Failure> {
    match trusted_server_id(state, &source.origin) {
        Ok(Some(saved)) if saved == source.server_id => Ok(()),
        Ok(Some(_)) => Err(Failure::Identity),
        _ => {
            state.guest_sessions.invalidate(&source.origin);
            Err(Failure::Source)
        }
    }
}

struct Operation<'a> {
    state: &'a AppState,
    source: &'a TrustedServerSource,
    marker: Arc<()>,
}
impl Operation<'_> {
    fn current(&self, entries: &HashMap<String, Entry>) -> bool {
        match entries.get(&self.source.origin).map(|e| &e.phase) {
            Some(Phase::Login(_, marker) | Phase::Logout(marker)) => {
                Arc::ptr_eq(marker, &self.marker)
            }
            _ => false,
        }
    }
    fn check(&self) -> Result<(), Failure> {
        trusted(self.state, self.source)?;
        let entries = self.state.guest_sessions.lock()?;
        if !self.current(&entries) {
            return Err(Failure::Cancelled);
        }
        Ok(())
    }
    fn verify(&self) -> Result<ServerDescriptor, Failure> {
        self.check()?;
        let discovery = fetch_descriptor(
            self.state,
            &self.source.origin,
            Some(&self.source.server_id),
        );
        let d = discovery.map_err(|e| {
            if e.is::<launcher_core::server_discovery::ServerIdentityMismatch>() {
                Failure::Identity
            } else {
                Failure::Network
            }
        })?;
        policy(&d)?;
        Ok(d)
    }
    fn login(&self, player: String) -> Reply {
        let result = (|| {
            let _slot = self
                .state
                .guest_sessions
                .permits
                .try_acquire()
                .map_err(|_| Failure::Busy)?;
            let descriptor = self.verify()?;
            let mut c = transport::login(
                #[cfg(test)]
                self.state.guest_sessions.https.as_ref(),
                &self.source.origin,
                &player,
                || self.check(),
            )?;
            if !releases::advertised(&descriptor) {
                c.release_generation = None;
            }
            if !presentation::advertised(&descriptor) {
                c.presentation_generation = None;
            }
            self.check()?;
            Ok(c)
        })();
        let mut entries = self.state.guest_sessions.lock()?;
        if !self.current(&entries) {
            return Err(result.err().unwrap_or(Failure::Cancelled));
        }
        let Some(Entry {
            phase: Phase::Login(request_id, _),
            ..
        }) = entries.remove(&self.source.origin)
        else {
            return Err(Failure::Cancelled);
        };
        let credential = result?;
        if credential.expired() {
            return Err(Failure::Invalid);
        }
        self.state
            .guest_sessions
            .expire_at(self.source.origin.clone(), credential.deadline);
        let phase = Phase::Active {
            request_id,
            player,
            credential: Box::new(credential),
            read: Default::default(),
            preview: Default::default(),
        };
        let status = phase.summary();
        entries.insert(
            self.source.origin.clone(),
            Entry {
                id: self.source.server_id.clone(),
                phase,
            },
        );
        Ok(status)
    }
    fn logout(&self, credential: Credential) -> Reply {
        let result = (|| {
            let _slot = self
                .state
                .guest_sessions
                .permits
                .try_acquire()
                .map_err(|_| Failure::Busy)?;
            self.verify()?;
            transport::logout(
                #[cfg(test)]
                self.state.guest_sessions.https.as_ref(),
                &self.source.origin,
                credential,
                || self.check(),
            )
        })();
        let mut entries = self.state.guest_sessions.lock()?;
        if self.current(&entries) {
            if result.is_ok() {
                entries.remove(&self.source.origin);
                return Ok(Summary::LoggedOut);
            }
            if let Some(e) = entries.get_mut(&self.source.origin) {
                e.phase = Phase::Unconfirmed;
            }
        }
        Ok(Summary::LogoutUnconfirmed)
    }
}

fn execute(state: &AppState, source: TrustedServerSource, action: Action) -> Reply {
    let origin = &source.origin;
    if launcher_core::normalize_discovery_origin(origin)
        .as_ref()
        .ok()
        != Some(origin)
        || !transport::allowed(origin)
    {
        return Err(Failure::Source);
    }
    // Never acquire the source lock while holding the session lock. Logout
    // detaches the credential even if the trust store can no longer be read.
    if matches!(action, Action::Status | Action::Login { .. }) {
        trusted(state, &source)?;
    }
    let op = Operation {
        state,
        source: &source,
        marker: Arc::new(()),
    };
    let mut entries = state.guest_sessions.lock()?;
    let mut phase = match entries.get_mut(origin) {
        Some(entry) if entry.id == source.server_id => {
            entry.phase.expire();
            Some(&mut entry.phase)
        }
        Some(_) => return Err(Failure::Identity),
        None => None,
    };
    match action {
        Action::Status => Ok(phase.map_or(Summary::SignedOut, |p| p.summary())),
        Action::CancelRelease {
            generation,
            request_id,
        } => {
            if let Some(Phase::Active {
                credential,
                preview,
                ..
            }) = phase.as_deref_mut()
                && credential.release_generation.as_ref() == Some(&generation)
            {
                preview.cancel(request_id)?;
            }
            Ok(phase.map_or(Summary::SignedOut, |p| p.summary()))
        }
        Action::CancelRead { request_id } => {
            if request_id.is_empty() || request_id.len() > 64 {
                return Err(Failure::Invalid);
            }
            if let Some(Phase::Active { read, .. }) = phase {
                read.cancel(request_id);
            }
            Ok(entries
                .get(origin)
                .map_or(Summary::SignedOut, |e| e.phase.summary()))
        }
        Action::Cancel { request_id } => {
            if request_id.is_empty() || request_id.len() > 64 {
                return Err(Failure::Invalid);
            }
            let mut cancelled = state
                .guest_sessions
                .cancelled
                .lock()
                .map_err(|_| Failure::Source)?;
            if cancelled.len() >= 128 {
                cancelled.pop_front();
            }
            if matches!(phase, Some(Phase::Login(id,_) | Phase::Active {request_id:id,..}) if *id == request_id)
            {
                entries.remove(origin);
            }
            cancelled.push_back((source.clone(), request_id));
            Ok(entries
                .get(origin)
                .map_or(Summary::SignedOut, |e| e.phase.summary()))
        }
        Action::Login {
            player_name,
            request_id,
        } => {
            if request_id.is_empty() || request_id.len() > 64 {
                return Err(Failure::Invalid);
            }
            if state
                .guest_sessions
                .cancelled
                .lock()
                .map_err(|_| Failure::Source)?
                .iter()
                .any(|(s, id)| s == &source && id == &request_id)
            {
                return Err(Failure::Cancelled);
            }
            if player_name.trim() != player_name
                || mossbridge_protocol::validate_player_name(&player_name).is_err()
            {
                return Err(Failure::Name);
            }
            if matches!(
                phase,
                Some(Phase::Active { .. } | Phase::Login(..) | Phase::Logout(_))
            ) {
                return Err(Failure::Busy);
            }
            entries.insert(
                origin.clone(),
                Entry {
                    id: source.server_id.clone(),
                    phase: Phase::Login(request_id, op.marker.clone()),
                },
            );
            drop(entries);
            op.login(player_name)
        }
        Action::Logout => {
            let Some(phase) = phase else {
                return Ok(Summary::SignedOut);
            };
            if matches!(phase, Phase::Login(..)) {
                entries.remove(origin);
                return Ok(Summary::LogoutUnconfirmed);
            }
            if !matches!(phase, Phase::Active { .. }) {
                return Ok(phase.summary());
            }
            let Phase::Active { credential, .. } =
                std::mem::replace(phase, Phase::Logout(op.marker.clone()))
            else {
                return Err(Failure::Cancelled);
            };
            drop(entries);
            op.logout(*credential)
        }
    }
}

#[tauri::command]
pub async fn guest_session(
    state: tauri::State<'_, AppState>,
    source: TrustedServerSource,
    request: Action,
) -> Reply {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || execute(&state, source, request))
        .await
        .map_err(|_| Failure::Network)?
}
