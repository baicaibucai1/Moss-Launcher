use crate::transaction::FileTransaction;
use anyhow::{Context, Result, bail};
use std::fs;
use std::path::Path;

pub const DEFAULT_GAME_LANGUAGE: &str = "zh_cn";
pub const DEFAULT_MOUSE_SENSITIVITY: f32 = 0.5;
pub const DEFAULT_MASTER_VOLUME: f32 = 1.0;
pub const SUPPORTED_GAME_LANGUAGES: &[&str] = &["zh_cn", "en_us"];
const OPTIONS_FILE: &str = "options.txt";
const MAX_OPTIONS_BYTES: u64 = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq)]
pub struct GameOptions {
    pub language: String,
    pub mouse_sensitivity: f32,
    pub master_volume: f32,
}

impl Default for GameOptions {
    fn default() -> Self {
        Self {
            language: DEFAULT_GAME_LANGUAGE.to_string(),
            mouse_sensitivity: DEFAULT_MOUSE_SENSITIVITY,
            master_volume: DEFAULT_MASTER_VOLUME,
        }
    }
}

impl GameOptions {
    pub fn normalized(self) -> Result<Self> {
        Ok(Self {
            language: normalize_game_language(&self.language)?,
            mouse_sensitivity: normalize_unit_value("鼠标灵敏度", self.mouse_sensitivity)?,
            master_volume: normalize_unit_value("主音量", self.master_volume)?,
        })
    }
}

pub fn normalize_game_language(value: &str) -> Result<String> {
    let language = value.trim().to_ascii_lowercase();
    if !SUPPORTED_GAME_LANGUAGES.contains(&language.as_str()) {
        bail!("不支持的游戏语言：{value}");
    }
    Ok(language)
}

pub fn configure_game_options(game_dir: &Path, options: &GameOptions) -> Result<()> {
    configure_window_options(game_dir, options, None)
}

pub fn configure_window_options(
    game_dir: &Path,
    options: &GameOptions,
    fullscreen: Option<bool>,
) -> Result<()> {
    let options = options.clone().normalized()?;
    crate::paths::safe_absolute_directory(game_dir)
        .with_context(|| format!("创建游戏目录 {} 失败", game_dir.display()))?;
    let options_path = game_dir.join(OPTIONS_FILE);
    let metadata = match fs::symlink_metadata(&options_path) {
        Ok(metadata) => Some(metadata),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            return Err(error)
                .with_context(|| format!("检查游戏设置 {} 失败", options_path.display()));
        }
    };
    if metadata
        .as_ref()
        .is_some_and(crate::paths::is_link_or_reparse)
    {
        bail!("游戏设置不能是符号链接：{}", options_path.display());
    }
    if metadata
        .as_ref()
        .is_some_and(|value| value.len() > MAX_OPTIONS_BYTES)
    {
        bail!("游戏设置文件过大：{}", options_path.display());
    }

    let content = match fs::read_to_string(&options_path) {
        Ok(content) => content,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("读取游戏设置 {} 失败", options_path.display()));
        }
    };
    let mut values = vec![
        ("lang", options.language),
        (
            "mouseSensitivity",
            format_option_number(options.mouse_sensitivity),
        ),
        (
            "soundCategory_master",
            format_option_number(options.master_volume),
        ),
    ];
    // A previous in-game fullscreen choice survives even without --fullscreen.
    // Leave it untouched unless the user explicitly overrides the window mode.
    if let Some(value) = fullscreen {
        values.push(("fullscreen", value.to_string()));
    }
    let updated = upsert_options(&content, &values);
    if updated == content {
        return Ok(());
    }

    let mut transaction = FileTransaction::new(game_dir, "game-options")?;
    transaction.prepare_path(&options_path)?;
    fs::write(&options_path, updated)
        .with_context(|| format!("写入游戏设置 {} 失败", options_path.display()))?;
    transaction.commit()
}

fn normalize_unit_value(name: &str, value: f32) -> Result<f32> {
    if !value.is_finite() {
        bail!("{name}必须是有限数值");
    }
    Ok(value.clamp(0.0, 1.0))
}

fn format_option_number(value: f32) -> String {
    let mut formatted = format!("{value:.3}");
    while formatted.ends_with('0') {
        formatted.pop();
    }
    if formatted.ends_with('.') {
        formatted.push('0');
    }
    formatted
}

fn upsert_options(content: &str, values: &[(&str, String)]) -> String {
    let newline = if content.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let had_final_newline = content.ends_with('\n');
    let mut found = vec![false; values.len()];
    let mut lines = Vec::new();

    for line in content.lines() {
        let key = line.split_once(':').map(|(key, _)| key);
        if let Some(index) =
            key.and_then(|key| values.iter().position(|(target, _)| *target == key))
        {
            if !found[index] {
                let (target, value) = &values[index];
                lines.push(format!("{target}:{value}"));
                found[index] = true;
            }
        } else {
            lines.push(line.to_string());
        }
    }

    let mut appended = false;
    for (index, (target, value)) in values.iter().enumerate() {
        if !found[index] {
            lines.push(format!("{target}:{value}"));
            appended = true;
        }
    }

    let mut updated = lines.join(newline);
    if !updated.is_empty() && (had_final_newline || appended) {
        updated.push_str(newline);
    }
    updated
}

#[cfg(test)]
mod tests {
    use super::{
        DEFAULT_GAME_LANGUAGE, DEFAULT_MASTER_VOLUME, DEFAULT_MOUSE_SENSITIVITY, GameOptions,
        configure_game_options, format_option_number, normalize_game_language, upsert_options,
    };
    use std::fs;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temporary_game_dir(label: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mossbridge-game-options-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn options() -> GameOptions {
        GameOptions {
            language: "zh_cn".to_string(),
            mouse_sensitivity: 0.65,
            master_volume: 0.4,
        }
    }

    #[test]
    fn explicit_window_mode_overrides_saved_fullscreen_but_default_preserves_it() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("options.txt");
        fs::write(&path, "fullscreen:true\nfov:0.7\n").unwrap();
        for (mode, expected) in [(None, true), (Some(false), false), (Some(true), true)] {
            super::configure_window_options(tmp.path(), &options(), mode).unwrap();
            let contents = fs::read_to_string(&path).unwrap();
            assert!(contents.contains(&format!("fullscreen:{expected}")));
            assert_eq!(contents.matches("fullscreen:").count(), 1);
            assert!(contents.contains("fov:0.7"));
        }
    }

    #[test]
    fn replaces_existing_preferences_and_preserves_other_options() {
        let game_dir = temporary_game_dir("replace");
        let path = game_dir.join("options.txt");
        fs::write(
            &path,
            "fov:0.5\nlang:en_us\nmouseSensitivity:0.9\nautoJump:true\nsoundCategory_master:1.0\n",
        )
        .unwrap();

        configure_game_options(&game_dir, &options()).unwrap();

        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "fov:0.5\nlang:zh_cn\nmouseSensitivity:0.65\nautoJump:true\nsoundCategory_master:0.4\n"
        );
        fs::remove_dir_all(game_dir).unwrap();
    }

    #[test]
    fn creates_options_with_default_preferences() {
        let game_dir = temporary_game_dir("create");

        configure_game_options(&game_dir, &GameOptions::default()).unwrap();

        assert_eq!(
            fs::read_to_string(game_dir.join("options.txt")).unwrap(),
            format!(
                "lang:{DEFAULT_GAME_LANGUAGE}\nmouseSensitivity:{}\nsoundCategory_master:{}\n",
                format_option_number(DEFAULT_MOUSE_SENSITIVITY),
                format_option_number(DEFAULT_MASTER_VOLUME)
            )
        );
        fs::remove_dir_all(game_dir).unwrap();
    }

    #[test]
    fn removes_duplicate_preference_entries() {
        assert_eq!(
            upsert_options(
                "lang:en_us\nfov:1\nmouseSensitivity:0.2\nlang:ja_jp\nsoundCategory_master:0\nmouseSensitivity:0.8\n",
                &[
                    ("lang", "zh_cn".to_string()),
                    ("mouseSensitivity", "0.5".to_string()),
                    ("soundCategory_master", "1.0".to_string()),
                ]
            ),
            "lang:zh_cn\nfov:1\nmouseSensitivity:0.5\nsoundCategory_master:1.0\n"
        );
    }

    #[test]
    fn appends_missing_preferences_and_preserves_crlf() {
        let updated = upsert_options(
            "fov:0.5\r\nlang:en_us\r\n",
            &[
                ("lang", "zh_cn".to_string()),
                ("mouseSensitivity", "0.5".to_string()),
                ("soundCategory_master", "1.0".to_string()),
            ],
        );

        assert_eq!(
            updated,
            "fov:0.5\r\nlang:zh_cn\r\nmouseSensitivity:0.5\r\nsoundCategory_master:1.0\r\n"
        );
    }

    #[test]
    fn clamps_finite_preferences_and_formats_values_stably() {
        let normalized = GameOptions {
            language: " EN_US ".to_string(),
            mouse_sensitivity: 4.0,
            master_volume: -1.0,
        }
        .normalized()
        .unwrap();

        assert_eq!(normalized.language, "en_us");
        assert_eq!(normalized.mouse_sensitivity, 1.0);
        assert_eq!(normalized.master_volume, 0.0);
        assert_eq!(format_option_number(0.500), "0.5");
        assert_eq!(format_option_number(1.0), "1.0");
        assert_eq!(format_option_number(0.0), "0.0");
    }

    #[test]
    fn rejects_non_finite_preferences() {
        let mut value = options();
        value.mouse_sensitivity = f32::NAN;
        assert!(value.normalized().is_err());

        let mut value = options();
        value.master_volume = f32::INFINITY;
        assert!(value.normalized().is_err());
    }

    #[test]
    fn rejects_unsupported_language_codes() {
        assert!(normalize_game_language("zh_cn").is_ok());
        assert!(normalize_game_language("en_us").is_ok());
        assert!(normalize_game_language("../zh_cn").is_err());
        assert!(normalize_game_language("ja_jp").is_err());
    }
}
