use crate::{accounts, args, builder, serve, verify};
use anyhow::{Context, Result, bail, ensure};
use mossbridge_protocol::{AccountMode, LoaderKind, ServerManifest};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    net::{IpAddr, SocketAddr, TcpStream},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Project {
    #[serde(default)]
    limits: serve::traffic::Limits,
    name: String,
    server: String,
    server_id: String,
    pack_version: String,
    minecraft: String,
    loader_kind: LoaderKind,
    loader_version: String,
    auto_join: bool,
    bind: IpAddr,
    port: u16,
    account_mode: AccountMode,
    exclude: Vec<String>,
}

fn sync_port(server: &str) -> Result<u16> {
    builder::validate_server_address(server)?;
    url::Url::parse(&format!("tcp://{server}"))?
        .port()
        .unwrap_or(25565)
        .checked_add(1)
        .context("game port has no next port")
}

fn init(dir: &Path, server: String) -> Result<()> {
    let port = sync_port(&server)?;
    let mut random = [0u8; 16];
    getrandom::fill(&mut random).map_err(|e| anyhow::anyhow!("{e}"))?;
    random[6] = (random[6] & 15) | 64;
    random[8] = (random[8] & 63) | 128;
    let h = hex::encode(random);
    let project = Project {
        limits: Default::default(),
        name: "Moss Server".into(),
        server,
        server_id: format!(
            "{}-{}-{}-{}-{}",
            &h[..8],
            &h[8..12],
            &h[12..16],
            &h[16..20],
            &h[20..]
        ),
        pack_version: "1.0.0".into(),
        minecraft: "1.21.1".into(),
        loader_kind: LoaderKind::Vanilla,
        loader_version: String::new(),
        auto_join: true,
        bind: "127.0.0.1".parse()?,
        port,
        account_mode: AccountMode::Offline,
        exclude: vec![],
    };
    fs::create_dir_all(dir)?;
    let path = dir.join("mossbridge.json");
    ensure!(!path.exists(), "mossbridge.json already exists");
    for folder in ["client", "public", "packs"] {
        fs::create_dir_all(dir.join(folder))?;
    }
    accounts::Accounts::open(
        &dir.join("accounts"),
        Some(&dir.join("public")),
        project.account_mode,
        Some(project.server.clone()),
        false,
    )?;
    let mut file = fs::File::create_new(&path)?;
    file.write_all(&serde_json::to_vec_pretty(&project)?)?;
    file.sync_all()?;
    println!(
        "Created {}. Edit settings, populate client/ and run publish --dir {}",
        path.display(),
        dir.display()
    );
    Ok(())
}

pub(crate) fn take(args: &mut Vec<String>, key: &str) -> Result<Option<String>> {
    let Some(index) = args.iter().position(|s| s == key) else {
        return Ok(None);
    };
    ensure!(
        args.get(index + 1)
            .is_some_and(|v| !v.is_empty() && !v.starts_with("--")),
        "missing value for {key}"
    );
    args.remove(index);
    Ok(Some(args.remove(index)))
}

fn verify_output(root: &Path, json: bool) -> Result<()> {
    let count = verify::check(root)?;
    if json {
        println!("{}", json!({"ok":true,"verifiedLocalFiles":count}))
    } else {
        println!("Verified manifest and {count} local file(s). External downloads not fetched.")
    }
    Ok(())
}

fn health(address: SocketAddr) -> Result<()> {
    let timeout = Duration::from_secs(4);
    let mut stream =
        TcpStream::connect_timeout(&address, timeout).context("connect to update service")?;
    stream.set_read_timeout(Some(timeout))?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "GET /healthz HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )?;
    let mut response = String::new();
    stream.take(8192).read_to_string(&mut response)?;
    let (head, body) = response
        .split_once("\r\n\r\n")
        .context("missing HTTP response")?;
    ensure!(
        head.starts_with("HTTP/1.1 200 ")
            && serde_json::from_str::<serde_json::Value>(body)?["ok"] == true,
        "update service unhealthy"
    );
    println!(
        "{}",
        json!({"ok":true,"endpoint":address,"service":"mossbridge-update"})
    );
    Ok(())
}

fn load(dir: &Path) -> Result<Project> {
    let project: Project = serde_json::from_slice(
        &fs::read(dir.join("mossbridge.json"))
            .context("missing mossbridge.json; run init first")?,
    )?;
    mossbridge_protocol::v2::validate_server_id(&project.server_id)?;
    builder::validate_server_address(&project.server)?;
    builder::validate_metadata("name", &project.name, 200)?;
    builder::validate_metadata("minecraft", &project.minecraft, 64)?;
    builder::validate_metadata("pack version", &project.pack_version, 128)?;
    if project.loader_kind != LoaderKind::Vanilla {
        builder::validate_metadata("loader version", &project.loader_version, 64)?;
    }
    ensure!(project.port != 0, "port must be nonzero");
    project.limits.validate()?;
    Ok(project)
}

pub fn run(command: &str, mut args: Vec<String>) -> Result<()> {
    let base = take(&mut args, "--dir")?;
    let dir = PathBuf::from(base.as_deref().unwrap_or("."));
    if command == "backup" {
        load(&dir)?;
        return crate::backup::run(&dir.canonicalize()?, args);
    }
    if matches!(
        command,
        "dashboard" | "diagnose" | "announcement" | "mods" | "panel"
    ) {
        let p = load(&dir)?;
        let project = crate::admin::Project {
            dir: dir.canonicalize()?,
            name: p.name,
            server: p.server,
            version: p.pack_version,
        };
        return crate::admin::run(project, command, args);
    }
    if matches!(command, "account" | "invite") {
        let explicit = take(&mut args, "--accounts-dir")?;
        ensure!(
            explicit.is_none() || base.is_none(),
            "choose either --accounts-dir or --dir"
        );
        let path = explicit
            .map(PathBuf::from)
            .unwrap_or_else(|| dir.join("accounts"));
        args.insert(0, command.to_owned());
        println!("{}", accounts::manage(&path, &args)?);
        return Ok(());
    }
    if command == "verify" {
        let root = take(&mut args, "--root")?;
        ensure!(
            root.is_none() || base.is_none(),
            "choose either --root or --dir"
        );
        ensure!(
            args.is_empty() || args == ["--json"],
            "unexpected verify option"
        );
        return verify_output(
            &root
                .map(PathBuf::from)
                .unwrap_or_else(|| dir.join("public")),
            !args.is_empty(),
        );
    }
    if command == "init" {
        let server = take(&mut args, "--server")?.context("--server is required")?;
        ensure!(args.is_empty(), "unexpected init option");
        return init(&dir, server);
    }
    if command == "status"
        && let Some(address) = take(&mut args, "--addr")?
    {
        ensure!(args.is_empty() && base.is_none(), "use --addr or --dir");
        return health(address.parse().context("expected IP:port")?);
    }
    let full = command == "publish" && args == ["--full"];
    ensure!(full || args.is_empty(), "unexpected {command} option");
    let p = load(&dir)?;
    let root = dir.join("public");
    let accounts_dir = dir.join("accounts");
    let packs_dir = dir.join("packs");
    match command {
        "publish" => {
            let _guard = crate::admin::locked(&dir)?;
            let index_path = dir.join(".admin/publish-v1.json");
            let mut index = crate::index::Index::load(&index_path, full)?;
            builder::publish(
                &args::BuildOptions {
                    root: dir.join("client"),
                    out: root.clone(),
                    name: p.name,
                    pack_version: p.pack_version,
                    minecraft: p.minecraft,
                    loader_kind: p.loader_kind,
                    loader_version: p.loader_version,
                    server: p.server,
                    auto_join: p.auto_join,
                    links: None,
                    exclude: p.exclude,
                },
                &mut index,
            )?;
            let count = verify::check_indexed(&root, Some(&mut index))?;
            index.save(&index_path)?;
            println!("Verified manifest and {count} local file(s).");
            Ok(())
        }
        "status" => health(SocketAddr::new(
            if p.bind.is_unspecified() {
                if p.bind.is_ipv4() {
                    std::net::Ipv4Addr::LOCALHOST.into()
                } else {
                    std::net::Ipv6Addr::LOCALHOST.into()
                }
            } else {
                p.bind
            },
            p.port,
        )),
        "doctor" | "serve" => {
            verify_output(&root, false)?;
            let manifest: ServerManifest =
                serde_json::from_slice(&fs::read(root.join("manifest.json"))?)?;
            ensure!(
                manifest.server.as_ref() == Some(&p.server)
                    && manifest.name == p.name
                    && manifest.pack_version == p.pack_version
                    && manifest.minecraft.as_ref() == Some(&p.minecraft)
                    && manifest.auto_join == Some(p.auto_join)
                    && manifest
                        .loader
                        .as_ref()
                        .is_some_and(|l| l.kind == p.loader_kind && l.version == p.loader_version),
                "manifest differs from project settings; run publish"
            );
            let key = args::environment_key()?;
            ensure!(
                p.account_mode != AccountMode::Managed || key.is_some(),
                "managed mode requires MOSSBRIDGE_ACCESS_KEY"
            );
            if command == "doctor" {
                ensure!(
                    packs_dir.is_dir() && dir.join("client").is_dir(),
                    "missing client or packs directory"
                );
                ensure!(
                    !packs_dir.canonicalize()?.starts_with(root.canonicalize()?)
                        && !accounts_dir
                            .canonicalize()?
                            .starts_with(root.canonicalize()?),
                    "private directory inside public"
                );
                accounts::manage(&accounts_dir, &["account".into(), "list".into()])?;
                if Some(p.port) != sync_port(&p.server).ok() {
                    eprintln!(
                        "warning: nonstandard discovery port; configure HTTPS proxy or well-known manifest"
                    );
                }
                println!(
                    "Configuration OK. Game {} / update {}:{}. Remote discovery requires HTTPS via reverse proxy.",
                    p.server, p.bind, p.port
                );
                Ok(())
            } else {
                serve::serve(&args::ServeOptions {
                    limits: p.limits,
                    root,
                    server_id: Some(p.server_id),
                    bind: p.bind.to_string(),
                    port: p.port,
                    packs: Some(args::PackSource {
                        directory: packs_dir,
                        release: Some((manifest.name, manifest.pack_version)),
                    }),
                    access_key: key,
                    accounts_dir,
                    account_mode: p.account_mode,
                })
            }
        }
        _ => bail!("unknown project command"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn port_rules() {
        assert_eq!(sync_port("mc.example.com").unwrap(), 25566);
        assert_eq!(sync_port("[::1]:35383").unwrap(), 35384);
        assert!(sync_port("example.com:65535").is_err());
    }
}
