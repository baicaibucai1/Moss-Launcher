use mossbridge_protocol::v2::{
    ReleaseRef,
    release::{MAX_RELEASE_BYTES, ReleaseFile, ReleaseManifest},
};
use mossbridge_protocol::{LoaderKind, LoaderRef, MAX_CLIENT_FILE_BYTES};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const ID: &str = "7ce348fb-b8b9-4253-9e37-7a54f52f9130";

fn sample() -> ReleaseManifest {
    ReleaseManifest {
        protocol_version: 2,
        server_id: ID.into(),
        channel: "stable".into(),
        pack_version: "Season 1".into(),
        minecraft: "1.21.1".into(),
        loader: Some(LoaderRef {
            kind: LoaderKind::NeoForge,
            version: "21.1.268".into(),
        }),
        files: vec![ReleaseFile {
            path: "mods/a.jar".into(),
            size: 3,
            sha256: hex::encode(Sha256::digest(b"abc")),
        }],
    }
}

fn verify(value: &Value) -> anyhow::Result<ReleaseManifest> {
    let bytes = serde_json::to_vec_pretty(value)?;
    let expected = ReleaseRef {
        channel: "stable".into(),
        revision: hex::encode(Sha256::digest(&bytes)),
    };
    ReleaseManifest::verify(&bytes, ID, &expected)
}

#[test]
fn exact_bytes_and_trusted_binding_are_both_required() {
    let manifest = sample();
    let (mut reference, mut bytes) = manifest.encode().unwrap();
    assert_eq!(
        ReleaseManifest::verify(&bytes, ID, &reference).unwrap(),
        manifest
    );
    assert_eq!(verify(&json!(manifest)).unwrap(), manifest);
    assert!(
        ReleaseManifest::verify(&bytes, "7ce348fb-b8b9-4253-9e37-7a54f52f9131", &reference)
            .is_err()
    );
    bytes.push(b'\n');
    assert!(ReleaseManifest::verify(&bytes, ID, &reference).is_err());
    bytes.pop();
    reference.channel = "beta".into();
    assert!(ReleaseManifest::verify(&bytes, ID, &reference).is_err());
}

#[test]
fn a_valid_digest_cannot_authorize_other_instructions_or_ambiguous_shapes() {
    let original = json!(sample());
    assert_eq!(original["loader"]["kind"], "neoForge");
    for (pointer, bad) in [
        ("/protocolVersion", json!(1)),
        ("/minecraft", json!("../other")),
        ("/minecraft", json!("CON")),
        ("/packVersion", json!("\n")),
        ("/loader", json!(["fabric", "1"])),
        ("/loader/kind", json!({"forge":null})),
        ("/loader/kind", json!("vanilla")),
        ("/loader/version", json!("../../x")),
        ("/files/0/sha256", json!("F".repeat(64))),
        ("/files/0/sha256", json!("a".repeat(63))),
        ("/files/0/size", json!(MAX_CLIENT_FILE_BYTES + 1)),
        ("/files/0", json!(["mods/a.jar", "a".repeat(64), 3])),
    ] {
        let mut value = original.clone();
        *value.pointer_mut(pointer).unwrap() = bad;
        assert!(verify(&value).is_err(), "{pointer}");
    }
    for pointer in ["", "/loader", "/files/0"] {
        let mut value = original.clone();
        value.pointer_mut(pointer).unwrap()["url"] = json!("https://example.com");
        assert!(verify(&value).is_err());
    }
    assert!(verify(&json!([2, ID, "stable", "v1", "1.21.1", null, []])).is_err());
    let mut vanilla = sample();
    vanilla.loader = None;
    assert!(json!(vanilla).get("loader").is_none());
    assert_eq!(verify(&json!(vanilla)).unwrap(), vanilla);
}

#[test]
fn publish_and_read_share_path_and_size_checks() {
    for path in [
        "mods/A.jar",
        "mods/a.jar/b",
        "mods/../x",
        "mods/con.txt",
        "mods/\\x",
        "mods/a.",
        "logs/x",
        "saves/world",
        "versions/x",
        "Mods/a",
        "config/../mods/y",
    ] {
        let mut manifest = sample();
        manifest.files.push(ReleaseFile {
            path: path.into(),
            ..manifest.files[0].clone()
        });
        assert!(manifest.encode().is_err(), "{path}");
        assert!(verify(&json!(manifest)).is_err(), "{path}");
    }
    let mut manifest = sample();
    manifest.files = (0..9)
        .map(|i| ReleaseFile {
            path: format!("mods/{i}"),
            size: MAX_CLIENT_FILE_BYTES,
            ..manifest.files[0].clone()
        })
        .collect();
    assert!(manifest.encode().is_err());
    manifest.files = (0..3000)
        .map(|i| ReleaseFile {
            path: format!("config/{i}{}", "x".repeat(800)),
            size: 1,
            ..manifest.files[0].clone()
        })
        .collect();
    assert!(manifest.validate().is_ok());
    assert!(manifest.encode().is_err());
    let bytes = vec![b' '; MAX_RELEASE_BYTES + 1];
    let reference = ReleaseRef {
        channel: "stable".into(),
        revision: hex::encode(Sha256::digest(&bytes)),
    };
    assert!(
        ReleaseManifest::verify(&bytes, ID, &reference)
            .unwrap_err()
            .to_string()
            .contains("2 MiB")
    );
}
