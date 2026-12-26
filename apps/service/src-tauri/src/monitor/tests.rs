use super::*;

fn target() -> Target {
    Target {
        host: "example.org".into(),
        user: "monitor".into(),
        port: 22,
        identity: String::new(),
        game: "game.service".into(),
        update: "update.service".into(),
        rcon_port: 25575,
    }
}

#[test]
fn saved_targets_default_rcon_port_and_validate_payloads() {
    let mut value = target();
    assert_eq!(value.rcon_port(), 25575);
    assert!(validate_rcon_input(25575, "secret", "list").is_ok());
    assert!(validate_rcon_input(25575, "secret", "say hello").is_ok());
    assert!(validate_rcon_input(0, "secret", "list").is_err());
    assert!(validate_rcon_input(25575, "", "list").is_err());
    assert!(validate_rcon_input(25575, "secret", "say hello\nstop").is_err());
    assert!(validate_rcon_input(25575, "secret", &"x".repeat(1025)).is_err());
    value.rcon_port = 30000;
    assert_eq!(value.rcon_port(), 30000);
}

#[tokio::test]
async fn rcon_packets_exchange_auth_and_command_on_loopback() {
    use tokio::net::TcpListener;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (id, kind, password) = read_packet(&mut stream).await.unwrap();
        assert_eq!(kind, 3);
        assert_eq!(password, b"local-only-secret");
        write_packet(&mut stream, id, 2, b"").await.unwrap();
        let (id, kind, command) = read_packet(&mut stream).await.unwrap();
        assert_eq!(kind, 2);
        assert_eq!(command, b"say hello world");
        write_packet(&mut stream, id, 0, b"There are 2 players online.")
            .await
            .unwrap();
    });
    let mut client = TcpStream::connect(address).await.unwrap();
    write_packet(&mut client, 7, 3, b"local-only-secret")
        .await
        .unwrap();
    assert_eq!(read_packet(&mut client).await.unwrap().1, 2);
    write_packet(&mut client, 8, 2, b"say hello world")
        .await
        .unwrap();
    assert_eq!(
        read_packet(&mut client).await.unwrap().2,
        b"There are 2 players online."
    );
    server.await.unwrap();
}

#[tokio::test]
async fn rcon_tunnel_reads_a_local_loopback_server_without_ssh_or_game_server() {
    use tokio::net::TcpListener;
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let target = Target {
        host: "example.org".into(),
        user: "monitor".into(),
        port: 22,
        identity: String::new(),
        game: "game.service".into(),
        update: "update.service".into(),
        rcon_port: port,
    };
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let (id, kind, password) = read_packet(&mut stream).await.unwrap();
        assert_eq!(kind, 3);
        assert_eq!(password, b"local-only-secret");
        write_packet(&mut stream, id, 2, b"").await.unwrap();
        let (id, kind, command) = read_packet(&mut stream).await.unwrap();
        assert_eq!(kind, 2);
        assert_eq!(command, b"say hello world");
        write_packet(&mut stream, id, 0, b"command accepted")
            .await
            .unwrap();
    });
    let mut client = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    write_packet(&mut client, 3, 3, b"local-only-secret")
        .await
        .unwrap();
    assert_eq!(read_packet(&mut client).await.unwrap().1, 2);
    write_packet(&mut client, 4, 2, b"say hello world")
        .await
        .unwrap();
    assert_eq!(
        read_packet(&mut client).await.unwrap().2,
        b"command accepted"
    );
    server.await.unwrap();
    assert!(target.validate().is_ok());
}

#[test]
fn rejects_option_and_shell_injection() {
    let mut t = target();
    assert!(t.validate().is_ok());
    for s in [
        "-oProxyCommand=cmd",
        "user@host",
        "a;id",
        "x y",
        "a\nb",
        "sh/xx",
        "$(id)",
        "../id",
        "%h",
    ] {
        t.host = s.into();
        assert!(t.validate().is_err());
        t = target();
        t.user = s.into();
        assert!(t.validate().is_err());
        t = target();
        t.identity = s.into();
        assert!(t.validate().is_err());
        t = target();
        // "@" is legal in a systemd instance name, e.g. minecraft@world.service.
        t.update = format!("{s}.service");
        assert_eq!(t.validate().is_ok(), s == "user@host", "unit: {s}");
        t = target();
    }
    t.port = 0;
    assert!(t.validate().is_err());
}

const DATA: &str = "banner\nmoss=1\nkernel=Linux 6.1\nuptime=999\nmemory=4096\navailable=1024\ndisk=4096\nused=1000\nfree=3000\nstart=100 50\nend=200 125\ngame_LoadState=loaded\ngame_ActiveState=active\ngame_MemoryCurrent=16384\ngame_Requires=myupdate.service update.service sysinit.target\nupdate_LoadState=not-found\ncomplete=1\n";

#[test]
fn preserves_unknowns_and_checks_dependencies_by_full_unit() {
    let data = parse(DATA, "update.service").unwrap();
    assert_eq!(data.cpu, Some(25.0));
    assert_eq!(data.game.memory_bytes, Some(16384));
    assert_eq!(data.update.state, "missing");
    assert_eq!(data.dependent, Some(true));
    assert_eq!(parse(DATA, "date.service").unwrap().dependent, Some(false));
    assert_eq!(
        parse(&DATA.replace("200 125", "100 50"), "update.service")
            .unwrap()
            .cpu,
        None
    );
    assert!(parse(&DATA.replace("complete=1", ""), "update.service").is_err());
    assert!(
        parse(
            &DATA.replace("available=1024", "available=9999"),
            "update.service"
        )
        .is_err()
    );
    assert!(parse(&format!("{DATA}disk=1"), "update.service").is_err());
}

#[test]
fn errors_never_echo_remote_output() {
    for msg in [
        "Host key verification failed",
        "Permission denied",
        "IDENTIFICATION HAS CHANGED",
        "unknown",
    ] {
        assert!(!failure(format!("{msg} private-detail").as_bytes()).contains("private-detail"));
    }
}

#[tokio::test]
async fn caps_remote_output() {
    assert!(limited(&[0u8; 32769][..]).await.is_err());
}

#[tokio::test]
#[ignore = "explicitly configured SSH test host only, read-only"]
async fn live_sample() {
    let mut t = target();
    let env = |key: &str| std::env::var(format!("MOSS_TEST_{key}")).unwrap();
    t.host = env("HOST");
    t.port = env("PORT").parse().unwrap();
    t.user = env("USER");
    t.identity = env("IDENTITY");
    t.game = env("GAME");
    t.update = env("UPDATE");
    let s = sample(&t).await.unwrap();
    println!("{s:?}");
    assert!(s.cpu.is_some());
    assert_eq!(s.game.state, "active");
    assert_eq!(s.update.state, "active");
    assert_eq!(s.dependent, Some(true));
}

#[tokio::test]
#[ignore = "explicitly configured SSH test host only, read-only logs"]
async fn live_console_logs() {
    let env = |key: &str| std::env::var(format!("MOSS_TEST_{key}")).unwrap();
    let target = Target {
        host: env("HOST"),
        port: env("PORT").parse().unwrap(),
        user: env("USER"),
        identity: env("IDENTITY"),
        game: env("GAME"),
        update: env("UPDATE"),
        rcon_port: 25575,
    };
    let output = console(&target, &target.game).await.unwrap();
    println!("console lines: {}", output.lines.len());
    assert!(output.lines.len() <= 180);
}

#[test]
fn a_dropped_handshake_can_retry_but_authentication_errors_cannot() {
    assert!(closed_early(b"Connection closed by host port 22"));
    assert!(closed_early(b"Connection reset by peer"));
    for reason in [
        "Permission denied",
        "Host key verification failed",
        "REMOTE HOST IDENTIFICATION HAS CHANGED",
    ] {
        assert!(!closed_early(
            format!("{reason}\nConnection closed by host").as_bytes()
        ));
    }
}

#[test]
fn service_actions_are_a_small_explicit_allowlist() {
    for operation in ["start", "stop", "restart"] {
        assert!(validate_operation(operation).is_ok());
    }
    for operation in ["status", "enable", "cat", "sh -c id", ""] {
        assert!(validate_operation(operation).is_err());
    }
    let t = target();
    assert!(action_target(&t, &t.game).is_ok());
    assert!(action_target(&t, &t.update).is_ok());
    assert!(action_target(&t, "other.service").is_err());
}
