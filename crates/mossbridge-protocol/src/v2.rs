//! Version 2 discovery and release identifiers, independent of the V1 file schema.

pub mod presentation;
pub mod release;

use anyhow::{Result, ensure};
use serde::de::{IntoDeserializer, MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashSet;
use std::fmt;
use std::marker::PhantomData;

pub const PROTOCOL_VERSION: u32 = 2;
pub const DISCOVERY_PATH: &str = "/v2/server";
pub const MAX_DESCRIPTOR_BYTES: usize = 16 * 1024;
const MAX_CAPABILITIES: usize = 32;

/// An advertised identity is a lookup key. Trust in the service must be established separately.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ServerDescriptor {
    pub protocol_version: u32,
    pub server_id: String,
    pub name: String,
    pub game_address: String,
    pub capabilities: Vec<String>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "read_admission"
    )]
    pub admission: Option<AdmissionPolicy>,
}

impl ServerDescriptor {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.protocol_version == PROTOCOL_VERSION,
            "unsupported protocolVersion"
        );
        validate_server_id(&self.server_id)?;
        ensure!(
            (1..=200).contains(&self.name.len())
                && self.name.trim() == self.name
                && !self.name.chars().any(char::is_control),
            "invalid server name"
        );
        let address = &self.game_address;
        ensure!(
            address.trim() == address
                && !address.contains(['/', '\\', '%'])
                && !address.ends_with(':')
                && crate::validate_server_address(address).is_ok(),
            "invalid gameAddress"
        );
        ensure!(
            self.capabilities.len() <= MAX_CAPABILITIES,
            "too many capabilities"
        );
        let mut known = HashSet::new();
        for capability in &self.capabilities {
            ensure!(
                valid_identifier(capability) && capability.as_bytes()[0].is_ascii_lowercase(),
                "invalid capability"
            );
            ensure!(known.insert(capability.as_str()), "duplicate capability");
        }
        ensure!(
            known.contains("sessions") == self.admission.is_some(),
            "sessions and admission must be advertised together"
        );
        if let Some(policy) = self.admission {
            policy.validate()?;
        }
        Ok(())
    }
}

/// The transport should also cap the response stream before buffering it.
pub fn parse_descriptor(bytes: &[u8]) -> Result<ServerDescriptor> {
    ensure!(
        bytes.len() <= MAX_DESCRIPTOR_BYTES,
        "server descriptor exceeds 16 KiB"
    );
    let mut input = serde_json::Deserializer::from_slice(bytes);
    let descriptor: ServerDescriptor = read_object(&mut input)?;
    input.end()?;
    descriptor.validate()?;
    Ok(descriptor)
}

// Serde also accepts positional arrays for structs. Keep discovery maps keyed,
// including the policy, so reordered fields cannot change admission semantics.
fn read_object<'de, T, D>(input: D) -> Result<T, D::Error>
where
    T: Deserialize<'de>,
    D: Deserializer<'de>,
{
    struct Object<T>(PhantomData<T>);
    impl<'de, T: Deserialize<'de>> Visitor<'de> for Object<T> {
        type Value = T;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("a JSON object")
        }

        fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<T, M::Error> {
            T::deserialize(MapAccessDeserializer::new(map))
        }
    }
    input.deserialize_map(Object(PhantomData))
}

// Omitted means unavailable. Explicit null must not silently clear a policy.
fn read_admission<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Option<AdmissionPolicy>, D::Error> {
    read_object(input).map(Some)
}

pub fn validate_server_id(server_id: &str) -> Result<()> {
    ensure!(
        server_id.len() == 36
            && server_id != "00000000-0000-0000-0000-000000000000"
            && server_id.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => lower_hex(b),
            }),
        "serverId must be a nonzero lowercase UUID"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IdentityKind {
    Offline,
    Official,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EntryPolicy {
    Disabled,
    Open,
    Invite,
    Allowlist,
}

// Only JSON strings are policy names. An externally tagged enum object such as
// {"open":null} is also valid Serde input, but is outside the wire contract.
fn read_string_enum<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    input: D,
) -> Result<T, D::Error> {
    T::deserialize(String::deserialize(input)?.into_deserializer())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdmissionPolicy {
    #[serde(deserialize_with = "read_string_enum")]
    pub offline: EntryPolicy,
    #[serde(deserialize_with = "read_string_enum")]
    pub official: EntryPolicy,
}

impl AdmissionPolicy {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.offline != EntryPolicy::Disabled || self.official != EntryPolicy::Disabled,
            "at least one identity kind must be enabled"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ReleaseRef {
    pub channel: String,
    pub revision: String,
}

impl ReleaseRef {
    pub fn validate(&self) -> Result<()> {
        ensure!(valid_identifier(&self.channel), "invalid release channel");
        ensure!(
            self.revision.len() == 64 && self.revision.bytes().all(lower_hex),
            "release revision must be a lowercase SHA-256 digest"
        );
        Ok(())
    }
}

/// The initial package and subsequent updates share the same namespace even
/// when the game address, download source or revision changes.
pub fn release_owner(server_id: &str, channel: &str) -> Result<String> {
    validate_server_id(server_id)?;
    ensure!(valid_identifier(channel), "invalid release channel");
    Ok(format!("server:v2:{server_id}:{channel}"))
}

fn valid_identifier(value: &str) -> bool {
    (1..=32).contains(&value.len())
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

fn lower_hex(b: u8) -> bool {
    b.is_ascii_digit() || matches!(b, b'a'..=b'f')
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: ErrorBody,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

impl ErrorResponse {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            error: ErrorBody {
                code: code.into(),
                message: message.into(),
            },
        }
    }
}
