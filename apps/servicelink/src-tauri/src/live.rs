#[cfg(any(feature = "desktop", test))]
use std::sync::Arc;
// One bounded read-only session. IPC carries no endpoints or credential data.
use serde::Serialize;
use servicelink_core::{Event, Game, Reads, Status, Update};
use servicelink_identity::{Error, station};
use std::{
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
struct View {
    phase: &'static str,
    until: u64,
    measured: u64,
    reading: Option<std::sync::Arc<Reading>>,
}
#[derive(Serialize)]
struct Reading {
    status: Status,
    events: Vec<Event>,
}
fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
impl View {
    fn empty(phase: &'static str) -> Self {
        Self {
            phase,
            until: 0,
            measured: 0,
            reading: None,
        }
    }
    fn current(&self) -> Self {
        if self.until != 0 && self.until <= now() {
            Self::empty("expired")
        } else {
            self.clone()
        }
    }
}
struct Work {
    stop: AtomicBool,
    refresh: AtomicBool,
    #[cfg(feature = "desktop")]
    handle: Mutex<Option<thread::JoinHandle<()>>>,
    view: Mutex<View>,
}
impl Work {
    fn set(&self, v: View) {
        *self.view.lock().unwrap() = v;
    }
    fn view(&self) -> View {
        if self.stop.load(Ordering::Acquire) {
            return View::empty("offline");
        }
        self.view.lock().unwrap().current()
    }
    fn new() -> Self {
        Self {
            stop: false.into(),
            refresh: false.into(),
            #[cfg(feature = "desktop")]
            handle: Mutex::new(None),
            view: Mutex::new(View::empty("connecting")),
        }
    }
    fn run(&self, verify: bool) -> Result<(), Error> {
        if self.stop.load(Ordering::Acquire) {
            return Ok(());
        }
        let (mut id, mut session) = station::connect()?;
        let mut until = 0;
        let mut pending = None;
        let mut next = None;
        let mut rounds = 0;
        while !self.stop.load(Ordering::Acquire) {
            if let Some(d) = session.poll(&mut id)? {
                match session.accept(&mut id, d)? {
                    Update::Pending => self.set(View::empty("pending")),
                    Update::Approved {
                        actions: Reads::Both,
                        expires_at,
                    } => {
                        until = expires_at;
                        session.status(&mut id)?;
                    }
                    Update::Status(s) => {
                        pending = Some(s);
                        session.events(&mut id, 20)?;
                    }
                    Update::Events(events) => {
                        let status = pending.take().ok_or(Error::Mismatch)?;
                        if session.poll(&mut id)?.is_some() || until <= now() {
                            return Err(Error::Expired);
                        }
                        self.set(View {
                            phase: "live",
                            until,
                            measured: now(),
                            reading: Some(std::sync::Arc::new(Reading { status, events })),
                        });
                        rounds += 1;
                        if verify && rounds == 2 {
                            break;
                        }
                        next = Some(Instant::now());
                    }
                    _ => return Err(Error::Mismatch),
                }
            }
            if let Some(t) = next {
                let elapsed = t.elapsed();
                if rounds == 32 {
                    return Err(Error::Protocol(servicelink_core::Error::Limit));
                }
                if elapsed >= Duration::from_secs(15)
                    || (elapsed >= Duration::from_secs(2)
                        && self.refresh.swap(false, Ordering::AcqRel))
                {
                    next = None;
                    self.refresh.store(false, Ordering::Release);
                    session.status(&mut id)?;
                }
            }
            thread::park_timeout(Duration::from_millis(if next.is_some() { 150 } else { 20 }));
        }
        session.close();
        id.lock();
        Ok(())
    }
}
fn explain(e: Error) -> (&'static str, i32) {
    use servicelink_core::Error as Core;
    match e {
        Error::Busy => ("busy", 11),
        Error::Missing | Error::Unpaired => ("unpaired", 12),
        Error::Connection => ("connection", 13),
        Error::Protocol(Core::Expired) | Error::Expired => ("expired", 14),
        Error::Protocol(Core::Clock) | Error::Clock | Error::NotYetValid => ("clock", 15),
        Error::Protocol(Core::Binding | Core::Signing) | Error::Mismatch => ("mismatch", 16),
        Error::Protocol(Core::Limit) => ("limit", 17),
        Error::Protocol(Core::Denied | Core::Revoked | Core::Rejected) | Error::Revoked => {
            ("denied", 18)
        }
        Error::Protocol(_) => ("closed", 19),
        _ => ("storage", 20),
    }
}
pub fn check() -> i32 {
    let worker = Work::new();
    if let Err(e) = worker.run(true) {
        return explain(e).1;
    }
    let view = worker.view();
    let Some(r) = view.reading else { return 21 };
    if !matches!(r.status.game, Game::Reachable { .. }) || !r.status.player_http.healthy {
        return 22;
    }
    if r.events.is_empty() {
        return 23;
    }
    0
}
#[cfg(any(feature = "desktop", test))]
#[derive(Default)]
pub struct Panel(Mutex<Option<Arc<Work>>>);
#[cfg(any(feature = "desktop", test))]
impl Panel {
    #[cfg(feature = "desktop")]
    pub fn shutdown(&self) {
        self.stop();
        if let Some(w) = self.0.lock().unwrap().as_ref()
            && let Some(task) = w.handle.lock().unwrap().take()
        {
            let _ = task.join();
        }
    }
    fn stop(&self) {
        if let Some(w) = self.0.lock().unwrap().as_ref() {
            w.stop.store(true, Ordering::Release)
        }
    }
}
#[cfg(any(feature = "desktop", test))]
impl Drop for Panel {
    fn drop(&mut self) {
        self.stop()
    }
}
#[cfg(feature = "desktop")]
#[tauri::command]
pub fn connect(state: tauri::State<'_, Panel>) -> bool {
    let mut active = state.0.lock().unwrap();
    if active.as_ref().is_some_and(|w| {
        w.handle
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|h| !h.is_finished())
    }) {
        return false;
    }
    let w = Arc::new(Work::new());
    let job = w.clone();
    let Ok(task) = thread::Builder::new()
        .name("station".into())
        .spawn(move || {
            let phase = match job.run(false) {
                Ok(()) => "offline",
                Err(e) => explain(e).0,
            };
            job.set(View::empty(phase));
        })
    else {
        return false;
    };
    *w.handle.lock().unwrap() = Some(task);
    *active = Some(w);
    true
}
#[cfg(feature = "desktop")]
#[tauri::command]
pub fn disconnect(state: tauri::State<'_, Panel>) {
    state.stop()
}
#[cfg(feature = "desktop")]
#[tauri::command]
pub fn refresh(state: tauri::State<'_, Panel>) {
    if let Some(w) = state.0.lock().unwrap().as_ref() {
        w.refresh.store(true, Ordering::Release)
    }
}
#[cfg(feature = "desktop")]
#[tauri::command]
pub fn snapshot(state: tauri::State<'_, Panel>) -> serde_json::Value {
    let view = state
        .0
        .lock()
        .unwrap()
        .as_ref()
        .map_or_else(|| View::empty("offline"), |w| w.view());
    serde_json::to_value(view).unwrap_or_default()
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn expiration_hides_results() {
        let mut view = View::empty("live");
        view.until = now();
        view.measured = 1;
        let result = view.current();
        assert_eq!(result.phase, "expired");
        assert_eq!(result.measured, 0);
    }
    #[test]
    fn disconnected_work_cannot_repaint() {
        let w = Arc::new(Work::new());
        let p = Panel(Mutex::new(Some(w.clone())));
        p.stop();
        w.set(View::empty("pending"));
        assert_eq!(w.view().phase, "offline");
    }
}
