//! An explicit read is tied to one origin, pinned ID, login generation and UI request.
use super::*;

pub(super) fn advertised(d: &ServerDescriptor) -> bool {
    d.capabilities.iter().any(|c| c == "presentation")
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TextPresentation {
    display_name: String,
    announcements: Vec<TextAnnouncement>,
}
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TextAnnouncement {
    title: String,
    body: String,
    expires_at: Option<u64>,
}

#[derive(Default)]
pub(super) struct ReadState {
    current: Option<Arc<String>>,
    // The blocking pool can schedule cancel before the read starts.
    cancelled: VecDeque<String>,
}
impl ReadState {
    pub(super) fn cancel(&mut self, id: String) {
        if self.current.as_deref() == Some(&id) {
            self.current = None;
        }
        if self.cancelled.len() >= 128 {
            self.cancelled.pop_front();
        }
        self.cancelled.push_back(id);
    }
}

// Neither the lock nor a reference to the stored credential crosses a network wait.
fn active<'a>(
    entries: &'a mut HashMap<String, Entry>,
    source: &TrustedServerSource,
    generation: &str,
) -> Result<(&'a mut Credential, &'a mut ReadState), Failure> {
    let entry = entries
        .get_mut(&source.origin)
        .ok_or(Failure::Unauthorized)?;
    if entry.id != source.server_id {
        return Err(Failure::Identity);
    }
    entry.phase.expire();
    let Phase::Active {
        credential, read, ..
    } = &mut entry.phase
    else {
        return Err(Failure::Unauthorized);
    };
    if credential.presentation_generation.as_deref() != Some(generation) {
        return Err(Failure::Unauthorized);
    }
    Ok((credential, read))
}

pub(super) fn read(
    state: &AppState,
    source: &TrustedServerSource,
    generation: &str,
    request_id: String,
) -> Result<TextPresentation, Failure> {
    let origin = &source.origin;
    if !transport::allowed(origin)
        || launcher_core::normalize_discovery_origin(origin)
            .as_ref()
            .ok()
            != Some(origin)
    {
        return Err(Failure::Source);
    }
    if request_id.is_empty() || request_id.len() > 64 {
        return Err(Failure::Invalid);
    }
    trusted(state, source)?;
    let marker = Arc::new(request_id);
    let current = |slot: &ReadState| {
        slot.current
            .as_ref()
            .is_some_and(|v| Arc::ptr_eq(v, &marker))
    };
    let sessions = &state.guest_sessions;
    let _slot = sessions.permits.try_acquire().map_err(|_| Failure::Busy)?;
    {
        let mut entries = sessions.lock()?;
        let (_, read) = active(&mut entries, source, generation)?;
        if read.cancelled.contains(&marker) {
            return Err(Failure::Cancelled);
        }
        if read.current.is_some() {
            return Err(Failure::Busy);
        }
        read.current = Some(marker.clone());
    }
    let result = (|| {
        let d = fetch_descriptor(state, origin, Some(&source.server_id)).map_err(|e| {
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
        transport::presentation(
            #[cfg(test)]
            sessions.https.as_ref(),
            origin,
            || {
                trusted(state, source)?;
                let mut entries = sessions.lock()?;
                let (credential, read) = active(&mut entries, source, generation)?;
                if !current(read) {
                    return Err(Failure::Cancelled);
                }
                Ok(credential.authorization())
            },
        )
    })();
    trusted(state, source)?;
    let mut entries = sessions.lock()?;
    let (credential, read) =
        active(&mut entries, source, generation).map_err(|_| Failure::Cancelled)?;
    // A denial applies to this login even if its initiating view went away.
    // Never pass text to a cancelled view or clear a newer request's marker.
    let deliver = current(read);
    if deliver {
        read.current = None;
    }
    match result {
        Err(Failure::SessionExpired) => {
            // active() checked the current login generation under this same lock.
            // A 401 invalidates its bearer, even after the initiating view closes.
            entries.get_mut(origin).ok_or(Failure::Cancelled)?.phase = Phase::Expired;
            Err(Failure::SessionExpired)
        }
        Err(Failure::Unauthorized) => {
            credential.presentation_generation = None;
            Err(Failure::Unauthorized)
        }
        Err(e @ (Failure::Identity | Failure::Unavailable | Failure::Policy)) => {
            entries.remove(origin);
            Err(e)
        }
        _ if !deliver => Err(Failure::Cancelled),
        Err(e) => Err(e),
        Ok(data) => {
            let announcements = data
                .visible_announcements(now())
                .map(|a| TextAnnouncement {
                    title: a.title.clone(),
                    body: a.body.clone(),
                    expires_at: a.expires_at,
                })
                .collect();
            Ok(TextPresentation {
                display_name: data.display_name,
                announcements,
            })
        }
    }
}

#[tauri::command]
pub async fn guest_presentation(
    state: tauri::State<'_, AppState>,
    source: TrustedServerSource,
    generation: String,
    request_id: String,
) -> Result<TextPresentation, Failure> {
    let state = state.inner().clone();
    tauri::async_runtime::spawn_blocking(move || read(&state, &source, &generation, request_id))
        .await
        .map_err(|_| Failure::Network)?
}
