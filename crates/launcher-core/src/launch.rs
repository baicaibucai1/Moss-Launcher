use crate::arguments::{OsContext, collect_arguments};
use crate::auth::AuthSession;
use crate::paths::{GamePaths, safe_absolute_directory};
use crate::process::hide_console_window;
use crate::version::InstalledVersion;
use anyhow::{Context, Result};
use md5::{Digest, Md5};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum GamePriority {
    Low,
    BelowNormal,
    #[default]
    Normal,
    AboveNormal,
    High,
}

#[cfg(windows)]
impl GamePriority {
    fn creation_flags(self) -> u32 {
        // CommandExt::creation_flags replaces all previous flags.
        crate::process::CREATE_NO_WINDOW
            | match self {
                Self::Low => 0x40,
                Self::BelowNormal => 0x4000,
                Self::Normal => 0x20,
                Self::AboveNormal => 0x8000,
                Self::High => 0x80,
            }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct GameOptionsOverride<'a> {
    pub fullscreen: bool,
    pub world: Option<&'a str>,
}

#[derive(Clone, Debug)]
pub struct LaunchConfig {
    pub java: PathBuf,
    pub username: String,
    pub uuid: Option<String>,
    pub memory_mb: u32,
    pub width: u32,
    pub height: u32,
    pub game_dir: PathBuf,
    pub server: Option<String>,
    pub auth: Option<AuthSession>,
    pub environment: Vec<(String, String)>,
    pub extra_jvm_args: Vec<String>,
    pub extra_game_args: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct PreparedLaunch {
    pub java: PathBuf,
    pub jvm_args: Vec<String>,
    pub main_class: String,
    pub game_args: Vec<String>,
    pub game_dir: PathBuf,
    pub environment: Vec<(String, String)>,
}

pub fn launch(
    version: &InstalledVersion,
    paths: &GamePaths,
    config: &LaunchConfig,
) -> Result<Child> {
    prepare_launch(version, paths, config)?.spawn()
}

pub fn prepare_launch(
    version: &InstalledVersion,
    paths: &GamePaths,
    config: &LaunchConfig,
) -> Result<PreparedLaunch> {
    prepare_launch_with_options(version, paths, config, GameOptionsOverride::default())
}

pub fn prepare_launch_with_options(
    version: &InstalledVersion,
    paths: &GamePaths,
    config: &LaunchConfig,
    options: GameOptionsOverride<'_>,
) -> Result<PreparedLaunch> {
    let mut config = LaunchConfig {
        game_dir: absolute_game_dir(&config.game_dir)?,
        ..config.clone()
    };
    config.server = config
        .server
        .map(|server| server.trim().to_string())
        .filter(|server| !server.is_empty());
    let config = &config;

    safe_absolute_directory(&config.game_dir)
        .with_context(|| format!("create game directory {}", config.game_dir.display()))?;
    safe_absolute_directory(&version.natives_dir)
        .with_context(|| format!("create natives directory {}", version.natives_dir.display()))?;

    let uuid = config
        .auth
        .as_ref()
        .map(|auth| auth.uuid.clone())
        .or_else(|| config.uuid.clone().filter(|value| !value.is_empty()))
        .unwrap_or_else(|| offline_uuid(&config.username));
    let classpath = version
        .classpath
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(GamePaths::classpath_separator());

    let mut features = build_feature_flags(
        config.width > 0 && config.height > 0,
        config.server.as_deref(),
    );

    let quick_play_path = config.game_dir.join("quickPlay.log");
    let mut substitutions =
        launch_substitutions(version, paths, config, &uuid, &classpath, &quick_play_path);
    if let Some(world) = options.world {
        anyhow::ensure!(
            config.server.is_none()
                && !world.trim().is_empty()
                && !world.starts_with('-')
                && !world.ends_with(['.', ' '])
                && !world.contains(['/', '\\', ':', '$'])
                && !world.chars().any(char::is_control),
            "单人存档名称无效或与联机目标冲突"
        );
        features.insert("has_quick_plays_support".into(), true);
        features.insert("is_quick_play_singleplayer".into(), true);
        substitutions.insert("quickPlaySingleplayer".into(), world.into());
    }
    let os = OsContext::default();

    let mut jvm_args = vec![
        format!("-Xmx{}M", config.memory_mb.max(512)),
        format!("-Xms{}M", config.memory_mb.clamp(128, 512)),
        "-Dfile.encoding=UTF-8".to_string(),
    ];

    if let Some(logging_config) = &version.logging_config {
        jvm_args.push(format!(
            "-Dlog4j.configurationFile={}",
            logging_config.display()
        ));
    }
    jvm_args.extend(config.extra_jvm_args.iter().cloned());

    let jvm_section = version
        .version_json
        .get("arguments")
        .and_then(|value| value.get("jvm"));
    if let Some(jvm_section) = jvm_section {
        jvm_args.extend(collect_arguments(
            jvm_section,
            &features,
            &os,
            &substitutions,
        ));
    } else if let Some(legacy_args) = version
        .version_json
        .get("minecraftArguments")
        .and_then(Value::as_str)
    {
        // Legacy fallback. 1.21.1 uses arguments.jvm/game, but keeping this
        // branch avoids a hard failure when old version JSON is tested.
        let mut game_args = legacy_args
            .split_whitespace()
            .map(|value| crate::arguments::substitute(value, &substitutions))
            .collect::<Vec<_>>();
        finish_game_args(&mut game_args, config, options)?;
        jvm_args.push("-cp".to_string());
        jvm_args.push(classpath.clone());
        let main_class = required_str(&version.version_json, "mainClass")?;
        return Ok(PreparedLaunch {
            java: config.java.clone(),
            jvm_args,
            main_class: main_class.to_string(),
            game_args,
            game_dir: config.game_dir.clone(),
            environment: config.environment.clone(),
        });
    }

    let game_section = version
        .version_json
        .get("arguments")
        .and_then(|value| value.get("game"))
        .context("version JSON has no arguments.game")?;
    let mut game_args = collect_arguments(game_section, &features, &os, &substitutions);
    finish_game_args(&mut game_args, config, options)?;
    let main_class = required_str(&version.version_json, "mainClass")?;

    Ok(PreparedLaunch {
        java: config.java.clone(),
        jvm_args,
        main_class: main_class.to_string(),
        game_args,
        game_dir: config.game_dir.clone(),
        environment: config.environment.clone(),
    })
}

fn option_name(argument: &str) -> &str {
    argument.split_once('=').map_or(argument, |(key, _)| key)
}

fn finish_game_args(
    args: &mut Vec<String>,
    config: &LaunchConfig,
    options: GameOptionsOverride<'_>,
) -> Result<()> {
    let extra = &config.extra_game_args;
    if let Some(world) = options.world {
        // Require actual support in the resolved version, before adding custom arguments.
        anyhow::ensure!(
            args.windows(2)
                .any(|pair| pair[0] == "--quickPlaySingleplayer" && pair[1] == world),
            "此版本未提供单人世界快速启动，请进入游戏后手动选择存档"
        );
        let targets = args
            .iter()
            .chain(extra)
            .filter(|arg| {
                matches!(
                    option_name(arg),
                    "--quickPlaySingleplayer"
                        | "--quickPlayMultiplayer"
                        | "--quickPlayRealms"
                        | "--server"
                        | "--port"
                        | "--world"
                )
            })
            .count();
        anyhow::ensure!(
            targets == 1 && !extra.iter().any(|arg| option_name(arg) == "--gameDir"),
            "现有游戏参数与单人世界快速启动冲突"
        );
    }
    // Explicit instance arguments take precedence over the version's defaults.
    for (name, value) in [
        ("--width", config.width),
        ("--height", config.height),
        ("--fullscreen", 0),
    ] {
        let explicit = extra.iter().any(|arg| option_name(arg) == name);
        let mut found = false;
        let mut i = 0;
        while i < args.len() {
            if option_name(&args[i]) != name {
                i += 1;
                continue;
            }
            let takes_value = args[i] == name && name != "--fullscreen";
            let count = if takes_value && args.get(i + 1).is_some_and(|v| !v.starts_with("--")) {
                2
            } else {
                1
            };
            if explicit || found {
                args.drain(i..i + count);
            } else {
                found = true;
                i += count;
            }
        }
        if !found && !explicit {
            if name == "--fullscreen" && options.fullscreen {
                args.push(name.into());
            } else if value != 0 && config.width != 0 && config.height != 0 {
                args.extend([name.into(), value.to_string()]);
            }
        }
    }
    args.extend(extra.iter().cloned());
    Ok(())
}

impl PreparedLaunch {
    pub fn command(&self) -> Command {
        let mut command = Command::new(&self.java);
        command
            .args(&self.jvm_args)
            .arg(&self.main_class)
            .args(&self.game_args)
            .current_dir(&self.game_dir)
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit());
        for (name, value) in &self.environment {
            command.env(name, value);
        }
        hide_console_window(&mut command);
        command
    }

    pub fn spawn(&self) -> Result<Child> {
        self.spawn_with_priority(GamePriority::Normal)
    }

    pub fn spawn_with_priority(&self, priority: GamePriority) -> Result<Child> {
        println!(
            "Launching Minecraft with {} (memory {})",
            self.java.display(),
            self.jvm_args
                .iter()
                .find(|argument| argument.starts_with("-Xmx"))
                .cloned()
                .unwrap_or_default()
        );
        let mut command = self.command();
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(priority.creation_flags());
        }
        #[cfg(not(windows))]
        let _ = priority;
        command
            .spawn()
            .with_context(|| format!("spawn Java process {}", self.java.display()))
    }
}

fn build_feature_flags(has_custom_resolution: bool, server: Option<&str>) -> HashMap<String, bool> {
    let quick_play_multiplayer = server.is_some_and(|value| !value.trim().is_empty());
    let mut features = HashMap::new();
    features.insert("has_custom_resolution".to_string(), has_custom_resolution);
    features.insert(
        "has_quick_plays_support".to_string(),
        quick_play_multiplayer,
    );
    features.insert(
        "is_quick_play_multiplayer".to_string(),
        quick_play_multiplayer,
    );
    features.insert("is_demo_user".to_string(), false);
    features.insert("is_quick_play_singleplayer".to_string(), false);
    features.insert("is_quick_play_realms".to_string(), false);
    features
}

fn launch_substitutions(
    version: &InstalledVersion,
    paths: &GamePaths,
    config: &LaunchConfig,
    uuid: &str,
    classpath: &str,
    quick_play_path: &std::path::Path,
) -> HashMap<String, String> {
    let mut substitutions = HashMap::new();
    substitutions.insert("natives_directory".into(), display(&version.natives_dir));
    substitutions.insert("launcher_name".into(), crate::LAUNCHER_NAME.into());
    substitutions.insert("launcher_version".into(), crate::LAUNCHER_VERSION.into());
    substitutions.insert("classpath".into(), classpath.to_string());
    substitutions.insert(
        "classpath_separator".into(),
        GamePaths::classpath_separator().to_string(),
    );
    substitutions.insert("library_directory".into(), display(&paths.libraries_dir()));
    substitutions.insert("version_name".into(), version.id.clone());
    substitutions.insert(
        "version_type".into(),
        version
            .version_json
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("release")
            .to_string(),
    );
    substitutions.insert("game_directory".into(), display(&config.game_dir));
    substitutions.insert("assets_root".into(), display(&version.assets_dir));
    substitutions.insert("game_assets".into(), display(&version.assets_dir));
    substitutions.insert("assets_index_name".into(), version.asset_index_id.clone());
    let (username, access_token, client_id, xuid, user_type) = config
        .auth
        .as_ref()
        .map(|auth| {
            (
                auth.username.clone(),
                auth.access_token.clone(),
                auth.client_id.clone(),
                auth.xuid.clone(),
                "msa",
            )
        })
        .unwrap_or_else(|| {
            (
                config.username.clone(),
                "0".to_string(),
                "0".to_string(),
                "0".to_string(),
                "legacy",
            )
        });
    substitutions.insert("auth_player_name".into(), username);
    substitutions.insert("auth_uuid".into(), uuid.to_string());
    substitutions.insert("auth_access_token".into(), access_token);
    substitutions.insert("clientid".into(), client_id);
    substitutions.insert("auth_xuid".into(), xuid);
    substitutions.insert("user_type".into(), user_type.into());
    substitutions.insert("resolution_width".into(), config.width.max(854).to_string());
    substitutions.insert(
        "resolution_height".into(),
        config.height.max(480).to_string(),
    );
    substitutions.insert("quickPlayPath".into(), display(quick_play_path));
    substitutions.insert(
        "quickPlayMultiplayer".into(),
        config.server.clone().unwrap_or_default(),
    );
    substitutions.insert("quickPlaySingleplayer".into(), String::new());
    substitutions.insert("quickPlayRealms".into(), String::new());
    substitutions
}

pub fn offline_uuid(username: &str) -> String {
    let mut hasher = Md5::new();
    hasher.update(format!("OfflinePlayer:{username}").as_bytes());
    let mut bytes: [u8; 16] = hasher.finalize().into();
    bytes[6] = (bytes[6] & 0x0f) | 0x30;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;

    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0],
        bytes[1],
        bytes[2],
        bytes[3],
        bytes[4],
        bytes[5],
        bytes[6],
        bytes[7],
        bytes[8],
        bytes[9],
        bytes[10],
        bytes[11],
        bytes[12],
        bytes[13],
        bytes[14],
        bytes[15]
    )
}

fn required_str<'a>(value: &'a Value, key: &str) -> Result<&'a str> {
    value
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("missing string field {key}"))
}

fn display(path: &std::path::Path) -> String {
    path.to_string_lossy().into_owned()
}

fn absolute_game_dir(path: &std::path::Path) -> Result<PathBuf> {
    std::path::absolute(path)
        .with_context(|| format!("resolve absolute game directory {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::{
        LaunchConfig, absolute_game_dir, build_feature_flags, launch_substitutions, offline_uuid,
    };
    use crate::arguments::{OsContext, collect_arguments};
    use crate::auth::AuthSession;
    use crate::paths::GamePaths;
    use crate::version::InstalledVersion;
    use serde_json::json;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};

    fn fixture(root: &Path) -> (InstalledVersion, GamePaths, LaunchConfig) {
        let version = InstalledVersion {
            id: "test".into(),
            version_json: json!({
                "mainClass": "test.Main",
                "arguments": {"jvm": [], "game": [
                    {"rules":[{"action":"allow","features":{"has_custom_resolution":true}}],
                     "value":["--width","${resolution_width}","--height","${resolution_height}"]},
                    {"rules":[{"action":"allow","features":{"has_quick_plays_support":true}}],
                     "value":["--quickPlayPath","${quickPlayPath}"]},
                    {"rules":[{"action":"allow","features":{"is_quick_play_singleplayer":true}}],
                     "value":["--quickPlaySingleplayer","${quickPlaySingleplayer}"]},
                    {"rules":[{"action":"allow","features":{"is_quick_play_multiplayer":true}}],
                     "value":["--quickPlayMultiplayer","${quickPlayMultiplayer}"]}
                ]}
            }),
            client_jar: PathBuf::new(),
            classpath: vec![],
            natives_dir: root.join("natives"),
            assets_dir: root.join("assets"),
            asset_index_id: "17".into(),
            logging_config: None,
            required_java_major: 21,
        };
        let config = LaunchConfig {
            java: "never-run".into(),
            username: "Player".into(),
            uuid: None,
            memory_mb: 1024,
            width: 1536,
            height: 864,
            game_dir: root.join("game"),
            server: None,
            auth: None,
            environment: vec![],
            extra_game_args: vec![],
            extra_jvm_args: vec![],
        };
        (version, GamePaths::new(root), config)
    }

    #[test]
    fn world_is_one_argument_and_never_a_multiplayer_target() {
        let temp = tempfile::tempdir().unwrap();
        let (version, paths, mut config) = fixture(temp.path());
        let options = super::GameOptionsOverride {
            world: Some("苔藓 小屋"),
            fullscreen: true,
        };
        let prepared =
            super::prepare_launch_with_options(&version, &paths, &config, options).unwrap();
        let args = prepared.game_args;
        assert!(
            args.windows(2)
                .any(|pair| pair == ["--quickPlaySingleplayer", "苔藓 小屋"])
        );
        assert!(args.iter().any(|v| v == "--quickPlayPath"));
        assert!(!args.iter().any(|v| v == "--quickPlayMultiplayer"));
        assert_eq!(
            args.iter().filter(|v| v.as_str() == "--fullscreen").count(),
            1
        );
        assert!(
            args.windows(4)
                .any(|pair| pair == ["--width", "1536", "--height", "864"])
        );
        let plain = super::prepare_launch(&version, &paths, &config).unwrap();
        assert_eq!(plain.game_args, ["--width", "1536", "--height", "864"]);
        for conflict in [
            "--server=x",
            "--quickPlayRealms",
            "--quickPlayMultiplayer",
            "--gameDir",
            "--quickPlaySingleplayer",
        ] {
            config.extra_game_args = vec![conflict.into()];
            assert!(
                super::prepare_launch_with_options(&version, &paths, &config, options).is_err()
            );
        }
        config.extra_game_args.clear();
        config.server = Some("localhost".into());
        assert!(super::prepare_launch_with_options(&version, &paths, &config, options).is_err());
    }

    #[test]
    fn legacy_resolution_and_explicit_arguments_are_not_duplicated() {
        let temp = tempfile::tempdir().unwrap();
        let (mut version, paths, mut config) = fixture(temp.path());
        config.extra_game_args = vec!["--width=1440".into(), "--fullscreen".into()];
        let mut options = super::GameOptionsOverride {
            fullscreen: true,
            world: None,
        };
        let check = |version: &InstalledVersion| {
            let args = super::prepare_launch_with_options(version, &paths, &config, options)
                .unwrap()
                .game_args;
            assert_eq!(args, ["--height", "864", "--width=1440", "--fullscreen"]);
        };
        check(&version);
        version.version_json = json!({"mainClass":"test.Main","minecraftArguments":""});
        check(&version);
        options.world = Some("World");
        assert!(super::prepare_launch_with_options(&version, &paths, &config, options).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn priority_preserves_hidden_console_and_excludes_realtime() {
        use super::GamePriority::*;
        for (priority, flags) in [
            (Low, 64),
            (BelowNormal, 16384),
            (Normal, 32),
            (AboveNormal, 32768),
            (High, 128),
        ] {
            assert_eq!(priority.creation_flags(), 0x08000000 | flags);
        }
        assert!(serde_json::from_str::<super::GamePriority>(r#""realtime""#).is_err());
    }

    #[test]
    fn offline_uuid_is_stable_and_well_formed() {
        let uuid = offline_uuid("Player");
        assert_eq!(uuid, offline_uuid("Player"));
        assert_eq!(uuid.len(), 36);
        assert_eq!(uuid.chars().nth(8), Some('-'));
        assert_eq!(uuid.chars().nth(13), Some('-'));
        assert_eq!(uuid.chars().nth(18), Some('-'));
        assert_eq!(uuid.chars().nth(23), Some('-'));
        assert_eq!(uuid.chars().nth(14), Some('3'));
    }

    #[test]
    fn relative_game_dir_is_resolved_to_an_absolute_path() {
        let resolved = absolute_game_dir(Path::new("relative-game-dir")).unwrap();
        assert!(resolved.is_absolute());
        assert!(resolved.ends_with("relative-game-dir"));
    }

    #[test]
    fn server_enables_minecraft_quick_play_multiplayer_arguments() {
        let features = build_feature_flags(true, Some("play.example.com:25565"));
        let game_arguments = json!([
            {
                "rules": [{ "action": "allow", "features": { "has_quick_plays_support": true } }],
                "value": ["--quickPlayPath", "${quickPlayPath}"]
            },
            {
                "rules": [{ "action": "allow", "features": { "is_quick_play_multiplayer": true } }],
                "value": ["--quickPlayMultiplayer", "${quickPlayMultiplayer}"]
            }
        ]);
        let substitutions = HashMap::from([
            ("quickPlayPath".to_string(), "quickPlay.log".to_string()),
            (
                "quickPlayMultiplayer".to_string(),
                "play.example.com:25565".to_string(),
            ),
        ]);

        let arguments = collect_arguments(
            &game_arguments,
            &features,
            &OsContext::default(),
            &substitutions,
        );

        assert!(
            arguments
                .windows(2)
                .any(|pair| pair[0] == "--quickPlayMultiplayer"
                    && pair[1] == "play.example.com:25565")
        );
    }

    #[test]
    fn disabled_auto_join_does_not_enable_quick_play_arguments() {
        let features = build_feature_flags(true, None);
        let game_arguments = json!([
            {
                "rules": [{ "action": "allow", "features": { "has_quick_plays_support": true } }],
                "value": ["--quickPlayPath", "${quickPlayPath}"]
            },
            {
                "rules": [{ "action": "allow", "features": { "is_quick_play_multiplayer": true } }],
                "value": ["--quickPlayMultiplayer", "${quickPlayMultiplayer}"]
            }
        ]);
        let substitutions = HashMap::from([
            ("quickPlayPath".to_string(), "quickPlay.log".to_string()),
            (
                "quickPlayMultiplayer".to_string(),
                "play.example.com:25565".to_string(),
            ),
        ]);

        let arguments = collect_arguments(
            &game_arguments,
            &features,
            &OsContext::default(),
            &substitutions,
        );

        assert!(!arguments.iter().any(|argument| {
            argument == "--quickPlayPath" || argument == "--quickPlayMultiplayer"
        }));
    }

    #[test]
    fn online_auth_overrides_offline_identity_arguments() {
        let version = InstalledVersion {
            id: "1.21.1".to_string(),
            version_json: json!({ "type": "release" }),
            client_jar: PathBuf::new(),
            classpath: Vec::new(),
            natives_dir: PathBuf::new(),
            assets_dir: PathBuf::new(),
            asset_index_id: "17".to_string(),
            logging_config: None,
            required_java_major: 21,
        };
        let paths = GamePaths::new(PathBuf::from("test-root"));
        let config = LaunchConfig {
            java: PathBuf::new(),
            username: "Offline".to_string(),
            uuid: None,
            memory_mb: 2048,
            width: 1280,
            height: 720,
            game_dir: PathBuf::new(),
            server: None,
            environment: Vec::new(),
            extra_jvm_args: Vec::new(),
            extra_game_args: Vec::new(),
            auth: Some(AuthSession {
                access_token: "fixture-access".to_string(),
                username: "OnlinePlayer".to_string(),
                uuid: "00000000000000000000000000000000".to_string(),
                xuid: "123456789".to_string(),
                client_id: "00000000-0000-0000-0000-000000000000".to_string(),
                expires_at_unix: 1,
            }),
        };
        let substitutions = launch_substitutions(
            &version,
            &paths,
            &config,
            "00000000000000000000000000000000",
            "classpath",
            Path::new("quickPlay.log"),
        );
        assert_eq!(substitutions["auth_player_name"], "OnlinePlayer");
        assert_eq!(substitutions["auth_access_token"], "fixture-access");
        assert_eq!(substitutions["auth_xuid"], "123456789");
        assert_eq!(substitutions["user_type"], "msa");
        assert_eq!(
            substitutions["clientid"],
            "00000000-0000-0000-0000-000000000000"
        );
    }
}
