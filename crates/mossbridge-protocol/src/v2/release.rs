//! Immutable V2 client releases. The digest covers the exact published JSON bytes.
//! A reference comes from the authenticated channel, never from the document itself.
use super::{
    PROTOCOL_VERSION, ReleaseRef, lower_hex, read_object, read_string_enum, release_owner,
};
use crate::{LoaderKind, LoaderRef, validate_file_records, validate_relative_path};
use anyhow::{Result, ensure};
use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_RELEASE_BYTES: usize = 2 * 1024 * 1024;

/// Shared scope for new files and previously managed deletion candidates.
/// Callers must also validate the complete relative path before accessing it.
pub fn in_release_directory(path: &str) -> bool {
    matches!(
        path.split_once('/'),
        Some(("mods" | "config" | "defaultconfigs" | "resourcepacks", _))
    )
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReleaseManifest {
    pub protocol_version: u32,
    pub server_id: String,
    pub channel: String,
    pub pack_version: String,
    pub minecraft: String,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_loader"
    )]
    pub loader: Option<LoaderRef>,
    #[serde(deserialize_with = "read_files")]
    pub files: Vec<ReleaseFile>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseFile {
    pub path: String,
    pub sha256: String,
    pub size: u64,
}

struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        read_object(input).map(Self)
    }
}

fn read_loader<'de, D: Deserializer<'de>>(input: D) -> Result<Option<LoaderRef>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct LoaderFields {
        #[serde(deserialize_with = "read_string_enum")]
        kind: LoaderKind,
        version: String,
    }

    let loader = Option::<Object<LoaderFields>>::deserialize(input)?;
    Ok(loader.map(|Object(loader)| LoaderRef {
        kind: loader.kind,
        version: loader.version,
    }))
}

fn read_files<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<ReleaseFile>, D::Error> {
    let files = Vec::<Object<ReleaseFile>>::deserialize(input)?;
    Ok(files.into_iter().map(|Object(file)| file).collect())
}

fn validate_version(value: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&value.len())
            && value
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+')),
        "invalid version component"
    );
    validate_relative_path(value, "version", false)
}

impl ReleaseManifest {
    /// Publishing and consumption use one validator. All objects are addressed
    /// by digest on the bound origin. The wire format contains no download URL.
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.protocol_version == PROTOCOL_VERSION,
            "unsupported release protocol"
        );
        release_owner(&self.server_id, &self.channel)?;
        ensure!(
            (1..=128).contains(&self.pack_version.len())
                && self.pack_version.trim() == self.pack_version
                && !self.pack_version.chars().any(char::is_control),
            "invalid packVersion"
        );
        validate_version(&self.minecraft)?;
        if let Some(loader) = &self.loader {
            ensure!(
                loader.kind != LoaderKind::Vanilla,
                "omit loader for vanilla"
            );
            validate_version(&loader.version)?;
        }
        ensure!(
            self.files.len() <= crate::MAX_MANIFEST_FILES,
            "too many release files"
        );
        for file in &self.files {
            ensure!(
                in_release_directory(&file.path),
                "unsupported release directory"
            );
            ensure!(file.sha256.bytes().all(lower_hex), "invalid object digest");
        }
        validate_file_records(
            self.files
                .iter()
                .map(|file| (file.path.as_str(), file.sha256.as_str(), file.size)),
        )?;
        Ok(())
    }

    /// Store and serve the returned bytes without pretty-printing or adding a newline.
    pub fn encode(&self) -> Result<(ReleaseRef, Vec<u8>)> {
        self.validate()?;
        let bytes = serde_json::to_vec(self)?;
        ensure!(
            bytes.len() <= MAX_RELEASE_BYTES,
            "release manifest exceeds 2 MiB"
        );
        let reference = ReleaseRef {
            channel: self.channel.clone(),
            revision: hex::encode(Sha256::digest(&bytes)),
        };
        Ok((reference, bytes))
    }

    /// Transport must enforce the same size ceiling while reading the response.
    pub fn verify(bytes: &[u8], expected_server_id: &str, expected: &ReleaseRef) -> Result<Self> {
        expected.validate()?;
        ensure!(
            bytes.len() <= MAX_RELEASE_BYTES,
            "release manifest exceeds 2 MiB"
        );
        ensure!(
            hex::encode(Sha256::digest(bytes)) == expected.revision,
            "release digest mismatch"
        );
        let mut input = serde_json::Deserializer::from_slice(bytes);
        let manifest: Self = read_object(&mut input)?;
        input.end()?;
        ensure!(
            manifest.server_id == expected_server_id && manifest.channel == expected.channel,
            "release binding mismatch"
        );
        manifest.validate()?;
        Ok(manifest)
    }
}
