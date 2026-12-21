use super::{Updates, progress};
use socket2::{Domain, Protocol, Socket, Type};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddrV4},
    time::Duration,
};
use tokio::{
    net::UdpSocket,
    time::{Instant, timeout, timeout_at},
};

const GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 2, 60);

fn advertised_port(data: &[u8]) -> Option<u16> {
    let text = std::str::from_utf8(data).ok()?.strip_prefix("[MOTD]")?;
    let (_, port) = text.rsplit_once("[/MOTD][AD]")?;
    let digits = port.strip_suffix("[/AD]")?;
    if !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u16>().ok().filter(|p| *p >= 1024)
}

async fn discover() -> io::Result<Vec<u16>> {
    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    socket.bind(&SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, 4445).into())?;
    socket.set_nonblocking(true)?;
    let local: Vec<_> = if_addrs::get_if_addrs()?
        .into_iter()
        .filter_map(|interface| match interface.ip() {
            IpAddr::V4(ip) => Some(ip),
            _ => None,
        })
        .collect();
    for ip in &local {
        let _ = socket.join_multicast_v4(&GROUP, ip);
    }
    let socket = UdpSocket::from_std(socket.into())?;
    let mut buf = [0; 2048];
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut ports = Vec::new();
    while Instant::now() < deadline {
        let Ok(result) = timeout_at(deadline, socket.recv_from(&mut buf)).await else {
            break;
        };
        let (size, sender) = result?;
        if let IpAddr::V4(ip) = sender.ip()
            && local.contains(&ip)
            && let Some(port) = advertised_port(&buf[..size])
            && !ports.contains(&port)
        {
            ports.push(port);
        }
    }
    Ok(ports)
}

pub(super) async fn world_exists(port: u16) -> bool {
    latency(port).await.is_some()
}

pub(super) async fn latency(port: u16) -> Option<u64> {
    let task = tokio::task::spawn_blocking(move || {
        let status = launcher_core::ping_server(&format!("127.0.0.1:{port}")).ok()?;
        status.protocol.map(|_| status.latency_ms)
    });
    timeout(Duration::from_secs(6), task).await.ok()?.ok()?
}

pub(super) async fn game_port(updates: &Updates, port: Option<u16>) -> Result<u16, String> {
    let port = match port {
        Some(0..=1023) => return Err("请输入 1024 到 65535 之间的游戏端口".into()),
        Some(port) => port,
        None => {
            progress(updates, "正在查找本机开放的世界…");
            let ports = discover()
                .await
                .map_err(|_| "无法监听局域网广播，请手动输入游戏端口")?;
            match ports.as_slice() {
                [port] => *port,
                [] => {
                    return Err(
                        "未找到本机世界。请对局域网开放后重试，或手动输入游戏显示的端口".into(),
                    );
                }
                _ => return Err("检测到多个世界，请手动输入要分享的游戏端口".into()),
            }
        }
    };
    if !world_exists(port).await {
        return Err("该端口没有响应 Minecraft 状态查询，请核对游戏显示的端口".into());
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::advertised_port;
    #[test]
    fn only_accepts_complete_game_announcements() {
        assert_eq!(
            advertised_port("[MOTD]小屋[/MOTD][AD]50000[/AD]".as_bytes()),
            Some(50000)
        );
        for data in [
            "[AD]50000[/AD]",
            "[MOTD]X[/MOTD][AD]22[/AD]",
            "[MOTD]X[/MOTD][AD]65536[/AD]",
            "[MOTD]X[/MOTD][AD]50000[/AD]x",
        ] {
            assert_eq!(advertised_port(data.as_bytes()), None);
        }
    }
}
