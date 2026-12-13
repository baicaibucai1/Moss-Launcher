use mossbridge_protocol::{
    AccountMode, LoaderKind, LoaderRef, MANIFEST_SCHEMA_VERSION, ManifestSide,
    PACK_CATALOG_SCHEMA_VERSION, PACK_METADATA_SCHEMA_VERSION, PackCatalog, PackCatalogEntry,
    PackServerMetadata, ServerFile, ServerManifest, SkinModel, compute_revision,
    device_proof_from_token, normalize_device_proof, normalize_recovery_code, validate_device_name,
    validate_device_token, validate_external_download_url, validate_file_entries,
    validate_pack_catalog, validate_player_name, validate_relative_path, validate_skin_hash,
    validate_skin_model,
};

fn file(path: &str) -> ServerFile {
    ServerFile {
        path: path.to_string(),
        sha256: "a".repeat(64),
        size: 1,
        url: format!("files/{path}"),
        side: ManifestSide::Client,
    }
}

#[test]
fn rejects_windows_incompatible_paths() {
    for path in [
        "../outside.jar",
        "/absolute.jar",
        "mods\\example.jar",
        "mods/example.jar/",
        "mods/bad?.jar",
        "mods/COM1.txt",
    ] {
        assert!(
            validate_relative_path(path, "test path", false).is_err(),
            "{path} should be rejected"
        );
    }
    assert!(validate_relative_path("mods/example.jar", "test path", false).is_ok());
}

#[test]
fn rejects_file_directory_conflicts_even_when_other_names_sort_between() {
    let files = vec![
        file("mods"),
        file("mods-extra.jar"),
        file("mods/example.jar"),
    ];
    assert!(validate_file_entries(&files).is_err());
}

#[test]
fn rejects_credentials_and_unsafe_external_urls() {
    for url in [
        "https://user@example.com/example.jar",
        "https://example.com:99999/example.jar",
        "file:///tmp/example.jar",
        "https://example.com/example file.jar",
    ] {
        assert!(
            validate_external_download_url(url, "mods/example.jar").is_err(),
            "{url} should be rejected"
        );
    }
    assert!(
        validate_external_download_url(
            "https://cdn.example.com/example.jar?version=1",
            "mods/example.jar"
        )
        .is_ok()
    );
}

#[test]
fn revision_is_stable_for_the_same_manifest_input() {
    let loader = LoaderRef {
        kind: LoaderKind::NeoForge,
        version: "21.1.268".to_string(),
    };
    let files = vec![file("config/settings.toml"), file("mods/example.jar")];
    let first = compute_revision(
        "Test Server",
        "1.0.0",
        "1.21.1",
        Some(&loader),
        "play.example.com:25565",
        Some(true),
        &files,
    )
    .unwrap();
    let second = compute_revision(
        "Test Server",
        "1.0.0",
        "1.21.1",
        Some(&loader),
        "play.example.com:25565",
        Some(true),
        &files,
    )
    .unwrap();

    assert_eq!(first, second);
    assert_eq!(first.len(), 64);
}

#[test]
fn manifest_round_trips_with_camel_case_fields_and_optional_defaults() {
    let manifest = ServerManifest {
        schema_version: MANIFEST_SCHEMA_VERSION,
        name: "Test Server".to_string(),
        pack_version: "1.0.0".to_string(),
        revision: "b".repeat(64),
        minecraft: Some("1.21.1".to_string()),
        loader: Some(LoaderRef {
            kind: LoaderKind::NeoForge,
            version: "21.1.268".to_string(),
        }),
        server: Some("play.example.com:25565".to_string()),
        auto_join: None,
        generated_at: None,
        file_count: Some(1),
        total_bytes: Some(1),
        files: vec![file("mods/example.jar")],
    };

    let encoded = serde_json::to_value(&manifest).unwrap();
    assert_eq!(encoded["schemaVersion"], MANIFEST_SCHEMA_VERSION);
    assert_eq!(encoded["packVersion"], "1.0.0");
    assert_eq!(encoded["files"][0]["path"], "mods/example.jar");
    assert_eq!(encoded["files"][0]["side"], "client");
    assert!(encoded.get("autoJoin").is_some());

    let decoded: ServerManifest = serde_json::from_value(encoded).unwrap();
    assert_eq!(decoded.name, manifest.name);
    assert_eq!(decoded.pack_version, manifest.pack_version);
    assert_eq!(decoded.files.len(), 1);
    assert_eq!(decoded.files[0].path, "mods/example.jar");
    assert_eq!(decoded.files[0].side, ManifestSide::Client);
    assert_eq!(decoded.loader, manifest.loader);
}

#[test]
fn loader_kind_accepts_legacy_alias_and_serializes_canonical_name() {
    let loader: LoaderRef =
        serde_json::from_str(r#"{"kind":"neoforge","version":"21.1.268"}"#).unwrap();
    assert_eq!(loader.kind, LoaderKind::NeoForge);
    assert_eq!(serde_json::to_value(&loader).unwrap()["kind"], "neoForge");
}

#[test]
fn pack_metadata_defaults_auto_join_and_ignores_unknown_fields() {
    let metadata: PackServerMetadata = serde_json::from_str(&format!(
        r#"{{"schemaVersion":{PACK_METADATA_SCHEMA_VERSION},"server":"play.example.com:25565","unknown":"ignored"}}"#
    ))
    .unwrap();
    assert!(metadata.auto_join);

    let catalog = catalog(vec![catalog_entry("0123456789abcdef", "Rhyme.mrpack")]);
    let encoded = serde_json::to_vec(&catalog).unwrap();
    let decoded: PackCatalog = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(decoded.schema_version, PACK_CATALOG_SCHEMA_VERSION);
    assert_eq!(decoded.packs[0].file_name, "Rhyme.mrpack");
    assert_eq!(
        serde_json::to_value(&decoded).unwrap()["packs"][0]["downloadUrl"],
        "/v1/packs/0123456789abcdef/download"
    );
}

fn catalog_entry(id: &str, file_name: &str) -> PackCatalogEntry {
    PackCatalogEntry {
        id: id.to_string(),
        name: "Rhyme MC".to_string(),
        file_name: file_name.to_string(),
        size: 16_952,
        sha256: "c".repeat(64),
        download_url: format!("/v1/packs/{id}/download"),
    }
}

fn catalog(entries: Vec<PackCatalogEntry>) -> PackCatalog {
    PackCatalog {
        schema_version: PACK_CATALOG_SCHEMA_VERSION,
        server: Some("play.example.com:25565".to_string()),
        packs: entries,
    }
}

#[test]
fn accepts_a_valid_same_origin_pack_catalog() {
    let catalog = catalog(vec![
        catalog_entry("0123456789abcdef", "Rhyme.mrpack"),
        catalog_entry("fedcba9876543210", "Second.mrpack"),
    ]);
    validate_pack_catalog(&catalog, "https://updates.example.com/v1/packs").unwrap();
}

#[test]
fn rejects_cross_origin_pack_downloads() {
    let mut catalog = catalog(vec![catalog_entry("0123456789abcdef", "Rhyme.mrpack")]);
    catalog.packs[0].download_url = "https://cdn.example.com/Rhyme.mrpack".to_string();
    assert!(validate_pack_catalog(&catalog, "https://updates.example.com/v1/packs").is_err());
}

#[test]
fn rejects_unsafe_or_duplicate_pack_entries() {
    let mut entry = catalog_entry("0123456789abcdef", "../Rhyme.mrpack");
    assert!(
        validate_pack_catalog(
            &catalog(vec![entry.clone()]),
            "https://updates.example.com/v1/packs"
        )
        .is_err()
    );

    entry.file_name = "Rhyme.zip".to_string();
    assert!(
        validate_pack_catalog(
            &catalog(vec![entry]),
            "https://updates.example.com/v1/packs"
        )
        .is_err()
    );

    let mut first = catalog_entry("0123456789abcdef", "Rhyme.mrpack");
    let mut second = catalog_entry("0123456789abcdef", "Second.mrpack");
    second.id = first.id.clone();
    first.name = "First".to_string();
    assert!(
        validate_pack_catalog(
            &catalog(vec![first, second]),
            "https://updates.example.com/v1/packs"
        )
        .is_err()
    );
}

#[test]
fn validates_account_modes_and_game_names() {
    assert!(AccountMode::Offline.allows_offline_players());
    assert!(AccountMode::Mixed.allows_offline_players());
    assert!(!AccountMode::Managed.allows_offline_players());
    assert!(AccountMode::Managed.requires_managed_account());

    assert!(validate_player_name("Steve_123").is_ok());
    assert!(validate_player_name("../Steve").is_err());
    assert!(validate_player_name("ab").is_err());
    assert!(validate_player_name("abcdefghijklmnopq").is_err());
}

#[test]
fn normalizes_recovery_codes_and_tokens() {
    assert_eq!(normalize_recovery_code(" ab-cd 2f ").unwrap(), "ABCD2F");
    assert!(normalize_recovery_code("ABC").is_err());
    assert!(normalize_recovery_code("ABC$EF").is_err());

    let token = "a".repeat(64);
    assert!(validate_device_token(&token).is_ok());
    assert!(validate_device_token("abc").is_err());
    assert!(validate_skin_hash(&"b".repeat(64)).is_ok());
    assert!(validate_skin_hash("xyz").is_err());
}

#[test]
fn derives_and_normalizes_device_proofs() {
    let token = "b".repeat(64);
    let proof = device_proof_from_token(&token).unwrap();
    assert_eq!(proof.len(), 36);
    let normalized = normalize_device_proof(&proof).unwrap();
    assert_eq!(normalized.len(), 32);
    assert_eq!(proof.chars().nth(14), Some('8'));
    assert!(matches!(
        normalized.as_bytes()[16],
        b'8' | b'9' | b'a' | b'b'
    ));
    assert_eq!(
        normalize_device_proof(&proof.to_ascii_uppercase()).unwrap(),
        normalize_device_proof(&proof).unwrap()
    );
    assert!(normalize_device_proof("not-a-proof").is_err());
    let mut wrong_version = normalized.into_bytes();
    wrong_version[12] = b'4';
    assert!(normalize_device_proof(std::str::from_utf8(&wrong_version).unwrap()).is_err());
    assert!(device_proof_from_token("short").is_err());
}

#[test]
fn validates_device_names_and_skin_models() {
    assert!(validate_device_name("Windows Desktop").is_ok());
    assert!(validate_device_name("").is_err());
    assert!(validate_device_name("bad\nname").is_err());
    assert_eq!(validate_skin_model("").unwrap(), SkinModel::Classic);
    assert_eq!(validate_skin_model("SLIM").unwrap(), SkinModel::Slim);
    assert!(validate_skin_model("wide").is_err());
}
