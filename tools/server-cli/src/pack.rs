use crate::args::PackOptions;
use crate::builder::{
    collect_files, validate_metadata, validate_optional_metadata, validate_server_address,
};
use anyhow::{Context, Result, bail};
use mossbridge_protocol::{
    LoaderKind, LoaderRef, PACK_METADATA_PATH, PACK_METADATA_SCHEMA_VERSION, PackServerMetadata,
    validate_pack_server_metadata, validate_relative_path,
};
use std::fs::{self, File};
use std::io::Write;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

pub fn build(options: &PackOptions) -> Result<()> {
    let name = validate_metadata("name", &options.name, 200)?;
    let pack_version = validate_metadata("pack version", &options.pack_version, 128)?;
    let minecraft = validate_metadata("Minecraft version", &options.minecraft, 64)?;
    let loader_version = if options.loader_kind == LoaderKind::Vanilla {
        validate_optional_metadata("loader version", &options.loader_version, 64)?
    } else {
        validate_metadata("loader version", &options.loader_version, 64)?
    };
    let server = validate_server_address(&options.server)?;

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
    if output_root == source_root || output_root.starts_with(&source_root) {
        bail!("output directory must be outside the source directory");
    }

    let files = collect_files(&source_root, &options.exclude)?;
    if files.is_empty() {
        bail!("source directory has no client files to package");
    }
    let total_bytes = files.iter().try_fold(0_u64, |total, file| {
        total
            .checked_add(file.size)
            .context("packaged file size overflow")
    })?;

    let loader = LoaderRef {
        kind: options.loader_kind,
        version: loader_version,
    };
    let mut dependencies = serde_json::Map::new();
    dependencies.insert(
        "minecraft".to_string(),
        serde_json::Value::String(minecraft.clone()),
    );
    if let Some((key, version)) = loader_dependency(&loader) {
        dependencies.insert(
            key.to_string(),
            serde_json::Value::String(version.to_string()),
        );
    }
    let manifest = serde_json::json!({
        "formatVersion": 1,
        "game": "minecraft",
        "versionId": pack_version,
        "name": name,
        "files": [],
        "dependencies": dependencies
    });
    let metadata = PackServerMetadata {
        schema_version: PACK_METADATA_SCHEMA_VERSION,
        server: server.clone(),
        name: Some(name.clone()),
        auto_join: options.auto_join,
    };
    validate_pack_server_metadata(&metadata).context("generated server metadata is invalid")?;

    let file_name = pack_file_name(&name, &pack_version);
    validate_relative_path(&file_name, "pack file name", false)?;
    let destination = output_root.join(&file_name);
    let temporary = destination.with_extension(format!(
        "mrpack.tmp-{}-{}",
        std::process::id(),
        unix_nanos()
    ));

    let result = write_pack(&temporary, &source_root, &files, &manifest, &metadata);
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if destination.exists() {
        fs::remove_file(&destination)
            .with_context(|| format!("replace existing pack {}", destination.display()))?;
    }
    fs::rename(&temporary, &destination)
        .with_context(|| format!("save pack to {}", destination.display()))?;

    println!("source:  {}", source_root.display());
    println!("output:  {}", destination.display());
    println!("name:    {name}");
    println!("version: {pack_version}");
    println!("server:  {server}");
    println!("autoJoin:{:>2}", options.auto_join);
    println!("files:   {}", files.len());
    println!("bytes:   {total_bytes}");
    Ok(())
}

fn write_pack(
    destination: &Path,
    source_root: &Path,
    files: &[crate::builder::CollectedFile],
    manifest: &serde_json::Value,
    metadata: &PackServerMetadata,
) -> Result<()> {
    let file = File::create(destination)
        .with_context(|| format!("create pack {}", destination.display()))?;
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);

    writer
        .start_file("modrinth.index.json", options)
        .context("create Modrinth manifest entry")?;
    writer
        .write_all(&serde_json::to_vec_pretty(manifest)?)
        .context("write Modrinth manifest")?;
    writer.write_all(b"\n")?;

    for entry in files {
        let archive_path = format!("overrides/{}", entry.relative);
        writer
            .start_file(&archive_path, options)
            .with_context(|| format!("create pack entry {}", entry.relative))?;
        let mut source = File::open(source_root.join(&entry.relative))
            .with_context(|| format!("open {}", source_root.join(&entry.relative).display()))?;
        let copied = std::io::copy(&mut source, &mut writer)
            .with_context(|| format!("write pack entry {}", entry.relative))?;
        if copied != entry.size {
            bail!(
                "file {} changed while packaging: expected {} bytes, copied {copied}",
                entry.relative,
                entry.size
            );
        }
    }

    writer
        .start_file(format!("overrides/{PACK_METADATA_PATH}"), options)
        .context("create server metadata entry")?;
    writer
        .write_all(&serde_json::to_vec_pretty(metadata)?)
        .context("write server metadata")?;
    writer.write_all(b"\n")?;

    let file = writer.finish().context("finish pack archive")?;
    file.sync_all().context("sync pack archive")?;
    Ok(())
}

fn loader_dependency(loader: &LoaderRef) -> Option<(&'static str, &str)> {
    let key = match loader.kind {
        LoaderKind::Vanilla => return None,
        LoaderKind::Fabric => "fabric-loader",
        LoaderKind::Quilt => "quilt-loader",
        LoaderKind::Forge => "forge",
        LoaderKind::NeoForge => "neoforge",
    };
    Some((key, loader.version.as_str()))
}

pub(crate) fn pack_file_name(name: &str, version: &str) -> String {
    let mut stem = String::new();
    for character in format!("mossbridge-{name}-{version}").chars() {
        if character.is_alphanumeric() || matches!(character, '-' | '_' | '.') {
            stem.push(character);
        } else {
            stem.push('-');
        }
        if stem.chars().count() >= 120 {
            break;
        }
    }
    let stem = stem.trim_end_matches(['-', '.', ' ']);
    format!("{stem}.mrpack")
}

fn unix_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{build, pack_file_name};
    use crate::args::PackOptions;
    use mossbridge_protocol::LoaderKind;
    use std::fs::{self, File};
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use zip::ZipArchive;

    struct TemporaryDirectory(PathBuf);

    impl TemporaryDirectory {
        fn new(label: &str) -> Self {
            let path = std::env::temp_dir().join(format!(
                "mossbridge-pack-{label}-{}-{}",
                std::process::id(),
                super::unix_nanos()
            ));
            fs::create_dir_all(&path).expect("create temporary directory");
            Self(path)
        }
    }

    impl Drop for TemporaryDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn packages_client_files_and_server_metadata() {
        let temporary = TemporaryDirectory::new("build");
        let source = temporary.0.join("client");
        let output = temporary.0.join("out");
        fs::create_dir_all(source.join("mods")).expect("create mods");
        fs::create_dir_all(source.join("config")).expect("create config");
        fs::create_dir_all(source.join(".mossbridge")).expect("create metadata dir");
        fs::create_dir_all(source.join("resourcepacks")).expect("create resourcepacks");
        fs::create_dir_all(source.join("shaderpacks")).expect("create shaderpacks");
        fs::create_dir_all(source.join("versions/1.21.1")).expect("create versions");
        fs::create_dir_all(source.join("server-resource-packs"))
            .expect("create server resource packs");
        fs::create_dir_all(source.join("runtime/bin")).expect("create runtime");
        fs::create_dir_all(source.join("libraries")).expect("create libraries");
        fs::create_dir_all(source.join("saves/world")).expect("create saves");
        fs::create_dir_all(source.join("logs")).expect("create logs");
        File::create(source.join("mods/example.jar"))
            .expect("create mod")
            .write_all(b"jar")
            .expect("write mod");
        File::create(source.join("mods/disabled.jar.disabled"))
            .expect("create disabled mod")
            .write_all(b"disabled")
            .expect("write disabled mod");
        File::create(source.join("config/example.toml"))
            .expect("create config")
            .write_all(b"enabled = true")
            .expect("write config");
        File::create(source.join("resourcepacks/example.zip"))
            .expect("create resource pack")
            .write_all(b"resource pack")
            .expect("write resource pack");
        File::create(source.join("shaderpacks/example.zip"))
            .expect("create shader pack")
            .write_all(b"shader pack")
            .expect("write shader pack");
        File::create(source.join("options.txt"))
            .expect("create options")
            .write_all(b"fov:1")
            .expect("write options");
        File::create(source.join("versions/1.21.1/1.21.1.json"))
            .expect("create version")
            .write_all(b"{}")
            .expect("write version");
        File::create(source.join("server-resource-packs/server.zip"))
            .expect("create server resource pack")
            .write_all(b"server")
            .expect("write server resource pack");
        File::create(source.join("runtime/bin/java"))
            .expect("create runtime")
            .write_all(b"runtime")
            .expect("write runtime");
        File::create(source.join("libraries/example.jar"))
            .expect("create library")
            .write_all(b"library")
            .expect("write library");
        File::create(source.join("saves/world/level.dat"))
            .expect("create save")
            .write_all(b"save")
            .expect("write save");
        File::create(source.join("logs/latest.log"))
            .expect("create log")
            .write_all(b"log")
            .expect("write log");
        File::create(source.join(".mossbridge/server.json"))
            .expect("create old metadata")
            .write_all(br#"{"stale":"stale metadata"}"#)
            .expect("write old metadata");

        build(&PackOptions {
            root: source,
            out: output.clone(),
            name: "Rhyme MC".to_string(),
            pack_version: "1.5.1".to_string(),
            minecraft: "1.21.1".to_string(),
            loader_kind: LoaderKind::NeoForge,
            loader_version: "21.1.268".to_string(),
            server: "mc.example.com:35383".to_string(),
            auto_join: true,
            exclude: Vec::new(),
        })
        .expect("build pack");

        let pack_path = output.join(pack_file_name("Rhyme MC", "1.5.1"));
        let file = File::open(&pack_path).expect("open pack");
        let mut archive = ZipArchive::new(file).expect("read pack");
        let names = (0..archive.len())
            .map(|index| {
                archive
                    .by_index(index)
                    .expect("read entry")
                    .name()
                    .to_string()
            })
            .collect::<Vec<_>>();
        assert!(names.contains(&"modrinth.index.json".to_string()));
        assert!(names.contains(&"overrides/mods/example.jar".to_string()));
        assert!(names.contains(&"overrides/config/example.toml".to_string()));
        assert!(names.contains(&"overrides/resourcepacks/example.zip".to_string()));
        assert!(names.contains(&"overrides/shaderpacks/example.zip".to_string()));
        assert!(!names.contains(&"overrides/options.txt".to_string()));
        for excluded in [
            "overrides/mods/disabled.jar.disabled",
            "overrides/versions/1.21.1/1.21.1.json",
            "overrides/server-resource-packs/server.zip",
            "overrides/runtime/bin/java",
            "overrides/libraries/example.jar",
            "overrides/saves/world/level.dat",
            "overrides/logs/latest.log",
        ] {
            assert!(!names.iter().any(|name| name == excluded), "{excluded}");
        }
        assert!(
            !names
                .iter()
                .any(|name| name.contains(".mossbridge/server.json")
                    && !name.starts_with("overrides/.mossbridge/"))
        );

        let mut metadata = String::new();
        archive
            .by_name("overrides/.mossbridge/server.json")
            .expect("metadata entry")
            .read_to_string(&mut metadata)
            .expect("read metadata");
        assert!(metadata.contains("\"server\": \"mc.example.com:35383\""));
        assert!(metadata.contains("\"name\": \"Rhyme MC\""));
        assert!(metadata.contains("\"autoJoin\": true"));
        assert!(!metadata.contains("stale metadata"));

        let mut manifest = String::new();
        archive
            .by_name("modrinth.index.json")
            .expect("manifest entry")
            .read_to_string(&mut manifest)
            .expect("read manifest");
        assert!(manifest.contains("\"neoforge\": \"21.1.268\""));
    }
}
