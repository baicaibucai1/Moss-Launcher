use launcher_core::LoaderRef;
use launcher_core::mod_compatibility::{
    DependencyResolutionStatus, ModChangeOperation, ModCompatibilityContext,
    ModCompatibilityIssueCode, ModIssueSeverity, ModRuntimeEnvironment, ModSuggestedAction,
    ModrinthHintSource, ModrinthMappingSource, ModrinthModReference, ModrinthOfficialDependency,
    ModrinthOfficialMetadata, ModrinthProjectMapping, analyze_instance_mods, preview_mod_changes,
};
use launcher_core::mod_dependencies::{
    ModDependencyKind, ModEnvironment, VersionMatch, VersionRangeScheme,
    evaluate_version_constraint, inspect_mod_archive,
};
use launcher_core::packs::LoaderKind;
use serde_json::json;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use zip::write::SimpleFileOptions;
use zip::{CompressionMethod, ZipWriter};

static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

struct TestDirectory {
    path: PathBuf,
}

impl TestDirectory {
    fn new(label: &str) -> Self {
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mossbridge-mod-compat-{label}-{}-{id}",
            std::process::id()
        ));
        if path.exists() {
            fs::remove_dir_all(&path).expect("remove stale temp directory");
        }
        fs::create_dir_all(&path).expect("create temp directory");
        Self { path }
    }

    fn game_root(&self) -> PathBuf {
        let root = self.path.join("instance");
        fs::create_dir_all(root.join("mods")).expect("create mods directory");
        root
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn write_jar(path: &Path, entries: &[(&str, &[u8])]) {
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

fn fabric_jar(
    dir: &Path,
    file_name: &str,
    id: &str,
    version: &str,
    extra: serde_json::Value,
) -> PathBuf {
    let mut metadata = json!({
        "schemaVersion": 1,
        "id": id,
        "version": version,
        "name": format!("{id} display"),
        "environment": "*"
    });
    if let Some(extra) = extra.as_object() {
        for (key, value) in extra {
            metadata
                .as_object_mut()
                .expect("metadata object")
                .insert(key.clone(), value.clone());
        }
    }
    let bytes = serde_json::to_vec(&metadata).expect("serialize fabric metadata");
    let path = dir.join(file_name);
    write_jar(&path, &[("fabric.mod.json", &bytes)]);
    path
}

fn forge_jar(path: &Path, toml: &str) {
    write_jar(path, &[("META-INF/mods.toml", toml.as_bytes())]);
}

fn neoforge_jar(path: &Path, toml: &str) {
    write_jar(path, &[("META-INF/neoforge.mods.toml", toml.as_bytes())]);
}

fn fabric_env() -> ModRuntimeEnvironment {
    ModRuntimeEnvironment::new(
        "fabric-test",
        Some("1.21.1".to_string()),
        Some(LoaderRef {
            kind: LoaderKind::Fabric,
            version: "0.16.14".to_string(),
        }),
    )
    .with_java_major(Some(21))
    .with_side(ModEnvironment::Client)
}

fn neoforge_env() -> ModRuntimeEnvironment {
    ModRuntimeEnvironment::new(
        "neoforge-test",
        Some("1.21.1".to_string()),
        Some(LoaderRef {
            kind: LoaderKind::NeoForge,
            version: "21.1.268".to_string(),
        }),
    )
    .with_java_major(Some(21))
    .with_side(ModEnvironment::Client)
}

fn write_jarjar_host(
    path: &Path,
    host_id: &str,
    metadata: &serde_json::Value,
    embedded_jars: &[(&str, &[u8])],
) {
    let toml = format!(
        r#"
modLoader = "javafml"
license = "MIT"

[[mods]]
modId = "{host_id}"
version = "1.0.0"
displayName = "{host_id}"
"#
    );
    let metadata = serde_json::to_vec(metadata).expect("serialize JarJar metadata");
    let mut entries = vec![
        ("META-INF/neoforge.mods.toml", toml.as_bytes()),
        ("META-INF/jarjar/metadata.json", metadata.as_slice()),
    ];
    entries.extend_from_slice(embedded_jars);
    write_jar(path, &entries);
}

#[test]
fn parses_fabric_dependency_kinds_aliases_environment_and_nested_ids() {
    let temp = TestDirectory::new("fabric-meta");
    let root = temp.game_root();
    let nested = temp.path.join("nested.jar");
    fabric_jar(&temp.path, "nested.jar", "nested_lib", "0.3.0", json!({}));
    let nested_bytes = fs::read(&nested).expect("read nested jar");
    let host = root.join("mods/host.jar");
    let host_json = json!({
        "schemaVersion": 1,
        "id": "host",
        "version": "1.2.3",
        "name": "host display",
        "environment": "client",
        "provides": ["compat_host", "alias_host"],
        "depends": {
            "minecraft": ">=1.21 <1.22",
            "fabricloader": ">=0.16",
            "java": ">=21",
            "sodium": ["~0.6.0", ">=0.7"],
            "missing_required": ">=1.0"
        },
        "recommends": {"iris": ">=1.7"},
        "suggests": {"modmenu": "*"},
        "breaks": {"broken": ">=2.0"},
        "conflicts": {"legacy_conflict": "1.x"},
        "jars": [{"file": "META-INF/jars/nested.jar"}]
    });
    let host_bytes = serde_json::to_vec(&host_json).expect("serialize host");
    write_jar(
        &host,
        &[
            ("fabric.mod.json", &host_bytes),
            ("META-INF/jars/nested.jar", &nested_bytes),
        ],
    );

    let metadata = inspect_mod_archive(&host).expect("inspect fabric archive");
    let manifest = &metadata.manifests[0];
    let mod_metadata = &manifest.mods[0];
    assert_eq!(mod_metadata.mod_id, "host");
    assert_eq!(mod_metadata.environment, ModEnvironment::Client);
    assert_eq!(mod_metadata.provides, ["compat_host", "alias_host"]);
    let required = mod_metadata
        .dependencies
        .iter()
        .find(|dependency| dependency.target_mod_id == "sodium")
        .expect("sodium dependency");
    assert_eq!(required.kind, ModDependencyKind::Required);
    assert_eq!(required.version.scheme, VersionRangeScheme::Fabric);
    assert_eq!(required.version.alternatives.len(), 2);
    assert_eq!(
        evaluate_version_constraint(&required.version, "0.6.5").outcome,
        VersionMatch::Compatible
    );
    assert_eq!(
        evaluate_version_constraint(&required.version, "0.8.0").outcome,
        VersionMatch::Compatible
    );
    assert_eq!(
        evaluate_version_constraint(&required.version, "0.5.9").outcome,
        VersionMatch::IncompatibleLow
    );
    assert_eq!(
        mod_metadata
            .dependencies
            .iter()
            .find(|dependency| dependency.target_mod_id == "iris")
            .expect("iris")
            .kind,
        ModDependencyKind::Recommended
    );
    assert_eq!(
        mod_metadata
            .dependencies
            .iter()
            .find(|dependency| dependency.target_mod_id == "modmenu")
            .expect("modmenu")
            .kind,
        ModDependencyKind::Optional
    );
    assert_eq!(
        mod_metadata
            .dependencies
            .iter()
            .find(|dependency| dependency.target_mod_id == "broken")
            .expect("broken")
            .kind,
        ModDependencyKind::Incompatible
    );
    assert_eq!(
        mod_metadata
            .dependencies
            .iter()
            .find(|dependency| dependency.target_mod_id == "legacy_conflict")
            .expect("legacy")
            .kind,
        ModDependencyKind::Conflict
    );
    assert_eq!(metadata.embedded_jars.len(), 1);
    assert_eq!(metadata.embedded_jars[0].mods[0].mod_id, "nested_lib");
    assert_eq!(
        metadata.embedded_jars[0].mods[0].version.as_deref(),
        Some("0.3.0")
    );
}

#[test]
fn parses_forge_neoforge_and_jar_in_jar_metadata() {
    let temp = TestDirectory::new("forge-meta");
    let forge = temp.path.join("forge.jar");
    write_jar(
        &forge,
        &[
            (
                "META-INF/MANIFEST.MF",
                b"Manifest-Version: 1.0\r\nImplementation-Version: 2.4.1\r\n\r\n",
            ),
            (
                "META-INF/mods.toml",
                br#"
modLoader = "javafml"
loaderVersion = "[47,)"
license = "MIT"

[[mods]]
modId = "forge_mod"
version = "${file.jarVersion}"
displayName = "Forge Mod"
provides = ["legacy_identity"]

[[dependencies.forge_mod]]
modId = "forge"
mandatory = true
versionRange = "[47,48)"
ordering = "AFTER"
side = "BOTH"

[[dependencies.forge_mod]]
modId = "minecraft"
mandatory = true
versionRange = "[1.20.1]"
side = "BOTH"

[[dependencies.forge_mod]]
modId = "optional_lib"
mandatory = false
versionRange = "[1.0,2.0)"
side = "CLIENT"

[features.forge_mod]
java_version = "[17,)"
"#,
            ),
        ],
    );
    let metadata = inspect_mod_archive(&forge).expect("inspect forge");
    let manifest = &metadata.manifests[0];
    assert_eq!(manifest.loader, LoaderKind::Forge);
    assert_eq!(
        manifest
            .loader_requirement
            .as_ref()
            .expect("loader range")
            .raw,
        "[47,)"
    );
    let metadata_mod = &manifest.mods[0];
    assert_eq!(metadata_mod.version.as_deref(), Some("2.4.1"));
    assert_eq!(metadata_mod.provides, ["legacy_identity"]);
    let optional = metadata_mod
        .dependencies
        .iter()
        .find(|dependency| dependency.target_mod_id == "optional_lib")
        .expect("optional dependency");
    assert_eq!(optional.kind, ModDependencyKind::Optional);
    assert_eq!(optional.environment, ModEnvironment::Client);
    assert_eq!(optional.version.scheme, VersionRangeScheme::Maven);
    let java = metadata_mod
        .dependencies
        .iter()
        .find(|dependency| dependency.target_mod_id == "java")
        .expect("java feature");
    assert_eq!(java.version.raw, "[17,)");

    let neo = temp.path.join("neo.jar");
    neoforge_jar(
        &neo,
        r#"
modLoader = "javafml"
loaderVersion = "[1,)"
license = "MIT"

[[mods]]
modId = "neo_mod"
version = "3.1.0"
displayName = "Neo Mod"

[[dependencies.neo_mod]]
modId = "neoforge"
type = "required"
versionRange = "[21.1,)"
ordering = "NONE"
side = "BOTH"

[[dependencies.neo_mod]]
modId = "optional_lib"
type = "optional"
versionRange = "[1.0,2.0)"
ordering = "NONE"
side = "BOTH"

[[dependencies.neo_mod]]
modId = "enemy_lib"
type = "incompatible"
versionRange = "[1.0,2.0)"
ordering = "NONE"
side = "CLIENT"
reason = "known crash"

[[dependencies.neo_mod]]
modId = "old_lib"
type = "discouraged"
versionRange = "[0.1,0.2)"
ordering = "NONE"
side = "BOTH"

[features.neo_mod]
javaVersion = "[21,)"
"#,
    );
    let neo_metadata = inspect_mod_archive(&neo).expect("inspect neoforge");
    let neo_mod = &neo_metadata.manifests[0].mods[0];
    assert_eq!(neo_mod.loader, LoaderKind::NeoForge);
    assert_eq!(
        neo_mod
            .dependencies
            .iter()
            .find(|dependency| dependency.target_mod_id == "enemy_lib")
            .expect("enemy")
            .kind,
        ModDependencyKind::Incompatible
    );
    assert_eq!(
        neo_mod
            .dependencies
            .iter()
            .find(|dependency| dependency.target_mod_id == "old_lib")
            .expect("old")
            .kind,
        ModDependencyKind::Conflict
    );
    assert_eq!(
        neo_mod
            .dependencies
            .iter()
            .find(|dependency| dependency.target_mod_id == "java")
            .expect("java")
            .version
            .raw,
        "[21,)"
    );
    assert_eq!(
        neo_mod
            .dependencies
            .iter()
            .find(|dependency| dependency.target_mod_id == "optional_lib")
            .expect("optional")
            .kind,
        ModDependencyKind::Optional
    );

    let nested_neo = fs::read(&neo).expect("read neo jar");
    let jarjar_host = temp.path.join("jarjar-host.jar");
    let jarjar = json!({
        "jars": [{
            "identifier": {"group": "example.org", "artifact": "neo_mod"},
            "version": {"range": "[3.0,4.0)", "artifactVersion": "3.1.0"},
            "path": "META-INF/jarjar/neo.jar",
            "isObfuscated": false
        }]
    });
    write_jar(
        &jarjar_host,
        &[
            (
                "META-INF/mods.toml",
                br#"
modLoader="javafml"
loaderVersion="[47,)"
license="MIT"
[[mods]]
modId="jarjar_host"
version="1.0.0"
"#,
            ),
            (
                "META-INF/jarjar/metadata.json",
                serde_json::to_vec(&jarjar)
                    .expect("serialize jarjar")
                    .as_slice(),
            ),
            ("META-INF/jarjar/neo.jar", &nested_neo),
        ],
    );
    let jarjar_metadata = inspect_mod_archive(&jarjar_host).expect("inspect jarjar host");
    assert!(jarjar_metadata.diagnostics.is_empty());
    assert_eq!(jarjar_metadata.embedded_jars.len(), 1);
    assert_eq!(
        jarjar_metadata.embedded_jars[0].maven_group.as_deref(),
        Some("example.org")
    );
    assert_eq!(jarjar_metadata.embedded_jars[0].mods[0].mod_id, "neo_mod");
}

#[test]
fn analyzes_dependency_matrix_without_misclassifying_optional_or_runtime_dependencies() {
    let temp = TestDirectory::new("analysis-matrix");
    let root = temp.game_root();
    let mods = root.join("mods");

    fabric_jar(
        &mods,
        "main.jar",
        "main",
        "1.0.0",
        json!({
            "depends": {
                "minecraft": ">=1.21 <1.22",
                "fabricloader": ">=0.16",
                "java": ">=21",
                "missing_required": ">=1.0",
                "low_lib": ">=2.0",
                "high_lib": "<=1.0",
                "disabled_lib": "*",
                "alias_lib": ">=1.0",
                "cycle_a": ">=1.0"
            },
            "suggests": {"optional_missing": "*"},
            "recommends": {"recommended_missing": ">=2.0"}
        }),
    );
    fabric_jar(&mods, "low_lib.jar", "low_lib", "1.5.0", json!({}));
    fabric_jar(&mods, "high_lib.jar", "high_lib", "2.0.0", json!({}));
    fabric_jar(
        &mods,
        "disabled_lib.jar.disabled",
        "disabled_lib",
        "1.0.0",
        json!({}),
    );
    fabric_jar(
        &mods,
        "alias_provider.jar",
        "alias_provider",
        "1.2.0",
        json!({"provides": ["alias_lib"]}),
    );
    fabric_jar(
        &mods,
        "cycle_a.jar",
        "cycle_a",
        "1.0.0",
        json!({"depends": {"cycle_b": "*"}}),
    );
    fabric_jar(
        &mods,
        "cycle_b.jar",
        "cycle_b",
        "1.0.0",
        json!({"depends": {"cycle_a": "*"}}),
    );
    fabric_jar(
        &mods,
        "server_only.jar",
        "server_only",
        "1.0.0",
        json!({"environment": "server"}),
    );
    fabric_jar(
        &mods,
        "hard_break.jar",
        "hard_break",
        "1.0.0",
        json!({"breaks": {"low_lib": ">=1.0"}}),
    );
    fabric_jar(
        &mods,
        "soft_conflict.jar",
        "soft_conflict",
        "1.0.0",
        json!({"conflicts": {"low_lib": "1.x"}}),
    );
    fabric_jar(
        &mods,
        "unknown_range.jar",
        "unknown_range",
        "1.0.0",
        json!({"depends": {"low_lib": ">=1.0 || <2.0"}}),
    );
    fabric_jar(
        &mods,
        "unknown_conflict.jar",
        "unknown_conflict",
        "1.0.0",
        json!({"conflicts": {"low_lib": ">=1.0 || <2.0"}}),
    );
    fabric_jar(
        &mods,
        "unknown_break.jar",
        "unknown_break",
        "1.0.0",
        json!({"breaks": {"low_lib": ">=1.0 || <2.0"}}),
    );
    fabric_jar(
        &mods,
        "duplicate_mod_a.jar",
        "duplicate_mod",
        "1.0.0",
        json!({}),
    );
    fabric_jar(
        &mods,
        "duplicate_mod_b.jar",
        "duplicate_mod",
        "2.0.0",
        json!({}),
    );
    fabric_jar(
        &mods,
        "mixed_duplicate_a.jar",
        "mixed_duplicate",
        "1.0.0",
        json!({}),
    );
    fabric_jar(
        &mods,
        "mixed_duplicate_b.jar.disabled",
        "mixed_duplicate",
        "2.0.0",
        json!({}),
    );
    fs::write(mods.join("broken.jar"), b"not a zip").expect("write invalid jar");

    let report = analyze_instance_mods(&root, &fabric_env(), &ModCompatibilityContext::default())
        .expect("analyze instance");

    let missing = report
        .issues
        .iter()
        .find(|issue| {
            issue.mod_id == "main" && issue.related_mod_id.as_deref() == Some("missing_required")
        })
        .expect("missing required dependency");
    assert_eq!(
        missing.code,
        ModCompatibilityIssueCode::MissingRequiredDependency
    );
    assert_eq!(missing.severity, ModIssueSeverity::Error);
    assert!(missing.blocking);
    assert_eq!(
        missing.suggested_action,
        ModSuggestedAction::InstallDependency
    );
    assert!(missing.message.contains("缺少必需前置"));
    let missing_json = serde_json::to_value(missing).expect("serialize issue");
    assert_eq!(missing_json["code"], "missingRequiredDependency");
    assert_eq!(missing_json["severity"], "error");
    assert_eq!(missing_json["suggestedAction"], "installDependency");
    assert!(missing_json.get("affectedFiles").is_some());

    for target in ["optional_missing", "recommended_missing"] {
        let issue = report
            .issues
            .iter()
            .find(|issue| issue.mod_id == "main" && issue.related_mod_id.as_deref() == Some(target))
            .expect("non-blocking missing dependency issue");
        assert!(!issue.blocking);
    }
    assert_eq!(
        report
            .issues
            .iter()
            .find(|issue| issue.related_mod_id.as_deref() == Some("optional_missing"))
            .expect("optional")
            .severity,
        ModIssueSeverity::Info
    );
    assert_eq!(
        report
            .issues
            .iter()
            .find(|issue| issue.related_mod_id.as_deref() == Some("recommended_missing"))
            .expect("recommended")
            .severity,
        ModIssueSeverity::Warning
    );

    let low = report
        .issues
        .iter()
        .find(|issue| {
            issue.related_mod_id.as_deref() == Some("low_lib")
                && issue.code == ModCompatibilityIssueCode::IncompatibleDependencyVersion
        })
        .expect("low version");
    assert!(low.blocking);
    assert_eq!(low.suggested_action, ModSuggestedAction::UpdateDependency);
    let high = report
        .issues
        .iter()
        .find(|issue| issue.related_mod_id.as_deref() == Some("high_lib"))
        .expect("high version");
    assert!(high.blocking);
    assert_eq!(
        high.suggested_action,
        ModSuggestedAction::DowngradeDependency
    );
    let disabled = report
        .issues
        .iter()
        .find(|issue| issue.related_mod_id.as_deref() == Some("disabled_lib"))
        .expect("disabled dependency");
    assert_eq!(
        disabled.code,
        ModCompatibilityIssueCode::DisabledRequiredDependency
    );
    assert_eq!(
        disabled.suggested_action,
        ModSuggestedAction::EnableDependency
    );
    assert!(disabled.blocking);

    assert!(!report.issues.iter().any(|issue| {
        issue.mod_id == "main"
            && matches!(
                issue.related_mod_id.as_deref(),
                Some("alias_lib" | "minecraft" | "fabricloader" | "java")
            )
    }));
    let cycle = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::DependencyCycle)
        .expect("cycle issue");
    assert_eq!(cycle.severity, ModIssueSeverity::Warning);
    assert!(!cycle.blocking);
    assert!(cycle.message.contains("cycle_a") && cycle.message.contains("cycle_b"));

    let broken = report
        .issues
        .iter()
        .find(|issue| {
            issue.mod_id == "broken"
                && issue.code == ModCompatibilityIssueCode::UnrecognizedMetadata
        })
        .expect("broken metadata");
    assert_eq!(broken.severity, ModIssueSeverity::Unknown);
    assert!(!broken.blocking);
    assert!(broken.message.contains("无法识别"));

    let duplicate = report
        .issues
        .iter()
        .find(|issue| {
            issue.code == ModCompatibilityIssueCode::DuplicateMod && issue.mod_id == "duplicate_mod"
        })
        .expect("duplicate mod");
    assert!(duplicate.blocking);
    assert_eq!(
        duplicate.suggested_action,
        ModSuggestedAction::RemoveDuplicate
    );
    assert_eq!(duplicate.affected_files.len(), 2);

    let mixed_duplicate = report
        .issues
        .iter()
        .find(|issue| {
            issue.code == ModCompatibilityIssueCode::DuplicateMod
                && issue.mod_id == "mixed_duplicate"
        })
        .expect("duplicate with one disabled copy");
    assert!(!mixed_duplicate.blocking);
    assert_eq!(mixed_duplicate.severity, ModIssueSeverity::Warning);

    let server_only = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::ServerOnlyModOnClient)
        .expect("server-only mod");
    assert_eq!(server_only.severity, ModIssueSeverity::Warning);
    assert!(!server_only.blocking);

    let hard_break = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::ExplicitIncompatible)
        .expect("explicit incompatible");
    assert!(hard_break.blocking);
    assert_eq!(hard_break.severity, ModIssueSeverity::Error);
    let soft_conflict = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::ModConflict)
        .expect("soft conflict");
    assert!(!soft_conflict.blocking);
    assert_eq!(soft_conflict.severity, ModIssueSeverity::Warning);

    let unknown = report
        .issues
        .iter()
        .find(|issue| issue.mod_id == "unknown_range")
        .expect("unknown expression");
    assert_eq!(unknown.severity, ModIssueSeverity::Unknown);
    assert!(!unknown.blocking);
    assert_eq!(unknown.suggested_action, ModSuggestedAction::ManualReview);
    for mod_id in ["unknown_conflict", "unknown_break"] {
        let issue = report
            .issues
            .iter()
            .find(|issue| issue.mod_id == mod_id)
            .expect("unknown conflict expression");
        assert_eq!(
            issue.code,
            ModCompatibilityIssueCode::UnknownVersionRequirement
        );
        assert_eq!(issue.severity, ModIssueSeverity::Unknown);
        assert!(!issue.blocking);
    }

    assert_eq!(
        report.error_count,
        report
            .issues
            .iter()
            .filter(|issue| issue.severity == ModIssueSeverity::Error)
            .count()
    );
    assert_eq!(
        report.warning_count,
        report
            .issues
            .iter()
            .filter(|issue| issue.severity == ModIssueSeverity::Warning)
            .count()
    );
    assert_eq!(
        report.total_mods,
        report.enabled_mods + report.disabled_mods
    );
}

#[test]
fn enforces_loader_specific_optional_java_and_loader_compatibility() {
    let temp = TestDirectory::new("loader-rules");
    let root = temp.game_root();
    let mods = root.join("mods");
    let env = ModRuntimeEnvironment::new(
        "forge-test",
        Some("1.20.1".to_string()),
        Some(LoaderRef {
            kind: LoaderKind::Forge,
            version: "47.2.0".to_string(),
        }),
    )
    .with_java_major(Some(17));

    forge_jar(
        &mods.join("consumer.jar"),
        r#"
modLoader="javafml"
loaderVersion="[47,)"
license="MIT"
[[mods]]
modId="consumer"
version="1.0.0"
displayName="Consumer"
[[dependencies.consumer]]
modId="forge"
mandatory=true
versionRange="[47,)"
ordering="NONE"
side="BOTH"
[[dependencies.consumer]]
modId="minecraft"
mandatory=true
versionRange="[1.20.1]"
ordering="NONE"
side="BOTH"
[[dependencies.consumer]]
modId="optional_lib"
mandatory=false
versionRange="[1.0,2.0)"
ordering="NONE"
side="BOTH"
[features.consumer]
java_version="[21,)"
"#,
    );
    forge_jar(
        &mods.join("optional_lib.jar"),
        r#"
[[mods]]
modId="optional_lib"
version="2.5.0"
"#,
    );
    forge_jar(
        &mods.join("environment_mismatch.jar"),
        r#"
modLoader="javafml"
loaderVersion="[99,)"
license="MIT"
[[mods]]
modId="environment_mismatch"
version="1.0.0"
[[dependencies.environment_mismatch]]
modId="minecraft"
mandatory=true
versionRange="[1.21,1.22)"
side="BOTH"
"#,
    );
    fabric_jar(
        &mods,
        "wrong_loader.jar",
        "wrong_loader",
        "1.0.0",
        json!({}),
    );

    let report = analyze_instance_mods(&root, &env, &ModCompatibilityContext::default()).unwrap();
    let optional = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::IncompatibleDependencyVersion)
        .expect("installed optional mismatch blocks under Forge semantics");
    assert!(optional.blocking);
    assert_eq!(optional.severity, ModIssueSeverity::Error);
    let java = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::IncompatibleJavaVersion)
        .expect("java requirement");
    assert!(java.blocking);
    let loader = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::IncompatibleLoader)
        .expect("wrong loader");
    assert!(loader.blocking);
    assert_eq!(loader.suggested_action, ModSuggestedAction::ChangeLoader);
    let mc = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::IncompatibleMinecraftVersion)
        .expect("minecraft mismatch");
    assert!(mc.blocking);
    let loader_version = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::IncompatibleLoaderVersion)
        .expect("loader version mismatch");
    assert!(loader_version.blocking);
    assert_eq!(
        loader_version.suggested_action,
        ModSuggestedAction::ChangeLoader
    );
}

#[test]
fn analyzes_neoforge_runtime_dependencies_and_incompatibility_types() {
    let temp = TestDirectory::new("neoforge-analysis");
    let root = temp.game_root();
    let mods = root.join("mods");
    neoforge_jar(
        &mods.join("neo_consumer.jar"),
        r#"
modLoader="javafml"
loaderVersion="[1,)"
license="MIT"
[[mods]]
modId="neo_consumer"
version="1.0.0"
displayName="Neo Consumer"
[[dependencies.neo_consumer]]
modId="neoforge"
type="required"
versionRange="[21.1,)"
ordering="NONE"
side="BOTH"
[[dependencies.neo_consumer]]
modId="minecraft"
type="required"
versionRange="[1.21.1,1.22)"
ordering="NONE"
side="BOTH"
[[dependencies.neo_consumer]]
modId="neo_optional"
type="optional"
versionRange="[1.0,2.0)"
ordering="NONE"
side="BOTH"
[[dependencies.neo_consumer]]
modId="neo_enemy"
type="incompatible"
versionRange="[1.0,2.0)"
ordering="NONE"
side="BOTH"
[[dependencies.neo_consumer]]
modId="neo_legacy"
type="discouraged"
versionRange="[1.0,2.0)"
ordering="NONE"
side="BOTH"
[features.neo_consumer]
javaVersion="[21,)"
"#,
    );
    neoforge_jar(
        &mods.join("neo_optional.jar"),
        r#"
[[mods]]
modId="neo_optional"
version="1.5.0"
"#,
    );
    neoforge_jar(
        &mods.join("neo_enemy.jar"),
        r#"
[[mods]]
modId="neo_enemy"
version="1.5.0"
"#,
    );
    neoforge_jar(
        &mods.join("neo_legacy.jar"),
        r#"
[[mods]]
modId="neo_legacy"
version="1.5.0"
"#,
    );
    let env = ModRuntimeEnvironment::new(
        "neoforge-test",
        Some("1.21.1".to_string()),
        Some(LoaderRef {
            kind: LoaderKind::NeoForge,
            version: "21.1.268".to_string(),
        }),
    )
    .with_java_major(Some(21));
    let report = analyze_instance_mods(&root, &env, &ModCompatibilityContext::default()).unwrap();
    assert!(!report.issues.iter().any(|issue| {
        issue.mod_id == "neo_consumer"
            && matches!(
                issue.related_mod_id.as_deref(),
                Some("neoforge" | "minecraft" | "java" | "neo_optional")
            )
    }));
    assert!(report.issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::ExplicitIncompatible
            && issue.mod_id == "neo_consumer"
            && issue.related_mod_id.as_deref() == Some("neo_enemy")
            && issue.blocking
    }));
    assert!(report.issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::ModConflict
            && issue.mod_id == "neo_consumer"
            && issue.related_mod_id.as_deref() == Some("neo_legacy")
            && !issue.blocking
    }));
}

#[test]
fn reports_jarjar_version_constraint_conflicts_as_blocking() {
    let temp = TestDirectory::new("jarjar-conflict");
    let root = temp.game_root();
    let mods = root.join("mods");
    let metadata = json!({
        "jars": [{
            "identifier": {"group": "example.org", "artifact": "embedded_lib"},
            "version": {"range": "[1.0,2.0)", "artifactVersion": "2.5.0"},
            "path": null,
            "isObfuscated": false
        }]
    });
    write_jar(
        &mods.join("jarjar_host.jar"),
        &[
            (
                "META-INF/mods.toml",
                br#"
modLoader="javafml"
loaderVersion="[47,)"
license="MIT"
[[mods]]
modId="jarjar_host"
version="1.0.0"
"#,
            ),
            (
                "META-INF/jarjar/metadata.json",
                &serde_json::to_vec(&metadata).unwrap(),
            ),
        ],
    );
    let env = ModRuntimeEnvironment::new(
        "forge-jarjar",
        Some("1.20.1".to_string()),
        Some(LoaderRef {
            kind: LoaderKind::Forge,
            version: "47.2.0".to_string(),
        }),
    )
    .with_java_major(Some(17));
    let report = analyze_instance_mods(&root, &env, &ModCompatibilityContext::default()).unwrap();
    let issue = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::EmbeddedDependencyConflict)
        .expect("embedded version conflict");
    assert!(issue.blocking);
    assert_eq!(issue.severity, ModIssueSeverity::Error);
    assert!(issue.message.contains("嵌入式依赖"));
}

#[test]
fn modrinth_hints_require_trusted_mapping_and_prefer_official_dependency_data() {
    let temp = TestDirectory::new("modrinth-hints");
    let root = temp.game_root();
    let mods = root.join("mods");
    fabric_jar(
        &mods,
        "provider.jar",
        "provider",
        "1.0.0",
        json!({"depends": {"targetlib": ">=1.0"}}),
    );
    let env = fabric_env();

    let unmapped = analyze_instance_mods(&root, &env, &ModCompatibilityContext::default()).unwrap();
    assert_eq!(unmapped.dependency_hints.len(), 1);
    let hint = &unmapped.dependency_hints[0];
    assert_eq!(hint.target_mod_id, "targetlib");
    assert_eq!(hint.project_id, None);
    assert!(!hint.auto_install_allowed);
    assert_eq!(hint.source, ModrinthHintSource::SearchSuggestion);

    let context = ModCompatibilityContext {
        trusted_project_mappings: vec![ModrinthProjectMapping {
            mod_id: "targetlib".to_string(),
            project_id: "P_TARGET".to_string(),
            version_id: None,
            source: ModrinthMappingSource::UserConfirmed,
        }],
        official_metadata: vec![ModrinthOfficialMetadata {
            provider_mod_id: "provider".to_string(),
            project_id: "P_PROVIDER".to_string(),
            version_id: Some("V_PROVIDER".to_string()),
            dependencies: vec![ModrinthOfficialDependency {
                project_id: "P_TARGET".to_string(),
                version_id: Some("V_TARGET".to_string()),
                dependency_type: launcher_core::modrinth::ModrinthDependencyType::Required,
            }],
        }],
    };
    let mapped = analyze_instance_mods(&root, &env, &context).unwrap();
    let hint = &mapped.dependency_hints[0];
    assert_eq!(hint.project_id.as_deref(), Some("P_TARGET"));
    assert_eq!(hint.version_id.as_deref(), Some("V_TARGET"));
    assert!(hint.auto_install_allowed);
    assert_eq!(hint.source, ModrinthHintSource::OfficialDependency);

    let ambiguous = ModCompatibilityContext {
        trusted_project_mappings: vec![
            ModrinthProjectMapping {
                mod_id: "targetlib".to_string(),
                project_id: "P_A".to_string(),
                version_id: None,
                source: ModrinthMappingSource::UserConfirmed,
            },
            ModrinthProjectMapping {
                mod_id: "targetlib".to_string(),
                project_id: "P_B".to_string(),
                version_id: None,
                source: ModrinthMappingSource::UserConfirmed,
            },
        ],
        official_metadata: Vec::new(),
    };
    let ambiguous_report = analyze_instance_mods(&root, &env, &ambiguous).unwrap();
    let hint = &ambiguous_report.dependency_hints[0];
    assert_eq!(hint.project_id, None);
    assert!(!hint.auto_install_allowed);
    assert_eq!(hint.source, ModrinthHintSource::SearchSuggestion);
}

#[test]
fn preview_detects_reverse_dependency_breakage_without_mutating_files() {
    let temp = TestDirectory::new("preview-reverse");
    let root = temp.game_root();
    let mods = root.join("mods");
    fabric_jar(&mods, "sodium.jar", "sodium", "1.2.0", json!({}));
    fabric_jar(
        &mods,
        "iris.jar",
        "iris",
        "1.8.0",
        json!({"depends": {"sodium": ">=1.1.0 <2.0"}}),
    );
    let pending_downgrade = fabric_jar(&temp.path, "sodium-old.jar", "sodium", "0.9.0", json!({}));
    let env = fabric_env();
    let context = ModCompatibilityContext::default();

    let before = analyze_instance_mods(&root, &env, &context).unwrap();
    assert!(!before.has_blocking_issues());

    let preview = preview_mod_changes(
        &root,
        &env,
        &[ModChangeOperation::Downgrade {
            relative_path: "mods/sodium.jar".to_string(),
            source_path: pending_downgrade.clone(),
            enabled: None,
            modrinth: None,
        }],
        &context,
    )
    .expect("preview downgrade");
    assert!(preview.has_new_blocking_issues);
    assert!(preview.introduced_issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::IncompatibleDependencyVersion
            && issue.mod_id == "iris"
            && issue.related_mod_id.as_deref() == Some("sodium")
            && issue.suggested_action == ModSuggestedAction::UpdateDependency
    }));
    let affected = preview
        .affected_dependents
        .iter()
        .find(|item| item.dependent_mod_id == "iris" && item.changed_mod_id == "sodium")
        .expect("reverse dependency impact");
    assert_eq!(
        affected.before_status,
        DependencyResolutionStatus::Satisfied
    );
    assert_eq!(
        affected.after_status,
        DependencyResolutionStatus::IncompatibleLow
    );
    assert_eq!(affected.previous_version.as_deref(), Some("1.2.0"));
    assert_eq!(affected.resulting_version.as_deref(), Some("0.9.0"));
    assert!(affected.message.contains("不再满足"));

    // The actual installed archive must remain untouched.
    let original_bytes = fs::read(mods.join("sodium.jar")).expect("read sodium");
    let original_metadata = inspect_mod_archive(&mods.join("sodium.jar")).unwrap();
    assert_eq!(
        original_metadata.manifests[0].mods[0].version.as_deref(),
        Some("1.2.0")
    );
    assert!(!original_bytes.is_empty());

    let pending_upgrade = fabric_jar(&temp.path, "sodium-new.jar", "sodium", "2.0.0", json!({}));
    let upgrade_preview = preview_mod_changes(
        &root,
        &env,
        &[ModChangeOperation::Upgrade {
            relative_path: "mods/sodium.jar".to_string(),
            source_path: pending_upgrade,
            enabled: None,
            modrinth: None,
        }],
        &context,
    )
    .expect("preview upgrade");
    assert!(upgrade_preview.introduced_issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::IncompatibleDependencyVersion
            && issue.mod_id == "iris"
            && issue.suggested_action == ModSuggestedAction::DowngradeDependency
    }));
    assert_eq!(
        upgrade_preview.affected_dependents[0].after_status,
        DependencyResolutionStatus::IncompatibleHigh
    );

    let disable_preview = preview_mod_changes(
        &root,
        &env,
        &[ModChangeOperation::Disable {
            relative_path: "mods/sodium.jar".to_string(),
        }],
        &context,
    )
    .expect("preview disable");
    assert!(disable_preview.introduced_issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::DisabledRequiredDependency
            && issue.mod_id == "iris"
    }));
    assert_eq!(
        disable_preview.affected_dependents[0].after_status,
        DependencyResolutionStatus::Disabled
    );

    let delete_preview = preview_mod_changes(
        &root,
        &env,
        &[ModChangeOperation::Delete {
            relative_path: "mods/sodium.jar".to_string(),
        }],
        &context,
    )
    .expect("preview delete");
    assert!(delete_preview.introduced_issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::MissingRequiredDependency && issue.mod_id == "iris"
    }));
    assert_eq!(
        delete_preview.affected_dependents[0].after_status,
        DependencyResolutionStatus::Missing
    );
}

#[test]
fn preview_handles_add_replace_resolution_and_rejects_unsafe_paths() {
    let temp = TestDirectory::new("preview-ops");
    let root = temp.game_root();
    let mods = root.join("mods");
    fabric_jar(
        &mods,
        "consumer.jar",
        "consumer",
        "1.0.0",
        json!({"depends": {"dep": ">=2.0"}}),
    );
    fabric_jar(&mods, "dep.jar", "dep", "1.0.0", json!({}));
    let fixed_dep = fabric_jar(&temp.path, "dep-new.jar", "dep", "2.0.0", json!({}));
    let new_mod = fabric_jar(
        &temp.path,
        "newmod.jar",
        "newmod",
        "1.0.0",
        json!({"depends": {"absent": ">=1.0"}}),
    );
    let env = fabric_env();
    let context = ModCompatibilityContext::default();

    let replace_preview = preview_mod_changes(
        &root,
        &env,
        &[ModChangeOperation::Upgrade {
            relative_path: "mods/dep.jar".to_string(),
            source_path: fixed_dep.clone(),
            enabled: None,
            modrinth: Some(ModrinthModReference {
                project_id: "P_DEP".to_string(),
                version_id: Some("V_DEP2".to_string()),
            }),
        }],
        &context,
    )
    .expect("preview upgrade");
    assert!(replace_preview.resolved_issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::IncompatibleDependencyVersion
            && issue.mod_id == "consumer"
    }));
    assert!(!replace_preview.has_new_blocking_issues);
    assert_eq!(
        replace_preview.after.dependency_hints.len(),
        0,
        "replacement source metadata should not inject a missing dependency"
    );

    let add_preview = preview_mod_changes(
        &root,
        &env,
        &[ModChangeOperation::Add {
            source_path: new_mod.clone(),
            destination: Some("mods/newmod.jar".to_string()),
            enabled: Some(true),
            modrinth: None,
        }],
        &context,
    )
    .expect("preview add");
    assert!(add_preview.introduced_issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::MissingRequiredDependency
            && issue.mod_id == "newmod"
            && issue.related_mod_id.as_deref() == Some("absent")
    }));
    assert!(add_preview.has_new_blocking_issues);

    assert!(
        preview_mod_changes(
            &root,
            &env,
            &[ModChangeOperation::Add {
                source_path: new_mod,
                destination: Some("../escape.jar".to_string()),
                enabled: Some(true),
                modrinth: None,
            }],
            &context,
        )
        .is_err()
    );
}

#[test]
fn embedded_nested_mod_and_provided_alias_satisfy_dependencies() {
    let temp = TestDirectory::new("embedded-alias");
    let root = temp.game_root();
    let mods = root.join("mods");
    let nested_path = temp.path.join("nested.jar");
    fabric_jar(&temp.path, "nested.jar", "nestedmod", "1.4.0", json!({}));
    let nested_bytes = fs::read(nested_path).expect("read nested");
    let host_metadata = json!({
        "schemaVersion": 1,
        "id": "bundler",
        "version": "1.0.0",
        "name": "Bundler",
        "environment": "*",
        "jars": [{"file": "META-INF/jars/nested.jar"}]
    });
    write_jar(
        &mods.join("bundler.jar"),
        &[
            (
                "fabric.mod.json",
                &serde_json::to_vec(&host_metadata).unwrap(),
            ),
            ("META-INF/jars/nested.jar", &nested_bytes),
        ],
    );
    fabric_jar(
        &mods,
        "alias.jar",
        "alias_provider",
        "2.1.0",
        json!({"provides": ["virtual_api"]}),
    );
    fabric_jar(
        &mods,
        "consumer.jar",
        "consumer",
        "1.0.0",
        json!({"depends": {"nestedmod": ">=1.0", "virtual_api": ">=2.0"}}),
    );

    let report =
        analyze_instance_mods(&root, &fabric_env(), &ModCompatibilityContext::default()).unwrap();
    assert!(
        !report.issues.iter().any(|issue| issue.mod_id == "consumer"),
        "unexpected consumer issues: {:#?}",
        report.issues
    );
}

#[test]
fn embedded_mods_inherit_host_side_and_library_jars_are_not_errors() {
    let temp = TestDirectory::new("embedded-host-context");
    let root = temp.game_root();
    let mods = root.join("mods");
    fabric_jar(
        &temp.path,
        "nested-mod.jar",
        "nestedmod",
        "1.4.0",
        json!({"environment": "*"}),
    );
    let nested_mod_bytes = fs::read(temp.path.join("nested-mod.jar")).unwrap();
    let library_path = temp.path.join("library.jar");
    write_jar(&library_path, &[("library/data.txt", b"plain library")]);
    let library_bytes = fs::read(&library_path).unwrap();
    let host_metadata = json!({
        "schemaVersion": 1,
        "id": "server_host",
        "version": "1.0.0",
        "name": "Server Host",
        "environment": "server",
        "jars": [
            {"file": "META-INF/jars/nested-mod.jar"},
            {"file": "META-INF/jars/library.jar"}
        ]
    });
    write_jar(
        &mods.join("server_host.jar"),
        &[
            (
                "fabric.mod.json",
                &serde_json::to_vec(&host_metadata).unwrap(),
            ),
            ("META-INF/jars/nested-mod.jar", &nested_mod_bytes),
            ("META-INF/jars/library.jar", &library_bytes),
        ],
    );
    fabric_jar(
        &mods,
        "consumer.jar",
        "consumer",
        "1.0.0",
        json!({"environment": "client", "depends": {"nestedmod": ">=1.0"}}),
    );

    let metadata = inspect_mod_archive(&mods.join("server_host.jar")).unwrap();
    assert!(
        metadata.diagnostics.is_empty(),
        "plain library jars must not produce invalid embedded metadata: {:#?}",
        metadata.diagnostics
    );
    assert_eq!(metadata.embedded_jars.len(), 2);
    assert!(metadata.embedded_jars[1].mods.is_empty());
    assert!(metadata.embedded_jars[1].error.is_none());

    let report =
        analyze_instance_mods(&root, &fabric_env(), &ModCompatibilityContext::default()).unwrap();
    assert!(report.issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::ServerOnlyModOnClient
            && issue.mod_id == "server_host"
    }));
    assert!(report.issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::MissingRequiredDependency
            && issue.mod_id == "consumer"
            && issue.related_mod_id.as_deref() == Some("nestedmod")
    }));
}

#[test]
fn unknown_forge_language_loader_and_unstable_maven_minecraft_are_not_blocking() {
    let temp = TestDirectory::new("conservative-rules");
    let root = temp.game_root();
    let mods = root.join("mods");
    forge_jar(
        &mods.join("custom_loader.jar"),
        r#"
modLoader="kotlinfml"
loaderVersion="[99,)"
license="MIT"
[[mods]]
modId="custom_loader"
version="1.0.0"
"#,
    );
    forge_jar(
        &mods.join("snapshot_consumer.jar"),
        r#"
modLoader="javafml"
loaderVersion="[1,)"
license="MIT"
[[mods]]
modId="snapshot_consumer"
version="1.0.0"
[[dependencies.snapshot_consumer]]
modId="minecraft"
mandatory=true
versionRange="[1.20,1.21)"
side="BOTH"
"#,
    );
    let env = ModRuntimeEnvironment::new(
        "forge-snapshot",
        Some("24w14a".to_string()),
        Some(LoaderRef {
            kind: LoaderKind::Forge,
            version: "48.0.0".to_string(),
        }),
    )
    .with_java_major(Some(21));
    let report = analyze_instance_mods(&root, &env, &ModCompatibilityContext::default()).unwrap();
    let custom = report
        .issues
        .iter()
        .find(|issue| issue.mod_id == "custom_loader")
        .expect("custom language loader issue");
    assert_eq!(
        custom.code,
        ModCompatibilityIssueCode::UnknownVersionRequirement
    );
    assert!(!custom.blocking);
    let snapshot = report
        .issues
        .iter()
        .find(|issue| issue.mod_id == "snapshot_consumer")
        .expect("snapshot maven issue");
    assert_eq!(
        snapshot.code,
        ModCompatibilityIssueCode::UnknownVersionRequirement
    );
    assert!(!snapshot.blocking);
    assert!(!report.has_blocking_issues());
}

#[test]
fn quilt_prefers_its_own_metadata_when_a_jar_also_contains_fabric_metadata() {
    let temp = TestDirectory::new("quilt-dual-metadata");
    let root = temp.game_root();
    let mods = root.join("mods");
    let fabric = json!({
        "schemaVersion": 1,
        "id": "dualmod",
        "version": "1.0.0",
        "name": "Dual Mod Fabric View",
        "environment": "*",
        "depends": {"missing_from_fabric_view": ">=1.0"}
    });
    let quilt = json!({
        "schema_version": 1,
        "quilt_loader": {
            "id": "dualmod",
            "version": "1.0.0",
            "metadata": {"name": "Dual Mod Quilt View"}
        }
    });
    write_jar(
        &mods.join("dualmod.jar"),
        &[
            (
                "fabric.mod.json",
                &serde_json::to_vec(&fabric).expect("serialize fabric"),
            ),
            (
                "quilt.mod.json",
                &serde_json::to_vec(&quilt).expect("serialize quilt"),
            ),
        ],
    );
    let env = ModRuntimeEnvironment::new(
        "quilt-test",
        Some("1.21.1".to_string()),
        Some(LoaderRef {
            kind: LoaderKind::Quilt,
            version: "0.26.4".to_string(),
        }),
    )
    .with_java_major(Some(21));
    let report = analyze_instance_mods(&root, &env, &ModCompatibilityContext::default()).unwrap();
    assert!(
        report.issues.is_empty(),
        "Quilt metadata should be preferred without duplicate or Fabric dependency noise: {:#?}",
        report.issues
    );
}

#[test]
fn preview_is_deterministic_and_deserializes_camel_case_operations() {
    let operation: ModChangeOperation = serde_json::from_value(json!({
        "kind": "downgrade",
        "relativePath": "mods/sodium.jar",
        "sourcePath": "C:/pending/sodium.jar",
        "enabled": null,
        "modrinth": {"projectId": "AANobbMI", "versionId": "v1"}
    }))
    .expect("deserialize operation");
    assert!(matches!(operation, ModChangeOperation::Downgrade { .. }));

    let temp = TestDirectory::new("report-schema");
    let root = temp.game_root();
    let report = analyze_instance_mods(&root, &fabric_env(), &ModCompatibilityContext::default())
        .expect("analyze empty instance");
    let value = serde_json::to_value(&report).expect("serialize report");
    for key in [
        "instanceId",
        "minecraftVersion",
        "loader",
        "totalMods",
        "enabledMods",
        "disabledMods",
        "errorCount",
        "warningCount",
        "issues",
        "dependencyHints",
    ] {
        assert!(value.get(key).is_some(), "report must contain {key}");
    }
}

#[test]
fn shared_embedded_dependencies_from_multiple_hosts_are_not_duplicate_mods() {
    let temp = TestDirectory::new("shared-embedded");
    let root = temp.game_root();
    let mods = root.join("mods");
    let same_lib_path = fabric_jar(
        &temp.path,
        "nested-shared.jar",
        "shared_lib",
        "1.5.0",
        json!({}),
    );
    let resolvable_15_path = fabric_jar(
        &temp.path,
        "nested-resolvable-15.jar",
        "resolvable_lib",
        "1.5.0",
        json!({}),
    );
    let resolvable_25_path = fabric_jar(
        &temp.path,
        "nested-resolvable-25.jar",
        "resolvable_lib",
        "2.5.0",
        json!({}),
    );
    let same_lib = fs::read(same_lib_path).expect("read shared nested jar");
    let resolvable_15 = fs::read(resolvable_15_path).expect("read resolvable nested jar 1.5");
    let resolvable_25 = fs::read(resolvable_25_path).expect("read resolvable nested jar 2.5");

    let host_a = json!({
        "schemaVersion": 1,
        "id": "host_a",
        "version": "1.0.0",
        "name": "Host A",
        "environment": "*",
        "jars": [
            {"file": "META-INF/jars/shared.jar"},
            {"file": "META-INF/jars/resolvable.jar"}
        ],
        "depends": {
            "shared_lib": ">=1.0 <2.0",
            "resolvable_lib": ">=1.0 <3.0"
        }
    });
    let host_b = json!({
        "schemaVersion": 1,
        "id": "host_b",
        "version": "1.0.0",
        "name": "Host B",
        "environment": "*",
        "jars": [
            {"file": "META-INF/jars/shared.jar"},
            {"file": "META-INF/jars/resolvable.jar"}
        ],
        "depends": {
            "shared_lib": ">=1.0 <2.0",
            "resolvable_lib": ">=2.0 <3.0"
        }
    });
    let host_a_meta = serde_json::to_vec(&host_a).expect("serialize Host A");
    let host_b_meta = serde_json::to_vec(&host_b).expect("serialize Host B");
    write_jar(
        &mods.join("host_a.jar"),
        &[
            ("fabric.mod.json", &host_a_meta),
            ("META-INF/jars/shared.jar", &same_lib),
            ("META-INF/jars/resolvable.jar", &resolvable_15),
        ],
    );
    write_jar(
        &mods.join("host_b.jar"),
        &[
            ("fabric.mod.json", &host_b_meta),
            ("META-INF/jars/shared.jar", &same_lib),
            ("META-INF/jars/resolvable.jar", &resolvable_25),
        ],
    );

    let report = analyze_instance_mods(&root, &fabric_env(), &ModCompatibilityContext::default())
        .expect("analyze shared embedded dependencies");
    assert!(
        report.issues.is_empty(),
        "compatible embedded copies must not produce issues: {:#?}",
        report.issues
    );
}

#[test]
fn incompatible_embedded_constraint_sets_produce_one_structured_conflict() {
    let temp = TestDirectory::new("embedded-intersection-conflict");
    let root = temp.game_root();
    let mods = root.join("mods");
    let lib_15_path = fabric_jar(
        &temp.path,
        "nested-conflict-15.jar",
        "conflict_lib",
        "1.5.0",
        json!({}),
    );
    let lib_25_path = fabric_jar(
        &temp.path,
        "nested-conflict-25.jar",
        "conflict_lib",
        "2.5.0",
        json!({}),
    );
    let lib_15 = fs::read(lib_15_path).expect("read 1.5 nested jar");
    let lib_25 = fs::read(lib_25_path).expect("read 2.5 nested jar");
    let host_a = json!({
        "schemaVersion": 1,
        "id": "host_a",
        "version": "1.0.0",
        "environment": "*",
        "jars": [{"file": "META-INF/jars/conflict.jar"}],
        "depends": {"conflict_lib": "1.x"}
    });
    let host_b = json!({
        "schemaVersion": 1,
        "id": "host_b",
        "version": "1.0.0",
        "environment": "*",
        "jars": [{"file": "META-INF/jars/conflict.jar"}],
        "depends": {"conflict_lib": "2.x"}
    });
    let host_a_meta = serde_json::to_vec(&host_a).expect("serialize Host A");
    let host_b_meta = serde_json::to_vec(&host_b).expect("serialize Host B");
    write_jar(
        &mods.join("host_a.jar"),
        &[
            ("fabric.mod.json", &host_a_meta),
            ("META-INF/jars/conflict.jar", &lib_15),
        ],
    );
    write_jar(
        &mods.join("host_b.jar"),
        &[
            ("fabric.mod.json", &host_b_meta),
            ("META-INF/jars/conflict.jar", &lib_25),
        ],
    );

    let report = analyze_instance_mods(&root, &fabric_env(), &ModCompatibilityContext::default())
        .expect("analyze incompatible embedded constraints");
    assert_eq!(report.error_count, 1, "issues: {:#?}", report.issues);
    assert_eq!(
        report
            .issues
            .iter()
            .filter(|issue| issue.code == ModCompatibilityIssueCode::EmbeddedDependencyConflict)
            .count(),
        1
    );
    let conflict = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::EmbeddedDependencyConflict)
        .expect("global embedded conflict");
    assert!(conflict.blocking);
    assert_eq!(conflict.severity, ModIssueSeverity::Error);
    assert!(conflict.message.contains("host_a") && conflict.message.contains("host_b"));
    assert!(conflict.message.contains("1.x") && conflict.message.contains("2.x"));
    assert!(conflict.message.contains("1.5.0") && conflict.message.contains("2.5.0"));
    assert!(
        conflict
            .affected_files
            .iter()
            .any(|path| path.ends_with("host_a.jar"))
    );
    assert!(
        conflict
            .affected_files
            .iter()
            .any(|path| path.ends_with("host_b.jar"))
    );
    assert!(
        !report
            .issues
            .iter()
            .any(|issue| issue.code == ModCompatibilityIssueCode::DuplicateMod)
    );
    assert!(
        !report.issues.iter().any(|issue| {
            issue.code == ModCompatibilityIssueCode::IncompatibleDependencyVersion
        })
    );
}

#[test]
fn disabled_host_embedded_content_does_not_affect_resolution() {
    let temp = TestDirectory::new("disabled-embedded-host");
    let root = temp.game_root();
    let mods = root.join("mods");
    let lib_15_path = fabric_jar(
        &temp.path,
        "nested-disabled-15.jar",
        "disabled_shared_lib",
        "1.5.0",
        json!({}),
    );
    let lib_25_path = fabric_jar(
        &temp.path,
        "nested-disabled-25.jar",
        "disabled_shared_lib",
        "2.5.0",
        json!({}),
    );
    let lib_15 = fs::read(lib_15_path).expect("read 1.5 nested jar");
    let lib_25 = fs::read(lib_25_path).expect("read 2.5 nested jar");
    let disabled_only_path = fabric_jar(
        &temp.path,
        "nested-disabled-only.jar",
        "disabled_only_lib",
        "1.0.0",
        json!({}),
    );
    let disabled_only = fs::read(disabled_only_path).expect("read disabled-only nested jar");
    let enabled_host = json!({
        "schemaVersion": 1,
        "id": "enabled_host",
        "version": "1.0.0",
        "environment": "*",
        "jars": [{"file": "META-INF/jars/shared.jar"}],
        "depends": {"disabled_shared_lib": "1.x"}
    });
    let disabled_host = json!({
        "schemaVersion": 1,
        "id": "disabled_host",
        "version": "1.0.0",
        "environment": "*",
        "jars": [
            {"file": "META-INF/jars/shared.jar"},
            {"file": "META-INF/jars/disabled-only.jar"}
        ],
        "depends": {"disabled_shared_lib": "2.x"}
    });
    let enabled_meta = serde_json::to_vec(&enabled_host).expect("serialize enabled host");
    let disabled_meta = serde_json::to_vec(&disabled_host).expect("serialize disabled host");
    write_jar(
        &mods.join("enabled_host.jar"),
        &[
            ("fabric.mod.json", &enabled_meta),
            ("META-INF/jars/shared.jar", &lib_15),
        ],
    );
    write_jar(
        &mods.join("disabled_host.jar.disabled"),
        &[
            ("fabric.mod.json", &disabled_meta),
            ("META-INF/jars/shared.jar", &lib_25),
            ("META-INF/jars/disabled-only.jar", &disabled_only),
        ],
    );
    fabric_jar(
        &mods,
        "disabled_consumer.jar",
        "disabled_consumer",
        "1.0.0",
        json!({"depends": {"disabled_only_lib": "*"}}),
    );

    let report = analyze_instance_mods(&root, &fabric_env(), &ModCompatibilityContext::default())
        .expect("analyze disabled embedded host");
    assert!(
        !report
            .issues
            .iter()
            .any(|issue| issue.code == ModCompatibilityIssueCode::DuplicateMod)
    );
    assert!(
        !report
            .issues
            .iter()
            .any(|issue| issue.code == ModCompatibilityIssueCode::EmbeddedDependencyConflict)
    );
    assert!(!report.issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::DisabledRequiredDependency
            && issue.related_mod_id.as_deref() == Some("disabled_only_lib")
    }));
    assert!(report.issues.iter().any(|issue| {
        issue.code == ModCompatibilityIssueCode::MissingRequiredDependency
            && issue.mod_id == "disabled_consumer"
            && issue.related_mod_id.as_deref() == Some("disabled_only_lib")
            && issue.blocking
    }));
}

#[test]
fn jarjar_validates_each_entry_independently_and_falls_back_to_nested_version() {
    let temp = TestDirectory::new("jarjar-entry-local-range");
    let root = temp.game_root();
    let mods = root.join("mods");
    let nested_15_path = temp.path.join("neo-lib-15.jar");
    let nested_25_path = temp.path.join("neo-lib-25.jar");
    neoforge_jar(
        &nested_15_path,
        r#"
modLoader="javafml"
license="MIT"
[[mods]]
modId="jarjar_lib"
version="1.5.0"
"#,
    );
    neoforge_jar(
        &nested_25_path,
        r#"
modLoader="javafml"
license="MIT"
[[mods]]
modId="jarjar_lib"
version="2.5.0"
"#,
    );
    let nested_15 = fs::read(&nested_15_path).expect("read 1.5 nested jar");
    let nested_25 = fs::read(&nested_25_path).expect("read 2.5 nested jar");
    let metadata = json!({
        "jars": [
            {
                "identifier": {"group": "example.org", "artifact": "jarjar_lib"},
                "version": {"range": "[1.0,2.0)", "artifactVersion": "1.5.0"},
                "path": "META-INF/jarjar/lib-15.jar"
            },
            {
                "identifier": {"group": "example.org", "artifact": "jarjar_lib"},
                "version": {"range": "[2.0,3.0)", "artifactVersion": "2.5.0"},
                "path": "META-INF/jarjar/lib-25.jar"
            }
        ]
    });
    write_jarjar_host(
        &mods.join("multi_candidate_host.jar"),
        "multi_candidate_host",
        &metadata,
        &[
            ("META-INF/jarjar/lib-15.jar", &nested_15),
            ("META-INF/jarjar/lib-25.jar", &nested_25),
        ],
    );
    let inspected = inspect_mod_archive(&mods.join("multi_candidate_host.jar"))
        .expect("inspect same-host JarJar candidates");
    assert!(
        inspected.diagnostics.is_empty(),
        "sibling JarJar candidates must be checked against their own ranges: {:#?}",
        inspected.diagnostics
    );
    assert_eq!(inspected.embedded_jars.len(), 2);
    assert_eq!(
        inspected.embedded_jars[0].maven_group.as_deref(),
        Some("example.org")
    );
    assert_eq!(
        inspected.embedded_jars[0].maven_artifact.as_deref(),
        Some("jarjar_lib")
    );
    assert_eq!(
        inspected.embedded_jars[0].version_range.as_deref(),
        Some("[1.0,2.0)")
    );
    assert_eq!(
        inspected.embedded_jars[0].included_version.as_deref(),
        Some("1.5.0")
    );
    let report = analyze_instance_mods(&root, &neoforge_env(), &ModCompatibilityContext::default())
        .expect("analyze same-host JarJar candidates");
    assert!(
        report.issues.is_empty(),
        "same-host compatible candidates must not conflict: {:#?}",
        report.issues
    );

    let fallback_root = temp.path.join("fallback-instance");
    fs::create_dir_all(fallback_root.join("mods")).expect("create fallback mods dir");
    let fallback_metadata = json!({
        "jars": [{
            "identifier": {"group": "example.org", "artifact": "fallback_lib"},
            "version": {"range": "[3.0,4.0)"},
            "path": "META-INF/jarjar/fallback.jar"
        }]
    });
    let fallback_nested_path = temp.path.join("fallback-lib.jar");
    neoforge_jar(
        &fallback_nested_path,
        r#"
modLoader="javafml"
license="MIT"
[[mods]]
modId="fallback_lib"
version="3.1.0"
"#,
    );
    let fallback_nested = fs::read(fallback_nested_path).expect("read fallback nested jar");
    write_jarjar_host(
        &fallback_root.join("mods/fallback_host.jar"),
        "fallback_host",
        &fallback_metadata,
        &[("META-INF/jarjar/fallback.jar", &fallback_nested)],
    );
    let fallback_inspected = inspect_mod_archive(&fallback_root.join("mods/fallback_host.jar"))
        .expect("inspect fallback JarJar");
    assert!(fallback_inspected.diagnostics.is_empty());
    assert_eq!(fallback_inspected.embedded_jars[0].included_version, None);
    assert_eq!(
        fallback_inspected.embedded_jars[0].mods[0]
            .version
            .as_deref(),
        Some("3.1.0")
    );
    let fallback_report = analyze_instance_mods(
        &fallback_root,
        &neoforge_env(),
        &ModCompatibilityContext::default(),
    )
    .expect("analyze fallback JarJar");
    assert!(fallback_report.issues.is_empty());
}

#[test]
fn jarjar_cross_host_range_intersection_conflicts_once() {
    let temp = TestDirectory::new("jarjar-cross-host");
    let root = temp.game_root();
    let mods = root.join("mods");
    let nested_15_path = temp.path.join("jarjar-cross-15.jar");
    let nested_25_path = temp.path.join("jarjar-cross-25.jar");
    neoforge_jar(
        &nested_15_path,
        r#"
modLoader="javafml"
license="MIT"
[[mods]]
modId="cross_lib"
version="1.5.0"
"#,
    );
    neoforge_jar(
        &nested_25_path,
        r#"
modLoader="javafml"
license="MIT"
[[mods]]
modId="cross_lib"
version="2.5.0"
"#,
    );
    let nested_15 = fs::read(nested_15_path).expect("read 1.5 nested jar");
    let nested_25 = fs::read(nested_25_path).expect("read 2.5 nested jar");
    let host_a = json!({
        "jars": [{
            "identifier": {"group": "example.org", "artifact": "cross_lib"},
            "version": {"range": "[1.0,2.0)", "artifactVersion": "1.5.0"},
            "path": "META-INF/jarjar/cross.jar"
        }]
    });
    let host_b = json!({
        "jars": [{
            "identifier": {"group": "example.org", "artifact": "cross_lib"},
            "version": {"range": "[2.0,3.0)", "artifactVersion": "2.5.0"},
            "path": "META-INF/jarjar/cross.jar"
        }]
    });
    write_jarjar_host(
        &mods.join("host_a.jar"),
        "host_a",
        &host_a,
        &[("META-INF/jarjar/cross.jar", &nested_15)],
    );
    write_jarjar_host(
        &mods.join("host_b.jar"),
        "host_b",
        &host_b,
        &[("META-INF/jarjar/cross.jar", &nested_25)],
    );
    for host in [&mods.join("host_a.jar"), &mods.join("host_b.jar")] {
        let inspected = inspect_mod_archive(host).expect("inspect individual JarJar host");
        assert!(
            inspected.diagnostics.is_empty(),
            "each JarJar entry satisfies its own range: {:#?}",
            inspected.diagnostics
        );
    }

    let report = analyze_instance_mods(&root, &neoforge_env(), &ModCompatibilityContext::default())
        .expect("analyze cross-host JarJar ranges");
    let conflicts = report
        .issues
        .iter()
        .filter(|issue| issue.code == ModCompatibilityIssueCode::EmbeddedDependencyConflict)
        .collect::<Vec<_>>();
    assert_eq!(conflicts.len(), 1, "issues: {:#?}", report.issues);
    let conflict = conflicts[0];
    assert!(conflict.blocking);
    assert_eq!(conflict.severity, ModIssueSeverity::Error);
    assert!(conflict.message.contains("host_a") && conflict.message.contains("host_b"));
    assert!(conflict.message.contains("example.org:cross_lib"));
    assert!(conflict.message.contains("[1.0,2.0)"));
    assert!(conflict.message.contains("[2.0,3.0)"));
    assert!(conflict.message.contains("1.5.0") && conflict.message.contains("2.5.0"));
    assert!(
        !report
            .issues
            .iter()
            .any(|issue| issue.code == ModCompatibilityIssueCode::DuplicateMod)
    );
}

#[test]
fn provided_alias_constraints_are_intersected_before_selecting_a_provider() {
    let temp = TestDirectory::new("provides-intersection");
    let root = temp.game_root();
    let mods = root.join("mods");
    fabric_jar(
        &mods,
        "provider_old.jar",
        "provider_old",
        "1.5.0",
        json!({"provides": ["virtual_api"]}),
    );
    fabric_jar(
        &mods,
        "provider_new.jar",
        "provider_new",
        "2.5.0",
        json!({"provides": ["virtual_api"]}),
    );
    fabric_jar(
        &mods,
        "consumer_a.jar",
        "consumer_a",
        "1.0.0",
        json!({"depends": {"virtual_api": ">=1.0 <3.0"}}),
    );
    fabric_jar(
        &mods,
        "consumer_b.jar",
        "consumer_b",
        "1.0.0",
        json!({"depends": {"virtual_api": ">=2.0 <3.0"}}),
    );
    let report = analyze_instance_mods(&root, &fabric_env(), &ModCompatibilityContext::default())
        .expect("analyze provided alias intersection");
    assert!(
        report.issues.is_empty(),
        "the 2.5.0 provider satisfies every provided alias constraint: {:#?}",
        report.issues
    );

    let conflict_root = temp.path.join("provides-conflict-instance");
    fs::create_dir_all(conflict_root.join("mods")).expect("create alias conflict mods dir");
    let conflict_mods = conflict_root.join("mods");
    fabric_jar(
        &conflict_mods,
        "alias_old.jar",
        "alias_old",
        "1.5.0",
        json!({"provides": ["shared_alias"]}),
    );
    fabric_jar(
        &conflict_mods,
        "alias_new.jar",
        "alias_new",
        "2.5.0",
        json!({"provides": ["shared_alias"]}),
    );
    fabric_jar(
        &conflict_mods,
        "alias_consumer_old.jar",
        "alias_consumer_old",
        "1.0.0",
        json!({"depends": {"shared_alias": "1.x"}}),
    );
    fabric_jar(
        &conflict_mods,
        "alias_consumer_new.jar",
        "alias_consumer_new",
        "1.0.0",
        json!({"depends": {"shared_alias": "2.x"}}),
    );
    let conflict_report = analyze_instance_mods(
        &conflict_root,
        &fabric_env(),
        &ModCompatibilityContext::default(),
    )
    .expect("analyze conflicting provided aliases");
    assert_eq!(
        conflict_report
            .issues
            .iter()
            .filter(|issue| issue.code == ModCompatibilityIssueCode::EmbeddedDependencyConflict)
            .count(),
        1,
        "issues: {:#?}",
        conflict_report.issues
    );
    assert!(
        !conflict_report
            .issues
            .iter()
            .any(|issue| issue.code == ModCompatibilityIssueCode::DuplicateMod)
    );
}

#[test]
fn enabling_a_disabled_jar_warns_about_an_occupied_filename_even_for_other_ids() {
    let temp = TestDirectory::new("toggle-name-conflict");
    let root = temp.game_root();
    let mods = root.join("mods");
    fabric_jar(&mods, "twin.jar", "one_mod", "1.0.0", json!({}));
    fabric_jar(&mods, "twin.jar.disabled", "other_mod", "2.0.0", json!({}));
    let report =
        analyze_instance_mods(&root, &fabric_env(), &ModCompatibilityContext::default()).unwrap();
    assert!(
        report
            .issues
            .iter()
            .any(|i| i.code == ModCompatibilityIssueCode::ModConflict
                && !i.blocking
                && i.affected_files.len() == 2)
    );
}

#[test]
fn top_level_duplicate_mod_ids_still_block() {
    let temp = TestDirectory::new("top-level-duplicate");
    let root = temp.game_root();
    let mods = root.join("mods");
    fabric_jar(&mods, "duplicate_one.jar", "same_mod", "1.0.0", json!({}));
    fabric_jar(&mods, "duplicate_two.jar", "same_mod", "2.0.0", json!({}));
    let report = analyze_instance_mods(&root, &fabric_env(), &ModCompatibilityContext::default())
        .expect("analyze duplicate top-level jars");
    let duplicate = report
        .issues
        .iter()
        .find(|issue| issue.code == ModCompatibilityIssueCode::DuplicateMod)
        .expect("top-level duplicate");
    assert!(duplicate.blocking);
    assert_eq!(duplicate.severity, ModIssueSeverity::Error);
    assert_eq!(duplicate.affected_files.len(), 2);
}

#[test]
fn explicit_conflicts_and_cycles_follow_the_selected_provider() {
    let temp = TestDirectory::new("selected-provider-conflict");
    let root = temp.game_root();
    let mods = root.join("mods");
    fabric_jar(
        &mods,
        "old_provider.jar",
        "old_provider",
        "1.5.0",
        json!({
            "provides": ["selected_api"],
            "depends": {"breaking_consumer": ">=1.0"}
        }),
    );
    fabric_jar(
        &mods,
        "new_provider.jar",
        "new_provider",
        "2.5.0",
        json!({"provides": ["selected_api"]}),
    );
    fabric_jar(
        &mods,
        "breaking_consumer.jar",
        "breaking_consumer",
        "1.0.0",
        json!({
            "depends": {"selected_api": ">=2.0 <3.0"},
            "breaks": {"selected_api": "<2.0"}
        }),
    );
    let report = analyze_instance_mods(&root, &fabric_env(), &ModCompatibilityContext::default())
        .expect("analyze explicit conflict selection");
    assert!(
        !report
            .issues
            .iter()
            .any(|issue| issue.code == ModCompatibilityIssueCode::ExplicitIncompatible),
        "the selected 2.5.0 provider does not match the break range: {:#?}",
        report.issues
    );
    assert!(
        !report
            .issues
            .iter()
            .any(|issue| issue.code == ModCompatibilityIssueCode::DependencyCycle),
        "unselected provider edges must not create a dependency cycle: {:#?}",
        report.issues
    );
}
