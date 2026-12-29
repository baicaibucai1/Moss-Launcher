use anyhow::{Context, Result, bail};
use mossbridge_protocol::v2::validate_server_id;
use mossbridge_protocol::{AccountMode, LoaderKind};
use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct BuildOptions {
    pub root: PathBuf,
    pub out: PathBuf,
    pub name: String,
    pub pack_version: String,
    pub minecraft: String,
    pub loader_kind: LoaderKind,
    pub loader_version: String,
    pub server: String,
    pub auto_join: bool,
    pub links: Option<PathBuf>,
    pub exclude: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PackOptions {
    pub root: PathBuf,
    pub out: PathBuf,
    pub name: String,
    pub pack_version: String,
    pub minecraft: String,
    pub loader_kind: LoaderKind,
    pub loader_version: String,
    pub server: String,
    pub auto_join: bool,
    pub exclude: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PackSource {
    pub directory: PathBuf,
    /// Project servers advertise a single release. Explicit --packs-dir is a standalone catalog.
    pub release: Option<(String, String)>,
}

#[derive(Clone, Debug)]
pub struct ServeOptions {
    pub limits: crate::serve::traffic::Limits,
    pub root: PathBuf,
    pub server_id: Option<String>,
    pub bind: String,
    pub port: u16,
    pub packs: Option<PackSource>,
    pub access_key: Option<String>,
    pub accounts_dir: PathBuf,
    pub account_mode: AccountMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MenuOptions {
    pub dir: PathBuf,
}

#[derive(Clone, Debug)]
pub enum Command {
    Build(BuildOptions),
    Pack(PackOptions),
    Inspect(PathBuf, bool),
    Serve(ServeOptions),
    Menu(MenuOptions),
    Help,
    Version,
}

pub fn parse<I>(arguments: I) -> Result<Command>
where
    I: IntoIterator<Item = String>,
{
    let arguments = arguments.into_iter().collect::<Vec<_>>();
    let Some(command) = arguments.first().map(String::as_str) else {
        return Ok(Command::Help);
    };

    match command {
        "-h" | "--help" | "help" => Ok(Command::Help),
        "-V" | "--version" | "version" => Ok(Command::Version),
        "build" => parse_build(&arguments[1..]).map(Command::Build),
        "pack" => parse_pack(&arguments[1..]).map(Command::Pack),
        "inspect" => parse_inspect(&arguments[1..]),
        "serve" => parse_serve(&arguments[1..]).map(Command::Serve),
        "menu" => parse_menu(&arguments[1..]),
        other => bail!("unknown command {other:?}; run --help for usage"),
    }
}

fn parse_menu(arguments: &[String]) -> Result<Command> {
    let mut dir = None;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--dir" => {
                if dir.is_some() {
                    bail!("--dir may only be specified once");
                }
                dir = Some(PathBuf::from(value(arguments, &mut index, "--dir")?));
            }
            "-h" | "--help" => return Ok(Command::Help),
            other => bail!("unknown menu option {other:?}"),
        }
        index += 1;
    }
    Ok(Command::Menu(MenuOptions {
        dir: dir.unwrap_or_else(|| PathBuf::from(".")),
    }))
}

fn parse_pack(arguments: &[String]) -> Result<PackOptions> {
    let mut root = None;
    let mut out = None;
    let mut name = "Moss Pack".to_string();
    let mut pack_version = None;
    let mut minecraft = "1.21.1".to_string();
    let mut loader_kind = LoaderKind::Vanilla;
    let mut loader_version = String::new();
    let mut server = None;
    let mut auto_join = true;
    let mut exclude = Vec::new();

    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--root" => root = Some(PathBuf::from(value(arguments, &mut index, "--root")?)),
            "--out" => out = Some(PathBuf::from(value(arguments, &mut index, "--out")?)),
            "--name" => name = value(arguments, &mut index, "--name")?,
            "--pack-version" => {
                pack_version = Some(value(arguments, &mut index, "--pack-version")?)
            }
            "--minecraft" => minecraft = value(arguments, &mut index, "--minecraft")?,
            "--loader-kind" => {
                loader_kind = parse_loader(value(arguments, &mut index, "--loader-kind")?)?
            }
            "--loader-version" => {
                loader_version = value(arguments, &mut index, "--loader-version")?
            }
            "--server" => server = Some(value(arguments, &mut index, "--server")?),
            "--no-auto-join" => auto_join = false,
            "--exclude" => exclude.push(value(arguments, &mut index, "--exclude")?),
            "-h" | "--help" => {
                print!("{}", help());
                std::process::exit(0);
            }
            other => bail!("unknown pack option {other:?}"),
        }
        index += 1;
    }

    Ok(PackOptions {
        root: root.ok_or_else(|| anyhow::anyhow!("--root is required"))?,
        out: out.ok_or_else(|| anyhow::anyhow!("--out is required"))?,
        name,
        pack_version: pack_version.ok_or_else(|| anyhow::anyhow!("--pack-version is required"))?,
        minecraft,
        loader_kind,
        loader_version,
        server: server.ok_or_else(|| anyhow::anyhow!("--server is required"))?,
        auto_join,
        exclude,
    })
}

fn parse_build(arguments: &[String]) -> Result<BuildOptions> {
    let mut root = None;
    let mut out = None;
    let mut name = "Moss Server".to_string();
    let mut pack_version = None;
    let mut minecraft = "1.21.1".to_string();
    let mut loader_kind = LoaderKind::Vanilla;
    let mut loader_version = String::new();
    let mut server = None;
    let mut auto_join = true;
    let mut links = None;
    let mut exclude = Vec::new();

    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--root" => root = Some(PathBuf::from(value(arguments, &mut index, "--root")?)),
            "--out" => out = Some(PathBuf::from(value(arguments, &mut index, "--out")?)),
            "--name" => name = value(arguments, &mut index, "--name")?,
            "--pack-version" => {
                pack_version = Some(value(arguments, &mut index, "--pack-version")?)
            }
            "--minecraft" => minecraft = value(arguments, &mut index, "--minecraft")?,
            "--loader-kind" => {
                loader_kind = parse_loader(value(arguments, &mut index, "--loader-kind")?)?
            }
            "--loader-version" => {
                loader_version = value(arguments, &mut index, "--loader-version")?
            }
            "--server" => server = Some(value(arguments, &mut index, "--server")?),
            "--no-auto-join" => auto_join = false,
            "--links" => links = Some(PathBuf::from(value(arguments, &mut index, "--links")?)),
            "--exclude" => exclude.push(value(arguments, &mut index, "--exclude")?),
            "-h" | "--help" => {
                print!("{}", help());
                std::process::exit(0);
            }
            other => bail!("unknown build option {other:?}"),
        }
        index += 1;
    }

    Ok(BuildOptions {
        root: root.ok_or_else(|| anyhow::anyhow!("--root is required"))?,
        out: out.ok_or_else(|| anyhow::anyhow!("--out is required"))?,
        name,
        pack_version: pack_version.ok_or_else(|| anyhow::anyhow!("--pack-version is required"))?,
        minecraft,
        loader_kind,
        loader_version,
        server: server.ok_or_else(|| anyhow::anyhow!("--server is required"))?,
        auto_join,
        links,
        exclude,
    })
}

fn parse_inspect(arguments: &[String]) -> Result<Command> {
    let mut root = None;
    let mut json = false;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--root" => root = Some(PathBuf::from(value(arguments, &mut index, "--root")?)),
            "--json" => json = true,
            "-h" | "--help" => {
                print!("{}", help());
                std::process::exit(0);
            }
            other => bail!("unknown inspect option {other:?}"),
        }
        index += 1;
    }
    Ok(Command::Inspect(
        root.ok_or_else(|| anyhow::anyhow!("--root is required"))?,
        json,
    ))
}

fn parse_serve(arguments: &[String]) -> Result<ServeOptions> {
    let mut limits = crate::serve::traffic::Limits::default();
    let mut root = None;
    let mut server_id = None;
    let mut bind = "0.0.0.0".to_string();
    let mut port = 35384_u16;
    let mut packs_dir = None;
    let mut access_key = None;
    let mut accounts_dir = PathBuf::from(".mossbridge-accounts");
    let mut account_mode = AccountMode::Offline;
    let mut index = 0;
    while index < arguments.len() {
        match arguments[index].as_str() {
            "--root" => root = Some(PathBuf::from(value(arguments, &mut index, "--root")?)),
            "--bind" => bind = value(arguments, &mut index, "--bind")?,
            "--max-downloads" => {
                limits.max_downloads = value(arguments, &mut index, "--max-downloads")?.parse()?
            }
            "--bandwidth-kib" => {
                limits.bandwidth_kib = value(arguments, &mut index, "--bandwidth-kib")?.parse()?
            }
            "--server-id" => {
                if server_id.is_some() {
                    bail!("--server-id may only be specified once");
                }
                let id = value(arguments, &mut index, "--server-id")?;
                validate_server_id(&id).context("invalid --server-id")?;
                server_id = Some(id);
            }
            "--packs-dir" => {
                packs_dir = Some(PathBuf::from(value(arguments, &mut index, "--packs-dir")?))
            }
            "--access-key" => access_key = Some(value(arguments, &mut index, "--access-key")?),
            "--accounts-dir" => {
                accounts_dir = PathBuf::from(value(arguments, &mut index, "--accounts-dir")?)
            }
            "--account-mode" => {
                account_mode = parse_account_mode(&value(arguments, &mut index, "--account-mode")?)?
            }
            "--port" => {
                let raw = value(arguments, &mut index, "--port")?;
                port = raw
                    .parse()
                    .map_err(|_| anyhow::anyhow!("invalid --port value {raw:?}"))?;
            }
            "-h" | "--help" => {
                print!("{}", help());
                std::process::exit(0);
            }
            other => bail!("unknown serve option {other:?}"),
        }
        index += 1;
    }
    let access_key = match access_key {
        Some(key) => Some(normalize_access_key(key)?),
        None => environment_key()?,
    };
    if account_mode == AccountMode::Managed && access_key.is_none() {
        bail!(
            "--account-mode managed requires --access-key or MOSSBRIDGE_ACCESS_KEY so registration cannot be claimed by guests"
        );
    }
    Ok(ServeOptions {
        limits,
        root: root.ok_or_else(|| anyhow::anyhow!("--root is required"))?,
        server_id,
        bind,
        port,
        packs: packs_dir.map(|directory| PackSource {
            directory,
            release: None,
        }),
        access_key,
        accounts_dir,
        account_mode,
    })
}

fn parse_account_mode(value: &str) -> Result<AccountMode> {
    match value.to_ascii_lowercase().as_str() {
        "offline" => Ok(AccountMode::Offline),
        "managed" => Ok(AccountMode::Managed),
        "mixed" => Ok(AccountMode::Mixed),
        _ => bail!("unknown account mode {value:?}; expected offline, managed, or mixed"),
    }
}

pub fn environment_key() -> Result<Option<String>> {
    match std::env::var("MOSSBRIDGE_ACCESS_KEY") {
        Ok(v) => Ok(Some(normalize_access_key(v)?)),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(e) => Err(e.into()),
    }
}
fn normalize_access_key(value: String) -> Result<String> {
    let value = value.trim().to_string();
    if !(8..=512).contains(&value.len()) || !value.bytes().all(|byte| byte.is_ascii_graphic()) {
        bail!("access key must be 8-512 visible ASCII characters without whitespace");
    }
    Ok(value)
}

fn value(arguments: &[String], index: &mut usize, flag: &str) -> Result<String> {
    *index += 1;
    arguments
        .get(*index)
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("{flag} requires a value"))
}

fn parse_loader(value: String) -> Result<LoaderKind> {
    match value.to_ascii_lowercase().as_str() {
        "vanilla" => Ok(LoaderKind::Vanilla),
        "fabric" => Ok(LoaderKind::Fabric),
        "quilt" => Ok(LoaderKind::Quilt),
        "forge" => Ok(LoaderKind::Forge),
        "neoforge" => Ok(LoaderKind::NeoForge),
        _ => bail!(
            "unknown loader kind {value:?}; expected vanilla, fabric, quilt, forge, or neoforge"
        ),
    }
}

pub fn help() -> &'static str {
    "Moss client update and server account service

Project commands (default directory is current directory):
  menu [--dir <dir>]            Chinese interactive project management menu
  init --server <host:port> [--dir <dir>]
  publish [--full] | doctor | serve --dir <dir>
  backup --dir <dir> [--keep 7] [--every-minutes 60] [--world-stopped <name>]
  verify [--root <publish-dir> | --dir <dir>] [--json]
  status [--dir <dir> | --addr <IP:port>]
  dashboard [--dir <dir>] [--json]    Live game, release, announcement and server mods
  diagnose [--dir <dir>]              Request 60 seconds of entity and chunk sampling
  announcement show | set <text> | clear [--dir <dir>] [--json]
  mods list [--dir <dir>] [--json]
  mods update <installed.jar> <incoming.jar> --stopped [--dir <dir>] [--json]
  mods rollback <installed.jar> <sha256> --stopped [--dir <dir>] [--json]
  panel [--dir <dir>] [--port 38481]  Local only, requires MOSSBRIDGE_ADMIN_KEY
  account list | enable <id> | disable <id> [--dir <dir> | --accounts-dir <dir>]
  invite create [--hours 24] | list | revoke <id> [--dir <dir> | --accounts-dir <dir>]
  Managed mode requires an access key. Invitations authorize one enrollment only on keyed servers.

Usage:
  mossbridge-server build --root <dir> --out <dir> --pack-version <version> --server <host:port> [options]
  mossbridge-server pack --root <dir> --out <dir> --pack-version <version> --server <host:port> [options]
  mossbridge-server inspect --root <publish-dir> [--json]
  mossbridge-server serve --root <publish-dir> [--server-id <uuid>] [--bind 0.0.0.0] [--port 35384] [--packs-dir <dir>] [--access-key <key>] [--accounts-dir <dir>] [--account-mode offline|managed|mixed]
  mossbridge-server serve --experimental-guest-sessions <temp-dir> --bind 127.0.0.1 --port 0 --server-id <uuid>
    Isolated loopback test only. Use a fresh moss-guest-* directory directly under the system temp directory.
    Only guest-policy.json is allowed, with serverId, reservedNames and restrictedNames (arrays of synthetic names),
    and optional ttlSeconds (1-600, default 600). No V1 routes, project configuration or forwarding.

Build options:
  --name <name>                 Server display name
  --minecraft <version>         Minecraft version, default 1.21.1
  --loader-kind <kind>          vanilla, fabric, quilt, forge, or neoforge
  --loader-version <version>    Loader version
  --no-auto-join                Launch to the main menu instead of joining directly
  --links <file.json>           Map client paths to external HTTP(S) URLs
  --exclude <glob>              Exclude additional files; repeatable

Pack options:
  --name <name>                 Instance display name
  --minecraft <version>         Minecraft version, default 1.21.1
  --loader-kind <kind>          vanilla, fabric, quilt, forge, or neoforge
  --loader-version <version>    Loader version
  --no-auto-join                Launch to the main menu instead of joining directly
  --exclude <glob>              Exclude additional files; repeatable

Serve options:
  --server-id <uuid>            Enable public GET /v2/server with a stable, nonzero lowercase UUID
  --max-downloads <1..48>       Concurrent file/pack downloads (default 8)
  --bandwidth-kib <rate>        Shared KiB/s, 0 for unlimited (default) or at least 64
  --packs-dir <dir>             Publish top-level .mrpack files as an authenticated catalog
  --access-key <key>            Bearer token for the pack catalog and account enrollment; or MOSSBRIDGE_ACCESS_KEY
  --accounts-dir <dir>          Account data directory outside the publish root, default .mossbridge-accounts
  --account-mode <mode>         offline, managed, or mixed; default offline
"
}

#[cfg(test)]
mod tests {
    use super::{Command, MenuOptions, normalize_access_key, parse, parse_account_mode};
    use mossbridge_protocol::AccountMode;
    use std::path::PathBuf;

    #[test]
    fn validates_access_keys_as_http_bearer_tokens() {
        assert_eq!(
            normalize_access_key("  0123456789abcdef  ".to_string()).unwrap(),
            "0123456789abcdef"
        );
        assert!(normalize_access_key("short".to_string()).is_err());
        assert!(normalize_access_key("        ".to_string()).is_err());
        assert!(normalize_access_key("密钥密钥密钥".to_string()).is_err());
        assert!(normalize_access_key("valid-token\nnext".to_string()).is_err());
    }

    #[test]
    fn parses_account_modes() {
        assert_eq!(parse_account_mode("offline").unwrap(), AccountMode::Offline);
        assert_eq!(parse_account_mode("MANAGED").unwrap(), AccountMode::Managed);
        assert_eq!(parse_account_mode("mixed").unwrap(), AccountMode::Mixed);
        assert!(parse_account_mode("online").is_err());
    }

    #[test]
    fn parses_account_serve_options() {
        let command = parse(
            [
                "serve",
                "--root",
                "public",
                "--accounts-dir",
                "state",
                "--account-mode",
                "Managed",
                "--access-key",
                "0123456789abcdef",
            ]
            .map(str::to_string),
        )
        .unwrap();
        let Command::Serve(options) = command else {
            panic!("expected serve command");
        };
        assert_eq!(options.root, PathBuf::from("public"));
        assert!(options.server_id.is_none());
        assert_eq!(options.accounts_dir, PathBuf::from("state"));
        assert_eq!(options.account_mode, AccountMode::Managed);
        assert_eq!(options.access_key.as_deref(), Some("0123456789abcdef"));
    }

    #[test]
    fn accepts_one_explicit_discovery_id_only() {
        let id = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";
        let args = ["serve", "--root", "public", "--server-id", id];
        let Command::Serve(options) = parse(args.map(str::to_string)).unwrap() else {
            panic!("expected serve command");
        };
        assert_eq!(options.server_id.as_deref(), Some(id));
        for invalid in [
            "",
            "play.example.com",
            "00000000-0000-0000-0000-000000000000",
        ] {
            assert!(
                parse(["serve", "--root", "public", "--server-id", invalid].map(str::to_string))
                    .is_err()
            );
        }
        assert!(
            parse(
                args.into_iter()
                    .chain(["--server-id", id])
                    .map(str::to_string)
            )
            .is_err()
        );
    }

    #[test]
    fn managed_mode_requires_registration_auth() {
        let error =
            parse(["serve", "--root", "public", "--account-mode", "managed"].map(str::to_string))
                .unwrap_err();
        assert!(error.to_string().contains("requires --access-key"));
    }

    #[test]
    fn parses_menu_directory_and_rejects_invalid_options() {
        let Command::Menu(options) = parse(["menu"].map(str::to_string)).unwrap() else {
            panic!("expected menu command");
        };
        assert_eq!(
            options,
            MenuOptions {
                dir: PathBuf::from(".")
            }
        );

        let Command::Menu(options) = parse(["menu", "--dir", "realm"].map(str::to_string)).unwrap()
        else {
            panic!("expected menu command");
        };
        assert_eq!(
            options,
            MenuOptions {
                dir: PathBuf::from("realm")
            }
        );

        assert!(matches!(
            parse(["menu", "--help"].map(str::to_string)).unwrap(),
            Command::Help
        ));
        assert!(parse(["menu", "--dir"].map(str::to_string)).is_err());
        assert!(parse(["menu", "--dir", "a", "--dir", "b"].map(str::to_string)).is_err());
        assert!(parse(["menu", "--unknown"].map(str::to_string)).is_err());
    }
}
