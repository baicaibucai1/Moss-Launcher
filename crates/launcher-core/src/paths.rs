use anyhow::{Context, Result, bail};
use std::fs;
use std::path::{Component, Path, PathBuf};

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

/// Detects both symbolic links and other Windows reparse points such as
/// directory junctions. `is_symlink()` alone does not cover junctions.
pub fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.is_dir() && metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[derive(Clone, Debug)]
pub struct GamePaths {
    /// Game data root used for mods, config, saves and the process working
    /// directory.
    pub root: PathBuf,
    /// Runtime cache root used for versions, libraries and assets. Shared and
    /// modded instances point this at the install root; full isolation points
    /// it at a private directory under the instance.
    pub runtime_root: PathBuf,
}

impl GamePaths {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let root = std::path::absolute(&root).unwrap_or(root);
        Self {
            runtime_root: root.clone(),
            root,
        }
    }

    pub fn with_runtime_root(root: impl Into<PathBuf>, runtime_root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        let root = std::path::absolute(&root).unwrap_or(root);
        let runtime_root = runtime_root.into();
        let runtime_root = std::path::absolute(&runtime_root).unwrap_or(runtime_root);
        Self { root, runtime_root }
    }

    pub fn versions_dir(&self) -> PathBuf {
        self.runtime_root.join("versions")
    }

    pub fn version_dir(&self, id: &str) -> PathBuf {
        self.versions_dir().join(id)
    }

    pub fn version_json(&self, id: &str) -> PathBuf {
        self.version_dir(id).join(format!("{id}.json"))
    }

    pub fn version_jar(&self, id: &str) -> PathBuf {
        self.version_dir(id).join(format!("{id}.jar"))
    }

    pub fn natives_dir(&self, id: &str) -> PathBuf {
        self.version_dir(id).join("natives")
    }

    pub fn libraries_dir(&self) -> PathBuf {
        self.runtime_root.join("libraries")
    }

    pub fn assets_dir(&self) -> PathBuf {
        self.runtime_root.join("assets")
    }

    pub fn asset_indexes_dir(&self) -> PathBuf {
        self.assets_dir().join("indexes")
    }

    pub fn asset_objects_dir(&self) -> PathBuf {
        self.assets_dir().join("objects")
    }

    pub fn log_configs_dir(&self) -> PathBuf {
        self.assets_dir().join("log_configs")
    }

    pub fn ensure(&self) -> Result<()> {
        safe_absolute_directory(&self.root)?;
        if self.runtime_root != self.root {
            safe_absolute_directory(&self.runtime_root)?;
        }
        for dir in [
            &self.runtime_root,
            &self.versions_dir(),
            &self.libraries_dir(),
            &self.assets_dir(),
            &self.asset_indexes_dir(),
            &self.asset_objects_dir(),
            &self.log_configs_dir(),
        ] {
            safe_absolute_directory(dir)?;
        }
        Ok(())
    }

    pub fn classpath_separator() -> &'static str {
        if cfg!(windows) { ";" } else { ":" }
    }

    pub fn display_root(&self) -> &Path {
        &self.root
    }
}

pub fn safe_destination(root: &Path, relative: &str) -> Result<PathBuf> {
    let segments = safe_relative_segments(relative)?;

    let mut destination = root.to_path_buf();
    for (index, segment) in segments.iter().enumerate() {
        destination.push(segment);
        if index + 1 == segments.len() {
            break;
        }
        match fs::symlink_metadata(&destination) {
            Ok(metadata) => {
                if is_link_or_reparse(&metadata) {
                    bail!("安装路径包含符号链接：{}", destination.display());
                }
                if !metadata.is_dir() {
                    bail!("安装路径中的父级不是目录：{}", destination.display());
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                create_directory_or_recheck(&destination, "安装路径")?;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("检查安装路径 {} 失败", destination.display()));
            }
        }
    }

    match fs::symlink_metadata(&destination) {
        Ok(metadata) if is_link_or_reparse(&metadata) => {
            bail!("安装目标是符号链接：{}", destination.display());
        }
        Ok(metadata) if metadata.is_dir() => {
            bail!("安装目标是目录：{}", destination.display());
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("检查安装目标 {} 失败", destination.display()));
        }
    }

    Ok(destination)
}

/// Resolve a destination for read-only planning without creating directories.
///
/// Parent components that already exist must still be regular directories and
/// may not be symlinks or reparse points. The final component is intentionally
/// not rejected when it is a directory or link: callers need to inspect that
/// metadata and classify it as a conflict instead of failing the whole plan.
pub fn safe_destination_for_inspection(root: &Path, relative: &str) -> Result<PathBuf> {
    let segments = safe_relative_segments(relative)?;
    ensure_safe_root_for_inspection(root)?;

    let mut destination = root.to_path_buf();
    for (index, segment) in segments.iter().enumerate() {
        destination.push(segment);
        if index + 1 == segments.len() {
            break;
        }
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if is_link_or_reparse(&metadata) => {
                bail!("检查路径包含符号链接：{}", destination.display());
            }
            Ok(metadata) if !metadata.is_dir() => {
                bail!("检查路径中的父级不是目录：{}", destination.display());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                // The ancestor is missing, so nothing below it can exist. Do
                // not create anything while producing an inspection plan.
                break;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("检查路径 {} 失败", destination.display()));
            }
        }
    }

    Ok(destination)
}

/// 创建并校验一个受控目录，拒绝目录路径中的符号链接。
///
/// `root` 是调用方明确的安装根目录；`relative` 必须是非空、仅包含普通组件的相对路径。
/// 该函数逐级创建目录，任何已存在的符号链接或非目录父级都会使操作失败。
pub fn safe_directory(root: &Path, relative: &str) -> Result<PathBuf> {
    let segments = safe_relative_segments(relative)?;
    ensure_safe_root(root)?;

    let mut destination = root.to_path_buf();
    for segment in segments {
        destination.push(segment);
        match fs::symlink_metadata(&destination) {
            Ok(metadata) if is_link_or_reparse(&metadata) => {
                bail!("安装目录包含符号链接：{}", destination.display());
            }
            Ok(metadata) if !metadata.is_dir() => {
                bail!("安装目录中的父级不是目录：{}", destination.display());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                create_directory_or_recheck(&destination, "安装目录")?;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("检查安装目录 {} 失败", destination.display()));
            }
        }
    }

    Ok(destination)
}

/// 创建并校验一个绝对目录，拒绝路径组件中的符号链接。
///
/// 该函数用于不属于单一游戏根目录、但由调用方明确指定的目录，例如实例目录和
/// natives 目录。所有已存在的路径组件都必须是非符号链接目录。
pub fn safe_absolute_directory(destination: &Path) -> Result<PathBuf> {
    if !destination.is_absolute() {
        bail!("目录必须是绝对路径：{}", destination.display());
    }
    if destination.as_os_str().is_empty() {
        bail!("目录路径为空");
    }

    let mut current = PathBuf::new();
    for component in destination.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => {
                current.push(component.as_os_str());
            }
            Component::Normal(_) => {
                current.push(component.as_os_str());
                match fs::symlink_metadata(&current) {
                    Ok(metadata) if is_link_or_reparse(&metadata) => {
                        bail!("目录路径包含符号链接：{}", current.display());
                    }
                    Ok(metadata) if !metadata.is_dir() => {
                        bail!("目录路径中的父级不是目录：{}", current.display());
                    }
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        create_directory_or_recheck(&current, "目录")?;
                    }
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("检查目录 {} 失败", current.display()));
                    }
                }
            }
            Component::CurDir | Component::ParentDir => {
                bail!("目录路径包含非法组件：{}", destination.display());
            }
        }
    }

    Ok(destination.to_path_buf())
}

/// Returns whether a relative instance path belongs to launcher-managed state
/// or user data that a remote pack must not overwrite.
///
/// This is intentionally narrower than a full path-name validation. Callers
/// must still run `validate_relative_path`/`safe_destination` and keep the
/// target under the expected instance root.
pub fn is_reserved_instance_path(relative: &str) -> bool {
    let normalized = relative
        .trim_matches('/')
        .replace('\\', "/")
        .to_ascii_lowercase();
    let first = normalized.split('/').next().unwrap_or_default();
    if matches!(
        first,
        ".mossbridge"
            | ".mossbridge-tx"
            | "versions"
            | "libraries"
            | "assets"
            | "downloads"
            | "logs"
            | "crash-reports"
            | "screenshots"
            | "saves"
            | "server-resource-packs"
            | "runtime"
            | "java"
            | ".runtime"
            | ".tools"
    ) {
        return true;
    }

    matches!(
        normalized.as_str(),
        "options.txt"
            | "servers.dat"
            | "servers.dat_old"
            | "launcher_profiles.json"
            | "launcher_accounts.json"
            | "launcher_accounts_microsoft_store.json"
            | "realms_persistence.json"
            | "usercache.json"
            | "quickplay.log"
            | "quickplay.log.gz"
    )
}

pub fn ensure_managed_path_allowed(relative: &str, label: &str) -> Result<()> {
    if is_reserved_instance_path(relative) {
        bail!("{label}不能覆盖启动器保留路径：{relative}");
    }
    Ok(())
}

fn create_directory_or_recheck(destination: &Path, label: &str) -> Result<()> {
    match fs::create_dir(destination) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(destination)
                .with_context(|| format!("检查{label} {} 失败", destination.display()))?;
            if is_link_or_reparse(&metadata) {
                bail!("{label}包含符号链接：{}", destination.display());
            }
            if !metadata.is_dir() {
                bail!("{label}中的父级不是目录：{}", destination.display());
            }
            Ok(())
        }
        Err(error) => {
            Err(error).with_context(|| format!("创建{label} {} 失败", destination.display()))
        }
    }
}

fn safe_relative_segments(relative: &str) -> Result<Vec<std::ffi::OsString>> {
    let mut segments = Vec::new();
    for component in Path::new(relative).components() {
        let std::path::Component::Normal(segment) = component else {
            bail!("安装路径不是安全的相对路径：{relative}");
        };
        segments.push(segment.to_os_string());
    }
    if segments.is_empty() {
        bail!("安装路径为空");
    }
    Ok(segments)
}

fn ensure_safe_root(root: &Path) -> Result<()> {
    if root.as_os_str().is_empty() {
        bail!("安装根目录为空");
    }
    match fs::symlink_metadata(root) {
        Ok(metadata) if is_link_or_reparse(&metadata) => {
            bail!("安装根目录是符号链接：{}", root.display());
        }
        Ok(metadata) if !metadata.is_dir() => {
            bail!("安装根目录不是目录：{}", root.display());
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(root)
                .with_context(|| format!("创建安装根目录 {} 失败", root.display()))?;
            Ok(())
        }
        Err(error) => Err(error).with_context(|| format!("检查安装根目录 {} 失败", root.display())),
    }
}

fn ensure_safe_root_for_inspection(root: &Path) -> Result<()> {
    if root.as_os_str().is_empty() {
        bail!("安装根目录为空");
    }
    match fs::symlink_metadata(root) {
        Ok(metadata) if is_link_or_reparse(&metadata) => {
            bail!("安装根目录是符号链接：{}", root.display());
        }
        Ok(metadata) if !metadata.is_dir() => {
            bail!("安装根目录不是目录：{}", root.display());
        }
        Ok(_) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("检查安装根目录 {} 失败", root.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        GamePaths, ensure_managed_path_allowed, is_reserved_instance_path, safe_absolute_directory,
        safe_destination, safe_directory,
    };
    use std::fs;
    use std::path::Path;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_root(label: &str) -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        std::env::temp_dir().join(format!(
            "mossbridge-paths-{label}-{}-{unique}",
            std::process::id()
        ))
    }

    #[test]
    fn safe_directory_creates_nested_directories() {
        let root = test_root("nested");
        let directory = safe_directory(&root, "versions/1.21.1/natives").expect("create directory");

        assert!(directory.is_dir());
        assert_eq!(
            directory,
            root.join("versions").join("1.21.1").join("natives")
        );
        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn full_runtime_root_separates_game_data_from_versions_libraries_and_assets() {
        let root = test_root("full-runtime");
        let runtime = root.join(".runtime");
        let paths = GamePaths::with_runtime_root(&root, &runtime);

        assert_eq!(paths.root, root);
        assert_eq!(paths.runtime_root, runtime);
        assert_eq!(paths.versions_dir(), runtime.join("versions"));
        assert_eq!(paths.libraries_dir(), runtime.join("libraries"));
        assert_eq!(paths.assets_dir(), runtime.join("assets"));
        assert_eq!(paths.version_dir("1.21.1"), runtime.join("versions/1.21.1"));
    }

    #[test]
    fn safe_directory_rejects_a_file_in_the_parent_chain() {
        let root = test_root("file-parent");
        fs::create_dir_all(&root).expect("create root");
        fs::write(root.join("versions"), b"not a directory").expect("write blocker");

        let error = safe_directory(&root, "versions/1.21.1/natives")
            .expect_err("file parent must be rejected");
        assert!(format!("{error:#}").contains("不是目录"));
        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn safe_destination_rejects_non_normal_components() {
        let root = test_root("components");
        fs::create_dir_all(&root).expect("create root");

        assert!(safe_destination(&root, "../outside").is_err());
        assert!(safe_destination(&root, "/absolute").is_err());
        assert!(safe_destination(&root, "").is_err());
        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn reserved_instance_paths_cover_launcher_state_and_user_files() {
        for path in [
            ".mossbridge/integrity-cache.json",
            ".mossbridge-tx/crashed/journal.json",
            "versions/1.21.1/1.21.1.json",
            "libraries/example/library.jar",
            "assets/indexes/1.21.json",
            "runtime/bin/java.exe",
            "launcher_profiles.json",
            "options.txt",
            "saves/world/level.dat",
        ] {
            assert!(is_reserved_instance_path(path), "{path} must be reserved");
        }

        for path in [
            "mods/example.jar",
            "config/example.toml",
            "defaultconfigs/example.toml",
            "resourcepacks/example.zip",
            "shaderpacks/example.zip",
            "scripts/example.js",
        ] {
            assert!(
                !is_reserved_instance_path(path),
                "{path} must remain pack-managed"
            );
        }

        assert!(ensure_managed_path_allowed("versions/1.21.1/1.21.1.json", "整合包").is_err());
        assert!(ensure_managed_path_allowed("mods/example.jar", "整合包").is_ok());
    }

    #[test]
    fn safe_absolute_directory_creates_nested_directories() {
        let root = test_root("absolute-nested");
        let directory = root.join("instances").join("example").join("natives");

        safe_absolute_directory(&directory).expect("create absolute directory");

        assert!(directory.is_dir());
        fs::remove_dir_all(root).expect("remove root");
    }

    #[test]
    fn safe_absolute_directory_requires_an_absolute_path() {
        let error = safe_absolute_directory(Path::new("relative"))
            .expect_err("relative directory must be rejected");
        assert!(format!("{error:#}").contains("绝对路径"));
    }

    #[cfg(windows)]
    #[test]
    fn safe_directory_rejects_a_symlink_parent_when_available() {
        use std::os::windows::fs::symlink_dir;

        let root = test_root("symlink-dir");
        let outside = test_root("symlink-outside");
        fs::create_dir_all(&root).expect("create root");
        fs::create_dir_all(&outside).expect("create outside");
        let link = root.join("versions");

        if symlink_dir(&outside, &link).is_err() {
            let _ = fs::remove_dir_all(root);
            let _ = fs::remove_dir_all(outside);
            return;
        }

        let error = safe_directory(&root, "versions/1.21.1/natives")
            .expect_err("symlinked parent must be rejected");
        assert!(format!("{error:#}").contains("符号链接"));
        assert!(!outside.join("1.21.1").exists());

        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[cfg(windows)]
    #[test]
    fn safe_directory_rejects_a_junction_parent_when_available() {
        use std::process::Command;

        let root = test_root("junction");
        let outside = test_root("junction-outside");
        fs::create_dir_all(&root).expect("create root");
        fs::create_dir_all(&outside).expect("create outside");
        let link = root.join("instances");
        let output = Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .expect("run mklink");
        if !output.status.success() {
            let _ = fs::remove_dir_all(root);
            let _ = fs::remove_dir_all(outside);
            return;
        }

        let error = safe_directory(&root, "instances/example")
            .expect_err("junction parent must be rejected");
        assert!(format!("{error:#}").contains("符号链接"));
        assert!(!outside.join("example").exists());

        let _ = fs::remove_dir(&link);
        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }

    #[cfg(windows)]
    #[test]
    fn safe_absolute_directory_rejects_a_symlink_parent_when_available() {
        use std::os::windows::fs::symlink_dir;

        let root = test_root("absolute-symlink");
        let outside = test_root("absolute-symlink-outside");
        fs::create_dir_all(&root).expect("create root");
        fs::create_dir_all(&outside).expect("create outside");
        let link = root.join("instances");
        if symlink_dir(&outside, &link).is_err() {
            let _ = fs::remove_dir_all(root);
            let _ = fs::remove_dir_all(outside);
            return;
        }

        let error = safe_absolute_directory(&link.join("example"))
            .expect_err("symlinked parent must be rejected");
        assert!(format!("{error:#}").contains("符号链接"));
        assert!(!outside.join("example").exists());

        let _ = fs::remove_dir_all(root);
        let _ = fs::remove_dir_all(outside);
    }
}
