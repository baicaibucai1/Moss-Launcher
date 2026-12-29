//! An explicit comparison of one local target with a private active release.
use super::*;
use crate::server_sources::{ReleaseDiff, preview_root, release_diff};
use launcher_core::{CancelToken, ManagedFileStore, server_release::plan_server_release};
use mossbridge_protocol::{
    LoaderRef,
    v2::{
        ReleaseRef,
        release::{MAX_RELEASE_BYTES, ReleaseManifest},
        release_owner,
    },
};
use std::path::PathBuf;

pub(super) fn advertised(d: &ServerDescriptor) -> bool {
    d.capabilities.iter().any(|c| c == "releases")
}

#[derive(Default)]
pub(super) struct Pending {
    current: Option<(String, CancelToken)>,
    cancelled: VecDeque<String>,
}
impl Drop for Pending {
    fn drop(&mut self) {
        self.stop();
    }
}
impl Pending {
    pub(super) fn stop(&mut self) {
        if let Some((_, token)) = self.current.take() {
            token.cancel();
        }
    }
    pub(super) fn cancel(&mut self, id: String) -> Result<(), Failure> {
        if id.is_empty() || id.len() > 64 {
            return Err(Failure::Invalid);
        }
        if self.current.as_ref().is_some_and(|(key, _)| key == &id) {
            self.stop();
        }
        if self.cancelled.len() >= 128 {
            self.cancelled.pop_front();
        }
        self.cancelled.push_back(id);
        Ok(())
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Selection {
    pub(super) generation: String,
    pub(super) request_id: String,
    pub(super) channel: String,
    pub(super) instance_id: String,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Preview {
    channel: String,
    pack_version: String,
    minecraft: String,
    loader: Option<LoaderRef>,
    maintenance: bool,
    #[serde(flatten)]
    diff: ReleaseDiff,
}
#[derive(Serialize)]
pub struct Target {
    id: String,
    name: String,
}

#[tauri::command]
pub async fn release_targets(state: tauri::State<'_, AppState>) -> Result<Vec<Target>, Failure> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        use crate::instances::InstanceInstallState::{NeedsRepair, Ready};
        let list = state.list_instances().map_err(|_| Failure::Instance)?;
        Ok(list
            .instances
            .into_iter()
            .filter(|i| matches!(i.install_state, Ready | NeedsRepair))
            .map(|i| Target {
                id: i.id,
                name: i.name,
            })
            .collect())
    })
    .await
    .map_err(|_| Failure::Instance)?
}

// The protocol currently provides ReleaseRef but no channel envelope. Require
// all five keys, including explicit nulls, and reject positional encodings.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Channel {
    active: Option<ReleaseRef>,
    staged: Option<ReleaseRef>,
    running: Option<ReleaseRef>,
    maintenance: bool,
    observed_at: Option<u64>,
}
pub(super) fn parse(bytes: &[u8], name: &str) -> Result<(ReleaseRef, bool), Failure> {
    let shape: serde_json::Value = serde_json::from_slice(bytes).map_err(|_| Failure::Invalid)?;
    if shape.as_object().is_none_or(|o| o.len() != 5)
        || ["active", "staged", "running"].iter().any(|k| {
            let v = &shape[k];
            !v.is_null() && v.as_object().is_none_or(|o| o.len() != 2)
        })
    {
        return Err(Failure::Invalid);
    }
    let data: Channel = serde_json::from_slice(bytes).map_err(|_| Failure::Invalid)?;
    for r in [&data.active, &data.staged, &data.running]
        .into_iter()
        .flatten()
    {
        if r.validate().is_err() || r.channel != name {
            return Err(Failure::Invalid);
        }
    }
    let _ = data.observed_at;
    Ok((data.active.ok_or(Failure::NoRelease)?, data.maintenance))
}

struct Check<'a> {
    state: &'a AppState,
    source: &'a TrustedServerSource,
    selection: &'a Selection,
    cancel: CancelToken,
}
impl Check<'_> {
    fn active<'a>(
        &self,
        entries: &'a mut HashMap<String, Entry>,
    ) -> Result<(&'a mut Credential, &'a mut Pending), Failure> {
        let entry = entries
            .get_mut(&self.source.origin)
            .ok_or(Failure::Unauthorized)?;
        if entry.id != self.source.server_id {
            return Err(Failure::Identity);
        }
        entry.phase.expire();
        let Phase::Active {
            credential,
            preview,
            ..
        } = &mut entry.phase
        else {
            return Err(Failure::Unauthorized);
        };
        if credential.release_generation.as_ref() != Some(&self.selection.generation) {
            return Err(Failure::Unauthorized);
        }
        Ok((credential, preview))
    }
    fn authorize(&self) -> Result<reqwest::header::HeaderValue, Failure> {
        trusted(self.state, self.source)?;
        let mut entries = self.state.guest_sessions.lock()?;
        let (credential, _) = self.active(&mut entries)?;
        if self.cancel.is_cancelled() {
            return Err(Failure::Cancelled);
        }
        Ok(credential.authorization())
    }
    fn get(
        &self,
        target: &(PathBuf, String),
        path: &str,
        limit: usize,
    ) -> Result<Vec<u8>, Failure> {
        transport::private_get(
            #[cfg(test)]
            self.state.guest_sessions.https.as_ref(),
            &self.source.origin,
            path,
            limit,
            || {
                if &self.target()? != target {
                    return Err(Failure::Instance);
                }
                self.authorize()
            },
        )
        .map(|(bytes, _)| bytes)
    }
    fn channel(&self, target: &(PathBuf, String)) -> Result<(ReleaseRef, bool), Failure> {
        let name = &self.selection.channel;
        parse(
            &self.get(target, &format!("/v2/channels/{name}"), 16 * 1024)?,
            name,
        )
    }
    fn target(&self) -> Result<(PathBuf, String), Failure> {
        let root =
            preview_root(self.state, &self.selection.instance_id).map_err(|_| Failure::Instance)?;
        let active = self
            .state
            .instances
            .read()
            .map_err(|_| Failure::Instance)?
            .active()
            .map_err(|_| Failure::Instance)?;
        Ok((root, active.id))
    }
    fn run(&self) -> Result<Preview, Failure> {
        let target = self.target()?;
        self.authorize()?;
        let d = fetch_descriptor(
            self.state,
            &self.source.origin,
            Some(&self.source.server_id),
        )
        .map_err(|e| {
            if e.is::<launcher_core::server_discovery::ServerIdentityMismatch>() {
                Failure::Identity
            } else {
                Failure::Network
            }
        })?;
        policy(&d)?;
        if !advertised(&d) {
            return Err(Failure::Unauthorized);
        }
        let (reference, _) = self.channel(&target)?;
        let bytes = self
            .get(
                &target,
                &format!("/v2/releases/{}", reference.revision),
                MAX_RELEASE_BYTES,
            )
            .map_err(stale)?;
        self.authorize()?;
        ReleaseManifest::verify(&bytes, &self.source.server_id, &reference)
            .map_err(|_| Failure::Invalid)?;
        if self.target()? != target {
            return Err(Failure::Instance);
        }
        let store = ManagedFileStore::snapshot(&target.0).map_err(|_| Failure::Ownership)?;
        let plan = plan_server_release(
            &self.source.server_id,
            &reference,
            &bytes,
            &target.0,
            &store,
            Some(&self.cancel),
        )
        .map_err(|_| Failure::Inspection)?;
        let (latest, maintenance) = self.channel(&target).map_err(stale)?;
        if latest != reference {
            return Err(Failure::StaleRelease);
        }
        let result = Preview {
            channel: reference.channel,
            pack_version: plan.manifest.pack_version.clone(),
            minecraft: plan.manifest.minecraft.clone(),
            loader: plan.manifest.loader.clone(),
            maintenance,
            diff: release_diff(plan, true),
        };
        let auth = self.authorize()?;
        let token = auth
            .to_str()
            .ok()
            .and_then(|v| v.strip_prefix("Bearer "))
            .ok_or(Failure::Invalid)?;
        if serde_json::to_string(&result)
            .map_err(|_| Failure::Invalid)?
            .contains(token)
        {
            return Err(Failure::Invalid);
        }
        if self.target()? != target {
            return Err(Failure::Instance);
        }
        Ok(result)
    }
}
fn stale(e: Failure) -> Failure {
    if e == Failure::NoRelease {
        Failure::StaleRelease
    } else {
        e
    }
}

pub(super) fn preview(
    state: &AppState,
    source: &TrustedServerSource,
    selection: &Selection,
) -> Result<Preview, Failure> {
    let origin = &source.origin;
    if !transport::allowed(origin)
        || launcher_core::normalize_discovery_origin(origin)
            .ok()
            .as_ref()
            != Some(origin)
    {
        return Err(Failure::Source);
    }
    if selection.request_id.is_empty()
        || selection.request_id.len() > 64
        || selection.instance_id.is_empty()
        || release_owner(&source.server_id, &selection.channel).is_err()
    {
        return Err(Failure::Invalid);
    }
    trusted(state, source)?;
    let sessions = &state.guest_sessions;
    let _slot = sessions.permits.try_acquire().map_err(|_| Failure::Busy)?;
    let check = Check {
        state,
        source,
        selection,
        cancel: CancelToken::new(),
    };
    let login = {
        let mut entries = sessions.lock()?;
        let (credential, pending) = check.active(&mut entries)?;
        if pending.cancelled.contains(&selection.request_id) {
            return Err(Failure::Cancelled);
        }
        if pending.current.is_some() {
            return Err(Failure::Busy);
        }
        pending.current = Some((selection.request_id.clone(), check.cancel.clone()));
        credential.login.clone()
    };
    let result = check.run();
    trusted(state, source)?;
    let mut entries = sessions.lock()?;
    if matches!(result, Err(Failure::SessionExpired)) {
        return Err(expire_login(&mut entries, origin, &login));
    }
    let (credential, pending) = check.active(&mut entries).map_err(|_| Failure::Cancelled)?;
    let deliver = !check.cancel.is_cancelled();
    if deliver {
        pending.current = None;
    }
    match result {
        Err(Failure::Unauthorized) => {
            credential.release_generation = None;
            pending.stop();
            Err(Failure::Unauthorized)
        }
        Err(e @ (Failure::Identity | Failure::Unavailable | Failure::Policy)) => {
            entries.remove(origin);
            Err(e)
        }
        _ if !deliver => Err(Failure::Cancelled),
        other => other,
    }
}

#[tauri::command]
pub async fn preview_guest_release(
    state: tauri::State<'_, AppState>,
    source: TrustedServerSource,
    selection: Selection,
) -> Result<Preview, Failure> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || preview(&state, &source, &selection))
        .await
        .map_err(|_| Failure::Inspection)?
}
