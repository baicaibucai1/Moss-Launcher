use super::{Updates, lan, progress};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use iroh::{
    Endpoint, EndpointAddr, EndpointId, RelayMode, RelayUrl,
    endpoint::{Connection, Incoming, RecvStream, SendStream, presets},
};
use std::{net::Ipv4Addr, time::Duration};
use subtle::ConstantTimeEq;
use tokio::{
    io::{copy_bidirectional, join},
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::{Instant, interval, sleep, timeout},
};

pub(super) const PREFIX: &str = "MOSS-1-";
const ALPN: &[u8] = b"moss/minecraft/1";
const INVALID: &str = "Moss 邀请码无效，请复制完整的邀请码";
const UNREACHABLE: &str = "未能连接房主，请检查网络和房间状态，或让房主重新发送邀请";
const MAX_NAME: usize = 64;
const INVITE_LIFETIME: Duration = Duration::from_secs(2 * 60 * 60);
type Secret = [u8; 24];

// The invite identifies an ephemeral endpoint, a room capability and one
// built-in rendezvous relay. The guest never supplies a TCP destination.
fn encode(id: EndpointId, secret: &Secret, relay: &RelayUrl) -> String {
    let mut bytes = Vec::from(id.as_bytes());
    bytes.extend_from_slice(secret);
    bytes.extend_from_slice(relay.as_str().as_bytes());
    format!("{PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes))
}

fn decode(invite: &str) -> Result<(EndpointAddr, Secret), String> {
    if invite.len() > 256 {
        return Err(INVALID.into());
    }
    let payload = invite.strip_prefix(PREFIX).ok_or(INVALID)?;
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
    host: &str,
) -> anyhow::Result<(Connection, String)> {
    let connection = incoming.await?;
    let (mut send, mut recv) = connection.accept_bi().await?;
    let data = recv.read_to_end(secret.len() + MAX_NAME).await?;
    let (token, player) = data
        .split_first_chunk::<24>()
        .ok_or_else(|| anyhow::anyhow!("missing invite"))?;
    anyhow::ensure!(bool::from(secret.ct_eq(token)));
    let player = nickname(player)?;
    send.write_all(host.as_bytes()).await?;
    send.finish()?;
    Ok((connection, player))
}

async fn connect(
    endpoint: &Endpoint,
    addr: EndpointAddr,
    secret: Secret,
    player: &str,
) -> anyhow::Result<(Connection, String)> {
    let connection = endpoint.connect(addr, ALPN).await?;
    let (mut send, mut recv) = connection.open_bi().await?;
    send.write_all(&secret).await?;
    send.write_all(player.as_bytes()).await?;
    send.finish()?;
    let host = nickname(&recv.read_to_end(MAX_NAME).await?)?;
    Ok((connection, host))
}

async fn bridge(mut tcp: TcpStream, send: SendStream, recv: RecvStream) -> std::io::Result<()> {
    tcp.set_nodelay(true)?;
    copy_bidirectional(&mut tcp, &mut join(recv, send)).await?;
    Ok(())
}

async fn serve_peer(incoming: Incoming, secret: Secret, host: String, port: u16, updates: Updates) {
    let Ok(Ok((connection, player))) = timeout(
        Duration::from_secs(12),
        authenticate(incoming, secret, &host),
    )
    .await
    else {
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

async fn host(
    endpoint: &Endpoint,
    port: u16,
    player: &str,
    updates: &Updates,
) -> Result<(), String> {
    progress(updates, "正在联系 Iroh 公共节点…");
    timeout(Duration::from_secs(25), endpoint.online())
        .await
        .map_err(|_| "Iroh 公共节点连接超时，请重试或换用陶瓦联机")?;
    let mut secret = Secret::default();
    getrandom::fill(&mut secret).map_err(|_| "无法生成房间邀请")?;
    let expires = Instant::now() + INVITE_LIFETIME;
    let mut peers = JoinSet::new();
    let mut refresh = interval(Duration::from_secs(2));
    let closed = wait_for_world_close(port);
    tokio::pin!(closed);
    updates.send_modify(|view| {
        view.host_name = Some(player.into());
        view.members.push(player.into());
    });
    loop {
        tokio::select! {
            _ = &mut closed => return Err("本机世界已关闭或停止响应，联机已结束".into()),
            _ = refresh.tick() => {
                let addr = endpoint.addr();
                let code = addr.relay_urls().next().map(|relay| encode(endpoint.id(), &secret, relay));
                updates.send_modify(|view| {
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
            _ = connection.closed() => return Err("与房主的连接已中断，请重新加入".into()),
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
        connect(endpoint, addr, secret, player),
    )
    .await
    .map_err(|_| UNREACHABLE)?
    .map_err(|_| UNREACHABLE)?;
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| "无法开启本地游戏端口")?;
    let address = listener.local_addr().map_err(|_| "无法读取本地游戏端口")?;
    updates.send_modify(|view| {
        view.phase = "ready";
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
            let port = lan::game_port(updates, port).await?;
            host(&endpoint, port, player, updates).await
        }
    };
    let result = tokio::select! {
        result = session => result,
        _ = stopped => Ok(()),
    };
    endpoint.close().await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::friends::{Engine, RoomView};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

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

            let (host, guest) = tokio::join!(
                async { authenticate(server.accept().await.unwrap(), secret, "Host").await },
                connect(&client, addr.clone(), [8; 24], "Guest")
            );
            assert!(host.is_err() && guest.is_err());
            let world = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let local = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let local_addr = local.local_addr().unwrap();
            let (updates, _) =
                tokio::sync::watch::channel(RoomView::connecting(Engine::Iroh, true));
            let host = async {
                serve_peer(
                    server.accept().await.unwrap(),
                    secret,
                    "Host".into(),
                    world.local_addr().unwrap().port(),
                    updates.clone(),
                )
                .await
            };
            let guest = async {
                let (connection, name) = connect(&client, addr, secret, "Guest").await.unwrap();
                assert_eq!(name, "Host");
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
