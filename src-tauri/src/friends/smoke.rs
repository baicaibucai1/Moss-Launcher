use super::*;
use std::net::Ipv4Addr;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
    time::{Duration, sleep, timeout},
};

pub(super) async fn simulate_world() -> u16 {
    let game = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = game.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = game.accept().await {
            tokio::spawn(async move {
                let mut req = [0; 1024];
                if stream.read(&mut req).await.unwrap_or_default() == 0 {
                    return;
                }
                if req[0] == 0xfe {
                    let _ = stream.write_all(&[0xff]).await;
                } else {
                    let json =
                        br#"{"version":{"name":"test","protocol":767},"description":"Moss smoke"}"#;
                    let mut reply = vec![(json.len() + 2) as u8, 0, json.len() as u8];
                    reply.extend_from_slice(json);
                    let _ = stream.write_all(&reply).await;
                }
                let _ = stream.shutdown().await;
            });
        }
    });
    port
}

fn advertise_world(port: u16) {
    tokio::spawn(async move {
        let socket = UdpSocket::bind("0.0.0.0:0").await.unwrap();
        socket.set_multicast_loop_v4(true).unwrap();
        socket.set_multicast_ttl_v4(0).unwrap();
        let announce = format!("[MOTD]MossSmoke[/MOTD][AD]{port}[/AD]");
        loop {
            let _ = socket.send_to(announce.as_bytes(), "224.0.2.60:4445").await;
            let _ = socket.send_to(announce.as_bytes(), "127.0.0.1:4445").await;
            sleep(Duration::from_millis(250)).await;
        }
    });
}

async fn ready(manager: &Friends) -> RoomView {
    let mut previous = String::new();
    timeout(Duration::from_secs(195), async {
        loop {
            let view = manager.snapshot().unwrap();
            if view.message != previous {
                eprintln!("state {} {}", view.phase, view.message);
                previous = view.message.clone();
            }
            if view.phase == "ready" {
                return view;
            }
            assert_ne!(view.phase, "ended");
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("room timed out")
}

async fn session(engine: Engine) {
    let cache = tempfile::tempdir().unwrap();
    let root = cache.path().to_path_buf();
    let port = simulate_world().await;
    advertise_world(port);
    assert!(lan::world_exists(port).await);
    let host = Friends::default();
    let guest = Friends::default();
    host.start(
        Request::Host { engine, port: None },
        "MossTestA".into(),
        root.clone(),
        Some(mods::fixture()),
    )
    .unwrap();
    let opened = ready(&host).await;
    eprintln!("room created successfully");
    guest
        .start(
            Request::Join {
                invite: opened.invite.unwrap(),
            },
            "MossTestB".into(),
            root,
            None,
        )
        .unwrap();
    let joined = ready(&guest).await;
    // Terracotta publishes only the local player until its first heartbeat.
    timeout(Duration::from_secs(16), async {
        loop {
            let view = guest.snapshot().unwrap();
            assert_eq!(view.phase, "ready", "{}", view.message);
            if view.host_name.as_deref() == Some("MossTestA") {
                eprintln!("joined successfully, {} members", view.members.len());
                break;
            }
            sleep(Duration::from_millis(250)).await;
        }
    })
    .await
    .expect("guest did not receive host profile");
    let addr = guest.game_address(joined.id).unwrap();
    let copy = addr.clone();
    let status = tokio::task::spawn_blocking(move || launcher_core::ping_server(&copy))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(status.motd, "Moss smoke");
    sleep(Duration::from_secs(2)).await;
    eprintln!("status ok, route {:?}", guest.snapshot().unwrap().route);
    guest.stop(Some(joined.id + 1)).await;
    assert_eq!(guest.game_address(joined.id).unwrap(), addr);
    host.stop(Some(opened.id)).await;
    timeout(Duration::from_secs(32), async {
        while guest.snapshot().unwrap().phase != "ended" {
            sleep(Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("guest did not notice host leaving");
    guest.stop(Some(joined.id)).await;
    assert!(guest.game_address(joined.id).is_err());
    assert!(tokio::net::TcpStream::connect(addr).await.is_err());
}
#[tokio::test]
#[ignore = "downloads the official Windows helper and reaches public nodes"]
#[cfg(all(windows, target_arch = "x86_64"))]
async fn terracotta_live() {
    assert_eq!(
        std::env::var("MOSS_TERRACOTTA_LIVE").as_deref(),
        Ok("1"),
        "This test may trigger Windows Firewall prompts. Use an isolated test machine and set MOSS_TERRACOTTA_LIVE=1 explicitly."
    );
    session(Engine::Terracotta).await;
}
#[tokio::test]
#[ignore = "uses Iroh public nodes"]
async fn iroh_live() {
    session(Engine::Iroh).await;
}
