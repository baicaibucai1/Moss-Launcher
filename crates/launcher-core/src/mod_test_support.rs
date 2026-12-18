use serde_json::json;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

pub(crate) struct TestDirectory {
    pub(crate) path: PathBuf,
}

impl TestDirectory {
    pub(crate) fn new(label: &str) -> Self {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "mossbridge-mod-{label}-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir_all(&path).expect("create test directory");
        Self { path }
    }

    pub(crate) fn game_root(&self) -> PathBuf {
        let root = self.path.join("instance");
        fs::create_dir_all(root.join("mods")).expect("create mods directory");
        root
    }

    pub(crate) fn cache_root(&self) -> PathBuf {
        self.path.join("cache")
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn write_jar_entries(path: &Path, entries: &[(&str, &[u8])]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("create jar parent");
    }
    let file = File::create(path).expect("create jar");
    let mut writer = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(CompressionMethod::Deflated);
    for (name, bytes) in entries {
        writer.start_file(*name, options).expect("start jar entry");
        writer.write_all(bytes).expect("write jar entry");
    }
    writer.finish().expect("finish jar");
}

pub(crate) fn fabric_metadata(id: &str, name: &str, version: &str, icon: Option<&str>) -> Vec<u8> {
    let mut value = json!({
        "schemaVersion": 1,
        "id": id,
        "version": version,
        "name": name,
        "description": "A fabric test mod",
        "authors": ["Alice", "Bob"],
        "environment": "client",
        "depends": {
            "minecraft": "1.21.x",
            "fabricloader": ">=0.16"
        }
    });
    if let Some(icon) = icon {
        value["icon"] = json!(icon);
    }
    serde_json::to_vec(&value).expect("serialize fabric metadata")
}

pub(crate) fn fabric_jar(
    path: &Path,
    id: &str,
    name: &str,
    version: &str,
    icon: Option<(&str, &[u8])>,
) {
    let metadata = fabric_metadata(id, name, version, icon.map(|(icon_path, _)| icon_path));
    let mut entries = vec![("fabric.mod.json", metadata.as_slice())];
    if let Some((icon_path, bytes)) = icon {
        entries.push((icon_path, bytes));
    }
    write_jar_entries(path, &entries);
}
