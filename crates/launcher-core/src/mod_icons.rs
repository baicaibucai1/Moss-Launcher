use anyhow::{Context, Result, bail};
use flate2::read::ZlibDecoder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{Read, Seek};
use std::sync::OnceLock;
use zip::ZipArchive;

pub const MAX_ICON_BYTES: u64 = 1024 * 1024;
pub const MAX_ICON_DIMENSION: u32 = 2048;
pub const MAX_ICON_PIXELS: u64 = 1024 * 1024;
pub const MAX_INLINE_ICON_CHARS: usize = (MAX_ICON_BYTES as usize).div_ceil(3) * 4 + 64;

const PNG_SIGNATURE: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
const JPEG_SIGNATURE: [u8; 2] = [0xFF, 0xD8];
const PNG_DATA_URL_PREFIX: &str = "data:image/png;base64,";
const JPEG_DATA_URL_PREFIX: &str = "data:image/jpeg;base64,";
const WEBP_DATA_URL_PREFIX: &str = "data:image/webp;base64,";
const MAX_PNG_CHUNK_BYTES: u64 = MAX_ICON_BYTES;
const MAX_IMAGE_SEGMENTS: usize = 4096;
const ADAM7_PASSES: [(u32, u32, u32, u32); 7] = [
    (0, 0, 8, 8),
    (4, 0, 8, 8),
    (0, 4, 4, 8),
    (2, 0, 4, 4),
    (0, 2, 2, 4),
    (1, 0, 2, 2),
    (0, 1, 1, 2),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PngInfo {
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct IconInfo {
    pub width: u32,
    pub height: u32,
    pub mime_type: &'static str,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModIconRef {
    pub key: String,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModIconPayload {
    pub cache_key: String,
    pub mime_type: String,
    pub data_url: String,
    pub width: u32,
    pub height: u32,
    pub bytes: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ExtractedIcon {
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub width: u32,
    pub height: u32,
}

impl ExtractedIcon {
    pub fn from_png(bytes: Vec<u8>) -> Result<Self> {
        let info = validate_png(&bytes)?;
        let sha256 = cache_key_for_png(&bytes);
        Ok(Self {
            bytes,
            sha256,
            width: info.width,
            height: info.height,
        })
    }

    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        let info = validate_icon(&bytes)?;
        let sha256 = cache_key_for_icon(&bytes);
        Ok(Self {
            bytes,
            sha256,
            width: info.width,
            height: info.height,
        })
    }

    pub fn mime_type(&self) -> &'static str {
        detect_icon_mime(&self.bytes).unwrap_or("image/png")
    }

    pub fn file_extension(&self) -> &'static str {
        match self.mime_type() {
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            _ => "png",
        }
    }

    pub fn reference(&self) -> ModIconRef {
        ModIconRef {
            key: self.sha256.clone(),
            width: self.width,
            height: self.height,
            bytes: self.bytes.len() as u64,
        }
    }

    pub fn payload(&self, cache_key: impl Into<String>) -> ModIconPayload {
        ModIconPayload {
            cache_key: cache_key.into(),
            mime_type: self.mime_type().to_string(),
            data_url: self.data_url(),
            width: self.width,
            height: self.height,
            bytes: self.bytes.len() as u64,
        }
    }

    pub fn data_url(&self) -> String {
        encode_data_url(self.mime_type(), &self.bytes)
    }
}

#[derive(Clone, Copy, Debug)]
struct PngHeader {
    width: u32,
    height: u32,
    bit_depth: u8,
    color_type: u8,
    interlace: u8,
}

pub fn cache_key_for_png(bytes: &[u8]) -> String {
    cache_key_for_icon(bytes)
}

pub fn cache_key_for_icon(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

pub fn encode_png_data_url(bytes: &[u8]) -> String {
    encode_data_url("image/png", bytes)
}

pub fn encode_icon_data_url(bytes: &[u8]) -> Result<String> {
    let info = validate_icon(bytes)?;
    Ok(encode_data_url(info.mime_type, bytes))
}

fn encode_data_url(mime_type: &str, bytes: &[u8]) -> String {
    let prefix = match mime_type {
        "image/jpeg" => JPEG_DATA_URL_PREFIX,
        "image/webp" => WEBP_DATA_URL_PREFIX,
        _ => PNG_DATA_URL_PREFIX,
    };
    let mut output = String::with_capacity(prefix.len() + bytes.len().div_ceil(3) * 4);
    output.push_str(prefix);
    output.push_str(&base64_encode(bytes));
    output
}

pub fn validate_icon(bytes: &[u8]) -> Result<IconInfo> {
    if bytes.len() as u64 > MAX_ICON_BYTES {
        bail!("icon image exceeds the {MAX_ICON_BYTES}-byte limit");
    }
    if bytes.starts_with(&PNG_SIGNATURE) {
        let info = validate_png(bytes)?;
        return Ok(IconInfo {
            width: info.width,
            height: info.height,
            mime_type: "image/png",
        });
    }
    if bytes.starts_with(&JPEG_SIGNATURE) {
        let info = validate_jpeg(bytes)?;
        return Ok(IconInfo {
            width: info.width,
            height: info.height,
            mime_type: "image/jpeg",
        });
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        let info = validate_webp(bytes)?;
        return Ok(IconInfo {
            width: info.width,
            height: info.height,
            mime_type: "image/webp",
        });
    }
    bail!("unsupported icon image format; expected PNG, JPEG, or WebP")
}

fn detect_icon_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&PNG_SIGNATURE) {
        Some("image/png")
    } else if bytes.starts_with(&JPEG_SIGNATURE) {
        Some("image/jpeg")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

pub fn extract_archive_icon<R: Read + Seek>(
    archive: &mut ZipArchive<R>,
    entry_name: &str,
) -> Option<ExtractedIcon> {
    let mut entry = archive.by_name(entry_name).ok()?;
    if entry.is_dir() {
        return None;
    }
    if entry.unix_mode().is_some_and(|mode| {
        let file_type = mode & 0o170000;
        file_type != 0 && file_type != 0o100000
    }) {
        return None;
    }
    if entry.size() > MAX_ICON_BYTES {
        return None;
    }
    let capacity = usize::try_from(entry.size()).unwrap_or(0);
    let mut bytes = Vec::with_capacity(capacity);
    entry
        .by_ref()
        .take(MAX_ICON_BYTES.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_ICON_BYTES || bytes.len() as u64 != entry.size() {
        return None;
    }
    ExtractedIcon::from_bytes(bytes).ok()
}

pub fn extract_inline_icon(data_url: &str) -> Option<ExtractedIcon> {
    if data_url.len() > MAX_INLINE_ICON_CHARS {
        return None;
    }
    let (declared_mime, payload) = if starts_with_ignore_ascii_case(data_url, PNG_DATA_URL_PREFIX) {
        ("image/png", &data_url[PNG_DATA_URL_PREFIX.len()..])
    } else if starts_with_ignore_ascii_case(data_url, JPEG_DATA_URL_PREFIX) {
        ("image/jpeg", &data_url[JPEG_DATA_URL_PREFIX.len()..])
    } else if starts_with_ignore_ascii_case(data_url, WEBP_DATA_URL_PREFIX) {
        ("image/webp", &data_url[WEBP_DATA_URL_PREFIX.len()..])
    } else {
        return None;
    };
    let bytes = decode_base64(payload).ok()?;
    if bytes.len() as u64 > MAX_ICON_BYTES {
        return None;
    }
    let info = validate_icon(&bytes).ok()?;
    if info.mime_type != declared_mime {
        return None;
    }
    ExtractedIcon::from_bytes(bytes).ok()
}

fn starts_with_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|candidate| candidate.eq_ignore_ascii_case(prefix))
}

fn validate_icon_dimensions(width: u32, height: u32, label: &str) -> Result<()> {
    if width == 0 || height == 0 {
        bail!("{label} dimensions must be non-zero");
    }
    if width > MAX_ICON_DIMENSION || height > MAX_ICON_DIMENSION {
        bail!("{label} dimensions exceed the {MAX_ICON_DIMENSION}px limit");
    }
    if u64::from(width)
        .checked_mul(u64::from(height))
        .is_none_or(|pixels| pixels > MAX_ICON_PIXELS)
    {
        bail!("{label} pixel count exceeds the {MAX_ICON_PIXELS}px limit");
    }
    Ok(())
}

fn validate_jpeg(bytes: &[u8]) -> Result<PngInfo> {
    if bytes.len() < 4 || bytes[..2] != JPEG_SIGNATURE {
        bail!("invalid JPEG signature");
    }
    let mut position = 2_usize;
    let mut dimensions = None;
    let mut scanned = false;
    let mut segment_count = 0_usize;
    while position < bytes.len() {
        segment_count = segment_count.saturating_add(1);
        if segment_count > MAX_IMAGE_SEGMENTS {
            bail!("JPEG contains too many segments");
        }
        if bytes[position] != 0xFF {
            bail!("JPEG marker prefix is missing");
        }
        while position < bytes.len() && bytes[position] == 0xFF {
            position += 1;
        }
        if position >= bytes.len() {
            bail!("JPEG marker is truncated");
        }
        let marker = bytes[position];
        position += 1;
        match marker {
            0xD9 => {
                if position != bytes.len() {
                    bail!("JPEG contains data after EOI");
                }
                let (width, height) = dimensions.context("JPEG has no frame header")?;
                if !scanned {
                    bail!("JPEG has no scan data");
                }
                return Ok(PngInfo { width, height });
            }
            0xD8 => bail!("JPEG contains a duplicate SOI marker"),
            0x00 => bail!("JPEG contains an invalid stuffed marker outside scan data"),
            0x01 | 0xD0..=0xD7 => continue,
            0xDA => {
                let (segment_end, payload) = read_jpeg_segment(bytes, position)?;
                let (width, height) = dimensions.context("JPEG scan precedes frame header")?;
                if payload.first().copied().unwrap_or(0) == 0 {
                    bail!("JPEG scan has no components");
                }
                scanned = true;
                position = segment_end;
                while position < bytes.len() {
                    if bytes[position] != 0xFF {
                        position += 1;
                        continue;
                    }
                    let marker_start = position;
                    while position < bytes.len() && bytes[position] == 0xFF {
                        position += 1;
                    }
                    if position >= bytes.len() {
                        bail!("JPEG scan data is truncated");
                    }
                    let next = bytes[position];
                    if next == 0x00 || (0xD0..=0xD7).contains(&next) {
                        position += 1;
                        continue;
                    }
                    position = marker_start;
                    break;
                }
                let _ = (width, height);
            }
            _ => {
                let (segment_end, payload) = read_jpeg_segment(bytes, position)?;
                if is_jpeg_sof_marker(marker) {
                    if dimensions.is_some() {
                        bail!("JPEG contains more than one frame header");
                    }
                    if payload.len() < 6 {
                        bail!("JPEG frame header is truncated");
                    }
                    let height = u32::from(u16::from_be_bytes([payload[1], payload[2]]));
                    let width = u32::from(u16::from_be_bytes([payload[3], payload[4]]));
                    let components = payload[5];
                    if !(1..=4).contains(&components) {
                        bail!("JPEG uses an unsupported component count");
                    }
                    if payload.len() != 6 + usize::from(components) * 3 {
                        bail!("JPEG frame header length is invalid");
                    }
                    validate_icon_dimensions(width, height, "JPEG")?;
                    dimensions = Some((width, height));
                }
                position = segment_end;
            }
        }
    }
    bail!("JPEG is missing EOI")
}

fn read_jpeg_segment(bytes: &[u8], position: usize) -> Result<(usize, &[u8])> {
    let length_end = position
        .checked_add(2)
        .context("JPEG segment offset overflow")?;
    if length_end > bytes.len() {
        bail!("JPEG segment length is truncated");
    }
    let length = usize::from(u16::from_be_bytes([bytes[position], bytes[position + 1]]));
    if length < 2 {
        bail!("JPEG segment length is invalid");
    }
    let segment_end = position
        .checked_add(length)
        .context("JPEG segment length overflow")?;
    if segment_end > bytes.len() {
        bail!("JPEG segment is truncated");
    }
    Ok((segment_end, &bytes[position + 2..segment_end]))
}

fn is_jpeg_sof_marker(marker: u8) -> bool {
    matches!(
        marker,
        0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
    )
}

fn validate_webp(bytes: &[u8]) -> Result<PngInfo> {
    if bytes.len() < 20 || &bytes[0..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
        bail!("invalid WebP container");
    }
    let riff_size = u32::from_le_bytes(bytes[4..8].try_into().context("WebP RIFF size")?) as usize;
    if riff_size
        .checked_add(8)
        .is_none_or(|declared| declared != bytes.len())
    {
        bail!("WebP RIFF size does not match the image length");
    }

    let mut position = 12_usize;
    let mut chunk_count = 0_usize;
    let mut container_dimensions = None;
    let mut bitstream_dimensions = None;
    let mut saw_bitstream = false;
    let mut extended = false;
    while position < bytes.len() {
        chunk_count = chunk_count.saturating_add(1);
        if chunk_count > 256 {
            bail!("WebP contains too many chunks");
        }
        let header_end = position
            .checked_add(8)
            .context("WebP chunk offset overflow")?;
        if header_end > bytes.len() {
            bail!("WebP chunk header is truncated");
        }
        let fourcc = &bytes[position..position + 4];
        let size = u32::from_le_bytes(
            bytes[position + 4..position + 8]
                .try_into()
                .context("WebP chunk size")?,
        ) as usize;
        let payload_end = header_end
            .checked_add(size)
            .context("WebP chunk size overflow")?;
        let padded_end = payload_end
            .checked_add(size & 1)
            .context("WebP chunk padding overflow")?;
        if padded_end > bytes.len() {
            bail!("WebP chunk is truncated");
        }
        let payload = &bytes[header_end..payload_end];
        match fourcc {
            b"VP8X" => {
                if extended || position != 12 || payload.len() != 10 {
                    bail!("invalid WebP extended header");
                }
                if payload[0] & 0x02 != 0 {
                    bail!("animated WebP images are not supported");
                }
                if payload[1..4] != [0, 0, 0] {
                    bail!("WebP extended header has non-zero reserved bytes");
                }
                let width = 1 + u32::from_le_bytes([payload[4], payload[5], payload[6], 0]);
                let height = 1 + u32::from_le_bytes([payload[7], payload[8], payload[9], 0]);
                validate_icon_dimensions(width, height, "WebP")?;
                container_dimensions = Some((width, height));
                extended = true;
            }
            b"VP8 " => {
                if saw_bitstream || payload.len() < 10 {
                    bail!("invalid WebP lossy bitstream");
                }
                if payload[0] & 0x01 != 0 || payload[3..6] != [0x9D, 0x01, 0x2A] {
                    bail!("WebP lossy bitstream is not a keyframe");
                }
                let width = u32::from(u16::from_le_bytes([payload[6], payload[7]]) & 0x3FFF);
                let height = u32::from(u16::from_le_bytes([payload[8], payload[9]]) & 0x3FFF);
                validate_icon_dimensions(width, height, "WebP")?;
                bitstream_dimensions = Some((width, height));
                saw_bitstream = true;
            }
            b"VP8L" => {
                if saw_bitstream || payload.len() < 5 || payload[0] != 0x2F {
                    bail!("invalid WebP lossless bitstream");
                }
                let bits =
                    u32::from_le_bytes(payload[1..5].try_into().context("WebP lossless header")?);
                if bits >> 29 != 0 {
                    bail!("WebP lossless header uses an unsupported version");
                }
                let width = (bits & 0x3FFF) + 1;
                let height = ((bits >> 14) & 0x3FFF) + 1;
                validate_icon_dimensions(width, height, "WebP")?;
                bitstream_dimensions = Some((width, height));
                saw_bitstream = true;
            }
            b"ALPH" | b"ICCP" | b"EXIF" | b"XMP " => {}
            b"ANIM" | b"ANMF" => bail!("animated WebP images are not supported"),
            _ => bail!("WebP contains an unsupported chunk"),
        }
        position = padded_end;
    }
    if !saw_bitstream {
        bail!("WebP contains no image bitstream");
    }
    let dimensions = container_dimensions
        .or(bitstream_dimensions)
        .context("WebP has no dimensions")?;
    if let (Some(container), Some(bitstream)) = (container_dimensions, bitstream_dimensions)
        && container != bitstream
    {
        bail!("WebP container and bitstream dimensions do not match");
    }
    Ok(PngInfo {
        width: dimensions.0,
        height: dimensions.1,
    })
}

pub fn validate_png(bytes: &[u8]) -> Result<PngInfo> {
    if bytes.len() as u64 > MAX_ICON_BYTES {
        bail!("PNG image exceeds the {MAX_ICON_BYTES}-byte limit");
    }
    if bytes.len() < PNG_SIGNATURE.len() || bytes[..PNG_SIGNATURE.len()] != PNG_SIGNATURE {
        bail!("invalid PNG signature");
    }

    let mut position = PNG_SIGNATURE.len();
    let mut header = None;
    let mut saw_palette = false;
    let mut saw_idat = false;
    let mut idat_closed = false;
    let mut saw_iend = false;
    let mut compression_data = Vec::new();
    let mut chunk_count = 0_usize;

    while position < bytes.len() {
        let chunk = read_chunk(bytes, position)?;
        position = chunk.next;
        chunk_count = chunk_count.saturating_add(1);
        if chunk_count > 4096 {
            bail!("PNG contains too many chunks");
        }
        if header.is_none() && chunk.kind != *b"IHDR" {
            bail!("PNG IHDR must be the first chunk");
        }
        match &chunk.kind {
            b"IHDR" => {
                if header.is_some() {
                    bail!("PNG contains more than one IHDR chunk");
                }
                header = Some(parse_ihdr(chunk.data)?);
            }
            b"PLTE" => {
                if saw_idat || saw_palette || chunk.data.is_empty() || chunk.data.len() > 768 {
                    bail!("invalid PNG palette");
                }
                if chunk.data.len() % 3 != 0 {
                    bail!("PNG palette length is not divisible by three");
                }
                saw_palette = true;
            }
            b"IDAT" => {
                let parsed = header.context("PNG has no IHDR before IDAT")?;
                if idat_closed {
                    bail!("PNG IDAT chunks are not consecutive");
                }
                if parsed.color_type == 3 && !saw_palette {
                    bail!("indexed PNG has no palette before IDAT");
                }
                saw_idat = true;
                compression_data.extend_from_slice(chunk.data);
                if compression_data.len() as u64 > MAX_ICON_BYTES {
                    bail!("PNG compressed image data exceeds the limit");
                }
            }
            b"IEND" => {
                let parsed = header.context("PNG has no IHDR before IEND")?;
                if !saw_idat || !chunk.data.is_empty() {
                    bail!("invalid PNG IEND chunk");
                }
                saw_iend = true;
                if chunk.next != bytes.len() {
                    bail!("PNG contains data after IEND");
                }
                validate_decompressed_png(&parsed, &compression_data)?;
                break;
            }
            b"acTL" | b"fcTL" | b"fdAT" => {
                bail!("animated PNG images are not supported");
            }
            _ => {
                if saw_idat {
                    idat_closed = true;
                }
                if chunk.kind[0].is_ascii_uppercase() {
                    bail!(
                        "unsupported critical PNG chunk {}",
                        String::from_utf8_lossy(&chunk.kind)
                    );
                }
            }
        }
    }

    if !saw_iend {
        bail!("PNG is missing IEND");
    }
    let header = header.context("PNG has no IHDR")?;
    Ok(PngInfo {
        width: header.width,
        height: header.height,
    })
}

fn validate_decompressed_png(header: &PngHeader, compressed: &[u8]) -> Result<()> {
    let channels = match header.color_type {
        0 | 3 => 1_u64,
        2 => 3,
        4 => 2,
        6 => 4,
        _ => bail!("unsupported PNG color type"),
    };
    let bits_per_pixel = channels
        .checked_mul(u64::from(header.bit_depth))
        .context("PNG pixel size overflow")?;
    let expected = if header.interlace == 0 {
        let row_bytes = row_bytes(header.width, bits_per_pixel)?;
        u64::from(header.height)
            .checked_mul(row_bytes.saturating_add(1))
            .context("PNG scanline size overflow")?
    } else {
        let mut total = 0_u64;
        for (start_x, start_y, step_x, step_y) in ADAM7_PASSES {
            let width = pass_size(header.width, start_x, step_x);
            let height = pass_size(header.height, start_y, step_y);
            if width == 0 || height == 0 {
                continue;
            }
            let row_bytes = row_bytes(width, bits_per_pixel)?;
            let pass_bytes = u64::from(height)
                .checked_mul(row_bytes.saturating_add(1))
                .context("PNG scanline size overflow")?;
            total = total
                .checked_add(pass_bytes)
                .context("PNG scanline size overflow")?;
        }
        total
    };
    if expected > 64 * 1024 * 1024 {
        bail!("PNG decompressed image data exceeds the safety limit");
    }

    let mut decoder = ZlibDecoder::new(compressed).take(expected.saturating_add(1));
    let mut raw = Vec::with_capacity(usize::try_from(expected).unwrap_or(0));
    decoder
        .read_to_end(&mut raw)
        .context("PNG image data is not valid zlib")?;
    if raw.len() as u64 != expected {
        bail!("PNG decompressed image size does not match IHDR");
    }

    if header.interlace == 0 {
        validate_scanlines(
            &raw,
            header.height,
            expected_row_bytes(header.width, bits_per_pixel)?,
        )?;
    } else {
        let mut offset = 0_usize;
        for (start_x, start_y, step_x, step_y) in ADAM7_PASSES {
            let width = pass_size(header.width, start_x, step_x);
            let height = pass_size(header.height, start_y, step_y);
            if width == 0 || height == 0 {
                continue;
            }
            let row_len = expected_row_bytes(width, bits_per_pixel)?;
            validate_scanlines(&raw[offset..], height, row_len)?;
            offset = offset
                .checked_add((row_len + 1) * usize::try_from(height).unwrap_or(0))
                .context("PNG scanline offset overflow")?;
        }
        if offset != raw.len() {
            bail!("PNG interlaced scanline layout is invalid");
        }
    }
    Ok(())
}

fn validate_scanlines(raw: &[u8], height: u32, row_bytes: usize) -> Result<()> {
    let stride = row_bytes
        .checked_add(1)
        .context("PNG scanline stride overflow")?;
    let expected = stride
        .checked_mul(usize::try_from(height).context("PNG height does not fit usize")?)
        .context("PNG scanline size overflow")?;
    if raw.len() < expected {
        bail!("PNG scanline data is truncated");
    }
    for row in 0..usize::try_from(height).context("PNG height does not fit usize")? {
        let filter = raw[row * stride];
        if filter > 4 {
            bail!("PNG contains an invalid scanline filter");
        }
    }
    Ok(())
}

fn row_bytes(width: u32, bits_per_pixel: u64) -> Result<u64> {
    let bits = u64::from(width)
        .checked_mul(bits_per_pixel)
        .context("PNG row size overflow")?;
    Ok(bits.saturating_add(7) / 8)
}

fn expected_row_bytes(width: u32, bits_per_pixel: u64) -> Result<usize> {
    usize::try_from(row_bytes(width, bits_per_pixel)?).context("PNG row is too large")
}

fn pass_size(size: u32, start: u32, step: u32) -> u32 {
    if size <= start {
        0
    } else {
        (size - start).div_ceil(step)
    }
}

fn parse_ihdr(data: &[u8]) -> Result<PngHeader> {
    if data.len() != 13 {
        bail!("PNG IHDR has an invalid length");
    }
    let width = u32::from_be_bytes(data[0..4].try_into().context("PNG width")?);
    let height = u32::from_be_bytes(data[4..8].try_into().context("PNG height")?);
    let bit_depth = data[8];
    let color_type = data[9];
    let compression = data[10];
    let filter = data[11];
    let interlace = data[12];
    if width == 0 || height == 0 {
        bail!("PNG dimensions must be non-zero");
    }
    if width > MAX_ICON_DIMENSION || height > MAX_ICON_DIMENSION {
        bail!("PNG dimensions exceed the {MAX_ICON_DIMENSION}px limit");
    }
    if u64::from(width)
        .checked_mul(u64::from(height))
        .is_none_or(|pixels| pixels > MAX_ICON_PIXELS)
    {
        bail!("PNG pixel count exceeds the {MAX_ICON_PIXELS}px limit");
    }
    let valid_depth = match color_type {
        0 => matches!(bit_depth, 1 | 2 | 4 | 8 | 16),
        2 | 4 | 6 => matches!(bit_depth, 8 | 16),
        3 => matches!(bit_depth, 1 | 2 | 4 | 8),
        _ => false,
    };
    if !valid_depth {
        bail!("PNG uses an invalid color type and bit depth combination");
    }
    if compression != 0 || filter != 0 || interlace > 1 {
        bail!("PNG uses unsupported compression, filter, or interlace settings");
    }
    Ok(PngHeader {
        width,
        height,
        bit_depth,
        color_type,
        interlace,
    })
}

struct PngChunk<'a> {
    kind: [u8; 4],
    data: &'a [u8],
    next: usize,
}

fn read_chunk(bytes: &[u8], position: usize) -> Result<PngChunk<'_>> {
    let length_end = position
        .checked_add(8)
        .context("PNG chunk offset overflow")?;
    if length_end > bytes.len() {
        bail!("PNG chunk header is truncated");
    }
    let length = u32::from_be_bytes(
        bytes[position..position + 4]
            .try_into()
            .context("PNG chunk length")?,
    );
    if u64::from(length) > MAX_PNG_CHUNK_BYTES {
        bail!("PNG chunk exceeds the safety limit");
    }
    let kind_slice = &bytes[position + 4..position + 8];
    if !kind_slice.iter().all(u8::is_ascii_alphabetic) {
        bail!("PNG chunk type contains invalid characters");
    }
    let kind = kind_slice.try_into().context("PNG chunk type")?;
    let data_start = length_end;
    let data_end = data_start
        .checked_add(length as usize)
        .context("PNG chunk size overflow")?;
    let chunk_end = data_end.checked_add(4).context("PNG chunk size overflow")?;
    if chunk_end > bytes.len() {
        bail!("PNG chunk is truncated");
    }
    let expected_crc = u32::from_be_bytes(
        bytes[data_end..chunk_end]
            .try_into()
            .context("PNG chunk checksum")?,
    );
    let actual_crc = crc32(&bytes[position + 4..data_end]);
    if actual_crc != expected_crc {
        bail!("PNG chunk checksum mismatch");
    }
    Ok(PngChunk {
        kind,
        data: &bytes[data_start..data_end],
        next: chunk_end,
    })
}

fn crc32(bytes: &[u8]) -> u32 {
    static TABLE: OnceLock<[u32; 256]> = OnceLock::new();
    let table = TABLE.get_or_init(|| {
        let mut values = [0_u32; 256];
        for (index, value) in values.iter_mut().enumerate() {
            let mut crc = index as u32;
            for _ in 0..8 {
                crc = if crc & 1 != 0 {
                    0xEDB8_8320 ^ (crc >> 1)
                } else {
                    crc >> 1
                };
            }
            *value = crc;
        }
        values
    });
    let mut crc = u32::MAX;
    for byte in bytes {
        crc = table[((crc ^ u32::from(*byte)) & 0xff) as usize] ^ (crc >> 8);
    }
    crc ^ u32::MAX
}

fn base64_encode(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut output = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let first = chunk[0];
        let second = chunk.get(1).copied().unwrap_or(0);
        let third = chunk.get(2).copied().unwrap_or(0);
        output.push(ALPHABET[(first >> 2) as usize] as char);
        output.push(ALPHABET[(((first & 0x03) << 4) | (second >> 4)) as usize] as char);
        if chunk.len() > 1 {
            output.push(ALPHABET[(((second & 0x0f) << 2) | (third >> 6)) as usize] as char);
        } else {
            output.push('=');
        }
        if chunk.len() > 2 {
            output.push(ALPHABET[(third & 0x3f) as usize] as char);
        } else {
            output.push('=');
        }
    }
    output
}

fn decode_base64(input: &str) -> Result<Vec<u8>> {
    if input.is_empty() {
        return Ok(Vec::new());
    }
    if !input.len().is_multiple_of(4) {
        bail!("base64 length is invalid");
    }
    let mut output = Vec::with_capacity(input.len() / 4 * 3);
    let (groups, _) = input.as_bytes().as_chunks::<4>();
    for (group_index, group) in groups.iter().enumerate() {
        let last = group_index + 1 == groups.len();
        let first = base64_value(group[0])?;
        let second = base64_value(group[1])?;
        let third_padding = group[2] == b'=';
        let fourth_padding = group[3] == b'=';
        if (third_padding || fourth_padding) && !last {
            bail!("base64 padding appears before the final group");
        }
        if third_padding && !fourth_padding {
            bail!("base64 padding is malformed");
        }
        output.push((first << 2) | (second >> 4));
        if third_padding {
            if second & 0x0f != 0 {
                bail!("base64 has non-zero padding bits");
            }
            continue;
        }
        let third = base64_value(group[2])?;
        output.push((second << 4) | (third >> 2));
        if fourth_padding {
            if third & 0x03 != 0 {
                bail!("base64 has non-zero padding bits");
            }
            continue;
        }
        let fourth = base64_value(group[3])?;
        output.push((third << 6) | fourth);
    }
    Ok(output)
}

fn base64_value(byte: u8) -> Result<u8> {
    match byte {
        b'A'..=b'Z' => Ok(byte - b'A'),
        b'a'..=b'z' => Ok(byte - b'a' + 26),
        b'0'..=b'9' => Ok(byte - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => bail!("base64 contains an invalid character"),
    }
}

#[cfg(test)]
pub(crate) fn test_png(width: u32, height: u32) -> Vec<u8> {
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::Write;

    let row = 1 + width as usize * 4;
    let raw = vec![0_u8; row * height as usize];
    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(&raw).unwrap();
    let compressed = encoder.finish().unwrap();
    let chunk = |kind: &[u8; 4], data: &[u8]| {
        let mut chunk = Vec::with_capacity(data.len() + 12);
        chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(data.len() + 4);
        crc_input.extend_from_slice(kind);
        crc_input.extend_from_slice(data);
        chunk.extend_from_slice(&crc32(&crc_input).to_be_bytes());
        chunk
    };
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    let mut png = Vec::new();
    png.extend_from_slice(&PNG_SIGNATURE);
    png.extend_from_slice(&chunk(b"IHDR", &ihdr));
    png.extend_from_slice(&chunk(b"IDAT", &compressed));
    png.extend_from_slice(&chunk(b"IEND", &[]));
    png
}

#[cfg(test)]
pub(crate) fn test_webp(width: u16, height: u16) -> Vec<u8> {
    let mut payload = Vec::with_capacity(11);
    payload.extend_from_slice(&[0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A]);
    payload.extend_from_slice(&(width & 0x3FFF).to_le_bytes());
    payload.extend_from_slice(&(height & 0x3FFF).to_le_bytes());
    payload.push(0);
    let mut chunk = Vec::with_capacity(8 + payload.len() + 1);
    chunk.extend_from_slice(b"VP8 ");
    chunk.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    chunk.extend_from_slice(&payload);
    if payload.len() & 1 != 0 {
        chunk.push(0);
    }
    let mut webp = Vec::with_capacity(12 + chunk.len());
    webp.extend_from_slice(b"RIFF");
    webp.extend_from_slice(&((4 + chunk.len()) as u32).to_le_bytes());
    webp.extend_from_slice(b"WEBP");
    webp.extend_from_slice(&chunk);
    webp
}

#[cfg(test)]
pub(crate) fn test_jpeg(width: u16, height: u16) -> Vec<u8> {
    let mut jpeg = vec![
        0xFF,
        0xD8,
        0xFF,
        0xC0,
        0x00,
        0x11,
        0x08,
        (height >> 8) as u8,
        height as u8,
        (width >> 8) as u8,
        width as u8,
        0x03,
        0x01,
        0x11,
        0x00,
        0x02,
        0x11,
        0x01,
        0x03,
        0x11,
        0x01,
        0xFF,
        0xDA,
        0x00,
        0x0C,
        0x03,
        0x01,
        0x00,
        0x02,
        0x11,
        0x03,
        0x11,
        0x00,
        0x3F,
        0x00,
        0x12,
        0xFF,
        0x00,
        0x34,
        0xFF,
        0xD9,
    ];
    jpeg.shrink_to_fit();
    jpeg
}

#[cfg(test)]
mod tests {
    use super::{
        ExtractedIcon, MAX_ICON_BYTES, MAX_ICON_DIMENSION, PngInfo, base64_encode, crc32,
        decode_base64, extract_archive_icon, extract_inline_icon, validate_icon, validate_png,
    };
    use flate2::Compression;
    use flate2::write::ZlibEncoder;
    use std::io::{Cursor, Write};
    use zip::ZipArchive;
    use zip::write::SimpleFileOptions;
    use zip::{CompressionMethod, ZipWriter};

    fn png_chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut chunk = Vec::with_capacity(data.len() + 12);
        chunk.extend_from_slice(&(data.len() as u32).to_be_bytes());
        chunk.extend_from_slice(kind);
        chunk.extend_from_slice(data);
        let mut crc_input = Vec::with_capacity(data.len() + 4);
        crc_input.extend_from_slice(kind);
        crc_input.extend_from_slice(data);
        chunk.extend_from_slice(&crc32(&crc_input).to_be_bytes());
        chunk
    }

    fn make_png(width: u32, height: u32, interlace: u8, raw: &[u8]) -> Vec<u8> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(raw).unwrap();
        let compressed = encoder.finish().unwrap();
        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, interlace]);
        let mut png = Vec::new();
        png.extend_from_slice(&super::PNG_SIGNATURE);
        png.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        png.extend_from_slice(&png_chunk(b"IDAT", &compressed));
        png.extend_from_slice(&png_chunk(b"IEND", &[]));
        png
    }

    fn rgba_png(width: u32, height: u32) -> Vec<u8> {
        let row = 1 + width as usize * 4;
        let raw = vec![0_u8; row * height as usize];
        make_png(width, height, 0, &raw)
    }

    fn header_only_png(width: u32, height: u32) -> Vec<u8> {
        let mut png = Vec::new();
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
        png.extend_from_slice(&super::PNG_SIGNATURE);
        png.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
        png.extend_from_slice(&png_chunk(b"IEND", &[]));
        png
    }

    fn zip_with_icon(name: &str, bytes: &[u8]) -> Cursor<Vec<u8>> {
        let mut archive = ZipWriter::new(Cursor::new(Vec::new()));
        let options = SimpleFileOptions::default().compression_method(CompressionMethod::Stored);
        archive.start_file(name, options).unwrap();
        archive.write_all(bytes).unwrap();
        archive.finish().unwrap()
    }

    #[test]
    fn validates_non_interlaced_and_adam7_pngs() {
        let png = rgba_png(2, 2);
        assert_eq!(
            validate_png(&png).unwrap(),
            PngInfo {
                width: 2,
                height: 2
            }
        );

        let mut interlaced_raw = Vec::new();
        interlaced_raw.extend_from_slice(&[0_u8; 5]);
        interlaced_raw.extend_from_slice(&[0_u8; 5]);
        interlaced_raw.extend_from_slice(&[0_u8; 9]);
        let interlaced = make_png(2, 2, 1, &interlaced_raw);
        assert_eq!(
            validate_png(&interlaced).unwrap(),
            PngInfo {
                width: 2,
                height: 2
            }
        );
    }

    #[test]
    fn rejects_corrupt_truncated_oversized_and_unsafe_pngs() {
        let mut corrupt_crc = rgba_png(1, 1);
        let checksum_index = corrupt_crc.len() - 5;
        corrupt_crc[checksum_index] ^= 0xff;
        assert!(validate_png(&corrupt_crc).is_err());

        let truncated = rgba_png(1, 1);
        assert!(validate_png(&truncated[..truncated.len() - 4]).is_err());

        let oversized = header_only_png(MAX_ICON_DIMENSION, MAX_ICON_DIMENSION);
        assert!(validate_png(&oversized).is_err());

        assert!(validate_png(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>").is_err());
        assert!(validate_png(&vec![0_u8; MAX_ICON_BYTES as usize + 1]).is_err());

        let bad_filter = make_png(1, 1, 0, &[5, 0, 0, 0, 0]);
        assert!(validate_png(&bad_filter).is_err());

        let mut trailing = rgba_png(1, 1);
        trailing.push(0);
        assert!(validate_png(&trailing).is_err());
    }

    #[test]
    fn encodes_and_decodes_base64_strictly() {
        for payload in [b"".as_slice(), b"a", b"ab", b"abc", b"hello world"] {
            assert_eq!(decode_base64(&base64_encode(payload)).unwrap(), payload);
        }
        assert!(decode_base64("a").is_err());
        assert!(decode_base64("!!!!!!!!").is_err());
        assert!(decode_base64("AB==").is_err());
    }

    #[test]
    fn extracts_archive_and_inline_icons_only_when_valid() {
        let png = rgba_png(3, 2);
        let mut archive = ZipArchive::new(zip_with_icon("assets/icon.png", &png)).unwrap();
        let icon = extract_archive_icon(&mut archive, "assets/icon.png").unwrap();
        assert_eq!(icon.width, 3);
        assert_eq!(icon.height, 2);
        assert_eq!(icon.bytes, png);
        assert!(icon.data_url().starts_with("data:image/png;base64,"));
        assert!(extract_archive_icon(&mut archive, "assets/missing.png").is_none());

        let mut corrupt = ZipArchive::new(zip_with_icon("icon.png", b"not png")).unwrap();
        assert!(extract_archive_icon(&mut corrupt, "icon.png").is_none());

        let inline = icon.data_url();
        assert_eq!(extract_inline_icon(&inline).unwrap().bytes, icon.bytes);
        assert!(extract_inline_icon("data:image/svg+xml;base64,PHN2Zz4=").is_none());
        assert!(extract_inline_icon("data:image/png;base64,AAAA").is_none());
    }

    #[test]
    fn extracted_icon_reference_matches_content_digest() {
        let png = rgba_png(4, 4);
        let icon = ExtractedIcon::from_png(png.clone()).unwrap();
        let reference = icon.reference();
        assert_eq!(reference.key, super::cache_key_for_png(&png));
        assert_eq!(reference.bytes, png.len() as u64);
        let payload = icon.payload(reference.key.clone());
        assert_eq!(payload.cache_key, reference.key);
        assert_eq!(payload.mime_type, "image/png");
        assert_eq!(payload.width, 4);
    }

    #[test]
    fn validates_and_extracts_jpeg_and_webp_icons() {
        let jpeg = super::test_jpeg(48, 32);
        let jpeg_icon = ExtractedIcon::from_bytes(jpeg.clone()).unwrap();
        assert_eq!(jpeg_icon.width, 48);
        assert_eq!(jpeg_icon.height, 32);
        assert_eq!(jpeg_icon.mime_type(), "image/jpeg");
        assert!(jpeg_icon.data_url().starts_with("data:image/jpeg;base64,"));
        assert!(extract_inline_icon(&jpeg_icon.data_url()).is_some());

        let webp = super::test_webp(64, 40);
        let webp_icon = ExtractedIcon::from_bytes(webp.clone()).unwrap();
        assert_eq!(webp_icon.width, 64);
        assert_eq!(webp_icon.height, 40);
        assert_eq!(webp_icon.mime_type(), "image/webp");
        assert!(webp_icon.data_url().starts_with("data:image/webp;base64,"));
        assert!(extract_inline_icon(&webp_icon.data_url()).is_some());

        let lossless_bits = (95_u32) | (47_u32 << 14);
        let mut lossless_payload = vec![0x2F];
        lossless_payload.extend_from_slice(&lossless_bits.to_le_bytes());
        let mut lossless_chunk = Vec::new();
        lossless_chunk.extend_from_slice(b"VP8L");
        lossless_chunk.extend_from_slice(&(lossless_payload.len() as u32).to_le_bytes());
        lossless_chunk.extend_from_slice(&lossless_payload);
        lossless_chunk.push(0);
        let mut lossless_webp = Vec::new();
        lossless_webp.extend_from_slice(b"RIFF");
        lossless_webp.extend_from_slice(&((4 + lossless_chunk.len()) as u32).to_le_bytes());
        lossless_webp.extend_from_slice(b"WEBP");
        lossless_webp.extend_from_slice(&lossless_chunk);
        let lossless_icon = ExtractedIcon::from_bytes(lossless_webp).unwrap();
        assert_eq!((lossless_icon.width, lossless_icon.height), (96, 48));
        assert_eq!(lossless_icon.mime_type(), "image/webp");

        let mut archive = ZipArchive::new(zip_with_icon("assets/icon.webp", &webp)).unwrap();
        assert_eq!(
            extract_archive_icon(&mut archive, "assets/icon.webp")
                .unwrap()
                .width,
            64
        );

        assert!(validate_icon(b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>").is_err());
        assert!(extract_inline_icon(
            "data:image/jpeg;base64,aVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII="
        )
        .is_none());

        let mut bad_dimensions = super::test_jpeg(1, 1);
        bad_dimensions[9] = 0x08;
        bad_dimensions[10] = 0x01;
        assert!(validate_icon(&bad_dimensions).is_err());
        let mut animated_webp = super::test_webp(32, 32);
        animated_webp.extend_from_slice(b"ANIM");
        animated_webp.extend_from_slice(&0_u32.to_le_bytes());
        let riff_size = (animated_webp.len() - 8) as u32;
        animated_webp[4..8].copy_from_slice(&riff_size.to_le_bytes());
        assert!(validate_icon(&animated_webp).is_err());
    }
}
