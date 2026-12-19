use launcher_core::{is_link_or_reparse, validate_skin_bytes};
use std::fs;
use std::path::Path;
use tauri::Manager;

const DEFAULT_SKINS_DIRECTORY_NAME: &str = "default-skins";
const MAX_DEFAULT_SKINS: usize = 16;

#[derive(Debug, serde::Serialize)]
pub(crate) struct LocalDefaultSkin {
    name: String,
    bytes: Vec<u8>,
}

#[tauri::command]
pub(crate) async fn get_local_default_skins(app: tauri::AppHandle) -> Vec<LocalDefaultSkin> {
    let Ok(local_data_dir) = app.path().app_local_data_dir() else {
        return Vec::new();
    };
    let directory = local_data_dir.join(DEFAULT_SKINS_DIRECTORY_NAME);
    tauri::async_runtime::spawn_blocking(move || read_default_skins(&directory))
        .await
        .unwrap_or_default()
}

fn read_default_skins(directory: &Path) -> Vec<LocalDefaultSkin> {
    let Ok(directory_metadata) = fs::symlink_metadata(directory) else {
        return Vec::new();
    };
    if is_link_or_reparse(&directory_metadata) || !directory_metadata.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };

    let mut candidates = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !is_png_path(&path) {
            continue;
        }
        candidates.push((entry.file_name(), path));
    }
    candidates.sort_by(|left, right| left.0.cmp(&right.0));

    let mut skins = Vec::new();
    for (_, path) in candidates {
        if skins.len() >= MAX_DEFAULT_SKINS {
            break;
        }
        let Ok(metadata) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_link_or_reparse(&metadata)
            || !metadata.is_file()
            || metadata.len() > mossbridge_protocol::MAX_SKIN_BYTES
        {
            continue;
        }
        let Ok(bytes) = fs::read(&path) else {
            continue;
        };
        if validate_skin_bytes(&bytes).is_err() {
            continue;
        }
        let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
            continue;
        };
        skins.push(LocalDefaultSkin {
            name: name.to_owned(),
            bytes,
        });
    }
    skins
}

fn is_png_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("png"))
}

#[cfg(test)]
mod tests {
    use super::read_default_skins;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEST_DIRECTORY: AtomicU64 = AtomicU64::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new(label: &str) -> Self {
            let sequence = NEXT_TEST_DIRECTORY.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system clock should be after the Unix epoch")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "mossbridge-local-skins-{label}-{}-{nanos}-{sequence}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create isolated test directory");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn png_with_height(height: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(24);
        bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&64_u32.to_be_bytes());
        bytes.extend_from_slice(&height.to_be_bytes());
        bytes
    }

    #[cfg(unix)]
    fn create_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)
    }

    #[cfg(windows)]
    fn create_file_symlink(target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::windows::fs::symlink_file(target, link)
    }

    #[cfg(not(any(unix, windows)))]
    fn create_file_symlink(_target: &Path, _link: &Path) -> std::io::Result<()> {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "symbolic links are unsupported on this target",
        ))
    }

    #[test]
    fn missing_directory_returns_empty_without_creating_it() {
        let root = TestDirectory::new("missing");
        let directory = root.path().join("default-skins");

        assert!(read_default_skins(&directory).is_empty());
        assert!(!directory.exists());
    }

    #[test]
    fn returns_sorted_top_level_valid_pngs_and_skips_other_entries() {
        let root = TestDirectory::new("filters");
        let directory = root.path().join("default-skins");
        fs::create_dir_all(directory.join("nested")).expect("create nested directory");
        fs::write(directory.join("zeta.PNG"), png_with_height(32)).expect("write uppercase png");
        fs::write(directory.join("alpha.png"), png_with_height(64)).expect("write alpha png");
        fs::write(directory.join("invalid.png"), b"not a png").expect("write invalid png");
        fs::write(directory.join("wrong-size.png"), png_with_height(128))
            .expect("write wrong size png");
        fs::write(
            directory.join("oversized.png"),
            vec![0_u8; mossbridge_protocol::MAX_SKIN_BYTES as usize + 1],
        )
        .expect("write oversized png");
        fs::write(directory.join("other.txt"), png_with_height(64)).expect("write non-png");
        fs::write(
            directory.join("nested").join("inside.png"),
            png_with_height(64),
        )
        .expect("write nested png");
        fs::create_dir(directory.join("folder.png")).expect("create png-named directory");

        let skins = read_default_skins(&directory);

        assert_eq!(
            skins
                .iter()
                .map(|skin| skin.name.as_str())
                .collect::<Vec<_>>(),
            vec!["alpha", "zeta"]
        );
        assert_eq!(skins[0].bytes, png_with_height(64));
        assert_eq!(skins[1].bytes, png_with_height(32));
    }

    #[test]
    fn skips_invalid_files_before_applying_the_sixteen_file_limit() {
        let root = TestDirectory::new("limit");
        let directory = root.path().join("default-skins");
        fs::create_dir_all(&directory).expect("create default skins directory");
        fs::write(directory.join("00.png"), b"invalid").expect("write invalid entry");
        for index in 1..=19 {
            fs::write(
                directory.join(format!("{index:02}.png")),
                png_with_height(64),
            )
            .expect("write valid png");
        }

        let skins = read_default_skins(&directory);

        assert_eq!(skins.len(), 16);
        assert_eq!(
            skins
                .iter()
                .map(|skin| skin.name.as_str())
                .collect::<Vec<_>>(),
            (1..=16)
                .map(|index| format!("{index:02}"))
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn skips_symbolic_links_when_the_platform_allows_creating_them() {
        let root = TestDirectory::new("link");
        let directory = root.path().join("default-skins");
        fs::create_dir_all(&directory).expect("create default skins directory");
        let target = root.path().join("target.png");
        fs::write(&target, png_with_height(64)).expect("write link target");
        fs::write(directory.join("regular.png"), png_with_height(64)).expect("write regular png");
        if create_file_symlink(&target, &directory.join("linked.png")).is_err() {
            return;
        }

        let skins = read_default_skins(&directory);

        assert_eq!(skins.len(), 1);
        assert_eq!(skins[0].name, "regular");
    }
}
