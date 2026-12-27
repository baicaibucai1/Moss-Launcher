use serde_json::{Value, json};

// Return only fixed categories. Never forward log messages, names, URLs or command text.
pub fn events(tail: &[u8], limit: usize) -> Value {
    let mut events = Vec::with_capacity(limit);
    for line in tail
        .rsplit(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .take(limit)
    {
        let text = String::from_utf8_lossy(line);
        let level = if text.contains("/ERROR]") || text.contains("/FATAL]") {
            "error"
        } else if text.contains("/WARN]") {
            "warn"
        } else if text.contains("/INFO]") {
            "info"
        } else {
            "other"
        };
        let tag = if text.contains("Done (") && text.contains("For help") {
            "ready"
        } else if text.contains("Can't keep up!") {
            "tick_lag"
        } else if text.contains("Stopping server") {
            "stopping"
        } else if text.contains("joined the game") {
            "join"
        } else if text.contains("left the game") {
            "leave"
        } else if text.contains("lost connection:") {
            "disconnect"
        } else {
            "other"
        };
        events.push(json!({"level":level,"kind":tag}));
    }
    events.reverse();
    json!(events)
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;
    use crate::policy::Instance;
    use anyhow::{Result, ensure};
    use mossbridge_protocol::server_status::ping_server;
    use rustix::fs::{Mode, OFlags, open, openat};
    use std::{
        fs::File,
        io::{Read, Seek, SeekFrom, Write},
        net::{SocketAddr, TcpStream},
        process::Command,
        time::Duration,
    };

    fn unit(name: &str) -> Value {
        let output = Command::new("/usr/bin/systemctl")
            .env_clear()
            .args([
                "show",
                "--no-pager",
                "-p",
                "ActiveState,SubState,NRestarts,MemoryCurrent",
                "--",
                name,
            ])
            .output();
        let Ok(output) = output else {
            return json!({"active":"unknown"});
        };
        let s = String::from_utf8_lossy(&output.stdout);
        let field = |key: &str| s.lines().find_map(|line| line.strip_prefix(key));
        let state = |key| {
            field(key)
                .filter(|s| s.len() <= 32 && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'-'))
                .unwrap_or("unknown")
        };
        let number = |key| {
            field(key)
                .and_then(|s| s.parse::<u64>().ok())
                .filter(|n| *n != u64::MAX)
        };
        if !output.status.success() {
            return json!({"active":"unknown"});
        }
        json!({"active":state("ActiveState="),"sub":state("SubState="),"restarts":number("NRestarts="),"memoryBytes":number("MemoryCurrent=")})
    }

    fn health(port: u16) -> Result<u16> {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let mut socket = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_secs(1),
        )?;
        socket.set_write_timeout(Some(Duration::from_secs(1)))?;
        socket
            .write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut line = Vec::new();
        loop {
            socket.set_read_timeout(Some(
                deadline.saturating_duration_since(std::time::Instant::now()),
            ))?;
            let mut buf = [0; 128];
            let n = socket.read(&mut buf)?;
            ensure!(n > 0);
            line.extend_from_slice(&buf[..n]);
            if line.contains(&b'\n') {
                break;
            }
            ensure!(line.len() <= 512);
        }
        let first = std::str::from_utf8(line.split(|&b| b == b'\n').next().unwrap_or_default())?;
        let mut parts = first.split_whitespace();
        ensure!(matches!(parts.next(), Some("HTTP/1.0" | "HTTP/1.1")));
        Ok(parts.next().unwrap_or_default().parse()?)
    }

    pub fn status(i: &Instance) -> Value {
        let game = match ping_server(&format!("127.0.0.1:{}", i.game_port)) {
            Ok(p) => {
                json!({"reachable":true,"protocol":p.protocol,"online":p.online_players,"max":p.max_players,"latencyMs":p.latency_ms})
            }
            Err(_) => json!({"reachable":false}),
        };
        let http = health(i.update_port).ok();
        json!({"instance":i.id,"mode":"observe","game":game,
            "gameUnit":unit(&i.game_unit),"updateUnit":unit(&i.update_unit),
            "playerHttp":{"healthy":http==Some(200),"status":http},
            "admission":"unknown","runningVersion":"unknown"})
    }

    // Some systemd syscall filters return ENOSYS for openat2. Walk from "/"
    // using pinned directory descriptors. Never follow links, even in parents.
    fn log_file(root: &str) -> Result<File> {
        let flags = OFlags::NOFOLLOW | OFlags::CLOEXEC;
        let dir_flags = flags | OFlags::PATH | OFlags::DIRECTORY;
        let mut dir = open("/", dir_flags, Mode::empty())?;
        let path = root
            .strip_prefix('/')
            .ok_or_else(|| anyhow::anyhow!("relative path"))?;
        for part in path.split('/').chain(["logs"]) {
            ensure!(!matches!(part, "" | "." | ".."));
            dir = openat(&dir, part, dir_flags, Mode::empty())?;
        }
        let fd = openat(
            &dir,
            "latest.log",
            flags | OFlags::RDONLY | OFlags::NONBLOCK | OFlags::NOCTTY,
            Mode::empty(),
        )?;
        let f = File::from(fd);
        let meta = f.metadata()?;
        ensure!(meta.is_file() && std::os::unix::fs::MetadataExt::nlink(&meta) == 1);
        Ok(f)
    }

    pub fn logs(i: &Instance, limit: usize) -> Result<Value> {
        let mut f = log_file(&i.root)?;
        let meta = f.metadata()?;
        let start = meta.len().saturating_sub(65536);
        f.seek(SeekFrom::Start(start))?;
        let mut buf = Vec::new();
        f.take(65536).read_to_end(&mut buf)?;
        let mut lines = &buf[..];
        if start > 0 {
            lines = lines.splitn(2, |&b| b == b'\n').nth(1).unwrap_or_default()
        }
        Ok(json!({"instance":i.id,"mode":"events-only","events":events(lines,limit)}))
    }

    #[test]
    fn log_access_rejects_linked_files_and_directories() {
        use std::{fs, os::unix::fs::symlink};
        let dir = std::env::temp_dir().join(format!("moss-log-test-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let logs = dir.join("logs");
        let file = logs.join("latest.log");
        let link = dir.join("alias");
        let root = dir.to_str().unwrap();
        fs::create_dir(&logs).unwrap();
        fs::write(&file, "fixture").unwrap();
        assert!(log_file(root).is_ok());
        symlink(&dir, &link).unwrap();
        assert!(log_file(link.to_str().unwrap()).is_err());
        assert!(log_file(&format!("{root}/logs/..")).is_err());
        fs::remove_file(&link).unwrap();
        fs::hard_link(&file, &link).unwrap();
        assert!(log_file(root).is_err());
        fs::remove_file(&file).unwrap();
        symlink(&link, &file).unwrap();
        assert!(log_file(root).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }
}
