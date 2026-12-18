use crate::paths::{is_link_or_reparse, safe_absolute_directory, safe_directory};
use anyhow::{Context, Result, bail};
use mossbridge_protocol::validate_relative_path;
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use zip::ZipArchive;

const MAX_ARCHIVE_ENTRIES: usize = 100_000;
const MAX_ENTRY_PATH_BYTES: usize = 1024;
const MAX_ENTRY_PATH_SEGMENTS: usize = 64;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn install(
    game_root: &std::path::Path,
    source: &std::path::Path,
    filename: &str,
    shader: bool,
    expected_sha1: &str,
    cancel: &crate::CancelToken,
) -> anyhow::Result<bool> {
    cancel.check()?;
    validate_filename(filename)?;
    validate_sha1_format(expected_sha1)?;
    ensure_regular_source(source)?;

    let source_sha1 = crate::http::sha1_file_with_cancel(source, cancel)
        .with_context(|| format!("计算资源文件 SHA-1 失败：{}", source.display()))?;
    if !source_sha1.eq_ignore_ascii_case(expected_sha1) {
        bail!(
            "资源文件 SHA-1 不匹配：期望 {}，实际 {}",
            expected_sha1,
            source_sha1
        );
    }

    validate_zip(source, shader, cancel)?;
    cancel.check()?;

    let root = std::path::absolute(game_root)
        .with_context(|| format!("解析实例目录失败：{}", game_root.display()))?;
    let root = safe_absolute_directory(&root)
        .with_context(|| format!("创建实例目录失败：{}", root.display()))?;
    let pack_directory = if shader {
        "shaderpacks"
    } else {
        "resourcepacks"
    };
    let target_directory = safe_directory(&root, pack_directory)
        .with_context(|| format!("创建资源文件目录失败：{}", root.display()))?;
    let destination = target_directory.join(filename);

    match destination_status(&destination, expected_sha1, cancel)? {
        DestinationStatus::Missing => {}
        DestinationStatus::Same => return Ok(false),
        DestinationStatus::Different(actual) => {
            bail!(
                "目标文件已存在且内容不同：{}（期望 SHA-1 {}，现有 {}）",
                destination.display(),
                expected_sha1,
                actual
            );
        }
    }
    cancel.check()?;

    let (staged_path, staged_file) = create_stage_file(&target_directory)?;
    let mut staged = StagedFile::new(staged_path);
    {
        let mut staged_file = staged_file;
        copy_source(source, &mut staged_file, cancel)?;
        staged_file
            .flush()
            .with_context(|| format!("刷新资源文件临时文件失败：{}", staged.path.display()))?;
        staged_file
            .sync_all()
            .with_context(|| format!("同步资源文件临时文件失败：{}", staged.path.display()))?;
    }

    let staged_sha1 = crate::http::sha1_file_with_cancel(&staged.path, cancel)
        .with_context(|| format!("校验资源文件临时文件失败：{}", staged.path.display()))?;
    if !staged_sha1.eq_ignore_ascii_case(expected_sha1) {
        bail!(
            "资源文件复制后 SHA-1 不匹配：期望 {}，实际 {}",
            expected_sha1,
            staged_sha1
        );
    }

    let _ = safe_directory(&root, pack_directory)?;
    cancel.check()?;
    match destination_status(&destination, expected_sha1, cancel)? {
        DestinationStatus::Missing => {}
        DestinationStatus::Same => return Ok(false),
        DestinationStatus::Different(actual) => {
            bail!(
                "目标文件在安装期间发生变化：{}（期望 SHA-1 {}，现有 {}）",
                destination.display(),
                expected_sha1,
                actual
            );
        }
    }
    cancel.check()?;

    if publish_staged(&staged.path, &destination)? {
        staged.finish();
        Ok(true)
    } else {
        match destination_status(&destination, expected_sha1, cancel)? {
            DestinationStatus::Same => Ok(false),
            DestinationStatus::Different(actual) => {
                bail!(
                    "目标文件已存在且内容不同：{}（期望 SHA-1 {}，现有 {}）",
                    destination.display(),
                    expected_sha1,
                    actual
                );
            }
            DestinationStatus::Missing => {
                bail!("资源文件发布期间目标文件被移除：{}", destination.display())
            }
        }
    }
}

fn validate_filename(filename: &str) -> Result<()> {
    if !filename.to_ascii_lowercase().ends_with(".zip")
        || filename.contains('/')
        || filename.contains('\\')
    {
        bail!("资源文件文件名无效：{filename}");
    }
    validate_relative_path(filename, "资源文件文件名", false)?;
    if Path::new(filename).file_name() != Some(std::ffi::OsStr::new(filename)) {
        bail!("资源文件文件名必须是单个文件名：{filename}");
    }
    Ok(())
}

fn validate_sha1_format(expected_sha1: &str) -> Result<()> {
    if expected_sha1.len() != 40 || !expected_sha1.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("资源文件 SHA-1 格式无效");
    }
    Ok(())
}

fn ensure_regular_source(source: &Path) -> Result<()> {
    match fs::symlink_metadata(source) {
        Ok(metadata) if is_link_or_reparse(&metadata) => {
            bail!("资源文件源文件不能是符号链接：{}", source.display());
        }
        Ok(metadata) if !metadata.is_file() => {
            bail!("资源文件源文件不是普通文件：{}", source.display());
        }
        Ok(_) => Ok(()),
        Err(error) => {
            Err(error).with_context(|| format!("检查资源文件源文件失败：{}", source.display()))
        }
    }
}

fn copy_source(source: &Path, staged: &mut File, cancel: &crate::CancelToken) -> Result<()> {
    ensure_regular_source(source)?;
    cancel.check()?;
    let mut input = File::open(source)
        .with_context(|| format!("打开资源文件源文件失败：{}", source.display()))?;
    if !input
        .metadata()
        .with_context(|| format!("读取资源文件源文件信息失败：{}", source.display()))?
        .is_file()
    {
        bail!("资源文件源文件不是普通文件：{}", source.display());
    }

    let mut buffer = [0_u8; 64 * 1024];
    loop {
        cancel.check()?;
        let read = input
            .read(&mut buffer)
            .with_context(|| format!("读取资源文件源文件失败：{}", source.display()))?;
        if read == 0 {
            break;
        }
        staged
            .write_all(&buffer[..read])
            .context("写入资源文件临时文件失败")?;
    }
    Ok(())
}

fn validate_zip(path: &Path, shader: bool, cancel: &crate::CancelToken) -> Result<()> {
    cancel.check()?;
    let file =
        File::open(path).with_context(|| format!("打开资源文件 ZIP 失败：{}", path.display()))?;
    let mut archive = ZipArchive::new(file)
        .with_context(|| format!("无法读取资源文件 ZIP 结构：{}", path.display()))?;
    if archive.len() > MAX_ARCHIVE_ENTRIES {
        bail!(
            "ZIP包含 {} 个条目，超过上限 {}",
            archive.len(),
            MAX_ARCHIVE_ENTRIES
        );
    }

    let mut paths = HashSet::with_capacity(archive.len());
    let mut files = HashSet::new();
    let mut has_shaders = false;
    let mut has_pack_mcmeta = false;

    for index in 0..archive.len() {
        cancel.check()?;
        let entry = archive
            .by_index(index)
            .with_context(|| format!("读取资源文件 ZIP 条目 {index} 失败"))?;
        let name = entry.name();
        if name.len() > MAX_ENTRY_PATH_BYTES {
            bail!("ZIP条目路径过长：{name}");
        }
        if name.trim_end_matches('/').split('/').count() > MAX_ENTRY_PATH_SEGMENTS {
            bail!("ZIP条目层级过深：{name}");
        }
        if entry.encrypted() {
            bail!("ZIP不支持加密条目：{name}");
        }
        if entry.is_symlink() {
            bail!("ZIP包含符号链接：{name}");
        }
        if let Some(mode) = entry.unix_mode() {
            let file_type = mode & 0o170000;
            if file_type != 0 && file_type != 0o100000 && file_type != 0o040000 {
                bail!("ZIP包含符号链接或特殊文件：{name}");
            }
        }

        let is_directory = entry.is_dir();
        validate_relative_path(name, "ZIP条目", is_directory)?;
        let normalized = name.trim_end_matches('/').to_lowercase();
        if normalized.is_empty() {
            bail!("ZIP包含空路径条目");
        }
        if !paths.insert(normalized.clone()) {
            bail!("ZIP包含重复或大小写冲突条目：{name}");
        }

        if !is_directory {
            if shader && name.starts_with("shaders/") {
                has_shaders = true;
            }
            if !shader && name == "pack.mcmeta" {
                has_pack_mcmeta = true;
            }
            files.insert(normalized);
        }
    }

    for path in &paths {
        for (index, _) in path.match_indices('/') {
            if files.contains(&path[..index]) {
                bail!("ZIP内文件与目录路径冲突：{path}");
            }
        }
    }

    if shader && !has_shaders {
        bail!("光影包压缩包根目录缺少 shaders/");
    }
    if !shader && !has_pack_mcmeta {
        bail!("资源包压缩包根目录缺少 pack.mcmeta");
    }
    Ok(())
}

enum DestinationStatus {
    Missing,
    Same,
    Different(String),
}

fn destination_status(
    destination: &Path,
    expected_sha1: &str,
    cancel: &crate::CancelToken,
) -> Result<DestinationStatus> {
    cancel.check()?;
    match fs::symlink_metadata(destination) {
        Ok(metadata) if is_link_or_reparse(&metadata) => {
            bail!("资源文件安装目标不能是符号链接：{}", destination.display());
        }
        Ok(metadata) if !metadata.is_file() => {
            bail!("资源文件安装目标不是普通文件：{}", destination.display());
        }
        Ok(_) => {
            let actual = crate::http::sha1_file_with_cancel(destination, cancel)
                .with_context(|| format!("读取已安装资源文件失败：{}", destination.display()))?;
            if actual.eq_ignore_ascii_case(expected_sha1) {
                Ok(DestinationStatus::Same)
            } else {
                Ok(DestinationStatus::Different(actual))
            }
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(DestinationStatus::Missing),
        Err(error) => Err(error)
            .with_context(|| format!("检查资源文件安装目标失败：{}", destination.display())),
    }
}

fn create_stage_file(directory: &Path) -> Result<(PathBuf, File)> {
    let unique = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    for attempt in 0..32_u32 {
        let path = directory.join(format!(
            ".mossbridge-visual-{}-{unique}-{counter}-{attempt}.tmp",
            std::process::id()
        ));
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => return Ok((path, file)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("创建资源文件临时文件失败：{}", path.display()));
            }
        }
    }
    bail!("无法在 {} 分配资源文件临时文件", directory.display())
}

fn publish_staged(staged: &Path, destination: &Path) -> Result<bool> {
    match fs::hard_link(staged, destination) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(false),
        // A rename fallback can silently replace a concurrently created file.
        Err(error) => Err(error).context("文件系统不支持安全发布，请将实例放在支持硬链接的磁盘上"),
    }
}

struct StagedFile {
    path: PathBuf,
    armed: bool,
}

impl StagedFile {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn finish(&mut self) {
        match fs::remove_file(&self.path) {
            Ok(()) => self.armed = false,
            Err(error) if error.kind() == ErrorKind::NotFound => self.armed = false,
            Err(_) => {}
        }
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::install;
    use crate::task::{CancelToken, is_cancelled_error};
    use sha1::{Digest, Sha1};
    use std::fs::{self, File};
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(label: &str) -> Self {
            let unique = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock")
                .as_nanos();
            let counter = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "mossbridge-visual-pack-{label}-{}-{unique}-{counter}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("create isolated test directory");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    fn write_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = File::create(path).expect("create zip");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        for (name, bytes) in entries {
            if name.ends_with('/') {
                writer.add_directory(*name, options).expect("add directory");
            } else {
                writer.start_file(*name, options).expect("start zip file");
                writer.write_all(bytes).expect("write zip file");
            }
        }
        writer.finish().expect("finish zip");
    }

    fn write_symlink_zip(path: &Path) {
        let file = File::create(path).expect("create zip");
        let mut writer = ZipWriter::new(file);
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        writer
            .start_file("shaders/main.vsh", options)
            .expect("start zip file");
        writer.write_all(b"void main() {}").expect("write zip file");
        writer
            .add_symlink("shaders/link", "../outside", options)
            .expect("add symlink entry");
        writer.finish().expect("finish zip");
    }

    fn sha1_of(path: &Path) -> String {
        let bytes = fs::read(path).expect("read file for sha1");
        hex::encode(Sha1::digest(bytes))
    }

    fn call_install(
        game_root: &Path,
        source: &Path,
        filename: &str,
        shader: bool,
        token: &CancelToken,
    ) -> anyhow::Result<bool> {
        let expected_sha1 = sha1_of(source);
        install(game_root, source, filename, shader, &expected_sha1, token)
    }

    fn assert_no_stage_files(directory: &Path) {
        if !directory.exists() {
            return;
        }
        for entry in fs::read_dir(directory).expect("read directory") {
            let name = entry
                .expect("read directory entry")
                .file_name()
                .to_string_lossy()
                .into_owned();
            assert!(
                !name.starts_with(".mossbridge-visual-"),
                "temporary file was not cleaned: {name}"
            );
        }
    }

    #[test]
    fn installs_shader_and_resource_packs_without_overwriting_identical_files() {
        let case = TestDir::new("install");
        let game_root = case.path().join("instance");
        let shader_zip = case.path().join("shader.tmp");
        write_zip(
            &shader_zip,
            &[
                ("shaders/", b""),
                ("shaders/main.vsh", b"void main() {}"),
                ("shaders/main.fsh", b"void main() {}"),
            ],
        );
        let token = CancelToken::new();
        assert!(
            call_install(&game_root, &shader_zip, "Complementary.zip", true, &token)
                .expect("install shader pack")
        );
        let shader_target = game_root.join("shaderpacks/Complementary.zip");
        assert_eq!(
            fs::read(&shader_target).expect("read installed shader"),
            fs::read(&shader_zip).expect("read source shader")
        );
        assert!(
            !call_install(&game_root, &shader_zip, "Complementary.zip", true, &token)
                .expect("same shader pack")
        );
        assert_no_stage_files(&game_root.join("shaderpacks"));

        let resource_zip = case.path().join("resource.tmp");
        write_zip(
            &resource_zip,
            &[
                (
                    "pack.mcmeta",
                    br#"{"pack":{"pack_format":15,"description":"test"}}"#,
                ),
                ("assets/minecraft/textures/item/apple.png", b"png"),
            ],
        );
        assert!(
            call_install(&game_root, &resource_zip, "Faithful.zip", false, &token)
                .expect("install resource pack")
        );
        assert!(game_root.join("resourcepacks/Faithful.zip").is_file());
        assert_no_stage_files(&game_root.join("resourcepacks"));
    }

    #[test]
    fn rejects_archives_with_wrong_root_structure() {
        let case = TestDir::new("structure");
        let game_root = case.path().join("instance");
        let token = CancelToken::new();

        let missing_shaders = case.path().join("missing-shaders.zip");
        write_zip(&missing_shaders, &[("main.vsh", b"void main() {}")]);
        let error = call_install(&game_root, &missing_shaders, "BadShader.zip", true, &token)
            .expect_err("shader pack without shaders/ must fail");
        assert!(format!("{error:#}").contains("shaders/"));

        let missing_metadata = case.path().join("missing-mcmeta.zip");
        write_zip(&missing_metadata, &[("assets/example.txt", b"asset")]);
        let error = call_install(
            &game_root,
            &missing_metadata,
            "BadResource.zip",
            false,
            &token,
        )
        .expect_err("resource pack without pack.mcmeta must fail");
        assert!(format!("{error:#}").contains("pack.mcmeta"));
        assert!(!game_root.join("shaderpacks/BadShader.zip").exists());
        assert!(!game_root.join("resourcepacks/BadResource.zip").exists());
    }

    #[test]
    fn rejects_path_traversal_filename_traversal_and_zip_symlinks() {
        let case = TestDir::new("unsafe");
        let game_root = case.path().join("instance");
        let token = CancelToken::new();

        let traversal_zip = case.path().join("traversal.zip");
        write_zip(
            &traversal_zip,
            &[
                ("shaders/main.vsh", b"void main() {}"),
                ("../escaped.txt", b"escape"),
            ],
        );
        assert!(call_install(&game_root, &traversal_zip, "Traversal.zip", true, &token).is_err());
        assert!(!case.path().join("escaped.txt").exists());
        assert!(!game_root.join("shaderpacks/Traversal.zip").exists());

        let symlink_zip = case.path().join("symlink.zip");
        write_symlink_zip(&symlink_zip);
        let error = call_install(&game_root, &symlink_zip, "Symlink.zip", true, &token)
            .expect_err("zip symlink must be rejected");
        assert!(format!("{error:#}").contains("符号链接"));

        let valid_zip = case.path().join("valid.zip");
        write_zip(&valid_zip, &[("pack.mcmeta", b"{}")]);
        let error = call_install(&game_root, &valid_zip, "../outside.zip", false, &token)
            .expect_err("traversing filename must be rejected");
        assert!(format!("{error:#}").contains("文件名"));
        assert!(!game_root.join("outside.zip").exists());
    }

    #[test]
    fn refuses_to_overwrite_a_different_existing_pack() {
        let case = TestDir::new("conflict");
        let game_root = case.path().join("instance");
        let resource_dir = game_root.join("resourcepacks");
        fs::create_dir_all(&resource_dir).expect("create resourcepacks");
        let target = resource_dir.join("Existing.zip");
        fs::write(&target, b"different existing contents").expect("write existing pack");

        let source = case.path().join("incoming.zip");
        write_zip(&source, &[("pack.mcmeta", b"{}")]);
        let error = call_install(
            &game_root,
            &source,
            "Existing.zip",
            false,
            &CancelToken::new(),
        )
        .expect_err("different existing file must not be overwritten");
        assert!(format!("{error:#}").contains("不同"));
        assert_eq!(
            fs::read(&target).expect("read existing pack"),
            b"different existing contents"
        );
        assert_no_stage_files(&resource_dir);
    }

    #[test]
    fn verifies_sha1_and_reports_cancellation_without_leaving_partial_files() {
        let case = TestDir::new("verify");
        let game_root = case.path().join("instance");
        let source = case.path().join("pack.zip");
        write_zip(&source, &[("shaders/main.vsh", b"void main() {}")]);

        let expected = sha1_of(&source);
        let wrong = if let Some(rest) = expected.strip_prefix('0') {
            format!("1{rest}")
        } else {
            format!("0{}", &expected[1..])
        };
        assert!(
            install(
                &game_root,
                &source,
                "Pack.zip",
                true,
                &wrong,
                &CancelToken::new()
            )
            .is_err()
        );

        let cancelled = CancelToken::new();
        cancelled.cancel();
        let error = install(&game_root, &source, "Pack.zip", true, &expected, &cancelled)
            .expect_err("cancelled installation must fail");
        assert!(is_cancelled_error(&error));
        assert!(!game_root.join("shaderpacks/Pack.zip").exists());
        assert_no_stage_files(&game_root.join("shaderpacks"));
    }

    #[cfg(any(unix, windows))]
    #[test]
    fn rejects_a_symlinked_pack_directory_when_symlinks_are_available() {
        let case = TestDir::new("symlink-dir");
        let game_root = case.path().join("instance");
        let outside = case.path().join("outside");
        fs::create_dir_all(&game_root).expect("create instance");
        fs::create_dir_all(&outside).expect("create outside");
        let link = game_root.join("shaderpacks");

        #[cfg(unix)]
        let created = std::os::unix::fs::symlink(&outside, &link);
        #[cfg(windows)]
        let created = std::os::windows::fs::symlink_dir(&outside, &link);
        if created.is_err() {
            return;
        }

        let source = case.path().join("pack.zip");
        write_zip(&source, &[("shaders/main.vsh", b"void main() {}")]);
        let error = call_install(&game_root, &source, "Pack.zip", true, &CancelToken::new())
            .expect_err("symlinked pack directory must be rejected");
        assert!(format!("{error:#}").contains("符号链接"));
        assert!(!outside.join("Pack.zip").exists());
    }
}
