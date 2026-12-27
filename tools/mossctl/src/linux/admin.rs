//! Host-side administration. Never called with data from the Agent command dispatcher.
use super::{CONFIG, config_file, now};
use crate::policy::{Agent, Config, id_ok};
use anyhow::{Context, Result, bail, ensure};
use rustix::process::geteuid;
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::process::{Command, Stdio};

const DIR: &str = "/etc/moss-control";

fn revision() -> Result<u64> {
    let mut bytes = [0; 8];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    // Keep revisions nonzero and exactly representable by JSON clients.
    Ok((u64::from_le_bytes(bytes) & ((1 << 53) - 1)).max(1))
}

pub(super) fn lock_dir() -> Result<File> {
    let dir = config_dir()?;
    dir.lock()?;
    Ok(dir)
}

pub(super) fn config_dir() -> Result<File> {
    ensure!(geteuid().is_root(), "root required");
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::DIRECTORY).bits() as i32)
        .open(DIR)?;
    let meta = dir.metadata()?;
    ensure!(
        meta.uid() == 0 && meta.gid() != 0 && meta.mode() & 0o7777 == 0o2750,
        "unsafe configuration directory"
    );
    Ok(dir)
}

fn save(lock: &File, mode: &str, input: &[u8]) -> Result<()> {
    let meta = lock.metadata()?;
    let dir = DIR;
    let temp = format!("{dir}/.new-{}", std::process::id());
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o640)
        .open(&temp)?;
    let saved = (|| -> Result<()> {
        // The setgid parent assigns the worker group even under a root umask of 0077.
        ensure!(
            f.metadata()?.gid() == meta.gid(),
            "wrong configuration group"
        );
        f.set_permissions(fs::Permissions::from_mode(0o640))?;
        f.write_all(input)?;
        f.sync_all()?;
        if mode == "init" {
            fs::hard_link(&temp, CONFIG)?;
        } else {
            let current = fs::symlink_metadata(CONFIG)?;
            ensure!(
                current.is_file() && current.uid() == 0 && current.mode() & 0o022 == 0,
                "unsafe configuration file"
            );
            fs::rename(&temp, CONFIG)?;
        }
        lock.sync_all()?;
        Ok(())
    })();
    let _ = fs::remove_file(&temp);
    saved
}

pub(super) fn journal(entry: &Value) -> bool {
    Command::new("/usr/bin/logger")
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .args(["-t", "moss-control", "--", &entry.to_string()])
        .status()
        .is_ok_and(|s| s.success())
}

fn record(event: Value) {
    let entry = json!({"event":"moss.policy","uid":0,"change":event});
    if !journal(&entry) {
        eprintln!("warning: policy saved, audit delivery failed");
    }
    println!("{event}");
}

pub(super) fn configure(mode: &str) -> Result<bool> {
    let mut input = Vec::new();
    io::stdin().take(65537).read_to_end(&mut input)?;
    let mut config = Config::parse(&input).context("invalid config")?;
    let event =
        json!({"operation":mode,"instances":config.instances.len(),"agents":config.agents.len()});
    if mode == "check" {
        println!("{event}");
    } else {
        let lock = lock_dir()?;
        for agent in &mut config.agents {
            agent.revision = revision()?;
        }
        let bytes = serde_json::to_vec_pretty(&config)?;
        Config::parse(&bytes)?;
        save(&lock, mode, &bytes)?;
        record(event);
    }
    Ok(true)
}

fn unix_identity(user: &str, flag: &str) -> Result<String> {
    ensure!(id_ok(user) && user != "owner", "invalid agent name");
    let output = Command::new("/usr/bin/id")
        .env_clear()
        .args([flag, "--", user])
        .output()?;
    ensure!(output.status.success(), "unknown agent account");
    Ok(String::from_utf8(output.stdout)?.trim().to_owned())
}

fn grant(
    config: &mut Config,
    user: &str,
    uid: u32,
    instance: &str,
    ttl: u64,
    logs: bool,
    time: u64,
) -> Result<Value> {
    ensure!((1..=86400).contains(&ttl), "TTL must be 1..86400 seconds");
    ensure!(
        !config.agents.iter().any(|a| a.uid == uid || a.id == user),
        "revoke the previous binding first"
    );
    ensure!(
        config.instances.iter().any(|i| i.id == instance),
        "unknown instance"
    );
    let expires_at = time.checked_add(ttl).context("invalid expiry")?;
    config.agents.push(Agent {
        id: user.into(),
        uid,
        instances: vec![instance.into()],
        expires_at,
        revision: revision()?,
        logs,
    });
    Ok(
        json!({"operation":"grant","agent":user,"instance":instance,"logs":logs,"expiresAt":expires_at}),
    )
}

pub(super) fn agents(args: &[String]) -> Result<bool> {
    let lock = lock_dir()?;
    let mut config = config_file()?;
    let cmd: Vec<_> = args.iter().map(String::as_str).collect();
    let event = match cmd.as_slice() {
        ["list"] => {
            println!("{}", json!({"agents":config.agents,"now":now()?}));
            return Ok(true);
        }
        ["grant", user, instance, ttl, opt @ ..] if matches!(opt, [] | ["--logs"]) => {
            let uid = unix_identity(user, "-u")?.parse()?;
            ensure!(
                unix_identity(user, "-Gn")? == "moss-control",
                "expected a dedicated moss-control account"
            );
            grant(
                &mut config,
                user,
                uid,
                instance,
                ttl.parse()?,
                !opt.is_empty(),
                now()?,
            )?
        }
        ["revoke", id] => {
            let index = config
                .agents
                .iter()
                .position(|a| a.id == *id)
                .context("unknown agent")?;
            config.agents.remove(index);
            json!({"operation":"revoke","agent":id})
        }
        _ => bail!("agents list | grant USER INSTANCE TTL_SECONDS [--logs] | revoke ID"),
    };
    let bytes = serde_json::to_vec_pretty(&config)?;
    Config::parse(&bytes)?;
    save(&lock, "configure", &bytes)?;
    record(event);
    Ok(true)
}

#[test]
fn grant_is_bounded_scoped_and_never_silently_replaces_a_binding() {
    let mut config = Config::parse(include_bytes!("../../deploy/example.json")).unwrap();
    for (instance, ttl) in [("missing", 60), ("survival", 0), ("survival", 86401)] {
        assert!(grant(&mut config, "qa", 1234, instance, ttl, false, 100).is_err());
    }
    grant(&mut config, "qa", 1234, "survival", 60, false, 100).unwrap();
    assert!(grant(&mut config, "other", 1234, "survival", 60, true, 100).is_err());
    assert!(grant(&mut config, "qa", 888, "survival", 60, true, 100).is_err());
    let encoded = serde_json::to_vec_pretty(&config).unwrap();
    let persisted = Config::parse(&encoded).unwrap();
    assert!(persisted.authenticate(1234, 159).is_some());
    assert!(persisted.authenticate(1234, 160).is_none());
    assert!(!persisted.agents[0].logs);
}
