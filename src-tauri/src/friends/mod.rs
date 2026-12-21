mod lan;
pub(crate) mod mods;
mod native;
mod routing;
#[cfg(test)]
mod smoke;
mod terracotta;

use crate::AppState;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU32, Ordering},
};
use tauri::State;
use tokio::{
    sync::{oneshot, watch},
    task::JoinHandle,
};

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Engine {
    Auto,
    Dual,
    Terracotta,
    Iroh,
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "lowercase")]
pub(crate) enum Request {
    Host { engine: Engine, port: Option<u16> },
    Join { invite: String },
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RoomView {
    id: u32,
    // Stable for leaving the room. A fresh id per route invalidates any
    // in-flight mod approvals and launch requests for a previous connection.
    session_id: u32,
    engine: Engine,
    host: bool,
    phase: &'static str,
    message: String,
    invite: Option<String>,
    moss_invite: Option<String>,
    #[serde(skip)]
    manifest: Option<Arc<mods::Manifest>>,
    #[serde(skip)]
    downloads: launcher_core::CancelToken,
    address: Option<String>,
    members: Vec<String>,
    host_name: Option<String>,
    route: Option<&'static str>,
    rtt_ms: Option<u64>,
    ping_ms: Option<u64>,
    probes: u8,
    missed: u8,
    retries: u8,
    fallback: bool,
    #[serde(skip)]
    closed_by_host: bool,
}

type Updates = watch::Sender<RoomView>;

impl RoomView {
    fn connecting(engine: Engine, host: bool) -> Self {
        static NEXT_ID: AtomicU32 = AtomicU32::new(1);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        Self {
            id,
            session_id: id,
            engine,
            host,
            phase: "connecting",
            message: "正在准备联机…".into(),
            invite: None,
            moss_invite: None,
            manifest: None,
            downloads: launcher_core::CancelToken::new(),
            address: None,
            members: Vec::new(),
            host_name: None,
            route: None,
            rtt_ms: None,
            ping_ms: None,
            probes: 0,
            missed: 0,
            retries: 0,
            fallback: false,
            closed_by_host: false,
        }
    }
}

fn progress(updates: &Updates, message: &str) {
    updates.send_modify(|view| view.message = message.into());
}

struct Session {
    view: watch::Receiver<RoomView>,
    cancel: oneshot::Sender<()>,
    task: JoinHandle<()>,
}

#[derive(Default)]
pub(crate) struct Friends {
    active: Mutex<Option<Session>>,
    terracotta: Arc<tokio::sync::Mutex<Option<terracotta::Service>>>,
}

impl Friends {
    fn snapshot(&self) -> Option<RoomView> {
        let active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        active.as_ref().map(|session| session.view.borrow().clone())
    }

    pub(crate) fn game_address(&self, id: u32) -> Result<String, String> {
        self.snapshot()
            .filter(|view| view.id == id && view.phase == "ready" && !view.host)
            .and_then(|view| view.address)
            .ok_or_else(|| "联机已结束，请重新加入房间".into())
    }

    fn start(
        &self,
        request: Request,
        player: String,
        cache: PathBuf,
        manifest: Option<mods::Manifest>,
    ) -> Result<RoomView, String> {
        let player = player.trim().to_owned();
        if player.is_empty() || player.len() > 64 || player.chars().any(char::is_control) {
            return Err("请先选择有效的玩家昵称".into());
        }
        let (engine, invite, port) = match request {
            Request::Host { engine, port } => (engine, None, port),
            Request::Join { invite } => {
                let invite = invite.trim();
                let engine = if routing::dual(invite)?.is_some() {
                    Engine::Dual
                } else if invite.starts_with("MOSS-") {
                    native::validate(invite)?;
                    if invite.starts_with(native::TERRA_PREFIX) {
                        Engine::Terracotta
                    } else {
                        Engine::Iroh
                    }
                } else if terracotta::is_invite(invite) {
                    Engine::Terracotta
                } else {
                    return Err("请粘贴完整的陶瓦房间码或 Moss 邀请码".into());
                };
                (engine, Some(invite.to_owned()), None)
            }
        };
        let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
        if active.is_some() {
            return Err("请先退出当前联机".into());
        }
        let mut view = RoomView::connecting(engine, invite.is_none());
        view.manifest = manifest.map(Arc::new);
        let (updates, receiver) = watch::channel(view.clone());
        let (cancel, stopped) = oneshot::channel();
        let worker = Arc::clone(&self.terracotta);
        let task = tokio::spawn(async move {
            let routes = routing::Routes {
                updates: &updates,
                player: &player,
                cache,
                worker: &worker,
            };
            let result = if let Some(invite) = invite {
                routes.join(engine, &invite, stopped).await
            } else {
                routes.host(engine, port, stopped).await
            };
            updates.send_modify(|view| {
                view.downloads.cancel();
                view.manifest = None;
                view.moss_invite = None;
                view.phase = "ended";
                view.message = result.err().unwrap_or_else(|| "联机已结束".into());
                view.invite = None;
                view.address = None;
                view.members.clear();
                view.host_name = None;
                view.route = None;
                view.rtt_ms = None;
                view.ping_ms = None;
            });
        });
        *active = Some(Session {
            view: receiver,
            cancel,
            task,
        });
        Ok(view)
    }

    pub(crate) async fn stop(&self, id: Option<u32>) {
        let session = {
            let mut active = self.active.lock().unwrap_or_else(|e| e.into_inner());
            active.take_if(|session| {
                id.is_none_or(|id| {
                    let v = session.view.borrow();
                    v.session_id == id || v.id == id
                })
            })
        };
        if let Some(session) = session {
            session.view.borrow().downloads.cancel();
            let _ = session.cancel.send(());
            let _ = session.task.await;
        }
        if id.is_none() {
            self.terracotta.lock().await.take();
        }
    }
}

#[tauri::command]
pub(crate) async fn start_friend_room(
    state: State<'_, AppState>,
    request: Request,
    player: String,
) -> Result<RoomView, String> {
    let root = state.install_root.parent().ok_or("无法定位联机组件目录")?;
    let manifest = if matches!(request, Request::Host { .. }) {
        let state = state.inner().clone();
        Some(tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let running = state.active_launch()?.ok_or_else(|| anyhow::anyhow!(
                "没有正在运行的实例。请从 Moss 启动游戏，进入单人世界，按 Esc → 对局域网开放 → 创建局域网世界。"
            ))?;
            let instance = state.instance_by_id(&running.instance_id)?;
            let list = mods::Manifest::from_instance(&state, &instance)?;
            anyhow::ensure!(state.active_launch()?.is_some_and(|s| s.pid == running.pid && s.started_at == running.started_at), "游戏已退出，请重新启动后创建房间");
            Ok(list)
        }).await.map_err(|_| "无法读取游戏环境")?.map_err(|e| e.to_string())?)
    } else {
        None
    };
    state
        .friends
        .start(request, player, root.join("friends"), manifest)
}

#[tauri::command]
pub(crate) fn friend_room(state: State<'_, AppState>) -> Option<RoomView> {
    state.friends.snapshot()
}

#[tauri::command]
pub(crate) async fn leave_friend_room(state: State<'_, AppState>, id: u32) -> Result<(), String> {
    state.friends.stop(Some(id)).await;
    Ok(())
}
