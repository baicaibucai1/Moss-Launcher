use super::{Updates, mods::Manifest, progress, terracotta};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl,
    endpoint::{Connection, Incoming, RecvStream, SendStream, presets},
};
use serde::{Deserialize, Serialize};
use std::{net::Ipv4Addr, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{
    io::{copy_bidirectional, join},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{Instant, interval, sleep, timeout},
};

const PREFIX: &str = "MOSS-2-";
const LEGACY: &str = "MOSS-1-";
pub(super) const TERRA_PREFIX: &str = "MOSS-T-1-";
const MAX_HELLO: usize = 4 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Hello {
    host: String,
    manifest: Option<Manifest>,
    room: Option<String>,
}
const ALPN: &[u8] = b"moss/minecraft/1";
const INVALID: &str = "Moss 邀请码无效，请复制完整的邀请码";
const UNREACHABLE: &str = "未能连接房主，请检查网络和房间状态，或让房主重新发送邀请";
const MAX_NAME: usize = 64;
const INVITE_LIFETIME: Duration = Duration::from_secs(2 * 60 * 60);
type Secret = [u8; 24];

// The invite identifies an ephemeral endpoint, a room capability and one
// built-in rendezvous relay. The guest never supplies a TCP destination.
pub(super) fn encode(id: EndpointId, secret: &Secret, relay: &RelayUrl) -> String {
    let mut bytes = Vec::from(id.as_bytes());
    bytes.extend_from_slice(secret);
    bytes.extend_from_slice(relay.as_str().as_bytes());
    format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes))
}

fn decode(invite: &str) -> Result<(EndpointAddr, Secret), String> {
    if invite.len() > 256 {
        return Err(INVALID.into());
    }
    let payload = [PREFIX, LEGACY, TERRA_PREFIX]
        .into_iter()
        .find_map(|p| invite.strip_prefix(p))
        .ok_or(INVALID)?;
    let data = URL_SAFE_NO_PAD.decode(payload).map_err(|_| INVALID)?;
    let (id, tail) = data.split_first_chunk::<32>().ok_or(INVALID)?;
    let (secret, name) = tail.split_first_chunk::<24>().ok_or(INVALID)?;
    let id = EndpointId::from_bytes(id).map_err(|_| INVALID)?;
    let relay = RelayMode::Default
        .relay_map()
        .urls::<Vec<_>>()
        .into_iter()
        .find(|url| url.as_str().as_bytes() == name)
        .ok_or(INVALID)?;
    Ok((EndpointAddr::new(id).with_relay_url(relay), *secret))
}

pub(super) fn validate(invite: &str) -> Result<(), String> {
    decode(invite).map(|_| ())
}

fn nickname(bytes: &[u8]) -> anyhow::Result<String> {
    let name = std::str::from_utf8(bytes)?.trim();
    anyhow::ensure!(
        !name.is_empty() && name.len() <= MAX_NAME && !name.chars().any(char::is_control)
    );
    Ok(name.to_owned())
}

// One short control stream authenticates the encrypted connection before
// any subsequent streams may reach the game's TCP port.
async fn authenticate(
    incoming: Incoming,
    secret: Secret,
    hello: &Hello,
) -> anyhow::Result<(Connection, String)> {
    let connection = incoming.await?;
    let (mut send, mut recv) = connection.accept_bi().await?;
    let data = recv.read_to_end(secret.len() + MAX_NAME).await?;
    let (token, player) = data
        .split_first_chunk::<24>()
        .ok_or_else(|| anyhow::anyhow!("missing invite"))?;
    anyhow::ensure!(bool::from(secret.ct_eq(token)));
    let player = nickname(player)?;
    let reply = serde_json::to_vec(hello)?;
    anyhow::ensure!(reply.len() <= MAX_HELLO);
    send.write_all(&reply).await?;
    send.finish()?;
    Ok((connection, player))
}

async fn connect(
    endpoint: &Endpoint,
    addr: EndpointAddr,
    secret: Secret,
    player: &str,
    legacy: bool,
) -> anyhow::Result<(Connection, Hello)> {
    let connection = endpoint.connect(addr, ALPN).await?;
    let (mut send, mut recv) = connection.open_bi().await?;
    send.write_all(&secret).await?;
    send.write_all(player.as_bytes()).await?;
    send.finish()?;
    let hello = if legacy {
        Hello {
            host: nickname(&recv.read_to_end(MAX_NAME).await?)?,
            manifest: None,
            room: None,
        }
    } else {
        let mut hello: Hello = serde_json::from_slice(&recv.read_to_end(MAX_HELLO).await?)?;
        hello.host = nickname(hello.host.as_bytes())?;
        hello
            .manifest
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing manifest"))?
            .validate()?;
        hello
    };
    Ok((connection, hello))
}

async fn bridge(mut tcp: TcpStream, send: SendStream, recv: RecvStream) -> std::io::Result<()> {
    tcp.set_nodelay(true)?;
    copy_bidirectional(&mut tcp, &mut join(recv, send)).await?;
    Ok(())
}

async fn serve_peer(
    incoming: Incoming,
    secret: Secret,
    host: String,
    port: Option<u16>,
    updates: Updates,
) {
    let hello = {
        let view = updates.borrow();
        Hello {
            host,
            manifest: view.manifest.as_deref().cloned(),
            room: if port.is_none() {
                view.invite.clone()
            } else {
                None
            },
        }
    };
    let Ok(Ok((connection, player))) = timeout(
        Duration::from_secs(30),
        authenticate(incoming, secret, &hello),
    )
    .await
    else {
        return;
    };
    // A Terracotta companion only delivers the room code and the manifest.
    // It cannot open game streams or access a TCP port.
    let Some(port) = port else {
        let _ = timeout(Duration::from_secs(5), connection.closed()).await;
        return;
    };
    updates.send_modify(|view| view.members.push(player.clone()));
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            result = connection.accept_bi() => {
                let Ok((send, recv)) = result else { break };
                if streams.len() >= 8 { continue; }
                streams.spawn(async move {
                    if let Ok(tcp) = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await {
                        let _ = bridge(tcp, send, recv).await;
                    }
                });
            }
            _ = streams.join_next(), if !streams.is_empty() => {}
        }
    }
    updates.send_modify(|view| {
        if let Some(index) = view.members.iter().rposition(|name| name == &player) {
            view.members.remove(index);
        }
    });
}

async fn host(
    endpoint: &Endpoint,
    port: Option<u16>,
    player: &str,
    updates: &Updates,
) -> Result<(), String> {
    if port.is_some() {
        progress(updates, "正在联系 Iroh 公共节点…");
    }
    timeout(Duration::from_secs(25), endpoint.online())
        .await
        .map_err(|_| "Iroh 公共节点连接超时，请重试或换用陶瓦联机")?;
    let mut secret = Secret::default();
    getrandom::fill(&mut secret).map_err(|_| "无法生成房间邀请")?;
    let expires = Instant::now() + INVITE_LIFETIME;
    let mut peers = JoinSet::new();
    let mut refresh = interval(Duration::from_secs(2));
    let first_invite = sleep(Duration::from_secs(10));
    tokio::pin!(first_invite);
    let mut published = false;
    if port.is_some() {
        updates.send_modify(|view| {
            view.host_name = Some(player.into());
            view.members.push(player.into());
        });
    }
    loop {
        tokio::select! {
            _ = &mut first_invite, if !published => return Err("Iroh 未能生成可用的邀请，请稍后重试".into()),
            _ = refresh.tick() => {
                let addr = endpoint.addr();
                let code = addr.relay_urls().next().map(|relay| encode(endpoint.id(), &secret, relay));
                published |= code.is_some();
                updates.send_modify(|view| {
                    if port.is_none() {
                        view.moss_invite = code.filter(|_| Instant::now() < expires)
                            .map(|v| v.replacen(PREFIX, TERRA_PREFIX, 1));
                        return;
                    }
                    if Instant::now() >= expires {
                        view.invite = None;
                        view.message = "邀请已过期，重新创建房间可再次邀请好友".into();
                    } else if code.is_some() {
                        view.phase = "ready";
                        view.message.clear();
                        view.invite = code;
                    } else {
                        view.invite = None;
                        view.message = "正在重新连接 Iroh 节点…".into();
                    }
                });
            }
            request = endpoint.accept() => {
                let Some(incoming) = request else { return Ok(()) };
                if peers.len() >= 16 || Instant::now() >= expires {
                    incoming.refuse();
                    continue;
                }
                peers.spawn(serve_peer(incoming, secret, player.to_owned(), port, updates.clone()));
            }
            _ = peers.join_next(), if !peers.is_empty() => {}
        }
    }
}

async fn forward_guest(
    listener: TcpListener,
    connection: Connection,
    updates: &Updates,
) -> Result<(), String> {
    let mut refresh = interval(Duration::from_secs(1));
    let mut streams = JoinSet::new();
    loop {
        tokio::select! {
            reason = connection.closed() => {
                if matches!(reason,iroh::endpoint::ConnectionError::ApplicationClosed(_)) {
                    updates.send_modify(|v|v.closed_by_host=true);
                    return Err("房主已关闭连接".into());
                }
                return Err("与房主的连接已中断，请重新加入".into())
            },
            _ = refresh.tick() => {
                let paths = connection.paths();
                let selected = paths.iter().find(|path| path.is_selected());
                updates.send_modify(|view| {
                    view.route = selected.as_ref().map(|p| if p.is_relay() { "relay" } else { "direct" });
                    view.rtt_ms = selected.map(|p| p.rtt().as_millis() as u64);
                });
            }
            result = listener.accept(), if streams.len() < 8 => {
                let (tcp, _) = result.map_err(|_| "本机游戏连接中断")?;
                let connection = connection.clone();
                streams.spawn(async move {
                    if let Ok((send, recv)) = connection.open_bi().await {
                        let _ = bridge(tcp, send, recv).await;
                    }
                });
            }
            _ = streams.join_next(), if !streams.is_empty() => {}
        }
    }
}

async fn guest(
    endpoint: &Endpoint,
    invite: &str,
    player: &str,
    updates: &Updates,
) -> Result<(), String> {
    progress(updates, "正在连接房主并验证邀请…");
    let (addr, secret) = decode(invite)?;
    let (connection, host) = timeout(
        Duration::from_secs(30),
        connect(endpoint, addr, secret, player, invite.starts_with(LEGACY)),
    )
    .await
    .map_err(|_| UNREACHABLE)?
    .map_err(|_| UNREACHABLE)?;
    if host.room.is_some() {
        return Err(INVALID.into());
    }
    let manifest = host.manifest;
    let host = host.host;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| "无法开启本地游戏端口")?;
    let address = listener.local_addr().map_err(|_| "无法读取本地游戏端口")?;
    updates.send_modify(|view| {
        view.phase = "ready";
        view.manifest = manifest.map(std::sync::Arc::new);
        view.message.clear();
        view.address = Some(address.to_string());
        view.host_name = Some(host.clone());
        view.members = vec![host, player.into()];
    });
    forward_guest(listener, connection, updates).await
}

pub(super) async fn run(
    updates: &Updates,
    player: &str,
    invite: Option<&str>,
    port: Option<u16>,
    mut stopped: tokio::sync::oneshot::Receiver<()>,
) -> Result<(), String> {
    let mut builder = Endpoint::builder(presets::Minimal).relay_mode(RelayMode::Default);
    if invite.is_none() {
        builder = builder.alpns(vec![ALPN.to_vec()]);
    }
    let endpoint = tokio::select! {
        result = builder.bind() => result.map_err(|_| "无法启动 Iroh 网络组件")?,
        _ = &mut stopped => return Ok(()),
    };
    let session = async {
        if let Some(code) = invite {
            guest(&endpoint, code, player, updates).await
        } else {
            let port = port.ok_or("请先确认开放的游戏端口")?;
            host(&endpoint, Some(port), player, updates).await
        }
    };
    let result = tokio::select! {
        result = session => result,
        _ = stopped => Ok(()),
    };
    endpoint.close().await;
    result
}

pub(super) async fn share_terracotta(updates: &Updates, player: &str) {
    let mut state = updates.subscribe();
    if state
        .wait_for(|v| v.phase == "ready" && v.invite.is_some() && v.manifest.is_some())
        .await
        .is_err()
    {
        return;
    }
    if let Ok(endpoint) = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Default)
        .alpns(vec![ALPN.to_vec()])
        .bind()
        .await
    {
        let _ = host(&endpoint, None, player, updates).await;
        endpoint.close().await;
    }
    updates.send_modify(|view| view.moss_invite = None);
}

pub(super) async fn resolve_terracotta(
    updates: &Updates,
    invite: &str,
    player: &str,
) -> Result<String, String> {
    progress(updates, "正在获取房主的模组清单…");
    let (addr, secret) = decode(invite)?;
    let endpoint = Endpoint::builder(presets::Minimal)
        .relay_mode(RelayMode::Default)
        .bind()
        .await
        .map_err(|_| UNREACHABLE)?;
    let response = timeout(
        Duration::from_secs(30),
        connect(&endpoint, addr, secret, player, false),
    )
    .await;
    endpoint.close().await;
    let (_, hello) = response
        .map_err(|_| UNREACHABLE)?
        .map_err(|_| UNREACHABLE)?;
    let room = hello
        .room
        .filter(|code| terracotta::is_invite(code))
        .ok_or(INVALID)?;
    let manifest = hello.manifest.ok_or(INVALID)?;
    updates.send_modify(|view| view.manifest = Some(std::sync::Arc::new(manifest)));
    Ok(room)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::friends::{Engine, RoomView};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Use only loopback and the real encrypted streams. No multicast,
    // public relay, Minecraft process or external helper is needed.
    #[tokio::test]
    async fn two_guests_can_share_a_world_and_leave_independently() {
        timeout(Duration::from_secs(25), async {
            let world = crate::friends::smoke::simulate_world().await;
            let server = Endpoint::builder(presets::Minimal)
                .alpns(vec![ALPN.to_vec()])
                .bind()
                .await
                .unwrap();
            let port = server
                .bound_sockets()
                .iter()
                .find(|a| a.is_ipv4())
                .unwrap()
                .port();
            let addr =
                EndpointAddr::new(server.id()).with_ip_addr((Ipv4Addr::LOCALHOST, port).into());
            let secret = [7; 24];
            let (host, mut members) =
                tokio::sync::watch::channel(RoomView::connecting(Engine::Iroh, true));
            host.send_modify(|view| {
                view.members.push("Host".into());
                view.manifest = Some(std::sync::Arc::new(crate::friends::mods::fixture()));
            });
            let mut peers = JoinSet::new();
            let mut guests = Vec::new();
            for name in ["Alice", "Bob"] {
                let client = Endpoint::bind(presets::Minimal).await.unwrap();
                let accept = async {
                    let incoming = server.accept().await.unwrap();
                    peers.spawn(serve_peer(
                        incoming,
                        secret,
                        "Host".into(),
                        Some(world),
                        host.clone(),
                    ));
                };
                let (_, joined) =
                    tokio::join!(accept, connect(&client, addr.clone(), secret, name, false));
                let (connection, hello) = joined.unwrap();
                assert_eq!(hello.host, "Host");
                assert_eq!(
                    serde_json::to_value(hello.manifest).unwrap()["mods"][0]["name"],
                    "Example"
                );
                let local = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
                let local_addr = local.local_addr().unwrap();
                let (updates, _) =
                    tokio::sync::watch::channel(RoomView::connecting(Engine::Iroh, false));
                let task =
                    tokio::spawn(async move { forward_guest(local, connection, &updates).await });
                guests.push((client, local_addr, task));
            }
            members.wait_for(|v| v.members.len() == 3).await.unwrap();
            let ping = |address: std::net::SocketAddr| async move {
                let status = tokio::task::spawn_blocking(move || {
                    launcher_core::ping_server(&address.to_string())
                })
                .await
                .unwrap()
                .unwrap();
                assert_eq!(status.motd, "Moss smoke");
            };
            let (alice, first, left) = guests.remove(0);
            let (bob, second, remaining) = guests.pop().unwrap();
            tokio::join!(ping(first), ping(second));
            alice.close().await;
            assert!(left.await.unwrap().is_err());
            assert!(TcpStream::connect(first).await.is_err());
            members
                .wait_for(|v| v.members == ["Host", "Bob"])
                .await
                .unwrap();
            ping(second).await;
            server.close().await;
            assert!(remaining.await.unwrap().is_err());
            assert!(TcpStream::connect(second).await.is_err());
            bob.close().await;
            while let Some(result) = peers.join_next().await {
                result.unwrap();
            }
        })
        .await
        .expect("two-guest loopback session timed out");
    }

    #[tokio::test]
    async fn authenticated_tunnel_supports_separate_status_and_game_streams() {
        timeout(Duration::from_secs(15), async {
            let server = Endpoint::builder(presets::Minimal)
                .alpns(vec![ALPN.to_vec()])
                .bind()
                .await
                .unwrap();
            let client = Endpoint::bind(presets::Minimal).await.unwrap();
            let port = server
                .bound_sockets()
                .iter()
                .find(|a| a.is_ipv4())
                .unwrap()
                .port();
            let addr =
                EndpointAddr::new(server.id()).with_ip_addr((Ipv4Addr::LOCALHOST, port).into());
            let secret = [3; 24];
            let relay = RelayMode::Default
                .relay_map()
                .urls::<Vec<_>>()
                .pop()
                .unwrap();
            let invite = encode(server.id(), &secret, &relay);
            let combined = format!("MOSS-A-1-{invite}~U/0000-0000-0000-0000");
            assert_eq!(
                super::super::routing::dual(&combined).unwrap().unwrap().0,
                invite
            );
            let (decoded, key) = decode(&invite).unwrap();
            assert_eq!(decoded.id, server.id());
            assert_eq!(key, secret);
            assert!(
                decode(&encode(
                    server.id(),
                    &secret,
                    &"https://example.org/".parse().unwrap()
                ))
                .is_err()
            );

            let hello = Hello {
                host: "Host".into(),
                manifest: None,
                room: None,
            };
            let (host, guest) = tokio::join!(
                async { authenticate(server.accept().await.unwrap(), secret, &hello).await },
                connect(&client, addr.clone(), [8; 24], "Guest", false)
            );
            assert!(host.is_err() && guest.is_err());
            let world = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let local = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let local_addr = local.local_addr().unwrap();
            let (updates, _) =
                tokio::sync::watch::channel(RoomView::connecting(Engine::Iroh, true));
            updates.send_modify(|view| {
                view.manifest = Some(std::sync::Arc::new(crate::friends::mods::fixture()));
                view.invite = Some("U/0000-0000-0000-0000".into());
            });
            let companion = async {
                serve_peer(
                    server.accept().await.unwrap(),
                    secret,
                    "Host".into(),
                    None,
                    updates.clone(),
                )
                .await
            };
            let get_room = async {
                let (conn, hello) = connect(&client, addr.clone(), secret, "Guest", false)
                    .await
                    .unwrap();
                assert_eq!(hello.room.as_deref(), Some("U/0000-0000-0000-0000"));
                assert!(hello.manifest.is_some());
                conn.close(0u32.into(), b"done");
            };
            tokio::join!(companion, get_room);
            let host = async {
                serve_peer(
                    server.accept().await.unwrap(),
                    secret,
                    "Host".into(),
                    Some(world.local_addr().unwrap().port()),
                    updates.clone(),
                )
                .await
            };
            let guest = async {
                let (connection, hello) = connect(&client, addr, secret, "Guest", false)
                    .await
                    .unwrap();
                assert_eq!(hello.host, "Host");
                assert!(hello.room.is_none());
                assert_eq!(
                    serde_json::to_value(hello.manifest).unwrap()["mods"][0]["name"],
                    "Example"
                );
                forward_guest(local, connection, &updates).await
            };
            let play = async {
                for bytes in [b"status".as_slice(), &[123; 32 * 1024]] {
                    let mut game = TcpStream::connect(local_addr).await.unwrap();
                    game.write_all(bytes).await.unwrap();
                    let (mut accepted, _) = world.accept().await.unwrap();
                    let mut received = vec![0; bytes.len()];
                    accepted.read_exact(&mut received).await.unwrap();
                    assert_eq!(received, bytes);
                    accepted.write_all(b"ok").await.unwrap();
                    let mut response = [0; 2];
                    game.read_exact(&mut response).await.unwrap();
                    assert_eq!(&response, b"ok");
                }
            };
            tokio::select! {
                _ = host => panic!("host closed early"),
                _ = guest => panic!("guest closed early"),
                _ = play => {}
            }
            assert!(TcpStream::connect(local_addr).await.is_err());
        })
        .await
        .expect("loopback tunnel timed out");
    }
}
