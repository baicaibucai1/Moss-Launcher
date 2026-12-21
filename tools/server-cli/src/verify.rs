use crate::builder::published_url;
use anyhow::{Context, Result, bail};
use mossbridge_protocol::{
    ServerFile, ServerManifest, compute_revision, validate_external_download_url,
    validate_file_entries, validate_manifest,
};
use sha2::{Digest, Sha256};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};

const MANIFEST_NAME: &str = "manifest.json";
const MANIFEST_BASE_URL: &str = "https://manifest.invalid/manifest.json";

pub fn check(root: &Path) -> Result<usize> {
    check_indexed(root, None)
}
pub fn check_indexed(root: &Path, mut index: Option<&mut crate::index::Index>) -> Result<usize> {
    let root = fs::canonicalize(root)
        .with_context(|| format!("publish directory does not exist: {}", root.display()))?;
    if !root.is_dir() {
        bail!("publish path is not a directory: {}", root.display());
    }

    let manifest_path = checked_manifest_path(&root)?;
    let bytes = fs::read(&manifest_path)
        .with_context(|| format!("read manifest {}", manifest_path.display()))?;
    let manifest: ServerManifest =
        serde_json::from_slice(&bytes).context("parse manifest.json as a server manifest")?;

    validate_manifest(&manifest, MANIFEST_BASE_URL)
        .context("manifest failed protocol validation")?;
    let total_bytes = validate_file_entries(&manifest.files).context("validate manifest files")?;
    let file_count = manifest
        .file_count
        .context("manifest fileCount is missing")?;
    if file_count != manifest.files.len() {
        bail!(
            "manifest fileCount mismatch: declared {file_count}, actual {}",
            manifest.files.len()
        );
    }
    let declared_total_bytes = manifest
        .total_bytes
        .context("manifest totalBytes is missing")?;
    if declared_total_bytes != total_bytes {
        bail!(
            "manifest totalBytes mismatch: declared {declared_total_bytes}, actual {total_bytes}"
        );
    }

    let expected_revision = manifest_revision(&manifest)?;
    if manifest.revision != expected_revision {
        bail!(
            "manifest revision mismatch: declared {}, computed {expected_revision}",
            manifest.revision
        );
    }

    let mut verified_local_files = 0_usize;
    for file in &manifest.files {
        if crate::builder::reserved(&file.path) {
            bail!("reserved client path: {}", file.path);
        }
        if is_local_url(file) {
            let path = checked_local_file_path(&root, file)?;
            if let Some(cache) = index.as_deref_mut() {
                let (size, digest) =
                    cache.digest(&path, &format!("files/{}/{}", file.sha256, file.path))?;
                anyhow::ensure!(
                    size == file.size && digest == file.sha256,
                    "published file changed: {}",
                    file.path
                );
            } else {
                verify_local_file(&path, file)?;
            }
            verified_local_files = verified_local_files
                .checked_add(1)
                .context("verified local file count overflow")?;
        } else {
            validate_external_download_url(&file.url, &file.path).with_context(|| {
                format!(
                    "manifest URL for {} must be a canonical local files/ URL or an external HTTP(S) URL",
                    file.path
                )
            })?;
        }
    }

    Ok(verified_local_files)
}

fn checked_manifest_path(root: &Path) -> Result<PathBuf> {
    let path = root.join(MANIFEST_NAME);
    let metadata = fs::symlink_metadata(&path)
        .with_context(|| format!("inspect manifest {}", path.display()))?;
    if is_link_or_reparse(&metadata) {
        bail!(
            "manifest path is a symbolic link or reparse point: {}",
            path.display()
        );
    }
    if !metadata.is_file() {
        bail!("manifest path is not a regular file: {}", path.display());
    }
    let canonical =
        fs::canonicalize(&path).with_context(|| format!("resolve manifest {}", path.display()))?;
    if !canonical.starts_with(root) {
        bail!(
            "manifest path escapes the publish directory: {}",
            path.display()
        );
    }
    Ok(canonical)
}

fn manifest_revision(manifest: &ServerManifest) -> Result<String> {
    compute_revision(
        &manifest.name,
        &manifest.pack_version,
        manifest.minecraft.as_deref().unwrap_or_default(),
        manifest.loader.as_ref(),
        manifest.server.as_deref().unwrap_or_default(),
        manifest.auto_join,
        &manifest.files,
    )
    .context("compute manifest revision")
}

fn is_local_url(file: &ServerFile) -> bool {
    file.url == published_url(&file.path, &file.sha256)
}

fn checked_local_file_path(root: &Path, file: &ServerFile) -> Result<PathBuf> {
    let mut path = root.to_path_buf();
    path.push("files");
    inspect_published_component(&path, true, &file.path)?;
    path.push(&file.sha256);
    inspect_published_component(&path, true, &file.path)?;
    let digest_directory = path.clone();

    let segments = file.path.split('/').collect::<Vec<_>>();
    for (index, segment) in segments.iter().enumerate() {
        path.push(segment);
        let is_file = index + 1 == segments.len();
        inspect_published_component(&path, !is_file, &file.path)?;
    }

    let canonical_root =
        fs::canonicalize(root).with_context(|| format!("resolve {}", root.display()))?;
    let canonical_digest_directory = fs::canonicalize(&digest_directory)
        .with_context(|| format!("resolve {}", digest_directory.display()))?;
    let canonical_file =
        fs::canonicalize(&path).with_context(|| format!("resolve {}", path.display()))?;
    if !canonical_file.starts_with(&canonical_root)
        || !canonical_file.starts_with(&canonical_digest_directory)
    {
        bail!(
            "published file escapes its content directory: {}",
            path.display()
        );
    }
    Ok(canonical_file)
}

fn inspect_published_component(path: &Path, expect_directory: bool, relative: &str) -> Result<()> {
    let metadata = fs::symlink_metadata(path).with_context(|| {
        format!(
            "published file is missing for {relative}: {}",
            path.display()
        )
    })?;
    if is_link_or_reparse(&metadata) {
        bail!(
            "published file path contains a symbolic link or reparse point: {}",
            path.display()
        );
    }
    if expect_directory && !metadata.is_dir() {
        bail!(
            "published file parent is not a directory: {}",
            path.display()
        );
    }
    if !expect_directory && !metadata.is_file() {
        bail!("published path is not a regular file: {}", path.display());
    }
    Ok(())
}

fn verify_local_file(path: &Path, file: &ServerFile) -> Result<()> {
    let mut handle =
        File::open(path).with_context(|| format!("open published file {}", path.display()))?;
    let metadata = handle
        .metadata()
        .with_context(|| format!("inspect published file {}", path.display()))?;
    if is_link_or_reparse(&metadata) || !metadata.is_file() {
        bail!("published file is not a regular file: {}", path.display());
    }
    if metadata.len() != file.size {
        bail!(
            "published file size mismatch for {}: declared {}, actual {}",
            file.path,
            file.size,
            metadata.len()
        );
    }

    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let read = handle
            .read(&mut buffer)
            .with_context(|| format!("read published file {}", path.display()))?;
        if read == 0 {
            break;
        }
        total = total
            .checked_add(read as u64)
            .context("published file size overflow")?;
        digest.update(&buffer[..read]);
    }
    if total != file.size {
        bail!(
            "published file changed while verifying {}: declared {}, read {total}",
            file.path,
            file.size
        );
    }

    let actual = hex::encode(digest.finalize());
    if !actual.eq_ignore_ascii_case(&file.sha256) {
        bail!(
            "published file SHA-256 mismatch for {}: declared {}, actual {actual}",
            file.path,
            file.sha256
        );
    }
    Ok(())
}

fn is_link_or_reparse(metadata: &fs::Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;

        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::check;
    use crate::builder::published_url;
    use mossbridge_protocol::{
        LoaderKind, LoaderRef, MANIFEST_SCHEMA_VERSION, ManifestSide, ServerFile, ServerManifest,
        compute_revision,
    };
    use sha2::{Digest, Sha256};
    use std::fs;
    use std::path::{Path, PathBuf};

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mossbridge-verify-{label}-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sha256(bytes: &[u8]) -> String {
        hex::encode(Sha256::digest(bytes))
    }

    fn local_file(root: &Path, relative: &str, bytes: &[u8]) -> ServerFile {
        let digest = sha256(bytes);
        let destination = root.join("files").join(&digest).join(relative);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&destination, bytes).unwrap();
        ServerFile {
            path: relative.to_string(),
            sha256: digest.clone(),
            size: bytes.len() as u64,
            url: published_url(relative, &digest),
            side: ManifestSide::Client,
        }
    }

    fn manifest_for(files: Vec<ServerFile>) -> ServerManifest {
        let loader = LoaderRef {
            kind: LoaderKind::NeoForge,
            version: "21.1.268".to_string(),
        };
        let total_bytes = files.iter().map(|file| file.size).sum();
        let revision = compute_revision(
            "Verify Test",
            "1.0.0",
            "1.21.1",
            Some(&loader),
            "play.example.com:25565",
            Some(true),
            &files,
        )
        .unwrap();
        ServerManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            name: "Verify Test".to_string(),
            pack_version: "1.0.0".to_string(),
            revision,
            minecraft: Some("1.21.1".to_string()),
            loader: Some(loader),
            server: Some("play.example.com:25565".to_string()),
            auto_join: Some(true),
            generated_at: Some("2026-12-17T00:00:00Z".to_string()),
            file_count: Some(files.len()),
            total_bytes: Some(total_bytes),
            files,
        }
    }

    fn refresh_revision(manifest: &mut ServerManifest) {
        manifest.revision = compute_revision(
            &manifest.name,
            &manifest.pack_version,
            manifest.minecraft.as_deref().unwrap_or_default(),
            manifest.loader.as_ref(),
            manifest.server.as_deref().unwrap_or_default(),
            manifest.auto_join,
            &manifest.files,
        )
        .unwrap();
    }

    fn write_manifest(root: &Path, manifest: &ServerManifest) {
        let mut bytes = serde_json::to_vec_pretty(manifest).unwrap();
        bytes.push(b'\n');
        fs::write(root.join("manifest.json"), bytes).unwrap();
    }

    fn fixture(label: &str) -> (TemporaryDirectory, PathBuf, ServerManifest) {
        let temporary = TemporaryDirectory::new(label);
        let root = temporary.path().join("publish");
        fs::create_dir_all(&root).unwrap();

        let external = b"external resource pack payload";
        let mut files = vec![
            local_file(&root, "mods/example.jar", b"local mod payload"),
            local_file(&root, "shaderpacks/示例.zip", b"local shader payload"),
            ServerFile {
                path: "resourcepacks/example.zip".to_string(),
                sha256: sha256(external),
                size: external.len() as u64,
                url: "https://cdn.invalid/resourcepacks/example.zip".to_string(),
                side: ManifestSide::Client,
            },
        ];
        files.sort_by_key(|file| file.path.to_lowercase());
        let manifest = manifest_for(files);
        write_manifest(&root, &manifest);
        (temporary, root, manifest)
    }

    #[test]
    fn verifies_local_files_and_does_not_download_external_links() {
        let (_temporary, root, manifest) = fixture("valid");

        assert_eq!(check(&root).unwrap(), 2);
        let external = manifest
            .files
            .iter()
            .find(|file| file.path == "resourcepacks/example.zip")
            .unwrap();
        assert!(
            !root
                .join("files")
                .join(&external.sha256)
                .join("resourcepacks/example.zip")
                .exists()
        );
    }

    #[test]
    fn rejects_revision_schema_and_statistics_mismatches() {
        let (_temporary, root, original) = fixture("manifest-checks");

        let mut manifest = original.clone();
        manifest.revision = "0".repeat(64);
        write_manifest(&root, &manifest);
        assert!(format!("{:#}", check(&root).unwrap_err()).contains("revision"));

        let mut manifest = original.clone();
        manifest.schema_version += 1;
        write_manifest(&root, &manifest);
        assert!(check(&root).is_err());

        let mut manifest = original.clone();
        manifest.file_count = Some(manifest.files.len() + 1);
        write_manifest(&root, &manifest);
        assert!(format!("{:#}", check(&root).unwrap_err()).contains("fileCount"));

        let mut manifest = original.clone();
        manifest.file_count = None;
        write_manifest(&root, &manifest);
        assert!(format!("{:#}", check(&root).unwrap_err()).contains("fileCount is missing"));

        let mut manifest = original.clone();
        manifest.total_bytes = Some(manifest.total_bytes.unwrap() + 1);
        write_manifest(&root, &manifest);
        assert!(format!("{:#}", check(&root).unwrap_err()).contains("totalBytes"));

        let mut manifest = original;
        manifest.total_bytes = None;
        write_manifest(&root, &manifest);
        assert!(format!("{:#}", check(&root).unwrap_err()).contains("totalBytes is missing"));
    }

    #[test]
    fn rejects_missing_size_and_sha256_mismatched_local_files() {
        let (_temporary, root, _) = fixture("local-files");
        let local = root
            .join("files")
            .join(sha256(b"local mod payload"))
            .join("mods/example.jar");

        fs::write(&local, b"local mod payloaX").unwrap();
        assert_eq!(
            fs::metadata(&local).unwrap().len(),
            b"local mod payload".len() as u64
        );
        assert!(format!("{:#}", check(&root).unwrap_err()).contains("SHA-256"));

        fs::write(&local, b"local mod payload").unwrap();
        fs::write(&local, b"local mod payload with extra bytes").unwrap();
        assert!(format!("{:#}", check(&root).unwrap_err()).contains("size"));

        fs::remove_file(&local).unwrap();
        assert!(format!("{:#}", check(&root).unwrap_err()).contains("missing"));
    }

    #[test]
    fn rejects_noncanonical_local_and_unsafe_external_urls() {
        let (_temporary, root, original) = fixture("urls");

        let mut manifest = original.clone();
        let local = manifest
            .files
            .iter_mut()
            .find(|file| file.path == "mods/example.jar")
            .unwrap();
        local.url = format!("files/{}/../example.jar", local.sha256);
        refresh_revision(&mut manifest);
        write_manifest(&root, &manifest);
        assert!(format!("{:#}", check(&root).unwrap_err()).contains("canonical local"));

        for url in [
            "file:///tmp/outside.jar",
            "https://user@cdn.invalid/mods/example.jar",
            "mods/relative.jar",
        ] {
            let mut manifest = original.clone();
            let local = manifest
                .files
                .iter_mut()
                .find(|file| file.path == "mods/example.jar")
                .unwrap();
            local.url = url.to_string();
            refresh_revision(&mut manifest);
            write_manifest(&root, &manifest);
            assert!(check(&root).is_err(), "{url} must be rejected");
        }
    }

    #[cfg(unix)]
    fn create_directory_link(link: &Path, target: &Path) -> bool {
        std::os::unix::fs::symlink(target, link).is_ok()
    }

    #[cfg(windows)]
    fn create_directory_link(link: &Path, target: &Path) -> bool {
        std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(link)
            .arg(target)
            .output()
            .is_ok_and(|output| output.status.success())
    }

    #[test]
    fn rejects_content_directory_links_that_escape_the_publish_root() {
        let (temporary, root, _) = fixture("link-escape");
        let digest = sha256(b"local mod payload");
        let digest_directory = root.join("files").join(&digest);
        let outside = temporary.path().join("outside");
        let outside_file = outside.join("mods/example.jar");
        fs::create_dir_all(outside_file.parent().unwrap()).unwrap();
        fs::write(&outside_file, b"local mod payload").unwrap();
        fs::remove_dir_all(&digest_directory).unwrap();

        if !create_directory_link(&digest_directory, &outside) {
            return;
        }

        let error = check(&root).expect_err("a linked content directory must be rejected");
        assert!(format!("{error:#}").contains("symbolic link or reparse point"));

        let _ = fs::remove_dir(&digest_directory);
    }
}
