use super::*;
use std::time::Duration;
use tokio::time::{sleep, timeout};

const DUAL: &str = "MOSS-A-1-";
type Result<T = ()> = std::result::Result<T, String>;

pub(super) fn dual(code: &str) -> Result<Option<(&str, &str)>> {
    let Some(body) = code.strip_prefix(DUAL) else {
        return Ok(None);
    };
    let invalid = "双通道邀请不完整，请重新复制";
    let (primary, backup) = body.split_once('~').ok_or(invalid)?;
    if !primary.starts_with("MOSS-2-") || !terracotta::is_invite(backup) {
        return Err(invalid.into());
    }
    native::validate(primary)?;
    Ok(Some((primary, backup)))
}

pub(super) struct Routes<'a> {
    pub updates: &'a Updates,
    pub player: &'a str,
    pub cache: PathBuf,
    pub worker: &'a tokio::sync::Mutex<Option<terracotta::Service>>,
}

fn combine(a: &RoomView, b: &RoomView) -> RoomView {
    let use_primary = a.phase == "ready" && (a.invite.is_some() || b.phase != "ready");
    let mut merged = if use_primary { a.clone() } else { b.clone() };
    merged.engine = if use_primary {
        Engine::Iroh
    } else {
        Engine::Terracotta
    };
    merged.fallback = a.phase == "ended" && b.phase == "ready";
    merged.moss_invite = None;
    if let (Some(primary), Some(backup)) = (&a.invite, &b.invite) {
        merged.engine = Engine::Dual;
        merged.invite = Some(backup.clone());
        merged.moss_invite = Some(format!("{DUAL}{primary}~{backup}"));
        merged.message = "双通道已就绪，Moss 好友可自动切换线路。".into();
    } else if merged.phase == "ready" {
        merged.message = if a.phase == "ended" || b.phase == "ended" {
            "仅一条线路可用，请复制下方单通道邀请。"
        } else if a.phase == "ready" && a.invite.is_none() {
            "Iroh 邀请暂不可用或已过期，已保留可用通道。"
        } else {
            "另一条线路正在准备，可先使用单通道邀请。"
        }
        .into();
    } else if a.phase == "ended" && b.phase == "ended" {
        merged.message = format!("{} · {}", a.message, b.message);
    } else if b.phase == "ended" {
        merged = a.clone();
    }
    // Expiry prevents new guests but does not disconnect current players.
    if a.phase == "ready" && b.phase == "ready" {
        for name in if use_primary { &b.members } else { &a.members } {
            if !merged.members.contains(name) {
                merged.members.push(name.clone());
            }
        }
    }
    merged
}

impl Routes<'_> {
    async fn terra(
        &self,
        updates: &Updates,
        invite: Option<&str>,
        stop: oneshot::Receiver<()>,
    ) -> Result {
        terracotta::run(
            updates,
            self.player,
            invite,
            self.cache.clone(),
            self.worker,
            stop,
        )
        .await
    }

    pub async fn host(
        &self,
        engine: Engine,
        port: Option<u16>,
        mut stop: oneshot::Receiver<()>,
    ) -> Result {
        if engine == Engine::Terracotta {
            return self.terra(self.updates, None, stop).await;
        }
        // Terracotta discovers the advertised game independently. Only allow
        // automatic selection with a single confirmed local LAN world.
        if port.is_some() && engine != Engine::Iroh {
            return Err("手动指定端口时请选择 Moss 联机".into());
        }
        let world = tokio::select! {
            _ = &mut stop => return Ok(()),
            p = lan::game_port(self.updates, port) => p?,
        };
        // Keep the original port under observation even if the primary path
        // fails. Cancel both children and let the worker reset before returning.
        let (cancel, closed) = oneshot::channel();
        let room = self.host_world(engine, world, closed);
        tokio::pin!(room);
        let world_closed = tokio::select! {
            _ = stop => false,
            r = &mut room => return r,
            _ = wait_for_world_close(world) => true,
        };
        let _ = cancel.send(());
        let _ = room.await;
        if world_closed {
            return Err("本机世界已关闭或停止响应，联机已结束".into());
        }
        Ok(())
    }

    async fn host_world(
        &self,
        engine: Engine,
        world: u16,
        mut stop: oneshot::Receiver<()>,
    ) -> Result {
        if engine == Engine::Dual {
            return self.both(world, stop).await;
        }
        if engine == Engine::Iroh {
            return native::run(self.updates, self.player, None, Some(world), stop).await;
        }
        self.updates.send_modify(|v| v.engine = Engine::Iroh);
        let (cancel, closed) = oneshot::channel();
        let primary = native::run(self.updates, self.player, None, Some(world), closed);
        tokio::pin!(primary);
        let failure = tokio::select! {
            _ = &mut stop => {
                let _ = cancel.send(());
                return primary.await;
            },
            result = &mut primary => result,
        };
        if failure.is_ok()
            || self.updates.borrow().phase == "ready"
            || !cfg!(all(windows, target_arch = "x86_64"))
        {
            return failure;
        }
        // Never replace an already published invitation or a different world.
        let same = tokio::select! {
            _ = &mut stop => return Ok(()),
            p = lan::game_port(self.updates, None) => p?,
        };
        if same != world {
            return Err("开放的世界已变化，请重新开房".into());
        }
        self.updates.send_modify(|v| {
            v.engine = Engine::Terracotta;
            v.fallback = true;
            v.message = "Iroh 暂不可用，正在尝试陶瓦…".into();
        });
        self.terra(self.updates, None, stop).await
    }

    async fn both(&self, world: u16, mut stop: oneshot::Receiver<()>) -> Result {
        let mut initial = self.updates.borrow().clone();
        let (b, mut second) = watch::channel(initial.clone());
        initial.engine = Engine::Iroh;
        let (a, mut first) = watch::channel(initial);
        let (cancel_a, closed_a) = oneshot::channel();
        let (cancel_b, closed_b) = oneshot::channel();
        let direct = native::run(&a, self.player, None, Some(world), closed_a);
        let terra = self.terra(&b, None, closed_b);
        tokio::pin!(direct, terra);
        let (mut done_a, mut done_b) = (false, false);
        let end = |tx: &Updates, r: Result| {
            tx.send_modify(|v| {
                v.phase = "ended";
                v.message = r.err().unwrap_or_else(|| "线路已关闭".into());
                v.invite = None;
                v.members.clear();
            })
        };
        loop {
            tokio::select! {
                biased;
                _ = &mut stop => break,
                r = &mut direct, if !done_a => {
                    done_a = true;
                    end(&a, r);
                }
                r = &mut terra, if !done_b => {
                    done_b = true;
                    end(&b, r);
                }
                _ = first.changed() => {}
                _ = second.changed() => {}
            }
            let view = combine(&first.borrow_and_update(), &second.borrow_and_update());
            if done_a && done_b {
                return Err(view.message);
            }
            self.updates.send_replace(view);
        }
        let _ = cancel_a.send(());
        let _ = cancel_b.send(());
        tokio::join!(
            async {
                if !done_a {
                    let _ = direct.await;
                }
            },
            async {
                if !done_b {
                    let _ = terra.await;
                }
            }
        );
        Ok(())
    }

    pub async fn join(&self, engine: Engine, invite: &str, stop: oneshot::Receiver<()>) -> Result {
        self.join_with(
            engine,
            invite,
            stop,
            |route, updates: Updates, code: String, closed| async move {
                if route == Engine::Terracotta {
                    self.terra(&updates, Some(&code), closed).await
                } else {
                    native::run(&updates, self.player, Some(&code), None, closed).await
                }
            },
        )
        .await
    }

    async fn join_with<F: Future<Output = Result>>(
        &self,
        engine: Engine,
        invite: &str,
        mut stop: oneshot::Receiver<()>,
        run: impl Fn(Engine, Updates, String, oneshot::Receiver<()>) -> F,
    ) -> Result {
        let (mut code, mut backup) = dual(invite)?.map_or((invite, None), |(a, b)| (a, Some(b)));
        let mut route = if engine == Engine::Dual {
            Engine::Iroh
        } else {
            engine
        };
        let mut retries = 0;
        let mut fallback = false;
        loop {
            let mut state = RoomView::connecting(route, false);
            state.session_id = self.updates.borrow().session_id;
            if retries == 0 && !fallback {
                state.id = state.session_id;
            }
            state.retries = retries;
            state.fallback = fallback;
            self.updates.send_modify(|v| {
                v.downloads.cancel();
                *v = state.clone();
            });
            let (updates, mut receiver) = watch::channel(state);
            let (cancel, closed) = oneshot::channel();
            let attempt = run(route, updates.clone(), code.to_string(), closed);
            tokio::pin!(attempt);
            let watch = monitor(
                self.updates,
                &mut receiver,
                lan::latency,
                Duration::from_secs(6),
            );
            tokio::pin!(watch);
            let mut connected = false;
            let mut view = self.updates.subscribe();
            let limit = if backup.is_some() || (retries > 0 && route == Engine::Iroh) {
                12
            } else {
                180
            };
            let deadline = sleep(Duration::from_secs(limit));
            tokio::pin!(deadline);
            let error = loop {
                tokio::select! {
                    biased;
                    _ = &mut stop => {
                        let _ = cancel.send(());
                        let _ = attempt.await;
                        return Ok(());
                    },
                    result = &mut attempt => break result.err().unwrap_or_else(|| "联机已结束".into()),
                    result = &mut watch => {
                        let _ = cancel.send(());
                        let _ = attempt.await;
                        break result;
                    },
                    _ = view.changed() => {
                        connected |= view.borrow_and_update().phase == "ready";
                    }
                    _ = &mut deadline, if !connected => {
                        let _ = cancel.send(());
                        let _ = attempt.await;
                        break "连接房主超时".into();
                    }
                }
            };
            let closed_by_host = updates.borrow().closed_by_host;
            let was_ready = connected || self.updates.borrow().phase == "ready";
            self.updates.send_modify(|v| {
                v.downloads.cancel();
                v.address = None;
                v.manifest = None;
                v.phase = "connecting";
                v.members.clear();
                v.route = None;
                v.rtt_ms = None;
                v.ping_ms = None;
            });
            if closed_by_host {
                return Err(error);
            }
            if let Some(next) = backup.take() {
                code = next;
                route = Engine::Terracotta;
                fallback = true;
            } else if (was_ready || retries > 0) && route == Engine::Iroh && retries < 2 {
                retries += 1;
                progress(self.updates, &format!("连接中断，正在重连（{retries}/2）…"));
                tokio::select! {
                    _ = &mut stop => return Ok(()),
                    _ = sleep(Duration::from_secs(retries.into())) => {}
                }
            } else {
                return Err(error);
            }
        }
    }
}

async fn wait_for_world_close(port: u16) {
    // Allow one missed status reply while the integrated server is busy.
    let mut missed = false;
    loop {
        sleep(Duration::from_secs(5)).await;
        let online = lan::world_exists(port).await;
        if missed && !online {
            return;
        }
        missed = !online;
    }
}

// A listening local port alone does not prove a usable route. Probe Minecraft
// through the tunnel before handing the address to the game, then sample it.
pub(super) async fn monitor(
    out: &Updates,
    rx: &mut watch::Receiver<RoomView>,
    probe: impl AsyncFn(u16) -> Option<u64>,
    delay: Duration,
) -> String {
    let mut samples = std::collections::VecDeque::<bool>::new();
    let mut last = None;
    let mut misses = 0;
    let mut next = tokio::time::Instant::now();
    let mut address = None;
    loop {
        let mut view = rx.borrow_and_update().clone();
        if view.address != address {
            address = view.address.clone();
            last = None;
            misses = 0;
            samples.clear();
            next = tokio::time::Instant::now();
        }
        if let Some(addr) = &address {
            let Ok((host, port)) = launcher_core::parse_server_address(addr) else {
                return "无效的游戏地址".into();
            };
            if host != "127.0.0.1" || port < 1024 {
                return "无效的游戏地址".into();
            }
            if last.is_none() {
                view.phase = "connecting";
                view.address = None;
                view.message = "正在验证世界是否可达…".into();
            }
            view.ping_ms = last;
            view.probes = samples.len() as u8;
            view.missed = samples.iter().filter(|ok| !**ok).count() as u8;
            out.send_replace(view);
            tokio::select! {
                _ = tokio::time::sleep_until(next) => {
                    let value = timeout(Duration::from_secs(7), probe(port)).await.ok().flatten();
                    if samples.len() == 8 {
                        samples.pop_front();
                    }
                    samples.push_back(value.is_some());
                    if let Some(ms) = value {
                        last = Some(ms);
                        misses = 0;
                    } else {
                        misses += 1;
                        if misses >= 3 {
                            return "房主的世界连续三次未响应".into();
                        }
                    }
                    let interval = if last.is_some() { delay } else { delay.min(Duration::from_secs(1)) };
                    next = tokio::time::Instant::now() + interval;
                }
                changed = rx.changed() => {
                    if changed.is_err() {
                        return "连接已关闭".into();
                    }
                }
            }
        } else {
            out.send_replace(view);
            if rx.changed().await.is_err() {
                return "连接已关闭".into();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn code() -> String {
        let relay = iroh::RelayMode::Default
            .relay_map()
            .urls::<Vec<_>>()
            .pop()
            .unwrap();
        let id = iroh::SecretKey::from_bytes(&[7; 32]).public();
        native::encode(id, &[2; 24], &relay)
    }

    #[test]
    fn dual_invite_requires_two_valid_live_routes() {
        let mut a = RoomView::connecting(Engine::Iroh, true);
        let mut b = a.clone();
        a.invite = Some(code());
        a.phase = "ready";
        a.members = vec!["Host".into(), "Alice".into()];
        assert!(combine(&a, &b).moss_invite.is_none());
        b.phase = "ready";
        b.invite = Some("U/0000-0000-0000-0000".into());
        b.members = vec!["Host".into(), "Bob".into()];
        let both = combine(&a, &b);
        assert_eq!(both.members, ["Host", "Alice", "Bob"]);
        let invite = both.moss_invite.unwrap();
        assert_eq!(
            dual(&invite).unwrap(),
            Some((a.invite.as_deref().unwrap(), b.invite.as_deref().unwrap()))
        );
        assert!(dual(&format!("{invite}~bad")).is_err());
        assert!(dual(&invite.replace("MOSS-2-", "MOSS-T-1-")).is_err());
        a.invite = None;
        assert_eq!(combine(&a, &b).invite, b.invite);
        assert_eq!(combine(&a, &b).members, ["Host", "Bob", "Alice"]);
    }

    #[tokio::test]
    async fn explicit_close_never_starts_the_backup() {
        let (out, _rx) = watch::channel(RoomView::connecting(Engine::Dual, false));
        let worker = tokio::sync::Mutex::new(None);
        let route = Routes {
            updates: &out,
            worker: &worker,
            cache: PathBuf::new(),
            player: "Guest",
        };
        let invite = format!("{DUAL}{}~U/0000-0000-0000-0000", code());
        let (_stop, closed) = oneshot::channel();
        let result = route
            .join_with(
                Engine::Dual,
                &invite,
                closed,
                async |engine, updates: Updates, _, _| {
                    assert_eq!(engine, Engine::Iroh);
                    updates.send_modify(|v| v.closed_by_host = true);
                    Err("closed".into())
                },
            )
            .await;
        assert_eq!(result, Err("closed".into()));
        assert!(out.borrow().downloads.check().is_err());
    }

    #[tokio::test]
    async fn failed_primary_uses_backup_and_only_publishes_a_responding_world() {
        let (out, mut rx) = watch::channel(RoomView::connecting(Engine::Dual, false));
        let sid = out.borrow().session_id;
        let worker = tokio::sync::Mutex::new(None);
        let route = Routes {
            updates: &out,
            worker: &worker,
            cache: PathBuf::new(),
            player: "Guest",
        };
        let invite = format!("{DUAL}{}~U/0000-0000-0000-0000", code());
        let world = smoke::simulate_world().await;
        let (stop, closed) = oneshot::channel();
        let calls = Cell::new(0);
        let connect = route.join_with(
            Engine::Dual,
            &invite,
            closed,
            async |engine, updates: Updates, code: String, cancel: oneshot::Receiver<()>| {
                calls.set(calls.get() + 1);
                if engine == Engine::Iroh {
                    return Err("offline".into());
                }
                assert_eq!(code, "U/0000-0000-0000-0000");
                updates.send_modify(|v| {
                    v.address = Some(format!("127.0.0.1:{world}"));
                    v.phase = "ready";
                });
                let _ = cancel.await;
                Ok(())
            },
        );
        let observe = async {
            let view = rx.wait_for(|v| v.phase == "ready").await.unwrap().clone();
            assert_eq!(view.engine, Engine::Terracotta);
            assert_ne!(view.id, sid);
            assert_eq!(view.session_id, sid);
            assert!(view.fallback && view.ping_ms.is_some() && view.manifest.is_none());
            stop.send(()).unwrap();
        };
        timeout(Duration::from_secs(10), async {
            tokio::join!(connect, observe).0.unwrap()
        })
        .await
        .unwrap();
        assert_eq!(calls.get(), 2);
    }

    #[tokio::test]
    async fn reconnect_invalidates_stale_approval_and_respects_room_close() {
        let (out, mut rx) = watch::channel(RoomView::connecting(Engine::Iroh, false));
        let worker = tokio::sync::Mutex::new(None);
        let route = Routes {
            updates: &out,
            worker: &worker,
            cache: PathBuf::new(),
            player: "Guest",
        };
        let world = smoke::simulate_world().await;
        let (_stop, closed) = oneshot::channel();
        let calls = Cell::new(0);
        let connect = route.join_with(
            Engine::Iroh,
            "test",
            closed,
            async |_, updates: Updates, _, _| {
                calls.set(calls.get() + 1);
                updates.send_modify(|v| {
                    v.address = Some(format!("127.0.0.1:{world}"));
                    v.phase = "ready";
                });
                let mut state = out.subscribe();
                state.wait_for(|v| v.phase == "ready").await.unwrap();
                sleep(Duration::from_millis(30)).await;
                if calls.get() == 2 {
                    updates.send_modify(|v| v.closed_by_host = true);
                }
                Err("disconnected".into())
            },
        );
        let observe = async {
            let first = rx.wait_for(|v| v.phase == "ready").await.unwrap().clone();
            let second = rx
                .wait_for(|v| v.phase == "ready" && v.retries == 1)
                .await
                .unwrap()
                .clone();
            assert_ne!(first.id, second.id);
            assert!(first.downloads.check().is_err());
            assert!(second.downloads.check().is_ok());
        };
        timeout(Duration::from_secs(10), async {
            assert!(tokio::join!(connect, observe).0.is_err())
        })
        .await
        .unwrap();
        assert_eq!(calls.get(), 2);
    }
}
