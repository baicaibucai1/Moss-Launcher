//! Bounded, presentation-only V2 metadata.
//!
//! This module validates metadata shape and declared image limits. It does not
//! fetch, decode, or inspect image bytes; callers must still verify the bytes
//! they receive against the declared SHA-256, size, MIME type, and dimensions.

use super::{lower_hex, read_object, valid_identifier};
use anyhow::{Result, ensure};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashSet;

pub const MAX_PRESENTATION_BYTES: usize = 64 * 1024;
pub const MAX_ICON_BYTES: u64 = 512 * 1024;
pub const MAX_COVER_BYTES: u64 = 4 * 1024 * 1024;
pub const MAX_ICON_WIDTH: u32 = 512;
pub const MAX_ICON_HEIGHT: u32 = 512;
pub const MAX_COVER_WIDTH: u32 = 4096;
pub const MAX_COVER_HEIGHT: u32 = 2160;
pub const MAX_ANNOUNCEMENTS: usize = 20;
pub const MAX_ANNOUNCEMENT_TITLE_BYTES: usize = 160;
pub const MAX_ANNOUNCEMENT_BODY_BYTES: usize = 4096;

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Presentation {
    pub display_name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<ImageRef>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cover: Option<ImageRef>,
    pub announcements: Vec<Announcement>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageRef {
    pub sha256: String,
    pub mime: String,
    pub size: u64,
    pub width: u32,
    pub height: u32,
}

impl ImageRef {
    pub fn validate_icon(&self) -> Result<()> {
        self.validate_limits(MAX_ICON_BYTES, MAX_ICON_WIDTH, MAX_ICON_HEIGHT, "icon")
    }

    pub fn validate_cover(&self) -> Result<()> {
        self.validate_limits(MAX_COVER_BYTES, MAX_COVER_WIDTH, MAX_COVER_HEIGHT, "cover")
    }

    fn validate_limits(
        &self,
        max_size: u64,
        max_width: u32,
        max_height: u32,
        label: &str,
    ) -> Result<()> {
        ensure!(
            self.mime == "image/png" || self.mime == "image/jpeg",
            "unsupported {label} media type"
        );
        ensure!(
            self.sha256.len() == 64 && self.sha256.bytes().all(lower_hex),
            "invalid {label} SHA-256"
        );
        ensure!(
            self.size > 0 && self.size <= max_size,
            "{label} size is out of bounds"
        );
        ensure!(
            self.width > 0 && self.width <= max_width,
            "{label} width is out of bounds"
        );
        ensure!(
            self.height > 0 && self.height <= max_height,
            "{label} height is out of bounds"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Announcement {
    pub id: String,
    pub revision: u64,
    pub title: String,
    pub body: String,
    pub published_at: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

impl Announcement {
    pub fn validate(&self) -> Result<()> {
        ensure!(valid_identifier(&self.id), "invalid announcement id");
        ensure!(self.revision > 0, "announcement revision must be positive");
        validate_text(
            &self.title,
            MAX_ANNOUNCEMENT_TITLE_BYTES,
            false,
            "announcement title",
        )?;
        validate_text(
            &self.body,
            MAX_ANNOUNCEMENT_BODY_BYTES,
            true,
            "announcement body",
        )?;
        if let Some(expires_at) = self.expires_at {
            ensure!(
                expires_at > self.published_at,
                "announcement expiry must be after publication"
            );
        }
        Ok(())
    }

    /// Publication is inclusive and expiry is exclusive.
    pub fn is_visible_at(&self, now: u64) -> bool {
        now >= self.published_at && self.expires_at.is_none_or(|expires_at| now < expires_at)
    }
}

impl Presentation {
    /// Shared server/client validation, including the encoded 64 KiB ceiling.
    pub fn validate(&self) -> Result<()> {
        self.validate_encoded().map(|_| ())
    }

    /// Validate and return the exact UTF-8 JSON bytes a publisher may serve.
    pub fn encode(&self) -> Result<Vec<u8>> {
        self.validate_encoded()
    }

    fn validate_encoded(&self) -> Result<Vec<u8>> {
        self.validate_fields()?;
        let bytes = serde_json::to_vec(self)
            .map_err(|error| anyhow::anyhow!("serialize presentation metadata: {error}"))?;
        ensure!(
            bytes.len() <= MAX_PRESENTATION_BYTES,
            "presentation exceeds 64 KiB"
        );
        Ok(bytes)
    }

    fn validate_fields(&self) -> Result<()> {
        ensure!(
            (1..=200).contains(&self.display_name.len())
                && self.display_name.trim() == self.display_name
                && !self.display_name.chars().any(char::is_control),
            "invalid presentation displayName"
        );
        if let Some(icon) = &self.icon {
            icon.validate_icon()?;
        }
        if let Some(cover) = &self.cover {
            cover.validate_cover()?;
        }
        ensure!(
            self.announcements.len() <= MAX_ANNOUNCEMENTS,
            "too many announcements"
        );
        let mut ids = HashSet::with_capacity(self.announcements.len());
        for announcement in &self.announcements {
            announcement.validate()?;
            ensure!(
                ids.insert(announcement.id.as_str()),
                "duplicate announcement id"
            );
        }
        Ok(())
    }

    /// Returns visible announcements in their original server-defined order.
    pub fn visible_announcements(&self, now: u64) -> impl Iterator<Item = &Announcement> + '_ {
        self.announcements
            .iter()
            .filter(move |announcement| announcement.is_visible_at(now))
    }
}

/// Parses one bounded, object-shaped presentation document and validates it.
pub fn parse_presentation(bytes: &[u8]) -> Result<Presentation> {
    ensure!(
        bytes.len() <= MAX_PRESENTATION_BYTES,
        "presentation exceeds 64 KiB"
    );
    let mut input = serde_json::Deserializer::from_slice(bytes);
    let raw: RawPresentation = read_object(&mut input)?;
    input.end()?;
    let presentation = Presentation {
        display_name: raw.display_name,
        icon: raw.icon.map(Into::into),
        cover: raw.cover.map(Into::into),
        announcements: raw.announcements.into_iter().map(Into::into).collect(),
    };
    presentation.validate()?;
    Ok(presentation)
}

fn validate_text(value: &str, max_bytes: usize, allow_lf: bool, label: &str) -> Result<()> {
    ensure!(
        !value.is_empty() && value.len() <= max_bytes && !value.trim().is_empty(),
        "invalid {label} length"
    );
    ensure!(
        value
            .chars()
            .all(|character| !character.is_control() || (allow_lf && character == '\n')),
        "{label} contains control characters"
    );
    Ok(())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawPresentation {
    display_name: String,
    #[serde(default, deserialize_with = "read_optional_image")]
    icon: Option<RawImage>,
    #[serde(default, deserialize_with = "read_optional_image")]
    cover: Option<RawImage>,
    #[serde(deserialize_with = "read_announcements")]
    announcements: Vec<RawAnnouncement>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawImage {
    sha256: String,
    mime: String,
    size: u64,
    width: u32,
    height: u32,
}

impl From<RawImage> for ImageRef {
    fn from(value: RawImage) -> Self {
        Self {
            sha256: value.sha256,
            mime: value.mime,
            size: value.size,
            width: value.width,
            height: value.height,
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RawAnnouncement {
    id: String,
    revision: u64,
    title: String,
    body: String,
    published_at: u64,
    #[serde(default, deserialize_with = "read_optional_u64")]
    expires_at: Option<u64>,
}

impl From<RawAnnouncement> for Announcement {
    fn from(value: RawAnnouncement) -> Self {
        Self {
            id: value.id,
            revision: value.revision,
            title: value.title,
            body: value.body,
            published_at: value.published_at,
            expires_at: value.expires_at,
        }
    }
}

struct Object<T>(T);

impl<'de, T: Deserialize<'de>> Deserialize<'de> for Object<T> {
    fn deserialize<D: Deserializer<'de>>(input: D) -> Result<Self, D::Error> {
        read_object(input).map(Self)
    }
}

fn read_optional_image<'de, D: Deserializer<'de>>(input: D) -> Result<Option<RawImage>, D::Error> {
    read_object(input).map(Some)
}

fn read_optional_u64<'de, D: Deserializer<'de>>(input: D) -> Result<Option<u64>, D::Error> {
    u64::deserialize(input).map(Some)
}

fn read_announcements<'de, D: Deserializer<'de>>(
    input: D,
) -> Result<Vec<RawAnnouncement>, D::Error> {
    let announcements = Vec::<Object<RawAnnouncement>>::deserialize(input)?;
    Ok(announcements
        .into_iter()
        .map(|Object(announcement)| announcement)
        .collect())
}
