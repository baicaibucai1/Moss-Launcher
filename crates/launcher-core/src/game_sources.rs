//! Download policy for Minecraft only. Account and server traffic never passes here.
use crate::download::{DownloadSource, DownloadSourceKind};
use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
#[repr(u8)]
pub enum GameSource {
    #[default]
    Auto,
    Official,
    Bmclapi,
}

static POLICY: AtomicU8 = AtomicU8::new(GameSource::Auto as u8);
static MIRROR_FIRST: AtomicBool = AtomicBool::new(false);
// Thousands of assets share one CDN. Avoid repeating a failed first request
// for every object when another source has already served a verified file.
static ASSET_SOURCE: AtomicU8 = AtomicU8::new(0);
static LIBRARY_SOURCE: AtomicU8 = AtomicU8::new(0);

fn preferred_host(url: &str) -> Option<&'static AtomicU8> {
    if url.starts_with("https://resources.download.minecraft.net/") {
        Some(&ASSET_SOURCE)
    } else if url.starts_with("https://libraries.minecraft.net/") {
        Some(&LIBRARY_SOURCE)
    } else {
        None
    }
}

pub(crate) fn remember_fallback(url: &str, report: &crate::download::DownloadReport) {
    if report.attempts.len() > 1
        && let Some(slot) = preferred_host(url)
        && let Some(last) = report.attempts.last()
    {
        slot.store(
            if last.source == DownloadSourceKind::Mirror {
                2
            } else {
                1
            },
            Ordering::Relaxed,
        );
    }
}

pub fn set_policy(source: GameSource) {
    POLICY.store(source as u8, Ordering::Relaxed);
    MIRROR_FIRST.store(false, Ordering::Relaxed);
    ASSET_SOURCE.store(0, Ordering::Relaxed);
    LIBRARY_SOURCE.store(0, Ordering::Relaxed);
}

pub fn policy() -> GameSource {
    match POLICY.load(Ordering::Relaxed) {
        1 => GameSource::Official,
        2 => GameSource::Bmclapi,
        _ => GameSource::Auto,
    }
}

pub fn catalog_file() -> &'static str {
    match policy() {
        GameSource::Auto => "minecraft-version-manifest.json",
        GameSource::Official => "minecraft-version-manifest-official.json",
        GameSource::Bmclapi => "minecraft-version-manifest-bmclapi.json",
    }
}

pub(crate) fn remember_manifest(mirror: bool) {
    MIRROR_FIRST.store(mirror, Ordering::Relaxed);
}

fn mirror_url(original: &str) -> Option<String> {
    let url = url::Url::parse(original).ok()?;
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let prefix = match url.host_str()? {
        "piston-meta.mojang.com"
        | "piston-data.mojang.com"
        | "launchermeta.mojang.com"
        | "launcher.mojang.com" => "",
        "resources.download.minecraft.net" => "/assets",
        "libraries.minecraft.net" => "/maven",
        _ => return None,
    };
    Some(format!(
        "https://bmclapi2.bangbang93.com{prefix}{}",
        url.path()
    ))
}

pub fn sources(original: &str) -> Vec<DownloadSource> {
    let mode = policy();
    if mode != GameSource::Official
        && let Some(slot) = preferred_host(original)
    {
        match slot.load(Ordering::Relaxed) {
            1 => return ordered(original, GameSource::Auto, false),
            2 => return ordered(original, GameSource::Auto, true),
            _ => {}
        }
    }
    ordered(original, mode, MIRROR_FIRST.load(Ordering::Relaxed))
}

pub fn download_metadata(
    client: &reqwest::blocking::Client,
    summary: &crate::version_catalog::MinecraftVersion,
    path: &std::path::Path,
) -> anyhow::Result<()> {
    let mut errors = Vec::new();
    for source in sources(&summary.url) {
        match crate::http::download_if_needed(client, source.url(), path, Some(&summary.sha1), None)
        {
            Ok(_) => return Ok(()),
            Err(error) => errors.push(format!("{error:#}")),
        }
    }
    anyhow::bail!("读取版本元数据失败，{}", errors.join("；"))
}

fn ordered(original: &str, mode: GameSource, prefer_mirror: bool) -> Vec<DownloadSource> {
    let official = DownloadSource::new(original, DownloadSourceKind::Official);
    if mode == GameSource::Official {
        return vec![official];
    }
    let Some(url) = mirror_url(original) else {
        return vec![official];
    };
    let mirror = DownloadSource::new(url, DownloadSourceKind::Mirror);
    if mode == GameSource::Bmclapi || prefer_mirror {
        vec![mirror, official]
    } else {
        vec![official, mirror]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn routing_preserves_official_fallback_and_excludes_private_requests() {
        let url = "https://libraries.minecraft.net/a/b.jar";
        assert_eq!(ordered(url, GameSource::Official, true).len(), 1);
        assert_eq!(ordered(url, GameSource::Auto, false)[0].url(), url);
        assert_eq!(ordered(url, GameSource::Auto, true)[1].url(), url);
        assert_eq!(
            ordered(url, GameSource::Bmclapi, false)[0].url(),
            "https://bmclapi2.bangbang93.com/maven/a/b.jar"
        );
        assert_eq!(
            mirror_url("https://resources.download.minecraft.net/ab/abc").unwrap(),
            "https://bmclapi2.bangbang93.com/assets/ab/abc"
        );
        for private in [
            "https://libraries.minecraft.net/file?token=example",
            "https://example.com/a",
            "https://libraries.minecraft.net.example.com/a",
            "http://libraries.minecraft.net/a",
        ] {
            assert_eq!(ordered(private, GameSource::Bmclapi, false).len(), 1);
        }
    }
}
