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
mod health;

pub(crate) fn record_download(
    url: &str,
    result: &Result<crate::download::DownloadReport, crate::download::DownloadError>,
) {
    if policy() != GameSource::Official {
        health::record(
            url,
            match result {
                Ok(report) => &report.attempts,
                Err(error) => &error.report().attempts,
            },
        );
    }
}

pub fn set_policy(source: GameSource) {
    POLICY.store(source as u8, Ordering::Relaxed);
    MIRROR_FIRST.store(false, Ordering::Relaxed);
    health::reset();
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
        "maven.neoforged.net" => {
            let path = url.path().strip_prefix("/releases/")?;
            return Some(format!("https://bmclapi2.bangbang93.com/maven/{path}"));
        }
        "maven.minecraftforge.net" => "/maven",
        _ => return None,
    };
    Some(format!(
        "https://bmclapi2.bangbang93.com{prefix}{}",
        url.path()
    ))
}

pub fn sources(original: &str) -> Vec<DownloadSource> {
    sources_for(original, None)
}

pub(crate) fn sources_for(original: &str, size: Option<u64>) -> Vec<DownloadSource> {
    let mode = policy();
    if mode == GameSource::Official {
        return ordered(original, mode, false);
    }
    let prefer = health::prefer_mirror(original, mode, MIRROR_FIRST.load(Ordering::Relaxed), size);
    ordered(original, GameSource::Auto, prefer)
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
        let neo = "https://maven.neoforged.net/releases/net/neoforged/neoforge/a.jar";
        let mirror = "https://bmclapi2.bangbang93.com/maven/net/neoforged/neoforge/a.jar";
        assert_eq!(ordered(neo, GameSource::Auto, false)[1].url(), mirror);
        assert_eq!(ordered(neo, GameSource::Bmclapi, false)[1].url(), neo);
        assert_eq!(ordered(neo, GameSource::Official, true).len(), 1);
        assert!(mirror_url("https://maven.neoforged.net/private/a.jar").is_none());
        assert!(mirror_url(&format!("{neo}?token=secret")).is_none());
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
