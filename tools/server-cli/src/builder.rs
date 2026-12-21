use crate::args::BuildOptions;
use anyhow::{Context, Result, bail};
use mossbridge_protocol::{
    LoaderKind, LoaderRef, MANIFEST_SCHEMA_VERSION, MAX_MANIFEST_FILES, ManifestSide, ServerFile,
    ServerManifest, compute_revision, validate_external_download_url, validate_file_entries,
    validate_relative_path,
};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fmt::Write as _;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const MANIFEST_NAME: &str = "manifest.json";
const MAX_LINKS_BYTES: u64 = 1024 * 1024;
const MAX_PATH_BYTES: usize = 1024;

const IGNORED_DIRECTORIES: &[&str] = &[
    ".git",
    ".mossbridge",
    ".mossbridge-tx",
    "crash-reports",
    "debug",
    "downloads",
    "logs",
    "saves",
    "screenshots",
];
const RESERVED_ROOTS: &[&str] = &[
    ".runtime",
    ".tools",
    "assets",
    "libraries",
    "runtime",
    "versions",
    "java",
    "server-resource-packs",
];

const IGNORED_FILES: &[&str] = &[
    ".ds_store",
    "launcher_accounts.json",
    "launcher_accounts_microsoft_store.json",
    "launcher_profiles.json",
    "options.txt",
    "optionsof.txt",
    "quickplay.log",
    "quickplay.log.gz",
    "realms_persistence.json",
    "servers.dat",
    "servers.dat_old",
    "usercache.json",
    "usernamecache.json",
];

#[derive(Clone, Debug)]
pub(crate) struct CollectedFile {
    pub(crate) relative: String,
    pub(crate) source: PathBuf,
    pub(crate) size: u64,
    pub(crate) sha256: String,
}

pub fn build(options: &BuildOptions) -> Result<()> {
    publish(options, &mut crate::index::Index::default())
}

pub fn publish(options: &BuildOptions, index: &mut crate::index::Index) -> Result<()> {
    let name = validate_metadata("name", &options.name, 200)?;
    let pack_version = validate_metadata("pack version", &options.pack_version, 128)?;
    let minecraft = validate_metadata("Minecraft version", &options.minecraft, 64)?;
    let loader_version = if options.loader_kind == LoaderKind::Vanilla {
        validate_optional_metadata("loader version", &options.loader_version, 64)?
    } else {
        validate_metadata("loader version", &options.loader_version, 64)?
    };
    let server = validate_server_address(&options.server)?;
    let loader = LoaderRef {
        kind: options.loader_kind,
        version: loader_version,
    };

    let source_root = fs::canonicalize(&options.root).with_context(|| {
        format!(
            "source directory does not exist: {}",
            options.root.display()
        )
    })?;
    if !source_root.is_dir() {
        bail!("source path is not a directory: {}", source_root.display());
    }
    fs::create_dir_all(&options.out)
        .with_context(|| format!("create output directory {}", options.out.display()))?;
    let output_root = fs::canonicalize(&options.out)
        .with_context(|| format!("resolve output directory {}", options.out.display()))?;
    if output_root == source_root
        || output_root.starts_with(&source_root)
        || source_root.starts_with(&output_root)
    {
        bail!("source and output directories must not contain each other");
    }

    let collected = collect_indexed(&source_root, &options.exclude, index)?;
    if collected.len() > MAX_MANIFEST_FILES {
        bail!(
            "source directory contains {} files; the limit is {}",
            collected.len(),
            MAX_MANIFEST_FILES
        );
    }
    let external_links = load_external_links(options.links.as_deref())?;
    let collected_paths = collected
        .iter()
        .map(|file| file.relative.as_str())
        .collect::<HashSet<_>>();
    let mut unknown_links = external_links
        .keys()
        .filter(|path| !collected_paths.contains(path.as_str()))
        .cloned()
        .collect::<Vec<_>>();
    if !unknown_links.is_empty() {
        unknown_links.sort();
        bail!(
            "links reference files missing from the source: {}",
            unknown_links.join(", ")
        );
    }

    let mut files = collected
        .iter()
        .map(|file| ServerFile {
            path: file.relative.clone(),
            sha256: file.sha256.clone(),
            size: file.size,
            url: external_links
                .get(&file.relative)
                .cloned()
                .unwrap_or_else(|| published_url(&file.relative, &file.sha256)),
            side: ManifestSide::Client,
        })
        .collect::<Vec<_>>();
    files.sort_by_key(|file| file.path.to_lowercase());
    let total_bytes = validate_file_entries(&files)?;
    let revision = compute_revision(
        &name,
        &pack_version,
        &minecraft,
        Some(&loader),
        &server,
        Some(options.auto_join),
        &files,
    )?;
    let manifest = ServerManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        name: name.clone(),
        pack_version: pack_version.clone(),
        revision: revision.clone(),
        minecraft: Some(minecraft),
        loader: Some(loader),
        server: Some(server),
        auto_join: Some(options.auto_join),
        generated_at: Some(utc_timestamp()?),
        file_count: Some(files.len()),
        total_bytes: Some(total_bytes),
        files,
    };

    copy_content_files(&output_root, &collected, &external_links, index)?;
    let path = output_root.join(MANIFEST_NAME);
    let unchanged = crate::admin::regular(&path)?.is_some_and(|size| size <= 2 * 1024 * 1024)
        && fs::read(&path).ok().is_some_and(|bytes| {
            let Ok(old) = serde_json::from_slice::<ServerManifest>(&bytes) else {
                return false;
            };
            let mut expected = manifest.clone();
            expected.generated_at = old.generated_at;
            serde_json::to_vec_pretty(&expected).is_ok_and(|mut canonical| {
                canonical.push(b'\n');
                bytes == canonical
            })
        });
    if !unchanged {
        write_manifest(&output_root, &manifest)?;
    }

    println!("source:   {}", source_root.display());
    println!("output:   {}", output_root.display());
    println!("name:     {name}");
    println!("version:  {pack_version}");
    println!("revision: {revision}");
    println!("files:    {}", manifest.file_count.unwrap_or_default());
    println!("bytes:    {total_bytes}");
    Ok(())
}

pub fn inspect(root: &Path, json: bool) -> Result<()> {
    let root = fs::canonicalize(root)
        .with_context(|| format!("output directory does not exist: {}", root.display()))?;
    let contents = fs::read_to_string(root.join(MANIFEST_NAME))
        .with_context(|| format!("manifest not found in {}", root.display()))?;
    let manifest: ServerManifest = serde_json::from_str(&contents).context("parse manifest")?;
    if json {
        println!("{}", serde_json::to_string_pretty(&manifest)?);
        return Ok(());
    }

    let loader = manifest.loader.as_ref();
    println!("name:       {}", manifest.name);
    println!("version:    {}", manifest.pack_version);
    println!("revision:   {}", manifest.revision);
    println!(
        "minecraft:  {}",
        manifest.minecraft.as_deref().unwrap_or("")
    );
    println!(
        "loader:     {} {}",
        loader
            .map(|loader| loader_kind_label(loader.kind))
            .unwrap_or("vanilla"),
        loader.map(|loader| loader.version.as_str()).unwrap_or("")
    );
    println!("server:     {}", manifest.server.as_deref().unwrap_or(""));
    println!(
        "files:      {}",
        manifest.file_count.unwrap_or(manifest.files.len())
    );
    println!("totalBytes: {}", manifest.total_bytes.unwrap_or_default());
    Ok(())
}

pub(crate) fn collect_files(root: &Path, patterns: &[String]) -> Result<Vec<CollectedFile>> {
    collect_indexed(root, patterns, &mut crate::index::Index::default())
}

fn collect_indexed(
    root: &Path,
    patterns: &[String],
    index: &mut crate::index::Index,
) -> Result<Vec<CollectedFile>> {
    let mut collected = Vec::new();
    walk_directory(root, root, patterns, &mut collected, index)?;
    collected.sort_by_key(|file| file.relative.to_lowercase());
    Ok(collected)
}

fn walk_directory(
    root: &Path,
    current: &Path,
    patterns: &[String],
    collected: &mut Vec<CollectedFile>,
    index: &mut crate::index::Index,
) -> Result<()> {
    let mut entries = fs::read_dir(current)
        .with_context(|| format!("read directory {}", current.display()))?
        .collect::<std::io::Result<Vec<_>>>()
        .with_context(|| format!("read directory {}", current.display()))?;
    entries.sort_by_key(|entry| entry.file_name());

    for entry in entries {
        let path = entry.path();
        let name = entry
            .file_name()
            .to_str()
            .with_context(|| format!("non-UTF-8 file name in {}", current.display()))?
            .to_string();
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspect {}", path.display()))?;
        if file_type.is_symlink() || crate::serve::is_link_or_reparse(&entry.metadata()?) {
            bail!("symlinks are not supported: {}", path.display());
        }
        if current == root && RESERVED_ROOTS.iter().any(|r| name.eq_ignore_ascii_case(r)) {
            continue;
        }
        if file_type.is_dir() {
            if IGNORED_DIRECTORIES
                .iter()
                .any(|ignored| name.eq_ignore_ascii_case(ignored))
            {
                continue;
            }
            walk_directory(root, &path, patterns, collected, index)?;
            continue;
        }
        if !file_type.is_file() {
            bail!("unsupported file type: {}", path.display());
        }
        if IGNORED_FILES
            .iter()
            .any(|ignored| name.eq_ignore_ascii_case(ignored))
        {
            continue;
        }

        let relative = relative_path(root, &path)?;
        if is_disabled_mod(&relative) {
            continue;
        }
        if patterns
            .iter()
            .any(|pattern| wildcard_match(pattern, &relative) || wildcard_match(pattern, &name))
        {
            continue;
        }
        validate_relative_path(&relative, "client file path", false)
            .with_context(|| format!("invalid client file {}", path.display()))?;
        let (size, sha256) = index.digest(&path, &format!("client/{relative}"))?;
        collected.push(CollectedFile {
            relative,
            source: path,
            size,
            sha256,
        });
        if collected.len() > MAX_MANIFEST_FILES {
            bail!(
                "source directory contains more than {} files",
                MAX_MANIFEST_FILES
            );
        }
    }
    Ok(())
}

fn relative_path(root: &Path, path: &Path) -> Result<String> {
    let relative = path
        .strip_prefix(root)
        .with_context(|| format!("{} is outside {}", path.display(), root.display()))?;
    let mut segments = Vec::new();
    for component in relative.components() {
        match component {
            Component::Normal(name) => segments.push(
                name.to_str()
                    .with_context(|| format!("non-UTF-8 path: {}", path.display()))?,
            ),
            _ => bail!("invalid relative path: {}", relative.display()),
        }
    }
    Ok(segments.join("/"))
}

pub(crate) fn reserved(relative: &str) -> bool {
    let first = relative.split('/').next().unwrap_or_default();
    RESERVED_ROOTS
        .iter()
        .chain(IGNORED_DIRECTORIES)
        .any(|name| first.eq_ignore_ascii_case(name))
        || IGNORED_FILES
            .iter()
            .any(|name| relative.eq_ignore_ascii_case(name))
}
fn is_disabled_mod(relative: &str) -> bool {
    relative.split_once('/').is_some_and(|(first, rest)| {
        first.eq_ignore_ascii_case("mods")
            && !rest.is_empty()
            && rest.to_ascii_lowercase().ends_with(".disabled")
    })
}

pub(crate) fn hash_file(path: &Path) -> Result<(u64, String)> {
    let mut file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let metadata = file
        .metadata()
        .with_context(|| format!("inspect {}", path.display()))?;
    if !metadata.is_file() {
        bail!("not a regular file: {}", path.display());
    }
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("read {}", path.display()))?;
        if read == 0 {
            break;
        }
        total = total
            .checked_add(read as u64)
            .context("file size overflow")?;
        digest.update(&buffer[..read]);
    }
    if total != metadata.len() {
        bail!("file changed while hashing: {}", path.display());
    }
    Ok((total, hex::encode(digest.finalize())))
}

fn load_external_links(path: Option<&Path>) -> Result<BTreeMap<String, String>> {
    let Some(path) = path else {
        return Ok(BTreeMap::new());
    };
    let metadata = fs::metadata(path).with_context(|| format!("inspect {}", path.display()))?;
    if metadata.len() > MAX_LINKS_BYTES {
        bail!("links file exceeds {MAX_LINKS_BYTES} bytes");
    }
    let contents = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let raw: BTreeMap<String, String> =
        serde_json::from_str(&contents).context("links file must map relative paths to URLs")?;
    let mut links = BTreeMap::new();
    let mut normalized = HashSet::new();
    for (relative, url) in raw {
        validate_relative_path(&relative, "external link path", false)?;
        if relative.len() > MAX_PATH_BYTES {
            bail!("external link path is too long: {relative}");
        }
        if !normalized.insert(relative.to_lowercase()) {
            bail!("duplicate case-insensitive external link path: {relative}");
        }
        validate_external_download_url(&url, &relative)?;
        links.insert(relative, url);
    }
    Ok(links)
}

fn copy_content_files(
    output_root: &Path,
    collected: &[CollectedFile],
    external_links: &BTreeMap<String, String>,
    index: &mut crate::index::Index,
) -> Result<()> {
    for source in collected {
        if external_links.contains_key(&source.relative) {
            continue;
        }
        let destination = output_root
            .join("files")
            .join(&source.sha256)
            .join(Path::new(&source.relative));
        let mut parent = output_root.to_owned();
        for part in destination
            .parent()
            .unwrap()
            .strip_prefix(output_root)?
            .iter()
        {
            parent.push(part);
            match fs::symlink_metadata(&parent) {
                Ok(meta) if meta.is_dir() && !crate::serve::is_link_or_reparse(&meta) => {}
                Ok(_) => bail!("invalid content directory {}", parent.display()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => fs::create_dir(&parent)?,
                Err(e) => return Err(e.into()),
            }
        }
        if crate::admin::regular(&destination)?.is_some()
            && destination.metadata()?.len() == source.size
            && index
                .digest(
                    &destination,
                    &format!("files/{}/{}", source.sha256, source.relative),
                )?
                .1
                == source.sha256
        {
            continue;
        }
        let temporary = unique_temp_path(
            destination.parent().unwrap_or(output_root),
            destination
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("content"),
        );
        let result = (|| -> Result<()> {
            fs::copy(&source.source, &temporary)
                .with_context(|| format!("copy {}", source.source.display()))?;
            let (size, digest) = hash_file(&temporary)?;
            if size != source.size || digest != source.sha256 {
                bail!(
                    "source file changed while building: {}",
                    source.source.display()
                );
            }
            fs::rename(&temporary, &destination)
                .with_context(|| format!("publish {}", destination.display()))?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temporary);
        }
        result?;
    }
    Ok(())
}

fn write_manifest(output_root: &Path, manifest: &ServerManifest) -> Result<()> {
    let destination = output_root.join(MANIFEST_NAME);
    let temporary = unique_temp_path(output_root, MANIFEST_NAME);
    let result = (|| -> Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        let file = options
            .open(&temporary)
            .with_context(|| format!("create {}", temporary.display()))?;
        let mut writer = std::io::BufWriter::new(file);
        serde_json::to_writer_pretty(&mut writer, manifest).context("serialize manifest")?;
        writer.write_all(b"\n").context("write manifest newline")?;
        writer.flush().context("flush manifest")?;
        writer
            .get_ref()
            .sync_all()
            .context("sync manifest to disk")?;
        fs::rename(&temporary, &destination)
            .with_context(|| format!("replace {}", destination.display()))?;
        sync_directory(output_root)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub(crate) fn validate_metadata(label: &str, value: &str, maximum_bytes: usize) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        bail!("{label} must not be empty");
    }
    if value
        .chars()
        .any(|character| character.is_control() || character == '\u{7f}')
    {
        bail!("{label} contains control characters");
    }
    if value.len() > maximum_bytes {
        bail!("{label} exceeds {maximum_bytes} bytes");
    }
    Ok(value.to_string())
}

pub(crate) fn validate_optional_metadata(
    label: &str,
    value: &str,
    maximum_bytes: usize,
) -> Result<String> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(String::new());
    }
    validate_metadata(label, value, maximum_bytes)
}

pub(crate) fn validate_server_address(value: &str) -> Result<String> {
    let value = value.trim();
    mossbridge_protocol::validate_server_address(value)?;
    Ok(value.to_string())
}

fn loader_kind_label(kind: LoaderKind) -> &'static str {
    match kind {
        LoaderKind::Vanilla => "vanilla",
        LoaderKind::Fabric => "fabric",
        LoaderKind::Quilt => "quilt",
        LoaderKind::Forge => "forge",
        LoaderKind::NeoForge => "neoforge",
    }
}

pub(crate) fn published_url(relative: &str, digest: &str) -> String {
    format!("files/{digest}/{}", percent_encode_path(relative))
}

fn percent_encode_path(path: &str) -> String {
    let mut encoded = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'.' | b'_' | b'~') {
            encoded.push(byte as char);
        } else {
            write!(&mut encoded, "%{byte:02X}").expect("write percent-encoded path");
        }
    }
    encoded
}

fn wildcard_match(pattern: &str, text: &str) -> bool {
    let pattern = pattern.chars().collect::<Vec<_>>();
    let text = text.chars().collect::<Vec<_>>();
    let (mut pattern_index, mut text_index) = (0_usize, 0_usize);
    let mut star = None;
    let mut star_text = 0_usize;

    while text_index < text.len() {
        if pattern_index < pattern.len()
            && (pattern[pattern_index] == '?' || pattern[pattern_index] == text[text_index])
        {
            pattern_index += 1;
            text_index += 1;
        } else if pattern_index < pattern.len() && pattern[pattern_index] == '*' {
            star = Some(pattern_index);
            star_text = text_index;
            pattern_index += 1;
        } else if let Some(star_index) = star {
            star_text += 1;
            pattern_index = star_index + 1;
            text_index = star_text;
        } else {
            return false;
        }
    }
    while pattern_index < pattern.len() && pattern[pattern_index] == '*' {
        pattern_index += 1;
    }
    pattern_index == pattern.len()
}

fn unique_temp_path(parent: &Path, label: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default();
    parent.join(format!(".{label}.tmp-{}-{nonce}", std::process::id()))
}

fn utc_timestamp() -> Result<String> {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .context("system clock is before the Unix epoch")?
        .as_secs();
    let days = (seconds / 86_400) as i64;
    let remainder = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = remainder / 3_600;
    let minute = (remainder % 3_600) / 60;
    let second = remainder % 60;
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z"
    ))
}

fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month as u32, day as u32)
}

#[cfg(unix)]
fn sync_directory(path: &Path) -> Result<()> {
    File::open(path)
        .with_context(|| format!("open directory {}", path.display()))?
        .sync_all()
        .with_context(|| format!("sync directory {}", path.display()))
}

#[cfg(not(unix))]
fn sync_directory(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        build, civil_from_days, collect_files, percent_encode_path, utc_timestamp, wildcard_match,
    };
    use crate::args::BuildOptions;
    use mossbridge_protocol::{LoaderKind, ServerManifest};
    use std::fs;
    use std::path::{Path, PathBuf};

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mossbridge-builder-{label}-{}-{}",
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

    fn fixture(root: &Path) -> (PathBuf, PathBuf) {
        let source = root.join("source");
        let output = root.join("output");
        fs::create_dir_all(source.join("mods")).unwrap();
        fs::create_dir_all(source.join("config")).unwrap();
        fs::create_dir_all(source.join("logs")).unwrap();
        fs::write(source.join("mods/example.jar"), b"example mod").unwrap();
        fs::write(source.join("config/settings.toml"), b"enabled = true\n").unwrap();
        fs::write(source.join("options.txt"), b"private\n").unwrap();
        fs::write(source.join("logs/latest.log"), b"ignored\n").unwrap();
        (source, output)
    }

    fn options(source: PathBuf, output: PathBuf) -> BuildOptions {
        BuildOptions {
            root: source,
            out: output,
            name: "Test Server".to_string(),
            pack_version: "1.0.0".to_string(),
            minecraft: "1.21.1".to_string(),
            loader_kind: LoaderKind::NeoForge,
            loader_version: "21.1.268".to_string(),
            server: "play.example.com:25565".to_string(),
            auto_join: true,
            links: None,
            exclude: Vec::new(),
        }
    }

    fn read_manifest(output: &Path) -> ServerManifest {
        serde_json::from_str(&fs::read_to_string(output.join("manifest.json")).unwrap()).unwrap()
    }

    #[test]
    fn encodes_published_paths_without_encoding_slashes() {
        assert_eq!(
            percent_encode_path("mods/示例.jar"),
            "mods/%E7%A4%BA%E4%BE%8B.jar"
        );
    }

    #[test]
    fn matches_simple_exclude_globs() {
        assert!(wildcard_match("*.bak", "world.bak"));
        assert!(wildcard_match("config/*.toml", "config/client.toml"));
        assert!(!wildcard_match("config/*.toml", "mods/client.toml"));
        assert!(wildcard_match("mods/?.jar", "mods/a.jar"));
    }

    #[test]
    fn formats_a_known_timestamp_date() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_344), (2025, 9, 13));
        assert!(utc_timestamp().unwrap().ends_with('Z'));
    }

    #[test]
    fn build_is_content_addressed_and_ignores_private_files() {
        let temporary = TemporaryDirectory::new("files");
        let (source, output) = fixture(temporary.path());
        let options = options(source, output.clone());

        build(&options).unwrap();
        let manifest = read_manifest(&output);

        assert_eq!(manifest.name, "Test Server");
        assert_eq!(manifest.server.as_deref(), Some("play.example.com:25565"));
        assert_eq!(manifest.auto_join, Some(true));
        assert_eq!(manifest.file_count, Some(2));
        assert_eq!(
            manifest
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            vec!["config/settings.toml", "mods/example.jar"]
        );
        for file in &manifest.files {
            assert!(file.url.starts_with(&format!("files/{}/", file.sha256)));
            let published = output
                .join("files")
                .join(&file.sha256)
                .join(Path::new(&file.path));
            assert!(published.is_file());
            assert_eq!(published.metadata().unwrap().len(), file.size);
        }

        let revision = manifest.revision;
        build(&options).unwrap();
        assert_eq!(read_manifest(&output).revision, revision);
    }

    #[test]
    fn build_filters_reserved_paths_and_disabled_mods_but_keeps_packs() {
        let temporary = TemporaryDirectory::new("filters");
        let source = temporary.path().join("source");
        let output = temporary.path().join("output");
        fs::create_dir_all(&source).unwrap();

        for relative in [
            "mods/enabled.jar",
            "mods/nested/enabled.jar",
            "config/settings.toml",
            "resourcepacks/custom/assets/demo/icon.png",
            "resourcepacks/example.zip",
            "resourcepacks/client-disabled.zip.disabled",
            "shaderpacks/example.zip",
        ] {
            let path = source.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, relative.as_bytes()).unwrap();
        }
        for relative in [
            "mods/disabled.jar.disabled",
            "mods/nested/also.jar.DISABLED",
            ".git/HEAD",
            ".mossbridge/server.json",
            ".mossbridge-tx/journal.json",
            ".runtime/java",
            ".tools/tool",
            "assets/indexes/1.21.json",
            "crash-reports/crash.txt",
            "debug/debug.log",
            "downloads/archive.zip",
            "java/bin/java",
            "libraries/example/library.jar",
            "logs/latest.log",
            "runtime/bin/java",
            "saves/world/level.dat",
            "screenshots/screen.png",
            "server-resource-packs/server.zip",
            "versions/1.21.1/1.21.1.json",
            ".DS_Store",
            "launcher_accounts.json",
            "launcher_accounts_microsoft_store.json",
            "launcher_profiles.json",
            "options.txt",
            "optionsof.txt",
            "quickplay.log",
            "quickplay.log.gz",
            "realms_persistence.json",
            "servers.dat",
            "servers.dat_old",
            "usercache.json",
            "usernamecache.json",
        ] {
            let path = source.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, b"excluded").unwrap();
        }

        let expected = vec![
            "config/settings.toml",
            "mods/enabled.jar",
            "mods/nested/enabled.jar",
            "resourcepacks/client-disabled.zip.disabled",
            "resourcepacks/custom/assets/demo/icon.png",
            "resourcepacks/example.zip",
            "shaderpacks/example.zip",
        ];
        let collected = collect_files(&source, &[]).unwrap();
        assert_eq!(
            collected
                .iter()
                .map(|file| file.relative.as_str())
                .collect::<Vec<_>>(),
            expected
        );

        build(&options(source, output.clone())).unwrap();
        let manifest = read_manifest(&output);
        assert_eq!(
            manifest
                .files
                .iter()
                .map(|file| file.path.as_str())
                .collect::<Vec<_>>(),
            expected
        );
        assert_eq!(manifest.file_count, Some(expected.len()));
    }

    #[test]
    fn external_links_are_hashed_but_not_copied() {
        let temporary = TemporaryDirectory::new("links");
        let (source, output) = fixture(temporary.path());
        let links = temporary.path().join("links.json");
        fs::write(
            &links,
            r#"{"mods/example.jar":"https://cdn.example.com/mods/example.jar"}"#,
        )
        .unwrap();
        let options = BuildOptions {
            links: Some(links),
            ..options(source, output.clone())
        };

        build(&options).unwrap();
        let manifest = read_manifest(&output);
        let external = manifest
            .files
            .iter()
            .find(|file| file.path == "mods/example.jar")
            .unwrap();

        assert_eq!(external.url, "https://cdn.example.com/mods/example.jar");
        assert!(
            !output
                .join("files")
                .join(&external.sha256)
                .join("mods/example.jar")
                .exists()
        );
    }

    #[test]
    fn indexed_publish_tracks_changes_and_repairs_same_size_damage() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let (source, output) = fixture(dir.path());
        let opts = options(source.clone(), output.clone());
        let cache = dir.path().join("index.json");
        let run = || -> anyhow::Result<_> {
            let mut idx = crate::index::Index::load(&cache, false)?;
            super::publish(&opts, &mut idx)?;
            crate::verify::check_indexed(&output, Some(&mut idx))?;
            idx.save(&cache)?;
            Ok(read_manifest(&output))
        };
        let first = run()?;
        let stamp = fs::metadata(output.join("manifest.json"))?.modified()?;
        assert_eq!(first.revision, run()?.revision);
        assert_eq!(
            stamp,
            fs::metadata(output.join("manifest.json"))?.modified()?
        );
        let item = first
            .files
            .iter()
            .find(|f| f.path == "mods/example.jar")
            .unwrap();
        let published = output.join(&item.url);
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&published, vec![0; item.size as usize])?;
        assert!(crate::verify::check(&output).is_err());
        assert_eq!(run()?.revision, first.revision);
        assert_eq!(fs::read(&published)?, b"example mod");
        fs::remove_file(source.join("mods/example.jar"))?;
        let next = run()?;
        assert_ne!(first.revision, next.revision);
        assert_eq!(first.files.len(), next.files.len() + 1);
        assert!(published.is_file());
        Ok(())
    }

    #[test]
    fn rebuild_repairs_a_tampered_content_file() {
        let temporary = TemporaryDirectory::new("repair");
        let (source, output) = fixture(temporary.path());
        let options = options(source, output.clone());
        build(&options).unwrap();
        let manifest = read_manifest(&output);
        let file = manifest
            .files
            .iter()
            .find(|file| file.path == "mods/example.jar")
            .unwrap();
        let published = output
            .join("files")
            .join(&file.sha256)
            .join("mods/example.jar");
        fs::write(&published, b"tampered").unwrap();

        build(&options).unwrap();

        assert_eq!(fs::read(published).unwrap(), b"example mod");
    }
}
