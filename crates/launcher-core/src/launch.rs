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

    let features = build_feature_flags(
        config.width > 0 && config.height > 0,
        config.server.as_deref(),
    );

    let quick_play_path = config.game_dir.join("quickPlay.log");
    let substitutions =
        launch_substitutions(version, paths, config, &uuid, &classpath, &quick_play_path);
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
        game_args.extend(config.extra_game_args.iter().cloned());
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
    game_args.extend(config.extra_game_args.iter().cloned());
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
        println!(
            "Launching Minecraft with {} (memory {})",
            self.java.display(),
            self.jvm_args
                .iter()
                .find(|argument| argument.starts_with("-Xmx"))
                .cloned()
                .unwrap_or_default()
        );
        self.command()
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
